//! SLOs: a target share of good requests to one service over a rolling window, and the fast and
//! slow burn alerts each one owns ([`super::slos_alerts`]).
//!
//! Seven operations under `/api/slos`, which no router serves yet ([`routes`]): the list, one
//! SLO's detail, a draft's preview, a dashboard panel's read, create, change and delete. Reading
//! one, or previewing a draft, takes a key that reads monitors; making or changing one, a key that
//! writes them; deleting one, the administrator key. The handlers can refuse a request with:
//!
//! - `400 invalid_slo`: a definition that can't be stored or read, or one SLO more than an
//!   installation may have ([`MAX_SLOS`]);
//! - `409 slo_name_taken`, and `409 slo_busy` while another change of the same SLO is saved (a
//!   change never waits: [`crate::store::slos::SloStore::write_lock`]);
//! - `404 SLO not found`;
//! - a monitor route's refusal of one of the SLO's alerts, as that route gave it.
//!
//! Reads answer 200 when the telemetry can't be read, with the read's `error`
//! ([`super::slos_reads`]).

use std::sync::{Arc, OnceLock};

use axum::response::{IntoResponse, Response};
use chrono::{DateTime, TimeDelta, Utc};
use futures_util::StreamExt;
use http::{Method, StatusCode};
use serde::Serialize;
use serde_json::{json, Map, Value};
use struct_ql::pyfmt::py_round;

use super::monitors_body::MAX_MONITOR_NOTIFICATION_GROUPS;
use super::monitors_fields::{int_bounds, lax_bool, lax_float, lax_int, literal, optional};
use super::monitors_receivers::py_strip;
use super::monitors_view::{listed_firing_view, FiringView};
use super::slos_alerts::{
    default_severity, definition_of, lock_lost, lock_refused, owned_by_slo, store_failed,
    under_lock, AlertSettings, Failed, Owned, Undo, UndoRun, Writes, DELETE_FAILED,
    PUT_BACK_FAILED, UNDO_CREATE_FAILED,
};
use super::slos_budget::{
    budget_series, burn_series, burns_at, exhausted_in, first_counted, floor_to, numbers,
    preview_numbers, window_start, window_step, Firing, Step, BURN_STEP, PREVIEW_DAYS,
};
use super::slos_burn::{
    checked_definition, BurnAlert, Definition, Indicator, Refused, ALERTS, SLOW,
};
use super::slos_reads::{ReadFailed, Reader};
use super::{Built, Declares};
use crate::auth::Scope;
use crate::contract::Credential;
use crate::error::ApiError;
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{FiringQuery, MonitorRecord, Monitoring};
use crate::store::slos::{SloChange, SloRecord, SloStoreError, Slos};
use crate::store::telemetry::Telemetry;
use crate::time::{serialize_datetime, serialize_optional_datetime};
use crate::validation::{self as v, Issues, Path};

/// How many SLOs an installation may have: each owns two monitors.
pub(crate) const MAX_SLOS: usize = 100;
/// How many SLOs' numbers a list reads at once.
const READS_AT_ONCE: usize = 4;
/// How far back an SLO's detail lists its alerts' firings, and at most how many.
const FIRINGS_DAYS: i64 = 30;
const FIRINGS_LIMIT: u64 = 100;
/// How many routes an SLO's detail names as using the most budget.
const ROUTES_LIMIT: usize = 5;
/// Both alerts send to the SLO's groups, so it has as many as one monitor may.
const MAX_SLO_GROUPS: usize = MAX_MONITOR_NOTIFICATION_GROUPS;

const NOT_FOUND: &str = "SLO not found";
const BUSY: &str = "Another change to this SLO is being saved. Try again in a moment.";
const NAME_ONE: &str = "Name one SLO (sloId) or one service (service).";
const SEVERITIES: [&str; 3] = ["info", "warning", "critical"];
const NO_DATA_BEHAVIORS: [&str; 3] = ["ignore", "resolve", "alert"];
const INDICATORS: [&str; 2] = ["availability", "latency"];
const WINDOWS: [i64; 3] = [7, 30, 90];

type Refusal = Response;

fn refused(error: ApiError) -> Refusal {
    error.into_response()
}

fn invalid(message: impl Into<String>) -> Refusal {
    refused(ApiError::typed(
        StatusCode::BAD_REQUEST,
        "invalid_slo",
        message,
    ))
}

fn name_taken(name: &str) -> Refusal {
    refused(ApiError::typed(
        StatusCode::CONFLICT,
        "slo_name_taken",
        format!("Another SLO is named {name}."),
    ))
}

/// 409 while another change of the SLO holds its write lock: nothing was written.
pub(crate) fn busy() -> Refusal {
    refused(ApiError::typed(StatusCode::CONFLICT, "slo_busy", BUSY))
}

fn not_found() -> Refusal {
    refused(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND))
}

fn failed(failed: Failed) -> Refusal {
    match failed {
        Failed::NotFound => not_found(),
        Failed::NameTaken(name) => name_taken(&name),
        Failed::Dropped => refused(ApiError::internal()),
        Failed::Answer(answer) => answer,
    }
}

fn definition_refused(refusal: Refused) -> Refusal {
    match refusal {
        Refused::Invalid(message) => invalid(message),
        Refused::Unparsed(reason) => refused(ApiError::typed(
            StatusCode::NOT_IMPLEMENTED,
            "not_built_yet",
            format!("This server does not do this yet: reading this filter as the hosted API does: {reason}"),
        )),
    }
}

fn ok<T: Serialize>(status: StatusCode, answer: &T) -> Result<Response, Refusal> {
    Ok(crate::error::json_response(status, answer))
}

fn slos_of(ctx: &Ctx) -> Result<Slos, Refusal> {
    ctx.app.slos().cloned().ok_or_else(|| {
        tracing::error!("SLOs are not configured: the server was built without their store");
        refused(ApiError::internal())
    })
}

fn monitoring_of(ctx: &Ctx) -> Result<Monitoring, Refusal> {
    ctx.app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        refused(ApiError::internal())
    })
}

