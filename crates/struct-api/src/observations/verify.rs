//! `GET /observations/scopes/{scope_id}/verify`: a scope's live delivery check
//! (`ObservationVerifyService.verify_live_scope`).
//!
//! It keeps three things apart, as the hosted service does:
//!
//! 1. Whether the scope's newest publication is built (`readyRevision >= headRevision`). That says
//!    nothing of whether an SDK installed it, or delivers. The scope and its Observations are read
//!    from one revision.
//! 2. The SDKs' health conditions: the `struct.observations.health` log records of the window, a
//!    page at a time, folded per stream and condition to the record with the highest process
//!    sequence. A condition that recovered, stopped or expired is not an issue.
//! 3. What each enabled Observation captured in the window: its spans and log records (health
//!    records aside), and whether each metric its definitions declare has a sample.
//!
//! Every read is a query document run with Struct QL ([`super::telemetry`]). A read that fails is a
//! 502 that says which, never an empty answer; one ClickHouse refused for capacity is
//! `503 telemetry_query_busy`. The check has at most 90 seconds in all (less when the server's
//! request limit is shorter), and each document at most 60 seconds of what is left when it is
//! asked for. A document that runs out answers 502; the check that runs out answers 504, and so
//! does a store read still running at its end, which the store ends itself
//! (`store::reads_due_by`).
//!
//! A server in front of the router may admit each document before its first read
//! ([`admitting_documents`]). As in the hosted check, a document's seconds then count from its
//! admission: the wait for it is the check's time, not the document's. Without such a server,
//! each document reads at once.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use futures_util::stream::{self, StreamExt};
use http::header::{HeaderValue, RETRY_AFTER};
use http::StatusCode;
use serde::Serialize;
use serde_json::json;
use struct_ql::parse::{print_filter, FilterNode, Value as Literal};
use struct_ql::pyfmt::{int_text, str_repr, strip};
use struct_ql::{Json, RowValue, Timestamp};
use tokio::time::Instant;

use super::error::{Failure, ObservationError};
use super::model::{Observation, ObservationScope};
use super::service::{isoformat, Observations};
use super::telemetry::{entry, Ran, Reads};
use crate::error::ApiError;
use crate::store::telemetry::Telemetry;
use crate::time::serialize_optional_datetime;

/// The most Observations one check reports on.
pub const MAX_VERIFIED_OBSERVATIONS: usize = 25;
/// The most declared metrics one Observation's check reads.
pub const MAX_CHECKED_METRICS_PER_OBSERVATION: usize = 6;
const HEALTH_PAGE_LIMIT: i64 = 200;
const HEALTH_MAX_PAGES: usize = 5;
const SNAPSHOT_MAX_ATTEMPTS: usize = 3;
/// A scope's Observations are read in pages this long.
const OBSERVATION_PAGE: i64 = 500;
/// The whole check's time (`VERIFY_REQUEST_BUDGET_SECONDS`).
pub const VERIFY_BUDGET: Duration = Duration::from_secs(90);
/// The most one document may take of what is left.
const DOCUMENT_BUDGET: Duration = Duration::from_secs(60);
/// Observations checked at once.
const CONCURRENCY: usize = 4;
/// What Struct QL's error for a metric with no samples says. An absent metric is no failure.
const ABSENT_METRIC: &str = "has no samples of it";
const RESOLVED_HEALTH_REASONS: [&str; 3] = ["recovered", "stopped", "expired"];
pub const DETAIL_EVENT: &str = "struct.observations.health.detail";
pub const HEALTH_EVENT_NAMES: [&str; 3] = [
    "struct.observations.health",
    "struct.observations.health.representative_id",
    DETAIL_EVENT,
];
const BUSY_MESSAGE: &str = "Struct's telemetry reads are busy right now. Try again in 5 seconds.";
pub const TIMED_OUT: &str =
    "Observation verification exceeded its time budget; narrow --since or pass --observation.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthDetail {
    pub detail_code: String,
    pub detail: String,
}

impl HealthDetail {
    pub(super) fn read(get: impl Fn(&str) -> String) -> Option<Self> {
        let detail_code = get("struct.observations.detail_code");
        let detail = get("struct.observations.detail");
        (!detail_code.is_empty() && !detail.is_empty()).then_some(Self {
            detail_code,
            detail,
        })
    }
}

/// The latest unresolved SDK health condition of one stream and condition key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthIssue {
    pub stream_id: String,
    pub condition_key: String,
    pub observation_id: Option<String>,
    pub reason: String,
    pub code: Option<String>,
    #[serde(flatten)]
    pub detail: Option<HealthDetail>,
    pub process_sequence: i64,
    pub overflow_count: i64,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// One Observation's check.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationItem {
    pub observation_id: String,
    pub enabled: bool,
    pub status: &'static str,
    pub activation_expectation: &'static str,
    pub trace_count: i64,
    pub log_count: i64,
    pub metrics_seen: Vec<String>,
    pub metrics_truncated: bool,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub last_seen_at: Option<DateTime<Utc>>,
    pub health_issues: Vec<HealthIssue>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationSummary {
    pub total: usize,
    pub delivering: usize,
    pub unhealthy: usize,
    pub no_data_yet: usize,
    pub artifact_pending: usize,
    pub stopped: usize,
}

/// `ObservationScopeVerificationResponse`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeVerification {
    pub scope: ObservationScope,
    #[serde(serialize_with = "crate::time::serialize_datetime")]
    pub since: DateTime<Utc>,
    pub artifact_ready: bool,
    pub summary: VerificationSummary,
    pub process_health_issues: Vec<HealthIssue>,
    pub observations: Vec<VerificationItem>,
    pub health_truncated: bool,
    pub truncated: bool,
}

// ── Values of rows ──

