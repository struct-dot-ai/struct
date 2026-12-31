//! Request validation that answers as the hosted API does.
//!
//! A 422 lists every problem found, each as `{"type", "loc", "msg", "input"}` plus `ctx` for the
//! types that carry one, in the order the hosted API finds them: path parameters, then query
//! parameters in the order the route declares them, then the body's fields in the order its shape
//! declares them. A body that is not JSON is refused before the key is checked; every other problem
//! after it. Clients read `loc` and `msg` (the CLI prints `name: String should have at least 1
//! character`), so the words are the same.
//!
//! Request bodies take each field by its camelCase name or by its snake_case name, the camelCase
//! one first, and ignore fields they do not know.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::time;

/// One part of where a problem is: a field name, or a list index or character position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Loc {
    Key(String),
    Index(usize),
}

impl From<&str> for Loc {
    fn from(key: &str) -> Self {
        Loc::Key(key.to_owned())
    }
}

impl From<usize> for Loc {
    fn from(index: usize) -> Self {
        Loc::Index(index)
    }
}

/// One validation problem, written with its fields in the hosted API's order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub kind: String,
    pub loc: Vec<Loc>,
    pub msg: String,
    pub input: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx: Option<Value>,
}

impl Issue {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// The most problems one answer lists. The hosted API lists every problem, which a body near the
/// size limit (a list of hundreds of thousands of bad items) can turn into hundreds of megabytes of
/// answer and seconds of work no timeout can stop. Here checking stops at this many, and the answer
/// lists the first ones found, in the hosted API's order.
pub const MAX_ISSUES: usize = 100;

/// The problems found so far in one request.
#[derive(Debug, Default)]
pub struct Issues(Vec<Issue>);

/// Where a value sits: `["body", "observationGrants", 0, "serviceName"]`.
#[derive(Debug, Clone, Default)]
pub struct Path(Vec<Loc>);

impl Path {
    pub fn body() -> Self {
        Self(vec![Loc::from("body")])
    }

    pub fn query(name: &str) -> Self {
        Self(vec![Loc::from("query"), Loc::from(name)])
    }

    /// A path parameter.
    pub fn path_parameter(name: &str) -> Self {
        Self(vec![Loc::from("path"), Loc::from(name)])
    }

    pub fn key(&self, key: &str) -> Self {
        let mut parts = self.0.clone();
        parts.push(Loc::from(key));
        Self(parts)
    }

    pub fn index(&self, index: usize) -> Self {
        let mut parts = self.0.clone();
        parts.push(Loc::Index(index));
        Self(parts)
    }
}

impl Issues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether [`MAX_ISSUES`] problems are found: checking can stop.
    pub fn is_full(&self) -> bool {
        self.0.len() >= MAX_ISSUES
    }

    pub fn push(
        &mut self,
        kind: &str,
        at: &Path,
        msg: impl Into<String>,
        input: Value,
        ctx: Option<Value>,
    ) {
        if self.is_full() {
            return;
        }
        self.0.push(Issue {
            kind: kind.to_owned(),
            loc: at.0.clone(),
            msg: msg.into(),
            input,
            ctx,
        });
    }

    /// A required value is absent. `input` is the object it was missing from (`null` for a body).
    pub fn missing(&mut self, at: &Path, input: Value) {
        self.push("missing", at, "Field required", input, None);
    }

    /// A check of the request's own (a field or model validator) failed with `message`.
    pub fn value_error(&mut self, at: &Path, message: &str, input: Value) {
        self.push(
            "value_error",
            at,
            format!("Value error, {message}"),
            input,
            Some(json!({ "error": {} })),
        );
    }

    /// `Ok` when nothing was found, else the 422 listing every problem.
    pub fn finish(self) -> Result<(), ApiError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(ApiError::validation(self.0))
        }
    }

    pub fn into_vec(self) -> Vec<Issue> {
        self.0
    }
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("{count} {word}")
    } else {
        format!("{count} {word}s")
    }
}

/// `'a', 'b' or 'c'`: how the hosted API lists the values an enum takes.
pub fn expected_values(values: &[&str]) -> String {
    let quoted: Vec<String> = values.iter().map(|value| format!("'{value}'")).collect();
    match quoted.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

// ── Request bodies ──

/// The body as the hosted API reads it: `None` when empty; JSON when the content type is absent,
/// `application/json` or `application/<something>+json`; otherwise the text as it came, which no
/// object-shaped body accepts. JSON that does not parse is a 422 `json_invalid`.
pub fn decode_body(content_type: Option<&str>, bytes: &[u8]) -> Result<Option<Value>, ApiError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let is_json = match content_type {
        None => true,
        Some(value) => {
            let essence = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            match essence.split_once('/') {
                Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
                _ => false,
            }
        }
    };
    if !is_json {
        return Ok(Some(Value::String(
            String::from_utf8_lossy(bytes).into_owned(),
        )));
    }
    match serde_json::from_slice::<Value>(bytes) {
        // FastAPI reads a JSON null as no body: a required body is then missing.
        Ok(Value::Null) => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let text = String::from_utf8_lossy(bytes);
            let (position, reason) = python_json_error(&text, &error);
            let mut issues = Issues::new();
            issues.push(
                "json_invalid",
                &Path::body().index(position),
                "JSON decode error",
                json!({}),
                Some(json!({ "error": reason })),
            );
            Err(ApiError::validation(issues.into_vec()))
        }
    }
}

