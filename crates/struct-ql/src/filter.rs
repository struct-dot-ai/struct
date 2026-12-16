//! Handwritten filter grammar. Structural parsing is shared between AST
//! construction and dashboard binding. Conversion errors are deferred until
//! the syntax is complete so that a later syntax error takes precedence.
mod lex;
#[cfg(test)]
mod tests;
mod variables;
pub use crate::types::{FilterVariable, VariablePosition};
use crate::{
    errors::ParseError,
    parse::{
        unescape, FilterNode as Node, FuncArg, Nesting, PyInt, Unparsed, Value, MAX_NUMBER,
        MAX_TEXT,
    },
    pyfmt::str_repr,
};
use lex::{
    Kind::{
        And, Bad, Between, Bool, Catalog, Close, Comma, End, Exists, Field, Function, In, Left,
        Not, Number, Op, Open, Or, Other, Pattern, Right, Search, String as Quoted,
    },
    Lexer, Token,
};

use VariablePosition as Position;

const CONDITION: &str = "expected a condition such as `service.name = 'checkout'`";
const VALUE: &str =
    "expected a value; quote text values, e.g. 'checkout', or use a number or true/false";
const AMBIGUOUS: &str = "ambiguous filter syntax";

type Result<T> = std::result::Result<T, Unparsed>;
fn binding_error(hint: &str) -> Unparsed {
    ParseError::new("filter", "", 0, hint).into()
}

pub(crate) fn build_filter(text: &str, nesting: Nesting) -> Result<Node> {
    let mut p = Parser::new(text, nesting, None);
    let parsed = p.expression()?;
    if let Some((pos, hint)) = p.conversion.take() {
        return Err(p.error(pos, hint));
    }
    Ok(parsed.node)
}

pub(crate) fn lexed_variables(text: &str) -> Result<Vec<FilterVariable>> {
    let mut lexer = Lexer::new(text);
    let mut vars = Vec::new();
    loop {
        let token = lexer.scan();
        if token.kind == End {
            break;
        }
        vars.extend(token.variable());
    }
    Ok(vars)
}

pub(crate) fn find_filter_variables(text: &str, nesting: Nesting) -> Result<Vec<FilterVariable>> {
    let mut p = Parser::new(text, nesting, None);
    if p.vars.is_empty() {
        return Ok(p.vars);
    }
    let valid = p.expression().is_ok();
    if !valid || p.vars.iter().any(|v| v.position == Position::Unsupported) {
        variables::recover(&mut p, valid)?;
    }
    Ok(p.vars)
}

/// Positions are expected in nondecreasing character order. As in the
/// public API, duplicates are harmless. Unsorted positions may be skipped.
pub(crate) fn omit_filter_predicates(
    text: &str,
    positions: &[usize],
    nesting: Nesting,
) -> Result<(Option<String>, bool)> {
    let mut p = Parser::new(text, nesting, Some(positions));
    let parsed = p.expression();
    if parsed.is_err()
        || p.vars
            .iter()
            .any(|v| matches!(v.position, Position::Unsupported | Position::Unparsed))
    {
        return Err(binding_error(
            "fix the filter syntax before binding variables",
        ));
    }
    if let Some(error) = p.omit_error {
        return Err(error);
    }
    let kept = parsed?.kept;
    // Spelling out a new AND can take more space than the removed leaf.
    // Only retry on overflow, so literal text and existing separators stay intact.
    if kept.as_ref().is_some_and(|s| s.chars().count() > MAX_TEXT) {
        let mut compact = Parser::new(text, nesting, Some(positions));
        compact.and_gap = " ";
        return Ok((compact.expression()?.kept, true));
    }
    Ok((kept, false))
}

// start..end always spans the original text, including deleted descendants.
// A missing fragment suppresses its enclosing NOT and parentheses as well.
struct Part {
    node: Node,
    start: usize,
    end: usize,
    kept: Option<String>,
}

