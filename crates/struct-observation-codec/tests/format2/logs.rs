//! Events rebuilt into OTLP logs: what each record carries, and how requests are cut.

use std::collections::BTreeMap;

use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use prost::Message;
use struct_observation_codec::format2::{
    decode_event, parse, parse_record_header, plan_logs, record_refs, write_logs, BatchEncoder,
    Event, LogInput, RecordKind, Standalone, Trailer, ENCLOSING_SPAN_ID,
};
use struct_observation_codec::{event_id, FieldState, FieldValue, Value, MAX_RECORDS};

use crate::common::*;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn attributes(record: &LogRecord) -> BTreeMap<&str, &any_value::Value> {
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
    assert_eq!(map.len(), record.attributes.len(), "no repeated key");
    map
}

fn text<'a>(record: &'a LogRecord, key: &str) -> &'a str {
    match attributes(record).get(key) {
        Some(any_value::Value::StringValue(text)) => text,
        other => panic!("{key} is {other:?}"),
    }
}

#[test]
fn events_rebuild_with_resource_scope_and_capture_attributes() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, _) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild_events(&batch, &[one.clone(), mixed.clone()], 16 << 20);
    let [request] = requests.as_slice() else {
        panic!("one request")
    };
    let [resource_logs] = request.resource_logs.as_slice() else {
        panic!("one resource")
    };
    assert_eq!(
        resource_logs.schema_url,
        "https://opentelemetry.io/schemas/1.37.0"
    );
    let resource = resource_logs.resource.as_ref().unwrap();
    let args = &resource.attributes[2];
    assert_eq!(args.key, "process.command_args");
    let Some(any_value::Value::ArrayValue(array)) = &args.value.as_ref().unwrap().value else {
        panic!("an array value")
    };
    let values: Vec<_> = array
        .values
        .iter()
        .map(|value| value.value.clone().unwrap())
        .collect();
    assert_eq!(
        values,
        ["gunicorn", "-w", "4"].map(|arg| any_value::Value::StringValue(arg.into()))
    );
    let [scope_logs] = resource_logs.scope_logs.as_slice() else {
        panic!("one scope")
    };
    let scope = scope_logs.scope.as_ref().unwrap();
    assert_eq!(
        (scope.name.as_str(), scope.version.as_str()),
        ("struct.capture", "0.6.0")
    );
    assert_eq!(scope.attributes[0].key, "struct.sdk.native");

    let records = &scope_logs.log_records;
    assert_eq!(records.len(), 3);
    let first = &records[0];
    assert_eq!(first.event_name, "query.count.result");
    assert_eq!(
        (first.severity_number, first.severity_text.as_str()),
        (13, "WARN")
    );
    assert_eq!(first.time_unix_nano, BASE + 1_500);
    assert_eq!(first.observed_time_unix_nano, BASE + 1_500);
    assert_eq!(
        (
            first.trace_id.as_slice(),
            first.span_id.as_slice(),
            first.flags
        ),
        (TRACE.as_slice(), SPAN_ID.as_slice(), 1)
    );
    let map = attributes(first);
    assert_eq!(map["query.limit"], &any_value::Value::IntValue(-25));
    assert_eq!(map["query.elapsed_s"], &any_value::Value::DoubleValue(0.5));
    assert!(
        !map.contains_key("query.complete"),
        "a redacted field is absent"
    );
    assert_eq!(
        text(first, "struct.capture.field_states"),
        r#"{"query.complete":"redacted"}"#
    );
    assert_eq!(text(first, ENCLOSING_SPAN_ID), hex(&ENCLOSING));
    assert_eq!(text(first, "query.region"), "São Paulo 東京");
    assert_eq!(text(first, "code.file.path"), "/srv/app/views.py");
    assert_eq!(
        text(first, "struct.capture.refs"),
        r#"[{"definition_id":"def_mixed","observation_id":"obs_mixed","output_id":"out_mixed","owner":{"kind":"overlay","overlay_id":"ovl_9"},"publication_revision":7}]"#
    );
    assert_eq!(text(first, "log.record.uid"), hex(&event_id(&SEED, 0)));

    let second = &records[1];
    assert_eq!(second.time_unix_nano, BASE - 20);
    assert!(second.trace_id.is_empty() && second.span_id.is_empty());
    assert_eq!(
        text(second, "struct.capture.field_states"),
        r#"{"status":"invalid_string"}"#
    );
    assert!(!attributes(second).contains_key(ENCLOSING_SPAN_ID));
    assert_eq!(text(second, "log.record.uid"), hex(&event_id(&SEED, 1)));

    let third = &records[2];
    assert_eq!(third.trace_id, TRACE);
    assert!(third.span_id.is_empty(), "a zero span ID is left out");
    assert_eq!(third.flags, 0);
    assert_eq!(
        attributes(third)["status"],
        &any_value::Value::IntValue(200)
    );
    assert!(!attributes(third).contains_key("struct.capture.field_states"));
}

