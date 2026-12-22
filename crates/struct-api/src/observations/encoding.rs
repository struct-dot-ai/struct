//! Encoding definitions for compact Observation records, derived from compiled definitions.
//!
//! Every encoding is a pure function of one `sil-definition/1` artifact and one of its outputs. An
//! event encoding names the event, its severity and the ordered, typed fields a compact record
//! carries, so the Observation consumer can rebuild the log record from a small record that names
//! the encoding by ID. A span encoding describes one contribution to a span: the `span` output that
//! creates it (its kind and literal name), or a `span_update` (no kind; the name it sets, if any). A
//! metric encoding names one instrument and the point attributes it is recorded with, and carries
//! no definition or output ID, so two Observations emitting the same instrument share it.
//!
//! The ID is the SHA-256 of the canonical JSON text: keys sorted, no whitespace, non-ASCII as UTF-8,
//! floats as Python's `repr` writes them (`2.0`, `1e-07`). The shared vectors are in
//! `contracts/sil/encoding/v1/`. Every event and span output version 1 can express has an encoding;
//! one it cannot keeps the ordinary path. Every metric output must have one: publication refuses a
//! definition with a metric output that has none ([`encoding_ids`]). An event or span output of more
//! than [`MAX_FIELDS`] fields gets no encoding: the typed tables could store none of its records.
//! Publication refuses a definition a draft offers with such an output when version 1 could
//! otherwise express it. One it cannot express, such as one with a reserved attribute name, is
//! accepted without an encoding, and a restored definition is not checked again.

use std::collections::BTreeMap;

use ring::digest;

use super::definitions::{write_string, Json};

pub const ENCODING_VERSION: i64 = 1;
/// The compact codec's limits: past any of them a definition gets no encoding.
pub const MAX_ATTRIBUTES: usize = 128;
pub const MAX_STRING_CHARS: usize = 4_096;
/// The most fields an event or span encoding can have, a span's name carrier included: the most the
/// typed tables store (`struct_observations::typed::MAX_FIELDS`), which is [`MAX_ATTRIBUTES`] less
/// the 3 code location and 4 capture metadata attributes every native record also carries.
pub const MAX_FIELDS: usize = 121;
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
/// The SDK's limit on one record of a configuration package.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// How a definition record of a configuration package starts.
pub const DEFINITION_PREFIX: &str = "{\"kind\":\"definition\",\"artifact\":";
/// What precedes a definition record's encodings.
pub const ENCODING_KEY: &str = ",\"encodings\":";
/// The field that carries a span name read from a capture. Reserved: never an attribute.
pub const SPAN_NAME_FIELD: &str = "struct.span.name";

const DEFINITION_FORMAT: &str = "sil-definition/1";
const FIELD_TYPES: [&str; 4] = ["int", "float", "bool", "string"];
const SEVERITIES: [&str; 6] = ["trace", "debug", "info", "warn", "error", "fatal"];
const POINT_DEFINITION_KEYS: [&str; 5] = ["target", "at", "capture", "when", "emit"];
const PAIRED_DEFINITION_KEYS: [&str; 5] = ["target", "start", "end", "emit", "on"];
const EVENT_KEYS: [&str; 4] = ["name", "severity", "attributes", "requires"];
const SPAN_KEYS: [&str; 5] = ["name", "kind", "parent", "attributes", "links"];
const SPAN_UPDATE_KEYS: [&str; 5] = ["target", "attributes", "status", "links", "name"];
const SPAN_KINDS: [&str; 5] = ["internal", "server", "client", "producer", "consumer"];
/// Attributes ingest adds to every rebuilt record; an emitted one would repeat a key.
const RESERVED_NAMES: [&str; 4] = [
    "code.function.name",
    "code.file.path",
    "code.line.number",
    "log.record.uid",
];
const RESERVED_PREFIX: &str = "struct.capture.";
const RESERVED_METRIC_PREFIXES: [&str; 2] = ["otel.sdk.", "struct.capture."];
const OVERFLOW_ATTRIBUTE: &str = "otel.metric.overflow";
const METRIC_KEYS: [&str; 6] = ["type", "name", "unit", "value", "attributes", "when"];

/// One encoding: its ID and the exact text that is hashed, stored and sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodingDefinition {
    pub id: String,
    pub canonical: String,
}

/// One output's encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputEncoding {
    pub output_id: String,
    pub encoding: EncodingDefinition,
}

