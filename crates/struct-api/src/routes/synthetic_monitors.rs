//! `/api/synthetic-monitors`: an installation's synthetic monitors, the request Struct sends on a
//! schedule ([`crate::synthetic`]), and the monitor each one owns.
//!
//! Reading needs `monitors:read`. Everything else needs the administrator key, a test and a run on
//! request included: each makes Struct call a URL the caller names, with headers the caller gives
//! or has stored. A body can carry a secret (a header's value), so a 422 says where and why a value
//! was refused and never repeats the value, or a header's name.
//!
//! The monitor a synthetic monitor owns is written through the monitor routes' own handlers, as the
//! caller, so it is checked, limited and logged like any monitor. A refusal of it is answered as the
//! monitor route gave it.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use serde_json::{json, Map, Value};

use super::monitors::{create_monitor, delete_monitor, py_equal, update_monitor};
use super::monitors_condition as condition;
use super::monitors_receivers::input_free;
use super::{Built, Declares};
use crate::auth::Scope;
use crate::contract::Credential;
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::MonitorRecord;
use crate::synthetic::alert::{self, OWNER_LABEL};
use crate::synthetic::rounds::request_of;
use crate::synthetic::store::{Expected, SyntheticChange, SyntheticRecord, SyntheticStoreError};
use crate::synthetic::{
    check_definition, Assertions, Checked, Refusal, Request, RunResult, Synthetics,
    DEFAULT_TIMEOUT_SECONDS, INTERVALS, LOCATION, MASK, MAX_MONITORS, MAX_TIMEOUT_SECONDS, METHODS,
    REQUESTED_RUN,
};
use crate::time::format_datetime;
use crate::validation::{Issues, Path};

const AUDIT: &str = "struct_api::audit";
/// How many times an edit is checked again against a definition that changed under it.
const EDIT_ATTEMPTS: usize = 3;
/// How long a caller is told to wait before asking again for a run this process could not make.
const RETRY_AFTER_SECONDS: &str = "5";
const SEVERITIES: [&str; 3] = ["info", "warning", "critical"];
/// The names a 422's place may show as they are: the bodies' own fields.
const KNOWN: [&str; 16] = [
    "name",
    "url",
    "method",
    "headers",
    "intervalSeconds",
    "timeoutSeconds",
    "assertions",
    "enabled",
    "alert",
    "notificationGroupIds",
    "severity",
    "statuses",
    "maxDurationMs",
    "bodyContains",
    "body",
    "[key]",
];

/// The seven routes.
pub(crate) fn routes() -> Vec<Built> {
    let read = |responses| Declares {
        credential: Credential::Scope(Scope::MonitorsRead),
        body: None,
        responses,
    };
    let admin = |body, responses| Declares {
        credential: Credential::Admin,
        body,
        responses,
    };
    vec![
        Built {
            method: Method::GET,
            path: "/synthetic-monitors",
            handler: list,
            declares: read(&[(200, "SyntheticMonitorList")]),
        },
        Built {
            method: Method::POST,
            path: "/synthetic-monitors/test",
            handler: test,
            declares: admin(
                Some("SyntheticMonitorCreate"),
                &[(200, "SyntheticMonitorRunResult")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/synthetic-monitors",
            handler: create,
            declares: admin(Some("SyntheticMonitorCreate"), &[(201, "SyntheticMonitor")]),
        },
        Built {
            method: Method::GET,
            path: "/synthetic-monitors/{monitor_id}",
            handler: get,
            declares: read(&[(200, "SyntheticMonitor")]),
        },
        Built {
            method: Method::PATCH,
            path: "/synthetic-monitors/{monitor_id}",
            handler: update,
            declares: admin(Some("SyntheticMonitorUpdate"), &[(200, "SyntheticMonitor")]),
        },
        Built {
            method: Method::DELETE,
            path: "/synthetic-monitors/{monitor_id}",
            handler: delete,
            declares: admin(None, &[]),
        },
        Built {
            method: Method::POST,
            path: "/synthetic-monitors/{monitor_id}/run",
            handler: run_now,
            declares: admin(None, &[(200, "SyntheticMonitorRunResult")]),
        },
    ]
}

/// Whether a body sent to `path` is read without ever repeating it.
pub(crate) fn input_free_validation(path: &str) -> bool {
    path.starts_with("/synthetic-monitors")
}

/// A 422 that never repeats what was sent.
pub(crate) fn invalid(issues: Issues) -> Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &input_free(&issues.into_vec(), &KNOWN, &[]),
    )
}

fn boxed<F>(work: F) -> HandlerFuture
where
    F: std::future::Future<Output = Result<Response, Response>> + Send + 'static,
{
    Box::pin(async move { Ok(work.await.unwrap_or_else(|refused| refused)) })
}

fn synthetics(ctx: &Ctx) -> Result<Synthetics, Response> {
    ctx.app
        .synthetics()
        .cloned()
        .ok_or_else(|| ApiError::internal().into_response())
}

fn store_failed(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "the synthetic monitor store failed");
    ApiError::internal().into_response()
}

