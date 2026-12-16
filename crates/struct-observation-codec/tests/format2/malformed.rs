//! Untrusted bytes: framing failures refuse the batch, body failures refuse one record, and
//! nothing panics.

use struct_observation_codec::format2::{
    check_signature, decode_event, decode_metric_point, decode_span, parse, refusals_len,
    BatchEncoder, Event, RecordError, RecordKind, Refusals, Trailer,
};
use struct_observation_codec::{DecodeError, FieldValue, Limit, Value};

use crate::common::*;

fn every_kind() -> Vec<u8> {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    encoder_of_every_kind(&mixed, &one)
        .0
        .finish(&trailer(&counters))
        .unwrap()
}

/// A one-event batch whose only record body is `body`, built by hand after a real header and
/// entry so only the body differs.
fn with_event_body(body: &[u8]) -> Vec<u8> {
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
    let mut bytes = encoder.finish(&Trailer::default()).unwrap();
    // The last record is: kind, length, body (slot 0, offset 0, no trace, no enclosing span,
    // state 0, value 1): six bytes.
    let original = [0u8, 0, 0, 0, 0, 2];
    assert!(bytes.ends_with(&original));
    bytes.truncate(bytes.len() - original.len() - 2);
    bytes.push(RecordKind::Event as u8);
    bytes.push(body.len() as u8);
    bytes.extend_from_slice(body);
    bytes
}

fn event_error(body: &[u8]) -> RecordError {
    let bytes = with_event_body(body);
    let batch = parse(&bytes).expect("framing is fine");
    decode_event(&batch, batch.records[0].body).unwrap_err()
}

#[test]
fn a_body_that_does_not_decode_by_its_signature_refuses_the_record() {
    // slot, offset, trace ref, enclosing presence, then state and value.
    assert!(decode_ok(&[0, 0, 0, 0, 0, 2]));
    for (body, detail) in [
        (
            &[0u8, 0, 0, 0, 0, 2, 0][..],
            "bytes after the record's last value",
        ),
        (&[0, 0, 0, 0, 0], "truncated"),
        (&[0, 0, 0, 0, 0, 0x80, 0x00], "invalid varint"),
        (&[0, 0, 0, 0, 9], "unknown field state"),
        (
            &[0, 0, 0, 0, 8, 1, b'a'],
            "a truncated value is not a string",
        ),
        (&[1, 0, 0, 0, 0, 2], "slot out of range"),
        (
            &[0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 2],
            "trace reference out of range",
        ),
        (&[0, 0, 0, 2, 0, 2], "unknown presence flag"),
        (
            &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            "a span ID is all zero",
        ),
    ] {
        assert_eq!(
            event_error(body),
            RecordError::ValueTypeMismatch(detail),
            "{body:?}"
        );
    }
}

fn decode_ok(body: &[u8]) -> bool {
    let bytes = with_event_body(body);
    let batch = parse(&bytes).unwrap();
    decode_event(&batch, batch.records[0].body).is_ok()
}

#[test]
fn values_that_lie_about_their_type_refuse_the_record() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let body = batch.records[0].body;
    // The mixed event's body ends: int -25, float 0.5, redacted, string "cache".
    let mut flipped = body.to_vec();
    let float_at = flipped.len() - (1 + 1 + 5) - 1 - 8;
    flipped[float_at..float_at + 8].copy_from_slice(&f64::NAN.to_le_bytes());
    assert_eq!(
        decode_event(&batch, &flipped),
        Err(RecordError::ValueTypeMismatch("a float is NaN or infinite"))
    );
    let mut not_utf8 = body.to_vec();
    let last = not_utf8.len() - 1;
    not_utf8[last] = 0xff;
    assert_eq!(
        decode_event(&batch, &not_utf8),
        Err(RecordError::ValueTypeMismatch("string is not UTF-8"))
    );
    // A record decoded against a slot of another kind is refused, by every decoder.
    assert_eq!(
        decode_span(&batch, body).unwrap_err(),
        RecordError::ValueTypeMismatch("a span needs a trace reference in range")
    );
    assert_eq!(
        decode_metric_point(&batch, body).unwrap_err(),
        RecordError::ValueTypeMismatch("the slot names an entry of another kind")
    );
    // The entry's signature is checked against the stored definition.
    let mixed_entry = &batch.entries[slots.mixed as usize];
    assert_eq!(check_signature(mixed_entry, &mixed), Ok(()));
    assert_eq!(
        check_signature(mixed_entry, &one),
        Err(RecordError::SignatureMismatch)
    );
    assert_eq!(
        check_signature(&batch.entries[slots.span as usize], &one),
        Err(RecordError::SignatureMismatch)
    );
    assert_eq!(
        RecordError::SignatureMismatch.reason(),
        "signature_mismatch"
    );
}

