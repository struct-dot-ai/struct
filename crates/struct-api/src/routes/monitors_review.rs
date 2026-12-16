//! Why a monitor may need a look (`monitor_review`), from stored facts only: its firings and when they
//! started, the delivery problems a firing recorded, the monitor's health, and when it was made and
//! last changed. Nothing is stored for it. The reasons:
//!
//! - `fired_often`: 20 or more firings started in the last 7 days.
//! - `cannot_run`: unhealthy for 3 days or more.
//! - `delivery_failed`: a message of one of its firings failed for good, or was given up on, in the
//!   last 7 days (`notification_errors` of category `permanent` or `exhausted`).
//! - `quiet`: on, made 90 days ago or more, not firing now, and no firing started in the last 90 days.
//! - `off`: turned off and unchanged for 14 days or more (when it was turned off is not stored).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::store::monitoring::{parse_details_time, MonitorRecord, ReviewFacts};
use crate::time::serialize_optional_datetime;

const FIRED_OFTEN_COUNT: i64 = 20;
const FAILED_CATEGORIES: [&str; 2] = ["permanent", "exhausted"];

pub(crate) fn week() -> Duration {
    Duration::days(7)
}

pub(crate) fn quarter() -> Duration {
    Duration::days(90)
}

fn cannot_run_for() -> Duration {
    Duration::days(3)
}

fn off_for() -> Duration {
    Duration::days(14)
}

/// One reason a monitor may need a look (`MonitorReviewReason`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ReviewReason {
    code: &'static str,
    count: Option<i64>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    since: Option<DateTime<Utc>>,
}

impl ReviewReason {
    fn new(code: &'static str, count: Option<i64>, since: Option<DateTime<Utc>>) -> ReviewReason {
        ReviewReason { code, count, since }
    }
}

/// `_when`: a time with its offset, as `datetime.fromisoformat` reads one with `Z` read as `+00:00`;
/// none for anything else, a time without an offset included.
fn when(value: &Value) -> Option<DateTime<Utc>> {
    let text = value.as_str()?.replace('Z', "+00:00");
    let offset = text.get(text.len().checked_sub(6)?..)?.as_bytes();
    if !matches!(offset[0], b'+' | b'-') || offset[3] != b':' {
        return None;
    }
    parse_details_time(&text)
}

/// `recent_failures`: when each failed-for-good or given-up message of these `notification_errors`
/// lists happened, since `since`.
fn recent_failures(error_lists: &[Value], since: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    error_lists
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|entry| {
            entry
                .get("category")
                .and_then(Value::as_str)
                .is_some_and(|category| FAILED_CATEGORIES.contains(&category))
        })
        .filter_map(|entry| entry.get("at").and_then(when))
        .filter(|at| *at >= since)
        .collect()
}