impl OutputEncoding {
    fn snapshot_item(&self) -> String {
        let mut out = String::from("{\"output\":");
        write_string(&self.output_id, &mut out);
        out.push_str(",\"id\":\"");
        out.push_str(&self.encoding.id);
        out.push_str("\",\"definition\":");
        out.push_str(&self.encoding.canonical);
        out.push('}');
        out
    }
}

/// The value of a definition record's `encodings` key: one item per encoded output.
pub fn snapshot_block(items: &[OutputEncoding]) -> String {
    let parts: Vec<String> = items.iter().map(OutputEncoding::snapshot_item).collect();
    format!("[{}]", parts.join(","))
}

/// A metric output of a definition that no encoding can express. Metrics have no other path, so
/// publication refuses the definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricNotEncodable {
    pub definition_id: String,
    pub output_id: String,
    pub reason: String,
}

/// An event or span output of more than [`MAX_FIELDS`] fields that version 1 could otherwise express.
/// Its records could not be stored, so publication refuses a definition a draft offers with one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyFields {
    pub definition_id: String,
    pub output_id: String,
    pub fields: usize,
}

/// Why publication refuses a definition's encodings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotEncodable {
    Metric(MetricNotEncodable),
    TooManyFields(TooManyFields),
}

fn object(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn text(value: &str) -> Json {
    Json::String(value.to_owned())
}

fn keys(value: &Json) -> Vec<&str> {
    match value {
        Json::Object(pairs) => pairs.iter().map(|(k, _)| k.as_str()).collect(),
        _ => Vec::new(),
    }
}

fn keys_within(value: &Json, allowed: &[&str]) -> bool {
    keys(value).iter().all(|key| allowed.contains(key))
}

fn is_name(value: &Json) -> bool {
    matches!(value, Json::String(text) if !text.is_empty() && text.chars().count() <= MAX_STRING_CHARS)
}

fn is_name_text(text: &str) -> bool {
    !text.is_empty() && text.chars().count() <= MAX_STRING_CHARS
}

/// A literal attribute: its name, type and value; `None` for a value version 1 cannot carry.
fn static_attribute(name: &str, value: &Json) -> Option<Json> {
    let kind = match value {
        Json::Bool(_) => "bool",
        Json::Int(_) => "int",
        Json::Float(number) if number.is_finite() => "float",
        Json::String(text) if text.chars().count() <= MAX_STRING_CHARS => "string",
        _ => return None,
    };
    Some(object(vec![
        ("name", text(name)),
        ("type", text(kind)),
        ("value", value.clone()),
    ]))
}

fn is_definition(definition: &Json) -> bool {
    if !matches!(definition, Json::Object(_)) {
        return false;
    }
    if definition.get("at").is_some() {
        return keys_within(definition, &POINT_DEFINITION_KEYS);
    }
    definition.get("start").is_some() && keys_within(definition, &PAIRED_DEFINITION_KEYS)
}

/// The capture a `{"field": <name>}` operand reads, if that is what the operand is.
fn field_source<'a>(operand: &Json, capture: &'a Json) -> Option<&'a Json> {
    match operand {
        Json::Object(pairs) if pairs.len() == 1 && pairs[0].0 == "field" => {
            capture.get(pairs[0].1.as_str()?)
        }
        _ => None,
    }
}

fn field_type<'a>(operand: &Json, capture: &'a Json) -> Option<&'a str> {
    match field_source(operand, capture) {
        Some(source @ Json::Object(_)) => source.get("type").and_then(Json::as_str),
        _ => None,
    }
}

/// An output's attributes as typed fields (captured values) and static literals, in the artifact's
/// order; `None` when one cannot be expressed or uses a name ingest adds itself.
fn attributes(value: &Json, capture: &Json, reserved: &[&str]) -> Option<(Vec<Json>, Vec<Json>)> {
    let Json::Object(pairs) = value else {
        return None;
    };
    if pairs.len() > MAX_ATTRIBUTES {
        return None;
    }
    let mut fields = Vec::new();
    let mut statics = Vec::new();
    for (name, operand) in pairs {
        if !is_name_text(name)
            || RESERVED_NAMES.contains(&name.as_str())
            || reserved.contains(&name.as_str())
            || name.starts_with(RESERVED_PREFIX)
        {
            return None;
        }
        if matches!(operand, Json::Object(_)) {
            let kind = field_type(operand, capture).filter(|kind| FIELD_TYPES.contains(kind))?;
            fields.push(object(vec![("name", text(name)), ("type", text(kind))]));
        } else {
            statics.push(static_attribute(name, operand)?);
        }
    }
    Some((fields, statics))
}

