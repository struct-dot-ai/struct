//! The server-owned span encoding definition: one per `span` or `span_update` output.
//!
//! A span is written by contributions: its creator's (the `span` output, which names the span and
//! sets its kind) and one per update (`span_update`, which may rename it). Each contribution names
//! its own definition-table entry, and that entry's definition is one of these.

use sha2::{Digest, Sha256};

use crate::definition::{members, parse_json, text, AttributeSet, InvalidDefinition};
use crate::json::{self, Json};
use crate::{Value, ValueType, MAX_DEFINITION_BYTES};

/// The one field that carries a span name read from a capture. It is never written as an
/// attribute: the rebuild takes the span's name from it.
pub const SPAN_NAME_FIELD: &str = "struct.span.name";

/// A span's kind, as SIL names it. The discriminant is OTLP's `Span.SpanKind` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpanKind {
    Internal = 1,
    Server = 2,
    Client = 3,
    Producer = 4,
    Consumer = 5,
}

impl SpanKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Server => "server",
            Self::Client => "client",
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [
            Self::Internal,
            Self::Server,
            Self::Client,
            Self::Producer,
            Self::Consumer,
        ]
        .into_iter()
        .find(|candidate| candidate.name() == name)
    }
}

/// How a contribution names its span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpanName {
    /// It sets no name.
    None,
    /// This name.
    Literal(String),
    /// The captured [`SPAN_NAME_FIELD`] value, when it is a non-empty string.
    Field,
}

/// One span output's encoding: its kind (the creator's), its name rule, and the meaning of its
/// contributions' typed values. Immutable, and identified by the SHA-256 of its canonical JSON.
#[derive(Clone, Debug, PartialEq)]
pub struct SpanDefinition {
    definition_id: String,
    output_id: String,
    span_kind: Option<SpanKind>,
    span_name: SpanName,
    attributes: AttributeSet,
    canonical: Vec<u8>,
    encoding_id: [u8; 32],
}

/// Field and static names a span encoding cannot use: the event rules', plus the name carrier,
/// which is allowed only as the name field.
fn reserved(name: &str) -> bool {
    crate::definition::reserved(name) || name == SPAN_NAME_FIELD
}

impl SpanDefinition {
    /// Parse and validate a definition. Refuses anything that is not exactly the v1 span shape:
    /// unknown, missing or repeated keys; a creator (a `span_kind`) whose name is not a literal;
    /// a name field that is not exactly one string [`SPAN_NAME_FIELD`] field; that field without
    /// the field name rule; a repeated or reserved attribute name; or a string or count over the
    /// limits.
    pub fn from_json(input: &[u8]) -> Result<Self, InvalidDefinition> {
        Self::from_root(&parse_json(input)?)
    }

