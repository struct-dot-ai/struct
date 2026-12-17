use std::collections::HashMap;

use ring::digest::{digest, SHA256};
use struct_ql::json::{Json, ParseFailure, MAX_NESTING};

use super::model::Issue;

/// The longest document, in characters.
pub const MAX_TEXT_CHARS: usize = 500_000;
/// The header fields Struct sets or ignores: left out of the content hash and of diffs.
pub const SERVER_HEADER_KEYS: [&str; 6] = [
    "version",
    "saved_at",
    "link",
    "owner",
    "visibility",
    "author",
];
const MAX_SURROGATE_POINTERS: usize = 20;
const SURROGATE_PROBLEM: &str = "The text has an unpaired UTF-16 surrogate (an escape like \\ud83d without its pair). Write the character itself, or its complete surrogate pair.";
const TOO_DEEP: &str = "The document nests too deeply. Dashboards nest at most 32 levels.";
const PAST_128_BITS: &str = "The document holds an integer past 128 bits, which Struct can't read exactly. Write a smaller number.";

/// Why the text can't be kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Longer than [`MAX_TEXT_CHARS`] (413 `dashboard_too_large`).
    TooLarge(String),
    /// Not a document Struct can keep (422 `dashboard_invalid`).
    Invalid(Vec<Issue>),
}

/// Parse a document's text, or say why it can't be kept.
pub fn parse(text: &str) -> Result<Json, Refused> {
    let length = text.chars().count();
    if length > MAX_TEXT_CHARS {
        return Err(Refused::TooLarge(format!(
            "The document is {} characters; dashboards hold at most {}.",
            grouped(length),
            grouped(MAX_TEXT_CHARS)
        )));
    }
    let invalid = |problem: String| Err(Refused::Invalid(vec![Issue::new("", problem)]));
    let chars: Vec<char> = text.chars().collect();
    match Json::parse_typed(text) {
        Ok(surface) => {
            refuse_nul_metadata(&surface)?;
            Ok(surface)
        }
        Err(ParseFailure::Python(error)) => {
            let until = python_error_position(&error).unwrap_or(chars.len());
            match flat_scan(&chars, until).constant {
                Some(constant) => invalid(format!(
                    "The document isn't valid JSON: {constant} is not JSON."
                )),
                None => invalid(format!("The document isn't valid JSON: {error}.")),
            }
        }
        Err(ParseFailure::Port(_)) => {
            let scan = flat_scan(&chars, chars.len());
            if let Some(constant) = scan.constant {
                return invalid(format!(
                    "The document isn't valid JSON: {constant} is not JSON."
                ));
            }
            if scan.deepest > MAX_NESTING {
                return invalid(TOO_DEEP.to_owned());
            }
            let pointers = Tree {
                chars: &chars,
                at: 0,
            }
            .value()
            .map(|node| {
                let mut pointers = Vec::new();
                surrogate_paths(&node, &mut Vec::new(), &mut pointers);
                pointers
            })
            .unwrap_or_default();
            if !pointers.is_empty() {
                return Err(Refused::Invalid(
                    pointers
                        .into_iter()
                        .map(|at| Issue::new(at, SURROGATE_PROBLEM))
                        .collect(),
                ));
            }
            invalid(PAST_128_BITS.to_owned())
        }
    }
}

/// `title` and `folder` are copied into text columns, which PostgreSQL can't give a NUL character.
fn refuse_nul_metadata(surface: &Json) -> Result<(), Refused> {
    let bad: Vec<Issue> = ["title", "folder"]
        .into_iter()
        .filter(|key| {
            surface
                .get(key)
                .and_then(Json::as_str)
                .is_some_and(|s| s.contains('\0'))
        })
        .map(|key| {
            Issue::new(
                format!("/{key}"),
                format!("'{key}' can't contain a NUL character (\\u0000). Remove it."),
            )
        })
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(Refused::Invalid(bad))
    }
}

