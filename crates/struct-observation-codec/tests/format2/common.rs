//! Shared by the format 2 tests: definitions, a header, a batch of every record kind, and
//! rebuilding events and spans with the real OTLP types.

use std::sync::Arc;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::Span as OtlpSpan;
use prost::Message;
use struct_observation_codec::format2::{
    check_signature, check_span, check_span_signature, decode_event, decode_span, plan_logs,
    plan_traces, write_logs, write_traces, Aggregate, Attribute, AttributeValue, Batch,
    BatchEncoder, BatchHeader, Buckets, Completion, Contribution, DecodedEvent, DecodedSpan,
    EntryDefinition, Event, ExponentialHistogram, Link, Liveness, LogInput, MetricPoint,
    RecordKind, RefusalCounter, Refusals, Scope, Span, StatusCode, TraceInput, Trailer,
};
use struct_observation_codec::{
    Binding, EncodingDefinition, FieldState, FieldValue, SpanDefinition, TraceContext, Value,
    ValueType,
};

pub const MIXED: &str = r#"{"version":1,"kind":"event","definition_id":"def_mixed","output_id":"out_mixed","event_name":"query.count.result","severity":"WARN","fields":[{"name":"query.limit","type":"int"},{"name":"query.elapsed_s","type":"float"},{"name":"query.complete","type":"bool"},{"name":"query.source","type":"string"}],"static":[{"name":"query.region","type":"string","value":"São Paulo 東京"},{"name":"query.shard","type":"int","value":-3}]}"#;
pub const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;

pub const STREAM: [u8; 16] = [7; 16];
pub const SEED: [u8; 16] = [9; 16];
pub const BASE: u64 = 1_800_000_000_000_000_000;
pub const TRACE: [u8; 16] = [0xab; 16];
pub const OTHER_TRACE: [u8; 16] = [0xcd; 16];
pub const SPAN_ID: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
pub const ENCLOSING: [u8; 8] = [0x0e; 8];
/// A definition ID for span and metric point entries: no stored definition of those kinds
/// exists yet, so any 32 bytes do.
pub const SPAN_ENCODING: [u8; 32] = [0x51; 32];
pub const METRIC_ENCODING: [u8; 32] = [0x6d; 32];

pub fn definition(json: &str) -> Arc<EncodingDefinition> {
    Arc::new(EncodingDefinition::from_json(json.as_bytes()).unwrap())
}

pub const ARGS: [Value<'static>; 3] = [Value::Str("gunicorn"), Value::Str("-w"), Value::Str("4")];
pub const RESOURCE: [Attribute<'static>; 3] = [
    (
        "service.name",
        AttributeValue::Scalar(Value::Str("acme-api")),
    ),
    ("process.pid", AttributeValue::Scalar(Value::Int(4242))),
    (
        "process.command_args",
        AttributeValue::Array {
            element: ValueType::String,
            values: &ARGS,
        },
    ),
];
pub const SCOPE_ATTRIBUTES: [Attribute<'static>; 1] = [(
    "struct.sdk.native",
    AttributeValue::Scalar(Value::Bool(true)),
)];
pub const REASONS: [(&str, u64); 2] = [("queue_full", 110), ("record_too_large", 3)];

pub fn counters(one_int: &EncodingDefinition) -> [RefusalCounter; 3] {
    let id = one_int.encoding_id();
    [
        RefusalCounter {
            encoding_id: id,
            epoch: 1,
            reason: 0,
            count: 100,
        },
        RefusalCounter {
            encoding_id: id,
            epoch: 2,
            reason: 0,
            count: 10,
        },
        RefusalCounter {
            encoding_id: id,
            epoch: 2,
            reason: 1,
            count: 3,
        },
    ]
}

pub fn trailer(counters: &[RefusalCounter]) -> Trailer<'_> {
    Trailer {
        liveness: Liveness {
            tick_age_ns: Some(400_000_000),
            swap_age_ns: Some(31_000_000_000),
        },
        refusals: Refusals {
            reasons: &REASONS,
            counters,
        },
    }
}

