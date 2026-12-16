//! The server-owned encoding definition: strict JSON in, canonical bytes and content ID out.

use sha2::{Digest, Sha256};

use crate::json::{self, Json};
use crate::wire::string_fits;
use crate::{Value, MAX_ATTRIBUTES, MAX_DEFINITION_BYTES};

/// A field's or static attribute's type. The discriminant is the wire's type tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    Int = 0,
    Float = 1,
    Bool = 2,
    String = 3,
}

impl ValueType {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::String => "string",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        [Self::Int, Self::Float, Self::Bool, Self::String]
            .into_iter()
            .find(|candidate| candidate.name() == name)
    }
}

/// An event's severity, as OTLP's severity text and number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    pub const fn text(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }

    pub const fn number(self) -> u8 {
        match self {
            Self::Trace => 1,
            Self::Debug => 5,
            Self::Info => 9,
            Self::Warn => 13,
            Self::Error => 17,
            Self::Fatal => 21,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [
            Self::Trace,
            Self::Debug,
            Self::Info,
            Self::Warn,
            Self::Error,
            Self::Fatal,
        ]
        .into_iter()
        .find(|candidate| candidate.text() == text)
    }
}

/// Why JSON is not a v1 encoding definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDefinition(pub &'static str);

impl std::fmt::Display for InvalidDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid encoding definition: {}", self.0)
    }
}

impl std::error::Error for InvalidDefinition {}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Scalar {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

/// A definition's captured fields and static attributes: the part event and metric definitions
/// share. Names are unique across both and none is reserved.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AttributeSet {
    pub(crate) fields: Vec<(String, ValueType)>,
    pub(crate) statics: Vec<(String, Scalar)>,
}

impl AttributeSet {
    /// Parse `fields` and `static`, refusing a name that is empty, too long, repeated or
    /// `reserved`, a static whose value does not match its type, or more than
    /// [`MAX_ATTRIBUTES`] together.
    pub(crate) fn parse(
        fields: &Json,
        statics: &Json,
        reserved: fn(&str) -> bool,
    ) -> Result<Self, InvalidDefinition> {
        let (Json::Array(fields), Json::Array(statics)) = (fields, statics) else {
            return Err(InvalidDefinition("fields and static must be arrays"));
        };
        if fields.len().saturating_add(statics.len()) > MAX_ATTRIBUTES {
            return Err(InvalidDefinition("too many attributes"));
        }
        let mut set = Self {
            fields: Vec::with_capacity(fields.len()),
            statics: Vec::with_capacity(statics.len()),
        };
        for field in fields {
            let [name, value_type] = members(field, ["name", "type"])
                .ok_or(InvalidDefinition("a field is not exactly name and type"))?;
            let value_type = text(value_type)
                .and_then(ValueType::parse)
                .ok_or(InvalidDefinition("unknown field type"))?;
            let name = set.attribute(name, reserved)?;
            set.fields.push((name, value_type));
        }
        for attribute in statics {
            let [name, value_type, value] = members(attribute, ["name", "type", "value"]).ok_or(
                InvalidDefinition("a static is not exactly name, type and value"),
            )?;
            let value = match (text(value_type).and_then(ValueType::parse), value) {
                (Some(ValueType::Int), Json::Int(value)) => Scalar::Int(*value),
                (Some(ValueType::Float), Json::Float(value)) => Scalar::Float(*value),
                (Some(ValueType::Bool), Json::Bool(value)) => Scalar::Bool(*value),
                (Some(ValueType::String), Json::Str(value)) if string_fits(value) => {
                    Scalar::Str(value.clone())
                }
                _ => {
                    return Err(InvalidDefinition(
                        "a static's value does not match its type",
                    ))
                }
            };
            let name = set.attribute(name, reserved)?;
            set.statics.push((name, value));
        }
        Ok(set)
    }

    /// Fields only, from known-good parts: a built-in definition's.
    pub(crate) fn built_in(fields: &[(&str, ValueType)]) -> Self {
        Self {
            fields: fields
                .iter()
                .map(|(name, value_type)| ((*name).to_owned(), *value_type))
                .collect(),
            statics: Vec::new(),
        }
    }

