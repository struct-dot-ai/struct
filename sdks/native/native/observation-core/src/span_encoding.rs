//! The span encoding definition the SDK reads until the codec's own type lands on this branch (design
//! addendum, "Delivery and consumer"; the shape agreed with the codec's owners): one per `span`
//! and `span_update` output, canonical JSON
//! `{"definition_id","fields","kind":"span","output_id","span_kind","span_name","static","version":1}`,
//! identified by the SHA-256 of that text (re-serialized canonically, as the codec's definitions are). When the codec's `SpanDefinition` lands, this file is
//! replaced by it.
//!
//! The SDK needs only what a capture and an entry use: the ID, the creator's kind, the name rule
//! and the fields' names and types. The server writes the canonical text and the snapshot names
//! its ID, which must be the hash of the text as sent.
#![forbid(unsafe_code)]

use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use struct_observation_codec::{ValueType, MAX_ATTRIBUTES, MAX_STRING_CHARS};

/// The field a captured span name travels in: never an attribute, refused under any other use.
pub const NAME_FIELD: &str = "struct.span.name";

/// OTLP's span kinds, by their OTLP value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Internal = 1,
    Server = 2,
    Client = 3,
    Producer = 4,
    Consumer = 5,
}

impl SpanKind {
    /// The SIL and encoding spelling.
    pub const fn text(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Server => "server",
            Self::Client => "client",
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "internal" => Self::Internal,
            "server" => Self::Server,
            "client" => Self::Client,
            "producer" => Self::Producer,
            "consumer" => Self::Consumer,
            _ => return None,
        })
    }
}

/// How a contribution names the span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanName<'a> {
    Literal(&'a str),
    /// The field, by its index in `fields`, that carries a captured name.
    Field(usize),
    None,
}

#[derive(Clone, Debug, PartialEq)]
enum Name {
    Literal(String),
    Field(usize),
    None,
}

/// One span output's encoding.
#[derive(Clone, Debug, PartialEq)]
pub struct SpanEncoding {
    canonical: Vec<u8>,
    id: [u8; 32],
    definition_id: String,
    output_id: String,
    kind: Option<SpanKind>,
    name: Name,
    fields: Vec<(String, ValueType)>,
    /// Each static attribute's name, type and value, as the encoding carries it.
    statics: Vec<(String, ValueType, Json)>,
}

/// Whether a string is within the shared definitions' bound, in characters.
fn bounded(text: &str) -> bool {
    text.chars().count() <= MAX_STRING_CHARS
}

fn value_type(text: &str) -> Option<ValueType> {
    Some(match text {
        "int" => ValueType::Int,
        "float" => ValueType::Float,
        "bool" => ValueType::Bool,
        "string" => ValueType::String,
        _ => return None,
    })
}

/// Python's `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)`: sorted keys
/// (serde_json's map orders by key, which is code-point order), no whitespace, strings escaped as
/// both write them, integers as they are, and floats as Python's `repr` writes them (`1e-07`, not
/// `1e-7`). The codec's own span definition writes the same text; this file goes when it lands.
fn write_canonical(value: &Json, out: &mut String) -> Option<()> {
    match value {
        Json::Null | Json::Bool(_) | Json::String(_) => {
            out.push_str(&serde_json::to_string(value).ok()?)
        }
        Json::Number(number) if number.is_f64() => out.push_str(&python_float(number.as_f64()?)?),
        Json::Number(number) => out.push_str(&number.to_string()),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Json::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).ok()?);
                out.push(':');
                write_canonical(item, out)?;
            }
            out.push('}');
        }
    }
    Some(())
}

