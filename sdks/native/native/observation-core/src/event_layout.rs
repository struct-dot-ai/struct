//! The native layout of an event Observation, built from its artifact and its selected target:
//! what native event output needs to emit the event with no Python (see `event_output.rs`), so
//! installing a standalone event needs no Python output binding. Pure: no Python, no GIL.
#![forbid(unsafe_code)]

use serde::Deserialize;
use serde_json::{json, value::RawValue, Map, Value};
use std::ops::Range;

/// What the SDK's event policy fixes for every layout: the attribute keys to redact, as
/// lowercase `fnmatch` patterns, and the attribute count and length limits.
#[derive(Clone, Debug, Default)]
pub struct EventPolicy {
    pub patterns: Vec<String>,
    pub count_limit: i64,
    pub length_limit: i64,
}

/// The selected target's code attributes: `code.function.name` is the module and qualified
/// name, then the file and first line when known.
#[derive(Default)]
pub struct TargetCode<'a> {
    pub qualname: &'a str,
    pub filename: Option<&'a str>,
    pub first_line: Option<i32>,
}

impl TargetCode<'_> {
    pub fn fields(&self, module: &str) -> Vec<(&'static str, Value)> {
        let mut code: Vec<(&str, Value)> = vec![(
            "code.function.name",
            Value::String(format!("{module}.{}", self.qualname)),
        )];
        if let Some(filename) = self.filename {
            code.push(("code.file.path", Value::String(filename.to_owned())));
        }
        if let Some(line) = self.first_line {
            code.push(("code.line.number", Value::from(line)));
        }
        code
    }
}

/// Immutable fields used to build layouts for a single-event definition. The target's current
/// filename and line, redaction and limits are applied each time it is installed.
pub struct EventDefinition {
    module: String,
    output: String,
    name: String,
    severity: String,
    /// Location in the immutable configuration record. Large static values stay in that record.
    attributes: Option<Range<usize>>,
}

impl EventDefinition {
    pub fn from_artifact(artifact: &Value, document: &[u8]) -> Option<Self> {
        let outputs = artifact.get("outputs")?.as_array()?;
        let [output] = outputs.as_slice() else {
            return None;
        };
        if output.get("action_path")?.as_str()? != "/emit/event" {
            return None;
        }
        let output_id = output.get("output_id")?.as_str()?;
        let definition = artifact.get("definition")?;
        if definition.get("on").is_some() || definition.get("start").is_some() {
            return None;
        }
        let spec = definition.get("emit")?.get("event")?;
        let name = spec.get("name")?.as_str()?.to_owned();
        let severity = spec
            .get("severity")
            .map_or(Some("info"), Value::as_str)?
            .to_uppercase();
        let output = output_id.to_owned();
        let module = definition
            .get("target")?
            .get("module")?
            .as_str()?
            .to_owned();
        let attributes = match spec.get("attributes") {
            None => None,
            Some(value) => {
                let values = value.as_object()?;
                if !values
                    .values()
                    .all(|value| is_field(value) || is_plain(value, true))
                {
                    return None;
                }
                if values.is_empty() {
                    None
                } else {
                    Some(attribute_range(document)?)
                }
            }
        };
        Some(Self {
            module,
            output,
            name,
            severity,
            attributes,
        })
    }

    /// A new encoding can also move the identical artifact within its record.
    pub fn relocate(&mut self, document: &[u8]) -> Option<()> {
        if self.attributes.is_some() {
            self.attributes = Some(attribute_range(document)?);
        }
        Some(())
    }

