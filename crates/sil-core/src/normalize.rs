//! `sil-normalized/1`: the one form of a definition that decides its content identity. Object key
//! order doesn't matter, array order does, number types are kept, read strings become root-and-step
//! operations, and documented defaults are written out.
//!
//! The form holds the runtime the definition is written for, so the same definition for Python and
//! for Node has two identities.
//!
//! The digest covers a typed, length-framed encoding of that form, not RFC 8785 canonical JSON.
//! `contracts/sil/identity/identity-vectors.json` locks both byte for byte, so changing
//! what either produces needs a new normalization version. The one exception was adding the
//! runtime, changed in place while Observations were unreleased.
//!
//! `def_` and `out_` IDs are random, never derived from the digest: the digest finds a candidate
//! definition, and the registry compares exact content before reusing its ID.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

use crate::diagnostics::{Code, Diagnostic};
use crate::json::{Object, Value};
use crate::read::parse_read;
use crate::runtime::Runtime;

/// The language version every definition in this crate belongs to.
pub const LANGUAGE_VERSION: &str = "0.1.0";

/// The normalization this crate produces.
pub const NORMALIZATION_VERSION: &str = "sil-normalized/1";

/// The artifact format this crate produces.
pub const ARTIFACT_FORMAT: &str = "sil-definition/1";

/// What a definition needs from a process that installs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirements {
    /// Every execution point it uses, sorted.
    pub points: Vec<String>,
    /// Every read root it uses, sorted, including roots read only by a condition.
    pub read_roots: Vec<String>,
    pub capabilities: Vec<String>,
}

impl Requirements {
    pub(crate) fn capability_list(&self) -> Option<Value> {
        (!self.capabilities.is_empty()).then(|| {
            Value::Array(
                self.capabilities
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            )
        })
    }
}

/// A definition that passed every stage, with its identity worked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledDefinition {
    /// `{"normalization", "language_version", "runtime", "definition"}`, which the digest covers.
    pub normalized: Value,
    /// The runtime it's written for, which is also in [`CompiledDefinition::normalized`].
    pub runtime: Runtime,
    /// `sha256:` and the hex digest of [`canonical_bytes`] of [`CompiledDefinition::normalized`].
    pub content_digest: String,
    /// What it needs from a process.
    pub requirements: Requirements,
    /// The action path of each output, sorted, such as `/emit/event`.
    pub output_paths: Vec<String>,
    /// Warnings, which never refuse a definition: each authored name in an OpenTelemetry namespace
    /// ([`crate::Code::StandardName`]). Paths are relative to the authored definition, so inside a
    /// document they follow `/observations/{index}/versions/{position}/definition`. Not part of the
    /// definition's identity. Inside a document, [`crate::compile_document`] hands over at most
    /// [`crate::MAX_WARNINGS`] in all, so a later definition may carry only some of its warnings, or none.
    pub warnings: Vec<Diagnostic>,
}

/// One output of a definition artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactOutput {
    /// `out_` and 32 hex digits. Opaque.
    pub output_id: String,
    /// Where the output is in the normalized definition, such as `/emit/metrics/0`.
    pub action_path: String,
}

/// A `sil-definition/1` artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionArtifact {
    /// `def_` and 32 hex digits. Opaque.
    pub definition_id: String,
    /// The definition's compiled form.
    pub compiled: CompiledDefinition,
    /// One entry per output, in the order of [`CompiledDefinition::output_paths`].
    pub outputs: Vec<ArtifactOutput>,
}

impl CompiledDefinition {
    pub(crate) fn from_authored(definition: &Value, runtime: Runtime) -> Result<Self, Diagnostic> {
        let body = normalize_body(definition)?;
        let requirements = requirements(&body);
        let output_paths = output_paths(&body);
        let mut normalized = Object::default();
        normalized.insert("definition", body);
        normalized.insert(
            "language_version",
            Value::String(LANGUAGE_VERSION.to_owned()),
        );
        normalized.insert(
            "normalization",
            Value::String(NORMALIZATION_VERSION.to_owned()),
        );
        normalized.insert("runtime", Value::String(runtime.as_str().to_owned()));
        let normalized = Value::Object(normalized);
        let content_digest = content_digest(&normalized);
        Ok(CompiledDefinition {
            normalized,
            runtime,
            content_digest,
            requirements,
            output_paths,
            warnings: Vec::new(),
        })
    }

