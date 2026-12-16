//! Monitors, firings and silences as the routes answer them: the hosted API's read shapes, with a
//! webhook's secrets hidden and the fields it derives on read (the one-line summary, what a monitor
//! watches and which services, the health, a firing's recovery hold).

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};

use super::monitors_review::ReviewReason;
use crate::receivers::Secrets;
use crate::store::monitoring::{
    in_recovery_hold, parse_details_time, FiringRecord, ListedFiring, MonitorRecord, SilenceRecord,
};
use crate::time::{serialize_datetime, serialize_optional_datetime};
use crate::MonitorCatalog;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HealthView {
    state: &'static str,
    failed_checks_in_a_row: i64,
    #[serde(serialize_with = "serialize_optional_datetime")]
    unhealthy_since: Option<DateTime<Utc>>,
    last_error: Option<String>,
    fixer: Option<&'static str>,
    fix: Option<String>,
}

/// `split_problem_and_fix`'s fix: the text after `"; "` of an error the monitor's author fixes.
fn author_fix(error: &str) -> Option<String> {
    let text = struct_monitors::monitor_check_retry::query_error_text(error)
        .trim()
        .trim_end_matches('.');
    let (_, fix) = text.split_once("; ")?;
    let fix = fix.trim().trim_end_matches('.');
    (!fix.is_empty()).then(|| fix.to_owned())
}

