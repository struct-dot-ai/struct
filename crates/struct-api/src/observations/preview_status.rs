//! A preview's counts so far, per output and per process, each process's coverage from its call
//! counts, and the SDK health that says a process could not install it, read from ClickHouse.
//!
//! Two reads run at once, as the hosted service sends them, in the telemetry reader's read scope
//! (struct-ql's `ReadScope::single` of the reader's database, for one installation's tables): the
//! preview's counter points in `metrics_sum`, and the SDK health records in `logs`. Each is the
//! hosted statement with the scope's database where it names `default`, with no setting that names
//! a share of the tables (a reader whose scope has a share sends its setting with every read), and
//! with the same parameters and `max_execution_time`, and `readonly` 2, which the hosted client
//! sends with a read that sets none.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration as StdDuration;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Serialize;
use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, ReadRequest, Row, RowValue, SettingValue};

use super::drafts::PREVIEW_OBSERVATION_PREFIX;
use super::encoding::python_strip;
use super::error::{Failure, ObservationError};
use super::preview::{
    parse_preview_id, preview_member, preview_observation_id, LATE_DATA_GRACE,
    OBSERVATION_ATTRIBUTE, OUTPUT_ATTRIBUTE, PREVIEW_ID_ATTRIBUTE, PREVIEW_METRIC, STOP_PICKUP,
};
use super::service::Observations;
use super::verify::{HealthDetail, DETAIL_EVENT};
use crate::error::ApiError;
use crate::store::telemetry::Telemetry;
use crate::time::{serialize_datetime, serialize_optional_datetime, Clock};

/// A read returning more rows than this is cut there, and the status says it is incomplete.
pub const MAX_ROWS: usize = 10_000;
/// Each read's `max_execution_time`, in seconds.
const QUERY_SECONDS: i64 = 20;
/// Both reads run at once within this, so the answer arrives before a client's deadline.
pub const STATUS_SECONDS: StdDuration = StdDuration::from_secs(30);
/// Stored definitions read per transaction when checking for paired definitions.
const PAIR_BATCH: usize = 64;
const CONDITION_EVENT: &str = "struct.observations.health";
const REPRESENTATIVE_EVENT: &str = "struct.observations.health.representative_id";
const RESOLVED_HEALTH_REASONS: [&str; 3] = ["recovered", "stopped", "expired"];

pub const TRUNCATED_NOTE: &str =
    "A preview read exceeded 10,000 rows: counts or health may be partial, and the result \
     cannot become final. Preview fewer Observations or a narrower target.";
pub const NOTES: [&str; 5] = [
    "Counts are an upper bound: a counter fires when the hook and its when conditions match, even where the real \
     output would be dropped (missing required fields, unavailable metric values or attributes, negative counter or \
     histogram values). A counter copy cannot detect output capability problems.",
    "A span_update adds to an existing span, not a new record. A metric output is reported as measurements; its \
     exported points depend on series per 60-second collection, which preview does not read.",
    "Each process's rate is its matches over publication to its latest collection, capped at the end: a process that \
     installed late reads low, one that missed endOverlay reads high.",
    "A process's coverage is counted when it matched, reported_zero when its call counts arrived but no matches did, \
     and unknown otherwise. Processes that never ran a previewed hook send nothing and are not listed, nor are those \
     whose call counter the compiler refused and saw no match.",
    "A reported_zero process may have matched: its match points may have been lost while its call points arrived, \
     or its counting copy may have failed to install while its call counter did (see unavailable).",
];

// ── Answers ──

/// One source output's counts across processes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewRate {
    pub observation_id: String,
    pub output: String,
    pub record: &'static str,
    pub matches: i64,
    pub matches_per_second: f64,
    pub processes: i64,
}

/// One process's counts and coverage.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewProcess {
    pub service_name: String,
    pub instance_id: String,
    pub matches: i64,
    pub matches_per_second: f64,
    pub window_seconds: f64,
    #[serde(serialize_with = "serialize_datetime")]
    pub last_collection_at: DateTime<Utc>,
    /// Calls of previewed hooks the process counted, whatever their conditions said.
    pub calls: i64,
    /// `counted` with matches, `reported_zero` with calls and no matches, else `unknown`.
    pub coverage: &'static str,
}

/// How many listed processes are in each coverage state, and how many SDK streams' health records
/// say a preview Observation could not install.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewCoverage {
    pub counted: usize,
    pub reported_zero: usize,
    pub unknown: usize,
    pub unavailable: usize,
}

