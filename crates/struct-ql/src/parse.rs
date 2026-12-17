//! The AST (Python's frozen dataclasses, field for field), the helpers
//! that read it (`percentile_level`, `formula_refs`, `semijoin_targets`), and the parse functions:
//! [`parse_filter`], [`parse_having`], [`parse_aggregation`] and [`parse_formula`] apply [`guard`]'s
//! limits before parsing and `bounded`'s depth limit after. [`parse_trace_operator`] checks
//! the operator count. The evaluation reads trees through [`crate::parser::Parser`]. A
//! filter's dashboard variables are read by [`filter_variables`] and left out with their predicates
//! by [`omit_filter_predicates`].
//!
//! - Filters: [`FilterNode`] (`Or`, `And`, `Not`, `Cmp`, `Between`, `In`, `InCatalog`, `InQuery`,
//!   `Exists`, `Func`, `FullText`). Values are [`Value`]: `str`, `int`, `float` or `bool`.
//! - Aggregations: [`Agg`].
//! - Formulas: [`FormulaNode`] (`Num`, `Ref`, `Call`, `BinOp`, `Neg`; `HAggRef` only in `having`).
//! - Having: [`HavingNode`] (`Or`, `And`, `Not`, `HCmp`, `HIn`) over [`FormulaNode`] operands.

use crate::errors::ParseError;
pub use crate::filter::{FilterVariable, VariablePosition};
use crate::parser::{filter_depth, formula_depth, having_depth, teardown, MAX_AST_DEPTH};
use crate::pyfmt;

/// A Python `int` literal of a filter, kept as its decimal digits (a filter number may have up to
/// 64 characters, past any machine integer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyInt {
    digits: String,
}

impl PyInt {
    /// An integer from its decimal text (`-12`, `+7`, `007`), normalized as Python's `int()` reads it.
    pub fn parse(text: &str) -> Option<PyInt> {
        let (negative, body) = match text.as_bytes().first() {
            Some(b'-') => (true, text.get(1..)?),
            Some(b'+') => (false, text.get(1..)?),
            _ => (false, text),
        };
        if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let trimmed = body.trim_start_matches('0');
        let digits = if trimmed.is_empty() {
            "0".to_string()
        } else if negative {
            format!("-{trimmed}")
        } else {
            trimmed.to_string()
        };
        Some(PyInt { digits })
    }

    pub fn from_i64(value: i64) -> PyInt {
        PyInt {
            digits: value.to_string(),
        }
    }

    /// `str(int)`.
    pub fn text(&self) -> &str {
        &self.digits
    }

    /// `float(int)`: the nearest double (Python rounds an int to float correctly, as Rust's parser does).
    pub fn to_f64(&self) -> f64 {
        self.digits.parse::<f64>().unwrap_or(f64::NAN)
    }
}

/// `parse.Value`: a literal of a filter.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(PyInt),
    Float(f64),
    Bool(bool),
}

impl Value {
    /// `str(value)`.
    pub fn py_str(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Int(i) => i.text().to_string(),
            Value::Float(f) => pyfmt::float_repr(*f),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
        }
    }

    /// `repr(value)`.
    pub fn py_repr(&self) -> String {
        match self {
            Value::Str(s) => pyfmt::str_repr(s),
            other => other.py_str(),
        }
    }

    /// `compile.sql._numeric`: an int or float as a float; None for a bool or text.
    pub fn numeric(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(i.to_f64()),
            Value::Float(f) => Some(*f),
            Value::Str(_) | Value::Bool(_) => None,
        }
    }
}

/// One argument of `has`/`hasAny`/`hasAll`/`hasToken`: a value, or a bracketed list.
#[derive(Clone, Debug, PartialEq)]
pub enum FuncArg {
    Value(Value),
    List(Vec<Value>),
}

/// `parse.FilterNode`.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterNode {
    Or(Vec<FilterNode>),
    And(Vec<FilterNode>),
    Not(Box<FilterNode>),
    /// `op` is one of `= != < <= > >= LIKE ILIKE REGEXP CONTAINS`; `negated` only for the word operators.
    Cmp {
        key: String,
        op: String,
        value: Value,
        negated: bool,
    },
    Between {
        key: String,
        low: Value,
        high: Value,
        negated: bool,
    },
    In {
        key: String,
        values: Vec<Value>,
        negated: bool,
    },
    InCatalog {
        key: String,
        name: String,
        negated: bool,
    },
    InQuery {
        key: String,
        query: String,
        negated: bool,
    },
    Exists {
        key: String,
        negated: bool,
    },
    /// `name` is `has`, `hasAny`, `hasAll` or `hasToken`.
    Func {
        name: String,
        key: String,
        args: Vec<FuncArg>,
    },
    FullText {
        text: String,
    },
}

impl FilterNode {
    /// The Python class name (`type(node).__name__`), as messages name it.
    pub fn class_name(&self) -> &'static str {
        match self {
            FilterNode::Or(_) => "Or",
            FilterNode::And(_) => "And",
            FilterNode::Not(_) => "Not",
            FilterNode::Cmp { .. } => "Cmp",
            FilterNode::Between { .. } => "Between",
            FilterNode::In { .. } => "In",
            FilterNode::InCatalog { .. } => "InCatalog",
            FilterNode::InQuery { .. } => "InQuery",
            FilterNode::Exists { .. } => "Exists",
            FilterNode::Func { .. } => "Func",
            FilterNode::FullText { .. } => "FullText",
        }
    }

    /// The field a leaf reads (`node.key`); None for a boolean node or full-text search.
    pub fn key(&self) -> Option<&str> {
        match self {
            FilterNode::Cmp { key, .. }
            | FilterNode::Between { key, .. }
            | FilterNode::In { key, .. }
            | FilterNode::InCatalog { key, .. }
            | FilterNode::InQuery { key, .. }
            | FilterNode::Exists { key, .. }
            | FilterNode::Func { key, .. } => Some(key),
            _ => None,
        }
    }

    /// `getattr(node, "negated", False)`.
    pub fn negated(&self) -> bool {
        match self {
            FilterNode::Cmp { negated, .. }
            | FilterNode::Between { negated, .. }
            | FilterNode::In { negated, .. }
            | FilterNode::InCatalog { negated, .. }
            | FilterNode::InQuery { negated, .. }
            | FilterNode::Exists { negated, .. } => *negated,
            _ => false,
        }
    }
}