/// `monitor_health`: unhealthy while `unhealthy_since` is set, with whose fix it is.
fn health(monitor: &MonitorRecord) -> HealthView {
    let since = monitor.unhealthy_since;
    let fixer = since.map(|_| {
        struct_monitors::monitor_cant_check::cant_check_cause(monitor.last_check_error.as_deref())
    });
    let fix = (fixer == Some(struct_monitors::monitor_cant_check::AUTHOR))
        .then(|| author_fix(monitor.last_check_error.as_deref().unwrap_or("")))
        .flatten();
    HealthView {
        state: if since.is_some() {
            "unhealthy"
        } else {
            "healthy"
        },
        failed_checks_in_a_row: monitor.failed_checks_in_a_row,
        unhealthy_since: since,
        last_error: monitor.last_check_error.clone(),
        fixer,
        fix,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveryView {
    #[serde(rename = "type")]
    kind: Value,
    repeat_interval_seconds: Value,
    config: Value,
}

fn delivery_views(entries: &[Value]) -> Vec<DeliveryView> {
    entries
        .iter()
        .map(|entry| DeliveryView {
            kind: entry.get("type").cloned().unwrap_or(Value::Null),
            repeat_interval_seconds: entry
                .get("repeat_interval_seconds")
                .or_else(|| entry.get("repeatIntervalSeconds"))
                .cloned()
                .unwrap_or(Value::Null),
            config: entry.get("config").cloned().unwrap_or_else(|| json!({})),
        })
        .collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MonitorView {
    id: String,
    name: String,
    description: Option<String>,
    severity: String,
    source_type: String,
    source_config: Value,
    evaluation_window_seconds: i64,
    cadence_seconds: i64,
    threshold: Option<Value>,
    anomaly_band_state: Option<&'static str>,
    card_summary: Option<String>,
    kind: Option<&'static str>,
    services: Option<Vec<String>>,
    review_reasons: Option<Vec<ReviewReason>>,
    for_seconds: i64,
    recovery_for_seconds: i64,
    enabled: bool,
    #[serde(serialize_with = "serialize_optional_datetime")]
    silenced_until: Option<DateTime<Utc>>,
    current_state: String,
    #[serde(serialize_with = "serialize_datetime")]
    next_eval_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    last_evaluated_at: Option<DateTime<Utc>>,
    health: HealthView,
    labels: Value,
    group_by_keys: Vec<String>,
    delivery_configs: Vec<DeliveryView>,
    notification_group_ids: Vec<String>,
    no_data_behavior: String,
    no_data_threshold_seconds: i64,
    group_expiry_seconds: i64,
    created_by: Option<String>,
    updated_by: Option<String>,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    updated_at: DateTime<Utc>,
}

/// A stored threshold as the read shape shows it: `{"comparator", "value"}` with a float value, or
/// none for an empty one.
fn threshold_view(threshold: &Value) -> Option<Value> {
    let object = threshold.as_object().filter(|o| !o.is_empty())?;
    let value = object.get("value").and_then(Value::as_f64).unwrap_or(0.0);
    Some(json!({
        "comparator": object.get("comparator").cloned().unwrap_or(Value::Null),
        "value": value,
    }))
}

impl MonitorView {
    /// The view with why its monitor may need a look: only the list sets them, when asked to.
    pub(crate) fn with_review_reasons(mut self, reasons: Vec<ReviewReason>) -> MonitorView {
        self.review_reasons = Some(reasons);
        self
    }
}

/// A monitor as readers see it. `band_state` is the anomaly band state when the caller worked it
/// out (lists and reads do; the answers to writes do not, as the hosted API's do not).
pub(crate) fn monitor_view(
    monitor: &MonitorRecord,
    band_state: Option<&'static str>,
    keys: Option<&Secrets<'_>>,
    catalog: &MonitorCatalog,
) -> MonitorView {
    let configs = match keys {
        Some(keys) => keys.mask(&monitor.delivery_configs),
        None => monitor.delivery_configs.clone(),
    };
    let (kind, services) = super::monitors_kind::kind_and_services(monitor);
    MonitorView {
        id: monitor.id.clone(),
        name: monitor.name.clone(),
        description: monitor.description.clone(),
        severity: if monitor.severity.is_empty() {
            "warning".to_owned()
        } else {
            monitor.severity.clone()
        },
        source_type: monitor.source_type.clone(),
        source_config: monitor.source_config.clone(),
        evaluation_window_seconds: monitor.evaluation_window_seconds,
        cadence_seconds: monitor.cadence_seconds,
        threshold: threshold_view(&monitor.threshold),
        anomaly_band_state: band_state,
        card_summary: super::monitors_condition::card_summary(
            catalog,
            &monitor.source_type,
            &monitor.source_config,
            &monitor.threshold,
            monitor.evaluation_window_seconds,
            &monitor.group_by_keys,
        ),
        kind,
        services,
        review_reasons: None,
        for_seconds: monitor.for_seconds,
        recovery_for_seconds: monitor.recovery_for_seconds,
        enabled: monitor.enabled,
        silenced_until: monitor.silenced_until,
        current_state: monitor.current_state.clone(),
        next_eval_at: monitor.next_eval_at,
        last_evaluated_at: monitor.last_evaluated_at,
        health: health(monitor),
        labels: monitor.labels.clone(),
        group_by_keys: monitor.group_by_keys.clone(),
        delivery_configs: delivery_views(&configs),
        notification_group_ids: monitor.notification_group_ids.clone(),
        no_data_behavior: monitor.no_data_behavior.clone(),
        no_data_threshold_seconds: monitor.no_data_threshold_seconds,
        group_expiry_seconds: if monitor.group_expiry_seconds == 0 {
            86_400
        } else {
            monitor.group_expiry_seconds
        },
        created_by: monitor.created_by.clone(),
        updated_by: monitor.updated_by.clone(),
        created_at: monitor.created_at,
        updated_at: monitor.updated_at,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FiringView {
    id: String,
    monitor_id: String,
    state: String,
    #[serde(serialize_with = "serialize_datetime")]
    started_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    ended_at: Option<DateTime<Utc>>,
    query_value: Option<f64>,
    evaluation_details: Value,
    group_dimensions: Value,
    fingerprint: String,
    #[serde(serialize_with = "serialize_optional_datetime")]
    recovering_since: Option<DateTime<Utc>>,
    recovery_clear_seconds: Option<i64>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    missing_since: Option<DateTime<Utc>>,
    /// What a list of firings across monitors adds to each (`MonitorFiringListItem`).
    #[serde(flatten)]
    listed: Option<ListedView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListedView {
    monitor_name: String,
    monitor_deleted: bool,
    /// The monitor's severity now.
    severity: String,
    /// Always null here: the hosted service names a check of its own there, which this server
    /// does not have.
    synthetic_monitor_id: Option<String>,
}

/// `float(x)` of a JSON value as Python reads it, or none where it would raise.
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A row of a list of firings across monitors: the firing as [`firing_view`] shows it, with its
/// monitor's name, whether the monitor was deleted, and its severity now.
pub(crate) fn listed_firing_view(listed: &ListedFiring) -> FiringView {
    FiringView {
        listed: Some(ListedView {
            monitor_name: listed.monitor_name.clone(),
            monitor_deleted: listed.monitor_deleted,
            severity: if listed.monitor_severity.is_empty() {
                "warning".to_owned()
            } else {
                listed.monitor_severity.clone()
            },
            synthetic_monitor_id: None,
        }),
        ..firing_view(&listed.firing)
    }
}

/// A firing as readers see it, with its recovery hold and when its group went missing.
pub(crate) fn firing_view(firing: &FiringRecord) -> FiringView {
    let details = &firing.evaluation_details;
    let (recovering_since, recovery_clear_seconds) = if in_recovery_hold(firing) {
        let marker = &details["recovery"];
        let since = marker["since"].as_str().and_then(parse_details_time);
        let credited = match marker.get("clear_seconds") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => 0.0,
            Some(value) => py_float(value).map_or(0.0, |x| x.max(0.0)),
        };
        (since, Some(credited.trunc() as i64))
    } else {
        (None, None)
    };
    FiringView {
        id: firing.id.clone(),
        monitor_id: firing.monitor_id.clone(),
        state: firing.state.clone(),
        started_at: firing.started_at,
        ended_at: firing.ended_at,
        query_value: firing.query_value,
        evaluation_details: if details.is_object() {
            details.clone()
        } else {
            json!({})
        },
        group_dimensions: if firing.group_dimensions.is_object() {
            firing.group_dimensions.clone()
        } else {
            json!({})
        },
        fingerprint: firing.fingerprint.clone(),
        recovering_since,
        recovery_clear_seconds,
        missing_since: details
            .get("missing_since")
            .and_then(Value::as_str)
            .and_then(parse_details_time),
        listed: None,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SilenceView {
    id: String,
    monitor_id: String,
    #[serde(serialize_with = "serialize_datetime")]
    silenced_until: DateTime<Utc>,
    reason: Option<String>,
    created_by: Option<String>,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
}

pub(crate) fn silence_view(silence: &SilenceRecord) -> SilenceView {
    SilenceView {
        id: silence.id.clone(),
        monitor_id: silence.monitor_id.clone(),
        silenced_until: silence.silenced_until,
        reason: silence.reason.clone(),
        created_by: silence.created_by.clone(),
        created_at: silence.created_at,
    }
}
