//! What `contract.validate_condition` checks in a monitor's texts, and the model checks that parse
//! formulas (`_check_formula_groups`, `_check_leaf_groups`): the part of decoding a stored monitor
//! (`monitor_conditions.decode_condition_source`) that needs parsed trees.
//!
//! [`Monitor::from_json`] does the model's other checks without a parser. A stored document
//! these checks fail is never evaluated in Python: decoding it fails with the issues joined by
//! `" | "` (`ConditionSourceError`). The evaluation runs them before anything else and refuses such
//! a document with that text (`Refusal::Condition`), before any read. Without a telemetry catalog,
//! as `decode_condition_source` calls it: unknown attributes and metrics are not checked here.

use crate::contract::{
    Compound, Detect, Formula, Leaf, Monitor, Query, QueryDoc, ResultKind, Signal, TraceOperator,
    Version,
};
use std::collections::BTreeSet;

use crate::contract::Derived;
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{attribute_surface_name, resolve, resolve_known, FieldKind, KnownNames};
use crate::interfaces::{MetricType, TelemetryCatalog};
use crate::json::Json;
use crate::monitor_conditions::issue;
use crate::parse::{
    formula_refs, parse_trace_operator, percentile_level, trace_refs, Agg, FilterNode, FormulaNode,
    HavingNode, Unparsed, Value,
};
use crate::parser::{call, Parser};
use crate::pyfmt::{parse_float, str_repr};
use crate::scope::Words;

/// `contract.NAMED_SETS`.
const NAMED_SETS: [&str; 1] = ["deprecated_models"];

// --------------------------------------------------------------------------- did you mean

/// `difflib.SequenceMatcher(None, a, b)` as far as `ratio`, `quick_ratio` and `real_quick_ratio`
/// need it (no junk; `autojunk` drops popular elements of a `b` of 200 or more).
struct Matcher {
    a: Vec<char>,
    b: Vec<char>,
    b2j: Vec<(char, Vec<usize>)>,
}

impl Matcher {
    fn new(a: &str, b: &str) -> Matcher {
        let b: Vec<char> = b.chars().collect();
        let mut b2j: Vec<(char, Vec<usize>)> = Vec::new();
        for (i, c) in b.iter().enumerate() {
            match b2j.iter_mut().find(|(x, _)| x == c) {
                Some((_, idx)) => idx.push(i),
                None => b2j.push((*c, vec![i])),
            }
        }
        if b.len() >= 200 {
            let ntest = b.len() / 100 + 1;
            b2j.retain(|(_, idx)| idx.len() <= ntest);
        }
        Matcher {
            a: a.chars().collect(),
            b,
            b2j,
        }
    }

    fn find_longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0usize);
        let mut j2len: Vec<(usize, usize)> = Vec::new();
        for i in alo..ahi {
            let mut newj2len: Vec<(usize, usize)> = Vec::new();
            let ai = self.a.get(i).copied().unwrap_or('\0');
            if let Some((_, js)) = self.b2j.iter().find(|(c, _)| *c == ai) {
                for &j in js {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let prev = if j == 0 {
                        0
                    } else {
                        j2len
                            .iter()
                            .find(|(x, _)| *x == j - 1)
                            .map_or(0, |(_, k)| *k)
                    };
                    let k = prev + 1;
                    newj2len.push((j, k));
                    if k > bestsize {
                        besti = i + 1 - k;
                        bestj = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            j2len = newj2len;
        }
        let eq = |i: usize, j: usize| self.a.get(i).is_some() && self.a.get(i) == self.b.get(j);
        while besti > alo && bestj > blo && eq(besti - 1, bestj - 1) {
            besti -= 1;
            bestj -= 1;
            bestsize += 1;
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && eq(besti + bestsize, bestj + bestsize)
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    fn matches(&self) -> usize {
        let mut queue = vec![(0, self.a.len(), 0, self.b.len())];
        let mut total = 0;
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.find_longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                total += k;
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        total
    }

    fn ratio_of(&self, matches: usize) -> f64 {
        let length = self.a.len() + self.b.len();
        if length == 0 {
            1.0
        } else {
            2.0 * matches as f64 / length as f64
        }
    }

    fn real_quick_ratio(&self) -> f64 {
        self.ratio_of(self.a.len().min(self.b.len()))
    }

    fn quick_ratio(&self) -> f64 {
        let mut avail: Vec<(char, i64)> = Vec::new();
        let full = |c: char| self.b.iter().filter(|x| **x == c).count() as i64;
        let mut matches = 0;
        for &c in &self.a {
            let numb = match avail.iter().find(|(x, _)| *x == c) {
                Some((_, n)) => *n,
                None => full(c),
            };
            match avail.iter_mut().find(|(x, _)| *x == c) {
                Some(slot) => slot.1 = numb - 1,
                None => avail.push((c, numb - 1)),
            }
            if numb > 0 {
                matches += 1;
            }
        }
        self.ratio_of(matches)
    }

    fn ratio(&self) -> f64 {
        self.ratio_of(self.matches())
    }
}

/// `difflib.get_close_matches(word, possibilities, n, cutoff)`.
pub(crate) fn close_matches(
    word: &str,
    possibilities: &[String],
    n: usize,
    cutoff: f64,
) -> Vec<String> {
    let mut scored: Vec<(f64, String)> = Vec::new();
    for x in possibilities {
        let m = Matcher::new(x, word);
        if m.real_quick_ratio() >= cutoff && m.quick_ratio() >= cutoff && m.ratio() >= cutoff {
            scored.push((m.ratio(), x.clone()));
        }
    }
    // heapq.nlargest(n, (score, x)): largest score first, a tie by the larger text.
    scored.sort_by(|p, q| {
        q.0.partial_cmp(&p.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| q.1.cmp(&p.1))
    });
    scored.into_iter().take(n).map(|(_, x)| x).collect()
}

/// `contract._did_you_mean`.
pub fn did_you_mean(name: &str, names: &[String]) -> String {
    let mut sorted = names.to_vec();
    sorted.sort();
    let close = close_matches(name, &sorted, 2, 0.6);
    if close.is_empty() {
        return String::new();
    }
    let listed: Vec<String> = close.iter().map(|c| str_repr(c)).collect();
    format!("did you mean {}? ", listed.join(" or "))
}

// --------------------------------------------------------------------------- model checks

fn group_keys_of(q: &Query) -> Vec<String> {
    let mut keys = q.group_by.clone();
    keys.sort();
    keys
}

/// Python's `str(list(tuple_of_strings))`: `['a', 'b']`.
fn py_list(keys: &[String]) -> String {
    let parts: Vec<String> = keys.iter().map(|k| str_repr(k)).collect();
    format!("[{}]", parts.join(", "))
}

/// `contract._check_formula_groups`: operands of a formula share their `groupBy`; each name's keys.
/// Each name's sorted group keys, or the issue that stops decoding.
/// Each name's group keys, or the `ConditionError` of a formula whose operands group differently.
type Groups = Result<Vec<(String, Vec<String>)>, ConditionError>;

fn check_formula_groups(doc: &Monitor, parser: &dyn Parser) -> Result<Groups, Fail> {
    formula_groups(&doc.queries, &doc.trace_operators, &doc.formulas, parser)
}

/// [`check_formula_groups`] of any document's queries, trace operators and formulas.
fn formula_groups(
    queries: &[Query],
    trace_operators: &[TraceOperator],
    formulas: &[Formula],
    parser: &dyn Parser,
) -> Result<Groups, Fail> {
    let mut groups: Vec<(String, Vec<String>)> = queries
        .iter()
        .map(|q| (q.name.clone(), group_keys_of(q)))
        .collect();
    for t in trace_operators {
        let mut keys = t.group_by.clone();
        keys.sort();
        groups.push((t.name.clone(), keys));
    }
    let get = |groups: &Vec<(String, Vec<String>)>, n: &str| {
        groups.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())
    };
    for f in formulas {
        let refs = match call::formula(parser, &f.expression) {
            Ok(tree) => formula_refs(&tree),
            Err(Fail::Condition(_)) => continue, // validate_condition reports the syntax error
            Err(other) => return Err(other),
        };
        let mut operands: Vec<String> = Vec::new();
        for r in refs {
            if get(&groups, &r).is_some() && !operands.contains(&r) {
                operands.push(r);
            }
        }
        let grouped: Vec<String> = operands
            .iter()
            .filter(|n| get(&groups, n).is_some_and(|k| !k.is_empty()))
            .cloned()
            .collect();
        let mut keys: Vec<Vec<String>> = Vec::new();
        for n in &grouped {
            if let Some(k) = get(&groups, n) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        if keys.len() > 1 {
            let detail: Vec<String> = grouped
                .iter()
                .map(|n| {
                    format!(
                        "{n} groups by {}",
                        py_list(&get(&groups, n).unwrap_or_default())
                    )
                })
                .collect();
            return Ok(Err(ConditionError::at(
                format!("formulas[{}]", f.name),
                format!("formula {} mixes different groupBy sets: {}", str_repr(&f.name), detail.join(", ")),
                format!(
                    "use the same groupBy in {}, or leave one of them ungrouped so it applies to every group",
                    grouped.join(" and ")
                ),
            )));
        }
        groups.push((f.name.clone(), keys.into_iter().next().unwrap_or_default()));
    }
    Ok(Ok(groups))
}

/// `contract._check_leaf_groups`: grouped leaves of `all`/`any` group alike.
fn check_leaf_groups(detect: &Compound, groups: &[(String, Vec<String>)]) -> Option<String> {
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for leaf in &detect.conditions {
        let on = leaf.on();
        if let Some((_, keys)) = groups.iter().find(|(n, k)| n == on && !k.is_empty()) {
            match grouped.iter_mut().find(|(n, _)| n == on) {
                Some(slot) => slot.1 = keys.clone(),
                None => grouped.push((on.to_string(), keys.clone())),
            }
        }
    }
    let mut distinct: Vec<&Vec<String>> = Vec::new();
    for (_, k) in &grouped {
        if !distinct.contains(&k) {
            distinct.push(k);
        }
    }
    if distinct.len() <= 1 {
        return None;
    }
    let detail: Vec<String> = grouped
        .iter()
        .map(|(n, k)| format!("{n} groups by {}", py_list(k)))
        .collect();
    Some(issue(
        "detect.conditions",
        &format!(
            "the leaves of {} group differently: {}",
            detect.kind.as_str(),
            detail.join(", ")
        ),
        "use the same groupBy on every leaf's query, or leave one ungrouped",
    ))
}

// --------------------------------------------------------------------------- text checks

fn numeric(v: &Value) -> Option<f64> {
    v.numeric()
}

/// `contract._filter_problems`: what the compiler would otherwise fail on.
fn filter_problems(node: &FilterNode, signal: Signal, out: &mut Vec<(String, String)>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                filter_problems(item, signal, out);
            }
        }
        FilterNode::Not(item) => filter_problems(item, signal, out),
        FilterNode::FullText { text } => {
            if signal != Signal::Logs {
                out.push((
                    format!(
                        "bare text {} is a full-text search, which only works on logs",
                        str_repr(text)
                    ),
                    format!(
                        "compare a field instead, e.g. status.message CONTAINS {}",
                        str_repr(text)
                    ),
                ));
            }
        }
        leaf => {
            let Some(key) = leaf.key() else { return };
            let f = match resolve(signal, key) {
                Ok(f) => f,
                Err(e) => {
                    out.push((e.message.clone(), e.fix.clone()));
                    return;
                }
            };
            match leaf {
                FilterNode::Cmp { op, value, .. }
                    if ["=", "!=", "<", "<=", ">", ">="].contains(&op.as_str())
                        && matches!(f.kind, FieldKind::Number | FieldKind::Time) =>
                {
                    if numeric(value).is_none() {
                        match parse_float(&value.py_str()) {
                            None => out.push((
                                format!(
                                    "{key} is numeric, but it's compared with {}",
                                    value.py_repr()
                                ),
                                "compare it with a number".into(),
                            )),
                            Some(n) if !n.is_finite() => out.push((
                                format!(
                                    "{key} is numeric, but {} isn't a finite number",
                                    value.py_repr()
                                ),
                                "compare it with a finite number".into(),
                            )),
                            Some(_) => {}
                        }
                    }
                }
                FilterNode::Cmp { .. } => {}
                FilterNode::Between { low, high, .. } => {
                    if numeric(low).is_none() || numeric(high).is_none() {
                        out.push((
                            "BETWEEN needs two numbers".into(),
                            format!(
                                "write {key} BETWEEN 100 AND 200, or compare text with = or IN"
                            ),
                        ));
                    }
                }
                FilterNode::In { values, .. } => {
                    if f.kind == FieldKind::Number && values.iter().any(|v| numeric(v).is_none()) {
                        out.push((
                            format!("{key} is numeric, so IN needs numbers"),
                            format!("write {key} IN (500, 503)"),
                        ));
                    }
                }
                FilterNode::InCatalog { name, .. } => {
                    if !NAMED_SETS.contains(&name.as_str()) {
                        let mut sets = NAMED_SETS.to_vec();
                        sets.sort_unstable();
                        out.push((
                            format!("unknown named set {}", str_repr(name)),
                            format!("use one of: {}", sets.join(", ")),
                        ));
                    }
                }
                FilterNode::Func { name, args, .. } if args.is_empty() => {
                    out.push((
                        format!("{name}() needs a value after the field"),
                        format!("write {name}({key}, 'value')"),
                    ));
                }
                _ => {}
            }
        }
    }
}

