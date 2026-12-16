//! The one interface through which the evaluation gets parsed text (`parse`'s parse functions).
//!
//! [`TextParser`] parses in Rust. [`Trees`] answers from previously recorded trees (including
//! Python results), so a check can be replayed without parsing again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::errors::ConditionError;
use crate::parse::{self, Agg, FilterNode, FormulaNode, HavingNode, Unparsed, MAX_CACHED_TEXT};

/// Why a parse function returned no tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseFailure {
    /// The text doesn't parse: Python's `ParseError` (a `ConditionError`), with its `str()`.
    Syntax(ConditionError),
    /// This parser can't say (a table without the text, or a parse that didn't finish).
    Unavailable,
}

pub type Parsed<T> = Result<T, ParseFailure>;

/// `parse_filter`, `parse_having`, `parse_aggregation` and `parse_formula`.
pub trait Parser: Send + Sync {
    fn filter(&self, text: &str) -> Parsed<FilterNode>;
    fn having(&self, text: &str) -> Parsed<HavingNode>;
    fn aggregation(&self, text: &str) -> Parsed<Agg>;
    fn formula(&self, text: &str) -> Parsed<FormulaNode>;
}

/// Trees parsed elsewhere, by their text. A text it doesn't hold is [`ParseFailure::Unavailable`].
///
/// A tree deeper than [`MAX_AST_DEPTH`] is never kept: insertion measures it without recursion,
/// takes it apart without recursion, and keeps a stand-in one level deeper than the limit, which
/// the evaluation refuses (`Refusal::Invalid`) before any read. So cloning, answering and dropping
/// a `Trees` only ever recurse through trees within the limit.
#[derive(Clone, Debug, Default)]
pub struct Trees {
    filters: HashMap<String, Result<FilterNode, ConditionError>>,
    havings: HashMap<String, Result<HavingNode, ConditionError>>,
    aggregations: HashMap<String, Result<Agg, ConditionError>>,
    formulas: HashMap<String, Result<FormulaNode, ConditionError>>,
}

impl Trees {
    pub fn new() -> Trees {
        Trees::default()
    }

    /// `text`'s filter tree, or the `ParseError` Python raises for it.
    pub fn insert_filter(
        &mut self,
        text: impl Into<String>,
        tree: Result<FilterNode, ConditionError>,
    ) {
        let kept = tree.map(|t| {
            if filter_depth(&t) > MAX_AST_DEPTH {
                teardown::filter(t);
                too_deep::filter()
            } else {
                t
            }
        });
        self.filters.insert(text.into(), kept);
    }

    /// `text`'s `having` tree, or the `ParseError` Python raises for it.
    pub fn insert_having(
        &mut self,
        text: impl Into<String>,
        tree: Result<HavingNode, ConditionError>,
    ) {
        let kept = tree.map(|t| {
            if having_depth(&t) > MAX_AST_DEPTH {
                teardown::having(t);
                too_deep::having()
            } else {
                t
            }
        });
        self.havings.insert(text.into(), kept);
    }

    /// `text`'s aggregation, or the `ParseError` Python raises for it.
    pub fn insert_aggregation(
        &mut self,
        text: impl Into<String>,
        tree: Result<Agg, ConditionError>,
    ) {
        self.aggregations.insert(text.into(), tree);
    }

    /// `text`'s formula tree, or the `ParseError` Python raises for it.
    pub fn insert_formula(
        &mut self,
        text: impl Into<String>,
        tree: Result<FormulaNode, ConditionError>,
    ) {
        let kept = tree.map(|t| {
            if formula_depth(&t) > MAX_AST_DEPTH {
                teardown::formula(t);
                too_deep::formula()
            } else {
                t
            }
        });
        self.formulas.insert(text.into(), kept);
    }
}

/// Stand-ins one level deeper than [`MAX_AST_DEPTH`], for a tree [`Trees`] doesn't keep.
mod too_deep {
    use super::MAX_AST_DEPTH;
    use crate::parse::{FilterNode, FormulaNode, HavingNode};

    pub(super) fn filter() -> FilterNode {
        let mut node = FilterNode::FullText {
            text: String::new(),
        };
        for _ in 0..MAX_AST_DEPTH {
            node = FilterNode::Not(Box::new(node));
        }
        node
    }

    pub(super) fn formula() -> FormulaNode {
        let mut node = FormulaNode::Num(0.0);
        for _ in 0..MAX_AST_DEPTH {
            node = FormulaNode::Neg(Box::new(node));
        }
        node
    }