fn refused(refusal: Refusal) -> Response {
    ApiError::typed(StatusCode::BAD_REQUEST, refusal.code(), refusal.message()).into_response()
}

fn not_found() -> Response {
    ApiError::text(StatusCode::NOT_FOUND, "Synthetic monitor not found").into_response()
}

fn name_taken(name: &str) -> Response {
    ApiError::typed(
        StatusCode::CONFLICT,
        "synthetic_monitor_name_taken",
        format!("A synthetic monitor named {name} already exists"),
    )
    .into_response()
}

// ── Bodies ──

/// A create's body, or a test's.
struct CreateBody {
    name: String,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    interval_seconds: i64,
    timeout_seconds: i64,
    assertions: Assertions,
    enabled: bool,
    alert: bool,
    notification_group_ids: Vec<String>,
    severity: String,
}

/// An update's body: what was sent and is not null.
#[derive(Default)]
struct UpdateBody {
    name: Option<String>,
    url: Option<String>,
    method: Option<String>,
    headers: Option<Vec<(String, String)>>,
    interval_seconds: Option<i64>,
    timeout_seconds: Option<i64>,
    assertions: Option<Assertions>,
    enabled: Option<bool>,
    alert: Option<bool>,
    notification_group_ids: Option<Vec<String>>,
    severity: Option<String>,
}

/// A field by its camelCase name, or its snake_case one.
fn field<'a>(body: &'a Map<String, Value>, camel: &str) -> Option<(&'a Value, String)> {
    let snake: String = camel
        .chars()
        .flat_map(|c| {
            if c.is_ascii_uppercase() {
                vec!['_', c.to_ascii_lowercase()]
            } else {
                vec![c]
            }
        })
        .collect();
    body.get(camel)
        .map(|value| (value, camel.to_owned()))
        .or_else(|| body.get(&snake).map(|value| (value, snake)))
}

fn string(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    min: usize,
    max: usize,
    strip: bool,
) -> Option<String> {
    let Some(text) = value.as_str() else {
        issues.push(
            "string_type",
            at,
            "Input should be a valid string",
            Value::Null,
            None,
        );
        return None;
    };
    let text = if strip { text.trim() } else { text };
    let count = text.chars().count();
    if count < min {
        let plural = if min == 1 { "character" } else { "characters" };
        issues.push(
            "string_too_short",
            at,
            format!("String should have at least {min} {plural}"),
            Value::Null,
            None,
        );
        return None;
    }
    if count > max {
        issues.push(
            "string_too_long",
            at,
            format!("String should have at most {max} characters"),
            Value::Null,
            None,
        );
        return None;
    }
    Some(text.to_owned())
}

fn integer(issues: &mut Issues, at: &Path, value: &Value) -> Option<i64> {
    let number = value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    });
    if number.is_none() || value.is_boolean() {
        issues.push(
            "int_type",
            at,
            "Input should be a valid integer",
            Value::Null,
            None,
        );
        return None;
    }
    number
}

fn bounded(issues: &mut Issues, at: &Path, value: &Value, min: i64, max: i64) -> Option<i64> {
    let number = integer(issues, at, value)?;
    if number < min {
        issues.push(
            "greater_than_equal",
            at,
            format!("Input should be greater than or equal to {min}"),
            Value::Null,
            None,
        );
        return None;
    }
    if number > max {
        issues.push(
            "less_than_equal",
            at,
            format!("Input should be less than or equal to {max}"),
            Value::Null,
            None,
        );
        return None;
    }
    Some(number)
}

fn boolean(issues: &mut Issues, at: &Path, value: &Value) -> Option<bool> {
    let flag = value.as_bool();
    if flag.is_none() {
        issues.push(
            "bool_type",
            at,
            "Input should be a valid boolean",
            Value::Null,
            None,
        );
    }
    flag
}

fn literal(issues: &mut Issues, at: &Path, value: &Value, allowed: &[&str]) -> Option<String> {
    match value.as_str() {
        Some(text) if allowed.contains(&text) => Some(text.to_owned()),
        _ => {
            issues.push(
                "literal_error",
                at,
                format!(
                    "Input should be {}",
                    crate::validation::expected_values(allowed)
                ),
                Value::Null,
                None,
            );
            None
        }
    }
}

fn interval(issues: &mut Issues, at: &Path, value: &Value) -> Option<i64> {
    match value.as_i64() {
        Some(seconds) if INTERVALS.contains(&seconds) && !value.is_boolean() => Some(seconds),
        _ => {
            issues.push(
                "literal_error",
                at,
                "Input should be 60, 300, 900 or 3600",
                Value::Null,
                None,
            );
            None
        }
    }
}

