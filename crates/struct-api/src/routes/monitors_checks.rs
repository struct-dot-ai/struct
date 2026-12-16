//! What a monitor's save checks over the telemetry before anything is written, as the hosted API
//! checks it (`MonitorService._check_condition_limits` and `_check_before_save`), and what this
//! server refuses besides, before any of them:
//!
//! - [`unrunnable`]: what Struct can't check in the condition, as the evaluator finds it without a
//!   read (`not_ported_before_reading`), in the words its check fails with (`unsupported_error`). A
//!   refusal is the save's `400 invalid_condition`, and a preview's. The hosted API has no such step.
//! - [`limit_problems`]: the policy limits on what one check may read (`condition_limit_problems`):
//!   each query reads at most 12 cadences of raw rows unless a rollup serves them, and one check
//!   reads at most 5,000,000 raw rows by ClickHouse's estimate of each query's window. A refusal is
//!   the save's `400 invalid_condition`.
//! - [`check_before_save`]: one real check of the monitor about to be saved
//!   (`MonitorEvaluationService.check_before_save`), as a scheduled check runs it, under its 60-second
//!   budget. A check that does not finish refuses the save (`monitor_save_check.check_refusal`):
//!   `400 monitor_check_too_heavy`, `400 monitor_check_failed`, or `503 monitor_check_unavailable`
//!   with `Retry-After: 60`.
//! - [`query_identity`] and [`updated_query`]: what a monitor queries, so an update checks again
//!   only when that changes, or when it turns the monitor back on.
//!
//! Left out, because they exist only for the hosted service: the process's ClickHouse admission
//! (its refusals answer `monitor_check_unavailable` there; this server has no such gate, so a check
//! is never refused by one) and the AppEvent each check emits (here: a log line with its outcome and
//! time).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use http::header::{HeaderValue, RETRY_AFTER};
use http::StatusCode;
use serde_json::{json, Value};
use struct_monitor_evaluator::clock::{Clock as EvaluatorClock, SystemClock, Wall};
use struct_monitor_evaluator::event::Event;
use struct_monitor_evaluator::join::ProcessHost;
use struct_monitors::model::SOURCE_TYPE_CONDITION;
use struct_monitors::monitor_check_retry::{
    query_error_text, refused_for_capacity_text, server_code, QUERY_CAPACITY_BUSY,
};
use struct_monitors::monitor_conditions::unsupported_error;
use struct_monitors::monitor_evaluation_service::{
    condition_query_error, not_ported_before_reading,
};
use struct_monitors::monitor_results::{finite_value, MAX_RESULT_GROUPS};
use struct_ql::compile::backend::Segment;
use struct_ql::contract::Signal;
use struct_ql::errors::Fail;
use struct_ql::estimate::MonitorStatementOptions;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::monitor_conditions::{decode_condition_source, issue, EACH_NEW_ROW_HOLD_PREFIX};
use struct_ql::monitor_presets::{monitor_condition_source, MonitorRow};
use struct_ql::parse::{parse_filter, FilterNode};
use struct_ql::rollups::{route_monitor_in, Route, Routing, CANT_SERVE, RAW};
use struct_ql::scope::Words;
use struct_ql::{ConditionResult, Monitor, Timestamp};

use super::monitors_condition::AdmittedCondition;
use crate::app::App;
use crate::error::{json_response, ApiError};
use crate::store::monitoring::{MonitorRecord, Monitoring, SaveChecks};
use crate::store::telemetry::check::{self, Budget, Failure, Inputs, NotBuilt, Ran};
use crate::store::telemetry::encodings::ENCODINGS_UNAVAILABLE;
use crate::store::telemetry::estimate::{estimate_monitor, Deadline};
use crate::store::telemetry::{named_sets, Telemetry};
use crate::time::Clock;

/// The code of a save whose check took too much of what a check may use.
pub const TOO_HEAVY: &str = "monitor_check_too_heavy";
/// The code of a save whose check failed for a reason in the monitor itself.
pub const FAILED: &str = "monitor_check_failed";
/// The code of a save whose check could not run for a reason outside the monitor.
pub const UNAVAILABLE: &str = "monitor_check_unavailable";
/// How long a caller should wait before sending a refused save again (`Retry-After`).
pub const RETRY_AFTER_SECONDS: u32 = 60;
/// One check's whole budget (`CONDITION_TIME_BUDGET_SECONDS`).
pub const CHECK_BUDGET_SECONDS: f64 = 60.0;
/// How long the row estimates of the limits may take (`estimate.ESTIMATE_TIME_BUDGET_SECONDS`).
const ESTIMATE_BUDGET_SECONDS: f64 = 10.0;
/// D-10: a query may read at most this many cadences of raw rows.
const RAW_WINDOW_CADENCES: i64 = 12;
/// Raw rows are kept this many days, so older raw time reads nothing.
const RAW_RETENTION_DAYS: i64 = 30;
/// One check may read at most this many raw rows, by ClickHouse's estimate.
const MAX_RAW_ROWS_PER_CHECK: i64 = 5_000_000;
/// The cadences a monitor may use, fastest first.
const CADENCES: [(&str, i64); 6] = [
    ("1m", 60),
    ("5m", 300),
    ("15m", 900),
    ("1h", 3600),
    ("2h", 7200),
    ("6h", 21600),
];

/// The server's clock, shared: what the row estimates and the budgets are measured with.
pub(crate) struct AppClock(pub App);

impl Clock for AppClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.clock().now()
    }
}

pub(crate) fn shared_clock(app: &App) -> Arc<dyn Clock> {
    Arc::new(AppClock(app.clone()))
}

/// A time as the language reads it; none outside the times it can represent.
pub(crate) fn timestamp(at: DateTime<Utc>) -> Option<Timestamp> {
    Timestamp::from_unix_micros(at.timestamp_micros())
}

/// The server's clock now, as the language reads it.
pub(crate) fn now(app: &App) -> Result<Timestamp, Response> {
    timestamp(app.clock().now())
        .ok_or_else(|| internal("the clock is outside the times a check reads"))
}

