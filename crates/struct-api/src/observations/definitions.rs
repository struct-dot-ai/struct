//! Stored definitions read back: the normalized content, and the same definition as authoring SIL.
//!
//! A stored `sil-definition/1` holds the normalized definition, which the compiler refuses as
//! input: reads are parsed into `{root, steps}` and defaults such as `requires: []` are written out.
//! [`authoring_definition`] reverses exactly what `sil-core` writes, so the result compiles to the
//! same digest again. The authoring text keeps every number's type and the stored key order, and is
//! written as the hosted API writes it ([`Json::text`]).

use serde_json::Value;

use super::model::{DefinitionFieldChange, ObservationDefinitionContent, VersionContentChange};

/// A JSON value that keeps its keys' order and its numbers' types.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(text: &str) -> Option<Json> {
        Some(Self::from_sil(&sil_core::parse(text.as_bytes()).ok()?))
    }

    fn from_sil(value: &sil_core::Value) -> Json {
        use sil_core::Value as V;
        match value {
            V::Null => Json::Null,
            V::Bool(flag) => Json::Bool(*flag),
            V::Int(number) => Json::Int(*number),
            V::Float(number) => Json::Float(*number),
            V::String(text) => Json::String(text.clone()),
            V::Array(items) => Json::Array(items.iter().map(Json::from_sil).collect()),
            V::Object(object) => Json::Object(
                object
                    .iter()
                    .map(|(key, value)| (key.to_owned(), Json::from_sil(value)))
                    .collect(),
            ),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        match self {
            Json::Object(pairs) => pairs.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn remove(&mut self, key: &str) {
        if let Json::Object(pairs) = self {
            pairs.retain(|(k, _)| k != key);
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(text) => Some(text),
            _ => None,
        }
    }

    /// The value with every object's keys sorted, as `json.dumps(sort_keys=True)` orders them.
    pub fn sorted(&self) -> Json {
        match self {
            Json::Object(pairs) => {
                let mut pairs: Vec<(String, Json)> = pairs
                    .iter()
                    .map(|(key, value)| (key.clone(), value.sorted()))
                    .collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                Json::Object(pairs)
            }
            Json::Array(items) => Json::Array(items.iter().map(Json::sorted).collect()),
            other => other.clone(),
        }
    }

    /// As a `serde_json` value, for answers.
    pub fn to_value(&self) -> Value {
        match self {
            Json::Null => Value::Null,
            Json::Bool(flag) => Value::Bool(*flag),
            Json::Int(number) => Value::from(*number),
            Json::Float(number) => {
                serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number)
            }
            Json::String(text) => Value::String(text.clone()),
            Json::Array(items) => Value::Array(items.iter().map(Json::to_value).collect()),
            Json::Object(pairs) => Value::Object(
                pairs
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_value()))
                    .collect(),
            ),
        }
    }

    /// Compact JSON text exactly as the hosted API writes it: keys in their order, non-ASCII as
    /// UTF-8, and floats as Python writes them (`1e-07`, `1e+16`, `2.0`).
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
            Json::Int(number) => out.push_str(&number.to_string()),
            Json::Float(number) => out.push_str(&python_float(*number)),
            Json::String(text) => write_string(text, out),
            Json::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(pairs) => {
                out.push('{');
                for (index, (key, value)) in pairs.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_string(key, out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// A string as Python's `json.dumps(..., ensure_ascii=False)` writes it.
pub fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// A finite float as Python's `repr` writes it: the shortest digits that read back as the same
/// value, fixed between 1e-4 and 1e16, otherwise with an exponent of at least two digits and a sign.
pub fn python_float(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let count = digits.len() as i32;
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    if (-4..16).contains(&exponent) {
        let point = exponent + 1;
        if point <= 0 {
            text.push_str("0.");
            text.push_str(&"0".repeat((-point) as usize));
            text.push_str(&digits);
        } else if point >= count {
            text.push_str(&digits);
            text.push_str(&"0".repeat((point - count) as usize));
            text.push_str(".0");
        } else {
            text.push_str(&digits[..point as usize]);
            text.push('.');
            text.push_str(&digits[point as usize..]);
        }
    } else {
        text.push_str(&digits[..1]);
        if count > 1 {
            text.push('.');
            text.push_str(&digits[1..]);
        }
        text.push('e');
        text.push(if exponent < 0 { '-' } else { '+' });
        text.push_str(&format!("{:02}", exponent.abs()));
    }
    text
}

/// A stored artifact that doesn't hold a normalized definition this server can render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable(pub &'static str);

fn omit_default(holder: &mut Json, key: &str, default: &Json) {
    let same = match (holder.get(key), default) {
        (Some(Json::Array(items)), Json::Array(empty)) => items == empty,
        (Some(Json::Object(pairs)), Json::Object(empty)) => pairs == empty,
        (Some(Json::String(text)), Json::String(expected)) => text == expected,
        _ => false,
    };
    if same {
        holder.remove(key);
    }
}

pub(super) fn restore_reads(value: &Json) -> Result<Json, Unreadable> {
    match value {
        Json::Object(pairs) if value.get("root").is_some() => {
            let (Some(Json::String(root)), Some(Json::Array(steps))) =
                (value.get("root"), value.get("steps"))
            else {
                return Err(Unreadable("invalid normalized read"));
            };
            if pairs.len() != 2 {
                return Err(Unreadable("invalid normalized read"));
            }
            let mut path = root.clone();
            for step in steps {
                let Json::Array(parts) = step else {
                    return Err(Unreadable("invalid normalized read step"));
                };
                if let [Json::String(kind), Json::Int(index)] = parts.as_slice() {
                    if kind == "index" && (0..=i64::from(i32::MAX)).contains(index) {
                        path.push_str(&format!("[{index}]"));
                        continue;
                    }
                }
                let [Json::String(kind), Json::String(name)] = parts.as_slice() else {
                    return Err(Unreadable("invalid normalized read step"));
                };
                match kind.as_str() {
                    "stored" => {
                        path.push('.');
                        path.push_str(name);
                    }
                    "key" => {
                        let quote = if name.contains('\'') { '"' } else { '\'' };
                        path.push('[');
                        path.push(quote);
                        path.push_str(name);
                        path.push(quote);
                        path.push(']');
                    }
                    _ => return Err(Unreadable("unknown normalized read step")),
                }
            }
            Ok(Json::String(path))
        }
        Json::Object(pairs) => Ok(Json::Object(
            pairs
                .iter()
                .map(|(key, inner)| Ok((key.clone(), restore_reads(inner)?)))
                .collect::<Result<_, Unreadable>>()?,
        )),
        Json::Array(items) => Ok(Json::Array(
            items.iter().map(restore_reads).collect::<Result<_, _>>()?,
        )),
        other => Ok(other.clone()),
    }
}

fn restore_phase(phase: &mut Json) -> Result<(), Unreadable> {
    if let Some(Json::Object(captures)) = phase.get_mut("capture") {
        for (_, capture) in captures.iter_mut() {
            if let Some(read) = capture.get("read").cloned() {
                if let Some(slot) = capture.get_mut("read") {
                    *slot = restore_reads(&read)?;
                }
            }
        }
    }
    if let Some(when) = phase.get("when").cloned() {
        if let Some(slot) = phase.get_mut("when") {
            *slot = restore_reads(&when)?;
        }
    }
    if let Some(emit) = phase.get_mut("emit") {
        if matches!(emit, Json::Object(_)) {
            for key in ["event", "span", "span_update"] {
                if let Some(output) = emit.get_mut(key) {
                    if matches!(output, Json::Object(_)) {
                        omit_default(
                            output,
                            if key == "event" { "requires" } else { "links" },
                            &Json::Array(Vec::new()),
                        );
                        omit_default(output, "attributes", &Json::Object(Vec::new()));
                        if key == "event" {
                            omit_default(output, "severity", &Json::String("info".into()));
                        }
                    }
                }
            }
            if let Some(Json::Array(metrics)) = emit.get_mut("metrics") {
                for metric in metrics.iter_mut() {
                    if matches!(metric, Json::Object(_)) {
                        if let Some(when) = metric.get("when").cloned() {
                            if let Some(slot) = metric.get_mut("when") {
                                *slot = restore_reads(&when)?;
                            }
                        }
                        omit_default(metric, "attributes", &Json::Object(Vec::new()));
                    }
                }
            }
        }
    }
    omit_default(phase, "capture", &Json::Object(Vec::new()));
    omit_default(phase, "emit", &Json::Object(Vec::new()));
    Ok(())
}

/// The normalized definition as a document's `versions[].definition` would write it.
pub fn authoring_definition(normalized: &Json) -> Result<Json, Unreadable> {
    let mut authored = normalized.clone();
    restore_phase(&mut authored)?;
    if let Some(start) = authored.get_mut("start") {
        if matches!(start, Json::Object(_)) {
            restore_phase(start)?;
        }
    }
    if let Some(Json::Array(rules)) = authored.get_mut("on") {
        for rule in rules.iter_mut() {
            if matches!(rule, Json::Object(_)) {
                restore_phase(rule)?;
            }
        }
    }
    Ok(authored)
}

/// What a stored artifact's definition does: its digest, language version, runtime, normalized
/// definition and authoring source.
pub fn definition_content(artifact_json: &str) -> Result<ObservationDefinitionContent, Unreadable> {
    let artifact = Json::parse(artifact_json).ok_or(Unreadable("stored artifact is not JSON"))?;
    let Some(normalized @ Json::Object(_)) = artifact.get("definition") else {
        return Err(Unreadable("stored artifact has no definition"));
    };
    let text_member = |key: &str| match artifact.get(key) {
        Some(Json::String(text)) => Ok(Value::String(text.clone())),
        _ => Err(Unreadable(
            "stored artifact has no digest or language version",
        )),
    };
    let runtime = artifact
        .get("requirements")
        .and_then(|r| r.get("runtime"))
        .and_then(Json::as_str)
        .map(str::to_owned);
    Ok(ObservationDefinitionContent {
        content_digest: text_member("content_digest")?,
        language_version: text_member("language_version")?,
        runtime,
        definition: normalized.to_value(),
        source: authoring_definition(normalized)?.text(),
    })
}

/// The normalized definition of a stored artifact, for comparing versions.
pub fn normalized_definition(artifact_json: &str) -> Result<Json, Unreadable> {
    let artifact = Json::parse(artifact_json).ok_or(Unreadable("stored artifact is not JSON"))?;
    match artifact.get("definition") {
        Some(definition @ Json::Object(_)) => Ok(definition.clone()),
        _ => Err(Unreadable("stored artifact has no definition")),
    }
}

// ── Comparing versions, for a draft's field-level diff ──

/// A path into a definition: keys and rule indexes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Step {
    Key(String),
    Index(usize),
}

fn phase_fields(path: &[Step], phase: &Json, out: &mut Vec<(Vec<Step>, String)>) {
    let Json::Object(pairs) = phase else {
        return;
    };
    for (key, value) in pairs {
        let mut here = path.to_vec();
        match (key.as_str(), value) {
            ("capture" | "emit", Json::Object(inner)) => {
                for (name, item) in inner {
                    let mut place = here.clone();
                    place.push(Step::Key(key.clone()));
                    place.push(Step::Key(name.clone()));
                    out.push((place, item.text()));
                }
            }
            ("start" | "end", Json::Object(_)) if path.is_empty() => {
                phase_fields(&[Step::Key(key.clone())], value, out);
            }
            ("on", Json::Array(rules)) if path.is_empty() => {
                for (index, rule) in rules.iter().enumerate() {
                    let place = vec![Step::Key("on".into()), Step::Index(index)];
                    if matches!(rule, Json::Object(_)) {
                        phase_fields(&place, rule, out);
                    } else {
                        out.push((place, rule.text()));
                    }
                }
            }
            _ => {
                here.push(Step::Key(key.clone()));
                out.push((here, value.text()));
            }
        }
    }
}

/// The fields whose exact JSON text differs between two normalized definitions.
pub fn field_changes(before: Option<&Json>, after: Option<&Json>) -> Vec<DefinitionFieldChange> {
    let mut old = Vec::new();
    let mut new = Vec::new();
    if let Some(before) = before {
        phase_fields(&[], before, &mut old);
    }
    if let Some(after) = after {
        phase_fields(&[], after, &mut new);
    }
    let lookup = |fields: &[(Vec<Step>, String)], path: &[Step]| {
        fields
            .iter()
            .find(|(p, _)| p.as_slice() == path)
            .map(|(_, text)| text.clone())
    };
    let mut paths: Vec<Vec<Step>> = old.iter().map(|(path, _)| path.clone()).collect();
    for (path, _) in &new {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let before = lookup(&old, &path);
            let after = lookup(&new, &path);
            (before != after).then(|| DefinitionFieldChange {
                path: path
                    .iter()
                    .map(|step| match step {
                        Step::Key(key) => Value::String(key.clone()),
                        Step::Index(index) => Value::from(*index as u64),
                    })
                    .collect(),
                before,
                after,
            })
        })
        .collect()
}

