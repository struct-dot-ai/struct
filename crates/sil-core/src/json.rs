//! A strict JSON parser. It's written by hand because SIL needs what general JSON libraries hide:
//! repeated keys, whether a number was written as an integer, and which limit a number broke.

use crate::diagnostics::{excerpt, Code, Diagnostic, Position};

/// The largest input [`parse`] accepts, checked before any of it is read. It matches the 1 MiB
/// ceiling on a framed configuration record. Use [`crate::check_document`] for a whole document,
/// which can be far larger.
///
/// Parsing peaks at about 35 MiB of process memory at this size, measured on the worst shape found:
/// arrays of integers, whose capacity doubles as they grow.
pub const MAX_PARSE_BYTES: usize = 1024 * 1024;

/// The deepest nesting of arrays and objects accepted, checked before descending. It's the JSON
/// depth limit in the SIL specification, and it's fixed because it also bounds recursion on parsed
/// values here and in `schema.rs`, which a caller's process couldn't survive overflowing.
pub const MAX_DEPTH: usize = 64;

/// A parsed JSON value. Numbers keep the type they were written in, so `1` is an [`Value::Int`],
/// and `1.0`, `1e0` and `-0.0` are each a [`Value::Float`].
///
/// [`parse`] keeps values within [`MAX_DEPTH`]. An array nested far deeper by hand can overflow the
/// stack when it's cloned, compared, written or dropped, so build values by parsing.
#[derive(Debug, Clone)]
pub enum Value {
    /// `null`
    Null,
    /// `true` or `false`
    Bool(bool),
    /// A number with no fraction or exponent. `-0` is the integer `0`.
    Int(i64),
    /// A number with a fraction or exponent. Always finite.
    Float(f64),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Value>),
    /// An object.
    Object(Object),
}

/// Two values are equal only if they have the same type, and floats only if they have the same
/// bits: `1` differs from `1.0`, and `0.0` differs from `-0.0`, matching their SIL identities.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(left), Value::Bool(right)) => left == right,
            (Value::Int(left), Value::Int(right)) => left == right,
            (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
            (Value::String(left), Value::String(right)) => left == right,
            (Value::Array(left), Value::Array(right)) => left == right,
            (Value::Object(left), Value::Object(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl Value {
    /// The JSON type's name, for messages.
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "a boolean",
            Value::Int(_) => "an integer",
            Value::Float(_) => "a float",
            Value::String(_) => "a string",
            Value::Array(_) => "an array",
            Value::Object(_) => "an object",
        }
    }

    /// Write this value as compact JSON. Parsing the result gives back an equal value, because a
    /// float is always written with a fraction or exponent, and an integer never is.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Value::Int(value) => out.push_str(&value.to_string()),
            // Rust's debug form is the shortest text that reads back as the same bits.
            Value::Float(value) => out.push_str(&format!("{value:?}")),
            Value::String(text) => write_json_string(text, out),
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Value::Object(object) => {
                out.push('{');
                for (index, (key, value)) in object.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_json_string(key, out);
                    out.push(':');
                    value.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control < ' ' => out.push_str(&format!("\\u{:04x}", control as u32)),
            other => out.push(other),
        }
    }
    out.push('"');
}

/// A JSON object with unique keys, in sorted order (the order SIL's normalized form uses).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Object {
    entries: Vec<(String, Value)>,
}

impl Object {
    /// The value for a key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(key))
            .ok()
            .and_then(|index| self.entries.get(index))
            .map(|(_, value)| value)
    }

    /// The entries, sorted by key.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The value for a key, to change it in place.
    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        let index = self
            .entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(key))
            .ok()?;
        self.entries.get_mut(index).map(|(_, value)| value)
    }

    /// Set a key, keeping the entries sorted and the keys unique.
    pub(crate) fn insert(&mut self, key: &str, value: Value) {
        match self
            .entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(key))
        {
            Ok(index) => self.entries[index].1 = value,
            Err(index) => self.entries.insert(index, (key.to_owned(), value)),
        }
    }
}

