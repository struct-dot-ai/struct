//! Anomaly monitor band training helpers: which anomaly a
//! document detects, its version key, scheduling (`stagger_hour`, `training_due`, `history_start`),
//! group counting (`count_document`, `busiest_groups`), and exclusion windows (`excluded_windows`,
//! `drop_excluded`).

use std::collections::HashSet;

use crate::json::{object, Json};
use crate::omap::OMap;
use crate::pyfmt::{parse_float, py_sum};
use crate::time::{Timestamp, TimestampOverflow};
use crate::value::RowValue;

const MICROS_PER_SECOND: i64 = 1_000_000;

/// `band_training.HISTORY_DAYS`: days of history a training run reads.
pub const HISTORY_DAYS: i64 = 30;
/// `band_training.MAX_GROUPS`: at most this many busiest groups are trained per monitor.
pub const MAX_GROUPS: usize = 64;
/// `band_training.DEPLOY_BEFORE`: minutes before a deployment excluded from training (5 minutes).
pub const DEPLOY_BEFORE_SECONDS: i64 = 5 * 60;
/// `band_training.DEPLOY_AFTER`: minutes after a deployment excluded from training (30 minutes).
pub const DEPLOY_AFTER_SECONDS: i64 = 30 * 60;
/// `band_training.DAILY_AFTER`: retrain in the monitor's own stagger hour once bands are 23 hours old.
pub const DAILY_AFTER_SECONDS: i64 = 23 * 3600;
/// `band_training.DAILY_LATEST`: retrain regardless of hour once bands are 25 hours old.
pub const DAILY_LATEST_SECONDS: i64 = 25 * 3600;
/// `band_training.DEFAULT_VERSION`: fallback document version for `count_document`.
pub const DEFAULT_VERSION: &str = "struct-condition/1";

/// `band_training.AnomalyTarget`: the one anomaly leaf a document detects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnomalyTarget {
    pub on: String,
    pub direction: String,
}

/// `band_training.TrainedState`: the version and timestamp of a monitor's last completed training.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrainedState {
    pub version: String,
    pub trained_at: Timestamp,
}

/// `band_training.BandRow`: one fitted band row ready to persist into `monitor_anomaly_bands`.
#[derive(Clone, Debug, PartialEq)]
pub struct BandRow {
    pub group_key: String,
    pub slot: i64,
    pub center: f64,
    pub spread: f64,
    /// `"seasonal"` or `"recent"`.
    pub model: &'static str,
    pub samples: i64,
}

/// `band_training.TrainingOutcome`: summary counts of one monitor's training run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrainingOutcome {
    pub groups: usize,
    pub bands: usize,
    pub points: usize,
    /// Minutes dropped because they fell inside deploy or incident windows.
    pub dropped_points: usize,
    /// Groups past the [`MAX_GROUPS`] busiest.
    pub dropped_groups: usize,
}

/// What Python raises reading a stored document of a shape `anomaly_target` can't read: the
/// exception's class and `str()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raised {
    pub class: &'static str,
    pub text: String,
}

/// `band_training.anomaly_target`: the anomaly a monitor document detects, or None when it has
/// none or several. Err where Python raises: a document or a `detect` that isn't an object
/// (`.get` of it), and `conditions` that can't be iterated.
pub fn anomaly_target(document: &Json) -> Result<Option<AnomalyTarget>, Raised> {
    let no_get = |v: &Json| Raised {
        class: "AttributeError",
        text: format!("'{}' object has no attribute 'get'", v.py_type()),
    };
    if !matches!(document, Json::Object(_)) {
        return Err(no_get(document));
    }
    // document.get("detect") or {}
    let empty = Json::Object(Vec::new());
    let detect = document
        .get("detect")
        .filter(|d| d.truthy())
        .unwrap_or(&empty);
    if !matches!(detect, Json::Object(_)) {
        return Err(no_get(detect));
    }
    let leaves: Vec<&Json> = match detect.get("kind") {
        Some(Json::Str(k)) if k == "anomaly" => vec![detect],
        // detect.get("conditions") or []: text iterates as characters and an object as its keys,
        // neither of them a mapping; a number or true can't be iterated.
        Some(Json::Str(k)) if k == "all" || k == "any" => {
            match detect.get("conditions").filter(|c| c.truthy()) {
                None | Some(Json::Str(_) | Json::Object(_)) => Vec::new(),
                Some(Json::Array(items)) => items
                    .iter()
                    .filter(|c| {
                        matches!(c, Json::Object(_))
                            && c.get("kind") == Some(&Json::Str("anomaly".into()))
                    })
                    .collect(),
                Some(other) => {
                    return Err(Raised {
                        class: "TypeError",
                        text: format!("'{}' object is not iterable", other.py_type()),
                    })
                }
            }
        }
        _ => return Ok(None),
    };
    let [leaf] = leaves.as_slice() else {
        return Ok(None);
    };
    let Some(Json::Str(on)) = leaf.get("on") else {
        return Ok(None);
    };
    Ok(Some(AnomalyTarget {
        on: on.clone(),
        direction: leaf
            .get("direction")
            .map_or_else(|| "both".to_string(), Json::py_str),
    }))
}

