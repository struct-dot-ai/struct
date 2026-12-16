//! The webhook body's JSON, written byte for byte as receivers have always received it.
//!
//! A receiver checks the signature over the exact bytes, and some re-serialize the body to compare,
//! so the form is fixed: keys sorted by code point at every level, `", "` between items and `": "`
//! after a key, non-ASCII characters written as UTF-8 rather than escaped, and only `"`, `\` and
//! the control characters below U+0020 escaped (`\n`, `\r`, `\t`, `\b`, `\f`, else `\u00XX`).

use std::collections::BTreeMap;

/// A JSON value of the webhook body. Objects are [`BTreeMap`]s, so their keys are always sorted:
/// UTF-8 byte order is code point order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Text(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    pub(crate) fn text(value: impl Into<String>) -> Json {
        Json::Text(value.into())
    }

    /// The value written out.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = String::new();
        self.write(&mut out);
        out.into_bytes()
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Text(text) => write_text(text, out),
            Json::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_text(key, out);
                    out.push_str(": ");
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_text(text: &str, out: &mut String) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_sorted_keys_with_spaced_separators() {
        let mut inner = BTreeMap::new();
        inner.insert("b".to_string(), Json::text("2"));
        inner.insert("a".to_string(), Json::text("1"));
        let mut outer = BTreeMap::new();
        outer.insert(
            "z".to_string(),
            Json::Array(vec![Json::Object(inner), Json::text("x")]),
        );
        outer.insert("é".to_string(), Json::Object(BTreeMap::new()));
        outer.insert("A".to_string(), Json::Array(Vec::new()));
        assert_eq!(
            String::from_utf8(Json::Object(outer).to_bytes()).unwrap(),
            r#"{"A": [], "z": [{"a": "1", "b": "2"}, "x"], "é": {}}"#
        );
    }

    #[test]
    fn escapes_only_quotes_backslashes_and_control_characters() {
        let text = "q\" b\\ n\n r\r t\t b\u{8} f\u{c} nul\u{0} us\u{1f} del\u{7f} ü 🚨 \u{2028}";
        assert_eq!(
            String::from_utf8(Json::text(text).to_bytes()).unwrap(),
            "\"q\\\" b\\\\ n\\n r\\r t\\t b\\b f\\f nul\\u0000 us\\u001f del\u{7f} ü 🚨 \u{2028}\""
        );
    }
}