pub fn header() -> BatchHeader<'static> {
    BatchHeader {
        stream_id: STREAM,
        sequence: 42,
        seed: SEED,
        base_time_ns: BASE,
        resource: &RESOURCE,
        resource_schema_url: "https://opentelemetry.io/schemas/1.37.0",
        scope: Scope {
            name: "struct.capture",
            version: "0.6.0",
            schema_url: "",
            attributes: &SCOPE_ATTRIBUTES,
        },
    }
}

/// A header with nothing optional in it.
pub fn bare_header() -> BatchHeader<'static> {
    BatchHeader {
        stream_id: STREAM,
        sequence: 1,
        seed: SEED,
        base_time_ns: BASE,
        resource: &[],
        resource_schema_url: "",
        scope: Scope::default(),
    }
}

pub fn baseline(observation_id: &str) -> Binding<'_> {
    Binding {
        observation_id,
        overlay_id: None,
        publication_revision: 104,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    }
}

pub fn overlay<'a>(observation_id: &'a str, overlay_id: &'a str) -> Binding<'a> {
    Binding {
        observation_id,
        overlay_id: Some(overlay_id),
        publication_revision: 7,
        code_function_name: Some("handle"),
        code_file_path: Some("/srv/app/views.py"),
        code_line_number: Some(88),
    }
}