/// `review_reasons`: the reasons that apply to `monitor`, in a fixed order. `facts` is the store's
/// entry for it (none when it has no firing in the 90 days scanned); `last_fired` is when it last
/// fired among the firings kept.
pub(crate) fn review_reasons(
    monitor: &MonitorRecord,
    facts: Option<&ReviewFacts>,
    last_fired: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<ReviewReason> {
    let none = ReviewFacts::default();
    let facts = facts.unwrap_or(&none);
    let mut reasons = Vec::new();
    if facts.fired_week >= FIRED_OFTEN_COUNT {
        reasons.push(ReviewReason::new(
            "fired_often",
            Some(facts.fired_week),
            None,
        ));
    }
    // A monitor is unhealthy while it has the time it became so.
    if let Some(since) = monitor.unhealthy_since {
        if since <= now - cannot_run_for() {
            reasons.push(ReviewReason::new("cannot_run", None, Some(since)));
        }
    }
    let failures = recent_failures(&facts.errors, now - week());
    if let Some(latest) = failures.iter().max() {
        reasons.push(ReviewReason::new(
            "delivery_failed",
            Some(failures.len() as i64),
            Some(*latest),
        ));
    }
    if may_be_quiet(monitor, facts, now) {
        reasons.push(ReviewReason::new("quiet", None, last_fired));
    }
    if !monitor.enabled && monitor.updated_at <= now - off_for() {
        reasons.push(ReviewReason::new("off", None, Some(monitor.updated_at)));
    }
    reasons
}

fn may_be_quiet(monitor: &MonitorRecord, facts: &ReviewFacts, now: DateTime<Utc>) -> bool {
    monitor.enabled
        && monitor.created_at <= now - quarter()
        && facts.last_fired.is_none()
        && facts.open == 0
}

/// `quiet_candidates`: the monitors that are quiet, whose last firing is looked up for `since`.
pub(crate) fn quiet_candidates(
    monitors: &[MonitorRecord],
    facts: &BTreeMap<String, ReviewFacts>,
    now: DateTime<Utc>,
) -> Vec<String> {
    let none = ReviewFacts::default();
    monitors
        .iter()
        .filter(|monitor| may_be_quiet(monitor, facts.get(&monitor.id).unwrap_or(&none), now))
        .map(|monitor| monitor.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("a time")
            .with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        at("2026-12-03T00:00:00Z")
    }

    fn monitor() -> MonitorRecord {
        MonitorRecord::for_tests("m", "condition", json!({}))
    }

    fn codes(reasons: &[ReviewReason]) -> Vec<&'static str> {
        reasons.iter().map(|reason| reason.code).collect()
    }

    #[test]
    fn each_reason_applies_from_its_limit_on() {
        let busy = ReviewFacts {
            fired_week: 20,
            ..ReviewFacts::default()
        };
        assert_eq!(
            review_reasons(&monitor(), Some(&busy), None, now()),
            vec![ReviewReason::new("fired_often", Some(20), None)]
        );
        let calm = ReviewFacts {
            fired_week: 19,
            ..ReviewFacts::default()
        };
        assert!(review_reasons(&monitor(), Some(&calm), None, now()).is_empty());

        let mut unhealthy = monitor();
        unhealthy.unhealthy_since = Some(at("2026-11-30T00:00:00Z"));
        assert_eq!(
            review_reasons(&unhealthy, None, None, now()),
            vec![ReviewReason::new(
                "cannot_run",
                None,
                Some(at("2026-11-30T00:00:00Z"))
            )]
        );
        unhealthy.unhealthy_since = Some(at("2026-11-30T00:00:01Z"));
        assert!(review_reasons(&unhealthy, None, None, now()).is_empty());

        let mut off = monitor();
        off.enabled = false;
        off.updated_at = at("2026-11-19T00:00:00Z");
        assert_eq!(codes(&review_reasons(&off, None, None, now())), vec!["off"]);
        off.updated_at = at("2026-11-19T00:00:01Z");
        assert!(review_reasons(&off, None, None, now()).is_empty());
    }

    #[test]
    fn a_quiet_monitor_is_old_on_and_has_neither_a_recent_nor_an_open_firing() {
        let mut old = monitor();
        old.created_at = at("2026-09-04T00:00:00Z");
        let last = Some(at("2026-08-01T00:00:00Z"));
        assert_eq!(
            review_reasons(&old, None, last, now()),
            vec![ReviewReason::new("quiet", None, last)]
        );
        let open = ReviewFacts {
            open: 1,
            ..ReviewFacts::default()
        };
        assert!(review_reasons(&old, Some(&open), last, now()).is_empty());
        let recent = ReviewFacts {
            last_fired: Some(at("2026-10-01T00:00:00Z")),
            ..ReviewFacts::default()
        };
        assert!(review_reasons(&old, Some(&recent), last, now()).is_empty());
        let facts = BTreeMap::from([("m".to_owned(), recent)]);
        assert!(quiet_candidates(&[old.clone()], &facts, now()).is_empty());
        assert_eq!(
            quiet_candidates(&[old], &BTreeMap::new(), now()),
            vec!["m".to_owned()]
        );
    }

    #[test]
    fn delivery_failures_count_those_failed_for_good_or_given_up_on_this_week() {
        let facts = ReviewFacts {
            errors: vec![
                json!([
                    {"kind": "webhook", "category": "permanent", "reason": "x", "at": "2026-12-01T00:00:00+00:00"},
                    {"kind": "any", "category": "exhausted", "reason": "x", "at": "2026-12-02T10:00:00Z"},
                    {"kind": "any", "category": "delayed", "reason": "x", "at": "2026-12-02T11:00:00Z"},
                    {"kind": "webhook", "category": "permanent", "reason": "x", "at": "2026-11-25T23:59:59+00:00"},
                    {"kind": "webhook", "category": "permanent", "reason": "x", "at": "2026-12-02T12:00:00"},
                    {"kind": "webhook", "category": "permanent", "reason": "x"},
                ]),
                json!({"not": "a list"}),
                Value::Null,
            ],
            ..ReviewFacts::default()
        };
        assert_eq!(
            review_reasons(&monitor(), Some(&facts), None, now()),
            vec![ReviewReason::new(
                "delivery_failed",
                Some(2),
                Some(at("2026-12-02T10:00:00Z"))
            )]
        );
    }
}