/// A request's JSON as the language reads it: ints apart from floats, keys as they came.
pub(crate) fn to_ql(value: &Value) -> Json {
    Json::parse(&value.to_string()).unwrap_or(Json::Null)
}

/// 501 for what this server does not run as the hosted API does.
pub(crate) fn not_built(what: impl std::fmt::Display) -> Response {
    ApiError::typed(
        StatusCode::NOT_IMPLEMENTED,
        "not_built_yet",
        format!("This server does not do this yet: {what}"),
    )
    .into_response()
}

fn not_built_check(why: NotBuilt) -> Response {
    tracing::warn!(reason = %why.0, "a monitor check this server does not run");
    not_built(format_args!(
        "checking this monitor as the hosted API checks it ({}).",
        why.0
    ))
}

fn internal(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "a monitor check could not run");
    ApiError::internal().into_response()
}

/// The telemetry the checks read; none on a server built without a reader.
fn telemetry(app: &App) -> Option<&Telemetry> {
    let telemetry = app.telemetry();
    if telemetry.is_none() {
        tracing::error!("telemetry is not configured: a monitor's checks have nothing to read");
    }
    telemetry
}

// ── The refusals ──

/// Why a check took too much (`monitor_save_check._HEAVY_CODES` and the budget).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heavy {
    Timeout,
    Slow,
    Budget,
    Memory,
    Bytes,
    Rows,
}

impl Heavy {
    fn cause(self) -> &'static str {
        match self {
            Heavy::Timeout => "timed out: ClickHouse stopped a query at its time limit",
            Heavy::Slow => {
                "timed out: ClickHouse estimated that a query would run past its time limit"
            }
            Heavy::Budget => "used the whole 60 s a check may take",
            Heavy::Memory => "ran out of memory: a query needed more than the 500 MB limit",
            Heavy::Bytes => "would read more than the 10 GB a query may read",
            Heavy::Rows => "would read more rows than a query may read",
        }
    }
}

/// What a check's error makes of the save.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    TooHeavy(Heavy),
    Failed(String),
    Unavailable(&'static str),
    /// The Observation encodings couldn't be read or kept changing: unavailable, the data's place
    /// named in the reader's words.
    EncodingsUnavailable,
}

/// ClickHouse's codes for a query over the limits a scheduled check runs with.
fn heavy_code(code: u32) -> Option<Heavy> {
    match code {
        159 => Some(Heavy::Timeout),
        160 => Some(Heavy::Slow),
        241 => Some(Heavy::Memory),
        307 => Some(Heavy::Bytes),
        158 => Some(Heavy::Rows),
        _ => None,
    }
}

/// ClickHouse's codes for a server that can't take the query now, whatever the query.
fn unavailable_code(code: u32) -> Option<&'static str> {
    match code {
        202 => Some("ClickHouse is at its limit of simultaneous queries"),
        209 => Some("ClickHouse didn't answer in time"),
        210 => Some("ClickHouse couldn't be reached"),
        516 => Some("ClickHouse refused Struct's login"),
        _ => None,
    }
}

/// `_NO_ANSWER.match(text)`: the request never got an answer from ClickHouse.
fn no_answer_text(text: &str) -> bool {
    let word_end = |rest: &str| {
        rest.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    };
    if let Some(rest) = text.strip_prefix("Network Error") {
        return word_end(rest);
    }
    if let Some(rest) = text.strip_prefix("HTTP driver received HTTP status 5") {
        let mut chars = rest.chars();
        let digits = chars.by_ref().take(2).filter(char::is_ascii_digit).count();
        return digits == 2 && word_end(chars.as_str());
    }
    text.starts_with("Failed to read response data")
        || text.starts_with("Stream ended")
        || text.starts_with("Stream failed")
}

/// `monitor_save_check.classify`: what a failed check's error makes of the save. The start of the
/// text after the evaluator's prefixes decides, so a query's own text echoed later in the message
/// never does. `no_answer`: the read that failed got no answer from ClickHouse at all.
fn classify(error: &str, no_answer: bool) -> Verdict {
    let text = query_error_text(error.trim());
    if text.starts_with("the condition used its whole ") {
        return Verdict::TooHeavy(Heavy::Budget);
    }
    if text.starts_with(QUERY_CAPACITY_BUSY) {
        return Verdict::Unavailable("Struct's ClickHouse queries are at their limit");
    }
    if let Some(code) = server_code(text) {
        if code == 241 && text.contains("(total)") {
            return Verdict::Unavailable("ClickHouse is short of memory");
        }
        if refused_for_capacity_text(text) {
            return Verdict::Unavailable(if code == 241 {
                "ClickHouse is short of memory"
            } else {
                unavailable_code(code).unwrap_or("ClickHouse is overloaded")
            });
        }
        if let Some(heavy) = heavy_code(code) {
            return Verdict::TooHeavy(heavy);
        }
        if let Some(why) = unavailable_code(code) {
            return Verdict::Unavailable(why);
        }
        return Verdict::Failed(error.to_owned());
    }
    if no_answer || no_answer_text(text) {
        return Verdict::Unavailable("ClickHouse couldn't be reached");
    }
    // PostgreSQL, not the monitor.
    if text.starts_with(ENCODINGS_UNAVAILABLE) {
        return Verdict::EncodingsUnavailable;
    }
    if text.starts_with(EACH_NEW_ROW_HOLD_PREFIX) {
        return Verdict::Unavailable(
            "new log rows can't be read by ingestion time yet (IngestedAt isn't ready)",
        );
    }
    Verdict::Failed(error.to_owned())
}

const CONDITION_FIXES: &str = "narrow it to one service (a `service.name` filter), drop full-text \
     search on `body`, or filter and group only on fields the rollups keep (for logs \
     `service.name`, `severity_text`, `severity_number`, `scope.name`; for spans `service.name`, \
     `span.name`, `kind`, `status`, `http.route`, `http.response.status_code`, \
     `http.request.method`)";
const QUERY_FIXES: &str =
    "narrow it to one service, drop full-text search on `body`, or shorten its window";

