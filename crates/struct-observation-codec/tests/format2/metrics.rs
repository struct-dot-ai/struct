//! Metric points rebuilt into OTLP metrics: today's names, units, temporality and scope, the
//! built-in self-metrics under their own scope, the overflow series, the checks a point must
//! pass, and how requests are cut.

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point, Metric};
use prost::Message;
use struct_observation_codec::format2::{
    check_metric_signature, check_point, check_signature, decode_metric_point, health, metrics,
    parse, plan_metrics, write_metrics, Aggregate, Batch, BatchEncoder, Buckets,
    DecodedMetricPoint, ExponentialHistogram, MetricInput, MetricPoint, RecordError, Trailer,
    OVERFLOW_ATTRIBUTE,
};
use struct_observation_codec::{EncodeError, FieldState, FieldValue, MetricDefinition, Value};

use crate::common::*;

const COUNTER: &str = r#"{"version":1,"kind":"metric","instrument":"counter","name":"refunds.settled","unit":"{refund}","temporality":"delta","monotonic":true,"fields":[{"name":"route","type":"string"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;
const UP_DOWN: &str = r#"{"version":1,"kind":"metric","instrument":"up_down_counter","name":"queue.depth","unit":"","temporality":"cumulative","monotonic":false,"fields":[{"name":"shard","type":"int"}],"static":[]}"#;
const GAUGE: &str = r#"{"version":1,"kind":"metric","instrument":"gauge","name":"pool.load","unit":"1","temporality":"cumulative","monotonic":false,"fields":[],"static":[]}"#;

const HISTOGRAM: &str = r#"{"version":1,"kind":"metric","instrument":"histogram","name":"checkout.duration","unit":"ms","temporality":"delta","monotonic":false,"fields":[{"name":"route","type":"string"}],"static":[]}"#;

fn histogram_definition() -> MetricDefinition {
    MetricDefinition::from_json(HISTOGRAM.as_bytes()).unwrap()
}

fn metric_definition(text: &str) -> MetricDefinition {
    MetricDefinition::from_json(text.as_bytes()).unwrap()
}

const GET: [FieldValue<'static>; 1] = [FieldValue::Value(Value::Str("GET"))];
const MISSING: [FieldValue<'static>; 1] = [FieldValue::Unusable(FieldState::Missing)];
const POSITIVE: [u64; 4] = [1, 0, 0, 2];

fn point<'a>(
    slot: u64,
    attributes: &'a [FieldValue<'a>],
    aggregate: Aggregate<'a>,
) -> MetricPoint<'a> {
    MetricPoint {
        slot,
        attributes,
        time_unix_nano: BASE + 60_000_000_000,
        start_time_unix_nano: BASE,
        flags: 0,
        new_series: false,
        overflow: false,
        aggregate,
    }
}

/// Decode and check every metric point of a batch against `known`.
fn decoded<'a>(
    batch: &Batch<'a>,
    known: &[&MetricDefinition],
) -> Vec<(DecodedMetricPoint<'a>, usize, MetricDefinition)> {
    batch
        .records
        .iter()
        .map(|record| {
            let point = decode_metric_point(batch, record.body).unwrap();
            let slot = point.slot as usize;
            let entry = &batch.entries[slot];
            let definition = known
                .iter()
                .find(|definition| definition.encoding_id() == entry.encoding_id)
                .copied()
                .or_else(|| metrics::builtin(&entry.encoding_id))
                .unwrap()
                .clone();
            check_metric_signature(entry, &definition).unwrap();
            check_point(&point, &definition).unwrap();
            (point, slot, definition)
        })
        .collect()
}

fn inputs<'r, 'a>(
    batch: &'r Batch<'a>,
    points: &'r [(DecodedMetricPoint<'a>, usize, MetricDefinition)],
) -> Vec<MetricInput<'r, 'a>> {
    points
        .iter()
        .map(|(point, slot, definition)| MetricInput {
            point,
            entry: &batch.entries[*slot],
            definition,
        })
        .collect()
}

