//! What a batch decodes to: every type and state, provenance, trace context, IDs and limits.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, InstrumentationScope};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use sha2::{Digest, Sha256};
use struct_observation_codec::{
    decode_to_otlp, event_id, BatchEncoder, Binding, DecodeError, EncodeError, FieldState,
    FieldValue, Limit, TraceContext, Value, MAX_BATCH_BYTES, MAX_DEFINITIONS,
    MAX_FIELD_STATES_BYTES, MAX_OTLP_BYTES, MAX_RECORDS, MAX_STRING_CHARS,
};

use crate::common::*;

const TRACE: TraceContext = TraceContext {
    trace_id: [0xab; 16],
    span_id: [0xcd; 8],
    flags: 1,
};

/// The latest time a record of a batch based at `BASE` can carry.
const FAR: u64 = BASE + i64::MAX as u64;

fn mixed_values<'a>() -> [FieldValue<'a>; 4] {
    [
        FieldValue::Value(Value::Int(-7)),
        FieldValue::Value(Value::Float(1.5)),
        FieldValue::Value(Value::Bool(true)),
        FieldValue::Value(Value::Str("ünïcode 🚀 \"quoted\"")),
    ]
}

#[test]
fn a_record_decodes_to_exactly_the_record_todays_path_builds() {
    let mixed = definition(MIXED);
    let resource = [
        ("service.name", Value::Str("acme-api")),
        ("process.pid", Value::Int(4242)),
        ("sampling.ratio", Value::Float(0.5)),
        ("debug", Value::Bool(false)),
    ];
    let mut encoder = BatchEncoder::new(&header(&resource), MAX_OTLP_BYTES).unwrap();
    let binding = Binding {
        observation_id: "query.count",
        overlay_id: Some("ovl_1"),
        publication_revision: 105,
        code_function_name: Some("acme.query.QueryService.count"),
        code_file_path: Some("/srv/acme/query.py"),
        code_line_number: Some(88),
    };
    let slot = encoder.add_definition(&mixed, &binding).unwrap();
    let mut fields = mixed_values();
    fields[1] = FieldValue::Unusable(FieldState::Missing);
    fields[2] = FieldValue::Unusable(FieldState::TypeMismatch);
    encoder
        .add_record(slot, BASE + 1_500, Some(&TRACE), &fields)
        .unwrap();
    let request = round_trip(encoder, std::slice::from_ref(&mixed));

    let uid: String = event_id(&SEED, 0)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let expected = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    string("service.name", "acme-api"),
                    int("process.pid", 4242),
                    key_value("sampling.ratio", any_value::Value::DoubleValue(0.5)),
                    key_value("debug", any_value::Value::BoolValue(false)),
                ],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "struct.capture".into(),
                    ..Default::default()
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: BASE + 1_500,
                    observed_time_unix_nano: BASE + 1_500,
                    severity_number: 13,
                    severity_text: "WARN".into(),
                    event_name: "query.count.result".into(),
                    attributes: vec![
                        int("query.limit", -7),
                        string("query.source", "ünïcode 🚀 \"quoted\""),
                        string("query.region", "São Paulo 東京"),
                        int("query.shard", -3),
                        key_value("query.ratio", any_value::Value::DoubleValue(0.25)),
                        key_value("query.cached", any_value::Value::BoolValue(false)),
                        string("code.function.name", "acme.query.QueryService.count"),
                        string("code.file.path", "/srv/acme/query.py"),
                        int("code.line.number", 88),
                        int("struct.capture.metadata_version", 1),
                        string(
                            "struct.capture.refs",
                            r#"[{"definition_id":"def_mixed","observation_id":"query.count","output_id":"out_mixed","owner":{"kind":"overlay","overlay_id":"ovl_1"},"publication_revision":105}]"#,
                        ),
                        string(
                            "struct.capture.field_states",
                            r#"{"query.complete":"type_mismatch","query.elapsed_s":"missing"}"#,
                        ),
                        string("log.record.uid", &uid),
                    ],
                    trace_id: vec![0xab; 16],
                    span_id: vec![0xcd; 8],
                    flags: 1,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            schema_url: "https://opentelemetry.io/schemas/1.37.0".into(),
        }],
    };
    assert_eq!(request, expected);
}

