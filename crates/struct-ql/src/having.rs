//! Handwritten HAVING grammar. Token spans keep both byte offsets (for
//! re-reading aggregate calls) and character offsets (for diagnostics).
//!
//! `parse_having` bounds the input, parentheses and operator count before
//! entry. Recursion here only descends into parentheses. Runs of signs,
//! arithmetic operators, logical operators and list items use loops.

use crate::errors::ParseError;
use crate::parse::{
    parse_aggregation, FormulaNode as F, HavingNode as H, Nesting, Unparsed, MAX_NUMBER,
};
use crate::pyfmt::{parse_float, str_repr};

const COMPARISON: &str = "expected a comparison such as count() >= 100";
const OPERAND: &str = "expected an aggregation such as count() or a number";
const QUOTED: &str = "having compares numbers; remove the quotes, e.g. count() >= 100";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Name,
    Number,
    Quoted,
    Bool,
    And,
    Or,
    Not,
    In,
    Sign,
    Product,
    Comparison,
    Open,
    Close,
    Bracket,
    EndBracket,
    Comma,
    Bad,
    End,
}
use Kind::*;

impl Kind {
    fn starts_condition(self) -> bool {
        matches!(self, Name | Number | Quoted | Not | Sign | Open)
    }
}

#[derive(Clone, Copy)]
struct Token<'a> {
    kind: Kind,
    raw: &'a str,
    byte: usize,
    pos: usize,
}

fn word(s: &str) -> Kind {
    match s.to_ascii_lowercase().as_str() {
        "and" => And,
        "or" => Or,
        "not" => Not,
        "in" => In,
        "true" | "false" => Bool,
        _ => Name,
    }
}

fn name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'$' | b'@')
}

fn digits(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_digit).count()
}

fn name_len(s: &str) -> usize {
    let mut segment = s;
    loop {
        let n = if segment.bytes().next().is_some_and(name_start) {
            segment
                .bytes()
                .take_while(|b| name_start(*b) || b.is_ascii_digit())
                .count()
        } else {
            digits(segment)
        };
        let mut rest = segment.get(n..).unwrap_or_default();
        while let Some(after) = rest.strip_prefix("[]").or_else(|| rest.strip_prefix("[*]")) {
            rest = after;
        }
        match rest.strip_prefix('.') {
            Some(after)
                if after
                    .bytes()
                    .next()
                    .is_some_and(|b| name_start(b) || b.is_ascii_digit()) =>
            {
                segment = after
            }
            _ => return s.len() - rest.len(),
        }
    }
}

fn number_len(s: &str) -> usize {
    let mut len = digits(s);
    if let Some(after) = s.get(len..).and_then(|r| r.strip_prefix('.')) {
        let fraction = digits(after);
        if len + fraction == 0 {
            return 0;
        }
        len += 1 + fraction;
    }
    if let Some(exp) = s.get(len..).and_then(|r| r.strip_prefix(['e', 'E'])) {
        let body = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        let n = digits(body);
        if n > 0 {
            len = s.len() - body.len() + n;
        }
    }
    len
}

fn scan(s: &str, ch: char) -> (Kind, usize) {
    match ch {
        '(' => return (Open, 1),
        ')' => return (Close, 1),
        '[' => return (Bracket, 1),
        ']' => return (EndBracket, 1),
        ',' => return (Comma, 1),
        '+' | '-' => return (Sign, 1),
        '*' | '/' | '%' => return (Product, 1),
        _ if matches!(s.get(..2), Some("==" | "!=" | "<>" | "<=" | ">=")) => {
            return (Comparison, 2)
        }
        '=' | '<' | '>' => return (Comparison, 1),
        '0'..='9' | '.' => {
            let n = number_len(s);
            if n > 0 {
                return (Number, n);
            }
        }
        '\'' | '"' => {
            let mut chars = s.char_indices().skip(1);
            while let Some((i, c)) = chars.next() {
                if c == ch {
                    return (Quoted, i + 1);
                }
                // Escapes exclude the two endpoints of the scalar range.
                // Both are valid literal characters in either quote style.
                if c == '\\' && matches!(chars.next(), Some((_, '\0' | '\u{10ffff}'))) {
                    break;
                }
            }
        }
        _ if ch.is_ascii() && name_start(ch as u8) => {
            let n = name_len(s);
            return (word(s.get(..n).unwrap_or_default()), n);
        }
        _ => {}
    }
    (Bad, ch.len_utf8())
}

