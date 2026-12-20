//! Monitors: create (with the save-time admission of a condition), read, list and search, change
//! (turning one on or off), delete, silence, their firings (listed, resolved by hand, or their
//! message queued again), and the template and preset catalogs.
//!
//! A monitor is stored as the hosted API stores it, with the same canonical document, defaults and
//! derived fields, so the monitor evaluator checks a monitor saved here exactly as it checks one the
//! hosted API saved. Before a save it checks what the monitor reads as the hosted API does
//! (`monitors_checks`): the policy limits on what one check may read, and one real check of an
//! enabled monitor. What the hosted API does around a save that this server leaves out: the
//! per-account monitor limit, the Managed Monitors rules, and the scheduler and band-training
//! signals (the evaluator finds a changed monitor by its row). Once the server is given SLOs, a
//! monitor an SLO owns is made, changed beyond its groups and deleted only by its SLO
//! (`slos_ownership`).

use std::collections::HashMap;
use std::sync::Arc;

use crate::casefold::casefold;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Map, Value};
use struct_ql::json::Json;
use struct_ql::pyfmt::float_repr;

use super::monitors_body::{self as body, CreateMonitor, UpdateMonitor, LADDER};
use super::monitors_checks::{self as checks, QueryEntity};
use super::monitors_condition as condition;
use super::monitors_receivers::{py_repr, py_strip, refuse_unsafe_webhooks, MAX_DELIVERY_CONFIGS};
use super::monitors_review::{self as review, ReviewReason};
use super::monitors_search::search_services;
use super::monitors_view::{
    firing_view, listed_firing_view, monitor_view, silence_view, FiringView,
};
use super::slos_ownership as ownership;
use crate::auth::Caller;
use crate::error::{json_response, ApiError, Detail};
use crate::receivers::{receiver_count, Fingerprints, Place, Receivers, Secrets};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{
    python_isoformat, AnomalyBandSummary, CloseFirings, FiringQuery, FiringRedispatched,
    FiringResolved, GroupRecord, MonitorChange, MonitorChanged, MonitorCreated, MonitorRecord,
    Monitoring, SilenceChanged, SilenceRecord,
};
use crate::store::slos::SloAlertChange;
use crate::validation::{self as v, Issues};

const NOT_FOUND: &str = "Monitor not found";
/// The source types a monitor can hold. A row left with another reads as absent.
const READABLE_SOURCE_TYPES: [&str; 2] = ["template", "condition"];
/// How many times an update works itself out again when another write changed the monitor first.
const UPDATE_ATTEMPTS: usize = 3;

/// The names a monitor create/update 422 may show, as the hosted API's `InputFreeValidationRoute`
/// collects them from `MonitorCreate`/`MonitorUpdate` and the route parameters: anything else in a
/// place is a key the caller chose, shown as `<key>`.
const MONITOR_BODY_NAMES: [&str; 46] = [
    "alert",
    "cadenceSeconds",
    "cadence_seconds",
    "comparator",
    "condition",
    "critical",
    "deliveryConfigs",
    "delivery_configs",
    "description",
    "enabled",
    "eq",
    "evaluationWindowSeconds",
    "evaluation_window_seconds",
    "forSeconds",
    "for_seconds",
    "groupByKeys",
    "groupExpirySeconds",
    "group_by_keys",
    "group_expiry_seconds",
    "gt",
    "gte",
    "ignore",
    "info",
    "labels",
    "lt",
    "lte",
    "name",
    "neq",
    "noDataBehavior",
    "noDataThresholdSeconds",
    "no_data_behavior",
    "no_data_threshold_seconds",
    "notificationGroupIds",
    "notification_group_ids",
    "recoveryForSeconds",
    "recovery_for_seconds",
    "resolve",
    "severity",
    "sourceConfig",
    "sourceType",
    "source_config",
    "source_type",
    "template",
    "threshold",
    "value",
    "warning",
];

fn create_known() -> Vec<&'static str> {
    let mut known: Vec<&str> = MONITOR_BODY_NAMES.to_vec();
    known.push("req");
    known
}

fn update_known() -> Vec<&'static str> {
    let mut known = create_known();
    known.extend(["monitor_id", "expectedUpdatedAt", "expected_updated_at"]);
    known
}

/// Whether a route of this module answers its 422s without the input; the server asks it for a
/// body that is not JSON.
pub(crate) fn takes_secrets(path: &str) -> Option<Vec<&'static str>> {
    match path {
        "/monitors/" => Some(create_known()),
        "/monitors/{monitor_id}" => Some(update_known()),
        _ => None,
    }
}

/// A monitor create/update 422 without the submitted input or context, matching
/// `InputFreeValidationRoute` on the hosted API.
fn invalid_body(error: ApiError, known: &[&str], fields: &[String]) -> Refused {
    match error.detail {
        Detail::Validation(issues) => json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            &super::monitors_receivers::input_free(&issues, known, fields),
        ),
        _ => refused(error.hiding(fields)),
    }
}

/// An answer that ends a handler early: a refusal, or one the hosted API words with more than a
/// code and a message.
type Refused = Response;

fn refused(error: ApiError) -> Refused {
    error.into_response()
}

fn monitoring(ctx: &Ctx) -> Result<Monitoring, Refused> {
    ctx.app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        refused(ApiError::internal())
    })
}

/// What hides delivery configs' secrets on reads and puts them back on saves.
fn secrets(ctx: &Ctx) -> Secrets<'_> {
    Secrets {
        receivers: ctx.app.receivers().as_ref(),
        fingerprints: Fingerprints::new(&ctx.app.signing_secret().secret),
    }
}

fn store_failed(error: impl std::fmt::Display) -> Refused {
    tracing::error!(%error, "a monitor store read or write failed");
    refused(ApiError::internal())
}

fn not_found() -> Refused {
    refused(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND))
}

fn ok<T: Serialize>(status: StatusCode, answer: &T) -> Result<Response, Refused> {
    Ok(json_response(status, answer))
}

/// 400 for a condition that cannot be saved: one `path: problem; fix` line per problem.
fn invalid_condition(errors: Vec<String>) -> Refused {
    let message = format!(
        "The condition can't be saved:\n{}",
        errors
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"detail": {"code": "invalid_condition", "message": message, "errors": errors}}),
    )
}

/// An admission's refusal, in the words of this server's catalog and named sets
/// ([`condition::presented`]).
pub(crate) fn refused_condition(ctx: &Ctx, lines: Vec<String>) -> Refused {
    let named_sets = ctx
        .app
        .telemetry()
        .map(|telemetry| telemetry.named_sets())
        .unwrap_or_default();
    invalid_condition(condition::presented(
        ctx.app.monitor_catalog(),
        named_sets,
        lines,
    ))
}

/// Python's `json.dumps(value, ensure_ascii=False)`: `", "` between items and `": "` after a key,
/// keys in the value's own order, and strings escaped as Python escapes them, which is how
/// `serde_json` escapes them too.
fn py_json_dumps(value: &Json) -> String {
    let text = |text: &str| serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    match value {
        Json::Null => "null".into(),
        Json::Bool(flag) => flag.to_string(),
        Json::Int(number) => number.to_string(),
        Json::Float(number) if number.is_nan() => "NaN".into(),
        Json::Float(number) if number.is_infinite() && *number > 0.0 => "Infinity".into(),
        Json::Float(number) if number.is_infinite() => "-Infinity".into(),
        Json::Float(number) => float_repr(*number),
        Json::Str(value) => text(value),
        Json::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(py_json_dumps)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Json::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, value)| format!("{}: {}", text(key), py_json_dumps(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The 400 for a new condition monitor without a `presentation` block, as the hosted API writes it:
/// `detail`'s keys in Python's order, and the suggested block's in the order the alert templates
/// keep them, Python's, both in `suggestedPresentation` and in the JSON its text quotes.
#[derive(Serialize)]
struct PresentationRequired<'a> {
    code: &'static str,
    message: String,
    errors: [String; 1],
    #[serde(rename = "suggestedPresentation")]
    suggested_presentation: &'a Json,
}

/// 400 when creating a new condition monitor without a `presentation` block.
fn presentation_required((problem, suggested): (String, Json)) -> Refused {
    let suggestion_json = py_json_dumps(&suggested);
    let line = format!(
        "sourceConfig.condition.presentation: {problem}; add a presentation block to the condition \
         document (e.g. {suggestion_json})"
    );
    let message = format!("The monitor can't be saved without a presentation block:\n- {line}");
    #[derive(Serialize)]
    struct Envelope<'a> {
        detail: PresentationRequired<'a>,
    }
    json_response(
        StatusCode::BAD_REQUEST,
        &Envelope {
            detail: PresentationRequired {
                code: "presentation_required",
                message,
                errors: [line],
                suggested_presentation: &suggested,
            },
        },
    )
}

/// 400 for a preset form that cannot be expanded.
fn invalid_preset(errors: Vec<String>) -> Refused {
    let message = format!(
        "The preset can't be expanded:\n{}",
        errors
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"detail": {"code": "invalid_preset", "message": message, "errors": errors}}),
    )
}