/// `compile.sql.semijoin_targets`: the query names a filter's `IN query('Q')` read, in order.
pub fn semijoin_targets(node: &FilterNode) -> Vec<String> {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            items.iter().flat_map(semijoin_targets).collect()
        }
        FilterNode::Not(item) => semijoin_targets(item),
        FilterNode::InQuery { query, .. } => vec![query.clone()],
        _ => Vec::new(),
    }
}

/// `parse.Agg`: `func` (`count`, `p95`, `count_distinct`, ...), its field (`arg`), and `max_by`'s ordering field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agg {
    pub func: String,
    pub arg: Option<String>,
    pub order_by: Option<String>,
}

/// `parse.FormulaNode` (also `having`'s operands).
#[derive(Clone, Debug, PartialEq)]
pub enum FormulaNode {
    Num(f64),
    Ref(String),
    /// `abs`, `min`, `max`, `now`.
    Call {
        name: String,
        args: Vec<FormulaNode>,
    },
    /// `+ - * /` (and `%` in `having`).
    BinOp {
        op: String,
        left: Box<FormulaNode>,
        right: Box<FormulaNode>,
    },
    Neg(Box<FormulaNode>),
    /// An aggregate in `having`.
    HAggRef(Agg),
}

/// `parse.formula_refs`: names a formula refers to, in order.
pub fn formula_refs(node: &FormulaNode) -> Vec<String> {
    match node {
        FormulaNode::Ref(name) => vec![name.clone()],
        FormulaNode::BinOp { left, right, .. } => {
            let mut out = formula_refs(left);
            out.extend(formula_refs(right));
            out
        }
        FormulaNode::Neg(item) => formula_refs(item),
        FormulaNode::Call { args, .. } => args.iter().flat_map(formula_refs).collect(),
        FormulaNode::Num(_) | FormulaNode::HAggRef(_) => Vec::new(),
    }
}

/// `parse.HavingNode`.
#[derive(Clone, Debug, PartialEq)]
pub enum HavingNode {
    Or(Vec<HavingNode>),
    And(Vec<HavingNode>),
    Not(Box<HavingNode>),
    HCmp {
        left: FormulaNode,
        op: String,
        right: FormulaNode,
    },
    HIn {
        left: FormulaNode,
        values: Vec<f64>,
        negated: bool,
    },
}

/// The order [`having_aggregations`] reads a comparison's aggregates in. Python walks them two
/// ways, and an error names the first aggregate it meets, so each caller keeps its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operands {
    /// The left operand first, each side of an operator left first (`backend._having_aggregations`).
    LeftFirst,
    /// The right operand first, each side of an operator right first: the stack Python pops
    /// (`planner._having_aggregations`, which the Observation compiler shares).
    RightFirst,
}

/// Every aggregate a `having` reads: its conditions in order, each comparison's operands in
/// `order`, through `+ - * / %` and signs (an aggregate inside `abs()` or another call isn't read,
/// as in Python).
pub fn having_aggregations(node: &HavingNode, order: Operands) -> Vec<&Agg> {
    // What is pushed last is read first.
    fn push<'a>(
        stack: &mut Vec<&'a FormulaNode>,
        order: Operands,
        left: &'a FormulaNode,
        right: &'a FormulaNode,
    ) {
        match order {
            Operands::LeftFirst => stack.extend([right, left]),
            Operands::RightFirst => stack.extend([left, right]),
        }
    }
    let mut out = Vec::new();
    let mut conditions = vec![node];
    let mut operands: Vec<&FormulaNode> = Vec::new();
    while let Some(condition) = conditions.pop() {
        match condition {
            HavingNode::Or(items) | HavingNode::And(items) => conditions.extend(items.iter().rev()),
            HavingNode::Not(item) => conditions.push(item),
            HavingNode::HCmp { left, right, .. } => push(&mut operands, order, left, right),
            HavingNode::HIn { left, .. } => operands.push(left),
        }
        while let Some(operand) = operands.pop() {
            match operand {
                FormulaNode::HAggRef(agg) => out.push(agg),
                FormulaNode::BinOp { left, right, .. } => push(&mut operands, order, left, right),
                FormulaNode::Neg(item) => operands.push(item),
                FormulaNode::Num(_) | FormulaNode::Ref(_) | FormulaNode::Call { .. } => {}
            }
        }
    }
    out
}

/// `parse.filter_keys`: every field a filter reads, in order (full-text search reads none).
pub fn filter_keys(node: &FilterNode) -> Vec<&str> {
    let mut keys = Vec::new();
    let mut nodes = vec![node];
    while let Some(node) = nodes.pop() {
        match node {
            FilterNode::Or(items) | FilterNode::And(items) => nodes.extend(items.iter().rev()),
            FilterNode::Not(item) => nodes.push(item),
            leaf => keys.extend(leaf.key()),
        }
    }
    keys
}