fn lex(text: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    let mut pos = 0;
    while let Some(c) = rest.chars().next() {
        if matches!(c, ' ' | '\n' | '\r' | '\t') {
            rest = rest.get(1..).unwrap_or_default();
            pos += 1;
            continue;
        }
        let (kind, n) = scan(rest, c);
        let Some((raw, after)) = rest.split_at_checked(n) else {
            break;
        };
        tokens.push(Token {
            kind,
            raw,
            byte: text.len() - rest.len(),
            pos,
        });
        if kind == Bad {
            break;
        }
        rest = after;
        pos += raw.chars().count();
    }
    tokens
}

// Arithmetic uses the same precedence everywhere. Its context controls
// which tokens can follow the expression when a delimiter is missing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
    // A product after binary + or - could begin an implicit condition.
    AfterSign,
    // Parenthesized arithmetic within the right operand.
    Nested,
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Token<'a>>,
    end: Token<'a>,
    at: usize,
    // Validate leaves as we go, but grammar errors take priority over these.
    validation: Option<ParseError>,
    alternate: Option<(Side, CallError)>,
    // A failed implicit AND may inspect tokens past the eventual caret.
    // Keep the furthest such token for lexical and call error precedence.
    probed: usize,
    last_nonempty_call: usize,
}
type Parsed<T> = Result<T, ParseError>;

pub(crate) fn build_having(text: &str, _nesting: Nesting) -> Result<H, Unparsed> {
    let mut p = Parser {
        text,
        tokens: lex(text),
        end: Token {
            kind: End,
            raw: "",
            pos: text.chars().count(),
            byte: text.len(),
        },
        at: 0,
        validation: None,
        alternate: None,
        probed: 0,
        last_nonempty_call: 0,
    };
    let node = p.conditions()?;
    if p.kind() != End {
        return Err(p.unexpected("the end").into());
    }
    if let Some(e) = p.validation {
        return Err(e.into());
    }
    Ok(node)
}

