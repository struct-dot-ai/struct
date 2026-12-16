//! Keep source slices for spelling and reconstruction. Character coordinates
//! are independent of byte offsets, including on the unbounded fallback path.
use super::{FilterVariable, VariablePosition};
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Field,
    Variable,
    String,
    Number,
    Bool,
    Other,
    Bad,
    Op,
    And,
    Or,
    Not,
    In,
    Between,
    Pattern,
    Exists,
    Function,
    Search,
    Catalog,
    Left,
    Right,
    Open,
    Close,
    Comma,
    End,
}

#[derive(Clone, Copy)]
pub(super) struct Token<'a> {
    pub kind: Kind,
    pub raw: &'a str,
    pub byte: usize,
    pub pos: usize,
}

impl Token<'_> {
    pub fn end(self) -> usize {
        self.byte + self.raw.len()
    }
    pub fn variable(self) -> Option<FilterVariable> {
        if self.kind != Kind::Field {
            return None;
        }
        let name = self.raw.strip_prefix('$')?;
        if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        Some(FilterVariable {
            name: name.into(),
            start: self.pos,
            end: self.pos + self.raw.len(),
            position: VariablePosition::Unparsed,
        })
    }
}

fn initial(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '_' | '$' | '#' | '@' | '{')
}
fn digits(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_ascii_digit())
}
fn field_length(s: &str) -> usize {
    if !s.starts_with(initial) {
        return 0;
    }
    let mut rest = s;
    loop {
        rest = rest.trim_start_matches(|c: char| {
            initial(c) || c.is_ascii_digit() || matches!(c, '}' | ':' | '-' | '/')
        });
        loop {
            if let Some(next) = rest.strip_prefix("[]").or_else(|| rest.strip_prefix("[*]")) {
                rest = next;
            } else if let Some(next) = rest.strip_prefix('.') {
                if next.starts_with(initial) {
                    rest = next;
                    break;
                }
                if next.starts_with(|c: char| c.is_ascii_digit()) {
                    rest = digits(next);
                    continue;
                }
                return s.len() - rest.len();
            } else {
                return s.len() - rest.len();
            }
        }
    }
}

fn number(s: &str) -> bool {
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    let mut rest = digits(body);
    let whole = body.len() != rest.len();
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = digits(fraction);
        if !whole && fraction.len() == rest.len() {
            return false;
        }
    } else if !whole {
        return false;
    }
    if let Some(exponent) = rest.strip_prefix(['e', 'E']) {
        let exp = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        return !exp.is_empty() && digits(exp).is_empty();
    }
    rest.is_empty()
}

fn keyword(word: &str) -> Kind {
    use Kind::*;
    if word.len() > 8 {
        return Field;
    }
    match word.to_ascii_uppercase().as_str() {
        "TRUE" | "FALSE" => Bool,
        "AND" => And,
        "OR" => Or,
        "NOT" => Not,
        "EXIST" | "EXISTS" => Exists,
        "IN" => In,
        "BETWEEN" => Between,
        "LIKE" | "ILIKE" | "REGEXP" | "CONTAIN" | "CONTAINS" => Pattern,
        "SEARCH" => Search,
        "HAS" | "HASALL" | "HASANY" | "HASTOKEN" => Function,
        "CATALOG" => Catalog,
        _ => Field,
    }
}

pub(super) fn boundary(c: char) -> bool {
    is_space(c)
        || matches!(
            c,
            '(' | ')' | '[' | ']' | ',' | '=' | '!' | '<' | '>' | '\'' | '"'
        )
}

pub(super) struct Lexer<'a> {
    rest: &'a str,
    byte: usize,
    pos: usize,
}
impl<'a> Lexer<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            rest: text,
            byte: 0,
            pos: 0,
        }
    }
    fn take(&mut self, n: usize, kind: Kind) -> Token<'a> {
        let raw = self.rest.get(..n).unwrap_or(self.rest);
        let token = Token {
            kind,
            raw,
            byte: self.byte,
            pos: self.pos,
        };
        self.byte += raw.len();
        self.pos += raw.chars().count();
        self.rest = self.rest.get(raw.len()..).unwrap_or_default();
        token
    }
    pub fn scan(&mut self) -> Token<'a> {
        use Kind::*;
        let skip = self.rest.len() - self.rest.trim_start_matches(is_space).len();
        self.take(skip, Other);
        let s = self.rest;
        let Some(c) = s.chars().next() else {
            return self.take(0, End);
        };
        if matches!(c, '\'' | '"') {
            let mut chars = s.char_indices().skip(1);
            while let Some((idx, ch)) = chars.next() {
                if ch == c {
                    return self.take(idx + 1, String);
                }
                if ch == '\\' {
                    if let Some((at, escaped @ ('\0' | '\u{10ffff}'))) = chars.next() {
                        return self.take(at + escaped.len_utf8(), Bad);
                    }
                }
            }
            return self.take(s.len(), Bad);
        }
        if matches!(s.get(..2), Some("==" | "!=" | "<>" | "<=" | ">=")) {
            return self.take(2, Op);
        }
        let kind = match c {
            '(' => Left,
            ')' => Right,
            '[' => Open,
            ']' => Close,
            ',' => Comma,
            '=' | '<' | '>' => Op,
            '!' => return self.take(1 + s.chars().nth(1).map_or(0, char::len_utf8), Bad),
            _ => {
                let len = s.find(boundary).unwrap_or(s.len());
                let field = field_length(s);
                if field >= len {
                    return self.take(field, keyword(s.get(..field).unwrap_or_default()));
                }
                let raw = s.get(..len).unwrap_or_default();
                return self.take(len, if number(raw) { Number } else { Other });
            }
        };
        self.take(1, kind)
    }
}