    /// The normalized definition, without the versions around it.
    pub fn definition(&self) -> Option<&Value> {
        as_object(&self.normalized)?.get("definition")
    }

    /// Build an artifact with fresh random IDs. A caller holding an identical definition reuses its
    /// artifact rather than calling this, so this only fails if the operating system can't supply
    /// random bytes.
    pub fn new_artifact(&self) -> Result<DefinitionArtifact, getrandom::Error> {
        let mut outputs = Vec::with_capacity(self.output_paths.len());
        for action_path in &self.output_paths {
            outputs.push(ArtifactOutput {
                output_id: random_id("out_")?,
                action_path: action_path.clone(),
            });
        }
        Ok(DefinitionArtifact {
            definition_id: random_id("def_")?,
            compiled: self.clone(),
            outputs,
        })
    }
}

impl DefinitionArtifact {
    /// The artifact as JSON, in the `sil-definition/1` shape.
    pub fn to_value(&self) -> Value {
        let text = |value: &str| Value::String(value.to_owned());
        let list =
            |values: &[String]| Value::Array(values.iter().map(|value| text(value)).collect());
        let mut requirements = Object::default();
        requirements.insert("runtime", text(self.compiled.runtime.as_str()));
        requirements.insert("points", list(&self.compiled.requirements.points));
        requirements.insert("read_roots", list(&self.compiled.requirements.read_roots));
        if let Some(capabilities) = self.compiled.requirements.capability_list() {
            requirements.insert("capabilities", capabilities);
        }
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                let mut entry = Object::default();
                entry.insert("output_id", text(&output.output_id));
                entry.insert("action_path", text(&output.action_path));
                Value::Object(entry)
            })
            .collect();
        let mut artifact = Object::default();
        artifact.insert("artifact_format", text(ARTIFACT_FORMAT));
        artifact.insert("language_version", text(LANGUAGE_VERSION));
        artifact.insert("normalization_version", text(NORMALIZATION_VERSION));
        artifact.insert("definition_id", text(&self.definition_id));
        artifact.insert("content_digest", text(&self.compiled.content_digest));
        if let Some(definition) = self.compiled.definition() {
            artifact.insert("definition", definition.clone());
        }
        artifact.insert("requirements", Value::Object(requirements));
        artifact.insert("outputs", Value::Array(outputs));
        Value::Object(artifact)
    }
}

fn random_id(prefix: &str) -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(format!("{prefix}{}", hex(&bytes)))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn as_object(value: &Value) -> Option<&Object> {
    match value {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

/// The typed, length-framed encoding the digest covers. Each value is a one-byte tag, its body's
/// length as eight big-endian bytes, then its body.
///
/// | Value | Tag | Body |
/// |---|---|---|
/// | null | `N` | nothing |
/// | true, false | `T`, `F` | nothing |
/// | integer | `I` | decimal ASCII |
/// | float | `D` | eight big-endian bytes of binary64, so `0.0` differs from `-0.0` |
/// | string | `S` | UTF-8 |
/// | array | `L` | each item's encoding |
/// | object | `M` | each key's encoding then its value's, sorted by key |
pub fn canonical_bytes(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode(value, &mut out);
    out
}

fn encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => frame(b'N', out, |_| {}),
        Value::Bool(true) => frame(b'T', out, |_| {}),
        Value::Bool(false) => frame(b'F', out, |_| {}),
        Value::Int(number) => frame(b'I', out, |out| {
            out.extend_from_slice(number.to_string().as_bytes());
        }),
        Value::Float(number) => frame(b'D', out, |out| {
            out.extend_from_slice(&number.to_be_bytes());
        }),
        Value::String(text) => encode_string(text, out),
        Value::Array(items) => frame(b'L', out, |out| {
            for item in items {
                encode(item, out);
            }
        }),
        Value::Object(object) => frame(b'M', out, |out| {
            for (key, value) in object.iter() {
                encode_string(key, out);
                encode(value, out);
            }
        }),
    }
}

fn encode_string(text: &str, out: &mut Vec<u8>) {
    frame(b'S', out, |out| out.extend_from_slice(text.as_bytes()));
}

/// Write a frame, filling in its length once the body is written, so a nested value isn't copied
/// once per level.
fn frame(tag: u8, out: &mut Vec<u8>, body: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let length_at = out.len();
    out.extend_from_slice(&[0; 8]);
    body(out);
    let length = (out.len() - length_at - 8) as u64;
    out[length_at..length_at + 8].copy_from_slice(&length.to_be_bytes());
}