fn refusal(status: StatusCode, code: &str, message: String, retryable: bool) -> Response {
    json_response(
        status,
        &json!({"detail": {"code": code, "message": message, "retryable": retryable}}),
    )
}

/// `monitor_save_check.check_refusal`: the refusal of a save whose check did not finish. `place` is
/// where the data is, in the reader's words ([`struct_ql::scope::Words::place`]).
fn check_refusal(verdict: &Verdict, source_type: &str, place: &str) -> Response {
    match verdict {
        Verdict::TooHeavy(heavy) => {
            let fixes = if source_type == "condition" {
                CONDITION_FIXES
            } else {
                QUERY_FIXES
            };
            refusal(
                StatusCode::BAD_REQUEST,
                TOO_HEAVY,
                format!(
                    "This monitor wasn't saved: its check {}. Every scheduled check runs under the \
                     same limits (30 s and 500 MB of memory per query, 60 s for the whole check), so \
                     it would fail on its schedule too. Make it lighter and save again: {fixes}.",
                    heavy.cause()
                ),
                false,
            )
        }
        Verdict::Failed(error) => refusal(
            StatusCode::BAD_REQUEST,
            FAILED,
            format!(
                "This monitor wasn't saved: its check failed, so every scheduled check would record \
                 this error instead of alerting: {}. Fix the monitor and save again.",
                error.chars().take(500).collect::<String>()
            ),
            false,
        ),
        Verdict::Unavailable(why) => unavailable_refusal(why),
        Verdict::EncodingsUnavailable => unavailable_refusal(&format!(
            "the {place}'s Observation encodings couldn't be read or kept changing"
        )),
    }
}

/// The refusal of a save whose check couldn't run right now, for `why`.
fn unavailable_refusal(why: &str) -> Response {
    let mut answer = refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        UNAVAILABLE,
        format!(
            "This monitor wasn't saved: its check couldn't run right now ({why}). Struct saves a \
             monitor only after one check finishes, and nothing was changed. Try again in a minute."
        ),
        true,
    );
    answer
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from(RETRY_AFTER_SECONDS));
    answer
}

fn outcome_code(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::TooHeavy(_) => TOO_HEAVY,
        Verdict::Failed(_) => FAILED,
        Verdict::Unavailable(_) | Verdict::EncodingsUnavailable => UNAVAILABLE,
    }
}

// ── What a monitor queries ──

/// What a save checks: the query of the monitor about to be saved (`MonitorService._query_entity`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QueryEntity {
    pub source_type: String,
    pub source_config: Value,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    pub group_by_keys: Vec<String>,
    pub threshold: Value,
}

impl QueryEntity {
    pub(crate) fn of(monitor: &MonitorRecord) -> QueryEntity {
        QueryEntity {
            source_type: monitor.source_type.clone(),
            source_config: monitor.source_config.clone(),
            evaluation_window_seconds: monitor.evaluation_window_seconds,
            cadence_seconds: monitor.cadence_seconds,
            group_by_keys: monitor.group_by_keys.clone(),
            threshold: monitor.threshold.clone(),
        }
    }
}

/// A detect leaf's comparison and tuning knobs: changing them changes what a check decides, never
/// what it reads.
const TUNING_KEYS: [&str; 4] = ["op", "value", "sensitivity", "minShareOfGroups"];

/// `monitor_save_check.query_identity`: what a monitor queries, comparable. The source and its
/// configuration, group keys and window; for a condition, its document without `policy` and
/// `presentation` and without each detect leaf's tuning, so a threshold tune is not a new query.
pub(crate) fn query_identity(query: &QueryEntity) -> Value {
    // `source_config or {}`.
    let falsy = match &query.source_config {
        Value::Null => true,
        Value::Object(object) => object.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.is_empty(),
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
    };
    let mut config = if falsy {
        json!({})
    } else {
        query.source_config.clone()
    };
    if query.source_type == "condition" {
        if let Value::Object(object) = &config.clone() {
            let mut document = object.get("condition").cloned().unwrap_or(Value::Null);
            if let Value::Object(fields) = &mut document {
                fields.remove("policy");
                fields.remove("presentation");
                if let Some(detect) = fields.get_mut("detect") {
                    let leaves: Vec<&mut Value> =
                        match detect.get("conditions").map(Value::is_array) {
                            Some(true) => match detect.get_mut("conditions") {
                                Some(Value::Array(items)) => items.iter_mut().collect(),
                                _ => Vec::new(),
                            },
                            _ => vec![detect],
                        };
                    for leaf in leaves {
                        if let Value::Object(leaf) = leaf {
                            for key in TUNING_KEYS {
                                leaf.remove(key);
                            }
                        }
                    }
                }
            }
            config = document;
        }
    }
    let mut keys = query.group_by_keys.clone();
    keys.sort();
    json!([
        query.source_type,
        config,
        keys,
        query.evaluation_window_seconds
    ])
}

// ── The one real check ──

/// Why a check stopped before it had an outcome.
enum Stop {
    /// Something this server does not run as the hosted service runs it.
    NotBuilt(NotBuilt),
    /// What the hosted service would raise out of the check (an internal error).
    Raised(String),
}