/// Every request of a plan, written, checked against prost and decoded.
fn rebuild(
    batch: &Batch<'_>,
    inputs: &[MetricInput<'_, '_>],
    max_bytes: usize,
) -> Vec<ExportMetricsServiceRequest> {
    let plan = plan_metrics(&batch.header, inputs, max_bytes).unwrap();
    assert_eq!(
        plan,
        plan_metrics(&batch.header, inputs, max_bytes).unwrap()
    );
    (0..plan.request_count())
        .map(|index| {
            let bytes = write_metrics(&batch.header, inputs, &plan, index).unwrap();
            assert_eq!(Some(bytes.len()), plan.request_len(index));
            assert!(bytes.len() <= max_bytes);
            let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).unwrap();
            // The hand-written protobuf is byte for byte what prost writes.
            assert_eq!(request.encode_to_vec(), bytes);
            request
        })
        .collect()
}

fn attributes(attributes: &[KeyValue]) -> Vec<(&str, any_value::Value)> {
    attributes
        .iter()
        .map(|kv| (kv.key.as_str(), kv.value.clone().unwrap().value.unwrap()))
        .collect()
}

fn text(value: &str) -> any_value::Value {
    any_value::Value::StringValue(value.into())
}

fn named<'m>(metrics: &'m [Metric], name: &str) -> Vec<&'m Metric> {
    metrics
        .iter()
        .filter(|metric| metric.name == name)
        .collect()
}

