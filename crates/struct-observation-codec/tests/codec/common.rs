//! Shared by the integration tests: definitions, a lookup, and decoding with the real OTLP types.

use std::collections::BTreeMap;
use std::sync::Arc;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use prost::Message;
use struct_observation_codec::{
    decode_to_otlp, BatchEncoder, BatchHeader, Binding, DecodeError, EncodingDefinition, Value,
    MAX_OTLP_BYTES,
};

pub const MIXED: &str = r#"{"version":1,"kind":"event","definition_id":"def_mixed","output_id":"out_mixed","event_name":"query.count.result","severity":"WARN","fields":[{"name":"query.limit","type":"int"},{"name":"query.elapsed_s","type":"float"},{"name":"query.complete","type":"bool"},{"name":"query.source","type":"string"}],"static":[{"name":"query.region","type":"string","value":"São Paulo 東京"},{"name":"query.shard","type":"int","value":-3},{"name":"query.ratio","type":"float","value":0.25},{"name":"query.cached","type":"bool","value":false}]}"#;
pub const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;

pub const STREAM: [u8; 16] = [7; 16];
pub const SEED: [u8; 16] = [9; 16];
pub const BASE: u64 = 1_800_000_000_000_000_000;

pub fn definition(json: &str) -> Arc<EncodingDefinition> {
    Arc::new(EncodingDefinition::from_json(json.as_bytes()).unwrap())
}

pub fn header<'a>(resource: &'a [(&'a str, Value<'a>)]) -> BatchHeader<'a> {
    BatchHeader {
        stream_id: STREAM,
        sequence: 42,
        seed: SEED,
        base_time_ns: BASE,
        resource,
        schema_url: "https://opentelemetry.io/schemas/1.37.0",
    }
}

pub fn encoder() -> BatchEncoder {
    BatchEncoder::new(
        &header(&[("service.name", Value::Str("acme-api"))]),
        MAX_OTLP_BYTES,
    )
    .unwrap()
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

/// A lookup over a fixed set of definitions, as ingest's cache would be.
pub fn lookup(
    known: &[Arc<EncodingDefinition>],
) -> impl Fn(&[u8; 32]) -> Option<Arc<EncodingDefinition>> + '_ {
    move |id| known.iter().find(|d| d.encoding_id() == *id).cloned()
}

pub fn try_decode(
    batch: &[u8],
    known: &[Arc<EncodingDefinition>],
) -> Result<ExportLogsServiceRequest, DecodeError> {
    let decoded = decode_to_otlp(batch, MAX_OTLP_BYTES, lookup(known))?;
    let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice())
        .expect("the decoder's output is a valid ExportLogsServiceRequest");
    // The hand-written protobuf is byte for byte what prost writes for the same message.
    assert_eq!(request.encode_to_vec(), decoded.otlp);
    assert_eq!(decoded.record_count, records(&request).len());
    Ok(request)
}

/// Finish a batch and decode it, checking the encoder predicted the decoded size exactly.
pub fn round_trip(
    encoder: BatchEncoder,
    known: &[Arc<EncodingDefinition>],
) -> ExportLogsServiceRequest {
    let predicted = encoder.otlp_len();
    let request = try_decode(&encoder.finish().unwrap(), known).unwrap();
    assert_eq!(request.encoded_len(), predicted);
    request
}

pub fn records(request: &ExportLogsServiceRequest) -> &[LogRecord] {
    let [resource_logs] = request.resource_logs.as_slice() else {
        panic!("one resource")
    };
    let [scope_logs] = resource_logs.scope_logs.as_slice() else {
        panic!("one scope")
    };
    assert_eq!(scope_logs.scope.as_ref().unwrap().name, "struct.capture");
    &scope_logs.log_records
}

pub fn attributes(record: &LogRecord) -> BTreeMap<&str, &any_value::Value> {
    let map: BTreeMap<_, _> = record
        .attributes
        .iter()
        .map(|a| {
            (
                a.key.as_str(),
                a.value.as_ref().unwrap().value.as_ref().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        map.len(),
        record.attributes.len(),
        "no repeated attribute key"
    );
    map
}

pub fn text<'a>(record: &'a LogRecord, key: &str) -> &'a str {
    match attributes(record).get(key) {
        Some(any_value::Value::StringValue(text)) => text,
        other => panic!("{key} is {other:?}"),
    }
}

pub fn key_value(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    }
}

pub fn string(key: &str, value: &str) -> KeyValue {
    key_value(key, any_value::Value::StringValue(value.into()))
}

pub fn int(key: &str, value: i64) -> KeyValue {
    key_value(key, any_value::Value::IntValue(value))
}

/// An event of 16 nullable string fields whose `struct.capture.field_states` JSON, with every
/// field null, is exactly `json_bytes` long: `{"<name>":"null",...}` with no spaces.
pub fn wide_null_definition(json_bytes: usize) -> Arc<EncodingDefinition> {
    let names = json_bytes - (16 * 10 + 1);
    let fields: Vec<String> = (0..16)
        .map(|index| {
            let length = names / 16 + usize::from(index < names % 16);
            let name = format!("f{index:02}.{}", "a".repeat(length - 4));
            format!(r#"{{"name":"{name}","type":"string"}}"#)
        })
        .collect();
    definition(&format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_wide","output_id":"out_wide","event_name":"wide","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    ))
}