/// The check of `query` about to be saved (`check_before_save`), or a refusal. `stored_id` names the
/// saved monitor an update changes, whose bands and each-new-row cursor its check reads.
pub(crate) async fn check_before_save(
    app: &App,
    monitoring: &Monitoring,
    query: &QueryEntity,
    stored_id: Option<&str>,
) -> Result<(), Response> {
    if monitoring.save_checks == SaveChecks::Pass {
        return Ok(());
    }
    let started = Instant::now();
    let reading = telemetry(app);
    let outcome = match reading {
        None => Err(Stop::Raised("no telemetry reader".into())),
        Some(telemetry) => run_check(app, monitoring, telemetry, query, stored_id).await,
    };
    // Where the data is, in the reader's words, for a refusal that names it.
    let place = reading.map_or_else(
        || Words::installation().place,
        |telemetry| telemetry.scope().words.place.clone(),
    );
    let elapsed_ms = started.elapsed().as_millis();
    let source_type = query.source_type.as_str();
    match outcome {
        Ok(None) => {
            tracing::info!(target: "struct_api::monitors", event = "monitors.save_check", source_type, outcome = "ok", elapsed_ms = elapsed_ms as u64, "monitor save check");
            Ok(())
        }
        Ok(Some(failed)) => {
            let verdict = classify(&failed.error, failed.no_answer);
            // The refusal quotes the check's error, as the hosted API's does; the log line says
            // what failed without ClickHouse's words.
            let shown: String = failed.logged.chars().take(300).collect();
            tracing::info!(target: "struct_api::monitors", event = "monitors.save_check", source_type, outcome = outcome_code(&verdict), elapsed_ms = elapsed_ms as u64, error = %shown, "monitor save check refused");
            Err(check_refusal(&verdict, source_type, &place))
        }
        Err(Stop::NotBuilt(why)) => {
            tracing::info!(target: "struct_api::monitors", event = "monitors.save_check", source_type, outcome = "not_built_yet", elapsed_ms = elapsed_ms as u64, "monitor save check");
            Err(not_built_check(why))
        }
        Err(Stop::Raised(error)) => {
            tracing::error!(target: "struct_api::monitors", event = "monitors.save_check", source_type, outcome = UNAVAILABLE, elapsed_ms = elapsed_ms as u64, %error, "monitor save check failed to run");
            Err(check_refusal(
                &Verdict::Unavailable("an internal error stopped it"),
                source_type,
                &place,
            ))
        }
    }
}

/// The source a check of `query` runs: a condition decoded and its text checked, or a template's
/// form expanded into its preset's condition. `Ok(Err(text))`: the check's definition error.
fn check_source(query: &QueryEntity) -> Result<Result<Monitor, String>, Stop> {
    let config = to_ql(&query.source_config);
    let threshold = to_ql(&query.threshold);
    let row = MonitorRow {
        source_type: &query.source_type,
        source_config: &config,
        threshold: &threshold,
        evaluation_window_seconds: Some(query.evaluation_window_seconds),
        cadence_seconds: Some(query.cadence_seconds),
        group_by_keys: &query.group_by_keys,
    };
    let doc = match monitor_condition_source(row) {
        Ok(source) => source.document,
        Err(error) if error.raised.is_some() => {
            let class = error.raised.clone().unwrap_or_default();
            return Err(Stop::Raised(format!("{class}: {}", error.text())));
        }
        Err(error) => {
            return Ok(Err(format!(
                "Monitor definition does not compile: {}",
                error.text()
            )))
        }
    };
    let parser = check::parser();
    match struct_monitors::monitor_conditions::text_checks(&doc, &*parser) {
        struct_monitors::monitor_conditions::TextChecks::Pass => Ok(Ok(doc)),
        struct_monitors::monitor_conditions::TextChecks::DoesNotCompile(text) => {
            Ok(Err(format!("Monitor definition does not compile: {text}")))
        }
        struct_monitors::monitor_conditions::TextChecks::Unsupported(refusal) => {
            let feature = struct_monitors::monitor_conditions::not_ported(&refusal);
            Err(Stop::NotBuilt(NotBuilt(feature)))
        }
    }
}

/// An anomaly condition's stored bands for its document, read from the saved monitor `stored_id`
/// (`_condition_bands`); none for any other source.
pub(crate) async fn stored_bands(
    monitoring: &Monitoring,
    stored_id: &str,
    source_config: &Value,
) -> Result<Option<Vec<struct_ql::anomaly::AnomalyBand>>, String> {
    let config = to_ql(source_config);
    let document = config
        .get("condition")
        .filter(|c| struct_monitors::pyjson::truthy(c))
        .cloned()
        .unwrap_or_else(|| Json::Object(Vec::new()));
    let anomaly = struct_monitors::monitor_anomaly_bands::has_anomaly(&document)
        .map_err(|raised| format!("{}: {}", raised.class, raised.text))?;
    if !anomaly {
        return Ok(None);
    }
    let version = struct_monitors::monitor_anomaly_bands::band_version(&document);
    let rows = monitoring
        .store
        .anomaly_bands(stored_id, &version)
        .await
        .map_err(|e| e.to_string())?;
    let mut bands = Vec::with_capacity(rows.len());
    for row in rows {
        bands.push(struct_ql::anomaly::AnomalyBand {
            group_key: row.group_key,
            slot: row.slot,
            center: row.center,
            spread: row.spread,
            model: row.model,
            samples: row.samples,
            trained_at: timestamp(row.trained_at)
                .ok_or("a band's training time is outside the times a check reads")?,
        });
    }
    Ok(Some(bands))
}