fn ids(definition_id: &str, output_id: &str) -> Vec<(&'static str, Json)> {
    vec![
        ("definition_id", text(definition_id)),
        ("output_id", text(output_id)),
    ]
}

fn empty_object() -> Json {
    Json::Object(Vec::new())
}

fn event(event: &Json, capture: &Json, definition_id: &str, output_id: &str) -> Option<Json> {
    if !matches!(event, Json::Object(_)) || !keys_within(event, &EVENT_KEYS) {
        return None;
    }
    let name = event.get("name")?;
    let severity = match event.get("severity") {
        None => "info",
        Some(value) => value.as_str()?,
    };
    if !is_name(name) || !SEVERITIES.contains(&severity) {
        return None;
    }
    let (fields, statics) = attributes(
        event.get("attributes").unwrap_or(&empty_object()),
        capture,
        &[],
    )?;
    let mut pairs = vec![
        ("version", Json::Int(ENCODING_VERSION)),
        ("kind", text("event")),
    ];
    pairs.extend(ids(definition_id, output_id));
    pairs.extend([
        ("event_name", name.clone()),
        ("severity", text(&severity.to_ascii_uppercase())),
        ("fields", Json::Array(fields)),
        ("static", Json::Array(statics)),
    ]);
    Some(object(pairs))
}

fn span(span: &Json, capture: &Json, definition_id: &str, output_id: &str) -> Option<Json> {
    if !matches!(span, Json::Object(_)) || !keys_within(span, &SPAN_KEYS) {
        return None;
    }
    let name = span.get("name")?;
    let kind = span.get("kind")?.as_str()?;
    if !is_name(name) || !SPAN_KINDS.contains(&kind) {
        return None;
    }
    let (fields, statics) = attributes(
        span.get("attributes").unwrap_or(&empty_object()),
        capture,
        &[SPAN_NAME_FIELD],
    )?;
    let mut pairs = vec![
        ("version", Json::Int(ENCODING_VERSION)),
        ("kind", text("span")),
    ];
    pairs.extend(ids(definition_id, output_id));
    pairs.extend([
        ("span_kind", text(kind)),
        ("span_name", object(vec![("literal", name.clone())])),
        ("fields", Json::Array(fields)),
        ("static", Json::Array(statics)),
    ]);
    Some(object(pairs))
}

fn span_update(
    update: &Json,
    capture: &Json,
    definition_id: &str,
    output_id: &str,
) -> Option<Json> {
    if !matches!(update, Json::Object(_)) || !keys_within(update, &SPAN_UPDATE_KEYS) {
        return None;
    }
    if !matches!(
        update.get("target").and_then(Json::as_str),
        Some("current" | "observation")
    ) {
        return None;
    }
    let (mut fields, statics) = attributes(
        update.get("attributes").unwrap_or(&empty_object()),
        capture,
        &[SPAN_NAME_FIELD],
    )?;
    let mut span_name = Json::Null;
    if let Some(name) = update.get("name") {
        if matches!(name, Json::Object(_)) {
            if field_type(name, capture) != Some("string") {
                return None;
            }
            span_name = object(vec![("field", text(SPAN_NAME_FIELD))]);
            fields.insert(
                0,
                object(vec![
                    ("name", text(SPAN_NAME_FIELD)),
                    ("type", text("string")),
                ]),
            );
            if fields.len() + statics.len() > MAX_ATTRIBUTES {
                return None;
            }
        } else if is_name(name) {
            span_name = object(vec![("literal", name.clone())]);
        } else {
            return None;
        }
    }
    let mut pairs = vec![
        ("version", Json::Int(ENCODING_VERSION)),
        ("kind", text("span")),
    ];
    pairs.extend(ids(definition_id, output_id));
    pairs.extend([
        ("span_kind", Json::Null),
        ("span_name", span_name),
        ("fields", Json::Array(fields)),
        ("static", Json::Array(statics)),
    ]);
    Some(object(pairs))
}

/// `""` or `/on/K` before `/emit/...`, as an action path starts.
fn rule_prefix(path: &str) -> Option<(Option<usize>, &str)> {
    if let Some(rest) = path.strip_prefix("/emit/") {
        return Some((None, rest));
    }
    let rest = path.strip_prefix("/on/")?;
    let (index, rest) = rest.split_once('/')?;
    if index.is_empty()
        || !index.bytes().all(|b| b.is_ascii_digit())
        || (index.len() > 1 && index.starts_with('0'))
    {
        return None;
    }
    let rest = rest.strip_prefix("emit/")?;
    Some((Some(index.parse().ok()?), rest))
}