#[test]
fn every_value_type_and_extreme_round_trips() {
    let mixed = definition(MIXED);
    let long = "é".repeat(MAX_STRING_CHARS);
    let cases: Vec<[FieldValue<'_>; 4]> = [
        (i64::MIN, f64::MAX, false, ""),
        (i64::MAX, f64::MIN_POSITIVE, true, long.as_str()),
        (0, -0.0, true, "line\nbreak\ttab\u{0}nul"),
        (-1, 5e-324, false, "東京 🚀"),
    ]
    .into_iter()
    .map(|(int, float, flag, text)| {
        [
            FieldValue::Value(Value::Int(int)),
            FieldValue::Value(Value::Float(float)),
            FieldValue::Value(Value::Bool(flag)),
            FieldValue::Value(Value::Str(text)),
        ]
    })
    .collect();
    let mut encoder = encoder();
    let slot = encoder
        .add_definition(&mixed, &baseline("query.count"))
        .unwrap();
    for fields in &cases {
        encoder.add_record(slot, BASE, None, fields).unwrap();
    }
    let request = round_trip(encoder, std::slice::from_ref(&mixed));
    for (record, fields) in records(&request).iter().zip(&cases) {
        let attrs = attributes(record);
        let [FieldValue::Value(Value::Int(int)), FieldValue::Value(Value::Float(float)), FieldValue::Value(Value::Bool(flag)), FieldValue::Value(Value::Str(text))] =
            fields
        else {
            panic!()
        };
        assert_eq!(attrs["query.limit"], &any_value::Value::IntValue(*int));
        let any_value::Value::DoubleValue(decoded) = attrs["query.elapsed_s"] else {
            panic!()
        };
        assert_eq!(decoded.to_bits(), float.to_bits());
        assert_eq!(attrs["query.complete"], &any_value::Value::BoolValue(*flag));
        assert_eq!(
            attrs["query.source"],
            &any_value::Value::StringValue((*text).into())
        );
        assert!(!attrs.contains_key("struct.capture.field_states"));
        // No trace context: no IDs and no flags.
        assert!(record.trace_id.is_empty() && record.span_id.is_empty() && record.flags == 0);
    }
}

#[test]
fn every_field_state_is_reported_and_carries_no_value() {
    let mixed = definition(MIXED);
    let states = [
        (FieldState::Missing, "missing"),
        (FieldState::Null, "null"),
        (FieldState::TypeMismatch, "type_mismatch"),
        (FieldState::BlockedRead, "blocked_read"),
        (FieldState::LimitExceeded, "limit_exceeded"),
    ];
    let mut encoder = encoder();
    let slot = encoder
        .add_definition(&mixed, &baseline("query.count"))
        .unwrap();
    // Each state on each field in turn, then every field unusable at once.
    for (state, _) in states {
        for position in 0..4 {
            let mut fields = mixed_values();
            fields[position] = FieldValue::Unusable(state);
            encoder.add_record(slot, BASE, None, &fields).unwrap();
        }
    }
    encoder
        .add_record(
            slot,
            BASE,
            None,
            &[FieldValue::Unusable(FieldState::Null); 4],
        )
        .unwrap();
    let request = round_trip(encoder, std::slice::from_ref(&mixed));
    let names = [
        "query.limit",
        "query.elapsed_s",
        "query.complete",
        "query.source",
    ];
    let mut decoded = records(&request).iter();
    for (_, reason) in states {
        for name in names {
            let record = decoded.next().unwrap();
            assert_eq!(
                text(record, "struct.capture.field_states"),
                format!("{{\"{name}\":\"{reason}\"}}")
            );
            let attrs = attributes(record);
            assert!(!attrs.contains_key(name));
            assert_eq!(
                names
                    .iter()
                    .filter(|other| attrs.contains_key(*other))
                    .count(),
                3
            );
        }
    }
    assert_eq!(
        text(decoded.next().unwrap(), "struct.capture.field_states"),
        r#"{"query.complete":"null","query.elapsed_s":"null","query.limit":"null","query.source":"null"}"#
    );
}