    pub fn layout(
        &self,
        document: &[u8],
        target: &TargetCode<'_>,
        policy: &EventPolicy,
    ) -> Option<Vec<u8>> {
        // Python's bracket/range redaction uses rules this matcher cannot reproduce.
        if policy.patterns.iter().any(|pattern| pattern.contains('[')) {
            return None;
        }
        let attributes = match &self.attributes {
            None => Map::new(),
            Some(range) => {
                let value = sil_core::parse(document.get(range.clone())?).ok()?;
                let Value::Object(attributes) = crate::selection::from_sil(&value) else {
                    return None;
                };
                attributes
            }
        };
        // Rust and CPython lowercase some non-ASCII letters differently (Unicode table versions),
        // so a key Python would redact could slip through. Decline the layout in this case.
        if !policy.patterns.is_empty() && attributes.keys().any(|key| !key.is_ascii()) {
            return None;
        }
        let code = target.fields(&self.module);
        let redact: Vec<&str> = attributes
            .keys()
            .map(String::as_str)
            .chain(code.iter().map(|(key, _)| *key))
            .chain([
                "struct.capture.metadata_version",
                "struct.capture.refs",
                "struct.capture.field_states",
                "log.record.uid",
            ])
            .filter(|key| {
                let lower = key.to_lowercase();
                policy
                    .patterns
                    .iter()
                    .any(|pattern| fnmatch(&lower, pattern))
            })
            .collect();
        let document = json!({
            "path": "/emit/event",
            "output": self.output,
            "prefix": "",
            "name": self.name,
            "severity": self.severity,
            "attributes": attributes
                .iter()
                .map(|(key, value)| json!([key, value]))
                .collect::<Vec<_>>(),
            "code": code.iter().map(|(key, value)| json!([key, value])).collect::<Vec<_>>(),
            "redact": redact,
            "count_limit": policy.count_limit,
            "length_limit": policy.length_limit,
        });
        serde_json::to_vec(&document).ok()
    }
}

/// Borrow the exact JSON of the event's attributes. The SIL reader has already checked these
/// values. Caching offsets keeps a large static payload out of the installer's per-definition
/// state while allowing publication to decode just the attributes its bounded batch needs.
fn attribute_range(document: &[u8]) -> Option<Range<usize>> {
    #[derive(Deserialize)]
    struct Record<'a> {
        #[serde(borrow)]
        artifact: Artifact<'a>,
    }
    #[derive(Deserialize)]
    struct Artifact<'a> {
        #[serde(borrow)]
        definition: Definition<'a>,
    }
    #[derive(Deserialize)]
    struct Definition<'a> {
        #[serde(borrow)]
        emit: Emit<'a>,
    }
    #[derive(Deserialize)]
    struct Emit<'a> {
        #[serde(borrow)]
        event: Event<'a>,
    }
    #[derive(Deserialize)]
    struct Event<'a> {
        #[serde(borrow)]
        attributes: &'a RawValue,
    }
    let record: Record<'_> = serde_json::from_slice(document).ok()?;
    let raw = record.artifact.definition.emit.event.attributes.get();
    let start = (raw.as_ptr() as usize).checked_sub(document.as_ptr() as usize)?;
    Some(start..start.checked_add(raw.len())?)
}

/// `{"field": ...}`, and nothing else: a captured field.
fn is_field(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.contains_key("field"))
}

/// A value an attribute can hold as is: a string, a boolean, an integer within signed 64 bits,
/// a finite number, or (not nested) an array of at most 128 of those.
fn is_plain(value: &Value, array: bool) -> bool {
    match value {
        Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => {
            number.is_i64() || number.as_f64().is_some_and(f64::is_finite) && !number.is_u64()
        }
        Value::Array(items) => {
            array && items.len() <= 128 && items.iter().all(|item| is_plain(item, false))
        }
        _ => false,
    }
}

/// Python's `fnmatch.fnmatchcase` for a pattern with no `[...]` set (`layout` declines those):
/// `*` matches any run, `?` any one character, anything else matches itself. Linear in the
/// pattern times the text, whatever the stars: a pattern with many `*` can't stall a pass.
pub fn fnmatch(text: &str, pattern: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let tokens = tokens(&pattern.chars().collect::<Vec<char>>());
    let (mut t, mut p) = (0, 0);
    // The last `*` seen and the text position it is matched up to: on a mismatch, it takes one
    // more character and the rest of the pattern tries again from there.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match tokens.get(p) {
            Some(Token::Star) => {
                star = Some((p, t));
                p = p.saturating_add(1);
                continue;
            }
            Some(token) if text.get(t).is_some_and(|&c| token.matches(c)) => {
                t = t.saturating_add(1);
                p = p.saturating_add(1);
                continue;
            }
            _ => {}
        }
        let Some((at, from)) = star else {
            return false;
        };
        // Positions stay below the text's and the pattern's lengths, so these never saturate.
        let from = from.saturating_add(1);
        star = Some((at, from));
        p = at.saturating_add(1);
        t = from;
    }
    tokens
        .get(p..)
        .is_some_and(|rest| rest.iter().all(|token| matches!(token, Token::Star)))
}