/// `parse._lit`: a value as the filter language writes it.
fn lit(v: &Value) -> String {
    match v {
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Int(_) | Value::Float(_) => v.py_repr(),
        Value::Str(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

/// `parse.print_filter`: a filter re-printed with explicit parentheses around every AND/OR group.
pub fn print_filter(node: &FilterNode) -> String {
    let neg = |negated: bool| if negated { "NOT " } else { "" };
    match node {
        FilterNode::Or(items) => format!(
            "({})",
            items
                .iter()
                .map(print_filter)
                .collect::<Vec<_>>()
                .join(" OR ")
        ),
        FilterNode::And(items) => format!(
            "({})",
            items
                .iter()
                .map(print_filter)
                .collect::<Vec<_>>()
                .join(" AND ")
        ),
        // Consecutive NOTs need a group, including when dashboard omission
        // leaves just the negated branch of a disjunction.
        FilterNode::Not(item) if matches!(item.as_ref(), FilterNode::Not(_)) => {
            format!("NOT ({})", print_filter(item))
        }
        FilterNode::Not(item) => format!("NOT {}", print_filter(item)),
        FilterNode::Cmp {
            key,
            op,
            value,
            negated,
        } => {
            if ["LIKE", "ILIKE", "REGEXP", "CONTAINS"].contains(&op.as_str()) {
                format!("{key} {}{op} {}", neg(*negated), lit(value))
            } else {
                format!("{key} {op} {}", lit(value))
            }
        }
        FilterNode::Between {
            key,
            low,
            high,
            negated,
        } => format!(
            "{key} {}BETWEEN {} AND {}",
            neg(*negated),
            lit(low),
            lit(high)
        ),
        FilterNode::In {
            key,
            values,
            negated,
        } => {
            format!(
                "{key} {}IN ({})",
                neg(*negated),
                values.iter().map(lit).collect::<Vec<_>>().join(", ")
            )
        }
        FilterNode::InCatalog { key, name, negated } => format!(
            "{key} {}IN catalog({})",
            neg(*negated),
            lit(&Value::Str(name.clone()))
        ),
        FilterNode::InQuery {
            key,
            query,
            negated,
        } => format!(
            "{key} {}IN query({})",
            neg(*negated),
            lit(&Value::Str(query.clone()))
        ),
        FilterNode::Exists { key, negated } => format!("{key} {}EXISTS", neg(*negated)),
        FilterNode::Func { name, key, args } => {
            let args: Vec<String> = args
                .iter()
                .map(|a| match a {
                    FuncArg::List(items) => {
                        format!("[{}]", items.iter().map(lit).collect::<Vec<_>>().join(", "))
                    }
                    FuncArg::Value(v) => lit(v),
                })
                .collect();
            if args.is_empty() {
                format!("{name}({key})")
            } else {
                format!("{name}({key}, {})", args.join(", "))
            }
        }
        FilterNode::FullText { text } => lit(&Value::Str(text.clone())),
    }
}

/// `parse.percentile_level`: the quantile a percentile name reads (`p95` -> 0.95, `p99.9` -> 0.999),
/// or None for any other name. A percentile is `p` and a number strictly between 0 and 100 with at
/// most two decimals, written one way (`PERCENTILE_PATTERN`: not `p05`, `p99.90`, `p0` or `p100`).
pub fn percentile_level(name: &str) -> Option<f64> {
    let rest = name.strip_prefix('p')?;
    let (int, frac) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let frac_ok = |f: &str| (1..=2).contains(&f.len()) && all_digits(f) && !f.ends_with('0');
    let ok = if int == "0" {
        frac.is_some_and(frac_ok)
    } else {
        all_digits(int)
            && (1..=2).contains(&int.len())
            && !int.starts_with('0')
            && frac.is_none_or(frac_ok)
    };
    if !ok {
        return None;
    }
    // float(Decimal(name[1:]) / 100): the nearest double of digits x 10^-(decimals + 2).
    let frac = frac.unwrap_or("");
    format!("{int}{frac}e-{}", frac.len() + 2)
        .parse::<f64>()
        .ok()
}

// --------------------------------------------------------------------------- parsing

/// `MAX_TEXT`: the most characters a filter, `having`, aggregation or formula may have.
pub const MAX_TEXT: usize = 10_000;
/// `MAX_DEPTH`: the most `(` and `[` a text may nest (counted outside quotes, as `guard` counts).
pub const MAX_DEPTH: usize = 64;
/// `MAX_NUMBER`: the most characters a numeric literal may have.
pub const MAX_NUMBER: usize = 64;
/// `MAX_CACHED_TEXT`: filter and `having` trees are cached for texts at most this long.
pub const MAX_CACHED_TEXT: usize = 500;
/// Rust's own bound, checked before parsing: the most frames Python's parser may need for a text
/// Rust answers. Python's parsers recurse, and past its 1,000-frame recursion limit Python raises
/// RecursionError, which `bounded` turns into "the expression is nested too deeply". Whether a deep
/// text reaches that limit depends on how deep Python's stack already is when it parses, so its
/// answer isn't the text's own. Rust answers a text only while Python needs at most this many frames
/// (leaving 300 to its caller; the server calls the parsers from far shallower stacks), and gives
/// every deeper text no answer ([`Unparsed::Failed`]). [`python_frames`] estimates the frames.
pub const PYTHON_FRAMES: usize = 700;

/// `parse.AGG_FUNCS`: the built-in aggregations (percentiles beyond these five are names
/// `PERCENTILE_PATTERN` accepts).
pub const AGG_FUNCS: [&str; 13] = [
    "count",
    "count_distinct",
    "sum",
    "avg",
    "min",
    "max",
    "max_by",
    "p50",
    "p75",
    "p90",
    "p95",
    "p99",
    "rate",
];
/// `parse.PERCENTILE_EXAMPLE`.
pub const PERCENTILE_EXAMPLE: &str = "p and a number strictly between 0 and 100 with at most two decimals, such as p95, p99.9 or p99.99";
/// `sorted(AGG_FUNCS - _PRESETS)`, as the unknown-aggregation fix lists them.
const AGG_CHOICES: &str = "avg, count, count_distinct, max, max_by, min, rate, sum";
/// `parse._ACROSS_ENTITY`: aggregations that need no field (and every percentile).
const ACROSS_ENTITY: [&str; 4] = ["max", "min", "avg", "sum"];
/// `parse.FORMULA_FUNCS`: a formula's functions and how many arguments each takes.
const FORMULA_FUNCS: [(&str, usize); 4] = [("abs", 1), ("min", 2), ("max", 2), ("now", 0)];

/// Why a parse function returned no tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unparsed {
    /// The text doesn't parse: Python's `ParseError`.
    Syntax(ParseError),
    /// There is no reliable answer within the parser limits.
    Failed(String),
}

impl From<ParseError> for Unparsed {
    fn from(e: ParseError) -> Unparsed {
        Unparsed::Syntax(e)
    }
}

/// `text[:n]`, in characters.
fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `f"{n:,}"`.
fn thousands(n: usize) -> String {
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

/// `parse.guard`: a text too long, or nesting `(` and `[` too deeply, is a ParseError with a fix.
/// Quoted text is skipped; a `)` past the opening ones counts below zero, as Python counts.
pub fn guard(text: &str, what: &str) -> Result<(), ParseError> {
    if text.chars().count() > MAX_TEXT {
        return Err(ParseError::new(
            what,
            &first_chars(text, 80),
            0,
            format!(
                "at most {} characters; split the condition into simpler queries",
                thousands(MAX_TEXT)
            ),
        ));
    }
    let max_depth = i64::try_from(MAX_DEPTH).unwrap_or(i64::MAX);
    let (mut depth, mut quote, mut escaped) = (0i64, None::<char>, false);
    for (pos, ch) in text.chars().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' | '[' => {
                depth += 1;
                if depth > max_depth {
                    return Err(ParseError::new(
                        what,
                        text,
                        pos,
                        format!("at most {MAX_DEPTH} nested parentheses; simplify the expression"),
                    ));
                }
            }
            ')' | ']' => depth -= 1,
            _ => {}
        }
    }
    Ok(())
}

/// How deep a text nests, outside quotes: the most `(` and `[` open at once; the most `+` and `-`
/// signs on one path (a run of signs separated only by the lexers' whitespace, plus the run before
/// each enclosing parenthesis), where the parsers recurse; and how many arithmetic
/// operators (`+ - * / %`) and minus signs it has, which bound how deep Python's parsers recurse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Nesting {
    pub(crate) parens: usize,
    pub(crate) signs: usize,
    pub(crate) operators: usize,
    pub(crate) minus: usize,
}

