use crate::diagnostics::{Code, Diagnostic};
use crate::json::{Object, Value};
use crate::read::{parse_read, Step};
use crate::schema::Path;

/// Restrict a schema-checked authored definition to the Rust entry preview.
/// The build's verified receipt, not this check, proves that the argument is a by-value `i32`.
pub(crate) fn check_authored(root: &Object, path: &Path<'_>) -> Result<(), Diagnostic> {
    only_keys(
        root,
        path,
        &["target", "at", "capture", "emit"],
        "Rust preview definitions use a single entry point without conditions.",
    )?;
    let target = Path::Key(path, "target");
    check_target(object(root.get("target")), &target)?;

    let at = Path::Key(path, "at");
    let message = "Rust preview definitions capture only at function entry.";
    let point = object(root.get("at")).ok_or_else(|| unsupported(&at, message))?;
    only_keys(point, &at, &["event"], message)?;
    if text(point.get("event")) != Some("enter") {
        return Err(unsupported(&Path::Key(&at, "event"), message));
    }

    let alias = check_capture(object(root.get("capture")), &Path::Key(path, "capture"))?;
    check_emit(object(root.get("emit")), &Path::Key(path, "emit"), alias)
}

fn check_target(target: Option<&Object>, path: &Path<'_>) -> Result<(), Diagnostic> {
    let message = "A Rust preview target names a Cargo target, module and function, not a build.";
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
            "Name the Rust module as a crate path, such as acme_jobs::retry.",
        ));
    }
    if !text(target.get("symbol")).is_some_and(identifier) {
        return Err(unsupported(
            &Path::Key(path, "symbol"),
            "Name one Rust function in the target module.",
        ));
    }
    Ok(())
}

fn check_capture<'a>(captures: Option<&'a Object>, path: &Path<'_>) -> Result<&'a str, Diagnostic> {
    let message = "Rust preview definitions capture exactly one named argument.";
    let (alias, capture) = single_entry(captures)
        .filter(|(alias, _)| identifier(alias))
        .ok_or_else(|| unsupported(path, message))?;
    let path = Path::Key(path, alias);
    let capture = object(Some(capture)).ok_or_else(|| unsupported(&path, message))?;
    only_keys(capture, &path, &["read", "type"], message)?;

    if text(capture.get("type")) != Some("int") {
        return Err(unsupported(
            &Path::Key(&path, "type"),
            "Use SIL type int for the Rust preview's by-value i32 argument.",
        ));
    }
    let path = Path::Key(&path, "read");
    let message = "Read the argument directly by name, such as args['attempts'].";
    let read = text(capture.get("read")).ok_or_else(|| unsupported(&path, message))?;
    let read = parse_read(read).map_err(|problem| Diagnostic {
        code: problem.code,
        message: problem.message,
        path: Some(path.pointer()),
        position: None,
    })?;
    if !matches!((read.root, read.steps.as_slice()), ("args", [Step::Key(name)]) if identifier(name))
    {
        return Err(unsupported(&path, message));
    }
    Ok(alias)
}

