//! Resolve a span's contributions into one OTLP span.

use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::trace::v1::Span as OtlpSpan;
use struct_observation_codec::format2::{
    check_span, check_span_signature, decode_span, parse, plan_traces, write_traces, BatchEncoder,
    Completion, Contribution, Link, RecordError, Span, StatusCode, TraceInput, Trailer,
};
use struct_observation_codec::{Binding, FieldState, FieldValue, SpanDefinition, Value};

use crate::common::*;

const CREATOR: &str = r#"{"version":1,"kind":"span","definition_id":"def_a","output_id":"out_start","span_kind":"server","span_name":{"literal":"checkout"},"fields":[{"name":"user","type":"string"},{"name":"items","type":"int"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;
const RENAME: &str = r#"{"version":1,"kind":"span","definition_id":"def_a","output_id":"out_rename","span_kind":null,"span_name":{"field":"struct.span.name"},"fields":[{"name":"struct.span.name","type":"string"},{"name":"items","type":"int"},{"name":"note","type":"string"}],"static":[{"name":"region","type":"string","value":"eu"}]}"#;
const PLAIN: &str = r#"{"version":1,"kind":"span","definition_id":"def_b","output_id":"out_plain","span_kind":null,"span_name":null,"fields":[{"name":"user","type":"string"}],"static":[]}"#;

fn attribute<'a>(span: &'a OtlpSpan, key: &str) -> Option<&'a any_value::Value> {
    span.attributes
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref()?.value.as_ref())
}

fn string(span: &OtlpSpan, key: &str) -> String {
    match attribute(span, key) {
        Some(any_value::Value::StringValue(text)) => text.clone(),
        other => panic!("{key} is {other:?}"),
    }
}