/// A process reported that a preview Observation could not install: unavailable, never zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewUnavailable {
    pub stream_id: String,
    pub observation_id: Option<String>,
    pub reason: String,
    pub code: Option<String>,
    #[serde(flatten)]
    pub detail: Option<HealthDetail>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewStatus {
    pub preview_id: String,
    pub draft_id: String,
    pub scope_id: String,
    pub status: &'static str,
    #[serde(rename = "final")]
    pub is_final: bool,
    pub complete: bool,
    #[serde(serialize_with = "serialize_datetime")]
    pub published_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    pub expires_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_datetime")]
    pub finalizes_at: DateTime<Utc>,
    pub processes_reporting: usize,
    pub outputs: Vec<ObservationPreviewRate>,
    pub processes: Vec<ObservationPreviewProcess>,
    pub coverage: ObservationPreviewCoverage,
    pub unavailable: Vec<ObservationPreviewUnavailable>,
    pub notes: Vec<&'static str>,
}

fn telemetry_unavailable() -> ObservationError {
    ObservationError::new(
        503,
        "telemetry_unavailable",
        "Preview counts can't be read right now. Try again.",
    )
}

// ── The reads ──

/// The counter points of one preview in one service, per process and output, read from `scope`'s
/// `metrics_sum`. A call counter's points come back under its call Observation's reserved ID.
pub fn counts_sql(scope: &ReadScope) -> String {
    let table = scope.table("metrics_sum");
    format!(
        "\nSELECT\n    ServiceName AS service_name,\n    ResourceAttributes['service.instance.id'] AS instance_id,\n    \
         Attributes['{OBSERVATION_ATTRIBUTE}'] AS observation_id,\n    Attributes['{OUTPUT_ATTRIBUTE}'] AS output,\n    \
         sum(Value) AS matches,\n    toUnixTimestamp64Milli(max(TimeUnix)) AS last_ms,\n    \
         toUnixTimestamp64Milli(max(StartTimeUnix)) AS last_start_ms\nFROM {table}\n\
         WHERE MetricName = '{PREVIEW_METRIC}'\n  AND ServiceName = {{service:String}}\n  \
         AND Attributes['{PREVIEW_ID_ATTRIBUTE}'] = {{preview_id:String}}\n  \
         AND TimeUnix >= fromUnixTimestamp64Milli({{start_ms:Int64}})\n  \
         AND TimeUnix <= fromUnixTimestamp64Milli({{cutoff_ms:Int64}})\n\
         GROUP BY service_name, instance_id, observation_id, output\n\
         ORDER BY service_name, instance_id, observation_id, output\nLIMIT {}\n",
        MAX_ROWS + 1
    )
}

/// The SDK health records that can name a preview Observation: conditions naming one, their
/// representative ID records, and every whole-slice condition (empty Observation ID) of the
/// scope's service and environment, since a slice of up to 128 Observations names only its first
/// 32. `TimestampTime` partitions and keys the logs, so bounding `Timestamp` alone prunes nothing.
/// Read from `scope`'s `logs`.
pub fn health_sql(scope: &ReadScope) -> String {
    let table = scope.table("logs");
    format!(
        "\nSELECT toString(Timestamp) AS timestamp, EventName AS event, LogAttributes AS attributes\n\
         FROM {table}\nWHERE EventName IN ('{CONDITION_EVENT}', '{REPRESENTATIVE_EVENT}', '{DETAIL_EVENT}')\n  \
         AND ServiceName = {{service:String}}\n  AND (\n      \
         ResourceAttributes['deployment.environment.name'] = {{environment:String}}\n      OR (\n          \
         ScopeName = 'struct-sdk.observations'\n          \
         AND NOT mapContains(ResourceAttributes, 'deployment.environment.name')\n          \
         AND ResourceAttributes['deployment.environment'] = {{environment:String}}\n      )\n  )\n  \
         AND TimestampTime >= toDateTime(fromUnixTimestamp64Milli({{start_ms:Int64}})) \
         AND TimestampTime <= toDateTime(fromUnixTimestamp64Milli({{cutoff_ms:Int64}}))\n  \
         AND Timestamp >= fromUnixTimestamp64Milli({{start_ms:Int64}})\n  \
         AND Timestamp <= fromUnixTimestamp64Milli({{cutoff_ms:Int64}})\n  AND (\n    \
         startsWith(LogAttributes['struct.observations.observation_id'], {{prefix:String}})\n    \
         OR (EventName = '{DETAIL_EVENT}' AND startsWith(LogAttributes['struct.observations.condition_key'], concat('binding:', {{prefix:String}})))\n    \
         OR (EventName = '{CONDITION_EVENT}' AND LogAttributes['struct.observations.observation_id'] = '')\n  )\n\
         ORDER BY Timestamp DESC\nLIMIT {}\n",
        MAX_ROWS + 1
    )
}

