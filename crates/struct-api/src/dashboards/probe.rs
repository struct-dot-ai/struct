use std::collections::{HashMap, HashSet};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::stream::{self, StreamExt};
use struct_ql::compile::runner::PlannedRead;
use struct_ql::contract::Duration as QueryDuration;
use struct_ql::dashboards::variables::{BindError, DefaultForm, Scalar, Selection, SelectionValue};
use struct_ql::json::Json;
use struct_ql::limits::{BudgetLimit, DASHBOARD_READ_BUDGET, DASHBOARD_SERIES_BUCKETS};
use struct_ql::model_errors::Loc;
use struct_ql::parse::formula_refs;
use struct_ql::pyfmt::{format_g, strip};
use struct_ql::results::{QueryEnd, QueryOptions, QueryOutcome, WidenedStep};
use struct_ql::rollups::RAW;
use struct_ql::scope::ReadScope;
use struct_ql::{ParseFailure, ReadSummary, RowValue, TextParser, Timestamp};
use tokio::time::Instant;

use super::check::{
    narrative_queries, output_sub_query, query_duration, resolved_outputs, Checked,
};
use super::model::{Issue, PanelRead, PanelResult};
use super::text::grouped;
use crate::store::telemetry::names::NameChecker;

pub struct ProbeRead {
    pub outcome: QueryOutcome,
    pub summary: Option<ReadSummary>,
    pub stop: Option<BudgetLimit>,
}

#[async_trait]
pub trait PanelReader: Send + Sync {
    fn scope(&self) -> &ReadScope;

    /// The names the save check looks the dashboard's names up in, in this reader's scope; a
    /// reader without them checks no names.
    fn names(&self) -> Option<&NameChecker> {
        None
    }

    async fn read(
        &self,
        document: &Json,
        now: DateTime<Utc>,
        options: QueryOptions,
        deadline: Instant,
    ) -> ProbeRead;
}

/// What a save's panel run found: each panel's result, the warnings it adds, and the problems that
/// refuse the save.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct ProbeOutcome {
    pub panels: Vec<PanelResult>,
    pub warnings: Vec<Issue>,
    /// How many of the first `warnings` are the raw-read warnings, which come before the SLO
    /// lookup's.
    pub raw: usize,
    pub refusals: Vec<Issue>,
    /// The refusals are a grouped stat's, whose answer carries the static check's warnings only.
    pub grouped: bool,
}

/// How long a save's check may read.
pub const CHECK_DEADLINE: Duration = Duration::from_secs(30);
/// Reads a check runs at once, as the viewer does (`READS_AT_ONCE`).
pub const READS_AT_ONCE: usize = 4;
/// A panel whose slowest read that finished took longer than this, by ClickHouse's time, saves
/// with a warning.
pub const SLOW_PANEL_SECONDS: f64 = 3.0;
const ERROR_CHARS: usize = 500;
const TRACE_PICKED: &str = "Struct picks the trace when the panel is viewed.";
const NOT_CHECKED: &str = "Not checked: the save check's deadline passed before this panel's \
                           query finished. A slow panel doesn't stop a save.";
const COULD_NOT_RUN: &str = "Struct couldn't run this query. Try again.";
/// The most groups a stat shows.
const GROUPED_STAT_MAX_GROUPS: usize = 6;
const BLANK_LABEL: &str = "Select a label field that returns nonempty text on every event row.";
const MISSING_END: &str =
    "Return the selected end field on every event row, even when it has no value.";
const BAD_DURATION: &str = "Return a finite, nonnegative span duration in milliseconds.";
const EARLY_END: &str = "Return an event end that is at or after its timestamp.";
const BAD_END: &str =
    "Return an RFC 3339 timestamp for the event end, or leave it empty for a point marker.";

pub fn panel_queries(panel: &Json, queries: Option<&Json>) -> Vec<String> {
    let defined = |id: &str| queries.and_then(|q| q.get(id)).is_some();
    let kind = panel.get("type").and_then(Json::as_str).unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    let mut add = |id: Option<&str>| {
        if let Some(id) = id {
            if defined(id) && !out.iter().any(|known| known == id) {
                out.push(id.to_owned());
            }
        }
    };
    let items = |key: &str| panel.get(key).and_then(Json::as_array).unwrap_or_default();
    match kind {
        "status" | "slo" => {}
        "stat" => {
            add(panel.get("query").and_then(Json::as_str));
            add(panel.get("trend").and_then(Json::as_str));
        }
        "chart" => {
            for layer in items("layers") {
                add(layer.get("query").and_then(Json::as_str));
            }
        }
        "histogram" => {
            add(panel.get("query").and_then(Json::as_str));
            for marker in items("markers") {
                add(marker.get("query").and_then(Json::as_str));
            }
        }
        "narrative" => {
            let markdown = panel.get("markdown").and_then(Json::as_str).unwrap_or("");
            let mut tokens: Vec<String> = narrative_queries(markdown)
                .filter(|id| defined(id))
                .map(str::to_owned)
                .collect();
            tokens.sort();
            tokens.dedup();
            out = tokens;
        }
        _ => add(panel.get("query").and_then(Json::as_str)),
    }
    out
}