/// `str(value)` of a row's value, or none for no value.
fn py_str(value: &RowValue) -> Option<String> {
    Some(match value {
        RowValue::Null => return None,
        RowValue::Str(text) | RowValue::Decimal(text) => text.clone(),
        RowValue::Int(number) => number.to_string(),
        RowValue::Float(number) => struct_ql::pyfmt::float_repr(*number),
        RowValue::Bool(true) => "True".into(),
        RowValue::Bool(false) => "False".into(),
        RowValue::DateTime(at) => at.isoformat(),
        RowValue::Bytes(bytes) => format!("{bytes:?}"),
        RowValue::Array(_) | RowValue::Map(_) => return None,
    })
}

/// `_str_attr`: an attribute's text, stripped; `""` when it has none.
fn str_attr(attributes: &RowValue, key: &str) -> String {
    entry(attributes, key)
        .and_then(py_str)
        .map(|text| strip(&text).to_owned())
        .unwrap_or_default()
}

/// `_int_attr`: an attribute read as Python's `int()` reads it, or `default` where that raises.
fn int_attr(attributes: &RowValue, key: &str, default: i64) -> i64 {
    match entry(attributes, key) {
        None | Some(RowValue::Null) | Some(RowValue::Bool(_)) => default,
        Some(RowValue::Int(number)) => i64::try_from(*number).unwrap_or(default),
        Some(RowValue::Float(number)) if number.is_finite() => number.trunc() as i64,
        Some(RowValue::Str(text)) => int_text(text)
            .ok()
            .and_then(|digits| digits.parse().ok())
            .unwrap_or(default),
        Some(_) => default,
    }
}

fn utc(at: Timestamp) -> Option<DateTime<Utc>> {
    Utc.timestamp_micros(at.unix_micros()).single()
}

/// `_parse_iso_datetime`: a time a row holds, as a UTC time.
pub fn row_time(value: Option<&RowValue>) -> Option<DateTime<Utc>> {
    match value? {
        RowValue::DateTime(at) => utc(*at),
        RowValue::Int(seconds) => i64::try_from(*seconds)
            .ok()
            .and_then(|s| Utc.timestamp_opt(s, 0).single()),
        RowValue::Float(seconds) if seconds.is_finite() => Utc
            .timestamp_micros((seconds * 1e6).round() as i64)
            .single(),
        RowValue::Str(text) if !strip(text).is_empty() => {
            let text = strip(text);
            DateTime::parse_from_rfc3339(text)
                .map(|at| at.with_timezone(&Utc))
                .ok()
                .or_else(|| {
                    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                        .ok()
                        .map(|at| at.and_utc())
                })
        }
        _ => None,
    }
}

/// `fold_active_health_issues`: the health records folded per (stream, condition key), keeping
/// the record with the highest process sequence (then the latest), and the unresolved ones split
/// into the process's own and each Observation's. A raw result's row is read inside its `fields`.
pub fn fold_active_health_issues(
    rows: &[RowValue],
) -> (Vec<HealthIssue>, HashMap<String, Vec<HealthIssue>>) {
    let mut latest: HashMap<(String, String), HealthIssue> = HashMap::new();
    let mut details = HashMap::new();
    for raw in rows {
        let row = match entry(raw, "fields") {
            Some(fields @ RowValue::Map(_)) => fields,
            _ => raw,
        };
        let Some(attributes @ RowValue::Map(_)) = entry(row, "attributes") else {
            continue;
        };
        let stream_id = str_attr(attributes, "struct.observations.stream_id");
        let condition_key = str_attr(attributes, "struct.observations.condition_key");
        if stream_id.is_empty() || condition_key.is_empty() {
            continue;
        }
        let sequence = int_attr(attributes, "struct.observations.process_sequence", -1);
        if sequence < 0 {
            continue;
        }
        if str_attr(row, "log.event_name") == DETAIL_EVENT {
            if let Some(detail) = HealthDetail::read(|key| str_attr(attributes, key)) {
                details.insert((stream_id, condition_key, sequence), detail);
            }
            continue;
        }
        let reason = str_attr(attributes, "struct.observations.reason");
        if reason.is_empty() {
            continue;
        }
        let observation_id = Some(str_attr(attributes, "struct.observations.observation_id"))
            .filter(|id| !id.is_empty());
        let code = Some(str_attr(attributes, "struct.observations.code")).filter(|c| !c.is_empty());
        let issue = HealthIssue {
            stream_id: stream_id.clone(),
            condition_key: condition_key.clone(),
            observation_id,
            reason,
            code,
            detail: None,
            process_sequence: sequence,
            overflow_count: int_attr(attributes, "struct.observations.overflow_count", 0),
            last_seen_at: row_time(entry(row, "timestamp")),
        };
        let key = (stream_id, condition_key);
        let newer = match latest.get(&key) {
            None => true,
            Some(previous) => {
                sequence > previous.process_sequence
                    || (sequence == previous.process_sequence
                        && issue.last_seen_at.unwrap_or(DateTime::<Utc>::MIN_UTC)
                            > previous.last_seen_at.unwrap_or(DateTime::<Utc>::MIN_UTC))
            }
        };
        if newer {
            latest.insert(key, issue);
        }
    }
    let mut issues: Vec<HealthIssue> = latest.into_values().collect();
    issues.sort_by(|a, b| (&a.condition_key, &a.stream_id).cmp(&(&b.condition_key, &b.stream_id)));
    let mut process = Vec::new();
    let mut by_observation: HashMap<String, Vec<HealthIssue>> = HashMap::new();
    for mut issue in issues {
        if RESOLVED_HEALTH_REASONS.contains(&issue.reason.as_str()) {
            continue;
        }
        issue.detail = details.remove(&(
            issue.stream_id.clone(),
            issue.condition_key.clone(),
            issue.process_sequence,
        ));
        match issue.observation_id.clone() {
            Some(id) => by_observation.entry(id).or_default().push(issue),
            None => process.push(issue),
        }
    }
    (process, by_observation)
}

// ── Documents ──

