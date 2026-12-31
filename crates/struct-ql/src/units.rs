//! The units of a document's values (SEMANTICS §8).
//!
//! A formula's `unit` is a declaration: the language never converts values, and `detect.value` is
//! compared in the unit of `detect.on`. [`output_unit`] says what unit a query's, trace operator's
//! or formula's value is in, so cards can label numbers. Conversions exist only to compare a value
//! against a canonical unit ([`convert`]):
//!
//! - `ns`, `us`, `ms`, `s`, `min` and `h` are 10⁻⁹, 10⁻⁶, 10⁻³, 1, 60 and 3600 seconds;
//! - `By`, `KiBy`, `MiBy` and `GiBy` are powers of 1024 bytes;
//! - `%` is 1/100 of `1`;
//! - any of these per second (`By/s`, as [`output_unit`] labels a counter's `rate`) converts like
//!   the unit itself; `{count}/min` is 1/60 of `{count}/s`.
//!
//! An instrument unit outside this list (`{request}`, `Cel`) labels a value but doesn't convert.
//! [`standard_unit`] turns the unit a source wrote into this list's spelling.

use crate::contract::Monitor;
use crate::errors::Fail;
use crate::fields::{resolve, FieldKind};
use crate::parser::{call, Parser};
use crate::pyfmt::{str_repr, strip};

/// `units.UNITS`: the units a formula may declare.
pub use crate::contract::UNITS;

/// `units.UnitError`: the two units measure different things (`ms` and `By`), or one is not a unit
/// of the list. The text is Python's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitError(pub String);

/// `units._SCALE`: a unit of [`UNITS`] -> the quantity it measures and its factor to that
/// quantity's base unit.
fn listed(unit: &str) -> Option<(&'static str, f64)> {
    Some(match unit {
        "ns" => ("time", 1e-9),
        "us" => ("time", 1e-6),
        "ms" => ("time", 1e-3),
        "s" => ("time", 1.0),
        "min" => ("time", 60.0),
        "h" => ("time", 3600.0),
        "By" => ("bytes", 1.0),
        "KiBy" => ("bytes", 1024.0),
        "MiBy" => ("bytes", 1024.0 * 1024.0),
        "GiBy" => ("bytes", 1024.0 * 1024.0 * 1024.0),
        "%" => ("ratio", 0.01),
        "1" => ("ratio", 1.0),
        "{count}" => ("count", 1.0),
        "{count}/s" => ("count_rate", 1.0),
        "{count}/min" => ("count_rate", 1.0 / 60.0),
        "USD" => ("usd", 1.0),
        _ => return None,
    })
}

/// `units._scale`: the quantity and factor of a unit of the list, or of one per second (`By/s` is
/// `bytes_rate`, with the factor of `By`). A rate per second again (`{count}/s/s`) is not a unit.
fn scale(unit: &str) -> Result<(String, f64), UnitError> {
    if let Some((dimension, factor)) = listed(unit) {
        return Ok((dimension.to_string(), factor));
    }
    if let Some((dimension, factor)) = unit.strip_suffix("/s").and_then(listed) {
        if !dimension.ends_with("_rate") {
            return Ok((format!("{dimension}_rate"), factor));
        }
    }
    Err(UnitError(format!(
        "unknown unit {}; use one of: {}, or one of those per second (e.g. By/s)",
        str_repr(unit),
        UNITS.join(", ")
    )))
}

/// `units.dimension`: the quantity a unit measures (`time`, `bytes`, `ratio`, `count`,
/// `count_rate` or `usd`, or one of them per second: `By/s` is `bytes_rate`).
pub fn dimension(unit: &str) -> Result<String, UnitError> {
    scale(unit).map(|(dimension, _)| dimension)
}

