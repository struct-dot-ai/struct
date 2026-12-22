//! Structural validation against the SIL schema, compiled directly from the shared file
//! so there's no second copy to drift.
//!
//! This is a small JSON Schema evaluator, not a general one. It knows the keywords the schema uses
//! and refuses to load a schema that uses any other, so a new keyword can't be silently ignored.
//! It differs from Draft 2020-12 on one point: `"type": "integer"` means written as an integer, so
//! `1.0` doesn't fit, because SIL keeps numeric types as written.
//!
//! Each value is walked by a fixed number of schema branches, so a valid value takes linear time. A
//! refused one costs up to about 55 times more, because explaining a failure walks a subtree again
//! at each `oneOf` above it: about 1.3 s for 1 MiB built to do that, against about 25 ms for a valid
//! one. [`crate::check_document`] limits how much it explains, and [`crate::MAX_DEPTH`] limits the
//! multiplier.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex_lite::Regex;

use crate::diagnostics::{excerpt, Code, Diagnostic};
use crate::json::{parse, Object, Value};
use crate::runtime::Runtime;

const SCHEMA_TEXT: &str = include_str!("../../../contracts/sil/schema/sil-0.1.0.schema.json");

/// The most problems [`validate_schema`] reports for one document.
pub const MAX_SCHEMA_DIAGNOSTICS: usize = 100;

/// Check a parsed document's structure. An empty result means it matches the schema. Problems come
/// in a stable order, and stop at [`MAX_SCHEMA_DIAGNOSTICS`].
pub fn validate_schema(document: &Value) -> Vec<Diagnostic> {
    let schema = embedded_schema();
    let runtime = match document {
        Value::Object(root) => match root.get("runtime") {
            Some(Value::String(name)) => Runtime::parse(name),
            _ => None,
        },
        _ => None,
    };
    let mut out = Out::collecting(runtime);
    schema.check(schema.root, document, &Path::Root, &mut out);
    diagnostics(out)
}

/// Whether one item of a document's `observations` matches the schema. This builds no messages.
pub(crate) fn observation_matches(observation: &Value) -> bool {
    let schema = embedded_schema();
    schema
        .observation
        .is_some_and(|node| schema.accepts(node, observation, &Path::Root))
}

/// Explain why one item of a document's `observations` doesn't match the schema.
pub(crate) fn explain_observation(
    index: usize,
    observation: &Value,
    runtime: Option<Runtime>,
) -> Vec<Diagnostic> {
    let schema = embedded_schema();
    let observations = Path::Key(&Path::Root, "observations");
    let path = Path::Index(&observations, index);
    let mut out = Out::collecting(runtime);
    if let Some(node) = schema.observation {
        schema.check(node, observation, &path, &mut out);
    }
    diagnostics(out)
}

fn diagnostics(out: Out) -> Vec<Diagnostic> {
    out.issues
        .into_iter()
        .map(|issue| Diagnostic {
            code: Code::JsonSchema,
            message: issue.message,
            path: Some(issue.path),
            position: None,
        })
        .collect()
}

fn embedded_schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        // The text is fixed at compile time, and a test loads it, so this can't fail on any input.
        Schema::compile(SCHEMA_TEXT).expect("the embedded SIL schema is loadable")
    })
}

/// Where a value is. It lives on the stack and only becomes a string for a reported problem, so a
/// valid document costs no allocation here.
pub(crate) enum Path<'a> {
    Root,
    Key(&'a Path<'a>, &'a str),
    Index(&'a Path<'a>, usize),
}

impl Path<'_> {
    fn depth(&self) -> usize {
        match self {
            Path::Root => 0,
            Path::Key(parent, _) | Path::Index(parent, _) => parent.depth() + 1,
        }
    }

    /// Render a JSON pointer. A very long key is shortened, so it stays readable and bounded.
    pub(crate) fn pointer(&self) -> String {
        match self {
            Path::Root => String::new(),
            Path::Key(parent, key) => {
                let escaped = excerpt(key).replace('~', "~0").replace('/', "~1");
                format!("{}/{escaped}", parent.pointer())
            }
            Path::Index(parent, index) => format!("{}/{index}", parent.pointer()),
        }
    }
}

struct Issue {
    depth: usize,
    path: String,
    message: String,
}