/// Each list without the definition IDs both hold, as often as both hold them, in order.
fn unmatched(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    let mut added: Vec<String> = after.to_vec();
    let mut removed = Vec::new();
    for id in before {
        if let Some(position) = added.iter().position(|a| a == id) {
            added.remove(position);
        } else {
            removed.push(id.clone());
        }
    }
    (removed, added)
}

/// Compare two ordered version lists by definition ID. `definitions` holds the normalized
/// definition of every ID [`content_change_ids`] names.
pub fn content_changes(
    before: &[String],
    after: &[String],
    definitions: &std::collections::HashMap<String, Json>,
) -> Vec<VersionContentChange> {
    let (removed, added) = unmatched(before, after);
    let mut changes: Vec<VersionContentChange> = removed
        .iter()
        .zip(added.iter())
        .map(|(old, new)| VersionContentChange {
            before_definition_id: Some(old.clone()),
            after_definition_id: Some(new.clone()),
            fields: field_changes(definitions.get(old), definitions.get(new)),
        })
        .collect();
    for new in added.iter().skip(removed.len()) {
        changes.push(VersionContentChange {
            before_definition_id: None,
            after_definition_id: Some(new.clone()),
            fields: field_changes(None, definitions.get(new)),
        });
    }
    for old in removed.iter().skip(added.len()) {
        changes.push(VersionContentChange {
            before_definition_id: Some(old.clone()),
            after_definition_id: None,
            fields: Vec::new(),
        });
    }
    changes
}