/// A time as the hosted service sends it: `int(moment.timestamp() * 1000)`, through the same
/// floating-point steps.
pub fn python_millis(at: DateTime<Utc>) -> i64 {
    ((at.timestamp_micros() as f64 / 1e6) * 1000.0) as i64
}

/// `datetime.fromtimestamp(ms / 1000, tz=timezone.utc)`, rounded to the microsecond as Python
/// rounds it (half to even).
pub fn from_python_millis(ms: i64) -> Option<DateTime<Utc>> {
    let seconds = ms as f64 / 1000.0;
    let mut whole = seconds.trunc();
    let mut micros = ((seconds - whole) * 1e6).round_ties_even();
    if micros >= 1e6 {
        micros -= 1e6;
        whole += 1.0;
    } else if micros < 0.0 {
        micros += 1e6;
        whole -= 1.0;
    }
    DateTime::from_timestamp(whole as i64, (micros as u32) * 1000)
}

/// Both reads at once, within [`STATUS_SECONDS`]; any failure is `telemetry_unavailable`.
async fn read_both(
    telemetry: Option<&Telemetry>,
    parameters: Vec<(String, ParamValue)>,
) -> Result<(Vec<Row>, Vec<Row>), ObservationError> {
    let Some(telemetry) = telemetry else {
        tracing::error!(
            "Observation preview counts can't be read: the server has no telemetry reader"
        );
        return Err(telemetry_unavailable());
    };
    let reader = telemetry.reader.as_ref();
    let scope = telemetry.scope();
    let settings = vec![
        (
            "max_execution_time".to_owned(),
            SettingValue::Int(QUERY_SECONDS),
        ),
        // ClickHouse stops a read whose connection closes only when the read is read-only.
        ("readonly".to_owned(), SettingValue::Int(2)),
    ];
    let counts = ReadRequest {
        sql: counts_sql(scope),
        parameters: parameters.clone(),
        settings: settings.clone(),
    };
    let health = ReadRequest {
        sql: health_sql(scope),
        parameters,
        settings,
    };
    let both = async { tokio::try_join!(reader.query(&counts), reader.query(&health)) };
    match tokio::time::timeout(STATUS_SECONDS, both).await {
        Ok(Ok(rows)) => Ok(rows),
        Ok(Err(failure)) => {
            tracing::warn!(error = %failure.logged, "Observation preview read failed");
            Err(telemetry_unavailable())
        }
        Err(_) => {
            tracing::warn!("Observation preview read timed out");
            Err(telemetry_unavailable())
        }
    }
}

// ── Reading rows as the hosted service reads them ──

fn text(row: &Row, column: &str) -> String {
    match row.get(column) {
        Some(RowValue::Str(text)) => text.clone(),
        Some(RowValue::Int(number)) => number.to_string(),
        Some(RowValue::Null) | None => "None".to_owned(),
        Some(other) => format!("{other:?}"),
    }
}

/// `int(value)` of an integer column.
fn integer(row: &Row, column: &str) -> Option<i64> {
    match row.get(column)? {
        RowValue::Int(number) => i64::try_from(*number).ok(),
        RowValue::Float(number) if number.is_finite() => Some(number.trunc() as i64),
        _ => None,
    }
}

/// Python's `int(text)`: white space around, a sign, digits with single underscores between them.
fn python_int(text: &str) -> Option<i128> {
    let text = python_strip(text);
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    let number: i128 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -number } else { number })
}

/// `datetime.fromisoformat` of `toString(Timestamp)`, which is UTC, to the microsecond.
fn health_time(text: &str) -> Option<DateTime<Utc>> {
    let text = python_strip(text);
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(whole, "%Y-%m-%d %H:%M:%S").ok()?;
    let micros: u32 = format!("{fraction:0<6}").get(..6)?.parse().ok()?;
    Some(at.and_utc() + chrono::Duration::microseconds(i64::from(micros)))
}

/// One health record: its event and attributes.
struct HealthRow {
    event: String,
    timestamp: String,
    attributes: HashMap<String, String>,
}