/// Parse one strict JSON value into a tree: UTF-8 with no byte order mark, and no comments, trailing
/// commas or other extensions. Returns one problem, and not necessarily the first in the input,
/// because repeated keys are only checked once their object closes.
pub fn parse(input: &[u8]) -> Result<Value, Diagnostic> {
    if input.len() > MAX_PARSE_BYTES {
        return Err(Diagnostic {
            code: Code::DocumentTooLarge,
            message: format!(
                "the input is {} bytes, over the limit of {MAX_PARSE_BYTES}",
                input.len()
            ),
            path: None,
            position: None,
        });
    }
    let text = decode(input)?;
    let mut parser = Parser::new(text, input);
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.position != input.len() {
        return Err(parser.syntax_error("unexpected data after the end of the document"));
    }
    Ok(value)
}

pub(crate) fn decode(input: &[u8]) -> Result<&str, Diagnostic> {
    std::str::from_utf8(input).map_err(|error| Diagnostic {
        code: Code::InvalidJson,
        message: "the document isn't valid UTF-8".to_owned(),
        path: None,
        position: Some(Position::at(input, error.valid_up_to())),
    })
}

pub(crate) struct Parser<'a> {
    text: &'a str,
    /// The bytes this parser may read. A caller can narrow this to bound a read.
    pub(crate) bytes: &'a [u8],
    pub(crate) position: usize,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(text: &'a str, bytes: &'a [u8]) -> Self {
        Parser {
            text,
            bytes,
            position: 0,
        }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn rest(&self) -> &[u8] {
        self.bytes.get(self.position..).unwrap_or_default()
    }

    pub(crate) fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn error_at(&self, code: Code, offset: usize, message: String) -> Diagnostic {
        Diagnostic {
            code,
            message,
            path: None,
            position: Some(Position::at(self.bytes, offset)),
        }
    }

    pub(crate) fn syntax_error(&self, message: &str) -> Diagnostic {
        self.error_at(Code::InvalidJson, self.position, message.to_owned())
    }

    fn enter(&self, depth: usize) -> Result<(), Diagnostic> {
        if depth >= MAX_DEPTH {
            return Err(self.error_at(
                Code::NestingTooDeep,
                self.position,
                format!("arrays and objects nest deeper than the limit of {MAX_DEPTH}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn value(&mut self, depth: usize) -> Result<Value, Diagnostic> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => self.string().map(Value::String),
            Some(b't') => self.keyword("true", Value::Bool(true)),
            Some(b'f') => self.keyword("false", Value::Bool(false)),
            Some(b'n') => self.keyword("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b'N') if self.rest().starts_with(b"NaN") => Err(self.not_a_number("NaN")),
            Some(b'I') if self.rest().starts_with(b"Infinity") => {
                Err(self.not_a_number("Infinity"))
            }
            Some(_) => Err(self.syntax_error("expected a JSON value")),
            None => Err(self.syntax_error("the document ended where a value was expected")),
        }
    }

    fn not_a_number(&self, token: &str) -> Diagnostic {
        self.error_at(
            Code::NonJsonNumber,
            self.position,
            format!("{token} isn't a JSON number"),
        )
    }

    fn keyword(&mut self, word: &str, value: Value) -> Result<Value, Diagnostic> {
        if self.rest().starts_with(word.as_bytes()) {
            self.position += word.len();
            Ok(value)
        } else {
            Err(self.syntax_error("expected a JSON value"))
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.position;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.position += 1;
        }
        self.position - start
    }

    fn number(&mut self) -> Result<Value, Diagnostic> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
            if self.rest().starts_with(b"Infinity") {
                self.position = start;
                return Err(self.not_a_number("-Infinity"));
            }
        }
        match self.peek() {
            Some(b'0') => self.position += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(self.syntax_error("expected a digit in a number")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.position += 1;
            if self.digits() == 0 {
                return Err(self.syntax_error("expected a digit after the decimal point"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if self.digits() == 0 {
                return Err(self.syntax_error("expected a digit in the exponent"));
            }
        }
        let token = self.text.get(start..self.position).unwrap_or_default();
        if is_float {
            match token.parse::<f64>() {
                Ok(number) if number.is_finite() => Ok(Value::Float(number)),
                _ => Err(self.error_at(
                    Code::NonJsonNumber,
                    start,
                    "the number is too large for a double".to_owned(),
                )),
            }
        } else {
            token.parse::<i64>().map(Value::Int).map_err(|_| {
                self.error_at(
                    Code::NonJsonNumber,
                    start,
                    "the integer doesn't fit in signed 64 bits".to_owned(),
                )
            })
        }
    }

    fn hex4(&mut self) -> Result<u32, Diagnostic> {
        let digits = self.rest().get(..4).unwrap_or_default();
        let mut code = 0;
        for digit in digits {
            match char::from(*digit).to_digit(16) {
                Some(value) => code = code * 16 + value,
                None => return Err(self.syntax_error("expected four hex digits after \\u")),
            }
        }
        if digits.len() != 4 {
            return Err(self.syntax_error("expected four hex digits after \\u"));
        }
        self.position += 4;
        Ok(code)
    }

    /// Read the rest of a `\uXXXX` escape, joining a surrogate pair. A lone surrogate is refused,
    /// because it has no UTF-8 form.
    fn unicode_escape(&mut self, escape_start: usize) -> Result<char, Diagnostic> {
        let first = self.hex4()?;
        let code = match first {
            0xD800..=0xDBFF => {
                if !self.rest().starts_with(b"\\u") {
                    return Err(self.lone_surrogate(escape_start));
                }
                self.position += 2;
                let second = self.hex4()?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    return Err(self.lone_surrogate(escape_start));
                }
                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
            }
            _ => first,
        };
        char::from_u32(code).ok_or_else(|| self.lone_surrogate(escape_start))
    }

    fn lone_surrogate(&self, offset: usize) -> Diagnostic {
        self.error_at(
            Code::InvalidJson,
            offset,
            "the string has a lone surrogate escape, which isn't valid Unicode".to_owned(),
        )
    }

    pub(crate) fn string(&mut self) -> Result<String, Diagnostic> {
        self.position += 1;
        let mut out = String::new();
        loop {
            let start = self.position;
            while matches!(self.peek(), Some(byte) if byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.position += 1;
            }
            // Every stop is on an ASCII byte, so this slice is on character boundaries.
            out.push_str(self.text.get(start..self.position).unwrap_or_default());
            match self.peek() {
                Some(b'"') => {
                    self.position += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    let escape_start = self.position;
                    self.position += 1;
                    let escaped = self.peek();
                    self.position += 1;
                    out.push(match escaped {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => self.unicode_escape(escape_start)?,
                        _ => {
                            self.position = escape_start;
                            return Err(self.syntax_error("invalid escape in a string"));
                        }
                    });
                }
                Some(_) => {
                    return Err(self.syntax_error("control characters must be escaped in a string"))
                }
                None => return Err(self.syntax_error("the document ended inside a string")),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, Diagnostic> {
        self.enter(depth)?;
        self.position += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    items.shrink_to_fit();
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.syntax_error("expected , or ] in an array")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, Diagnostic> {
        self.enter(depth)?;
        self.position += 1;
        let mut entries = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            return Ok(Value::Object(Object::default()));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.syntax_error("expected a string key in an object"));
            }
            let key_offset = self.position;
            let key = self.string()?;
            self.skip_whitespace();
            if self.peek() != Some(b':') {
                return Err(self.syntax_error("expected : after an object key"));
            }
            self.position += 1;
            entries.push((key, key_offset, self.value(depth + 1)?));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    return self.finish_object(entries);
                }
                _ => return Err(self.syntax_error("expected , or } in an object")),
            }
        }
    }

    /// Sort an object's entries and refuse repeated keys. Keys compare after decoding, so `"a"`
    /// and `"\u0061"` are the same key.
    pub(crate) fn finish_object(
        &self,
        mut entries: Vec<(String, usize, Value)>,
    ) -> Result<Value, Diagnostic> {
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        if let Some(pair) = entries.windows(2).find(|pair| pair[0].0 == pair[1].0) {
            return Err(self.error_at(
                Code::DuplicateKey,
                pair[1].1,
                format!("the key \"{}\" is repeated", excerpt(&pair[1].0)),
            ));
        }
        let mut entries: Vec<_> = entries
            .into_iter()
            .map(|(key, _, value)| (key, value))
            .collect();
        entries.shrink_to_fit();
        Ok(Value::Object(Object { entries }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Value {
        parse(text.as_bytes()).expect(text)
    }

    fn refusal(text: &str) -> Code {
        parse(text.as_bytes()).expect_err(text).code
    }

    #[test]
    fn written_json_reads_back_as_the_same_value() {
        let text =
            r#"{"a\"\\\n\r\t\u0001é":[null,true,false,0,-5,1.0,-0.0,1e300,1e-7,"x"],"b":{}}"#;
        let original = value(text);
        assert_eq!(value(&original.to_json()), original);
        assert_eq!(value("[1.0,1]").to_json(), "[1.0,1]");
    }

    #[test]
    fn insert_keeps_keys_sorted_and_unique() {
        let Value::Object(mut object) = value(r#"{"b":1,"d":2}"#) else {
            panic!("an object");
        };
        object.insert("c", Value::Int(3));
        object.insert("a", Value::Int(4));
        object.insert("d", Value::Int(5));
        assert_eq!(
            Value::Object(object).to_json(),
            r#"{"a":4,"b":1,"c":3,"d":5}"#
        );
    }

    #[test]
    fn keeps_numeric_types_as_written() {
        assert_eq!(value("1"), Value::Int(1));
        assert_eq!(value("1.0"), Value::Float(1.0));
        assert_eq!(value("1e0"), Value::Float(1.0));
        assert_eq!(value("1E+2"), Value::Float(100.0));
        assert_ne!(value("1"), value("1.0"));
        assert_ne!(value("0.0"), value("-0.0"));
        assert_eq!(value("-0"), Value::Int(0));
        let Value::Float(negative_zero) = value("-0.0") else {
            panic!("-0.0 is a float");
        };
        assert!(negative_zero.is_sign_negative());
    }

    #[test]
    fn integers_must_fit_in_signed_64_bits() {
        assert_eq!(value("9223372036854775807"), Value::Int(i64::MAX));
        assert_eq!(value("-9223372036854775808"), Value::Int(i64::MIN));
        assert_eq!(refusal("9223372036854775808"), Code::NonJsonNumber);
        assert_eq!(refusal("-9223372036854775809"), Code::NonJsonNumber);
    }

    #[test]
    fn floats_must_fit_in_a_double() {
        assert_eq!(value("1.7976931348623157e308"), Value::Float(f64::MAX));
        assert_eq!(refusal("1e400"), Code::NonJsonNumber);
        assert_eq!(refusal("-1e400"), Code::NonJsonNumber);
        assert_eq!(refusal("1.8e308"), Code::NonJsonNumber);
        // Too small rounds to zero, as it does in every double parser. Only too large is refused.
        assert_eq!(value("1e-400"), Value::Float(0.0));
    }

    #[test]
    fn refuses_non_json_number_words() {
        for text in [
            "NaN",
            "Infinity",
            "-Infinity",
            "[1,NaN]",
            "{\"x\":-Infinity}",
        ] {
            assert_eq!(refusal(text), Code::NonJsonNumber, "{text}");
        }
    }

    #[test]
    fn refuses_malformed_numbers_as_invalid_json() {
        for text in [
            "+1", ".5", "1.", "01", "-", "1e", "1e+", "0x10", "nan", "-foo",
        ] {
            assert_eq!(refusal(text), Code::InvalidJson, "{text}");
        }
    }

    #[test]
    fn refuses_duplicate_keys_including_escaped_spellings() {
        assert_eq!(refusal(r#"{"a":1,"a":2}"#), Code::DuplicateKey);
        assert_eq!(refusal(r#"{"a":1,"\u0061":2}"#), Code::DuplicateKey);
        assert_eq!(refusal(r#"{"x":{"a":1,"b":2,"a":3}}"#), Code::DuplicateKey);
        assert_eq!(value(r#"[{"a":1},{"a":1}]"#), value(r#"[{"a":1},{"a":1}]"#));
    }

    #[test]
    fn a_duplicate_key_points_at_the_repeat() {
        let error = parse(b"{\n  \"a\": 1,\n  \"a\": 2\n}").unwrap_err();
        let position = error.position.unwrap();
        assert_eq!((position.line, position.column), (3, 3));
        assert!(error.message.contains("\"a\""), "{}", error.message);
    }

    #[test]
    fn refuses_syntax_json_doesnt_allow() {
        let cases = [
            "",
            "   ",
            "{",
            "[",
            "[1,]",
            "{\"a\":1,}",
            "{a:1}",
            "{'a':1}",
            "// comment\n1",
            "/* comment */1",
            "1 // comment",
            "1 2",
            "tru",
            "True",
            "\"unterminated",
            "\"bad \\x escape\"",
            "\"short \\u12\"",
            "\"sign \\u+123\"",
            "\"raw \n newline\"",
            "\"raw \u{1} control\"",
            "\u{feff}1",
            "\u{a0}1",
        ];
        for text in cases {
            assert_eq!(refusal(text), Code::InvalidJson, "{text:?}");
        }
    }

    #[test]
    fn refuses_invalid_utf8_with_its_position() {
        let error = parse(b"{\n \"a\xff\":1}").unwrap_err();
        assert_eq!(error.code, Code::InvalidJson);
        let position = error.position.unwrap();
        assert_eq!((position.line, position.column), (2, 4));
    }

    #[test]
    fn decodes_escapes() {
        assert_eq!(
            value(r#""\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00""#),
            Value::String("\"\\/\u{8}\u{c}\n\r\té😀".to_owned())
        );
        assert_eq!(value(r#""\u0000""#), Value::String("\0".to_owned()));
    }

    #[test]
    fn refuses_lone_surrogates() {
        for text in [
            r#""\ud83d""#,
            r#""\ud83dx""#,
            r#""\ud83d\u0041""#,
            r#""\ud83d\ue000""#,
            r#""\ud83d\udbff""#,
            r#""\ude00""#,
        ] {
            assert_eq!(refusal(text), Code::InvalidJson, "{text}");
        }
    }

    #[test]
    fn objects_read_by_key_and_iterate_sorted() {
        let Value::Object(object) = value(r#"{"b":1,"a":2,"é":3}"#) else {
            panic!("an object");
        };
        assert_eq!(object.get("a"), Some(&Value::Int(2)));
        assert_eq!(object.get("missing"), None);
        assert_eq!(object.len(), 3);
        let keys: Vec<_> = object.iter().map(|(key, _)| key).collect();
        assert_eq!(keys, ["a", "b", "é"]);
    }

    #[test]
    fn enforces_the_depth_limit_before_descending() {
        let nested = |levels: usize| "[".repeat(levels) + &"]".repeat(levels);
        assert!(parse(nested(MAX_DEPTH).as_bytes()).is_ok());
        assert_eq!(refusal(&nested(MAX_DEPTH + 1)), Code::NestingTooDeep);
        // An unclosed run fails on depth too, so a long one can't recurse or allocate further.
        assert_eq!(refusal(&"[".repeat(500_000)), Code::NestingTooDeep);
        assert_eq!(refusal(&"{\"a\":".repeat(100_000)), Code::NestingTooDeep);
    }

    #[test]
    fn enforces_the_size_limit_before_reading() {
        let mut at_limit = vec![b' '; MAX_PARSE_BYTES];
        at_limit[0] = b'1';
        assert_eq!(parse(&at_limit), Ok(Value::Int(1)));
        // An invalid byte past the limit proves nothing was read first.
        at_limit.push(0xff);
        assert_eq!(parse(&at_limit).unwrap_err().code, Code::DocumentTooLarge);
    }

    #[test]
    fn a_huge_key_gives_a_short_diagnostic() {
        let key = "k".repeat(100_000);
        let error = parse(format!(r#"{{"{key}":1,"{key}":2}}"#).as_bytes()).unwrap_err();
        assert_eq!(error.code, Code::DuplicateKey);
        assert!(error.message.len() < 200, "{}", error.message.len());
    }

    #[test]
    fn reports_where_a_non_json_number_is() {
        let error = parse(b"[1,\n -Infinity]").unwrap_err();
        assert_eq!(error.code, Code::NonJsonNumber);
        let position = error.position.unwrap();
        assert_eq!((position.line, position.column), (2, 2));
        let error = parse(b"[12345678901234567890]").unwrap_err();
        assert_eq!(error.position.unwrap().column, 2);
    }

    #[test]
    fn hex_digits_can_be_either_case() {
        assert_eq!(value(r#""\uD83D\uDE00""#), value(r#""\ud83d\ude00""#));
        assert_eq!(value(r#""\u00E9""#), Value::String("é".to_owned()));
    }

    #[test]
    fn only_json_whitespace_counts() {
        assert_eq!(value(" \t\r\n1 \t\r\n"), Value::Int(1));
        for text in ["\u{c}1", "\u{b}1", "\u{85}1", "1\u{c}"] {
            assert_eq!(refusal(text), Code::InvalidJson, "{text:?}");
        }
    }

    #[test]
    fn only_control_characters_below_space_must_be_escaped() {
        assert_eq!(
            value("\"a\u{7f}\u{80}b\""),
            Value::String("a\u{7f}\u{80}b".to_owned())
        );
    }
}