fn strings(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    min: usize,
    max: usize,
) -> Option<Vec<String>> {
    let Some(items) = value.as_array() else {
        issues.push(
            "list_type",
            at,
            "Input should be a valid list",
            Value::Null,
            None,
        );
        return None;
    };
    let mut out = Vec::new();
    let mut ok = true;
    for (index, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(text) => out.push(text.to_owned()),
            None => {
                ok = false;
                issues.push(
                    "string_type",
                    &at.index(index),
                    "Input should be a valid string",
                    Value::Null,
                    None,
                );
            }
        }
    }
    if items.len() < min {
        issues.push(
            "too_short",
            at,
            format!(
                "List should have at least {min} item after validation, not {}",
                items.len()
            ),
            Value::Null,
            None,
        );
        return None;
    }
    if items.len() > max {
        issues.push(
            "too_long",
            at,
            format!(
                "List should have at most {max} items after validation, not {}",
                items.len()
            ),
            Value::Null,
            None,
        );
        return None;
    }
    ok.then_some(out)
}

fn headers(issues: &mut Issues, at: &Path, value: &Value) -> Option<Vec<(String, String)>> {
    let Some(object) = value.as_object() else {
        issues.push(
            "dict_type",
            at,
            "Input should be a valid dictionary",
            Value::Null,
            None,
        );
        return None;
    };
    let mut out = Vec::new();
    let mut ok = true;
    for (name, value) in object {
        match value.as_str() {
            Some(text) => out.push((name.clone(), text.to_owned())),
            None => {
                ok = false;
                issues.push(
                    "string_type",
                    &at.key("[key]"),
                    "Input should be a valid string",
                    Value::Null,
                    None,
                );
            }
        }
    }
    ok.then_some(out)
}

fn assertions(issues: &mut Issues, at: &Path, value: &Value) -> Option<Assertions> {
    let Some(object) = value.as_object() else {
        issues.push(
            "model_type",
            at,
            "Input should be a valid dictionary or instance of SyntheticMonitorAssertions",
            Value::Null,
            None,
        );
        return None;
    };
    let mut out = Assertions::default();
    let before = issues.len();
    if let Some((value, key)) = field(object, "statuses") {
        if let Some(statuses) = strings(issues, &at.key(&key), value, 1, 10) {
            out.statuses = statuses;
        }
    }
    if let Some((value, key)) = field(object, "maxDurationMs") {
        if !value.is_null() {
            out.max_duration_ms = bounded(issues, &at.key(&key), value, 1, 20_000);
        }
    }
    if let Some((value, key)) = field(object, "bodyContains") {
        if !value.is_null() {
            out.body_contains = string(issues, &at.key(&key), value, 1, 256, false);
        }
    }
    (issues.len() == before).then_some(out)
}

fn body_object(ctx: &Ctx, issues: &mut Issues) -> Option<Map<String, Value>> {
    match &ctx.body {
        Some(Value::Object(object)) => Some(object.clone()),
        None => {
            issues.missing(&Path::body(), Value::Null);
            None
        }
        Some(_) => {
            issues.push(
                "model_attributes_type",
                &Path::body(),
                "Input should be a valid dictionary or object to extract fields from",
                Value::Null,
                None,
            );
            None
        }
    }
}

fn create_body(ctx: &Ctx) -> Result<CreateBody, Response> {
    let mut issues = Issues::new();
    let Some(body) = body_object(ctx, &mut issues) else {
        return Err(invalid(issues));
    };
    let at = Path::body();
    let mut out = CreateBody {
        name: String::new(),
        url: String::new(),
        method: "GET".to_owned(),
        headers: Vec::new(),
        interval_seconds: 60,
        timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        assertions: Assertions::default(),
        enabled: true,
        alert: true,
        notification_group_ids: Vec::new(),
        severity: "critical".to_owned(),
    };
    match field(&body, "name") {
        Some((value, key)) => {
            if let Some(name) = string(&mut issues, &at.key(&key), value, 1, 100, true) {
                out.name = name;
            }
        }
        None => issues.missing(&at.key("name"), Value::Null),
    }
    match field(&body, "url") {
        Some((value, key)) => {
            if let Some(url) = string(&mut issues, &at.key(&key), value, 1, 2000, false) {
                out.url = url;
            }
        }
        None => issues.missing(&at.key("url"), Value::Null),
    }
    if let Some((value, key)) = field(&body, "method") {
        if let Some(method) = literal(&mut issues, &at.key(&key), value, &METHODS) {
            out.method = method;
        }
    }
    if let Some((value, key)) = field(&body, "headers") {
        if let Some(headers) = headers(&mut issues, &at.key(&key), value) {
            out.headers = headers;
        }
    }
    if let Some((value, key)) = field(&body, "intervalSeconds") {
        if let Some(seconds) = interval(&mut issues, &at.key(&key), value) {
            out.interval_seconds = seconds;
        }
    }
    if let Some((value, key)) = field(&body, "timeoutSeconds") {
        if let Some(seconds) = bounded(&mut issues, &at.key(&key), value, 1, MAX_TIMEOUT_SECONDS) {
            out.timeout_seconds = seconds;
        }
    }
    if let Some((value, key)) = field(&body, "assertions") {
        if let Some(checked) = assertions(&mut issues, &at.key(&key), value) {
            out.assertions = checked;
        }
    }
    if let Some((value, key)) = field(&body, "enabled") {
        if let Some(flag) = boolean(&mut issues, &at.key(&key), value) {
            out.enabled = flag;
        }
    }
    if let Some((value, key)) = field(&body, "alert") {
        if let Some(flag) = boolean(&mut issues, &at.key(&key), value) {
            out.alert = flag;
        }
    }
    if let Some((value, key)) = field(&body, "notificationGroupIds") {
        if let Some(ids) = strings(&mut issues, &at.key(&key), value, 0, 20) {
            out.notification_group_ids = ids;
        }
    }
    if let Some((value, key)) = field(&body, "severity") {
        if let Some(severity) = literal(&mut issues, &at.key(&key), value, &SEVERITIES) {
            out.severity = severity;
        }
    }
    if issues.is_empty() {
        Ok(out)
    } else {
        Err(invalid(issues))
    }
}

