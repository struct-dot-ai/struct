//! The pure parts a monitor check runs: decoding a stored
//! condition source, the check time, and the admission rules a stored document must still meet.
//!
//! Ported: `decode_condition_source` (`validate_condition`'s own first checks, then
//! [`Monitor::from_json`] for the model's; its text checks run at `Evaluation::start`,
//! `validate::decode_problems`), `ConditionSourceError`, `PresetRef`, `condition_check_time`,
//! `reads_per_minute_points`, `is_each_new_row`, `check_each_new_row` and
//! `_refuse_several_anomalies`. A query document is refused with Python's "can't be a monitor's
//! source" text without the query-document validation Python runs first (not ported), so one that
//! fails it gets that text where Python's is its validation errors. Not here: what reads a database
//! (`ingested_at_not_ready`, `condition_catalog`, the limit report and the anomaly replay).

use crate::contract::{Comparator, Detect, Leaf, Monitor};
use crate::json::Json;
use crate::time::Timestamp;

/// `errors.issue`: `"<path>: <message>; <fix>"`.
pub fn issue(path: &str, message: &str, fix: &str) -> String {
    let text = if fix.is_empty() {
        message.to_string()
    } else {
        format!("{message}; {fix}")
    };
    if path.is_empty() {
        text
    } else {
        format!("{path}: {text}")
    }
}

/// `monitor_conditions.ConditionSourceError`: one `"<path>: <problem>; <fix>"` per problem;
/// `str()` joins them with `" | "`.
///
/// `raised` names the exception Python raises instead, where it isn't a `ConditionSourceError`
/// (`TypeError` from `dict()` of a list that isn't pairs, `ValueError` from `float("bad")`), and
/// `errors` holds its one `str()`. Python's check catches only `ConditionSourceError`, so such a
/// monitor gets no "Monitor definition does not compile" row: its exception leaves the check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConditionSourceError {
    pub errors: Vec<String>,
    pub raised: Option<String>,
}

impl ConditionSourceError {
    pub fn new(errors: Vec<String>) -> ConditionSourceError {
        ConditionSourceError {
            errors,
            raised: None,
        }
    }

    /// Python raises `class` with `text` here, not a `ConditionSourceError`.
    pub fn raised(class: &str, text: String) -> ConditionSourceError {
        ConditionSourceError {
            errors: vec![text],
            raised: Some(class.to_string()),
        }
    }

    /// Python's `str(exc)`.
    pub fn text(&self) -> String {
        self.errors.join(" | ")
    }
}

impl std::fmt::Display for ConditionSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())
    }
}

impl std::error::Error for ConditionSourceError {}

/// `monitor_conditions.PresetRef`: the preset a condition was expanded from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetRef {
    pub id: String,
    /// Any whole number of at least 1 the stored JSON holds (128 bits, as [`Json::Int`] does).
    pub version: i128,
}

/// `monitor_conditions.ConditionSource`: the monitor document a check runs, and its preset.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionSource {
    pub document: Monitor,
    pub preset: Option<PresetRef>,
}

fn source_error(path: &str, message: &str, fix: &str) -> ConditionSourceError {
    ConditionSourceError::new(vec![issue(path, message, fix)])
}