    /// A new attribute's name, refused when empty, too long, reserved or already used.
    fn attribute(
        &self,
        name: &Json,
        reserved: fn(&str) -> bool,
    ) -> Result<String, InvalidDefinition> {
        let name = text(name).ok_or(InvalidDefinition("an attribute name is empty or too long"))?;
        let used = |seen: &str| seen == name;
        if reserved(name)
            || self.fields.iter().any(|(seen, _)| used(seen))
            || self.statics.iter().any(|(seen, _)| used(seen))
        {
            return Err(InvalidDefinition(
                "an attribute name is reserved or repeated",
            ));
        }
        Ok(name.to_owned())
    }

    /// `[{"name":…,"type":…},…]`.
    pub(crate) fn write_fields(&self, out: &mut String) {
        out.push('[');
        for (index, (name, value_type)) in self.fields.iter().enumerate() {
            out.push_str(if index == 0 {
                "{\"name\":"
            } else {
                ",{\"name\":"
            });
            json::write_string(name, out);
            out.push_str(",\"type\":");
            json::write_string(value_type.name(), out);
            out.push('}');
        }
        out.push(']');
    }

    /// `[{"name":…,"type":…,"value":…},…]`.
    pub(crate) fn write_statics(&self, out: &mut String) {
        out.push('[');
        for (index, (name, value)) in self.statics.iter().enumerate() {
            out.push_str(if index == 0 {
                "{\"name\":"
            } else {
                ",{\"name\":"
            });
            json::write_string(name, out);
            let (value_type, written) = match value {
                Scalar::Int(value) => (ValueType::Int, value.to_string()),
                // Parsing admitted only finite floats, so this always has a text.
                Scalar::Float(value) => (
                    ValueType::Float,
                    json::python_float(*value).unwrap_or_default(),
                ),
                Scalar::Bool(value) => (ValueType::Bool, value.to_string()),
                Scalar::Str(value) => {
                    let mut quoted = String::new();
                    json::write_string(value, &mut quoted);
                    (ValueType::String, quoted)
                }
            };
            out.push_str(",\"type\":");
            json::write_string(value_type.name(), out);
            out.push_str(",\"value\":");
            out.push_str(&written);
            out.push('}');
        }
        out.push(']');
    }

    pub(crate) fn static_attributes(&self) -> impl Iterator<Item = (&str, Value<'_>)> {
        self.statics.iter().map(|(name, value)| {
            let value = match value {
                Scalar::Int(value) => Value::Int(*value),
                Scalar::Float(value) => Value::Float(*value),
                Scalar::Bool(value) => Value::Bool(*value),
                Scalar::Str(value) => Value::Str(value),
            };
            (name.as_str(), value)
        })
    }
}

/// One event output's encoding: what a record's typed values mean. Immutable, and identified by
/// the SHA-256 of its canonical JSON.
#[derive(Clone, Debug, PartialEq)]
pub struct EncodingDefinition {
    definition_id: String,
    output_id: String,
    event_name: String,
    severity: Severity,
    attributes: AttributeSet,
    canonical: Vec<u8>,
    encoding_id: [u8; 32],
}

/// Attribute names the decoder adds itself. A definition that emitted one would produce a
/// record with a repeated key, which today's path refuses.
pub(crate) fn reserved(name: &str) -> bool {
    name.starts_with("struct.capture.")
        || matches!(
            name,
            "log.record.uid" | "code.function.name" | "code.file.path" | "code.line.number"
        )
}

/// A definition's strict JSON, refused over the size limit before it is read.
pub(crate) fn parse_json(input: &[u8]) -> Result<Json, InvalidDefinition> {
    if input.len() > MAX_DEFINITION_BYTES {
        return Err(InvalidDefinition("over the size limit"));
    }
    json::parse(input).ok_or(InvalidDefinition("not strict JSON"))
}

/// The members of an object that has exactly these keys, in the order asked for.
pub(crate) fn members<'a, const N: usize>(
    value: &'a Json,
    keys: [&str; N],
) -> Option<[&'a Json; N]> {
    let Json::Object(pairs) = value else {
        return None;
    };
    if pairs.len() != N {
        return None;
    }
    let mut found = [&Json::Null; N];
    for (slot, key) in found.iter_mut().zip(keys) {
        *slot = pairs.iter().find(|(name, _)| name == key).map(|(_, v)| v)?;
    }
    Some(found)
}

pub(crate) fn text(value: &Json) -> Option<&str> {
    match value {
        Json::Str(text) if !text.is_empty() && string_fits(text) => Some(text),
        _ => None,
    }
}

