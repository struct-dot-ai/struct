//! Strict JSON for configuration records, accepting and refusing exactly what the Python SDK's
//! record parser did: `json.loads` on the UTF-8 text with no repeated keys, no `NaN` or `Infinity`,
//! finite floats, signed 64-bit integers, and `1` kept apart from `1.0`.
//!
//! It is not `sil-core`'s parser, which refuses lone surrogate escapes and nests only 64 deep.
//! Python's `json` keeps a lone surrogate in the string, and a package must be accepted or refused
//! here as it was there. Nesting is the one exception: see `MAX_DEPTH`. Strings are kept as WTF-8, so a
//! lone surrogate survives and compares the way the Python string does.
//!
//! Parsing is iterative and values live in one flat arena, so a deep document can't overflow the
//! stack while it is parsed, compared or dropped.
#![forbid(unsafe_code)]

use std::collections::HashMap;

/// A JSON string as WTF-8: UTF-8 that may also hold a lone surrogate, as a Python `str` can.
pub type Text = Box<[u8]>;

/// The deepest nesting accepted. CPython's `json` has no fixed limit: it stops where its C recursion
/// budget runs out, about 1,500 levels on 3.12.0–3.12.2 and about 9,995 later, less from a deep
/// caller. So no fixed number matches it. This one is below all of them, so nothing Python refused
/// is accepted here; records nest a few dozen levels, and definitions at most 64.
pub const MAX_DEPTH: usize = 1_000;

/// A parsed value. Containers hold a range of `Doc::items` or `Doc::entries`.
#[derive(Debug, Clone)]
pub enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Text),
    Array { start: usize, len: usize },
    Object { start: usize, len: usize },
}

/// One parsed document. The root is the last node.
#[derive(Debug, Default)]
pub struct Doc {
    nodes: Vec<Node>,
    items: Vec<usize>,
    entries: Vec<(Text, usize)>,
}

impl Doc {
    pub fn root(&self) -> usize {
        self.nodes.len().saturating_sub(1)
    }

    pub fn node(&self, index: usize) -> Option<&Node> {
        self.nodes.get(index)
    }

    /// The value under `key` when `object` is an object, as Python's `dict.get`.
    pub fn get(&self, object: usize, key: &[u8]) -> Option<usize> {
        match self.nodes.get(object)? {
            Node::Object { start, len } => self
                .entries
                .get(*start..start.saturating_add(*len))?
                .iter()
                .find(|(name, _)| name.as_ref() == key)
                .map(|(_, value)| *value),
            _ => None,
        }
    }

    pub fn is_object(&self, index: usize) -> bool {
        matches!(self.nodes.get(index), Some(Node::Object { .. }))
    }

    /// The array's items, or None when `index` isn't an array.
    pub fn array(&self, index: usize) -> Option<&[usize]> {
        match self.nodes.get(index)? {
            Node::Array { start, len } => self.items.get(*start..start.saturating_add(*len)),
            _ => None,
        }
    }

    fn object(&self, index: usize) -> Option<&[(Text, usize)]> {
        match self.nodes.get(index)? {
            Node::Object { start, len } => self.entries.get(*start..start.saturating_add(*len)),
            _ => None,
        }
    }

    fn push(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len().saturating_sub(1)
    }
}