fn update_body(ctx: &Ctx) -> Result<UpdateBody, Response> {
    let mut issues = Issues::new();
    let Some(body) = body_object(ctx, &mut issues) else {
        return Err(invalid(issues));
    };
    let at = Path::body();
    let mut out = UpdateBody::default();
    let present = |name: &str| field(&body, name).filter(|(value, _)| !value.is_null());
    if let Some((value, key)) = present("name") {
        out.name = string(&mut issues, &at.key(&key), value, 1, 100, true);
    }
    if let Some((value, key)) = present("url") {
        out.url = string(&mut issues, &at.key(&key), value, 1, 2000, false);
    }
    if let Some((value, key)) = present("method") {
        out.method = literal(&mut issues, &at.key(&key), value, &METHODS);
    }
    if let Some((value, key)) = present("headers") {
        out.headers = headers(&mut issues, &at.key(&key), value);
    }
    if let Some((value, key)) = present("intervalSeconds") {
        out.interval_seconds = interval(&mut issues, &at.key(&key), value);
    }
    if let Some((value, key)) = present("timeoutSeconds") {
        out.timeout_seconds = bounded(&mut issues, &at.key(&key), value, 1, MAX_TIMEOUT_SECONDS);
    }
    if let Some((value, key)) = present("assertions") {
        out.assertions = assertions(&mut issues, &at.key(&key), value);
    }
    if let Some((value, key)) = present("enabled") {
        out.enabled = boolean(&mut issues, &at.key(&key), value);
    }
    if let Some((value, key)) = present("alert") {
        out.alert = boolean(&mut issues, &at.key(&key), value);
    }
    if let Some((value, key)) = present("notificationGroupIds") {
        out.notification_group_ids = strings(&mut issues, &at.key(&key), value, 0, 20);
    }
    if let Some((value, key)) = present("severity") {
        out.severity = literal(&mut issues, &at.key(&key), value, &SEVERITIES);
    }
    if issues.is_empty() {
        Ok(out)
    } else {
        Err(invalid(issues))
    }
}

// ── Views ──

fn optional_time(at: Option<chrono::DateTime<chrono::Utc>>) -> Value {
    at.map_or(Value::Null, |at| json!(format_datetime(&at)))
}

/// A synthetic monitor as the routes answer it: header names with masked values, never a value.
fn view(synthetics: &Synthetics, record: &SyntheticRecord, severity: Option<&str>) -> Value {
    let headers: Map<String, Value> = synthetics
        .open(&record.id, record.headers.as_deref())
        .unwrap_or_default()
        .into_iter()
        .map(|(name, _)| (name, json!(MASK)))
        .collect();
    json!({
        "id": record.id,
        "name": record.name,
        "url": record.url,
        "method": record.method,
        "headers": headers,
        "intervalSeconds": record.interval_seconds,
        "timeoutSeconds": record.timeout_seconds,
        "assertions": Assertions::from_stored(&record.assertions).view(),
        "locations": record.locations,
        "enabled": record.enabled,
        "alertMonitorId": record.alert_monitor_id,
        "severity": severity,
        "consecutiveFailures": record.consecutive_failures,
        "nextRunAt": optional_time(record.next_run_at),
        "lastRunAt": optional_time(record.last_run_at),
        "lastSuccessAt": optional_time(record.last_success_at),
        "lastStatusCode": record.last_status_code,
        "lastDurationMs": record.last_duration_ms,
        "lastError": record.last_error,
        "createdAt": format_datetime(&record.created_at),
        "updatedAt": format_datetime(&record.updated_at),
    })
}

fn run_view(result: &RunResult) -> Value {
    let attempt = &result.attempt;
    json!({
        "passed": attempt.passed,
        "attempts": result.attempts,
        "statusCode": attempt.status_code,
        "durationSeconds": (attempt.duration_seconds * 1000.0).round() / 1000.0,
        "errorType": attempt.error_type,
        "error": attempt.error,
        "tlsDaysRemaining": attempt.tls_days_remaining,
    })
}