fn eq(key: &str, value: &str) -> FilterNode {
    FilterNode::Cmp {
        key: key.into(),
        op: "=".into(),
        value: Literal::Str(value.into()),
        negated: false,
    }
}

/// Not one of the SDK's health records.
pub fn not_health() -> FilterNode {
    FilterNode::Not(Box::new(FilterNode::In {
        key: "log.event_name".into(),
        values: HEALTH_EVENT_NAMES
            .iter()
            .map(|name| Literal::Str((*name).into()))
            .collect(),
        negated: false,
    }))
}

fn document(value: serde_json::Value) -> Json {
    Json::parse(&value.to_string()).unwrap_or(Json::Null)
}

fn range(since: &DateTime<Utc>, now: &DateTime<Utc>) -> serde_json::Value {
    json!({"start": isoformat(since), "end": isoformat(now)})
}

/// `_health_query_doc`: a page of the scope's health records.
fn health_document(
    service: &str,
    environment: &str,
    since: &DateTime<Utc>,
    now: &DateTime<Utc>,
    cursor: Option<&str>,
) -> Json {
    let filter = FilterNode::And(vec![
        FilterNode::In {
            key: "log.event_name".into(),
            values: [HEALTH_EVENT_NAMES[0], DETAIL_EVENT]
                .map(|name| Literal::Str(name.into()))
                .into(),
            negated: false,
        },
        eq("service.name", service),
        eq("resource.deployment.environment.name", environment),
    ]);
    let mut query = json!({
        "name": "health", "signal": "logs", "filter": print_filter(&filter),
        "select": ["timestamp", "log.event_name", "attributes"], "limit": HEALTH_PAGE_LIMIT,
    });
    if let Some(cursor) = cursor {
        query["cursor"] = json!(cursor);
    }
    document(json!({
        "version": "struct-condition/1", "kind": "query", "range": range(since, now),
        "result": "raw", "queries": [query],
    }))
}

/// `_observation_capture_query_doc`: an Observation's spans and log records, and the newest of each.
fn capture_document(
    observation_id: &str,
    service: &str,
    environment: &str,
    since: &DateTime<Utc>,
    now: &DateTime<Utc>,
) -> Json {
    let base = vec![
        eq("struct.observation.id", observation_id),
        eq("service.name", service),
        eq("resource.deployment.environment.name", environment),
    ];
    let traces = print_filter(&FilterNode::And(base.clone()));
    let mut log_parts = base;
    log_parts.push(not_health());
    let logs = print_filter(&FilterNode::And(log_parts));
    document(json!({
        "version": "struct-condition/1", "kind": "query", "range": range(since, now),
        "result": "scalar", "output": ["trace_count", "trace_last", "log_count", "log_last"],
        "queries": [
            {"name": "trace_count", "signal": "traces", "filter": traces, "aggregation": "count()"},
            {"name": "trace_last", "signal": "traces", "filter": traces, "aggregation": "max(timestamp)"},
            {"name": "log_count", "signal": "logs", "filter": logs, "aggregation": "count()"},
            {"name": "log_last", "signal": "logs", "filter": logs, "aggregation": "max(timestamp)"},
        ],
    }))
}

/// A metric an Observation's definitions declare: its name as queries read it, and its type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredMetric {
    pub name: String,
    pub metric_type: Option<String>,
}

/// `_metric_query_doc`: whether a declared metric has a sample in the window.
fn metric_document(
    metric: &DeclaredMetric,
    service: &str,
    environment: &str,
    since: &DateTime<Utc>,
    now: &DateTime<Utc>,
) -> Json {
    let name = metric.name.to_lowercase();
    let spec = match metric.metric_type.as_deref() {
        Some("histogram") => json!({"metric": name, "space": "avg"}),
        Some("counter") => json!({"metric": name, "time": "increase", "space": "sum"}),
        _ => json!({"metric": name, "time": "count", "space": "sum"}),
    };
    let filter = FilterNode::And(vec![
        eq("service.name", service),
        eq("resource.deployment.environment.name", environment),
    ]);
    document(json!({
        "version": "struct-condition/1", "kind": "query", "range": range(since, now),
        "result": "scalar",
        "queries": [{"name": "m", "signal": "metrics", "filter": print_filter(&filter), "metric": spec}],
    }))
}

// ── Declared metrics ──

/// `_emit_blocks`: every `emit` block of a definition, wherever one may be, in document order.
fn emit_blocks<'j>(node: &'j Json, out: &mut Vec<&'j Json>) {
    match node {
        Json::Object(items) => {
            if let Some(block @ Json::Object(_)) = node.get("emit") {
                out.push(block);
            }
            for (_, value) in items {
                emit_blocks(value, out);
            }
        }
        Json::Array(items) => {
            for value in items {
                emit_blocks(value, out);
            }
        }
        _ => {}
    }
}

/// The metrics `definitions` declare (`definition_signals`' metrics), each once by its lowercase
/// name (the name SDKs export it by), in document order, with the type it first had.
pub fn declared_metrics(definitions: &[&Json]) -> Vec<DeclaredMetric> {
    let mut found: Vec<DeclaredMetric> = Vec::new();
    for definition in definitions {
        let mut blocks = Vec::new();
        emit_blocks(definition, &mut blocks);
        for block in blocks {
            for metric in block
                .get("metrics")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
            {
                let Some(name) = metric.get("name").filter(|name| name.truthy()) else {
                    continue;
                };
                if !matches!(metric, Json::Object(_)) {
                    continue;
                }
                let name = name.py_str().to_lowercase();
                if found.iter().any(|seen| seen.name == name) {
                    continue;
                }
                found.push(DeclaredMetric {
                    name,
                    metric_type: metric.get("type").and_then(Json::as_str).map(str::to_owned),
                });
            }
        }
    }
    found
}

// ── Admission ──

