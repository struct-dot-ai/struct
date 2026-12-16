//! The small strict JSON reader and writer the encoding definition needs.
//!
//! The encoding ID is a hash of canonical JSON that the server computes in Python
//! (`json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)`), so numbers are
//! parsed exactly as written and floats are written the way Python's `repr` writes them. A
//! general-purpose JSON library guarantees neither.

/// A parsed value. Integers and floats stay apart, as written.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    /// Keys are unique; a repeat is refused while parsing.
    Object(Vec<(String, Json)>),
}

const MAX_DEPTH: usize = 8;

/// Parse one strict JSON document: no repeated keys, no NaN or infinity, integers within signed
/// 64 bits, floats finite, nothing after the value.
pub(crate) fn parse(input: &[u8]) -> Option<Json> {
    let mut parser = Parser {
        text: std::str::from_utf8(input).ok()?,
        pos: 0,
    };
    let value = parser.value(0)?;
    parser.space();
    (parser.pos == parser.text.len()).then_some(value)
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos = self.pos.checked_add(1)?;
        Some(byte)
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos = self.pos.saturating_add(1);
        }
    }

    fn eat(&mut self, literal: &str) -> Option<()> {
        let end = self.pos.checked_add(literal.len())?;
        (self.text.get(self.pos..end)? == literal).then(|| self.pos = end)
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.space();
        match self.peek()? {
            b'n' => self.eat("null").map(|()| Json::Null),
            b't' => self.eat("true").map(|()| Json::Bool(true)),
            b'f' => self.eat("false").map(|()| Json::Bool(false)),
            b'"' => self.string().map(Json::Str),
            b'[' => {
                self.bump();
                let mut items = Vec::new();
                self.space();
                if self.peek()? == b']' {
                    self.bump();
                    return Some(Json::Array(items));
                }
                loop {
                    items.push(self.value(depth.saturating_add(1))?);
                    self.space();
                    match self.bump()? {
                        b',' => {}
                        b']' => return Some(Json::Array(items)),
                        _ => return None,
                    }
                }
            }
            b'{' => {
                self.bump();
                let mut pairs: Vec<(String, Json)> = Vec::new();
                self.space();
                if self.peek()? == b'}' {
                    self.bump();
                    return Some(Json::Object(pairs));
                }
                loop {
                    self.space();
                    let key = self.string()?;
                    if pairs.iter().any(|(seen, _)| *seen == key) {
                        return None;
                    }
                    self.space();
                    if self.bump()? != b':' {
                        return None;
                    }
                    pairs.push((key, self.value(depth.saturating_add(1))?));
                    self.space();
                    match self.bump()? {
                        b',' => {}
                        b'}' => return Some(Json::Object(pairs)),
                        _ => return None,
                    }
                }
            }
            _ => self.number(),
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.bump()? != b'"' {
            return None;
        }
        let mut out = String::new();
        loop {
            let start = self.pos;
            while !matches!(self.peek()?, b'"' | b'\\' | 0..=0x1f) {
                self.pos = self.pos.checked_add(1)?;
            }
            out.push_str(self.text.get(start..self.pos)?);
            match self.bump()? {
                b'"' => return Some(out),
                b'\\' => out.push(match self.bump()? {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => self.unicode_escape()?,
                    _ => return None,
                }),
                // A raw control character.
                _ => return None,
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let end = self.pos.checked_add(4)?;
        let digits = self.text.get(self.pos..end)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.pos = end;
        u32::from_str_radix(digits, 16).ok()
    }

    /// The character after `\u`, joining a surrogate pair. A lone surrogate has no UTF-8 form.
    fn unicode_escape(&mut self) -> Option<char> {
        let high = self.hex4()?;
        if !(0xd800..0xdc00).contains(&high) {
            return char::from_u32(high);
        }
        self.eat("\\u")?;
        let low = self.hex4()?;
        if !(0xdc00..0xe000).contains(&low) {
            return None;
        }
        let joined = (high.checked_sub(0xd800)? << 10)
            .checked_add(low.checked_sub(0xdc00)?)?
            .checked_add(0x1_0000)?;
        char::from_u32(joined)
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos = self.pos.saturating_add(1);
        }
        self.pos.saturating_sub(start)
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.bump();
        }
        let leading_zero = self.peek() == Some(b'0');
        let whole = self.digits();
        if whole == 0 || (leading_zero && whole > 1) {
            return None;
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            self.bump();
            float = true;
            if self.digits() == 0 {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.bump();
            float = true;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.bump();
            }
            if self.digits() == 0 {
                return None;
            }
        }
        let text = self.text.get(start..self.pos)?;
        if float {
            let value: f64 = text.parse().ok()?;
            value.is_finite().then_some(Json::Float(value))
        } else {
            // `-0` is the integer 0, as it is for the SIL compiler.
            text.parse().ok().map(Json::Int)
        }
    }
}