fn telemetry_of(ctx: &Ctx) -> Result<&Telemetry, Refusal> {
    ctx.app.telemetry().ok_or_else(|| {
        tracing::error!("telemetry is not configured: the server was built without its reader");
        refused(ApiError::internal())
    })
}

fn reader(ctx: &Ctx) -> Result<Reader<'_>, Refusal> {
    Ok(Reader {
        telemetry: telemetry_of(ctx)?,
        installation: &ctx.app.config().installation_id,
    })
}

/// Now, to the minute: what every read of one request ends at.
fn now_of(ctx: &Ctx) -> DateTime<Utc> {
    floor_to(ctx.app.clock().now(), 60)
}

fn writes(ctx: &Ctx, slos: Slos, monitoring: Monitoring) -> Result<Writes, Refusal> {
    Ok(Writes {
        app: ctx.app.clone(),
        caller: ctx.caller().map_err(refused)?.clone(),
        channel: ctx.channel,
        request_timeout: ctx.request_timeout,
        slos,
        monitoring,
    })
}

// ── Bodies ──

/// What an SLO counts and aims for, as a body gives it.
#[derive(Debug, Clone)]
struct DefinitionBody {
    service: String,
    filter: Option<String>,
    indicator: String,
    latency_threshold_ms: Option<i64>,
    target_thousandths: i64,
}

/// `POST /slos`'s body.
#[derive(Debug, Clone)]
struct CreateBody {
    definition: DefinitionBody,
    name: String,
    window_days: i64,
    fast_burn_severity: String,
    slow_burn_severity: String,
    no_data_behavior: String,
    no_data_threshold_seconds: i64,
    notification_group_ids: Vec<String>,
    enabled: bool,
}

/// `PATCH /slos/{slo_id}`'s body: a field left out, or null, is kept; `filter` and
/// `latencyThresholdMs` sent as null are emptied.
#[derive(Debug, Clone, Default)]
struct UpdateBody {
    name: Option<String>,
    service: Option<String>,
    filter: Option<Option<String>>,
    indicator: Option<String>,
    latency_threshold_ms: Option<Option<i64>>,
    target_thousandths: Option<i64>,
    window_days: Option<i64>,
    fast_burn_severity: Option<String>,
    slow_burn_severity: Option<String>,
    no_data_behavior: Option<String>,
    no_data_threshold_seconds: Option<i64>,
    notification_group_ids: Option<Vec<String>>,
    enabled: Option<bool>,
}

fn missing_body() -> ApiError {
    let mut issues = Issues::new();
    issues.missing(&Path::body(), Value::Null);
    ApiError::validation(issues.into_vec())
}

/// A field with a default: absent is the default; any value, null included, is read.
fn defaulted<'a, T>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
    default: T,
    read: impl FnOnce(&Path, &'a Value) -> Option<T>,
) -> Option<T> {
    match v::field(object, alias, name) {
        None => Some(default),
        Some((key, value)) => read(&root.key(key), value),
    }
}

/// A field that may be sent as null to empty it: `Some(None)` when absent, `Some(Some(None))`
/// when null; `None` when its value was refused.
fn emptied<'a, T>(
    object: &'a Map<String, Value>,
    root: &Path,
    alias: &str,
    name: &str,
    read: impl FnOnce(&Path, &'a Value) -> Option<T>,
) -> Option<Option<Option<T>>> {
    match v::field(object, alias, name) {
        None => Some(None),
        Some((_, Value::Null)) => Some(Some(None)),
        Some((key, value)) => read(&root.key(key), value).map(|read| Some(Some(read))),
    }
}

fn int_field(issues: &mut Issues, at: &Path, value: &Value, ge: i64, le: i64) -> Option<i64> {
    let number = lax_int(issues, at, value)?;
    int_bounds(issues, at, value, number, Some(ge), Some(le))
}

/// `_target`: a percentage below 100 with at most three decimals, in thousandths.
fn target_field(issues: &mut Issues, at: &Path, value: &Value) -> Option<i64> {
    let number = lax_float(issues, at, value)?;
    if !(0.0 < number && number < 100.0) {
        issues.value_error(
            at,
            "The target is a percentage below 100, such as 99.9: at 100% there is no budget.",
            value.clone(),
        );
        return None;
    }
    if py_round(number, 3) != Some(number) {
        issues.value_error(
            at,
            "The target has at most three decimals, such as 99.999.",
            value.clone(),
        );
        return None;
    }
    Some((number * 1000.0).round() as i64)
}

/// `_name`: the name, stripped; only spaces is no name.
fn name_field(issues: &mut Issues, at: &Path, value: &Value) -> Option<String> {
    let text = v::string(issues, at, value, Some(1), Some(100))?;
    let stripped = py_strip(&text);
    if stripped.is_empty() {
        issues.value_error(at, "Give the SLO a name.", value.clone());
        return None;
    }
    Some(stripped.to_owned())
}

/// The window, one of 7, 30 or 90 days, as `Literal[7, 30, 90]` takes it: a number equal to one
/// of them, written whole or not (`30.0`), and never a boolean or a text.
fn window_field(issues: &mut Issues, at: &Path, value: &Value) -> Option<i64> {
    let window = match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            let days = number.as_f64()?;
            WINDOWS
                .iter()
                .copied()
                .find(|window| *window as f64 == days)
        }),
        _ => None,
    }
    .filter(|days| WINDOWS.contains(days));
    if window.is_none() {
        issues.push(
            "literal_error",
            at,
            "Input should be 7, 30 or 90",
            value.clone(),
            Some(json!({ "expected": "7, 30 or 90" })),
        );
    }
    window
}

/// `_groups`: the groups, stripped, each once, at least one.
fn groups_field(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    at_least_one: bool,
) -> Option<Vec<String>> {
    let items = v::list(issues, at, value, Some(MAX_SLO_GROUPS))?;
    let before = issues.len();
    let texts: Vec<String> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| v::string(issues, &at.index(index), item, None, None))
        .collect();
    if issues.len() != before {
        return None;
    }
    if at_least_one && !v::list_min_length(issues, at, value, texts.len(), 1) {
        return None;
    }
    let mut kept: Vec<String> = Vec::new();
    for text in &texts {
        let group = py_strip(text);
        if !group.is_empty() && !kept.iter().any(|k| k == group) {
            kept.push(group.to_owned());
        }
    }
    if kept.is_empty() {
        issues.value_error(
            at,
            "Add at least one notification group: an SLO's alerts tell its groups.",
            value.clone(),
        );
        return None;
    }
    Some(kept)
}