/// One element of a pattern: a run of any characters, any one, or itself.
enum Token {
    Star,
    Any,
    Literal(char),
}

impl Token {
    /// Whether this one-character token matches `c` (`Star` never does: it is handled apart).
    fn matches(&self, c: char) -> bool {
        match self {
            Token::Star => false,
            Token::Any => true,
            Token::Literal(literal) => *literal == c,
        }
    }
}

fn tokens(pattern: &[char]) -> Vec<Token> {
    let mut out = Vec::new();
    let mut rest = pattern;
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        match first {
            // A run of stars is one star.
            '*' => {
                if !matches!(out.last(), Some(Token::Star)) {
                    out.push(Token::Star);
                }
            }
            '?' => out.push(Token::Any),
            literal => out.push(Token::Literal(literal)),
        }
    }
    out
}

// ------------------------------------------------------------------ registered layouts

// A layout document as a native event output registers it (what `EventDefinition::layout`
// writes), the server's encoding offered beside it, and the compact plan prepared from the pair.

use crate::event_compact::{CompactPlan, CompactResource, PlanSource};
use std::collections::HashSet;

pub fn pairs(v: &Value) -> Option<Vec<(String, Value)>> {
    v.as_array()?
        .iter()
        .map(|pair| Some((pair.get(0)?.as_str()?.to_owned(), pair.get(1)?.clone())))
        .collect()
}

pub struct Layout {
    pub path: String,
    pub output: String,
    pub prefix: String,
    pub name: String,
    pub severity: String,
    pub attrs: Vec<(String, Value)>,
    pub code: Vec<(String, Value)>,
    pub redact: HashSet<String>,
    pub count_limit: usize,
    pub length_limit: usize,
}

/// The server's encoding for a binding's definition, as the snapshot carried it: a document of
/// its own beside the layout. A binding with none, or with one it cannot use, does not register.
pub struct OfferedEncoding<'a> {
    pub definition_id: &'a str,
    pub id: &'a str,
    pub definition: &'a str,
}
impl<'a> OfferedEncoding<'a> {
    pub fn parse(v: &'a Value) -> Option<Self> {
        Some(Self {
            definition_id: v.get("definition_id")?.as_str()?,
            id: v.get("id")?.as_str()?,
            definition: v.get("definition")?.as_str()?,
        })
    }
}
impl Layout {
    pub fn compact_plan(
        &self,
        observation: &str,
        offered: &OfferedEncoding<'_>,
        resource: &CompactResource,
    ) -> Option<CompactPlan> {
        CompactPlan::prepare(
            &PlanSource {
                observation,
                definition_id: offered.definition_id,
                output: &self.output,
                prefix: &self.prefix,
                name: &self.name,
                severity: &self.severity,
                attributes: &self.attrs,
                code: &self.code,
                redacted: &|key| self.redact.contains(key),
                count_limit: self.count_limit,
                length_limit: self.length_limit,
                encoding_id: offered.id,
                encoding: offered.definition.as_bytes(),
            },
            resource,
        )
    }
    pub fn parse(v: &Value) -> Option<Self> {
        let severity = v.get("severity")?.as_str()?;
        if !["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"].contains(&severity) {
            return None;
        }
        Some(Self {
            path: v.get("path")?.as_str()?.into(),
            output: v.get("output")?.as_str()?.into(),
            prefix: v.get("prefix")?.as_str()?.into(),
            name: v.get("name")?.as_str()?.into(),
            severity: severity.into(),
            attrs: pairs(v.get("attributes")?)?,
            code: pairs(v.get("code")?)?,
            redact: v
                .get("redact")?
                .as_array()?
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            count_limit: usize::try_from(v.get("count_limit")?.as_u64()?).ok()?,
            length_limit: usize::try_from(v.get("length_limit")?.as_u64()?).ok()?,
        })
    }
}