#[test]
fn entries_sharing_an_encoding_id_keep_their_own_provenance() {
    let one = definition(ONE_INT);
    let mut encoder = encoder();
    let first = encoder
        .add_definition(&one, &baseline("orders.total"))
        .unwrap();
    let second = encoder
        .add_definition(
            &one,
            &Binding {
                observation_id: "orders.total.debug",
                overlay_id: Some("ovl_9"),
                publication_revision: 230,
                code_function_name: Some("acme.orders.total"),
                code_file_path: None,
                code_line_number: Some(12),
            },
        )
        .unwrap();
    assert_ne!(first, second);
    for (slot, value) in [(first, 1), (second, 2), (first, 3), (second, 4)] {
        encoder
            .add_record(slot, BASE, None, &[FieldValue::Value(Value::Int(value))])
            .unwrap();
    }
    let request = round_trip(encoder, std::slice::from_ref(&one));
    let baseline_refs = r#"[{"definition_id":"def_one","observation_id":"orders.total","output_id":"out_one","owner":{"kind":"baseline"},"publication_revision":104}]"#;
    let overlay_refs = r#"[{"definition_id":"def_one","observation_id":"orders.total.debug","output_id":"out_one","owner":{"kind":"overlay","overlay_id":"ovl_9"},"publication_revision":230}]"#;
    for (record, (refs, value, has_code)) in records(&request).iter().zip([
        (baseline_refs, 1, false),
        (overlay_refs, 2, true),
        (baseline_refs, 3, false),
        (overlay_refs, 4, true),
    ]) {
        assert_eq!(text(record, "struct.capture.refs"), refs);
        let attrs = attributes(record);
        assert_eq!(attrs["status"], &any_value::Value::IntValue(value));
        assert_eq!(attrs.contains_key("code.function.name"), has_code);
        assert_eq!(attrs.contains_key("code.line.number"), has_code);
        assert!(!attrs.contains_key("code.file.path"));
    }
}

