//! Which monitors belong to an SLO, and the rule that only their SLO writes them.
//!
//! An SLO owns two monitors, its fast and its slow burn alert. Each carries the SLO's id under
//! [`SLO_LABEL`] and which alert it is under [`SLO_ALERT_LABEL`]. Once the server is given SLOs
//! ([`crate::App::with_slos`]), the monitor routes refuse to create a monitor with that label, or
//! to change or delete one that has it, unless the write is the SLO's own: [`as_slo`] marks the
//! writes an SLO makes for its alerts, for the task that makes them, where no request can set it.
//! Two things stay open to everyone who may do them on any monitor: changing only which
//! notification groups it sends to, and silencing it or resolving and re-sending its firings.
//!
//! Each write an SLO makes of a monitor it owns, once let through as its own, is then asked of the
//! admission the SLOs were given, if any ([`admit`]), before the route looks up the monitor's
//! name or runs a check before a save. Given one, a write an SLO makes of a monitor it no longer
//! owns is refused, never made as a write of no SLO's.

use std::future::Future;

use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde_json::{json, Value};

use super::monitors_body::UpdateMonitor;
use crate::error::ApiError;
use crate::server::Ctx;
use crate::store::monitoring::MonitorRecord;
use crate::store::slos::{SloAlertChange, SloAlertWrite};

/// The label naming the SLO that owns a monitor.
pub(crate) const SLO_LABEL: &str = "struct_slo_id";
/// The label naming which of its SLO's alerts a monitor is: `fast` or `slow`.
pub(crate) const SLO_ALERT_LABEL: &str = "struct_slo_alert";

const REFUSAL: &str =
    "This monitor is one of an SLO's two burn alerts. Change, turn off or delete the SLO instead.";
const CHANGED_MEANWHILE: &str = "The monitor was changed meanwhile, so this update wasn't saved. \
     Read it again and send the update again.";