/// `SloDefinition`'s fields, in their order.
fn definition_fields(
    issues: &mut Issues,
    object: &Map<String, Value>,
    body: &Value,
    root: &Path,
) -> Option<DefinitionBody> {
    let service = v::required(issues, root, body, "service", "service")
        .and_then(|(at, value)| v::string(issues, &at, value, Some(1), Some(255)));
    let filter = optional(object, root, "filter", "filter", |at, value| {
        v::string(issues, at, value, None, Some(1000))
    });
    let indicator = defaulted(
        object,
        root,
        "indicator",
        "indicator",
        "availability".to_owned(),
        |at, value| literal(issues, at, value, &INDICATORS),
    );
    let latency = optional(
        object,
        root,
        "latencyThresholdMs",
        "latency_threshold_ms",
        |at, value| int_field(issues, at, value, 1, 60_000),
    );
    let target = v::required(issues, root, body, "targetPercent", "target_percent")
        .and_then(|(at, value)| target_field(issues, &at, value));
    Some(DefinitionBody {
        service: service?,
        filter: filter?,
        indicator: indicator?,
        latency_threshold_ms: latency?,
        target_thousandths: target?,
    })
}

/// `POST /slos`'s body, checked as `SloCreate` checks it.
fn create_body(body: Option<&Value>) -> Result<CreateBody, ApiError> {
    let body = body.ok_or_else(missing_body)?;
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let definition = definition_fields(&mut issues, object, body, &root);
    let name = v::required(&mut issues, &root, body, "name", "name")
        .and_then(|(at, value)| name_field(&mut issues, &at, value));
    let window = defaulted(
        object,
        &root,
        "windowDays",
        "window_days",
        30,
        |at, value| window_field(&mut issues, at, value),
    );
    let severity = |issues: &mut Issues, alias: &str, name: &str, default: &str| {
        defaulted(
            object,
            &root,
            alias,
            name,
            default.to_owned(),
            |at, value| literal(issues, at, value, &SEVERITIES),
        )
    };
    let fast = severity(
        &mut issues,
        "fastBurnSeverity",
        "fast_burn_severity",
        "critical",
    );
    let slow = severity(
        &mut issues,
        "slowBurnSeverity",
        "slow_burn_severity",
        "warning",
    );
    let no_data = defaulted(
        object,
        &root,
        "noDataBehavior",
        "no_data_behavior",
        "alert".to_owned(),
        |at, value| literal(&mut issues, at, value, &NO_DATA_BEHAVIORS),
    );
    let no_data_seconds = defaulted(
        object,
        &root,
        "noDataThresholdSeconds",
        "no_data_threshold_seconds",
        600,
        |at, value| int_field(&mut issues, at, value, 60, 86_400),
    );
    let groups = v::required(
        &mut issues,
        &root,
        body,
        "notificationGroupIds",
        "notification_group_ids",
    )
    .and_then(|(at, value)| groups_field(&mut issues, &at, value, true));
    let enabled = defaulted(object, &root, "enabled", "enabled", true, |at, value| {
        lax_bool(&mut issues, at, value)
    });
    issues.finish()?;
    match (
        definition,
        name,
        window,
        fast,
        slow,
        no_data,
        no_data_seconds,
        groups,
        enabled,
    ) {
        (
            Some(definition),
            Some(name),
            Some(window_days),
            Some(fast_burn_severity),
            Some(slow_burn_severity),
            Some(no_data_behavior),
            Some(no_data_threshold_seconds),
            Some(notification_group_ids),
            Some(enabled),
        ) => Ok(CreateBody {
            definition,
            name,
            window_days,
            fast_burn_severity,
            slow_burn_severity,
            no_data_behavior,
            no_data_threshold_seconds,
            notification_group_ids,
            enabled,
        }),
        _ => Err(ApiError::internal()),
    }
}

/// `POST /slos/preview`'s body, checked as `SloPreviewRequest` checks it.
fn preview_body(body: Option<&Value>) -> Result<DefinitionBody, ApiError> {
    let body = body.ok_or_else(missing_body)?;
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let definition = definition_fields(&mut issues, object, body, &root);
    issues.finish()?;
    definition.ok_or_else(ApiError::internal)
}

/// `PATCH /slos/{slo_id}`'s body, checked as `SloUpdate` checks it.
fn update_body(body: Option<&Value>) -> Result<UpdateBody, ApiError> {
    let body = body.ok_or_else(missing_body)?;
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let name = optional(object, &root, "name", "name", |at, value| {
        name_field(&mut issues, at, value)
    });
    let service = optional(object, &root, "service", "service", |at, value| {
        v::string(&mut issues, at, value, Some(1), Some(255))
    });
    let filter = emptied(object, &root, "filter", "filter", |at, value| {
        v::string(&mut issues, at, value, None, Some(1000))
    });
    let indicator = optional(object, &root, "indicator", "indicator", |at, value| {
        literal(&mut issues, at, value, &INDICATORS)
    });
    let latency = emptied(
        object,
        &root,
        "latencyThresholdMs",
        "latency_threshold_ms",
        |at, value| int_field(&mut issues, at, value, 1, 60_000),
    );
    let target = optional(
        object,
        &root,
        "targetPercent",
        "target_percent",
        |at, value| target_field(&mut issues, at, value),
    );
    let window = optional(object, &root, "windowDays", "window_days", |at, value| {
        window_field(&mut issues, at, value)
    });
    let fast = optional(
        object,
        &root,
        "fastBurnSeverity",
        "fast_burn_severity",
        |at, value| literal(&mut issues, at, value, &SEVERITIES),
    );
    let slow = optional(
        object,
        &root,
        "slowBurnSeverity",
        "slow_burn_severity",
        |at, value| literal(&mut issues, at, value, &SEVERITIES),
    );
    let no_data = optional(
        object,
        &root,
        "noDataBehavior",
        "no_data_behavior",
        |at, value| literal(&mut issues, at, value, &NO_DATA_BEHAVIORS),
    );
    let no_data_seconds = optional(
        object,
        &root,
        "noDataThresholdSeconds",
        "no_data_threshold_seconds",
        |at, value| int_field(&mut issues, at, value, 60, 86_400),
    );
    let groups = optional(
        object,
        &root,
        "notificationGroupIds",
        "notification_group_ids",
        |at, value| groups_field(&mut issues, at, value, false),
    );
    let enabled = optional(object, &root, "enabled", "enabled", |at, value| {
        lax_bool(&mut issues, at, value)
    });
    issues.finish()?;
    let complete = || {
        Some(UpdateBody {
            name: name?,
            service: service?,
            filter: filter?,
            indicator: indicator?,
            latency_threshold_ms: latency?,
            target_thousandths: target?,
            window_days: window?,
            fast_burn_severity: fast?,
            slow_burn_severity: slow?,
            no_data_behavior: no_data?,
            no_data_threshold_seconds: no_data_seconds?,
            notification_group_ids: groups?,
            enabled: enabled?,
        })
    };
    complete().ok_or_else(ApiError::internal)
}