/// Write a JSON string the way both Python's `json.dumps(ensure_ascii=False)` and `serde_json`
/// do: short escapes for the seven they share, `\u00xx` for other control characters, and
/// everything else, including non-ASCII, as it is.
pub(crate) fn write_string(text: &str, out: &mut impl Text) {
    out.text("\"");
    for character in text.chars() {
        match character {
            '"' => out.text("\\\""),
            '\\' => out.text("\\\\"),
            '\n' => out.text("\\n"),
            '\r' => out.text("\\r"),
            '\t' => out.text("\\t"),
            '\u{8}' => out.text("\\b"),
            '\u{c}' => out.text("\\f"),
            control if control < ' ' => {
                // `\u00xx`, lowercase, without building a string for it.
                let code = u32::from(control);
                out.text("\\u00");
                for nibble in [code >> 4, code & 0x0f] {
                    let digit = char::from_digit(nibble, 16).unwrap_or('0');
                    out.text(digit.encode_utf8(&mut [0; 4]));
                }
            }
            other => out.text(other.encode_utf8(&mut [0; 4])),
        }
    }
    out.text("\"");
}

/// Where JSON text goes: a string, a count of its bytes, or the OTLP request being written.
/// Text whose size matters is measured with [`TextLen`] before any of it is built.
pub(crate) trait Text {
    fn text(&mut self, text: &str);
}

impl Text for String {
    fn text(&mut self, text: &str) {
        self.push_str(text);
    }
}

/// Counts the bytes of the text it is given and keeps none.
pub(crate) struct TextLen(pub(crate) usize);

impl Text for TextLen {
    fn text(&mut self, text: &str) {
        self.0 = self.0.saturating_add(text.len());
    }
}

/// A finite float as Python's `repr` writes it: the shortest digits that read back as the same
/// bits, positional from `0.0001` up to `1e16` (always with a fraction, so `2.0`), and otherwise
/// scientific with a signed exponent of at least two digits (`1e-07`, `1.5e+16`).
pub(crate) fn python_float(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    // Rust's `{:e}` gives the shortest digits too, as `d.ddde<exp>` or `de<exp>`, but when the
    // value is exactly halfway between two candidates it rounds up and Python rounds to even
    // (223712169836953.625 is `...953.63` here and `...953.62` there). Formatting to that many
    // digits rounds to even, so prefer that text whenever it still reads back as the value.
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
            // `whole + 1` digits before the point, padded with zeros when there are fewer.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_are_written_as_python_repr_writes_them() {
        // Each expected text is `repr(x)` from CPython 3.12.
        for (value, expected) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (2.0, "2.0"),
            (0.25, "0.25"),
            (-1.5, "-1.5"),
            (0.1, "0.1"),
            (1e-7, "1e-07"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-10, "1.5e-10"),
            (123456.789, "123456.789"),
            // 223712169836953.625, exactly halfway between two shortest forms: Python rounds
            // to even. Written as an exact quotient because clippy refuses the literal's digits.
            (1_789_697_358_695_629.0 / 8.0, "223712169836953.62"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345680.0, "1.2345678901234568e+17"),
            (9007199254740993.0, "9007199254740992.0"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
            (5e-324, "5e-324"),
        ] {
            assert_eq!(python_float(value).as_deref(), Some(expected));
        }
        assert_eq!(python_float(f64::NAN), None);
        assert_eq!(python_float(f64::INFINITY), None);
    }

    #[test]
    fn parsing_is_strict_and_keeps_number_types() {
        assert_eq!(
            parse(b" [1, 1.0, -0, 1e2, \"a\\u00e9\\ud83d\\ude80\\n\"] "),
            Some(Json::Array(vec![
                Json::Int(1),
                Json::Float(1.0),
                Json::Int(0),
                Json::Float(100.0),
                Json::Str("a\u{e9}\u{1f680}\n".into()),
            ]))
        );
        assert_eq!(
            parse(b"{\"a\":null,\"b\":{}}"),
            Some(Json::Object(vec![
                ("a".into(), Json::Null),
                ("b".into(), Json::Object(vec![])),
            ]))
        );
        for refused in [
            &b"{\"a\":1,\"a\":2}"[..],
            b"{\"a\":1,}",
            b"[1,]",
            b"01",
            b"1.",
            b".5",
            b"+1",
            b"1e",
            b"NaN",
            b"Infinity",
            b"1e999",
            b"9223372036854775808",
            b"\"\\ud83d\"",
            b"\"\\x\"",
            b"\"raw\ncontrol\"",
            b"\"open",
            b"1 2",
            b"",
            b"\xff",
            b"[[[[[[[[[[1]]]]]]]]]]",
        ] {
            assert_eq!(
                parse(refused),
                None,
                "{:?}",
                String::from_utf8_lossy(refused)
            );
        }
    }

    #[test]
    fn strings_escape_as_python_and_serde_json_do() {
        let mut out = String::new();
        write_string("a\"\\\n\r\t\u{8}\u{c}\u{1}\u{7f}é\u{2028}🚀", &mut out);
        assert_eq!(out, "\"a\\\"\\\\\\n\\r\\t\\b\\f\\u0001\u{7f}é\u{2028}🚀\"");
    }
}