fn text(status: StatusCode, message: impl Into<String>) -> Refused {
    refused(ApiError::text(status, message))
}

fn name_taken(name: &str) -> Refused {
    text(
        StatusCode::CONFLICT,
        format!("A monitor named {} already exists.", py_repr(name)),
    )
}

/// An API key may attach notification groups, never configure a delivery of its own.
fn refuse_api_key_delivery(caller: &Caller, configs: &[Value]) -> Result<(), Refused> {
    let direct = configs
        .iter()
        .any(|entry| entry.get("type").and_then(Value::as_str) != Some("mcp_only"));
    if caller.key_rules() && direct {
        return Err(refused(ApiError::typed(
            StatusCode::FORBIDDEN,
            "api_key_monitor_delivery_not_permitted",
            "An API key can attach existing notification groups. Use the administrator key to \
             configure direct delivery.",
        )));
    }
    Ok(())
}

/// Refuse a monitor's own delivery the installation's receivers do not send
/// ([`Receivers::refusal`]): by default, anything but a webhook.
fn refuse_unsent_deliveries(receivers: &dyn Receivers, configs: &[Value]) -> Result<(), Refused> {
    for entry in configs {
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(refusal) = receivers.refusal(Place::Monitor, kind) {
            return Err(refused(refusal));
        }
    }
    Ok(())
}

/// A delivery config as the hosted API stores it: `{type, repeat_interval_seconds, config}`, a
/// webhook's secret under `hmac_secret` whichever spelling arrived.
fn stored_delivery_config(entry: &Value) -> Value {
    let kind = entry.get("type").cloned().unwrap_or(Value::Null);
    let repeat = match entry
        .get("repeatIntervalSeconds")
        .or_else(|| entry.get("repeat_interval_seconds"))
    {
        None | Some(Value::Null) => Value::Null,
        Some(value) => {
            let mut issues = Issues::new();
            super::monitors_fields::lax_int(&mut issues, &crate::validation::Path::default(), value)
                .map_or(Value::Null, |n| json!(n))
        }
    };
    let mut config: Map<String, Value> = entry
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if kind.as_str() == Some("webhook") {
        if let Some(secret) = config.remove("hmacSecret") {
            let truthy = secret.as_str().is_some_and(|s| !s.is_empty());
            let existing = config
                .get("hmac_secret")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if truthy && !existing {
                config.insert("hmac_secret".into(), secret);
            }
        }
    }
    json!({"type": kind, "repeat_interval_seconds": repeat, "config": Value::Object(config)})
}

/// The check of the groups a monitor attaches, run under the groups' guard: each once, in order,
/// every one live, and at most 20 receivers through its own deliveries and its groups, as the
/// installation's receivers count them.
fn groups_check(
    wanted: Vec<String>,
    configs: Vec<Value>,
    receivers: Arc<dyn Receivers>,
) -> impl Fn(&[GroupRecord]) -> Result<Vec<String>, ApiError> + Send + Sync {
    move |found: &[GroupRecord]| {
        let mut unique: Vec<String> = Vec::new();
        for id in &wanted {
            if !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        let missing: Vec<&str> = unique
            .iter()
            .filter(|id| !found.iter().any(|g| &g.id == *id))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(ApiError::text(
                StatusCode::BAD_REQUEST,
                format!("Unknown notification group(s): {}", missing.join(", ")),
            ));
        }
        let entries = configs
            .iter()
            .chain(found.iter().flat_map(|group| group.destinations.iter()));
        if receiver_count(receivers.as_ref(), entries) > MAX_DELIVERY_CONFIGS {
            return Err(ApiError::text(
                StatusCode::BAD_REQUEST,
                format!(
                    "This monitor would reach more than {MAX_DELIVERY_CONFIGS} receivers through its \
                     delivery configs and notification groups (each Slack channel in a group counts \
                     once)."
                ),
            ));
        }
        Ok(unique)
    }
}

/// The check a save of a monitor's receivers runs under the groups' guard, when it attaches
/// groups. Without groups its own delivery configs are counted here, without the guard: each is
/// one receiver by default, and the body holds at most 20, but the server's receivers may count
/// several for one ([`Receivers::identities`]).
fn attached_groups<'a>(
    wanted: &[String],
    check: &'a (impl Fn(&[GroupRecord]) -> Result<Vec<String>, ApiError> + Send + Sync),
) -> Result<Option<crate::store::monitoring::GroupsCheck<'a>>, Refused> {
    if wanted.is_empty() {
        check(&[]).map_err(refused)?;
        return Ok(None);
    }
    Ok(Some(check as crate::store::monitoring::GroupsCheck<'a>))
}

/// Python's `==` over JSON: numbers equal by value (`1 == 1.0`), objects whatever their order.
pub(crate) fn py_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(x), Some(y)) => x == y,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Bool(x), Value::Number(y)) | (Value::Number(y), Value::Bool(x)) => {
            y.as_f64() == Some(if *x { 1.0 } else { 0.0 })
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| py_equal(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| y.get(key).is_some_and(|other| py_equal(value, other)))
        }
        _ => a == b,
    }
}

/// When a new monitor's first check is due: within its cadence, at most a minute out, at random,
/// so monitors made together do not all check at once.
fn first_check(cadence_seconds: i64, now: DateTime<Utc>) -> DateTime<Utc> {
    let cap_micros = cadence_seconds.clamp(0, 60) * 1_000_000;
    if cap_micros == 0 {
        return now;
    }
    let random = uuid::Uuid::new_v4().as_u128() as u64;
    now + Duration::microseconds((random % cap_micros as u64) as i64)
}

fn is_readable(monitor: &MonitorRecord) -> bool {
    let readable = READABLE_SOURCE_TYPES.contains(&monitor.source_type.as_str());
    if !readable {
        tracing::warn!(
            monitor_id = %monitor.id,
            source_type = %monitor.source_type,
            "a monitor holds a retired source type; it reads as absent until deleted"
        );
    }
    readable
}

/// Each anomaly monitor's band state, from one read of the bands of all of them.
async fn band_states(
    monitoring: &Monitoring,
    monitors: &[MonitorRecord],
    now: DateTime<Utc>,
) -> Result<Vec<Option<&'static str>>, Refused> {
    let anomalous: Vec<String> = monitors
        .iter()
        .filter(|m| {
            condition::anomaly_band_state(&m.source_type, &m.source_config, None, now).is_some()
        })
        .map(|m| m.id.clone())
        .collect();
    let summaries = if anomalous.is_empty() {
        Default::default()
    } else {
        monitoring
            .store
            .band_summaries(&anomalous)
            .await
            .map_err(store_failed)?
    };
    Ok(monitors
        .iter()
        .map(|m| {
            if !anomalous.contains(&m.id) {
                return None;
            }
            let summary = summaries.get(&m.id).map(band_summary);
            condition::anomaly_band_state(&m.source_type, &m.source_config, summary.as_ref(), now)
        })
        .collect())
}

fn band_summary(summary: &AnomalyBandSummary) -> condition::BandSummary {
    condition::BandSummary {
        oldest_trained_at: summary.oldest_trained_at.clone(),
        groups: summary.groups.clone(),
    }
}

// ── Reads ──

async fn list(ctx: Ctx) -> Result<Response, Refused> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let include_review_reasons =
        v::query_bool(&mut issues, "include_review_reasons", &values, false);
    issues.finish().map_err(refused)?;
    let monitoring = monitoring(&ctx)?;
    let term = values
        .get("q")
        .map(|q| casefold(super::monitors_receivers::py_strip(q)))
        .unwrap_or_default();
    let rows = monitoring
        .store
        .live_monitors()
        .await
        .map_err(store_failed)?;
    let shown: Vec<MonitorRecord> = rows
        .into_iter()
        .filter(is_readable)
        .filter(|m| {
            term.is_empty()
                || casefold(&m.name).contains(&term)
                || casefold(m.description.as_deref().unwrap_or("")).contains(&term)
                || search_services(m)
                    .iter()
                    .any(|service| casefold(service).contains(&term))
        })
        .collect();
    let now = ctx.app.clock().now();
    let reasons = if include_review_reasons {
        Some(review_reasons(&monitoring, &shown, now).await?)
    } else {
        None
    };
    let states = band_states(&monitoring, &shown, now).await?;
    let keys = secrets(&ctx);
    let monitors: Vec<_> = shown
        .iter()
        .zip(states)
        .enumerate()
        .map(|(at, (m, state))| {
            let view = monitor_view(m, state, Some(&keys), ctx.app.monitor_catalog());
            match &reasons {
                Some(reasons) => view.with_review_reasons(reasons[at].clone()),
                None => view,
            }
        })
        .collect();
    ok(StatusCode::OK, &json!({ "monitors": monitors }))
}

