//! Decide breach handling, recovery holds, overall state, group identity and expiry, no-data
//! timeouts and whether a silent grouped floor fires. These decisions require no I/O.

use struct_ql::compile::formulas::compare;
use struct_ql::contract::{CompoundKind, Detect, Leaf};
use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::model::{
    Firing, Monitor, TransitionAction, STATE_FIRING, STATE_INACTIVE, STATE_PENDING,
    STATE_RECOVERING,
};
use crate::monitor_evaluator_repository::micros_between;
use crate::pyjson::{object, round_float, truthy};

pub const RECOVERY_KEY: &str = "recovery";
pub const MISSING_SINCE_KEY: &str = "missing_since";

/// `(a - b).total_seconds()`.
pub fn seconds_between(a: Timestamp, b: Timestamp) -> f64 {
    micros_between(a, b) as f64 / 1_000_000.0
}

/// `_parse_utc` / `_parse_details_time`: an ISO time string, naive read as UTC.
pub fn parse_details_time(value: &Json) -> Option<Timestamp> {
    value.as_str().and_then(Timestamp::parse_iso)
}

/// `_recovery_marker`: the hold an open `firing` row is waiting out.
pub fn recovery_marker(firing: &Firing) -> Option<&Json> {
    if firing.state != STATE_FIRING || firing.ended_at.is_some() {
        return None;
    }
    let marker = firing.detail(RECOVERY_KEY)?;
    if !matches!(marker, Json::Object(_)) {
        return None;
    }
    marker.get("since").and_then(parse_details_time)?;
    Some(marker)
}

/// `float(x)` of a JSON value as Python reads one, or None where `float()` would raise.
fn py_float(value: &Json) -> Option<f64> {
    match value {
        Json::Int(i) => Some(*i as f64),
        Json::Float(f) => Some(*f),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Json::Str(s) => struct_ql::pyfmt::parse_float(s),
        _ => None,
    }
}

/// `_credited_seconds`.
pub fn credited_seconds(marker: &Json) -> f64 {
    let raw = marker.get("clear_seconds").filter(|v| truthy(v));
    match raw {
        None => 0.0,
        Some(v) => py_float(v).map_or(0.0, |x| 0.0f64.max(x)),
    }
}

/// `_recovery_step_cap`: twice the longer of the cadence and the window.
pub fn recovery_step_cap(monitor: &Monitor) -> f64 {
    2.0 * (monitor.cadence().max(monitor.evaluation_window_seconds)) as f64
}

/// `_next_recovery_marker`: the hold after one more clear evaluation at `now`, and whether it is met.
pub fn next_recovery_marker(monitor: &Monitor, firing: &Firing, now: Timestamp) -> (Json, bool) {
    let (since, mut credited) = match recovery_marker(firing) {
        None => (Json::Str(now.isoformat()), 0.0),
        Some(marker) => {
            let since = marker.get("since").cloned().unwrap_or(Json::Null);
            let mut credited = credited_seconds(marker);
            if let Some(last) = marker.get("last_clear_at").and_then(parse_details_time) {
                let step = seconds_between(now, last);
                credited += 0.0f64.max(step.min(recovery_step_cap(monitor)));
            }
            (since, credited)
        }
    };
    let updated = Json::Object(vec![
        ("since".into(), since),
        (
            "clear_seconds".into(),
            Json::Float(round_float(credited, 3)),
        ),
        ("last_clear_at".into(), Json::Str(now.isoformat())),
    ]);
    if credited.is_nan() {
        credited = 0.0;
    }
    (updated, credited >= monitor.recovery_for_seconds as f64)
}

/// `_pause_recovery`'s patch for one firing: its running hold with `last_clear_at` null and
/// `paused_at` now; None when it has no running hold.
pub fn paused_marker(firing: &Firing, now: Timestamp) -> Option<Json> {
    let marker = recovery_marker(firing)?;
    if marker
        .get("last_clear_at")
        .is_none_or(|v| matches!(v, Json::Null))
    {
        return None;
    }
    Some(crate::pyjson::merge(
        marker,
        &object(vec![
            ("last_clear_at", Json::Null),
            ("paused_at", Json::Str(now.isoformat())),
        ]),
    ))
}

/// `_compute_overall_state`: `firing` > `recovering` > `pending` > `inactive`.
pub fn compute_overall_state(open: &[Firing]) -> &'static str {
    if open.is_empty() {
        return STATE_INACTIVE;
    }
    if open
        .iter()
        .any(|f| f.state == STATE_FIRING && recovery_marker(f).is_none())
    {
        return STATE_FIRING;
    }
    if open.iter().any(|f| recovery_marker(f).is_some()) {
        return STATE_RECOVERING;
    }
    if open.iter().any(|f| f.state == STATE_PENDING) {
        return STATE_PENDING;
    }
    STATE_INACTIVE
}

/// `_canonical_group_key`: the dimensions sorted.
pub fn canonical_group_key(dimensions: &[(String, String)]) -> Vec<(String, String)> {
    let mut key = dimensions.to_vec();
    key.sort();
    key
}

/// Start of the firing's missing interval.
pub fn missing_since(firing: &Firing) -> Option<Timestamp> {
    firing
        .detail(MISSING_SINCE_KEY)
        .and_then(parse_details_time)
}