    pub(super) fn having() -> HavingNode {
        let mut node = HavingNode::HIn {
            left: FormulaNode::Num(0.0),
            values: Vec::new(),
            negated: false,
        };
        for _ in 0..MAX_AST_DEPTH - 1 {
            node = HavingNode::Not(Box::new(node));
        }
        node
    }
}

/// Taking a tree apart without recursion: each node's children are moved onto a stack before the
/// node is dropped, so dropping a tree of any depth uses constant stack.
pub(crate) mod teardown {
    use crate::parse::{FilterNode, FormulaNode, HavingNode};

    pub(crate) fn filter(tree: FilterNode) {
        let mut stack = vec![tree];
        while let Some(mut node) = stack.pop() {
            match &mut node {
                FilterNode::Or(items) | FilterNode::And(items) => stack.append(items),
                FilterNode::Not(item) => stack.push(std::mem::replace(
                    &mut **item,
                    FilterNode::FullText {
                        text: String::new(),
                    },
                )),
                _ => {}
            }
        }
    }

    pub(crate) fn formula(tree: FormulaNode) {
        let mut stack = vec![tree];
        while let Some(mut node) = stack.pop() {
            match &mut node {
                FormulaNode::Call { args, .. } => stack.append(args),
                FormulaNode::BinOp { left, right, .. } => {
                    stack.push(std::mem::replace(&mut **left, FormulaNode::Num(0.0)));
                    stack.push(std::mem::replace(&mut **right, FormulaNode::Num(0.0)));
                }
                FormulaNode::Neg(item) => {
                    stack.push(std::mem::replace(&mut **item, FormulaNode::Num(0.0)))
                }
                _ => {}
            }
        }
    }

    pub(crate) fn having(tree: HavingNode) {
        let mut stack = vec![tree];
        while let Some(mut node) = stack.pop() {
            match &mut node {
                HavingNode::Or(items) | HavingNode::And(items) => stack.append(items),
                HavingNode::Not(item) => stack.push(std::mem::replace(
                    &mut **item,
                    HavingNode::HIn {
                        left: FormulaNode::Num(0.0),
                        values: Vec::new(),
                        negated: false,
                    },
                )),
                HavingNode::HCmp { left, right, .. } => {
                    formula(std::mem::replace(left, FormulaNode::Num(0.0)));
                    formula(std::mem::replace(right, FormulaNode::Num(0.0)));
                }
                HavingNode::HIn { left, .. } => {
                    formula(std::mem::replace(left, FormulaNode::Num(0.0)))
                }
            }
        }
    }
}

fn answer<T: Clone>(table: &HashMap<String, Result<T, ConditionError>>, text: &str) -> Parsed<T> {
    match table.get(text) {
        Some(Ok(tree)) => Ok(tree.clone()),
        Some(Err(e)) => Err(ParseFailure::Syntax(e.clone())),
        None => Err(ParseFailure::Unavailable),
    }
}

impl Parser for Trees {
    fn filter(&self, text: &str) -> Parsed<FilterNode> {
        answer(&self.filters, text)
    }

    fn having(&self, text: &str) -> Parsed<HavingNode> {
        answer(&self.havings, text)
    }

    fn aggregation(&self, text: &str) -> Parsed<Agg> {
        answer(&self.aggregations, text)
    }

    fn formula(&self, text: &str) -> Parsed<FormulaNode> {
        answer(&self.formulas, text)
    }
}

impl From<Unparsed> for ParseFailure {
    fn from(u: Unparsed) -> ParseFailure {
        match u {
            Unparsed::Syntax(e) => ParseFailure::Syntax(e.into()),
            Unparsed::Failed(_) => ParseFailure::Unavailable,
        }
    }
}

/// Parses query expressions through [`crate::parse`].
///
/// Filter and `having` trees (and syntax errors) are cached by text, as `parse`'s
/// `lru_cache`s keep them: 4,096 filters and 1,024 `having` texts of at most
/// [`crate::parse::MAX_CACHED_TEXT`] characters, the least recently used dropped first; a cache's
/// lock is held to look a text up or keep it, never while parsing. A parse that didn't finish
/// ([`ParseFailure::Unavailable`]) isn't cached. Aggregations and formulas are parsed each time,
/// as in Python.
#[derive(Debug)]
pub struct TextParser {
    filters: Mutex<Lru<FilterNode>>,
    havings: Mutex<Lru<HavingNode>>,
}

impl Default for TextParser {
    fn default() -> TextParser {
        TextParser::new()
    }
}