/// What a document holds from its admission until its run ends.
#[async_trait]
pub trait DocumentPermit: Send {
    /// Give it back once the document's run has ended, whatever it answered. A run stopped before
    /// its end, with the rest of its check or its request, drops it instead.
    async fn release(self: Box<Self>);
}

/// What a server in front of the router may ask before each query document a check runs.
///
/// A document asks just before its first read: once the request's parameters are valid, its scope
/// and Observations were read from one revision, the document decoded and the checks its run
/// makes before reading passed. It asks once for each document it runs, however many reads the
/// document makes. Nothing else asks: not the rollup catalog's reads, the scope's or its
/// definitions', a stopped Observation, a check that finds no scope or Observation, or a document
/// that ends before reading (it does not decode, or its checks refuse it). Refused, the check
/// answers the refusal, and the documents still running stop and drop their permits. The wait for
/// a permit is the check's time: a document's own seconds start once it is admitted, and one
/// admitted after the check's deadline gives its permit back unread.
#[async_trait]
pub trait DocumentAdmission: Send + Sync {
    async fn admit(&self) -> Result<Box<dyn DocumentPermit>, ApiError>;
}

tokio::task_local! {
    static ADMISSION: Arc<dyn DocumentAdmission>;
}

/// Run `work`, a request the router answers, with each document a check runs in it admitted by
/// `admission` before its first read.
pub async fn admitting_documents<F: Future>(
    admission: Arc<dyn DocumentAdmission>,
    work: F,
) -> F::Output {
    ADMISSION.scope(admission, work).await
}

/// The permit of a document about to read; none when its request has no admission.
async fn permit() -> Result<Option<Box<dyn DocumentPermit>>, ApiError> {
    match ADMISSION.try_with(Arc::clone) {
        Ok(admission) => admission.admit().await.map(Some),
        Err(_) => Ok(None),
    }
}

// ── The check ──

/// A document's answer, as the hosted check's `run_query` gives it.
enum Answer {
    Ok(RowValue),
    /// It can't run (`ok: false` with `errors`); `absent` when a metric has no samples.
    Errors {
        errors: Vec<String>,
        absent: bool,
    },
    /// A read failed (`ok: false` with `error`).
    Error(String),
}

fn telemetry_failed(message: String) -> Failure {
    ObservationError::new(502, "telemetry_query_failed", message).into()
}

/// `_query_failure_message`.
fn failure_message(answer: &Answer, context: &str) -> String {
    match answer {
        Answer::Error(error) if !strip(error).is_empty() => format!("{context}: {}", strip(error)),
        Answer::Errors { errors, .. } if !errors.is_empty() => {
            let shown: Vec<&str> = errors.iter().take(5).map(String::as_str).collect();
            format!("{context}: {}", shown.join("; "))
        }
        _ => format!("{context}: telemetry query failed."),
    }
}

/// `_require_query_ok`: the result, or a 502 that says which read failed.
fn require_ok(answer: Answer, context: &str) -> Result<RowValue, Failure> {
    match answer {
        Answer::Ok(result) => Ok(result),
        failed => Err(telemetry_failed(failure_message(&failed, context))),
    }
}

/// `_scalar_values`: the first row's values of a scalar result.
fn scalar_values(result: &RowValue) -> Option<&RowValue> {
    match entry(result, "rows") {
        Some(RowValue::Array(rows)) => rows.first().and_then(|row| entry(row, "values")),
        _ => None,
    }
}

/// `_as_count`: a value read as a count, 0 for none.
fn as_count(value: Option<&RowValue>) -> i64 {
    match value {
        None | Some(RowValue::Null) | Some(RowValue::Bool(_)) => 0,
        Some(value) => value
            .py_float()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| f.round_ties_even().max(0.0) as i64)
            .unwrap_or(0),
    }
}

/// One check of a scope: what it reads with, and when.
struct Check<'a> {
    reads: Reads<'a>,
    now: DateTime<Utc>,
    since: DateTime<Utc>,
    /// When the whole check's time runs out.
    deadline: Instant,
}

impl Check<'_> {
    /// `run_query`: one document, with at most 60 seconds of what is left when it is asked for. A
    /// document that reads holds its permit ([`DocumentAdmission`]) from before its first read
    /// until its run ends. Its seconds count from its admission, as `run_query_document` starts
    /// its deadline inside the hosted check's gate: the wait for the permit is the check's time,
    /// and a document admitted after the check's deadline gives its permit back unread, a 504.
    async fn run(&self, document: &Json) -> Result<Answer, Failure> {
        let timed_out = || Failure::from(ApiError::text(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT));
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(timed_out());
        }
        let now = Timestamp::from_unix_micros(self.now.timestamp_micros())
            .ok_or_else(ApiError::internal)?;
        let started = self.reads.start(document, now);
        let permit = if started.reads() {
            permit().await?
        } else {
            None
        };
        if Instant::now() >= self.deadline {
            if let Some(permit) = permit {
                permit.release().await;
            }
            return Err(timed_out());
        }
        let ran = self
            .reads
            .finish(started.timed_from_now(), left.min(DOCUMENT_BUDGET))
            .await;
        if let Some(permit) = permit {
            permit.release().await;
        }
        let ran = ran.map_err(|refused| {
            tracing::error!(reason = %refused.0, "Struct QL refused an Observation verification read");
            Failure::from(ApiError::internal())
        })?;
        Ok(match ran {
            Ran::Result(value) => Answer::Ok(value),
            Ran::Raised(error) => Answer::Errors {
                absent: error.contains(ABSENT_METRIC),
                errors: vec![error],
            },
            Ran::Failed {
                logged, busy: true, ..
            } => {
                tracing::warn!(error = %logged, "an Observation verification read was refused for capacity, answered busy");
                return Err(ApiError::typed(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "telemetry_query_busy",
                    BUSY_MESSAGE,
                )
                .with_header(RETRY_AFTER, HeaderValue::from(5u32))
                .into());
            }
            Ran::Failed {
                logged,
                busy: false,
                ..
            } => {
                tracing::warn!(error = %logged, "an Observation verification read failed");
                Answer::Error("Telemetry query failed.".into())
            }
        })
    }

    /// `_fetch_health_rows`: the scope's health records, at most five pages, and whether there
    /// were more.
    async fn health_rows(
        &self,
        service: &str,
        environment: &str,
    ) -> Result<(Vec<RowValue>, bool), Failure> {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        for page in 0..HEALTH_MAX_PAGES {
            let document = health_document(
                service,
                environment,
                &self.since,
                &self.now,
                cursor.as_deref(),
            );
            let result = require_ok(
                self.run(&document).await?,
                "Observation health query failed",
            )?;
            if let Some(RowValue::Array(found)) = entry(&result, "rows") {
                rows.extend(
                    found
                        .iter()
                        .filter(|r| matches!(r, RowValue::Map(_)))
                        .cloned(),
                );
            }
            let truncated = matches!(entry(&result, "truncated"), Some(RowValue::Bool(true)));
            match entry(&result, "nextCursor") {
                Some(RowValue::Str(next)) if !next.is_empty() => {
                    if page + 1 >= HEALTH_MAX_PAGES {
                        return Ok((rows, true));
                    }
                    cursor = Some(next.clone());
                }
                _ => return Ok((rows, truncated)),
            }
        }
        Ok((rows, true))
    }
}