/// The character position and reason Python's JSON reader gives for text serde_json refused.
///
/// The common cases match exactly (a value missing, a key not in double quotes, a missing comma or
/// colon, text after the value, a string left open). Rarer ones keep the position and say
/// "Expecting value".
fn python_json_error(text: &str, error: &serde_json::Error) -> (usize, &'static str) {
    let message = error.to_string();
    let message = message.split(" at line ").next().unwrap_or("");
    let total = text.chars().count();
    if error.is_eof() {
        if message == "EOF while parsing a string" {
            if let Some(start) = open_string_start(text) {
                return (start, "Unterminated string starting at");
            }
        }
        let reason = match message {
            "EOF while parsing an object" => match last_significant(text) {
                Some('{') | Some(',') => "Expecting property name enclosed in double quotes",
                Some(':') => "Expecting value",
                Some('"') if object_key_pending(text) => "Expecting ':' delimiter",
                _ => "Expecting ',' delimiter",
            },
            "EOF while parsing a list" => match last_significant(text) {
                Some('[') | Some(',') => "Expecting value",
                _ => "Expecting ',' delimiter",
            },
            _ => "Expecting value",
        };
        return (total, reason);
    }
    let position = char_position(text, error.line(), error.column());
    let reason = match message {
        "key must be a string" => "Expecting property name enclosed in double quotes",
        "trailing comma" => {
            if text.chars().nth(position) == Some('}') {
                "Expecting property name enclosed in double quotes"
            } else {
                "Expecting value"
            }
        }
        "expected `:`" => "Expecting ':' delimiter",
        "expected `,` or `}`" | "expected `,` or `]`" => "Expecting ',' delimiter",
        "trailing characters" => "Extra data",
        "invalid escape" => "Invalid \\escape",
        "invalid unicode code point"
        | "lone leading surrogate in hex escape"
        | "unexpected end of hex escape" => "Invalid \\uXXXX escape",
        _ if message.starts_with("control character") => "Invalid control character at",
        _ => "Expecting value",
    };
    (position, reason)
}

/// serde_json's 1-based line and column as a 0-based character position.
fn char_position(text: &str, line: usize, column: usize) -> usize {
    let mut position = 0;
    for (index, line_text) in text.split('\n').enumerate() {
        if index + 1 == line {
            let in_line = line_text.chars().count();
            return position + column.saturating_sub(1).min(in_line);
        }
        position += line_text.chars().count() + 1;
    }
    position
}

fn last_significant(text: &str) -> Option<char> {
    text.chars().rev().find(|c| !c.is_whitespace())
}

/// Whether the text ends inside an object right after a key, before its colon.
fn object_key_pending(text: &str) -> bool {
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut after_key = false;
    let mut expecting_key = false;
    for c in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
                after_key = expecting_key;
                expecting_key = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => {
                stack.push('{');
                expecting_key = true;
            }
            '[' => stack.push('['),
            '}' | ']' => {
                stack.pop();
            }
            ',' => expecting_key = stack.last() == Some(&'{'),
            ':' => after_key = false,
            _ => {}
        }
    }
    after_key
}

/// Where the string left open at the end of the text starts.
fn open_string_start(text: &str) -> Option<usize> {
    let mut start = None;
    let mut escaped = false;
    for (index, c) in text.chars().enumerate() {
        match start {
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(_) if c == '"' => start = None,
            None if c == '"' => start = Some(index),
            _ => {}
        }
    }
    start
}

// ── Values in a body ──

/// A body or nested value that must be an object.
pub fn object<'a>(
    issues: &mut Issues,
    at: &Path,
    value: &'a Value,
) -> Option<&'a Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map),
        other => {
            issues.push(
                "model_attributes_type",
                at,
                "Input should be a valid dictionary or object to extract fields from",
                other.clone(),
                None,
            );
            None
        }
    }
}

/// A field taken by its camelCase name, else by its snake_case name, with the name it was found
/// under: a problem with its value is reported there, as the hosted API reports it. A missing field
/// is reported under its camelCase name.
pub fn field<'a, 'k>(
    object: &'a Map<String, Value>,
    alias: &'k str,
    name: &'k str,
) -> Option<(&'k str, &'a Value)> {
    match object.get(alias) {
        Some(value) => Some((alias, value)),
        None => object.get(name).map(|value| (name, value)),
    }
}

/// A string field with a length limit in characters.
pub fn string(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    min_length: Option<usize>,
    max_length: Option<usize>,
) -> Option<String> {
    let Value::String(text) = value else {
        issues.push(
            "string_type",
            at,
            "Input should be a valid string",
            value.clone(),
            None,
        );
        return None;
    };
    let length = text.chars().count();
    if let Some(min) = min_length.filter(|min| length < *min) {
        issues.push(
            "string_too_short",
            at,
            format!("String should have at least {}", plural(min, "character")),
            value.clone(),
            Some(json!({ "min_length": min })),
        );
        return None;
    }
    if let Some(max) = max_length.filter(|max| length > *max) {
        issues.push(
            "string_too_long",
            at,
            format!("String should have at most {}", plural(max, "character")),
            value.clone(),
            Some(json!({ "max_length": max })),
        );
        return None;
    }
    Some(text.clone())
}

/// A required field of the object `parent`, at `at`, by its camelCase name or its snake_case name:
/// where it was found and its value, or `missing` under its camelCase name, with the object as
/// the input, as the hosted API reports one.
pub fn required<'a>(
    issues: &mut Issues,
    at: &Path,
    parent: &'a Value,
    alias: &str,
    name: &str,
) -> Option<(Path, &'a Value)> {
    let found = parent
        .as_object()
        .and_then(|object| field(object, alias, name));
    match found {
        Some((key, value)) => Some((at.key(key), value)),
        None => {
            issues.missing(&at.key(alias), parent.clone());
            None
        }
    }
}