fn rule(definition: &Json, index: usize) -> Option<&Json> {
    match definition.get("on")? {
        Json::Array(rules) => rules.get(index).filter(|r| matches!(r, Json::Object(_))),
        _ => None,
    }
}

/// The `emit` an output path names: the definition's own, or rule K's.
fn emit_at(definition: &Json, rule_index: Option<usize>) -> Option<&Json> {
    match rule_index {
        None => definition.get("emit"),
        Some(index) => rule(definition, index)?.get("emit"),
    }
}

/// The captures an output's fields read: the point definition's, a paired definition's start for
/// its start outputs, or a rule's own together with the start's.
fn capture_at(definition: &Json, rule_index: Option<usize>) -> Option<Json> {
    let start = match definition.get("start") {
        Some(start @ Json::Object(_)) => start.get("capture").cloned().unwrap_or_else(empty_object),
        _ => empty_object(),
    };
    match rule_index {
        None => Some(if definition.get("start").is_some() {
            start
        } else {
            definition
                .get("capture")
                .cloned()
                .unwrap_or_else(empty_object)
        }),
        Some(index) => {
            let own = rule(definition, index)?
                .get("capture")
                .cloned()
                .unwrap_or_else(empty_object);
            let (Json::Object(mut merged), Json::Object(own)) = (start, own) else {
                return None;
            };
            for (key, value) in own {
                match merged.iter_mut().find(|(k, _)| *k == key) {
                    Some(slot) => slot.1 = value,
                    None => merged.push((key, value)),
                }
            }
            Some(Json::Object(merged))
        }
    }
}

/// The event or span encoding of the output at `path`, or `None` when version 1 cannot express it or
/// it has more than [`MAX_FIELDS`] fields.
fn output(artifact: &Json, output_id: &str, path: &str) -> Option<Json> {
    expressed(artifact, output_id, path).filter(|encoding| field_count(encoding) <= MAX_FIELDS)
}

/// How many fields an event or span encoding has.
fn field_count(encoding: &Json) -> usize {
    match encoding.get("fields") {
        Some(Json::Array(fields)) => fields.len(),
        _ => 0,
    }
}

/// The event or span encoding version 1 expresses for the output at `path`, however many fields.
fn expressed(artifact: &Json, output_id: &str, path: &str) -> Option<Json> {
    let definition_id = artifact.get("definition_id")?.as_str()?;
    let definition = artifact.get("definition")?;
    let (rule_index, rest) = rule_prefix(path)?;
    if !matches!(rest, "event" | "span" | "span_update") {
        return None;
    }
    if !matches!(definition, Json::Object(_))
        || !is_name_text(definition_id)
        || !is_name_text(output_id)
        || !is_definition(definition)
    {
        return None;
    }
    let emit = emit_at(definition, rule_index)?;
    let capture = capture_at(definition, rule_index)?;
    if !matches!(emit, Json::Object(_))
        || emit.get(rest).is_none()
        || !matches!(capture, Json::Object(_))
    {
        return None;
    }
    match rest {
        "event" => event(emit.get("event")?, &capture, definition_id, output_id),
        "span" if rule_index.is_none() && definition.get("start").is_some() => {
            span(emit.get("span")?, &capture, definition_id, output_id)
        }
        "span" => None,
        _ => span_update(emit.get("span_update")?, &capture, definition_id, output_id),
    }
}

fn instrument(kind: &str) -> Option<(&'static str, bool)> {
    Some(match kind {
        "counter" => ("delta", true),
        "up_down_counter" => ("cumulative", false),
        "gauge" => ("cumulative", false),
        "histogram" => ("delta", false),
        _ => return None,
    })
}

fn metric_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 255
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

fn metric_unit(text: &str) -> bool {
    text.len() <= 63 && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Text as Python's `str.strip()` leaves it: Unicode whitespace and the separators U+001C to
/// U+001F removed from both ends.
pub fn python_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// A string as Python's `repr` writes it, for refusal messages: what `str.isprintable()` refuses is
/// escaped as `\xhh`, `\uhhhh` or `\Uhhhhhhhh`.
pub fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if crate::python_printable::isprintable(c) => out.push(c),
            c if (c as u32) < 0x100 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push(quote);
    out
}