/// What one enabled Observation's check found.
struct Found {
    trace_count: i64,
    log_count: i64,
    last_seen_at: Option<DateTime<Utc>>,
    metrics_seen: Vec<String>,
}

impl Check<'_> {
    /// `_verify_one`'s reads for an enabled Observation.
    async fn captured(
        &self,
        observation: &Observation,
        service: &str,
        environment: &str,
        metrics: &[DeclaredMetric],
    ) -> Result<Found, Failure> {
        let document = capture_document(
            &observation.observation_id,
            service,
            environment,
            &self.since,
            &self.now,
        );
        let result = require_ok(
            self.run(&document).await?,
            &format!(
                "Capture query failed for observation {}",
                str_repr(&observation.observation_id)
            ),
        )?;
        let values = scalar_values(&result);
        let value = |name: &str| values.and_then(|v| entry(v, name));
        let trace_count = as_count(value("trace_count"));
        let log_count = as_count(value("log_count"));
        let last_seen_at = [row_time(value("trace_last")), row_time(value("log_last"))]
            .into_iter()
            .flatten()
            .max();
        let mut metrics_seen = Vec::new();
        for metric in metrics {
            let document = metric_document(metric, service, environment, &self.since, &self.now);
            let answer = self.run(&document).await?;
            let quoted = str_repr(&metric.name);
            let result = match answer {
                Answer::Error(_) => {
                    return Err(telemetry_failed(failure_message(
                        &answer,
                        &format!("Metric query failed for {quoted}"),
                    )))
                }
                // Confirmed absence across retention: no samples of this metric exist.
                Answer::Errors { absent: true, .. } => continue,
                Answer::Errors { .. } => {
                    return Err(telemetry_failed(failure_message(
                        &answer,
                        &format!("Metric query refused for {quoted}"),
                    )))
                }
                Answer::Ok(result) => result,
            };
            let seen = scalar_values(&result)
                .and_then(|values| entry(values, "m"))
                .is_some_and(|value| !matches!(value, RowValue::Null));
            if seen {
                metrics_seen.push(metric.name.to_lowercase());
            }
        }
        Ok(Found {
            trace_count,
            log_count,
            last_seen_at,
            metrics_seen,
        })
    }
}

/// `_load_consistent_observations`: the scope and the Observations to check, from one revision,
/// and whether some were left out. With `observation_id`, that one only, found on any page.
async fn consistent_observations(
    observations: &Observations,
    scope_id: &str,
    observation_id: Option<&str>,
) -> Result<(ObservationScope, Vec<Observation>, bool), Failure> {
    let stale = |failure: &Failure| matches!(failure, Failure::Observation(error) if error.code == "cursor_stale");
    for _ in 0..SNAPSHOT_MAX_ATTEMPTS {
        let scope = observations.get_scope(scope_id).await?;
        let page = match observations
            .list_observations(scope_id, None, OBSERVATION_PAGE, false)
            .await
        {
            Ok(page) => page,
            Err(failure) if stale(&failure) => continue,
            Err(failure) => return Err(failure),
        };
        if page.revision != scope.head_revision {
            continue;
        }
        let Some(wanted) = observation_id else {
            let truncated =
                page.next_cursor.is_some() || page.observations.len() > MAX_VERIFIED_OBSERVATIONS;
            let mut chosen = page.observations;
            chosen.truncate(MAX_VERIFIED_OBSERVATIONS);
            return Ok((scope, chosen, truncated));
        };
        let matched = |items: Vec<Observation>| -> Vec<Observation> {
            items
                .into_iter()
                .filter(|o| o.observation_id == wanted)
                .collect()
        };
        let mut cursor = page.next_cursor.clone();
        let found = matched(page.observations);
        if !found.is_empty() {
            return Ok((scope, found, false));
        }
        let mut went_stale = false;
        while let Some(at) = cursor.take() {
            let next = match observations
                .list_observations(scope_id, Some(&at), OBSERVATION_PAGE, false)
                .await
            {
                Ok(next) => next,
                Err(failure) if stale(&failure) => {
                    went_stale = true;
                    break;
                }
                Err(failure) => return Err(failure),
            };
            cursor = next.next_cursor.clone();
            let found = matched(next.observations);
            if !found.is_empty() {
                return Ok((scope, found, false));
            }
        }
        if went_stale {
            continue;
        }
        return Err(ObservationError::new(
            404,
            "observation_not_found",
            format!(
                "Observation {} was not found in scope {scope_id}.",
                str_repr(wanted)
            ),
        )
        .into());
    }
    Err(ObservationError::new(
        503,
        "scope_changing",
        format!(
            "Scope {scope_id} changed repeatedly while reading its published observations; retry."
        ),
    )
    .into())
}