/// A query parameter's text, with a length limit.
fn query_text(
    issues: &mut Issues,
    values: &std::collections::HashMap<String, String>,
    name: &str,
    max: usize,
) -> Option<String> {
    values.get(name).and_then(|text| {
        v::string(
            issues,
            &Path::query(name),
            &Value::String(text.clone()),
            None,
            Some(max),
        )
    })
}

fn checked(body: &DefinitionBody, window_days: i64) -> Result<Definition, Refusal> {
    let indicator = Indicator::parse(&body.indicator).unwrap_or(Indicator::Availability);
    checked_definition(
        &body.service,
        body.filter.as_deref(),
        indicator,
        body.latency_threshold_ms,
        body.target_thousandths,
        window_days,
    )
    .map_err(definition_refused)
}

// ── Views ──

/// One of the SLO's two burn alerts (`SloAlert`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlertView {
    kind: &'static str,
    monitor_id: Option<String>,
    name: Option<String>,
    severity: String,
    burn_rate: f64,
    budget_percent: f64,
    long_window_seconds: i64,
    short_window_seconds: i64,
    cadence_seconds: i64,
    enabled: bool,
    state: Option<String>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    silenced_until: Option<DateTime<Utc>>,
}

/// An SLO (`Slo`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SloView {
    id: String,
    name: String,
    service: String,
    filter: Option<String>,
    indicator: String,
    latency_threshold_ms: Option<i64>,
    target_percent: f64,
    window_days: i64,
    enabled: bool,
    notification_group_ids: Vec<String>,
    no_data_behavior: Option<String>,
    no_data_threshold_seconds: Option<i64>,
    alerts: Vec<AlertView>,
    created_by: Option<String>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    created_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    updated_at: Option<DateTime<Utc>>,
}

/// The SLO over its rolling window (`SloBudget`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BudgetView {
    #[serde(serialize_with = "serialize_datetime")]
    as_of: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    window_start: DateTime<Utc>,
    total: Option<i64>,
    bad: Option<i64>,
    allowed_bad: Option<f64>,
    attained_percent: Option<f64>,
    budget_left_percent: Option<f64>,
    #[serde(rename = "burn1h")]
    burn_1h: Option<f64>,
    #[serde(rename = "burn6h")]
    burn_6h: Option<f64>,
    exhausted_in_seconds: Option<i64>,
    error: Option<String>,
}