/// The definitions [`content_changes`] reads: compared pairs and added versions, never a removed one.
pub fn content_change_ids(before: &[String], after: &[String]) -> Vec<String> {
    let (removed, added) = unmatched(before, after);
    let mut ids: Vec<String> = removed.into_iter().take(added.len()).collect();
    ids.extend(added);
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_are_written_as_python_writes_them() {
        for (value, text) in [
            (2.0, "2.0"),
            (1e-7, "1e-07"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345.6, "123456789012345.6"),
            (0.0001, "0.0001"),
            (0.00005, "5e-05"),
            (-0.0, "-0.0"),
            (0.1, "0.1"),
            (1e100, "1e+100"),
            (-2.5e-10, "-2.5e-10"),
        ] {
            assert_eq!(python_float(value), text, "{value}");
        }
    }

    #[test]
    fn the_authoring_source_reverses_the_normal_form() {
        let artifact = r#"{"artifact_format":"sil-definition/1","content_digest":"sha256:ab","definition":{"at":{"event":"return"},"capture":{"status":{"read":{"root":"result","steps":[["key","it's"],["stored","total"]]},"type":"int"}},"emit":{"event":{"attributes":{},"name":"done","requires":[],"severity":"info"}},"target":{"module":"acme.jobs","symbol":"run"},"when":{"op":"gt","args":[{"root":"result","steps":[]},{"literal":1.0}]}},"definition_id":"def_1","language_version":"0.1.0","normalization_version":"sil-normalized/1","outputs":[],"requirements":{"points":["return"],"read_roots":["result"],"runtime":"python"}}"#;
        let content = definition_content(artifact).unwrap();
        assert_eq!(content.runtime.as_deref(), Some("python"));
        assert_eq!(
            content.source,
            r#"{"at":{"event":"return"},"capture":{"status":{"read":"result[\"it's\"].total","type":"int"}},"emit":{"event":{"name":"done"}},"target":{"module":"acme.jobs","symbol":"run"},"when":{"args":["result",{"literal":1.0}],"op":"gt"}}"#
        );
        assert!(definition_content("{\"definition\": 1}").is_err());
    }

    #[test]
    fn numeric_positions_are_not_quoted_keys() {
        let read = |index: &str| {
            let value = Json::parse(&format!(
                r#"{{"root":"result","steps":[["index",{index}],["stored","id"],["key","0"]]}}"#
            ))
            .unwrap();
            restore_reads(&value)
        };
        assert_eq!(read("0").unwrap().as_str(), Some("result[0].id['0']"));
        assert_eq!(
            read("2147483647").unwrap().as_str(),
            Some("result[2147483647].id['0']")
        );
        for invalid in ["-1", "2147483648", "0.0", "\"0\""] {
            assert!(read(invalid).is_err());
        }
    }

    #[test]
    fn version_lists_compare_by_id_in_order() {
        let ids = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            content_change_ids(&ids(&["a", "b"]), &ids(&["b", "c", "d"])),
            ids(&["a", "c", "d"])
        );
        let mut definitions = std::collections::HashMap::new();
        definitions.insert(
            "a".to_string(),
            Json::parse(r#"{"at":{"event":"enter"},"target":{"module":"m","symbol":"s"}}"#)
                .unwrap(),
        );
        definitions.insert(
            "c".to_string(),
            Json::parse(r#"{"at":{"event":"return"},"target":{"module":"m","symbol":"s"}}"#)
                .unwrap(),
        );
        let changes = content_changes(&ids(&["a", "b"]), &ids(&["b", "c"]), &definitions);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].fields.len(), 1);
        assert_eq!(
            changes[0].fields[0].before.as_deref(),
            Some(r#"{"event":"enter"}"#)
        );
    }
}