/// What a panel that reads no query says.
fn reads_no_query(panel: &Json) -> &'static str {
    match panel.get("type").and_then(Json::as_str) {
        Some("status") => "The panel reads Struct's monitors.",
        Some("slo") => "The panel reads Struct's SLOs.",
        _ => "The panel reads no query.",
    }
}

#[derive(Debug, Clone, Default)]
struct Read {
    source: Option<&'static str>,
    reasons: Vec<String>,
    rows: Option<u64>,
    seconds: Option<f64>,
    stopped: Option<BudgetLimit>,
    widened: Option<Box<WidenedStep>>,
}

fn read_of(planned: &[PlannedRead], check: &ProbeRead) -> Read {
    let raw: Vec<bool> = planned.iter().map(|read| read.plan.source == RAW).collect();
    let source = if raw.is_empty() {
        None
    } else if raw.iter().all(|r| *r) {
        Some("raw")
    } else if !raw.iter().any(|r| *r) {
        Some("rollup")
    } else {
        Some("mixed")
    };
    let mut reasons: Vec<String> = Vec::new();
    for read in planned.iter().filter(|read| read.plan.source == RAW) {
        if let Some(reason) = &read.plan.reason {
            if !reason.is_empty() && !reasons.contains(reason) {
                reasons.push(reason.clone());
            }
        }
    }

    Read {
        source,
        reasons,
        rows: check.summary.map(|s| s.read_rows),
        seconds: check.summary.map(|s| s.elapsed_ns as f64 / 1e9),
        stopped: None,
        widened: check.outcome.widened.clone(),
    }
}

#[derive(Debug, Clone)]
struct Outcome {
    status: &'static str,
    message: Option<String>,
    read: Option<Read>,
    marker_problem: Option<&'static str>,
    groups: Option<usize>,
}

impl Outcome {
    fn new(status: &'static str, message: impl Into<String>, read: Option<Read>) -> Outcome {
        Outcome {
            status,
            message: Some(message.into()),
            read,
            marker_problem: None,
            groups: None,
        }
    }
}

fn not_checked(read: Option<Read>) -> Outcome {
    Outcome::new("timed_out", NOT_CHECKED, read)
}

fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn rows_stopped() -> String {
    format!(
        "The panel's read stopped at the dashboard read limit of {} rows read in one statement.",
        grouped(DASHBOARD_READ_BUDGET.statement_rows as usize)
    )
}

fn time_stopped() -> String {
    format!(
        "The panel's read stopped at the dashboard read time limit ({} s per statement, {} s in \
         all), where the dashboard stops it too. Narrow its window or filter, or let a rollup serve \
         it. A slow panel doesn't stop a save.",
        format_g(DASHBOARD_READ_BUDGET.statement_seconds),
        format_g(DASHBOARD_READ_BUDGET.call_seconds)
    )
}

fn outcome_of(check: ProbeRead, event: bool) -> Outcome {
    let mut read = read_of(&check.outcome.planned, &check);
    let failure = match check.outcome.end {
        QueryEnd::Result { value, .. } => {
            return if event {
                if has_rows(&value) {
                    Outcome {
                        status: "has_data",
                        message: None,
                        read: Some(read),
                        marker_problem: None,
                        groups: None,
                    }
                } else {
                    Outcome::new(
                        "empty",
                        "No telemetry matched over the query's time range.",
                        Some(read),
                    )
                }
            } else if has_data(&value) {
                Outcome {
                    status: "has_data",
                    message: None,
                    read: Some(read),
                    marker_problem: None,
                    groups: None,
                }
            } else {
                Outcome::new(
                    "empty",
                    "No telemetry matched over the dashboard's time range.",
                    Some(read),
                )
            };
        }
        QueryEnd::Raised(error) => first_chars(&error.to_string(), ERROR_CHARS),
        QueryEnd::Failed(text) => format!("The query failed: {}", first_chars(&text, ERROR_CHARS)),
    };
    match check.stop {
        Some(BudgetLimit::Rows) => {
            read.stopped = Some(BudgetLimit::Rows);
            Outcome::new("error", rows_stopped(), Some(read))
        }
        Some(BudgetLimit::Time) => {
            read.stopped = Some(BudgetLimit::Time);
            Outcome::new("timed_out", time_stopped(), Some(read))
        }
        None => Outcome::new("error", failure, Some(read)),
    }
}