pub const MIXED_FIELDS: [FieldValue<'static>; 4] = [
    FieldValue::Value(Value::Int(-25)),
    FieldValue::Value(Value::Float(0.5)),
    FieldValue::Unusable(FieldState::Redacted),
    FieldValue::Value(Value::Str("cache")),
];
pub const ONE_FIELD: [FieldValue<'static>; 1] = [FieldValue::Unusable(FieldState::InvalidString)];
pub const SPAN_FIELDS: [FieldValue<'static>; 2] = [
    FieldValue::Value(Value::Str("checkout")),
    FieldValue::Unusable(FieldState::Missing),
];
pub const SPAN_SIGNATURE: [ValueType; 2] = [ValueType::String, ValueType::Int];
pub const METRIC_SIGNATURE: [ValueType; 1] = [ValueType::String];
pub const METRIC_ATTRIBUTES: [FieldValue<'static>; 1] = [FieldValue::Value(Value::Str("GET"))];
pub const BUCKETS: [u64; 3] = [1, 0, 2];
pub const LINK_ATTRIBUTES: [Attribute<'static>; 1] =
    [("link.kind", AttributeValue::Scalar(Value::Str("follows")))];

/// The slots `encoder_of_every_kind` adds, in order.
pub struct Slots {
    pub mixed: u64,
    pub one: u64,
    pub span: u64,
    pub metric: u64,
}

/// A batch with three events, one span and four metric points.
pub fn encoder_of_every_kind(
    mixed: &EncodingDefinition,
    one: &EncodingDefinition,
) -> (BatchEncoder, Slots) {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slots = Slots {
        mixed: encoder
            .add_event_definition(mixed, &overlay("obs_mixed", "ovl_9"))
            .unwrap(),
        one: encoder
            .add_event_definition(one, &baseline("obs_one"))
            .unwrap(),
        span: encoder
            .add_entry(
                &EntryDefinition {
                    encoding_id: SPAN_ENCODING,
                    kind: RecordKind::Span,
                    signature: &SPAN_SIGNATURE,
                },
                &baseline("obs_span"),
            )
            .unwrap(),
        metric: encoder
            .add_entry(
                &EntryDefinition {
                    encoding_id: METRIC_ENCODING,
                    kind: RecordKind::MetricPoint,
                    signature: &METRIC_SIGNATURE,
                },
                &baseline("obs_metric"),
            )
            .unwrap(),
    };
    for event in events(&slots) {
        encoder.add_event(&event).unwrap();
    }
    encoder.add_span(&SpanFixture::new(&slots).span()).unwrap();
    for point in metric_points(&slots) {
        encoder.add_metric_point(&point).unwrap();
    }
    (encoder, slots)
}

pub fn events(slots: &Slots) -> [Event<'static>; 3] {
    [
        Event {
            slot: slots.mixed,
            time_unix_nano: BASE + 1_500,
            trace: Some(TraceContext {
                trace_id: TRACE,
                span_id: SPAN_ID,
                flags: 1,
            }),
            enclosing_span_id: Some(ENCLOSING),
            fields: &MIXED_FIELDS,
        },
        Event {
            slot: slots.one,
            time_unix_nano: BASE - 20,
            trace: None,
            enclosing_span_id: None,
            fields: &ONE_FIELD,
        },
        Event {
            slot: slots.one,
            time_unix_nano: BASE,
            trace: Some(TraceContext {
                trace_id: TRACE,
                span_id: [0; 8],
                flags: 0,
            }),
            enclosing_span_id: None,
            fields: &[FieldValue::Value(Value::Int(200))],
        },
    ]
}

pub const LINKS: [Link<'static>; 1] = [Link {
    trace_id: OTHER_TRACE,
    span_id: [3; 8],
    trace_state: "vendor=1",
    flags: 1,
    attributes: &LINK_ATTRIBUTES,
}];

/// The contributions of the batch's one span; [`SpanFixture::span`] borrows them.
pub struct SpanFixture {
    contributions: [Contribution<'static>; 2],
}

impl SpanFixture {
    pub fn new(slots: &Slots) -> Self {
        Self {
            contributions: [Completion::Ended, Completion::Stopped].map(|completion| {
                Contribution {
                    slot: slots.span,
                    completion,
                    fields: &SPAN_FIELDS,
                }
            }),
        }
    }

    pub fn span(&self) -> Span<'_> {
        Span {
            trace_id: OTHER_TRACE,
            span_id: [0x5a; 8],
            parent_span_id: Some(SPAN_ID),
            flags: 1,
            trace_state: "",
            start_unix_nano: BASE + 10,
            duration_ns: 3_600_000_000_000,
            status_code: StatusCode::Error,
            status_message: "timeout",
            completion: Completion::Expired,
            links: &LINKS,
            contributions: &self.contributions,
        }
    }
}

pub fn metric_points(slots: &Slots) -> [MetricPoint<'static>; 4] {
    let point = |aggregate| MetricPoint {
        slot: slots.metric,
        attributes: &METRIC_ATTRIBUTES,
        time_unix_nano: BASE + 60_000_000_000,
        start_time_unix_nano: BASE,
        flags: 0,
        new_series: false,
        overflow: false,
        aggregate,
    };
    [
        MetricPoint {
            new_series: true,
            ..point(Aggregate::IntSum(i64::MAX))
        },
        // Finite measurements can add up to infinity; the aggregate carries it.
        point(Aggregate::FloatSum(f64::INFINITY)),
        point(Aggregate::FloatGauge(-0.25)),
        point(Aggregate::ExponentialHistogram(ExponentialHistogram {
            count: 4,
            sum: f64::NAN,
            min: Some(0.5),
            max: None,
            zero_count: 1,
            scale: 3,
            positive: Buckets {
                offset: -2,
                counts: &BUCKETS,
            },
            negative: Buckets::default(),
        })),
    ]
}

/// Decode every event of a batch and rebuild them with no cap worth mentioning.
pub fn rebuild_events<'a>(
    batch: &Batch<'a>,
    known: &[Arc<EncodingDefinition>],
    max_bytes: usize,
) -> Vec<ExportLogsServiceRequest> {
    let decoded: Vec<(usize, DecodedEvent<'a>)> = batch
        .records
        .iter()
        .filter(|record| record.kind == RecordKind::Event)
        .map(|record| (record.position, decode_event(batch, record.body).unwrap()))
        .collect();
    let mut definitions = Vec::new();
    for (_, event) in &decoded {
        let entry = &batch.entries[event.slot as usize];
        let definition = known
            .iter()
            .find(|definition| definition.encoding_id() == entry.encoding_id)
            .unwrap();
        check_signature(entry, definition).unwrap();
        definitions.push((entry, definition.as_ref()));
    }
    let inputs: Vec<LogInput<'_, 'a>> = decoded
        .iter()
        .zip(&definitions)
        .map(|((position, event), (entry, definition))| LogInput {
            position: *position,
            event,
            entry,
            definition,
        })
        .collect();
    let plan = plan_logs(&batch.header, &inputs, max_bytes).unwrap();
    assert_eq!(plan.too_large().count(), 0);
    (0..plan.request_count())
        .map(|index| {
            let bytes = write_logs(&batch.header, &inputs, &plan, index).unwrap();
            assert_eq!(Some(bytes.len()), plan.request_len(index));
            assert!(bytes.len() <= max_bytes);
            let request = ExportLogsServiceRequest::decode(bytes.as_slice()).unwrap();
            // The hand-written protobuf is byte for byte what prost writes.
            assert_eq!(request.encode_to_vec(), bytes);
            request
        })
        .collect()
}

pub fn span_definition(text: &str) -> SpanDefinition {
    SpanDefinition::from_json(text.as_bytes()).unwrap()
}

pub fn binding<'a>(
    observation_id: &'a str,
    overlay_id: Option<&'a str>,
    revision: u64,
    code: Option<(&'a str, &'a str, u64)>,
) -> Binding<'a> {
    Binding {
        observation_id,
        overlay_id,
        publication_revision: revision,
        code_function_name: code.map(|(function, _, _)| function),
        code_file_path: code.map(|(_, file, _)| file),
        code_line_number: code.map(|(_, _, line)| line),
    }
}