    /// [`Self::from_json`] for JSON already parsed and size-checked.
    pub(crate) fn from_root(root: &Json) -> Result<Self, InvalidDefinition> {
        let [version, kind, definition_id, output_id, span_kind, span_name, fields, statics] =
            members(
                root,
                [
                    "version",
                    "kind",
                    "definition_id",
                    "output_id",
                    "span_kind",
                    "span_name",
                    "fields",
                    "static",
                ],
            )
            .ok_or(InvalidDefinition("not exactly the v1 span keys"))?;
        if *version != Json::Int(1) || *kind != Json::Str("span".into()) {
            return Err(InvalidDefinition("unsupported version or kind"));
        }
        let identity = InvalidDefinition("an identity is empty, too long or not a string");
        let span_kind = match span_kind {
            Json::Null => None,
            kind => Some(
                text(kind)
                    .and_then(SpanKind::parse)
                    .ok_or(InvalidDefinition("unknown span kind"))?,
            ),
        };
        let span_name = match span_name {
            Json::Null => SpanName::None,
            name => {
                if let Some([literal]) = members(name, ["literal"]) {
                    SpanName::Literal(
                        text(literal)
                            .ok_or(InvalidDefinition(
                                "a span name literal is empty or too long",
                            ))?
                            .to_owned(),
                    )
                } else if let Some([field]) = members(name, ["field"]) {
                    if *field != Json::Str(SPAN_NAME_FIELD.into()) {
                        return Err(InvalidDefinition(
                            "a span name field is not struct.span.name",
                        ));
                    }
                    SpanName::Field
                } else {
                    return Err(InvalidDefinition("a span name is not a literal or a field"));
                }
            }
        };
        if span_kind.is_some() && !matches!(span_name, SpanName::Literal(_)) {
            return Err(InvalidDefinition(
                "a span's creator names it with a literal",
            ));
        }
        // The name carrier is a field like any other on the wire, but it is not an attribute:
        // take it out of the fields before the attribute rules run, and put it back where it
        // was, so the canonical text, the field order and the signature keep the stored order.
        let (carrier, attribute_fields) = split_name_field(fields)?;
        if carrier.is_some() != matches!(span_name, SpanName::Field) {
            return Err(InvalidDefinition(
                "struct.span.name is a field exactly when the name is read from a capture",
            ));
        }
        let mut attributes = AttributeSet::parse(&attribute_fields, statics, reserved)?;
        if let Some(position) = carrier {
            attributes.fields.insert(
                position.min(attributes.fields.len()),
                (SPAN_NAME_FIELD.to_owned(), ValueType::String),
            );
        }
        if attributes
            .fields
            .len()
            .saturating_add(attributes.statics.len())
            > crate::MAX_ATTRIBUTES
        {
            return Err(InvalidDefinition("too many attributes"));
        }
        let mut definition = Self {
            definition_id: text(definition_id).ok_or(identity)?.to_owned(),
            output_id: text(output_id).ok_or(identity)?.to_owned(),
            span_kind,
            span_name,
            attributes,
            canonical: Vec::new(),
            encoding_id: [0; 32],
        };
        definition.canonical = definition.canonical_json().into_bytes();
        if definition.canonical.len() > MAX_DEFINITION_BYTES {
            return Err(InvalidDefinition("over the size limit"));
        }
        definition.encoding_id = Sha256::digest(&definition.canonical).into();
        Ok(definition)
    }