#[test]
fn several_definitions_and_traces_share_one_batch() {
    let (mixed, one) = (definition(MIXED), definition(ONE_INT));
    let mut encoder = encoder();
    let mixed_slot = encoder
        .add_definition(&mixed, &baseline("query.count"))
        .unwrap();
    let one_slot = encoder
        .add_definition(&one, &baseline("orders.total"))
        .unwrap();
    let other = TraceContext {
        trace_id: [0x11; 16],
        span_id: [0; 8],
        flags: 0,
    };
    let int = [FieldValue::Value(Value::Int(200))];
    encoder
        .add_record(one_slot, BASE - 5, Some(&TRACE), &int)
        .unwrap();
    encoder
        .add_record(mixed_slot, BASE + 5, Some(&other), &mixed_values())
        .unwrap();
    encoder.add_record(one_slot, BASE, None, &int).unwrap();
    encoder
        .add_record(one_slot, FAR, Some(&TRACE), &int)
        .unwrap();
    // An offset is a signed 64-bit count of nanoseconds: about 292 years either way.
    assert_eq!(
        encoder.add_record(one_slot, u64::MAX, None, &int),
        Err(EncodeError::Invalid(
            "time is too far from the batch's base time"
        ))
    );
    encoder.add_record(one_slot, 1, Some(&other), &int).unwrap();
    let request = round_trip(encoder, &[mixed, one]);
    let decoded = records(&request);
    let seen: Vec<_> = decoded
        .iter()
        .map(|r| {
            (
                r.event_name.as_str(),
                r.time_unix_nano,
                r.trace_id.clone(),
                r.span_id.clone(),
                r.flags,
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("observed", BASE - 5, vec![0xab; 16], vec![0xcd; 8], 1),
            // A zero span ID and zero flags are left out, as today's path leaves them out.
            ("query.count.result", BASE + 5, vec![0x11; 16], vec![], 0),
            ("observed", BASE, vec![], vec![], 0),
            ("observed", FAR, vec![0xab; 16], vec![0xcd; 8], 1),
            ("observed", 1, vec![0x11; 16], vec![], 0),
        ]
    );
    assert!(decoded
        .iter()
        .all(|r| r.observed_time_unix_nano == r.time_unix_nano));
    assert_eq!(
        (
            decoded[0].severity_number,
            decoded[0].severity_text.as_str()
        ),
        (9, "INFO")
    );
    assert_eq!(decoded[1].severity_number, 13);
}

#[test]
fn event_ids_derive_from_the_seed_and_the_position() {
    let one = definition(ONE_INT);
    let build = |seed: [u8; 16]| {
        let mut header = header(&[]);
        header.seed = seed;
        let mut encoder = BatchEncoder::new(&header, MAX_OTLP_BYTES).unwrap();
        let slot = encoder
            .add_definition(&one, &baseline("orders.total"))
            .unwrap();
        for value in 0..200 {
            encoder
                .add_record(slot, BASE, None, &[FieldValue::Value(Value::Int(value))])
                .unwrap();
        }
        encoder.finish().unwrap()
    };
    let ids = |batch: &[u8]| -> Vec<String> {
        let request = try_decode(batch, std::slice::from_ref(&one)).unwrap();
        records(&request)
            .iter()
            .map(|r| text(r, "log.record.uid").to_owned())
            .collect()
    };
    let batch = build(SEED);
    let first = ids(&batch);
    // The same bytes, as a retry sends them, give the same IDs.
    assert_eq!(first, ids(&batch));
    assert_eq!(first, ids(&build(SEED)));
    let other = ids(&build([10; 16]));
    assert!(first.iter().all(|id| !other.contains(id)));
    let mut unique = first.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 200);
    for (index, id) in first.iter().enumerate() {
        // 32 lowercase hex characters, UUID version 4, RFC 4122 variant.
        assert_eq!(id.len(), 32);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_eq!(&id[12..13], "4");
        assert!(matches!(&id[16..17], "8" | "9" | "a" | "b"));
        // The contract's derivation, computed independently. Index 128 and up need a
        // two-byte varint.
        let mut input = SEED.to_vec();
        if index < 128 {
            input.push(index as u8);
        } else {
            input.extend([(index & 0x7f) as u8 | 0x80, (index >> 7) as u8]);
        }
        let mut expected = Sha256::digest(&input)[..16].to_vec();
        expected[6] = (expected[6] & 0x0f) | 0x40;
        expected[8] = (expected[8] & 0x3f) | 0x80;
        let expected: String = expected.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(*id, expected);
    }
}