impl<'a> Parser<'a> {
    fn token(&self, at: usize) -> Token<'a> {
        self.tokens.get(at).copied().unwrap_or(self.end)
    }

    fn current(&self) -> Token<'a> {
        self.token(self.at)
    }

    fn kind(&self) -> Kind {
        self.current().kind
    }

    fn take(&mut self) -> Token<'a> {
        let t = self.current();
        self.at += 1;
        t
    }

    fn eat(&mut self, k: Kind) -> bool {
        if self.kind() == k {
            self.at += 1;
            true
        } else {
            false
        }
    }
    // When checking for a missing delimiter or an extra token, the next
    // token must also be readable. Keep lexical errors local to that check.
    fn error(&self, hint: impl Into<String>, lookahead: bool) -> ParseError {
        let t = self.current();
        let next = self.token(self.at + 1);
        let probe = self.token(self.probed);
        let bad = if probe.kind == Bad {
            probe
        } else if lookahead && next.kind == Bad {
            next
        } else {
            t
        };
        if bad.kind == Bad {
            return ParseError::new(
                "having",
                self.text,
                bad.pos,
                format!(
                    "unexpected character {}; remove it, or quote the text it belongs to",
                    str_repr(bad.raw)
                ),
            );
        }
        ParseError::new("having", self.text, t.pos, hint)
    }

    fn unexpected(&self, expected: &str) -> ParseError {
        let t = self.current();
        let found = if t.kind == End {
            "the end".into()
        } else {
            str_repr(t.raw)
        };
        self.error(format!("unexpected {found}, expected {expected}"), true)
    }

    fn close(&mut self, k: Kind) -> Parsed<()> {
        if self.eat(k) {
            return Ok(());
        }
        if k == Close
            && self.token(self.at + 1).kind != Close
            && (self.kind().starts_condition() || matches!(self.kind(), And | Or | End))
        {
            return Err(self.error("missing ')'", true));
        }
        Err(self.unexpected(if k == Close { "')'" } else { "']'" }))
    }

    fn conditions(&mut self) -> Parsed<H> {
        let first = self.conjunction()?;
        if self.kind() != Or {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat(Or) {
            items.push(self.conjunction()?);
        }
        Ok(H::Or(items))
    }

    fn conjunction(&mut self) -> Parsed<H> {
        let first = self.predicate()?;
        if self.kind() != And && !self.kind().starts_condition() {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat(And) || self.kind().starts_condition() {
            items.push(self.predicate()?);
        }
        Ok(H::And(items))
    }

    // A leading parenthesis can wrap either arithmetic or a condition.
    // Comparisons inside aggregate arguments don't decide which it is.
    fn is_condition_group(&self) -> bool {
        let mut depth = 1;
        let mut call = None;
        let mut prev = Open;
        for t in self.tokens.iter().skip(self.at + 1) {
            match t.kind {
                Open => {
                    depth += 1;
                    if prev == Name && call.is_none() {
                        call = Some(depth);
                    }
                }
                Close => {
                    if call == Some(depth) {
                        call = None;
                    }
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Comparison | In | Not if call.is_none() => return true,
                _ => {}
            }
            prev = t.kind;
        }
        false
    }

    fn call_progresses_further(&self, call: &CallError, err: &ParseError) -> bool {
        self.token(call.at).pos > err.pos.max(self.token(self.probed).pos)
    }

    fn predicate(&mut self) -> Parsed<H> {
        // A reference followed by '(' might have been an unfinished
        // aggregation. Keep the diagnostic for the longer viable prefix.
        let start = self.at;
        let alternate = self.alternate.take();
        let parsed = self.condition();
        if let (Err(err), Some((side, call))) = (&parsed, alternate) {
            if self.call_progresses_further(&call, err) {
                // Once the group has parsed an argument-bearing call, the
                // fallback diagnoses the enclosing call's delimiter even
                // when a binary sign introduced this operand.
                let side = if side == Side::AfterSign && self.last_nonempty_call > start {
                    Side::Right
                } else {
                    side
                };
                return Err(self.call_error(side, call));
            }
        }
        parsed
    }

    fn condition(&mut self) -> Parsed<H> {
        if !self.kind().starts_condition() {
            return Err(self.error(OPERAND, true));
        }
        let negate = self.eat(Not);
        let node = if self.kind() == Open
            && self.token(self.at + 1).kind.starts_condition()
            && self.is_condition_group()
        {
            self.take();
            let inner = self.conditions()?;
            self.close(Close)?;
            inner
        } else {
            let left = self.expression(Side::Left)?;
            if self.kind() == Comparison {
                let op = match self.take().raw {
                    "==" => "=",
                    "<>" => "!=",
                    s => s,
                }
                .into();
                let right = self.expression(Side::Right)?;
                H::HCmp { left, op, right }
            } else {
                let negated = self.eat(Not);
                if !self.eat(In) {
                    return Err(self.error(OPERAND, false));
                }
                let values = self.list()?;
                H::HIn {
                    left,
                    values,
                    negated,
                }
            }
        };
        Ok(if negate { H::Not(Box::new(node)) } else { node })
    }

    fn list(&mut self) -> Parsed<Vec<f64>> {
        let close = if self.eat(Open) {
            Close
        } else if self.eat(Bracket) {
            EndBracket
        } else {
            return Err(self.error(OPERAND, false));
        };
        let mut values = Vec::new();
        loop {
            let start = self.current();
            let sign = if self.eat(Sign) { start.raw } else { "" };
            if self.kind() != Number {
                return Err(self.error(OPERAND, true));
            }
            let digits = self.take().raw;
            values.push(self.number(start.pos, &format!("{sign}{digits}")));
            if !self.eat(Comma) {
                break;
            }
        }
        self.close(close)?;
        Ok(values)
    }

    fn number(&mut self, pos: usize, raw: &str) -> f64 {
        if self.validation.is_some() {
            return 0.0;
        }
        let hint = if raw.len() > MAX_NUMBER {
            format!("numbers have at most {MAX_NUMBER} characters; use a shorter number")
        } else if let Some(n) = parse_float(raw).filter(|n| n.is_finite()) {
            return n;
        } else {
            format!("the number {raw} is out of range; use a finite number")
        };
        self.validation = Some(ParseError::new("having", self.text, pos, hint));
        0.0
    }

    // Look ahead without building nodes or running semantic checks. A product
    // may start with a sign or a parenthesized operand just after a name:
    // a=b-c>0 means (a=b) AND (-c>0), a=b(c)>0 means (a=b) AND (c>0).
    // Prefer the latest viable break, so a=b+c-d>0 keeps b+c together.
    fn implicit_break(&mut self, side: Side) -> Option<usize> {
        let mut at = self.at;
        let mut split = None;
        loop {
            while self.token(at).kind == Sign {
                at += 1;
            }
            if self.token(at).kind == Name && self.token(at + 1).kind == Open {
                let open = at + 1;
                at = self.call_end(open).ok()?;
                if self.atom_end(open) == Ok(at) {
                    split = Some(open);
                }
            } else {
                at = self.atom_end(at).ok()?;
            }
            match self.token(at).kind {
                Product => at += 1,
                Sign => {
                    split = Some(at);
                    at += 1;
                }
                Comparison | Not | In => {
                    let candidate = split?;
                    match self.probe_predicate_tail(at) {
                        Ok(()) => return (side == Side::Right).then_some(candidate),
                        Err(stop) => {
                            // Nested arithmetic cannot split, but the lexer
                            // still reads the tokens needed to rule it out.
                            if side == Side::Right || self.token(stop).kind == Bad {
                                self.probed = self.probed.max(stop);
                            }
                            return None;
                        }
                    }
                }
                _ => return None,
            }
        }
    }

    // A comparison needs an initial right operand. Membership requires
    // a complete list. On failure, return the token that ruled it out.
    fn probe_predicate_tail(&self, mut at: usize) -> Result<(), usize> {
        if self.token(at).kind == Comparison {
            at += 1;
            while self.token(at).kind == Sign {
                at += 1;
            }
            return match self.token(at).kind {
                Name | Number | Quoted => Ok(()),
                Open => self.atom_end(at).map(|_| ()),
                _ => Err(at),
            };
        }
        if self.token(at).kind == Not {
            at += 1;
        }
        if self.token(at).kind != In {
            return Err(at);
        }
        let close = match self.token(at + 1).kind {
            Open => Close,
            Bracket => EndBracket,
            _ => return Err(at + 1),
        };
        at += 2;
        loop {
            if self.token(at).kind == Sign {
                at += 1;
            }
            if self.token(at).kind != Number {
                return Err(at);
            }
            at += 1;
            match self.token(at).kind {
                k if k == close => return Ok(()),
                Comma => at += 1,
                _ => return Err(at),
            }
        }
    }

    // Return the first token after a numeric atom, or the point where
    // the token sequence stops being arithmetic. Walk nested groups iteratively.
    fn atom_end(&self, mut at: usize) -> Result<usize, usize> {
        let mut depth = 0;
        loop {
            while self.token(at).kind == Sign {
                at += 1;
            }
            match self.token(at).kind {
                Open => {
                    depth += 1;
                    at += 1;
                    continue;
                }
                Name if self.token(at + 1).kind == Open => {
                    at = self.call_end(at + 1).map_err(|e| e.at)?;
                }
                Name | Quoted | Number => at += 1,
                _ => return Err(at),
            }
            while depth > 0 && self.token(at).kind == Close {
                depth -= 1;
                at += 1;
            }
            if depth == 0 {
                return Ok(at);
            }
            if !matches!(self.token(at).kind, Sign | Product) {
                return Err(at);
            }
            at += 1;
        }
    }

    fn expression(&mut self, side: Side) -> Parsed<F> {
        let split = if matches!(side, Side::Right | Side::Nested) {
            self.implicit_break(side)
        } else {
            None
        };
        let mut left = self.product(side, split)?;
        while self.kind() == Sign && Some(self.at) != split {
            let mark = self.at;
            let op = self.take().raw;
            let product_side = if side == Side::Right {
                Side::AfterSign
            } else {
                side
            };
            let right = match self.product(product_side, split) {
                Ok(x) => x,
                // A dangling sign in parentheses is diagnosed at the
                // point where a closing parenthesis could have gone.
                Err(_) if side == Side::Nested && self.kind() != Bad => {
                    self.at = mark;
                    break;
                }
                Err(e) => return Err(e),
            };
            left = F::BinOp {
                op: op.into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn product(&mut self, side: Side, split: Option<usize>) -> Parsed<F> {
        let mut left = self.factor(side, split)?;
        while self.kind() == Product {
            let op = self.take().raw;
            let right = self.factor(side, split)?;
            left = F::BinOp {
                op: op.into(),
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn factor(&mut self, side: Side, split: Option<usize>) -> Parsed<F> {
        let mut minus = 0;
        while self.kind() == Sign {
            if self.take().raw == "-" {
                minus += 1;
            }
        }
        let t = self.current();
        let mut value = match t.kind {
            Number => {
                self.take();
                F::Num(self.number(t.pos, t.raw))
            }
            Quoted => {
                self.take();
                if self.validation.is_none() {
                    self.validation = Some(ParseError::new("having", self.text, t.pos, QUOTED));
                }
                F::Num(0.0)
            }
            Name => {
                self.take();
                if self.kind() == Open && split != Some(self.at) {
                    self.aggregate(t, side)?
                } else {
                    F::Ref(t.raw.into())
                }
            }
            Open => {
                self.take();
                let inner = self.expression(match side {
                    Side::Left | Side::AfterSign => Side::Left,
                    Side::Right | Side::Nested => Side::Nested,
                })?;
                if self.kind() != Close {
                    match side {
                        Side::Left | Side::AfterSign => return Err(self.error(OPERAND, false)),
                        Side::Nested if !matches!(self.kind(), End | Sign) => {
                            return Err(self.unexpected("')'"))
                        }
                        _ => {}
                    }
                }
                self.close(Close)?;
                inner
            }
            _ => return Err(self.error(OPERAND, !matches!(side, Side::Left | Side::AfterSign))),
        };
        for _ in 0..minus {
            value = F::Neg(Box::new(value));
        }
        Ok(value)
    }

    // The outer grammar permits broad argument text. Commas delimit
    // nonempty arguments only at the top level of a call.
    fn call_end(&self, open: usize) -> Result<usize, CallError> {
        let mut depth = 0;
        let mut empty = true;
        let mut at = open + 1;
        loop {
            match self.token(at).kind {
                Close if depth == 0 => {
                    if empty && at != open + 1 {
                        return Err(CallError { at, empty, depth });
                    }
                    return Ok(at + 1);
                }
                Close => depth -= 1,
                Open => depth += 1,
                Comma if !empty && depth == 0 => {
                    empty = true;
                    at += 1;
                    continue;
                }
                Bracket | EndBracket | Comma | In | Bad | End => {
                    return Err(CallError { at, empty, depth })
                }
                _ => {}
            }
            empty = false;
            at += 1;
        }
    }

    fn aggregate(&mut self, name: Token<'a>, side: Side) -> Parsed<F> {
        let open = self.at;
        let end = match self.call_end(open) {
            Ok(after) => {
                if after > open + 2 {
                    self.last_nonempty_call = open;
                }
                self.at = after;
                self.token(after - 1)
            }
            Err(e) => return self.incomplete_call(name, side, e),
        };
        if self.validation.is_none() {
            let raw = self
                .text
                .get(name.byte..end.byte + end.raw.len())
                .unwrap_or_default();
            match parse_aggregation(raw) {
                Ok(agg) => return Ok(F::HAggRef(agg)),
                Err(e) => self.validation = Some(e),
            }
        }
        Ok(F::Num(0.0))
    }

    fn incomplete_call(&mut self, name: Token<'a>, side: Side, call: CallError) -> Parsed<F> {
        match side {
            Side::Left => return Err(self.call_error(side, call)),
            // Leave the '(' for the next predicate. No backtracking is
            // necessary since calls reaching this point cannot be complete.
            Side::Right | Side::AfterSign => self.alternate = Some((side, call)),
            Side::Nested => {
                // Inside arithmetic there is no implicit AND. Test how far
                // the group would get, then report the unclosed arithmetic
                // group at '(' if the reference reading survives.
                let open = self.at;
                let saved = (self.probed, self.last_nonempty_call);
                let group = self.condition();
                let further = group
                    .as_ref()
                    .is_err_and(|e| self.call_progresses_further(&call, e));
                // Discard speculative progress beyond the actual call scan.
                (self.probed, self.last_nonempty_call) = saved;
                if let Err(e) = group {
                    if further {
                        return Err(self.call_error(side, call));
                    }
                    if self.token(call.at).kind == Bad {
                        return Err(e);
                    }
                }
                self.probed = self.probed.max(call.at);
                self.at = open;
            }
        }
        Ok(F::Ref(name.raw.into()))
    }

    fn call_error(&mut self, side: Side, call: CallError) -> ParseError {
        self.at = call.at;
        if matches!(side, Side::Left | Side::AfterSign) {
            return self.error(OPERAND, false);
        }
        if call.empty || call.depth > 0 && self.kind() != End {
            let lookahead = call.empty || self.token(call.at - 1).kind == Open;
            return self.error(COMPARISON, lookahead);
        }
        if self.kind() == End {
            self.error("missing ')'", true)
        } else {
            self.unexpected("')'")
        }
    }
}

struct CallError {
    at: usize,
    empty: bool,
    depth: usize,
}

#[cfg(test)]
mod tests;
