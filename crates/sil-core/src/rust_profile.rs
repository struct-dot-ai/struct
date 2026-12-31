use crate::diagnostics::{Code, Diagnostic};
use crate::json::{Object, Value};
use crate::read::{Read, Step};
use crate::schema::Path;

/// The function boundaries a prepared Rust build marks: entry, every normal
/// return and the unwind path. Interior points need source the compiler doesn't keep.
pub(crate) const RUST_POINTS: [&str; 3] = ["enter", "return", "unwind"];

/// Restrict a schema-checked authored definition to what a prepared Rust build can capture. The
/// rest of the semantic stage checks it as it checks Python and Node, and reads are checked where
/// every read is, with [`unsupported_read`]. The build's receipt, not this check, proves that each
/// read value exists with its declared type.
pub(crate) fn check_authored(root: &Object, path: &Path<'_>) -> Vec<Diagnostic> {
    let mut problems = Vec::new();
    let mut found = |result: Result<(), Diagnostic>| {
        if let Err(problem) = result {
            problems.push(problem);
        }
    };
    found(only_keys(
        root,
        path,
        &[
            "target", "at", "capture", "when", "emit", "start", "on", "end",
        ],
        "A Rust definition names a Cargo target, module and function, never a build.",
    ));
    found(check_target(
        object(root.get("target")),
        &Path::Key(path, "target"),
    ));
    match object(root.get("start")) {
        None => found(check_holder(root, path, false)),
        Some(start) => {
            found(check_holder(start, &Path::Key(path, "start"), true));
            let rules = Path::Key(path, "on");
            for (index, rule) in items(root.get("on")).iter().enumerate() {
                if let Some(rule) = object(Some(rule)) {
                    found(check_holder(rule, &Path::Index(&rules, index), false));
                }
            }
            let end = object(root.get("end"));
            let ends_after = items(end.and_then(|end| end.get("events")))
                .iter()
                .any(|event| text(Some(event)) == Some("after"));
            if ends_after {
                found(Err(unsupported(
                    &Path::Key(&Path::Key(path, "end"), "events"),
                    "A Rust tracked operation ends at return and unwind, never at after.",
                )));
            }
        }
    }
    problems
}

/// One place a definition does work: a point definition, a tracked operation's start, or a rule.
fn check_holder(holder: &Object, path: &Path<'_>, starts: bool) -> Result<(), Diagnostic> {
    let at = Path::Key(path, "at");
    let message =
        "Rust captures at enter, return and unwind, the boundaries of a prepared function.";
    if let Some(point) = object(holder.get("at")) {
        only_keys(point, &at, &["event"], message)?;
        let event = text(point.get("event")).unwrap_or_default();
        if !RUST_POINTS.contains(&event) {
            return Err(unsupported(&Path::Key(&at, "event"), message));
        }
        if starts && event != "enter" {
            return Err(unsupported(
                &Path::Key(&at, "event"),
                "A Rust tracked operation starts at enter and ends at return and unwind.",
            ));
        }
    }
    let captures = Path::Key(path, "capture");
    if let Some(captures_object) = object(holder.get("capture")) {
        for (alias, capture) in captures_object.iter() {
            let capture_path = Path::Key(&captures, alias);
            if let Some(capture) = object(Some(capture)) {
                only_keys(
                    capture,
                    &capture_path,
                    &["read", "type"],
                    "A Rust capture names its read and type, never a position in a build.",
                )?;
            }
        }
    }
    Ok(())
}