/// The severities of the rules these synthetic monitors name, as the rules hold them now. A read
/// that fails gives none: a severity is read for display, after any change was stored.
async fn severities(ctx: &Ctx, records: &[SyntheticRecord]) -> BTreeMap<String, String> {
    let wanted: Vec<&String> = records
        .iter()
        .filter_map(|record| record.alert_monitor_id.as_ref())
        .collect();
    if wanted.is_empty() {
        return BTreeMap::new();
    }
    let Some(monitoring) = ctx.app.monitoring() else {
        return BTreeMap::new();
    };
    match monitoring.store.live_monitors().await {
        Ok(monitors) => monitors
            .into_iter()
            .filter(|monitor| wanted.contains(&&monitor.id))
            .map(|monitor| (monitor.id, monitor.severity))
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "synthetic_monitors.severity_read_failed");
            BTreeMap::new()
        }
    }
}

async fn one_view(ctx: &Ctx, synthetics: &Synthetics, record: &SyntheticRecord) -> Value {
    let found = severities(ctx, std::slice::from_ref(record)).await;
    let severity = record
        .alert_monitor_id
        .as_ref()
        .and_then(|id| found.get(id))
        .map(String::as_str);
    view(synthetics, record, severity)
}

// ── The rule a synthetic monitor owns ──

/// A monitor route's answer to one of the rule's writes.
struct Answered {
    status: StatusCode,
    bytes: Bytes,
    headers: HeaderMap,
}

impl Answered {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }

    fn into_response(self) -> Response {
        let mut response = Response::new(Body::from(self.bytes));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        response
    }
}

/// The rule's writes, through the monitor routes' handlers as the caller.
struct Rules<'a> {
    ctx: &'a Ctx,
}

impl Rules<'_> {
    async fn call(
        &self,
        method: Method,
        monitor_id: Option<&str>,
        body: Option<Value>,
    ) -> Answered {
        let (template, params) = match monitor_id {
            None => ("/api/monitors/", Vec::new()),
            Some(id) => (
                "/api/monitors/{monitor_id}",
                vec![("monitor_id".to_owned(), id.to_owned())],
            ),
        };
        let raw_body = body
            .as_ref()
            .map(|body| Bytes::from(body.to_string()))
            .unwrap_or_default();
        let handler = if method == Method::POST {
            create_monitor
        } else if method == Method::PUT {
            update_monitor
        } else {
            delete_monitor
        };
        let ctx = Ctx {
            app: self.ctx.app.clone(),
            method,
            template,
            params,
            query: None,
            headers: HeaderMap::new(),
            body,
            raw_body,
            caller: self.ctx.caller.clone(),
            request_timeout: self.ctx.request_timeout,
            channel: self.ctx.channel,
        };
        let answer = handler(ctx)
            .await
            .unwrap_or_else(IntoResponse::into_response);
        let (parts, body) = answer.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        Answered {
            status: parts.status,
            bytes,
            headers: parts.headers,
        }
    }

    /// Every live monitor carrying `owner`'s label.
    async fn owned(&self, owner: &str) -> Result<Vec<MonitorRecord>, Response> {
        let monitoring = self
            .ctx
            .app
            .monitoring()
            .ok_or_else(|| ApiError::internal().into_response())?;
        Ok(monitoring
            .store
            .live_monitors()
            .await
            .map_err(store_failed)?
            .into_iter()
            .filter(|monitor| {
                monitor.labels.get(OWNER_LABEL).and_then(Value::as_str) == Some(owner)
            })
            .collect())
    }

    /// The id of the rule for `record`: one that already carries its label, brought in step, or
    /// else a new one. `severity`: a new rule's, or critical; set on one taken over when given.
    async fn create(
        &self,
        record: &SyntheticRecord,
        groups: &[String],
        severity: Option<&str>,
    ) -> Result<String, Response> {
        for rule in self.owned(&record.id).await? {
            if self.sync(&rule.id, record, Some(groups), severity).await? {
                return Ok(rule.id);
            }
        }
        let body = json!({
            "name": alert::rule_name(&record.name),
            "description": alert::description(),
            "severity": severity.unwrap_or("critical"),
            "sourceType": "condition",
            "sourceConfig": alert::source_config(&record.id, &record.name, record.interval_seconds),
            "enabled": record.enabled,
            "labels": {OWNER_LABEL: record.id},
            "notificationGroupIds": groups,
            // A synthetic monitor that isn't running does not page: missing data is not a failed run.
            "noDataBehavior": "ignore",
        });
        let answered = self.call(Method::POST, None, Some(body)).await;
        if !answered.status.is_success() {
            return Err(answered.into_response());
        }
        match answered.json().get("id").and_then(Value::as_str) {
            Some(id) => Ok(id.to_owned()),
            None => Err(ApiError::internal().into_response()),
        }
    }

    /// Bring the rule's name, condition and on/off in step with `record`, writing only what
    /// differs, and set its groups and severity when given. False when the rule is gone.
    async fn sync(
        &self,
        rule_id: &str,
        record: &SyntheticRecord,
        groups: Option<&[String]>,
        severity: Option<&str>,
    ) -> Result<bool, Response> {
        let monitoring = self
            .ctx
            .app
            .monitoring()
            .ok_or_else(|| ApiError::internal().into_response())?;
        let Some(rule) = monitoring
            .store
            .monitor(rule_id)
            .await
            .map_err(store_failed)?
        else {
            return Ok(false);
        };
        let mut changes = Map::new();
        let name = alert::rule_name(&record.name);
        if rule.name != name {
            changes.insert("name".into(), json!(name));
        }
        if rule.enabled != record.enabled {
            changes.insert("enabled".into(), json!(record.enabled));
        }
        let source = alert::source_config(&record.id, &record.name, record.interval_seconds);
        let stored_form = condition::admit_condition(&source)
            .map(|admitted| admitted.source_config)
            .unwrap_or_else(|_| source.clone());
        if rule.source_type != "condition"
            || !py_equal(&rule.source_config["condition"], &stored_form["condition"])
        {
            changes.insert("sourceType".into(), json!("condition"));
            changes.insert("sourceConfig".into(), source);
        }
        if let Some(groups) = groups {
            if rule.notification_group_ids != groups {
                changes.insert("notificationGroupIds".into(), json!(groups));
            }
        }
        if let Some(severity) = severity {
            if rule.severity != severity {
                changes.insert("severity".into(), json!(severity));
            }
        }
        if changes.is_empty() {
            return Ok(true);
        }
        let answered = self
            .call(Method::PUT, Some(rule_id), Some(Value::Object(changes)))
            .await;
        match answered.status {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(answered.into_response()),
        }
    }

    /// Delete every rule of `owner`: the one its row names and any other carrying its label.
    async fn delete_owned(&self, owner: &str, rule_id: Option<&str>) -> Result<(), Response> {
        let mut ids: Vec<String> = self
            .owned(owner)
            .await?
            .into_iter()
            .map(|rule| rule.id)
            .collect();
        if let Some(rule_id) = rule_id {
            if !ids.iter().any(|id| id == rule_id) {
                ids.push(rule_id.to_owned());
            }
        }
        ids.sort();
        for id in ids {
            let answered = self.call(Method::DELETE, Some(&id), None).await;
            if !(answered.status.is_success() || answered.status == StatusCode::NOT_FOUND) {
                return Err(answered.into_response());
            }
        }
        Ok(())
    }
}