/// A datetime field: ISO 8601 text or Unix seconds. Text without an offset is UTC.
pub fn datetime(issues: &mut Issues, at: &Path, value: &Value) -> Option<DateTime<Utc>> {
    let read = match value {
        Value::String(text) => time::parse_datetime_text(text),
        Value::Number(number) => time::unix_time(number),
        other => {
            issues.push(
                "datetime_type",
                at,
                "Input should be a valid datetime",
                other.clone(),
                None,
            );
            return None;
        }
    };
    let reason = match read {
        Ok(at_time) => return Some(at_time),
        Err(reason) => reason,
    };
    let (kind, expected) = if value.is_number() || reason == time::IN_YEAR_0 {
        ("datetime_parsing", "datetime")
    } else {
        ("datetime_from_date_parsing", "datetime or date")
    };
    issues.push(
        kind,
        at,
        format!("Input should be a valid {expected}, {reason}"),
        value.clone(),
        Some(json!({ "error": reason })),
    );
    None
}

/// A datetime field that must name its offset. Text without one is refused for that whatever its
/// year, as the hosted API checks the offset before the year.
pub fn aware_datetime(issues: &mut Issues, at: &Path, value: &Value) -> Option<DateTime<Utc>> {
    if let Value::String(text) = value {
        let read = time::parse_datetime_text(text);
        if matches!(read, Ok(_) | Err(time::IN_YEAR_0)) && !has_offset(text) {
            issues.push(
                "timezone_aware",
                at,
                "Input should have timezone info",
                value.clone(),
                None,
            );
            return None;
        }
    }
    datetime(issues, at, value)
}

/// Whether time text names its offset (`Z` or `±hh:mm`), or is Unix time, which is UTC.
pub(crate) fn has_offset(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed
        .trim_start_matches('-')
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.')
    {
        return true;
    }
    if trimmed.ends_with(['Z', 'z']) {
        return true;
    }
    // An offset after the time part: the last `+` or `-` past the date's own dashes.
    trimmed
        .get(10..)
        .is_some_and(|time| time.contains('+') || time.contains('-'))
}

/// A list field with an upper length limit. Over the limit, its items are not checked. A lower
/// limit is checked after the items ([`list_min_length`]), as the hosted API does.
pub fn list<'a>(
    issues: &mut Issues,
    at: &Path,
    value: &'a Value,
    max_length: Option<usize>,
) -> Option<&'a Vec<Value>> {
    let Value::Array(items) = value else {
        issues.push(
            "list_type",
            at,
            "Input should be a valid list",
            value.clone(),
            None,
        );
        return None;
    };
    if let Some(max) = max_length.filter(|max| items.len() > *max) {
        issues.push(
            "too_long",
            at,
            format!(
                "List should have at most {} after validation, not {}",
                plural(max, "item"),
                items.len()
            ),
            value.clone(),
            Some(json!({ "field_type": "List", "max_length": max, "actual_length": items.len() })),
        );
        return None;
    }
    Some(items)
}

/// The minimum length of a list whose items were valid, checked after them.
pub fn list_min_length(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    length: usize,
    min: usize,
) -> bool {
    if length >= min {
        return true;
    }
    issues.push(
        "too_short",
        at,
        format!(
            "List should have at least {} after validation, not {length}",
            plural(min, "item")
        ),
        value.clone(),
        Some(json!({ "field_type": "List", "min_length": min, "actual_length": length })),
    );
    false
}

/// One of the string values an enum takes.
pub fn one_of(issues: &mut Issues, at: &Path, value: &Value, allowed: &[&str]) -> Option<String> {
    if let Value::String(text) = value {
        if allowed.contains(&text.as_str()) {
            return Some(text.clone());
        }
    }
    let expected = expected_values(allowed);
    issues.push(
        "enum",
        at,
        format!("Input should be {expected}"),
        value.clone(),
        Some(json!({ "expected": expected })),
    );
    None
}

/// Whether a value is the same text after Python's `strip()` and prints with no control or format
/// characters, as the hosted API checks a service name or an environment.
///
/// Python decides this from the Unicode character database. This checks the categories that
/// matter in practice (controls, line and paragraph separators, spaces other than the plain one,
/// format characters and private use); a character Unicode has not assigned yet passes here.
pub fn exact_printable(text: &str) -> bool {
    let is_space = |c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c);
    let trimmed = text.trim_matches(is_space);
    trimmed.len() == text.len() && text.chars().all(printable)
}

/// Whether Python's `str.isprintable()` holds for this character.
pub fn printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    let code = u32::from(c);
    let format_or_private = matches!(code,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F | 0xE000..=0xF8FF | 0xF0000..=0x10FFFF);
    !(c.is_control() || c.is_whitespace() || format_or_private)
}

// ── Query parameters ──