/// Each monitor's reasons to need a look (`_with_review_reasons`): one read of the firings of the
/// last 90 days, and one of when the monitors that may be quiet last fired.
async fn review_reasons(
    monitoring: &Monitoring,
    monitors: &[MonitorRecord],
    now: DateTime<Utc>,
) -> Result<Vec<Vec<ReviewReason>>, Refused> {
    let facts = monitoring
        .store
        .review_facts(now - review::week(), now - review::quarter())
        .await
        .map_err(store_failed)?;
    let quiet = review::quiet_candidates(monitors, &facts, now);
    let last_fired = monitoring
        .store
        .last_fired(&quiet)
        .await
        .map_err(store_failed)?;
    Ok(monitors
        .iter()
        .map(|monitor| {
            review::review_reasons(
                monitor,
                facts.get(&monitor.id),
                last_fired.get(&monitor.id).copied(),
                now,
            )
        })
        .collect())
}

async fn live_readable(monitoring: &Monitoring, id: &str) -> Result<MonitorRecord, Refused> {
    match monitoring.store.monitor(id).await.map_err(store_failed)? {
        Some(monitor) if is_readable(&monitor) => Ok(monitor),
        _ => Err(not_found()),
    }
}

async fn get(ctx: Ctx) -> Result<Response, Refused> {
    let monitoring = monitoring(&ctx)?;
    let monitor = live_readable(&monitoring, ctx.param("monitor_id")).await?;
    let state = band_states(
        &monitoring,
        std::slice::from_ref(&monitor),
        ctx.app.clock().now(),
    )
    .await?
    .pop()
    .flatten();
    ok(
        StatusCode::OK,
        &monitor_view(
            &monitor,
            state,
            Some(&secrets(&ctx)),
            ctx.app.monitor_catalog(),
        ),
    )
}

// ── Create ──

/// What a write saves as the monitor's query: a condition decides all of it.
struct Definition {
    source_config: Value,
    evaluation_window_seconds: i64,
    cadence_seconds: i64,
    group_by_keys: Vec<String>,
    threshold: Value,
}

fn template_refusal(source_config: &Value, why: String) -> Refused {
    let id = condition::canonical_source_config(source_config)
        .get("template_id")
        .cloned()
        .unwrap_or(Value::Null);
    let shown = match &id {
        Value::String(text) => py_repr(text),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    };
    text(
        StatusCode::BAD_REQUEST,
        format!("Template {shown} can't run as a condition: {why}"),
    )
}

/// What a save checks of the condition it admitted before it reads anything: what Struct can't
/// check in it (`checks::unrunnable`, this server's own refusal), then `_check_condition_limits`,
/// the policy limits on what one check of the condition may read.
async fn check_limits(
    ctx: &Ctx,
    monitoring: &Monitoring,
    admitted: &condition::AdmittedCondition,
) -> Result<(), Refused> {
    if let Some(problem) = checks::unrunnable(&ctx.app, admitted)? {
        return Err(invalid_condition(vec![problem]));
    }
    let problems = checks::limit_problems(&ctx.app, monitoring, &admitted.source_config).await?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(invalid_condition(problems))
    }
}

async fn new_definition(
    ctx: &Ctx,
    monitoring: &Monitoring,
    input: &CreateMonitor,
) -> Result<Definition, Refused> {
    if input.source_type == "condition" {
        let admitted = condition::admit_condition(&input.source_config)
            .map_err(|lines| refused_condition(ctx, lines))?;
        condition::check_condition_fields(
            &admitted,
            input.evaluation_window_seconds,
            input.cadence_seconds,
            &input.group_by_keys,
            input.threshold.as_ref(),
            None,
        )
        .map_err(invalid_condition)?;
        condition::check_required_presentation(&admitted.source_config, &input.name)
            .map_err(presentation_required)?;
        check_limits(ctx, monitoring, &admitted).await?;
        condition::refuse_each_new_row_hold(&admitted.source_config, input.for_seconds)
            .map_err(invalid_condition)?;
        return Ok(Definition {
            source_config: admitted.source_config,
            evaluation_window_seconds: admitted.evaluation_window_seconds,
            cadence_seconds: admitted.cadence_seconds,
            group_by_keys: admitted.group_by_keys,
            threshold: admitted.threshold.unwrap_or_else(|| json!({})),
        });
    }
    let (Some(window), Some(cadence), Some(threshold)) = (
        input.evaluation_window_seconds,
        input.cadence_seconds,
        input.threshold.clone(),
    ) else {
        return Err(text(
            StatusCode::BAD_REQUEST,
            "threshold, evaluationWindowSeconds and cadenceSeconds are required",
        ));
    };
    if let Some(why) =
        condition::unoffered_template(ctx.app.monitor_catalog(), &input.source_config)
    {
        return Err(template_refusal(&input.source_config, why));
    }
    let expanded = condition::template_condition(
        &input.source_config,
        &threshold,
        window,
        Some(cadence),
        &input.group_by_keys,
    )
    .map_err(|why| template_refusal(&input.source_config, why))?;
    check_limits(ctx, monitoring, &expanded).await?;
    Ok(Definition {
        source_config: input.source_config.clone(),
        evaluation_window_seconds: window,
        cadence_seconds: cadence,
        group_by_keys: input.group_by_keys.clone(),
        threshold,
    })
}

async fn create(ctx: Ctx) -> Result<Response, Refused> {
    let receivers = ctx.app.receivers().clone();
    let input = body::create_body(
        ctx.body.as_ref(),
        ctx.app.webhook_networks(),
        receivers.as_ref(),
    )
    .map_err(|error| invalid_body(error, &create_known(), &receivers.secret_fields()))?;
    let caller = ctx.caller().map_err(refused)?.clone();
    refuse_api_key_delivery(&caller, &input.delivery_configs)?;
    if ctx.app.slos().is_some() {
        // Only an SLO makes a monitor with its label: its burn alerts.
        ownership::refuse_unless_owner(None, Some(&input.labels), false)?;
        ownership::admit(
            &ctx,
            &input.labels,
            SloAlertChange::Create {
                enabled: input.enabled,
            },
        )
        .await?;
    }
    refuse_unsent_deliveries(receivers.as_ref(), &input.delivery_configs)?;
    let monitoring = monitoring(&ctx)?;
    if monitoring
        .store
        .monitor_named(&input.name)
        .await
        .map_err(store_failed)?
        .is_some()
    {
        return Err(name_taken(&input.name));
    }
    receivers
        .refuse_hidden(&input.delivery_configs)
        .map_err(refused)?;
    refuse_unsafe_webhooks(
        &input.delivery_configs,
        "deliveryConfigs",
        &monitoring.webhook_networks,
        monitoring.resolver.as_ref(),
    )
    .await
    .map_err(refused)?;
    let definition = new_definition(&ctx, &monitoring, &input).await?;
    if input.enabled {
        // One real check before anything is saved. A disabled monitor runs no checks, so it is
        // checked when it is turned on.
        let query = QueryEntity {
            source_type: input.source_type.clone(),
            source_config: definition.source_config.clone(),
            evaluation_window_seconds: definition.evaluation_window_seconds,
            cadence_seconds: definition.cadence_seconds,
            group_by_keys: definition.group_by_keys.clone(),
            threshold: definition.threshold.clone(),
        };
        checks::check_before_save(&ctx.app, &monitoring, &query, None).await?;
    }
    let now = ctx.app.clock().now();
    let actor = caller.actor();
    let delivery_configs: Vec<Value> = input
        .delivery_configs
        .iter()
        .map(stored_delivery_config)
        .collect();
    let record = MonitorRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: input.name.clone(),
        description: input.description.clone(),
        severity: input.severity.clone(),
        source_type: input.source_type.clone(),
        source_config: definition.source_config,
        evaluation_window_seconds: definition.evaluation_window_seconds,
        cadence_seconds: definition.cadence_seconds,
        threshold: definition.threshold,
        for_seconds: input.for_seconds,
        recovery_for_seconds: input.recovery_for_seconds,
        enabled: input.enabled,
        silenced_until: None,
        current_state: "inactive".into(),
        next_eval_at: first_check(definition.cadence_seconds, now),
        last_evaluated_at: None,
        labels: input.labels.clone(),
        group_by_keys: definition.group_by_keys,
        delivery_configs: delivery_configs.clone(),
        notification_group_ids: input.notification_group_ids.clone(),
        no_data_behavior: condition::resolve_no_data_behavior(
            ctx.app.monitor_catalog(),
            &input.source_type,
            &input.source_config,
            input.no_data_behavior.as_deref(),
        ),
        no_data_threshold_seconds: input.no_data_threshold_seconds,
        group_expiry_seconds: input.group_expiry_seconds,
        deleted_at: None,
        created_by: Some(actor.clone()),
        updated_by: Some(actor.clone()),
        created_at: now,
        updated_at: now,
        failed_checks_in_a_row: 0,
        last_check_error: None,
        unhealthy_since: None,
    };
    let check = groups_check(
        input.notification_group_ids.clone(),
        delivery_configs,
        receivers.clone(),
    );
    let groups = attached_groups(&input.notification_group_ids, &check)?;
    match monitoring
        .store
        .create_monitor(record, groups)
        .await
        .map_err(store_failed)?
    {
        MonitorCreated::Created(monitor) => {
            tracing::info!(target: "struct_api::audit", action = "create", monitor_id = %monitor.id, actor = %actor, channel = ctx.channel, "monitor change");
            ok(
                StatusCode::CREATED,
                &monitor_view(
                    &monitor,
                    None,
                    Some(&secrets(&ctx)),
                    ctx.app.monitor_catalog(),
                ),
            )
        }
        MonitorCreated::NameTaken => Err(name_taken(&input.name)),
        MonitorCreated::Refused(refusal) => Err(refused(refusal)),
    }
}