#[derive(Default)]
struct Chain {
    nodes: Vec<Node>,
    start: usize,
    end: usize,
    kept: Option<String>,
    gap: bool,
}
impl Chain {
    fn push(&mut self, part: Part, text: &str, join: &str) {
        if self.nodes.is_empty() {
            self.start = part.start
        }
        if let Some(s) = part.kept {
            if let Some(current) = &mut self.kept {
                let separator = if !self.gap {
                    text.get(self.end..part.start).unwrap_or_default()
                } else if join == " "
                    && s.starts_with('(')
                    && current
                        .rsplit(lex::boundary)
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case("query"))
                {
                    // An implicit conjunction could turn IN query followed
                    // by a group into a query(...) call.
                    "AND"
                } else {
                    join
                };
                // A surviving OR may have lost a parenthesis on either side.
                // Keep its spelling and add only the missing token boundaries.
                if !separator.is_empty() {
                    if !current.ends_with(lex::boundary) && !separator.starts_with(lex::boundary) {
                        current.push(' ');
                    }
                    current.push_str(separator);
                    if !separator.ends_with(lex::boundary) && !s.starts_with(lex::boundary) {
                        current.push(' ');
                    }
                }
                current.push_str(&s);
            } else {
                self.kept = Some(s)
            }
            self.gap = false;
        } else {
            self.gap = true
        }
        self.end = part.end;
        self.nodes.push(part.node);
    }

    fn finish(mut self, combine: fn(Vec<Node>) -> Node) -> Part {
        let node = if self.nodes.len() == 1 {
            self.nodes.pop().unwrap_or_else(|| combine(Vec::new()))
        } else {
            combine(self.nodes)
        };
        Part {
            node,
            start: self.start,
            end: self.end,
            kept: self.kept,
        }
    }
}

#[derive(Default)]
struct Group {
    and: Chain,
    or: Chain,
}
impl Group {
    fn split(&mut self, text: &str) {
        let part = std::mem::take(&mut self.and).finish(Node::And);
        self.or.push(part, text, " OR ");
    }