/// `f"{n:,}"`.
pub fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn python_error_position(error: &str) -> Option<usize> {
    let start = error.rfind("(char ")? + "(char ".len();
    let end = error[start..].find(')')? + start;
    error[start..end].parse().ok()
}

struct Flat {
    constant: Option<&'static str>,
    deepest: usize,
}

fn flat_scan(chars: &[char], until: usize) -> Flat {
    let starts = |at: usize, word: &str| {
        word.chars()
            .enumerate()
            .all(|(i, c)| chars.get(at + i) == Some(&c))
    };
    let (mut depth, mut deepest, mut in_string) = (0usize, 0usize, false);
    let mut i = 0;
    while i < until.min(chars.len()) {
        let c = chars[i];
        if in_string {
            match c {
                '\\' => i += 1,
                '"' => in_string = false,
                _ => {}
            }
        } else {
            let constant = match c {
                '"' => {
                    in_string = true;
                    None
                }
                '[' | '{' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                    None
                }
                ']' | '}' => {
                    depth = depth.saturating_sub(1);
                    None
                }
                'N' if starts(i, "NaN") => Some("NaN"),
                'I' if starts(i, "Infinity") => Some("Infinity"),
                '-' if starts(i + 1, "Infinity") => Some("-Infinity"),
                _ => None,
            };
            if constant.is_some() {
                return Flat { constant, deepest };
            }
        }
        i += 1;
    }
    Flat {
        constant: None,
        deepest,
    }
}

enum Node {
    Other,
    Text(bool),
    List(Vec<Node>),
    Map(Vec<(Vec<u16>, Node)>),
}

struct Tree<'a> {
    chars: &'a [char],
    at: usize,
}

impl Tree<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.at += 1;
        }
    }

    fn value(&mut self) -> Option<Node> {
        self.space();
        match self.peek()? {
            '{' => {
                self.at += 1;
                let mut entries: Vec<(Vec<u16>, Node)> = Vec::new();
                let mut places: HashMap<Vec<u16>, usize> = HashMap::new();
                self.space();
                if self.peek()? == '}' {
                    self.at += 1;
                    return Some(Node::Map(entries));
                }
                loop {
                    self.space();
                    let key = self.string()?;
                    self.space();
                    if self.peek()? != ':' {
                        return None;
                    }
                    self.at += 1;
                    let item = self.value()?;
                    match places.get(&key) {
                        Some(&place) => entries[place].1 = item,
                        None => {
                            places.insert(key.clone(), entries.len());
                            entries.push((key, item));
                        }
                    }
                    self.space();
                    match self.peek()? {
                        ',' => self.at += 1,
                        '}' => {
                            self.at += 1;
                            return Some(Node::Map(entries));
                        }
                        _ => return None,
                    }
                }
            }
            '[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.peek()? == ']' {
                    self.at += 1;
                    return Some(Node::List(items));
                }
                loop {
                    items.push(self.value()?);
                    self.space();
                    match self.peek()? {
                        ',' => self.at += 1,
                        ']' => {
                            self.at += 1;
                            return Some(Node::List(items));
                        }
                        _ => return None,
                    }
                }
            }
            '"' => self
                .string()
                .map(|units| Node::Text(has_lone_surrogate(&units))),
            _ => {
                while !matches!(
                    self.peek(),
                    None | Some(',' | ']' | '}' | ' ' | '\t' | '\n' | '\r')
                ) {
                    self.at += 1;
                }
                Some(Node::Other)
            }
        }
    }

    fn string(&mut self) -> Option<Vec<u16>> {
        if self.peek()? != '"' {
            return None;
        }
        self.at += 1;
        let mut units = Vec::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                '"' => return Some(units),
                '\\' => {
                    let escaped = self.peek()?;
                    self.at += 1;
                    let unit = match escaped {
                        'b' => 0x08,
                        'f' => 0x0c,
                        'n' => 0x0a,
                        'r' => 0x0d,
                        't' => 0x09,
                        'u' => {
                            let hex: String =
                                self.chars.get(self.at..self.at + 4)?.iter().collect();
                            self.at += 4;
                            u16::from_str_radix(&hex, 16).ok()?
                        }
                        other => {
                            let mut buffer = [0u16; 2];
                            units.extend_from_slice(other.encode_utf16(&mut buffer));
                            continue;
                        }
                    };
                    units.push(unit);
                }
                other => {
                    let mut buffer = [0u16; 2];
                    units.extend_from_slice(other.encode_utf16(&mut buffer));
                }
            }
        }
    }
}

