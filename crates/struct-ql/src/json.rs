//! An ordered JSON value, read the way Python's `json.loads` reads a document.
//!
//! - An object keeps its keys in the order they were written. A repeated key keeps its first
//!   place and its last value, as a Python `dict` built by `json.loads` does.
//! - Integers stay apart from floats (`10` is [`Json::Int`], `10.0` is [`Json::Float`]): Pydantic
//!   and the SQL builders treat them differently.
//! - An integer is read exactly from its text up to 128 bits (`-2^127` to `2^127 - 1`). Python
//!   keeps any integer; one past 128 bits is an error here (refused, never rounded). A float is the
//!   nearest double to its text, as Python's is.
//!
//! [`Json::parse`] is a port of CPython's scanner (`Modules/_json.c` and `json/decoder.py`): it
//! accepts what `json.loads` accepts and reads it to the same value, and where `json.loads` raises
//! `JSONDecodeError` it fails with the same text (`Expecting value: line 1 column 1 (char 0)`). It
//! reads numbers from their own text, so no object a user writes can read as anything but an object.
//! What Python reads and this port refuses, with a message of its own: `NaN`, `Infinity` and
//! `-Infinity`, a lone surrogate (`"\ud800"`), an integer past 128 bits, and arrays and objects
//! nested past [`MAX_NESTING`] (where Python's limit is its recursion limit).

use std::collections::HashMap;

use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

/// The deepest nesting of arrays and objects [`Json::parse`] reads, so deep input is an error, not
/// a stack overflow.
pub const MAX_NESTING: usize = 128;

/// A JSON value with ordered objects and integers kept apart from floats.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Why [`Json::parse_typed`] gives no value: what Python raises, or what Python reads and this port
/// refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseFailure {
    /// `str()` of the `JSONDecodeError` `json.loads` raises.
    Python(String),
    /// Text Python reads (`NaN`, a lone surrogate, an integer past 128 bits, deep nesting) and this
    /// port refuses: Python's answer is a value, so a caller must not take this for its error.
    Port(String),
}

impl Json {
    /// Parse JSON text as `json.loads` does (see the module docs). Err: `str()` of the
    /// `JSONDecodeError` Python raises, or why this port refuses what Python reads.
    pub fn parse(text: &str) -> Result<Json, String> {
        Json::parse_typed(text).map_err(|failure| match failure {
            ParseFailure::Python(text) | ParseFailure::Port(text) => text,
        })
    }

    /// [`Json::parse`], telling Python's errors apart from this port's refusals.
    pub fn parse_typed(text: &str) -> Result<Json, ParseFailure> {
        Reader::new(text).document()
    }

    /// Python's `json.dumps(value, sort_keys=..., ensure_ascii=..., separators=(",", ":"))`: no
    /// spaces, floats as `repr`, strings escaped as Python's encoders escape them. None for a NaN or an
    /// infinity when `allow_nan` is false (Python raises `ValueError`).
    pub fn python_dumps(
        &self,
        sort_keys: bool,
        ensure_ascii: bool,
        allow_nan: bool,
    ) -> Option<String> {
        let mut out = String::new();
        self.dump_compact(&mut out, sort_keys, ensure_ascii, allow_nan)?;
        Some(out)
    }