/// An SLO with its budget (`SloSummary`).
#[derive(Serialize)]
struct SummaryView {
    #[serde(flatten)]
    slo: SloView,
    budget: BudgetView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BudgetPoint {
    #[serde(serialize_with = "serialize_datetime")]
    at: DateTime<Utc>,
    budget_left_percent: Option<f64>,
}

#[derive(Serialize)]
struct BurnPointView {
    #[serde(serialize_with = "serialize_datetime")]
    at: DateTime<Utc>,
    #[serde(rename = "burn1h")]
    burn_1h: Option<f64>,
    #[serde(rename = "burn6h")]
    burn_6h: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UsedBy {
    route: String,
    bad: i64,
    budget_percent: Option<f64>,
}

/// One SLO in full (`SloDetail`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DetailView {
    #[serde(flatten)]
    summary: SummaryView,
    #[serde(serialize_with = "serialize_optional_datetime")]
    first_counted_at: Option<DateTime<Utc>>,
    budget_series: Vec<BudgetPoint>,
    burn_series: Vec<BurnPointView>,
    used_by: Vec<UsedBy>,
    firings: Vec<FiringView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PanelItem {
    slo: SummaryView,
    budget_series: Vec<BudgetPoint>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewFiring {
    #[serde(serialize_with = "serialize_datetime")]
    started_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    ended_at: Option<DateTime<Utc>>,
    peak_burn: f64,
}

/// What a draft would have done over the last 7 days (`SloPreview`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreviewView {
    #[serde(serialize_with = "serialize_datetime")]
    since: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    until: DateTime<Utc>,
    total: Option<i64>,
    bad: Option<i64>,
    attained_percent: Option<f64>,
    points: Vec<BurnPointView>,
    fast_firings: Vec<PreviewFiring>,
    slow_firings: Vec<PreviewFiring>,
    error: Option<String>,
}

fn alert_view(slo: &SloRecord, alert: &BurnAlert, monitor: Option<&MonitorRecord>) -> AlertView {
    let indicator = Indicator::parse(&slo.indicator).unwrap_or(Indicator::Availability);
    AlertView {
        kind: alert.kind,
        monitor_id: monitor.map(|m| m.id.clone()),
        name: monitor.map(|m| m.name.clone()),
        severity: monitor
            .map(|m| m.severity.clone())
            .filter(|severity| !severity.is_empty())
            .unwrap_or_else(|| default_severity(alert).to_owned()),
        burn_rate: alert.rate,
        budget_percent: alert.budget_percent(i64::from(slo.window_days)),
        long_window_seconds: alert.long_seconds,
        short_window_seconds: alert.short_seconds,
        cadence_seconds: alert.cadence_seconds(indicator),
        enabled: monitor.is_some_and(|m| m.enabled),
        state: monitor.map(|m| m.current_state.clone()),
        silenced_until: monitor.and_then(|m| m.silenced_until),
    }
}

fn slo_view(slo: &SloRecord, owned: &Owned) -> SloView {
    let first = owned.fast.as_ref().or(owned.slow.as_ref());
    let mut groups: Vec<String> = Vec::new();
    for alert in &ALERTS {
        for group in owned
            .get(alert)
            .map(|m| m.notification_group_ids.as_slice())
            .unwrap_or_default()
        {
            if !groups.contains(group) {
                groups.push(group.clone());
            }
        }
    }
    SloView {
        id: slo.id.clone(),
        name: slo.name.clone(),
        service: slo.service.clone(),
        filter: slo.filter.clone(),
        indicator: slo.indicator.clone(),
        latency_threshold_ms: slo.latency_threshold_ms.map(i64::from),
        target_percent: f64::from(slo.target_thousandths) / 1000.0,
        window_days: i64::from(slo.window_days),
        enabled: slo.enabled,
        notification_group_ids: groups,
        no_data_behavior: first.map(|m| m.no_data_behavior.clone()),
        no_data_threshold_seconds: first.map(|m| m.no_data_threshold_seconds),
        alerts: ALERTS
            .iter()
            .map(|alert| alert_view(slo, alert, owned.get(alert)))
            .collect(),
        created_by: slo.created_by.clone(),
        created_at: Some(slo.created_at),
        updated_at: Some(slo.updated_at),
    }
}

fn budget_points(points: Vec<(DateTime<Utc>, Option<f64>)>) -> Vec<BudgetPoint> {
    points
        .into_iter()
        .map(|(at, budget_left_percent)| BudgetPoint {
            at,
            budget_left_percent,
        })
        .collect()
}

fn preview_firings(firings: Vec<Firing>) -> Vec<PreviewFiring> {
    firings
        .into_iter()
        .map(|f| PreviewFiring {
            started_at: f.started_at,
            ended_at: f.ended_at,
            peak_burn: f.peak_burn,
        })
        .collect()
}

/// The SLO with its budget over its window ending `end`, and the steps it was read from: the
/// window's, and the last `burn_hours` in 5-minute steps. A read that fails gives no steps.
async fn summary(
    reader: &Reader<'_>,
    slo: &SloRecord,
    owned: &Owned,
    end: DateTime<Utc>,
    burn_hours: i64,
) -> (SummaryView, Vec<Step>, Vec<Step>) {
    let definition = definition_of(slo);
    let days = i64::from(slo.window_days);
    let start = window_start(end, days);
    let view = slo_view(slo, owned);
    let read = async {
        let steps = reader
            .steps(&definition, start, end, window_step(days))
            .await?;
        let burn_end = floor_to(end, BURN_STEP.1);
        let burn_steps = reader
            .steps(
                &definition,
                burn_end - TimeDelta::hours(burn_hours),
                burn_end,
                BURN_STEP,
            )
            .await?;
        Ok::<_, ReadFailed>((steps, burn_steps))
    };
    let (steps, burn_steps) = match read.await {
        Ok(read) => read,
        Err(ReadFailed(error)) => {
            // No series from a read that failed part way either.
            let budget = BudgetView {
                as_of: end,
                window_start: start,
                total: None,
                bad: None,
                allowed_bad: None,
                attained_percent: None,
                budget_left_percent: None,
                burn_1h: None,
                burn_6h: None,
                exhausted_in_seconds: None,
                error: Some(error),
            };
            return (SummaryView { slo: view, budget }, Vec::new(), Vec::new());
        }
    };
    let share = definition.allowed_share();
    let counted = numbers(
        steps.iter().map(|s| s.1).sum(),
        steps.iter().map(|s| s.2).sum(),
        share,
    );
    let (burn_1h, burn_6h) = match burn_steps.len() {
        0 => (None, None),
        length => burns_at(&burn_steps, length - 1, share),
    };
    let budget = BudgetView {
        as_of: end,
        window_start: start,
        total: Some(counted.total),
        bad: Some(counted.bad),
        allowed_bad: Some(counted.allowed_bad),
        attained_percent: counted.attained_percent,
        budget_left_percent: counted.budget_left_percent,
        burn_1h,
        burn_6h,
        exhausted_in_seconds: exhausted_in(counted.budget_left_percent, burn_1h, days),
        error: None,
    };
    (SummaryView { slo: view, budget }, steps, burn_steps)
}

/// Both alerts' firings of the last 30 days, newest first, at most 100.
async fn firings(
    monitoring: &Monitoring,
    owned: &Owned,
    end: DateTime<Utc>,
) -> Result<Vec<FiringView>, Refusal> {
    let mut found = Vec::new();
    for monitor in [owned.fast.as_ref(), owned.slow.as_ref()]
        .into_iter()
        .flatten()
    {
        let rows = monitoring
            .store
            .recent_firings(&FiringQuery {
                monitor_id: Some(monitor.id.clone()),
                open_only: false,
                since: Some(end - TimeDelta::days(FIRINGS_DAYS)),
                until: None,
                states: Vec::new(),
                alerts_only: false,
                no_data_alert: None,
                severities: Vec::new(),
                search: None,
                include_deleted: false,
                limit: FIRINGS_LIMIT,
                offset: 0,
            })
            .await
            .map_err(store_failed)?;
        found.extend(rows);
    }
    found.sort_by_key(|row| std::cmp::Reverse(row.firing.started_at));
    Ok(found
        .iter()
        .take(FIRINGS_LIMIT as usize)
        .map(listed_firing_view)
        .collect())
}

// ── Reads ──

async fn list(ctx: Ctx) -> Result<Response, Refusal> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let service = query_text(&mut issues, &values, "service", 255);
    issues.finish().map_err(refused)?;
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let reader = reader(&ctx)?;
    let stored = slos
        .store
        .slos(service.as_deref())
        .await
        .map_err(store_failed)?;
    let owned = owned_by_slo(&monitoring).await?;
    let end = now_of(&ctx);
    let none = Owned::default();
    let reads: Vec<_> = stored
        .iter()
        .map(|slo| summary(&reader, slo, owned.get(&slo.id).unwrap_or(&none), end, 6))
        .collect();
    let read: Vec<(SummaryView, Vec<Step>, Vec<Step>)> = futures_util::stream::iter(reads)
        .buffered(READS_AT_ONCE)
        .collect()
        .await;
    let summaries: Vec<SummaryView> = read.into_iter().map(|(summary, _, _)| summary).collect();
    ok(StatusCode::OK, &json!({ "slos": summaries }))
}

async fn detail(ctx: Ctx) -> Result<Response, Refusal> {
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let reader = reader(&ctx)?;
    let slo = slos
        .store
        .slo(ctx.param("slo_id"))
        .await
        .map_err(store_failed)?
        .ok_or_else(not_found)?;
    let owned = owned_by_slo(&monitoring)
        .await?
        .remove(&slo.id)
        .unwrap_or_default();
    let end = now_of(&ctx);
    let definition = definition_of(&slo);
    let (summary, steps, burn_steps) = summary(&reader, &slo, &owned, end, 12).await;
    let width = window_step(i64::from(slo.window_days)).1;
    let allowed = summary.budget.allowed_bad.unwrap_or(0.0);
    let budget_series = budget_points(budget_series(&steps, width, end, allowed));
    let burn_series = burn_series(&burn_steps, definition.allowed_share())
        .into_iter()
        .map(|point| BurnPointView {
            at: point.at,
            burn_1h: point.burn_1h,
            burn_6h: point.burn_6h,
        })
        .collect();
    let mut used_by = Vec::new();
    if summary.budget.error.is_none() && summary.budget.bad.is_some_and(|bad| bad != 0) {
        if let Ok(routes) = reader
            .bad_by_route(&definition, summary.budget.window_start, end, ROUTES_LIMIT)
            .await
        {
            used_by = routes
                .into_iter()
                .map(|(route, bad)| UsedBy {
                    route,
                    bad,
                    budget_percent: (allowed > 0.0).then(|| 100.0 * bad as f64 / allowed),
                })
                .collect();
        }
    }
    let first_counted_at =
        first_counted(&steps).map(|first| first.max(summary.budget.window_start));
    let firings = firings(&monitoring, &owned, end).await?;
    ok(
        StatusCode::OK,
        &DetailView {
            summary,
            first_counted_at,
            budget_series,
            burn_series,
            used_by,
            firings,
        },
    )
}

async fn panel(ctx: Ctx) -> Result<Response, Refusal> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let slo_id = query_text(&mut issues, &values, "sloId", 36);
    let service = query_text(&mut issues, &values, "service", 255);
    issues.finish().map_err(refused)?;
    let slo_id = slo_id.filter(|id| !id.is_empty());
    let service = service.filter(|service| !service.is_empty());
    if slo_id.is_some() == service.is_some() {
        return Err(invalid(NAME_ONE));
    }
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let reader = reader(&ctx)?;
    let stored: Vec<SloRecord> = match &slo_id {
        Some(id) => slos
            .store
            .slo(id)
            .await
            .map_err(store_failed)?
            .into_iter()
            .collect(),
        None => slos
            .store
            .slos(service.as_deref())
            .await
            .map_err(store_failed)?,
    };
    let owned = owned_by_slo(&monitoring).await?;
    let end = now_of(&ctx);
    let none = Owned::default();
    let mut items = Vec::new();
    for slo in &stored {
        let (summary, steps, _) =
            summary(&reader, slo, owned.get(&slo.id).unwrap_or(&none), end, 6).await;
        let width = window_step(i64::from(slo.window_days)).1;
        let allowed = summary.budget.allowed_bad.unwrap_or(0.0);
        items.push(PanelItem {
            slo: summary,
            budget_series: budget_points(budget_series(&steps, width, end, allowed)),
        });
    }
    ok(StatusCode::OK, &json!({ "slos": items }))
}