pub(crate) fn nesting(text: &str) -> Nesting {
    let mut out = Nesting::default();
    let (mut quote, mut escaped) = (None::<char>, false);
    let mut enclosing: Vec<usize> = Vec::new();
    let (mut enclosing_signs, mut run) = (0usize, 0usize);
    for ch in text.chars() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if matches!(ch, '+' | '-' | '*' | '/' | '%') {
            out.operators = out.operators.saturating_add(1);
            out.minus = out.minus.saturating_add(usize::from(ch == '-'));
        }
        match ch {
            '+' | '-' => {
                run = run.saturating_add(1);
                out.signs = out.signs.max(enclosing_signs.saturating_add(run));
            }
            ' ' | '\t' | '\r' | '\n' => {}
            '(' | '[' => {
                enclosing.push(run);
                enclosing_signs = enclosing_signs.saturating_add(run);
                run = 0;
                out.parens = out.parens.max(enclosing.len());
            }
            ')' | ']' => {
                if let Some(r) = enclosing.pop() {
                    enclosing_signs = enclosing_signs.saturating_sub(r);
                }
                run = 0;
            }
            '\'' | '"' => {
                quote = Some(ch);
                run = 0;
            }
            _ => run = 0,
        }
    }
    out
}

/// An upper bound on the Python frames `parse` needs to read `text` of kind `what`, measured on
/// Python 3.12 and checked against Python on random deep texts and edge cases:
/// filters about 4 frames per parenthesis (at most 333 within [`MAX_DEPTH`], so every
/// filter is answered); `having` 3 per sign or operator (its tree builder recurses once per
/// operator of a chain) and 5 per parenthesis; formulas 1 per minus sign and 3 per parenthesis;
/// aggregations don't recurse.
pub fn python_frames(what: &str, text: &str) -> usize {
    let n = nesting(text);
    let (fixed, per_paren, per_operator, per_minus) = match what {
        "filter" => (77, 4, 0, 0),
        "having" => (50, 5, 3, 0),
        "formula" => (13, 3, 0, 1),
        _ => (0, 0, 0, 0),
    };
    let sum = [
        fixed,
        n.parens.saturating_mul(per_paren),
        n.operators.saturating_mul(per_operator),
        n.minus.saturating_mul(per_minus),
    ];
    sum.into_iter().fold(0usize, usize::saturating_add)
}

/// [`PYTHON_FRAMES`]: no answer for a text Python may not read the same way twice.
fn within_python_s_reach(what: &str, text: &str) -> Result<(), Unparsed> {
    let frames = python_frames(what, text);
    if frames > PYTHON_FRAMES {
        return Err(Unparsed::Failed(format!(
            "Python's parser needs up to {frames} frames of its 1,000-frame recursion limit for this \
             {what}, so its answer depends on how deep its stack is; Rust answers within {PYTHON_FRAMES}"
        )));
    }
    Ok(())
}

/// `parse.bounded`'s depth check: a tree deeper than [`MAX_AST_DEPTH`] is a ParseError, and is taken
/// apart without recursion (it can be thousands of levels deep). Its other half, Python's
/// RecursionError as "nested too deeply", is never reached by a text Rust answers
/// ([`PYTHON_FRAMES`]).
fn bounded<T>(
    what: &str,
    text: &str,
    node: T,
    depth: fn(&T) -> usize,
    dismantle: fn(T),
) -> Result<T, ParseError> {
    if depth(&node) > MAX_AST_DEPTH {
        dismantle(node);
        return Err(ParseError::new(
            what,
            &first_chars(text, 80),
            0,
            format!("the expression is too long ({MAX_AST_DEPTH} steps deep at most); split it up"),
        ));
    }
    Ok(node)
}

/// Parse a filter without caching the result.
pub fn parse_filter(text: &str) -> Result<FilterNode, Unparsed> {
    guard(text, "filter")?;
    let node = crate::filter::build_filter(text, nesting(text))?;
    Ok(bounded(
        "filter",
        text,
        node,
        filter_depth,
        teardown::filter,
    )?)
}

/// `parse.filter_variables`: the dashboard variables (bare `$name`) in a filter and their positions.
/// A variable is legal only as the value of `key = $v`, `key IN $v` and `hasAny/hasAll(key, $v)`.
/// A filter too long or too deep to parse is only lexed, so every variable is `unparsed` (and
/// [`parse_filter`] reports the problem). Python always answers; the error is this port's: no
/// answer ([`Unparsed::Failed`]) for a text whose answer could differ from Python's.
pub fn filter_variables(text: &str) -> Result<Vec<FilterVariable>, Unparsed> {
    if guard(text, "filter").is_err() {
        return crate::filter::lexed_variables(text);
    }
    crate::filter::find_filter_variables(text, nesting(text))
}

/// `parse.omit_filter_predicates`: the filter without the predicates that hold the variables at
/// `positions` (character offsets, ascending); `None` when nothing is left. A ParseError for a
/// filter `guard` refuses, one that doesn't parse with variables, and a `hasAny`/`hasAll` left out
/// whose first argument isn't a field.
pub fn omit_filter_predicates(text: &str, positions: &[usize]) -> Result<Option<String>, Unparsed> {
    omit_with_compaction(text, positions).map(|(kept, _)| kept)
}

pub(crate) fn omit_with_compaction(
    text: &str,
    positions: &[usize],
) -> Result<(Option<String>, bool), Unparsed> {
    guard(text, "filter")?;
    crate::filter::omit_filter_predicates(text, positions, nesting(text))
}