// ── Update ──

/// Whether an update to what will be a condition monitor admits its condition again: a
/// conversion, a changed document, a re-enable, or a sent window, cadence or group keys that
/// differ from the stored ones.
fn readmits_condition(existing: &MonitorRecord, req: &UpdateMonitor) -> bool {
    if existing.source_type != "condition" {
        return true;
    }
    if req
        .source_config
        .as_ref()
        .is_some_and(|config| !py_equal(config, &existing.source_config))
    {
        return true;
    }
    if req.enabled == Some(true) && !existing.enabled {
        return true;
    }
    req.evaluation_window_seconds
        .is_some_and(|w| w != existing.evaluation_window_seconds)
        || req
            .cadence_seconds
            .is_some_and(|c| c != existing.cadence_seconds)
        || req
            .group_by_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty() && *keys != existing.group_by_keys)
}

/// An update worked out against the monitor as stored now: the changed monitor, what the change
/// does to its firings, and the query its check checks, when it needs one.
struct Planned {
    changed: MonitorRecord,
    groups_change: bool,
    close: CloseFirings,
    retire_holds: bool,
    query: Option<QueryEntity>,
}

/// What an update's validation decides before anything changes (`_validate_update`): the request
/// (a condition's empty group keys count as not sent), the condition it admits again, and the
/// group keys the monitor will have.
struct Validated {
    req: UpdateMonitor,
    admitted: Option<condition::AdmittedCondition>,
    target_group_by_keys: Vec<String>,
}

impl Validated {
    /// `_updated_query`: the monitor's query after the update, when the update needs a check.
    fn query(&self, existing: &MonitorRecord) -> Option<QueryEntity> {
        let req = &self.req;
        let source_type = req
            .source_type
            .clone()
            .unwrap_or_else(|| existing.source_type.clone());
        let changed = match &self.admitted {
            Some(admitted) => QueryEntity {
                source_type,
                source_config: admitted.source_config.clone(),
                evaluation_window_seconds: admitted.evaluation_window_seconds,
                cadence_seconds: admitted.cadence_seconds,
                group_by_keys: admitted.group_by_keys.clone(),
                threshold: admitted.threshold.clone().unwrap_or_else(|| json!({})),
            },
            None => QueryEntity {
                source_type,
                source_config: req
                    .source_config
                    .clone()
                    .unwrap_or_else(|| existing.source_config.clone()),
                evaluation_window_seconds: req
                    .evaluation_window_seconds
                    .unwrap_or(existing.evaluation_window_seconds),
                cadence_seconds: req.cadence_seconds.unwrap_or(existing.cadence_seconds),
                group_by_keys: req
                    .group_by_keys
                    .clone()
                    .unwrap_or_else(|| existing.group_by_keys.clone()),
                threshold: req
                    .threshold
                    .clone()
                    .unwrap_or_else(|| existing.threshold.clone()),
            },
        };
        let enabled_after = req.enabled.unwrap_or(existing.enabled);
        let turned_on = req.enabled == Some(true) && !existing.enabled;
        checks::updated_query(existing, &changed, enabled_after, turned_on)
    }
}

/// `_may_change_query`: only an update that could change what the monitor queries, or turn it on,
/// can need a check.
fn may_change_query(input: &UpdateMonitor) -> bool {
    checks::may_change_query(
        input.enabled,
        input.source_type.is_some(),
        input.source_config.is_some(),
        input.group_by_keys.is_some(),
        input.evaluation_window_seconds.is_some(),
        input.cadence_seconds.is_some(),
    )
}

async fn validate_update(
    ctx: &Ctx,
    monitoring: &Monitoring,
    existing: &MonitorRecord,
    input: &UpdateMonitor,
) -> Result<Validated, Refused> {
    if ctx.app.slos().is_some() {
        ownership::refuse_unless_owner(
            Some(&existing.labels),
            input.labels.as_ref(),
            ownership::changes_only_groups(input),
        )?;
        ownership::admit(
            ctx,
            &existing.labels,
            SloAlertChange::Update {
                enabled: existing.enabled,
                requested: input.enabled,
            },
        )
        .await?;
    }
    let mut req = input.clone();
    if let Some(name) = req.name.as_ref().filter(|n| **n != existing.name) {
        if let Some(other) = monitoring
            .store
            .monitor_named(name)
            .await
            .map_err(store_failed)?
        {
            if other.id != existing.id {
                return Err(name_taken(name));
            }
        }
    }
    let target_source_type = req
        .source_type
        .clone()
        .unwrap_or_else(|| existing.source_type.clone());
    let target_source_config = req
        .source_config
        .clone()
        .unwrap_or_else(|| existing.source_config.clone());
    if target_source_type == "condition" && req.group_by_keys.as_ref().is_some_and(|k| k.is_empty())
    {
        req.group_by_keys = None;
    }
    if (req.source_config.is_some() || req.source_type.is_some())
        && target_source_type == "template"
        && !names_a_template(&target_source_config)
    {
        return Err(text(
            StatusCode::BAD_REQUEST,
            format!(
                "sourceConfig does not match sourceType {}: 1 validation error for \
                 TemplateSourceConfig\ntemplateId\n  Field required",
                py_repr(&target_source_type)
            ),
        ));
    }
    let mut target_group_by_keys = req
        .group_by_keys
        .clone()
        .unwrap_or_else(|| existing.group_by_keys.clone());
    let effective_cadence = req.cadence_seconds.unwrap_or(existing.cadence_seconds);
    if target_source_type != "condition" && !LADDER.contains(&effective_cadence) {
        return Err(text(
            StatusCode::BAD_REQUEST,
            format!(
                "cadenceSeconds must be one of (60, 300, 900, 3600) for {target_source_type} \
                 monitors (got {effective_cadence}); 7200 and 21600 are for condition monitors"
            ),
        ));
    }
    let stored_threshold = (existing
        .threshold
        .as_object()
        .is_some_and(|o| !o.is_empty()))
    .then_some(&existing.threshold);
    let mut admitted = None;
    if target_source_type == "condition" {
        if readmits_condition(existing, &req) {
            let condition = condition::admit_condition(&target_source_config)
                .map_err(|lines| refused_condition(ctx, lines))?;
            condition::check_condition_fields(
                &condition,
                req.evaluation_window_seconds,
                req.cadence_seconds,
                req.group_by_keys.as_deref().unwrap_or(&[]),
                req.threshold.as_ref(),
                stored_threshold,
            )
            .map_err(invalid_condition)?;
            if !ownership::restoring() {
                check_limits(ctx, monitoring, &condition).await?;
            }
            target_group_by_keys = condition.group_by_keys.clone();
            admitted = Some(condition);
        } else if let Some(sent) = req.threshold.as_ref() {
            if let Some(problem) = condition::threshold_problem(Some(sent), stored_threshold, None)
            {
                return Err(invalid_condition(vec![problem]));
            }
        }
        let held_config = admitted
            .as_ref()
            .map_or(&target_source_config, |c| &c.source_config);
        condition::refuse_each_new_row_hold(
            held_config,
            req.for_seconds.unwrap_or(existing.for_seconds),
        )
        .map_err(invalid_condition)?;
    } else if req.group_by_keys.is_some()
        || req.source_type.is_some()
        || req.source_config.is_some()
        || req.evaluation_window_seconds.is_some()
        || (req.cadence_seconds.is_some() && target_source_type == "template")
        || (req.enabled == Some(true) && !existing.enabled && target_source_type == "template")
    {
        if target_source_type != "template" {
            return Err(text(
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown sourceType {}: write a condition monitor (sourceType \"condition\").",
                    py_repr(&target_source_type)
                ),
            ));
        }
        let threshold = req
            .threshold
            .clone()
            .unwrap_or_else(|| existing.threshold.clone());
        if let Some(why) =
            condition::unoffered_template(ctx.app.monitor_catalog(), &target_source_config)
        {
            return Err(template_refusal(&target_source_config, why));
        }
        let expanded = condition::template_condition(
            &target_source_config,
            &threshold,
            req.evaluation_window_seconds
                .unwrap_or(existing.evaluation_window_seconds),
            Some(req.cadence_seconds.unwrap_or(existing.cadence_seconds)),
            &target_group_by_keys,
        )
        .map_err(|why| template_refusal(&target_source_config, why))?;
        check_limits(ctx, monitoring, &expanded).await?;
    }
    Ok(Validated {
        req,
        admitted,
        target_group_by_keys,
    })
}