fn entry<'v>(value: &'v RowValue, key: &str) -> Option<&'v RowValue> {
    match value {
        RowValue::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn items(value: Option<&RowValue>) -> &[RowValue] {
    match value {
        Some(RowValue::Array(items)) => items,
        _ => &[],
    }
}

fn truthy(value: &RowValue) -> bool {
    match value {
        RowValue::Null => false,
        RowValue::Bool(b) => *b,
        RowValue::Int(i) => *i != 0,
        RowValue::Float(f) => *f != 0.0,
        RowValue::Str(s) | RowValue::Decimal(s) => !s.is_empty(),
        RowValue::Bytes(b) => !b.is_empty(),
        RowValue::Array(items) => !items.is_empty(),
        RowValue::Map(entries) => !entries.is_empty(),
        RowValue::DateTime(_) => true,
    }
}

fn any_value(values: Option<&RowValue>) -> bool {
    match values {
        Some(RowValue::Map(entries)) => entries.iter().any(|(_, v)| *v != RowValue::Null),
        _ => false,
    }
}

fn has_data(result: &RowValue) -> bool {
    if let Some(rows) = entry(result, "rows") {
        return items(Some(rows))
            .iter()
            .any(|row| entry(row, "fields").is_some() || any_value(entry(row, "values")));
    }
    if let Some(points) = entry(result, "points") {
        return items(Some(points))
            .iter()
            .any(|point| any_value(entry(point, "values")));
    }
    if let Some(buckets) = entry(result, "buckets") {
        return items(Some(buckets))
            .iter()
            .any(|bucket| entry(bucket, "count").is_some_and(truthy));
    }
    if let Some(RowValue::Map(fields)) = entry(result, "fields") {
        return fields.iter().any(|(_, values)| truthy(values));
    }
    if let Some(spans) = entry(result, "spans") {
        return truthy(spans);
    }
    false
}

/// An event query's result has rows.
fn has_rows(result: &RowValue) -> bool {
    !items(entry(result, "rows")).is_empty()
}

fn blank_label(result: &RowValue, label: &str) -> bool {
    let Some(RowValue::Array(rows)) = entry(result, "rows") else {
        return false;
    };
    for row in rows {
        let Some(fields @ RowValue::Map(_)) = entry(row, "fields") else {
            return false;
        };
        match entry(fields, "timestamp") {
            Some(RowValue::Str(stamp)) if rfc3339(stamp).is_some() => {}
            _ => return false,
        }
        match entry(fields, label) {
            Some(RowValue::Str(text)) if !strip(text).is_empty() => {}
            _ => return true,
        }
    }
    false
}

fn rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let number = |from: usize, len: usize| -> Option<u32> {
        let part = bytes.get(from..from + len)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            part.iter()
                .fold(0, |n, digit| n * 10 + u32::from(digit - b'0'))
        })
    };
    let at = |index: usize, allowed: &[u8]| bytes.get(index).is_some_and(|b| allowed.contains(b));
    if !(at(4, b"-") && at(7, b"-") && at(10, b"Tt") && at(13, b":") && at(16, b":")) {
        return None;
    }
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        number(0, 4),
        number(5, 2),
        number(8, 2),
        number(11, 2),
        number(14, 2),
        number(17, 2),
    ) else {
        return None;
    };
    let mut rest = &bytes[19..];
    let mut micro = 0;
    if let Some(fraction) = rest.strip_prefix(b".") {
        let digits = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let kept = digits.min(6);
        micro = number(20, kept)? * 10u32.pow((6 - kept) as u32);
        rest = &fraction[digits..];
    }
    let ahead = match *rest {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2]
            if matches!((h1, h2), (b'0' | b'1', b'0'..=b'9') | (b'2', b'0'..=b'3'))
                && matches!((m1, m2), (b'0'..=b'5', b'0'..=b'9')) =>
        {
            let minutes = number(bytes.len() - 5, 2)? * 60 + number(bytes.len() - 2, 2)?;
            i64::from(minutes) * if sign == b'-' { -1 } else { 1 }
        }
        _ => return None,
    };
    let local = Timestamp::from_civil(i64::from(year), month, day, hour, minute, second, micro)?;
    Some(local.unix_micros() - ahead * 60_000_000)
}

fn group_count(result: &RowValue) -> Option<usize> {
    let Some(RowValue::Array(rows)) = entry(result, "rows") else {
        return None;
    };
    let mut groups = HashSet::new();
    for row in rows {
        let RowValue::Str(group) = entry(row, "group")? else {
            return None;
        };
        groups.insert(group.as_str());
    }
    Some(groups.len())
}

struct Projection {
    label: String,
    end: Option<String>,
    end_is_duration: bool,
}

/// An event layer's [`Projection`] of `query`'s rows.
fn event_projection(query: &Json) -> Option<Projection> {
    let sub = output_sub_query(query)?;
    let selected: Vec<&str> = sub
        .get("select")?
        .as_array()?
        .iter()
        .filter_map(Json::as_str)
        .collect();
    let end = selected.get(2).map(|end| (*end).to_owned());
    let traces = sub.get("signal").and_then(Json::as_str) == Some("traces");
    Some(Projection {
        label: (*selected.get(1)?).to_owned(),
        end_is_duration: traces && end.as_deref() == Some("duration"),
        end,
    })
}

