//! Untrusted input: the decoder refuses, with the right kind of error, and never panics.

use struct_observation_codec::{
    decode_to_otlp, DecodeError, FieldState, FieldValue, Limit, TraceContext, Value,
    MAX_BATCH_BYTES, MAX_FIELD_STATES_BYTES, MAX_OTLP_BYTES,
};

use crate::common::*;

/// A batch written by hand, so each test can break one part of it.
#[derive(Clone)]
struct Raw {
    magic: Vec<u8>,
    /// Resource count and attributes, then the schema URL.
    resource: Vec<u8>,
    definition_count: u64,
    definitions: Vec<u8>,
    trace_count: u64,
    traces: Vec<u8>,
    record_count: u64,
    records: Vec<u8>,
}

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

fn string(text: &[u8]) -> Vec<u8> {
    [varint(text.len() as u64), text.to_vec()].concat()
}

/// A baseline definition-table entry with no code location.
fn entry(encoding_id: [u8; 32]) -> Vec<u8> {
    [
        &encoding_id[..],
        &string(b"orders.total"),
        &[0],
        &varint(104),
        &[0],
    ]
    .concat()
}

impl Raw {
    /// One `ONE_INT` definition, one trace, and one record in that trace with the value 3.
    fn valid() -> Self {
        Self {
            magic: b"SOC1".to_vec(),
            resource: [
                &[1][..],
                &string(b"service.name"),
                &[3],
                &string(b"acme-api"),
                &string(b""),
            ]
            .concat(),
            definition_count: 1,
            definitions: entry(definition(ONE_INT).encoding_id()),
            trace_count: 1,
            traces: vec![0xab; 16],
            record_count: 1,
            // slot 0, offset 0, trace 1, span, flags, state 0 (captured), zigzag(3)
            records: [&[0, 0, 1][..], &[0xcd; 8], &[1, 0, 6]].concat(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        [
            &self.magic[..],
            &STREAM,
            &varint(42),
            &SEED,
            &BASE.to_le_bytes(),
            &self.resource,
            &varint(self.definition_count),
            &self.definitions,
            &varint(self.trace_count),
            &self.traces,
            &varint(self.record_count),
            &self.records,
        ]
        .concat()
    }

    fn decode(&self) -> Result<usize, DecodeError> {
        decode_bytes(&self.bytes())
    }
}

fn decode_bytes(batch: &[u8]) -> Result<usize, DecodeError> {
    let known = [definition(ONE_INT), definition(MIXED)];
    try_decode(batch, &known).map(|request| records(&request).len())
}

fn malformed<T>(reason: &'static str) -> Result<T, DecodeError> {
    Err(DecodeError::Malformed(reason))
}

fn limit<T>(limit: Limit) -> Result<T, DecodeError> {
    Err(DecodeError::LimitExceeded(limit))
}

/// A batch from the encoder that uses every part of the format.
fn rich_batch() -> Vec<u8> {
    let (mixed, one) = (definition(MIXED), definition(ONE_INT));
    let mut encoder = encoder();
    let mut binding = baseline("query.count");
    binding.overlay_id = Some("ovl_1");
    binding.code_function_name = Some("acme.query.QueryService.count");
    binding.code_file_path = Some("/srv/acme/query.py");
    binding.code_line_number = Some(88);
    encoder.add_definition(&mixed, &binding).unwrap();
    encoder
        .add_definition(&one, &baseline("orders.total"))
        .unwrap();
    let trace = TraceContext {
        trace_id: [0xab; 16],
        span_id: [0xcd; 8],
        flags: 1,
    };
    let fields = [
        FieldValue::Value(Value::Int(-7)),
        FieldValue::Unusable(FieldState::BlockedRead),
        FieldValue::Value(Value::Bool(true)),
        FieldValue::Value(Value::Str("東京")),
    ];
    encoder
        .add_record(0, BASE + 9, Some(&trace), &fields)
        .unwrap();
    encoder
        .add_record(1, BASE - 9, None, &[FieldValue::Value(Value::Int(300))])
        .unwrap();
    encoder.finish().unwrap()
}

#[test]
fn the_hand_written_batch_is_what_the_encoder_writes() {
    let one = definition(ONE_INT);
    let mut header = header(&[("service.name", Value::Str("acme-api"))]);
    header.schema_url = "";
    let mut encoder = struct_observation_codec::BatchEncoder::new(&header, MAX_OTLP_BYTES).unwrap();
    encoder
        .add_definition(&one, &baseline("orders.total"))
        .unwrap();
    let trace = TraceContext {
        trace_id: [0xab; 16],
        span_id: [0xcd; 8],
        flags: 1,
    };
    encoder
        .add_record(0, BASE, Some(&trace), &[FieldValue::Value(Value::Int(3))])
        .unwrap();
    assert_eq!(Raw::valid().bytes(), encoder.finish().unwrap());
    assert_eq!(Raw::valid().decode(), Ok(1));
}

#[test]
fn a_batch_cut_short_anywhere_is_refused() {
    let batch = rich_batch();
    assert_eq!(decode_bytes(&batch), Ok(2));
    for end in 0..batch.len() {
        let result = decode_bytes(&batch[..end]);
        assert!(
            matches!(result, Err(DecodeError::Malformed(_))),
            "cut at {end}: {result:?}"
        );
    }
}

#[test]
fn bytes_after_the_last_record_are_refused() {
    let mut batch = rich_batch();
    batch.push(0);
    assert_eq!(decode_bytes(&batch), malformed("trailing bytes"));
}

#[test]
fn changing_any_byte_never_panics_and_never_yields_invalid_otlp() {
    // Exhaustive over every offset and bit, plus whole-byte replacements. `try_decode` checks
    // that anything accepted is a well-formed request.
    let batch = rich_batch();
    let (mut accepted, mut refused) = (0, 0);
    for offset in 0..batch.len() {
        let flips = (0..8).map(|bit| batch[offset] ^ (1 << bit));
        for replacement in flips.chain([0x00, 0x7f, 0x80, 0xff]) {
            let mut changed = batch.clone();
            changed[offset] = replacement;
            match decode_bytes(&changed) {
                Ok(_) => accepted += 1,
                Err(_) => refused += 1,
            }
        }
    }
    // Changing a value, a time or an ID is still a valid batch; changing structure is not.
    assert!(
        accepted > 0 && refused > 0,
        "{accepted} accepted, {refused} refused"
    );
}

#[test]
fn each_malformed_part_is_named() {
    let valid = Raw::valid();
    let with = |change: fn(&mut Raw)| {
        let mut raw = valid.clone();
        change(&mut raw);
        raw.decode()
    };
    assert_eq!(
        with(|r| r.magic = b"SOC2".to_vec()),
        malformed("not a SOC1 batch")
    );
    assert_eq!(
        with(|r| r.magic = b"SOCP0001".to_vec()),
        malformed("not a SOC1 batch")
    );
    assert_eq!(decode_bytes(b""), malformed("not a SOC1 batch"));
    // Resource: type tag 4 does not exist; a boolean is 0 or 1; a float is finite.
    assert_eq!(with(|r| r.resource[14] = 4), malformed("unknown type tag"));
    assert_eq!(
        with(|r| r.resource = [&[1][..], &string(b"debug"), &[2, 2], &string(b"")].concat()),
        malformed("a boolean is not 0 or 1")
    );
    assert_eq!(
        with(|r| {
            r.resource = [
                &[1][..],
                &string(b"ratio"),
                &[1],
                &f64::NAN.to_le_bytes(),
                &string(b""),
            ]
            .concat()
        }),
        malformed("a float is NaN or infinite")
    );
    assert_eq!(
        with(|r| r.resource = [&[1][..], &string(b"\xff\xfe"), &[0, 2], &string(b"")].concat()),
        malformed("string is not UTF-8")
    );
    // Definition table.
    let table = |change: fn(&mut Vec<u8>)| {
        let mut raw = Raw::valid();
        change(&mut raw.definitions);
        raw.decode()
    };
    assert_eq!(table(|d| d[45] = 2), malformed("unknown owner kind"));
    assert_eq!(table(|d| d[47] = 8), malformed("unknown code flags"));
    assert_eq!(
        table(|d| {
            d[47] = 4;
            d.extend(varint(u64::MAX));
        }),
        malformed("a line number is over the signed 64-bit range")
    );
    // Trace table and records.
    assert_eq!(
        with(|r| r.traces = vec![0; 16]),
        malformed("a trace ID is all zero")
    );
    assert_eq!(with(|r| r.records[0] = 1), malformed("slot out of range"));
    assert_eq!(
        with(|r| r.records[2] = 2),
        malformed("trace index out of range")
    );
    for state in [6, 0x7f, 0xff] {
        let mut raw = valid.clone();
        raw.records[12] = state;
        raw.records.pop();
        assert_eq!(raw.decode(), malformed("unknown field state"));
    }
    assert_eq!(
        with(|r| r.record_count = 0),
        malformed("a batch needs at least one record")
    );
    assert_eq!(with(|r| r.record_count = 2), malformed("truncated"));
    // A time before 0 or after the last nanosecond a u64 holds.
    assert_eq!(
        with(|r| r.records.splice(1..2, varint(u64::MAX)).for_each(drop)),
        malformed("a record's time is out of range")
    );
    // A padded varint is not the shortest form.
    assert_eq!(
        with(|r| r.records.splice(0..1, [0x80, 0x00]).for_each(drop)),
        malformed("invalid varint")
    );
}

#[test]
fn declared_sizes_are_checked_before_anything_is_read_or_allocated() {
    let valid = Raw::valid();
    let with = |change: fn(&mut Raw)| {
        let mut raw = valid.clone();
        change(&mut raw);
        raw.decode()
    };
    // Counts over the limits, with nothing behind them.
    assert_eq!(
        with(|r| r.definition_count = 257),
        limit(Limit::Definitions)
    );
    assert_eq!(
        with(|r| r.definition_count = u64::MAX),
        limit(Limit::Definitions)
    );
    assert_eq!(with(|r| r.trace_count = 65_537), limit(Limit::Traces));
    assert_eq!(with(|r| r.trace_count = u64::MAX), limit(Limit::Traces));
    assert_eq!(with(|r| r.record_count = 4_097), limit(Limit::Records));
    assert_eq!(with(|r| r.record_count = u64::MAX), limit(Limit::Records));
    // Counts within the limits but past the input.
    assert_eq!(with(|r| r.definition_count = 256), malformed("truncated"));
    assert_eq!(with(|r| r.trace_count = 65_536), malformed("truncated"));
    assert_eq!(with(|r| r.record_count = 4_096), malformed("truncated"));
    assert_eq!(with(|r| r.resource[0] = 0x7f), malformed("truncated"));
    // String lengths: over the limit, far over it, and within it but past the input.
    for (length, expected) in [
        (16_385, limit(Limit::StringChars)),
        (u64::MAX, limit(Limit::StringChars)),
        (16_384, malformed("truncated")),
    ] {
        let mut raw = valid.clone();
        raw.resource = [&[1][..], &varint(length), b"service.name"].concat();
        assert_eq!(raw.decode(), expected);
    }
    // 4,097 one-byte characters, and 4,097 two-byte characters that fit the byte bound.
    for text in ["a".repeat(4_097), "é".repeat(4_097)] {
        let mut raw = valid.clone();
        raw.resource = [
            &[1][..],
            &string(b"k"),
            &[3],
            &string(text.as_bytes()),
            &string(b""),
        ]
        .concat();
        assert_eq!(raw.decode(), limit(Limit::StringChars));
    }
    // The whole batch.
    let mut oversized = valid.bytes();
    oversized.resize(MAX_BATCH_BYTES + 1, 0);
    assert_eq!(decode_bytes(&oversized), limit(Limit::BatchBytes));
    oversized.truncate(MAX_BATCH_BYTES);
    assert_eq!(decode_bytes(&oversized), malformed("trailing bytes"));
}

#[test]
fn unknown_definitions_are_listed_and_nothing_is_decoded() {
    let (one, mixed) = (definition(ONE_INT), definition(MIXED));
    let mut raw = Raw::valid();
    raw.definition_count = 4;
    raw.definitions = [
        entry([0xee; 32]),
        entry(one.encoding_id()),
        entry(mixed.encoding_id()),
        entry([0xee; 32]),
    ]
    .concat();
    raw.records[0] = 1;
    // Ingest knows neither the made-up ID nor MIXED: each missing ID once, in table order.
    let known = std::slice::from_ref(&one);
    assert_eq!(
        decode_to_otlp(&raw.bytes(), MAX_OTLP_BYTES, lookup(known)),
        Err(DecodeError::UnknownDefinitions(vec![
            [0xee; 32],
            mixed.encoding_id()
        ]))
    );
    // With every definition known, the same bytes decode: the retry the SDK will send.
    let mut resolvable = raw.clone();
    resolvable.definitions = [
        entry(one.encoding_id()),
        entry(one.encoding_id()),
        entry(mixed.encoding_id()),
        entry(one.encoding_id()),
    ]
    .concat();
    assert_eq!(resolvable.decode(), Ok(1));
    // A table that is itself malformed is malformed, whatever the lookup knows.
    raw.definitions[45] = 9;
    assert_eq!(
        decode_to_otlp(&raw.bytes(), MAX_OTLP_BYTES, lookup(known)),
        malformed("unknown owner kind")
    );
}

/// A definition whose static attributes are large: each entry's per-record attribute block would
/// be about this big if it were built.
fn large_definition() -> std::sync::Arc<struct_observation_codec::EncodingDefinition> {
    let text = "x".repeat(4_000);
    let statics: Vec<String> = (0..14)
        .map(|n| format!(r#"{{"name":"s{n}","type":"string","value":"{text}"}}"#))
        .collect();
    definition(&format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_large","output_id":"out_large","event_name":"observed","severity":"INFO","fields":[],"static":[{}]}}"#,
        statics.join(",")
    ))
}

#[test]
fn entries_no_record_uses_build_nothing_and_a_used_one_is_sized_before_it_is_built() {
    let large = large_definition();
    let small = definition(ONE_INT);
    // 255 entries name the large definition; the only record uses the small one.
    let mut batch = encoder();
    let used = batch
        .add_definition(&small, &baseline("obs_small"))
        .unwrap();
    let names: Vec<String> = (0..255).map(|n| format!("obs_{n}")).collect();
    for name in &names {
        batch.add_definition(&large, &baseline(name)).unwrap();
    }
    batch
        .add_record(used, BASE, None, &[FieldValue::Value(Value::Int(7))])
        .unwrap();
    let bytes = batch.finish().unwrap();
    let known = [large.clone(), small.clone()];
    // The unused entries are still resolved, and cost nothing: the request is one small record.
    let decoded = decode_to_otlp(&bytes, 1_024, lookup(&known)).unwrap();
    assert_eq!(decoded.record_count, 1);
    assert!(decoded.otlp.len() < 1_024);
    // An unused entry that cannot be resolved is still reported.
    assert_eq!(
        decode_to_otlp(&bytes, 1_024, lookup(std::slice::from_ref(&small))).unwrap_err(),
        DecodeError::UnknownDefinitions(vec![large.encoding_id()])
    );

    // A record that does use the large definition is refused by size before its block is built.
    let mut batch = encoder();
    let slot = batch
        .add_definition(&large, &baseline("obs_large"))
        .unwrap();
    batch.add_record(slot, BASE, None, &[]).unwrap();
    let bytes = batch.finish().unwrap();
    assert_eq!(
        decode_to_otlp(&bytes, 1_024, lookup(&known)).unwrap_err(),
        DecodeError::LimitExceeded(Limit::OtlpBytes)
    );
    assert!(decode_to_otlp(&bytes, MAX_OTLP_BYTES, lookup(&known)).is_ok());
}

#[test]
fn a_definition_whose_canonical_text_passes_the_limit_is_refused() {
    // `1e15` is four bytes in and eighteen out (`1000000000000000.0`), so an input under the
    // limit can canonicalize over it. What is stored must parse again.
    let filler = "x".repeat(4_000);
    let mut statics: Vec<String> = (0..16)
        .map(|n| format!(r#"{{"name":"f{n}","type":"float","value":1e15}}"#))
        .collect();
    let mut n = 0;
    let build = |statics: &[String]| {
        format!(
            r#"{{"version":1,"kind":"event","definition_id":"d","output_id":"o","event_name":"e","severity":"INFO","fields":[],"static":[{}]}}"#,
            statics.join(",")
        )
    };
    while build(&statics).len() + 4_100 < struct_observation_codec::MAX_DEFINITION_BYTES {
        statics.push(format!(
            r#"{{"name":"p{n}","type":"string","value":"{filler}"}}"#
        ));
        n += 1;
    }
    // Pad to exactly the input limit with one last string.
    let room = struct_observation_codec::MAX_DEFINITION_BYTES - build(&statics).len();
    let overhead = r#",{"name":"last","type":"string","value":""}"#.len();
    statics.push(format!(
        r#"{{"name":"last","type":"string","value":"{}"}}"#,
        "y".repeat(room - overhead)
    ));
    let input = build(&statics);
    assert_eq!(input.len(), struct_observation_codec::MAX_DEFINITION_BYTES);
    let refused =
        struct_observation_codec::EncodingDefinition::from_json(input.as_bytes()).unwrap_err();
    assert_eq!(refused.0, "over the size limit");
    // Anything accepted can be stored and parsed again from its canonical text.
    let accepted = definition(MIXED);
    let again = struct_observation_codec::EncodingDefinition::from_json(accepted.canonical_bytes())
        .unwrap();
    assert_eq!(again.encoding_id(), accepted.encoding_id());
}

#[test]
fn a_record_whose_field_states_pass_todays_metadata_bound_is_refused() {
    // 16 null fields; a conforming encoder never writes the larger record.
    for (size, expected) in [
        (MAX_FIELD_STATES_BYTES, Ok(1)),
        (MAX_FIELD_STATES_BYTES + 1, limit(Limit::FieldStates)),
    ] {
        let wide = wide_null_definition(size);
        let mut raw = Raw::valid();
        raw.definitions = entry(wide.encoding_id());
        raw.records = [&[0, 0, 1][..], &[0xcd; 8], &[1], &[2; 16]].concat();
        let decoded = try_decode(&raw.bytes(), std::slice::from_ref(&wide))
            .map(|request| records(&request).len());
        assert_eq!(decoded, expected, "{size}");
    }
}