impl EncodingDefinition {
    /// Parse and validate a definition. Refuses anything that is not exactly the v1 shape:
    /// unknown, missing or repeated keys, a type that does not match its value, a repeated or
    /// reserved attribute name, or a string or count over the limits.
    pub fn from_json(input: &[u8]) -> Result<Self, InvalidDefinition> {
        Self::from_root(&parse_json(input)?)
    }

    /// [`Self::from_json`] for JSON already parsed and size-checked.
    pub(crate) fn from_root(root: &Json) -> Result<Self, InvalidDefinition> {
        let [version, kind, definition_id, output_id, event_name, severity, fields, statics] =
            members(
                root,
                [
                    "version",
                    "kind",
                    "definition_id",
                    "output_id",
                    "event_name",
                    "severity",
                    "fields",
                    "static",
                ],
            )
            .ok_or(InvalidDefinition("not exactly the v1 keys"))?;
        if *version != Json::Int(1) || *kind != Json::Str("event".into()) {
            return Err(InvalidDefinition("unsupported version or kind"));
        }
        let identity = InvalidDefinition("an identity or name is empty, too long or not a string");
        let attributes = AttributeSet::parse(fields, statics, reserved)?;
        let mut definition = Self {
            definition_id: text(definition_id).ok_or(identity)?.to_owned(),
            output_id: text(output_id).ok_or(identity)?.to_owned(),
            event_name: text(event_name).ok_or(identity)?.to_owned(),
            severity: text(severity)
                .and_then(Severity::parse)
                .ok_or(InvalidDefinition("unknown severity"))?,
            attributes,
            canonical: Vec::new(),
            encoding_id: [0; 32],
        };
        definition.canonical = definition.canonical_json().into_bytes();
        // Canonical text can be longer than the input (`1e15` is written `1000000000000000.0`),
        // and it is what is stored and parsed again, so the limit applies to it too.
        if definition.canonical.len() > MAX_DEFINITION_BYTES {
            return Err(InvalidDefinition("over the size limit"));
        }
        definition.encoding_id = Sha256::digest(&definition.canonical).into();
        Ok(definition)
    }

    /// A definition the codec ships, built from known-good parts: no statics, names that are
    /// not reserved. Its tests parse its canonical text back to the same definition.
    pub(crate) fn built_in(
        definition_id: &str,
        output_id: &str,
        event_name: &str,
        severity: Severity,
        fields: &[(&str, ValueType)],
    ) -> Self {
        let mut definition = Self {
            definition_id: definition_id.to_owned(),
            output_id: output_id.to_owned(),
            event_name: event_name.to_owned(),
            severity,
            attributes: AttributeSet::built_in(fields),
            canonical: Vec::new(),
            encoding_id: [0; 32],
        };
        definition.canonical = definition.canonical_json().into_bytes();
        definition.encoding_id = Sha256::digest(&definition.canonical).into();
        definition
    }

    /// Sorted keys, no whitespace, non-ASCII as UTF-8, arrays in their own order: what Python's
    /// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)` writes.
    fn canonical_json(&self) -> String {
        let mut out = String::from("{\"definition_id\":");
        json::write_string(&self.definition_id, &mut out);
        out.push_str(",\"event_name\":");
        json::write_string(&self.event_name, &mut out);
        out.push_str(",\"fields\":");
        self.attributes.write_fields(&mut out);
        out.push_str(",\"kind\":\"event\",\"output_id\":");
        json::write_string(&self.output_id, &mut out);
        out.push_str(",\"severity\":");
        json::write_string(self.severity.text(), &mut out);
        out.push_str(",\"static\":");
        self.attributes.write_statics(&mut out);
        out.push_str(",\"version\":1}");
        out
    }

    /// The canonical JSON the encoding ID is the hash of.
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// SHA-256 of [`Self::canonical_bytes`]: the 32 bytes a batch's definition table carries.
    pub fn encoding_id(&self) -> [u8; 32] {
        self.encoding_id
    }

    /// [`Self::encoding_id`] as 64 lowercase hex characters, the form the server stores.
    pub fn encoding_id_hex(&self) -> String {
        crate::decode::hex(&self.encoding_id)
    }

    pub fn definition_id(&self) -> &str {
        &self.definition_id
    }

    pub fn output_id(&self) -> &str {
        &self.output_id
    }

    pub fn event_name(&self) -> &str {
        &self.event_name
    }