fn marker_problem(result: &RowValue, projection: &Projection) -> &'static str {
    for row in items(entry(result, "rows")) {
        let Some(fields) = entry(row, "fields") else {
            break;
        };
        match entry(fields, &projection.label) {
            Some(RowValue::Str(text)) if !strip(text).is_empty() => {}
            _ => break,
        }
        if let Some(problem) = end_problem(fields, projection) {
            return problem;
        }
    }
    BLANK_LABEL
}

fn end_problem(fields: &RowValue, projection: &Projection) -> Option<&'static str> {
    let Some(end) = entry(fields, projection.end.as_deref()?) else {
        return Some(MISSING_END);
    };
    match end {
        RowValue::Null => None,
        RowValue::Str(text) if text.is_empty() => None,
        _ if projection.end_is_duration => match end {
            RowValue::Int(ms) if *ms >= 0 => None,
            RowValue::Float(ms) if ms.is_finite() && *ms >= 0.0 => None,
            _ => Some(BAD_DURATION),
        },
        RowValue::Str(text) => {
            let Some(end) = rfc3339(text) else {
                return Some(BAD_END);
            };
            let start = match entry(fields, "timestamp") {
                Some(RowValue::Str(stamp)) => rfc3339(stamp),
                _ => None,
            };
            start.is_some_and(|start| end < start).then_some(EARLY_END)
        }
        _ => Some(BAD_END),
    }
}

pub(super) fn query_group_by(query: &Json) -> Option<Vec<String>> {
    let items = |key: &str| query.get(key).and_then(Json::as_array).unwrap_or_default();
    let named = |item: &Json| item.get("name").and_then(Json::as_str).map(str::to_owned);
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for item in items("queries").iter().chain(items("traceOperators")) {
        if let Some(name) = named(item) {
            groups.insert(name, items_of(item.get("groupBy")));
        }
    }
    let parser = TextParser::shared();
    for formula in items("formulas") {
        let expression = formula.get("expression").and_then(Json::as_str);
        let fields = match parser.formula(expression.unwrap_or_default()) {
            Ok(tree) => formula_refs(&tree)
                .iter()
                .find_map(|name| groups.get(name).filter(|fields| !fields.is_empty()))
                .cloned()
                .unwrap_or_default(),
            Err(ParseFailure::Syntax(_)) => Vec::new(),
            Err(ParseFailure::Unavailable) => return None,
        };
        if let Some(name) = named(formula) {
            groups.insert(name, fields);
        }
    }
    Some(
        resolved_outputs(query)
            .into_iter()
            .find_map(|output| groups.get(output).filter(|fields| !fields.is_empty()))
            .cloned()
            .unwrap_or_default(),
    )
}

/// The text items of a JSON list.
fn items_of(value: Option<&Json>) -> Vec<String> {
    value
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_str)
        .map(str::to_owned)
        .collect()
}
fn query_range(time: &Json) -> Json {
    if let Some(Json::Str(range)) = time.get("range") {
        return Json::Object(vec![("last".into(), Json::Str(query_duration(range)))]);
    }
    if let (Some(from), Some(to)) = (time.get("from"), time.get("to")) {
        return Json::Object(vec![
            ("start".into(), from.clone()),
            ("end".into(), to.clone()),
        ]);
    }
    time.clone()
}

/// The reads a window keys: `duration_seconds(last)`, or its start and end, as `check` keys a run.
fn window_key(range: &Json) -> String {
    match range.get("last").and_then(Json::as_str) {
        Some(last) => match QueryDuration::parse(last) {
            Ok(duration) => format!("last {}", duration.seconds()),
            Err(_) => format!("last {last}"),
        },
        None => range.to_text(),
    }
}

fn window_text(range: &Json) -> String {
    if let Some(last) = range.get("last").and_then(Json::as_str) {
        return format!("the last {last}");
    }
    let at = |key: &str| {
        range.get(key).and_then(Json::as_str).map(|text| {
            Timestamp::parse_iso(text).map_or_else(|| text.to_owned(), Timestamp::isoformat)
        })
    };
    match (at("start"), at("end")) {
        (Some(start), Some(end)) => format!("{start} to {end}"),
        _ => "its window".into(),
    }
}

fn set(object: &mut Json, key: &str, value: Json) {
    if let Json::Object(items) = object {
        match items.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => items.push((key.to_owned(), value)),
        }
    }
}