#[test]
fn what_v1_cannot_carry_is_refused_and_leaves_the_batch_unchanged() {
    let (mixed, one) = (definition(MIXED), definition(ONE_INT));
    let mut clean = encoder();
    let mut probed = encoder();
    for encoder in [&mut clean, &mut probed] {
        encoder
            .add_definition(&mixed, &baseline("query.count"))
            .unwrap();
        encoder
            .add_record(0, BASE, Some(&TRACE), &mixed_values())
            .unwrap();
    }
    let invalid = |reason| Err(EncodeError::Invalid(reason));
    let too_long = "a".repeat(MAX_STRING_CHARS + 1);
    let with = |position: usize, value: Value<'static>| {
        let mut fields = mixed_values();
        fields[position] = FieldValue::Value(value);
        fields
    };
    // NaN and infinities are refused, not carried: the SDK captures only finite floats.
    for float in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(
            probed.add_record(0, BASE, None, &with(1, Value::Float(float))),
            invalid("a float is NaN or infinite")
        );
    }
    assert_eq!(
        probed.add_record(0, BASE, None, &with(0, Value::Float(1.0))),
        invalid("a value is not of the field's type")
    );
    assert_eq!(
        probed.add_record(0, BASE, None, &mixed_values()[..3]),
        invalid("wrong number of fields for the definition")
    );
    assert_eq!(
        probed.add_record(1, BASE, None, &mixed_values()),
        invalid("unknown definition slot")
    );
    let zero = TraceContext {
        trace_id: [0; 16],
        ..TRACE
    };
    assert_eq!(
        probed.add_record(0, BASE, Some(&zero), &mixed_values()),
        invalid("a trace ID is all zero")
    );
    // A new trace ID on a refused record must not reach the trace table.
    let new_trace = TraceContext {
        trace_id: [0x77; 16],
        ..TRACE
    };
    let long_field = [
        FieldValue::Value(Value::Int(1)),
        FieldValue::Value(Value::Float(1.0)),
        FieldValue::Value(Value::Bool(true)),
        FieldValue::Value(Value::Str(&too_long)),
    ];
    assert_eq!(
        probed.add_record(0, BASE, Some(&new_trace), &long_field),
        Err(EncodeError::LimitExceeded(Limit::StringChars))
    );
    assert_eq!(
        probed.add_definition(&one, &baseline(&too_long)),
        Err(EncodeError::LimitExceeded(Limit::StringChars))
    );
    let mut line = baseline("orders.total");
    line.code_line_number = Some(u64::MAX);
    assert!(matches!(
        probed.add_definition(&one, &line),
        Err(EncodeError::Invalid(_))
    ));
    assert_eq!(probed.otlp_len(), clean.otlp_len());
    assert_eq!(probed.finish().unwrap(), clean.finish().unwrap());

    let resource = [("service.name", Value::Float(f64::NAN))];
    assert!(BatchEncoder::new(&header(&resource), MAX_OTLP_BYTES).is_err());
    assert_eq!(
        encoder().finish(),
        Err(EncodeError::Invalid("a batch needs at least one record"))
    );
}

#[test]
fn a_full_batch_refuses_the_next_addition_and_still_decodes() {
    let one = definition(ONE_INT);
    let int = [FieldValue::Value(Value::Int(1))];

    // Definitions.
    let mut encoder = encoder();
    for _ in 0..MAX_DEFINITIONS {
        encoder
            .add_definition(&one, &baseline("orders.total"))
            .unwrap();
    }
    assert_eq!(
        encoder.add_definition(&one, &baseline("orders.total")),
        Err(EncodeError::LimitExceeded(Limit::Definitions))
    );
    // Records.
    for _ in 0..MAX_RECORDS {
        encoder.add_record(255, BASE, None, &int).unwrap();
    }
    assert_eq!(
        encoder.add_record(0, BASE, None, &int),
        Err(EncodeError::LimitExceeded(Limit::Records))
    );
    assert_eq!(encoder.record_count(), MAX_RECORDS);
    assert_eq!(
        records(&round_trip(encoder, std::slice::from_ref(&one))).len(),
        MAX_RECORDS
    );

    // Batch bytes: fill with the longest strings until the next record would pass 1 MiB.
    let mixed = definition(MIXED);
    let long = "a".repeat(MAX_STRING_CHARS);
    let mut fields = mixed_values();
    fields[3] = FieldValue::Value(Value::Str(&long));
    let mut encoder = self::encoder();
    encoder
        .add_definition(&mixed, &baseline("query.count"))
        .unwrap();
    let full = loop {
        match encoder.add_record(0, BASE, None, &fields) {
            Ok(()) => {}
            Err(error) => break error,
        }
    };
    assert_eq!(full, EncodeError::LimitExceeded(Limit::BatchBytes));
    let count = encoder.record_count();
    let batch = encoder.finish().unwrap();
    assert!(batch.len() <= MAX_BATCH_BYTES && batch.len() > MAX_BATCH_BYTES - 2 * long.len());
    assert_eq!(
        records(&try_decode(&batch, std::slice::from_ref(&mixed)).unwrap()).len(),
        count
    );
}