// ── Handlers ──

fn list(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let records = synthetics.store.list(false).await.map_err(store_failed)?;
        let found = severities(&ctx, &records).await;
        let monitors: Vec<Value> = records
            .iter()
            .map(|record| {
                let severity = record
                    .alert_monitor_id
                    .as_ref()
                    .and_then(|id| found.get(id))
                    .map(String::as_str);
                view(&synthetics, record, severity)
            })
            .collect();
        Ok(json_response(
            StatusCode::OK,
            &json!({"observabilityEnabled": true, "maxMonitors": MAX_MONITORS, "monitors": monitors}),
        ))
    })
}

fn get(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let record = synthetics
            .store
            .get(ctx.param("monitor_id"))
            .await
            .map_err(store_failed)?
            .ok_or_else(not_found)?;
        Ok(json_response(
            StatusCode::OK,
            &one_view(&ctx, &synthetics, &record).await,
        ))
    })
}

/// A definition checked as a run would send it, its URL looked up.
async fn checked(
    synthetics: &Synthetics,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    assertions: &Assertions,
    lookup: bool,
) -> Result<Checked, Response> {
    let checked = check_definition(url, method, headers, assertions).map_err(refused)?;
    if lookup {
        synthetics
            .ensure_public(&checked.0)
            .await
            .map_err(refused)?;
    }
    Ok(checked)
}

async fn run_once(synthetics: &Synthetics, request: &Request) -> Result<Response, Response> {
    match tokio::time::timeout(
        REQUESTED_RUN + Duration::from_secs(5),
        synthetics.run(request),
    )
    .await
    {
        Ok(result) => Ok(json_response(StatusCode::OK, &run_view(&result))),
        Err(_) => Err(ApiError::typed(
            StatusCode::SERVICE_UNAVAILABLE,
            "runner_busy",
            "Struct could not make the run just now. Nothing was learnt about the endpoint. Try \
             again in a few seconds.",
        )
        .with_header(
            http::header::RETRY_AFTER,
            HeaderValue::from_static(RETRY_AFTER_SECONDS),
        )
        .into_response()),
    }
}

fn test(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let body = create_body(&ctx)?;
        let (url, headers, assertions) = checked(
            &synthetics,
            &body.url,
            &body.method,
            &body.headers,
            &body.assertions,
            true,
        )
        .await?;
        let request = Request {
            url,
            method: if body.method == "HEAD" {
                Method::HEAD
            } else {
                Method::GET
            },
            headers,
            timeout: Duration::from_secs(body.timeout_seconds as u64),
            assertions,
        };
        run_once(&synthetics, &request).await
    })
}