/// `_hold_action`: a check during a hold edits a standard Slack card only.
pub fn hold_action(firing: &Firing, is_silenced: bool) -> TransitionAction {
    let has_card = firing.detail("slack_cards").is_some_and(truthy);
    if has_card && !is_silenced {
        TransitionAction::DispatchRepeat
    } else {
        TransitionAction::None
    }
}

/// An open synthetic no-data alert.
pub fn is_synthetic_alert(firing: &Firing) -> bool {
    firing.state == STATE_FIRING && firing.detail("no_data_alert").is_some_and(truthy)
}

/// A synthetic alert marked as a grouped floor's silence.
pub fn is_floor_alert(firing: &Firing) -> bool {
    firing.detail("floor_silence").is_some_and(truthy)
}

/// Which branch `_handle_breach` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreachBranch {
    /// Already firing: a repeat; `in_hold` resets the recovery hold.
    StillFiring {
        in_hold: bool,
    },
    /// Pending for `for_seconds`: flip it to firing.
    PendingElapsed,
    StillPending,
    /// No firing: open one in this state.
    Open {
        state: &'static str,
    },
}

/// `_handle_breach`'s branch.
pub fn breach_branch(monitor: &Monitor, active: Option<&Firing>, now: Timestamp) -> BreachBranch {
    match active {
        Some(a) if a.state == STATE_FIRING => BreachBranch::StillFiring {
            in_hold: recovery_marker(a).is_some(),
        },
        Some(a) if a.state == STATE_PENDING => {
            if seconds_between(now, a.started_at) >= monitor.for_seconds as f64 {
                BreachBranch::PendingElapsed
            } else {
                BreachBranch::StillPending
            }
        }
        _ => BreachBranch::Open {
            state: if monitor.for_seconds == 0 {
                STATE_FIRING
            } else {
                STATE_PENDING
            },
        },
    }
}

/// `_maybe_trigger_no_data_timeout`'s age test: whether the gap has lasted its threshold.
pub fn timeout_reached(
    monitor: &Monitor,
    range: &Firing,
    now: Timestamp,
    floor_silence: bool,
    floor_since: Option<Timestamp>,
) -> bool {
    let threshold = if floor_silence {
        monitor.for_seconds
    } else {
        let configured = if monitor.no_data_threshold_seconds == 0 {
            600
        } else {
            monitor.no_data_threshold_seconds
        };
        configured.max(60)
    };
    let mut reference = match floor_since {
        Some(since) if floor_silence => since,
        _ => range.started_at,
    };
    if let Some(ack) = range.detail("acknowledged_at").and_then(parse_details_time) {
        if ack > reference {
            reference = ack;
        }
    }
    seconds_between(now, reference) >= threshold as f64
}

/// `_condition_fires_at_silence`'s decision over the decoded detect.
pub fn detect_fires_at_silence(detect: &Detect, ungrouped: &[(String, Option<f64>)]) -> bool {
    let fires = |leaf: &Leaf| -> bool {
        let Leaf::Threshold(t) = leaf else {
            return false;
        };
        if t.min_share_of_groups.is_some() {
            return false;
        }
        let value = match ungrouped.iter().find(|(name, _)| *name == t.on) {
            Some((_, v)) => *v,
            None => Some(0.0),
        };
        compare(value, t.op, t.value)
    };
    match detect {
        Detect::Compound(c) => {
            let mut decisions = c.conditions.iter().map(fires);
            match c.kind {
                CompoundKind::All => decisions.all(|d| d),
                CompoundKind::Any => decisions.any(|d| d),
            }
        }
        Detect::Threshold(t) => fires(&Leaf::Threshold(t.clone())),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RowOwner;

    fn firing(state: &str, details: &str) -> Firing {
        let t = Timestamp::parse_iso("2026-10-02T12:00:00Z").unwrap();
        Firing {
            id: "f".into(),
            owner: RowOwner::Supplied("t".into()),
            monitor_id: "m".into(),
            state: state.into(),
            started_at: t,
            ended_at: None,
            query_value: None,
            evaluation_details: Json::parse(details).unwrap(),
            group_dimensions: Json::Object(Vec::new()),
            fingerprint: "x".into(),
            created_at: t,
            updated_at: t,
        }
    }

    #[test]
    fn no_open_firings_is_inactive_and_firing_outranks_the_rest() {
        assert_eq!(compute_overall_state(&[]), STATE_INACTIVE);
        let pending = firing(STATE_PENDING, "{}");
        let held = firing(
            STATE_FIRING,
            r#"{"recovery":{"since":"2026-10-02T12:00:00+00:00","clear_seconds":0.0,"last_clear_at":null}}"#,
        );
        let breaching = firing(STATE_FIRING, "{}");
        assert_eq!(
            compute_overall_state(std::slice::from_ref(&pending)),
            STATE_PENDING
        );
        assert_eq!(
            compute_overall_state(&[pending.clone(), held.clone()]),
            STATE_RECOVERING
        );
        assert_eq!(
            compute_overall_state(&[held, pending, breaching]),
            STATE_FIRING
        );
        let range = firing("no_data", "{}");
        assert_eq!(compute_overall_state(&[range]), STATE_INACTIVE);
    }

    #[test]
    fn canonical_group_keys_ignore_order() {
        let a = vec![
            ("b".to_string(), "2".to_string()),
            ("a".to_string(), "1".to_string()),
        ];
        let b = vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ];
        assert_eq!(canonical_group_key(&a), canonical_group_key(&b));
    }
}