impl TextParser {
    pub fn new() -> TextParser {
        TextParser {
            filters: Mutex::new(Lru::new(4096)),
            havings: Mutex::new(Lru::new(1024)),
        }
    }

    /// The evaluator's parser: one `TextParser`, built once per process and shared by every check
    /// (`Arc<dyn Parser>`, `Send + Sync`), so its caches serve them all.
    ///
    /// Parsing enforces text, nesting and tree depth limits. Only the bounded result caches
    /// on this instance persist across checks. Longer texts bypass those caches.
    pub fn shared() -> Arc<dyn Parser> {
        Arc::new(TextParser::new())
    }

    /// How many filter and `having` trees the caches hold.
    pub fn cached(&self) -> (usize, usize) {
        (lock(&self.filters).len(), lock(&self.havings).len())
    }
}

fn lock<T>(cache: &Mutex<Lru<T>>) -> std::sync::MutexGuard<'_, Lru<T>> {
    // A panic never happens while the lock is held (parsing runs outside it).
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cached<T: Clone>(
    cache: &Mutex<Lru<T>>,
    text: &str,
    parse: fn(&str) -> Result<T, Unparsed>,
) -> Parsed<T> {
    let cacheable = text.chars().count() <= MAX_CACHED_TEXT;
    if cacheable {
        if let Some(hit) = lock(cache).get(text) {
            return hit;
        }
    }
    let parsed: Parsed<T> = parse(text).map_err(ParseFailure::from);
    if cacheable && !matches!(parsed, Err(ParseFailure::Unavailable)) {
        lock(cache).put(text, parsed.clone());
    }
    parsed
}

impl Parser for TextParser {
    fn filter(&self, text: &str) -> Parsed<FilterNode> {
        cached(&self.filters, text, parse::parse_filter)
    }

    fn having(&self, text: &str) -> Parsed<HavingNode> {
        cached(&self.havings, text, parse::parse_having)
    }

    fn aggregation(&self, text: &str) -> Parsed<Agg> {
        parse::parse_aggregation(text).map_err(|e| ParseFailure::Syntax(e.into()))
    }

    fn formula(&self, text: &str) -> Parsed<FormulaNode> {
        parse::parse_formula(text).map_err(ParseFailure::from)
    }
}

/// Compatibility counters for the evaluator's existing health metrics.
/// No prediction state is retained by the handwritten parsers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PredictionCache {
    pub parser_states: usize,
    pub lexer_states: usize,
    pub contexts: usize,
    pub resets: usize,
    pub deferred: usize,
}

/// Retained for consumers of the previous parser metrics interface.
pub const MAX_PREDICTION_STATES: usize = 8192;

/// No parser or lexer prediction caches are allocated.
pub fn prediction_cache() -> PredictionCache {
    PredictionCache::default()
}

/// Kept for compatibility. This does not flush cached results on a [`TextParser`].
pub fn reset_prediction_caches() {}

/// A least-recently-used map of parse results by text.
#[derive(Debug)]
struct Lru<T> {
    capacity: usize,
    tick: u64,
    entries: HashMap<String, (u64, Parsed<T>)>,
}

impl<T: Clone> Lru<T> {
    fn new(capacity: usize) -> Lru<T> {
        Lru {
            capacity,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&mut self, text: &str) -> Option<Parsed<T>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(text).map(|(used, parsed)| {
            *used = tick;
            parsed.clone()
        })
    }

    fn put(&mut self, text: &str, parsed: Parsed<T>) {
        self.tick += 1;
        if self.entries.len() >= self.capacity && !self.entries.contains_key(text) {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                self.entries.remove(&key);
            }
        }
        self.entries.insert(text.to_string(), (self.tick, parsed));
    }
}

/// `parse.MAX_AST_DEPTH`: the deepest tree Python's parse functions return.
pub const MAX_AST_DEPTH: usize = 200;

/// A tree's depth as `parse.ast_depth` counts it (each node one level), without recursion.
pub fn filter_depth(node: &FilterNode) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(node, 1usize)];
    while let Some((n, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        match n {
            FilterNode::Or(items) | FilterNode::And(items) => {
                stack.extend(items.iter().map(|i| (i, depth.saturating_add(1))))
            }
            FilterNode::Not(item) => stack.push((item, depth.saturating_add(1))),
            _ => {}
        }
    }
    deepest
}