/// `band_training.band_version`: the first 16 hex characters of the SHA-256 of the document without
/// its top-level `presentation`, as Python's `json.dumps(sort_keys=True, separators=(",", ":"))`
/// writes it (non-ASCII escaped). Any edit but the presentation retrains the bands.
pub fn band_version(document: &Json) -> String {
    let measured = match document {
        Json::Object(items) => Json::Object(
            items
                .iter()
                .filter(|(k, _)| k != "presentation")
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    };
    let canonical = measured.python_dumps_sorted();
    let digest = crate::sha256::hex_digest(canonical.as_bytes());
    digest.get(..16).unwrap_or(&digest).to_string()
}

/// `band_training.stagger_hour`: the UTC hour of the day (`0..24`) a monitor retrains in, spread
/// by the big-endian first 4 bytes of `SHA-256(monitor_id.encode())` modulo 24.
pub fn stagger_hour(monitor_id: &str) -> i64 {
    let [first, ..] = crate::sha256::digest_words(monitor_id.as_bytes());
    i64::from(first % 24)
}

/// `band_training.training_due`: why `monitor_id` trains now (`"new"`, `"edited"`, `"daily"`), or `None`.
pub fn training_due(
    monitor_id: &str,
    version: &str,
    state: Option<&TrainedState>,
    now: Timestamp,
) -> Option<&'static str> {
    let Some(state) = state else {
        return Some("new");
    };
    if state.version != version {
        return Some("edited");
    }
    let age_micros = i128::from(now.unix_micros()) - i128::from(state.trained_at.unix_micros());
    let latest_micros = i128::from(DAILY_LATEST_SECONDS) * i128::from(MICROS_PER_SECOND);
    let after_micros = i128::from(DAILY_AFTER_SECONDS) * i128::from(MICROS_PER_SECOND);
    let (_, _, _, hour, _, _, _) = now.civil();
    if age_micros >= latest_micros
        || (age_micros >= after_micros && i64::from(hour) == stagger_hour(monitor_id))
    {
        return Some("daily");
    }
    None
}

/// `band_training.history_start`: the first minute a training run reads (`HISTORY_DAYS` before
/// `now`'s minute, in UTC). Returns [`TimestampOverflow`] if that minute underflows year 1,
/// matching Python's `OverflowError`.
pub fn history_start(now: Timestamp) -> Result<Timestamp, TimestampOverflow> {
    let minute = now.unix_micros() - now.unix_micros().rem_euclid(60 * MICROS_PER_SECOND);
    Timestamp::from_unix_micros(minute)
        .and_then(|t| t.minus_seconds(HISTORY_DAYS * 86_400))
        .ok_or(TimestampOverflow)
}

/// `band_training._iso`: UTC ISO-8601 timestamp ending with `Z`, including `.ffffff` only when
/// microseconds are nonzero.
fn iso_z(at: Timestamp) -> String {
    at.isoformat().replace("+00:00", "Z")
}

/// Python `re` `\w` predicate for `\b` word-boundary matching.
fn is_word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Exact equivalent of Python's `re.search(rf"\b{re.escape(needle)}\b", haystack)`.
fn has_word_match(haystack: &str, needle: &str) -> bool {
    let h: Vec<char> = haystack.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    if n.is_empty() {
        return h.iter().any(|c| is_word_char(*c));
    }
    if n.len() > h.len() {
        return false;
    }
    let first_word = n.first().is_some_and(|c| is_word_char(*c));
    let last_word = n.last().is_some_and(|c| is_word_char(*c));
    for start in 0..=(h.len() - n.len()) {
        let end = start + n.len();
        if h.get(start..end) != Some(n.as_slice()) {
            continue;
        }
        let before_word = start
            .checked_sub(1)
            .and_then(|i| h.get(i))
            .is_some_and(|c| is_word_char(*c));
        let after_word = h.get(end).is_some_and(|c| is_word_char(*c));
        if before_word != first_word && last_word != after_word {
            return true;
        }
    }
    false
}