/// Collects problems, or in quiet mode only records that there was one and stops early. Quiet mode
/// is how `oneOf` tries its branches cheaply; messages are only built when a document is refused.
struct Out {
    collect: bool,
    runtime: Option<Runtime>,
    failed: bool,
    issues: Vec<Issue>,
}

impl Out {
    fn quiet() -> Self {
        Out {
            collect: false,
            runtime: None,
            failed: false,
            issues: Vec::new(),
        }
    }

    fn collecting(runtime: Option<Runtime>) -> Self {
        Out {
            collect: true,
            runtime,
            ..Out::quiet()
        }
    }

    fn fail(&mut self, path: &Path, message: impl FnOnce() -> String) {
        self.failed = true;
        if self.collect && self.issues.len() < MAX_SCHEMA_DIAGNOSTICS {
            self.issues.push(Issue {
                depth: path.depth(),
                path: path.pointer(),
                message: message(),
            });
        }
    }

    fn absorb(&mut self, issues: Vec<Issue>) {
        self.failed = true;
        let room = MAX_SCHEMA_DIAGNOSTICS.saturating_sub(self.issues.len());
        self.issues.extend(issues.into_iter().take(room));
    }

    fn done(&self) -> bool {
        self.failed && (!self.collect || self.issues.len() >= MAX_SCHEMA_DIAGNOSTICS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonType {
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl JsonType {
    fn parse(name: &str) -> Result<Self, String> {
        match name {
            "boolean" => Ok(JsonType::Boolean),
            "integer" => Ok(JsonType::Integer),
            "number" => Ok(JsonType::Number),
            "string" => Ok(JsonType::String),
            "array" => Ok(JsonType::Array),
            "object" => Ok(JsonType::Object),
            other => Err(format!("unsupported type {other}")),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            JsonType::Boolean => "a boolean",
            JsonType::Integer => "an integer",
            JsonType::Number => "a number",
            JsonType::String => "a string",
            JsonType::Array => "an array",
            JsonType::Object => "an object",
        }
    }

    fn accepts(self, value: &Value) -> bool {
        matches!(
            (self, value),
            (JsonType::Boolean, Value::Bool(_))
                | (JsonType::Integer, Value::Int(_))
                | (JsonType::Number, Value::Int(_) | Value::Float(_))
                | (JsonType::String, Value::String(_))
                | (JsonType::Array, Value::Array(_))
                | (JsonType::Object, Value::Object(_))
        )
    }
}

#[derive(Default)]
enum Additional {
    #[default]
    Allowed,
    Refused,
    Schema(usize),
}

#[derive(Default)]
struct Node {
    reference: Option<usize>,
    types: Vec<JsonType>,
    constant: Option<Value>,
    allowed: Vec<Value>,
    min_length: Option<usize>,
    max_length: Option<usize>,
    pattern: Option<Regex>,
    minimum: Option<i64>,
    min_items: Option<usize>,
    max_items: Option<usize>,
    unique_items: bool,
    items: Option<usize>,
    properties: BTreeMap<String, usize>,
    required: Vec<String>,
    additional: Additional,
    property_names: Option<usize>,
    min_properties: Option<usize>,
    one_of: Vec<usize>,
    any_of: Vec<usize>,
}

struct Schema {
    nodes: Vec<Node>,
    root: usize,
    /// The `observation` definition, which every item of `observations` must match.
    observation: Option<usize>,
    span_update: Option<usize>,
    legacy_target_explanation: Option<(usize, Vec<usize>)>,
}

impl Schema {
    fn compile(text: &str) -> Result<Schema, String> {
        let document = parse(text.as_bytes()).map_err(|error| error.to_string())?;
        let root = as_object(&document, "the schema")?;
        let mut compiler = Compiler::default();
        // Reserve every definition's slot first, because definitions refer to each other.
        let mut definitions = Vec::new();
        if let Some(defs) = root.get("$defs") {
            for (name, schema) in as_object(defs, "$defs")?.iter() {
                let slot = compiler.nodes.len();
                compiler.nodes.push(Node::default());
                compiler.definitions.insert(name.to_owned(), slot);
                definitions.push((slot, schema));
            }
        }
        for (slot, schema) in definitions {
            compiler.nodes[slot] = compiler.build(schema)?;
        }
        let legacy_target_explanation = compiler
            .definitions
            .get("target")
            .zip(compiler.definitions.get("rustEntryTarget"))
            .map(|(&target, &rust)| {
                let branches = compiler.nodes[target]
                    .one_of
                    .iter()
                    .copied()
                    .filter(|&branch| compiler.nodes[branch].reference != Some(rust))
                    .collect();
                (target, branches)
            });
        let root = compiler.node(&document)?;
        Ok(Schema {
            observation: compiler.definitions.get("observation").copied(),
            span_update: compiler.definitions.get("spanUpdate").copied(),
            legacy_target_explanation,
            nodes: compiler.nodes,
            root,
        })
    }

    fn accepts(&self, node: usize, value: &Value, path: &Path) -> bool {
        let mut out = Out::quiet();
        self.check(node, value, path, &mut out);
        !out.failed
    }

    fn check(&self, node_id: usize, value: &Value, path: &Path, out: &mut Out) {
        let Some(node) = self.nodes.get(node_id) else {
            return;
        };
        if let Some(reference) = node.reference {
            self.check(reference, value, path, out);
        }
        if !node.types.is_empty() && !node.types.iter().any(|kind| kind.accepts(value)) {
            out.fail(path, || {
                let names: Vec<_> = node.types.iter().map(|kind| kind.name()).collect();
                format!("expected {}, found {}", names.join(" or "), value.kind())
            });
        }
        if let Some(constant) = &node.constant {
            if value != constant {
                out.fail(path, || format!("expected {}", describe(constant)));
            }
        }
        if !node.allowed.is_empty() && !node.allowed.contains(value) {
            out.fail(path, || {
                let names: Vec<_> = node.allowed.iter().map(describe).collect();
                format!("expected one of {}", names.join(", "))
            });
        }
        if out.done() {
            return;
        }
        match value {
            Value::String(text) => check_string(node, text, path, out),
            Value::Int(number) => check_minimum(node, *number as f64, path, out),
            Value::Float(number) => check_minimum(node, *number, path, out),
            Value::Array(items) => self.check_array(node, items, path, out),
            Value::Object(object) => self.check_object(node, object, path, out),
            Value::Null | Value::Bool(_) => {}
        }
        if out.done() {
            return;
        }
        if !node.one_of.is_empty() {
            let mut matches = 0;
            for branch in &node.one_of {
                if self.accepts(*branch, value, path) {
                    matches += 1;
                }
            }
            match matches {
                0 => {
                    let branches = match &self.legacy_target_explanation {
                        Some((target, branches))
                            if *target == node_id
                                && matches!(out.runtime, Some(Runtime::Python | Runtime::Node)) =>
                        {
                            branches
                        }
                        _ => &node.one_of,
                    };
                    self.explain(branches, value, path, out);
                }
                1 => {}
                _ => out.fail(path, || "matches more than one allowed shape".to_owned()),
            }
        }
        if !node.any_of.is_empty()
            && !node
                .any_of
                .iter()
                .any(|branch| self.accepts(*branch, value, path))
        {
            if self.span_update == Some(node_id) {
                out.fail(path, || {
                    "A span update must set at least one attribute, change the name or status, or add a link.".to_owned()
                });
            } else {
                self.explain(&node.any_of, value, path, out);
            }
        }
    }

    /// Say why no branch matched. A branch that got further into the value is what the author was
    /// most likely writing, so report its problems. If none got further, name the closest.
    fn explain(&self, branches: &[usize], value: &Value, path: &Path, out: &mut Out) {
        if !out.collect {
            out.failed = true;
            return;
        }
        let deepest = |issues: &[Issue]| issues.iter().map(|issue| issue.depth).max().unwrap_or(0);
        let closest = branches
            .iter()
            .map(|branch| {
                let mut attempt = Out::collecting(out.runtime);
                self.check(*branch, value, path, &mut attempt);
                attempt.issues
            })
            .min_by_key(|issues| (Reverse(deepest(issues)), issues.len()))
            .unwrap_or_default();
        if deepest(&closest) > path.depth() {
            out.absorb(closest);
        } else {
            out.fail(path, || {
                let reason = closest.first().map_or("", |issue| issue.message.as_str());
                format!(
                    "doesn't match any of the {} allowed shapes; the closest says: {reason}",
                    branches.len()
                )
            });
        }
    }

    fn check_array(&self, node: &Node, items: &[Value], path: &Path, out: &mut Out) {
        if node.min_items.is_some_and(|minimum| items.len() < minimum) {
            out.fail(path, || {
                format!(
                    "expected at least {} items, found {}",
                    node.min_items.unwrap_or_default(),
                    items.len()
                )
            });
        }
        if node.max_items.is_some_and(|maximum| items.len() > maximum) {
            out.fail(path, || {
                format!(
                    "expected at most {} items, found {}",
                    node.max_items.unwrap_or_default(),
                    items.len()
                )
            });
        }
        if node.unique_items {
            // Compiling checked that unique arrays hold strings, and anything else in one is
            // refused by `items`. Hashing keeps a huge array linear.
            let mut seen = HashSet::new();
            let repeat = items.iter().find_map(|item| match item {
                Value::String(text) if !seen.insert(text.as_str()) => Some(text),
                _ => None,
            });
            if let Some(repeat) = repeat {
                out.fail(path, || format!("\"{}\" is repeated", excerpt(repeat)));
            }
        }
        if let Some(schema) = node.items {
            for (index, item) in items.iter().enumerate() {
                if out.done() {
                    return;
                }
                self.check(schema, item, &Path::Index(path, index), out);
            }
        }
    }

    fn check_object(&self, node: &Node, object: &Object, path: &Path, out: &mut Out) {
        for name in &node.required {
            if object.get(name).is_none() {
                out.fail(path, || format!("missing required field \"{name}\""));
            }
        }
        if node
            .min_properties
            .is_some_and(|minimum| object.len() < minimum)
        {
            out.fail(path, || {
                format!(
                    "expected at least {} fields, found {}",
                    node.min_properties.unwrap_or_default(),
                    object.len()
                )
            });
        }
        for (key, value) in object.iter() {
            if out.done() {
                return;
            }
            let child = Path::Key(path, key);
            if let Some(names) = node.property_names {
                self.check(names, &Value::String(key.to_owned()), &child, out);
            }
            match (node.properties.get(key), &node.additional) {
                (Some(schema), _) | (None, Additional::Schema(schema)) => {
                    self.check(*schema, value, &child, out);
                }
                (None, Additional::Refused) => {
                    out.fail(path, || format!("unknown field \"{}\"", excerpt(key)));
                }
                (None, Additional::Allowed) => {}
            }
        }
    }
}

fn check_string(node: &Node, text: &str, path: &Path, out: &mut Out) {
    if node.min_length.is_some() || node.max_length.is_some() {
        let characters = text.chars().count();
        if node.min_length.is_some_and(|minimum| characters < minimum) {
            out.fail(path, || {
                format!(
                    "expected at least {} characters, found {characters}",
                    node.min_length.unwrap_or_default()
                )
            });
        }
        if node.max_length.is_some_and(|maximum| characters > maximum) {
            out.fail(path, || {
                format!(
                    "expected at most {} characters, found {characters}",
                    node.max_length.unwrap_or_default()
                )
            });
        }
    }
    if let Some(pattern) = &node.pattern {
        if !pattern.is_match(text) {
            out.fail(path, || {
                format!("\"{}\" doesn't match {}", excerpt(text), pattern.as_str())
            });
        }
    }
}

fn check_minimum(node: &Node, number: f64, path: &Path, out: &mut Out) {
    if let Some(minimum) = node.minimum {
        if number < minimum as f64 {
            out.fail(path, || format!("expected at least {minimum}"));
        }
    }
}

/// Write a schema constant in a message. The schema's constants are strings and arrays of them.
fn describe(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{text}\""),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(describe).collect();
            format!("[{}]", items.join(", "))
        }
        other => other.kind().to_owned(),
    }
}

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Object, String> {
    match value {
        Value::Object(object) => Ok(object),
        other => Err(format!("{what} must be an object, not {}", other.kind())),
    }
}

fn as_array<'a>(value: &'a Value, what: &str) -> Result<&'a [Value], String> {
    match value {
        Value::Array(items) => Ok(items),
        other => Err(format!("{what} must be an array, not {}", other.kind())),
    }
}