fn content_digest(normalized: &Value) -> String {
    format!(
        "sha256:{}",
        hex(&Sha256::digest(canonical_bytes(normalized)))
    )
}

fn empty_object() -> Value {
    Value::Object(Object::default())
}

fn set_default(holder: &mut Object, key: &str, value: impl FnOnce() -> Value) {
    if holder.get(key).is_none() {
        holder.insert(key, value());
    }
}

fn each_object(
    value: Option<&mut Value>,
    mut visit: impl FnMut(&mut Object) -> Result<(), Diagnostic>,
) -> Result<(), Diagnostic> {
    if let Some(Value::Array(items)) = value {
        for item in items {
            if let Value::Object(object) = item {
                visit(object)?;
            }
        }
    }
    Ok(())
}

/// Normalize a definition that passed the semantic stage. A read that doesn't parse is reported
/// rather than assumed away, though the semantic stage has already refused it.
fn normalize_body(definition: &Value) -> Result<Value, Diagnostic> {
    let mut value = definition.clone();
    let Value::Object(root) = &mut value else {
        return Ok(value);
    };
    if root.get("at").is_some() {
        normalize_phase(root)?;
    } else {
        if let Some(Value::Object(start)) = root.get_mut("start") {
            normalize_phase(start)?;
        }
        set_default(root, "emit", empty_object);
        if let Some(Value::Object(emit)) = root.get_mut("emit") {
            normalize_outputs(emit)?;
        }
        each_object(root.get_mut("on"), normalize_phase)?;
    }
    Ok(value)
}

fn normalize_phase(phase: &mut Object) -> Result<(), Diagnostic> {
    set_default(phase, "capture", empty_object);
    if let Some(Value::Object(captures)) = phase.get_mut("capture") {
        let aliases: Vec<String> = captures.iter().map(|(alias, _)| alias.to_owned()).collect();
        for alias in aliases {
            if let Some(Value::Object(capture)) = captures.get_mut(&alias) {
                if let Some(read) = capture.get_mut("read") {
                    normalize_read(read)?;
                }
            }
        }
    }
    if let Some(when) = phase.get_mut("when") {
        normalize_condition(when)?;
    }
    if let Some(Value::Object(emit)) = phase.get_mut("emit") {
        normalize_outputs(emit)?;
    }
    Ok(())
}

fn normalize_path(path: &mut Value) -> Result<(), Diagnostic> {
    if let Value::String(text) = path {
        let parsed =
            parse_read(text).map_err(|problem| read_problem(problem.code, problem.message))?;
        let normalized = parsed.to_value();
        *path = normalized;
    }
    Ok(())
}

fn read_problem(code: Code, message: String) -> Diagnostic {
    Diagnostic {
        code,
        message,
        path: None,
        position: None,
    }
}

fn normalize_read(read: &mut Value) -> Result<(), Diagnostic> {
    if matches!(read, Value::String(_)) {
        return normalize_path(read);
    }
    if let Value::Object(choice) = read {
        if let Some(condition) = choice.get_mut("if") {
            normalize_condition(condition)?;
        }
        for branch in ["then", "else"] {
            if let Some(inner) = choice.get_mut(branch) {
                normalize_read(inner)?;
            }
        }
    }
    Ok(())
}

fn normalize_condition(condition: &mut Value) -> Result<(), Diagnostic> {
    let Value::Object(condition) = condition else {
        return Ok(());
    };
    for operator in ["present", "is_null"] {
        if let Some(Value::Object(state)) = condition.get_mut(operator) {
            if let Some(path) = state.get_mut("path") {
                normalize_path(path)?;
            }
        }
    }
    for operator in ["and", "or"] {
        if let Some(Value::Array(inner)) = condition.get_mut(operator) {
            for item in inner {
                normalize_condition(item)?;
            }
        }
    }
    if let Some(inner) = condition.get_mut("not") {
        normalize_condition(inner)?;
    }
    Ok(())
}

