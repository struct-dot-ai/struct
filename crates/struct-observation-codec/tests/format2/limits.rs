//! The edges of the byte limits: a record that can never fit says so exactly at the boundary,
//! the largest trailer still fits, and a header that rebuilds too large is refused when read.

use struct_observation_codec::format2::{
    decode_event, parse, parse_record_header, plan_logs, read_header, refusals_len, AttributeValue,
    BatchEncoder, BatchHeader, Event, Liveness, LogInput, RefusalCounter, Refusals, Scope, Trailer,
    MAX_HEADER_OTLP_BYTES,
};
use struct_observation_codec::{
    DecodeError, EncodeError, EncodingDefinition, FieldValue, Limit, TraceContext, Value,
    MAX_BATCH_BYTES,
};

use crate::common::*;

fn wide() -> std::sync::Arc<EncodingDefinition> {
    let fields: Vec<String> = (0..128)
        .map(|index| format!(r#"{{"name":"f{index:03}","type":"string"}}"#))
        .collect();
    definition(&format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_w","output_id":"out_w","event_name":"w","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    ))
}

/// 128 strings carrying `total` bytes of UTF-8, filled field by field.
fn strings(total: usize) -> Vec<String> {
    let mut left = total;
    (0..128)
        .map(|_| {
            let take = left.min(8_192);
            left -= take;
            format!("{}{}", "é".repeat(take / 2), "a".repeat(take % 2))
        })
        .collect()
}

fn add(
    encoder: &mut BatchEncoder,
    slot: u64,
    texts: &[String],
    trace: Option<TraceContext>,
) -> Result<(), EncodeError> {
    let fields: Vec<FieldValue<'_>> = texts
        .iter()
        .map(|text| FieldValue::Value(Value::Str(text)))
        .collect();
    encoder.add_event(&Event {
        slot,
        time_unix_nano: BASE,
        trace,
        enclosing_span_id: None,
        fields: &fields,
    })
}

#[test]
fn a_record_that_can_never_fit_is_told_apart_exactly_at_the_boundary() {
    let wide = wide();
    let trace = Some(TraceContext {
        trace_id: [0x99; 16],
        span_id: [1; 8],
        flags: 1,
    });
    let fresh = |total: usize| {
        let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
        let slot = encoder
            .add_event_definition(&wide, &baseline("obs_w"))
            .unwrap();
        add(&mut encoder, slot, &strings(total), trace)
    };
    // The most bytes a fresh batch takes.
    let (mut low, mut high) = (0usize, 128 * 8_192);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fresh(middle).is_ok() {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    assert!(low > 900_000);
    assert_eq!(fresh(low), Ok(()));
    assert_eq!(
        fresh(low + 1),
        Err(EncodeError::LimitExceeded(Limit::RecordBytes))
    );

    // In a batch where the record's slot and trace reference take more bytes, the same record
    // does not fit this batch but would fit a fresh one: the batch is full, not the record.
    let mut busy = BatchEncoder::new(&bare_header()).unwrap();
    let one = definition(ONE_INT);
    for index in 0..200 {
        busy.add_event_definition(&one, &baseline(&format!("o{index}")))
            .unwrap();
    }
    for index in 0..151u8 {
        busy.add_event(&Event {
            slot: 0,
            time_unix_nano: BASE,
            trace: Some(TraceContext {
                trace_id: [index.wrapping_add(1); 16],
                span_id: [1; 8],
                flags: 1,
            }),
            enclosing_span_id: None,
            fields: &[FieldValue::Value(Value::Int(1))],
        })
        .unwrap();
    }
    let slot = busy
        .add_event_definition(&wide, &baseline("obs_w"))
        .unwrap();
    assert_eq!(slot, 200);
    let busy_trace = Some(TraceContext {
        trace_id: [151; 16],
        span_id: [1; 8],
        flags: 1,
    });
    assert_eq!(
        add(&mut busy, slot, &strings(low), busy_trace),
        Err(EncodeError::LimitExceeded(Limit::BatchBytes))
    );
}

#[test]
fn the_largest_trailer_still_fits_a_full_batch() {
    let one = definition(ONE_INT);
    let counters: Vec<RefusalCounter> = (0..4_000)
        .map(|epoch| RefusalCounter {
            encoding_id: one.encoding_id(),
            epoch: u64::MAX - epoch,
            reason: 0,
            count: u64::MAX,
        })
        .collect();
    let reasons: Vec<(String, u64)> = (0..64)
        .map(|index| (format!("r{index:063}"), u64::MAX))
        .collect();
    let reasons: Vec<(&str, u64)> = reasons
        .iter()
        .map(|(name, total)| (name.as_str(), *total))
        .collect();
    let fits = (0..counters.len())
        .rev()
        .find(|count| {
            refusals_len(&Refusals {
                reasons: &reasons,
                counters: &counters[..*count],
            })
            .is_ok()
        })
        .unwrap();
    let process = Trailer {
        liveness: Liveness {
            tick_age_ns: Some(u64::MAX),
            swap_age_ns: Some(u64::MAX),
        },
        refusals: Refusals {
            reasons: &reasons,
            counters: &counters[..fits],
        },
    };
    let text = definition(
        r#"{"version":1,"kind":"event","definition_id":"def_t","output_id":"out_t","event_name":"t","severity":"INFO","fields":[{"name":"t","type":"string"}],"static":[]}"#,
    );
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_event_definition(&text, &baseline("obs_t"))
        .unwrap();
    let long = "é".repeat(4_096);
    let event = Event {
        slot,
        time_unix_nano: BASE,
        trace: None,
        enclosing_span_id: None,
        fields: &[FieldValue::Value(Value::Str(&long))],
    };
    let refused = loop {
        if let Err(error) = encoder.add_event(&event) {
            break error;
        }
    };
    assert_eq!(refused, EncodeError::LimitExceeded(Limit::BatchBytes));
    let bytes = encoder.finish(&process).unwrap();
    assert!(bytes.len() <= MAX_BATCH_BYTES);
    assert!(bytes.len() > MAX_BATCH_BYTES - 10_000);
    let batch = parse(&bytes).unwrap();
    assert_eq!(read_header(&bytes).unwrap(), batch.header);
    assert_eq!(batch.header.refusal_counter_count(), fits);
}

#[test]
fn a_header_that_rebuilds_too_large_is_refused_when_read() {
    // Written by hand: the encoder refuses to write it.
    let mut header = b"SOC2".to_vec();
    header.extend_from_slice(&STREAM);
    header.push(1);
    header.extend_from_slice(&SEED);
    header.extend_from_slice(&BASE.to_le_bytes());
    header.push(1); // one resource attribute
    header.extend_from_slice(&[5, b'f', b'l', b'a', b'g', b's']);
    header.extend_from_slice(&[4, 2]); // an array of bools
    let count = MAX_HEADER_OTLP_BYTES / 4 + 1;
    let mut varint = count;
    while varint >= 0x80 {
        header.push((varint as u8 & 0x7f) | 0x80);
        varint >>= 7;
    }
    header.push(varint as u8);
    header.extend(std::iter::repeat_n(1u8, count));
    header.extend_from_slice(&[0, 0, 0, 0, 0]); // schema URL, empty scope
    assert_eq!(
        parse_record_header(&header),
        Err(DecodeError::LimitExceeded(Limit::HeaderBytes))
    );
    let mut batch = header.clone();
    batch.extend_from_slice(&[0, 0, 0]); // no ages, no reasons, no counters
    assert_eq!(
        read_header(&batch),
        Err(DecodeError::LimitExceeded(Limit::HeaderBytes))
    );
    assert_eq!(
        parse(&batch),
        Err(DecodeError::LimitExceeded(Limit::HeaderBytes))
    );
}

#[test]
fn a_header_stops_being_read_once_its_encoded_bytes_pass_the_limit() {
    // A batch-sized bool array whose element just past the limit is not a bool: the refusal
    // is the header limit, so nothing past that point was read.
    let count = 1_000_000;
    let mut header = b"SOC2".to_vec();
    header.extend_from_slice(&STREAM);
    header.push(1);
    header.extend_from_slice(&SEED);
    header.extend_from_slice(&BASE.to_le_bytes());
    header.push(1); // one resource attribute
    header.extend_from_slice(&[1, b'b']);
    header.extend_from_slice(&[4, 2]); // an array of bools
    let mut varint = count;
    while varint >= 0x80 {
        header.push((varint as u8 & 0x7f) | 0x80);
        varint >>= 7;
    }
    header.push(varint as u8);
    let elements = header.len();
    header.extend(std::iter::repeat_n(1u8, count));
    header[elements + MAX_HEADER_OTLP_BYTES] = 2;
    header.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // schema URL, scope, trailer
    assert!(header.len() <= MAX_BATCH_BYTES);
    let refused = Err(DecodeError::LimitExceeded(Limit::HeaderBytes));
    assert_eq!(parse_record_header(&header).map(|_| ()), refused);
    assert_eq!(read_header(&header).map(|_| ()), refused);
    assert_eq!(parse(&header).map(|_| ()), refused);
}

#[test]
fn schema_url_bytes_never_count_toward_the_header_limit() {
    // 31 resource strings of 4,096 bytes rebuild to about 127 KiB, under the limit; a 4,096-byte
    // resource schema URL and a scope attribute after it must not tip the read over it.
    let value = "v".repeat(4_096);
    let names: Vec<String> = (0..31)
        .map(|index| format!("{}", (b'a' + index as u8) as char))
        .collect();
    let resource: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), AttributeValue::Scalar(Value::Str(&value))))
        .collect();
    let url = "u".repeat(4_096);
    let scope_attributes = [("b", AttributeValue::Scalar(Value::Bool(true)))];
    let header = BatchHeader {
        resource: &resource,
        resource_schema_url: &url,
        scope: Scope {
            attributes: &scope_attributes,
            ..Scope::default()
        },
        ..crate::common::header()
    };
    // The encoder reads its header back with `parse_record_header`, the check ingest runs.
    assert!(BatchEncoder::new(&header).is_ok());
}

#[test]
fn a_cap_below_the_header_refuses_the_batch_not_each_record() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let (encoder, _) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let decoded: Vec<_> = batch.records[1..3]
        .iter()
        .map(|record| decode_event(&batch, record.body).unwrap())
        .collect();
    let inputs: Vec<LogInput<'_, '_>> = decoded
        .iter()
        .enumerate()
        .map(|(index, event)| LogInput {
            position: index + 1,
            event,
            entry: &batch.entries[event.slot as usize],
            definition: &one,
        })
        .collect();
    assert_eq!(
        plan_logs(&batch.header, &inputs, 64).err(),
        Some(DecodeError::LimitExceeded(Limit::OtlpBytes))
    );
    assert!(plan_logs(&batch.header, &inputs, 16 << 20).is_ok());
}