/// `band_training._counted`: `query` counting its rows per group, with its `name`, `signal`,
/// `filter` and `groupBy`.
fn counted_query(query: &Json) -> Json {
    let mut keep: Vec<(String, Json)> = query
        .as_object()
        .unwrap_or(&[])
        .iter()
        .filter(|(k, _)| matches!(k.as_str(), "name" | "signal" | "filter" | "groupBy"))
        .cloned()
        .collect();
    if query.get("signal") == Some(&Json::Str("metrics".into())) {
        let metric_name = query
            .get("metric")
            .and_then(|m| m.get("metric"))
            .cloned()
            .unwrap_or(Json::Null);
        keep.push((
            "metric".to_string(),
            object(vec![
                ("metric", metric_name),
                ("time", Json::Str("count".into())),
                ("space", Json::Str("sum".into())),
            ]),
        ));
    } else {
        keep.push(("aggregation".to_string(), Json::Str("count()".into())));
    }
    Json::Object(keep)
}

/// `band_training.count_document`: a query document counting each group's rows over `[start, end)`,
/// in the grouped queries `target.on` reads directly (helper queries such as `IN query('Q')`
/// targets come along unchanged without `window`), as a table; `None` when `on` is ungrouped.
pub fn count_document(
    document: &Json,
    target: &AnomalyTarget,
    start: Timestamp,
    end: Timestamp,
) -> Option<Json> {
    let queries: Vec<&Json> = document
        .get("queries")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|q| matches!(q, Json::Object(_)))
                .collect()
        })
        .unwrap_or_default();
    let name_of = |obj: &Json| -> String {
        obj.get("name")
            .map_or_else(|| "None".to_string(), Json::py_str)
    };
    let mut by_name: OMap<String, &Json> = OMap::new();
    for q in &queries {
        by_name.insert(name_of(q), *q);
    }
    let mut formulas: OMap<String, String> = OMap::new();
    if let Some(items) = document.get("formulas").and_then(Json::as_array) {
        for f in items {
            if matches!(f, Json::Object(_)) {
                let expr = match f.get("expression") {
                    Some(v) if v.truthy() => v.py_str(),
                    _ => String::new(),
                };
                formulas.insert(name_of(f), expr);
            }
        }
    }
    let mut direct: Vec<String> = Vec::new();
    let mut todo: Vec<String> = vec![target.on.clone()];
    let mut seen: HashSet<String> = HashSet::new();
    let candidate_names: Vec<String> = by_name.keys().chain(formulas.keys()).cloned().collect();
    while let Some(name) = todo.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if by_name.contains_key(&name) {
            direct.push(name);
        } else if let Some(expr) = formulas.get(&name) {
            for candidate in &candidate_names {
                if has_word_match(expr, candidate) {
                    todo.push(candidate.clone());
                }
            }
        }
    }
    let counted: Vec<String> = queries
        .iter()
        .filter_map(|q| {
            let name = name_of(q);
            let grouped = q.get("groupBy").is_some_and(Json::truthy);
            (direct.contains(&name) && grouped).then_some(name)
        })
        .collect();
    if counted.is_empty() {
        return None;
    }
    let out_queries: Vec<Json> = queries
        .iter()
        .map(|q| {
            let name = name_of(q);
            if counted.contains(&name) {
                counted_query(q)
            } else {
                Json::Object(
                    q.as_object()
                        .unwrap_or(&[])
                        .iter()
                        .filter(|(k, _)| k != "window")
                        .cloned()
                        .collect(),
                )
            }
        })
        .collect();
    let version = document
        .get("version")
        .cloned()
        .unwrap_or_else(|| Json::Str(DEFAULT_VERSION.into()));
    Some(object(vec![
        ("version", version),
        ("kind", Json::Str("query".into())),
        ("queries", Json::Array(out_queries)),
        ("traceOperators", Json::Array(Vec::new())),
        ("formulas", Json::Array(Vec::new())),
        (
            "range",
            object(vec![
                ("start", Json::Str(iso_z(start))),
                ("end", Json::Str(iso_z(end))),
            ]),
        ),
        ("result", Json::Str("table".into())),
        (
            "output",
            Json::Array(counted.into_iter().map(Json::Str).collect()),
        ),
    ]))
}

