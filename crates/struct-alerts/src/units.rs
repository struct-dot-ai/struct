//! The unit of a monitor's value, as the alert words ask for it.
//!
//! A card labels each number with its unit: a formula's declared one, a query's from its
//! aggregation or its metric's instrument. The units themselves are the condition language's, in
//! Struct QL ([`struct_ql::units`]: the list, `dimension`, `convert` and `standard_unit`); this
//! module asks it the one question the words ask, with no parser to pass and nothing to refuse.

use std::collections::BTreeMap;

use struct_ql::contract::Monitor;
use struct_ql::TextParser;

/// `units.output_unit(doc, name, metric_units)`: the unit of the value named `name` (a query, trace
/// operator or formula of `doc`), or `None` when it isn't known. `metric_units` maps a metric's
/// name to its instrument unit, as the metric labels give it; an empty unit is no unit.
///
/// A formula has its declared unit and a trace operator counts traces (`{count}`). A traces or logs
/// query's unit follows its aggregation: `count()` and `count_distinct()` are `{count}`, `rate()`
/// `{count}/s`, and the others keep their field's unit (`duration` is `ms`, `timestamp` `s`, an
/// attribute none). A metric's follows its time reducer: `count` is `{count}`, `rate` the
/// instrument unit per second (`By/s`), the others the instrument unit. `"value"` is a name like
/// any other here: the words give the compared value's unit themselves.
pub fn output_unit(
    doc: &Monitor,
    name: &str,
    metric_units: &BTreeMap<String, String>,
) -> Option<String> {
    let metric_units: Vec<(String, String)> = metric_units
        .iter()
        .map(|(metric, unit)| (metric.clone(), unit.clone()))
        .collect();
    // Struct QL refuses only for a parser that lacks a tree; this one parses every aggregation
    // itself (an aggregation that doesn't parse has no unit), so the answer is always Python's.
    struct_ql::units::output_unit(doc, name, &metric_units, &TextParser::new())
        .ok()
        .flatten()
}