    pub fn severity(&self) -> Severity {
        self.severity
    }

    /// The captured fields a record carries, in order: emitted attribute name and type.
    pub fn fields(&self) -> &[(String, ValueType)] {
        &self.attributes.fields
    }

    /// The literal attributes every record of this definition gets, in order.
    pub fn static_attributes(&self) -> impl Iterator<Item = (&str, Value<'_>)> {
        self.attributes.static_attributes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{"version":1,"kind":"event","definition_id":"def_a","output_id":"out_a","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;

    #[test]
    fn key_order_and_whitespace_do_not_change_the_identity() {
        let compact = EncodingDefinition::from_json(VALID.as_bytes()).unwrap();
        let spaced = r#" { "static" : [ {"value":"us","type":"string","name":"region"} ], "fields":[{"type":"int","name":"status"}],
            "severity":"INFO","event_name":"observed","output_id":"out_a","definition_id":"def_a","kind":"event","version":1 } "#;
        let spaced = EncodingDefinition::from_json(spaced.as_bytes()).unwrap();
        assert_eq!(compact, spaced);
        assert_eq!(
            std::str::from_utf8(compact.canonical_bytes()).unwrap(),
            r#"{"definition_id":"def_a","event_name":"observed","fields":[{"name":"status","type":"int"}],"kind":"event","output_id":"out_a","severity":"INFO","static":[{"name":"region","type":"string","value":"us"}],"version":1}"#
        );
        assert_eq!(compact.encoding_id_hex().len(), 64);
        // The canonical form is itself a valid definition with the same identity.
        let again = EncodingDefinition::from_json(compact.canonical_bytes()).unwrap();
        assert_eq!(again.encoding_id(), compact.encoding_id());
    }

    #[test]
    fn anything_but_the_exact_v1_shape_is_refused() {
        let refused = |from: &str, to: &str| {
            assert!(VALID.contains(from), "{from}");
            let changed = VALID.replacen(from, to, 1);
            assert!(
                EncodingDefinition::from_json(changed.as_bytes()).is_err(),
                "{changed}"
            );
        };
        refused("\"version\":1", "\"version\":2");
        refused("\"version\":1", "\"version\":1.0");
        refused("\"version\":1,", "");
        refused("\"version\":1,", "\"version\":1,\"extra\":true,");
        refused("\"version\":1,", "\"version\":1,\"version\":1,");
        refused("\"kind\":\"event\"", "\"kind\":\"span\"");
        refused("def_a", "");
        refused("\"INFO\"", "\"info\"");
        refused("\"INFO\"", "\"NOTICE\"");
        refused("\"type\":\"int\"", "\"type\":\"bytes\"");
        refused("\"type\":\"int\"}", "\"type\":\"int\",\"value\":1}");
        refused("\"status\"", "\"\"");
        refused("\"status\"", "\"region\"");
        refused("\"status\"", "\"log.record.uid\"");
        refused("\"status\"", "\"code.line.number\"");
        refused("\"status\"", "\"struct.capture.refs\"");
        refused("\"value\":\"us\"", "\"value\":1");
        refused(
            "\"type\":\"string\",\"value\":\"us\"",
            "\"type\":\"int\",\"value\":1.0",
        );
        refused(
            "\"type\":\"string\",\"value\":\"us\"",
            "\"type\":\"float\",\"value\":1",
        );
        refused(
            "\"type\":\"string\",\"value\":\"us\"",
            "\"type\":\"bool\",\"value\":0",
        );
        refused(
            "\"type\":\"string\",\"value\":\"us\"",
            "\"type\":\"string\",\"value\":null",
        );
        refused(",\"value\":\"us\"", "");
        refused("\"fields\":[", "\"fields\":[1,");
        refused(
            "\"us\"",
            &format!("\"{}\"", "a".repeat(crate::MAX_STRING_CHARS + 1)),
        );
        let fields: Vec<String> = (0..=MAX_ATTRIBUTES)
            .map(|i| format!("{{\"name\":\"f{i}\",\"type\":\"int\"}}"))
            .collect();
        refused("{\"name\":\"status\",\"type\":\"int\"}", &fields.join(","));
        let padded = format!("{VALID}{}", " ".repeat(MAX_DEFINITION_BYTES));
        assert!(EncodingDefinition::from_json(padded.as_bytes()).is_err());
    }
}