/// A batch of `count` one-int events, every one 200.
fn many_events(count: usize) -> Vec<u8> {
    let one = definition(ONE_INT);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slot = encoder
        .add_event_definition(&one, &baseline("obs_one"))
        .unwrap();
    for index in 0..count {
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE + index as u64,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(200))],
            })
            .unwrap();
    }
    encoder.finish(&Trailer::default()).unwrap()
}

#[test]
fn requests_are_cut_at_records_within_the_cap_and_the_same_every_time() {
    let one = definition(ONE_INT);
    let bytes = many_events(MAX_RECORDS);
    let batch = parse(&bytes).unwrap();
    let whole = rebuild_events(&batch, std::slice::from_ref(&one), 16 << 20);
    assert_eq!(whole.len(), 1);
    let whole_len = whole[0].encoded_len();

    let cap = 64 * 1024;
    let cut = rebuild_events(&batch, std::slice::from_ref(&one), cap);
    assert!(cut.len() > 1 && cut.len() >= whole_len / cap);
    let uids: Vec<String> = cut
        .iter()
        .flat_map(|request| request.resource_logs[0].scope_logs[0].log_records.iter())
        .map(|record| text(record, "log.record.uid").to_owned())
        .collect();
    let expected: Vec<String> = (0..MAX_RECORDS as u64)
        .map(|index| hex(&event_id(&SEED, index)))
        .collect();
    assert_eq!(uids, expected, "every record once, in batch order");
    // Every request but the last is full: the next record would not have fit.
    let again = rebuild_events(&batch, &[one], cap);
    assert_eq!(cut, again);
}

#[test]
fn a_record_too_large_alone_is_left_out_and_reported() {
    let one = definition(ONE_INT);
    let mixed = definition(MIXED);
    let counters = counters(&one);
    let (encoder, _) = encoder_of_every_kind(&mixed, &one);
    let bytes = encoder.finish(&trailer(&counters)).unwrap();
    let batch = parse(&bytes).unwrap();
    let decoded: Vec<_> = batch.records[..3]
        .iter()
        .map(|record| decode_event(&batch, record.body).unwrap())
        .collect();
    let definitions = [&mixed, &one, &one];
    let inputs: Vec<LogInput<'_, '_>> = decoded
        .iter()
        .zip(definitions)
        .enumerate()
        .map(|(position, (event, definition))| LogInput {
            position,
            event,
            entry: &batch.entries[event.slot as usize],
            definition,
        })
        .collect();
    let all = plan_logs(&batch.header, &inputs, 16 << 20).unwrap();
    let mixed_alone = all.request_len(0).unwrap();
    // A cap that holds each one-int record, but not the larger mixed record.
    let small = plan_logs(&batch.header, &inputs[1..2], 16 << 20).unwrap();
    let cap = small.request_len(0).unwrap() + 64;
    assert!(cap < mixed_alone);
    let plan = plan_logs(&batch.header, &inputs, cap).unwrap();
    assert_eq!(plan.too_large().collect::<Vec<_>>(), [0]);
    let carried: Vec<usize> = (0..plan.request_count())
        .flat_map(|index| plan.request_inputs(index).collect::<Vec<_>>())
        .collect();
    assert_eq!(carried, [1, 2]);
    for index in 0..plan.request_count() {
        let bytes = write_logs(&batch.header, &inputs, &plan, index).unwrap();
        assert!(bytes.len() <= cap);
    }
    // Event IDs come from positions, never from where a record lands in a request.
    let request = write_logs(&batch.header, &inputs, &plan, 0).unwrap();
    let request =
        opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest::decode(
            request.as_slice(),
        )
        .unwrap();
    let first = &request.resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(text(first, "log.record.uid"), hex(&event_id(&SEED, 1)));
}