fn health_row(row: &Row) -> HealthRow {
    let attributes = match row.get("attributes") {
        Some(RowValue::Map(pairs)) => pairs
            .iter()
            .filter_map(|(key, value)| match value {
                RowValue::Str(text) => Some((key.clone(), text.clone())),
                _ => None,
            })
            .collect(),
        _ => HashMap::new(),
    };
    HealthRow {
        event: text(row, "event"),
        timestamp: text(row, "timestamp"),
        attributes,
    }
}

/// The latest record of one SDK health condition.
#[derive(Debug, Clone)]
struct HealthIssue {
    stream_id: String,
    condition_key: String,
    observation_id: Option<String>,
    reason: String,
    code: Option<String>,
    process_sequence: i128,
}

/// A condition's latest record: its process sequence, its time, and the issue it reports.
type Latest = (i128, Option<DateTime<Utc>>, HealthIssue);

/// Health records folded per `(stream_id, condition_key)`, keeping the highest process sequence
/// (then the newest), without the resolved ones: those of whole processes, and those naming an
/// Observation.
fn fold_active_health_issues(
    rows: &[&HealthRow],
) -> (Vec<HealthIssue>, BTreeMap<String, Vec<HealthIssue>>) {
    let mut latest: HashMap<(String, String), Latest> = HashMap::new();
    for row in rows {
        let attribute = |key: &str| {
            row.attributes
                .get(key)
                .map(|value| python_strip(value).to_owned())
                .unwrap_or_default()
        };
        let stream_id = attribute("struct.observations.stream_id");
        let condition_key = attribute("struct.observations.condition_key");
        let reason = attribute("struct.observations.reason");
        if stream_id.is_empty() || condition_key.is_empty() || reason.is_empty() {
            continue;
        }
        let sequence = row
            .attributes
            .get("struct.observations.process_sequence")
            .and_then(|value| python_int(value))
            .unwrap_or(-1);
        if sequence < 0 {
            continue;
        }
        let observation_id =
            Some(attribute("struct.observations.observation_id")).filter(|id| !id.is_empty());
        let code = Some(attribute("struct.observations.code")).filter(|code| !code.is_empty());
        let at = health_time(&row.timestamp);
        let issue = HealthIssue {
            stream_id: stream_id.clone(),
            condition_key: condition_key.clone(),
            observation_id,
            reason,
            code,
            process_sequence: sequence,
        };
        let key = (stream_id, condition_key);
        let newer = match latest.get(&key) {
            None => true,
            Some((seen, seen_at, _)) => {
                sequence > *seen
                    || (sequence == *seen
                        && at.unwrap_or(DateTime::<Utc>::MIN_UTC)
                            > seen_at.unwrap_or(DateTime::<Utc>::MIN_UTC))
            }
        };
        if newer {
            latest.insert(key, (sequence, at, issue));
        }
    }
    let mut issues: Vec<HealthIssue> = latest.into_values().map(|(_, _, issue)| issue).collect();
    issues.sort_by(|a, b| {
        (a.condition_key.as_str(), a.stream_id.as_str())
            .cmp(&(b.condition_key.as_str(), b.stream_id.as_str()))
    });
    let mut process_issues = Vec::new();
    let mut by_observation: BTreeMap<String, Vec<HealthIssue>> = BTreeMap::new();
    for issue in issues {
        if RESOLVED_HEALTH_REASONS.contains(&issue.reason.as_str()) {
            continue;
        }
        match issue.observation_id.clone() {
            Some(id) => by_observation.entry(id).or_default().push(issue),
            None => process_issues.push(issue),
        }
    }
    (process_issues, by_observation)
}

