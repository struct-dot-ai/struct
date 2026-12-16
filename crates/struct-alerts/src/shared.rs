//! What a family's card reads from the monitor and the firing, shared so no family depends on
//! another's internals.
//!
//! - [`condition_of`]: the monitor's condition document (none for a template monitor), and
//!   `crossing_doc`, the document of a "crossed a line" card.
//! - [`service_of`]: the service a query's filter names (`service.name = 'x'`), escaped for Slack.
//! - [`group_scoped`]: a query narrowed to the firing's group, so a grouped firing's evidence is
//!   its own.
//! - [`parse_time`], [`iso`] and [`ceil_to`]: times as cards store and compare them.
//!
//! A function whose Python answer may itself be `None` returns an `Option` of it, `None` outside
//! where Python raises or where this crate can't tell what Python answers (a text Struct QL's
//! parser gives no answer for).

use chrono::{DateTime, Datelike, Utc};
use struct_ql::contract::{Detect, Monitor, Query};
use struct_ql::errors::Fail;
use struct_ql::json::Json;
use struct_ql::monitor_conditions::decode_condition_source;
use struct_ql::parse::{FilterNode, FuncArg, Value};
use struct_ql::parser::Parser;
use struct_ql::validate::decode_problems_with_trace_operators;

use crate::{mrkdwn, py, wording};

/// What every card reads of a monitor's definition: how its source is stored.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorSource {
    /// `condition` for a monitor written in the condition language, `template` for one made from a
    /// template, or another source's name.
    pub source_type: String,
    /// The stored source: `{"condition": <monitor document>, "preset": ...}` for a condition, and
    /// `{"template_id": ...}` and its settings for a template.
    pub source_config: Json,
}

/// `datetime.fromisoformat` of an ISO 8601 time as a card or a row stores it (`Z` or an offset, or
/// none for UTC), as an instant; `Some(None)` for a value that isn't such text. Every `Z` is read
/// as `+00:00` first, wherever it stands, as in Python (`2026-03-09Z` is midnight, and a second `Z`
/// makes the text unreadable). `None` for an offset time whose instant falls outside the years 1
/// to 9999, where Python raises.
pub fn parse_time(value: &Json) -> Option<Option<DateTime<Utc>>> {
    let Json::Str(text) = value else {
        return Some(None);
    };
    if text.is_empty() {
        return Some(None);
    }
    match py::fromisoformat(&text.replace('Z', "+00:00")) {
        None => Some(None),
        Some(at) => at.utc().map(Some),
    }
}

/// An instant as a card stores it: ISO 8601 in UTC, with microseconds when it has any, and `Z`.
pub fn iso(at: DateTime<Utc>) -> String {
    py::isoformat(&py::PyDateTime::from_utc(at)).replace("+00:00", "Z")
}

/// `at` rounded up to a whole multiple of `seconds` since the epoch, as Python rounds it: from the
/// whole seconds of its timestamp, a float, cut toward zero (an instant a moment before 1970 starts
/// from 0, and one a moment before the end of 9999 from the year after it). A negative `seconds`
/// rounds down instead. `None` for `seconds` 0 and for an answer outside the years 1 to 9999, where
/// Python raises.
pub fn ceil_to(at: DateTime<Utc>, seconds: i64) -> Option<DateTime<Utc>> {
    let epoch = py::trunc(total_seconds(at.timestamp_micros())?)?;
    // Whole and far inside an i64: Python's dates span about 2.5e11 seconds.
    let epoch = epoch as i64;
    let (quotient, _) = py::divmod_int(epoch.checked_neg()?, seconds)?;
    let start = quotient.checked_neg()?.checked_mul(seconds)?;
    DateTime::from_timestamp(start, 0).filter(|at| (1..=9999).contains(&at.year()))
}

/// `timedelta.total_seconds()` of a span of `micros` microseconds: the float nearest the exact
/// quotient by a million, as Python's integer division rounds it.
pub(crate) fn total_seconds(micros: i64) -> Option<f64> {
    format!("{micros}e-6").parse::<f64>().ok()
}

/// The monitor's condition document, read as Python's `decode_condition_source` reads it with
/// every check; `Some(None)` for a monitor that isn't a condition and for a source that doesn't
/// decode. `None` where this crate can't tell whether it decodes.
pub fn condition_of(monitor: &MonitorSource, parser: &dyn Parser) -> Option<Option<Monitor>> {
    if monitor.source_type != "condition" {
        return Some(None);
    }
    decode(&monitor.source_config, parser)
}

/// A "crossed a line" card needs a condition that decodes in `aggregate` mode with a
/// threshold and no `minShareOfGroups`; `Some(None)` for any other monitor. `None` where this crate
/// can't tell whether the condition decodes.
pub(crate) fn crossing_doc(source: &MonitorSource, parser: &dyn Parser) -> Option<Option<Monitor>> {
    let Some(doc) = condition_of(source, parser)? else {
        return Some(None);
    };
    let crosses = doc.mode == "aggregate"
        && matches!(&doc.detect, Detect::Threshold(threshold) if threshold.min_share_of_groups.is_none());
    Some(crosses.then_some(doc))
}