/// The viewer sends a scalar multi-select default as a singleton list, except for the `all`
/// sentinel. A list containing `all` selects that literal value.
pub(super) fn default_selections(variables: Option<&Json>) -> Vec<Selection> {
    let scalar = |value: &Json| match value {
        Json::Str(s) => Some(Scalar::Str(s.clone())),
        Json::Bool(b) => Some(Scalar::Bool(*b)),
        Json::Int(i) => Some(Scalar::Int(*i)),
        Json::Float(f) => Some(Scalar::Float(*f)),
        _ => None,
    };
    let mut out = Vec::new();
    for variable in variables.and_then(Json::as_array).unwrap_or_default() {
        let (Some(name), Some(field)) = (
            variable.get("name").and_then(Json::as_str),
            variable.get("field").and_then(Json::as_str),
        ) else {
            continue;
        };
        let multi = variable.get("multi") == Some(&Json::Bool(true));
        let value = match variable.get("default") {
            None | Some(Json::Null) => SelectionValue::One(Scalar::Str("all".into())),
            Some(Json::Array(values)) => {
                match values.iter().map(scalar).collect::<Option<Vec<_>>>() {
                    Some(values) => SelectionValue::List(values),
                    None => continue,
                }
            }
            Some(Json::Str(text)) if text == "all" => {
                SelectionValue::One(Scalar::Str(text.clone()))
            }
            Some(value) => match scalar(value) {
                Some(value) if multi => SelectionValue::List(vec![value]),
                Some(value) => SelectionValue::One(value),
                None => continue,
            },
        };
        out.push(Selection {
            name: name.to_owned(),
            field: field.to_owned(),
            multi,
            value,
        });
    }
    out
}

fn bind_problem(error: BindError) -> String {
    match error {
        BindError::Variable(text) => text,
        BindError::Model(issues) => issues
            .iter()
            .map(|issue| {
                let at: Vec<String> = issue
                    .loc
                    .iter()
                    .map(|loc| match loc {
                        Loc::Key(key) => key.clone(),
                        Loc::Index(i) => i.to_string(),
                    })
                    .collect();
                format!("{}: {}", at.join("."), issue.msg)
            })
            .collect::<Vec<_>>()
            .join("; "),
    }
}

/// The query document a panel reads `query` with over `range`: the dashboard's query, its week
/// durations in days, with the variables' saved defaults bound into its filters; or why it can't
/// be read.
fn query_document(query: &Json, range: &Json, selections: &[Selection]) -> Result<Json, String> {
    let mut document = query.clone();
    if document.as_object().is_none() {
        return Err("A dashboard query is a JSON object.".into());
    }
    set(&mut document, "range", range.clone());
    if let Some(step) = document
        .get("step")
        .and_then(Json::as_str)
        .map(query_duration)
    {
        set(&mut document, "step", Json::Str(step));
    }
    if let Some(Json::Array(queries)) = document.get("queries").cloned() {
        let queries = queries
            .into_iter()
            .map(|mut sub| {
                if let Some(shift) = sub.get("shift").and_then(Json::as_str).map(query_duration) {
                    set(&mut sub, "shift", Json::Str(shift));
                }
                sub
            })
            .collect();
        set(&mut document, "queries", Json::Array(queries));
    }
    if selections.is_empty() {
        return Ok(document);
    }
    let parser = TextParser::shared();
    match DefaultForm::Probe.bind(&document, selections, &*parser) {
        Ok(Ok(bound)) => Ok(bound),
        Ok(Err(error)) => Err(bind_problem(error)),
        Err(fail) => {
            tracing::warn!(
                ?fail,
                "a dashboard save check couldn't bind a query's variables"
            );
            Err(COULD_NOT_RUN.into())
        }
    }
}

/// One distinct query and window the check reads.
struct Run {
    document: Result<Json, String>,
    range: Json,
    /// Read over a panel's own window rather than the dashboard's.
    panel_window: bool,
    result: Option<String>,
    /// An event layer reads it: what it reads from each row ([`event_projection`]).
    event: Option<Projection>,
}

/// A panel and, for each query it reads, the run that reads it; each of its event layers, by its
/// index, and the query it reads; and for a stat over a grouped scalar query, the query and the
/// fields its output is grouped by ([`query_group_by`]).
struct PanelRuns {
    id: String,
    panel: Json,
    reads: Vec<(String, usize)>,
    events: Vec<(usize, String)>,
    grouped: Option<(String, Vec<String>)>,
}

/// What a check reads, panel by panel.
struct Plan {
    runs: Vec<Run>,
    panels: Vec<PanelRuns>,
}