/// The preview Observations an active condition names: directly, or as a whole-slice
/// condition's representatives at the condition's latest process sequence. A whole-slice
/// condition naming none of them is listed with no Observation: it may hold one unnamed. A call
/// counter is listed as its source Observation, whose hook it shares.
fn unavailable(rows: &[HealthRow], prefix: &str) -> Vec<ObservationPreviewUnavailable> {
    let mut representatives: HashMap<(String, String, i128), Vec<String>> = HashMap::new();
    let mut details = HashMap::new();
    for row in rows
        .iter()
        .filter(|row| matches!(row.event.as_str(), REPRESENTATIVE_EVENT | DETAIL_EVENT))
    {
        let get = |key: &str| row.attributes.get(key).cloned().unwrap_or_default();
        let Some(sequence) = python_int(&get("struct.observations.process_sequence")) else {
            continue;
        };
        let key = (
            get("struct.observations.stream_id"),
            get("struct.observations.condition_key"),
            sequence,
        );
        if row.event == DETAIL_EVENT {
            if let Some(detail) = HealthDetail::read(get) {
                details.insert(key, detail);
            }
            continue;
        }
        let observation_id = get("struct.observations.observation_id");
        if observation_id.starts_with(prefix) {
            representatives
                .entry(key)
                .or_default()
                .push(preview_member(&observation_id, prefix));
        }
    }
    let conditions: Vec<&HealthRow> = rows
        .iter()
        .filter(|row| row.event == CONDITION_EVENT)
        .collect();
    let (process_issues, by_observation) = fold_active_health_issues(&conditions);
    let mut found = BTreeMap::new();
    let mut add = |id: String, issue: &HealthIssue| {
        let detail = details.get(&(
            issue.stream_id.clone(),
            issue.condition_key.clone(),
            issue.process_sequence,
        ));
        let entry = found
            .entry((
                id,
                issue.stream_id.clone(),
                issue.reason.clone(),
                issue.code.clone(),
            ))
            .or_insert(None);
        if entry.is_none() {
            *entry = detail.cloned();
        }
    };
    for (observation_id, issues) in &by_observation {
        if observation_id.starts_with(prefix) {
            for issue in issues {
                add(preview_member(observation_id, prefix), issue);
            }
        }
    }
    for issue in &process_issues {
        let named = representatives.get(&(
            issue.stream_id.clone(),
            issue.condition_key.clone(),
            issue.process_sequence,
        ));
        let named: Vec<String> = match named {
            Some(ids) if !ids.is_empty() => ids.clone(),
            _ => vec![String::new()],
        };
        for observation_id in named {
            add(observation_id, issue);
        }
    }
    // Ordered by Observation, stream and reason, as the hosted service orders them; then by code,
    // which the hosted service leaves in no particular order.
    found
        .into_iter()
        .map(
            |((observation_id, stream_id, reason, code), detail)| ObservationPreviewUnavailable {
                stream_id,
                observation_id: Some(
                    observation_id
                        .strip_prefix(prefix)
                        .unwrap_or(&observation_id)
                        .to_owned(),
                )
                .filter(|id| !id.is_empty()),
                reason,
                code,
                detail,
            },
        )
        .collect()
}

/// What kind of record an output's action path makes.
fn record(output: &str) -> &'static str {
    let rest = output
        .rsplit_once("/emit/")
        .map_or(output, |(_, rest)| rest);
    match rest.split('/').next().unwrap_or_default() {
        "metrics" => "metric_measurement",
        "span" => "span_start",
        "span_update" => "span_update",
        _ => "event",
    }
}

/// How many processes have a counting interval that began later than [`STOP_PICKUP`] after
/// `end`: counts made after the SDK should have removed the preview.
pub fn processes_counting_after_end(
    end: DateTime<Utc>,
    interval_starts: &[DateTime<Utc>],
) -> usize {
    interval_starts
        .iter()
        .filter(|start| **start > end + STOP_PICKUP)
        .count()
}

/// One process's rows, as the hosted service gathers them.
struct Process {
    service_name: String,
    instance_id: String,
    matches: i64,
    calls: i64,
    last: DateTime<Utc>,
    started: DateTime<Utc>,
    rows: Vec<(String, String, i64)>,
}

/// A process's coverage: `counted` with matches, `reported_zero` when its call points arrived and
/// no matches did, else `unknown`.
fn coverage(matches: i64, calls: i64) -> &'static str {
    if matches > 0 {
        "counted"
    } else if calls > 0 {
        "reported_zero"
    } else {
        "unknown"
    }
}

fn unreadable_rows(what: &str) -> Failure {
    tracing::error!(
        what,
        "Observation preview counts came back in a form they can't take"
    );
    Failure::Api(ApiError::internal())
}