/// The query string's values by name; a name given twice keeps its last value, as the hosted API
/// reads a parameter that takes one value.
pub fn query_values(query: Option<&str>) -> HashMap<String, String> {
    form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// Every value of a query parameter that takes a list, in the order given (`state=a&state=b`);
/// none when it is absent.
pub fn query_list(query: Option<&str>, name: &str) -> Vec<String> {
    form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// A boolean query parameter: true, false, yes, no, on, off, t, f, y, n, 1 or 0, in any case and
/// with no spaces around it.
pub fn query_bool(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    default: bool,
) -> bool {
    let Some(raw) = values.get(name) else {
        return default;
    };
    // Case does not matter; spaces do, as in the hosted API.
    match raw.to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => true,
        "0" | "off" | "f" | "false" | "n" | "no" => false,
        _ => {
            issues.push(
                "bool_parsing",
                &Path::query(name),
                "Input should be a valid boolean, unable to interpret input",
                Value::String(raw.clone()),
                None,
            );
            default
        }
    }
}

/// The integer the hosted API's lax `int` reads from a query string (pydantic-core's
/// `str_as_int`): surrounding whitespace dropped, then an optional sign and ASCII digits, with an
/// underscore allowed only between two digits (`1_000`), optionally followed by `.` and one or more
/// zeros (`24.0` and `1_000.00` are integers; `24.`, `24.5` and `2.4e1` are not). A number too
/// large for 64 bits is still a number: it saturates, and only fails its bound. Not copied: Python's
/// refusal of an integer of more than 4300 digits (`int_parsing_size`), which no bound here admits.
fn lax_int(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let whole = match trimmed.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        Some(_) => return None,
        None => trimmed,
    };
    let (negative, digits) = match whole.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, whole.strip_prefix('+').unwrap_or(whole)),
    };
    let grouped = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()));
    if !grouped {
        return None;
    }
    let plain: String = digits.chars().filter(|c| *c != '_').collect();
    let magnitude = plain.parse::<i64>();
    Some(match (negative, magnitude) {
        (false, Ok(n)) => n,
        (true, Ok(n)) => -n,
        (false, Err(_)) => i64::MAX,
        // `-9223372036854775808` itself, and anything below it.
        (true, Err(_)) => format!("-{plain}").parse::<i64>().unwrap_or(i64::MIN),
    })
}

/// An integer query parameter with optional bounds, read as [`lax_int`] reads it.
pub fn query_int(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    default: i64,
    ge: Option<i64>,
    le: Option<i64>,
) -> i64 {
    let Some(raw) = values.get(name) else {
        return default;
    };
    let at = Path::query(name);
    let Some(number) = lax_int(raw) else {
        issues.push(
            "int_parsing",
            &at,
            "Input should be a valid integer, unable to parse string as an integer",
            Value::String(raw.clone()),
            None,
        );
        return default;
    };
    if let Some(min) = ge.filter(|min| number < *min) {
        issues.push(
            "greater_than_equal",
            &at,
            format!("Input should be greater than or equal to {min}"),
            Value::String(raw.clone()),
            Some(json!({ "ge": min })),
        );
        return default;
    }
    if let Some(max) = le.filter(|max| number > *max) {
        issues.push(
            "less_than_equal",
            &at,
            format!("Input should be less than or equal to {max}"),
            Value::String(raw.clone()),
            Some(json!({ "le": max })),
        );
        return default;
    }
    number
}

/// An optional query parameter that takes one of an enum's values.
pub fn query_one_of(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    allowed: &[&str],
) -> Option<String> {
    let raw = values.get(name)?;
    one_of(
        issues,
        &Path::query(name),
        &Value::String(raw.clone()),
        allowed,
    )
}

/// A `Literal` query parameter: one of `allowed`, or `default` when absent (`None`: required).
pub fn query_literal(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    allowed: &[&str],
    default: Option<&str>,
) -> Option<String> {
    let at = Path::query(name);
    let Some(raw) = values.get(name) else {
        if default.is_none() {
            issues.missing(&at, Value::Null);
        }
        return default.map(str::to_string);
    };
    if allowed.contains(&raw.as_str()) {
        return Some(raw.clone());
    }
    let expected = expected_values(allowed);
    issues.push(
        "literal_error",
        &at,
        format!("Input should be {expected}"),
        Value::String(raw.clone()),
        Some(json!({ "expected": expected })),
    );
    None
}

// ── Secrets a 422 never repeats ──

/// What a secret reads as wherever an answer would otherwise repeat it.
pub const MASK: &str = "********";

/// The request fields whose values are secrets: a webhook's signing secret, a Slack bot token and
/// signing secret, and a PagerDuty Events API v2 routing key. Every value of a webhook's `headers`
/// is one too; its name is kept, since a name cannot tell which value is a credential.
pub const SECRET_FIELDS: [&str; 8] = [
    "hmac_secret",
    "hmacSecret",
    "bot_token",
    "botToken",
    "signing_secret",
    "signingSecret",
    "routing_key",
    "routingKey",
];
const HEADERS: &str = "headers";
/// The place pydantic gives a dictionary key that failed: a header's name, not its value.
const KEY_PART: &str = "[key]";
/// The shortest secret looked for inside other text; shorter text would hide ordinary words.
const SHORTEST_SECRET: usize = 4;

/// Hide every secret the problems of a 422 would repeat. A value at a secret field (or a header's
/// value) becomes [`MASK`] wherever a problem's `input` holds it: the whole body of a body-level
/// problem, a destination's config, the field itself. Any text of such a value is then masked in
/// every problem's message and context too, and inside an input that is the raw text of a body.
///
/// The hosted API repeats the submitted body in a body-level 422 and does not mask secrets in it;
/// this server never answers with a secret, so its 422s differ there on purpose.
pub fn mask_secrets(issues: &mut [Issue]) {
    mask_secrets_with(issues, &[]);
}

