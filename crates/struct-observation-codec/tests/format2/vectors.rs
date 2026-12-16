use struct_observation_codec::format2::{
    decode_event, parse, BatchEncoder, EntryDefinition, Event, RecordKind, Trailer,
};
use struct_observation_codec::{FieldState, FieldValue, Value, ValueType};

use crate::common::{bare_header, baseline, BASE};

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