fn create(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let body = create_body(&ctx)?;
        let actor = ctx.caller().map_err(IntoResponse::into_response)?.actor();
        let (url, headers, assertions) = checked(
            &synthetics,
            &body.url,
            &body.method,
            &body.headers,
            &body.assertions,
            true,
        )
        .await?;
        let id = uuid::Uuid::new_v4().to_string();
        let sealed = synthetics.seal(&id, &headers).map_err(refused)?;
        let now = chrono::Utc::now();
        let record = SyntheticRecord {
            id: id.clone(),
            name: body.name.clone(),
            url,
            method: body.method.clone(),
            headers: sealed,
            interval_seconds: body.interval_seconds,
            timeout_seconds: body.timeout_seconds,
            assertions: assertions.stored(),
            locations: vec![LOCATION.to_owned()],
            enabled: body.enabled,
            alert_monitor_id: None,
            created_by: Some(actor.clone()),
            next_run_at: None,
            consecutive_failures: 0,
            last_run_at: None,
            last_success_at: None,
            last_status_code: None,
            last_duration_ms: None,
            last_error: None,
            created_at: now,
            updated_at: now,
        };
        let mut stored = match synthetics.store.add(record, MAX_MONITORS).await {
            Ok(stored) => stored,
            Err(SyntheticStoreError::NameTaken) => return Err(name_taken(&body.name)),
            Err(SyntheticStoreError::LimitReached) => {
                return Err(refused(Refusal::Invalid(format!(
                    "An installation can have {MAX_MONITORS} synthetic monitors."
                ))))
            }
            Err(error) => return Err(store_failed(error)),
        };
        tracing::info!(target: AUDIT, action = "create", synthetic_monitor_id = %id, actor = %actor, channel = ctx.channel, "synthetic monitor change");
        if body.alert {
            let rules = Rules { ctx: &ctx };
            let made = rules
                .create(&stored, &body.notification_group_ids, Some(&body.severity))
                .await;
            let linked = match made {
                Ok(rule_id) => synthetics
                    .store
                    .change(
                        &id,
                        &SyntheticChange {
                            alert_monitor_id: Some(Some(rule_id)),
                            ..SyntheticChange::default()
                        },
                        None,
                    )
                    .await
                    .map_err(store_failed),
                Err(answer) => Err(answer),
            };
            match linked {
                Ok(Some(record)) => stored = record,
                Ok(None) => return Err(not_found()),
                Err(answer) => {
                    // No half-made synthetic monitor: its rule, then itself. When the rule can't be
                    // deleted, it is kept, so the rule never belongs to nothing.
                    match rules.delete_owned(&id, None).await {
                        Ok(()) => {
                            let _ = synthetics.store.remove(&id).await;
                        }
                        Err(_) => {
                            tracing::error!(synthetic_monitor_id = %id, "synthetic_monitor.undo_add_failed: kept without its alert link")
                        }
                    }
                    return Err(answer);
                }
            }
        }
        let mut answer = json_response(
            StatusCode::CREATED,
            &one_view(&ctx, &synthetics, &stored).await,
        );
        *answer.status_mut() = StatusCode::CREATED;
        Ok(answer)
    })
}

/// The headers an update sent, with the stored value wherever it sent the mask back.
fn merged_headers(
    stored: &[(String, String)],
    sent: &[(String, String)],
) -> Result<Vec<(String, String)>, Refusal> {
    let mut merged = Vec::new();
    for (place, (name, value)) in sent.iter().enumerate() {
        if value == MASK {
            let Some((_, kept)) = stored
                .iter()
                .find(|(stored_name, _)| stored_name.eq_ignore_ascii_case(name))
            else {
                return Err(Refusal::Invalid(format!(
                    "Header {} was sent with the masked value and has no stored value to keep: \
                     send its value.",
                    place + 1
                )));
            };
            merged.push((name.clone(), kept.clone()));
        } else {
            merged.push((name.clone(), value.clone()));
        }
    }
    Ok(merged)
}