/// [`mask_secrets`], with the values of `fields` secret too, wherever they are: the config fields
/// the server's receivers name for the kinds they add
/// ([`crate::receivers::Receivers::secret_fields`]). An empty name is no field.
pub fn mask_secrets_with(issues: &mut [Issue], fields: &[String]) {
    let fields = Fields(fields);
    let mut found = Vec::new();
    for issue in issues.iter_mut() {
        if at_secret(&issue.loc, fields) {
            collect(&issue.input, &mut found);
            if !issue.input.is_null() {
                issue.input = Value::String(MASK.into());
            }
        } else if ends_at_headers(&issue.loc) {
            hide_headers(&mut issue.input, &mut found);
        } else {
            hide(&mut issue.input, &mut found, fields);
        }
        // A body sent as text: JSON's secrets are found the same way; any other text is masked
        // whole when it names a secret field or headers, since its parts cannot be told apart.
        if let Value::String(text) = &issue.input {
            match serde_json::from_str::<Value>(text) {
                Ok(mut parsed) => hide(&mut parsed, &mut found, fields),
                Err(_) if is_body(&issue.loc) && names_a_secret(text, fields) => {
                    issue.input = Value::String(MASK.into());
                }
                Err(_) => {}
            }
        }
        if let Some(ctx) = issue.ctx.as_mut() {
            hide(ctx, &mut found, fields);
        }
    }
    found.retain(|secret| secret.chars().count() >= SHORTEST_SECRET);
    // The longest first, so that a secret containing another is masked whole.
    found.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    found.dedup();
    if found.is_empty() {
        return;
    }
    for issue in issues.iter_mut() {
        scrub_text(&mut issue.msg, &found);
        scrub(&mut issue.input, &found);
        if let Some(ctx) = issue.ctx.as_mut() {
            scrub(ctx, &found);
        }
    }
}

/// The same masking over the `detail` of a 422's JSON body, as [`mask_secrets`] masks problems;
/// fields a problem does not carry stay absent.
pub fn mask_secrets_in_body(body: &mut Value) {
    let Some(Value::Array(items)) = body.get_mut("detail") else {
        return;
    };
    let mut issues: Vec<Issue> = items
        .iter()
        .map(|item| Issue {
            kind: String::new(),
            loc: item
                .get("loc")
                .cloned()
                .and_then(|loc| serde_json::from_value(loc).ok())
                .unwrap_or_default(),
            msg: item
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            input: item.get("input").cloned().unwrap_or(Value::Null),
            ctx: item.get("ctx").cloned(),
        })
        .collect();
    mask_secrets(&mut issues);
    for (item, issue) in items.iter_mut().zip(issues) {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if object.contains_key("msg") {
            object.insert("msg".into(), Value::String(issue.msg));
        }
        if object.contains_key("input") {
            object.insert("input".into(), issue.input);
        }
        if let (true, Some(ctx)) = (object.contains_key("ctx"), issue.ctx) {
            object.insert("ctx".into(), ctx);
        }
    }
}

/// The secret fields a masking reads: [`SECRET_FIELDS`] and those given besides.
#[derive(Clone, Copy)]
struct Fields<'a>(&'a [String]);

impl<'a> Fields<'a> {
    fn secret(self, key: &str) -> bool {
        SECRET_FIELDS.contains(&key) || self.given().any(|field| field == key)
    }

    fn given(self) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .map(String::as_str)
            .filter(|field| !field.is_empty())
    }
}

/// Whether a problem's place is inside a secret: at or under a secret field, or under a header's
/// name (but not that name itself).
fn at_secret(loc: &[Loc], fields: Fields<'_>) -> bool {
    let keys: Vec<Option<&str>> = loc
        .iter()
        .map(|part| match part {
            Loc::Key(key) => Some(key.as_str()),
            Loc::Index(_) => None,
        })
        .collect();
    if keys.last() == Some(&Some(KEY_PART)) {
        return false;
    }
    keys.iter().enumerate().any(|(at, key)| match key {
        Some(key) if fields.secret(key) => true,
        Some(key) if *key == HEADERS => at + 1 < keys.len(),
        _ => false,
    })
}

/// Whether a problem is the body's own, whose input is the body as sent.
fn is_body(loc: &[Loc]) -> bool {
    matches!(loc, [Loc::Key(key)] if key == "body")
}

fn names_a_secret(text: &str, fields: Fields<'_>) -> bool {
    SECRET_FIELDS.iter().any(|field| text.contains(field))
        || fields.given().any(|field| text.contains(field))
        || text.contains(HEADERS)
}

fn ends_at_headers(loc: &[Loc]) -> bool {
    matches!(loc.last(), Some(Loc::Key(key)) if key == HEADERS)
}

/// Mask the secrets inside a value, collecting their text.
fn hide(value: &mut Value, found: &mut Vec<String>, fields: Fields<'_>) {
    match value {
        Value::Object(object) => {
            for (key, item) in object.iter_mut() {
                if fields.secret(key) {
                    collect(item, found);
                    if !item.is_null() {
                        *item = Value::String(MASK.into());
                    }
                } else if key == HEADERS {
                    hide_headers(item, found);
                } else {
                    hide(item, found, fields);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                hide(item, found, fields);
            }
        }
        _ => {}
    }
}

/// A `headers` value: each header's value masked and its name kept; anything else that is not a
/// map of headers masked whole, since its parts may be credentials.
fn hide_headers(value: &mut Value, found: &mut Vec<String>) {
    match value {
        Value::Object(headers) => {
            for item in headers.values_mut() {
                collect(item, found);
                if !item.is_null() {
                    *item = Value::String(MASK.into());
                }
            }
        }
        Value::Null => {}
        other => {
            collect(other, found);
            *other = Value::String(MASK.into());
        }
    }
}

/// The text of every string and number in a value.
fn collect(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text) => found.push(text.clone()),
        Value::Number(number) => found.push(number.to_string()),
        Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
        Value::Object(object) => object.values().for_each(|item| collect(item, found)),
        _ => {}
    }
}

fn scrub(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(text) => scrub_text(text, secrets),
        Value::Array(items) => items.iter_mut().for_each(|item| scrub(item, secrets)),
        Value::Object(object) => object.values_mut().for_each(|item| scrub(item, secrets)),
        _ => {}
    }
}