/// Parse a HAVING condition without caching the result.
pub fn parse_having(text: &str) -> Result<HavingNode, Unparsed> {
    guard(text, "having")?;
    within_python_s_reach("having", text)?;
    let node = crate::having::build_having(text, nesting(text))?;
    Ok(bounded(
        "having",
        text,
        node,
        having_depth,
        teardown::having,
    )?)
}

// The hand-written sub-languages: `parse.lex` and `parse._Cursor`, then aggregations and formulas.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokKind {
    Key,
    Str,
    Num,
    Op,
    Lp,
    Rp,
    Lb,
    Rb,
    Comma,
    Eof,
}

impl TokKind {
    /// `parse._TOKEN_NAMES`.
    fn name(self) -> &'static str {
        match self {
            TokKind::Num => "a number",
            TokKind::Str => "a quoted value",
            TokKind::Key => "a name",
            TokKind::Lp => "'('",
            TokKind::Rp => "')'",
            TokKind::Lb => "'['",
            TokKind::Rb => "']'",
            TokKind::Comma => "','",
            TokKind::Op => "an operator",
            TokKind::Eof => "the end",
        }
    }
}

/// `parse.Tok`: `value` is a string's text without its quotes and escapes; `pos` a character offset.
#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    value: String,
    pos: usize,
}

/// Python's `\d`: an ASCII digit or any other script's decimal digit (Unicode category Nd).
fn is_py_digit(c: char) -> bool {
    c.is_ascii_digit() || crate::pyunicode::decimal(c).is_some()
}

fn digits_at(s: &[char], i: usize) -> usize {
    s.get(i..).map_or(0, |rest| {
        rest.iter().take_while(|c| is_py_digit(**c)).count()
    })
}

fn char_at(s: &[char], i: usize) -> Option<char> {
    s.get(i).copied()
}

/// `_token_re`'s `num` alternative at `at`, matched as Python's backtracking matcher does:
/// `[+-]?(?:\d+\.\d*|\.\d+|\d+)(?:[eE][+-]?\d+)?(?![A-Za-z_])` (no sign in arithmetic mode).
/// Each alternative is tried longest first, and a shorter one when the lookahead fails, so
/// `123abc` reads `12`. Returns the match's length in characters.
fn match_num(s: &[char], at: usize, signed: bool) -> Option<usize> {
    let mut i = at;
    if signed && matches!(char_at(s, i), Some('+' | '-')) {
        i += 1;
    }
    let mut ends = Vec::new(); // where the mantissa may end, in the matcher's order
    let d = digits_at(s, i);
    if d > 0 && char_at(s, i + d) == Some('.') {
        let f = digits_at(s, i + d + 1);
        ends.extend((0..=f).rev().map(|k| i + d + 1 + k));
    }
    if char_at(s, i) == Some('.') {
        let f = digits_at(s, i + 1);
        ends.extend((1..=f).rev().map(|k| i + 1 + k));
    }
    ends.extend((1..=d).rev().map(|k| i + k));
    let free =
        |end: usize| !matches!(char_at(s, end), Some(c) if c.is_ascii_alphabetic() || c == '_');
    for m in ends {
        if matches!(char_at(s, m), Some('e' | 'E')) {
            let mut j = m + 1;
            if matches!(char_at(s, j), Some('+' | '-')) {
                j += 1;
            }
            let e = digits_at(s, j);
            if let Some(k) = (1..=e).rev().find(|k| free(j + k)) {
                return Some(j + k - at);
            }
        }
        if free(m) {
            return Some(m - at);
        }
    }
    None
}

/// A quoted string at `at` (`'...'` or `"..."`, backslash escapes, an escape never of a newline).
fn match_str(s: &[char], at: usize) -> Option<usize> {
    let q = char_at(s, at).filter(|c| *c == '\'' || *c == '"')?;
    let mut i = at + 1;
    while let Some(c) = char_at(s, i) {
        if c == q {
            return Some(i + 1 - at);
        }
        if c == '\\' {
            match char_at(s, i + 1) {
                Some(next) if next != '\n' => i += 2,
                _ => return None,
            }
        } else {
            i += 1;
        }
    }
    None
}

/// A key at `at`: a segment, then `.segment`, `[]`, `[*]` or `.digits` repeated. Filter mode's
/// segments also take `{ # } : - /`.
fn match_key(s: &[char], at: usize, arithmetic: bool) -> Option<usize> {
    let start = |c: char| {
        c.is_ascii_alphabetic()
            || matches!(c, '$' | '_' | '@')
            || (!arithmetic && matches!(c, '{' | '#'))
    };
    let inner = |c: char| {
        c.is_ascii_alphanumeric()
            || matches!(c, '$' | '_' | '@')
            || (!arithmetic && matches!(c, '#' | '{' | '}' | ':' | '-' | '/'))
    };
    let segment = |i: usize| -> Option<usize> {
        char_at(s, i).filter(|c| start(*c))?;
        Some(
            1 + s
                .get(i + 1..)
                .map_or(0, |rest| rest.iter().take_while(|c| inner(**c)).count()),
        )
    };
    let mut i = at + segment(at)?;
    loop {
        if char_at(s, i) == Some('.') {
            if let Some(len) = segment(i + 1) {
                i += 1 + len;
                continue;
            }
        }
        if char_at(s, i) == Some('[') && char_at(s, i + 1) == Some(']') {
            i += 2;
            continue;
        }
        if char_at(s, i) == Some('[')
            && char_at(s, i + 1) == Some('*')
            && char_at(s, i + 2) == Some(']')
        {
            i += 3;
            continue;
        }
        if char_at(s, i) == Some('.') && digits_at(s, i + 1) > 0 {
            i += 1 + digits_at(s, i + 1);
            continue;
        }
        return Some(i - at);
    }
}