/// [`filter_depth`] for a formula or a `having` operand.
pub fn formula_depth(node: &FormulaNode) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(node, 1usize)];
    while let Some((n, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        match n {
            FormulaNode::BinOp { left, right, .. } => {
                stack.push((left, depth.saturating_add(1)));
                stack.push((right, depth.saturating_add(1)));
            }
            FormulaNode::Neg(item) => stack.push((item, depth.saturating_add(1))),
            FormulaNode::Call { args, .. } => {
                stack.extend(args.iter().map(|a| (a, depth.saturating_add(1))))
            }
            FormulaNode::HAggRef(_) => deepest = deepest.max(depth.saturating_add(1)),
            FormulaNode::Num(_) | FormulaNode::Ref(_) => {}
        }
    }
    deepest
}

/// [`filter_depth`] for `having`.
pub fn having_depth(node: &HavingNode) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(node, 1usize)];
    while let Some((n, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        match n {
            HavingNode::Or(items) | HavingNode::And(items) => {
                stack.extend(items.iter().map(|i| (i, depth.saturating_add(1))))
            }
            HavingNode::Not(item) => stack.push((item, depth.saturating_add(1))),
            HavingNode::HCmp { left, right, .. } => {
                let below = formula_depth(left).max(formula_depth(right));
                deepest = deepest.max(depth.saturating_add(below));
            }
            HavingNode::HIn { left, .. } => {
                deepest = deepest.max(depth.saturating_add(formula_depth(left)))
            }
        }
    }
    deepest
}

/// Each parse function as the evaluation calls it: a syntax error is the `ConditionError` Python
/// raises; a missing tree stops the evaluation ([`crate::Refusal::NoTree`]), and so does a tree
/// deeper than [`MAX_AST_DEPTH`], which Python's parser never returns (the evaluation walks trees
/// recursively, so the bound also keeps its stack small).
pub(crate) mod call {
    use super::{
        filter_depth, formula_depth, having_depth, teardown, ParseFailure, Parsed, Parser,
        MAX_AST_DEPTH,
    };
    use crate::errors::{Fail, Refusal};
    use crate::parse::{Agg, FilterNode, FormulaNode, HavingNode};

    fn lift<T>(
        what: &str,
        text: &str,
        parsed: Parsed<T>,
        depth: fn(&T) -> usize,
        teardown: fn(T),
    ) -> Result<T, Fail> {
        let tree = parsed.map_err(|failure| match failure {
            ParseFailure::Syntax(e) => Fail::Condition(e),
            ParseFailure::Unavailable => Fail::Refused(Refusal::NoTree {
                what: what.to_string(),
                text: text.to_string(),
            }),
        })?;
        if depth(&tree) > MAX_AST_DEPTH {
            // A parser's owned tree of any depth is taken apart without recursion.
            teardown(tree);
            return Err(Fail::Refused(Refusal::invalid(format!(
                "the parsed {what} is deeper than {MAX_AST_DEPTH} levels, which Python's parser never returns"
            ))));
        }
        Ok(tree)
    }

    pub(crate) fn filter(parser: &dyn Parser, text: &str) -> Result<FilterNode, Fail> {
        lift(
            "filter",
            text,
            parser.filter(text),
            filter_depth,
            teardown::filter,
        )
    }

    pub(crate) fn having(parser: &dyn Parser, text: &str) -> Result<HavingNode, Fail> {
        lift(
            "having",
            text,
            parser.having(text),
            having_depth,
            teardown::having,
        )
    }

    /// `count()` and `max()`, the defaults Python's code writes for a query without an aggregation,
    /// parse the same everywhere, so a parser that lacks them still answers them.
    pub(crate) fn aggregation(parser: &dyn Parser, text: &str) -> Result<Agg, Fail> {
        match parser.aggregation(text) {
            Err(ParseFailure::Unavailable) if text == "count()" || text == "max()" => Ok(Agg {
                func: text.trim_end_matches("()").to_string(),
                arg: None,
                order_by: None,
            }),
            parsed => lift("aggregation", text, parsed, |_| 1, drop),
        }
    }

    pub(crate) fn formula(parser: &dyn Parser, text: &str) -> Result<FormulaNode, Fail> {
        lift(
            "formula",
            text,
            parser.formula(text),
            formula_depth,
            teardown::formula,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_text_goes_first() {
        let mut lru: Lru<u8> = Lru::new(2);
        lru.put("a", Ok(1));
        lru.put("b", Ok(2));
        assert_eq!(lru.get("a"), Some(Ok(1)));
        lru.put("c", Ok(3));
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.get("b"), None);
        assert_eq!(lru.get("a"), Some(Ok(1)));
        lru.put("a", Ok(4));
        assert_eq!((lru.len(), lru.get("a")), (2, Some(Ok(4))));
    }
}
