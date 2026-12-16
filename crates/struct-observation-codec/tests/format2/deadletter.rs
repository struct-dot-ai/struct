//! A refused record kept apart from its batch decodes and rebuilds exactly as it would have,
//! and a batch that fails framing still gives up its header.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use prost::Message;
use struct_observation_codec::format2::{
    check_signature, decode_event, decode_span, is_format2, parse, parse_record_header, plan_logs,
    read_header, record_refs, write_logs, Attribute, AttributeValue, BatchEncoder, BatchHeader,
    Entry, Liveness, LogInput, RecordContext, RecordKind, RecordRefs, Standalone, Trailer,
};
use struct_observation_codec::{EncodeError, Limit, Value, ValueType};

use crate::common::*;

fn standalone<'a>(
    batch: &struct_observation_codec::format2::Batch<'a>,
    refs: &RecordRefs,
) -> Standalone<'a> {
    Standalone {
        header: parse_record_header(batch.header.record_header_bytes()).unwrap(),
        entries: refs
            .slots
            .iter()
            .map(|slot| {
                let entry = batch.entry(*slot).unwrap();
                (*slot, Entry::parse(entry.as_bytes()).unwrap())
            })
            .collect(),
        traces: refs
            .trace_indexes
            .iter()
            .map(|index| (*index, batch.trace(*index).unwrap()))
            .collect(),
    }
}

#[test]
fn a_record_kept_apart_decodes_and_rebuilds_as_in_its_batch() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let whole = rebuild_events(&batch, &[one.clone(), mixed.clone()], 16 << 20);
    let rebuilt = &whole[0].resource_logs[0].scope_logs[0].log_records;

    for frame in batch
        .records
        .iter()
        .filter(|frame| frame.kind == RecordKind::Event)
    {
        let refs = record_refs(&batch, frame.kind, frame.body);
        assert!(refs.complete);
        let alone = standalone(&batch, &refs);
        // The record header carries no ages and no counts, so a replay forwards none.
        assert_eq!(alone.header.liveness, Liveness::default());
        assert_eq!(alone.header.refusal_counter_count(), 0);
        let event = decode_event(&alone, frame.body).unwrap();
        assert_eq!(event, decode_event(&batch, frame.body).unwrap());
        let entry = alone.entry(event.slot).unwrap();
        let definition = if entry.encoding_id == one.encoding_id() {
            &one
        } else {
            &mixed
        };
        check_signature(entry, definition).unwrap();
        let input = [LogInput {
            position: frame.position,
            event: &event,
            entry,
            definition,
        }];
        let plan = plan_logs(&alone.header, &input, 16 << 20).unwrap();
        let request = write_logs(&alone.header, &input, &plan, 0).unwrap();
        let request = ExportLogsServiceRequest::decode(request.as_slice()).unwrap();
        // Same record, same event ID, same resource and scope as in the batch's request.
        assert_eq!(
            request.resource_logs[0].scope_logs[0].log_records[0],
            rebuilt[frame.position]
        );
        assert_eq!(
            request.resource_logs[0].resource,
            whole[0].resource_logs[0].resource
        );
        assert_eq!(
            request.resource_logs[0].scope_logs[0].scope,
            whole[0].resource_logs[0].scope_logs[0].scope
        );
    }

    let span_frame = batch.records[3];
    let refs = record_refs(&batch, span_frame.kind, span_frame.body);
    assert_eq!(
        refs,
        RecordRefs {
            slots: vec![slots.span],
            trace_indexes: vec![1],
            complete: true,
        }
    );
    let alone = standalone(&batch, &refs);
    assert_eq!(
        decode_span(&alone, span_frame.body).unwrap(),
        decode_span(&batch, span_frame.body).unwrap()
    );
}

#[test]
fn a_record_that_fails_still_names_what_it_references() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let (encoder, slots) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    // The mixed event with its last byte broken: its value fails, its references read.
    let mut broken = batch.records[0].body.to_vec();
    let last = broken.len() - 1;
    broken[last] = 0xff;
    assert!(decode_event(&batch, &broken).is_err());
    assert_eq!(
        record_refs(&batch, RecordKind::Event, &broken),
        RecordRefs {
            slots: vec![slots.mixed],
            trace_indexes: vec![0],
            complete: true,
        }
    );
    // A span cut short before its contributions: what it names past the cut is unknown.
    let span = batch.records[3].body;
    let refs = record_refs(&batch, RecordKind::Span, &span[..20]);
    assert_eq!(refs.trace_indexes, [1]);
    assert!(refs.slots.is_empty());
    assert!(!refs.complete);
    // Nothing to read at all.
    assert!(!record_refs(&batch, RecordKind::MetricPoint, &[]).complete);
}

#[test]
fn a_batch_that_fails_framing_still_gives_up_its_header() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, _) = encoder_of_every_kind(&mixed, &one);
    let mut bytes = encoder.finish(&trailer(&counters)).unwrap();
    bytes.push(0);
    assert!(parse(&bytes).is_err());
    let header = read_header(&bytes).unwrap();
    assert_eq!(header.refusal_counters().count(), 3);
    assert_eq!(header.liveness.tick_age_ns, Some(400_000_000));

    assert!(is_format2(&bytes));
    assert!(!is_format2(b"SOC1 and the rest"));
    assert!(!is_format2(b"SO"));
}

#[test]
fn the_encoder_refuses_a_resource_that_rebuilds_too_large() {
    let flags = vec![Value::Bool(true); 40_000];
    let resource: [Attribute<'_>; 1] = [(
        "acme.flags",
        AttributeValue::Array {
            element: ValueType::Bool,
            values: &flags,
        },
    )];
    let header = BatchHeader {
        resource: &resource,
        ..bare_header()
    };
    assert_eq!(
        BatchEncoder::new(&header).err(),
        Some(EncodeError::LimitExceeded(Limit::HeaderBytes))
    );
}
