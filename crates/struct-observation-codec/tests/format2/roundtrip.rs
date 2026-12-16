//! What the encoder writes, the parser and record decoders read back.

use struct_observation_codec::format2::{
    decode_event, decode_metric_point, decode_span, parse, parse_header, AttributeView,
    BatchEncoder, DecodedAggregate, Entry, EntryDefinition, Event, Liveness, MetricPoint,
    RecordKind, RefusalCounterView, Trailer, MAX_TRAILER_BYTES,
};
use struct_observation_codec::{EncodeError, FieldState, FieldValue, Limit, Value, ValueType};

use crate::common::*;

#[test]
fn the_header_reads_back_whole() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, _) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let header = batch.header;
    assert_eq!(&bytes[..4], b"SOC2");
    assert_eq!(
        (
            header.stream_id,
            header.sequence,
            header.seed,
            header.base_time_ns
        ),
        (STREAM, 42, SEED, BASE)
    );
    assert_eq!(
        header.liveness,
        Liveness {
            tick_age_ns: Some(400_000_000),
            swap_age_ns: Some(31_000_000_000),
        }
    );
    let resource: Vec<_> = header.resource.iter().collect();
    assert_eq!(resource.len(), 3);
    assert_eq!(
        resource[0],
        (
            "service.name",
            AttributeView::Scalar(Value::Str("acme-api"))
        )
    );
    let AttributeView::Array(args) = resource[2].1 else {
        panic!("an array")
    };
    assert_eq!(args.element(), ValueType::String);
    assert_eq!(args.iter().collect::<Vec<_>>(), ARGS);
    assert_eq!(
        header.resource_schema_url,
        "https://opentelemetry.io/schemas/1.37.0"
    );
    assert_eq!(
        (
            header.scope.name,
            header.scope.version,
            header.scope.schema_url
        ),
        ("struct.capture", "0.6.0", "")
    );
    assert_eq!(header.scope.attributes.len(), 1);
    assert_eq!(header.refusal_reasons().collect::<Vec<_>>(), REASONS);
    assert_eq!(
        header.refusal_counters().collect::<Vec<_>>(),
        [
            (1, "queue_full", 100),
            (2, "queue_full", 10),
            (2, "record_too_large", 3)
        ]
        .map(|(epoch, reason, count)| RefusalCounterView {
            encoding_id: one.encoding_id(),
            epoch,
            reason,
            count,
        })
    );
    // The header's own bytes read back alone, as a dead-lettered record keeps them.
    assert_eq!(parse_header(header.as_bytes()).unwrap(), header);
    assert!(bytes.starts_with(header.as_bytes()));
}