impl Observations {
    /// The preview's counts so far, per output and per process, final 5 minutes after it expires
    /// or ends.
    pub async fn preview_status(
        &self,
        telemetry: Option<&Telemetry>,
        preview_id: &str,
        clock: &dyn Clock,
    ) -> Result<ObservationPreviewStatus, Failure> {
        let not_found =
            || ObservationError::new(404, "preview_not_found", "No preview has this ID.");
        let (draft_id, attempt) = parse_preview_id(preview_id).ok_or_else(not_found)?;
        let (scope, overlay) = self.find_preview(preview_id).await?;
        // The publication's own time: the overlay row takes its transaction's start, before the
        // scope lock wait.
        let published_at = {
            let mut tx = self.store.begin().await?;
            let at = tx.overlay_published_at(&scope.id, preview_id).await?;
            tx.commit().await?;
            at.unwrap_or(overlay.created_at)
        };
        let end = overlay
            .ended_at
            .unwrap_or(overlay.expires_at)
            .min(overlay.expires_at);
        let cutoff = end + LATE_DATA_GRACE;
        let now = clock.now();
        let prefix = preview_observation_id(&draft_id, attempt, "");
        let parameters = vec![
            ("service".to_owned(), ParamValue::Str(scope.service.clone())),
            (
                "environment".to_owned(),
                ParamValue::Str(scope.environment.clone()),
            ),
            (
                "preview_id".to_owned(),
                ParamValue::Str(preview_id.to_owned()),
            ),
            (
                "start_ms".to_owned(),
                ParamValue::Int(i128::from(python_millis(published_at))),
            ),
            (
                "cutoff_ms".to_owned(),
                ParamValue::Int(i128::from(python_millis(cutoff))),
            ),
            ("prefix".to_owned(), ParamValue::Str(prefix.clone())),
        ];
        let (mut counts, mut health) = read_both(telemetry, parameters).await?;
        let complete = counts.len() <= MAX_ROWS && health.len() <= MAX_ROWS;
        counts.truncate(MAX_ROWS);
        health.truncate(MAX_ROWS);

        let mut processes: Vec<Process> = Vec::new();
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        for row in &counts {
            let key = (text(row, "service_name"), text(row, "instance_id"));
            let last = integer(row, "last_ms")
                .and_then(from_python_millis)
                .ok_or_else(|| unreadable_rows("last_ms"))?;
            let started = integer(row, "last_start_ms")
                .and_then(from_python_millis)
                .ok_or_else(|| unreadable_rows("last_start_ms"))?;
            let matches = integer(row, "matches").ok_or_else(|| unreadable_rows("matches"))?;
            let at = *index.entry(key.clone()).or_insert_with(|| {
                processes.push(Process {
                    service_name: key.0.clone(),
                    instance_id: key.1.clone(),
                    matches: 0,
                    calls: 0,
                    last,
                    started,
                    rows: Vec::new(),
                });
                processes.len() - 1
            });
            let process = &mut processes[at];
            process.last = process.last.max(last);
            process.started = process.started.max(started);
            let observation_id = text(row, "observation_id");
            if observation_id.starts_with(PREVIEW_OBSERVATION_PREFIX) {
                process.calls += matches;
            } else {
                process.matches += matches;
                process
                    .rows
                    .push((observation_id, text(row, "output"), matches));
            }
        }
        let mut outputs: BTreeMap<(String, String), (i64, f64, i64)> = BTreeMap::new();
        let mut views = Vec::new();
        for process in &processes {
            let span = process.last.min(end) - published_at;
            let window = (span.num_microseconds().unwrap_or(i64::MAX) as f64 / 1e6).max(1.0);
            views.push(ObservationPreviewProcess {
                service_name: process.service_name.clone(),
                instance_id: process.instance_id.clone(),
                matches: process.matches,
                matches_per_second: process.matches as f64 / window,
                window_seconds: window,
                last_collection_at: process.last,
                calls: process.calls,
                coverage: coverage(process.matches, process.calls),
            });
            for (observation_id, output, matches) in &process.rows {
                let total = outputs
                    .entry((observation_id.clone(), output.clone()))
                    .or_insert((0, 0.0, 0));
                total.0 += matches;
                total.1 += *matches as f64 / window;
                total.2 += 1;
            }
        }
        let is_final = complete && now >= cutoff;
        // Only a final read is checked: an incomplete one may omit the process that kept
        // counting. An SDK drains a pair admitted before an early stop with its original
        // definition, so its completion can count after the allowance: such a preview is not
        // checked.
        let stopped_early = overlay.ended_at.is_some_and(|at| at < overlay.expires_at);
        if is_final && !(stopped_early && self.counts_pairs(&scope.id, preview_id).await?) {
            let starts: Vec<DateTime<Utc>> = processes.iter().map(|p| p.started).collect();
            tracing::info!(
                target: "struct_api::observations",
                preview_id,
                processes_counting_after_end = processes_counting_after_end(end, &starts),
                "observation preview stop readback"
            );
        }
        let health: Vec<HealthRow> = health.iter().map(health_row).collect();
        views.sort_by(|a, b| {
            (a.service_name.as_str(), a.instance_id.as_str())
                .cmp(&(b.service_name.as_str(), b.instance_id.as_str()))
        });
        let unavailable = unavailable(&health, &prefix);
        let count = |state: &str| views.iter().filter(|view| view.coverage == state).count();
        let coverage = ObservationPreviewCoverage {
            counted: count("counted"),
            reported_zero: count("reported_zero"),
            unknown: count("unknown"),
            unavailable: unavailable
                .iter()
                .map(|item| item.stream_id.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
        };
        Ok(ObservationPreviewStatus {
            preview_id: preview_id.to_owned(),
            draft_id,
            scope_id: scope.id,
            status: if counts.is_empty() {
                "no_data_yet"
            } else if now < end {
                "counting"
            } else {
                "ended"
            },
            is_final,
            complete,
            published_at,
            expires_at: overlay.expires_at,
            ended_at: overlay.ended_at,
            finalizes_at: cutoff,
            processes_reporting: processes.len(),
            outputs: outputs
                .into_iter()
                .map(|((observation_id, output), (matches, rate, processes))| {
                    ObservationPreviewRate {
                        record: record(&output),
                        observation_id,
                        output,
                        matches,
                        matches_per_second: rate,
                        processes,
                    }
                })
                .collect(),
            processes: views,
            coverage,
            unavailable,
            notes: if complete {
                NOTES.to_vec()
            } else {
                NOTES.iter().copied().chain([TRUNCATED_NOTE]).collect()
            },
        })
    }

    /// Whether the preview counts a paired definition (one with `start`), read a batch at a time.
    async fn counts_pairs(&self, scope_id: &str, preview_id: &str) -> Result<bool, Failure> {
        let ids = {
            let mut tx = self.store.begin().await?;
            let ids = tx.overlay_definition_ids(scope_id, preview_id).await?;
            tx.commit().await?;
            ids
        };
        for batch in ids.chunks(PAIR_BATCH) {
            let rows = {
                let mut tx = self.store.begin().await?;
                let rows = tx.definitions(batch).await?;
                tx.commit().await?;
                rows
            };
            for row in rows {
                let paired = super::definitions::Json::parse(&row.artifact_json)
                    .and_then(|artifact| artifact.get("definition").cloned())
                    .is_some_and(|definition| definition.get("start").is_some());
                if paired {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(event: &str, at: &str, attributes: &[(&str, &str)]) -> HealthRow {
        HealthRow {
            event: event.to_owned(),
            timestamp: at.to_owned(),
            attributes: attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn times_go_out_and_come_back_as_python_takes_them() {
        let at = |text: &str| {
            DateTime::parse_from_rfc3339(text)
                .unwrap()
                .with_timezone(&Utc)
        };
        // As Python's int(moment.timestamp() * 1000) gives them.
        assert_eq!(
            python_millis(at("2026-12-04T01:02:03.001Z")),
            1_796_346_123_001
        );
        assert_eq!(
            python_millis(at("2026-12-04T01:02:03.123456Z")),
            1_796_346_123_123
        );
        assert_eq!(
            from_python_millis(1_796_346_123_123).unwrap(),
            at("2026-12-04T01:02:03.123Z")
        );
        assert_eq!(
            health_time("2026-12-04 01:02:03.123456789").unwrap(),
            DateTime::parse_from_rfc3339("2026-12-04T01:02:03.123456Z").unwrap()
        );
    }

    #[test]
    fn python_int_reads_what_int_reads() {
        assert_eq!(python_int(" 12 "), Some(12));
        assert_eq!(python_int("1_000"), Some(1000));
        assert_eq!(python_int("-3"), Some(-3));
        for bad in ["", "1__0", "_1", "x", "1.0", "+"] {
            assert_eq!(python_int(bad), None, "{bad}");
        }
        assert_eq!(python_strip("\u{1f} a \u{a0}"), "a");
    }

    #[test]
    fn a_database_that_is_not_a_plain_identifier_is_quoted() {
        let plain = ReadScope::single("previews");
        assert!(counts_sql(&plain).contains("\nFROM previews.metrics_sum\n"));
        assert!(health_sql(&plain).contains("\nFROM previews.logs\n"));
        assert!(health_sql(&plain).contains("EventName = 'struct.observations.health.detail' AND startsWith(LogAttributes['struct.observations.condition_key'], concat('binding:', {prefix:String}))"));
        let quoted = ReadScope::single("struct-telemetry");
        assert!(counts_sql(&quoted).contains("\nFROM `struct-telemetry`.metrics_sum\n"));
        assert!(health_sql(&quoted).contains("\nFROM `struct-telemetry`.logs\n"));
    }

    #[test]
    fn records_name_what_an_output_makes() {
        assert_eq!(record("/emit/event"), "event");
        assert_eq!(record("/emit/span"), "span_start");
        assert_eq!(record("/on/1/emit/span_update"), "span_update");
        assert_eq!(record("/emit/metrics/2"), "metric_measurement");
    }

    #[test]
    fn a_condition_names_a_preview_observation_directly_or_through_representatives() {
        let prefix = "observation_preview.d.1.";
        let detail = |stream, key, sequence| {
            health(
                DETAIL_EVENT,
                "",
                &[
                    ("struct.observations.stream_id", stream),
                    ("struct.observations.condition_key", key),
                    ("struct.observations.process_sequence", sequence),
                    ("struct.observations.detail_code", "missing_argument"),
                    ("struct.observations.detail", "No order_id argument"),
                ],
            )
        };
        let rows = vec![
            detail("s2", "k2", "7"),
            detail("s1", "k1", "1"),
            // Directly, at sequence 2; the older sequence 1 is folded away.
            health(
                CONDITION_EVENT,
                "2026-12-04 00:00:02.000000000",
                &[
                    ("struct.observations.stream_id", "s1"),
                    ("struct.observations.condition_key", "k1"),
                    ("struct.observations.reason", "unsupported"),
                    ("struct.observations.code", "c1"),
                    ("struct.observations.process_sequence", "2"),
                    (
                        "struct.observations.observation_id",
                        "observation_preview.d.1.job.done",
                    ),
                ],
            ),
            health(
                CONDITION_EVENT,
                "2026-12-04 00:00:01.000000000",
                &[
                    ("struct.observations.stream_id", "s1"),
                    ("struct.observations.condition_key", "k1"),
                    ("struct.observations.reason", "recovered"),
                    ("struct.observations.process_sequence", "1"),
                    (
                        "struct.observations.observation_id",
                        "observation_preview.d.1.job.done",
                    ),
                ],
            ),
            // A whole slice, naming one of the preview's among its representatives.
            health(
                CONDITION_EVENT,
                "2026-12-04 00:00:03.000000000",
                &[
                    ("struct.observations.stream_id", "s2"),
                    ("struct.observations.condition_key", "k2"),
                    ("struct.observations.reason", "install_failed"),
                    ("struct.observations.process_sequence", "7"),
                    ("struct.observations.observation_id", ""),
                ],
            ),
            health(
                REPRESENTATIVE_EVENT,
                "2026-12-04 00:00:03.000000000",
                &[
                    ("struct.observations.stream_id", "s2"),
                    ("struct.observations.condition_key", "k2"),
                    ("struct.observations.process_sequence", "7"),
                    (
                        "struct.observations.observation_id",
                        "observation_preview.d.1.job.failed",
                    ),
                ],
            ),
            // A whole slice naming none of them: it may hold one unnamed.
            health(
                CONDITION_EVENT,
                "2026-12-04 00:00:04.000000000",
                &[
                    ("struct.observations.stream_id", "s3"),
                    ("struct.observations.condition_key", "k3"),
                    ("struct.observations.reason", "install_failed"),
                    ("struct.observations.process_sequence", "1"),
                ],
            ),
            // A resolved slice.
            health(
                CONDITION_EVENT,
                "2026-12-04 00:00:05.000000000",
                &[
                    ("struct.observations.stream_id", "s4"),
                    ("struct.observations.condition_key", "k4"),
                    ("struct.observations.reason", "recovered"),
                    ("struct.observations.process_sequence", "1"),
                ],
            ),
        ];
        let found = unavailable(&rows, prefix);
        let named: Vec<(Option<&str>, &str, &str)> = found
            .iter()
            .map(|u| {
                (
                    u.observation_id.as_deref(),
                    u.stream_id.as_str(),
                    u.reason.as_str(),
                )
            })
            .collect();
        assert_eq!(
            named,
            vec![
                (None, "s3", "install_failed"),
                (Some("job.done"), "s1", "unsupported"),
                (Some("job.failed"), "s2", "install_failed"),
            ]
        );
        assert_eq!(found[1].code.as_deref(), Some("c1"));
        assert!(found[0].detail.is_none());
        assert!(found[1].detail.is_none());
        assert_eq!(
            found[2].detail.as_ref().unwrap().detail,
            "No order_id argument"
        );
    }

    #[test]
    fn a_process_counting_late_is_one_whose_interval_began_after_the_pickup() {
        let end = DateTime::parse_from_rfc3339("2026-12-04T00:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let starts = [
            end,
            end + STOP_PICKUP,
            end + STOP_PICKUP + chrono::Duration::seconds(1),
        ];
        assert_eq!(processes_counting_after_end(end, &starts), 1);
    }
}
