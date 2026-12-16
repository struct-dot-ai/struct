//! The built-in health definitions: a batch of health records needs no stored definition, and
//! each rebuilds with the batch's stream ID, no binding attributes and a severity from its
//! reason.

use std::sync::Arc;

use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use struct_observation_codec::format2::{
    check_signature, health, parse, BatchEncoder, Event, Trailer,
};
use struct_observation_codec::{FieldState, FieldValue, Value};

use crate::common::*;

fn condition(reason: FieldValue<'static>) -> Vec<FieldValue<'static>> {
    vec![
        FieldValue::Value(Value::Str("obs_checkout")),
        FieldValue::Value(Value::Str("bind:obs_checkout")),
        reason,
        FieldValue::Value(Value::Str("parameter_not_found")),
        FieldValue::Value(Value::Int(7)),
        FieldValue::Value(Value::Int(1)),
    ]
}

#[test]
fn health_records_rebuild_with_their_stream_and_a_severity_from_their_reason() {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let condition_slot = encoder
        .add_event_definition(health::condition(), &health::BINDING)
        .unwrap();
    let id_slot = encoder
        .add_event_definition(health::representative_id(), &health::BINDING)
        .unwrap();
    let records = [
        (
            condition_slot,
            condition(FieldValue::Value(Value::Str("incompatible"))),
        ),
        (
            condition_slot,
            condition(FieldValue::Value(Value::Str("recovered"))),
        ),
        (
            condition_slot,
            condition(FieldValue::Value(Value::Str("expired"))),
        ),
        // No reason is never taken for a recovery.
        (
            condition_slot,
            condition(FieldValue::Unusable(FieldState::Missing)),
        ),
        (
            id_slot,
            vec![
                FieldValue::Value(Value::Str("bind:obs_checkout")),
                FieldValue::Value(Value::Int(7)),
                FieldValue::Value(Value::Str("obs_checkout")),
            ],
        ),
    ];
    for (slot, fields) in &records {
        encoder
            .add_event(&Event {
                slot: *slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields,
            })
            .unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    for entry in &batch.entries {
        let builtin = health::builtin(&entry.encoding_id).unwrap();
        check_signature(entry, builtin).unwrap();
    }
    let known = [
        Arc::new(health::condition().clone()),
        Arc::new(health::representative_id().clone()),
    ];
    let requests = rebuild_events(&batch, &known, 4 << 20);
    let logs: Vec<_> = requests
        .iter()
        .flat_map(|request| &request.resource_logs)
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
        .collect();
    assert_eq!(logs.len(), 5);
    let stream: String = STREAM.iter().map(|byte| format!("{byte:02x}")).collect();
    let severities: Vec<_> = logs
        .iter()
        .map(|log| (log.severity_number, log.severity_text.as_str()))
        .collect();
    assert_eq!(
        severities,
        [
            (13, "WARN"),
            (9, "INFO"),
            (9, "INFO"),
            (13, "WARN"),
            (9, "INFO")
        ]
    );
    for log in &logs[..4] {
        assert_eq!(log.event_name, health::CONDITION_EVENT_NAME);
    }
    assert_eq!(logs[4].event_name, health::REPRESENTATIVE_ID_EVENT_NAME);
    let names = |index: usize| -> Vec<&str> {
        logs[index]
            .attributes
            .iter()
            .map(|attribute| attribute.key.as_str())
            .collect()
    };
    assert_eq!(
        names(0),
        [
            "struct.observations.observation_id",
            "struct.observations.condition_key",
            "struct.observations.reason",
            "struct.observations.code",
            "struct.observations.process_sequence",
            "struct.observations.overflow_count",
            health::STREAM_ID,
            "log.record.uid",
        ]
    );
    assert_eq!(
        names(4),
        [
            "struct.observations.condition_key",
            "struct.observations.process_sequence",
            "struct.observations.observation_id",
            health::STREAM_ID,
            "log.record.uid",
        ]
    );
    // A missing reason is reported the way any unusable field is.
    assert!(names(3).contains(&"struct.capture.field_states"));
    for log in &logs {
        let stream_id = log
            .attributes
            .iter()
            .find(|attribute| attribute.key == health::STREAM_ID)
            .and_then(|attribute| attribute.value.as_ref()?.value.as_ref());
        assert_eq!(stream_id, Some(&Any::StringValue(stream.clone())));
    }
}

#[test]
fn a_stored_definition_named_like_a_built_in_is_not_one() {
    let stored = definition(
        &std::str::from_utf8(health::condition().canonical_bytes())
            .unwrap()
            .replace("struct.builtin.health.condition", "def_lookalike"),
    );
    assert_eq!(stored.event_name(), health::CONDITION_EVENT_NAME);
    assert!(health::builtin(&stored.encoding_id()).is_none());
    assert_eq!(
        health::severity(
            &stored,
            &condition(FieldValue::Value(Value::Str("recovered")))
        ),
        stored.severity()
    );
}