impl Plan {
    fn of(surface: &Json, checked: &Checked) -> Plan {
        let queries = surface.get("queries");
        let dashboard_range = query_range(surface.get("time").unwrap_or(&Json::Null));
        let selections = if surface
            .get("variables")
            .and_then(Json::as_array)
            .is_some_and(|v| !v.is_empty())
        {
            default_selections(surface.get("variables"))
        } else {
            Vec::new()
        };
        let mut runs: Vec<Run> = Vec::new();
        let mut keyed: HashMap<(String, String), usize> = HashMap::new();
        let mut panels = Vec::new();
        for (id, panel) in &checked.panels {
            let range = match panel.get("time") {
                Some(time) if *time != Json::Null => query_range(time),
                _ => dashboard_range.clone(),
            };
            let events: Vec<(usize, String)> = panel
                .get("layers")
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .enumerate()
                .filter(|(_, layer)| layer.get("mark").and_then(Json::as_str) == Some("event"))
                .filter_map(|(index, layer)| {
                    Some((index, layer.get("query").and_then(Json::as_str)?.to_owned()))
                })
                .collect();
            let mut reads = Vec::new();
            for query in panel_queries(panel, queries) {
                let Some(defined) = queries.and_then(|q| q.get(&query)) else {
                    continue;
                };
                let key = (query.clone(), window_key(&range));
                let at = *keyed.entry(key).or_insert_with(|| {
                    runs.push(Run {
                        document: query_document(defined, &range, &selections),
                        range: range.clone(),
                        panel_window: range != dashboard_range,
                        result: defined
                            .get("result")
                            .and_then(Json::as_str)
                            .map(str::to_owned),
                        event: None,
                    });
                    runs.len() - 1
                });
                if events.iter().any(|(_, read)| *read == query) {
                    runs[at].event = event_projection(defined);
                }
                reads.push((query, at));
            }
            let stat = panel.get("type").and_then(Json::as_str) == Some("stat");
            let grouped = panel
                .get("query")
                .and_then(Json::as_str)
                .filter(|_| stat)
                .and_then(|query| {
                    let defined = queries.and_then(|q| q.get(query))?;
                    let scalar = defined.get("result").and_then(Json::as_str) == Some("scalar");
                    let fields = query_group_by(defined)?;
                    (scalar && !fields.is_empty()).then(|| (query.to_owned(), fields))
                });
            panels.push(PanelRuns {
                id: id.clone(),
                panel: panel.clone(),
                reads,
                events,
                grouped,
            });
        }
        Plan { runs, panels }
    }

    /// The panels' results, warnings and refusals from each run's outcome:
    /// each event layer whose query's rows have a blank label, then each read stopped at the
    /// budget's rows, refuses the save with the raw reads' warnings; else each stat over more groups
    /// than a stat shows refuses it, with none of the run's warnings.
    fn outcome(&self, outcomes: &[Outcome]) -> ProbeOutcome {
        let raw_warnings = self.raw_read_warnings(outcomes);
        let stopped: Vec<Issue> = self
            .panels
            .iter()
            .flat_map(|panel| {
                panel.reads.iter().filter_map(|(query, at)| {
                    let read = outcomes[*at].read.as_ref()?;
                    (read.stopped == Some(BudgetLimit::Rows)).then(|| {
                        Issue::new(
                            format!("/panels/{}", panel.id),
                            self.rows_refusal(&panel.id, query, *at, read),
                        )
                    })
                })
            })
            .collect();
        let mut refusals = self.label_refusals(outcomes);
        refusals.extend(stopped);
        if !refusals.is_empty() {
            return ProbeOutcome {
                panels: Vec::new(),
                raw: raw_warnings.len(),
                warnings: raw_warnings,
                refusals,
                grouped: false,
            };
        }
        let grouped = self.grouped_refusals(outcomes);
        if !grouped.is_empty() {
            return ProbeOutcome {
                panels: Vec::new(),
                warnings: Vec::new(),
                raw: 0,
                refusals: grouped,
                grouped: true,
            };
        }
        let panels = self
            .panels
            .iter()
            .map(|panel| panel_result(panel, outcomes))
            .collect();
        let raw = raw_warnings.len();
        let mut warnings = raw_warnings;
        for panel in &self.panels {
            let ran: Vec<&Outcome> = panel.reads.iter().map(|(_, at)| &outcomes[*at]).collect();
            if let Some(seconds) = slowest(&ran) {
                warnings.push(slow_warning(&panel.id, seconds));
            }
        }
        for panel in &self.panels {
            let mut said: Vec<&str> = Vec::new();
            for (_, at) in &panel.reads {
                let outcome = &outcomes[*at];
                if outcome.status == "timed_out" {
                    let message = outcome.message.as_deref().unwrap_or("The panel timed out.");
                    if !said.contains(&message) {
                        said.push(message);
                        warnings.push(Issue::new(format!("/panels/{}", panel.id), message));
                    }
                }
            }
        }
        for panel in &self.panels {
            for (query, at) in &panel.reads {
                if let Some(widened) = outcomes[*at].read.as_ref().and_then(|r| r.widened.as_ref())
                {
                    warnings.push(Issue::new(
                        format!("/panels/{}", panel.id),
                        step_message(&panel.id, query, &self.runs[*at].range, widened),
                    ));
                }
            }
        }
        ProbeOutcome {
            panels,
            warnings,
            raw,
            refusals: Vec::new(),
            grouped: false,
        }
    }