/// Why a prepared Rust build can't supply `read` at `event`, if it can't. Arguments are read at
/// entry and the returned value at return, each through up to 4 named fields; an unwind reads only
/// start captures and durations. Maps, lists and indexes come in a later version.
pub(crate) fn unsupported_read(read: &Read<'_>, event: &str) -> Option<&'static str> {
    let fields = |steps: &[Step<'_>]| {
        steps
            .iter()
            .all(|step| matches!(step, Step::Stored(name) if identifier(name)))
    };
    match (read.root, read.steps.as_slice()) {
        ("locals", _) => Some(
            "Rust can't read local variables: read args at enter or result at return instead.",
        ),
        ("exception", _) => Some(
            "Rust has no exceptions: a rule at unwind reads only start captures and durations.",
        ),
        ("args", _) if event != "enter" => Some(
            "Rust reads arguments only at enter: capture them at the start of a tracked operation to use them later.",
        ),
        ("args", [Step::Key(name), steps @ ..]) if identifier(name) && fields(steps) => None,
        ("args", _) => Some(
            "Read a named argument and its named fields, such as args['self'].config.limit; map and list lookups aren't available on Rust yet.",
        ),
        ("result", steps) if fields(steps) => None,
        ("result", _) => Some(
            "Read the returned value and its named fields, such as result.status; map and list lookups aren't available on Rust yet.",
        ),
        _ => None,
    }
}

fn check_target(target: Option<&Object>, path: &Path<'_>) -> Result<(), Diagnostic> {
    let message = "A Rust target names a Cargo target, module and function, not a build.";
    let target = target.ok_or_else(|| unsupported(path, message))?;
    only_keys(target, path, &["cargo_target", "module", "symbol"], message)?;

    let cargo = text(target.get("cargo_target")).and_then(|value| value.split_once(':'));
    if !matches!(cargo, Some(("bin" | "lib", name)) if identifier(name)) {
        return Err(unsupported(
            &Path::Key(path, "cargo_target"),
            "Name the Cargo target as bin:<name> or lib:<name>, with underscores for hyphens.",
        ));
    }
    if !text(target.get("module")).is_some_and(names_module) {
        return Err(unsupported(
            &Path::Key(path, "module"),
            "Name the Rust module or type as a crate path, such as acme_jobs::retry or acme_jobs::retry::Backoff.",
        ));
    }
    if !text(target.get("symbol")).is_some_and(identifier) {
        return Err(unsupported(
            &Path::Key(path, "symbol"),
            "Name one Rust function, or one method of the type the module names.",
        ));
    }
    Ok(())
}

pub(crate) fn names_module(module: &str) -> bool {
    module.split("::").all(identifier)
}

fn identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn items(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn object(value: Option<&Value>) -> Option<&Object> {
    match value {
        Some(Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn text(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

fn only_keys(
    object: &Object,
    path: &Path<'_>,
    keys: &[&str],
    message: &str,
) -> Result<(), Diagnostic> {
    if let Some((key, _)) = object.iter().find(|(key, _)| !keys.contains(key)) {
        return Err(unsupported(&Path::Key(path, key), message));
    }
    Ok(())
}

fn unsupported(path: &Path<'_>, message: &str) -> Diagnostic {
    Diagnostic {
        code: Code::UnsupportedOnRuntime,
        message: message.into(),
        path: Some(path.pointer()),
        position: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile_definition, parse, Runtime};

    const TARGET: &str =
        r#"{"cargo_target":"bin:acme_tasks","module":"acme_tasks::worker","symbol":"schedule"}"#;
    const METHOD: &str = r#"{"cargo_target":"lib:acme_tasks","module":"acme_tasks::worker::Scheduler","symbol":"schedule"}"#;
    const ENTER: &str = r#"{"event":"enter"}"#;
    const CAPTURE: &str = r#"{"count":{"read":"args['retries_2']","type":"int"}}"#;
    const EMIT: &str = r#"{"event":{"name":"acme.task.scheduled","attributes":{"task.retries":{"field":"count"}},"requires":["count"]}}"#;

    fn definition(target: &str, at: &str, capture: &str, emit: &str) -> String {
        format!(r#"{{"target":{target},"at":{at},"capture":{capture},"emit":{emit}}}"#)
    }

    fn one_read(at: &str, read: &str, kind: &str) -> String {
        definition(
            TARGET,
            &format!(r#"{{"event":"{at}"}}"#),
            &format!(r#"{{"value":{{"read":"{read}","type":"{kind}"}}}}"#),
            r#"{"event":{"name":"acme.task.read","attributes":{"task.value":{"field":"value"}}}}"#,
        )
    }

    fn compile(input: &str) -> Result<(), Vec<Diagnostic>> {
        compile_definition(&parse(input.as_bytes()).unwrap(), Runtime::Rust).map(|_| ())
    }

    fn accept(input: &str) {
        if let Err(problems) = compile(input) {
            panic!("{input}: {problems:?}");
        }
    }

    fn refuse_as(input: &str, code: Code, path: &str) {
        let problems = compile(input).expect_err(input);
        assert!(
            problems
                .iter()
                .any(|p| p.code == code && p.path.as_deref() == Some(path)),
            "{input}: {problems:?}"
        );
    }

    fn refuse(input: &str, path: &str) {
        refuse_as(input, Code::UnsupportedOnRuntime, path);
    }

    fn tracked(end_events: &str, rules: &str) -> String {
        format!(
            r#"{{"target":{METHOD},"start":{{"at":{ENTER},"capture":{{"limit":{{"read":"args['self'].config.limit","type":"int"}}}}}},
               "end":{{"events":{end_events}}},"on":{rules}}}"#
        )
    }

    const ENDS: &str = r#"[
        {"at":{"event":"return"},"capture":{"took":{"read":"duration_s","type":"float"},"limit_at_start":{"read":"start['limit']","type":"int"}},
         "emit":{"event":{"name":"acme.task.done","attributes":{"task.limit":{"field":"limit_at_start"}}},
                 "metrics":[{"type":"histogram","name":"acme.task.duration","value":{"field":"took"},"unit":"s"}]}},
        {"at":{"event":"unwind"},"capture":{"took":{"read":"duration_s","type":"float"},"limit_at_start":{"read":"start['limit']","type":"int"}},
         "emit":{"event":{"name":"acme.task.panicked","attributes":{"task.limit":{"field":"limit_at_start"}}}}}]"#;

    #[test]
    fn accepts_methods_fields_returns_and_every_value_type() {
        accept(&definition(TARGET, ENTER, CAPTURE, EMIT));
        let method = definition(
            METHOD,
            ENTER,
            r#"{"limit":{"read":"args['self'].config.limit","type":"int"}}"#,
            r#"{"event":{"name":"acme.task.limit","attributes":{"task.limit":{"field":"limit"}}}}"#,
        );
        accept(&method);
        for (at, read, kind) in [
            ("return", "result", "string"),
            ("return", "result", "bool"),
            ("return", "result.retry.backoff.delay.seconds", "float"),
            ("enter", "args['job'].owner.team.region.name", "string"),
            ("enter", "args['ratio']", "float"),
            ("enter", "args['dry_run']", "bool"),
        ] {
            accept(&one_read(at, read, kind));
        }
        let lib = r#"{"cargo_target":"lib:acme_tasks","module":"acme_tasks","symbol":"run"}"#;
        accept(&definition(lib, ENTER, CAPTURE, EMIT));
    }

    #[test]
    fn accepts_enum_variant_names_as_strings_and_none_as_null() {
        let variant = format!(
            r#"{{"target":{METHOD},"at":{{"event":"return"}},
               "capture":{{"choice":{{"read":"result","type":"string"}}}},
               "when":{{"eq":[{{"field":"choice"}},"Exhausted"]}},
               "emit":{{"event":{{"name":"acme.task.exhausted","attributes":{{"task.backoff":{{"field":"choice"}}}}}}}}}}"#
        );
        accept(&variant);
        let none = format!(
            r#"{{"target":{METHOD},"at":{ENTER},
               "capture":{{"limit":{{"read":"args['self'].config.limit","type":"int"}}}},
               "when":{{"or":[{{"is_null":{{"field":"limit"}}}},{{"not":{{"present":{{"path":"args['self'].config.limit"}}}}}}]}},
               "emit":{{"event":{{"name":"acme.task.unlimited"}}}}}}"#
        );
        accept(&none);
        refuse_as(
            &none.replace(r#""type":"int""#, r#""type":"null""#),
            Code::JsonSchema,
            "/capture/limit/type",
        );
    }

    #[test]
    fn accepts_eight_reads_with_a_condition() {
        let captures = (0..8)
            .map(|index| format!(r#""v{index}":{{"read":"args['a{index}']","type":"int"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let input = format!(
            r#"{{"target":{TARGET},"at":{ENTER},"capture":{{{captures}}},
               "when":{{"gt":[{{"field":"v0"}},3]}},
               "emit":{{"event":{{"name":"acme.task.many","attributes":{{"task.v7":{{"field":"v7"}}}}}}}}}}"#
        );
        accept(&input);
        let nine = input.replace(
            r#""v0":"#,
            r#""v8":{"read":"args['a8']","type":"int"},"v0":"#,
        );
        assert!(compile(&nine)
            .unwrap_err()
            .iter()
            .any(|p| p.code == Code::ReadInputLimit));
    }

    #[test]
    fn checks_reads_inside_branches_conditions_and_output_conditions() {
        let read_at = |at: &str, read: &str, when: &str| {
            format!(
                r#"{{"target":{METHOD},"at":{{"event":"{at}"}},
                   "capture":{{"value":{{"read":{read},"type":"string"}}}}{when},
                   "emit":{{"event":{{"name":"acme.task.read","attributes":{{"task.value":{{"field":"value"}}}}}}}}}}"#
            )
        };
        for (at, read, when, path) in [
            (
                "enter",
                r#"{"if":{"present":{"path":"locals['x']"}},"then":{"literal":"a"},"else":{"literal":"b"}}"#,
                "",
                "/capture/value/read/if/present/path",
            ),
            (
                "enter",
                r#"{"if":{"eq":[1,1]},"then":"args['a']","else":"exception.type"}"#,
                "",
                "/capture/value/read/else",
            ),
            (
                "return",
                r#"{"if":{"is_null":{"path":"args['a']"}},"then":{"literal":"a"},"else":"result"}"#,
                "",
                "/capture/value/read/if/is_null/path",
            ),
            (
                "enter",
                r#""args['a']""#,
                r#","when":{"is_null":{"path":"args['job']['owner']"}}"#,
                "/when/is_null/path",
            ),
        ] {
            refuse(&read_at(at, read, when), path);
        }
        accept(&read_at(
            "return",
            r#"{"if":{"is_null":{"path":"result.status"}},"then":{"literal":"a"},"else":"result.status"}"#,
            r#","when":{"present":{"path":"result.status"}}"#,
        ));
        let counter = |path: &str| {
            format!(
                r#"{{"target":{METHOD},"at":{ENTER},"capture":{{"n":{{"read":"args['n']","type":"int"}}}},
                   "emit":{{"metrics":[{{"type":"counter","name":"acme.task.calls","unit":"{{{{call}}}}","value":1,
                                       "when":{{"present":{{"path":"{path}"}}}}}}]}}}}"#
            )
        };
        refuse(&counter("locals['x']"), "/emit/metrics/0/when/present/path");
        accept(&counter("args['n'].count"));
    }

    fn spanned(event: &str, read: &str) -> String {
        format!(
            r#"{{"target":{METHOD},"start":{{"at":{ENTER},"capture":{{"s":{{"read":"args['s']","type":"int"}}}}}},
               "end":{{"events":["return","unwind"]}},
               "emit":{{"span":{{"name":"acme.task","kind":"internal","parent":"current"}}}},
               "on":[{{"at":{{"event":"{event}"}},"capture":{{"v":{{"read":"{read}","type":"int"}}}},
                      "emit":{{"span_update":{{"target":"observation","attributes":{{"task.v":{{"field":"v"}}}}}}}}}}]}}"#
        )
    }

    #[test]
    fn span_creators_conflict_only_on_the_same_cargo_target() {
        let definition = |cargo_target: &str| {
            format!(
                r#"{{"target":{{"cargo_target":"{cargo_target}","module":"acme_jobs::worker","symbol":"run"}},
                   "start":{{"at":{ENTER}}},"end":{{"events":["return","unwind"]}},
                   "emit":{{"span":{{"name":"acme.run","kind":"internal","parent":"current"}}}}}}"#
            )
        };
        let document = |first: &str, second: &str| {
            format!(
                r#"{{"version":"0.1.0","runtime":"rust","observations":[
                   {{"id":"one","description":"d","versions":[{{"definition":{}}}]}},
                   {{"id":"two","description":"d","versions":[{{"definition":{}}}]}}]}}"#,
                definition(first),
                definition(second)
            )
        };
        let compiles = |text: String| crate::compile_document(text.as_bytes(), |_| {});
        assert_eq!(compiles(document("lib:acme_jobs", "bin:acme_jobs")), Ok(2));
        let problems = compiles(document("lib:acme_jobs", "lib:acme_jobs")).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::SpanConflict);
        assert_eq!(
            problems[0].path.as_deref(),
            Some("/observations/1/versions/0/definition/target")
        );

        let prepared = |cargo_target: &str| {
            let compiled = compile_definition(
                &parse(definition(cargo_target).as_bytes()).unwrap(),
                Runtime::Rust,
            )
            .unwrap();
            let artifact = compiled.new_artifact().unwrap().to_value().to_json();
            crate::prepare_definition(artifact.as_bytes()).unwrap()
        };
        let (lib, bin) = (prepared("lib:acme_jobs"), prepared("bin:acme_jobs"));
        let mut index = crate::ConfigurationIndex::default();
        index.check_observation("lib", true, &[&lib]).unwrap();
        index.check_observation("bin", true, &[&bin]).unwrap();
        let errors = index
            .check_observation("lib again", true, &[&lib])
            .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, Code::SpanConflict);
    }

    #[test]
    fn keeps_the_shared_phase_guards() {
        refuse_as(
            &one_read("enter", "result", "string"),
            Code::ResultUnavailableInPhase,
            "/capture/value/read",
        );
        refuse_as(
            &one_read("return", "duration_ns", "int"),
            Code::DurationUnavailableInPhase,
            "/capture/value/read",
        );
        refuse_as(
            &spanned("unwind", "result"),
            Code::ResultUnavailableInPhase,
            "/on/0/capture/v/read",
        );
        refuse_as(
            &spanned("return", "start['missing']"),
            Code::UnknownStartCapture,
            "/on/0/capture/v/read",
        );
        accept(&spanned("unwind", "start['s']"));
        accept(&spanned("return", "duration_ns"));
    }

    #[test]
    fn a_span_update_needs_the_span_its_definition_creates() {
        let input = spanned("return", "duration_ns");
        let compiled =
            compile_definition(&parse(input.as_bytes()).unwrap(), Runtime::Rust).unwrap();
        assert_eq!(
            compiled.output_paths,
            ["/emit/span", "/on/0/emit/span_update"]
        );
        let artifact = compiled.new_artifact().unwrap().to_value().to_json();
        assert_eq!(
            crate::compile_artifact(artifact.as_bytes()).unwrap(),
            compiled
        );
        crate::prepare_definition(artifact.as_bytes()).unwrap();
        let creator =
            r#""emit":{"span":{"name":"acme.task","kind":"internal","parent":"current"}},"#;
        assert!(input.contains(creator));
        refuse_as(
            &input.replace(creator, ""),
            Code::NoOwnedSpan,
            "/on/0/emit/span_update/target",
        );
    }

    #[test]
    fn accepts_a_tracked_operation_from_enter_to_return_and_unwind() {
        accept(&tracked(r#"["return","unwind"]"#, ENDS));
    }

    #[test]
    fn refuses_what_a_prepared_build_cannot_supply() {
        for (at, read, path_code) in [
            ("enter", "locals['retries']", None),
            ("unwind", "exception.type", None),
            ("return", "args['retries_2']", None),
            ("unwind", "args['retries_2']", None),
            ("enter", "args['job']['owner']", None),
            ("return", "result['count']", None),
            ("enter", "args['0']", None),
            ("enter", "args['two words']", None),
            ("enter", "args['job'].a.b.c.d.e", Some(Code::PathLimit)),
        ] {
            let input = one_read(at, read, "string");
            refuse_as(
                &input,
                path_code.unwrap_or(Code::UnsupportedOnRuntime),
                "/capture/value/read",
            );
        }
        for event in ["location", "before", "after", "except"] {
            let point = format!(r#"{{"event":"{event}"}}"#);
            let problems = compile(&definition(TARGET, &point, CAPTURE, EMIT)).unwrap_err();
            assert!(!problems.is_empty(), "{event}");
        }
        let check = |input: &str| {
            let value = parse(input.as_bytes()).unwrap();
            check_authored(object(Some(&value)).unwrap(), &Path::Root)
        };
        for event in ["location", "before", "after", "except"] {
            let point = format!(r#"{{"event":"{event}"}}"#);
            let problems = check(&definition(TARGET, &point, CAPTURE, EMIT));
            assert_eq!(problems[0].path.as_deref(), Some("/at/event"), "{event}");
        }
    }

    #[test]
    fn a_tracked_operation_starts_at_enter_and_ends_at_return_and_unwind() {
        refuse_as(
            &tracked(r#"["return"]"#, ENDS),
            Code::JsonSchema,
            "/end/events",
        );
        refuse(&tracked(r#"["after","unwind"]"#, ENDS), "/end/events");
        let late_start = tracked(r#"["return","unwind"]"#, ENDS).replacen(
            r#""start":{"at":{"event":"enter"}"#,
            r#""start":{"at":{"event":"return"}"#,
            1,
        );
        refuse(&late_start, "/start/at/event");
        let unwinding_args = ENDS.replace("start['limit']", "args['limit']");
        refuse(
            &tracked(r#"["return","unwind"]"#, &unwinding_args),
            "/on/1/capture/limit_at_start/read",
        );
    }

    #[test]
    fn refuses_non_rust_or_unstable_target_shapes() {
        let refuse = |input: &str, path: &str| {
            let value = parse(input.as_bytes()).unwrap();
            let problems = check_authored(object(Some(&value)).unwrap(), &Path::Root);
            assert_eq!(problems[0].code, Code::UnsupportedOnRuntime, "{input}");
            assert_eq!(problems[0].path.as_deref(), Some(path), "{input}");
        };
        let ordinary = r#"{"module":"acme_tasks","symbol":"schedule"}"#;
        refuse(
            &definition(ordinary, ENTER, CAPTURE, EMIT),
            "/target/cargo_target",
        );
        for (target, path) in [
            (
                TARGET.replace("bin:acme_tasks", "acme_tasks"),
                "/target/cargo_target",
            ),
            (TARGET.replace("bin:", "test:"), "/target/cargo_target"),
            (
                TARGET.replace("bin:acme_tasks", "bin:acme-tasks"),
                "/target/cargo_target",
            ),
            (
                TARGET.replace("acme_tasks::worker", "acme/tasks.rs"),
                "/target/module",
            ),
            (
                TARGET.replace("acme_tasks::worker", "acme_tasks::"),
                "/target/module",
            ),
            (
                TARGET.replace("schedule", "worker::schedule"),
                "/target/symbol",
            ),
        ] {
            refuse(&definition(&target, ENTER, CAPTURE, EMIT), path);
        }
    }

    #[test]
    fn refuses_hidden_build_and_enrollment_identity() {
        let check = |input: &str| {
            let value = parse(input.as_bytes()).unwrap();
            check_authored(object(Some(&value)).unwrap(), &Path::Root)
        };
        let first = |input: &str| check(input)[0].path.clone().unwrap();
        for key in [
            "build_id",
            "receipt_sha256",
            "source_proof",
            "slot_id",
            "position",
            "address",
            "credential",
            "scope_id",
        ] {
            let target = format!(r#"{{"{key}":"not-a-stable-target",{}"#, &TARGET[1..]);
            assert_eq!(
                first(&definition(&target, ENTER, CAPTURE, EMIT)),
                format!("/target/{key}")
            );
        }
        let capture = CAPTURE.replace(r#""type""#, r#""position":0,"type""#);
        assert_eq!(
            first(&definition(TARGET, ENTER, &capture, EMIT)),
            "/capture/count/position"
        );
        let point = r#"{"event":"enter","address":"0x1"}"#;
        assert_eq!(
            first(&definition(TARGET, point, CAPTURE, EMIT)),
            "/at/address"
        );
        let root =
            definition(TARGET, ENTER, CAPTURE, EMIT).replacen('{', r#"{"enrollment":{},"#, 1);
        assert_eq!(first(&root), "/enrollment");
    }

    #[test]
    fn preserves_shared_read_grammar_diagnostics() {
        for (read, code) in [
            ("args.retries_2", Code::NamedBindingRequired),
            ("args[0]", Code::LiteralStringKeyRequired),
        ] {
            let capture = CAPTURE.replace("args['retries_2']", read);
            refuse_as(
                &definition(TARGET, ENTER, &capture, EMIT),
                code,
                "/capture/count/read",
            );
        }
    }

    #[test]
    fn retains_the_definition_prefix_in_diagnostics() {
        let target = TARGET.replace("bin:", "test:");
        let root = parse(definition(&target, ENTER, CAPTURE, EMIT).as_bytes()).unwrap();
        let versions = Path::Key(&Path::Root, "versions");
        let version = Path::Index(&versions, 0);
        let path = Path::Key(&version, "definition");
        let problems = check_authored(object(Some(&root)).unwrap(), &path);
        assert_eq!(
            problems[0].path.as_deref(),
            Some("/versions/0/definition/target/cargo_target")
        );
    }
}
