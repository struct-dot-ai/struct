use sil_core::{
    compile_artifact, compile_definition, parse, prepare_definition, Code, CompiledDefinition,
    Diagnostic, Runtime, MAX_DEFINITION_BYTES,
};

const TARGET: &str = r#"{"module":"example.org/sensors","symbol":"Sample"}"#;
const EVENT: &str = r#"{"event":{"name":"sensor.sample","attributes":{"reading":{"field":"v"}}}}"#;

fn point(event: &str, kind: &str, read: &str, condition: &str, emit: &str) -> String {
    format!(
        r#"{{"target":{TARGET},"at":{{"event":"{event}"}},
        "capture":{{"v":{{"read":"{read}","type":"{kind}"}}}},
        "when":{condition},"emit":{emit}}}"#
    )
}

fn preview(output: &str) -> String {
    format!(
        r#"{{"metrics":[{{"name":"observation_preview","type":"counter","unit":"{{match}}",
        "value":1,"attributes":{{"observation_preview.id":"sample-1",
        "observation_preview.observation_id":"sensor","observation_preview.output":"{output}"}}}}]}}"#
    )
}

fn compile(source: &str) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    compile_definition(&parse(source.as_bytes()).unwrap(), Runtime::Go)
}

fn replay(source: &str) -> CompiledDefinition {
    let compiled = compile(source).unwrap();
    let stored = compiled.new_artifact().unwrap().to_value().to_json();
    prepare_definition(stored.as_bytes()).unwrap();
    assert_eq!(compile_artifact(stored.as_bytes()).unwrap(), compiled);
    compiled
}

fn unsupported(source: &str, path: &str) {
    let errors = compile(source).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|error| error.code == Code::UnsupportedOnRuntime
                && error.path.as_deref() == Some(path)),
        "{errors:?}"
    );
}