async fn stored_cursor(
    monitoring: &Monitoring,
    stored_id: &str,
) -> Result<Option<RowCursor>, String> {
    let cursor = monitoring
        .store
        .row_cursor(stored_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(cursor.and_then(|cursor| {
        Timestamp::from_unix_micros(cursor.ingested_at_us).map(|at| RowCursor {
            ingested_at: at,
            row_hash: cursor.row_hash,
        })
    }))
}

/// `check_before_save` with `evaluate` or `evaluate_grouped` (`record_metrics=False`): the error a
/// scheduled check would record, and whether the read that failed got no answer; `None` when the
/// check finished.
/// A check's error, whether its last failed read got no answer from ClickHouse, and what a log line
/// says of it: the error itself, unless a read failed, when only that read's log text
/// ([`crate::store::telemetry::QueryReadError::logged`]), which never holds ClickHouse's words.
struct CheckError {
    error: String,
    no_answer: bool,
    logged: String,
}

impl CheckError {
    /// An error no read gave: its text is logged as it is.
    fn own(error: String) -> CheckError {
        CheckError {
            logged: error.clone(),
            error,
            no_answer: false,
        }
    }
}

async fn run_check(
    app: &App,
    monitoring: &Monitoring,
    telemetry: &Telemetry,
    query: &QueryEntity,
    stored_id: Option<&str>,
) -> Result<Option<CheckError>, Stop> {
    let doc = match check_source(query)? {
        Ok(doc) => doc,
        Err(error) => return Ok(Some(CheckError::own(error))),
    };
    let mut inputs = Inputs {
        named_sets: named_sets::of_queries(
            telemetry.named_sets(),
            &doc.queries,
            app.clock().now(),
            &*check::parser(),
        )
        .map_err(|reason| Stop::NotBuilt(NotBuilt(reason)))?,
        ..Inputs::default()
    };
    if query.source_type == "condition" {
        if let Some(id) = stored_id {
            inputs.bands = stored_bands(monitoring, id, &query.source_config)
                .await
                .map_err(Stop::Raised)?;
            if struct_ql::monitor_conditions::is_each_new_row(&to_ql(&query.source_config)) {
                inputs.cursor = stored_cursor(monitoring, id).await.map_err(Stop::Raised)?;
            }
        }
    }
    let now = timestamp(app.clock().now())
        .ok_or_else(|| Stop::Raised("the clock is outside the times a check reads".into()))?;
    if doc.mode == "each_new_row" {
        if let Some(held) = check::ingested_at_not_ready(telemetry).await {
            return Ok(Some(CheckError {
                error: held.error,
                no_answer: false,
                logged: held.logged,
            }));
        }
    }
    let routing = Routing {
        catalog: telemetry.rollup_catalog().await,
        now,
    };
    let deadline = Deadline::new(shared_clock(app), CHECK_BUDGET_SECONDS);
    let ran = check::run(
        telemetry,
        doc,
        now,
        routing,
        inputs,
        Budget {
            own: &deadline,
            outer: None,
        },
    )
    .await
    .map_err(Stop::NotBuilt)?;
    let (result, failure, logged) = match ran {
        Ran::Raised { text, logged } => {
            let error = format!("The condition check failed: {text}");
            return Ok(Some(CheckError {
                logged: logged
                    .map(|logged| format!("The condition check failed: {logged}"))
                    .unwrap_or_else(|| error.clone()),
                error,
                no_answer: false,
            }));
        }
        Ran::Done {
            result,
            failure,
            logged,
            ..
        } => (result, failure, logged),
    };
    if let Some(error) = &result.error {
        let error = condition_query_error(error);
        return Ok(Some(CheckError {
            logged: logged.unwrap_or_else(|| error.clone()),
            error,
            no_answer: failure == Some(Failure::NoAnswer),
        }));
    }
    Ok(mapping_error(&result, &query.group_by_keys).map(CheckError::own))
}

/// What `_evaluate_condition` or `_evaluate_condition_grouped` makes an error of, in a result that
/// read without one: groups the monitor doesn't have, too many groups, or a value that isn't finite.
pub(crate) fn mapping_error(result: &ConditionResult, keys: &[String]) -> Option<String> {
    if keys.is_empty() {
        if result.groups.iter().any(|g| !g.key.is_empty()) {
            return Some(
                "The condition returned grouped results, but the monitor has no group keys.".into(),
            );
        }
        let group = result.groups.first()?;
        if group.missing {
            return None;
        }
        return finite_value(group.value).err();
    }
    if result.groups.len() > MAX_RESULT_GROUPS {
        return Some(format!(
            "The condition returned more than {MAX_RESULT_GROUPS} groups; narrow its filter or groupBy."
        ));
    }
    let wanted: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    for group in &result.groups {
        let labels: BTreeSet<&str> = group.labels.iter().map(|(k, _)| k.as_str()).collect();
        if labels != wanted {
            return Some("The condition's groups don't match the monitor's group keys.".into());
        }
        if let Err(error) = finite_value(group.value) {
            return Some(error);
        }
    }
    None
}

// ── Updates ──

/// `_may_change_query`: whether an update could change what a monitor queries or turn it on.
pub(crate) fn may_change_query(
    enabled: Option<bool>,
    source_type: bool,
    source_config: bool,
    group_by_keys: bool,
    window: bool,
    cadence: bool,
) -> bool {
    enabled == Some(true) || source_type || source_config || group_by_keys || window || cadence
}

/// `_updated_query`: the monitor's query after an update, when the update needs a check: it is
/// enabled afterwards, and either what it queries changes or it is turned back on.
pub(crate) fn updated_query(
    existing: &MonitorRecord,
    changed: &QueryEntity,
    enabled_after: bool,
    turned_on: bool,
) -> Option<QueryEntity> {
    if !enabled_after {
        return None;
    }
    if !turned_on && query_identity(changed) == query_identity(&QueryEntity::of(existing)) {
        return None;
    }
    Some(changed.clone())
}

// ── What Struct can't check ──

/// This server's clock as the evaluator's host reads it ([`unrunnable`]): the date it reads a named
/// set's members on. Its waits are the system's; nothing a save asks waits.
struct HostClock {
    app: App,
    waits: SystemClock,
}

impl EvaluatorClock for HostClock {
    fn monotonic(&self) -> f64 {
        self.waits.monotonic()
    }

    fn now(&self) -> Wall {
        self.app.clock().now()
    }

    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()> {
        self.waits.sleep(seconds)
    }

    fn wait<'a>(&'a self, event: &'a Event, seconds: f64) -> BoxFuture<'a, bool> {
        self.waits.wait(event, seconds)
    }
}

/// What Struct can't check in a condition a save or a preview admitted (a template's form as the
/// condition it expands to, which its checks decode): the refusal a check of it would fail on before
/// its first read (`not_ported_before_reading`), asked as the evaluator asks it, with its host (the
/// named sets of the timeline it embeds, on this server's clock, in the scope its telemetry reader
/// reads in) and its parser. One `path: problem; fix` line whose problem is the error that check
/// fails with (`unsupported_error`), what a monitor saved before shows as its last error; none when
/// a check of the condition would read. The hosted API has no such step.
///
/// None, too, on a standalone server without a telemetry reader: built on `struct_monitors`'
/// standalone root, the check is bound to the scope of the server's reader, and without one there is
/// none to bind, so the save or preview goes on to [`limit_problems`] as for a condition Struct can
/// check.
pub(crate) fn unrunnable(
    app: &App,
    admitted: &AdmittedCondition,
) -> Result<Option<String>, Response> {
    let monitor = struct_monitors::model::Monitor {
        source_type: SOURCE_TYPE_CONDITION.into(),
        source_config: to_ql(&admitted.source_config),
        threshold: to_ql(admitted.threshold.as_ref().unwrap_or(&json!({}))),
        evaluation_window_seconds: admitted.evaluation_window_seconds,
        cadence_seconds: admitted.cadence_seconds,
        group_by_keys: to_ql(&json!(admitted.group_by_keys)),
        ..struct_monitors::model::Monitor::unsaved(now(app)?)
    };
    let clock = HostClock {
        app: app.clone(),
        waits: SystemClock::new(),
    };
    let host = ProcessHost::new(
        Arc::new(clock),
        app.telemetry()
            .and_then(|telemetry| named_sets::evaluator_timeline(telemetry.named_sets())),
    )
    .with_read_scope(app.telemetry().map(|telemetry| telemetry.scope().clone()));
    Ok(
        not_ported_before_reading(&monitor, &check::parser(), &host).map(|refusal| {
            issue(
                "condition",
                &unsupported_error(&refusal),
                "write the condition without it",
            )
        }),
    )
}

// ── The policy limits ──

/// `condition_limit_problems`: the policy limits' problems for saving or previewing the condition
/// `source_config` holds (`{"condition": ...}`), one `path: problem; fix` line each.
pub(crate) async fn limit_problems(
    app: &App,
    monitoring: &Monitoring,
    source_config: &Value,
) -> Result<Vec<String>, Response> {
    if monitoring.save_checks == SaveChecks::Pass {
        return Ok(Vec::new());
    }
    let Some(telemetry) = telemetry(app) else {
        return Err(ApiError::internal().into_response());
    };
    let doc = decode_condition_source(&to_ql(source_config))
        .map_err(|error| {
            internal(format_args!(
                "an admitted condition does not decode: {error}"
            ))
        })?
        .document;
    let parser = check::parser();
    let now = now(app)?;
    let catalog = telemetry.rollup_catalog().await;
    let routes = match route_monitor_in(
        &doc,
        now,
        Some(&catalog),
        None,
        &*parser,
        &telemetry.scope().words,
    ) {
        Ok(routes) => routes,
        Err(Fail::Refused(refusal)) => return Err(not_built_check(NotBuilt(refusal.to_string()))),
        Err(other) => {
            return Err(internal(format_args!(
                "routing a monitor failed: {other:?}"
            )))
        }
    };
    let problems = check_limits(&doc, &routes);
    if !problems.is_empty() {
        return Ok(problems);
    }
    let options = MonitorStatementOptions {
        scope: telemetry.scope().clone(),
        rollups: Some(Routing { catalog, now }),
        named_sets: named_sets::of_queries(
            telemetry.named_sets(),
            &doc.queries,
            app.clock().now(),
            &*parser,
        )
        .map_err(|reason| not_built_check(NotBuilt(reason)))?,
    };
    let estimates = estimate_monitor(
        shared_clock(app),
        telemetry,
        &doc,
        now,
        options,
        parser.clone(),
        ESTIMATE_BUDGET_SECONDS,
    )
    .await
    .map_err(|refusal| not_built_check(NotBuilt(refusal.to_string())))?;
    let raw_rows: Vec<(String, Option<i64>)> = estimates
        .into_iter()
        .map(|(name, estimate)| (name, estimate.map(|e| e.raw_rows)))
        .collect();
    check_row_budget(&doc, &raw_rows, &routes).map_err(not_built_check)
}

fn cadence_seconds(cadence: &str) -> i64 {
    CADENCES
        .iter()
        .find(|(name, _)| *name == cadence)
        .map_or(0, |(_, seconds)| *seconds)
}

/// `limits._text`: whole days, hours or minutes, else seconds.
fn duration_text(seconds: i64) -> String {
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if seconds % size == 0 {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

/// `limits._length`: whole minutes and hours, rounded up to the second below a minute.
fn length_text(seconds: f64) -> String {
    let whole = seconds.ceil() as i64;
    if whole < 60 {
        return format!("{whole}s");
    }
    let (hours, rest) = ((whole / 60) / 60, (whole / 60) % 60);
    let mut out = String::new();
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if rest > 0 || hours == 0 {
        out.push_str(&format!("{rest}m"));
    }
    out
}

fn slower_cadence(raw_seconds: f64) -> Option<&'static str> {
    let needed = (raw_seconds / RAW_WINDOW_CADENCES as f64).ceil() as i64;
    CADENCES
        .iter()
        .find(|(_, seconds)| *seconds >= needed)
        .map(|(name, _)| *name)
}

/// `limits._raw_seconds`: how much of a route's span reads raw rows, within raw retention.
fn raw_seconds(route: &Route) -> f64 {
    let kept_from = route.span.end.unix_micros() - RAW_RETENTION_DAYS * 86_400 * 1_000_000;
    route
        .segments
        .iter()
        .filter(|s: &&Segment| s.source == RAW)
        .map(|s| {
            let start = s.span.start.unix_micros().max(kept_from);
            ((s.span.end.unix_micros() - start) as f64 / 1e6).max(0.0)
        })
        .sum()
}

/// Each distinct reason, in order.
fn reasons<'a>(routes: impl Iterator<Item = Option<&'a Route>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for route in routes.flatten() {
        if let Some(reason) = route.reason.as_ref().filter(|r| !r.is_empty()) {
            if !out.contains(reason) {
                out.push(reason.clone());
            }
        }
    }
    out
}

fn route_of<'a>(routes: &'a [Route], name: &str) -> Option<&'a Route> {
    routes.iter().rev().find(|route| route.query == name)
}