async fn plan_update(
    ctx: &Ctx,
    monitoring: &Monitoring,
    keys: &Secrets<'_>,
    existing: &MonitorRecord,
    input: &UpdateMonitor,
    actor: &str,
) -> Result<Planned, Refused> {
    let validated = validate_update(ctx, monitoring, existing, input).await?;
    let query = validated.query(existing);
    let Validated {
        req,
        admitted,
        target_group_by_keys,
    } = validated;
    let mut changed = existing.clone();
    if let Some(name) = &req.name {
        changed.name = name.clone();
    }
    if let Some(description) = &req.description {
        changed.description = Some(description.clone());
    }
    if let Some(severity) = &req.severity {
        changed.severity = severity.clone();
    }
    if let Some(source_type) = &req.source_type {
        changed.source_type = source_type.clone();
    }
    if let Some(source_config) = &req.source_config {
        changed.source_config = source_config.clone();
    }
    if let Some(window) = req.evaluation_window_seconds {
        changed.evaluation_window_seconds = window;
    }
    if let Some(cadence) = req.cadence_seconds {
        changed.cadence_seconds = cadence;
    }
    if let Some(threshold) = &req.threshold {
        changed.threshold = threshold.clone();
    }
    if let Some(for_seconds) = req.for_seconds {
        changed.for_seconds = for_seconds;
    }
    if let Some(recovery) = req.recovery_for_seconds {
        changed.recovery_for_seconds = recovery;
    }
    if let Some(enabled) = req.enabled {
        changed.enabled = enabled;
    }
    if let Some(labels) = &req.labels {
        changed.labels = labels.clone();
    }
    if let Some(keys) = &req.group_by_keys {
        changed.group_by_keys = keys.clone();
    }
    if let Some(configs) = &req.delivery_configs {
        let restored = keys
            .restore(configs.clone(), &existing.delivery_configs)
            .map_err(refused)?;
        refuse_unsafe_webhooks(
            &restored,
            "deliveryConfigs",
            &monitoring.webhook_networks,
            monitoring.resolver.as_ref(),
        )
        .await
        .map_err(refused)?;
        changed.delivery_configs = restored.iter().map(stored_delivery_config).collect();
    }
    let groups_change = req.notification_group_ids.is_some() || req.delivery_configs.is_some();
    if let Some(ids) = &req.notification_group_ids {
        changed.notification_group_ids = ids.clone();
    }
    if let Some(behavior) = &req.no_data_behavior {
        changed.no_data_behavior = behavior.clone();
    }
    if let Some(seconds) = req.no_data_threshold_seconds {
        changed.no_data_threshold_seconds = seconds;
    }
    if let Some(condition) = &admitted {
        changed.source_config = condition.source_config.clone();
        changed.evaluation_window_seconds = condition.evaluation_window_seconds;
        changed.cadence_seconds = condition.cadence_seconds;
        changed.group_by_keys = condition.group_by_keys.clone();
        changed.threshold = condition.threshold.clone().unwrap_or_else(|| json!({}));
    }
    if let Some(expiry) = req.group_expiry_seconds {
        changed.group_expiry_seconds = expiry;
    }
    changed.updated_by = Some(actor.to_owned());
    let close = if existing.enabled && !changed.enabled {
        CloseFirings::All {
            reason: "monitor_disabled",
        }
    } else if req.group_by_keys.is_some() || admitted.is_some() {
        CloseFirings::OutsideKeys {
            keys: target_group_by_keys,
            reason: "monitor_grouping_changed",
        }
    } else {
        CloseFirings::None
    };
    Ok(Planned {
        changed,
        groups_change,
        close,
        retire_holds: req.recovery_for_seconds == Some(0),
        query,
    })
}

/// `_check_update`: the update validated as it will be planned, and its one real check, before
/// anything is written; the query identity it checked. None when the monitor is gone or the update
/// needs no check.
async fn check_update(
    ctx: &Ctx,
    monitoring: &Monitoring,
    id: &str,
    input: &UpdateMonitor,
) -> Result<Option<Value>, Refused> {
    let existing = match monitoring.store.monitor(id).await.map_err(store_failed)? {
        Some(monitor) if is_readable(&monitor) => monitor,
        _ => return Ok(None),
    };
    let validated = validate_update(ctx, monitoring, &existing, input).await?;
    let Some(query) = validated.query(&existing) else {
        return Ok(None);
    };
    if !ownership::restoring() {
        checks::check_before_save(&ctx.app, monitoring, &query, Some(&existing.id)).await?;
    }
    Ok(Some(checks::query_identity(&query)))
}

/// 409 while a check of the monitor holds its write guard, as it reads the monitor again and writes
/// its result: the hosted API's answer (`MonitorGroupingBusy`), a plain detail. Nothing was
/// written.
fn write_busy() -> Refused {
    text(
        StatusCode::CONFLICT,
        "Monitor grouping/state write is busy; retry.",
    )
}

/// [`write_busy`] while a check holds the monitor's write guard. The hosted routes take the guard
/// before a silence's other refusals and before those of an update that runs no check, so they
/// answer busy first; the store's write takes the guard again for itself.
async fn refuse_while_checked(monitoring: &Monitoring, id: &str) -> Result<(), Refused> {
    if monitoring
        .store
        .write_guard_busy(id)
        .await
        .map_err(store_failed)?
    {
        return Err(write_busy());
    }
    Ok(())
}

fn changed_during_check() -> Refused {
    refused(ApiError::typed(
        StatusCode::CONFLICT,
        "monitor_changed_during_check",
        "The monitor changed while this update's check ran, so the update wasn't saved. Read the \
         monitor again and send the update again.",
    ))
}

/// Whether a template's source config has its `template_id` as text.
fn names_a_template(config: &Value) -> bool {
    let object = config.as_object();
    matches!(
        object.and_then(|o| o.get("template_id").or_else(|| o.get("templateId"))),
        Some(Value::String(_))
    )
}