fn normalize_outputs(emit: &mut Object) -> Result<(), Diagnostic> {
    if let Some(Value::Object(event)) = emit.get_mut("event") {
        set_default(event, "severity", || Value::String("info".to_owned()));
        set_default(event, "attributes", empty_object);
        set_default(event, "requires", || Value::Array(Vec::new()));
    }
    each_object(emit.get_mut("metrics"), |metric| {
        set_default(metric, "attributes", empty_object);
        if let Some(when) = metric.get_mut("when") {
            normalize_condition(when)?;
        }
        Ok(())
    })?;
    for key in ["span", "span_update"] {
        if let Some(Value::Object(output)) = emit.get_mut(key) {
            set_default(output, "attributes", empty_object);
            set_default(output, "links", || Value::Array(Vec::new()));
        }
    }
    Ok(())
}

fn event_of(phase: &Object) -> Option<&str> {
    match as_object(phase.get("at")?)?.get("event")? {
        Value::String(event) => Some(event),
        _ => None,
    }
}

/// Everything below assumes the shape of a normalized definition, and skips what doesn't match it.
fn requirements(definition: &Value) -> Requirements {
    let mut points = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut capabilities = BTreeSet::new();
    let Some(root) = as_object(definition) else {
        return Requirements {
            points: Vec::new(),
            read_roots: Vec::new(),
            capabilities: Vec::new(),
        };
    };
    if let Some(Value::Array(events)) = root
        .get("end")
        .and_then(as_object)
        .and_then(|end| end.get("events"))
    {
        points.extend(events.iter().filter_map(|event| match event {
            Value::String(event) => Some(event.as_str()),
            _ => None,
        }));
    }
    let start = root.get("start").and_then(as_object);
    let rules = match root.get("on") {
        Some(Value::Array(rules)) => rules.as_slice(),
        _ => &[],
    };
    let phases = [Some(root), start]
        .into_iter()
        .flatten()
        .chain(rules.iter().filter_map(as_object));
    for phase in phases {
        points.extend(event_of(phase));
        if let Some(when) = phase.get("when") {
            collect_reads(when, &mut roots, &mut capabilities);
        }
        if let Some(captures) = phase.get("capture").and_then(as_object) {
            for (_, capture) in captures.iter() {
                if let Some(read) = as_object(capture).and_then(|capture| capture.get("read")) {
                    collect_reads(read, &mut roots, &mut capabilities);
                }
            }
        }
        // A metric's own condition can read a path too, and a process has to be able to read it.
        let metrics = phase
            .get("emit")
            .and_then(as_object)
            .and_then(|emit| emit.get("metrics"));
        if let Some(Value::Array(metrics)) = metrics {
            for when in metrics
                .iter()
                .filter_map(as_object)
                .filter_map(|metric| metric.get("when"))
            {
                collect_reads(when, &mut roots, &mut capabilities);
            }
        }
    }
    Requirements {
        points: points.into_iter().map(str::to_owned).collect(),
        read_roots: roots.into_iter().map(str::to_owned).collect(),
        capabilities: capabilities.into_iter().map(str::to_owned).collect(),
    }
}

/// Collect the roots in a normalized read or condition. Neither holds attribute maps or literal
/// objects, so a `root` key here is always a parsed read.
fn collect_reads<'a>(
    value: &'a Value,
    roots: &mut BTreeSet<&'a str>,
    capabilities: &mut BTreeSet<&'static str>,
) {
    match value {
        Value::Object(object) => {
            if let Some(Value::String(root)) = object.get("root") {
                roots.insert(root);
                if let Some(Value::Array(steps)) = object.get("steps") {
                    for step in steps {
                        let Value::Array(pair) = step else { continue };
                        if matches!(pair.first(), Some(Value::String(kind)) if kind == "index") {
                            capabilities.insert("read:index-step");
                        }
                    }
                }
                return;
            }
            for (_, inner) in object.iter() {
                collect_reads(inner, roots, capabilities);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_reads(item, roots, capabilities);
            }
        }
        _ => {}
    }
}

fn output_paths(definition: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(root) = as_object(definition) else {
        return paths;
    };
    if let Some(emit) = root.get("emit").and_then(as_object) {
        outputs_of(emit, "/emit", &mut paths);
    }
    if let Some(Value::Array(rules)) = root.get("on") {
        for (index, rule) in rules.iter().enumerate() {
            let emit = as_object(rule)
                .and_then(|rule| rule.get("emit"))
                .and_then(as_object);
            if let Some(emit) = emit {
                outputs_of(emit, &format!("/on/{index}/emit"), &mut paths);
            }
        }
    }
    paths.sort();
    paths
}

