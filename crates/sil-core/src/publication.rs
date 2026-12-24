//! Publication checks on stored artifacts. Preparation is outside the database lock; only the
//! compact conflict index runs inside it. No ID is created and no stored artifact is rewritten.

use crate::json::{Object, Value};
use crate::schema::Path;
use crate::semantic::{ConflictSignatures, DocumentIndex, Problems};
use crate::{
    compile_definition, parse, Code, CompiledDefinition, Diagnostic, Runtime, ARTIFACT_FORMAT,
    LANGUAGE_VERSION, MAX_OBSERVATIONS, MAX_VERSIONS, NORMALIZATION_VERSION,
};

/// Only conflict fingerprints and bounded diagnostic excerpts survive preparation.
#[derive(Debug, Clone)]
pub struct PreparedDefinition(ConflictSignatures);

fn invalid(message: &str) -> Vec<Diagnostic> {
    vec![Diagnostic {
        code: Code::InvalidDefinitionArtifact,
        message: message.to_owned(),
        path: None,
        position: None,
    }]
}

fn object(value: &Value) -> Option<&Object> {
    if let Value::Object(value) = value {
        Some(value)
    } else {
        None
    }
}

fn text(value: Option<&Value>) -> Option<&str> {
    if let Some(Value::String(value)) = value {
        Some(value)
    } else {
        None
    }
}

/// Recheck a stored `sil-definition/1` against the current compiler policy. Reads are converted
/// back to the authored grammar in Rust, then normalized again for the runtime the artifact
/// requires and compared exactly (including number types and signed zero), so a digest that
/// doesn't cover that runtime is refused. This is not an artifact importer: callers only use server-owned
/// immutable rows, and keep their original definition and output IDs.
pub fn prepare_definition(input: &[u8]) -> Result<PreparedDefinition, Vec<Diagnostic>> {
    let artifact = parse(input).map_err(|error| vec![error])?;
    let compiled = validate_stored_definition(&artifact)?;
    Ok(PreparedDefinition(ConflictSignatures::of(
        compiled
            .definition()
            .ok_or_else(|| invalid("missing definition"))?,
    )))
}

/// Load a downloaded artifact for execution without allocating new identities. In addition to
/// publication's content check, require exactly the compiler's action paths and opaque IDs.
pub fn compile_artifact(input: &[u8]) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    let artifact = parse(input).map_err(|error| vec![error])?;
    compile_parsed_artifact(&artifact)
}

/// Apply the same execution checks to an artifact already read by [`parse`], including when it
/// was nested inside a configuration record.
pub fn compile_parsed_artifact(artifact: &Value) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    let compiled = validate_stored_definition(artifact)?;
    let root = object(artifact).ok_or_else(|| invalid("invalid artifact"))?;
    let valid_id = |value: Option<&Value>, prefix: &str| {
        text(value)
            .and_then(|value| value.strip_prefix(prefix))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    };
    if !valid_id(root.get("definition_id"), "def_") {
        return Err(invalid("invalid definition identity"));
    }
    let Some(Value::Array(outputs)) = root.get("outputs") else {
        return Err(invalid("missing output identities"));
    };
    if outputs.len() != compiled.output_paths.len() {
        return Err(invalid("output identities do not match actions"));
    }
    let mut ids = std::collections::HashSet::new();
    for (output, path) in outputs.iter().zip(&compiled.output_paths) {
        let output = object(output).ok_or_else(|| invalid("invalid output identity"))?;
        if text(output.get("action_path")) != Some(path.as_str())
            || !valid_id(output.get("output_id"), "out_")
            || !ids.insert(text(output.get("output_id")))
        {
            return Err(invalid("invalid output identity or action path"));
        }
    }
    Ok(compiled)
}

fn validate_stored_definition(artifact: &Value) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    let root = object(artifact).ok_or_else(|| invalid("a stored artifact must be an object"))?;
    for (key, expected) in [
        ("artifact_format", ARTIFACT_FORMAT),
        ("language_version", LANGUAGE_VERSION),
        ("normalization_version", NORMALIZATION_VERSION),
    ] {
        if text(root.get(key)) != Some(expected) {
            return Err(invalid("unsupported stored definition format or version"));
        }
    }
    let runtime = root
        .get("requirements")
        .and_then(object)
        .and_then(|requirements| text(requirements.get("runtime")))
        .and_then(Runtime::parse)
        .ok_or_else(|| invalid("stored artifact requires no runtime this compiler knows"))?;
    let normalized = root
        .get("definition")
        .ok_or_else(|| invalid("stored artifact has no definition"))?;
    let mut authored = normalized.clone();
    restore_definition(&mut authored)?;
    let compiled = compile_definition(&authored, runtime)?;
    let capabilities = root
        .get("requirements")
        .and_then(object)
        .and_then(|r| r.get("capabilities"));
    if capabilities != compiled.requirements.capability_list().as_ref() {
        return Err(invalid("stored capabilities do not match the definition"));
    }
    if compiled.definition() != Some(normalized)
        || text(root.get("content_digest")) != Some(compiled.content_digest.as_str())
    {
        return Err(invalid(
            "stored definition does not match its normalized content and digest",
        ));
    }
    Ok(compiled)
}

// Reverse only the paths that normalize.rs writes. Attribute names and capture aliases are
// arbitrary strings: a capture map named "root"/"steps" is not itself a normalized read.
fn restore_definition(value: &mut Value) -> Result<(), Vec<Diagnostic>> {
    if let Value::Object(root) = value {
        restore_phase(root)?;
        if let Some(Value::Object(start)) = root.get_mut("start") {
            restore_phase(start)?;
        }
        if let Some(Value::Array(rules)) = root.get_mut("on") {
            for rule in rules {
                if let Value::Object(rule) = rule {
                    restore_phase(rule)?;
                }
            }
        }
    }
    Ok(())
}

