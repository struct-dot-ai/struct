use std::path::{Path, PathBuf};
use std::sync::Arc;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use prost::Message;
use struct_observation_codec::format2::{
    decode_event, health, parse, preview, Attribute, AttributeValue, BatchEncoder, BatchHeader,
    EntryDefinition, Event, RecordKind, Scope, Trailer,
};
use struct_observation_codec::{
    EncodingDefinition, FieldState, FieldValue, Value, ValueType, MAX_OTLP_BYTES,
};

use crate::common::{bare_header, baseline, header, rebuild_events, BASE, SEED, STREAM};

#[test]
fn event_field_states_have_stable_wire_bytes() {
    let fields = [
        FieldValue::Value(Value::Str("a")),
        FieldValue::Unusable(FieldState::Missing),
        FieldValue::Unusable(FieldState::Null),
        FieldValue::Unusable(FieldState::TypeMismatch),
        FieldValue::Unusable(FieldState::BlockedRead),
        FieldValue::Unusable(FieldState::LimitExceeded),
        FieldValue::Unusable(FieldState::Redacted),
        FieldValue::Unusable(FieldState::InvalidString),
        FieldValue::Truncated("b"),
    ];
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_entry(
            &EntryDefinition {
                encoding_id: [1; 32],
                kind: RecordKind::Event,
                signature: &[ValueType::String; 9],
            },
            &baseline("event"),
        )
        .unwrap();
    encoder
        .add_event(&Event {
            slot,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &fields,
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    assert_eq!(batch.records.len(), 1);
    let record = &batch.records[0];
    assert_eq!(record.kind, RecordKind::Event);
    assert_eq!(
        record.body,
        &[0, 0, 0, 0, 0, 1, b'a', 1, 2, 3, 4, 5, 6, 7, 8, 1, b'b']
    );
    let event = decode_event(&batch, record.body).unwrap();
    assert_eq!(event.fields, fields);
}

/// A JSON value written as Python's `json.dumps(value, indent=2, ensure_ascii=False)` writes it,
/// keys in the order given, so the shared vectors read the same whichever side writes them.
enum Json {
    Null,
    Bool(bool),
    Int(i128),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(&'static str, Json)>),
}

impl Json {
    fn str(text: &str) -> Self {
        Self::Str(text.to_string())
    }

    fn write(&self, out: &mut String, indent: usize) {
        let pad = |out: &mut String, depth: usize| out.extend(std::iter::repeat_n(' ', depth));
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Json::Int(value) => out.push_str(&value.to_string()),
            Json::Str(text) => quote(out, text),
            Json::Array(items) if items.is_empty() => out.push_str("[]"),
            Json::Object(members) if members.is_empty() => out.push_str("{}"),
            Json::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    out.push_str(if index == 0 { "\n" } else { ",\n" });
                    pad(out, indent + 2);
                    item.write(out, indent + 2);
                }
                out.push('\n');
                pad(out, indent);
                out.push(']');
            }
            Json::Object(members) => {
                out.push('{');
                for (index, (key, value)) in members.iter().enumerate() {
                    out.push_str(if index == 0 { "\n" } else { ",\n" });
                    pad(out, indent + 2);
                    quote(out, key);
                    out.push_str(": ");
                    value.write(out, indent + 2);
                }
                out.push('\n');
                pad(out, indent);
                out.push('}');
            }
        }
    }

    fn text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }
}

fn quote(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn type_name(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::Int => "int",
        ValueType::Float => "float",
        ValueType::Bool => "bool",
        ValueType::String => "string",
    }
}

fn scalar(value: &Value<'_>) -> Json {
    match value {
        Value::Int(number) => Json::Object(vec![("int", Json::Int((*number).into()))]),
        Value::Bool(flag) => Json::Object(vec![("bool", Json::Bool(*flag))]),
        Value::Str(text) => Json::Object(vec![("string", Json::str(text))]),
        Value::Float(_) => unreachable!("no built-in vector carries a float"),
    }
}

fn field(value: &FieldValue<'_>) -> Json {
    match value {
        FieldValue::Value(value) => scalar(value),
        FieldValue::Unusable(state) => Json::Object(vec![("state", Json::str(state.as_str()))]),
        FieldValue::Truncated(start) => Json::Object(vec![("truncated", Json::str(start))]),
    }
}

fn attributes(attributes: &[Attribute<'_>]) -> Json {
    Json::Array(
        attributes
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    AttributeValue::Scalar(value) => scalar(value),
                    AttributeValue::Array { element, values } => Json::Object(vec![
                        ("array_of", Json::str(type_name(*element))),
                        ("values", Json::Array(values.iter().map(scalar).collect())),
                    ]),
                };
                Json::Object(vec![("name", Json::str(name)), ("value", value)])
            })
            .collect(),
    )
}