/// The encoding of the metric at `path`, or why there is none.
fn metric(definition: &Json, path: &str) -> Result<Json, String> {
    let not_metric = || "not a metric output".to_owned();
    let (rule_index, rest) = rule_prefix(path).ok_or_else(not_metric)?;
    let index = rest.strip_prefix("metrics/").ok_or_else(not_metric)?;
    if index.is_empty()
        || !index.bytes().all(|b| b.is_ascii_digit())
        || (index.len() > 1 && index.starts_with('0'))
    {
        return Err(not_metric());
    }
    let index: usize = index.parse().map_err(|_| not_metric())?;
    let node = match emit_at(definition, rule_index).and_then(|emit| emit.get("metrics")) {
        Some(Json::Array(metrics)) => match metrics.get(index) {
            Some(node @ Json::Object(_)) => node,
            _ => return Err("the output names no metric".into()),
        },
        _ => return Err("the output names no metric".into()),
    };
    let capture = capture_at(definition, rule_index);
    let capture = match capture {
        Some(capture @ Json::Object(_)) if keys_within(node, &METRIC_KEYS) => capture,
        _ => return Err("the metric says something version 1 cannot express".into()),
    };
    let kind = node.get("type").and_then(Json::as_str);
    let Some((temporality, monotonic)) = kind.and_then(instrument) else {
        return Err("unknown instrument".into());
    };
    let name = match node.get("name") {
        Some(Json::String(name)) if metric_name(name) => name,
        _ => return Err("the name is not a valid OpenTelemetry instrument name".into()),
    };
    let lowered = name.to_ascii_lowercase();
    if RESERVED_METRIC_PREFIXES
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
    {
        return Err("the name is reserved for the SDK's own metrics".into());
    }
    let unit = match node.get("unit") {
        None => String::new(),
        Some(Json::String(unit)) if metric_unit(unit) => unit.clone(),
        Some(_) => return Err("the unit is not printable ASCII of at most 63 characters".into()),
    };
    match node.get("value") {
        Some(operand @ Json::Object(_)) => {
            if !matches!(field_type(operand, &capture), Some("int" | "float")) {
                return Err("the value is not a captured number".into());
            }
        }
        Some(Json::Int(_)) => {}
        Some(Json::Float(number)) if number.is_finite() => {}
        _ => return Err("the value is not a number".into()),
    }
    let empty = empty_object();
    let attributes = node.get("attributes").unwrap_or(&empty);
    let Json::Object(pairs) = attributes else {
        return Err("too many attributes".into());
    };
    if pairs.len() > MAX_ATTRIBUTES {
        return Err("too many attributes".into());
    }
    let mut fields = Vec::new();
    let mut statics = Vec::new();
    for (attribute, operand) in pairs {
        if !is_name_text(attribute)
            || RESERVED_NAMES.contains(&attribute.as_str())
            || attribute.starts_with(RESERVED_PREFIX)
            || attribute.starts_with("code.")
            || attribute == OVERFLOW_ATTRIBUTE
        {
            return Err(format!(
                "the attribute name {} is reserved",
                python_repr(attribute)
            ));
        }
        if matches!(operand, Json::Object(_)) {
            match field_type(operand, &capture).filter(|kind| FIELD_TYPES.contains(kind)) {
                Some(kind) => fields.push(object(vec![
                    ("name", text(attribute)),
                    ("type", text(kind)),
                ])),
                None => {
                    return Err(format!(
                        "the attribute {} is not a captured field",
                        python_repr(attribute)
                    ))
                }
            }
        } else {
            match static_attribute(attribute, operand) {
                Some(literal) => statics.push(literal),
                None => {
                    return Err(format!(
                        "the attribute {} is not a plain value",
                        python_repr(attribute)
                    ))
                }
            }
        }
    }
    Ok(object(vec![
        ("version", Json::Int(ENCODING_VERSION)),
        ("kind", text("metric")),
        ("instrument", text(kind.unwrap_or_default())),
        ("name", text(&lowered)),
        ("unit", text(&unit)),
        ("temporality", text(temporality)),
        ("monotonic", Json::Bool(monotonic)),
        ("fields", Json::Array(fields)),
        ("static", Json::Array(statics)),
    ]))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The canonical text and its ID; `None` past the codec's size limit.
fn identified(encoding: &Json) -> Option<EncodingDefinition> {
    let canonical = encoding.sorted().text();
    if canonical.len() > MAX_DEFINITION_BYTES {
        return None;
    }
    let id = hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref());
    Some(EncodingDefinition { id, canonical })
}

/// Each output of an artifact: its ID and action path, in order.
fn outputs(artifact: &Json) -> Vec<(Option<&Json>, Option<&Json>)> {
    if artifact.get("artifact_format").and_then(Json::as_str) != Some(DEFINITION_FORMAT) {
        return Vec::new();
    }
    let (Some(Json::Object(_)), Some(Json::Array(outputs))) =
        (artifact.get("definition"), artifact.get("outputs"))
    else {
        return Vec::new();
    };
    outputs
        .iter()
        .filter(|output| matches!(output, Json::Object(_)))
        .map(|output| (output.get("output_id"), output.get("action_path")))
        .collect()
}