/// `limits._problem`.
fn problem(
    names: &[&str],
    window: &str,
    cadence_text: &str,
    cadence: i64,
    window_seconds: i64,
    routes: &[Option<&Route>],
) -> (String, String) {
    let limit = duration_text(RAW_WINDOW_CADENCES * cadence);
    let mut message = format!(
        "{} {} raw rows over a {window} window",
        names.join(" and "),
        if names.len() == 1 { "reads" } else { "read" }
    );
    let reasons = reasons(routes.iter().copied());
    if !reasons.is_empty() {
        message.push_str(&format!(" (raw because {})", reasons.join("; ")));
    }
    message.push_str(&format!(
        "; a raw window may be at most {RAW_WINDOW_CADENCES} × cadence ({limit} at {cadence_text})"
    ));
    let mut fix = match slower_cadence(window_seconds as f64) {
        Some(slower) => {
            format!("raise cadence to at least {slower}, or shorten the window to at most {limit}")
        }
        None => {
            let (slowest, seconds) = CADENCES[CADENCES.len() - 1];
            format!(
                "shorten the window to at most {} with cadence {slowest}",
                duration_text(RAW_WINDOW_CADENCES * seconds)
            )
        }
    };
    if reasons.iter().any(|r| r.contains(CANT_SERVE)) {
        fix.push_str(", or change what keeps the rollup from serving it (the reason above)");
    }
    (message, fix)
}