/// Whether an action path is an event output's.
pub fn is_event_path(path: &str) -> bool {
    path.ends_with("/emit/event")
}

/// A registration's layouts: one layout document, or an array of them with distinct paths.
pub fn parse_layouts(document: &[u8]) -> Option<Vec<Layout>> {
    let json: Value = serde_json::from_slice(document).ok()?;
    let layouts = match &json {
        Value::Array(items) => items
            .iter()
            .map(Layout::parse)
            .collect::<Option<Vec<_>>>()?,
        other => vec![Layout::parse(other)?],
    };
    let distinct = layouts.iter().enumerate().all(|(index, layout)| {
        !layouts
            .iter()
            .take(index)
            .any(|other| other.path == layout.path)
    });
    (!layouts.is_empty() && distinct).then_some(layouts)
}

/// Each layout's encoding document: the one document for a single layout, or, for several, the
/// entry an object keyed by output ID names for each. Anything else is no encoding.
pub fn layout_encodings(encoding: Option<&[u8]>, layouts: &[Layout]) -> Vec<Option<Vec<u8>>> {
    let none = || vec![None; layouts.len()];
    let Some(bytes) = encoding else {
        return none();
    };
    let Ok(json) = serde_json::from_slice::<Value>(bytes) else {
        return none();
    };
    match (layouts, json.get("definition_id")) {
        ([_], Some(_)) => vec![Some(bytes.to_vec())],
        _ => layouts
            .iter()
            .map(|layout| {
                json.get(&layout.output)
                    .filter(|item| item.is_object())
                    .and_then(|item| serde_json::to_vec(item).ok())
            })
            .collect(),
    }
}

/// The node an event action path names in a definition: `/emit/event` or `/on/<i>/emit/event`.
fn event_node<'a>(definition: &'a Value, path: &str) -> Option<&'a Value> {
    let prefix = path.strip_suffix("/emit/event")?;
    let emit = if prefix.is_empty() {
        definition.get("emit")?
    } else {
        let rule: usize = prefix.strip_prefix("/on/")?.parse().ok()?;
        definition.get("on")?.get(rule)?.get("emit")?
    };
    emit.get("event")
}

/// Every event output's layout, built from the artifact as the Python SDK's native event owner
/// builds it (`native_events.py`, `layout`): a single event, each event of a point definition with
/// several outputs, and a paired definition's event rules alike. An output's fields are read
/// under its prefix (`/on/<i>/capture/` in a rule). `None` when any event output can't be laid
/// out natively, so all of a binding's events take one path; an empty list when it has none.
pub fn event_layouts(
    artifact: &Value,
    target: &TargetCode<'_>,
    policy: &EventPolicy,
) -> Option<Vec<Layout>> {
    // Python's bracket/range redaction uses rules this matcher cannot reproduce.
    if policy.patterns.iter().any(|pattern| pattern.contains('[')) {
        return None;
    }
    let definition = artifact.get("definition")?;
    let module = definition.get("target")?.get("module")?.as_str()?;
    let code: Vec<(String, Value)> = target
        .fields(module)
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let mut layouts = Vec::new();
    for output in artifact.get("outputs")?.as_array()? {
        let path = output.get("action_path")?.as_str()?;
        if !is_event_path(path) {
            continue;
        }
        let spec = event_node(definition, path)?;
        let attributes: Vec<(String, Value)> = match spec.get("attributes") {
            None => Vec::new(),
            Some(value) => value
                .as_object()?
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        };
        if !attributes
            .iter()
            .all(|(_, value)| is_field(value) || is_plain(value, true))
        {
            return None;
        }
        // Rust and CPython lowercase some non-ASCII letters differently: decline, as `layout` does.
        if !policy.patterns.is_empty() && attributes.iter().any(|(key, _)| !key.is_ascii()) {
            return None;
        }
        let redact: HashSet<String> = attributes
            .iter()
            .map(|(key, _)| key.as_str())
            .chain(code.iter().map(|(key, _)| key.as_str()))
            .chain([
                "struct.capture.metadata_version",
                "struct.capture.refs",
                "struct.capture.field_states",
                "log.record.uid",
            ])
            .filter(|key| {
                let lower = key.to_lowercase();
                policy
                    .patterns
                    .iter()
                    .any(|pattern| fnmatch(&lower, pattern))
            })
            .map(str::to_owned)
            .collect();
        let prefix = path.split("/emit/").next().unwrap_or_default();
        layouts.push(Layout {
            path: path.to_owned(),
            output: output.get("output_id")?.as_str()?.to_owned(),
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/capture/")
            },
            name: spec.get("name")?.as_str()?.to_owned(),
            severity: spec
                .get("severity")
                .map_or(Some("info"), Value::as_str)?
                .to_uppercase(),
            attrs: attributes,
            code: code.clone(),
            redact,
            count_limit: usize::try_from(policy.count_limit).ok()?,
            length_limit: usize::try_from(policy.length_limit).ok()?,
        });
    }
    Some(layouts)
}