/// Whether two values would give the same `json.dumps(value, sort_keys=True)`: the same type, with
/// floats compared by their bits, so `1` differs from `1.0` and `0.0` from `-0.0`.
pub fn same(left: (&Doc, usize), right: (&Doc, usize)) -> bool {
    let (a_doc, b_doc) = (left.0, right.0);
    let mut pending = vec![(left.1, right.1)];
    while let Some((a, b)) = pending.pop() {
        let (Some(a_node), Some(b_node)) = (a_doc.node(a), b_doc.node(b)) else {
            return false;
        };
        match (a_node, b_node) {
            (Node::Null, Node::Null) => {}
            (Node::Bool(x), Node::Bool(y)) if x == y => {}
            (Node::Int(x), Node::Int(y)) if x == y => {}
            (Node::Float(x), Node::Float(y)) if x.to_bits() == y.to_bits() => {}
            (Node::Str(x), Node::Str(y)) if x == y => {}
            (Node::Array { .. }, Node::Array { .. }) => {
                let (Some(x), Some(y)) = (a_doc.array(a), b_doc.array(b)) else {
                    return false;
                };
                if x.len() != y.len() {
                    return false;
                }
                pending.extend(x.iter().copied().zip(y.iter().copied()));
            }
            (Node::Object { .. }, Node::Object { .. }) => {
                let (Some(x), Some(y)) = (a_doc.object(a), b_doc.object(b)) else {
                    return false;
                };
                if x.len() != y.len() {
                    return false;
                }
                // Keys are unique on both sides, so equal sizes and every key found means equal sets.
                let lookup: HashMap<&[u8], usize> = y
                    .iter()
                    .map(|(key, value)| (key.as_ref(), *value))
                    .collect();
                for (key, value) in x {
                    match lookup.get(key.as_ref()) {
                        Some(other) => pending.push((*value, *other)),
                        None => return false,
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

/// Parse one record, or None when Python's strict parser would have refused it.
pub fn parse(input: &[u8]) -> Option<Doc> {
    // Python decodes the bytes first, so invalid UTF-8 (including an encoded surrogate) is refused.
    std::str::from_utf8(input).ok()?;
    Parser {
        input,
        pos: 0,
        doc: Doc::default(),
    }
    .document()
}

enum Frame {
    Array(Vec<usize>),
    Object(Vec<(Text, usize)>, Option<Text>),
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    doc: Doc,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn advance(&mut self, count: usize) {
        self.pos = self.pos.saturating_add(count);
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.advance(1);
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.peek() == Some(byte)).then(|| self.advance(1))
    }

    /// After an opening brace or comma: whitespace, a key, whitespace and a colon.
    fn key(&mut self) -> Option<Text> {
        self.eat(b'"')?;
        let key = self.string()?;
        self.skip_whitespace();
        self.eat(b':')?;
        Some(key)
    }

    fn document(mut self) -> Option<Doc> {
        let mut stack: Vec<Frame> = Vec::new();
        'value: loop {
            self.skip_whitespace();
            let mut done = match self.peek()? {
                open @ (b'{' | b'[') => {
                    if stack.len() >= MAX_DEPTH {
                        return None;
                    }
                    self.advance(1);
                    self.skip_whitespace();
                    if open == b'[' {
                        if self.eat(b']').is_some() {
                            self.doc.push(Node::Array {
                                start: self.doc.items.len(),
                                len: 0,
                            })
                        } else {
                            stack.push(Frame::Array(Vec::new()));
                            continue 'value;
                        }
                    } else if self.eat(b'}').is_some() {
                        self.doc.push(Node::Object {
                            start: self.doc.entries.len(),
                            len: 0,
                        })
                    } else {
                        let key = self.key()?;
                        stack.push(Frame::Object(Vec::new(), Some(key)));
                        continue 'value;
                    }
                }
                b'"' => {
                    self.advance(1);
                    let text = self.string()?;
                    self.doc.push(Node::Str(text))
                }
                b'n' => self.literal(b"null", Node::Null)?,
                b't' => self.literal(b"true", Node::Bool(true))?,
                b'f' => self.literal(b"false", Node::Bool(false))?,
                b'-' | b'0'..=b'9' => {
                    let number = self.number()?;
                    self.doc.push(number)
                }
                _ => return None,
            };
            // A value is complete: hand it to its container, closing containers as they end.
            loop {
                match stack.last_mut() {
                    None => {
                        self.skip_whitespace();
                        return (self.pos == self.input.len()).then_some(self.doc);
                    }
                    Some(Frame::Array(items)) => {
                        items.push(done);
                        self.skip_whitespace();
                        if self.eat(b',').is_some() {
                            continue 'value;
                        }
                        self.eat(b']')?;
                        let Some(Frame::Array(items)) = stack.pop() else {
                            return None;
                        };
                        let start = self.doc.items.len();
                        let len = items.len();
                        self.doc.items.extend(items);
                        done = self.doc.push(Node::Array { start, len });
                    }
                    Some(Frame::Object(entries, key)) => {
                        entries.push((key.take()?, done));
                        self.skip_whitespace();
                        if self.eat(b',').is_some() {
                            self.skip_whitespace();
                            let next = self.key()?;
                            if let Some(Frame::Object(_, key)) = stack.last_mut() {
                                *key = Some(next);
                            }
                            continue 'value;
                        }
                        self.eat(b'}')?;
                        let Some(Frame::Object(entries, _)) = stack.pop() else {
                            return None;
                        };
                        if has_repeated_key(&entries) {
                            return None;
                        }
                        let start = self.doc.entries.len();
                        let len = entries.len();
                        self.doc.entries.extend(entries);
                        done = self.doc.push(Node::Object { start, len });
                    }
                }
            }
        }
    }

    fn literal(&mut self, word: &[u8], node: Node) -> Option<usize> {
        let end = self.pos.checked_add(word.len())?;
        if self.input.get(self.pos..end)? != word {
            return None;
        }
        self.pos = end;
        Some(self.doc.push(node))
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.advance(1);
        }
        self.pos.saturating_sub(start)
    }

    /// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`, as Python's scanner matches it: a fraction
    /// or exponent with no digit isn't part of the number, which leaves a byte nothing accepts.
    fn number(&mut self) -> Option<Node> {
        let start = self.pos;
        self.eat(b'-');
        match self.peek()? {
            b'0' => self.advance(1),
            b'1'..=b'9' => {
                self.digits();
            }
            _ => return None,
        }
        let mut float = false;
        if self.peek() == Some(b'.')
            && matches!(
                self.input.get(self.pos.saturating_add(1)),
                Some(b'0'..=b'9')
            )
        {
            self.advance(1);
            self.digits();
            float = true;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mut after = self.pos.saturating_add(1);
            if matches!(self.input.get(after), Some(b'+' | b'-')) {
                after = after.saturating_add(1);
            }
            if matches!(self.input.get(after), Some(b'0'..=b'9')) {
                self.pos = after;
                self.digits();
                float = true;
            }
        }
        let text = std::str::from_utf8(self.input.get(start..self.pos)?).ok()?;
        if float {
            let value: f64 = text.parse().ok()?;
            value.is_finite().then_some(Node::Float(value))
        } else {
            // A sign and 19 digits at most, then the signed 64-bit range.
            if text.len() > 20 {
                return None;
            }
            text.parse::<i64>().ok().map(Node::Int)
        }
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let digits = self.input.get(at..at.checked_add(4)?)?;
        digits.iter().try_fold(0u32, |value, byte| {
            let digit = char::from(*byte).to_digit(16)?;
            value.checked_mul(16)?.checked_add(digit)
        })
    }

    /// The rest of a string after its opening quote, as WTF-8.
    fn string(&mut self) -> Option<Text> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            let run_start = self.pos;
            while matches!(self.peek(), Some(byte) if byte != b'"' && byte != b'\\' && byte >= 0x20)
            {
                self.advance(1);
            }
            out.extend_from_slice(self.input.get(run_start..self.pos)?);
            match self.peek()? {
                b'"' => {
                    self.advance(1);
                    return Some(out.into_boxed_slice());
                }
                b'\\' => {
                    let escape = *self.input.get(self.pos.saturating_add(1))?;
                    self.advance(2);
                    let byte = match escape {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'/' => b'/',
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'u' => {
                            let code = self.unicode_escape()?;
                            push_wtf8(&mut out, code);
                            continue;
                        }
                        _ => return None,
                    };
                    out.push(byte);
                }
                // A control character: strict mode refuses it.
                _ => return None,
            }
        }
    }

    /// After `\u`: four hex digits, joined with a following `\uDC00`–`\uDFFF` escape when they are a
    /// high surrogate. Any other surrogate stays lone, as Python keeps it.
    fn unicode_escape(&mut self) -> Option<u32> {
        let code = self.hex4(self.pos)?;
        self.advance(4);
        if (0xD800..=0xDBFF).contains(&code)
            && self.input.get(self.pos..self.pos.saturating_add(2)) == Some(b"\\u".as_slice())
        {
            // Python reads these four digits whatever they turn out to be, so bad hex fails here.
            let low = self.hex4(self.pos.saturating_add(2))?;
            if (0xDC00..=0xDFFF).contains(&low) {
                self.advance(6);
                let high_bits = code.checked_sub(0xD800)?.checked_shl(10)?;
                return 0x10000u32
                    .checked_add(high_bits)?
                    .checked_add(low.checked_sub(0xDC00)?);
            }
        }
        Some(code)
    }
}

/// UTF-8's encoding of any code point, surrogates included (which is what makes it WTF-8).
fn push_wtf8(out: &mut Vec<u8>, code: u32) {
    // Each `as u8` keeps only bits the mask or shift has already bounded.
    match code {
        0..=0x7F => out.push(code as u8),
        0x80..=0x7FF => {
            out.extend_from_slice(&[0xC0 | (code >> 6) as u8, 0x80 | (code & 0x3F) as u8])
        }
        0x800..=0xFFFF => out.extend_from_slice(&[
            0xE0 | (code >> 12) as u8,
            0x80 | ((code >> 6) & 0x3F) as u8,
            0x80 | (code & 0x3F) as u8,
        ]),
        _ => out.extend_from_slice(&[
            0xF0 | ((code >> 18) & 0x07) as u8,
            0x80 | ((code >> 12) & 0x3F) as u8,
            0x80 | ((code >> 6) & 0x3F) as u8,
            0x80 | (code & 0x3F) as u8,
        ]),
    }
}

fn has_repeated_key(entries: &[(Text, usize)]) -> bool {
    if entries.len() <= 16 {
        return entries.iter().enumerate().any(|(index, (key, _))| {
            entries
                .iter()
                .skip(index.saturating_add(1))
                .any(|(other, _)| other == key)
        });
    }
    let mut seen = std::collections::HashSet::with_capacity(entries.len());
    !entries.iter().all(|(key, _)| seen.insert(key.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepts(text: &str) -> bool {
        parse(text.as_bytes()).is_some()
    }

    #[test]
    fn refuses_what_python_refused() {
        for bad in [
            "",
            " ",
            "{",
            "[1,]",
            "{\"a\":1,}",
            "{\"a\":1,\"a\":2}",
            "NaN",
            "Infinity",
            "-Infinity",
            "1e400",
            "-1e400",
            "9223372036854775808",
            "-9223372036854775809",
            "01",
            "1.",
            ".5",
            "1e",
            "1e+",
            "-",
            "\"\u{1}\"",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\ud800\\uzzzz\"",
            "nul",
            "true false",
            "{\"a\" 1}",
            "[1 2]",
            "\u{feff}{}",
            "{1:2}",
            "'a'",
            "123456789012345678901",
        ] {
            assert!(!accepts(bad), "accepted {bad:?}");
        }
        assert!(parse(b"\"\xff\"").is_none());
        assert!(
            parse(b"\"\xed\xa0\x80\"").is_none(),
            "an encoded surrogate isn't UTF-8"
        );
    }

    #[test]
    fn accepts_what_python_accepted_and_keeps_number_types() {
        for good in [
            " {} ",
            "[]",
            "[ ]",
            "{ }",
            "\t[1, -0, 1.0, 1e5, 1E-5, -0.0, 1e-400]\r\n",
            "9223372036854775807",
            "-9223372036854775808",
            "\"\\ud800\"",
            "\"\\udc00\\ud800\"",
            "\"\\/\\b\\f\\n\\r\\t\\\"\\\\\"",
            "{\"a\":{\"a\":[null,true,false]}}",
            "\"\u{7f}\"",
        ] {
            assert!(accepts(good), "refused {good:?}");
        }
        let doc = parse(b"[1, 1.0, -0]").unwrap();
        let items = doc.array(doc.root()).unwrap().to_vec();
        assert!(matches!(doc.node(items[0]), Some(Node::Int(1))));
        assert!(matches!(doc.node(items[1]), Some(Node::Float(f)) if *f == 1.0));
        assert!(matches!(doc.node(items[2]), Some(Node::Int(0))));
    }

    #[test]
    fn strings_decode_to_wtf8_and_join_surrogate_pairs() {
        let text = |json: &str| match parse(json.as_bytes()).unwrap().nodes.pop() {
            Some(Node::Str(text)) => text.into_vec(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text("\"\\ud83d\\ude00\""), "😀".as_bytes());
        assert_eq!(text("\"\\ud800\""), [0xED, 0xA0, 0x80]);
        assert_eq!(text("\"\\ud800\\u0041\""), [0xED, 0xA0, 0x80, b'A']);
        assert_eq!(text("\"\\u0061\""), b"a");
        // A key and its escaped spelling are the same key.
        assert!(!accepts("{\"a\":1,\"\\u0061\":2}"));
    }

    #[test]
    fn nesting_stops_at_the_limit_without_recursing() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(accepts(&nested(MAX_DEPTH)));
        assert!(!accepts(&nested(MAX_DEPTH + 1)));
        let objects = format!("{}1{}", "{\"a\":".repeat(MAX_DEPTH), "}".repeat(MAX_DEPTH));
        let doc = parse(objects.as_bytes()).unwrap();
        assert!(same((&doc, doc.root()), (&doc, doc.root())));
        drop(doc);
    }

    #[test]
    fn sameness_follows_canonical_json() {
        let same_text = |a: &str, b: &str| {
            let (x, y) = (parse(a.as_bytes()).unwrap(), parse(b.as_bytes()).unwrap());
            same((&x, x.root()), (&y, y.root()))
        };
        assert!(same_text(
            "{\"a\":1,\"b\":[1.5]}",
            "{ \"b\" : [15e-1], \"a\" : 1 }"
        ));
        assert!(!same_text("1", "1.0"));
        assert!(!same_text("0.0", "-0.0"));
        assert!(!same_text("true", "1"));
        assert!(!same_text("[1,2]", "[2,1]"));
        assert!(!same_text("{\"a\":1}", "{\"a\":1,\"b\":1}"));
        assert!(same_text("\"\\u00e9\"", "\"é\""));
    }
}