fn update(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let body = update_body(&ctx)?;
        let actor = ctx.caller().map_err(IntoResponse::into_response)?.actor();
        let id = ctx.param("monitor_id").to_owned();
        for _ in 0..EDIT_ATTEMPTS {
            let current = synthetics
                .store
                .get(&id)
                .await
                .map_err(store_failed)?
                .ok_or_else(not_found)?;
            let stored_headers = synthetics
                .open(&id, current.headers.as_deref())
                .map_err(|_| {
                    refused(Refusal::Invalid(
                        "The stored headers can't be read with this server's key: send every \
                         header's value again."
                            .to_owned(),
                    ))
                });
            let method = body
                .method
                .clone()
                .unwrap_or_else(|| current.method.clone());
            let new_url = body.url.as_ref().filter(|url| **url != current.url);
            let headers = match &body.headers {
                Some(sent) => {
                    let stored = match &stored_headers {
                        Ok(stored) => stored.clone(),
                        Err(_) if sent.iter().all(|(_, value)| value != MASK) => Vec::new(),
                        Err(_) => return Err(stored_headers.err().unwrap()),
                    };
                    merged_headers(&stored, sent).map_err(refused)?
                }
                None => stored_headers?,
            };
            let assertions = body
                .assertions
                .clone()
                .unwrap_or_else(|| Assertions::from_stored(&current.assertions));
            let (url, headers, assertions) = checked(
                &synthetics,
                new_url.unwrap_or(&current.url),
                &method,
                &headers,
                &assertions,
                new_url.is_some(),
            )
            .await?;
            let mut change = SyntheticChange::default();
            if let Some(name) = body.name.clone().filter(|name| *name != current.name) {
                change.name = Some(name);
            }
            if let Some(seconds) = body
                .interval_seconds
                .filter(|s| *s != current.interval_seconds)
            {
                change.interval_seconds = Some(seconds);
            }
            if let Some(seconds) = body
                .timeout_seconds
                .filter(|s| *s != current.timeout_seconds)
            {
                change.timeout_seconds = Some(seconds);
            }
            if let Some(enabled) = body.enabled.filter(|e| *e != current.enabled) {
                change.enabled = Some(enabled);
                if enabled {
                    // Turned back on: due at the next round, not whenever its old schedule says.
                    change.next_run_at = Some(None);
                }
            }
            if url != current.url {
                change.url = Some(url);
            }
            if method != current.method {
                change.method = Some(method);
            }
            if body.headers.is_some() {
                change.headers = Some(synthetics.seal(&id, &headers).map_err(refused)?);
            }
            if assertions.stored() != current.assertions {
                change.assertions = Some(assertions.stored());
            }
            let stored = match synthetics
                .store
                .change(&id, &change, Some(&Expected::of(&current)))
                .await
            {
                Ok(Some(stored)) => stored,
                Ok(None) => continue,
                Err(SyntheticStoreError::NameTaken) => {
                    return Err(name_taken(body.name.as_deref().unwrap_or_default()))
                }
                Err(error) => return Err(store_failed(error)),
            };
            tracing::info!(target: AUDIT, action = "update", synthetic_monitor_id = %id, actor = %actor, channel = ctx.channel, "synthetic monitor change");
            let stored = sync_alert(&ctx, &synthetics, stored, &body).await?;
            return Ok(json_response(
                StatusCode::OK,
                &one_view(&ctx, &synthetics, &stored).await,
            ));
        }
        Err(ApiError::typed(
            StatusCode::CONFLICT,
            "synthetic_monitor_changed",
            "The synthetic monitor was changed by someone else while this edit was checked. Read \
             it and try again.",
        )
        .into_response())
    })
}

/// Create, change or delete the rule as the update asks, and bring the one it has in step. A rule
/// someone deleted is forgotten, and made again only when asked.
async fn sync_alert(
    ctx: &Ctx,
    synthetics: &Synthetics,
    record: SyntheticRecord,
    body: &UpdateBody,
) -> Result<SyntheticRecord, Response> {
    let rules = Rules { ctx };
    let groups = body.notification_group_ids.as_deref();
    let severity = body.severity.as_deref();
    let mut rule_id = record.alert_monitor_id.clone();
    if body.alert == Some(false) {
        rules.delete_owned(&record.id, rule_id.as_deref()).await?;
        rule_id = None;
    } else {
        if let Some(id) = &rule_id {
            if !rules.sync(id, &record, groups, severity).await? {
                rule_id = None;
            }
        }
        if rule_id.is_none() && (body.alert == Some(true) || groups.is_some()) {
            rule_id = Some(
                rules
                    .create(&record, groups.unwrap_or_default(), severity)
                    .await?,
            );
        }
    }
    if rule_id == record.alert_monitor_id {
        return Ok(record);
    }
    let change = SyntheticChange {
        alert_monitor_id: Some(rule_id),
        ..SyntheticChange::default()
    };
    Ok(synthetics
        .store
        .change(&record.id, &change, None)
        .await
        .map_err(store_failed)?
        .unwrap_or(record))
}

fn delete(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let actor = ctx.caller().map_err(IntoResponse::into_response)?.actor();
        let id = ctx.param("monitor_id").to_owned();
        let current = synthetics
            .store
            .get(&id)
            .await
            .map_err(store_failed)?
            .ok_or_else(not_found)?;
        Rules { ctx: &ctx }
            .delete_owned(&id, current.alert_monitor_id.as_deref())
            .await?;
        if !synthetics.store.remove(&id).await.map_err(store_failed)? {
            return Err(not_found());
        }
        tracing::info!(target: AUDIT, action = "delete", synthetic_monitor_id = %id, actor = %actor, channel = ctx.channel, "synthetic monitor change");
        let mut answer = Response::new(Body::empty());
        *answer.status_mut() = StatusCode::NO_CONTENT;
        Ok(answer)
    })
}

fn run_now(ctx: Ctx) -> HandlerFuture {
    boxed(async move {
        let synthetics = synthetics(&ctx)?;
        let record = synthetics
            .store
            .get(ctx.param("monitor_id"))
            .await
            .map_err(store_failed)?
            .ok_or_else(not_found)?;
        let headers = synthetics
            .open(&record.id, record.headers.as_deref())
            .map_err(|_| {
                refused(Refusal::Invalid(
                    "The stored headers can't be read with this server's key: send every \
                     header's value again in an update."
                        .to_owned(),
                ))
            })?;
        run_once(&synthetics, &request_of(&record, headers)).await
    })
}