/// A monitor write an SLO makes for one of its alerts.
#[derive(Debug, Clone, Default)]
pub(crate) struct SloWrite {
    /// The SLO that makes it.
    pub slo_id: String,
    /// For an update: what the monitor must still hold, field by field as [`field`] reads it, for
    /// the update to be written. Compared as the update writes, so a save that landed after the SLO
    /// read the monitor is never overwritten; otherwise nothing is written (409).
    pub expected: Vec<(&'static str, Value)>,
    /// For an update: it puts back a definition the monitor held before, which passed its limits
    /// and its check when it was saved, so neither runs again: a telemetry store that failed the
    /// change can't stop it being undone.
    pub restoring: bool,
}

tokio::task_local! {
    static WRITING: SloWrite;
}

/// Run `work` as the SLO's own monitor write.
pub(crate) async fn as_slo<F: Future>(write: SloWrite, work: F) -> F::Output {
    WRITING.scope(write, work).await
}

/// The SLO write the current task makes, if it makes one.
pub(crate) fn current() -> Option<SloWrite> {
    WRITING.try_with(SloWrite::clone).ok()
}

/// Whether the current task puts back a definition an SLO's alert held before.
pub(crate) fn restoring() -> bool {
    WRITING.try_with(|write| write.restoring).unwrap_or(false)
}

/// The id of the SLO that owns a monitor with these labels: its label when the label is set (any
/// value but an empty one, as Python's truth reads it).
pub(crate) fn slo_of(labels: &Value) -> Option<String> {
    let owner = labels.as_object()?.get(SLO_LABEL)?;
    let set = match owner {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    };
    set.then(|| match owner {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// Which of its SLO's alerts a monitor with these labels is, if it says.
pub(crate) fn alert_of(labels: &Value) -> Option<&str> {
    labels.as_object()?.get(SLO_ALERT_LABEL)?.as_str()
}

/// Refuse a write to a monitor an SLO owns (`existing`, its labels), or one that would give a
/// monitor an SLO's label (`adding`, the request's), unless the owning SLO makes it.
/// `groups_only`, a change of the groups it sends to alone, is allowed on a monitor an SLO owns.
pub(crate) fn refuse_unless_owner(
    existing: Option<&Value>,
    adding: Option<&Value>,
    groups_only: bool,
) -> Result<(), Response> {
    let added = adding.and_then(slo_of);
    if groups_only && added.is_none() {
        return Ok(());
    }
    let Some(owner) = existing.and_then(slo_of).or(added) else {
        return Ok(());
    };
    if current().is_some_and(|write| write.slo_id == owner) {
        return Ok(());
    }
    Err(ApiError::text(StatusCode::CONFLICT, REFUSAL).into_response())
}

/// Ask the SLOs' admission ([`crate::store::slos::Slos::admission`]), when one was given, about a
/// write [`refuse_unless_owner`] let through that the current task makes as an SLO's, of a monitor
/// with `labels` (those it is made with, or holds as read for this write). A write the task makes
/// as no SLO's is not asked. One it makes as an SLO's of a monitor that SLO does not own, as
/// [`slo_of`] reads `labels`, is refused as [`changed_meanwhile`].
pub(crate) async fn admit(
    ctx: &Ctx,
    labels: &Value,
    change: SloAlertChange,
) -> Result<(), Response> {
    let Some(admission) = ctx.app.slos().and_then(|slos| slos.admission.as_ref()) else {
        return Ok(());
    };
    let Some(slo_id) = WRITING.try_with(|write| write.slo_id.clone()).ok() else {
        return Ok(());
    };
    if slo_of(labels).as_deref() != Some(slo_id.as_str()) {
        return Err(changed_meanwhile());
    }
    let actor = ctx.caller().map_err(IntoResponse::into_response)?.actor();
    admission
        .admit(SloAlertWrite {
            actor: &actor,
            labels,
            change,
        })
        .await
        .map_err(IntoResponse::into_response)
}

/// Whether an update changes nothing but the groups the monitor sends to: every field it sends is
/// `notificationGroupIds` or `deliveryConfigs`, and its delivery configs are none (a direct
/// delivery is more). `expectedUpdatedAt` changes nothing; it only refuses a stale update.
pub(crate) fn changes_only_groups(update: &UpdateMonitor) -> bool {
    let UpdateMonitor {
        name,
        description,
        severity,
        source_type,
        source_config,
        evaluation_window_seconds,
        cadence_seconds,
        threshold,
        for_seconds,
        recovery_for_seconds,
        enabled,
        labels,
        group_by_keys,
        delivery_configs,
        notification_group_ids: _,
        no_data_behavior,
        no_data_threshold_seconds,
        group_expiry_seconds,
        expected_updated_at: _,
    } = update;
    name.is_none()
        && description.is_none()
        && severity.is_none()
        && source_type.is_none()
        && source_config.is_none()
        && evaluation_window_seconds.is_none()
        && cadence_seconds.is_none()
        && threshold.is_none()
        && for_seconds.is_none()
        && recovery_for_seconds.is_none()
        && enabled.is_none()
        && labels.is_none()
        && group_by_keys.is_none()
        && no_data_behavior.is_none()
        && no_data_threshold_seconds.is_none()
        && group_expiry_seconds.is_none()
        && delivery_configs.as_ref().is_none_or(Vec::is_empty)
}

/// One of the fields of a monitor an SLO writes on its alerts, by its name in a monitor's body.
pub(crate) fn field(monitor: &MonitorRecord, name: &str) -> Option<Value> {
    Some(match name {
        "name" => json!(monitor.name),
        "description" => json!(monitor.description),
        "enabled" => json!(monitor.enabled),
        "sourceType" => json!(monitor.source_type),
        "sourceConfig" => monitor.source_config.clone(),
        "severity" => json!(monitor.severity),
        "noDataBehavior" => json!(monitor.no_data_behavior),
        "noDataThresholdSeconds" => json!(monitor.no_data_threshold_seconds),
        "notificationGroupIds" => json!(monitor.notification_group_ids),
        _ => return None,
    })
}

/// Whether the monitor still holds every expected field.
pub(crate) fn holds(monitor: &MonitorRecord, expected: &[(&'static str, Value)]) -> bool {
    expected.iter().all(|(name, value)| {
        field(monitor, name).is_some_and(|held| super::monitors::py_equal(&held, value))
    })
}

/// 409 for an update whose monitor no longer holds what it expected: nothing was written.
pub(crate) fn changed_meanwhile() -> Response {
    ApiError::text(StatusCode::CONFLICT, CHANGED_MEANWHILE).into_response()
}

/// Whether an answer is [`changed_meanwhile`]'s.
pub(crate) fn is_changed_meanwhile(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::CONFLICT
        && body.get("detail").and_then(Value::as_str) == Some(CHANGED_MEANWHILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_owning_slo_writes_its_alerts() {
        let owned = json!({SLO_LABEL: "slo-1", SLO_ALERT_LABEL: "fast"});
        let other = json!({"team": "payments"});
        let refused =
            |result: Result<(), Response>| result.err().map(|answer| answer.status().as_u16());
        // Outside any SLO's write: a create with the label, a change or delete of an owned monitor.
        assert_eq!(
            refused(refuse_unless_owner(None, Some(&owned), false)),
            Some(409)
        );
        assert_eq!(
            refused(refuse_unless_owner(Some(&owned), None, false)),
            Some(409)
        );
        assert_eq!(
            refused(refuse_unless_owner(Some(&other), Some(&owned), false)),
            Some(409)
        );
        // A change of its groups alone, or of a monitor no SLO owns, is anyone's.
        assert_eq!(refused(refuse_unless_owner(Some(&owned), None, true)), None);
        assert_eq!(
            refused(refuse_unless_owner(Some(&other), Some(&other), false)),
            None
        );
        // Unless it would add the label.
        assert_eq!(
            refused(refuse_unless_owner(Some(&other), Some(&owned), true)),
            Some(409)
        );
        // An empty label names no owner.
        let empty = json!({SLO_LABEL: ""});
        assert_eq!(
            refused(refuse_unless_owner(Some(&empty), Some(&empty), false)),
            None
        );

        let mine = SloWrite {
            slo_id: "slo-1".into(),
            ..SloWrite::default()
        };
        let theirs = SloWrite {
            slo_id: "slo-2".into(),
            ..SloWrite::default()
        };
        assert_eq!(
            as_slo(mine.clone(), async {
                refused(refuse_unless_owner(Some(&owned), None, false))
            })
            .await,
            None
        );
        assert_eq!(
            as_slo(mine, async {
                refused(refuse_unless_owner(None, Some(&owned), false))
            })
            .await,
            None
        );
        assert_eq!(
            as_slo(theirs, async {
                refused(refuse_unless_owner(Some(&owned), None, false))
            })
            .await,
            Some(409)
        );
        // The mark is the task's own: gone once its write is done.
        assert!(current().is_none());
    }

    #[test]
    fn a_change_of_groups_alone_sends_nothing_else() {
        let groups = UpdateMonitor {
            notification_group_ids: Some(vec!["g-1".into()]),
            ..UpdateMonitor::default()
        };
        assert!(changes_only_groups(&groups));
        assert!(changes_only_groups(&UpdateMonitor {
            delivery_configs: Some(Vec::new()),
            ..groups.clone()
        }));
        assert!(!changes_only_groups(&UpdateMonitor {
            delivery_configs: Some(vec![json!({"type": "webhook"})]),
            ..groups.clone()
        }));
        assert!(!changes_only_groups(&UpdateMonitor {
            enabled: Some(false),
            ..groups
        }));
    }

    #[test]
    fn an_answer_says_when_its_monitor_was_changed_meanwhile() {
        let answer = serde_json::json!({ "detail": CHANGED_MEANWHILE });
        assert!(is_changed_meanwhile(StatusCode::CONFLICT, &answer));
        assert!(!is_changed_meanwhile(
            StatusCode::CONFLICT,
            &json!({ "detail": REFUSAL })
        ));
    }
}