/// `monitor_conditions._PRESET_ID`: `^[a-z][a-z0-9_]{0,63}$`.
fn is_preset_id(text: &str) -> bool {
    let b = text.as_bytes();
    matches!(b.first(), Some(c) if c.is_ascii_lowercase())
        && b.len() <= 64
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

/// `monitor_conditions._decode_preset`.
fn decode_preset(raw: Option<&Json>) -> Result<Option<PresetRef>, ConditionSourceError> {
    let raw = match raw {
        None | Some(Json::Null) => return Ok(None),
        Some(raw) => raw,
    };
    let fix = "send {\"id\": \"<preset id>\", \"version\": <whole number>}, or null";
    let Some(items) = raw.as_object().filter(|items| {
        items.len() == 2 && raw.get("id").is_some() && raw.get("version").is_some()
    }) else {
        return Err(source_error(
            "sourceConfig.preset",
            "must be an object with exactly id and version",
            fix,
        ));
    };
    let _ = items;
    let id = match raw.get("id") {
        Some(Json::Str(id)) if is_preset_id(id) => id.clone(),
        _ => {
            return Err(source_error(
                "sourceConfig.preset.id",
                "must be a preset id such as deprecated_model_usage",
                fix,
            ))
        }
    };
    let version = match raw.get("version") {
        Some(Json::Int(v)) if *v >= 1 => *v,
        _ => {
            return Err(source_error(
                "sourceConfig.preset.version",
                "must be a whole number of at least 1",
                fix,
            ))
        }
    };
    Ok(Some(PresetRef { id, version }))
}

/// `monitor_conditions.decode_condition_source`: a stored condition `source_config`
/// (`{"condition": <monitor document>, "preset": <ref or null>}`) as the document a check runs.
///
/// Python validates the document with `validate_condition`; this reads it with
/// [`Monitor::from_json`] (the model checks; see `contract`), and its errors are that reader's.
pub fn decode_condition_source(
    source_config: &Json,
) -> Result<ConditionSource, ConditionSourceError> {
    let shape_fix = "send {\"condition\": <monitor document>, \"preset\": null}";
    let Some(items) = source_config.as_object() else {
        return Err(source_error("sourceConfig", "must be an object", shape_fix));
    };
    let mut unknown: Vec<&str> = items
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| *k != "condition" && *k != "preset")
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        let listed: Vec<String> = unknown.iter().map(|k| crate::pyfmt::str_repr(k)).collect();
        return Err(source_error(
            "sourceConfig",
            &format!(
                "unknown key(s) {}; a condition source holds only condition and preset",
                listed.join(", ")
            ),
            shape_fix,
        ));
    }
    let condition = match source_config.get("condition") {
        None | Some(Json::Null) => {
            return Err(source_error(
                "sourceConfig.condition",
                "missing",
                "put the monitor document under condition",
            ))
        }
        Some(c) => c,
    };
    let preset = decode_preset(source_config.get("preset"))?;
    // validate_condition's own checks before the model's.
    if condition.as_object().is_none() {
        return Err(source_error(
            "",
            "the document must be a JSON object",
            "start with {\"version\": \"struct-condition/1\", \"kind\": \"monitor\", ...}",
        ));
    }
    if condition.get("kind") == Some(&Json::Str("unsupported".into())) {
        return Err(source_error(
            "kind",
            "kind 'unsupported' isn't a condition document; conditions are monitors or queries",
            "if the request can't be expressed, don't submit a document: say what is missing instead",
        ));
    }
    if condition.get("kind") == Some(&Json::Str("query".into())) {
        return Err(source_error(
            "kind",
            "a query document can't be a monitor's source",
            "write a monitor document: \"kind\": \"monitor\" with window, cadence and detect",
        ));
    }
    let document = Monitor::from_json(condition)
        .map_err(|e| ConditionSourceError::new(vec![e.to_string()]))?;
    Ok(ConditionSource { document, preset })
}

fn leaves(doc: &Monitor) -> Vec<Leaf> {
    match &doc.detect {
        Detect::Compound(c) => c.conditions.clone(),
        Detect::Threshold(l) => vec![Leaf::Threshold(l.clone())],
        Detect::Anomaly(l) => vec![Leaf::Anomaly(l.clone())],
        Detect::Forecast(l) => vec![Leaf::Forecast(l.clone())],
        Detect::Outlier(l) => vec![Leaf::Outlier(l.clone())],
        Detect::Composite { .. } => Vec::new(),
    }
}

/// `monitor_conditions.reads_per_minute_points`: whether the detect has an anomaly.
pub fn reads_per_minute_points(doc: &Monitor) -> bool {
    match &doc.detect {
        Detect::Compound(c) => c.conditions.iter().any(|l| matches!(l, Leaf::Anomaly(_))),
        Detect::Anomaly(_) => true,
        _ => false,
    }
}

/// `monitor_conditions.condition_check_time`: the start of `at`'s minute when the detect has an
/// anomaly (its points are whole minutes), else `at`.
pub fn condition_check_time(doc: &Monitor, at: Timestamp) -> Timestamp {
    if !reads_per_minute_points(doc) {
        return at;
    }
    Timestamp::from_unix_micros(at.unix_micros() - at.unix_micros().rem_euclid(60_000_000))
        .unwrap_or(at)
}