fn as_str<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    match value {
        Value::String(text) => Ok(text),
        other => Err(format!("{what} must be a string, not {}", other.kind())),
    }
}

fn as_count(value: &Value, what: &str) -> Result<usize, String> {
    match value {
        Value::Int(number) => {
            usize::try_from(*number).map_err(|_| format!("{what} must not be negative"))
        }
        other => Err(format!("{what} must be an integer, not {}", other.kind())),
    }
}

#[derive(Default)]
struct Compiler {
    nodes: Vec<Node>,
    definitions: BTreeMap<String, usize>,
}

impl Compiler {
    fn node(&mut self, schema: &Value) -> Result<usize, String> {
        let node = self.build(schema)?;
        self.nodes.push(node);
        Ok(self.nodes.len() - 1)
    }

    fn branches(&mut self, value: &Value, keyword: &str) -> Result<Vec<usize>, String> {
        as_array(value, keyword)?
            .iter()
            .map(|branch| self.node(branch))
            .collect()
    }

    fn build(&mut self, schema: &Value) -> Result<Node, String> {
        let mut node = Node::default();
        for (keyword, value) in as_object(schema, "a schema")?.iter() {
            match keyword {
                // Annotations, or definitions already handled by `compile`.
                "$schema" | "$id" | "$comment" | "$defs" | "title" | "description" | "default" => {}
                "$ref" => {
                    let target = as_str(value, keyword)?;
                    let name = target
                        .strip_prefix("#/$defs/")
                        .ok_or_else(|| format!("unsupported $ref {target}"))?;
                    let slot = self.definitions.get(name);
                    node.reference =
                        Some(*slot.ok_or_else(|| format!("unknown definition {name}"))?);
                }
                "type" => {
                    node.types = match value {
                        Value::Array(names) => names
                            .iter()
                            .map(|name| JsonType::parse(as_str(name, keyword)?))
                            .collect::<Result<_, _>>()?,
                        name => vec![JsonType::parse(as_str(name, keyword)?)?],
                    };
                }
                "const" => node.constant = Some(value.clone()),
                "enum" => node.allowed = as_array(value, keyword)?.to_vec(),
                "minLength" => node.min_length = Some(as_count(value, keyword)?),
                "maxLength" => node.max_length = Some(as_count(value, keyword)?),
                "pattern" => {
                    let pattern = Regex::new(as_str(value, keyword)?);
                    node.pattern = Some(pattern.map_err(|error| error.to_string())?);
                }
                "minimum" => match value {
                    Value::Int(minimum) => node.minimum = Some(*minimum),
                    other => return Err(format!("minimum must be an integer, not {other:?}")),
                },
                "minItems" => node.min_items = Some(as_count(value, keyword)?),
                "maxItems" => node.max_items = Some(as_count(value, keyword)?),
                "uniqueItems" => node.unique_items = *value == Value::Bool(true),
                "items" => node.items = Some(self.node(value)?),
                "properties" => {
                    for (name, property) in as_object(value, keyword)?.iter() {
                        let property = self.node(property)?;
                        node.properties.insert(name.to_owned(), property);
                    }
                }
                "required" => {
                    node.required = as_array(value, keyword)?
                        .iter()
                        .map(|name| as_str(name, keyword).map(str::to_owned))
                        .collect::<Result<_, _>>()?;
                }
                "additionalProperties" => {
                    node.additional = match value {
                        Value::Bool(true) => Additional::Allowed,
                        Value::Bool(false) => Additional::Refused,
                        other => Additional::Schema(self.node(other)?),
                    };
                }
                "propertyNames" => node.property_names = Some(self.node(value)?),
                "minProperties" => node.min_properties = Some(as_count(value, keyword)?),
                "oneOf" => node.one_of = self.branches(value, keyword)?,
                "anyOf" => node.any_of = self.branches(value, keyword)?,
                other => return Err(format!("unsupported schema keyword {other}")),
            }
        }
        if node.unique_items {
            let holds_strings = node.items.and_then(|items| self.nodes.get(items));
            if !holds_strings.is_some_and(|items| items.types == [JsonType::String]) {
                return Err("uniqueItems is only supported on arrays of strings".to_owned());
            }
        }
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document with one observation whose only version has this definition.
    fn with_definition(definition: &str) -> Value {
        let document = format!(
            r#"{{"version":"0.1.0","runtime":"python","observations":[
                {{"id":"a","description":"b","versions":[{{"definition":{definition}}}]}}]}}"#
        );
        parse(document.as_bytes()).expect("well-formed")
    }

    /// A definition with this value in `at`, and this condition in `when`.
    fn point_definition(at: &str, when: &str) -> String {
        format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{at},"when":{when},
                "emit":{{"event":{{"name":"n"}}}}}}"#
        )
    }

    fn location_at(line: &str) -> Value {
        let digest = "0".repeat(64);
        let at = format!(
            r#"{{"event":"location","location":{{"line":{line},"column":0,
                "source_digest":"sha256:{digest}"}}}}"#
        );
        with_definition(&point_definition(&at, r#"{"present":{"path":"x"}}"#))
    }

    #[test]
    fn the_embedded_schema_loads() {
        let schema = Schema::compile(SCHEMA_TEXT).unwrap();
        assert!(!schema.nodes.is_empty());
        assert!(schema.observation.is_some());
    }

    /// `check_document` reads `observations` itself and checks each item against `observation`, so
    /// it would silently miss anything else the schema said about the array.
    #[test]
    fn the_schema_only_says_what_check_document_enforces_about_observations() {
        let schema = Schema::compile(SCHEMA_TEXT).unwrap();
        let array = &schema.nodes[schema.nodes[schema.root].properties["observations"]];
        assert_eq!(array.types, [JsonType::Array]);
        assert_eq!(array.min_items, Some(0));
        assert_eq!(array.max_items, None);
        assert!(!array.unique_items);
        assert!(array.one_of.is_empty() && array.any_of.is_empty());
        assert!(array.constant.is_none() && array.allowed.is_empty());
        let items = &schema.nodes[array.items.unwrap()];
        assert_eq!(items.reference, schema.observation);
    }

    #[test]
    fn a_schema_with_an_unknown_keyword_is_refused() {
        let error = Schema::compile(r#"{"type":"string","format":"date-time"}"#)
            .err()
            .unwrap();
        assert!(error.contains("format"), "{error}");
        let nested = r#"{"properties":{"a":{"items":{"contains":{}}}}}"#;
        let error = Schema::compile(nested).err().unwrap();
        assert!(error.contains("contains"), "{error}");
    }

    #[test]
    fn a_schema_with_a_bad_reference_is_refused() {
        assert!(Schema::compile(r##"{"$ref":"#/$defs/missing"}"##).is_err());
        assert!(Schema::compile(r##"{"$ref":"https://example.com/x"}"##).is_err());
    }

    #[test]
    fn unique_items_needs_strings() {
        let schema = r#"{"type":"array","items":{"type":"number"},"uniqueItems":true}"#;
        assert!(Schema::compile(schema).is_err());
    }

    #[test]
    fn integer_means_written_as_an_integer() {
        assert_eq!(validate_schema(&location_at("1")), []);
        let problems = validate_schema(&location_at("1.0"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.message.contains("an integer")),
            "{problems:?}"
        );
    }

    #[test]
    fn minimum_applies() {
        assert!(!validate_schema(&location_at("0")).is_empty());
    }

    #[test]
    fn patterns_match_the_whole_string_with_no_trailing_newline() {
        let target = |symbol: &str| {
            with_definition(&format!(
                r#"{{"target":{{"module":"m","symbol":"{symbol}"}},"at":{{"event":"enter"}},
                    "emit":{{"event":{{"name":"n"}}}}}}"#
            ))
        };
        assert_eq!(validate_schema(&target("a.b_1")), []);
        assert!(!validate_schema(&target("a.b\\n")).is_empty());
        assert!(!validate_schema(&target("a b")).is_empty());
    }

    #[test]
    fn length_counts_characters_not_bytes() {
        let description = |text: &str| {
            let document = format!(
                r#"{{"version":"0.1.0","runtime":"python","observations":[
                    {{"id":"a","description":"{text}","versions":[]}}]}}"#
            );
            parse(document.as_bytes()).unwrap()
        };
        assert_eq!(validate_schema(&description(&"é".repeat(1024))), []);
        assert!(!validate_schema(&description(&"é".repeat(1025))).is_empty());
    }

    #[test]
    fn reports_where_and_why() {
        let document = parse(br#"{"version":"0.1.0","runtime":"python","observations":[{"id":"a","versions":[],"extra":1}]}"#).unwrap();
        let problems = validate_schema(&document);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert_eq!(problems[0].path.as_deref(), Some("/observations/0"));
        assert!(problems[0].message.contains("description"));
        assert!(problems[1].message.contains("extra"));
    }

    #[test]
    fn points_into_the_branch_that_got_furthest() {
        let definition = point_definition(r#"{"event":"enter"}"#, r#"{"eq":[1]}"#);
        let problems = validate_schema(&with_definition(&definition));
        assert_eq!(
            problems[0].path.as_deref(),
            Some("/observations/0/versions/0/definition/when/eq"),
            "{problems:?}"
        );
        assert!(problems[0].message.contains("at least 2"));
    }

    #[test]
    fn json_pointers_escape_keys() {
        let path = Path::Root;
        let child = Path::Key(&path, "a/b~c");
        assert_eq!(child.pointer(), "/a~1b~0c");
    }

    #[test]
    fn diagnostics_are_capped_and_repeatable() {
        let unknown: Vec<_> = (0..1000).map(|index| format!(r#""k{index}":1"#)).collect();
        let document = format!("{{{}}}", unknown.join(","));
        let document = parse(document.as_bytes()).unwrap();
        let problems = validate_schema(&document);
        assert_eq!(problems.len(), MAX_SCHEMA_DIAGNOSTICS);
        assert_eq!(problems, validate_schema(&document));
    }

    #[test]
    fn repeated_required_aliases_are_found_in_a_long_array() {
        let aliases: Vec<_> = (0..80_000).map(|index| format!(r#""a{index}""#)).collect();
        let definition = format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "emit":{{"event":{{"name":"n","requires":[{},"a0"]}}}}}}"#,
            aliases.join(",")
        );
        let problems = validate_schema(&with_definition(&definition));
        assert!(
            problems
                .iter()
                .any(|problem| problem.message.contains("repeated")),
            "{problems:?}"
        );
    }

    fn refused(definition: &str) -> Vec<Diagnostic> {
        let problems = validate_schema(&with_definition(definition));
        assert!(!problems.is_empty(), "accepted: {definition}");
        problems
    }

    const TARGET: &str = r#""target":{"module":"m","symbol":"f"}"#;
    const ENTER: &str = r#""at":{"event":"enter"}"#;

    #[test]
    fn any_of_needs_one_branch() {
        // A span update with only a target changes nothing.
        let empty_update = r#""emit":{"span_update":{"target":"current"}}"#;
        refused(&format!("{{{TARGET},{ENTER},{empty_update}}}"));
        let named_update = r#""emit":{"span_update":{"target":"current","name":"n"}}"#;
        let accepted = with_definition(&format!("{{{TARGET},{ENTER},{named_update}}}"));
        assert_eq!(validate_schema(&accepted), []);
        // A paired definition with neither `emit` nor `on` does nothing.
        let bounds = r#""start":{"at":{"event":"enter"}},"end":{"events":["return","unwind"]}"#;
        refused(&format!("{{{TARGET},{bounds}}}"));
    }

    #[test]
    fn min_properties_applies() {
        refused(&format!(r#"{{{TARGET},{ENTER},"emit":{{}}}}"#));
    }

    #[test]
    fn property_names_apply() {
        let capture = |name: &str| {
            format!(
                r#"{{{TARGET},{ENTER},"capture":{{"{name}":{{"read":"args['a']","type":"int"}}}},
                    "emit":{{"event":{{"name":"n"}}}}}}"#
            )
        };
        assert_eq!(validate_schema(&with_definition(&capture("good_1"))), []);
        refused(&capture("1bad"));
        let attributes = |name: &str| {
            format!(
                r#"{{{TARGET},{ENTER},"emit":{{"event":{{"name":"n","attributes":{{"{name}":1}}}}}}}}"#
            )
        };
        assert_eq!(validate_schema(&with_definition(&attributes("a.b"))), []);
        refused(&attributes(""));
    }

    #[test]
    fn max_items_applies() {
        let when = |operands: &str| {
            with_definition(&point_definition(
                r#"{"event":"enter"}"#,
                &format!(r#"{{"eq":[{operands}]}}"#),
            ))
        };
        assert_eq!(validate_schema(&when("1,1")), []);
        assert!(!validate_schema(&when("1,1,1")).is_empty());
    }

    #[test]
    fn one_of_refuses_more_than_one_match() {
        let schema = Schema::compile(r#"{"oneOf":[{"type":"number"},{"type":"integer"}]}"#);
        let schema = schema.unwrap();
        assert!(schema.accepts(schema.root, &Value::Float(1.0), &Path::Root));
        assert!(!schema.accepts(schema.root, &Value::Int(1), &Path::Root));
        assert!(!schema.accepts(schema.root, &Value::Null, &Path::Root));
    }

    #[test]
    fn the_cap_holds_when_a_branch_explanation_is_added() {
        // Sorted first, these unknown fields are found before the definition is explained.
        let unknown: Vec<_> = (0..60).map(|index| format!(r#""a{index}":1"#)).collect();
        let bad_conditions = vec![r#"{"present":{}}"#; 200].join(",");
        let definition = point_definition(
            r#"{"event":"enter"}"#,
            &format!(r#"{{"and":[{bad_conditions}]}}"#),
        );
        let document = format!(
            r#"{{"version":"0.1.0","runtime":"python","observations":[{{{},"id":"a",
                "description":"b","versions":[{{"definition":{definition}}}]}}]}}"#,
            unknown.join(",")
        );
        let problems = validate_schema(&parse(document.as_bytes()).unwrap());
        assert_eq!(problems.len(), MAX_SCHEMA_DIAGNOSTICS);
        assert!(problems.iter().any(|problem| {
            problem
                .path
                .as_deref()
                .is_some_and(|path| path.contains("/when"))
        }));
    }

    #[test]
    fn huge_values_give_short_diagnostics() {
        let long = "k".repeat(100_000);
        let assert_short = |problems: Vec<Diagnostic>, what: &str| {
            for problem in problems {
                let size = problem.to_string().len();
                assert!(size < 1000, "{what}: {size} bytes");
            }
        };
        // An unknown field.
        let document = format!(r#"{{"{long}":1}}"#);
        let document = parse(document.as_bytes()).unwrap();
        assert_short(validate_schema(&document), "unknown field");
        // A value that fails a pattern.
        let symbol = format!(
            r#"{{"target":{{"module":"m","symbol":"{long} "}},{ENTER},"emit":{{"event":{{"name":"n"}}}}}}"#
        );
        assert_short(refused(&symbol), "pattern");
        // A repeated item.
        let repeat = format!(
            r#"{{{TARGET},{ENTER},"emit":{{"event":{{"name":"n","requires":["{long}","{long}"]}}}}}}"#
        );
        assert_short(refused(&repeat), "repeat");
        // A long key on the path to a problem.
        let attribute = format!(
            r#"{{{TARGET},{ENTER},"emit":{{"event":{{"name":"n","attributes":{{"{long}":null}}}}}}}}"#
        );
        assert_short(refused(&attribute), "pointer");
    }

    /// The deepest condition the parser allows, valid and then wrong at the bottom, on a thread
    /// with a small stack. Recursion is bounded by the parser's depth limit.
    #[test]
    fn deep_documents_fit_on_a_small_stack() {
        let run = || {
            // Six levels of wrapping reach `when`, and the bottom condition adds two more.
            let wrapping = 8;
            let levels = crate::MAX_DEPTH - wrapping;
            let condition = |bottom: &str| {
                format!(
                    "{}{bottom}{}",
                    r#"{"not":"#.repeat(levels),
                    "}".repeat(levels)
                )
            };
            let good = point_definition(
                r#"{"event":"enter"}"#,
                &condition(r#"{"present":{"path":"x"}}"#),
            );
            assert_eq!(validate_schema(&with_definition(&good)), []);
            let bad = point_definition(r#"{"event":"enter"}"#, &condition(r#"{"present":{}}"#));
            assert!(!validate_schema(&with_definition(&bad)).is_empty());
        };
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(run)
            .unwrap()
            .join()
            .unwrap();
    }
}