fn has_lone_surrogate(units: &[u16]) -> bool {
    char::decode_utf16(units.iter().copied()).any(|c| c.is_err())
}

/// A key as a pointer writes it: a lone surrogate as its escape (`\\ud800`), so the pointer can go
/// back in a JSON answer.
fn printable(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|c| match c {
            Ok(c) => c.to_string(),
            Err(error) => format!("\\u{:04x}", error.unpaired_surrogate()),
        })
        .collect()
}

/// One step of the way to a value: an object's key or an array's index.
enum Step<'a> {
    Key(&'a [u16]),
    Index(usize),
}

/// The pointer of the value `path` leads to; the document itself is `/`.
fn pointer_of(path: &[Step<'_>]) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    let mut pointer = String::new();
    for step in path {
        pointer.push('/');
        match step {
            Step::Key(key) => {
                pointer.push_str(&printable(key).replace('~', "~0").replace('/', "~1"));
            }
            Step::Index(index) => pointer.push_str(&index.to_string()),
        }
    }
    pointer
}

/// The pointers of the strings and keys holding a lone surrogate, in the document's order, until
/// `out` holds [`MAX_SURROGATE_POINTERS`]. The walk keeps only the steps to where it is and writes
/// a pointer for each one it reports, so no prefix is copied for the values in between.
fn surrogate_paths<'a>(node: &'a Node, path: &mut Vec<Step<'a>>, out: &mut Vec<String>) {
    match node {
        Node::Other => {}
        Node::Text(lone) => {
            if *lone {
                out.push(pointer_of(path));
            }
        }
        Node::Map(entries) => {
            for (key, item) in entries {
                if out.len() >= MAX_SURROGATE_POINTERS {
                    return;
                }
                path.push(Step::Key(key));
                if has_lone_surrogate(key) {
                    out.push(pointer_of(path));
                } else {
                    surrogate_paths(item, path, out);
                }
                path.pop();
            }
        }
        Node::List(items) => {
            for (index, item) in items.iter().enumerate() {
                if out.len() >= MAX_SURROGATE_POINTERS {
                    return;
                }
                path.push(Step::Index(index));
                surrogate_paths(item, path, out);
                path.pop();
            }
        }
    }
}

pub fn content_hash(surface: &Json) -> String {
    let body = match surface {
        Json::Object(items) => Json::Object(
            items
                .iter()
                .filter(|(key, _)| !SERVER_HEADER_KEYS.contains(&key.as_str()))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    };
    sha256_hex(&body.python_dumps(true, false, true).unwrap_or_default())
}

pub fn sha256_hex(text: &str) -> String {
    digest(&SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn dumps_indented(value: &Json) -> String {
    let mut out = String::new();
    write_indented(value, 0, &mut out);
    out
}

fn write_indented(value: &Json, level: usize, out: &mut String) {
    let newline = |level: usize, out: &mut String| {
        out.push('\n');
        out.push_str(&" ".repeat(2 * level));
    };
    match value {
        Json::Object(items) if items.is_empty() => out.push_str("{}"),
        Json::Array(items) if items.is_empty() => out.push_str("[]"),
        Json::Object(items) => {
            out.push('{');
            for (i, (key, item)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(level + 1, out);
                write_string(key, out);
                out.push_str(": ");
                write_indented(item, level + 1, out);
            }
            newline(level, out);
            out.push('}');
        }
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(level + 1, out);
                write_indented(item, level + 1, out);
            }
            newline(level, out);
            out.push(']');
        }
        Json::Str(text) => write_string(text, out),
        other => out.push_str(&other.python_dumps(false, false, true).unwrap_or_default()),
    }
}

fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