fn check_emit(emit: Option<&Object>, path: &Path<'_>, alias: &str) -> Result<(), Diagnostic> {
    let message = "Rust preview definitions emit exactly one event and no other output.";
    let emit = emit.ok_or_else(|| unsupported(path, message))?;
    only_keys(emit, path, &["event"], message)?;
    let path = Path::Key(path, "event");
    let event = object(emit.get("event")).ok_or_else(|| unsupported(&path, message))?;
    only_keys(
        event,
        &path,
        &["name", "severity", "requires", "attributes"],
        message,
    )?;
    if text(event.get("name")).is_none_or(str::is_empty) {
        return Err(unsupported(&Path::Key(&path, "name"), "Name the event."));
    }
    if event
        .get("severity")
        .is_some_and(|severity| !matches!(severity, Value::String(_)))
    {
        return Err(unsupported(
            &Path::Key(&path, "severity"),
            "Use a SIL event severity.",
        ));
    }

    if !matches!(event.get("requires"), Some(Value::Array(items))
        if matches!(items.as_slice(), [field] if text(Some(field)) == Some(alias)))
    {
        return Err(unsupported(
            &Path::Key(&path, "requires"),
            "Require exactly the captured argument in the event.",
        ));
    }
    let path = Path::Key(&path, "attributes");
    let message = "Write exactly one event attribute from the captured argument.";
    let (name, binding) = single_entry(object(event.get("attributes")))
        .filter(|(name, _)| !name.is_empty())
        .ok_or_else(|| unsupported(&path, message))?;
    if !object(Some(binding))
        .is_some_and(|binding| binding.len() == 1 && text(binding.get("field")) == Some(alias))
    {
        return Err(unsupported(&Path::Key(&path, name), message));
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

fn single_entry(object: Option<&Object>) -> Option<(&str, &Value)> {
    object.filter(|map| map.len() == 1)?.iter().next()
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
    use crate::parse;

    const TARGET: &str =
        r#"{"cargo_target":"bin:acme_tasks","module":"acme_tasks::worker","symbol":"schedule"}"#;
    const AT: &str = r#"{"event":"enter"}"#;
    const CAPTURE: &str = r#"{"count":{"read":"args['retries_2']","type":"int"}}"#;
    const EMIT: &str = r#"{"event":{"name":"acme.task.scheduled","attributes":{"task.retries":{"field":"count"}},"requires":["count"]}}"#;

    fn definition(target: &str, at: &str, capture: &str, emit: &str) -> String {
        format!(r#"{{"target":{target},"at":{at},"capture":{capture},"emit":{emit}}}"#)
    }

    fn check(input: &str) -> Result<(), Diagnostic> {
        let value = parse(input.as_bytes()).unwrap();
        check_authored(object(Some(&value)).unwrap(), &Path::Root)
    }

    fn refuse(input: &str, path: &str) {
        let problem = check(input).expect_err(input);
        assert_eq!(problem.code, Code::UnsupportedOnRuntime, "{input}");
        assert_eq!(problem.path.as_deref(), Some(path), "{input}");
    }

    #[test]
    fn accepts_one_enter_event_for_named_bin_or_lib_targets() {
        assert!(check(&definition(TARGET, AT, CAPTURE, EMIT)).is_ok());
        let root = r#"{"cargo_target":"lib:acme_tasks","module":"acme_tasks","symbol":"run"}"#;
        let capture = r#"{"count":{"read":"args[\"_runs\"]","type":"int"}}"#;
        let emit = EMIT.replace(r#""requires""#, r#""severity":"warn","requires""#);
        assert!(check(&definition(root, AT, capture, &emit)).is_ok());
    }

    #[test]
    fn refuses_non_rust_or_unstable_target_shapes() {
        let ordinary = r#"{"module":"acme_tasks","symbol":"schedule"}"#;
        refuse(
            &definition(ordinary, AT, CAPTURE, EMIT),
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
            refuse(&definition(&target, AT, CAPTURE, EMIT), path);
        }
    }

    #[test]
    fn refuses_hidden_build_and_enrollment_identity() {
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
            refuse(
                &definition(&target, AT, CAPTURE, EMIT),
                &format!("/target/{key}"),
            );
        }
        let capture = CAPTURE.replace(r#""type""#, r#""position":0,"type""#);
        refuse(
            &definition(TARGET, AT, &capture, EMIT),
            "/capture/count/position",
        );
        let point = r#"{"event":"enter","address":"0x1"}"#;
        refuse(&definition(TARGET, point, CAPTURE, EMIT), "/at/address");
        let root = definition(TARGET, AT, CAPTURE, EMIT).replacen('{', r#"{"enrollment":{},"#, 1);
        refuse(&root, "/enrollment");
        let emit = EMIT.replace(r#""name""#, r#""receipt_sha256":"extra","name""#);
        refuse(
            &definition(TARGET, AT, CAPTURE, &emit),
            "/emit/event/receipt_sha256",
        );
    }

    #[test]
    fn refuses_conditions_paired_rules_and_other_points() {
        for event in ["return", "unwind", "location", "before", "after"] {
            let point = format!(r#"{{"event":"{event}"}}"#);
            refuse(&definition(TARGET, &point, CAPTURE, EMIT), "/at/event");
        }
        let plain = definition(TARGET, AT, CAPTURE, EMIT);
        let conditional = plain.replacen('{', r#"{"when":false,"#, 1);
        refuse(&conditional, "/when");
        let paired = format!(r#"{{"target":{TARGET},"start":{{"at":{AT}}},"on":[],"end":{{}}}}"#);
        refuse(&paired, "/end");
    }

    #[test]
    fn requires_one_direct_named_integer_capture() {
        refuse(&definition(TARGET, AT, "{}", EMIT), "/capture");
        let twice = CAPTURE.replace(
            r#""count""#,
            r#""second":{"read":"args['other']","type":"int"},"count""#,
        );
        refuse(&definition(TARGET, AT, &twice, EMIT), "/capture");
        for value_type in ["string", "bool", "float", "i32", "i64", "&i32"] {
            let capture = CAPTURE.replace(r#""int""#, &format!(r#""{value_type}""#));
            refuse(
                &definition(TARGET, AT, &capture, EMIT),
                "/capture/count/type",
            );
        }
        for read in [
            "result",
            "exception.type",
            "locals['retries_2']",
            "start['retries_2']",
            "args['retries_2'].field",
            "args['retries_2']['field']",
            "args['0']",
            "args['']",
            "args['two words']",
        ] {
            let capture = CAPTURE.replace("args['retries_2']", read);
            refuse(
                &definition(TARGET, AT, &capture, EMIT),
                "/capture/count/read",
            );
        }
        let choice = CAPTURE.replace(
            r#""args['retries_2']""#,
            r#"{"if":true,"then":"args['retries_2']","else":"args['other']"}"#,
        );
        refuse(
            &definition(TARGET, AT, &choice, EMIT),
            "/capture/count/read",
        );
    }

    #[test]
    fn preserves_shared_read_grammar_diagnostics() {
        for (read, code) in [
            ("args.retries_2", Code::NamedBindingRequired),
            ("args[0]", Code::NamedBindingRequired),
            ("args[-1]", Code::LiteralStringKeyRequired),
            ("args['retries_2'][0]", Code::UnsupportedOnRuntime),
        ] {
            let capture = CAPTURE.replace("args['retries_2']", read);
            let problem = check(&definition(TARGET, AT, &capture, EMIT)).unwrap_err();
            assert_eq!(problem.code, code);
            assert_eq!(problem.path.as_deref(), Some("/capture/count/read"));
        }
    }

    #[test]
    fn requires_one_event_using_only_the_capture() {
        refuse(&definition(TARGET, AT, CAPTURE, "{}"), "/emit/event");
        for output in ["metrics", "span", "span_update"] {
            let emit = EMIT.replacen('{', &format!(r#"{{"{output}":null,"#), 1);
            refuse(
                &definition(TARGET, AT, CAPTURE, &emit),
                &format!("/emit/{output}"),
            );
        }
        let emit = EMIT.replace(r#","requires":["count"]"#, "");
        refuse(
            &definition(TARGET, AT, CAPTURE, &emit),
            "/emit/event/requires",
        );
        for required in [r#"[]"#, r#"["other"]"#, r#"["count","other"]"#] {
            let emit = EMIT.replace(r#"["count"]"#, required);
            refuse(
                &definition(TARGET, AT, CAPTURE, &emit),
                "/emit/event/requires",
            );
        }
        let twice = EMIT.replace(
            r#""task.retries""#,
            r#""other":{"field":"count"},"task.retries""#,
        );
        refuse(
            &definition(TARGET, AT, CAPTURE, &twice),
            "/emit/event/attributes",
        );
        for operand in [
            r#"{"field":"other"}"#,
            r#"{"literal":1}"#,
            r#"{"field":"count","hook":1}"#,
        ] {
            let emit = EMIT.replace(r#"{"field":"count"}"#, operand);
            refuse(
                &definition(TARGET, AT, CAPTURE, &emit),
                "/emit/event/attributes/task.retries",
            );
        }
    }

    #[test]
    fn retains_the_definition_prefix_in_diagnostics() {
        let capture = r#"{"count":{"read":"result","type":"int"}}"#;
        let root = parse(definition(TARGET, AT, capture, EMIT).as_bytes()).unwrap();
        let versions = Path::Key(&Path::Root, "versions");
        let version = Path::Index(&versions, 0);
        let path = Path::Key(&version, "definition");
        let problem = check_authored(object(Some(&root)).unwrap(), &path).unwrap_err();
        assert_eq!(
            problem.path.as_deref(),
            Some("/versions/0/definition/capture/count/read")
        );
    }
}