async fn update(ctx: Ctx) -> Result<Response, Refused> {
    let receivers = ctx.app.receivers().clone();
    let input = body::update_body(
        ctx.body.as_ref(),
        ctx.app.webhook_networks(),
        receivers.as_ref(),
    )
    .map_err(|error| invalid_body(error, &update_known(), &receivers.secret_fields()))?;
    let caller = ctx.caller().map_err(refused)?.clone();
    if let Some(configs) = &input.delivery_configs {
        refuse_api_key_delivery(&caller, configs)?;
        refuse_unsent_deliveries(receivers.as_ref(), configs)?;
    }
    let monitoring = monitoring(&ctx)?;
    let keys = secrets(&ctx);
    let id = ctx.param("monitor_id").to_owned();
    let actor = caller.actor();
    // An update that could change what the monitor queries, or turn it on, gets its one real check
    // before anything is written; each attempt then saves only the query that was checked. Any
    // other update reads nothing first: as in the hosted API, a busy write guard refuses it before
    // its own refusals, such as a name another monitor has.
    let checked = if may_change_query(&input) {
        check_update(&ctx, &monitoring, &id, &input).await?
    } else {
        refuse_while_checked(&monitoring, &id).await?;
        None
    };
    let expected = ownership::current()
        .map(|write| write.expected)
        .unwrap_or_default();
    for _ in 0..UPDATE_ATTEMPTS {
        let existing = live_readable(&monitoring, &id).await?;
        if !ownership::holds(&existing, &expected) {
            // Compared with the monitor this attempt writes over: the store refuses the write when
            // the monitor changed after this read, and the next attempt compares again.
            return Err(ownership::changed_meanwhile());
        }
        // Checked again on each attempt, so a save that lands while this one is planned is never
        // overwritten with what the caller read.
        if input
            .expected_updated_at
            .is_some_and(|expected| expected != existing.updated_at)
        {
            return Err(ownership::changed_meanwhile());
        }
        let planned = plan_update(&ctx, &monitoring, &keys, &existing, &input, &actor).await?;
        if let Some(query) = &planned.query {
            if Some(checks::query_identity(query)) != checked {
                // Another write changed the monitor while this update's check ran, so the query
                // it would save now was never checked.
                return Err(changed_during_check());
            }
        }
        let check = groups_check(
            planned.changed.notification_group_ids.clone(),
            planned.changed.delivery_configs.clone(),
            receivers.clone(),
        );
        let groups = match planned.groups_change {
            true => attached_groups(&planned.changed.notification_group_ids, &check)?,
            false => None,
        };
        let change = MonitorChange {
            expected: &existing,
            expected_updated_at: input.expected_updated_at,
            changed: planned.changed,
            groups,
            retire_holds: planned.retire_holds,
            close: planned.close,
            now: ctx.app.clock().now(),
        };
        match monitoring
            .store
            .update_monitor(&id, change)
            .await
            .map_err(store_failed)?
        {
            MonitorChanged::Updated(monitor) => {
                tracing::info!(target: "struct_api::audit", action = "update", monitor_id = %monitor.id, actor = %actor, channel = ctx.channel, "monitor change");
                return ok(
                    StatusCode::OK,
                    &monitor_view(&monitor, None, Some(&keys), ctx.app.monitor_catalog()),
                );
            }
            MonitorChanged::NotFound => return Err(not_found()),
            MonitorChanged::NameTaken => {
                return Err(name_taken(input.name.as_deref().unwrap_or("")))
            }
            MonitorChanged::Refused(refusal) => return Err(refused(refusal)),
            MonitorChanged::Busy => return Err(write_busy()),
            MonitorChanged::Changed => continue,
        }
    }
    Err(changed_during_check())
}

// ── Delete, silence ──

async fn delete(ctx: Ctx) -> Result<Response, Refused> {
    let caller = ctx.caller().map_err(refused)?.clone();
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("monitor_id");
    if ctx.app.slos().is_some() {
        if let Some(existing) = monitoring.store.monitor(id).await.map_err(store_failed)? {
            ownership::refuse_unless_owner(Some(&existing.labels), None, false)?;
            ownership::admit(&ctx, &existing.labels, SloAlertChange::Delete).await?;
        }
    }
    let deleted = monitoring
        .store
        .delete_monitor(id, ctx.app.clock().now())
        .await
        .map_err(store_failed)?;
    if !deleted {
        return Err(not_found());
    }
    tracing::info!(target: "struct_api::audit", action = "delete", monitor_id = %id, actor = %caller.actor(), channel = ctx.channel, "monitor change");
    ok(StatusCode::OK, &json!({ "deleted": true }))
}

async fn silence(ctx: Ctx) -> Result<Response, Refused> {
    let input = body::silence_body(ctx.body.as_ref()).map_err(refused)?;
    let caller = ctx.caller().map_err(refused)?.clone();
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("monitor_id").to_owned();
    // As in the hosted API, a busy write guard refuses a silence before its own refusals, such as
    // a time that has passed.
    refuse_while_checked(&monitoring, &id).await?;
    live_readable(&monitoring, &id).await?;
    let now = ctx.app.clock().now();
    if input.silenced_until <= now {
        return Err(text(
            StatusCode::BAD_REQUEST,
            "silencedUntil must be in the future.",
        ));
    }
    let record = SilenceRecord {
        id: uuid::Uuid::new_v4().to_string(),
        monitor_id: id,
        silenced_until: input.silenced_until,
        reason: input.reason,
        created_by: Some(caller.actor()),
        created_at: now,
        updated_at: now,
    };
    match monitoring
        .store
        .silence_monitor(record, None)
        .await
        .map_err(store_failed)?
    {
        SilenceChanged::Done(silence) => ok(StatusCode::OK, &silence_view(&silence)),
        SilenceChanged::NotFound => Err(not_found()),
        SilenceChanged::Busy => Err(write_busy()),
    }
}

async fn unsilence(ctx: Ctx) -> Result<Response, Refused> {
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("monitor_id");
    match monitoring
        .store
        .unsilence_monitor(id, ctx.app.clock().now())
        .await
        .map_err(store_failed)?
    {
        SilenceChanged::Done(ended) => ok(
            StatusCode::OK,
            &json!({ "unsilenced": true, "ended": ended }),
        ),
        SilenceChanged::NotFound => Err(not_found()),
        SilenceChanged::Busy => Err(write_busy()),
    }
}

// ── A firing closed by hand ──

/// A time as Python's `str(datetime)` writes an aware UTC one: `2026-11-02 10:00:00+00:00`.
fn python_str(at: DateTime<Utc>) -> String {
    python_isoformat(at).replacen('T', " ", 1)
}

async fn resolve(ctx: Ctx) -> Result<Response, Refused> {
    let input = body::firing_action_body(ctx.body.as_ref()).map_err(refused)?;
    let caller = ctx.caller().map_err(refused)?.clone();
    let monitoring = monitoring(&ctx)?;
    let monitor_id = ctx.param("monitor_id");
    let firing_id = ctx.param("firing_id");
    let now = ctx.app.clock().now();
    let actor = caller.actor();
    let mut details = json!({
        "resolved_reason": "manual",
        "resolved_by": actor,
        "resolved_at": python_isoformat(now),
    });
    if let Some(reason) = input.reason.filter(|reason| !reason.is_empty()) {
        details["manual_resolve_reason"] = Value::String(reason);
    }
    match monitoring
        .store
        .resolve_firing(monitor_id, firing_id, details, now)
        .await
        .map_err(store_failed)?
    {
        FiringResolved::Resolved(firing) => {
            tracing::info!(target: "struct_api::audit", action = "resolve", monitor_id = %monitor_id, firing_id = %firing_id, actor = %actor, channel = ctx.channel, "monitor change");
            ok(StatusCode::OK, &firing_view(&firing))
        }
        FiringResolved::NotFound => Err(text(StatusCode::NOT_FOUND, "Monitor or firing not found")),
        FiringResolved::AlreadyClosed(firing) => Err(text(
            StatusCode::CONFLICT,
            format!(
                "Firing {firing_id} is already closed (state={}, ended_at={}).",
                py_repr(&firing.state),
                firing
                    .ended_at
                    .map_or_else(|| "None".to_owned(), python_str)
            ),
        )),
    }
}

// ── A firing's message sent again ──

/// Queues a firing's message again for the evaluator to send, where the hosted API sends it from
/// the request: an open firing's page to every receiver, a closed firing's all-clear to the
/// receivers still missing it ([`crate::store::monitoring::MonitorStore::redispatch_firing`]).
/// The answer is the firing as it is. With nothing sent here, the hosted 502 for a send that failed
/// has no counterpart: the evaluator retries the row on its schedule, for up to 24 hours.
async fn redispatch(ctx: Ctx) -> Result<Response, Refused> {
    body::firing_action_body(ctx.body.as_ref()).map_err(refused)?;
    let caller = ctx.caller().map_err(refused)?.clone();
    let monitoring = monitoring(&ctx)?;
    let monitor_id = ctx.param("monitor_id");
    let firing_id = ctx.param("firing_id");
    match monitoring
        .store
        .redispatch_firing(monitor_id, firing_id, ctx.app.clock().now())
        .await
        .map_err(store_failed)?
    {
        FiringRedispatched::Queued { firing, action } => {
            tracing::info!(target: "struct_api::audit", action = "redispatch", monitor_id = %monitor_id, firing_id = %firing_id, queued = action, actor = %caller.actor(), channel = ctx.channel, "monitor change");
            ok(StatusCode::OK, &firing_view(&firing))
        }
        FiringRedispatched::NotFound => {
            Err(text(StatusCode::NOT_FOUND, "Monitor or firing not found"))
        }
        FiringRedispatched::NeverAnnounced => Err(text(
            StatusCode::CONFLICT,
            format!(
                "Firing {firing_id} is closed and its original notification was never delivered; \
                 there is no resolution to re-send."
            ),
        )),
        // This server's own answer: the hosted route sends from the request whatever else is
        // sending, and a queued row can't be armed again under another send's lease.
        FiringRedispatched::Sending => Err(text(
            StatusCode::CONFLICT,
            format!(
                "A notification of firing {firing_id} is being sent right now; re-dispatch it once \
                 that send has finished."
            ),
        )),
    }
}