/// `limits._partly_raw_problem`.
fn partly_raw_problem(
    name: &str,
    window: &str,
    raw: f64,
    route: &Route,
    cadence_text: &str,
    cadence: i64,
) -> (String, String) {
    let limit = duration_text(RAW_WINDOW_CADENCES * cadence);
    let message = format!(
        "{name} reads {} of its {window} window from raw rows ({} {} the rest); raw rows may cover \
         at most {RAW_WINDOW_CADENCES} × cadence ({limit} at {cadence_text})",
        length_text(raw),
        route.rollups.join(" and "),
        if route.rollups.len() == 1 {
            "holds"
        } else {
            "hold"
        }
    );
    let shorten = format!("shorten the window so that at most {limit} of it reads raw rows");
    let fix = match slower_cadence(raw) {
        Some(slower) => format!("raise cadence to at least {slower}, or {shorten}"),
        None => shorten,
    };
    (message, fix)
}

/// `limits.check_limits` for a monitor: each query reads at most 12 cadences of raw rows; a rollup
/// lifts that only for the time it serves.
fn check_limits(doc: &Monitor, routes: &[Route]) -> Vec<String> {
    let cadence = cadence_seconds(&doc.cadence);
    let limit = RAW_WINDOW_CADENCES * cadence;
    let mut shared: Vec<&str> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for q in &doc.queries {
        let Some(window) = q.window.as_ref().or(doc.window.as_ref()) else {
            continue;
        };
        let route = route_of(routes, &q.name);
        if let Some(route) = route.filter(|r| r.source != RAW) {
            let raw = raw_seconds(route);
            if raw > limit as f64 {
                let path = if q.window.is_some() {
                    format!("queries[{}].window", q.name)
                } else {
                    "window".to_owned()
                };
                let (message, fix) =
                    partly_raw_problem(&q.name, window.text(), raw, route, &doc.cadence, cadence);
                out.push(issue(&path, &message, &fix));
            }
            continue;
        }
        if window.seconds() <= limit {
            continue;
        }
        if q.window.is_none() {
            shared.push(&q.name);
            continue;
        }
        let (message, fix) = problem(
            &[q.name.as_str()],
            window.text(),
            &doc.cadence,
            cadence,
            window.seconds(),
            &[route],
        );
        out.push(issue(
            &format!("queries[{}].window", q.name),
            &message,
            &fix,
        ));
    }
    if let (false, Some(window)) = (shared.is_empty(), doc.window.as_ref()) {
        let routes_for: Vec<Option<&Route>> =
            shared.iter().map(|name| route_of(routes, name)).collect();
        let (message, fix) = problem(
            &shared,
            window.text(),
            &doc.cadence,
            cadence,
            window.seconds(),
            &routes_for,
        );
        out.insert(0, issue("window", &message, &fix));
    }
    out
}

/// A number with Python's `{:,}` thousands separators.
fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// `limits._one_service`: the filter keeps one service, alone or in an AND.
fn one_service(node: &FilterNode) -> bool {
    match node {
        FilterNode::Cmp {
            key, op, negated, ..
        } => key == "service.name" && op == "=" && !negated,
        FilterNode::And(items) => items.iter().any(one_service),
        _ => false,
    }
}

/// `limits._searches_body`: a bare text search or any test of `body`.
fn searches_body(node: &FilterNode) -> bool {
    match node {
        FilterNode::FullText { .. } => true,
        FilterNode::And(items) | FilterNode::Or(items) => items.iter().any(searches_body),
        FilterNode::Not(item) => searches_body(item),
        FilterNode::Cmp { key, .. }
        | FilterNode::Between { key, .. }
        | FilterNode::In { key, .. }
        | FilterNode::InCatalog { key, .. }
        | FilterNode::InQuery { key, .. }
        | FilterNode::Exists { key, .. }
        | FilterNode::Func { key, .. } => key == "body",
    }
}