fn outputs_of(emit: &Object, prefix: &str, paths: &mut Vec<String>) {
    for kind in ["event", "span", "span_update"] {
        if emit.get(kind).is_some() {
            paths.push(format!("{prefix}/{kind}"));
        }
    }
    if let Some(Value::Array(metrics)) = emit.get("metrics") {
        for index in 0..metrics.len() {
            paths.push(format!("{prefix}/metrics/{index}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn value(text: &str) -> Value {
        parse(text.as_bytes()).expect(text)
    }

    fn compile(text: &str) -> CompiledDefinition {
        CompiledDefinition::from_authored(&value(text), Runtime::Python).expect(text)
    }

    fn body(text: &str) -> Value {
        compile(text).definition().cloned().unwrap()
    }

    #[test]
    fn frames_each_type_with_its_tag_and_length() {
        let frame = |tag: u8, body: &[u8]| {
            let mut out = vec![tag];
            out.extend_from_slice(&(body.len() as u64).to_be_bytes());
            out.extend_from_slice(body);
            out
        };
        assert_eq!(canonical_bytes(&value("null")), frame(b'N', b""));
        assert_eq!(canonical_bytes(&value("true")), frame(b'T', b""));
        assert_eq!(canonical_bytes(&value("false")), frame(b'F', b""));
        assert_eq!(canonical_bytes(&value("-12")), frame(b'I', b"-12"));
        assert_eq!(canonical_bytes(&value("-0")), frame(b'I', b"0"));
        assert_eq!(
            canonical_bytes(&value("1.5")),
            frame(b'D', &1.5f64.to_be_bytes())
        );
        assert_eq!(
            canonical_bytes(&value("-0.0")),
            frame(b'D', &(-0.0f64).to_be_bytes())
        );
        assert_eq!(
            canonical_bytes(&value(r#""é""#)),
            frame(b'S', "é".as_bytes())
        );
        let items = [frame(b'I', b"1"), frame(b'S', b"a")].concat();
        assert_eq!(canonical_bytes(&value(r#"[1,"a"]"#)), frame(b'L', &items));
        let entries = [
            frame(b'S', b"a"),
            frame(b'I', b"1"),
            frame(b'S', b"b"),
            frame(b'I', b"2"),
        ]
        .concat();
        assert_eq!(
            canonical_bytes(&value(r#"{"b":2,"a":1}"#)),
            frame(b'M', &entries)
        );
    }

    #[test]
    fn object_keys_sort_by_code_point_as_the_reference_does() {
        // U+E000 is one three-byte character, and U+1F600 is four bytes. Sorting UTF-8 bytes and
        // sorting code points agree, which UTF-16 order wouldn't.
        let bytes = canonical_bytes(&value("{\"\u{1F600}\":1,\"\u{E000}\":2,\"z\":3}"));
        let at = |text: &str| {
            bytes
                .windows(text.len())
                .position(|window| window == text.as_bytes())
                .unwrap()
        };
        assert!(at("z") < at("\u{E000}"));
        assert!(at("\u{E000}") < at("\u{1F600}"));
    }

    const POINT: &str = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
        "capture":{"x":{"read":"args['x']","type":"int"}},
        "emit":{"event":{"name":"e","attributes":{"a":{"field":"x"}}}}}"#;

    #[test]
    fn key_order_and_written_defaults_dont_change_identity() {
        let reordered = r#"{"emit":{"event":{"attributes":{"a":{"field":"x"}},"name":"e","severity":"info","requires":[]}},
            "capture":{"x":{"type":"int","read":"args[\"x\"]"}},
            "at":{"event":"enter"},"target":{"symbol":"f","module":"m"}}"#;
        assert_eq!(
            compile(POINT).content_digest,
            compile(reordered).content_digest
        );
    }

    #[test]
    fn the_runtime_is_part_of_identity() {
        let node = CompiledDefinition::from_authored(&value(POINT), Runtime::Node).unwrap();
        let python = compile(POINT);
        assert_eq!(node.definition(), python.definition());
        assert_ne!(node.content_digest, python.content_digest);
        let runtime_of = |compiled: &CompiledDefinition| match &compiled.normalized {
            Value::Object(normalized) => normalized.get("runtime").cloned(),
            _ => None,
        };
        assert_eq!(runtime_of(&node), Some(Value::String("node".to_owned())));
        assert_eq!(
            runtime_of(&python),
            Some(Value::String("python".to_owned()))
        );
        let requirements =
            |compiled: &CompiledDefinition| match compiled.new_artifact().unwrap().to_value() {
                Value::Object(artifact) => artifact.get("requirements").cloned(),
                _ => None,
            };
        let runtime_required = |compiled: &CompiledDefinition| match requirements(compiled) {
            Some(Value::Object(requirements)) => requirements.get("runtime").cloned(),
            _ => None,
        };
        assert_eq!(
            runtime_required(&node),
            Some(Value::String("node".to_owned()))
        );
        assert_eq!(
            runtime_required(&python),
            Some(Value::String("python".to_owned()))
        );
    }

    #[test]
    fn numeric_types_and_executable_edits_change_identity() {
        let with = |read: &str, kind: &str| {
            compile(&POINT.replace(
                r#""args['x']","type":"int""#,
                &format!(r#"{read},"type":"{kind}""#),
            ))
            .content_digest
        };
        let int_one = with(r#"{"literal":1}"#, "int");
        let float_one = with(r#"{"literal":1.0}"#, "float");
        let float_zero = with(r#"{"literal":0.0}"#, "float");
        let negative_zero = with(r#"{"literal":-0.0}"#, "float");
        assert_ne!(int_one, float_one);
        assert_ne!(float_zero, negative_zero);
        assert_ne!(
            compile(POINT).content_digest,
            compile(&POINT.replace("\"e\"", "\"e2\"")).content_digest
        );
    }

    #[test]
    fn writes_out_every_documented_default() {
        let paired = body(
            r#"{"target":{"module":"m","symbol":"f"},"start":{"at":{"event":"enter"}},
            "end":{"events":["return","unwind"]},
            "on":[{"at":{"event":"return"},"emit":{
                "event":{"name":"e"},
                "metrics":[{"type":"gauge","name":"n","unit":"1","value":1}],
                "span_update":{"target":"current","status":{"code":"ok"}}}}]}"#,
        );
        let expected = value(
            r#"{"target":{"module":"m","symbol":"f"},"start":{"at":{"event":"enter"},"capture":{}},
            "end":{"events":["return","unwind"]},"emit":{},
            "on":[{"at":{"event":"return"},"capture":{},"emit":{
                "event":{"name":"e","severity":"info","attributes":{},"requires":[]},
                "metrics":[{"type":"gauge","name":"n","unit":"1","value":1,"attributes":{}}],
                "span_update":{"target":"current","status":{"code":"ok"},"attributes":{},"links":[]}}}]}"#,
        );
        assert_eq!(paired, expected);
        // `on` isn't defaulted, and a span gets the same defaults as an update.
        let span_only = body(
            r#"{"target":{"module":"m","symbol":"f"},"start":{"at":{"event":"enter"}},
            "end":{"events":["return","unwind"]},
            "emit":{"span":{"name":"n","kind":"internal","parent":"root"}}}"#,
        );
        let expected = value(
            r#"{"target":{"module":"m","symbol":"f"},"start":{"at":{"event":"enter"},"capture":{}},
            "end":{"events":["return","unwind"]},
            "emit":{"span":{"name":"n","kind":"internal","parent":"root","attributes":{},"links":[]}}}"#,
        );
        assert_eq!(span_only, expected);
    }

    #[test]
    fn parses_reads_everywhere_and_touches_nothing_else() {
        let normalized = body(
            r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"return"},
            "capture":{"x":{"read":{"if":{"and":[{"not":{"present":{"path":"result['a']"}}},{"is_null":{"path":"result.b"}}]},
                "then":{"literal":"args['x']"},"else":{"if":{"present":{"field":"y"}},"then":"result","else":"locals['z']"}},"type":"string"},
                "y":{"read":"args['y']","type":"string"}},
            "when":{"present":{"path":"args['w']"}},
            "emit":{"event":{"name":"result['n']","attributes":{"path":"args['p']","read":"args['r']"}},
                "metrics":[{"type":"gauge","name":"n","unit":"1","value":1,"when":{"or":[{"present":{"path":"result['m']"}},{"eq":[1,1]}]}}]}}"#,
        );
        let read = |text: &str| {
            crate::read::parse_read(text)
                .ok()
                .unwrap()
                .to_value()
                .to_json()
        };
        let expected = format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"return"}},
            "capture":{{"x":{{"read":{{"if":{{"and":[{{"not":{{"present":{{"path":{}}}}}}},{{"is_null":{{"path":{}}}}}]}},
                "then":{{"literal":"args['x']"}},"else":{{"if":{{"present":{{"field":"y"}}}},"then":{},"else":{}}}}},"type":"string"}},
                "y":{{"read":{},"type":"string"}}}},
            "when":{{"present":{{"path":{}}}}},
            "emit":{{"event":{{"name":"result['n']","severity":"info","requires":[],"attributes":{{"path":"args['p']","read":"args['r']"}}}},
                "metrics":[{{"type":"gauge","name":"n","unit":"1","value":1,"attributes":{{}},"when":{{"or":[{{"present":{{"path":{}}}}},{{"eq":[1,1]}}]}}}}]}}}}"#,
            read("result['a']"),
            read("result.b"),
            read("result"),
            read("locals['z']"),
            read("args['y']"),
            read("args['w']"),
            read("result['m']"),
        );
        assert_eq!(normalized, value(&expected));
    }

    #[test]
    fn requirements_cover_every_point_and_root() {
        let compiled = compile(
            r#"{"target":{"module":"m","symbol":"f"},
            "start":{"at":{"event":"enter"},"capture":{"s":{"read":"args['s']","type":"int"}},
                "when":{"present":{"path":"locals['l']"}}},
            "end":{"events":["return","unwind"]},
            "on":[{"at":{"event":"except","handler":{"source":"E"}},
                   "capture":{"t":{"read":"exception.type","type":"string"}},
                   "emit":{"event":{"name":"e"}}},
                  {"at":{"event":"return"},"capture":{"d":{"read":"duration_s","type":"float"},"p":{"read":"start['s']","type":"int"}},
                   "emit":{"metrics":[{"type":"gauge","name":"n","unit":"1","value":1,"when":{"present":{"path":"result['r']"}}}]}}]}"#,
        );
        assert_eq!(
            compiled.requirements.points,
            ["enter", "except", "return", "unwind"]
        );
        assert_eq!(
            compiled.requirements.read_roots,
            [
                "args",
                "duration_s",
                "exception",
                "locals",
                "result",
                "start"
            ]
        );
        // A literal or a telemetry attribute named root isn't a read.
        let literal = compile(
            r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "capture":{"x":{"read":{"literal":"root"},"type":"string"}},
            "emit":{"event":{"name":"e","attributes":{"root":"args"}}}}"#,
        );
        assert!(literal.requirements.read_roots.is_empty());
    }

    #[test]
    fn output_paths_list_each_output_sorted_as_text() {
        let rule = r#"{"at":{"event":"return"},"emit":{"event":{"name":"e"}}}"#;
        let rules = [rule; 11].join(",");
        let compiled = compile(&format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
            "end":{{"events":["return","unwind"]}},
            "emit":{{"span":{{"name":"n","kind":"internal","parent":"root"}},
                "metrics":[{{"type":"gauge","name":"a","unit":"1","value":1}},{{"type":"gauge","name":"b","unit":"1","value":1}}]}},
            "on":[{rules}]}}"#
        ));
        assert_eq!(
            compiled.output_paths[..3],
            ["/emit/metrics/0", "/emit/metrics/1", "/emit/span"]
        );
        assert_eq!(compiled.output_paths[3], "/on/0/emit/event");
        assert_eq!(compiled.output_paths[4], "/on/1/emit/event");
        assert_eq!(compiled.output_paths[5], "/on/10/emit/event");
    }

    #[test]
    fn artifacts_get_fresh_opaque_ids() {
        let compiled = compile(POINT);
        let first = compiled.new_artifact().unwrap();
        let second = compiled.new_artifact().unwrap();
        let hex_id = |id: &str, prefix: &str| {
            let rest = id.strip_prefix(prefix).unwrap();
            rest.len() == 32
                && rest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        };
        assert!(hex_id(&first.definition_id, "def_"));
        assert!(hex_id(&first.outputs[0].output_id, "out_"));
        assert_ne!(first.definition_id, second.definition_id);
        assert_ne!(first.outputs[0].output_id, second.outputs[0].output_id);
        assert_eq!(
            first.compiled.content_digest,
            second.compiled.content_digest
        );
        let digest_hex = compiled.content_digest.strip_prefix("sha256:").unwrap();
        assert!(!digest_hex.contains(first.definition_id.strip_prefix("def_").unwrap()));
    }
}