/// `_metric_signals_by_observation`: each enabled Observation's declared metrics, at most six,
/// and whether it declares more.
async fn declared_by_observation(
    observations: &Observations,
    enabled: &[&Observation],
) -> Result<HashMap<String, (Vec<DeclaredMetric>, bool)>, Failure> {
    let ids: Vec<String> = enabled
        .iter()
        .flat_map(|o| o.versions.iter().map(|v| v.definition_id.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = {
        let mut tx = observations.store().begin().await?;
        let rows = tx.definitions(&ids).await?;
        tx.commit().await?;
        rows
    };
    let parsed: HashMap<String, Json> = rows
        .into_iter()
        .filter_map(|row| {
            let definition = Json::parse(&row.artifact_json)
                .ok()?
                .get("definition")?
                .clone();
            matches!(definition, Json::Object(_)).then_some((row.id, definition))
        })
        .collect();
    let mut out = HashMap::new();
    for observation in enabled {
        let definitions: Vec<&Json> = observation
            .versions
            .iter()
            .filter_map(|v| parsed.get(&v.definition_id))
            .collect();
        let mut metrics = declared_metrics(&definitions);
        if metrics.is_empty() {
            continue;
        }
        let truncated = metrics.len() > MAX_CHECKED_METRICS_PER_OBSERVATION;
        metrics.truncate(MAX_CHECKED_METRICS_PER_OBSERVATION);
        out.insert(observation.observation_id.clone(), (metrics, truncated));
    }
    Ok(out)
}

/// Which code an Observation's author expects it to run on: `awaiting_code` when the first line of
/// its baseline's description is `[awaiting-code]`. An overlay's description never says so.
fn activation_expectation(observation: &Observation) -> &'static str {
    let marked = ["[awaiting-code]\n", "[awaiting-code]\r\n"]
        .iter()
        .any(|line| observation.description.starts_with(line));
    if observation.baseline_revision > 0 && marked {
        "awaiting_code"
    } else {
        "current_code"
    }
}

/// What every Observation's check of one scope shares.
struct ScopeChecks<'a> {
    check: &'a Check<'a>,
    service: &'a str,
    environment: &'a str,
    artifact_ready: bool,
    process: &'a [HealthIssue],
    by_observation: &'a HashMap<String, Vec<HealthIssue>>,
    metrics: &'a HashMap<String, (Vec<DeclaredMetric>, bool)>,
}

impl ScopeChecks<'_> {
    /// `_verify_one`: one Observation's item, at its place in the answer.
    async fn one(
        &self,
        index: usize,
        observation: &Observation,
    ) -> Result<(usize, VerificationItem), Failure> {
        let activation_expectation = activation_expectation(observation);
        let issues = self
            .by_observation
            .get(&observation.observation_id)
            .cloned()
            .unwrap_or_default();
        if !observation.enabled {
            return Ok((
                index,
                VerificationItem {
                    observation_id: observation.observation_id.clone(),
                    enabled: false,
                    status: "stopped",
                    activation_expectation,
                    trace_count: 0,
                    log_count: 0,
                    metrics_seen: Vec::new(),
                    metrics_truncated: false,
                    last_seen_at: None,
                    health_issues: issues,
                },
            ));
        }
        let (declared, metrics_truncated) = self
            .metrics
            .get(&observation.observation_id)
            .cloned()
            .unwrap_or_default();
        let found = self
            .check
            .captured(observation, self.service, self.environment, &declared)
            .await?;
        let status = if !self.artifact_ready {
            "artifact_pending"
        } else if !issues.is_empty() || !self.process.is_empty() {
            "unhealthy"
        } else if found.trace_count > 0 || found.log_count > 0 || !found.metrics_seen.is_empty() {
            "delivering"
        } else {
            "no_data_yet"
        };
        Ok((
            index,
            VerificationItem {
                observation_id: observation.observation_id.clone(),
                enabled: true,
                status,
                activation_expectation,
                trace_count: found.trace_count,
                log_count: found.log_count,
                metrics_seen: found.metrics_seen,
                metrics_truncated,
                last_seen_at: found.last_seen_at,
                health_issues: issues,
            },
        ))
    }
}