/// `monitor_conditions.is_each_new_row`: whether a stored source emits each new row.
pub fn is_each_new_row(source_config: &Json) -> bool {
    source_config.get("condition").and_then(|c| c.get("mode"))
        == Some(&Json::Str("each_new_row".into()))
}

/// `monitor_conditions.check_each_new_row`: an each-new-row monitor alerts on every batch, so its
/// detect is `> 0` or `>= 1`.
pub fn check_each_new_row(doc: &Monitor) -> Result<(), ConditionSourceError> {
    if doc.mode != "each_new_row" {
        return Ok(());
    }
    let every_batch = matches!(&doc.detect, Detect::Threshold(t)
        if (t.op == Comparator::Gt && t.value == 0.0) || (t.op == Comparator::Ge && t.value == 1.0));
    if every_batch {
        return Ok(());
    }
    Err(source_error(
        "detect",
        "each_new_row alerts on every batch of new rows, so its detect must be count() > 0",
        "use {\"kind\": \"threshold\", \"on\": \"<query>\", \"op\": \">\", \"value\": 0}; a higher threshold would consume smaller \
batches without alerting",
    ))
}

/// `monitor_conditions._refuse_several_anomalies`: one anomaly leaf per monitor.
pub fn refuse_several_anomalies(doc: &Monitor) -> Result<(), ConditionSourceError> {
    if leaves(doc)
        .iter()
        .filter(|l| matches!(l, Leaf::Anomaly(_)))
        .count()
        > 1
    {
        return Err(source_error(
            "detect",
            "more than one anomaly leaf isn't supported yet",
            "keep one anomaly leaf, or split the monitor into one monitor per anomaly",
        ));
    }
    Ok(())
}

// --------------------------------------------------------------------------- the monitor layer's helpers

/// `monitor_entity.SOURCE_TYPE_CONDITION` and `SOURCE_TYPE_TEMPLATE`.
pub const SOURCE_TYPE_CONDITION: &str = "condition";
pub const SOURCE_TYPE_TEMPLATE: &str = "template";

/// `MonitorEvaluationService.can_evaluate_as_of`: whether a check of a monitor can evaluate a past
/// time. A condition can, and so can every template (it runs its preset's
/// condition); any other source can be checked only now. It depends on the monitor's
/// `source_type` alone, not on its document.
pub fn can_evaluate_as_of(source_type: &str) -> bool {
    source_type == SOURCE_TYPE_CONDITION || source_type == SOURCE_TYPE_TEMPLATE
}

/// `monitor_conditions.condition_value_unit`: the unit of what a single-leaf detect compares (a
/// formula's declared `unit`; `ms` for a query that reduces span `duration`), else None.
pub fn condition_value_unit(
    doc: &Monitor,
    parser: &dyn crate::parser::Parser,
) -> Result<Option<String>, crate::errors::Fail> {
    use crate::contract::Detect;
    let on = match &doc.detect {
        Detect::Compound(_) | Detect::Composite { .. } => return Ok(None),
        Detect::Threshold(l) => &l.on,
        Detect::Anomaly(l) => &l.on,
        Detect::Forecast(l) => &l.on,
        Detect::Outlier(l) => &l.on,
    };
    if let Some(f) = doc.formulas.iter().find(|f| f.name == *on) {
        return Ok(Some(f.unit.clone()));
    }
    if !doc.queries.iter().any(|q| q.name == *on) {
        return Ok(None);
    }
    let unit = crate::units::output_unit(doc, on, &[], parser)?;
    Ok((unit.as_deref() == Some("ms")).then(|| "ms".to_string()))
}