#[test]
fn a_bare_header_has_no_ages_or_counts() {
    let one = definition(ONE_INT);
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_event_definition(&one, &baseline("obs_one"))
        .unwrap();
    encoder
        .add_event(&Event {
            slot,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &[FieldValue::Value(Value::Int(1))],
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let header = parse(&bytes).unwrap().header;
    assert_eq!(header.liveness, Liveness::default());
    assert!(header.resource.is_empty());
    assert_eq!(header.refusal_reasons().count(), 0);
    assert_eq!(header.refusal_counters().count(), 0);
}

#[test]
fn entries_carry_kind_signature_and_provenance() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let entry = |slot: u64| -> &Entry<'_> { &batch.entries[slot as usize] };
    assert_eq!(entry(slots.mixed).encoding_id, mixed.encoding_id());
    assert_eq!(entry(slots.mixed).kind, RecordKind::Event);
    assert_eq!(
        entry(slots.mixed).signature().collect::<Vec<_>>(),
        [
            ValueType::Int,
            ValueType::Float,
            ValueType::Bool,
            ValueType::String
        ]
    );
    assert_eq!(entry(slots.mixed).binding, overlay("obs_mixed", "ovl_9"));
    assert_eq!(entry(slots.one).binding, baseline("obs_one"));
    assert_eq!(entry(slots.span).kind, RecordKind::Span);
    assert_eq!(
        entry(slots.span).signature().collect::<Vec<_>>(),
        SPAN_SIGNATURE
    );
    assert_eq!(entry(slots.metric).kind, RecordKind::MetricPoint);
    // An entry's bytes read back alone, as a dead-lettered record keeps them.
    for entry in &batch.entries {
        assert_eq!(Entry::parse(entry.as_bytes()).unwrap(), *entry);
    }
}

#[test]
fn every_record_kind_reads_back() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, slots) = encoder_of_every_kind(&mixed, &one);
    assert_eq!(encoder.record_count(), 8);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    assert_eq!(batch.traces, [TRACE, OTHER_TRACE]);
    let kinds: Vec<_> = batch.records.iter().map(|record| record.kind).collect();
    assert_eq!(
        kinds,
        [
            RecordKind::Event,
            RecordKind::Event,
            RecordKind::Event,
            RecordKind::Span,
            RecordKind::MetricPoint,
            RecordKind::MetricPoint,
            RecordKind::MetricPoint,
            RecordKind::MetricPoint,
        ]
    );
    assert!(batch
        .records
        .iter()
        .enumerate()
        .all(|(index, record)| record.position == index));

    for (record, sent) in batch.records.iter().zip(events(&slots)) {
        let event = decode_event(&batch, record.body).unwrap();
        assert_eq!(event.slot, sent.slot);
        assert_eq!(event.time_unix_nano, sent.time_unix_nano);
        assert_eq!(event.trace, sent.trace);
        assert_eq!(event.enclosing_span_id, sent.enclosing_span_id);
        assert_eq!(event.fields, sent.fields);
    }

    let fixture = SpanFixture::new(&slots);
    let sent = fixture.span();
    let read = decode_span(&batch, batch.records[3].body).unwrap();
    assert_eq!(
        (read.trace_id, read.span_id, read.parent_span_id, read.flags),
        (sent.trace_id, sent.span_id, sent.parent_span_id, sent.flags)
    );
    assert_eq!(
        (read.start_unix_nano, read.duration_ns, read.status_code),
        (sent.start_unix_nano, sent.duration_ns, sent.status_code)
    );
    assert_eq!(
        (read.status_message, read.completion, read.trace_state),
        ("timeout", sent.completion, "")
    );
    assert_eq!(read.links.len(), 1);
    assert_eq!(
        (
            read.links[0].trace_id,
            read.links[0].span_id,
            read.links[0].trace_state,
            read.links[0].flags
        ),
        (OTHER_TRACE, [3; 8], "vendor=1", 1)
    );
    assert_eq!(
        read.links[0].attributes.iter().collect::<Vec<_>>(),
        [("link.kind", AttributeView::Scalar(Value::Str("follows")))]
    );
    assert_eq!(read.contributions.len(), 2);
    for (read, sent) in read.contributions.iter().zip(sent.contributions) {
        assert_eq!(
            (read.slot, read.completion, read.fields.as_slice()),
            (sent.slot, sent.completion, sent.fields)
        );
    }

    let points: Vec<_> = batch.records[4..]
        .iter()
        .map(|record| decode_metric_point(&batch, record.body).unwrap())
        .collect();
    assert!(points[0].new_series);
    assert!(points.iter().skip(1).all(|point| !point.new_series));
    assert!(points
        .iter()
        .all(|point| point.attributes == METRIC_ATTRIBUTES
            && point.time_unix_nano == BASE + 60_000_000_000
            && point.start_time_unix_nano == BASE));
    assert_eq!(points[0].aggregate, DecodedAggregate::IntSum(i64::MAX));
    assert_eq!(
        points[1].aggregate,
        DecodedAggregate::FloatSum(f64::INFINITY)
    );
    assert_eq!(points[2].aggregate, DecodedAggregate::FloatGauge(-0.25));
    let DecodedAggregate::ExponentialHistogram(histogram) = &points[3].aggregate else {
        panic!("an exponential histogram")
    };
    assert!(histogram.sum.is_nan());
    assert_eq!(
        (
            histogram.count,
            histogram.min,
            histogram.max,
            histogram.zero_count,
            histogram.scale,
            histogram.positive.offset,
            histogram.positive.counts.as_slice(),
            histogram.negative.counts.len()
        ),
        (4, Some(0.5), None, 1, 3, -2, BUCKETS.as_slice(), 0)
    );
}