/// `parse.lex(text, arithmetic, keywords=False)`: the formula lexer (`arithmetic`) keeps `-` and
/// `/` as operators and leaves signs to the parser; the filter-mode lexer reads signed numbers and
/// keys with `- / : # { }`. A digit is Python's `\d`: any script's decimal digit, which `float()`
/// reads too.
fn lex(text: &str, arithmetic: bool, what: &str) -> Result<Vec<Tok>, ParseError> {
    let s: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(c) = char_at(&s, i) {
        if pyfmt::is_space(c) {
            i += s.get(i..).map_or(1, |rest| {
                rest.iter().take_while(|c| pyfmt::is_space(**c)).count()
            });
            continue;
        }
        let slice = |len: usize| -> String {
            s.get(i..i + len)
                .map_or_else(String::new, |cs| cs.iter().collect())
        };
        if let Some(len) = match_str(&s, i) {
            let raw = slice(len);
            out.push(Tok {
                kind: TokKind::Str,
                value: unescape(raw.get(1..raw.len().saturating_sub(1)).unwrap_or("")),
                pos: i,
            });
            i += len;
            continue;
        }
        if let Some(len) = match_num(&s, i, !arithmetic) {
            out.push(Tok {
                kind: TokKind::Num,
                value: slice(len),
                pos: i,
            });
            i += len;
            continue;
        }
        let two = slice(2);
        if ["==", "!=", "<>", "<=", ">=", "=>", "->", "&&", "||"].contains(&two.as_str()) {
            out.push(Tok {
                kind: TokKind::Op,
                value: two,
                pos: i,
            });
            i += 2;
            continue;
        }
        if "=<>+-*/%".contains(c) {
            out.push(Tok {
                kind: TokKind::Op,
                value: c.to_string(),
                pos: i,
            });
            i += 1;
            continue;
        }
        let punct = match c {
            '(' => Some(TokKind::Lp),
            ')' => Some(TokKind::Rp),
            '[' => Some(TokKind::Lb),
            ']' => Some(TokKind::Rb),
            ',' => Some(TokKind::Comma),
            _ => None,
        };
        if let Some(kind) = punct {
            out.push(Tok {
                kind,
                value: c.to_string(),
                pos: i,
            });
            i += 1;
            continue;
        }
        if let Some(len) = match_key(&s, i, arithmetic) {
            out.push(Tok {
                kind: TokKind::Key,
                value: slice(len),
                pos: i,
            });
            i += len;
            continue;
        }
        return Err(ParseError::new(
            what,
            text,
            i,
            format!(
                "unexpected character {}; remove it, or quote the text it belongs to",
                pyfmt::str_repr(&c.to_string())
            ),
        ));
    }
    out.push(Tok {
        kind: TokKind::Eof,
        value: String::new(),
        pos: s.len(),
    });
    Ok(out)
}

/// `re.sub(r"\\(.)", r"\1", inner)`: drop each escaping backslash (`.` never matches a newline).
pub(crate) fn unescape(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if next != '\n' {
                    out.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

/// `parse._Cursor`.
struct Cursor<'t> {
    text: &'t str,
    what: &'static str,
    toks: Vec<Tok>,
    i: usize,
    eof: Tok,
}

impl<'t> Cursor<'t> {
    fn new(text: &'t str, what: &'static str, arithmetic: bool) -> Result<Cursor<'t>, ParseError> {
        guard(text, what)?;
        let toks = lex(text, arithmetic, what)?;
        let eof = Tok {
            kind: TokKind::Eof,
            value: String::new(),
            pos: text.chars().count(),
        };
        Ok(Cursor {
            text,
            what,
            toks,
            i: 0,
            eof,
        })
    }

    fn peek(&self) -> &Tok {
        let last = self.toks.len().saturating_sub(1);
        self.toks.get(self.i.min(last)).unwrap_or(&self.eof)
    }

    fn next(&mut self) -> Tok {
        let t = self
            .toks
            .get(self.i)
            .cloned()
            .unwrap_or_else(|| self.eof.clone());
        self.i += 1;
        t
    }

    fn accept(&mut self, kind: TokKind) -> bool {
        if self.peek().kind == kind {
            self.i += 1;
            return true;
        }
        false
    }

    /// `expect(kind, hint=hint)`; without a hint, "expected <kind>, found <value>".
    fn expect(&mut self, kind: TokKind, hint: Option<&str>) -> Result<(), ParseError> {
        if self.accept(kind) {
            return Ok(());
        }
        let got = self.peek();
        let hint = match hint {
            Some(h) => h.to_string(),
            None => {
                let found = if got.value.is_empty() {
                    "the end".to_string()
                } else {
                    pyfmt::str_repr(&got.value)
                };
                format!("expected {}, found {found}", kind.name())
            }
        };
        Err(ParseError::new(self.what, self.text, got.pos, hint))
    }

    /// `fail(hint)`: a ParseError at the current token.
    fn fail<T>(&self, hint: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError::new(self.what, self.text, self.peek().pos, hint))
    }

    fn fail_at<T>(&self, pos: usize, hint: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError::new(self.what, self.text, pos, hint))
    }

    fn at_op(&self, ops: &[&str]) -> bool {
        let t = self.peek();
        t.kind == TokKind::Op && ops.contains(&t.value.as_str())
    }
}

/// `parse.percentile_problem`: why `name`, written like a percentile (`p` then digits and points),
/// isn't one, and the fix; None when it is one or isn't written like one. The digits are read as
/// Python's `Decimal` reads them.
pub fn percentile_problem(name: &str) -> Option<(String, String)> {
    let number = name.strip_prefix('p')?;
    if number.is_empty()
        || !number.chars().all(|c| c.is_ascii_digit() || c == '.')
        || percentile_level(name).is_some()
    {
        return None;
    }
    let (int, frac) = number.split_once('.').unwrap_or((number, ""));
    if frac.contains('.') || (int.is_empty() && frac.is_empty()) {
        return Some((
            format!("{name} isn't a percentile"),
            format!("write {PERCENTILE_EXAMPLE}"),
        ));
    }
    let int = int.trim_start_matches('0');
    if (int.is_empty() && frac.chars().all(|c| c == '0')) || int.len() >= 3 {
        return Some((
            format!("{name} is outside 0 to 100 (exclusive)"),
            format!("use min or max for the extremes, or write {PERCENTILE_EXAMPLE}"),
        ));
    }
    let int = if int.is_empty() { "0" } else { int };
    // Decimal.normalize() written with :f: no leading zeros, no trailing fraction zeros.
    let plain = |int: &str, frac: &str| {
        let frac = frac.trim_end_matches('0');
        if frac.is_empty() {
            int.to_string()
        } else {
            format!("{int}.{frac}")
        }
    };
    let decimals = frac.chars().count();
    if decimals > 2 {
        // max(value.quantize(Decimal("0.01"), rounding=ROUND_DOWN), Decimal("0.01"))
        let cut = frac.get(..2).unwrap_or(frac);
        let nearest = if int == "0" && cut == "00" {
            plain("0", "01")
        } else {
            plain(int, cut)
        };
        return Some((
            format!("{name} has {decimals} decimals, and a percentile has at most two"),
            format!("write p{nearest}"),
        ));
    }
    Some((
        format!("{name} isn't written plainly"),
        format!("write p{}", plain(int, frac)),
    ))
}