/// `decode_condition_source(source_config).document`, as `source_config or {}` reads: the document,
/// `Some(None)` where Python raises its `ConditionSourceError`, and `None` where Python raises
/// anything else or this crate can't tell.
pub(crate) fn decode(source_config: &Json, parser: &dyn Parser) -> Option<Option<Monitor>> {
    let empty = Json::Object(Vec::new());
    let source_config = if source_config.truthy() {
        source_config
    } else {
        &empty
    };
    let source = match decode_condition_source(source_config) {
        Ok(source) => source,
        Err(error) if error.raised.is_none() => return Some(None),
        Err(_) => return None,
    };
    match decode_problems_with_trace_operators(&source.document, parser) {
        Ok(problems) if problems.is_empty() => Some(Some(source.document)),
        Ok(_) | Err(Fail::Condition(_)) => Some(None),
        Err(_) => None,
    }
}

/// The service a query's filter names (`service.name = 'x'`, or `resource`, `resource.name` or
/// `service`, as the first of its top-level `AND` conditions to name one), escaped for Slack;
/// `Some(None)` when it names none. The filter is read by [`wording::conditions`] and
/// [`wording::subject`]; `None` where the parser gives no answer.
pub fn service_of(query: &Query, parser: &dyn Parser) -> Option<Option<String>> {
    let conditions = wording::conditions(query.filter.as_deref(), parser)?;
    let (service, _) = wording::subject(&conditions);
    Some(
        service
            .filter(|service| !service.is_empty())
            .map(|service| mrkdwn::escape(&service)),
    )
}

/// `query` with `key = 'value'` for each of the firing's group keys, in key order, AND-ed to its
/// filter, which is printed again (`(<filter> AND key = 'value')`). Keys starting with `_` mark
/// synthetic firings (a no-data alert's `_no_data_alert`) and are left out, so a monitor-wide
/// firing keeps monitor-wide evidence; with no key left, the query is unchanged. A value is
/// written as Python's `str` writes it. `None` for a filter that doesn't parse, where Python
/// raises, and where the parser gives no answer.
pub fn group_scoped(query: &Query, group: &[(String, Json)], parser: &dyn Parser) -> Option<Query> {
    let mut sorted: Vec<&(String, Json)> = group.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let conditions: Vec<FilterNode> = sorted
        .into_iter()
        .filter(|(key, _)| !key.starts_with('_'))
        .map(|(key, value)| FilterNode::Cmp {
            key: key.clone(),
            op: "=".to_string(),
            value: Value::Str(py::str_of(value)),
            negated: false,
        })
        .collect();
    if conditions.is_empty() {
        return Some(query.clone());
    }
    let mut items = Vec::new();
    if let Some(filter) = query.filter.as_deref().filter(|filter| !filter.is_empty()) {
        items.push(parser.filter(filter).ok()?);
    }
    items.extend(conditions);
    let node = match <[FilterNode; 1]>::try_from(items) {
        Ok([only]) => only,
        Err(items) => FilterNode::And(items),
    };
    let mut scoped = query.clone();
    scoped.filter = Some(print_filter(&node));
    Some(scoped)
}

/// `parse.print_filter`: a filter printed again, with parentheses around every `AND` and `OR`
/// group. Struct QL's `print_filter` writes a float with its own shortest digits; this writes it
/// as Python's `repr` does ([`py::float_text`]), which the crate's rules require. The card's
/// sentences print their conditions with it too ([`crate::wording`]).
pub(crate) fn print_filter(node: &FilterNode) -> String {
    let not = |negated: bool| if negated { "NOT " } else { "" };
    let joined = |items: &[FilterNode], word: &str| {
        let printed: Vec<String> = items.iter().map(print_filter).collect();
        format!("({})", printed.join(word))
    };
    let values = |values: &[Value]| values.iter().map(literal).collect::<Vec<_>>().join(", ");
    match node {
        FilterNode::Or(items) => joined(items, " OR "),
        FilterNode::And(items) => joined(items, " AND "),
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
                format!("{key} {}{op} {}", not(*negated), literal(value))
            } else {
                format!("{key} {op} {}", literal(value))
            }
        }
        FilterNode::Between {
            key,
            low,
            high,
            negated,
        } => format!(
            "{key} {}BETWEEN {} AND {}",
            not(*negated),
            literal(low),
            literal(high)
        ),
        FilterNode::In {
            key,
            values: items,
            negated,
        } => format!("{key} {}IN ({})", not(*negated), values(items)),
        FilterNode::InCatalog { key, name, negated } => format!(
            "{key} {}IN catalog({})",
            not(*negated),
            literal(&Value::Str(name.clone()))
        ),
        FilterNode::InQuery {
            key,
            query,
            negated,
        } => format!(
            "{key} {}IN query({})",
            not(*negated),
            literal(&Value::Str(query.clone()))
        ),
        FilterNode::Exists { key, negated } => format!("{key} {}EXISTS", not(*negated)),
        FilterNode::Func { name, key, args } => {
            let args: Vec<String> = args
                .iter()
                .map(|arg| match arg {
                    FuncArg::List(items) => format!("[{}]", values(items)),
                    FuncArg::Value(value) => literal(value),
                })
                .collect();
            if args.is_empty() {
                format!("{name}({key})")
            } else {
                format!("{name}({key}, {})", args.join(", "))
            }
        }
        FilterNode::FullText { text } => literal(&Value::Str(text.clone())),
    }
}

/// `parse._lit`: a value as the filter language writes it.
fn literal(value: &Value) -> String {
    match value {
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Int(int) => int.text().to_string(),
        Value::Float(float) => py::float_text(*float),
        Value::Str(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

#[cfg(test)]
mod tests {
    use super::print_filter;
    use struct_ql::parse::parse_filter;

    #[test]
    fn scope_keeps_nested_negation_parseable() {
        let condition = parse_filter("NOT (NOT a = 1)").unwrap();
        assert_eq!(parse_filter(&print_filter(&condition)).unwrap(), condition);
    }
}