#[test]
fn framing_failures_refuse_the_batch() {
    let good = every_kind();
    assert!(parse(&good).is_ok());
    let malformed = |detail| Err(DecodeError::Malformed(detail));

    let mut format_1 = good.clone();
    format_1[3] = b'1';
    assert_eq!(parse(&format_1), malformed("not a SOC2 batch"));
    assert_eq!(parse(&good[..good.len() - 1]), malformed("truncated"));
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(parse(&trailing), malformed("trailing bytes"));

    // The first record's kind byte follows the record count; find it from the frames.
    let batch = parse(&good).unwrap();
    let first_body = batch.records[0].body.as_ptr() as usize - good.as_ptr() as usize;
    let kind_at = first_body - 2;
    let mut unknown_kind = good.clone();
    unknown_kind[kind_at] = 3;
    assert_eq!(parse(&unknown_kind), malformed("unknown record kind"));
    let mut long_body = good.clone();
    long_body[kind_at + 1] = 0x7f;
    assert!(parse(&long_body).is_err());

    let oversized = vec![0u8; struct_observation_codec::MAX_BATCH_BYTES + 1];
    assert_eq!(
        parse(&oversized),
        Err(DecodeError::LimitExceeded(Limit::BatchBytes))
    );
}

#[test]
fn a_record_count_past_the_limit_is_refused_before_reading_records() {
    let bytes = with_event_body(&[0, 0, 0, 0, 0, 2]);
    // The record count is the byte before the last record's kind: 1. Make it 4,097.
    let count_at = bytes.len() - 6 - 3;
    assert_eq!(bytes[count_at], 1);
    let mut over = bytes[..count_at].to_vec();
    over.extend_from_slice(&[0x81, 0x20]);
    over.extend_from_slice(&bytes[count_at + 1..]);
    assert_eq!(
        parse(&over),
        Err(DecodeError::LimitExceeded(Limit::Records))
    );
}

/// A one-event batch, finished with these counts.
fn one_event() -> BatchEncoder {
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
    encoder
}

#[test]
fn a_refusal_counter_that_names_no_reason_is_refused() {
    let one = definition(ONE_INT);
    let encoder = one_event();
    let mut bad_counters = counters(&one);
    bad_counters[0].reason = 5;
    assert!(encoder.finish(&trailer(&bad_counters)).is_err());
    // The same header written by hand: patch the valid one's reason index.
    let good = encoder.finish(&trailer(&counters(&one))).unwrap();
    let mut bad = good.clone();
    let position = find(&bad, &one.encoding_id()).unwrap() + 32 + 1;
    assert_eq!(bad[position], 0);
    bad[position] = 2;
    assert_eq!(
        parse(&bad),
        Err(DecodeError::Malformed("a refusal counter names no reason"))
    );
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[test]
fn refusal_reasons_are_unique_snake_case_names() {
    let encoder = one_event();
    for reasons in [
        &[("queue_full", 1), ("queue_full", 2)][..],
        &[("Queue-Full", 1)],
        &[("", 1)],
    ] {
        let process = Trailer {
            refusals: Refusals {
                reasons,
                counters: &[],
            },
            ..Trailer::default()
        };
        assert!(encoder.finish(&process).is_err(), "{reasons:?}");
    }
    // A refused finish leaves the batch as it was.
    assert!(encoder.finish(&Trailer::default()).is_ok());
}

#[test]
fn refusal_counts_past_their_byte_limit_are_refused() {
    let one = definition(ONE_INT);
    let counters: Vec<_> = (0..2_000)
        .map(|epoch| struct_observation_codec::format2::RefusalCounter {
            encoding_id: one.encoding_id(),
            epoch,
            reason: 0,
            count: 1,
        })
        .collect();
    let process = trailer(&counters);
    assert_eq!(
        refusals_len(&process.refusals),
        Err(struct_observation_codec::EncodeError::LimitExceeded(
            Limit::RefusalBytes
        ))
    );
    assert_eq!(
        one_event().finish(&process).err(),
        Some(struct_observation_codec::EncodeError::LimitExceeded(
            Limit::RefusalBytes
        ))
    );
    // What fits is what the SDK carries: drop counters until it does.
    let fits = (0..counters.len())
        .rev()
        .find(|count| {
            refusals_len(&Refusals {
                reasons: &REASONS,
                counters: &counters[..*count],
            })
            .is_ok()
        })
        .unwrap();
    assert!(fits > 1_000);
    let process = trailer(&counters[..fits]);
    let bytes = one_event().finish(&process).unwrap();
    assert_eq!(parse(&bytes).unwrap().header.refusal_counter_count(), fits);
}

/// A small deterministic generator, so a failure reproduces.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

#[test]
fn damaged_batches_never_panic() {
    let good = every_kind();
    let mut random = Lcg(17);
    for _ in 0..20_000 {
        let mut bytes = good.clone();
        match random.next() % 3 {
            0 => {
                let at = random.next() as usize % bytes.len();
                bytes[at] = random.next() as u8;
            }
            1 => bytes.truncate(random.next() as usize % bytes.len()),
            _ => {
                let at = random.next() as usize % bytes.len();
                bytes.insert(at, random.next() as u8);
            }
        }
        let Ok(batch) = parse(&bytes) else { continue };
        let _ = batch.header.refusal_counters().count();
        let _ = batch.header.resource.iter().count();
        for record in &batch.records {
            let _ = decode_event(&batch, record.body);
            let _ = decode_span(&batch, record.body);
            let _ = decode_metric_point(&batch, record.body);
        }
    }
}