fn scrub_text(text: &mut String, secrets: &[String]) {
    for secret in secrets {
        if text.contains(secret.as_str()) {
            *text = text.replace(secret.as_str(), MASK);
        }
    }
}

// ── A 422 that never repeats what was sent ──
//
// The hosted API's `input_free_validation`, for the routes whose 422 carries no input: each
// problem's type, place and reason. A route collects the strings of a problem's input in its own
// order and with its own exceptions (`_strings`), and keeps its own list of the names it declares.

/// What a validator's own message that repeats the input reads (`INVALID_VALUE`).
pub const INVALID_VALUE: &str = "Invalid value.";
/// What a place's key becomes when it is neither a declared name nor one of
/// [`FIXED_LOC_PARTS`] (`MASKED_KEY`).
pub const MASKED_KEY: &str = "<key>";
/// The keys every place may name as they are (`_FIXED_LOC_PARTS`).
pub const FIXED_LOC_PARTS: [&str; 6] = ["body", "query", "path", "header", "cookie", "[key]"];
/// How many characters of a longer string a message must repeat to repeat it.
const ECHO_WINDOW: usize = 8;

/// A place's key in an input-free 422: as sent when the route declares it (`known`) or every
/// place may name it ([`FIXED_LOC_PARTS`]), otherwise [`MASKED_KEY`].
pub fn input_free_key(key: &str, known: &[&str]) -> Value {
    if known.contains(&key) || FIXED_LOC_PARTS.contains(&key) {
        json!(key)
    } else {
        json!(MASKED_KEY)
    }
}