/// Each metric output of an artifact: its ID and encoding, or why it has none.
fn metric_outputs(artifact: &Json) -> Vec<(String, Result<Json, String>)> {
    let mut found = Vec::new();
    for (output_id, path) in outputs(artifact) {
        let Some(path) = path.and_then(Json::as_str) else {
            continue;
        };
        if !path.contains("/metrics/") {
            continue;
        }
        match output_id
            .and_then(Json::as_str)
            .filter(|id| is_name_text(id))
        {
            Some(id) => {
                let definition = artifact.get("definition").unwrap_or(&Json::Null);
                found.push((id.to_owned(), metric(definition, path)));
            }
            None => found.push((
                output_id
                    .map(python_str)
                    .unwrap_or_else(|| "None".to_owned()),
                Err("the output has no ID".to_owned()),
            )),
        }
    }
    found
}

/// What Python's `str()` writes for a JSON value, for a message naming a bad output ID.
fn python_str(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        other => other.text(),
    }
}

/// Every encoding of one artifact, one per output version 1 can express, in the artifact's output
/// order. An artifact that is not strict JSON has none.
pub fn derive_encodings(artifact_json: &str) -> Vec<OutputEncoding> {
    let Some(artifact) = Json::parse(artifact_json) else {
        return Vec::new();
    };
    let metrics: BTreeMap<String, Result<Json, String>> =
        metric_outputs(&artifact).into_iter().collect();
    let mut items = Vec::new();
    for (output_id, path) in outputs(&artifact) {
        let (Some(Json::String(output_id)), Some(Json::String(path))) = (output_id, path) else {
            continue;
        };
        if !is_name_text(output_id) {
            continue;
        }
        let encoding = if path.contains("/metrics/") {
            metrics.get(output_id).and_then(|found| found.clone().ok())
        } else {
            output(&artifact, output_id, path)
        };
        if let Some(identified) = encoding.as_ref().and_then(identified) {
            items.push(OutputEncoding {
                output_id: output_id.clone(),
                encoding: identified,
            });
        }
    }
    items
}

/// The IDs of an artifact's metric encodings: one SDK instrument slot each.
pub fn metric_encodings(artifact_json: &str) -> std::collections::BTreeSet<String> {
    let Some(artifact) = Json::parse(artifact_json) else {
        return Default::default();
    };
    let metric_ids: std::collections::BTreeSet<String> = metric_outputs(&artifact)
        .into_iter()
        .map(|(output_id, _)| output_id)
        .collect();
    derive_encodings(artifact_json)
        .into_iter()
        .filter(|item| metric_ids.contains(&item.output_id))
        .map(|item| item.encoding.id)
        .collect()
}

