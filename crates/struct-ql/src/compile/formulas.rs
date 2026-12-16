//! Formulas over query results, and comparisons (SEMANTICS.md §4, §5).
//!
//! - A formula's groups are the union of its grouped operands' groups; an ungrouped operand (key
//!   `""`) broadcasts to every group.
//! - A group missing from a count, distinct-count or rate operand reads 0; any other missing value is
//!   null. Null propagates; division by zero is null.
//! - `now()` is the evaluation time in seconds since the epoch.

use std::collections::BTreeSet;

use crate::compile::decode::{finite, Labels, Operand};
use crate::contract::Comparator;
use crate::errors::ConditionError;
use crate::omap::OMap;
use crate::parse::{formula_refs, FormulaNode};
use crate::pyfmt::str_repr;
use crate::time::Timestamp;

/// `formulas.lookup`: `operand`'s value for `group`: broadcast when ungrouped, 0 or null when missing.
pub fn lookup(operand: &Operand, group: &str) -> Option<f64> {
    if operand.keys.is_empty() {
        return operand.values.get(&String::new()).copied().flatten();
    }
    match operand.values.get(&group.to_string()) {
        Some(v) => *v,
        None if operand.zero_when_missing => Some(0.0),
        None => None,
    }
}

/// `formulas.eval_formula`: a parsed formula per group over `results` (queries and earlier formulas).
pub fn eval_formula(
    expr: &FormulaNode,
    results: &OMap<String, Operand>,
    now: Timestamp,
) -> Result<Operand, ConditionError> {
    let refs = formula_refs(expr);
    let mut operands: Vec<&Operand> = Vec::with_capacity(refs.len());
    for r in &refs {
        match results.get(r) {
            Some(o) => operands.push(o),
            None => {
                return Err(ConditionError::new(
                    format!(
                        "the formula refers to {}, which is not a query or earlier formula",
                        str_repr(r)
                    ),
                    "use a name defined above it",
                ))
            }
        }
    }
    let key_sets: Vec<&Vec<String>> = operands
        .iter()
        .map(|o| &o.keys)
        .filter(|k| !k.is_empty())
        .collect();
    let sorted: BTreeSet<Vec<String>> = key_sets
        .iter()
        .map(|k| {
            let mut s = (*k).clone();
            s.sort();
            s
        })
        .collect();
    if sorted.len() > 1 {
        return Err(ConditionError::new(
            "the queries in one formula group by different fields",
            "use the same groupBy in each, or leave one ungrouped",
        ));
    }
    // Python takes `next(iter(key_sets))` of a set; any member has the same keys once sorted.
    let keys: Vec<String> = key_sets.first().map(|k| (*k).clone()).unwrap_or_default();
    // The groups are a Python set: the order is never observable, so they're sorted here.
    let groups: BTreeSet<String> = if keys.is_empty() {
        BTreeSet::from([String::new()])
    } else {
        operands
            .iter()
            .filter(|o| !o.keys.is_empty())
            .flat_map(|o| o.values.keys().cloned())
            .collect()
    };
    let mut labels: OMap<String, Labels> = OMap::new();
    for o in &operands {
        for (g, lab) in o.labels.iter() {
            labels.setdefault(g.clone(), lab.clone());
        }
    }
    let mut values: OMap<String, Option<f64>> = OMap::new();
    for g in &groups {
        values.insert(g.clone(), go(expr, g, results, now)?);
    }
    let out_labels = values
        .keys()
        .map(|g| (g.clone(), labels.get(g).cloned().unwrap_or_default()))
        .collect();
    Ok(Operand {
        values,
        keys,
        zero_when_missing: false,
        labels: out_labels,
    })
}

fn go(
    n: &FormulaNode,
    g: &str,
    results: &OMap<String, Operand>,
    now: Timestamp,
) -> Result<Option<f64>, ConditionError> {
    match n {
        FormulaNode::Num(v) => Ok(Some(*v)),
        FormulaNode::Ref(name) => Ok(results.get(name).and_then(|o| lookup(o, g))),
        FormulaNode::Neg(item) => Ok(go(item, g, results, now)?.map(|v| -v)),
        FormulaNode::Call { name, args } => {
            if name == "now" {
                return Ok(Some(now.timestamp()));
            }
            let mut evaluated = Vec::with_capacity(args.len());
            for a in args {
                evaluated.push(go(a, g, results, now)?);
            }
            let Some(present) = evaluated.into_iter().collect::<Option<Vec<f64>>>() else {
                return Ok(None);
            };
            match (name.as_str(), present.as_slice()) {
                ("abs", [x, ..]) => Ok(Some(x.abs())),
                ("min", [first, rest @ ..]) => {
                    Ok(Some(
                        rest.iter().fold(*first, |m, &x| if x < m { x } else { m }),
                    ))
                }
                ("max", [first, rest @ ..]) => {
                    Ok(Some(
                        rest.iter().fold(*first, |m, &x| if x > m { x } else { m }),
                    ))
                }
                _ => Err(unsupported(n)),
            }
        }
        FormulaNode::BinOp { op, left, right } => {
            let a = go(left, g, results, now)?;
            let b = go(right, g, results, now)?;
            let (Some(a), Some(b)) = (a, b) else {
                return Ok(None);
            };
            match op.as_str() {
                "/" => Ok(if b == 0.0 { None } else { finite(a / b) }),
                "+" => Ok(finite(a + b)),
                "-" => Ok(finite(a - b)),
                "*" => Ok(finite(a * b)),
                _ => Err(unsupported(n)),
            }
        }
        FormulaNode::HAggRef(_) => Err(unsupported(n)),
    }
}

fn unsupported(n: &FormulaNode) -> ConditionError {
    ConditionError::new(
        format!("unsupported formula element {n:?}"),
        "use + - * /, numbers, names, abs(), min(), max() and now()",
    )
}

/// `formulas.compare`: `value op target`; a null value never compares true.
pub fn compare(value: Option<f64>, op: Comparator, target: f64) -> bool {
    let Some(v) = value else { return false };
    match op {
        Comparator::Gt => v > target,
        Comparator::Ge => v >= target,
        Comparator::Lt => v < target,
        Comparator::Le => v <= target,
        Comparator::Eq => v == target,
        Comparator::Ne => v != target,
    }
}