#[test]
fn entry_conditions_keep_scalar_types_and_limits() {
    let entry = |kind, condition: &str| point("enter", kind, "args['input']", condition, EVENT);
    for (kind, condition) in [
        (
            "int",
            r#"{"and":[{"gt":[{"field":"v"},-1]},{"le":[3,{"field":"v"}]}]}"#,
        ),
        (
            "float",
            r#"{"or":[{"ge":[{"field":"v"},1.5]},{"lt":[{"field":"v"},0.0]}]}"#,
        ),
        ("bool", r#"{"not":{"ne":[false,{"field":"v"}]}}"#),
        ("string", r#"{"eq":[{"field":"v"},"warm"]}"#),
    ] {
        let compiled = replay(&entry(kind, condition));
        assert_eq!(compiled.requirements.read_roots, ["args"]);
        assert_eq!(compiled.output_paths, ["/emit/event"]);
    }
    let zero = entry("float", r#"{"eq":[{"field":"v"},0.0]}"#);
    assert_ne!(
        replay(&zero).content_digest,
        replay(&zero.replace("0.0", "-0.0")).content_digest
    );
    for (kind, condition) in [
        ("int", r#"{"gt":[{"field":"v"},0.0]}"#),
        ("float", r#"{"eq":[{"field":"v"},0]}"#),
        ("string", r#"{"ge":[{"field":"v"},"hot"]}"#),
        ("bool", r#"{"lt":[true,{"field":"v"}]}"#),
        ("int", r#"{"eq":[{"field":"v"},{"field":"v"}]}"#),
        ("int", r#"{"present":{"field":"v"}}"#),
    ] {
        unsupported(&entry(kind, condition), "/when");
    }
    let literal = |s| entry("string", &format!(r#"{{"ne":["{s}",{{"field":"v"}}]}}"#));
    let limit = "µ".repeat(2048);
    replay(&literal(&limit));
    unsupported(&literal(&format!("{limit}a")), "/when");
    let leaf = r#"{"eq":[{"field":"v"},2]}"#;
    let clauses = |n| entry("int", &format!(r#"{{"or":[{}]}}"#, vec![leaf; n].join(",")));
    replay(&clauses(31));
    assert_eq!(
        compile(&clauses(32)).unwrap_err()[0].code,
        Code::ConditionOperationLimit
    );
    let nested = |n| {
        entry(
            "int",
            &format!("{}{leaf}{}", r#"{"not":"#.repeat(n), "}".repeat(n)),
        )
    };
    replay(&nested(15));
    assert_eq!(
        compile(&nested(16)).unwrap_err()[0].code,
        Code::ExpressionDepthLimit
    );
}

#[test]
fn completion_events_identify_the_return_without_relabelling_the_preview() {
    for (phase, read, label) in [
        ("return", "result", "return"),
        ("unwind", "result['2']", "error_return"),
    ] {
        let sample = |emit: &str| point(phase, "int", read, r#"{"ne":[{"field":"v"},0]}"#, emit);
        let compiled = replay(&sample(EVENT));
        assert_eq!(compiled.requirements.points, [phase]);
        assert_eq!(compiled.requirements.read_roots, ["result"]);
        let tagged = EVENT.replace(
            r#""reading""#,
            &format!(r#""observation.go.completion":"{label}","reading""#),
        );
        assert_eq!(compiled, replay(&sample(&tagged)));
        assert!(compiled
            .definition()
            .unwrap()
            .to_json()
            .contains(&format!(r#""observation.go.completion":"{label}""#)));
        unsupported(&sample(&tagged.replace(label, "panic")), "/emit");
        unsupported(&sample(r#"{"event":{"name":"empty"}}"#), "/emit");
        let counting = replay(&sample(&preview("/emit/event")));
        assert_eq!(counting.output_paths, ["/emit/metrics/0"]);
        assert!(!counting
            .definition()
            .unwrap()
            .to_json()
            .contains("observation.go.completion"));
    }
}

#[test]
fn completion_label_does_not_count_against_the_authored_byte_limit_on_reload() {
    let source = point(
        "return",
        "bool",
        "result",
        r#"{"eq":[{"field":"v"},true]}"#,
        EVENT,
    );
    let compact = parse(source.as_bytes()).unwrap().to_json();
    let full = compact.replace(
        "sensor.sample",
        &"s".repeat(MAX_DEFINITION_BYTES - compact.len() + "sensor.sample".len()),
    );
    assert_eq!(full.len(), MAX_DEFINITION_BYTES);
    replay(&full);
}

#[test]
fn each_point_reads_only_its_own_scalar() {
    let reading = |phase, read| point(phase, "int", read, r#"{"eq":[{"field":"v"},9]}"#, EVENT);
    for bad in [
        "result",
        "args['input'].count",
        "args['_']",
        "args['input']['0']",
    ] {
        unsupported(&reading("enter", bad), "/capture/v");
    }
    for phase in ["return", "unwind"] {
        replay(&reading(phase, "result['4294967295']"));
        for bad in [
            "args['input']",
            "exception.type",
            "result.value",
            "result['0']['1']",
            "result['01']",
            "result['+1']",
            "result['-1']",
            "result['4294967296']",
        ] {
            unsupported(&reading(phase, bad), "/capture/v");
        }
        let two = reading(phase, "result").replace(
            r#""capture":{"#,
            r#""capture":{"extra":{"read":"result","type":"bool"},"#,
        );
        unsupported(&two, "/capture");
    }
}

#[test]
fn numeric_results_and_counting_copies_have_distinct_metric_shapes() {
    let positive = r#"{"gt":[{"field":"v"},0]}"#;
    let active = r#"{"eq":[{"field":"v"},true]}"#;
    let copy = preview("/emit/metrics/0");
    for instrument in ["counter", "up_down_counter", "gauge", "histogram"] {
        let metric = format!(
            r#"{{"metrics":[{{"type":"{instrument}","name":"sensor.readings","unit":"1",
              "value":{{"field":"v"}},"attributes":{{"sensor.mode":"test"}}}}]}}"#
        );
        for (phase, kind, read, condition) in [
            ("return", "int", "result", positive),
            (
                "unwind",
                "float",
                "result['1']",
                r#"{"gt":[{"field":"v"},0.0]}"#,
            ),
        ] {
            let source = |emit| point(phase, kind, read, condition, emit);
            let measured = replay(&source(&metric));
            let counted = replay(&source(&copy));
            assert_ne!(measured.content_digest, counted.content_digest);
            for compiled in [measured, counted] {
                assert_eq!(compiled.requirements.points, [phase]);
                assert_eq!(compiled.requirements.read_roots, ["result"]);
                assert_eq!(compiled.output_paths, ["/emit/metrics/0"]);
                assert!(!compiled
                    .definition()
                    .unwrap()
                    .to_json()
                    .contains("observation.go.completion"));
            }
        }
        for output in [&metric, &copy] {
            unsupported(
                &point("enter", "int", "args['n']", positive, output),
                "/emit",
            );
        }
        unsupported(&point("return", "bool", "result", active, &metric), "/emit");
        for invalid in [
            metric.replace("sensor.readings", "observation_preview"),
            metric.replace("sensor.readings", "OBSERVATION_PREVIEW"),
            metric.replace("sensor.mode", "Observation_Preview.id"),
            metric.replace(r#""test""#, r#"{"field":"v"}"#),
            metric.replace(r#""test""#, "0"),
            metric.replace(r#"{"field":"v"}"#, "1"),
            metric.replace(r#""value":"#, r#""when":{"eq":[{"field":"v"},1]},"value":"#),
        ] {
            unsupported(
                &point("return", "int", "result", positive, &invalid),
                "/emit",
            );
        }
    }
}

#[test]
fn counting_copies_require_the_exact_reserved_counter() {
    let copy = preview("/emit/metrics/0");
    for invalid in [
        copy.replace("sample-1", ""),
        copy.replace("/emit/metrics/0", "/emit/metrics/1"),
        copy.replace("observation_preview.id", "custom.id"),
        copy.replace("observation_preview\"", "OBSERVATION_PREVIEW\""),
        copy.replace("counter", "gauge"),
        copy.replace("{match}", "1"),
        copy.replace(r#""value":1"#, r#""value":1.0"#),
    ] {
        unsupported(
            &point(
                "return",
                "int",
                "result",
                r#"{"eq":[{"field":"v"},2]}"#,
                &invalid,
            ),
            "/emit",
        );
    }
}

const SPAN: &str = r#"{"span":{"name":"sensor.sample","kind":"internal","parent":"root",
    "attributes":{"sensor.channel":{"field":"channel"}}}}"#;
const UPDATE: &str =
    r#"{"span_update":{"target":"observation","attributes":{"reading":{"field":"v"}}}}"#;

fn paired(emit: &str, on: Option<(&str, &str)>) -> String {
    let rule = on.map(|(phase, action)| format!(
        r#","on":[{{"at":{{"event":"{phase}"}},"capture":{{"v":{{"type":"float","read":"result['1']"}}}},
        "when":{{"ge":[{{"field":"v"}},0.0]}},"emit":{action}}}]"#
    )).unwrap_or_default();
    format!(
        r#"{{"target":{TARGET},"start":{{"at":{{"event":"enter"}},
        "capture":{{"channel":{{"read":"args['channel']","type":"string"}}}},
        "when":{{"ne":[{{"field":"channel"}},"disabled"]}}}},
        "end":{{"events":["return","unwind"]}},"emit":{emit}{rule}}}"#
    )
}

#[test]
fn a_span_can_add_one_result_from_its_own_call() {
    let start = replay(&paired(SPAN, None));
    assert_eq!(start.requirements.read_roots, ["args"]);
    assert_eq!(start.output_paths, ["/emit/span"]);
    for phase in ["return", "unwind"] {
        let source = paired(&SPAN.replace("root", "current"), Some((phase, UPDATE)));
        let compiled = replay(&source);
        assert_eq!(compiled.requirements.points, ["enter", "return", "unwind"]);
        assert_eq!(compiled.requirements.read_roots, ["args", "result"]);
        assert_eq!(
            compiled.output_paths,
            ["/emit/span", "/on/0/emit/span_update"]
        );
        assert!(!compiled
            .definition()
            .unwrap()
            .to_json()
            .contains("observation.go.completion"));
        for invalid in [
            source.replace("args['channel']", "args['channel'].name"),
            source.replace("result['1']", "result['01']"),
            source.replace("result['1']", "result.temp"),
            source.replace("0.0", "0"),
            source.replace(r#""observation""#, r#""current""#),
            source.replace(
                r#""target":"observation""#,
                r#""target":"observation","name":"renamed""#,
            ),
            source.replace(
                r#""target":"observation""#,
                r#""target":"observation","status":{"code":"ok"}"#,
            ),
            source.replace(
                r#""reading":{"field":"v"}"#,
                r#""reading":{"field":"channel"}"#,
            ),
            source.replace(
                r#""ge":[{"field":"v"},0.0]"#,
                r#""eq":[{"field":"channel"},"enabled"]"#,
            ),
        ] {
            unsupported(&invalid, "");
        }
    }
    unsupported(&paired(SPAN, Some(("enter", UPDATE))), "");
    let other_end = paired(SPAN, None).replace(r#""return","unwind""#, r#""after","unwind""#);
    assert_eq!(
        compile(&other_end).unwrap_err()[0].code,
        Code::InvalidPairBoundaries
    );
    let condition = r#"{"ne":[{"field":"v"},7]}"#;
    for update in [UPDATE.to_owned(), UPDATE.replace("observation", "current")] {
        unsupported(
            &point("return", "int", "result", condition, &update),
            "/emit",
        );
    }
}

#[test]
fn paired_previews_only_count_matching_outputs_of_one_observation() {
    let start = preview("/emit/span");
    let update = preview("/on/0/emit/span_update");
    assert_eq!(
        replay(&paired(&start, None)).output_paths,
        ["/emit/metrics/0"]
    );
    let count = |emit, action| paired(emit, Some(("return", action)));
    let copy = replay(&count(&start, &update));
    assert_eq!(
        copy.output_paths,
        ["/emit/metrics/0", "/on/0/emit/metrics/0"]
    );
    assert_eq!(copy.requirements.read_roots, ["args", "result"]);
    for invalid in [
        count(SPAN, &update),
        count(&start, UPDATE),
        count(&preview("/emit/event"), &update),
        count(&start, &preview("/on/0/emit/event")),
        count(&start, &update.replace("sample-1", "sample-2")),
        count(&start, &update.replace("sensor", "other")),
    ] {
        unsupported(&invalid, "");
    }
}