fn rank_busiest(totals: OMap<String, f64>, limit: usize) -> (Vec<String>, usize) {
    let mut ranked: Vec<(String, f64)> = totals.into_vec();
    ranked.sort_by(|a, b| {
        (-a.1)
            .partial_cmp(&(-b.1))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let total = ranked.len();
    let kept = ranked.into_iter().take(limit).map(|(g, _)| g).collect();
    (kept, total)
}

fn json_float(value: &Json) -> Option<f64> {
    match value {
        Json::Null => None,
        Json::Float(f) => Some(*f),
        Json::Int(i) => Some(*i as f64),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Json::Str(s) => parse_float(s),
        Json::Array(_) | Json::Object(_) => None,
    }
}

/// `band_training.busiest_groups`: the `limit` groups with the most rows (the count table's values
/// summed; ties by group key) and how many groups there were.
pub fn busiest_groups(rows: &[Json], limit: usize) -> (Vec<String>, usize) {
    let mut totals: OMap<String, f64> = OMap::new();
    for row in rows {
        let group = row
            .get("group")
            .filter(|g| g.truthy())
            .map_or_else(String::new, Json::py_str);
        let row_sum = match row.get("values").and_then(Json::as_object) {
            Some(items) => py_sum(items.iter().filter_map(|(_, v)| json_float(v))),
            None => 0.0,
        };
        let current = totals.get(&group).copied().unwrap_or(0.0);
        totals.insert(group, current + row_sum);
    }
    rank_busiest(totals, limit)
}

/// [`busiest_groups`] reading directly from a [`crate::results::QueryRun`] `"table"` result
/// (`RowValue::Map` containing `"rows"`).
pub fn busiest_groups_from_table(table: &RowValue, limit: usize) -> (Vec<String>, usize) {
    let mut totals: OMap<String, f64> = OMap::new();
    let rows = match table {
        RowValue::Map(items) => {
            items
                .iter()
                .find(|(k, _)| k == "rows")
                .and_then(|(_, v)| match v {
                    RowValue::Array(rows) => Some(rows.as_slice()),
                    _ => None,
                })
        }
        _ => None,
    };
    for row in rows.unwrap_or(&[]) {
        let RowValue::Map(fields) = row else {
            continue;
        };
        let group = fields
            .iter()
            .find(|(k, _)| k == "group")
            .map(|(_, v)| v)
            .filter(|v| v.truthy())
            .and_then(|v| v.py_str().ok())
            .unwrap_or_default();
        let row_sum = match fields.iter().find(|(k, _)| k == "values").map(|(_, v)| v) {
            Some(RowValue::Map(vals)) => py_sum(vals.iter().filter_map(|(_, v)| match v {
                RowValue::Null => None,
                other => other.py_float().ok(),
            })),
            _ => 0.0,
        };
        let current = totals.get(&group).copied().unwrap_or(0.0);
        totals.insert(group, current + row_sum);
    }
    rank_busiest(totals, limit)
}

/// `band_training.drop_excluded`: each group's points without the minutes inside `windows`
/// (`start <= at < end`), and how many points were dropped.
pub fn drop_excluded(
    points: &OMap<String, Vec<(Timestamp, f64)>>,
    windows: &[(Timestamp, Timestamp)],
) -> (OMap<String, Vec<(Timestamp, f64)>>, usize) {
    let mut kept: OMap<String, Vec<(Timestamp, f64)>> = OMap::new();
    let mut dropped = 0usize;
    for (group, series) in points.iter() {
        let mut values = Vec::with_capacity(series.len());
        for &(at, value) in series {
            if windows.iter().any(|&(start, end)| start <= at && at < end) {
                dropped += 1;
            } else {
                values.push((at, value));
            }
        }
        kept.insert(group.clone(), values);
    }
    (kept, dropped)
}

/// `band_training.excluded_windows`: `[start, end)` windows whose minutes training leaves out:
/// `[at - DEPLOY_BEFORE, at + DEPLOY_AFTER)` around each deployment, and `[start, end or now)` for
/// each incident, sorted lexicographically. Returns [`TimestampOverflow`] if any deployment window
/// leaves Python `datetime`'s representable range (years 1 to 9999), matching Python's
/// `OverflowError`.
pub fn excluded_windows(
    deployed_at: &[Timestamp],
    incidents: &[(Timestamp, Option<Timestamp>)],
    now: Timestamp,
) -> Result<Vec<(Timestamp, Timestamp)>, TimestampOverflow> {
    let mut windows = Vec::with_capacity(deployed_at.len() + incidents.len());
    for &at in deployed_at {
        let start = at
            .minus_seconds(DEPLOY_BEFORE_SECONDS)
            .ok_or(TimestampOverflow)?;
        let end = at
            .plus_micros(DEPLOY_AFTER_SECONDS * MICROS_PER_SECOND)
            .ok_or(TimestampOverflow)?;
        windows.push((start, end));
    }
    for &(start, end) in incidents {
        windows.push((start, end.unwrap_or(now)));
    }
    windows.sort();
    Ok(windows)
}