/// Refuse the first metric output of an artifact that no encoding can express.
pub fn check_metrics(definition_id: &str, artifact_json: &str) -> Result<(), MetricNotEncodable> {
    let Some(artifact) = Json::parse(artifact_json) else {
        return Ok(());
    };
    for (output_id, encoding) in metric_outputs(&artifact) {
        let refused = |reason: String| MetricNotEncodable {
            definition_id: definition_id.to_owned(),
            output_id: output_id.clone(),
            reason,
        };
        match encoding {
            Err(reason) => return Err(refused(reason)),
            Ok(encoding) if identified(&encoding).is_none() => {
                return Err(refused("the encoding is too large or not UTF-8".into()))
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Refuse the first event or span output of an artifact with more than [`MAX_FIELDS`] fields that
/// version 1 could otherwise express. An output it cannot express passes, whatever its width.
pub fn check_fields(definition_id: &str, artifact_json: &str) -> Result<(), TooManyFields> {
    let Some(artifact) = Json::parse(artifact_json) else {
        return Ok(());
    };
    for (output_id, path) in outputs(&artifact) {
        let (Some(Json::String(output_id)), Some(Json::String(path))) = (output_id, path) else {
            continue;
        };
        if path.contains("/metrics/") {
            continue;
        }
        let fields = expressed(&artifact, output_id, path).map_or(0, |e| field_count(&e));
        if fields > MAX_FIELDS {
            return Err(TooManyFields {
                definition_id: definition_id.to_owned(),
                output_id: output_id.clone(),
                fields,
            });
        }
    }
    Ok(())
}

/// Each definition's encoding IDs, one per encoded output. Refuses a metric output no encoding can
/// express, an event or span output of more than [`MAX_FIELDS`] fields that version 1 could otherwise
/// express, and a definition whose record with its encodings would be past the SDK's record limit.
pub fn encoding_ids(
    artifacts: &[(String, String)],
) -> Result<BTreeMap<String, Vec<String>>, NotEncodable> {
    let mut found = BTreeMap::new();
    for (definition_id, text) in artifacts {
        check_metrics(definition_id, text).map_err(NotEncodable::Metric)?;
        check_fields(definition_id, text).map_err(NotEncodable::TooManyFields)?;
        let items = derive_encodings(text);
        let metrics: Vec<&OutputEncoding> = items
            .iter()
            .filter(|item| item.encoding.canonical.contains("\"kind\":\"metric\""))
            .collect();
        if let Some(first) = metrics.first() {
            let size = DEFINITION_PREFIX.len()
                + text.len()
                + ENCODING_KEY.len()
                + snapshot_block(&items).len()
                + 1;
            if size > MAX_RECORD_BYTES {
                return Err(NotEncodable::Metric(MetricNotEncodable {
                    definition_id: definition_id.clone(),
                    output_id: first.output_id.clone(),
                    reason: format!(
                        "the definition with its encodings is {size} bytes, past the SDK's {MAX_RECORD_BYTES}-byte record limit"
                    ),
                }));
            }
        }
        found.insert(
            definition_id.clone(),
            items.into_iter().map(|item| item.encoding.id).collect(),
        );
    }
    Ok(found)
}

/// ClickHouse's 64-bit key for an encoding: its ID's first 8 bytes as a little-endian number,
/// stored as the signed BIGINT with the same bits.
pub fn encoding_key(encoding_id: &str) -> Option<i64> {
    if encoding_id.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 8];
    for (index, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(encoding_id.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(i64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn vectors() -> Vec<(String, serde_json::Value)> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/sil/encoding/v1");
        let mut found: Vec<(String, serde_json::Value)> = std::fs::read_dir(&dir)
            .expect("the shared encoding vectors")
            .map(|entry| {
                let path = entry.unwrap().path();
                let text = std::fs::read_to_string(&path).unwrap();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    serde_json::from_str(&text).unwrap(),
                )
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    #[test]
    fn every_shared_vector_derives_its_canonical_text_and_id() {
        let vectors = vectors();
        assert!(vectors.len() >= 14);
        for (name, vector) in vectors {
            let artifact = serde_json::to_string(&vector["artifact"]).unwrap();
            let items = derive_encodings(&artifact);
            let item = match vector.get("output_id").and_then(|v| v.as_str()) {
                Some(output_id) => items.iter().find(|item| item.output_id == output_id),
                None => items.first(),
            }
            .unwrap_or_else(|| panic!("{name}: no encoding derived"));
            assert_eq!(item.encoding.canonical, vector["canonical"], "{name}");
            assert_eq!(item.encoding.id, vector["encoding_id"], "{name}");
            // The codec reads it back as its own canonical text.
            let parsed =
                struct_observation_codec::Definition::from_json(item.encoding.canonical.as_bytes())
                    .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert_eq!(
                parsed.canonical_bytes(),
                item.encoding.canonical.as_bytes(),
                "{name}"
            );
            assert_eq!(hex(&parsed.encoding_id()), item.encoding.id, "{name}");
        }
    }

    #[test]
    fn encoding_keys_are_the_first_eight_bytes_little_endian() {
        let id = "0100000000000080ffffffffffffffffffffffffffffffffffffffffffffffff";
        assert_eq!(encoding_key(id), Some(i64::MIN + 1));
        assert_eq!(encoding_key("ab"), None);
    }

    /// A point definition whose `kind` output has `fields` fields cycling through int, float, bool
    /// and string, read from four captures. A span update's name carrier is one of them.
    fn wide(kind: &str, fields: usize) -> String {
        let types = ["int", "float", "bool", "string"];
        let capture: serde_json::Map<String, serde_json::Value> = types
            .iter()
            .map(|kind| {
                (
                    format!("c_{kind}"),
                    serde_json::json!({"read": {"root": "args", "steps": [["key", kind]]}, "type": kind}),
                )
            })
            .collect();
        let named = usize::from(kind == "span_update");
        let attributes: serde_json::Map<String, serde_json::Value> = (named..fields)
            .map(|index| {
                (
                    format!("a.{index:03}"),
                    serde_json::json!({"field": format!("c_{}", types[index % 4])}),
                )
            })
            .collect();
        let output = match kind {
            "event" => serde_json::json!({"name": "wide", "attributes": attributes}),
            _ => serde_json::json!({"target": "current", "attributes": attributes,
                                     "name": {"field": "c_string"}, "links": []}),
        };
        serde_json::json!({
            "artifact_format": "sil-definition/1",
            "definition_id": "def_1",
            "definition": {"target": {"module": "m", "symbol": "s"}, "at": {"event": "return"},
                           "capture": capture, "emit": {kind: output}},
            "outputs": [{"action_path": format!("/emit/{kind}"), "output_id": "out_1"}],
        })
        .to_string()
    }

    fn wide_span(fields: usize) -> String {
        let attributes: serde_json::Map<String, serde_json::Value> = (0..fields)
            .map(|index| (format!("a.{index:03}"), serde_json::json!({"field": "c"})))
            .collect();
        serde_json::json!({
            "artifact_format": "sil-definition/1",
            "definition_id": "def_1",
            "definition": {
                "target": {"module": "m", "symbol": "s"},
                "start": {"at": {"event": "enter"},
                          "capture": {"c": {"read": {"root": "args", "steps": [["key", "c"]]}, "type": "int"}}},
                "end": {"events": ["return", "unwind"]},
                "emit": {"span": {"name": "wide", "kind": "internal", "parent": "current",
                                  "attributes": attributes, "links": []}},
                "on": [],
            },
            "outputs": [{"action_path": "/emit/span", "output_id": "out_1"}],
        })
        .to_string()
    }

    #[test]
    fn events_and_spans_of_up_to_121_fields_are_encoded_and_122_are_refused() {
        assert_eq!(MAX_FIELDS, 121);
        assert_eq!(
            MAX_FIELDS,
            struct_ql::compile::observation::MAX_TYPED_FIELDS
        );
        type Artifact = fn(usize) -> String;
        let cases: [(&str, Artifact); 3] = [
            ("event", |n| wide("event", n)),
            ("span_update", |n| wide("span_update", n)),
            ("span", wide_span),
        ];
        for (kind, artifact) in cases {
            for fields in [8, 9, 25, 64, 121] {
                let text = artifact(fields);
                let items = derive_encodings(&text);
                assert_eq!(items.len(), 1, "{kind} of {fields}");
                let parsed = struct_observation_codec::Definition::from_json(
                    items[0].encoding.canonical.as_bytes(),
                )
                .unwrap_or_else(|error| panic!("{kind} of {fields}: {error:?}"));
                assert_eq!(hex(&parsed.encoding_id()), items[0].encoding.id);
                let count = match &parsed {
                    struct_observation_codec::Definition::Event(event) => event.fields().len(),
                    struct_observation_codec::Definition::Span(span) => span.fields().len(),
                    other => panic!("{kind}: {other:?}"),
                };
                assert_eq!(count, fields, "{kind}");
                assert_eq!(check_fields("def_1", &text), Ok(()));
                let ids = encoding_ids(&[("def_1".into(), text)]).unwrap();
                assert_eq!(ids["def_1"], vec![items[0].encoding.id.clone()]);
            }
            let text = artifact(MAX_FIELDS + 1);
            assert!(derive_encodings(&text).is_empty(), "{kind}");
            let refused = TooManyFields {
                definition_id: "def_1".into(),
                output_id: "out_1".into(),
                fields: 122,
            };
            assert_eq!(check_fields("def_1", &text), Err(refused.clone()), "{kind}");
            assert_eq!(
                encoding_ids(&[("def_1".into(), text)]),
                Err(NotEncodable::TooManyFields(refused)),
                "{kind}"
            );
        }
    }

    #[test]
    fn a_metric_no_encoding_can_express_is_refused() {
        let artifact = r#"{"artifact_format":"sil-definition/1","definition":{"at":{"event":"return"},"capture":{},"emit":{"metrics":[{"name":"otel.sdk.x","type":"counter","value":1}]},"target":{"module":"m","symbol":"s"}},"definition_id":"def_1","outputs":[{"action_path":"/emit/metrics/0","output_id":"out_1"}]}"#;
        let refused = check_metrics("def_1", artifact).unwrap_err();
        assert_eq!(
            refused.reason,
            "the name is reserved for the SDK's own metrics"
        );
        assert_eq!(python_repr("it's"), "\"it's\"");
        assert_eq!(python_repr("a\nb"), "'a\\nb'");
        // A code point Unicode 15.0 has not assigned, which Python escapes, and one it prints.
        assert_eq!(python_repr("a\u{378}\u{e9}"), "'a\\u0378\u{e9}'");
    }
}