// ── Firings ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FiringPage {
    firings: Vec<FiringView>,
    has_more: bool,
    limit: i64,
    offset: i64,
}

async fn monitor_firings(ctx: Ctx) -> Result<Response, Refused> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let (limit, offset) = body::page_query(&values, &mut issues);
    issues.finish().map_err(refused)?;
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("monitor_id");
    live_readable(&monitoring, id).await?;
    let rows = monitoring
        .store
        .monitor_firings(id, limit as u64 + 1, offset as u64)
        .await
        .map_err(store_failed)?;
    let has_more = rows.len() as i64 > limit;
    let firings = rows.iter().take(limit as usize).map(firing_view).collect();
    ok(
        StatusCode::OK,
        &FiringPage {
            firings,
            has_more,
            limit,
            offset,
        },
    )
}

/// The states a firings list filters by (`StateLiteral`).
const FIRING_STATES: [&str; 10] = [
    "inactive",
    "pending",
    "firing",
    "resolved",
    "no_data",
    "evaluation_error",
    "stale_pending",
    "recovering",
    "expired",
    "unhealthy",
];
/// The severities a firings list filters by.
const FIRING_SEVERITIES: [&str; 3] = ["info", "warning", "critical"];

/// A query parameter that takes a list of a literal's values, each checked at its place; each
/// value kept once, in the order given.
fn literal_list(
    issues: &mut Issues,
    query: Option<&str>,
    name: &str,
    allowed: &[&str],
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for (index, value) in v::query_list(query, name).into_iter().enumerate() {
        let at = crate::validation::Path::query(name).index(index);
        if let Some(value) =
            super::monitors_fields::literal(issues, &at, &Value::String(value), allowed)
        {
            if !kept.contains(&value) {
                kept.push(value);
            }
        }
    }
    kept
}

/// The filters the firings list and its summary both take, after each route's own parameters.
struct FiringFilters {
    states: Vec<String>,
    alerts_only: bool,
    no_data_alert: Option<bool>,
    severities: Vec<String>,
    search: Option<String>,
    include_deleted: bool,
}

/// [`FiringFilters`], read in the hosted routes' order: `state`, `alerts_only`, `no_data_alert`,
/// `severity`, `q` and `include_deleted`, each refusal noted in `issues` at its place.
fn firing_filters(
    issues: &mut Issues,
    query: Option<&str>,
    values: &HashMap<String, String>,
) -> FiringFilters {
    let states = literal_list(issues, query, "state", &FIRING_STATES);
    let alerts_only = body::optional_query_bool(issues, "alerts_only", values);
    let no_data_alert = body::optional_query_bool(issues, "no_data_alert", values);
    let severities = literal_list(issues, query, "severity", &FIRING_SEVERITIES);
    let search = values.get("q").and_then(|text| {
        v::string(
            issues,
            &crate::validation::Path::query("q"),
            &Value::String(text.clone()),
            None,
            Some(200),
        )
    });
    let include_deleted = body::optional_query_bool(issues, "include_deleted", values);
    FiringFilters {
        states,
        alerts_only: alerts_only == Some(true),
        no_data_alert,
        severities,
        // Searched for stripped, as Python strips it; only spaces is no search.
        search: search
            .as_deref()
            .map(py_strip)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        include_deleted: include_deleted == Some(true),
    }
}

async fn all_firings(ctx: Ctx) -> Result<Response, Refused> {
    let query = ctx.query.as_deref();
    let values = v::query_values(query);
    let mut issues = Issues::new();
    let monitor_id = values.get("monitor_id").and_then(|id| {
        v::string(
            &mut issues,
            &crate::validation::Path::query("monitor_id"),
            &Value::String(id.clone()),
            None,
            Some(64),
        )
    });
    let open_only = body::optional_query_bool(&mut issues, "open_only", &values);
    let since = body::aware_datetime_query(&mut issues, "since", &values);
    let until = body::aware_datetime_query(&mut issues, "until", &values);
    let (limit, offset) = body::page_query(&values, &mut issues);
    let filters = firing_filters(&mut issues, query, &values);
    issues.finish().map_err(refused)?;
    if let (Some(since), Some(until)) = (since, until) {
        if since > until {
            return Err(refused(ApiError::text(
                StatusCode::UNPROCESSABLE_ENTITY,
                "since must be at or before until",
            )));
        }
    }
    let monitoring = monitoring(&ctx)?;
    let now = ctx.app.clock().now();
    let open_only = open_only.unwrap_or(monitor_id.is_none());
    // A list across monitors that includes ended firings starts a day before `until`, or a day ago.
    let since = if monitor_id.is_none() && !open_only && since.is_none() {
        Some(day_before(until.unwrap_or(now)))
    } else {
        since
    };
    let rows = monitoring
        .store
        .recent_firings(&FiringQuery {
            monitor_id,
            open_only,
            since,
            until,
            states: filters.states,
            alerts_only: filters.alerts_only,
            no_data_alert: filters.no_data_alert,
            severities: filters.severities,
            search: filters.search,
            include_deleted: filters.include_deleted,
            limit: limit as u64 + 1,
            offset: offset as u64,
        })
        .await
        .map_err(store_failed)?;
    let has_more = rows.len() as i64 > limit;
    let firings = rows
        .iter()
        .take(limit as usize)
        .map(listed_firing_view)
        .collect();
    ok(
        StatusCode::OK,
        &FiringPage {
            firings,
            has_more,
            limit,
            offset,
        },
    )
}

/// At most this many slices in a summary of the firings list.
const MAX_SUMMARY_SLICES: i64 = 1000;

/// `GET /monitors/firings/summary` (`MonitorFiringSummary`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SummaryView {
    since: String,
    until: String,
    bucket_seconds: i64,
    buckets: Vec<SliceView>,
    total: i64,
    open: i64,
}

/// One slice of a summary (`MonitorFiringSummaryBucket`).
#[derive(Serialize)]
struct SliceView {
    start: String,
    total: i64,
    open: i64,
}

/// The offset, in seconds, that an aware time's text names after its time (`±HH`, `±HHMM` or
/// `±HH:MM`); 0 for `Z` and for Unix time, which the hosted API reads as UTC.
fn offset_seconds(text: &str) -> i64 {
    let text = text.trim();
    let Some((at, sign)) = text
        .get(10..)
        .and_then(|time| time.rfind(['+', '-']).map(|at| (at, &time[at..at + 1])))
    else {
        return 0;
    };
    let digits: String = text[10 + at + 1..]
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let number = |part: &str| part.parse::<i64>().unwrap_or(0);
    let seconds = match digits.len() {
        2 => number(&digits) * 3600,
        4 => number(&digits[..2]) * 3600 + number(&digits[2..]) * 60,
        _ => 0,
    };
    if sign == "-" {
        -seconds
    } else {
        seconds
    }
}