    fn label_refusals(&self, outcomes: &[Outcome]) -> Vec<Issue> {
        let mut refusals = Vec::new();
        for panel in &self.panels {
            for (index, query) in &panel.events {
                let Some((_, at)) = panel.reads.iter().find(|(read, _)| read == query) else {
                    continue;
                };
                if let Some(problem) = outcomes[*at].marker_problem {
                    refusals.push(Issue::new(
                        format!("/panels/{}/layers/{index}", panel.id),
                        format!("Event query '{query}': {problem}"),
                    ));
                }
            }
        }
        refusals
    }

    fn grouped_refusals(&self, outcomes: &[Outcome]) -> Vec<Issue> {
        let mut refusals = Vec::new();
        for panel in &self.panels {
            let Some((query, fields)) = &panel.grouped else {
                continue;
            };
            let Some((_, at)) = panel.reads.iter().find(|(read, _)| read == query) else {
                continue;
            };
            let over = |groups: &usize| *groups > GROUPED_STAT_MAX_GROUPS;
            if let Some(groups) = outcomes[*at].groups.filter(over) {
                refusals.push(Issue::new(
                    format!("/panels/{}/query", panel.id),
                    format!(
                        "Panel '{}' is a stat over query '{query}' grouped by {} with {groups} \
                         groups; stats show at most {GROUPED_STAT_MAX_GROUPS}. Use a bars or table \
                         panel instead.",
                        panel.id,
                        fields.join(", ")
                    ),
                ));
            }
        }
        refusals
    }

    fn raw_read_warnings(&self, outcomes: &[Outcome]) -> Vec<Issue> {
        let mut seen: Vec<(&str, &str)> = Vec::new();
        let mut out = Vec::new();
        for panel in &self.panels {
            for (query, at) in &panel.reads {
                let Some(read) = &outcomes[*at].read else {
                    continue;
                };
                for reason in &read.reasons {
                    if seen.contains(&(query.as_str(), reason.as_str())) {
                        continue;
                    }
                    seen.push((query.as_str(), reason.as_str()));
                    out.push(Issue::new(
                        format!("/queries/{query}"),
                        format!("Query '{query}' reads raw rows: {reason}."),
                    ));
                }
            }
        }
        out
    }

    fn rows_refusal(&self, panel: &str, query: &str, at: usize, read: &Read) -> String {
        let run = &self.runs[at];
        let mut fix = if run.panel_window {
            "narrow the panel's window (its 'time')".to_owned()
        } else {
            "narrow the dashboard's default window ('time')".to_owned()
        };
        if !read.reasons.is_empty() {
            fix.push_str(&format!(
                ", or change the query as its raw-read warning at /queries/{query} says"
            ));
        } else if run.result.as_deref() == Some("time_series") {
            fix.push_str(", or use a step of whole hours so the hourly rollup serves it");
        }
        format!(
            "Panel '{panel}' reads query '{query}', which stopped at the dashboard read limit of {} \
             rows read in one statement over {}, where the dashboard would stop it too. To save \
             it, {fix}.",
            grouped(DASHBOARD_READ_BUDGET.statement_rows as usize),
            window_text(&run.range)
        )
    }
}

/// The panel shows its first failed query's outcome (an error before a
/// time-out), else the first with data, else its first; with one read entry per query read.
fn panel_result(panel: &PanelRuns, outcomes: &[Outcome]) -> PanelResult {
    let queries: Vec<String> = panel.reads.iter().map(|(query, _)| query.clone()).collect();
    if queries.is_empty() {
        return PanelResult {
            panel_id: panel.id.clone(),
            status: "not_run".into(),
            queries,
            message: Some(reads_no_query(&panel.panel).into()),
            reads: Vec::new(),
        };
    }
    let results: Vec<&Outcome> = panel.reads.iter().map(|(_, at)| &outcomes[*at]).collect();
    let shown = results
        .iter()
        .find(|o| o.status == "error")
        .or_else(|| results.iter().find(|o| o.status == "timed_out"))
        .or_else(|| results.iter().find(|o| o.status == "has_data"))
        .or_else(|| results.first());
    let reads = panel
        .reads
        .iter()
        .filter_map(|(query, at)| {
            let read = outcomes[*at].read.as_ref()?;
            Some(PanelRead {
                query: query.clone(),
                source: read.source.map(str::to_owned),
                reason: (!read.reasons.is_empty()).then(|| {
                    read.reasons.join("; ")
                }),
                read_rows: read
                    .rows
                    .map(|rows| i64::try_from(rows).unwrap_or(i64::MAX)),
                seconds: read.seconds.map(shown_seconds),
                stopped: read.stopped.map(|limit| limit.as_str().to_owned()),
                step_widened: read
                    .widened
                    .as_ref()
                    .map(|w|serde_json::json!({"step":w.step,"requestedStep":w.requested,"requestedBuckets":w.buckets})),
            })
        })
        .collect();
    PanelResult {
        panel_id: panel.id.clone(),
        status: shown.map_or("not_run", |o| o.status).into(),
        queries,
        message: shown.and_then(|o| o.message.clone()),
        reads,
    }
}