// ------------------------------------------------------- encodings in a definition record

/// One encoded output of a definition, as the server sends it beside the artifact in the record's
/// `encodings` list: the output's action path, the encoding's ID and its definition as JSON text,
/// passed on as the server wrote it, never re-serialized (the codec builds its own canonical
/// form, and a number read and written again could change). Nothing here checks them: native
/// checks each ID against its own canonical form when it prepares the plan that uses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputEncoding<'record> {
    pub path: String,
    pub id: String,
    pub definition: std::borrow::Cow<'record, str>,
}

/// The SHA-256 of an encoding document: what tells two documents apart without keeping a copy.
pub fn content_digest(document: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(document).into()
}

/// Most records carry no list (the server's switch is off).
pub fn has_encodings(document: &[u8]) -> bool {
    let marker = b"\"encodings\"";
    document
        .windows(marker.len())
        .any(|window| window == marker)
}

/// Every encoded output of a definition record, in the server's order, or `None` without an
/// `encodings` list. An item that names no output of the artifact, or that isn't an ID and a
/// definition object, is left out.
pub fn encoding_blocks(document: &[u8]) -> Option<Vec<OutputEncoding<'_>>> {
    if !has_encodings(document) {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct Output {
        action_path: String,
        output_id: String,
    }
    #[derive(serde::Deserialize)]
    struct Artifact {
        #[serde(default)]
        outputs: Vec<Output>,
    }
    #[derive(serde::Deserialize)]
    struct Record<'a> {
        artifact: Artifact,
        #[serde(borrow)]
        encodings: Vec<&'a serde_json::value::RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Item<'a> {
        output: String,
        id: String,
        #[serde(borrow)]
        definition: &'a serde_json::value::RawValue,
    }
    let record: Record<'_> = serde_json::from_slice(document).ok()?;
    let found = record
        .encodings
        .iter()
        .filter_map(|raw| {
            let item: Item<'_> = serde_json::from_str(raw.get()).ok()?;
            let definition = item.definition.get();
            if !definition.trim_start().starts_with('{') {
                return None;
            }
            let path = record
                .artifact
                .outputs
                .iter()
                .find(|output| output.output_id == item.output)?
                .action_path
                .clone();
            Some(OutputEncoding {
                path,
                id: item.id,
                definition: definition.into(),
            })
        })
        .collect();
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_matches_as_python_does() {
        for (text, pattern, expected) in [
            ("api_key", "*key*", true),
            ("api_key", "api?key", true),
            ("password", "pass*", true),
            ("passport", "pass", false),
            ("", "*", true),
            ("token", "", false),
            ("abcab", "*ab", true),
            ("aXbXc", "a*b*c", true),
            ("abc", "a**c", true),
            ("ab", "a*b*c", false),
        ] {
            assert_eq!(fnmatch(text, pattern), expected, "{text} ~ {pattern}");
        }
        // Many stars against a long key: answered at once, not after trying every split.
        let long = "a".repeat(4096);
        assert!(!fnmatch(&long, "*a*a*a*a*a*a*a*a*a*a*a*a*b"));
        assert!(fnmatch(&long, "*a*a*a*a*a*a*a*a*a*a*a*a*"));
    }

    fn layout(artifact: &Value, target: &TargetCode<'_>, policy: &EventPolicy) -> Option<Vec<u8>> {
        let document = serde_json::to_vec(&json!({"artifact": artifact})).ok()?;
        EventDefinition::from_artifact(artifact, &document)?.layout(&document, target, policy)
    }

    #[test]
    fn a_reformatted_record_moves_the_cached_attribute_range() {
        let artifact = artifact(json!({"long": "x".repeat(30_000)}));
        let first = serde_json::to_vec(&json!({"artifact": artifact})).unwrap();
        let mut event = EventDefinition::from_artifact(&artifact, &first).unwrap();
        let expected = event
            .layout(&first, &TargetCode::default(), &EventPolicy::default())
            .unwrap();
        let replacement = format!(
            r#"{{"encoding":{{}}, "artifact": {}}}"#,
            serde_json::to_string_pretty(&artifact).unwrap()
        );
        event.relocate(replacement.as_bytes()).unwrap();
        assert_eq!(
            event.layout(
                replacement.as_bytes(),
                &TargetCode::default(),
                &EventPolicy::default()
            ),
            Some(expected)
        );
    }

    fn artifact(attributes: Value) -> Value {
        json!({
            "definition_id": "d",
            "definition": {
                "target": {"module": "app.orders", "symbol": "place"},
                "emit": {"event": {"name": "order.placed", "severity": "warn", "attributes": attributes}}
            },
            "outputs": [{"action_path": "/emit/event", "output_id": "o1"}]
        })
    }

    #[test]
    fn an_independent_event_gets_its_layout_and_anything_else_none() {
        let target = TargetCode {
            qualname: "place",
            filename: Some("/app/orders.py"),
            first_line: Some(7),
        };
        let policy = EventPolicy {
            patterns: vec!["*token*".into()],
            count_limit: 128,
            length_limit: 4096,
        };
        let built = layout(
            &artifact(json!({"total": {"field": "total"}, "api_token": "x"})),
            &target,
            &policy,
        )
        .expect("an event layout");
        let document: Value = serde_json::from_slice(&built).expect("JSON");
        assert_eq!(document["severity"], "WARN");
        assert_eq!(document["output"], "o1");
        assert_eq!(
            document["code"][0],
            json!(["code.function.name", "app.orders.place"])
        );
        assert_eq!(document["code"][2], json!(["code.line.number", 7]));
        assert_eq!(document["redact"], json!(["api_token"]));
        // A nested event array is refused. Span outputs use native span plans.
        assert!(layout(&artifact(json!({"bad": [[1]]})), &target, &policy).is_none());
        // A redaction pattern with a set: declined, so the registration is refused.
        let sets = EventPolicy {
            patterns: vec!["[z-a!]pi_key".into()],
            ..policy.clone()
        };
        assert!(layout(
            &artifact(json!({"total": {"field": "total"}})),
            &target,
            &sets
        )
        .is_none());
        // A non-ASCII attribute key while redaction is configured: declined (the registration is
        // refused), as Rust's and CPython's lowercasing can differ (U+1C89 differs between them).
        let unicode = artifact(json!({"\u{1c89}": "x"}));
        assert!(layout(&unicode, &target, &policy).is_none());
        let unredacted = EventPolicy {
            patterns: Vec::new(),
            ..policy.clone()
        };
        assert!(layout(&unicode, &target, &unredacted).is_some());
        let mut span = artifact(json!({}));
        span["outputs"] = json!([{"action_path": "/emit/span", "output_id": "o2"}]);
        assert!(layout(&span, &target, &policy).is_none());
    }
}