/// `monitor_conditions`: the read that says whether each new row may read `IngestedAt` (revision
/// 019's status view), which the caller runs as the monitor reader before an each-new-row check, in
/// `scope`'s database.
pub fn ingested_at_status_sql(scope: &crate::scope::ReadScope) -> String {
    format!(
        "SELECT ready, parts_without_column, parts_visible FROM {}",
        scope.table("logs_ingested_at_status")
    )
}
/// How long a "not ready" answer stands before the caller reads the status again; a "ready" answer
/// stands for the life of the process.
pub const INGESTED_AT_RECHECK_SECONDS: f64 = 60.0;
/// `monitor_conditions.EACH_NEW_ROW_HOLD_PREFIX`.
pub const EACH_NEW_ROW_HOLD_PREFIX: &str = "Each new row waits for the logs' IngestedAt column";

/// `INGESTED_AT_NOT_READY.format(why=why)`: the check's hold text.
pub fn ingested_at_not_ready(why: &str) -> String {
    format!("{EACH_NEW_ROW_HOLD_PREFIX}: {why}. The check holds its cursor and runs once revision 019's background mutation (MATERIALIZE COLUMN IngestedAt on otel_logs) has finished.")
}

/// `_read_ingested_at_status` after the read answered: None when each new row may read
/// `IngestedAt`, else the hold text. The status view is in `scope`'s database: an answer it can't
/// read names that view.
pub fn ingested_at_from_rows_in(
    scope: &crate::scope::ReadScope,
    rows: &[crate::value::Row],
) -> Option<String> {
    let Some(status) = rows.first() else {
        return Some(ingested_at_read_failed_in(scope, "list index out of range"));
    };
    let int = |name: &str| -> Result<i128, String> {
        status
            .get(name)
            .ok_or_else(|| format!("'{name}'"))?
            .py_int()
            .map_err(|e| e.0)
    };
    let read = (|| -> Result<(bool, i128, i128), String> {
        Ok((
            int("ready")? != 0,
            int("parts_without_column")?,
            int("parts_visible")?,
        ))
    })();
    let (ready, without, visible) = match read {
        Ok(v) => v,
        Err(e) => return Some(ingested_at_read_failed_in(scope, &e)),
    };
    if ready && visible > 0 {
        return None;
    }
    let why = if visible == 0 {
        "no otel_logs part is visible to the status view yet (an empty table, or its definer lacks SELECT on otel_logs)".to_string()
    } else {
        format!("{without} of {visible} otel_logs parts don't have it on disk yet")
    };
    Some(ingested_at_not_ready(&why))
}

/// The hold text when the status read failed with `error` (Python's `str(exc)`; a capacity refusal
/// is the caller's to raise instead, uncached), for the status view in `scope`'s database.
pub fn ingested_at_read_failed_in(scope: &crate::scope::ReadScope, error: &str) -> String {
    let short: String = error.chars().take(200).collect();
    ingested_at_not_ready(&format!(
        "its status view, {}, can't be read (revision 019 creates it, with its definer's SELECT on system.parts and system.parts_columns; code 60 means it doesn't exist, 497 a missing grant: {short})",
        scope.table("logs_ingested_at_status")
    ))
}

/// Python 3.12's `re.escape`.
fn re_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `poll_progress.polled_pattern` for the metric names the poll writes: the PostgreSQL regular
/// expression the poll hold matches a monitor's stored definition (as text) against.
pub fn polled_pattern(names: &[String]) -> String {
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return "$^".into();
    }
    let escaped: Vec<String> = sorted.iter().map(|n| re_escape(n)).collect();
    format!("[\"']({})\\\\?[\"']", escaped.join("|"))
}

/// Whether a stored definition's text names one of `names` as [`polled_pattern`] matches it: the
/// name between quotes (single or double), the closing quote perhaps escaped by a backslash.
pub fn definition_names_metric(definition_text: &str, names: &[String]) -> bool {
    let is_quote = |c: Option<char>| matches!(c, Some('"') | Some('\''));
    names.iter().filter(|n| !n.is_empty()).any(|name| {
        definition_text.char_indices().any(|(i, c)| {
            if c != '"' && c != '\'' {
                return false;
            }
            let rest = definition_text.get(i + 1..).unwrap_or("");
            let Some(after) = rest.strip_prefix(name.as_str()) else {
                return false;
            };
            let after = after.strip_prefix('\\').unwrap_or(after);
            is_quote(after.chars().next())
        })
    })
}