fn omit_default(map: &mut Object, key: &str, default: &Value) {
    if map.get(key) == Some(default) {
        let mut result = Object::default();
        for (name, value) in map.iter() {
            if name != key {
                result.insert(name, value.clone());
            }
        }
        *map = result;
    }
}

fn restore_phase(phase: &mut Object) -> Result<(), Vec<Diagnostic>> {
    if let Some(Value::Object(captures)) = phase.get_mut("capture") {
        let aliases: Vec<_> = captures.iter().map(|(alias, _)| alias.to_owned()).collect();
        for alias in aliases {
            if let Some(Value::Object(capture)) = captures.get_mut(&alias) {
                if let Some(read) = capture.get_mut("read") {
                    restore_reads(read)?;
                }
            }
        }
    }
    if let Some(when) = phase.get_mut("when") {
        restore_reads(when)?;
    }
    if let Some(Value::Object(emit)) = phase.get_mut("emit") {
        for key in ["event", "span", "span_update"] {
            if let Some(Value::Object(output)) = emit.get_mut(key) {
                omit_default(
                    output,
                    if key == "event" { "requires" } else { "links" },
                    &Value::Array(vec![]),
                );
                omit_default(output, "attributes", &Value::Object(Object::default()));
                if key == "event" {
                    omit_default(output, "severity", &Value::String("info".to_owned()));
                }
            }
        }
        if let Some(Value::Array(metrics)) = emit.get_mut("metrics") {
            for metric in metrics {
                if let Value::Object(metric) = metric {
                    if let Some(when) = metric.get_mut("when") {
                        restore_reads(when)?;
                    }
                    omit_default(metric, "attributes", &Value::Object(Object::default()));
                }
            }
        }
    }
    omit_default(phase, "capture", &Value::Object(Object::default()));
    omit_default(phase, "emit", &Value::Object(Object::default()));
    Ok(())
}

// Inside reads and conditions there are no attribute maps or literal objects.
fn restore_reads(value: &mut Value) -> Result<(), Vec<Diagnostic>> {
    match value {
        Value::Object(map) if map.get("root").is_some() => {
            if map.len() != 2 {
                return Err(invalid("invalid normalized read"));
            }
            let root =
                text(map.get("root")).ok_or_else(|| invalid("invalid normalized read root"))?;
            let Some(Value::Array(steps)) = map.get("steps") else {
                return Err(invalid("invalid normalized read steps"));
            };
            let mut path = root.to_owned();
            for step in steps {
                let Value::Array(pair) = step else {
                    return Err(invalid("invalid normalized read step"));
                };
                let [Value::String(kind), operand] = pair.as_slice() else {
                    return Err(invalid("invalid normalized read step"));
                };
                match (kind.as_str(), operand) {
                    ("index", Value::Int(index)) => {
                        path.push('[');
                        path.push_str(&index.to_string());
                        path.push(']');
                    }
                    ("stored", Value::String(name)) => {
                        path.push('.');
                        path.push_str(name);
                    }
                    ("key", Value::String(name)) => {
                        let quote = if name.contains('\'') { '"' } else { '\'' };
                        path.push('[');
                        path.push(quote);
                        path.push_str(name);
                        path.push(quote);
                        path.push(']');
                    }
                    _ => return Err(invalid("unknown normalized read step")),
                }
            }
            *value = Value::String(path);
        }
        Value::Object(map) => {
            let mut restored = Object::default();
            for (key, inner) in map.iter() {
                let mut inner = inner.clone();
                restore_reads(&mut inner)?;
                restored.insert(key, inner);
            }
            *map = restored;
        }
        Value::Array(items) => {
            for item in items {
                restore_reads(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Fresh for each candidate configuration. Uses the same span and metric indexes as document
/// compilation, including every offered version and the distinct metric-name bound.
#[derive(Default)]
pub struct ConfigurationIndex {
    index: DocumentIndex,
    count: usize,
}

impl ConfigurationIndex {
    /// Check one observation. After a refusal discard this index; it is provisional throughout.
    pub fn check_observation(
        &mut self,
        id: &str,
        enabled: bool,
        definitions: &[&PreparedDefinition],
    ) -> Result<(), Vec<Diagnostic>> {
        let index = self.count;
        if index >= MAX_OBSERVATIONS {
            return Err(vec![Diagnostic {
                code: Code::TooManyObservations,
                message: format!(
                    "a configuration can have at most {MAX_OBSERVATIONS} observations"
                ),
                path: None,
                position: None,
            }]);
        }
        self.count += 1;
        if definitions.len() > MAX_VERSIONS {
            return Err(vec![Diagnostic {
                code: Code::CandidateLimit,
                message: format!("an observation can offer at most {MAX_VERSIONS} versions"),
                path: None,
                position: None,
            }]);
        }
        let mut problems = Problems::default();
        if enabled {
            let observations = Path::Key(&Path::Root, "observations");
            let observation = Path::Index(&observations, index);
            let versions = Path::Key(&observation, "versions");
            for (position, definition) in definitions.iter().enumerate() {
                let version = Path::Index(&versions, position);
                let path = Path::Key(&version, "definition");
                self.index
                    .check_signatures(index, id, &definition.0, &path, &mut problems);
            }
        }
        if problems.list.is_empty() {
            Ok(())
        } else {
            Err(problems.list)
        }
    }
}
