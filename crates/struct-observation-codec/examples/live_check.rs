//! A standalone run of the built codec: encode a batch, decode it, read the result with the real
//! OTLP types, then show each refusal. `cargo run --example live_check`.

use std::sync::Arc;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use prost::Message;
use struct_observation_codec::{
    decode_to_otlp, BatchEncoder, BatchHeader, Binding, DecodeError, EncodingDefinition,
    FieldState, FieldValue, TraceContext, Value, MAX_FIELD_STATES_BYTES, MAX_OTLP_BYTES,
};

const DEFINITION: &str = r#"{"version":1,"kind":"event","definition_id":"def_checkout","output_id":"out_checkout","event_name":"checkout.completed","severity":"WARN","fields":[{"name":"status","type":"int"},{"name":"elapsed_s","type":"float"},{"name":"cached","type":"bool"},{"name":"region","type":"string"}],"static":[{"name":"tier","type":"string","value":"gold"}]}"#;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let definition =
        Arc::new(EncodingDefinition::from_json(DEFINITION.as_bytes()).map_err(|e| e.0)?);
    println!("encoding id: {}", definition.encoding_id_hex());
    let header = BatchHeader {
        stream_id: [1; 16],
        sequence: 7,
        seed: [2; 16],
        base_time_ns: 1_800_000_000_000_000_000,
        resource: &[("service.name", Value::Str("acme-api"))],
        schema_url: "",
    };
    let mut batch = BatchEncoder::new(&header, MAX_OTLP_BYTES).map_err(|e| format!("{e:?}"))?;
    let baseline = Binding {
        observation_id: "obs_checkout",
        overlay_id: None,
        publication_revision: 104,
        code_function_name: Some("acme.checkout.run"),
        code_file_path: Some("/app/acme/checkout.py"),
        code_line_number: Some(80),
    };
    let overlay = Binding {
        overlay_id: Some("ovl_debug"),
        publication_revision: 105,
        ..baseline
    };
    let first = batch
        .add_definition(&definition, &baseline)
        .map_err(|e| format!("{e:?}"))?;
    let second = batch
        .add_definition(&definition, &overlay)
        .map_err(|e| format!("{e:?}"))?;
    let trace = TraceContext {
        trace_id: [3; 16],
        span_id: [4; 8],
        flags: 1,
    };
    let captured = [
        FieldValue::Value(Value::Int(503)),
        FieldValue::Value(Value::Float(0.25)),
        FieldValue::Value(Value::Bool(true)),
        FieldValue::Value(Value::Str("São Paulo")),
    ];
    let absent = [
        FieldValue::Unusable(FieldState::Missing),
        FieldValue::Unusable(FieldState::Null),
        FieldValue::Unusable(FieldState::TypeMismatch),
        FieldValue::Unusable(FieldState::LimitExceeded),
    ];
    batch
        .add_record(first, header.base_time_ns + 5, Some(&trace), &captured)
        .map_err(|e| format!("{e:?}"))?;
    batch
        .add_record(second, header.base_time_ns + 9, None, &absent)
        .map_err(|e| format!("{e:?}"))?;
    let predicted = batch.otlp_len();
    let bytes = batch.finish().map_err(|e| format!("{e:?}"))?;
    println!("compact batch: {} bytes for 2 records", bytes.len());

    let known = definition.clone();
    let lookup = |id: &[u8; 32]| (*id == known.encoding_id()).then(|| known.clone());
    let decoded = decode_to_otlp(&bytes, MAX_OTLP_BYTES, lookup).map_err(|e| format!("{e:?}"))?;
    println!(
        "rebuilt OTLP: {} bytes (encoder predicted {predicted})",
        decoded.otlp.len()
    );
    // Independent interpretation: the generated OTLP types, not this crate's writer.
    let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice())?;
    assert_eq!(
        request.encode_to_vec(),
        decoded.otlp,
        "prost re-encodes the same bytes"
    );
    for record in &request.resource_logs[0].scope_logs[0].log_records {
        println!(
            "record {} {} trace={}",
            record.event_name,
            record.severity_text,
            !record.trace_id.is_empty()
        );
        for attribute in &record.attributes {
            let value = match attribute.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(Any::StringValue(v)) => v.clone(),
                Some(Any::IntValue(v)) => v.to_string(),
                Some(Any::DoubleValue(v)) => v.to_string(),
                Some(Any::BoolValue(v)) => v.to_string(),
                _ => "?".into(),
            };
            println!("  {} = {value}", attribute.key);
        }
    }

    println!("refusals:");
    let none = |_: &[u8; 32]| None;
    println!(
        "  unknown definition -> {:?}",
        decode_to_otlp(&bytes, MAX_OTLP_BYTES, none)
            .map(|d| d.record_count)
            .map_err(describe)
    );
    println!(
        "  truncated by one byte -> {:?}",
        decode_to_otlp(&bytes[..bytes.len() - 1], MAX_OTLP_BYTES, lookup)
            .map(|d| d.record_count)
            .map_err(describe)
    );
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 0xff;
    println!(
        "  bad magic -> {:?}",
        decode_to_otlp(&corrupt, MAX_OTLP_BYTES, lookup)
            .map(|d| d.record_count)
            .map_err(describe)
    );
    println!(
        "  output cap of 64 bytes -> {:?}",
        decode_to_otlp(&bytes, 64, lookup)
            .map(|d| d.record_count)
            .map_err(describe)
    );
    let mut small = BatchEncoder::new(&header, 1_500).map_err(|e| format!("{e:?}"))?;
    let slot = small
        .add_definition(&definition, &baseline)
        .map_err(|e| format!("{e:?}"))?;
    let mut admitted = 0;
    while small
        .add_record(slot, header.base_time_ns, None, &captured)
        .is_ok()
    {
        admitted += 1;
    }
    println!("  encoder with a 1,500-byte cap admitted {admitted} record(s), then refused; encoder predicts {} OTLP bytes", small.otlp_len());

    println!(
        "field-state metadata bound ({MAX_FIELD_STATES_BYTES} bytes, today's output path's limit):"
    );
    let nulls = [FieldValue::Unusable(FieldState::Null); 16];
    for size in [MAX_FIELD_STATES_BYTES, MAX_FIELD_STATES_BYTES + 1] {
        let wide = wide_null_definition(size)?;
        let known = |id: &[u8; 32]| (*id == wide.encoding_id()).then(|| wide.clone());
        let mut encoder =
            BatchEncoder::new(&header, MAX_OTLP_BYTES).map_err(|e| format!("{e:?}"))?;
        let slot = encoder
            .add_definition(&wide, &baseline)
            .map_err(|e| format!("{e:?}"))?;
        let before = (encoder.record_count(), encoder.otlp_len());
        let added = encoder.add_record(slot, header.base_time_ns, None, &nulls);
        let after = (encoder.record_count(), encoder.otlp_len());
        // The same record written by hand, as a sender that skipped the encoder's check would.
        let by_hand = hand_written(&wide);
        let decoded = decode_to_otlp(&by_hand, MAX_OTLP_BYTES, known)
            .map(|d| d.record_count)
            .map_err(describe);
        println!("  {size} bytes: encoder -> {added:?}, (records, predicted OTLP bytes) {before:?} -> {after:?}; decoder -> {decoded:?}");
        if added.is_ok() {
            let request = ExportLogsServiceRequest::decode(
                decode_to_otlp(
                    &encoder.finish().map_err(|e| format!("{e:?}"))?,
                    MAX_OTLP_BYTES,
                    known,
                )
                .map_err(describe)?
                .otlp
                .as_slice(),
            )?;
            let record = &request.resource_logs[0].scope_logs[0].log_records[0];
            let states = record
                .attributes
                .iter()
                .find(|a| a.key == "struct.capture.field_states")
                .and_then(|a| a.value.as_ref()?.value.as_ref());
            if let Some(Any::StringValue(json)) = states {
                println!(
                    "    decoded struct.capture.field_states is {} bytes",
                    json.len()
                );
            }
        }
    }
    Ok(())
}