/// Whether `message` repeats one of `strings`, the strings a route collected from a problem's
/// input (`echoes_input`): 8 characters of a longer one, or the whole of one of 4 to 8 characters.
/// Shorter ones are never looked for.
pub fn repeats_any(message: &str, strings: &[String]) -> bool {
    strings.iter().any(|text| {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() < 4 {
            false
        } else if chars.len() <= ECHO_WINDOW {
            message.contains(text.as_str())
        } else {
            chars
                .windows(ECHO_WINDOW)
                .any(|window| message.contains(window.iter().collect::<String>().as_str()))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid_json(text: &str) -> Value {
        decode_body(Some("application/json"), text.as_bytes())
            .unwrap_err()
            .body()
    }

    #[test]
    fn json_that_does_not_parse_is_reported_as_python_reports_it() {
        let cases = [
            (r#"{"name": "#, 9, "Expecting value"),
            (
                r#"{"name": "a",}"#,
                13,
                "Expecting property name enclosed in double quotes",
            ),
            (r#"{"name": "a"} x"#, 14, "Extra data"),
            (r#"{"name" "a"}"#, 8, "Expecting ':' delimiter"),
            (r#"{"name": "a" "b": 1}"#, 13, "Expecting ',' delimiter"),
            (
                r#"{name: 1}"#,
                1,
                "Expecting property name enclosed in double quotes",
            ),
            (r#"[1,]"#, 3, "Expecting value"),
            (r#"{"name": "abc"#, 9, "Unterminated string starting at"),
            (
                r#"{"#,
                1,
                "Expecting property name enclosed in double quotes",
            ),
            (r#"{"a""#, 4, "Expecting ':' delimiter"),
            (r#"{"a": 1"#, 7, "Expecting ',' delimiter"),
        ];
        for (text, position, reason) in cases {
            assert_eq!(
                invalid_json(text),
                json!({"detail": [{"type": "json_invalid", "loc": ["body", position], "msg": "JSON decode error",
                    "input": {}, "ctx": {"error": reason}}]}),
                "{text}"
            );
        }
    }

    #[test]
    fn a_time_no_datetime_holds_is_refused_as_the_hosted_api_refuses_it() {
        let after = "dates after 9999 are not supported as unix timestamps";
        let before = "dates before 0000 are not supported as unix timestamps";
        for (value, reason) in [
            // Unix time in microseconds.
            (json!(1_766_200_000_000_000_i64), after),
            (json!(1e20), after),
            (json!(-1e14), before),
            (json!(-62_135_596_801_000_i64), "year 0 is out of range"),
            (json!("0000-01-01T00:00:00Z"), "year 0 is out of range"),
        ] {
            let mut issues = Issues::new();
            assert_eq!(datetime(&mut issues, &Path::body(), &value), None);
            assert_eq!(
                ApiError::validation(issues.into_vec()).body(),
                json!({ "detail": [{
                    "type": "datetime_parsing", "loc": ["body"], "input": value,
                    "msg": format!("Input should be a valid datetime, {reason}"),
                    "ctx": { "error": reason },
                }] })
            );
        }
    }

    #[test]
    fn a_time_that_needs_its_offset_is_asked_for_it_before_its_year_is_checked() {
        let refused = |value: Value| {
            let mut issues = Issues::new();
            let read = aware_datetime(&mut issues, &Path::body(), &value);
            assert_eq!(read, None, "{value}");
            let body = ApiError::validation(issues.into_vec()).body();
            assert_eq!(body["detail"].as_array().unwrap().len(), 1, "{value}");
            body["detail"][0].clone()
        };
        for text in ["0000-01-01", "0000-01-01T00:00:00", "2027-01-01T00:00:00"] {
            assert_eq!(
                refused(json!(text)),
                json!({"type": "timezone_aware", "loc": ["body"], "input": text,
                    "msg": "Input should have timezone info"})
            );
        }
        for (value, kind) in [
            (json!("0000-01-01T00:00:00Z"), "datetime_parsing"),
            (json!("-62135596801000"), "datetime_parsing"),
            (json!(-62_135_596_801_000_i64), "datetime_parsing"),
            (json!("0000-02-30"), "datetime_from_date_parsing"),
            (json!(true), "datetime_type"),
        ] {
            assert_eq!(refused(value.clone())["type"], kind, "{value}");
        }
        for value in [json!("2027-01-01T00:00:00+02:00"), json!(1_830_000_000)] {
            let mut issues = Issues::new();
            assert!(aware_datetime(&mut issues, &Path::body(), &value).is_some());
            assert!(issues.is_empty(), "{value}");
        }
    }

    #[test]
    fn a_body_is_json_only_for_a_json_content_type_or_none() {
        assert_eq!(decode_body(None, b"{}").unwrap(), Some(json!({})));
        assert_eq!(
            decode_body(Some("application/vnd.x+json; charset=utf-8"), b"[1]").unwrap(),
            Some(json!([1]))
        );
        assert_eq!(
            decode_body(Some("text/plain"), b"{\"a\": 1}").unwrap(),
            Some(json!("{\"a\": 1}"))
        );
        assert_eq!(decode_body(Some("application/json"), b"").unwrap(), None);
    }

    #[test]
    fn enum_values_are_listed_as_the_hosted_api_lists_them() {
        assert_eq!(expected_values(&["a"]), "'a'");
        assert_eq!(expected_values(&["a", "b"]), "'a' or 'b'");
        assert_eq!(expected_values(&["a", "b", "c"]), "'a', 'b' or 'c'");
    }

    #[test]
    fn query_parameters_are_read_as_the_hosted_api_reads_them() {
        let values = query_values(Some(
            "limit=+5&active_only=YES&active_only=0&page=-1&big=99999999999999999999",
        ));
        let mut issues = Issues::new();
        assert_eq!(
            query_int(&mut issues, "limit", &values, 20, Some(1), Some(100)),
            5
        );
        assert!(!query_bool(&mut issues, "active_only", &values, true));
        assert!(issues.is_empty());
        query_int(&mut issues, "page", &values, 0, Some(0), None);
        query_int(&mut issues, "big", &values, 0, None, Some(100));
        let problems: Vec<Value> = issues.into_vec().iter().map(Issue::to_json).collect();
        assert_eq!(problems[0]["type"], "greater_than_equal");
        assert_eq!(problems[1]["type"], "less_than_equal");
    }

    /// What Pydantic 2.13.4 (pydantic-core 2.46.4), the hosted API's, reads as an `int` query
    /// parameter, and what it refuses with `int_parsing`.
    #[test]
    fn integers_are_read_as_pydantic_s_lax_int_reads_them() {
        let read = [
            ("24", 24),
            ("24.0", 24),
            ("24.00", 24),
            ("1_0", 10),
            ("1_0.0", 10),
            ("1_000.000", 1000),
            ("1_2_3", 123),
            ("0_1", 1),
            ("00_1", 1),
            ("0024", 24),
            ("+24", 24),
            ("+24.0", 24),
            ("-24.0", -24),
            ("-1_0", -10),
            ("-0", 0),
            ("-0.0", 0),
            ("00.00", 0),
            (" 24 ", 24),
            ("\t24\n", 24),
            ("24.0 ", 24),
            ("24\u{a0}", 24),
            ("\u{3000}24", 24),
            ("24\u{b}", 24),
            ("9223372036854775807", i64::MAX),
            ("99999999999999999999", i64::MAX),
            ("9_223_372_036_854_775_808", i64::MAX),
            ("-9223372036854775808", i64::MIN),
            ("-99999999999999999999.0", i64::MIN),
        ];
        for (text, number) in read {
            assert_eq!(lax_int(text), Some(number), "{text:?}");
        }
        let refused = [
            "",
            " ",
            "+",
            "-",
            "++1",
            "1+",
            "+_1",
            "-_1",
            "1_+2",
            "_10",
            "10_",
            "1__0",
            "24.",
            ".5",
            ".0",
            "-.0",
            "+.0",
            "24.5",
            "24.0.0",
            "24..0",
            "1_0.0_0",
            "24.0_0",
            "1._0",
            "1.0_",
            "_1.0",
            "1_.0",
            "24 .0",
            "24 0",
            "2.4e1",
            "24e0",
            "1e3",
            "1.0e0",
            "0x18",
            "0b11",
            "0o7",
            "nan",
            "inf",
            "１２",
            "٢٤",
            "\u{200b}24",
            "24\u{1c}",
            "24.00000000000000000000001",
        ];
        for text in refused {
            assert_eq!(lax_int(text), None, "{text:?}");
        }
        // The bounds still apply to what is read, and a refusal echoes the text as sent.
        let values = query_values(Some("window_hours=2161.0&limit=1_0&page=24.5"));
        let mut issues = Issues::new();
        assert_eq!(
            query_int(&mut issues, "limit", &values, 10, Some(1), Some(50)),
            10
        );
        query_int(
            &mut issues,
            "window_hours",
            &values,
            720,
            Some(1),
            Some(2160),
        );
        query_int(&mut issues, "page", &values, 0, Some(0), None);
        let problems: Vec<Value> = issues.into_vec().iter().map(Issue::to_json).collect();
        assert_eq!(problems[0]["type"], "less_than_equal");
        assert_eq!(problems[0]["input"], "2161.0");
        assert_eq!(problems[1]["type"], "int_parsing");
        assert_eq!(problems[1]["input"], "24.5");
    }

    #[test]
    fn names_and_environments_must_be_exact_and_printable() {
        assert!(exact_printable("checkout-api"));
        assert!(exact_printable("prod eu"));
        assert!(!exact_printable(" checkout"));
        assert!(!exact_printable("checkout\n"));
        assert!(!exact_printable("a\u{200b}b"));
        assert!(!exact_printable("a\u{a0}b"));
    }

    fn problem(loc: &[&str], msg: &str, input: Value) -> Issue {
        Issue {
            kind: "value_error".into(),
            loc: loc.iter().map(|part| Loc::from(*part)).collect(),
            msg: msg.into(),
            input,
            ctx: None,
        }
    }

    #[test]
    fn a_422_never_repeats_a_secret() {
        let body = json!({"name": "", "deliveryConfigs": [{"type": "webhook", "config": {
            "url": "https://hooks.example.com/x", "hmacSecret": "whsec-signing",
            "headers": {"Authorization": "Bearer tok-1234", "X-Count": 7}}},
            {"type": "slack", "config": {"channel": "#a", "bot_token": "xoxb-token"}}]});
        let mut issues = vec![
            // The whole body of a body-level problem.
            problem(
                &["body"],
                "Value error, name must not be blank",
                body.clone(),
            ),
            // At a secret, and at a header's value.
            problem(
                &["body", "deliveryConfigs", "0", "config", "hmac_secret"],
                "bad",
                json!(12345),
            ),
            problem(
                &[
                    "body",
                    "deliveryConfigs",
                    "0",
                    "config",
                    "headers",
                    "Authorization",
                ],
                "Value error, Bearer tok-1234 has a control character",
                json!("Bearer tok-1234"),
            ),
            // A header's name stays, as does the header map's shape.
            problem(
                &[
                    "body",
                    "deliveryConfigs",
                    "0",
                    "config",
                    "headers",
                    "X-Name",
                    "[key]",
                ],
                "bad name",
                json!("X-Name"),
            ),
            problem(
                &["body", "deliveryConfigs", "0", "config", "headers"],
                "too many",
                json!({"X-One": "value-one-secret"}),
            ),
            // A body that was not JSON, and a message that quotes a secret from another problem.
            problem(&["body"], "not an object", json!(body.to_string())),
            problem(
                &["body"],
                "not an object",
                json!(format!("not json {body}")),
            ),
            problem(&["body", "name"], "xoxb-token is not a name", json!("")),
        ];
        mask_secrets(&mut issues);
        let answer = serde_json::to_string(&issues).unwrap();
        for secret in [
            "whsec-signing",
            "Bearer tok-1234",
            "xoxb-token",
            "12345",
            "value-one-secret",
        ] {
            assert!(!answer.contains(secret), "{secret} in {answer}");
        }
        let config = &issues[0].input["deliveryConfigs"][0]["config"];
        assert_eq!(config["hmacSecret"], MASK);
        assert_eq!(
            config["headers"],
            json!({"Authorization": MASK, "X-Count": MASK})
        );
        assert_eq!(config["url"], "https://hooks.example.com/x");
        assert_eq!(
            issues[0].input["deliveryConfigs"][1]["config"]["bot_token"],
            MASK
        );
        assert_eq!(issues[0].input["name"], "");
        assert_eq!(issues[1].input, json!(MASK));
        assert_eq!(
            issues[2].msg,
            format!("Value error, {MASK} has a control character")
        );
        assert_eq!(issues[3].input, json!("X-Name"));
        assert_eq!(issues[4].input, json!({"X-One": MASK}));
        assert_eq!(issues[6].input, json!(MASK));
        assert_eq!(issues[7].msg, format!("{MASK} is not a name"));

        // The same masking over a recorded answer, where a problem without an input stays so.
        let mut recorded = json!({"detail": [
            {"type": "missing", "loc": ["body", "name"], "msg": "Field required", "input": body},
            {"type": "value_error", "loc": ["body", "headers", "A"], "msg": "bad"}]});
        mask_secrets_in_body(&mut recorded);
        assert_eq!(
            recorded["detail"][0]["input"]["deliveryConfigs"][0]["config"]["hmacSecret"],
            MASK
        );
        assert_eq!(
            recorded["detail"][1],
            json!({"type": "value_error", "loc": ["body", "headers", "A"], "msg": "bad"})
        );
    }

    #[test]
    fn the_receivers_secret_fields_are_masked_as_the_servers_own() {
        let body = json!({"deliveryConfigs": [{"type": "pager", "config": {
            "service": "checkout", "pager_key": "pk-made-up-key",
            "contacts": ["lead@pager.test"]}}]});
        let issues = || {
            vec![
                problem(&["body"], "pk-made-up-key is not a key", body.clone()),
                problem(
                    &["body", "deliveryConfigs", "0", "config", "pager_key"],
                    "bad",
                    json!("pk-made-up-key"),
                ),
                problem(&["body"], "not an object", json!(body.to_string())),
                problem(&["body"], "not an object", json!("pager_key=x")),
            ]
        };
        let fields = ["pager_key".to_owned(), "contacts".to_owned(), String::new()];
        let mut masked = issues();
        mask_secrets_with(&mut masked, &fields);
        let answer = serde_json::to_string(&masked).unwrap();
        for secret in ["pk-made-up-key", "lead@pager.test"] {
            assert!(!answer.contains(secret), "{secret} in {answer}");
        }
        assert_eq!(
            masked[0].input["deliveryConfigs"][0]["config"],
            json!({"service": "checkout", "pager_key": MASK, "contacts": MASK})
        );
        assert_eq!(masked[0].msg, format!("{MASK} is not a key"));
        assert_eq!(masked[1].input, json!(MASK));
        assert_eq!(masked[3].input, json!(MASK));

        // Without fields, the masking is the server's own: nothing else changes.
        let mut own = issues();
        let mut without = issues();
        mask_secrets(&mut own);
        mask_secrets_with(&mut without, &[]);
        assert_eq!(own, without);
        assert_eq!(own, issues());
    }
}