    /// Sorted keys, no whitespace, non-ASCII as UTF-8, arrays in their own order: what Python's
    /// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)` writes.
    fn canonical_json(&self) -> String {
        let mut out = String::from("{\"definition_id\":");
        json::write_string(&self.definition_id, &mut out);
        out.push_str(",\"fields\":");
        self.attributes.write_fields(&mut out);
        out.push_str(",\"kind\":\"span\",\"output_id\":");
        json::write_string(&self.output_id, &mut out);
        out.push_str(",\"span_kind\":");
        match self.span_kind {
            Some(kind) => json::write_string(kind.name(), &mut out),
            None => out.push_str("null"),
        }
        out.push_str(",\"span_name\":");
        match &self.span_name {
            SpanName::None => out.push_str("null"),
            SpanName::Literal(name) => {
                out.push_str("{\"literal\":");
                json::write_string(name, &mut out);
                out.push('}');
            }
            SpanName::Field => {
                out.push_str("{\"field\":");
                json::write_string(SPAN_NAME_FIELD, &mut out);
                out.push('}');
            }
        }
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

    /// The span's kind when this is its creator's encoding; `None` for an update's.
    pub fn span_kind(&self) -> Option<SpanKind> {
        self.span_kind
    }

    /// Whether this is a `span` output's encoding, which starts the span.
    pub fn is_creator(&self) -> bool {
        self.span_kind.is_some()
    }

    pub fn span_name(&self) -> &SpanName {
        &self.span_name
    }

    /// The captured values a contribution carries, in order: name and type. The name carrier,
    /// when there is one, is where the definition lists it.
    pub fn fields(&self) -> &[(String, ValueType)] {
        &self.attributes.fields
    }

    /// The literal attributes every contribution of this definition sets, in order.
    pub fn static_attributes(&self) -> impl Iterator<Item = (&str, Value<'_>)> {
        self.attributes.static_attributes()
    }
}

/// Take the name carrier out of the fields: its position if it was there, and the other fields.
/// Refuses a carrier that is not a string or that appears twice.
fn split_name_field(fields: &Json) -> Result<(Option<usize>, Json), InvalidDefinition> {
    let Json::Array(fields) = fields else {
        return Err(InvalidDefinition("fields and static must be arrays"));
    };
    // Counted before anything is copied: the attributes' cap, plus the carrier.
    if fields.len() > crate::MAX_ATTRIBUTES.saturating_add(1) {
        return Err(InvalidDefinition("too many attributes"));
    }
    let mut carrier = None;
    let mut rest = Vec::with_capacity(fields.len());
    for (position, field) in fields.iter().enumerate() {
        let is_carrier = members(field, ["name", "type"])
            .is_some_and(|[name, _]| *name == Json::Str(SPAN_NAME_FIELD.into()));
        if !is_carrier {
            rest.push(field.clone());
            continue;
        }
        let Some([_, value_type]) = members(field, ["name", "type"]) else {
            return Err(InvalidDefinition("a field is not exactly name and type"));
        };
        if carrier.is_some() || *value_type != Json::Str("string".into()) {
            return Err(InvalidDefinition(
                "struct.span.name is one string field at most",
            ));
        }
        carrier = Some(position);
    }
    Ok((carrier, Json::Array(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATOR: &str = r#"{"version":1,"kind":"span","definition_id":"def_a","output_id":"out_a","span_kind":"internal","span_name":{"literal":"query.count"},"fields":[{"name":"query.limit","type":"int"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;
    const UPDATE: &str = r#"{"version":1,"kind":"span","definition_id":"def_a","output_id":"out_b","span_kind":null,"span_name":{"field":"struct.span.name"},"fields":[{"name":"struct.span.name","type":"string"},{"name":"checkout.stage","type":"string"}],"static":[]}"#;

    #[test]
    fn key_order_and_whitespace_do_not_change_the_identity() {
        let creator = SpanDefinition::from_json(CREATOR.as_bytes()).unwrap();
        assert_eq!(
            std::str::from_utf8(creator.canonical_bytes()).unwrap(),
            r#"{"definition_id":"def_a","fields":[{"name":"query.limit","type":"int"}],"kind":"span","output_id":"out_a","span_kind":"internal","span_name":{"literal":"query.count"},"static":[{"name":"region","type":"string","value":"us"}],"version":1}"#
        );
        let spaced = r#" { "static":[{"value":"us","type":"string","name":"region"}], "span_name":{ "literal":"query.count" },
            "span_kind":"internal", "output_id":"out_a", "fields":[{"type":"int","name":"query.limit"}], "definition_id":"def_a",
            "kind":"span", "version":1 } "#;
        assert_eq!(
            SpanDefinition::from_json(spaced.as_bytes()).unwrap(),
            creator
        );
        assert_eq!(
            SpanDefinition::from_json(creator.canonical_bytes()).unwrap(),
            creator
        );
        assert!(creator.is_creator());
        assert_eq!(creator.span_kind(), Some(SpanKind::Internal));

        let update = SpanDefinition::from_json(UPDATE.as_bytes()).unwrap();
        assert_eq!(
            std::str::from_utf8(update.canonical_bytes()).unwrap(),
            r#"{"definition_id":"def_a","fields":[{"name":"struct.span.name","type":"string"},{"name":"checkout.stage","type":"string"}],"kind":"span","output_id":"out_b","span_kind":null,"span_name":{"field":"struct.span.name"},"static":[],"version":1}"#
        );
        assert_eq!(update.span_name(), &SpanName::Field);
        assert_eq!(update.fields()[0].0, SPAN_NAME_FIELD);
        assert!(!update.is_creator());
        assert_eq!(
            crate::Definition::from_json(UPDATE.as_bytes()).unwrap(),
            crate::Definition::Span(update)
        );
    }

    /// The name carrier keeps its listed position: the canonical text is the array as stored,
    /// which is what Python's `json.dumps(sort_keys=True)` writes and the server hashes.
    #[test]
    fn the_name_carrier_keeps_its_position() {
        let second = UPDATE.replacen(
            "[{\"name\":\"struct.span.name\",\"type\":\"string\"},{\"name\":\"checkout.stage\",\"type\":\"string\"}]",
            "[{\"name\":\"checkout.stage\",\"type\":\"string\"},{\"name\":\"struct.span.name\",\"type\":\"string\"}]",
            1,
        );
        assert_ne!(second, UPDATE);
        let update = SpanDefinition::from_json(second.as_bytes()).unwrap();
        assert_eq!(
            std::str::from_utf8(update.canonical_bytes()).unwrap(),
            r#"{"definition_id":"def_a","fields":[{"name":"checkout.stage","type":"string"},{"name":"struct.span.name","type":"string"}],"kind":"span","output_id":"out_b","span_kind":null,"span_name":{"field":"struct.span.name"},"static":[],"version":1}"#
        );
        assert_eq!(update.fields()[1].0, SPAN_NAME_FIELD);
        assert_ne!(
            update.encoding_id(),
            SpanDefinition::from_json(UPDATE.as_bytes())
                .unwrap()
                .encoding_id()
        );
    }

    #[test]
    fn anything_but_the_exact_v1_span_shape_is_refused() {
        let refused = |base: &str, from: &str, to: &str| {
            assert!(base.contains(from), "{from}");
            let changed = base.replacen(from, to, 1);
            assert!(
                SpanDefinition::from_json(changed.as_bytes()).is_err(),
                "{changed}"
            );
        };
        refused(CREATOR, "\"version\":1", "\"version\":2");
        refused(CREATOR, "\"kind\":\"span\"", "\"kind\":\"event\"");
        refused(
            CREATOR,
            "\"span_kind\":\"internal\"",
            "\"span_kind\":\"unspecified\"",
        );
        refused(
            CREATOR,
            "\"span_kind\":\"internal\"",
            "\"span_kind\":\"Internal\"",
        );
        // A creator names its span with a literal.
        refused(CREATOR, "{\"literal\":\"query.count\"}", "null");
        refused(
            CREATOR,
            "{\"literal\":\"query.count\"}",
            "{\"literal\":\"\"}",
        );
        refused(CREATOR, "\"definition_id\":\"def_a\",", "");
        refused(CREATOR, "\"query.limit\"", "\"code.function.name\"");
        refused(CREATOR, "\"query.limit\"", "\"region\"");
        refused(CREATOR, "\"region\"", "\"struct.span.name\"");
        // The name carrier comes exactly with the field rule, once, as a string.
        refused(UPDATE, "{\"field\":\"struct.span.name\"}", "null");
        refused(
            UPDATE,
            "{\"field\":\"struct.span.name\"}",
            "{\"field\":\"checkout.stage\"}",
        );
        refused(
            UPDATE,
            "{\"name\":\"struct.span.name\",\"type\":\"string\"},",
            "",
        );
        refused(
            UPDATE,
            "{\"name\":\"struct.span.name\",\"type\":\"string\"}",
            "{\"name\":\"struct.span.name\",\"type\":\"int\"}",
        );
        refused(
            UPDATE,
            "{\"name\":\"struct.span.name\",\"type\":\"string\"}",
            "{\"name\":\"struct.span.name\",\"type\":\"string\"},{\"name\":\"struct.span.name\",\"type\":\"string\"}",
        );
        refused(
            UPDATE,
            "{\"field\":\"struct.span.name\"}",
            "{\"field\":\"struct.span.name\",\"literal\":\"x\"}",
        );
        // An update may name the span with a literal, or not at all.
        let literal = UPDATE
            .replacen(
                "{\"field\":\"struct.span.name\"}",
                "{\"literal\":\"renamed\"}",
                1,
            )
            .replacen(
                "{\"name\":\"struct.span.name\",\"type\":\"string\"},",
                "",
                1,
            );
        assert!(SpanDefinition::from_json(literal.as_bytes()).is_ok());
        let unnamed = literal.replacen("{\"literal\":\"renamed\"}", "null", 1);
        assert!(SpanDefinition::from_json(unnamed.as_bytes()).is_ok());
    }
}