fn slowest(ran: &[&Outcome]) -> Option<f64> {
    let seconds = ran
        .iter()
        .filter(|o| o.status == "has_data" || o.status == "empty")
        .filter_map(|o| o.read.as_ref().and_then(|r| r.seconds))
        .fold(None, |max: Option<f64>, s| {
            Some(max.map_or(s, |m| m.max(s)))
        });
    seconds.filter(|s| *s > SLOW_PANEL_SECONDS)
}

fn shown_seconds(seconds: f64) -> f64 {
    format!("{seconds:.6}").parse().unwrap_or(seconds)
}

fn said_seconds(seconds: f64) -> String {
    let text = format!("{:.6}", shown_seconds(seconds));
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn slow_warning(panel: &str, seconds: f64) -> Issue {
    let limit = format_g(SLOW_PANEL_SECONDS);
    let took = if shown_seconds(seconds) <= SLOW_PANEL_SECONDS {
        format!("just over {limit} s to read over its default window, by ClickHouse's time")
    } else {
        format!(
            "{} s to read over its default window, by ClickHouse's time, more than {limit} s",
            said_seconds(seconds)
        )
    };
    Issue::new(
        format!("/panels/{panel}"),
        format!(
            "Panel '{panel}' took {took}: it loads slowly on the dashboard. Narrow its window or \
             filter, or let a rollup serve it."
        ),
    )
}

fn step_message(panel: &str, query: &str, range: &Json, widened: &WidenedStep) -> String {
    let most = grouped(DASHBOARD_SERIES_BUCKETS as usize);
    format!(
        "Panel '{panel}' shows query '{query}' at {step} steps over {window}: its {requested} step \
         gives {buckets} buckets per series there, and a dashboard draws at most {most}. To show \
         the step it saves, save one that gives at most {most} buckets over that window, such as \
         {step}, or a shorter window.",
        step = widened.step,
        window = window_text(range),
        requested = widened.requested,
        buckets = grouped(widened.buckets as usize),
    )
}

async fn read_one(
    reader: &dyn PanelReader,
    run: &Run,
    now: DateTime<Utc>,
    ends: Instant,
) -> Outcome {
    if run.result.as_deref() == Some("trace") {
        return Outcome::new("not_run", TRACE_PICKED, None);
    }
    let document = match &run.document {
        Ok(doc) => doc,
        Err(problem) => return Outcome::new("error", first_chars(problem, ERROR_CHARS), None),
    };
    let start = Instant::now();
    if start >= ends {
        return not_checked(None);
    }
    let until = (start + Duration::from_secs_f64(DASHBOARD_READ_BUDGET.call_seconds)).min(ends);
    let options = QueryOptions {
        window_estimates: false,
        series_buckets: Some(DASHBOARD_SERIES_BUCKETS),
        budget: Some(DASHBOARD_READ_BUDGET),
        ..Default::default()
    };
    let Ok(check) =
        tokio::time::timeout_at(until, reader.read(document, now, options, until)).await
    else {
        return if until == ends {
            not_checked(None)
        } else {
            Outcome::new("timed_out", time_stopped(), None)
        };
    };
    if check.stop == Some(BudgetLimit::Time) && until == ends {
        return not_checked(Some(read_of(&check.outcome.planned, &check)));
    }
    let (marker_problem, groups) = match (&check.outcome.end, &run.event) {
        (QueryEnd::Result { value, .. }, Some(projection)) => (
            blank_label(value, &projection.label).then(|| marker_problem(value, projection)),
            None,
        ),
        (QueryEnd::Result { value, .. }, None) => (None, group_count(value)),
        _ => (None, None),
    };
    Outcome {
        marker_problem,
        groups,
        ..outcome_of(check, run.event.is_some())
    }
}

async fn read_at(
    reader: &dyn PanelReader,
    i: usize,
    run: &Run,
    now: DateTime<Utc>,
    ends: Instant,
) -> (usize, Outcome) {
    (i, read_one(reader, run, now, ends).await)
}

/// Run each panel's reads before `ends`, the save check's deadline.
pub(super) async fn run(
    reader: &dyn PanelReader,
    surface: &Json,
    checked: &Checked,
    now: DateTime<Utc>,
    ends: Instant,
) -> ProbeOutcome {
    let plan = Plan::of(surface, checked);
    let reads: Vec<_> = plan
        .runs
        .iter()
        .enumerate()
        .map(|(i, run)| read_at(reader, i, run, now, ends))
        .collect();
    let mut reads = stream::iter(reads).buffer_unordered(READS_AT_ONCE);
    let mut outcomes = vec![not_checked(None); plan.runs.len()];
    while let Some((i, outcome)) = reads.next().await {
        outcomes[i] = outcome;
    }
    plan.outcome(&outcomes)
}