/// One event record of a built-in vector: its definition's index, time and fields.
type BuiltinRecord<'a> = (usize, u64, Vec<FieldValue<'a>>);

/// A vector of event records under the codec's built-in definitions, written by the codec: the
/// batch the encoder makes, what it reads back as and the OTLP logs requests it rebuilds to. No
/// liveness ages or refusal counts.
fn builtin_vector(
    description: &str,
    builtins: &[(&'static str, &'static EncodingDefinition)],
    header: &BatchHeader<'_>,
    records: &[BuiltinRecord<'_>],
) -> (Json, Vec<ExportLogsServiceRequest>) {
    let mut encoder = BatchEncoder::new(header).unwrap();
    let slots: Vec<u64> = builtins
        .iter()
        .map(|(_, definition)| {
            encoder
                .add_event_definition(definition, &health::BINDING)
                .unwrap()
        })
        .collect();
    for (definition, time_unix_nano, fields) in records {
        encoder
            .add_event(&Event {
                slot: slots[*definition],
                time_unix_nano: *time_unix_nano,
                trace: None,
                enclosing_span_id: None,
                fields,
            })
            .unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    // What the batch reads back as is what went in.
    assert_eq!(batch.records.len(), records.len());
    for (frame, (definition, time_unix_nano, fields)) in batch.records.iter().zip(records) {
        let event = decode_event(&batch, frame.body).unwrap();
        assert_eq!(event.slot, slots[*definition]);
        assert_eq!(event.time_unix_nano, *time_unix_nano);
        assert_eq!(&event.fields, fields);
    }
    let known: Vec<_> = builtins
        .iter()
        .map(|(_, definition)| Arc::new((*definition).clone()))
        .collect();
    let requests = rebuild_events(&batch, &known, MAX_OTLP_BYTES);
    let null = || Json::Null;
    let vector = Json::Object(vec![
        ("description", Json::str(description)),
        ("definitions", Json::Array(Vec::new())),
        (
            "builtin_definitions",
            Json::Array(
                builtins
                    .iter()
                    .map(|(name, definition)| {
                        Json::Object(vec![
                            ("name", Json::str(name)),
                            (
                                "canonical",
                                Json::str(
                                    std::str::from_utf8(definition.canonical_bytes()).unwrap(),
                                ),
                            ),
                            ("encoding_id", Json::Str(definition.encoding_id_hex())),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("batch_hex", Json::Str(hex(&bytes))),
        (
            "header",
            Json::Object(vec![
                ("stream_id", Json::Str(hex(&header.stream_id))),
                ("sequence", Json::Int(header.sequence.into())),
                ("seed", Json::Str(hex(&header.seed))),
                ("base_time_ns", Json::Int(header.base_time_ns.into())),
                ("tick_age_ns", null()),
                ("swap_age_ns", null()),
                ("resource", attributes(header.resource)),
                ("resource_schema_url", Json::str(header.resource_schema_url)),
                (
                    "scope",
                    Json::Object(vec![
                        ("name", Json::str(header.scope.name)),
                        ("version", Json::str(header.scope.version)),
                        ("schema_url", Json::str(header.scope.schema_url)),
                        ("attributes", attributes(header.scope.attributes)),
                    ]),
                ),
                ("refusal_reasons", Json::Array(Vec::new())),
                ("refusal_counters", Json::Array(Vec::new())),
            ]),
        ),
        (
            "entries",
            Json::Array(
                builtins
                    .iter()
                    .map(|(_, definition)| {
                        let signature = definition
                            .fields()
                            .iter()
                            .map(|(_, value_type)| Json::str(type_name(*value_type)))
                            .collect();
                        Json::Object(vec![
                            ("encoding_id", Json::Str(definition.encoding_id_hex())),
                            ("kind", Json::str("event")),
                            ("signature", Json::Array(signature)),
                            ("observation_id", Json::str(health::BINDING.observation_id)),
                            ("overlay_id", null()),
                            (
                                "publication_revision",
                                Json::Int(health::BINDING.publication_revision.into()),
                            ),
                            ("code_function_name", null()),
                            ("code_file_path", null()),
                            ("code_line_number", null()),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("traces", Json::Array(Vec::new())),
        (
            "records",
            Json::Array(
                records
                    .iter()
                    .map(|(definition, time_unix_nano, fields)| {
                        Json::Object(vec![
                            ("kind", Json::str("event")),
                            ("slot", Json::Int(slots[*definition].into())),
                            ("time_unix_nano", Json::Int((*time_unix_nano).into())),
                            ("trace", null()),
                            ("enclosing_span_id", null()),
                            ("fields", Json::Array(fields.iter().map(field).collect())),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "otlp_logs_requests_hex",
            Json::Array(
                requests
                    .iter()
                    .map(|request| Json::Str(hex(&request.encode_to_vec())))
                    .collect(),
            ),
        ),
    ]);
    (vector, requests)
}

fn otlp_value(value: &AnyValue) -> Json {
    match value.value.as_ref().unwrap() {
        Any::StringValue(text) => Json::Object(vec![("stringValue", Json::str(text))]),
        // OTLP/JSON writes a 64-bit integer as a string.
        Any::IntValue(number) => Json::Object(vec![("intValue", Json::Str(number.to_string()))]),
        Any::BoolValue(flag) => Json::Object(vec![("boolValue", Json::Bool(*flag))]),
        other => unreachable!("no receipt attribute is {other:?}"),
    }
}

fn otlp_attributes(attributes: &[KeyValue]) -> Json {
    Json::Array(
        attributes
            .iter()
            .map(|item| {
                Json::Object(vec![
                    ("key", Json::str(&item.key)),
                    ("value", otlp_value(item.value.as_ref().unwrap())),
                ])
            })
            .collect(),
    )
}

/// A rebuilt logs request as OTLP/JSON, as an SDK's OTel logs path sends the same records.
fn otlp_json(request: &ExportLogsServiceRequest) -> Json {
    let resource_logs = request
        .resource_logs
        .iter()
        .map(|resource| {
            let scope_logs = resource
                .scope_logs
                .iter()
                .map(|scope| {
                    let name = &scope.scope.as_ref().unwrap().name;
                    let records = scope
                        .log_records
                        .iter()
                        .map(|log| {
                            Json::Object(vec![
                                ("timeUnixNano", Json::Str(log.time_unix_nano.to_string())),
                                (
                                    "observedTimeUnixNano",
                                    Json::Str(log.observed_time_unix_nano.to_string()),
                                ),
                                ("severityNumber", Json::Int(log.severity_number.into())),
                                ("severityText", Json::str(&log.severity_text)),
                                ("eventName", Json::str(&log.event_name)),
                                ("attributes", otlp_attributes(&log.attributes)),
                            ])
                        })
                        .collect();
                    Json::Object(vec![
                        ("scope", Json::Object(vec![("name", Json::str(name))])),
                        ("logRecords", Json::Array(records)),
                    ])
                })
                .collect();
            let resource_attributes = &resource.resource.as_ref().unwrap().attributes;
            Json::Object(vec![
                (
                    "resource",
                    Json::Object(vec![("attributes", otlp_attributes(resource_attributes))]),
                ),
                ("scopeLogs", Json::Array(scope_logs)),
            ])
        })
        .collect();
    Json::Object(vec![("resourceLogs", Json::Array(resource_logs))])
}

/// Compare `text` with the shared file, or, with `STRUCT_WRITE_VECTORS` set, write it there.
fn check_or_write(path: &Path, text: &str) {
    if std::env::var_os("STRUCT_WRITE_VECTORS").is_some() {
        std::fs::write(path, text).unwrap();
    }
    let stored = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        stored == text,
        "{} differs from what the codec writes; run with STRUCT_WRITE_VECTORS=1 to rewrite it",
        path.display()
    );
}

fn shared(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/sil")
        .join(path)
}

/// The health vector, as the codec writes it today. Nothing about health may change it.
#[test]
fn the_health_vector_is_what_the_codec_writes() {
    let header = BatchHeader {
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
        ..header()
    };
    let text = |text| FieldValue::Value(Value::Str(text));
    let int = |value| FieldValue::Value(Value::Int(value));
    let condition = |id, key, reason, code, sequence, overflow| {
        vec![
            text(id),
            text(key),
            text(reason),
            text(code),
            int(sequence),
            int(overflow),
        ]
    };
    let records = [
        (
            0,
            BASE,
            condition(
                "obs_checkout",
                "bind:obs_checkout",
                "incompatible",
                "parameter_not_found",
                12,
                0,
            ),
        ),
        (
            1,
            BASE + 1,
            vec![text("bind:obs_checkout"), int(12), text("obs_checkout")],
        ),
        (
            0,
            BASE + 2,
            condition(
                "",
                "configuration",
                "configuration_forbidden",
                "http_403",
                13,
                2,
            ),
        ),
        (
            0,
            BASE + 3,
            condition("obs_checkout", "bind:obs_checkout", "recovered", "", 14, 0),
        ),
        (
            0,
            BASE + 4,
            condition("obs_report", "bind:obs_report", "stopped", "", 15, 0),
        ),
    ];
    let (vector, _) = builtin_vector(
        "Observation health under the two built-in definitions, which every receiver knows without a lookup: a condition of one Observation and its representative ID, a condition of the process (no Observation ID) with an overflow count, a recovery and a stop. Rebuilt, each record carries the batch's stream ID and no binding attributes; a condition is WARN unless its reason is recovered, stopped or expired.",
        &[
            ("condition", health::condition()),
            ("representative_id", health::representative_id()),
        ],
        &header,
        &records,
    );
    check_or_write(&shared("wire/format2/health.json"), &vector.text());
}

/// The pod's resource in the preview receipt examples.
const RECEIPT_RESOURCE: [Attribute<'static>; 3] = [
    (
        "service.name",
        AttributeValue::Scalar(Value::Str("acme-api")),
    ),
    (
        "deployment.environment.name",
        AttributeValue::Scalar(Value::Str("production")),
    ),
    (
        "service.instance.id",
        AttributeValue::Scalar(Value::Str("pod-c")),
    ),
];

/// The collection cut the receipts were made from, in Unix milliseconds.
const RECEIPT_CUT_MS: i64 = 1_797_076_980_000;

/// Preview ID, state, reason, code, then covered from, matches, hook calls, unavailable
/// Observations and receipt sequence, and final. Every receipt has configuration revision 41 and
/// covers to the cut.
type Receipt = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    [i64; 5],
    bool,
);

#[rustfmt::skip]
const RECEIPTS: [Receipt; 3] = [
    ("preview-dft_9-1", "counting", "", "", [1_797_076_804_000, 0, 25, 0, 3], false),
    ("preview-dft_12-1", "unavailable", "incompatible", "parameter_not_found", [1_797_076_805_000, 0, 0, 1, 3], false),
    ("preview-dft_8-1", "removed", "ended", "", [1_797_076_500_000, 100, 140, 0, 9], true),
];

fn receipt_records() -> Vec<BuiltinRecord<'static>> {
    let time_unix_nano = u64::try_from(RECEIPT_CUT_MS).unwrap() * 1_000_000;
    let text = |text| FieldValue::Value(Value::Str(text));
    let int = |value| FieldValue::Value(Value::Int(value));
    RECEIPTS
        .iter()
        .map(|&(preview, state, reason, code, counts, last)| {
            let [from, matches, calls, unavailable, sequence] = counts.map(int);
            let fields = vec![
                text(preview),
                int(41),
                text(state),
                text(reason),
                text(code),
                from,
                int(RECEIPT_CUT_MS),
                matches,
                calls,
                unavailable,
                sequence,
                FieldValue::Value(Value::Bool(last)),
            ];
            (0, time_unix_nano, fields)
        })
        .collect()
}

/// The preview coverage receipts, as the codec writes them: their batch, what it reads back as
/// and the OTLP logs it rebuilds to.
#[test]
fn the_preview_receipt_vector_is_what_the_codec_writes() {
    let header = BatchHeader {
        stream_id: STREAM,
        sequence: 7,
        seed: SEED,
        base_time_ns: u64::try_from(RECEIPT_CUT_MS).unwrap() * 1_000_000,
        resource: &RECEIPT_RESOURCE,
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let (vector, requests) = builtin_vector(
        "Preview coverage receipts under the built-in receipt definition, which every receiver knows without a lookup. One process stream sends a receipt for each of three previews at the same collection cut: one counting (installed, its code reached 25 times and matched none yet), one unavailable (it could not be installed: incompatible, parameter_not_found) and the final receipt of a preview that left the configuration (removed, ended, 100 matches). Rebuilt, each record carries the batch's stream ID and no binding attributes, and is INFO. A resent batch is the same bytes, so it repeats the same receipts: the same stream ID, preview ID and receipt sequence.",
        &[("receipt", preview::receipt())],
        &header,
        &receipt_records(),
    );
    check_or_write(&shared("wire/format2/preview-receipt.json"), &vector.text());
    check_or_write(
        &shared("health/preview-receipt.otlp.json"),
        &otlp_json(&requests[0]).text(),
    );
    let logs: Vec<_> = requests
        .iter()
        .flat_map(|request| &request.resource_logs)
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
        .collect();
    assert_eq!(logs.len(), 3);
    let stream = hex(&STREAM);
    for log in &logs {
        assert_eq!(log.event_name, preview::RECEIPT_EVENT_NAME);
        assert_eq!(
            (log.severity_number, log.severity_text.as_str()),
            (9, "INFO")
        );
        let names: Vec<_> = log
            .attributes
            .iter()
            .map(|item| item.key.as_str())
            .collect();
        let mut expected: Vec<_> = preview::receipt()
            .fields()
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        expected.extend([health::STREAM_ID, "log.record.uid"]);
        assert_eq!(names, expected);
        assert_eq!(
            log.attributes[12].value.as_ref().unwrap().value,
            Some(Any::StringValue(stream.clone()))
        );
    }
    assert_eq!(
        logs[2].attributes[11].value.as_ref().unwrap().value,
        Some(Any::BoolValue(true))
    );
    assert_eq!(
        logs[2].attributes[7].value.as_ref().unwrap().value,
        Some(Any::IntValue(100))
    );
}