/// A finite float as Python's `repr` writes it, as the codec's `json::python_float` does: the
/// shortest digits that read back as the same bits, positional from `0.0001` up to `1e16`
/// (always with a fraction, so `2.0`), and otherwise scientific with a signed exponent of at
/// least two digits (`1e-07`, `1.5e+16`). Halfway cases round to even, as Python does.
fn python_float(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let magnitude = value.abs();
    let shortest = format!("{magnitude:e}");
    let places = shortest.split_once('e')?.0.len().saturating_sub(2);
    let rounded = format!("{magnitude:.places$e}");
    let scientific = if rounded.parse() == Ok(magnitude) {
        rounded
    } else {
        shortest
    };
    let (mantissa, exponent) = scientific.split_once('e')?;
    let exponent: i32 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if value.is_sign_negative() {
        out.push('-');
    }
    if (-4..16).contains(&exponent) {
        if let Ok(whole) = usize::try_from(exponent) {
            let split = whole.saturating_add(1);
            for index in 0..split {
                out.push(digits.chars().nth(index).unwrap_or('0'));
            }
            out.push('.');
            match digits.get(split..) {
                Some(rest) if !rest.is_empty() => out.push_str(rest),
                _ => out.push('0'),
            }
        } else {
            out.push_str("0.");
            for _ in 1..exponent.unsigned_abs() {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        out.push_str(digits.get(..1)?);
        if let Some(rest) = digits.get(1..).filter(|rest| !rest.is_empty()) {
            out.push('.');
            out.push_str(rest);
        }
        out.push_str(&format!(
            "e{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.unsigned_abs()
        ));
    }
    Some(out)
}

impl SpanEncoding {
    /// `None` for anything that isn't exactly the provisional shape.
    pub fn from_json(input: &[u8]) -> Option<Self> {
        let json: Json = serde_json::from_slice(input).ok()?;
        let object = json.as_object()?;
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        if keys
            != [
                "definition_id",
                "fields",
                "kind",
                "output_id",
                "span_kind",
                "span_name",
                "static",
                "version",
            ]
        {
            return None;
        }
        if object.get("version")?.as_u64()? != 1 || object.get("kind")?.as_str()? != "span" {
            return None;
        }
        let text = |key: &str| {
            object
                .get(key)?
                .as_str()
                .filter(|v| !v.is_empty() && v.len() <= 4096)
                .map(str::to_owned)
        };
        let fields = object
            .get("fields")?
            .as_array()?
            .iter()
            .map(|field| {
                let field = field.as_object()?;
                if field.len() != 2 {
                    return None;
                }
                let name = field.get("name")?.as_str()?;
                if name.is_empty() || !bounded(name) {
                    return None;
                }
                Some((name.to_owned(), value_type(field.get("type")?.as_str()?)?))
            })
            .collect::<Option<Vec<_>>>()?;
        let statics = object
            .get("static")?
            .as_array()?
            .iter()
            .map(|item| {
                let item = item.as_object()?;
                if item.len() != 3 {
                    return None;
                }
                let name = item
                    .get("name")?
                    .as_str()
                    .filter(|name| !name.is_empty() && bounded(name))?;
                let kind = value_type(item.get("type")?.as_str()?)?;
                let value = item.get("value")?;
                let typed = match kind {
                    ValueType::Int => value.is_i64(),
                    ValueType::Float => value.is_f64(),
                    ValueType::Bool => value.is_boolean(),
                    ValueType::String => value.as_str().is_some_and(bounded),
                };
                typed.then(|| (name.to_owned(), kind, value.clone()))
            })
            .collect::<Option<Vec<_>>>()?;
        let kind = match object.get("span_kind")? {
            Json::Null => None,
            Json::String(text) => Some(SpanKind::parse(text)?),
            _ => return None,
        };
        let name = match object.get("span_name")? {
            Json::Null => Name::None,
            Json::Object(rule) if rule.len() == 1 => {
                if let Some(literal) = rule.get("literal") {
                    Name::Literal(
                        literal
                            .as_str()
                            .filter(|v| !v.is_empty() && bounded(v))?
                            .to_owned(),
                    )
                } else {
                    // The one name a captured span name is carried under.
                    let field = rule.get("field")?.as_str()?;
                    if field != NAME_FIELD {
                        return None;
                    }
                    let index = fields.iter().position(|(name, _)| name == field)?;
                    if fields.get(index)?.1 != ValueType::String {
                        return None;
                    }
                    Name::Field(index)
                }
            }
            _ => return None,
        };
        // The shared definitions' bounds, so the codec's own span definition takes every output
        // this one does: at most 128 attributes, no key, string value or literal name over
        // 4,096 characters.
        if fields.len().saturating_add(statics.len()) > MAX_ATTRIBUTES {
            return None;
        }
        // A creator has a kind and names itself with a literal; an update has no kind, and no
        // name, a literal one or a captured one.
        if kind.is_some() && !matches!(name, Name::Literal(_)) {
            return None;
        }
        // `struct.span.name` is the captured name and nothing else.
        let carriers = fields
            .iter()
            .filter(|(field, _)| field == NAME_FIELD)
            .count();
        if carriers != usize::from(matches!(name, Name::Field(_))) {
            return None;
        }
        // The canonical text, whatever spacing it travelled in, as the server writes it.
        let mut canonical = String::new();
        write_canonical(&json, &mut canonical)?;
        let canonical = canonical.into_bytes();
        Some(Self {
            id: Sha256::digest(&canonical).into(),
            canonical,
            definition_id: text("definition_id")?,
            output_id: text("output_id")?,
            kind,
            name,
            fields,
            statics,
        })
    }

    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    pub fn encoding_id(&self) -> [u8; 32] {
        self.id
    }

    pub fn encoding_id_hex(&self) -> String {
        self.id.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn definition_id(&self) -> &str {
        &self.definition_id
    }

    pub fn output_id(&self) -> &str {
        &self.output_id
    }

    pub fn span_kind(&self) -> Option<SpanKind> {
        self.kind
    }

    pub fn span_name(&self) -> SpanName<'_> {
        match &self.name {
            Name::Literal(text) => SpanName::Literal(text),
            Name::Field(index) => SpanName::Field(*index),
            Name::None => SpanName::None,
        }
    }

    pub fn fields(&self) -> &[(String, ValueType)] {
        &self.fields
    }

    /// The static attributes the encoding carries: name, type and value.
    pub fn statics(&self) -> &[(String, ValueType, Json)] {
        &self.statics
    }

    /// The entry signature: the fields' types.
    pub fn signature(&self) -> Vec<ValueType> {
        self.fields.iter().map(|(_, kind)| *kind).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATOR: &str = r#"{"definition_id":"def","fields":[{"name":"job.id","type":"string"}],"kind":"span","output_id":"out_span","span_kind":"consumer","span_name":{"literal":"job.run"},"static":[{"name":"region","type":"string","value":"us"}],"version":1}"#;
    const UPDATE: &str = r#"{"definition_id":"def","fields":[{"name":"struct.span.name","type":"string"},{"name":"retries","type":"int"}],"kind":"span","output_id":"out_update","span_kind":null,"span_name":{"field":"struct.span.name"},"static":[],"version":1}"#;

    #[test]
    fn the_agreed_examples_read() {
        let creator = SpanEncoding::from_json(CREATOR.as_bytes());
        assert_eq!(
            creator.as_ref().and_then(SpanEncoding::span_kind),
            Some(SpanKind::Consumer)
        );
        assert_eq!(
            creator.as_ref().map(SpanEncoding::span_name),
            Some(SpanName::Literal("job.run"))
        );
        let update = SpanEncoding::from_json(UPDATE.as_bytes());
        assert_eq!(
            update.as_ref().map(SpanEncoding::span_name),
            Some(SpanName::Field(0))
        );
        assert_eq!(
            update.map(|u| u.signature()),
            Some(vec![ValueType::String, ValueType::Int])
        );
    }

    #[test]
    fn an_encoding_past_the_shared_definition_bounds_is_refused() {
        let creator = |statics: usize, name: &str, value: &str| {
            let items: Vec<String> = (0..statics)
                .map(|i| format!(r#"{{"name":"s{i}","type":"string","value":"{value}"}}"#))
                .collect();
            format!(
                r#"{{"definition_id":"def","fields":[],"kind":"span","output_id":"out","span_kind":"internal","span_name":{{"literal":"{name}"}},"static":[{}],"version":1}}"#,
                items.join(",")
            )
        };
        let ok = |text: String| SpanEncoding::from_json(text.as_bytes()).is_some();
        let at_bound = "x".repeat(MAX_STRING_CHARS);
        let past_bound = "x".repeat(MAX_STRING_CHARS + 1);
        assert!(ok(creator(MAX_ATTRIBUTES, &at_bound, &at_bound)));
        assert!(!ok(creator(MAX_ATTRIBUTES + 1, "run", "v")));
        assert!(!ok(creator(1, &past_bound, "v")));
        assert!(!ok(creator(1, "run", &past_bound)));
    }

    #[test]
    fn floats_are_canonical_as_python_writes_them() {
        // Each text is what Python's canonical `json.dumps` writes for the value.
        for (value, expected) in [
            (1e-7, "1e-07"),
            (0.125, "0.125"),
            (2.0, "2.0"),
            (1e16, "1e+16"),
            (0.00001, "1e-05"),
            (123456.789, "123456.789"),
        ] {
            assert_eq!(python_float(value).as_deref(), Some(expected));
        }
        // A static `latency = 1e-7`: the ID is the hash of Python's text, whatever spacing or
        // exponent spelling the input used.
        let canonical = r#"{"definition_id":"def","fields":[],"kind":"span","output_id":"out","span_kind":"internal","span_name":{"literal":"job.run"},"static":[{"name":"latency","type":"float","value":1e-07}],"version":1}"#;
        let spaced = canonical.replace(",", ", ").replace("1e-07", "1e-7");
        let encoding = SpanEncoding::from_json(spaced.as_bytes());
        assert_eq!(
            encoding.as_ref().map(SpanEncoding::canonical_bytes),
            Some(canonical.as_bytes())
        );
        assert_eq!(
            encoding.map(|e| e.encoding_id()),
            Some(<[u8; 32]>::from(Sha256::digest(canonical.as_bytes())))
        );
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in [
            // A creator without a literal name.
            CREATOR.replace(r#"{"literal":"job.run"}"#, "null"),
            // An update with a kind.
            UPDATE.replace(r#""span_kind":null"#, r#""span_kind":"internal""#),
            // A name field under any other name.
            UPDATE.replace("struct.span.name", "label"),
            // The carrier as an attribute, with no captured name.
            UPDATE.replace(r#"{"field":"struct.span.name"}"#, "null"),
            // An extra key.
            UPDATE.replace(r#""version":1"#, r#""version":1,"extra":0"#),
            UPDATE.replace(r#""kind":"span""#, r#""kind":"event""#),
        ] {
            assert!(SpanEncoding::from_json(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}