    fn finish(mut self, text: &str) -> Part {
        self.split(text);
        self.or.finish(Node::Or)
    }
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Token<'a>>,
    eof: Token<'a>,
    index: usize,
    levels: usize,
    vars: Vec<FilterVariable>,
    selected: Option<&'a [usize]>,
    and_gap: &'static str,
    omit_error: Option<Unparsed>,
    conversion: Option<(usize, String)>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, nesting: Nesting, selected: Option<&'a [usize]>) -> Self {
        let mut lexer = Lexer::new(text);
        let mut tokens = Vec::new();
        let mut vars = Vec::new();
        let eof = loop {
            let token = lexer.scan();
            if token.kind == End {
                break token;
            }
            if let Some(mut var) = token.variable() {
                var.position = Position::Unsupported;
                vars.push(var)
            }
            tokens.push(token);
        };
        Self {
            text,
            tokens,
            eof,
            index: 0,
            levels: nesting.parens,
            vars,
            selected,
            and_gap: " AND ",
            omit_error: None,
            conversion: None,
        }
    }

    fn mark(&mut self, t: Token<'_>, position: Position) {
        if let Ok(i) = self.vars.binary_search_by_key(&t.pos, |v| v.start) {
            if let Some(var) = self.vars.get_mut(i) {
                var.position = position
            }
        }
    }

    fn peek(&self, n: usize) -> Token<'a> {
        self.tokens.get(self.index + n).copied().unwrap_or(self.eof)
    }

    fn current(&self) -> Token<'a> {
        self.peek(0)
    }

    fn bump(&mut self) -> Token<'a> {
        let t = self.current();
        self.index += 1;
        t
    }

    fn eat(&mut self, kind: lex::Kind) -> bool {
        if self.current().kind == kind {
            self.bump();
            true
        } else {
            false
        }
    }

    fn error(&self, pos: usize, hint: impl Into<String>) -> Unparsed {
        ParseError::new("filter", self.text, pos, hint).into()
    }

    fn fail(&self, hint: impl Into<String>) -> Unparsed {
        if let Some(t) = [self.current(), self.peek(1)]
            .into_iter()
            .find(|t| t.kind == Bad)
        {
            let ch = t.raw.chars().next().unwrap_or_default();
            return self.error(
                t.pos,
                format!(
                    "unexpected character {}; remove it, or quote the text it belongs to",
                    str_repr(&ch.to_string())
                ),
            );
        }
        self.error(self.current().pos, hint)
    }

    fn defer(&mut self, pos: usize, hint: impl Into<String>) {
        if self.conversion.is_none() {
            self.conversion = Some((pos, hint.into()))
        }
    }

    fn expected(&self, what: &str) -> Unparsed {
        if self.current().kind == End {
            return self.fail(CONDITION);
        }
        self.fail(format!(
            "unexpected {}, expected {what}",
            str_repr(self.current().raw)
        ))
    }

    fn close(&mut self, kind: lex::Kind) -> Result<()> {
        if self.eat(kind) {
            return Ok(());
        }
        if kind == Right
            && self.peek(1).kind != Right
            && matches!(
                self.current().kind,
                End | And
                    | Or
                    | Field
                    | Number
                    | Quoted
                    | Bool
                    | Other
                    | Not
                    | Left
                    | Search
                    | Function
            )
        {
            return Err(self.fail("missing ')'"));
        }
        Err(self.expected(if kind == Right { "')'" } else { "']'" }))
    }

    fn unexpected(&self, operand: bool) -> Unparsed {
        let token = self.current();
        if token.kind == End {
            return self.fail(CONDITION);
        }
        let s = str_repr(token.raw);
        if operand {
            return self.fail(format!("unexpected {s}; {CONDITION}, combined with AND/OR"));
        }
        let hint = match token.kind {
            Comma => "put a list in parentheses, e.g. IN ('a', 'b')",
            Right => "remove it, or add the '(' it closes",
            _ => "combine conditions with AND/OR",
        };
        self.fail(format!("unexpected {s}; {hint}"))
    }

    // Each open group has its own AND and OR accumulators. Unary NOT is
    // consumed at most once per operand. Nothing recurses on the input.

    fn expression(&mut self) -> Result<Part> {
        if crate::pyfmt::strip(self.text).is_empty() {
            return Err(self.error(0, "empty filter; leave `filter` out to match everything"));
        }
        let mut stack = Vec::with_capacity(self.levels);
        let mut group = Group::default();
        loop {
            let mut start = self.current();
            let mut neg = self.eat(Not);
            if self.eat(Left) {
                stack.push((group, start, neg));
                group = Group::default();
                continue;
            }
            let mut part = self.leaf(stack.is_empty())?;
            loop {
                if neg {
                    part.node = Node::Not(Box::new(part.node))
                }
                if start.byte != part.start {
                    if let Some(s) = &mut part.kept {
                        s.insert_str(0, self.text.get(start.byte..part.start).unwrap_or_default());
                    }
                    part.start = start.byte;
                }
                group.and.push(part, self.text, self.and_gap);
                match self.current().kind {
                    Or => {
                        self.bump();
                        group.split(self.text);
                        break;
                    }
                    And => {
                        self.bump();
                        break;
                    }
                    Left | Not | Field | Bool | Number | Quoted | Other | Search | Function => {
                        break
                    }
                    End if stack.is_empty() => return Ok(group.finish(self.text)),
                    _ => {
                        let Some((parent, outer, negated)) = stack.pop() else {
                            return Err(self.unexpected(false));
                        };
                        let close = self.current();
                        self.close(Right)?;
                        part = group.finish(self.text);
                        if let Some(s) = &mut part.kept {
                            s.push_str(self.text.get(part.end..close.end()).unwrap_or_default())
                        }
                        part.end = close.end();
                        group = parent;
                        start = outer;
                        neg = negated;
                    }
                }
            }
        }
    }

    fn leaf(&mut self, top_level: bool) -> Result<Part> {
        let first = self.current();
        let at = self.index;
        let node = self.predicate()?;
        if matches!(node, Node::FullText { .. })
            && first.kind == Field
            && matches!(
                (top_level, self.current().kind),
                (true, Right) | (false, End)
            )
        {
            return Err(Unparsed::Failed(AMBIGUOUS.into()));
        }
        let last = self
            .tokens
            .get(self.index.saturating_sub(1))
            .copied()
            .unwrap_or(first);
        let start = first.byte;
        let end = last.end();
        let mut part = Part {
            node,
            start,
            end,
            kept: None,
        };
        let Some(offsets) = self.selected else {
            return Ok(part);
        };
        let i = offsets.partition_point(|&pos| pos < first.pos);
        let selected = offsets
            .get(i)
            .is_some_and(|&pos| pos < last.pos + last.raw.chars().count());
        if !selected {
            part.kept = Some(self.text.get(start..end).unwrap_or_default().to_owned());
        } else if let Node::Func { name, .. } = &part.node {
            // Check the selected call only. Structural errors elsewhere in
            // the filter still take priority over this binding diagnostic.
            if self.omit_error.is_none() {
                self.omit_error = match name.as_str() {
                    "hasAny" | "hasAll" => self
                        .tokens
                        .get(at + 2)
                        .filter(|t| t.kind != Field)
                        .map(|_| binding_error("the first argument must be a field")),
                    _ => Some(Unparsed::Failed(
                        "function does not support variable omission".into(),
                    )),
                };
            }
        }
        Ok(part)
    }

    fn predicate(&mut self) -> Result<Node> {
        let t = self.current();
        match t.kind {
            Search => return self.search(),
            Function => return self.function(),
            Field | Number | Bool | Other | Quoted => {
                self.bump();
            }
            _ => return Err(self.unexpected(true)),
        }
        if t.kind == Field {
            let key = t.raw.to_owned();
            if self.current().kind == Op {
                let op = match self.bump().raw {
                    "==" => "=",
                    "<>" => "!=",
                    op => op,
                };
                if op == "=" && t.variable().is_none() {
                    self.mark(self.current(), Position::Eq)
                }
                return Ok(Node::Cmp {
                    key,
                    op: op.into(),
                    value: self.value()?,
                    negated: false,
                });
            }
            let negated = self.current().kind == Not
                && matches!(self.peek(1).kind, Pattern | Between | Exists | In);
            if negated {
                self.bump();
            }
            match self.current().kind {
                Exists => {
                    self.bump();
                    return Ok(Node::Exists { key, negated });
                }
                Between => {
                    self.bump();
                    let low = self.value()?;
                    if !self.eat(And) {
                        return Err(self.fail("BETWEEN needs `low AND high`"));
                    }
                    return Ok(Node::Between {
                        key,
                        negated,
                        low,
                        high: self.value()?,
                    });
                }
                Pattern => {
                    let mut op = self.bump().raw.to_ascii_uppercase();
                    if op == "CONTAIN" {
                        op.push('S')
                    }
                    return Ok(Node::Cmp {
                        key,
                        op,
                        negated,
                        value: self.value()?,
                    });
                }
                In => {
                    self.bump();
                    return self.membership(key, negated, t.variable().is_none());
                }
                _ => {}
            }
        }
        if t.kind == Other {
            let display = str_repr(t.raw);
            let fix=match t.raw {
                "&&"=>"use AND to combine conditions".to_owned(),
                "||"=>"use OR to combine conditions".to_owned(),
                raw=>format!(
                    "quote text to search log bodies, e.g. '{raw}', and combine conditions with AND/OR"
                ),
            };
            self.defer(t.pos, format!("unexpected {display}; {fix}"))
        }
        Ok(Node::FullText {
            text: if t.kind == Quoted {
                quoted(t.raw)
            } else {
                t.raw.into()
            },
        })
    }

    fn membership(&mut self, key: String, negated: bool, field: bool) -> Result<Node> {
        let t = self.current();
        let catalog = t.kind == Catalog;
        if catalog || (t.raw.eq_ignore_ascii_case("query") && self.peek(1).kind == Left) {
            self.bump();
            if !self.eat(Left) {
                return Err(self.expected("'('"));
            }
            let name = self.current();
            if !self.eat(Quoted) {
                let (kind, example) = if catalog {
                    ("catalog", "catalog('deprecated_models')")
                } else {
                    ("query", "query('A')")
                };
                if name
                    .raw
                    .bytes()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                    && name
                        .raw
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return Err(
                        self.fail(format!("the {kind} name must be quoted, e.g. {example}"))
                    );
                }
                let found = if name.kind == End {
                    "the end".into()
                } else {
                    str_repr(name.raw)
                };
                return Err(self.fail(format!(
                    "unexpected {found}, expected a quoted name, e.g. {example}"
                )));
            }
            self.close(Right)?;
            let name = quoted(name.raw);
            return Ok(if catalog {
                Node::InCatalog { key, negated, name }
            } else {
                Node::InQuery {
                    key,
                    negated,
                    query: name,
                }
            });
        }
        let values = match t.kind {
            Left | Open => self.list()?,
            Field | Quoted | Bool | Number => {
                if !negated && field {
                    self.mark(t, Position::In)
                }
                vec![self.value()?]
            }
            _ => return Err(self.expected(if negated { "not" } else { "in" })),
        };
        Ok(Node::In {
            key,
            values,
            negated,
        })
    }

    fn list(&mut self) -> Result<Vec<Value>> {
        let close = if self.bump().kind == Left {
            Right
        } else {
            Close
        };
        let mut items = vec![self.value()?];
        while self.eat(Comma) {
            items.push(self.value()?)
        }
        self.close(close)?;
        Ok(items)
    }

    fn search(&mut self) -> Result<Node> {
        self.bump();
        if !self.eat(Left) {
            return Err(self.expected("'('"));
        }
        // Parse in source order, but validate scopes before the search term.
        // An earlier predicate's error still has priority over both.
        let earlier = self.conversion.take();
        let text = self.value()?.py_str();
        let term_error = std::mem::replace(&mut self.conversion, earlier);
        while self.eat(Comma) {
            let pos = self.current().pos;
            if !self.value()?.py_str().eq_ignore_ascii_case("body") {
                self.defer(
                    pos,
                    "search() reads only the log body; drop the scope, or compare a field, \
                     e.g. resource.host CONTAINS 'term'",
                );
            }
        }
        self.close(Right)?;
        if let Some((pos, hint)) = term_error {
            self.defer(pos, hint);
        }
        Ok(Node::FullText { text })
    }

    fn function(&mut self) -> Result<Node> {
        let name = match self.bump().raw.to_ascii_lowercase().as_str() {
            "hasany" => "hasAny",
            "hasall" => "hasAll",
            "hastoken" => "hasToken",
            _ => "has",
        };
        if !self.eat(Left) {
            return Err(self.expected("'('"));
        }
        let first = self.current();
        if first.kind != Field {
            self.defer(first.pos, "first argument must be a field");
        }
        let mut args = Vec::new();
        let mut second = None;
        loop {
            let t = self.current();
            let arg = match t.kind {
                Open => FuncArg::List(self.list()?),
                Number | Quoted | Bool | Field => FuncArg::Value(self.value()?),
                _ => {
                    return Err(self.expected("'[', a field, a number, a quoted value, true/false"))
                }
            };
            if t.pos != first.pos {
                second = Some(t);
                args.push(arg)
            }
            if !self.eat(Comma) {
                break;
            }
        }
        if matches!(name, "hasAny" | "hasAll") && args.len() == 1 {
            if let Some(t) = second {
                self.mark(t, Position::Array)
            }
        }
        self.close(Right)?;
        Ok(Node::Func {
            name: name.into(),
            key: first.raw.into(),
            args,
        })
    }

    fn value(&mut self) -> Result<Value> {
        let t = self.current();
        let v = match t.kind {
            Field => Value::Str(t.raw.into()),
            Quoted => Value::Str(quoted(t.raw)),
            Bool => Value::Bool(t.raw.eq_ignore_ascii_case("true")),
            Number => {
                if t.raw.len() > MAX_NUMBER {
                    self.defer(
                        t.pos,
                        format!(
                            "numbers have at most {MAX_NUMBER} characters; use a shorter number"
                        ),
                    );
                    Value::Int(PyInt::from_i64(0))
                } else if let Some(i) = PyInt::parse(t.raw) {
                    Value::Int(i)
                } else {
                    let f = t.raw.parse::<f64>().unwrap_or(f64::NAN);
                    if !f.is_finite() {
                        self.defer(
                            t.pos,
                            format!("the number {} is out of range; use a finite number", t.raw),
                        )
                    }
                    Value::Float(f)
                }
            }
            _ => return Err(self.fail(VALUE)),
        };
        self.bump();
        Ok(v)
    }
}

fn quoted(s: &str) -> String {
    unescape(s.get(1..s.len().saturating_sub(1)).unwrap_or_default())
}