#[test]
fn every_instrument_rebuilds_as_today_and_self_metrics_get_their_own_scope() {
    let counter = metric_definition(COUNTER);
    let up_down = metric_definition(UP_DOWN);
    let gauge = metric_definition(GAUGE);
    let histogram = histogram_definition();
    let refused = metrics::named("struct.capture.refused").unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let mut slot = |definition: &MetricDefinition| {
        encoder
            .add_metric_definition(definition, &health::BINDING)
            .unwrap()
    };
    let (c, u, g, h, r) = (
        slot(&counter),
        slot(&up_down),
        slot(&gauge),
        slot(&histogram),
        slot(refused),
    );
    let shard = [FieldValue::Value(Value::Int(3))];
    let tracking = [FieldValue::Value(Value::Str("tracking_count"))];
    for point in [
        MetricPoint {
            new_series: true,
            ..point(c, &GET, Aggregate::IntSum(5))
        },
        // A sum that stopped being finite is exported as it is.
        point(c, &GET, Aggregate::FloatSum(f64::INFINITY)),
        MetricPoint {
            overflow: true,
            ..point(c, &MISSING, Aggregate::IntSum(9))
        },
        point(u, &shard, Aggregate::IntSum(-4)),
        point(g, &[], Aggregate::FloatGauge(0.75)),
        point(
            h,
            &GET,
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 4,
                sum: f64::NAN,
                min: Some(0.0),
                max: None,
                zero_count: 1,
                scale: 20,
                positive: Buckets {
                    offset: -7,
                    counts: &POSITIVE,
                },
                negative: Buckets::default(),
            }),
        ),
        point(r, &tracking, Aggregate::IntSum(2)),
        // No error: the series has no `error.type`.
        point(r, &MISSING, Aggregate::IntSum(1)),
    ] {
        encoder.add_metric_point(&point).unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let points = decoded(&batch, &[&counter, &up_down, &gauge, &histogram]);
    assert!(points[0].0.new_series && !points[0].0.overflow);
    assert!(points[2].0.overflow);
    let inputs = inputs(&batch, &points);
    let [request] = rebuild(&batch, &inputs, 16 << 20).try_into().unwrap();
    let [resource_metrics] = request.resource_metrics.as_slice() else {
        panic!("one resource")
    };
    assert_eq!(
        resource_metrics.schema_url,
        "https://opentelemetry.io/schemas/1.37.0"
    );
    assert_eq!(
        resource_metrics.resource.as_ref().unwrap().attributes.len(),
        3
    );
    let [observations, own] = resource_metrics.scope_metrics.as_slice() else {
        panic!("two scopes")
    };
    let scope = observations.scope.as_ref().unwrap();
    assert_eq!(
        (scope.name.as_str(), scope.version.as_str()),
        ("struct.capture", "0.6.0")
    );
    assert_eq!(scope.attributes.len(), 1);
    let scope = own.scope.as_ref().unwrap();
    assert_eq!(scope.name, metrics::SCOPE_NAME);
    assert!(scope.version.is_empty() && scope.attributes.is_empty());
    assert_eq!(own.schema_url, "");
    assert_eq!(observations.metrics.len(), 6);
    assert_eq!(own.metrics.len(), 2);

    let sums = named(&observations.metrics, "refunds.settled");
    for metric in &sums {
        assert_eq!(metric.unit, "{refund}");
        assert!(metric.description.is_empty());
        let Some(metric::Data::Sum(sum)) = &metric.data else {
            panic!("a sum")
        };
        assert_eq!(sum.aggregation_temporality, 1);
        assert!(sum.is_monotonic);
        assert_eq!(sum.data_points.len(), 1);
        assert_eq!(sum.data_points[0].start_time_unix_nano, BASE);
        assert_eq!(sum.data_points[0].time_unix_nano, BASE + 60_000_000_000);
    }
    let point = |metric: &Metric| match &metric.data {
        Some(metric::Data::Sum(sum)) => sum.data_points[0].clone(),
        Some(metric::Data::Gauge(gauge)) => gauge.data_points[0].clone(),
        other => panic!("{other:?}"),
    };
    let first = point(sums[0]);
    assert_eq!(first.value, Some(number_data_point::Value::AsInt(5)));
    assert_eq!(
        attributes(&first.attributes),
        [("route", text("GET")), ("region", text("us"))]
    );
    assert_eq!(
        point(sums[1]).value,
        Some(number_data_point::Value::AsDouble(f64::INFINITY))
    );
    let overflow = point(sums[2]);
    assert_eq!(
        attributes(&overflow.attributes),
        [(OVERFLOW_ATTRIBUTE, any_value::Value::BoolValue(true))]
    );

    let [depth] = named(&observations.metrics, "queue.depth")[..] else {
        panic!("one up-down point")
    };
    let Some(metric::Data::Sum(sum)) = &depth.data else {
        panic!("a sum")
    };
    assert_eq!(sum.aggregation_temporality, 2);
    assert!(!sum.is_monotonic);
    assert_eq!(
        sum.data_points[0].value,
        Some(number_data_point::Value::AsInt(-4))
    );

    let [load] = named(&observations.metrics, "pool.load")[..] else {
        panic!("one gauge point")
    };
    let Some(metric::Data::Gauge(gauge_data)) = &load.data else {
        panic!("a gauge")
    };
    // OpenTelemetry's Python SDK sends a gauge with no start time.
    assert_eq!(gauge_data.data_points[0].start_time_unix_nano, 0);
    assert_eq!(
        gauge_data.data_points[0].value,
        Some(number_data_point::Value::AsDouble(0.75))
    );

    let [duration] = named(&observations.metrics, "checkout.duration")[..] else {
        panic!("one histogram point")
    };
    let Some(metric::Data::ExponentialHistogram(data)) = &duration.data else {
        panic!("an exponential histogram")
    };
    assert_eq!(data.aggregation_temporality, 1);
    let histogram_point = &data.data_points[0];
    assert_eq!(
        (
            histogram_point.scale,
            histogram_point.zero_count,
            histogram_point.zero_threshold
        ),
        (20, 1, 0.0)
    );
    let positive = histogram_point.positive.as_ref().unwrap();
    assert_eq!(
        (positive.offset, positive.bucket_counts.as_slice()),
        (-7, &POSITIVE[..])
    );
    let negative = histogram_point.negative.as_ref().unwrap();
    assert!(negative.bucket_counts.is_empty());
    assert_eq!(histogram_point.count, 4);
    assert!(histogram_point.sum.unwrap().is_nan());
    assert_eq!(histogram_point.start_time_unix_nano, BASE);
    assert_eq!(
        (histogram_point.min, histogram_point.max),
        (Some(0.0), None)
    );

    let refusals: Vec<_> = own
        .metrics
        .iter()
        .map(|metric| {
            assert_eq!(metric.name, "struct.capture.refused");
            assert_eq!(metric.unit, "{capture}");
            attributes(&point(metric).attributes)
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        refusals,
        [
            vec![("error.type".to_owned(), text("tracking_count"))],
            vec![]
        ]
    );
}

#[test]
fn a_point_must_be_its_instruments() {
    let counter = metric_definition(COUNTER);
    let gauge = metric_definition(GAUGE);
    let histogram = histogram_definition();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    let g = encoder
        .add_metric_definition(&gauge, &health::BINDING)
        .unwrap();
    let e = encoder
        .add_event_definition(&definition(ONE_INT), &health::BINDING)
        .unwrap();
    for point in [
        point(c, &GET, Aggregate::IntSum(-1)),
        point(c, &GET, Aggregate::FloatSum(-0.5)),
        point(c, &GET, Aggregate::FloatSum(f64::NAN)),
        point(c, &GET, Aggregate::IntGauge(1)),
        point(
            c,
            &GET,
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 1,
                sum: 1.0,
                min: None,
                max: None,
                zero_count: 0,
                scale: 0,
                positive: Buckets {
                    offset: 0,
                    counts: &[1],
                },
                negative: Buckets::default(),
            }),
        ),
        point(g, &[], Aggregate::IntSum(1)),
        point(g, &[], Aggregate::IntGauge(-1)),
    ] {
        encoder.add_metric_point(&point).unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let results: Vec<_> = batch
        .records
        .iter()
        .map(|record| {
            let point = decode_metric_point(&batch, record.body).unwrap();
            let definition = if point.slot == c { &counter } else { &gauge };
            check_point(&point, definition)
        })
        .collect();
    assert!(matches!(results[0], Err(RecordError::ValueTypeMismatch(_))));
    assert!(matches!(results[1], Err(RecordError::ValueTypeMismatch(_))));
    assert_eq!(results[2], Ok(()), "NaN is exported as it is");
    assert_eq!(results[3], Err(RecordError::SignatureMismatch));
    assert_eq!(results[4], Err(RecordError::SignatureMismatch));
    assert_eq!(results[5], Err(RecordError::SignatureMismatch));
    assert_eq!(results[6], Ok(()), "a gauge may go below zero");

    // A histogram instrument needs the exponential aggregate, and nothing else has it.
    let exponential = decode_metric_point(&batch, batch.records[4].body).unwrap();
    assert_eq!(check_point(&exponential, &histogram), Ok(()));
    let sum = decode_metric_point(&batch, batch.records[0].body).unwrap();
    assert_eq!(
        check_point(&sum, &histogram),
        Err(RecordError::SignatureMismatch)
    );

    // Entries are checked against their own kind's definitions.
    let (counter_entry, event_entry) = (&batch.entries[c as usize], &batch.entries[e as usize]);
    assert_eq!(check_metric_signature(counter_entry, &counter), Ok(()));
    assert_eq!(
        check_metric_signature(counter_entry, &gauge),
        Err(RecordError::SignatureMismatch)
    );
    assert_eq!(
        check_signature(counter_entry, &definition(ONE_INT)),
        Err(RecordError::SignatureMismatch)
    );
    let as_metric = MetricDefinition::from_json(
        COUNTER
            .replacen(
                "\"fields\":[{\"name\":\"route\",\"type\":\"string\"}]",
                "\"fields\":[{\"name\":\"status\",\"type\":\"int\"}]",
                1,
            )
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(
        check_metric_signature(event_entry, &as_metric),
        Err(RecordError::SignatureMismatch)
    );
}

#[test]
fn an_overflow_point_carries_no_attribute_value() {
    let counter = metric_definition(COUNTER);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    let before = encoder.len();
    assert_eq!(
        encoder.add_metric_point(&MetricPoint {
            overflow: true,
            ..point(c, &GET, Aggregate::IntSum(1))
        }),
        Err(EncodeError::Invalid(
            "an overflow point's attributes must all be missing"
        ))
    );
    assert_eq!(encoder.len(), before);
    encoder
        .add_metric_point(&MetricPoint {
            overflow: true,
            new_series: true,
            ..point(c, &MISSING, Aggregate::IntSum(1))
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let body = batch.records[0].body;
    let read = decode_metric_point(&batch, body).unwrap();
    assert!(read.overflow && read.new_series);

    // The series flags byte follows the slot (1 byte), the one attribute's state (1 byte), two
    // time offsets and the data point flags. Any other bit is refused, and an overflow flag on a
    // point with an attribute value is refused.
    let flags_at = body.len() - 1 - 1 - 1;
    assert_eq!(body[flags_at], 3);
    let mut unknown = body.to_vec();
    unknown[flags_at] = 4;
    assert!(decode_metric_point(&batch, &unknown).is_err());

    // The decoder refuses an overflow point that carries an attribute value, or any state but
    // `missing`, whatever the encoder did.
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    let null = [FieldValue::Unusable(FieldState::Null)];
    for attributes in [&GET[..], &null[..]] {
        encoder
            .add_metric_point(&point(c, attributes, Aggregate::IntSum(1)))
            .unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    for record in &batch.records {
        let mut body = record.body.to_vec();
        let flags_at = body.len() - 3;
        assert_eq!(body[flags_at], 0);
        body[flags_at] = 2;
        assert_eq!(
            decode_metric_point(&batch, &body),
            Err(RecordError::ValueTypeMismatch(
                "an overflow point carries an attribute"
            ))
        );
    }
}

#[test]
fn requests_are_cut_by_size_at_the_same_points_every_time() {
    let counter = metric_definition(COUNTER);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    let admitted = metrics::named("struct.capture.admitted").unwrap();
    let a = encoder
        .add_metric_definition(admitted, &health::BINDING)
        .unwrap();
    let long = "r".repeat(3_000);
    let long_route = [FieldValue::Value(Value::Str(&long))];
    for index in 0..40i64 {
        let slot = if index % 3 == 0 { a } else { c };
        let attributes: &[FieldValue<'_>] = if slot == a { &[] } else { &GET };
        encoder
            .add_metric_point(&point(slot, attributes, Aggregate::IntSum(index)))
            .unwrap();
    }
    encoder
        .add_metric_point(&point(c, &long_route, Aggregate::IntSum(1)))
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let points = decoded(&batch, &[&counter]);
    let inputs = inputs(&batch, &points);
    let cap = 2_048;
    let plan = plan_metrics(&batch.header, &inputs, cap).unwrap();
    assert_eq!(plan.too_large().collect::<Vec<_>>(), [40]);
    assert!(plan.request_count() > 1);
    let carried: Vec<usize> = (0..plan.request_count())
        .flat_map(|request| plan.request_inputs(request).collect::<Vec<_>>())
        .collect();
    assert_eq!(carried, (0..40).collect::<Vec<_>>());
    let requests = rebuild(&batch, &inputs, cap);
    let total: usize = requests
        .iter()
        .flat_map(|request| &request.resource_metrics)
        .flat_map(|resource| &resource.scope_metrics)
        .map(|scope| scope.metrics.len())
        .sum();
    assert_eq!(total, 40);

    // A plan is written only with the header and inputs it was made from.
    let mut other = header();
    other.seed = [1; 16];
    let mut encoder = BatchEncoder::new(&other).unwrap();
    let slot = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    encoder
        .add_metric_point(&point(slot, &GET, Aggregate::IntSum(1)))
        .unwrap();
    let other_bytes = encoder.finish(&Trailer::default()).unwrap();
    let other_batch = parse(&other_bytes).unwrap();
    assert!(write_metrics(&other_batch.header, &inputs, &plan, 0).is_err());
    assert!(write_metrics(&batch.header, &inputs[1..], &plan, 0).is_err());
    assert!(write_metrics(&batch.header, &inputs, &plan, plan.request_count()).is_err());

    // A header with no room for a point refuses the batch whole.
    assert!(plan_metrics(&batch.header, &inputs, 64).is_err());
}

#[test]
fn an_input_whose_point_is_not_its_definitions_is_refused() {
    let counter = metric_definition(COUNTER);
    let gauge = metric_definition(GAUGE);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_metric_definition(&counter, &health::BINDING)
        .unwrap();
    encoder
        .add_metric_point(&point(c, &GET, Aggregate::IntSum(1)))
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let point = decode_metric_point(&batch, batch.records[0].body).unwrap();
    let wrong = [MetricInput {
        point: &point,
        entry: &batch.entries[0],
        definition: &gauge,
    }];
    assert!(plan_metrics(&batch.header, &wrong, 1 << 20).is_err());
}

#[test]
fn an_exponential_histogram_keeps_to_opentelemetry_s_limits() {
    let histogram = histogram_definition();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let h = encoder
        .add_metric_definition(&histogram, &health::BINDING)
        .unwrap();
    let many = [1u64; 161];
    let shape = |scale, zero_count, positive: &'static [u64]| {
        point(
            h,
            &GET,
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 2,
                sum: 2.0,
                min: None,
                max: None,
                zero_count,
                scale,
                positive: Buckets {
                    offset: 0,
                    counts: positive,
                },
                negative: Buckets::default(),
            }),
        )
    };
    let refused = |point: MetricPoint<'_>| match point.aggregate {
        Aggregate::ExponentialHistogram(_) => BatchEncoder::new(&header())
            .and_then(|mut fresh| {
                fresh.add_metric_definition(&histogram, &health::BINDING)?;
                fresh.add_metric_point(&point)
            })
            .unwrap_err(),
        _ => unreachable!(),
    };
    assert_eq!(
        refused(shape(21, 0, &[2])),
        EncodeError::Invalid("a histogram scale is out of range")
    );
    assert_eq!(
        refused(shape(-11, 0, &[2])),
        EncodeError::Invalid("a histogram scale is out of range")
    );
    assert_eq!(
        refused(shape(0, 1, &[2])),
        EncodeError::Invalid("histogram buckets do not add up to its count")
    );
    let leaked: &'static [u64] = Box::leak(Box::new(many));
    assert_eq!(
        refused(MetricPoint {
            aggregate: Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 161,
                sum: 161.0,
                min: None,
                max: None,
                zero_count: 0,
                scale: 0,
                positive: Buckets {
                    offset: 0,
                    counts: leaked,
                },
                negative: Buckets::default(),
            }),
            ..shape(0, 0, &[2])
        }),
        EncodeError::Invalid("too many histogram buckets")
    );
    // The limits themselves pass, and read back as sent.
    for point in [shape(20, 0, &[2]), shape(-10, 1, &[1]), shape(0, 2, &[])] {
        encoder.add_metric_point(&point).unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let scales: Vec<i32> = batch
        .records
        .iter()
        .map(
            |record| match decode_metric_point(&batch, record.body).unwrap().aggregate {
                struct_observation_codec::format2::DecodedAggregate::ExponentialHistogram(h) => {
                    h.scale
                }
                other => panic!("{other:?}"),
            },
        )
        .collect();
    assert_eq!(scales, [20, -10, 0]);
}