/// `parse.parse_aggregation`: `count()`, `p95(duration)`, `count_distinct(user.id)`, `max()`,
/// `max_by(value, ordering)`. Struct's own small grammar, parsed by hand as Python parses it.
pub fn parse_aggregation(text: &str) -> Result<Agg, ParseError> {
    // A field may be named like a filter keyword, so every word is a key.
    let mut c = Cursor::new(text, "aggregation", false)?;
    let name_tok = c.peek().clone();
    if name_tok.kind != TokKind::Key {
        return c.fail("expected an aggregation such as count() or p95(duration)");
    }
    c.next();
    let mut func = name_tok.value.to_lowercase();
    if func == "countdistinct" {
        func = "count_distinct".to_string();
    }
    if !AGG_FUNCS.contains(&func.as_str()) && percentile_level(&func).is_none() {
        if let Some((problem, fix)) = percentile_problem(&func) {
            return c.fail(format!("{problem}; {fix}"));
        }
        return c.fail(format!(
            "unknown aggregation {}; use one of: {AGG_CHOICES}, or {PERCENTILE_EXAMPLE}",
            pyfmt::str_repr(&name_tok.value)
        ));
    }
    c.expect(
        TokKind::Lp,
        Some("aggregations are called like functions, e.g. count()"),
    )?;
    let mut arg = None;
    if matches!(c.peek().kind, TokKind::Key | TokKind::Str) {
        arg = Some(c.next().value);
    }
    let mut order_by = None;
    if func == "max_by" {
        c.expect(
            TokKind::Comma,
            Some("write max_by(value_field, ordering_field)"),
        )?;
        if !matches!(c.peek().kind, TokKind::Key | TokKind::Str) {
            return c.fail("max_by needs an ordering field");
        }
        order_by = Some(c.next().value);
    }
    c.expect(
        TokKind::Rp,
        Some("max_by takes two fields; other aggregations take at most one"),
    )?;
    if c.peek().kind != TokKind::Eof {
        return c.fail("only one aggregation per query");
    }
    let counting = func == "count" || func == "rate";
    if counting && arg.is_some() {
        return c.fail_at(0, format!("{func}() takes no field; filter instead"));
    }
    let across = ACROSS_ENTITY.contains(&func.as_str()) || percentile_level(&func).is_some();
    if !counting && arg.is_none() && !across {
        return c.fail_at(0, format!("{func}() needs a field"));
    }
    Ok(Agg {
        func,
        arg,
        order_by,
    })
}

/// `parse.parse_formula`: `+ - * /`, parentheses, numbers, query names, `abs() min() max() now()`.
/// Unary minus is read without recursing; the rest recurses once per parenthesis. A text Python
/// may read differently from one call to the next gets no answer ([`PYTHON_FRAMES`]).
pub fn parse_formula(text: &str) -> Result<FormulaNode, Unparsed> {
    guard(text, "formula")?;
    within_python_s_reach("formula", text)?;
    // Any query name, e.g. `Search`, so every word is a key.
    let mut c = Cursor::new(text, "formula", true)?;
    let node = additive(&mut c)?;
    if c.peek().kind != TokKind::Eof {
        teardown::formula(node);
        let found = pyfmt::str_repr(&c.peek().value);
        return Ok(c.fail(format!("unexpected {found}"))?);
    }
    Ok(bounded(
        "formula",
        text,
        node,
        formula_depth,
        teardown::formula,
    )?)
}