/// Decode every span of a batch, check it against `known`, and rebuild them all.
pub fn rebuild(
    batch: &Batch<'_>,
    known: &[&SpanDefinition],
    max_bytes: usize,
) -> Vec<ExportTraceServiceRequest> {
    let spans: Vec<DecodedSpan<'_>> = batch
        .records
        .iter()
        .filter(|record| record.kind == RecordKind::Span)
        .map(|record| decode_span(batch, record.body).unwrap())
        .collect();
    let contributions: Vec<Vec<_>> = spans
        .iter()
        .map(|span| {
            span.contributions
                .iter()
                .map(|contribution| {
                    let entry = &batch.entries[contribution.slot as usize];
                    let definition = *known
                        .iter()
                        .find(|definition| definition.encoding_id() == entry.encoding_id)
                        .unwrap();
                    check_span_signature(entry, definition).unwrap();
                    (entry, definition)
                })
                .collect()
        })
        .collect();
    for (span, contributions) in spans.iter().zip(&contributions) {
        let definitions: Vec<_> = contributions.iter().map(|(_, d)| *d).collect();
        check_span(span, &definitions).unwrap();
    }
    let inputs: Vec<TraceInput<'_, '_>> = spans
        .iter()
        .zip(&contributions)
        .map(|(span, contributions)| TraceInput {
            span,
            contributions,
        })
        .collect();
    let plan = plan_traces(&batch.header, &inputs, max_bytes).unwrap();
    assert_eq!(
        plan,
        plan_traces(&batch.header, &inputs, max_bytes).unwrap()
    );
    assert_eq!(plan.too_large().count(), 0);
    (0..plan.request_count())
        .map(|index| {
            let bytes = write_traces(&batch.header, &inputs, &plan, index).unwrap();
            assert_eq!(Some(bytes.len()), plan.request_len(index));
            assert!(bytes.len() <= max_bytes);
            let request = ExportTraceServiceRequest::decode(bytes.as_slice()).unwrap();
            // The hand-written protobuf is byte for byte what prost writes.
            assert_eq!(request.encode_to_vec(), bytes);
            request
        })
        .collect()
}

pub fn spans(requests: &[ExportTraceServiceRequest]) -> Vec<&OtlpSpan> {
    requests
        .iter()
        .flat_map(|request| &request.resource_spans)
        .flat_map(|resource| &resource.scope_spans)
        .flat_map(|scope| &scope.spans)
        .collect()
}