async fn preview(ctx: Ctx) -> Result<Response, Refusal> {
    let input = preview_body(ctx.body.as_ref()).map_err(refused)?;
    let definition = checked(&input, 7)?;
    let reader = reader(&ctx)?;
    let until = floor_to(now_of(&ctx), BURN_STEP.1);
    let since = until - TimeDelta::days(PREVIEW_DAYS);
    let lookback = SLOW.long_seconds;
    let steps = match reader
        .steps(
            &definition,
            since - TimeDelta::seconds(lookback),
            until,
            BURN_STEP,
        )
        .await
    {
        Ok(steps) => steps,
        Err(ReadFailed(error)) => {
            return ok(
                StatusCode::OK,
                &PreviewView {
                    since,
                    until,
                    total: None,
                    bad: None,
                    attained_percent: None,
                    points: Vec::new(),
                    fast_firings: Vec::new(),
                    slow_firings: Vec::new(),
                    error: Some(error),
                },
            )
        }
    };
    let first = (lookback / BURN_STEP.1) as usize;
    let numbers = preview_numbers(
        &steps,
        first,
        definition.allowed_share(),
        definition.indicator,
    );
    ok(
        StatusCode::OK,
        &PreviewView {
            since,
            until,
            total: Some(numbers.total),
            bad: Some(numbers.bad),
            attained_percent: numbers.attained_percent,
            points: numbers
                .points
                .into_iter()
                .map(|point| BurnPointView {
                    at: point.at,
                    burn_1h: point.burn_1h,
                    burn_6h: point.burn_6h,
                })
                .collect(),
            fast_firings: preview_firings(numbers.fast_firings),
            slow_firings: preview_firings(numbers.slow_firings),
            error: None,
        },
    )
}

// ── Writes ──