#[test]
fn a_refused_call_leaves_the_batch_as_it_was() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (mut encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let before = encoder.len();
    let finished = encoder.finish(&trailer(&counters)).unwrap();
    let wrong_type = [FieldValue::Value(Value::Str("200"))];
    let refusals = [
        Event {
            fields: &wrong_type,
            ..events(&slots)[1]
        },
        Event {
            slot: slots.span,
            ..events(&slots)[1]
        },
        Event {
            slot: 99,
            ..events(&slots)[1]
        },
        Event {
            enclosing_span_id: Some([0; 8]),
            ..events(&slots)[1]
        },
        Event {
            fields: &[],
            ..events(&slots)[1]
        },
    ];
    for event in refusals {
        assert!(matches!(
            encoder.add_event(&event),
            Err(EncodeError::Invalid(_))
        ));
        assert_eq!(encoder.len(), before);
    }
    let fixture = SpanFixture::new(&slots);
    let mut no_contribution = fixture.span();
    no_contribution.contributions = &[];
    assert!(encoder.add_span(&no_contribution).is_err());
    let mut bad_gauge = metric_points(&slots)[2];
    bad_gauge.aggregate = struct_observation_codec::format2::Aggregate::FloatGauge(f64::NAN);
    assert!(encoder.add_metric_point(&bad_gauge).is_err());
    // A refused record whose trace ID is new must not leave the ID in the trace table.
    let new_trace_bad_field = Event {
        trace: Some(struct_observation_codec::TraceContext {
            trace_id: [0x77; 16],
            span_id: [1; 8],
            flags: 1,
        }),
        fields: &wrong_type,
        ..events(&slots)[1]
    };
    assert!(encoder.add_event(&new_trace_bad_field).is_err());
    // A refused entry leaves the table as it was.
    assert!(encoder
        .add_entry(
            &EntryDefinition {
                encoding_id: [1; 32],
                kind: RecordKind::Event,
                signature: &[ValueType::Int; 129],
            },
            &baseline("obs_wide"),
        )
        .is_err());
    assert!(encoder
        .add_entry(
            &EntryDefinition {
                encoding_id: [1; 32],
                kind: RecordKind::Event,
                signature: &[ValueType::Int],
            },
            &baseline(&"x".repeat(5_000)),
        )
        .is_err());
    assert_eq!(encoder.len(), before);
    assert_eq!(encoder.finish(&trailer(&counters)).unwrap(), finished);
    // And the next good record lands as if nothing had been refused.
    encoder
        .add_event(&Event {
            trace: new_trace_bad_field.trace,
            fields: &[FieldValue::Value(Value::Int(3))],
            ..events(&slots)[1]
        })
        .unwrap();
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    assert_eq!(batch.traces, [TRACE, OTHER_TRACE, [0x77; 16]]);
    assert_eq!(batch.records.len(), 9);
}

#[test]
fn a_batch_never_passes_its_byte_limit_and_a_record_that_never_fits_says_so() {
    let one = definition(ONE_INT);
    let wide = definition(
        r#"{"version":1,"kind":"event","definition_id":"def_s","output_id":"out_s","event_name":"s","severity":"INFO","fields":[{"name":"s","type":"string"}],"static":[]}"#,
    );
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_event_definition(&wide, &baseline("obs_s"))
        .unwrap();
    let text = "é".repeat(2_000);
    let event = Event {
        slot,
        time_unix_nano: BASE,
        trace: None,
        enclosing_span_id: None,
        fields: &[FieldValue::Value(Value::Str(&text))],
    };
    let refused = loop {
        if let Err(error) = encoder.add_event(&event) {
            break error;
        }
    };
    assert_eq!(refused, EncodeError::LimitExceeded(Limit::BatchBytes));
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    assert!(bytes.len() <= struct_observation_codec::MAX_BATCH_BYTES - MAX_TRAILER_BYTES);
    assert!(parse(&bytes).is_ok());
    // With the largest trailer the batch is still within the limit.
    let one_counters = counters(&one);
    assert!(
        encoder.finish(&trailer(&one_counters)).unwrap().len()
            <= struct_observation_codec::MAX_BATCH_BYTES
    );

    // A metric point whose attributes alone are over the batch: it can never be sent.
    let mut metric = BatchEncoder::new(&bare_header()).unwrap();
    let signature = [ValueType::String; 128];
    let slot = metric
        .add_entry(
            &EntryDefinition {
                encoding_id: [2; 32],
                kind: RecordKind::MetricPoint,
                signature: &signature,
            },
            &baseline("obs_m"),
        )
        .unwrap();
    let long = "é".repeat(4_096);
    let attributes = [FieldValue::Value(Value::Str(&long)); 128];
    assert_eq!(
        metric.add_metric_point(&MetricPoint {
            slot,
            attributes: &attributes,
            time_unix_nano: BASE,
            start_time_unix_nano: BASE,
            flags: 0,
            new_series: false,
            overflow: false,
            aggregate: struct_observation_codec::format2::Aggregate::IntSum(1),
        }),
        Err(EncodeError::LimitExceeded(Limit::RecordBytes))
    );
    assert!(metric.is_empty());
}