    fn dump_compact(
        &self,
        out: &mut String,
        sort_keys: bool,
        ensure_ascii: bool,
        allow_nan: bool,
    ) -> Option<()> {
        let string = |s: &str, out: &mut String| {
            if ensure_ascii {
                dump_ascii(s, out)
            } else {
                dump_unicode(s, out)
            }
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
            Json::Float(f) => {
                if !f.is_finite() && !allow_nan {
                    return None;
                }
                if f.is_nan() {
                    out.push_str("NaN");
                } else if f.is_infinite() {
                    out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" });
                } else {
                    out.push_str(&crate::pyfmt::float_repr(*f));
                }
            }
            Json::Str(s) => string(s, out),
            Json::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.dump_compact(out, sort_keys, ensure_ascii, allow_nan)?;
                }
                out.push(']');
            }
            Json::Object(items) => {
                let mut ordered: Vec<&(String, Json)> = items.iter().collect();
                if sort_keys {
                    ordered.sort_by(|a, b| a.0.cmp(&b.0));
                }
                out.push('{');
                for (i, (k, v)) in ordered.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    string(k, out);
                    out.push(':');
                    v.dump_compact(out, sort_keys, ensure_ascii, allow_nan)?;
                }
                out.push('}');
            }
        }
        Some(())
    }

    /// Compact JSON text (floats in Rust's shortest form, not Python's spelling).
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| format!("<unserializable: {e}>"))
    }

    /// Python's `json.dumps(value, sort_keys=True, separators=(",", ":"))`: keys sorted, no spaces,
    /// floats as `repr` (`NaN`, `Infinity`), and every character outside printable ASCII escaped
    /// (`ensure_ascii`; past U+FFFF as a surrogate pair).
    pub fn python_dumps_sorted(&self) -> String {
        let mut out = String::new();
        self.dump_into(&mut out);
        out
    }

    fn dump_into(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => out.push_str(&i.to_string()),
            Json::Float(f) => {
                if f.is_nan() {
                    out.push_str("NaN");
                } else if f.is_infinite() {
                    out.push_str(if *f > 0.0 { "Infinity" } else { "-Infinity" });
                } else {
                    out.push_str(&crate::pyfmt::float_repr(*f));
                }
            }
            Json::Str(s) => dump_ascii(s, out),
            Json::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.dump_into(out);
                }
                out.push(']');
            }
            Json::Object(items) => {
                let mut sorted: Vec<&(String, Json)> = items.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                out.push('{');
                for (i, (k, v)) in sorted.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    dump_ascii(k, out);
                    out.push(':');
                    v.dump_into(out);
                }
                out.push('}');
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Object(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// `repr(value)` of the Python value `json.loads` makes of this JSON.
    pub fn py_repr(&self) -> String {
        match self {
            Json::Str(s) => crate::pyfmt::str_repr(s),
            Json::Array(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(Json::py_repr)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Json::Object(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|(k, v)| format!("{}: {}", crate::pyfmt::str_repr(k), v.py_repr()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            other => other.py_str(),
        }
    }

    /// `str(value)` of the Python value `json.loads` makes of this JSON.
    pub fn py_str(&self) -> String {
        match self {
            Json::Null => "None".to_string(),
            Json::Bool(true) => "True".to_string(),
            Json::Bool(false) => "False".to_string(),
            Json::Int(i) => i.to_string(),
            Json::Float(f) => crate::pyfmt::float_repr(*f),
            Json::Str(s) => s.clone(),
            other => other.py_repr(),
        }
    }

    /// Python's truthiness of the value.
    pub fn truthy(&self) -> bool {
        match self {
            Json::Null => false,
            Json::Bool(b) => *b,
            Json::Int(i) => *i != 0,
            Json::Float(f) => *f != 0.0,
            Json::Str(s) => !s.is_empty(),
            Json::Array(items) => !items.is_empty(),
            Json::Object(items) => !items.is_empty(),
        }
    }

    /// `type(value).__name__` of the value `json.loads` makes of this JSON.
    pub fn py_type(&self) -> &'static str {
        match self {
            Json::Null => "NoneType",
            Json::Bool(_) => "bool",
            Json::Int(_) => "int",
            Json::Float(_) => "float",
            Json::Str(_) => "str",
            Json::Array(_) => "list",
            Json::Object(_) => "dict",
        }
    }

    /// The JSON type's name, as an error names it.
    pub fn type_name(&self) -> &'static str {
        match self {
            Json::Null => "null",
            Json::Bool(_) => "boolean",
            Json::Int(_) => "integer",
            Json::Float(_) => "number",
            Json::Str(_) => "string",
            Json::Array(_) => "array",
            Json::Object(_) => "object",
        }
    }
}

/// Build an object, keeping the given order.
pub fn object(items: Vec<(&str, Json)>) -> Json {
    Json::Object(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

impl Serialize for Json {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Json::Null => serializer.serialize_unit(),
            Json::Bool(b) => serializer.serialize_bool(*b),
            Json::Int(i) => serializer.serialize_i128(*i),
            Json::Float(f) => serializer.serialize_f64(*f),
            Json::Str(s) => serializer.serialize_str(s),
            Json::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Json::Object(items) => {
                let mut map = serializer.serialize_map(Some(items.len()))?;
                for (k, v) in items {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

/// Why a read stopped: Python's `JSONDecodeError` (or the `StopIteration` its scanner raises where
/// no value starts, which `raw_decode` turns into "Expecting value"), or this port's refusal.
enum Stop {
    NoValue(usize),
    Python(&'static str, usize),
    Port(String),
}

/// CPython's `py_scanner`/`c_scanner` over the text's characters (Python's string indices).
///
/// What Python reads and this port refuses is noted where it is met and refused only once the
/// whole text has been read, so that a text Python fails on later fails here with Python's error.
struct Reader {
    chars: Vec<char>,
    refused: std::cell::RefCell<Option<String>>,
}

/// `sys.int_info.default_max_str_digits`: Python's `int()` refuses longer digit strings.
const MAX_INT_DIGITS: usize = 4300;

fn past_128_bits(text: &str) -> String {
    format!("the integer {text} is past 128 bits: Python keeps it exactly, this port refuses it")
}

/// `json.decoder.WHITESPACE` and `_json.c`'s `IS_WHITESPACE`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

impl Reader {
    fn new(text: &str) -> Reader {
        Reader {
            chars: text.chars().collect(),
            refused: std::cell::RefCell::new(None),
        }
    }

    /// Note what Python reads and this port refuses; the first is the read's error, if the text
    /// reads to the end.
    fn refuse(&self, why: String) {
        let mut refused = self.refused.borrow_mut();
        if refused.is_none() {
            *refused = Some(why);
        }
    }

    fn at(&self, i: usize) -> Option<char> {
        self.chars.get(i).copied()
    }

    fn skip_space(&self, mut i: usize) -> usize {
        while self.at(i).is_some_and(is_space) {
            i += 1;
        }
        i
    }

    /// `JSONDecodeError.__str__`: `msg: line L column C (char pos)`.
    fn message(&self, msg: &str, pos: usize) -> String {
        let before = self.chars.get(..pos).unwrap_or(&self.chars);
        let line = before.iter().filter(|c| **c == '\n').count() + 1;
        let column = match before.iter().rposition(|c| *c == '\n') {
            Some(newline) => pos - newline,
            None => pos + 1,
        };
        format!("{msg}: line {line} column {column} (char {pos})")
    }

    /// `json.loads` (`JSONDecoder.decode`): a value between whitespace, and nothing after.
    fn document(&self) -> Result<Json, ParseFailure> {
        let result = if self.at(0) == Some('\u{feff}') {
            Err(Stop::Python(
                "Unexpected UTF-8 BOM (decode using utf-8-sig)",
                0,
            ))
        } else {
            let start = self.skip_space(0);
            self.value(start, 0).and_then(|(value, end)| {
                let end = self.skip_space(end);
                if end != self.chars.len() {
                    return Err(Stop::Python("Extra data", end));
                }
                match self.refused.borrow_mut().take() {
                    Some(why) => Err(Stop::Port(why)),
                    None => Ok(value),
                }
            })
        };
        result.map_err(|stop| match stop {
            Stop::NoValue(pos) => ParseFailure::Python(self.message("Expecting value", pos)),
            Stop::Python(msg, pos) => ParseFailure::Python(self.message(msg, pos)),
            Stop::Port(why) => ParseFailure::Port(why),
        })
    }

    /// `scan_once_unicode`: the value starting at `i`, and where it ends.
    fn value(&self, i: usize, depth: usize) -> Result<(Json, usize), Stop> {
        let rest = |word: &str| {
            word.chars()
                .enumerate()
                .all(|(k, c)| self.at(i + k) == Some(c))
        };
        let constant = |word: &str, value: f64| {
            self.refuse(format!(
                "{word} at char {i}: Python reads it as a float, this port refuses it"
            ));
            Ok((Json::Float(value), i + word.chars().count()))
        };
        match self.at(i) {
            None => Err(Stop::NoValue(i)),
            Some('"') => self.string(i).map(|(s, end)| (Json::Str(s), end)),
            Some('{') => self.object(i + 1, depth + 1),
            Some('[') => self.array(i + 1, depth + 1),
            Some('n') if rest("null") => Ok((Json::Null, i + 4)),
            Some('t') if rest("true") => Ok((Json::Bool(true), i + 4)),
            Some('f') if rest("false") => Ok((Json::Bool(false), i + 5)),
            Some('N') if rest("NaN") => constant("NaN", f64::NAN),
            Some('I') if rest("Infinity") => constant("Infinity", f64::INFINITY),
            Some('-') if rest("-Infinity") => constant("-Infinity", f64::NEG_INFINITY),
            Some(_) => self.number(i),
        }
    }

    fn nested(&self, depth: usize, at: usize) -> Result<(), Stop> {
        if depth > MAX_NESTING {
            return Err(Stop::Port(format!(
                "arrays and objects nested past {MAX_NESTING} levels at char {at}: Python reads \
                 them up to its recursion limit, this port refuses them"
            )));
        }
        Ok(())
    }

    /// `_parse_object_unicode`, from after the `{`. A repeated key keeps its first place and its
    /// last value.
    fn object(&self, mut i: usize, depth: usize) -> Result<(Json, usize), Stop> {
        self.nested(depth, i.saturating_sub(1))?;
        let mut items: Vec<(String, Json)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        i = self.skip_space(i);
        if self.at(i) != Some('}') {
            loop {
                if self.at(i) != Some('"') {
                    return Err(Stop::Python(
                        "Expecting property name enclosed in double quotes",
                        i,
                    ));
                }
                let (key, end) = self.string(i)?;
                i = self.skip_space(end);
                if self.at(i) != Some(':') {
                    return Err(Stop::Python("Expecting ':' delimiter", i));
                }
                i = self.skip_space(i + 1);
                let (value, end) = self.value(i, depth)?;
                match index.get(&key) {
                    Some(&at) => {
                        if let Some(slot) = items.get_mut(at) {
                            slot.1 = value;
                        }
                    }
                    None => {
                        index.insert(key.clone(), items.len());
                        items.push((key, value));
                    }
                }
                i = self.skip_space(end);
                if self.at(i) == Some('}') {
                    break;
                }
                if self.at(i) != Some(',') {
                    return Err(Stop::Python("Expecting ',' delimiter", i));
                }
                i = self.skip_space(i + 1);
            }
        }
        Ok((Json::Object(items), i + 1))
    }

    /// `_parse_array_unicode`, from after the `[`.
    fn array(&self, mut i: usize, depth: usize) -> Result<(Json, usize), Stop> {
        self.nested(depth, i.saturating_sub(1))?;
        let mut items = Vec::new();
        i = self.skip_space(i);
        if self.at(i) != Some(']') {
            loop {
                let (value, end) = self.value(i, depth)?;
                items.push(value);
                i = self.skip_space(end);
                if self.at(i) == Some(']') {
                    break;
                }
                if self.at(i) != Some(',') {
                    return Err(Stop::Python("Expecting ',' delimiter", i));
                }
                i = self.skip_space(i + 1);
            }
        }
        Ok((Json::Array(items), i + 1))
    }

    /// `_match_number_unicode`: `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`, ASCII digits
    /// only, an exponent without digits left unread. An integer is exact, a float the nearest
    /// double (past the largest, infinity, as `float()` reads it).
    fn number(&self, start: usize) -> Result<(Json, usize), Stop> {
        let digit = |k: usize| self.at(k).is_some_and(|c| c.is_ascii_digit());
        let mut i = start;
        if self.at(i) == Some('-') {
            i += 1;
        }
        match self.at(i) {
            Some('1'..='9') => {
                i += 1;
                while digit(i) {
                    i += 1;
                }
            }
            Some('0') => i += 1,
            _ => return Err(Stop::NoValue(start)),
        }
        let mut is_float = false;
        if self.at(i) == Some('.') && digit(i + 1) {
            is_float = true;
            i += 2;
            while digit(i) {
                i += 1;
            }
        }
        if matches!(self.at(i), Some('e' | 'E')) && self.at(i + 1).is_some() {
            let e_start = i;
            i += 1;
            if matches!(self.at(i), Some('-' | '+')) && self.at(i + 1).is_some() {
                i += 1;
            }
            while digit(i) {
                i += 1;
            }
            if digit(i - 1) {
                is_float = true;
            } else {
                i = e_start;
            }
        }
        let text: String = self.chars.get(start..i).unwrap_or(&[]).iter().collect();
        if is_float {
            let value = text
                .parse::<f64>()
                .map_err(|e| Stop::Port(format!("the number {text}: {e}")))?;
            return Ok((Json::Float(value), i));
        }
        if let Ok(value) = text.parse::<i128>() {
            return Ok((Json::Int(value), i));
        }
        let digits = text.trim_start_matches('-').len();
        if digits > MAX_INT_DIGITS {
            // `int()`'s ValueError, which `json.loads` raises as it is.
            return Err(Stop::Port(format!(
                "Exceeds the limit ({MAX_INT_DIGITS} digits) for integer string conversion: value \
                 has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            )));
        }
        self.refuse(past_128_bits(&text));
        Ok((Json::Null, i))
    }

    /// `scanstring_unicode` (strict): the string whose opening quote is at `begin`.
    fn string(&self, begin: usize) -> Result<(String, usize), Stop> {
        let len = self.chars.len();
        let mut out = String::new();
        let mut end = begin + 1;
        loop {
            let mut next = end;
            let found = loop {
                match self.at(next) {
                    None => break None,
                    Some(c @ ('"' | '\\')) => break Some(c),
                    Some(c) if u32::from(c) <= 0x1f => {
                        return Err(Stop::Python("Invalid control character at", next))
                    }
                    Some(_) => next += 1,
                }
            };
            let Some(found) = found else {
                return Err(Stop::Python("Unterminated string starting at", begin));
            };
            out.extend(self.chars.get(end..next).unwrap_or(&[]));
            next += 1;
            if found == '"' {
                return Ok((out, next));
            }
            let Some(escape) = self.at(next) else {
                return Err(Stop::Python("Unterminated string starting at", begin));
            };
            if escape != 'u' {
                end = next + 1;
                out.push(match escape {
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    _ => return Err(Stop::Python("Invalid \\escape", end - 2)),
                });
                continue;
            }
            let first = next + 1;
            end = first + 4;
            if end >= len {
                return Err(Stop::Python("Invalid \\uXXXX escape", first - 1));
            }
            let hex = |from: usize, to: usize| -> Option<u32> {
                (from..to).try_fold(0u32, |n, k| Some(n << 4 | self.at(k)?.to_digit(16)?))
            };
            let Some(mut code) = hex(first, end) else {
                return Err(Stop::Python("Invalid \\uXXXX escape", end - 5));
            };
            // A high surrogate, then `\u` and a low one, is one character; then another escape
            // follows only if one more character does.
            if (0xd800..=0xdbff).contains(&code)
                && end + 6 < len
                && self.at(end) == Some('\\')
                && self.at(end + 1) == Some('u')
            {
                let Some(low) = hex(end + 2, end + 6) else {
                    return Err(Stop::Python("Invalid \\uXXXX escape", end + 1));
                };
                if (0xdc00..=0xdfff).contains(&low) {
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    end += 6;
                }
            }
            match char::from_u32(code) {
                Some(c) => out.push(c),
                None => {
                    self.refuse(format!(
                        "a lone surrogate \\u{code:04x} at char {}: Python keeps it in a str, \
                         this port refuses it",
                        first - 2
                    ));
                    out.push(char::REPLACEMENT_CHARACTER);
                }
            }
        }
    }
}

/// `json.encoder.py_encode_basestring` (`ensure_ascii=False`): `"`, `\\` and the characters below
/// U+0020 escaped as Python does (`\n`, `\r`, `\t`, `\b`, `\f`, else `\u00XX`); everything else
/// as it is.
fn dump_unicode(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.encoder.py_encode_basestring_ascii`: `"`, `\\` and control characters escaped as Python
/// does, and everything outside ' '..'~' as `\uXXXX` (a surrogate pair past U+FFFF).
fn dump_ascii(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_order_ints_and_the_last_duplicate_in_the_first_place() {
        let v = Json::parse(r#"{"b": 1, "a": 2.0, "b": 3}"#).unwrap();
        assert_eq!(
            v,
            Json::Object(vec![
                ("b".into(), Json::Int(3)),
                ("a".into(), Json::Float(2.0))
            ])
        );
        assert_eq!(v.to_text(), r#"{"b":3,"a":2.0}"#);
    }
}