async fn create(ctx: Ctx) -> Result<Response, Refusal> {
    let input = create_body(ctx.body.as_ref()).map_err(refused)?;
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let writes = writes(&ctx, slos.clone(), monitoring.clone())?;
    let definition = checked(&input.definition, input.window_days)?;
    let actor = writes.caller.actor();
    let now = ctx.app.clock().now();
    let record = SloRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: input.name.clone(),
        service: definition.service.clone(),
        filter: definition.filter.clone(),
        indicator: definition.indicator.as_str().to_owned(),
        latency_threshold_ms: definition.latency_threshold_ms.map(|ms| ms as i32),
        target_thousandths: definition.target_thousandths as i32,
        window_days: input.window_days as i32,
        enabled: input.enabled,
        fast_monitor_id: None,
        slow_monitor_id: None,
        created_by: Some(actor.clone()),
        updated_by: Some(actor),
        created_at: now,
        updated_at: now,
    };
    let settings = AlertSettings {
        fast_severity: Some(input.fast_burn_severity),
        slow_severity: Some(input.slow_burn_severity),
        no_data_behavior: Some(input.no_data_behavior),
        no_data_threshold_seconds: Some(input.no_data_threshold_seconds),
        notification_group_ids: Some(input.notification_group_ids),
    };
    let lock = slos
        .store
        .write_lock(&record.id)
        .await
        .map_err(lock_refused)?;
    let id = record.id.clone();
    let name = record.name.clone();
    let undoing = writes.clone();
    let made = under_lock(
        lock,
        async {
            let stored = match writes.slos.store.add(record, MAX_SLOS).await {
                Ok(stored) => stored,
                Err(SloStoreError::LimitReached) => {
                    return Err(Failed::Answer(invalid(format!(
                        "An installation can have {MAX_SLOS} SLOs."
                    ))))
                }
                Err(SloStoreError::NameTaken) => return Err(Failed::NameTaken(name)),
                Err(error) => return Err(Failed::Answer(store_failed(error))),
            };
            writes.bring_in_step(stored, &settings).await
        },
        // Undone by this create's own id, whatever failed: a monitor create that failed may
        // still have stored one, and a refused add stored nothing, so this touches no other SLO.
        Undo {
            slo_id: id.clone(),
            marker: UNDO_CREATE_FAILED,
            needed: |_| true,
            start: Arc::new(move || -> UndoRun {
                let (writes, id) = (undoing.clone(), id.clone());
                Box::pin(async move { writes.undo_create(&id).await })
            }),
        },
    )
    .await
    .map_err(failed)?;
    let owned = owned_by_slo(&monitoring)
        .await?
        .remove(&made.id)
        .unwrap_or_default();
    ok(StatusCode::CREATED, &slo_view(&made, &owned))
}

/// What a change of an SLO writes, worked out before anything is.
struct Planned {
    current: SloRecord,
    change: SloChange,
    previous: SloChange,
    before: Owned,
    settings: AlertSettings,
}

async fn plan(
    slos: &Slos,
    monitoring: &Monitoring,
    slo_id: &str,
    input: &UpdateBody,
) -> Result<Planned, Refusal> {
    let current = slos
        .store
        .slo(slo_id)
        .await
        .map_err(store_failed)?
        .ok_or_else(not_found)?;
    let indicator = input
        .indicator
        .clone()
        .unwrap_or_else(|| current.indicator.clone());
    let window_days = input
        .window_days
        .unwrap_or_else(|| i64::from(current.window_days));
    let definition = checked(
        &DefinitionBody {
            service: input
                .service
                .clone()
                .unwrap_or_else(|| current.service.clone()),
            filter: match &input.filter {
                Some(sent) => sent.clone(),
                None => current.filter.clone(),
            },
            indicator,
            latency_threshold_ms: match input.latency_threshold_ms {
                Some(sent) => sent,
                None => current.latency_threshold_ms.map(i64::from),
            },
            target_thousandths: input
                .target_thousandths
                .unwrap_or_else(|| i64::from(current.target_thousandths)),
        },
        window_days,
    )?;
    let name = py_strip(input.name.as_deref().unwrap_or(&current.name)).to_owned();
    let enabled = input.enabled.unwrap_or(current.enabled);
    let latency = definition.latency_threshold_ms.map(|ms| ms as i32);
    let target = definition.target_thousandths as i32;
    let window = window_days as i32;
    let indicator = definition.indicator.as_str().to_owned();
    let mut change = SloChange::default();
    let mut previous = SloChange::default();
    if name != current.name {
        change.name = Some(name);
        previous.name = Some(current.name.clone());
    }
    if definition.service != current.service {
        change.service = Some(definition.service.clone());
        previous.service = Some(current.service.clone());
    }
    if definition.filter != current.filter {
        change.filter = Some(definition.filter.clone());
        previous.filter = Some(current.filter.clone());
    }
    if indicator != current.indicator {
        change.indicator = Some(indicator);
        previous.indicator = Some(current.indicator.clone());
    }
    if latency != current.latency_threshold_ms {
        change.latency_threshold_ms = Some(latency);
        previous.latency_threshold_ms = Some(current.latency_threshold_ms);
    }
    if target != current.target_thousandths {
        change.target_thousandths = Some(target);
        previous.target_thousandths = Some(current.target_thousandths);
    }
    if window != current.window_days {
        change.window_days = Some(window);
        previous.window_days = Some(current.window_days);
    }
    if enabled != current.enabled {
        change.enabled = Some(enabled);
        previous.enabled = Some(current.enabled);
    }
    let before = owned_by_slo(monitoring)
        .await?
        .remove(slo_id)
        .unwrap_or_default();
    let settings = AlertSettings {
        fast_severity: input.fast_burn_severity.clone(),
        slow_severity: input.slow_burn_severity.clone(),
        no_data_behavior: input.no_data_behavior.clone(),
        no_data_threshold_seconds: input.no_data_threshold_seconds,
        notification_group_ids: input.notification_group_ids.clone(),
    };
    Ok(Planned {
        current,
        change,
        previous,
        before,
        settings,
    })
}