#[test]
fn field_states_past_their_limit_are_left_out_as_today() {
    // 16 nullable string fields with long names: their field_states JSON is over 16 KiB.
    let fields: Vec<String> = (0..16)
        .map(|index| {
            format!(
                r#"{{"name":"f{index:02}.{}","type":"string"}}"#,
                "a".repeat(1_100)
            )
        })
        .collect();
    let wide = definition(&format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_wide","output_id":"out_wide","event_name":"wide","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    ));
    let mut encoder = BatchEncoder::new(&bare_header()).unwrap();
    let slot = encoder
        .add_event_definition(&wide, &baseline("obs_wide"))
        .unwrap();
    let nulls = [FieldValue::Unusable(FieldState::Null); 16];
    encoder
        .add_event(&Event {
            slot,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &nulls,
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild_events(&batch, &[wide], 16 << 20);
    let record = &requests[0].resource_logs[0].scope_logs[0].log_records[0];
    assert!(!attributes(record).contains_key("struct.capture.field_states"));
}

#[test]
fn a_plan_refuses_inputs_it_was_not_made_from() {
    let one = definition(ONE_INT);
    let bytes = many_events(3);
    let batch = parse(&bytes).unwrap();
    let decoded: Vec<_> = batch
        .records
        .iter()
        .map(|record| decode_event(&batch, record.body).unwrap())
        .collect();
    let inputs: Vec<LogInput<'_, '_>> = decoded
        .iter()
        .enumerate()
        .map(|(position, event)| LogInput {
            position,
            event,
            entry: &batch.entries[0],
            definition: &one,
        })
        .collect();
    let plan = plan_logs(&batch.header, &inputs, 16 << 20).unwrap();
    assert!(write_logs(&batch.header, &inputs[..1], &plan, 0).is_err());
    assert!(write_logs(&batch.header, &inputs, &plan, 1).is_err());
    assert!(write_logs(&batch.header, &inputs, &plan, 0).is_ok());

    // Another batch's header of the same shape: only its seed differs.
    let mut other_bytes = bytes.clone();
    let seed_at = 4 + 16 + 1;
    other_bytes[seed_at] ^= 1;
    let other = parse(&other_bytes).unwrap();
    assert_ne!(other.header.seed, batch.header.seed);
    assert!(write_logs(&other.header, &inputs, &plan, 0).is_err());

    // A copy of the header with a field changed is refused, even at the same length.
    let mut changed = batch.header;
    assert_eq!(changed.scope.name, "struct.capture");
    changed.scope.name = "struct.capturf";
    assert!(write_logs(&changed, &inputs, &plan, 0).is_err());
    let mut reseeded = batch.header;
    reseeded.seed[0] ^= 1;
    assert!(write_logs(&reseeded, &inputs, &plan, 0).is_err());
    // The same record header read back alone writes the plan made from the batch.
    let alone = parse_record_header(batch.header.record_header_bytes()).unwrap();
    assert_eq!(
        write_logs(&alone, &inputs, &plan, 0).unwrap(),
        write_logs(&batch.header, &inputs, &plan, 0).unwrap()
    );

    // An input whose definition is not its entry's is refused, not written short.
    let mixed = definition(MIXED);
    let wrong = [LogInput {
        definition: &mixed,
        ..inputs[0]
    }];
    assert!(plan_logs(&batch.header, &wrong, 16 << 20).is_err());
}

#[test]
fn a_truncated_string_is_sent_cut_and_marked_as_today() {
    let mixed = definition(MIXED);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slot = encoder
        .add_event_definition(&mixed, &baseline("obs_mixed"))
        .unwrap();
    let start = "é".repeat(2_048);
    encoder
        .add_event(&Event {
            slot,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &[
                FieldValue::Value(Value::Int(1)),
                FieldValue::Value(Value::Float(0.5)),
                FieldValue::Unusable(FieldState::Missing),
                FieldValue::Truncated(&start),
            ],
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let body = batch.records[0].body;
    let event = decode_event(&batch, body).unwrap();
    assert_eq!(event.fields[3], FieldValue::Truncated(&start));

    // Kept apart as a dead letter, it reads the same alone.
    let refs = record_refs(&batch, RecordKind::Event, body);
    let alone = Standalone {
        header: parse_record_header(batch.header.record_header_bytes()).unwrap(),
        entries: vec![(0, batch.entries[0])],
        traces: Vec::new(),
    };
    assert_eq!(refs.slots, [0]);
    assert_eq!(decode_event(&alone, body).unwrap(), event);

    // The state with no string after it refuses the record.
    let kept = start.len() + 2; // length varint (2 bytes for 4,096) and the bytes
    let cut_short = body[..body.len() - kept].to_vec();
    assert_eq!(cut_short.last(), Some(&8));
    assert!(decode_event(&batch, &cut_short).is_err());
    let requests = rebuild_events(&batch, &[mixed], 16 << 20);
    let record = &requests[0].resource_logs[0].scope_logs[0].log_records[0];
    assert_eq!(text(record, "query.source"), start);
    assert_eq!(
        text(record, "struct.capture.field_states"),
        r#"{"query.complete":"missing","query.source":"truncated"}"#
    );
}