/// An event of 16 string fields whose field-states JSON, with every field null, is exactly
/// `json_bytes` long.
fn wide_null_definition(
    json_bytes: usize,
) -> Result<Arc<EncodingDefinition>, Box<dyn std::error::Error>> {
    let names = json_bytes - (16 * 10 + 1);
    let fields: Vec<String> = (0..16)
        .map(|index| {
            let length = names / 16 + usize::from(index < names % 16);
            let name = format!("f{index:02}.{}", "a".repeat(length - 4));
            format!(r#"{{"name":"{name}","type":"string"}}"#)
        })
        .collect();
    let json = format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_wide","output_id":"out_wide","event_name":"wide","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    );
    Ok(Arc::new(
        EncodingDefinition::from_json(json.as_bytes()).map_err(|e| e.0)?,
    ))
}

/// One batch, one definition-table entry, one record with all 16 fields null, byte by byte.
fn hand_written(definition: &EncodingDefinition) -> Vec<u8> {
    let text = |value: &[u8]| [&[value.len() as u8][..], value].concat();
    [
        &b"SOC1"[..],
        &[1; 16],                                    // stream
        &[7],                                        // sequence
        &[2; 16],                                    // seed
        &1_800_000_000_000_000_000u64.to_le_bytes(), // base time
        &[1],                                        // one resource attribute
        &text(b"service.name"),
        &[3],
        &text(b"acme-api"),
        &text(b""), // schema URL
        &[1],       // one definition-table entry
        &definition.encoding_id(),
        &text(b"obs_checkout"),
        &[0, 104, 0], // baseline, revision 104, no code location
        &[1],         // one trace
        &[0xab; 16],
        &[1],       // one record
        &[0, 0, 1], // slot, time offset, trace
        &[0xcd; 8], // span
        &[1],       // flags
        &[2; 16],   // sixteen fields, each null
    ]
    .concat()
}

fn describe(error: DecodeError) -> String {
    match error {
        DecodeError::UnknownDefinitions(ids) => format!("UnknownDefinitions({} id)", ids.len()),
        other => format!("{other:?}"),
    }
}