/// `units.convert`: `value` in `from_unit` written in `to_unit`, two units of the same quantity.
/// A unit that isn't one is an error even when nothing converts (`convert(5, "bogus", "bogus")`).
pub fn convert(value: f64, from_unit: &str, to_unit: &str) -> Result<f64, UnitError> {
    if from_unit == to_unit {
        dimension(from_unit)?;
        return Ok(value);
    }
    let (from_dimension, from_factor) = scale(from_unit)?;
    let (to_dimension, to_factor) = scale(to_unit)?;
    if from_dimension != to_dimension {
        return Err(UnitError(format!(
            "can't convert {} to {}: they measure different things",
            str_repr(from_unit),
            str_repr(to_unit)
        )));
    }
    Ok(value * from_factor / to_factor)
}

/// `units.output_unit`: the unit of the value named `name` (a query, trace operator or formula), or
/// None when unknown. `metric_units` is metric name -> its instrument unit (describe_telemetry's);
/// an empty unit is no unit.
///
/// - A formula has its declared `unit`; a trace operator counts traces (`{count}`).
/// - Traces and logs: `count()` and `count_distinct()` are `{count}`, `rate()` is `{count}/s`,
///   `min(timestamp)` and `max(timestamp)` are `s`, and the other aggregations keep their field's unit
///   (`duration` is `ms`; attributes are unknown). With `perEntity`, `count()` across entities
///   counts entities; the other reducers keep the per-entity value's unit.
/// - Metrics follow the time reducer: `count` counts samples (`{count}`), `rate` is the instrument
///   unit per second, and every other reducer keeps the instrument unit from `metric_units`.
///
/// An aggregation that doesn't parse has no unit. The error is a parser's that lacks a tree
/// ([`crate::Trees`]); [`crate::TextParser`] reads every aggregation itself.
pub fn output_unit(
    doc: &Monitor,
    name: &str,
    metric_units: &[(String, String)],
    parser: &dyn Parser,
) -> Result<Option<String>, Fail> {
    if let Some(f) = doc.formulas.iter().find(|f| f.name == name) {
        return Ok(Some(f.unit.clone()));
    }
    if doc.trace_operators.iter().any(|t| t.name == name) {
        return Ok(Some("{count}".into()));
    }
    let Some(query) = doc.queries.iter().find(|q| q.name == name) else {
        return Ok(None);
    };
    if let Some(metric) = &query.metric {
        if metric.time.map(|t| t.as_str()) == Some("count") {
            return Ok(Some("{count}".into()));
        }
        let instrument = metric_units
            .iter()
            .find(|(m, _)| *m == metric.metric)
            .map(|(_, u)| u.clone())
            .filter(|u| !u.is_empty());
        let Some(instrument) = instrument else {
            return Ok(None);
        };
        return Ok(Some(if metric.time.map(|t| t.as_str()) == Some("rate") {
            format!("{instrument}/s")
        } else {
            instrument
        }));
    }
    let aggregation_unit = |text: &str| -> Result<Option<String>, Fail> {
        let agg = match call::aggregation(parser, text) {
            Ok(agg) => agg,
            Err(Fail::Condition(_)) => return Ok(None), // a ParseError
            Err(other) => return Err(other),
        };
        if agg.func == "count" || agg.func == "count_distinct" {
            return Ok(Some("{count}".into()));
        }
        if agg.func == "rate" {
            return Ok(Some("{count}/s".into()));
        }
        let Some(arg) = &agg.arg else {
            return Ok(None);
        };
        Ok(resolve(query.signal, arg)
            .ok()
            .filter(|f| matches!(f.kind, FieldKind::Number | FieldKind::Time))
            .map(|f| f.unit.to_string()))
    };
    if let Some(pe) = &query.per_entity {
        let outer = query.aggregation.as_deref().unwrap_or("");
        let outer = outer.strip_suffix("()").unwrap_or(outer);
        if outer == "count" {
            return Ok(Some("{count}".into()));
        }
        return aggregation_unit(&pe.aggregation);
    }
    match &query.aggregation {
        Some(text) if !text.is_empty() => aggregation_unit(text),
        _ => Ok(None),
    }
}