fn semijoins<'n>(node: &'n FilterNode, out: &mut Vec<(&'n str, &'n str)>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                semijoins(item, out);
            }
        }
        FilterNode::Not(item) => semijoins(item, out),
        FilterNode::InQuery { key, query, .. } => out.push((key, query)),
        _ => {}
    }
}

/// `contract._value_type`: `number` (numbers and times) or `text`; None if the field doesn't resolve.
fn value_type(signal: Signal, name: &str) -> Option<&'static str> {
    let f = resolve(signal, name).ok()?;
    Some(if matches!(f.kind, FieldKind::Number | FieldKind::Time) {
        "number"
    } else {
        "text"
    })
}

/// `contract._semijoin_problems`.
fn semijoin_problems(
    node: &FilterNode,
    q: &Query,
    doc: &Monitor,
    parser: &dyn Parser,
) -> Result<Vec<(String, String)>, Fail> {
    let mut joins = Vec::new();
    semijoins(node, &mut joins);
    let mut out = Vec::new();
    for (key, reference) in joins {
        let target = doc.queries.iter().find(|o| o.name == reference);
        if doc.version == Version::V0 {
            out.push((
                "IN query(...) needs version struct-condition/1".into(),
                "set \"version\": \"struct-condition/1\"".into(),
            ));
            continue;
        }
        let Some(target) = target else {
            let mut names: Vec<String> = doc
                .queries
                .iter()
                .map(|o| o.name.clone())
                .filter(|n| *n != q.name)
                .collect();
            names.sort();
            let tail = if names.is_empty() {
                "add the query it should read".to_string()
            } else {
                format!("name one of: {}", names.join(", "))
            };
            out.push((
                format!("{} is not a query in this document", str_repr(reference)),
                format!("{}{tail}", did_you_mean(reference, &names)),
            ));
            continue;
        };
        if target.name == q.name {
            out.push((
                "a query can't filter on its own results".into(),
                "add a second query for the values and name it in query('…')".into(),
            ));
        } else if target.group_by.len() != 1 {
            out.push((
                format!(
                    "query({}) returns the values of {reference}'s one groupBy field, and {reference} groups by {}",
                    str_repr(reference),
                    target.group_by.len()
                ),
                format!("give {reference} exactly one groupBy, e.g. \"groupBy\": [\"{key}\"]"),
            ));
        } else if target
            .filter_text()
            .map(|t| match call::filter(parser, t) {
                Ok(tree) => {
                    let mut inner = Vec::new();
                    semijoins(&tree, &mut inner);
                    Ok(!inner.is_empty())
                }
                Err(Fail::Condition(_)) => Ok(false),
                Err(other) => Err(other),
            })
            .transpose()?
            .unwrap_or(false)
        {
            out.push((
                format!("{reference} uses IN query(...) itself, and semijoins can't be nested"),
                format!("filter {reference} without IN query(...)"),
            ));
        } else if let Some(field) = target.group_by.first() {
            let (mine, theirs) = (value_type(q.signal, key), value_type(target.signal, field));
            if let (Some(mine), Some(theirs)) = (mine, theirs) {
                if mine != theirs {
                    let values = if theirs == "number" {
                        "numbers"
                    } else {
                        "text"
                    };
                    out.push((
                        format!(
                            "{key} is a {mine} field, but query({}) returns {}'s {field} values, which are {values}",
                            str_repr(&target.name),
                            target.name
                        ),
                        format!("filter a {theirs} field, e.g. {field} IN query('{}')", target.name),
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// `contract._field_problem`: the aggregation's field exists and, for numeric functions, holds numbers.
fn field_problem(signal: Signal, a: &Agg) -> Option<(String, String)> {
    let arg = a.arg.as_deref()?;
    let field = match resolve(signal, arg) {
        Ok(f) => f,
        Err(e) => return Some((e.message.clone(), e.fix.clone())),
    };
    if let Some(order_by) = &a.order_by {
        match resolve(signal, order_by) {
            Ok(ordering) if ordering.num_sql == "NULL" => {
                return Some((
                    format!("{order_by} cannot order max_by numerically"),
                    "use a numeric field or timestamp".into(),
                ))
            }
            Ok(_) => {}
            Err(e) => return Some((e.message.clone(), e.fix.clone())),
        }
    }
    let numeric_func = ["sum", "avg", "min", "max", "max_by"].contains(&a.func.as_str())
        || percentile_level(&a.func).is_some();
    if numeric_func && field.num_sql == "NULL" {
        return Some((
            format!("{arg} isn't a number, so {}({arg}) has no value to measure", a.func),
            format!("aggregate a numeric field such as duration, or count its values with count_distinct({arg})"),
        ));
    }
    None
}

/// `contract._aggregation_problems`.
fn aggregation_problems(prefix: &str, q: &Query, parser: &dyn Parser) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    let texts = [
        (q.aggregation.as_deref(), "aggregation"),
        (
            q.per_entity.as_ref().map(|pe| pe.aggregation.as_str()),
            "perEntity.aggregation",
        ),
    ];
    for (text, label) in texts {
        let Some(text) = text else { continue };
        let path = format!("{prefix}.{label}");
        let a = match call::aggregation(parser, text) {
            Ok(a) => a,
            Err(Fail::Condition(e)) => {
                out.push(issue(&path, &e.message, &e.fix));
                continue;
            }
            Err(other) => return Err(other),
        };
        let reads_rows = label == "perEntity.aggregation" || q.per_entity.is_none();
        if reads_rows && a.arg.is_none() && a.func != "count" && a.func != "rate" {
            out.push(issue(
                &path,
                &format!("{}() needs a field", a.func),
                &format!("write {}(duration) or another numeric field", a.func),
            ));
        } else if let Some((message, fix)) = field_problem(q.signal, &a) {
            out.push(issue(&path, &message, &fix));
        }
    }
    Ok(out)
}

/// `contract._having_problems`.
fn having_problems(prefix: &str, q: &Query, parser: &dyn Parser) -> Result<Vec<String>, Fail> {
    let path = format!("{prefix}.having");
    let text = q.having.as_deref().unwrap_or("");
    let node = match call::having(parser, text) {
        Ok(node) => node,
        Err(Fail::Condition(e)) => return Ok(vec![issue(&path, &e.message, &e.fix)]),
        Err(other) => return Err(other),
    };
    let mut out = Vec::new();
    let reduced = format!(
        "compare the query's own aggregation, e.g. {} > 3 or value > 3",
        q.aggregation_or("max()")
    );
    fn operand(n: &FormulaNode, q: &Query, path: &str, reduced: &str, out: &mut Vec<String>) {
        match n {
            FormulaNode::BinOp { left, right, .. } => {
                operand(left, q, path, reduced, out);
                operand(right, q, path, reduced, out);
            }
            FormulaNode::Neg(item) => operand(item, q, path, reduced, out),
            FormulaNode::Ref(name) if name != "value" && name != "__result" => out.push(issue(
                path,
                &format!("having refers to {}", str_repr(name)),
                "use the aggregation itself, e.g. count() >= 100",
            )),
            FormulaNode::HAggRef(a) => {
                if q.per_entity.is_some() && a.arg.is_some() {
                    out.push(issue(
                        path,
                        &format!(
                            "with perEntity, having compares the reduced value, so {}({}) has nothing to read",
                            a.func,
                            a.arg.as_deref().unwrap_or_default()
                        ),
                        reduced,
                    ));
                } else if q.per_entity.is_some() && a.func == "rate" {
                    out.push(issue(path, "rate() can't reduce across entities", reduced));
                } else if a.arg.is_none()
                    && a.func != "count"
                    && a.func != "rate"
                    && q.per_entity.is_none()
                {
                    out.push(issue(
                        path,
                        &format!("{}() needs a field here", a.func),
                        &format!("write {}(duration) or another numeric field", a.func),
                    ));
                } else if let Some((message, fix)) = field_problem(q.signal, a) {
                    out.push(issue(path, &message, &fix));
                }
            }
            _ => {}
        }
    }
    fn walk(n: &HavingNode, q: &Query, path: &str, reduced: &str, out: &mut Vec<String>) {
        match n {
            HavingNode::Or(items) | HavingNode::And(items) => {
                for item in items {
                    walk(item, q, path, reduced, out);
                }
            }
            HavingNode::Not(item) => walk(item, q, path, reduced, out),
            HavingNode::HCmp { left, right, .. } => {
                operand(left, q, path, reduced, out);
                operand(right, q, path, reduced, out);
            }
            HavingNode::HIn { left, .. } => operand(left, q, path, reduced, out),
        }
    }
    walk(&node, q, &path, &reduced, &mut out);
    Ok(out)
}

/// The issues `decode_condition_source` would raise for `doc` beyond what [`Monitor::from_json`]
/// checks, in Python's order (empty when it decodes): first the model checks that parse formulas,
/// alone, then every text check of `validate_condition`. A tree the parser doesn't have stops with
/// `Refusal::NoTree`.
///
/// A document with trace operators passes the model checks here and is then refused as unsupported:
/// Python's text checks parse each trace operator (its syntax, its references, and which queries
/// it reads, which need no aggregation), and this function, which the monitor evaluator decodes
/// with, leaves them to Python. [`decode_problems_with_trace_operators`] runs them.
pub fn decode_problems(doc: &Monitor, parser: &dyn Parser) -> Result<Vec<String>, Fail> {
    decode_problems_in(doc, parser, false)
}

/// [`decode_problems`] with each trace operator's checks, as `validate_condition` runs them (see
/// [`trace_operator_problems`]): a document whose trace operators pass them decodes, and
/// `check_condition` refuses it as Python's does. A trace operator [`parse_trace_operator`] gives
/// no answer for is refused as unsupported.
pub fn decode_problems_with_trace_operators(
    doc: &Monitor,
    parser: &dyn Parser,
) -> Result<Vec<String>, Fail> {
    decode_problems_in(doc, parser, true)
}

fn decode_problems_in(
    doc: &Monitor,
    parser: &dyn Parser,
    trace_operators: bool,
) -> Result<Vec<String>, Fail> {
    let groups = match check_formula_groups(doc, parser)? {
        Ok(groups) => groups,
        Err(e) => return Ok(vec![issue(&e.path, &e.message, &e.fix)]),
    };
    if let Detect::Compound(c) = &doc.detect {
        if let Some(problem) = check_leaf_groups(c, &groups) {
            return Ok(vec![problem]);
        }
    }
    if !trace_operators && !doc.trace_operators.is_empty() {
        return Err(Fail::Refused(Refusal::Unsupported {
            feature: "trace operators (decoding parses them, and their parser isn't ported)".into(),
        }));
    }
    let operands = trace_operands(&doc.trace_operators);
    let mut errors: Vec<String> = Vec::new();
    for q in &doc.queries {
        let prefix = format!("queries[{}]", q.name);
        if let Some(text) = q.filter_text() {
            match call::filter(parser, text) {
                Ok(node) => {
                    let mut problems = Vec::new();
                    filter_problems(&node, q.signal, &mut problems);
                    problems.extend(semijoin_problems(&node, q, doc, parser)?);
                    errors.extend(
                        problems
                            .iter()
                            .map(|(m, f)| issue(&format!("{prefix}.filter"), m, f)),
                    );
                }
                Err(Fail::Condition(e)) => {
                    errors.push(issue(&format!("{prefix}.filter"), &e.message, &e.fix))
                }
                Err(other) => return Err(other),
            }
        }
        for key in &q.group_by {
            if let Err(e) = resolve(q.signal, key) {
                errors.push(issue(&format!("{prefix}.groupBy"), &e.message, &e.fix));
            }
        }
        if let Some(pe) = &q.per_entity {
            for key in &pe.by {
                if let Err(e) = resolve(q.signal, key) {
                    errors.push(issue(&format!("{prefix}.perEntity.by"), &e.message, &e.fix));
                }
            }
        }
        if q.signal != Signal::Metrics {
            // A traces or logs query reads an aggregation, unless it selects rows (`select`) or a
            // trace operator reads it; compiling without one reads count().
            if q.aggregation.is_none()
                && q.select.as_ref().is_none_or(|s| s.is_empty())
                && !operands.contains(&q.name)
            {
                errors.push(issue(
                    &format!("{prefix}.aggregation"),
                    "traces and logs queries need an aggregation",
                    "add one such as count() or p95(duration)",
                ));
            }
            errors.extend(aggregation_problems(&prefix, q, parser)?);
        }
        if q.having_text().is_some() {
            errors.extend(having_problems(&prefix, q, parser)?);
        }
    }
    let mut names: Vec<String> = doc.queries.iter().map(|q| q.name.clone()).collect();
    // Without a catalog, as `decode_condition_source` validates.
    let traces_field = |key: &str| resolve(Signal::Traces, key).map(|_| ());
    errors.extend(trace_operator_problems(
        &doc.queries,
        &doc.trace_operators,
        &traces_field,
        &mut names,
    )?);
    for f in &doc.formulas {
        match call::formula(parser, &f.expression) {
            Ok(tree) => {
                let mut missing: Vec<String> = Vec::new();
                for r in formula_refs(&tree) {
                    if !names.contains(&r) && !missing.contains(&r) {
                        missing.push(r);
                    }
                }
                if !missing.is_empty() {
                    let listed: Vec<String> = missing.iter().map(|m| str_repr(m)).collect();
                    errors.push(issue(
                        &format!("formulas[{}]", f.name),
                        &format!(
                            "{} is not a query, trace operator or earlier formula name",
                            listed.join(", ")
                        ),
                        "refer to names defined above this formula",
                    ));
                }
            }
            Err(Fail::Condition(e)) => {
                errors.push(issue(&format!("formulas[{}]", f.name), &e.message, &e.fix))
            }
            Err(other) => return Err(other),
        }
        names.push(f.name.clone());
    }
    if doc.presentation.is_some() {
        let leaves: Option<Vec<String>> = match &doc.detect {
            Detect::Compound(c) => Some(
                c.conditions
                    .iter()
                    .map(|l: &Leaf| l.on().to_string())
                    .collect(),
            ),
            _ => None,
        };
        let keys: Vec<String> = doc
            .queries
            .iter()
            .flat_map(|q| q.group_by.iter().cloned())
            .chain(
                doc.trace_operators
                    .iter()
                    .flat_map(|t| t.group_by.iter().cloned()),
            )
            .collect();
        for (path, problem, fix) in crate::presentation::check_presentation(
            doc.presentation.as_ref(),
            &names,
            &keys,
            leaves.as_deref(),
        ) {
            errors.push(issue(&path, &problem, &fix));
        }
    }
    Ok(errors)
}

// --------------------------------------------------------------------------- validate_condition

/// What `validate_condition` checks a document's names against (`interfaces.TelemetryCatalog`),
/// through its questions, so a caller can answer each, or record it ([`catalog_lookups`]).
pub trait Catalog {
    /// `catalog.fields.get(signal)`: the signal's keys; `None` when they're unknown.
    fn fields(&self, signal: Signal) -> Option<&dyn KnownNames>;
    /// `catalog.metric_types is not None`.
    fn knows_metric_types(&self) -> bool;
    /// `catalog.metric_types.get(name)`.
    fn metric_type(&self, name: &str) -> Option<MetricType>;
    /// `list(catalog.metric_types)`.
    fn metric_names(&self) -> Vec<String>;
    /// `name in catalog.unchecked_metrics`.
    fn unchecked_metric(&self, name: &str) -> bool;
}

impl Catalog for TelemetryCatalog {
    fn fields(&self, signal: Signal) -> Option<&dyn KnownNames> {
        self.fields.get(&signal).map(|f| f as &dyn KnownNames)
    }

    fn knows_metric_types(&self) -> bool {
        self.metric_types.is_some()
    }

    fn metric_type(&self, name: &str) -> Option<MetricType> {
        self.metric_types.as_ref()?.get(name).copied()
    }

    fn metric_names(&self) -> Vec<String> {
        self.metric_types
            .as_ref()
            .map(|types| types.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn unchecked_metric(&self, name: &str) -> bool {
        self.unchecked_metrics.contains(name)
    }
}

/// What a name lookup asks about (`NameLookup.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupKind {
    /// A key of the signal's attribute map.
    Attribute,
    /// A key of the resource map.
    Resource,
    /// A metric's name, on metrics.
    Metric,
}

impl LookupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LookupKind::Attribute => "attribute",
            LookupKind::Resource => "resource",
            LookupKind::Metric => "metric",
        }
    }
}

/// One name `validate_condition` asks a catalog about (`contract.NameLookup`): `keys` is one key,
/// or the keys read as one field (the two HTTP status code names, the two environment keys), any
/// of which makes the name exist. Ordered as Python orders them: by signal, kind and keys as text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NameLookup {
    pub signal: Signal,
    pub kind: LookupKind,
    pub keys: Vec<String>,
}

impl Ord for NameLookup {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.signal.as_str(), self.kind.as_str(), &self.keys).cmp(&(
            other.signal.as_str(),
            other.kind.as_str(),
            &other.keys,
        ))
    }
}

impl PartialOrd for NameLookup {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl NameLookup {
    /// `NameLookup.written`: the name as a document writes it, so it reads back the same data.
    pub fn written(&self) -> String {
        let names: Vec<String> = self
            .keys
            .iter()
            .map(|key| match self.kind {
                LookupKind::Resource => format!("resource.{key}"),
                LookupKind::Metric => key.clone(),
                LookupKind::Attribute => attribute_surface_name(self.signal, key),
            })
            .collect();
        names.join(" or ")
    }
}

/// `contract._RecordedFields`: says every key of one signal exists, and records each lookup.
struct RecordedFields {
    signal: Signal,
    asked: std::rc::Rc<std::cell::RefCell<BTreeSet<NameLookup>>>,
}

impl KnownNames for RecordedFields {
    fn has_attribute(&self, keys: &[&str]) -> bool {
        self.asked.borrow_mut().insert(NameLookup {
            signal: self.signal,
            kind: LookupKind::Attribute,
            keys: keys.iter().map(|k| k.to_string()).collect(),
        });
        true
    }

    fn has_resource(&self, keys: &[&str]) -> bool {
        self.asked.borrow_mut().insert(NameLookup {
            signal: self.signal,
            kind: LookupKind::Resource,
            keys: keys.iter().map(|k| k.to_string()).collect(),
        });
        true
    }

    fn attributes(&self) -> Vec<String> {
        Vec::new()
    }

    fn resource(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The catalog `catalog_lookups` validates against: every signal's keys exist, and every metric
/// is looked up and unknown.
struct Recorder {
    asked: std::rc::Rc<std::cell::RefCell<BTreeSet<NameLookup>>>,
    fields: [RecordedFields; 3],
}

impl Recorder {
    fn new() -> Recorder {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(BTreeSet::new()));
        let fields = [Signal::Traces, Signal::Logs, Signal::Metrics].map(|signal| RecordedFields {
            signal,
            asked: asked.clone(),
        });
        Recorder { asked, fields }
    }
}

impl Catalog for Recorder {
    fn fields(&self, signal: Signal) -> Option<&dyn KnownNames> {
        self.fields
            .iter()
            .find(|f| f.signal == signal)
            .map(|f| f as &dyn KnownNames)
    }

    fn knows_metric_types(&self) -> bool {
        true
    }

    fn metric_type(&self, name: &str) -> Option<MetricType> {
        self.asked.borrow_mut().insert(NameLookup {
            signal: Signal::Metrics,
            kind: LookupKind::Metric,
            keys: vec![name.to_string()],
        });
        None
    }

    fn metric_names(&self) -> Vec<String> {
        Vec::new()
    }

    fn unchecked_metric(&self, _name: &str) -> bool {
        false
    }
}

/// A validated document (`contract.Document`).
#[derive(Clone, Debug, PartialEq)]
pub enum Document {
    Monitor(Monitor),
    Query(QueryDoc),
}

/// What `validate_condition` answers (`interfaces.Validation`): `ok` and the document, or the
/// errors, each saying how to fix it; and every filter that parsed, re-printed with explicit
/// parentheses, by query name in the document's order.
#[derive(Clone, Debug, PartialEq)]
pub struct Validation {
    pub ok: bool,
    pub errors: Vec<String>,
    pub document: Option<Document>,
    pub parsed_filters: Vec<(String, String)>,
}

impl Validation {
    fn refused(errors: Vec<String>) -> Validation {
        Validation {
            ok: false,
            errors,
            document: None,
            parsed_filters: Vec::new(),
        }
    }
}

fn unported(what: &str) -> Fail {
    Fail::Refused(Refusal::Unsupported {
        feature: what.to_string(),
    })
}

/// Python's `str()` of a discriminator's value, as Pydantic names an unknown tag.
fn tag_text(value: &Json) -> Option<String> {
    Some(match value {
        Json::Str(s) => s.clone(),
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => crate::pyfmt::float_repr(*f),
        _ => return None,
    })
}

/// `QueryDoc._shape`, the document's own validator, once its fields passed: the names, then the
/// formulas' groups, then the rest; its first `ConditionError`.
pub(crate) fn query_doc_shape(
    doc: &QueryDoc,
    parser: &dyn Parser,
) -> Result<Result<(), ConditionError>, Fail> {
    if let Err(e) = doc.check_names() {
        return Ok(Err(e));
    }
    if let Err(e) = formula_groups(&doc.queries, &doc.trace_operators, &doc.formulas, parser)? {
        return Ok(Err(e));
    }
    Ok(doc.check_shape())
}

/// `parse_document` as far as this port tells its answer: the document, or the issues the models
/// refuse it with (`pydantic_issues`). A refusal this port can't word as Pydantic does is refused
/// as unsupported: a model check of a field (a type, a pattern, a bound, a key the model doesn't
/// have) and every model check of a monitor beyond its formula and leaf groups.
fn read_document(
    surface: &Json,
    parser: &dyn Parser,
    deployments: Option<&Words>,
) -> Result<Result<Document, Vec<String>>, Fail> {
    let kind = match surface.get("kind") {
        None => {
            return Ok(Err(vec![issue(
                "kind",
                "`kind` is missing",
                "add it: one of 'monitor', 'query'",
            )]))
        }
        Some(kind) => kind,
    };
    match kind {
        Json::Str(k) if k == "query" => {
            // Pydantic's checks of the fields, as the hosted API words their refusals.
            let issues = crate::model_errors::query_document_issues_with(surface, deployments)?;
            if !issues.is_empty() {
                return Ok(Err(issues));
            }
            let doc = QueryDoc::from_json_fields(surface).map_err(|_| {
                unported("checking a query document's fields as the hosted API's models do")
            })?;
            match query_doc_shape(&doc, parser)? {
                Ok(()) => Ok(Ok(Document::Query(doc))),
                Err(e) => Ok(Err(vec![issue(&e.path, &e.message, &e.fix)])),
            }
        }
        Json::Str(k) if k == "monitor" => {
            let doc = Monitor::from_json(surface).map_err(|_| {
                unported("checking a monitor's fields as the hosted API's models do")
            })?;
            let groups = match check_formula_groups(&doc, parser)? {
                Ok(groups) => groups,
                Err(e) => return Ok(Err(vec![issue(&e.path, &e.message, &e.fix)])),
            };
            if let Detect::Compound(c) = &doc.detect {
                if let Some(problem) = check_leaf_groups(c, &groups) {
                    return Ok(Err(vec![problem]));
                }
            }
            Ok(Ok(Document::Monitor(doc)))
        }
        other => {
            let Some(tag) = tag_text(other) else {
                return Err(unported(
                    "naming a kind that is a list or an object as the hosted API does",
                ));
            };
            Ok(Err(vec![issue(
                "kind",
                &format!("unknown kind {}", str_repr(&tag)),
                "use one of 'monitor', 'query'",
            )]))
        }
    }
}

/// A document's parts the checks read, whichever kind it is.
struct Parts<'d> {
    version: Version,
    queries: &'d [Query],
    trace_operators: &'d [TraceOperator],
    formulas: &'d [Formula],
    query_doc: Option<&'d QueryDoc>,
}

/// `contract._resolve`: the document's derived fields first (on their own signal only, never an
/// attribute, so never looked up), then [`resolve_known`].
fn resolve_in(
    signal: Signal,
    name: &str,
    known: Option<&dyn KnownNames>,
    derived: &[Derived],
) -> Result<crate::fields::Field, ConditionError> {
    // `{d.name: d for d in derived}`: the last of a name.
    match derived.iter().rev().find(|d| d.name == name) {
        None => resolve_known(signal, name, known),
        Some(declared) if declared.signal != signal => Err(ConditionError::new(
            format!(
                "{} is declared for {}, and this query reads {}",
                declared.name,
                declared.signal.as_str(),
                signal.as_str()
            ),
            format!(
                "use it in a {} query, or declare another derived field with \"signal\": \"{}\"",
                declared.signal.as_str(),
                signal.as_str()
            ),
        )),
        Some(declared) => {
            let sql = format!("derived({})", declared.name);
            Ok(crate::fields::Field {
                num_sql: format!("toFloat64OrNull({sql})"),
                present_sql: Some(format!("notEmpty({sql})")),
                kind: FieldKind::Attribute,
                unit: "1",
                sql,
            })
        }
    }
}

struct Checks<'c> {
    catalog: Option<&'c dyn Catalog>,
    parser: &'c dyn Parser,
}

impl<'c> Checks<'c> {
    fn known(&self, signal: Signal) -> Option<&'c dyn KnownNames> {
        self.catalog.and_then(|c| c.fields(signal))
    }

    /// `contract._filter_problems`.
    fn filter_problems(
        &self,
        node: &FilterNode,
        signal: Signal,
        derived: &[Derived],
        out: &mut Vec<(String, String)>,
    ) {
        match node {
            FilterNode::Or(items) | FilterNode::And(items) => {
                for item in items {
                    self.filter_problems(item, signal, derived, out);
                }
            }
            FilterNode::Not(item) => self.filter_problems(item, signal, derived, out),
            FilterNode::FullText { text } => {
                if signal != Signal::Logs {
                    out.push((
                        format!(
                            "bare text {} is a full-text search, which only works on logs",
                            str_repr(text)
                        ),
                        format!(
                            "compare a field instead, e.g. status.message CONTAINS {}",
                            str_repr(text)
                        ),
                    ));
                }
            }
            leaf => {
                let Some(key) = leaf.key() else { return };
                let f = match resolve_in(signal, key, self.known(signal), derived) {
                    Ok(f) => f,
                    Err(e) => {
                        out.push((e.message.clone(), e.fix.clone()));
                        return;
                    }
                };
                match leaf {
                    FilterNode::Cmp { op, value, .. }
                        if ["=", "!=", "<", "<=", ">", ">="].contains(&op.as_str())
                            && matches!(f.kind, FieldKind::Number | FieldKind::Time) =>
                    {
                        if numeric(value).is_none() {
                            match parse_float(&value.py_str()) {
                                None => out.push((
                                    format!(
                                        "{key} is numeric, but it's compared with {}",
                                        value.py_repr()
                                    ),
                                    "compare it with a number".into(),
                                )),
                                Some(n) if !n.is_finite() => out.push((
                                    format!(
                                        "{key} is numeric, but {} isn't a finite number",
                                        value.py_repr()
                                    ),
                                    "compare it with a finite number".into(),
                                )),
                                Some(_) => {}
                            }
                        }
                    }
                    FilterNode::Cmp { .. } => {}
                    FilterNode::Between { low, high, .. } => {
                        if numeric(low).is_none() || numeric(high).is_none() {
                            out.push((
                                "BETWEEN needs two numbers".into(),
                                format!(
                                    "write {key} BETWEEN 100 AND 200, or compare text with = or IN"
                                ),
                            ));
                        }
                    }
                    FilterNode::In { values, .. } => {
                        if f.kind == FieldKind::Number
                            && values.iter().any(|v| numeric(v).is_none())
                        {
                            out.push((
                                format!("{key} is numeric, so IN needs numbers"),
                                format!("write {key} IN (500, 503)"),
                            ));
                        }
                    }
                    FilterNode::InCatalog { name, .. } => {
                        if !NAMED_SETS.contains(&name.as_str()) {
                            let mut sets = NAMED_SETS.to_vec();
                            sets.sort_unstable();
                            out.push((
                                format!("unknown named set {}", str_repr(name)),
                                format!("use one of: {}", sets.join(", ")),
                            ));
                        }
                    }
                    FilterNode::Func { name, args, .. } if args.is_empty() => {
                        out.push((
                            format!("{name}() needs a value after the field"),
                            format!("write {name}({key}, 'value')"),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    /// `contract._semijoin_problems` over any document's queries.
    fn semijoin_problems(
        &self,
        node: &FilterNode,
        q: &Query,
        parts: &Parts,
    ) -> Result<Vec<(String, String)>, Fail> {
        let mut joins = Vec::new();
        semijoins(node, &mut joins);
        let mut out = Vec::new();
        for (key, reference) in joins {
            // `{other.name: other for other in doc.queries}`: the last of a name.
            let target = parts.queries.iter().rev().find(|o| o.name == reference);
            if parts.version == Version::V0 {
                out.push((
                    "IN query(...) needs version struct-condition/1".into(),
                    "set \"version\": \"struct-condition/1\"".into(),
                ));
                continue;
            }
            let Some(target) = target else {
                let mut names: Vec<String> = Vec::new();
                for o in parts.queries {
                    if o.name != q.name && !names.contains(&o.name) {
                        names.push(o.name.clone());
                    }
                }
                names.sort();
                let tail = if names.is_empty() {
                    "add the query it should read".to_string()
                } else {
                    format!("name one of: {}", names.join(", "))
                };
                out.push((
                    format!("{} is not a query in this document", str_repr(reference)),
                    format!("{}{tail}", did_you_mean(reference, &names)),
                ));
                continue;
            };
            if target.name == q.name {
                out.push((
                    "a query can't filter on its own results".into(),
                    "add a second query for the values and name it in query('…')".into(),
                ));
            } else if target.group_by.len() != 1 {
                out.push((
                    format!(
                        "query({}) returns the values of {reference}'s one groupBy field, and {reference} groups by {}",
                        str_repr(reference),
                        target.group_by.len()
                    ),
                    format!("give {reference} exactly one groupBy, e.g. \"groupBy\": [\"{key}\"]"),
                ));
            } else if target
                .filter_text()
                .map(|t| match call::filter(self.parser, t) {
                    Ok(tree) => {
                        let mut inner = Vec::new();
                        semijoins(&tree, &mut inner);
                        Ok(!inner.is_empty())
                    }
                    Err(Fail::Condition(_)) => Ok(false),
                    Err(other) => Err(other),
                })
                .transpose()?
                .unwrap_or(false)
            {
                out.push((
                    format!("{reference} uses IN query(...) itself, and semijoins can't be nested"),
                    format!("filter {reference} without IN query(...)"),
                ));
            } else if let Some(field) = target.group_by.first() {
                let value_type = |signal: Signal, name: &str, derived: &[Derived]| {
                    resolve_in(signal, name, None, derived).ok().map(|f| {
                        if matches!(f.kind, FieldKind::Number | FieldKind::Time) {
                            "number"
                        } else {
                            "text"
                        }
                    })
                };
                let mine = value_type(q.signal, key, &q.derived);
                let theirs = value_type(target.signal, field, &target.derived);
                if let (Some(mine), Some(theirs)) = (mine, theirs) {
                    if mine != theirs {
                        let values = if theirs == "number" {
                            "numbers"
                        } else {
                            "text"
                        };
                        out.push((
                            format!(
                                "{key} is a {mine} field, but query({}) returns {}'s {field} values, which are {values}",
                                str_repr(&target.name),
                                target.name
                            ),
                            format!("filter a {theirs} field, e.g. {field} IN query('{}')", target.name),
                        ));
                    }
                }
            }
        }
        Ok(out)
    }

    /// `contract._field_problem`.
    fn field_problem(
        &self,
        signal: Signal,
        a: &Agg,
        derived: &[Derived],
    ) -> Option<(String, String)> {
        let arg = a.arg.as_deref()?;
        let known = self.known(signal);
        let field = match resolve_in(signal, arg, known, derived) {
            Ok(f) => f,
            Err(e) => return Some((e.message.clone(), e.fix.clone())),
        };
        if let Some(order_by) = &a.order_by {
            match resolve_in(signal, order_by, known, derived) {
                Ok(ordering) if ordering.num_sql == "NULL" => {
                    return Some((
                        format!("{order_by} cannot order max_by numerically"),
                        "use a numeric field or timestamp".into(),
                    ))
                }
                Ok(_) => {}
                Err(e) => return Some((e.message.clone(), e.fix.clone())),
            }
        }
        let numeric_func = ["sum", "avg", "min", "max", "max_by"].contains(&a.func.as_str())
            || percentile_level(&a.func).is_some();
        if numeric_func && field.num_sql == "NULL" {
            return Some((
                format!("{arg} isn't a number, so {}({arg}) has no value to measure", a.func),
                format!("aggregate a numeric field such as duration, or count its values with count_distinct({arg})"),
            ));
        }
        None
    }

    /// `contract._aggregation_problems`.
    fn aggregation_problems(&self, prefix: &str, q: &Query) -> Result<Vec<String>, Fail> {
        let mut out = Vec::new();
        let texts = [
            (q.aggregation.as_deref(), "aggregation"),
            (
                q.per_entity.as_ref().map(|pe| pe.aggregation.as_str()),
                "perEntity.aggregation",
            ),
        ];
        for (text, label) in texts {
            let Some(text) = text else { continue };
            let path = format!("{prefix}.{label}");
            let a = match call::aggregation(self.parser, text) {
                Ok(a) => a,
                Err(Fail::Condition(e)) => {
                    out.push(issue(&path, &e.message, &e.fix));
                    continue;
                }
                Err(other) => return Err(other),
            };
            let reads_rows = label == "perEntity.aggregation" || q.per_entity.is_none();
            if reads_rows && a.arg.is_none() && a.func != "count" && a.func != "rate" {
                out.push(issue(
                    &path,
                    &format!("{}() needs a field", a.func),
                    &format!("write {}(duration) or another numeric field", a.func),
                ));
            } else if let Some((message, fix)) = self.field_problem(q.signal, &a, &q.derived) {
                out.push(issue(&path, &message, &fix));
            }
        }
        Ok(out)
    }

    /// `contract._having_problems`.
    fn having_problems(&self, prefix: &str, q: &Query) -> Result<Vec<String>, Fail> {
        let path = format!("{prefix}.having");
        let text = q.having.as_deref().unwrap_or("");
        let node = match call::having(self.parser, text) {
            Ok(node) => node,
            Err(Fail::Condition(e)) => return Ok(vec![issue(&path, &e.message, &e.fix)]),
            Err(other) => return Err(other),
        };
        let mut out = Vec::new();
        let reduced = format!(
            "compare the query's own aggregation, e.g. {} > 3 or value > 3",
            q.aggregation_or("max()")
        );
        let mut stack = vec![&node];
        let mut operands: Vec<&FormulaNode> = Vec::new();
        // Python's walk is depth first, left to right; operands are checked in that order.
        fn walk<'n>(n: &'n HavingNode, operands: &mut Vec<&'n FormulaNode>) {
            match n {
                HavingNode::Or(items) | HavingNode::And(items) => {
                    for item in items {
                        walk(item, operands);
                    }
                }
                HavingNode::Not(item) => walk(item, operands),
                HavingNode::HCmp { left, right, .. } => {
                    operands.push(left);
                    operands.push(right);
                }
                HavingNode::HIn { left, .. } => operands.push(left),
            }
        }
        if let Some(root) = stack.pop() {
            walk(root, &mut operands);
        }
        for operand in operands {
            self.having_operand(operand, q, &path, &reduced, &mut out);
        }
        Ok(out)
    }

    fn having_operand(
        &self,
        n: &FormulaNode,
        q: &Query,
        path: &str,
        reduced: &str,
        out: &mut Vec<String>,
    ) {
        match n {
            FormulaNode::BinOp { left, right, .. } => {
                self.having_operand(left, q, path, reduced, out);
                self.having_operand(right, q, path, reduced, out);
            }
            FormulaNode::Neg(item) => self.having_operand(item, q, path, reduced, out),
            FormulaNode::Ref(name) if name != "value" && name != "__result" => out.push(issue(
                path,
                &format!("having refers to {}", str_repr(name)),
                "use the aggregation itself, e.g. count() >= 100",
            )),
            FormulaNode::HAggRef(a) => {
                if q.per_entity.is_some() && a.arg.is_some() {
                    out.push(issue(
                        path,
                        &format!(
                            "with perEntity, having compares the reduced value, so {}({}) has nothing to read",
                            a.func,
                            a.arg.as_deref().unwrap_or_default()
                        ),
                        reduced,
                    ));
                } else if q.per_entity.is_some() && a.func == "rate" {
                    out.push(issue(path, "rate() can't reduce across entities", reduced));
                } else if a.arg.is_none()
                    && a.func != "count"
                    && a.func != "rate"
                    && q.per_entity.is_none()
                {
                    out.push(issue(
                        path,
                        &format!("{}() needs a field here", a.func),
                        &format!("write {}(duration) or another numeric field", a.func),
                    ));
                } else if let Some((message, fix)) = self.field_problem(q.signal, a, &q.derived) {
                    out.push(issue(path, &message, &fix));
                }
            }
            _ => {}
        }
    }

    /// `contract._metric_problems`.
    fn metric_problems(
        &self,
        prefix: &str,
        q: &Query,
        catalog: &dyn Catalog,
        counts_buckets: bool,
    ) -> Vec<String> {
        let Some(m) = &q.metric else {
            return Vec::new();
        };
        let path = format!("{prefix}.metric");
        let Some(mtype) = catalog.metric_type(&m.metric) else {
            return vec![issue(
                &path,
                &format!("unknown metric {}", str_repr(&m.metric)),
                &format!(
                    "{}use describe_telemetry with signal metrics to list metrics",
                    did_you_mean(&m.metric, &catalog.metric_names())
                ),
            )];
        };
        if counts_buckets {
            return Vec::new();
        }
        let time = m.time.map(|t| t.as_str());
        let at = format!("{path}.time");
        match mtype {
            MetricType::Histogram => {
                if !matches!(time, None | Some("increase")) {
                    return vec![issue(&at, &format!("{} is a histogram", m.metric), "leave `time` out and use a percentile space (p50, p99.9, …), avg, max or min")];
                }
                if m.space == "sum" {
                    return vec![issue(
                        &format!("{path}.space"),
                        "histograms take a pooled quantile, mean, max or min, not 'sum'",
                        "use a percentile space (p50, p99.9, …), avg, max or min",
                    )];
                }
                Vec::new()
            }
            MetricType::Gauge if matches!(time, Some("increase") | Some("rate")) => vec![issue(
                &at,
                &format!("{} is a gauge (a current value)", m.metric),
                "use latest, avg, min or max; increase and rate are for counters",
            )],
            MetricType::Counter
                if matches!(time, Some("avg" | "min" | "max" | "sum" | "count")) =>
            {
                vec![issue(
                    &at,
                    &format!("{} is a counter (a running total)", m.metric),
                    "use increase or rate (or latest for the raw total)",
                )]
            }
            _ if time.is_none() => vec![issue(
                &at,
                "`time` is missing",
                "set it, e.g. latest for gauges, increase or rate for counters",
            )],
            _ => Vec::new(),
        }
    }
}

/// `contract._semijoin_targets`: the queries another query reads through `IN query('Q')`; a filter
/// that doesn't parse names none.
fn semijoin_targets_of(queries: &[Query], parser: &dyn Parser) -> Result<BTreeSet<String>, Fail> {
    let mut out = BTreeSet::new();
    for q in queries {
        let Some(text) = q.filter_text() else {
            continue;
        };
        match call::filter(parser, text) {
            Ok(tree) => {
                let mut joins = Vec::new();
                semijoins(&tree, &mut joins);
                out.extend(joins.into_iter().map(|(_, q)| q.to_string()));
            }
            Err(Fail::Condition(_)) => continue,
            Err(other) => return Err(other),
        }
    }
    Ok(out)
}

/// `contract.MAX_FIELDS_SELECT`, `DEFAULT_FIELDS_VALUES` and `MAX_FIELDS_VALUES`.
const MAX_FIELDS_SELECT: usize = 100;
const DEFAULT_FIELDS_VALUES: i64 = 10;
const MAX_FIELDS_VALUES: i64 = 10_000;

/// `_trace_refs_or_empty` for each trace operator: the traces queries they read (which need no
/// aggregation); none for an expression that doesn't parse, whose error
/// [`trace_operator_problems`] reports.
fn trace_operands(operators: &[TraceOperator]) -> Vec<String> {
    operators
        .iter()
        .flat_map(|t| {
            parse_trace_operator(&t.expression)
                .map(|node| trace_refs(&node))
                .unwrap_or_default()
        })
        .collect()
}

/// `validate_condition`'s checks of each trace operator, in its order: its `groupBy` keys as fields
/// of traces (`field`, without the document's derived fields), then its expression: the ParseError
/// it raises, or each name it reads that isn't a traces query. Each operator's name then counts
/// among `names`, which formulas may read. An expression [`parse_trace_operator`] gives no answer
/// for is refused as unsupported.
fn trace_operator_problems(
    queries: &[Query],
    operators: &[TraceOperator],
    field: &dyn Fn(&str) -> Result<(), ConditionError>,
    names: &mut Vec<String>,
) -> Result<Vec<String>, Fail> {
    let traces: Vec<&str> = queries
        .iter()
        .filter(|q| q.signal == Signal::Traces)
        .map(|q| q.name.as_str())
        .collect();
    let mut errors = Vec::new();
    for t in operators {
        let path = format!("traceOperators[{}]", t.name);
        for key in &t.group_by {
            if let Err(e) = field(key) {
                errors.push(issue(&format!("{path}.groupBy"), &e.message, &e.fix));
            }
        }
        match parse_trace_operator(&t.expression) {
            Ok(node) => {
                for name in trace_refs(&node) {
                    if !traces.contains(&name.as_str()) {
                        errors.push(issue(
                            &path,
                            &format!("{} isn't a traces query", str_repr(&name)),
                            "name traces queries (filters only) in the expression",
                        ));
                    }
                }
            }
            Err(Unparsed::Syntax(e)) => {
                let e = e.to_condition_error();
                errors.push(issue(&path, &e.message, &e.fix));
            }
            Err(Unparsed::Failed(why)) => return Err(unported(&why)),
        }
        if !names.contains(&t.name) {
            names.push(t.name.clone());
        }
    }
    Ok(errors)
}

/// `contract.validate_condition(surface, catalog=catalog)`: every check, each error saying how to
/// fix it. With a catalog it also rejects unknown fields and metrics (with did-you-mean) and metric
/// shapes that don't fit the metric's type.
///
/// Refused where this port can't answer as Python does: a document the models refuse in a way it
/// can't word as Pydantic does ([`read_document`]), a trace operator [`parse_trace_operator`] gives
/// no answer for, a parse the parser has no tree for, and a range anchored to a deployment.
pub fn validate_condition(
    surface: &Json,
    catalog: Option<&dyn Catalog>,
    parser: &dyn Parser,
) -> Result<Validation, Fail> {
    validate_condition_with(surface, catalog, parser, None)
}

/// [`validate_condition`] for a caller that looks up the deployment a range is anchored to
/// ([`crate::results::QueryOptions::deployments`]): the range is checked as any other form is, and
/// `deployments` is what texts call the one whose deployments it finds. `None` where it looks none up.
pub fn validate_condition_with(
    surface: &Json,
    catalog: Option<&dyn Catalog>,
    parser: &dyn Parser,
    deployments: Option<&Words>,
) -> Result<Validation, Fail> {
    if surface.as_object().is_none() {
        return Ok(Validation::refused(vec![issue(
            "",
            "the document must be a JSON object",
            "start with {\"version\": \"struct-condition/1\", \"kind\": \"monitor\", ...}",
        )]));
    }
    if surface.get("kind") == Some(&Json::Str("unsupported".into())) {
        return Ok(Validation::refused(vec![issue(
            "kind",
            "kind 'unsupported' isn't a condition document; conditions are monitors or queries",
            "if the request can't be expressed, don't submit a document: say what is missing instead",
        )]));
    }
    let doc = match read_document(surface, parser, deployments)? {
        Ok(doc) => doc,
        Err(errors) => return Ok(Validation::refused(errors)),
    };
    let parts = match &doc {
        Document::Query(d) => Parts {
            version: d.version,
            queries: &d.queries,
            trace_operators: &d.trace_operators,
            formulas: &d.formulas,
            query_doc: Some(d),
        },
        Document::Monitor(m) => Parts {
            version: m.version,
            queries: &m.queries,
            trace_operators: &m.trace_operators,
            formulas: &m.formulas,
            query_doc: None,
        },
    };
    let checks = Checks { catalog, parser };
    let mut errors: Vec<String> = Vec::new();
    let mut parsed: Vec<(String, String)> = Vec::new();
    if let Some(d) = parts.query_doc {
        errors.extend(derived_problems(d, &checks));
    }
    let mut names: Vec<String> = Vec::new();
    for q in parts.queries {
        if !names.contains(&q.name) {
            names.push(q.name.clone());
        }
    }
    let operands = trace_operands(parts.trace_operators);
    let rows_only = parts.query_doc.is_some_and(|d| {
        matches!(
            d.result,
            ResultKind::Raw
                | ResultKind::Trace
                | ResultKind::TraceSummary
                | ResultKind::Distribution
                | ResultKind::Fields
        )
    });
    let mut bucket_output: Option<String> = match parts.query_doc {
        Some(d) if d.result == ResultKind::Distribution && d.reads_histogram_metric() => {
            d.resolved_outputs().first().cloned()
        }
        _ => None,
    };
    if let Some(output) = &bucket_output {
        if semijoin_targets_of(parts.queries, parser)?.contains(output) {
            bucket_output = None;
        }
    }
    for q in parts.queries {
        let prefix = format!("queries[{}]", q.name);
        if let Some(text) = q.filter_text() {
            match call::filter(parser, text) {
                Ok(node) => {
                    // `parsed[q.name] = ...`: a repeated name keeps its first place, the last text.
                    let printed = crate::parse::print_filter(&node);
                    match parsed.iter_mut().find(|(n, _)| *n == q.name) {
                        Some(slot) => slot.1 = printed,
                        None => parsed.push((q.name.clone(), printed)),
                    }
                    let mut problems = Vec::new();
                    checks.filter_problems(&node, q.signal, &q.derived, &mut problems);
                    let path = format!("{prefix}.filter");
                    errors.extend(problems.iter().map(|(m, f)| issue(&path, m, f)));
                    let joins = checks.semijoin_problems(&node, q, &parts)?;
                    errors.extend(joins.iter().map(|(m, f)| issue(&path, m, f)));
                }
                Err(Fail::Condition(e)) => {
                    errors.push(issue(&format!("{prefix}.filter"), &e.message, &e.fix))
                }
                Err(other) => return Err(other),
            }
        }
        for key in &q.group_by {
            if let Err(e) = resolve_in(q.signal, key, checks.known(q.signal), &q.derived) {
                errors.push(issue(&format!("{prefix}.groupBy"), &e.message, &e.fix));
            }
        }
        if let Some(pe) = &q.per_entity {
            for key in &pe.by {
                if let Err(e) = resolve_in(q.signal, key, checks.known(q.signal), &q.derived) {
                    errors.push(issue(&format!("{prefix}.perEntity.by"), &e.message, &e.fix));
                }
            }
        }
        if q.signal == Signal::Metrics {
            // An unknown metric type map skips these checks; an unchecked metric (its lookup
            // didn't answer) is accepted without its shape checks.
            if let (Some(m), Some(catalog)) = (&q.metric, catalog) {
                if catalog.knows_metric_types() && !catalog.unchecked_metric(&m.metric) {
                    let counts = bucket_output.as_deref() == Some(q.name.as_str());
                    errors.extend(checks.metric_problems(&prefix, q, catalog, counts));
                }
            }
        } else {
            let selects = q.select.as_ref().is_some_and(|s| !s.is_empty());
            if q.aggregation.is_none() && !selects && !operands.contains(&q.name) && !rows_only {
                errors.push(issue(
                    &format!("{prefix}.aggregation"),
                    "traces and logs queries need an aggregation",
                    "add one such as count() or p95(duration)",
                ));
            }
            errors.extend(checks.aggregation_problems(&prefix, q)?);
        }
        if q.having_text().is_some() {
            errors.extend(checks.having_problems(&prefix, q)?);
        }
    }
    let traces_field =
        |key: &str| resolve_in(Signal::Traces, key, checks.known(Signal::Traces), &[]).map(|_| ());
    errors.extend(trace_operator_problems(
        parts.queries,
        parts.trace_operators,
        &traces_field,
        &mut names,
    )?);
    let mut group_keys: Vec<(String, Vec<String>)> = parts
        .queries
        .iter()
        .map(|q| (q.name.clone(), group_keys_of(q)))
        .chain(parts.trace_operators.iter().map(|t| {
            let mut keys = t.group_by.clone();
            keys.sort();
            (t.name.clone(), keys)
        }))
        .collect();
    let keys_of = |groups: &Vec<(String, Vec<String>)>, name: &str| {
        // A dict: the last of a name.
        groups
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, k)| k.clone())
    };
    for f in parts.formulas {
        match call::formula(parser, &f.expression) {
            Ok(tree) => {
                let refs = formula_refs(&tree);
                let mut missing: Vec<String> = Vec::new();
                for r in &refs {
                    if !names.contains(r) && !missing.contains(r) {
                        missing.push(r.clone());
                    }
                }
                if !missing.is_empty() {
                    let listed: Vec<String> = missing.iter().map(|m| str_repr(m)).collect();
                    errors.push(issue(
                        &format!("formulas[{}]", f.name),
                        &format!(
                            "{} is not a query, trace operator or earlier formula name",
                            listed.join(", ")
                        ),
                        "refer to names defined above this formula",
                    ));
                }
                let keys = refs
                    .iter()
                    .filter_map(|r| keys_of(&group_keys, r))
                    .find(|k| !k.is_empty())
                    .unwrap_or_default();
                group_keys.push((f.name.clone(), keys));
            }
            Err(Fail::Condition(e)) => {
                errors.push(issue(&format!("formulas[{}]", f.name), &e.message, &e.fix))
            }
            Err(other) => return Err(other),
        }
        if !names.contains(&f.name) {
            names.push(f.name.clone());
        }
    }
    match (&doc, parts.query_doc) {
        (_, Some(d)) => {
            errors.extend(query_doc_problems(d, &group_keys, &checks));
            errors.extend(distribution_metric_problems(d, catalog));
        }
        (Document::Monitor(m), None) => {
            if m.presentation.is_some() {
                let leaves: Option<Vec<String>> = match &m.detect {
                    Detect::Compound(c) => {
                        Some(c.conditions.iter().map(|l| l.on().to_string()).collect())
                    }
                    _ => None,
                };
                let keys: Vec<String> = m
                    .queries
                    .iter()
                    .flat_map(|q| q.group_by.iter().cloned())
                    .chain(
                        m.trace_operators
                            .iter()
                            .flat_map(|t| t.group_by.iter().cloned()),
                    )
                    .collect();
                for (path, problem, fix) in crate::presentation::check_presentation(
                    m.presentation.as_ref(),
                    &names,
                    &keys,
                    leaves.as_deref(),
                ) {
                    errors.push(issue(&path, &problem, &fix));
                }
            }
        }
        (Document::Query(_), None) => {}
    }
    if !errors.is_empty() {
        return Ok(Validation {
            ok: false,
            errors,
            document: None,
            parsed_filters: parsed,
        });
    }
    Ok(Validation {
        ok: true,
        errors,
        document: Some(doc),
        parsed_filters: parsed,
    })
}

/// `contract._derived_problems`: each derived field reads a field of its signal that holds one text
/// per row.
fn derived_problems(d: &QueryDoc, checks: &Checks) -> Vec<String> {
    let mut out = Vec::new();
    let declared: Vec<&str> = d.derived.iter().map(|x| x.name.as_str()).collect();
    for x in &d.derived {
        let path = format!("derived[{}].field", x.name);
        if declared.contains(&x.field.as_str()) {
            out.push(issue(
                &path,
                &format!(
                    "{} is a derived field, and a derived field reads a stored field",
                    x.field
                ),
                &format!("read the field {} reads, e.g. \"body\"", x.field),
            ));
            continue;
        }
        match resolve_known(x.signal, &x.field, checks.known(x.signal)) {
            Err(e) => out.push(issue(&path, &e.message, &e.fix)),
            Ok(source) if source.kind == FieldKind::Set => out.push(issue(
                &path,
                &format!(
                    "{} holds a set of Observation IDs, not one text per row",
                    x.field
                ),
                "derive from a text field such as body or an attribute",
            )),
            Ok(_) => {}
        }
    }
    out
}

/// Python's `str(list(keys))`, for the outputs' groups.
fn py_keys(keys: &[String]) -> String {
    py_list(keys)
}

/// `contract._fields_select_problems`.
fn fields_select_problems(target: &Query, checks: &Checks) -> Vec<String> {
    let Some(select) = &target.select else {
        return Vec::new();
    };
    let path = format!("queries[{}].select", target.name);
    if select.is_empty() {
        return vec![issue(
            &path,
            "a fields result needs at least one field in select",
            "name the fields to return, or remove select for every field",
        )];
    }
    let mut out = Vec::new();
    if select.len() > MAX_FIELDS_SELECT {
        out.push(issue(
            &path,
            &format!(
                "a fields result returns at most {MAX_FIELDS_SELECT} fields, not {}",
                select.len()
            ),
            &format!("name {MAX_FIELDS_SELECT} or fewer, or remove select for every field"),
        ));
    }
    let per_field = target
        .limit
        .filter(|l| *l != 0)
        .unwrap_or(DEFAULT_FIELDS_VALUES);
    if (select.len() as i64).saturating_mul(per_field) > MAX_FIELDS_VALUES {
        out.push(issue(
            &format!("queries[{}].limit", target.name),
            &format!(
                "{} fields x {per_field} values is more than 10,000 values",
                select.len()
            ),
            "lower limit or select fewer fields",
        ));
    }
    let mut seen: Vec<&str> = Vec::new();
    for sel in select {
        if seen.contains(&sel.as_str()) {
            out.push(issue(
                &path,
                &format!("{sel} is listed twice"),
                "list each field once",
            ));
            continue;
        }
        seen.push(sel);
        if sel == "*" || sel == "attributes" {
            out.push(issue(
                &path,
                &format!("\"{sel}\" is for raw results; a fields result names each field"),
                "name the fields, like [\"http.route\", \"service.name\"], or remove select for every field",
            ));
            continue;
        }
        match resolve_in(target.signal, sel, checks.known(target.signal), &target.derived) {
            Err(e) => out.push(issue(&path, &e.message, &e.fix)),
            Ok(resolved) if resolved.kind == FieldKind::Set => out.push(issue(
                &path,
                &format!("{sel} holds a set of Observation IDs, so it has no top values"),
                &format!("filter on it instead, e.g. {sel} = '<observation id>', or select another field"),
            )),
            Ok(_) if sel == "id" && target.signal == Signal::Logs => out.push(issue(
                &path,
                "id is each log row's own hash, so it has no top values",
                "filter on it instead, e.g. id = '<id>', or select another field",
            )),
            Ok(_) => {}
        }
    }
    out
}

/// `contract._query_doc_problems`.
fn query_doc_problems(
    d: &QueryDoc,
    group_keys: &[(String, Vec<String>)],
    checks: &Checks,
) -> Vec<String> {
    let mut out = Vec::new();
    let outputs = d.outputs();
    let mut query_names: Vec<String> = d.queries.iter().map(|q| q.name.clone()).collect();
    query_names.sort();
    query_names.dedup();
    if matches!(
        d.result,
        ResultKind::Raw | ResultKind::TraceSummary | ResultKind::Distribution | ResultKind::Fields
    ) {
        if outputs.is_empty() && d.queries.len() > 1 {
            out.push(issue(
                "output",
                &format!(
                    "result {} returns one query's rows, and there are several",
                    d.result.as_str()
                ),
                "set `output` to that query's name",
            ));
        }
        if let Some(first) = outputs.first() {
            if !query_names.contains(first) {
                out.push(issue(
                    "output",
                    &format!("for result {}, output must name a query", d.result.as_str()),
                    &format!("use one of: {}", query_names.join(", ")),
                ));
            }
        }
    }
    if outputs.len() > 1 {
        let keys_of = |name: &str| -> Vec<String> {
            group_keys
                .iter()
                .rev()
                .find(|(n, _)| n == name)
                .map(|(_, k)| k.clone())
                .unwrap_or_default()
        };
        // `{o: group_keys.get(o, ()) for o in outputs}`: one entry per name, in first order.
        let mut sets: Vec<(String, Vec<String>)> = Vec::new();
        for o in &outputs {
            match sets.iter_mut().find(|(n, _)| n == o) {
                Some(slot) => slot.1 = keys_of(o),
                None => sets.push((o.clone(), keys_of(o))),
            }
        }
        let mut distinct: Vec<&Vec<String>> = Vec::new();
        for (_, k) in &sets {
            if !distinct.contains(&k) {
                distinct.push(k);
            }
        }
        if distinct.len() > 1 {
            let detail: Vec<String> = sets
                .iter()
                .map(|(o, k)| format!("{o} groups by {}", py_keys(k)))
                .collect();
            out.push(issue(
                "output",
                &format!("the outputs group differently: {}", detail.join(", ")),
                &format!("use the same groupBy in {}", outputs.join(" and ")),
            ));
        }
    }
    let wanted = outputs
        .first()
        .cloned()
        .or_else(|| d.queries.first().map(|q| q.name.clone()))
        .unwrap_or_default();
    let target = d.queries.iter().find(|q| q.name == wanted);
    if let (ResultKind::Raw, Some(target)) = (d.result, target) {
        let select = target.select.clone().unwrap_or_default();
        if select.iter().any(|s| s == "*") && select != ["*"] {
            out.push(issue(
                &format!("queries[{}].select", target.name),
                "\"*\" returns every stored column, so it stands alone",
                "use [\"*\"], or list the fields you need without \"*\"",
            ));
        }
        for sel in &select {
            if sel == "attributes" || sel == "timestamp" || sel == "*" {
                continue;
            }
            if let Err(e) = resolve_in(
                target.signal,
                sel,
                checks.known(target.signal),
                &target.derived,
            ) {
                out.push(issue(
                    &format!("queries[{}].select", target.name),
                    &e.message,
                    &e.fix,
                ));
            }
        }
        for order in target.order.as_deref().unwrap_or_default() {
            if let Err(e) = resolve_in(
                target.signal,
                &order.by,
                checks.known(target.signal),
                &target.derived,
            ) {
                out.push(issue(
                    &format!("queries[{}].order", target.name),
                    &e.message,
                    &e.fix,
                ));
            }
        }
    }
    if let (ResultKind::Fields, Some(target)) = (d.result, target) {
        out.extend(fields_select_problems(target, checks));
    }
    if let (ResultKind::Distribution, Some(field), Some(target)) = (
        d.result,
        d.field.as_deref().filter(|f| !f.is_empty()),
        target,
    ) {
        match resolve_in(target.signal, field, checks.known(target.signal), &target.derived) {
            Err(e) => out.push(issue("field", &e.message, &e.fix)),
            Ok(resolved) if resolved.num_sql == "NULL" => out.push(issue(
                "field",
                &format!("{field} isn't a numeric field, so distribution can't bucket it"),
                "set top-level \"field\" to a numeric field name (e.g. \"duration\", \"severity_number\", or a numeric attribute)",
            )),
            Ok(_) => {}
        }
    }
    out
}

/// `contract._distribution_metric_problems`: a metric's distribution counts a histogram's buckets,
/// so a metric the catalog types otherwise is refused.
fn distribution_metric_problems(d: &QueryDoc, catalog: Option<&dyn Catalog>) -> Vec<String> {
    let Some(catalog) = catalog else {
        return Vec::new();
    };
    if d.result != ResultKind::Distribution
        || !d.reads_histogram_metric()
        || !catalog.knows_metric_types()
    {
        return Vec::new();
    }
    let Some(output) = d.resolved_outputs().first().cloned() else {
        return Vec::new();
    };
    let Some(q) = d.queries.iter().find(|q| q.name == output) else {
        return Vec::new();
    };
    let Some(m) = &q.metric else {
        return Vec::new();
    };
    if catalog.unchecked_metric(&m.metric) {
        return Vec::new();
    }
    match catalog.metric_type(&m.metric) {
        None | Some(MetricType::Histogram) => Vec::new(),
        Some(mtype) => vec![issue(
            &format!("queries[{}].metric", q.name),
            &format!(
                "{} is a {}, and a distribution counts a histogram metric's buckets",
                m.metric,
                mtype.as_str()
            ),
            &format!(
                "use a histogram metric, or result time_series or table for a {}",
                mtype.as_str()
            ),
        )],
    }
}

/// `contract.catalog_lookups`: every name `validate_condition(surface, catalog=...)` asks a catalog
/// about, found by validating once against a catalog that says every name exists and records each
/// question, so a caller that checks exactly these names checks every name a full catalog would.
/// Empty for a document of standard fields only, or one whose model checks fail.
pub fn catalog_lookups(surface: &Json, parser: &dyn Parser) -> Result<BTreeSet<NameLookup>, Fail> {
    catalog_lookups_with(surface, parser, None)
}

/// [`catalog_lookups`]: every name [`validate_condition_with`] asks a catalog about.
pub fn catalog_lookups_with(
    surface: &Json,
    parser: &dyn Parser,
    deployments: Option<&Words>,
) -> Result<BTreeSet<NameLookup>, Fail> {
    let recorder = Recorder::new();
    validate_condition_with(surface, Some(&recorder), parser, deployments)?;
    let asked = recorder.asked.borrow().clone();
    Ok(asked)
}

/// The refusal a document [`decode_problems`] finds problems in gets: `ConditionSourceError`'s text.
pub fn decode_error(problems: &[String]) -> ConditionError {
    ConditionError::from_text(problems.join(" | "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_matches_follow_difflib() {
        let names: Vec<String> = ["errors", "requests", "latency"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(did_you_mean("erors", &names), "did you mean 'errors'? ");
        assert_eq!(did_you_mean("zzz", &names), "");
    }
}