/// `left op right` for each operator of `ops` in a row, left-associative.
fn binary_chain(
    c: &mut Cursor<'_>,
    ops: &[&str],
    operand: fn(&mut Cursor<'_>) -> Result<FormulaNode, ParseError>,
) -> Result<FormulaNode, ParseError> {
    let mut node = operand(c)?;
    while c.at_op(ops) {
        let op = c.next().value;
        match operand(c) {
            Ok(right) => {
                node = FormulaNode::BinOp {
                    op,
                    left: Box::new(node),
                    right: Box::new(right),
                }
            }
            Err(e) => {
                teardown::formula(node);
                return Err(e);
            }
        }
    }
    Ok(node)
}

fn additive(c: &mut Cursor<'_>) -> Result<FormulaNode, ParseError> {
    binary_chain(c, &["+", "-"], term)
}

fn term(c: &mut Cursor<'_>) -> Result<FormulaNode, ParseError> {
    binary_chain(c, &["*", "/"], factor)
}

/// `_factor`: unary minus, a number, a parenthesized formula, a function call or a query name.
fn factor(c: &mut Cursor<'_>) -> Result<FormulaNode, ParseError> {
    let mut negations = 0usize;
    while c.at_op(&["-"]) {
        c.next();
        negations += 1;
    }
    let mut node = atom(c)?;
    for _ in 0..negations {
        node = FormulaNode::Neg(Box::new(node));
    }
    Ok(node)
}

fn atom(c: &mut Cursor<'_>) -> Result<FormulaNode, ParseError> {
    let t = c.peek().clone();
    match t.kind {
        TokKind::Num => {
            c.next();
            if t.value.chars().count() > MAX_NUMBER {
                return c.fail_at(
                    t.pos,
                    format!("numbers have at most {MAX_NUMBER} characters; use a shorter number"),
                );
            }
            match pyfmt::parse_float(&t.value) {
                Some(v) if v.is_finite() => Ok(FormulaNode::Num(v)),
                _ => c.fail_at(
                    t.pos,
                    format!(
                        "the number {} is out of range; use a finite number",
                        t.value
                    ),
                ),
            }
        }
        TokKind::Lp => {
            c.next();
            let node = additive(c)?;
            if let Err(e) = c.expect(TokKind::Rp, Some("missing ')'")) {
                teardown::formula(node);
                return Err(e);
            }
            Ok(node)
        }
        TokKind::Key => {
            c.next();
            if c.peek().kind == TokKind::Lp {
                let name = t.value.to_lowercase();
                let Some(&(_, arity)) = FORMULA_FUNCS.iter().find(|(f, _)| *f == name) else {
                    return c.fail(format!(
                        "unknown function {}; formulas allow abs(), min(x, y), max(x, y), now()",
                        pyfmt::str_repr(&t.value)
                    ));
                };
                c.next();
                let mut args = Vec::new();
                let parsed = (|| {
                    if c.peek().kind != TokKind::Rp {
                        args.push(additive(c)?);
                        while c.accept(TokKind::Comma) {
                            args.push(additive(c)?);
                        }
                    }
                    c.expect(TokKind::Rp, None)?;
                    if args.len() != arity {
                        return c.fail(format!("{name}() takes {arity} argument(s)"));
                    }
                    Ok(())
                })();
                if let Err(e) = parsed {
                    args.into_iter().for_each(teardown::formula);
                    return Err(e);
                }
                return Ok(FormulaNode::Call { name, args });
            }
            if t.value.contains('.') {
                return c.fail(format!(
                    "{} looks like a field; formulas combine query names such as A / B",
                    pyfmt::str_repr(&t.value)
                ));
            }
            Ok(FormulaNode::Ref(t.value))
        }
        _ => c.fail("expected a number, a query name, or a function"),
    }
}

// --------------------------------------------------------------------------- trace operators

/// `parse.MAX_TRACE_OPERATORS`: the most operators a trace operator may combine.
pub const MAX_TRACE_OPERATORS: usize = 10;
pub use crate::trace::{parse_trace_operator, trace_refs, TraceNode};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_negation_after_omission_round_trips() {
        let remaining = omit_filter_predicates("NOT (x=$v OR NOT a=1)", &[7])
            .unwrap()
            .unwrap();
        let tree = parse_filter(&remaining).unwrap();
        let printed = print_filter(&tree);
        assert_eq!(printed, "NOT (NOT a = 1)");
        assert_eq!(parse_filter(&printed).unwrap(), tree);
    }

    #[test]
    fn percentile_levels_are_the_nearest_double_of_the_decimal() {
        assert_eq!(percentile_level("p95"), Some(0.95));
        assert_eq!(percentile_level("p99.9"), Some(0.999));
        assert_eq!(percentile_level("p0.5"), Some(0.005));
        assert_eq!(percentile_level("p99.99"), Some(0.9999));
        for bad in [
            "p0", "p100", "p05", "p99.90", "p99.999", "p", "p.5", "p0.0", "x95", "p9a", "p1.",
            "p+5",
        ] {
            assert_eq!(percentile_level(bad), None, "{bad}");
        }
    }

    #[test]
    fn ints_read_as_python_reads_them() {
        assert_eq!(PyInt::parse("007").unwrap().text(), "7");
        assert_eq!(PyInt::parse("-0").unwrap().text(), "0");
        assert_eq!(PyInt::parse("+5").unwrap().text(), "5");
        assert_eq!(
            PyInt::parse("123456789012345678901234567890")
                .unwrap()
                .to_f64(),
            1.2345678901234568e29
        );
        assert!(PyInt::parse("1.5").is_none());
    }

    #[test]
    fn nesting_counts_parentheses_and_sign_runs_outside_quotes() {
        let n = |text: &str| {
            let n = nesting(text);
            (n.parens, n.signs)
        };
        assert_eq!(n("count() > 1"), (1, 0));
        assert_eq!(n("- - -count() > 1"), (1, 3));
        assert_eq!(n("--(--(x))"), (2, 4));
        assert_eq!(n("a - b - c"), (0, 1));
        assert_eq!(n("'---(((' = -1"), (0, 1));
        assert_eq!(n(")))((x"), (2, 0));
    }

    #[test]
    fn guard_counts_closing_parentheses_below_zero_as_python_does() {
        assert!(guard(&format!("{}a", "(".repeat(64)), "filter").is_ok());
        let e = guard(&format!("{}a", "(".repeat(65)), "filter").unwrap_err();
        assert_eq!(e.pos, 64);
        assert!(guard(&format!("){}a", "(".repeat(65)), "filter").is_ok());
        assert!(guard(&format!("'(((('{}a", "(".repeat(64)), "filter").is_ok());
        assert_eq!(thousands(10_000), "10,000");
        assert_eq!(thousands(999), "999");
    }

    #[test]
    fn percentile_problems_read_the_digits_as_decimals() {
        let problem = |name: &str| percentile_problem(name).map(|(p, f)| format!("{p}; {f}"));
        assert_eq!(problem("p95"), None);
        assert_eq!(problem("sum"), None);
        assert_eq!(
            problem("p05").as_deref(),
            Some("p05 isn't written plainly; write p5")
        );
        assert_eq!(
            problem("p99.999").as_deref(),
            Some("p99.999 has 3 decimals, and a percentile has at most two; write p99.99")
        );
        assert_eq!(
            problem("p0.001").as_deref(),
            Some("p0.001 has 3 decimals, and a percentile has at most two; write p0.01")
        );
        assert_eq!(
            problem("p10.001").as_deref(),
            Some("p10.001 has 3 decimals, and a percentile has at most two; write p10")
        );
        assert!(problem("p100")
            .unwrap()
            .starts_with("p100 is outside 0 to 100"));
        assert!(problem("p0").unwrap().starts_with("p0 is outside 0 to 100"));
        assert!(problem("p1.2.3")
            .unwrap()
            .starts_with("p1.2.3 isn't a percentile"));
    }

    #[test]
    fn numbers_lex_as_python_s_backtracking_regex_reads_them() {
        let num = |text: &str, signed: bool| {
            let chars: Vec<char> = text.chars().collect();
            match_num(&chars, 0, signed).map(|len| chars[..len].iter().collect::<String>())
        };
        assert_eq!(num("123abc", false).as_deref(), Some("12"));
        assert_eq!(num("1e5x", false), None);
        assert_eq!(num("1e5", false).as_deref(), Some("1e5"));
        assert_eq!(num("5.e3", false).as_deref(), Some("5.e3"));
        assert_eq!(num(".5", false).as_deref(), Some(".5"));
        assert_eq!(num("-5", false), None);
        assert_eq!(num("-5", true).as_deref(), Some("-5"));
    }
}