/// `limits.check_row_budget`: the raw row budget for one check. A query whose estimate failed
/// doesn't count.
fn check_row_budget(
    doc: &Monitor,
    raw_rows: &[(String, Option<i64>)],
    routes: &[Route],
) -> Result<Vec<String>, NotBuilt> {
    let counted: Vec<(&str, i64)> = doc
        .queries
        .iter()
        .filter_map(|q| {
            raw_rows
                .iter()
                .rev()
                .find(|(name, _)| *name == q.name)
                .and_then(|(_, rows)| *rows)
                .filter(|rows| *rows > 0)
                .map(|rows| (q.name.as_str(), rows))
        })
        .collect();
    let total: i64 = counted.iter().map(|(_, rows)| rows).sum();
    if total <= MAX_RAW_ROWS_PER_CHECK {
        return Ok(Vec::new());
    }
    let mut names = counted.clone();
    names.sort_by_key(|(_, rows)| -rows);
    let (path, reads) = match names.as_slice() {
        [(name, _)] => (
            format!("queries[{name}]"),
            format!("{name} reads about {} raw rows per check", thousands(total)),
        ),
        _ => {
            let each: Vec<String> = names
                .iter()
                .map(|(name, rows)| format!("{name} about {}", thousands(*rows)))
                .collect();
            (
                "queries".to_owned(),
                format!(
                    "the queries read about {} raw rows per check ({})",
                    thousands(total),
                    each.join(", ")
                ),
            )
        }
    };
    let reasons = reasons(names.iter().map(|(name, _)| route_of(routes, name)));
    let mut message = format!("{reads}, by ClickHouse's estimate");
    if !reasons.is_empty() {
        message.push_str(&format!(" (raw because {})", reasons.join("; ")));
    }
    message.push_str(&format!(
        "; one check may read at most {}",
        thousands(MAX_RAW_ROWS_PER_CHECK)
    ));
    let mut filters = Vec::new();
    for q in doc
        .queries
        .iter()
        .filter(|q| counted.iter().any(|(name, _)| *name == q.name))
    {
        let filter = match q.filter.as_deref() {
            Some(text) if !text.is_empty() => Some(
                parse_filter(text)
                    .map_err(|_| NotBuilt(format!("reading the filter of query {}", q.name)))?,
            ),
            _ => None,
        };
        filters.push((q.signal, filter));
    }
    let mut hints = Vec::new();
    if !filters
        .iter()
        .all(|(_, f)| f.as_ref().is_some_and(one_service))
    {
        hints.push("narrow it to one service (service.name = '<service>')");
    }
    if filters
        .iter()
        .any(|(signal, f)| *signal == Signal::Logs && f.as_ref().is_some_and(searches_body))
    {
        hints.push("drop the body filter or full-text search");
    }
    hints.push("filter and group only on fields the rollups keep so a rollup serves it");
    let fix = match hints.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{}, or {last}", rest.join(", ")),
        Some((last, _)) => (*last).to_owned(),
        None => String::new(),
    };
    Ok(vec![issue(
        &path,
        &message,
        &format!("{fix}; a shorter window reads fewer rows too"),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_error_is_classified_by_its_first_words() {
        let timeout = "The condition's query timed out: a query failed: Received ClickHouse \
             exception, code: 159, server response: Code: 159. DB::Exception: Timeout exceeded";
        assert_eq!(classify(timeout, false), Verdict::TooHeavy(Heavy::Timeout));
        let memory = "a query failed: Received ClickHouse exception, code: 241, server response: \
             Code: 241. DB::Exception: Query memory limit exceeded: would use 1.00 GiB";
        assert_eq!(classify(memory, false), Verdict::TooHeavy(Heavy::Memory));
        let total = "a query failed: Received ClickHouse exception, code: 241, server response: \
             Code: 241. DB::Exception: (total) memory limit exceeded";
        assert_eq!(
            classify(total, false),
            Verdict::Unavailable("ClickHouse is short of memory")
        );
        let busy = "a query failed: Received ClickHouse exception, code: 202, server response: \
             Code: 202. DB::Exception: Too many simultaneous queries.";
        assert_eq!(
            classify(busy, false),
            Verdict::Unavailable("ClickHouse is at its limit of simultaneous queries")
        );
        let unknown = "a query failed: Received ClickHouse exception, code: 47, server response: \
             Code: 47. DB::Exception: Unknown identifier";
        assert_eq!(classify(unknown, false), Verdict::Failed(unknown.into()));
        assert_eq!(
            classify("a query failed: Network Error: reset", false),
            Verdict::Unavailable("ClickHouse couldn't be reached")
        );
        assert_eq!(
            classify("a query failed: error sending request", true),
            Verdict::Unavailable("ClickHouse couldn't be reached")
        );
        assert_eq!(
            classify(
                "a query failed: HTTP driver received HTTP status 503 x",
                false
            ),
            Verdict::Unavailable("ClickHouse couldn't be reached")
        );
        assert_eq!(
            classify(
                "a query failed: the condition used its whole 60 s time budget; x",
                false
            ),
            Verdict::TooHeavy(Heavy::Budget)
        );
        // A query's own text echoed later never decides.
        let echoed = "The condition check failed: query 'A': Code: 159 TIMEOUT_EXCEEDED";
        assert_eq!(classify(echoed, false), Verdict::Failed(echoed.into()));
    }

    #[test]
    fn a_threshold_tune_keeps_the_query_identity() {
        let query = |value: f64, window: i64| QueryEntity {
            source_type: "condition".into(),
            source_config: json!({"condition": {"window": "5m", "detect": {"kind": "threshold",
                "on": "A", "op": ">", "value": value}, "policy": {"x": 1}}, "preset": null}),
            evaluation_window_seconds: window,
            cadence_seconds: 60,
            group_by_keys: vec!["b".into(), "a".into()],
            threshold: json!({}),
        };
        assert_eq!(
            query_identity(&query(5.0, 300)),
            query_identity(&query(9.0, 300))
        );
        assert_ne!(
            query_identity(&query(5.0, 300)),
            query_identity(&query(5.0, 600))
        );
        let compound = |op: &str| QueryEntity {
            source_config: json!({"condition": {"detect": {"kind": "all", "conditions": [
                {"kind": "threshold", "on": "A", "op": op, "value": 1}]}}}),
            ..query(1.0, 300)
        };
        assert_eq!(
            query_identity(&compound(">")),
            query_identity(&compound("<"))
        );
    }

    #[test]
    fn lengths_and_numbers_are_written_as_the_hosted_limits_write_them() {
        assert_eq!(length_text(42_600.0), "11h50m");
        assert_eq!(length_text(59.2), "1m");
        assert_eq!(length_text(30.0), "30s");
        assert_eq!(length_text(7200.0), "2h");
        assert_eq!(duration_text(720), "12m");
        assert_eq!(duration_text(43_200), "12h");
        assert_eq!(duration_text(259_200), "3d");
        assert_eq!(thousands(5_000_000), "5,000,000");
        assert_eq!(slower_cadence(86_400.0), Some("2h"));
        assert_eq!(slower_cadence(400_000.0), None);
    }
}