#[test]
fn contributions_resolve_into_one_span_as_today() {
    let creator = span_definition(CREATOR);
    let rename = span_definition(RENAME);
    let plain = span_definition(PLAIN);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_span_definition(
            &creator,
            &binding(
                "obs_checkout",
                None,
                3,
                Some(("shop.checkout", "/app/shop.py", 10)),
            ),
        )
        .unwrap();
    // The updater's binding has a function but no file or line: code.* is taken key by key.
    let r = encoder
        .add_span_definition(
            &rename,
            &Binding {
                code_file_path: None,
                code_line_number: None,
                ..binding("obs_checkout", None, 3, Some(("shop.pay", "", 0)))
            },
        )
        .unwrap();
    let p = encoder
        .add_span_definition(&plain, &binding("obs_other", Some("ov_1"), 9, None))
        .unwrap();
    let long = "n".repeat(10);
    let links = [Link {
        trace_id: TRACE,
        span_id: SPAN_ID,
        trace_state: "a=1",
        flags: 1,
        attributes: &LINK_ATTRIBUTES,
    }];
    encoder
        .add_span(&Span {
            trace_id: OTHER_TRACE,
            span_id: [0x0a; 8],
            parent_span_id: None,
            flags: 0x301,
            trace_state: "vendor=2",
            start_unix_nano: BASE,
            duration_ns: 5_000,
            status_code: StatusCode::Error,
            status_message: "boom",
            completion: Completion::Stopped,
            links: &links,
            contributions: &[
                Contribution {
                    slot: c,
                    completion: Completion::Stopped,
                    fields: &[
                        FieldValue::Value(Value::Str("ada")),
                        FieldValue::Unusable(FieldState::Missing),
                    ],
                },
                // Renames the span and sets items; note is cut.
                Contribution {
                    slot: r,
                    completion: Completion::Ended,
                    fields: &[
                        FieldValue::Value(Value::Str("checkout.paid")),
                        FieldValue::Value(Value::Int(3)),
                        FieldValue::Truncated(&long),
                    ],
                },
                // An empty captured name sets none; user goes unread here, so ada stays.
                Contribution {
                    slot: r,
                    completion: Completion::Ended,
                    fields: &[
                        FieldValue::Value(Value::Str("")),
                        FieldValue::Unusable(FieldState::Null),
                        FieldValue::Unusable(FieldState::Redacted),
                    ],
                },
                Contribution {
                    slot: p,
                    completion: Completion::Ended,
                    fields: &[FieldValue::Unusable(FieldState::BlockedRead)],
                },
            ],
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild(&batch, &[&creator, &rename, &plain], 16 << 20);
    let [span] = spans(&requests)[..] else {
        panic!("one span")
    };
    // The last name set, from a capture; the creator's kind.
    assert_eq!(span.name, "checkout.paid");
    assert_eq!(span.kind, 2);
    assert_eq!(span.flags, 0x301);
    assert_eq!(span.trace_state, "vendor=2");
    assert!(span.parent_span_id.is_empty());
    assert_eq!(span.end_time_unix_nano - span.start_time_unix_nano, 5_000);
    let status = span.status.as_ref().unwrap();
    assert_eq!((status.code, status.message.as_str()), (2, "boom"));
    assert_eq!(span.links.len(), 1);
    assert_eq!(span.links[0].trace_state, "a=1");
    assert_eq!(span.links[0].attributes.len(), 1);
    // The name carrier is never an attribute. Later writes win, in first-set order; a later
    // absence never removes a value.
    let keys: Vec<&str> = span.attributes.iter().map(|kv| kv.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "user",
            "region",
            "items",
            "note",
            "code.function.name",
            "code.file.path",
            "code.line.number",
            "struct.capture.metadata_version",
            "struct.capture.completion",
            "struct.capture.completion_reason",
            "struct.capture.refs",
            "struct.capture.field_states",
        ]
    );
    assert_eq!(string(span, "user"), "ada");
    assert_eq!(string(span, "region"), "eu");
    assert_eq!(
        attribute(span, "items"),
        Some(&any_value::Value::IntValue(3))
    );
    assert_eq!(string(span, "note"), long);
    assert_eq!(string(span, "code.function.name"), "shop.pay");
    assert_eq!(string(span, "code.file.path"), "/app/shop.py");
    assert_eq!(
        attribute(span, "code.line.number"),
        Some(&any_value::Value::IntValue(10))
    );
    assert_eq!(string(span, "struct.capture.completion"), "incomplete");
    assert_eq!(string(span, "struct.capture.completion_reason"), "stopped");
    // items was set after its absence, so it has no state; note was cut.
    assert_eq!(
        string(span, "struct.capture.field_states"),
        r#"{"note":"truncated"}"#
    );
    // One ref per contributing output; the repeated update counted once; the creator's last.
    assert_eq!(
        string(span, "struct.capture.refs"),
        r#"[{"completion":"complete","definition_id":"def_a","observation_id":"obs_checkout","output_id":"out_rename","owner":{"kind":"baseline"},"publication_revision":3},{"completion":"complete","definition_id":"def_b","observation_id":"obs_other","output_id":"out_plain","owner":{"kind":"overlay","overlay_id":"ov_1"},"publication_revision":9},{"completion":"incomplete","completion_reason":"stopped","definition_id":"def_a","observation_id":"obs_checkout","output_id":"out_start","owner":{"kind":"baseline"},"publication_revision":3}]"#
    );
}

#[test]
fn a_name_never_given_a_value_keeps_its_last_state() {
    let creator = span_definition(CREATOR);
    let plain = span_definition(PLAIN);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_span_definition(&creator, &binding("obs", None, 1, None))
        .unwrap();
    let p = encoder
        .add_span_definition(&plain, &binding("obs", None, 1, None))
        .unwrap();
    let fields = [
        FieldValue::Unusable(FieldState::Missing),
        FieldValue::Unusable(FieldState::Null),
    ];
    encoder
        .add_span(&Span {
            trace_id: TRACE,
            span_id: [1; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: BASE,
            duration_ns: 1,
            status_code: StatusCode::Unset,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &[
                Contribution {
                    slot: c,
                    completion: Completion::Ended,
                    fields: &fields,
                },
                Contribution {
                    slot: p,
                    completion: Completion::Ended,
                    fields: &[FieldValue::Unusable(FieldState::Redacted)],
                },
            ],
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild(&batch, &[&creator, &plain], 16 << 20);
    let [span] = spans(&requests)[..] else {
        panic!("one span")
    };
    assert_eq!(span.name, "checkout");
    assert_eq!(
        string(span, "struct.capture.field_states"),
        r#"{"items":"null","user":"redacted"}"#
    );
    assert_eq!(string(span, "struct.capture.completion"), "complete");
    assert!(attribute(span, "struct.capture.completion_reason").is_none());
    assert!(attribute(span, "code.function.name").is_none());
}

/// Once a contribution has carried a field state, the span keeps `struct.capture.field_states`,
/// as `{}` after a later value clears the last one, as today's path does; a span that never
/// carried one has no such attribute.
#[test]
fn field_states_once_written_stay_as_an_empty_map() {
    let creator = span_definition(CREATOR);
    let plain = span_definition(PLAIN);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_span_definition(&creator, &binding("obs", None, 1, None))
        .unwrap();
    let p = encoder
        .add_span_definition(&plain, &binding("obs", None, 1, None))
        .unwrap();
    let missing_user = [
        FieldValue::Unusable(FieldState::Missing),
        FieldValue::Value(Value::Int(3)),
    ];
    let both = [
        FieldValue::Value(Value::Str("bea")),
        FieldValue::Value(Value::Int(3)),
    ];
    let user = [FieldValue::Value(Value::Str("ann"))];
    for (id, creator_fields) in [(1u8, &missing_user[..]), (2, &both[..])] {
        encoder
            .add_span(&Span {
                trace_id: TRACE,
                span_id: [id; 8],
                parent_span_id: None,
                flags: 1,
                trace_state: "",
                start_unix_nano: BASE,
                duration_ns: 1,
                status_code: StatusCode::Unset,
                status_message: "",
                completion: Completion::Ended,
                links: &[],
                contributions: &[
                    Contribution {
                        slot: c,
                        completion: Completion::Ended,
                        fields: creator_fields,
                    },
                    Contribution {
                        slot: p,
                        completion: Completion::Ended,
                        fields: &user,
                    },
                ],
            })
            .unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild(&batch, &[&creator, &plain], 16 << 20);
    let [cleared, never] = spans(&requests)[..] else {
        panic!("two spans")
    };
    assert_eq!(string(cleared, "user"), "ann");
    assert_eq!(string(cleared, "struct.capture.field_states"), "{}");
    assert_eq!(string(never, "user"), "ann");
    assert!(attribute(never, "struct.capture.field_states").is_none());
}

/// A span definition whose fields are `names`, all strings: a creator, or a plain update.
fn wide_definition(output_id: &str, creator: bool, names: &[String]) -> SpanDefinition {
    let fields: Vec<String> = names
        .iter()
        .map(|name| format!(r#"{{"name":"{name}","type":"string"}}"#))
        .collect();
    let (kind, name) = if creator {
        (r#""server""#, r#"{"literal":"wide"}"#)
    } else {
        ("null", "null")
    };
    span_definition(&format!(
        r#"{{"version":1,"kind":"span","definition_id":"def_wide","output_id":"{output_id}","span_kind":{kind},"span_name":{name},"fields":[{}],"static":[]}}"#,
        fields.join(",")
    ))
}

/// One span: each definition's contribution with every field missing. Its field states as
/// rebuilt.
fn missing_everywhere(definitions: &[&SpanDefinition]) -> String {
    let missing: Vec<Vec<FieldValue<'_>>> = definitions
        .iter()
        .map(|definition| {
            vec![FieldValue::Unusable(FieldState::Missing); definition.fields().len()]
        })
        .collect();
    states_of(definitions, &missing)
}

/// One span: each definition's contribution with its `fields`. Its field states as rebuilt.
fn states_of(definitions: &[&SpanDefinition], missing: &[Vec<FieldValue<'_>>]) -> String {
    string(
        &rebuilt_span(definitions, missing),
        "struct.capture.field_states",
    )
}

/// One span: each definition's contribution with its `fields`, rebuilt.
fn rebuilt_span(definitions: &[&SpanDefinition], missing: &[Vec<FieldValue<'_>>]) -> OtlpSpan {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slots: Vec<u64> = definitions
        .iter()
        .map(|definition| {
            encoder
                .add_span_definition(definition, &binding("obs", None, 1, None))
                .unwrap()
        })
        .collect();
    let contributions: Vec<Contribution<'_>> = slots
        .iter()
        .zip(missing)
        .map(|(slot, fields)| Contribution {
            slot: *slot,
            completion: Completion::Ended,
            fields,
        })
        .collect();
    encoder
        .add_span(&Span {
            trace_id: TRACE,
            span_id: [1; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: BASE,
            duration_ns: 1,
            status_code: StatusCode::Unset,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &contributions,
        })
        .unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let requests = rebuild(&batch, definitions, 16 << 20);
    let [span] = spans(&requests)[..] else {
        panic!("one span")
    };
    span.clone()
}

/// A span's refs are one per contributing output, all of them, as the native spans addendum
/// decides: not bounded to 128 refs or 16 KiB, as today's `_span_ref` bounds them.
#[test]
fn a_spans_refs_are_not_bounded_as_todays_are() {
    let outputs: Vec<SpanDefinition> = (0..129)
        .map(|index| wide_definition(&format!("out_{index:03}"), index == 0, &[]))
        .collect();
    let definitions: Vec<&SpanDefinition> = outputs.iter().collect();
    let fields = vec![Vec::new(); definitions.len()];
    let refs = string(&rebuilt_span(&definitions, &fields), "struct.capture.refs");
    assert_eq!(refs.matches(r#""output_id":"#).count(), 129);
    assert!(refs.len() > 16 * 1024, "{}", refs.len());
}

fn missing_map(names: &[String]) -> String {
    let mut sorted = names.to_vec();
    sorted.sort();
    let entries: Vec<String> = sorted
        .iter()
        .map(|name| format!(r#""{name}":"missing""#))
        .collect();
    format!("{{{}}}", entries.join(","))
}

/// Each contribution's map is bounded as today's path bounds it: a map that would pass 16 KiB is
/// not written, and the last one written stands.
#[test]
fn a_field_state_map_past_16_kib_leaves_the_last_one_written() {
    let names = |prefix: char| -> Vec<String> {
        (0..64)
            .map(|index| format!("{prefix}{index:02}.{}", "x".repeat(200)))
            .collect()
    };
    let (first, second) = (names('a'), names('b'));
    let creator = wide_definition("out_wide", true, &first);
    let update = wide_definition("out_more", false, &second);
    let states = missing_everywhere(&[&creator, &update]);
    assert_eq!(states, missing_map(&first));
    assert!(states.len() > 13_000 && states.len() <= 16 * 1024);
}

/// The same for the count: a map of 129 states is not written, and the 128 before it stand.
/// A value set by a contribution whose own map was too large still clears its name at the span's
/// end, as `_end`'s last `_span_ref` does; the rejected map's new states are not brought back.
#[test]
fn the_spans_end_clears_a_name_valued_by_a_rejected_write() {
    let first: Vec<String> = (0..128).map(|index| format!("a{index:03}")).collect();
    let more: Vec<String> = ["a000", "b", "c"].map(str::to_owned).to_vec();
    let creator = wide_definition("out_wide", true, &first);
    let update = wide_definition("out_more", false, &more);
    let fields = vec![
        vec![FieldValue::Unusable(FieldState::Missing); first.len()],
        vec![
            FieldValue::Value(Value::Str("now-real")),
            FieldValue::Unusable(FieldState::Missing),
            FieldValue::Unusable(FieldState::Missing),
        ],
    ];
    assert_eq!(
        states_of(&[&creator, &update], &fields),
        missing_map(&first[1..])
    );
}

#[test]
fn a_field_state_map_past_128_states_leaves_the_last_one_written() {
    let first: Vec<String> = (0..128).map(|index| format!("a{index:03}")).collect();
    let extra = vec!["b".to_owned()];
    let creator = wide_definition("out_wide", true, &first);
    let update = wide_definition("out_more", false, &extra);
    assert_eq!(
        missing_everywhere(&[&creator, &update]),
        missing_map(&first)
    );
}

#[test]
fn a_span_is_a_creator_then_updates_under_span_entries() {
    let creator = span_definition(CREATOR);
    let plain = span_definition(PLAIN);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_span_definition(&creator, &binding("obs", None, 1, None))
        .unwrap();
    let p = encoder
        .add_span_definition(&plain, &binding("obs", None, 1, None))
        .unwrap();
    let span = |contributions| Span {
        trace_id: TRACE,
        span_id: [1; 8],
        parent_span_id: None,
        flags: 1,
        trace_state: "",
        start_unix_nano: BASE,
        duration_ns: 1,
        status_code: StatusCode::Unset,
        status_message: "",
        completion: Completion::Ended,
        links: &[],
        contributions,
    };
    let creator_fields = [
        FieldValue::Value(Value::Str("ada")),
        FieldValue::Value(Value::Int(1)),
    ];
    let plain_fields = [FieldValue::Value(Value::Str("bo"))];
    let started = [Contribution {
        slot: c,
        completion: Completion::Ended,
        fields: &creator_fields,
    }];
    let update_first = [
        Contribution {
            slot: p,
            completion: Completion::Ended,
            fields: &plain_fields,
        },
        Contribution {
            slot: c,
            completion: Completion::Ended,
            fields: &creator_fields,
        },
    ];
    encoder.add_span(&span(&started)).unwrap();
    encoder.add_span(&span(&update_first)).unwrap();
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let decoded: Vec<_> = batch
        .records
        .iter()
        .map(|record| decode_span(&batch, record.body).unwrap())
        .collect();
    assert_eq!(check_span(&decoded[0], &[&creator]), Ok(()));
    assert_eq!(
        check_span(&decoded[1], &[&plain, &creator]),
        Err(RecordError::SignatureMismatch)
    );
    assert_eq!(
        check_span(&decoded[0], &[&creator, &plain]),
        Err(RecordError::SignatureMismatch),
        "one definition per contribution"
    );
    let (creator_entry, plain_entry) = (&batch.entries[c as usize], &batch.entries[p as usize]);
    assert_eq!(check_span_signature(creator_entry, &creator), Ok(()));
    assert_eq!(
        check_span_signature(plain_entry, &creator),
        Err(RecordError::SignatureMismatch)
    );
    // An input whose roles are wrong is refused by the rebuild too.
    let wrong = [(plain_entry, &plain), (creator_entry, &creator)];
    let input = [TraceInput {
        span: &decoded[1],
        contributions: &wrong,
    }];
    assert!(plan_traces(&batch.header, &input, 1 << 20).is_err());
}

#[test]
fn requests_are_cut_by_size_at_the_same_spans_every_time() {
    let creator = span_definition(CREATOR);
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let c = encoder
        .add_span_definition(&creator, &binding("obs", None, 1, None))
        .unwrap();
    let long = "u".repeat(3_000);
    let fields = [
        FieldValue::Value(Value::Str("ada")),
        FieldValue::Value(Value::Int(1)),
    ];
    let long_fields = [
        FieldValue::Value(Value::Str(&long)),
        FieldValue::Value(Value::Int(1)),
    ];
    for index in 0..30u8 {
        let contributions = [Contribution {
            slot: c,
            completion: Completion::Ended,
            fields: if index == 29 { &long_fields } else { &fields },
        }];
        encoder
            .add_span(&Span {
                trace_id: TRACE,
                span_id: [index + 1; 8],
                parent_span_id: None,
                flags: 1,
                trace_state: "",
                start_unix_nano: BASE,
                duration_ns: 1,
                status_code: StatusCode::Unset,
                status_message: "",
                completion: Completion::Ended,
                links: &[],
                contributions: &contributions,
            })
            .unwrap();
    }
    let bytes = encoder.finish(&Trailer::default()).unwrap();
    let batch = parse(&bytes).unwrap();
    let decoded: Vec<_> = batch
        .records
        .iter()
        .map(|record| decode_span(&batch, record.body).unwrap())
        .collect();
    let entry = &batch.entries[c as usize];
    let contributions = [(entry, &creator)];
    let inputs: Vec<TraceInput<'_, '_>> = decoded
        .iter()
        .map(|span| TraceInput {
            span,
            contributions: &contributions,
        })
        .collect();
    let cap = 2_048;
    let plan = plan_traces(&batch.header, &inputs, cap).unwrap();
    assert_eq!(plan.too_large().collect::<Vec<_>>(), [29]);
    assert!(plan.request_count() > 1);
    let carried: Vec<usize> = (0..plan.request_count())
        .flat_map(|request| plan.request_inputs(request).collect::<Vec<_>>())
        .collect();
    assert_eq!(carried, (0..29).collect::<Vec<_>>());
    for index in 0..plan.request_count() {
        let request = write_traces(&batch.header, &inputs, &plan, index).unwrap();
        assert!(request.len() <= cap);
        assert_eq!(Some(request.len()), plan.request_len(index));
    }
    // Fewer inputs than the plan was made from are refused.
    assert!(write_traces(&batch.header, &inputs[..2], &plan, 0).is_err());
    assert!(plan_traces(&batch.header, &inputs, 64).is_err());
}