/// `units._FOREIGN_UNITS`: units as other sources spell them (Azure Monitor's metric definitions,
/// plain words), lower-cased.
const FOREIGN_UNITS: [(&str, &str); 15] = [
    ("percent", "%"),
    ("percentage", "%"),
    ("bytes", "By"),
    ("byte", "By"),
    ("bytespersecond", "By/s"),
    ("count", "{count}"),
    ("countpersecond", "{count}/s"),
    ("seconds", "s"),
    ("second", "s"),
    ("milliseconds", "ms"),
    ("millisecond", "ms"),
    ("microseconds", "us"),
    ("nanoseconds", "ns"),
    ("minutes", "min"),
    ("hours", "h"),
];

/// `units._UNSPECIFIED`: what a source writes for no unit, lower-cased.
const UNSPECIFIED: [&str; 3] = ["", "unspecified", "none"];

/// `units._NAME_SUFFIX_UNITS`: a metric name's conventional suffix (Prometheus and OTel naming) and
/// the unit it says, for a metric with no unit; the first that matches wins.
const NAME_SUFFIX_UNITS: [(&str, &str); 6] = [
    ("_seconds", "s"),
    ("_milliseconds", "ms"),
    ("_ms", "ms"),
    ("_bytes", "By"),
    ("_percent", "%"),
    ("_ratio", "1"),
];

/// `units.standard_unit`: the unit `raw` (as a source wrote it) in this module's spelling, or None
/// when unknown.
///
/// A unit of [`UNITS`] or one per second (`By/s`) is kept; a foreign spelling (`Percent`, `Bytes`,
/// `Count`, `MilliSeconds`) is translated; an empty or `Unspecified` unit is read from `metric`'s
/// name suffix when it has a conventional one (`_seconds`, `_bytes`); any other unit (`{request}`,
/// `Cel`) is kept as written, without the whitespace around it.
///
/// Words are compared lower-cased. Rust's `to_lowercase` and Python's `str.lower` differ only for
/// letters Unicode cased after Python's 15.0, which lower to letters past ASCII in both, so they
/// agree on whether a text is one of these ASCII words or ends in one of these suffixes.
pub fn standard_unit(raw: Option<&str>, metric: Option<&str>) -> Option<String> {
    let text = strip(raw.unwrap_or(""));
    let lowered = text.to_lowercase();
    if UNSPECIFIED.contains(&lowered.as_str()) {
        let name = metric.unwrap_or("").to_lowercase();
        return NAME_SUFFIX_UNITS
            .iter()
            .find(|(suffix, _)| name.ends_with(suffix))
            .map(|(_, unit)| (*unit).to_string());
    }
    if scale(text).is_ok() {
        return Some(text.to_string());
    }
    let foreign = FOREIGN_UNITS
        .iter()
        .find(|(word, _)| *word == lowered)
        .map(|(_, unit)| *unit);
    Some(foreign.unwrap_or(text).to_string())
}

/// How the name of a metric that measures a fraction of a whole ends, lower-cased (OpenTelemetry's
/// `system.cpu.utilization`, Prometheus's `_ratio`).
const RATIO_NAMES: [&str; 2] = ["utilization", "ratio"];

/// The unit an alert card shows `metric`'s value in: `unit`, as [`standard_unit`] writes it, but
/// none for a `1` whose metric isn't named as a fraction ([`RATIO_NAMES`]).
///
/// A card writes a value in `1` as a percentage. Counts are sent with `1` too, so the unit alone
/// would write a queue of 340 jobs as `34,000%`; without a unit the card writes `340`.
pub fn metric_unit(unit: Option<String>, metric: &str) -> Option<String> {
    let name = metric.to_lowercase();
    let fraction = RATIO_NAMES.iter().any(|ending| name.ends_with(ending));
    unit.filter(|unit| unit != "1" || fraction)
}