/// Check a scope's Observations (or one of them) against the window `since_seconds` before
/// `now`, by `deadline` (at most [`VERIFY_BUDGET`] away): a read still running then fails its
/// document, a 502, and a document asked for or admitted after it is a 504. The caller stops the
/// whole check a moment after the deadline, a 504: a read's own end comes first, unless its
/// document's wait for admission moved that end past the deadline.
#[allow(clippy::too_many_arguments)]
pub async fn verify_scope(
    observations: &Observations,
    telemetry: &Telemetry,
    installation: &str,
    scope_id: &str,
    since_seconds: i64,
    observation_id: Option<&str>,
    now: DateTime<Utc>,
    deadline: Instant,
) -> Result<ScopeVerification, Failure> {
    let since = now - chrono::Duration::seconds(since_seconds);
    let at = Timestamp::from_unix_micros(now.timestamp_micros()).ok_or_else(ApiError::internal)?;
    let check = Check {
        reads: Reads::new(telemetry, observations.encodings(), installation, at, true).await,
        now,
        since,
        deadline,
    };
    let (scope, selected, truncated) =
        consistent_observations(observations, scope_id, observation_id).await?;
    let artifact_ready = scope.head_revision == 0
        || scope
            .ready_revision
            .is_some_and(|ready| ready >= scope.head_revision);
    let (health, health_truncated) = check
        .health_rows(&scope.service_name, &scope.environment)
        .await?;
    let (process_issues, by_observation) = fold_active_health_issues(&health);
    let enabled: Vec<&Observation> = selected.iter().filter(|o| o.enabled).collect();
    let metrics = declared_by_observation(observations, &enabled).await?;

    let checks = ScopeChecks {
        check: &check,
        service: &scope.service_name,
        environment: &scope.environment,
        artifact_ready,
        process: &process_issues,
        by_observation: &by_observation,
        metrics: &metrics,
    };
    // Four at a time; the first failure ends the check and stops the reads still running.
    let pending: Vec<_> = selected
        .iter()
        .enumerate()
        .map(|(index, observation)| checks.one(index, observation))
        .collect();
    let mut running = stream::iter(pending).buffer_unordered(CONCURRENCY);
    let mut slots: Vec<Option<VerificationItem>> = vec![None; selected.len()];
    while let Some(done) = running.next().await {
        let (index, item) = done?;
        slots[index] = Some(item);
    }
    drop(running);
    let items: Vec<VerificationItem> = slots.into_iter().flatten().collect();
    let count = |status: &str| items.iter().filter(|item| item.status == status).count();
    let summary = VerificationSummary {
        total: items.len(),
        delivering: count("delivering"),
        unhealthy: count("unhealthy"),
        no_data_yet: count("no_data_yet"),
        artifact_pending: count("artifact_pending"),
        stopped: count("stopped"),
    };
    Ok(ScopeVerification {
        scope,
        since,
        artifact_ready,
        summary,
        process_health_issues: process_issues,
        observations: items,
        health_truncated,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> RowValue {
        RowValue::Str(value.into())
    }

    fn health(
        stream: &str,
        condition: &str,
        reason: &str,
        sequence: &str,
        observation: &str,
        at: i64,
    ) -> RowValue {
        RowValue::Map(vec![
            ("id".into(), text("row")),
            (
                "fields".into(),
                RowValue::Map(vec![
                    (
                        "timestamp".into(),
                        RowValue::DateTime(Timestamp::from_unix_micros(at).unwrap()),
                    ),
                    (
                        "attributes".into(),
                        RowValue::Map(vec![
                            ("struct.observations.stream_id".into(), text(stream)),
                            ("struct.observations.condition_key".into(), text(condition)),
                            ("struct.observations.reason".into(), text(reason)),
                            (
                                "struct.observations.process_sequence".into(),
                                text(sequence),
                            ),
                            (
                                "struct.observations.observation_id".into(),
                                text(observation),
                            ),
                        ]),
                    ),
                ]),
            ),
        ])
    }

    #[test]
    fn details_only_explain_the_exact_active_report_in_either_order() {
        let detail = RowValue::Map(vec![
            ("log.event_name".into(), text(DETAIL_EVENT)),
            (
                "attributes".into(),
                RowValue::Map(vec![
                    ("struct.observations.stream_id".into(), text("s1")),
                    ("struct.observations.condition_key".into(), text("k")),
                    ("struct.observations.process_sequence".into(), text("2")),
                    ("struct.observations.detail_code".into(), text("missing")),
                    ("struct.observations.detail".into(), text("No order_id")),
                ]),
            ),
        ]);
        let mut rows = vec![
            detail,
            health("s1", "k", "refused", "2", "job", 0),
            health("s2", "k", "refused", "2", "", 0),
            health("s1", "other", "refused", "2", "", 0),
        ];
        for _ in 0..2 {
            let (process, by_id) = fold_active_health_issues(&rows);
            assert!(process.iter().all(|issue| issue.detail.is_none()));
            let issue = json!(by_id["job"][0]);
            assert_eq!(issue["detailCode"], "missing");
            assert_eq!(issue["detail"], "No order_id");
            rows.reverse();
        }
        rows.push(health("s1", "k", "refused", "3", "job", 0));
        let (_, by_id) = fold_active_health_issues(&rows);
        assert!(json!(by_id["job"][0]).get("detail").is_none());
    }

    #[test]
    fn health_folds_to_the_highest_sequence_and_leaves_resolved_conditions_out() {
        let rows = vec![
            health("s1", "c1", "queue_full", "3", "", 1_000_000),
            health("s1", "c1", "recovered", "4", "", 2_000_000),
            health("s1", "c2", "refused", " 7 ", "job.done", 1_000_000),
            health("s1", "c2", "refused", "6", "job.done", 3_000_000),
            health("s2", "c0", "broken", "1_0", "", 5_000_000),
            // Skipped: no sequence Python reads, a negative one, no reason.
            health("s3", "c3", "x", "seven", "", 0),
            health("s3", "c4", "x", "-1", "", 0),
            health("s3", "c5", " ", "1", "", 0),
        ];
        let (process, by_observation) = fold_active_health_issues(&rows);
        assert_eq!(process.len(), 1);
        assert_eq!(
            (process[0].stream_id.as_str(), process[0].process_sequence),
            ("s2", 10)
        );
        let issues = &by_observation["job.done"];
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].process_sequence, 7);
        assert_eq!(issues[0].last_seen_at.unwrap().timestamp(), 1);
    }

    #[test]
    fn declared_metrics_are_read_from_every_emit_block_once_by_lowercase_name() {
        let definition = Json::parse(
            r#"{"target": {}, "emit": {"metrics": [
                {"type": "counter", "name": "Jobs.Finished"},
                {"type": "histogram", "name": "job.seconds"},
                {"name": ""}
            ]}, "on": [{"emit": {"metrics": [{"type": "gauge", "name": "jobs.finished"},
                                             {"type": "gauge", "name": "queue.depth"}]}}]}"#,
        )
        .unwrap();
        let other = Json::parse(r#"{"emit": {"metrics": [{"name": 5}]}}"#).unwrap();
        let found = declared_metrics(&[&definition, &other]);
        let names: Vec<(&str, Option<&str>)> = found
            .iter()
            .map(|m| (m.name.as_str(), m.metric_type.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("jobs.finished", Some("counter")),
                ("job.seconds", Some("histogram")),
                ("queue.depth", Some("gauge")),
                ("5", None),
            ]
        );
    }

    #[test]
    fn the_documents_are_the_hosted_ones() {
        let now = DateTime::parse_from_rfc3339("2026-12-03T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let since = now - chrono::Duration::seconds(3600);
        let capture = capture_document("job.done", "checkout", "production", &since, &now);
        let logs = capture.get("queries").unwrap().as_array().unwrap()[2]
            .get("filter")
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            logs,
            "(struct.observation.id = 'job.done' AND service.name = 'checkout' AND \
             resource.deployment.environment.name = 'production' AND NOT log.event_name IN \
             ('struct.observations.health', 'struct.observations.health.representative_id', 'struct.observations.health.detail'))"
        );
        let page = health_document("check\"out", "prod'uction", &since, &now, Some("abc"));
        let query = &page.get("queries").unwrap().as_array().unwrap()[0];
        assert_eq!(
            query.get("filter").unwrap().as_str().unwrap(),
            "(log.event_name IN ('struct.observations.health', 'struct.observations.health.detail') AND service.name = 'check\"out' AND \
             resource.deployment.environment.name = 'prod\\'uction')"
        );
        assert_eq!(query.get("cursor").unwrap().as_str(), Some("abc"));
        assert_eq!(
            page.get("range").unwrap().get("start").unwrap().as_str(),
            Some("2026-12-03T13:00:00+00:00")
        );
    }

    #[test]
    fn counts_are_read_as_python_rounds_them() {
        assert_eq!(as_count(Some(&RowValue::Int(7))), 7);
        assert_eq!(as_count(Some(&RowValue::Float(2.5))), 2);
        assert_eq!(as_count(Some(&RowValue::Float(-3.0))), 0);
        assert_eq!(as_count(Some(&RowValue::Null)), 0);
        assert_eq!(as_count(Some(&RowValue::Bool(true))), 0);
        assert_eq!(as_count(None), 0);
    }

    /// Admissions asked, and permits given back.
    #[derive(Default)]
    struct Asked {
        admitted: std::sync::atomic::AtomicUsize,
        released: std::sync::atomic::AtomicUsize,
    }

    impl Asked {
        fn seen(&self) -> (usize, usize) {
            use std::sync::atomic::Ordering::SeqCst;
            (self.admitted.load(SeqCst), self.released.load(SeqCst))
        }
    }

    struct Admitting(Arc<Asked>);

    #[async_trait]
    impl DocumentAdmission for Admitting {
        async fn admit(&self) -> Result<Box<dyn DocumentPermit>, ApiError> {
            self.0
                .admitted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(Given(self.0.clone())))
        }
    }

    struct Given(Arc<Asked>);

    #[async_trait]
    impl DocumentPermit for Given {
        async fn release(self: Box<Self>) {
            self.0
                .released
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A document that does not decode, or that the checks its run makes before reading refuse,
    /// asks for no admission and is answered as its run alone answers it; one that reads asks once,
    /// and gives its permit back when its run ends, here with a failed read (the telemetry stores
    /// no answer for it).
    #[tokio::test]
    async fn only_a_document_that_reads_asks_for_admission() {
        let telemetry = Telemetry::for_cases(None).unwrap();
        let clock = Arc::new(crate::time::SystemClock);
        let encodings = super::super::telemetry::Encodings::new(Arc::new(
            super::super::MemoryObservations::new(clock),
        ));
        let now = Utc::now();
        let check = Check {
            reads: Reads {
                telemetry: &telemetry,
                encodings: &encodings,
                installation: "installation",
                scope: telemetry.scope().clone(),
                routing: None,
            },
            now,
            since: now - chrono::Duration::seconds(3600),
            deadline: Instant::now() + DOCUMENT_BUDGET,
        };
        let at = Timestamp::from_unix_micros(now.timestamp_micros()).unwrap();
        let undecoded =
            Json::parse(r#"{"version": "struct-condition/1", "kind": "query"}"#).unwrap();
        let refused = Json::parse(
            r#"{"version": "struct-condition/1", "kind": "query", "result": "scalar",
                "range": {"last": "1h"},
                "queries": [{"name": "A", "signal": "traces", "filter": "kind = 'server'"},
                            {"name": "B", "signal": "traces", "filter": "status = 'error'"}],
                "traceOperators": [{"name": "T", "expression": "A -> B", "aggregation": "count()"}],
                "output": "T"}"#,
        )
        .unwrap();
        let readable = Json::parse(
            r#"{"version": "struct-condition/1", "kind": "query", "result": "scalar",
                "range": {"last": "1h"},
                "queries": [{"name": "A", "signal": "logs", "aggregation": "count()"}]}"#,
        )
        .unwrap();
        let asked = Arc::new(Asked::default());
        let admission = || -> Arc<dyn DocumentAdmission> { Arc::new(Admitting(asked.clone())) };
        for document in [&undecoded, &refused] {
            let alone = check.reads.run(document, at, DOCUMENT_BUDGET).await;
            let Ok(Ran::Raised(text)) = alone else {
                panic!("not raised: {alone:?}");
            };
            match admitting_documents(admission(), check.run(document)).await {
                Ok(Answer::Errors { errors, .. }) => assert_eq!(errors, vec![text]),
                _ => panic!("{document:?} was not answered with its run's errors"),
            }
        }
        assert_eq!(asked.seen(), (0, 0));
        let alone = check.reads.run(&readable, at, DOCUMENT_BUDGET).await;
        assert!(
            matches!(alone, Ok(Ran::Failed { busy: false, .. })),
            "not a failed read: {alone:?}"
        );
        match admitting_documents(admission(), check.run(&readable)).await {
            Ok(Answer::Error(error)) => assert_eq!(error, "Telemetry query failed."),
            _ => panic!("the readable document was not answered with its failed read"),
        }
        assert_eq!(asked.seen(), (1, 1));
    }
}