/// `at` as pydantic writes the aware time the hosted API parsed from `text`: in the offset `text`
/// names, or in UTC (`Z`) for `Z`, Unix time, or no text (the server's own clock).
fn in_offset_of(at: DateTime<Utc>, text: Option<&str>) -> String {
    let seconds = text.map_or(0, offset_seconds);
    if seconds == 0 {
        return crate::time::format_datetime(&at);
    }
    let written = crate::time::format_datetime(&(at + Duration::seconds(seconds)));
    let local = written.strip_suffix('Z').unwrap_or(&written);
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.abs() / 60;
    format!("{local}{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

/// `a / b` rounded up, for positive `b`.
fn ceil_div(a: i64, b: i64) -> i64 {
    a.div_euclid(b) + i64::from(a.rem_euclid(b) != 0)
}

/// Counts of what `GET /monitors/firings` lists with the same filters, `since` and `until` (now by
/// default), in slices of `bucket_seconds` from `since`; the last slice ends at `until`.
async fn firings_summary(ctx: Ctx) -> Result<Response, Refused> {
    let query = ctx.query.as_deref();
    let values = v::query_values(query);
    let mut issues = Issues::new();
    let since = body::aware_datetime_query(&mut issues, "since", &values);
    if !values.contains_key("since") {
        issues.missing(&crate::validation::Path::query("since"), Value::Null);
    }
    let until = body::aware_datetime_query(&mut issues, "until", &values);
    let bucket_seconds = v::query_int(
        &mut issues,
        "bucket_seconds",
        &values,
        3600,
        Some(60),
        Some(86_400),
    );
    let monitor_id = values.get("monitor_id").and_then(|id| {
        v::string(
            &mut issues,
            &crate::validation::Path::query("monitor_id"),
            &Value::String(id.clone()),
            None,
            Some(64),
        )
    });
    let open_only = body::optional_query_bool(&mut issues, "open_only", &values);
    let filters = firing_filters(&mut issues, query, &values);
    issues.finish().map_err(refused)?;
    let Some(since) = since else {
        return Err(refused(ApiError::internal()));
    };
    let end = until.unwrap_or_else(|| ctx.app.clock().now());
    if since >= end {
        return Err(refused(ApiError::text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "since must be before until",
        )));
    }
    let width = bucket_seconds.saturating_mul(1_000_000);
    let span = (end - since).num_microseconds().unwrap_or(i64::MAX);
    if ceil_div(span, width) > MAX_SUMMARY_SLICES {
        return Err(refused(ApiError::text(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "At most {MAX_SUMMARY_SLICES} slices: widen bucket_seconds or narrow the window"
            ),
        )));
    }
    // A window under a second is counted as one second long, as the hosted service counts it.
    let slices = ceil_div(span.max(1_000_000), width).max(1);
    let monitoring = monitoring(&ctx)?;
    let rows = monitoring
        .store
        .firing_summary(
            &FiringQuery {
                open_only: open_only.unwrap_or(monitor_id.is_none()),
                monitor_id,
                since: Some(since),
                until: Some(end),
                states: filters.states,
                alerts_only: filters.alerts_only,
                no_data_alert: filters.no_data_alert,
                severities: filters.severities,
                search: filters.search,
                include_deleted: filters.include_deleted,
                limit: 0,
                offset: 0,
            },
            bucket_seconds,
            slices,
        )
        .await
        .map_err(store_failed)?;
    let since_text = values.get("since").map(String::as_str);
    let buckets: Vec<SliceView> = (0..slices)
        .map(|slice| {
            let (total, open) = rows
                .iter()
                .find(|(at, _, _)| *at == slice)
                .map_or((0, 0), |(_, total, open)| (*total, *open));
            SliceView {
                start: in_offset_of(
                    since + Duration::seconds(slice * bucket_seconds),
                    since_text,
                ),
                total,
                open,
            }
        })
        .collect();
    ok(
        StatusCode::OK,
        &SummaryView {
            since: in_offset_of(since, since_text),
            until: in_offset_of(end, values.get("until").map(String::as_str)),
            bucket_seconds,
            total: buckets.iter().map(|b| b.total).sum(),
            open: buckets.iter().map(|b| b.open).sum(),
            buckets,
        },
    )
}

// ── Catalogs ──

async fn templates(ctx: Ctx) -> Result<Response, Refused> {
    ok(StatusCode::OK, ctx.app.monitor_catalog().templates())
}

async fn presets(ctx: Ctx) -> Result<Response, Refused> {
    ok(StatusCode::OK, ctx.app.monitor_catalog().presets())
}

async fn expand(ctx: Ctx) -> Result<Response, Refused> {
    let input = body::expand_body(ctx.body.as_ref()).map_err(refused)?;
    if let Some(errors) = condition::unoffered_preset(ctx.app.monitor_catalog(), &input.preset_id) {
        return Err(invalid_preset(errors));
    }
    let expanded = condition::expand_preset(
        &input.preset_id,
        &input.params,
        &input.comparator,
        input.value,
        input.evaluation_window_seconds,
        input.cadence_seconds,
        &input.group_by_keys,
    )
    .map_err(invalid_preset)?;
    ok(StatusCode::OK, &expanded)
}

// ── Entry points ──

fn run(
    future: impl std::future::Future<Output = Result<Response, Refused>> + Send + 'static,
) -> HandlerFuture {
    Box::pin(async move { Ok(future.await.unwrap_or_else(|answer| answer)) })
}

pub(crate) fn list_monitors(ctx: Ctx) -> HandlerFuture {
    run(list(ctx))
}

pub(crate) fn get_monitor(ctx: Ctx) -> HandlerFuture {
    run(get(ctx))
}

pub(crate) fn create_monitor(ctx: Ctx) -> HandlerFuture {
    run(create(ctx))
}

pub(crate) fn update_monitor(ctx: Ctx) -> HandlerFuture {
    run(update(ctx))
}

pub(crate) fn delete_monitor(ctx: Ctx) -> HandlerFuture {
    run(delete(ctx))
}

pub(crate) fn silence_monitor(ctx: Ctx) -> HandlerFuture {
    run(silence(ctx))
}

pub(crate) fn unsilence_monitor(ctx: Ctx) -> HandlerFuture {
    run(unsilence(ctx))
}

pub(crate) fn list_monitor_firings(ctx: Ctx) -> HandlerFuture {
    run(monitor_firings(ctx))
}

/// A day before `at`, or Python's earliest `datetime` (0001-01-01T00:00:00Z) when a day before `at`
/// is earlier: the hosted list starts there when that subtraction overflows.
fn day_before(at: DateTime<Utc>) -> DateTime<Utc> {
    let earliest = DateTime::from_timestamp(-62_135_596_800, 0).unwrap_or(DateTime::<Utc>::MIN_UTC);
    match at.checked_sub_signed(Duration::days(1)) {
        Some(day_before) if day_before >= earliest => day_before,
        _ => earliest,
    }
}

pub(crate) fn list_all_firings(ctx: Ctx) -> HandlerFuture {
    run(all_firings(ctx))
}

pub(crate) fn summarize_all_firings(ctx: Ctx) -> HandlerFuture {
    run(firings_summary(ctx))
}

pub(crate) fn list_templates(ctx: Ctx) -> HandlerFuture {
    run(templates(ctx))
}

pub(crate) fn list_presets(ctx: Ctx) -> HandlerFuture {
    run(presets(ctx))
}

pub(crate) fn resolve_firing(ctx: Ctx) -> HandlerFuture {
    run(resolve(ctx))
}

pub(crate) fn redispatch_firing(ctx: Ctx) -> HandlerFuture {
    run(redispatch(ctx))
}

pub(crate) fn expand_preset(ctx: Ctx) -> HandlerFuture {
    run(expand(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_equality_reads_numbers_by_value() {
        assert!(py_equal(
            &json!({"a": 1, "b": [1.0]}),
            &json!({"b": [1], "a": 1.0})
        ));
        assert!(!py_equal(&json!({"a": 1}), &json!({"a": 2})));
    }

    #[test]
    fn a_day_before_stops_at_python_s_first_day_and_never_panics() {
        let earliest = DateTime::from_timestamp(-62_135_596_800, 0).unwrap();
        assert_eq!(day_before(DateTime::<Utc>::MIN_UTC), earliest);
        assert_eq!(
            day_before("0001-01-01T12:00:00Z".parse().unwrap()),
            earliest
        );
        let at = |year, month, day| {
            chrono::NaiveDate::from_ymd_opt(year, month, day)
                .and_then(|date| date.and_hms_opt(4, 59, 59))
                .map(|time| time.and_utc())
                .unwrap()
        };
        // 9999-12-31T23:59:59-05:00, past Python's last day in UTC: the day before it in UTC.
        assert_eq!(day_before(at(10000, 1, 1)), at(9999, 12, 31));
    }

    #[test]
    fn a_first_check_falls_within_a_minute() {
        let now = Utc::now();
        for _ in 0..100 {
            let at = first_check(3600, now);
            assert!(at >= now && at < now + Duration::seconds(60));
        }
        assert_eq!(first_check(0, now), now);
    }

    #[test]
    fn a_webhook_secret_is_stored_under_its_server_spelling() {
        let stored =
            stored_delivery_config(&json!({"type": "webhook", "repeatIntervalSeconds": "120",
            "config": {"url": "https://h.example.com/x", "hmacSecret": "s"}}));
        assert_eq!(
            stored,
            json!({"type": "webhook", "repeat_interval_seconds": 120,
                   "config": {"url": "https://h.example.com/x", "hmac_secret": "s"}})
        );
    }
}