#[test]
fn a_negative_scale_and_negative_buckets_rebuild_as_sent() {
    let histogram = histogram_definition();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let h = encoder
        .add_metric_definition(&histogram, &health::BINDING)
        .unwrap();
    encoder
        .add_metric_point(&point(
            h,
            &GET,
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 5,
                sum: -3.5,
                min: Some(-2.0),
                max: Some(1.0),
                zero_count: 0,
                scale: -3,
                positive: Buckets {
                    offset: -1,
                    counts: &[2],
                },
                negative: Buckets {
                    offset: 2,
                    counts: &[1, 0, 2],
                },
            }),
        ))
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let points = decoded(&batch, &[&histogram]);
    let inputs = inputs(&batch, &points);
    let [request] = rebuild(&batch, &inputs, 1 << 20).try_into().unwrap();
    let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
    let Some(metric::Data::ExponentialHistogram(data)) = &metric.data else {
        panic!("an exponential histogram")
    };
    let point = &data.data_points[0];
    assert_eq!((point.scale, point.count, point.sum), (-3, 5, Some(-3.5)));
    let positive = point.positive.as_ref().unwrap();
    assert_eq!(
        (positive.offset, positive.bucket_counts.as_slice()),
        (-1, &[2][..])
    );
    let negative = point.negative.as_ref().unwrap();
    assert_eq!(
        (negative.offset, negative.bucket_counts.as_slice()),
        (2, &[1, 0, 2][..])
    );
    assert_eq!((point.min, point.max), (Some(-2.0), Some(1.0)));
}

#[test]
fn a_bucket_count_the_record_cannot_hold_is_refused_before_reading() {
    let histogram = histogram_definition();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let h = encoder
        .add_metric_definition(&histogram, &health::BINDING)
        .unwrap();
    encoder
        .add_metric_point(&point(
            h,
            &GET,
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 1,
                sum: 0.0,
                min: None,
                max: None,
                zero_count: 1,
                scale: 0,
                positive: Buckets::default(),
                negative: Buckets::default(),
            }),
        ))
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let body = batch.records[0].body;
    // The body ends with the positive side's length, then the negative side's offset and length,
    // each one zero byte. Declare 160 positive buckets there and end the record: no count follows.
    assert_eq!(&body[body.len() - 3..], &[0, 0, 0]);
    let mut declared = body[..body.len() - 3].to_vec();
    declared.extend_from_slice(&[0xa0, 0x01]);
    assert_eq!(
        decode_metric_point(&batch, &declared),
        Err(RecordError::ValueTypeMismatch(
            "histogram buckets past the record's end"
        ))
    );
}