#[test]
fn the_decoded_size_is_capped_on_both_sides() {
    let one = definition(ONE_INT);
    let int = [FieldValue::Value(Value::Int(1))];
    let resource = [("service.name", Value::Str("acme-api"))];
    let cap = 4_096;
    let mut encoder = BatchEncoder::new(&header(&resource), cap).unwrap();
    encoder
        .add_definition(&one, &baseline("orders.total"))
        .unwrap();
    let full = loop {
        match encoder.add_record(0, BASE, None, &int) {
            Ok(()) => {}
            Err(error) => break error,
        }
    };
    // Each compact record is a few bytes; its OTLP form is a few hundred. The cap is on the
    // expanded size, known before the batch is first sent.
    assert_eq!(full, EncodeError::LimitExceeded(Limit::OtlpBytes));
    let (predicted, count) = (encoder.otlp_len(), encoder.record_count());
    assert!(predicted <= cap && count > 5);
    let batch = encoder.finish().unwrap();
    assert!(batch.len() < predicted / 4);
    let known = std::slice::from_ref(&one);
    let exact = decode_to_otlp(&batch, predicted, lookup(known)).unwrap();
    assert_eq!((exact.otlp.len(), exact.record_count), (predicted, count));
    assert_eq!((exact.stream_id, exact.sequence), (STREAM, 42));
    // One byte less than it needs, and far less: refused, nothing produced.
    for max in [predicted - 1, 100, 0] {
        assert_eq!(
            decode_to_otlp(&batch, max, lookup(known)),
            Err(DecodeError::LimitExceeded(Limit::OtlpBytes))
        );
    }
    // A cap too small for even one record refuses the first record of an empty batch.
    let mut tiny = BatchEncoder::new(&header(&resource), 150).unwrap();
    tiny.add_definition(&one, &baseline("orders.total"))
        .unwrap();
    assert_eq!(
        tiny.add_record(0, BASE, None, &int),
        Err(EncodeError::LimitExceeded(Limit::OtlpBytes))
    );
    assert_eq!(tiny.record_count(), 0);
    assert!(BatchEncoder::new(&header(&resource), 10).is_err());
}

/// Today's output path leaves `struct.capture.field_states` out once its JSON passes 16 KiB.
/// The compact path never emits a different record: at the bound it writes the attribute, and
/// one byte over it refuses the record so the SDK sends it the existing way.
#[test]
fn a_record_whose_field_states_pass_todays_metadata_bound_is_refused_not_changed() {
    let nulls = [FieldValue::Unusable(FieldState::Null); 16];
    let at = wide_null_definition(MAX_FIELD_STATES_BYTES);
    let mut encoder = encoder();
    let slot = encoder
        .add_definition(&at, &baseline("orders.total"))
        .unwrap();
    encoder.add_record(slot, BASE, None, &nulls).unwrap();
    let request = round_trip(encoder, std::slice::from_ref(&at));
    let record = &records(&request)[0];
    let states = record
        .attributes
        .iter()
        .find(|attribute| attribute.key == "struct.capture.field_states")
        .expect("at the bound the attribute is written");
    match states.value.as_ref().and_then(|value| value.value.as_ref()) {
        Some(any_value::Value::StringValue(json)) => assert_eq!(json.len(), MAX_FIELD_STATES_BYTES),
        other => panic!("field states are a string, got {other:?}"),
    }

    let over = wide_null_definition(MAX_FIELD_STATES_BYTES + 1);
    let mut encoder = crate::common::encoder();
    let slot = encoder
        .add_definition(&over, &baseline("orders.total"))
        .unwrap();
    let before = encoder.otlp_len();
    assert_eq!(
        encoder.add_record(slot, BASE, None, &nulls),
        Err(EncodeError::LimitExceeded(Limit::FieldStates))
    );
    // Nothing was added: the size prediction is unchanged and the batch still takes records.
    assert_eq!((encoder.record_count(), encoder.otlp_len()), (0, before));
    let mut some = nulls;
    some[0] = FieldValue::Value(Value::Str("x"));
    encoder.add_record(slot, BASE, None, &some).unwrap();
    assert_eq!(
        records(&round_trip(encoder, std::slice::from_ref(&over))).len(),
        1
    );
}