async fn update(ctx: Ctx) -> Result<Response, Refusal> {
    let input = update_body(ctx.body.as_ref()).map_err(refused)?;
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let writes = writes(&ctx, slos.clone(), monitoring.clone())?;
    let slo_id = ctx.param("slo_id").to_owned();
    let lock = slos.store.write_lock(&slo_id).await.map_err(lock_refused)?;
    let planned = match plan(&slos, &monitoring, &slo_id, &input).await {
        Ok(planned) => planned,
        Err(refusal) => {
            lock.release().await;
            return Err(refusal);
        }
    };
    let Planned {
        current,
        mut change,
        previous,
        before,
        settings,
    } = planned;
    let actor = writes.caller.actor();
    let now = ctx.app.clock().now();
    let undoing = writes.clone();
    let asked = settings.clone();
    let id = slo_id.clone();
    let changed = under_lock(
        lock,
        async {
            let mut stored = current;
            if !change.is_empty() {
                let name = change.name.clone();
                change.updated_by = Some(Some(actor));
                stored = match writes.slos.store.change(&slo_id, &change, now).await {
                    Ok(Some(stored)) => stored,
                    Ok(None) => return Err(Failed::NotFound),
                    Err(SloStoreError::NameTaken) => {
                        return Err(Failed::NameTaken(name.unwrap_or_default()))
                    }
                    Err(error) => return Err(Failed::Answer(store_failed(error))),
                };
            }
            writes.bring_in_step(stored, &settings).await
        },
        Undo {
            slo_id: id.clone(),
            marker: PUT_BACK_FAILED,
            // The row's write was refused, so nothing was written.
            needed: |failed| !matches!(failed, Failed::NameTaken(_)),
            start: Arc::new(move || -> UndoRun {
                let (writes, id) = (undoing.clone(), id.clone());
                let (previous, before, asked) = (previous.clone(), before.clone(), asked.clone());
                Box::pin(async move { writes.put_back(&id, &previous, &before, &asked).await })
            }),
        },
    )
    .await
    .map_err(failed)?;
    let owned = owned_by_slo(&monitoring)
        .await?
        .remove(&changed.id)
        .unwrap_or_default();
    ok(StatusCode::OK, &slo_view(&changed, &owned))
}

async fn delete(ctx: Ctx) -> Result<Response, Refusal> {
    let slos = slos_of(&ctx)?;
    let monitoring = monitoring_of(&ctx)?;
    let writes = writes(&ctx, slos.clone(), monitoring)?;
    let slo_id = ctx.param("slo_id");
    let lock = slos.store.write_lock(slo_id).await.map_err(lock_refused)?;
    // The alerts go first, so an alert that can't be deleted leaves its SLO to delete again. Once
    // the lock went, the store refuses every write still made under it, and the delete stops.
    let deleted = lock
        .under(async {
            slos.store
                .slo(slo_id)
                .await
                .map_err(store_failed)?
                .ok_or_else(not_found)?;
            writes.delete_owned(slo_id).await.map_err(failed)?;
            match slos.store.remove(slo_id).await.map_err(store_failed)? {
                true => Ok(()),
                false => Err(not_found()),
            }
        })
        .await;
    if let Some(status) = deleted.as_ref().err().map(Response::status) {
        if !lock.holds().await {
            lock_lost(DELETE_FAILED, slo_id, &format_args!("answered {status}"));
        }
    }
    lock.release().await;
    deleted?;
    ok(StatusCode::OK, &json!({ "deleted": true }))
}

// ── Entry points ──

fn run(
    future: impl std::future::Future<Output = Result<Response, Refusal>> + Send + 'static,
) -> HandlerFuture {
    Box::pin(async move { Ok(future.await.unwrap_or_else(|answer| answer)) })
}

fn list_slos(ctx: Ctx) -> HandlerFuture {
    run(list(ctx))
}

fn create_slo(ctx: Ctx) -> HandlerFuture {
    run(create(ctx))
}

fn preview_slo(ctx: Ctx) -> HandlerFuture {
    run(preview(ctx))
}

fn get_slo_panel(ctx: Ctx) -> HandlerFuture {
    run(panel(ctx))
}

fn get_slo(ctx: Ctx) -> HandlerFuture {
    run(detail(ctx))
}

fn update_slo(ctx: Ctx) -> HandlerFuture {
    run(update(ctx))
}

fn delete_slo(ctx: Ctx) -> HandlerFuture {
    run(delete(ctx))
}

/// These declarations are not registered. Literal paths precede the route with an SLO id.
pub(crate) fn routes() -> &'static [Built] {
    static ROUTES: OnceLock<Vec<Built>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        let scoped = |scope, body, responses| Declares {
            credential: Credential::Scope(scope),
            body,
            responses,
        };
        vec![
            Built {
                method: Method::GET,
                path: "/slos",
                handler: list_slos,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "SloList")]),
            },
            Built {
                method: Method::POST,
                path: "/slos",
                handler: create_slo,
                declares: scoped(Scope::MonitorsWrite, Some("SloCreate"), &[(201, "Slo")]),
            },
            Built {
                method: Method::POST,
                path: "/slos/preview",
                handler: preview_slo,
                declares: scoped(
                    Scope::MonitorsRead,
                    Some("SloPreviewRequest"),
                    &[(200, "SloPreview")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/slos/panel",
                handler: get_slo_panel,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "SloPanel")]),
            },
            Built {
                method: Method::GET,
                path: "/slos/{slo_id}",
                handler: get_slo,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "SloDetail")]),
            },
            Built {
                method: Method::PATCH,
                path: "/slos/{slo_id}",
                handler: update_slo,
                declares: scoped(Scope::MonitorsWrite, Some("SloUpdate"), &[(200, "Slo")]),
            },
            Built {
                method: Method::DELETE,
                path: "/slos/{slo_id}",
                handler: delete_slo,
                declares: Declares {
                    credential: Credential::Admin,
                    body: None,
                    responses: &[],
                },
            },
        ]
    })
}

#[cfg(test)]
#[path = "slos_tests.rs"]
mod tests;