#[test]
fn a_full_batch_refuses_the_record_that_would_not_fit() {
    let one = definition(ONE_INT);
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_event_definition(&one, &baseline("obs_one"))
        .unwrap();
    let event = Event {
        slot,
        time_unix_nano: BASE,
        trace: None,
        enclosing_span_id: None,
        fields: &[FieldValue::Value(Value::Int(1))],
    };
    let refused = loop {
        if let Err(error) = encoder.add_event(&event) {
            break error;
        }
    };
    assert_eq!(refused, EncodeError::LimitExceeded(Limit::Records));
    assert_eq!(
        encoder.record_count(),
        struct_observation_codec::MAX_RECORDS
    );
    assert_eq!(
        parse(&encoder.finish(&Trailer::default()).unwrap())
            .unwrap()
            .records
            .len(),
        4_096
    );
}

#[test]
fn format_1_has_no_new_field_states() {
    let one = definition(ONE_INT);
    let mut encoder = struct_observation_codec::BatchEncoder::new(
        &struct_observation_codec::BatchHeader {
            stream_id: STREAM,
            sequence: 1,
            seed: SEED,
            base_time_ns: BASE,
            resource: &[],
            schema_url: "",
        },
        struct_observation_codec::MAX_OTLP_BYTES,
    )
    .unwrap();
    let slot = encoder.add_definition(&one, &baseline("obs")).unwrap();
    for field in [
        FieldValue::Unusable(FieldState::Redacted),
        FieldValue::Unusable(FieldState::InvalidString),
        FieldValue::Truncated("cut"),
    ] {
        assert!(matches!(
            encoder.add_record(slot, BASE, None, &[field]),
            Err(EncodeError::Invalid(_))
        ));
    }
    // Format 2 truncates strings only.
    let mut format2 = BatchEncoder::new(&bare_header()).unwrap();
    let slot = format2
        .add_event_definition(&one, &baseline("obs"))
        .unwrap();
    assert_eq!(
        format2.add_event(&Event {
            slot,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &[FieldValue::Truncated("cut")],
        }),
        Err(EncodeError::Invalid("only a string field can be truncated"))
    );
    // Metric points keep limit_exceeded, since a cut attribute would change a series. For an
    // ordinary event or span string over 4,096 bytes, the sender keeps the longest prefix that
    // fits on a character boundary and marks it truncated.
    let mixed = definition(MIXED);
    let (mut encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let cut = [FieldValue::Truncated("GE")];
    let mut point = metric_points(&slots)[0];
    point.attributes = &cut;
    assert_eq!(
        encoder.add_metric_point(&point),
        Err(EncodeError::Invalid(
            "only an event or span field can be truncated"
        ))
    );
    let fixture = SpanFixture::new(&slots);
    let contribution_fields = [
        FieldValue::Truncated("check"),
        FieldValue::Unusable(FieldState::Missing),
    ];
    let contributions = [struct_observation_codec::format2::Contribution {
        slot: slots.span,
        completion: struct_observation_codec::format2::Completion::Ended,
        fields: &contribution_fields,
    }];
    let mut span = fixture.span();
    span.contributions = &contributions;
    encoder.add_span(&span).unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let frame = batch
        .records
        .iter()
        .rev()
        .find(|frame| frame.kind == RecordKind::Span)
        .unwrap();
    let read = struct_observation_codec::format2::decode_span(&batch, frame.body).unwrap();
    assert_eq!(
        read.contributions[0].fields,
        [
            FieldValue::Truncated("check"),
            FieldValue::Unusable(FieldState::Missing)
        ]
    );
}
