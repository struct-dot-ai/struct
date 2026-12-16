//! `GET /monitors/{monitor_id}/firings/{firing_id}`: one firing as the hosted API's firing panel
//! reads it. What was sent for it and where, from the ledger of sent alerts and the receivers the
//! monitor sends to now; the delivery problems the firing recorded; the messages queued for it;
//! its earlier firings; what else was firing; and its Issue, which is always `null` here: this
//! server links firings to nothing.
//!
//! Everything is read from what is stored; nothing is written. A receiver is keyed as the
//! dispatcher keys it, through the server's receivers ([`Receivers::test_receivers`] for a
//! group's destinations, [`Receivers::identities`] for the monitor's own delivery configs), so a
//! row names the group that holds the receiver now. A delivery failure the firing recorded names
//! only the kind of receiver, so a failure for good or a send given up on marks the unsent
//! receivers of that kind (or every unsent receiver, for kind `any`).

use std::collections::HashMap;

use axum::response::Response;
use chrono::{DateTime, Duration, Utc};
use http::StatusCode;
use serde::Serialize;
use serde_json::{Map, Value};

use super::monitors_receivers::url_host_and_port;
use super::monitors_view::{firing_view, listed_firing_view, FiringView};
use super::notification_group_test::py_text;
use crate::error::{json_response, ApiError};
use crate::receivers::Receivers;
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{
    DeliveryRecord, DetailQuery, FiringDetail, ListedFiring, DISPATCH_REPEAT, DISPATCH_RESOLVED,
};
use crate::time::{format_datetime, serialize_datetime, serialize_optional_datetime};

/// At most this many earlier firings of the firing's group.
const EARLIER_FIRINGS: u64 = 5;
/// At most this many firings of other monitors.
const ALSO_FIRING: u64 = 6;
/// Other monitors' firings are read from this long before the firing started.
const ALSO_FIRING_LEAD: Duration = Duration::hours(1);
/// The delivery problems that mark unsent receivers of their kind as failed.
const FAILED: [&str; 2] = ["permanent", "exhausted"];

const NOT_FOUND: &str = "Monitor or firing not found";

/// What one receiver was told about the firing (`MonitorFiringSend`).
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SendView {
    receiver: String,
    kind: String,
    target: String,
    group_id: Option<String>,
    group_name: Option<String>,
    configured: bool,
    #[serde(serialize_with = "serialize_optional_datetime")]
    sent_at: Option<DateTime<Utc>>,
    reminders: i64,
    #[serde(serialize_with = "serialize_optional_datetime")]
    all_clear_at: Option<DateTime<Utc>>,
    status: &'static str,
}

/// A delivery problem the firing recorded (`MonitorFiringDeliveryFailure`).
#[derive(Debug, Serialize, PartialEq)]
struct FailureView {
    kind: String,
    category: String,
    reason: String,
    /// The time as the hosted API writes the one it read ([`failure_time`]).
    at: Option<String>,
}

/// One message queued for the firing, and how it went (`MonitorFiringDelivery`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryView {
    action: &'static str,
    status: String,
    attempts: i64,
    last_error_kind: Option<String>,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    finished_at: Option<DateTime<Utc>>,
}

/// The answer (`MonitorFiringDetail`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DetailView {
    firing: FiringView,
    sends: Vec<SendView>,
    delivery_failures: Vec<FailureView>,
    deliveries: Vec<DeliveryView>,
    earlier_firings: Vec<FiringView>,
    also_firing: Vec<FiringView>,
    /// The Issue the firing is linked to: none here.
    issue: Option<Value>,
}

/// A delivery problem's time, as the hosted API reads it with Python's `datetime.fromisoformat`
/// once each `Z` is `+00:00`, written back as pydantic writes that datetime: UTC with `Z`, another
/// offset kept, and a time without one left without one. `None` when the text is not such a time.
fn failure_time(text: &str) -> Option<String> {
    let text = text.replace('Z', "+00:00");
    let at = crate::store::monitoring::parse_details_time(&text)?;
    let (local, offset) = match text.len().checked_sub(6).and_then(|i| text.get(i..)) {
        Some(tail)
            if text.len() > 19
                && (tail.starts_with('+') || tail.starts_with('-'))
                && tail.as_bytes().get(3) == Some(&b':') =>
        {
            let sign = if tail.starts_with('-') { -1 } else { 1 };
            let hours: i64 = tail.get(1..3)?.parse().ok()?;
            let minutes: i64 = tail.get(4..6)?.parse().ok()?;
            let seconds = sign * (hours * 3600 + minutes * 60);
            if seconds == 0 {
                return Some(format_datetime(&at));
            }
            (at + Duration::seconds(seconds), Some(tail.to_owned()))
        }
        // No offset: the time is read as it is written.
        _ => (at, None),
    };
    let written = format_datetime(&local);
    let written = written.strip_suffix('Z').unwrap_or(&written);
    Some(match offset {
        Some(offset) => format!("{written}{offset}"),
        None => written.to_owned(),
    })
}

/// The delivery problems the firing recorded (`evaluationDetails.notification_errors`): each an
/// object whose `category` is text, as the hosted API keeps them.
fn failures(details: &Value) -> Vec<FailureView> {
    let Some(entries) = details.get("notification_errors").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|entry| {
            let category = entry.get("category")?.as_str()?.to_owned();
            let kind = py_text(entry.get("receiver_type"));
            Some(FailureView {
                kind: if kind.is_empty() {
                    "any".to_owned()
                } else {
                    kind
                },
                category,
                reason: py_text(entry.get("reason")),
                at: entry
                    .get("at")
                    .and_then(Value::as_str)
                    .and_then(failure_time),
            })
        })
        .collect()
}

/// Python's `str()` of a stored value, as a firing's detail joins an email's addresses.
fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A receiver as a firing's detail shows it, as the group test shows one: a Slack channel, a
/// webhook's host and port (never its user information, path or query: `webhook` when it has no
/// host), a phone number, an iMessage recipient's label, an email's addresses, or the kind itself.
pub(crate) fn display_target(kind: &str, config: &Map<String, Value>) -> String {
    let text = |key: &str| py_text(config.get(key));
    match kind {
        "slack" => text("channel"),
        "webhook" => url_host_and_port(&text("url")).unwrap_or_else(|| "webhook".into()),
        "sms" => text("number"),
        "imessage" => ["label", "email", "user_id", "chat_id"]
            .iter()
            .map(|key| text(key))
            .find(|found| !found.is_empty())
            .unwrap_or_default(),
        "email" => match config.get("to") {
            Some(Value::Array(addresses)) => addresses
                .iter()
                .map(py_str)
                .collect::<Vec<String>>()
                .join(", "),
            Some(Value::String(text)) if !text.is_empty() => text
                .chars()
                .map(String::from)
                .collect::<Vec<String>>()
                .join(", "),
            Some(Value::Object(addresses)) => addresses
                .keys()
                .cloned()
                .collect::<Vec<String>>()
                .join(", "),
            _ => String::new(),
        },
        other => other.to_owned(),
    }
}

/// A receiver the monitor no longer sends to, shown from its key alone (never a webhook's or an
/// email's hash): a Slack channel, a phone number, an iMessage recipient; else its kind.
fn target_from_key(receiver: &str) -> String {
    let (kind, rest) = receiver.split_once(':').unwrap_or((receiver, ""));
    let rest = if kind == "imessage" {
        match rest.split_once(':') {
            Some((_, after)) if !after.is_empty() => after,
            _ => rest,
        }
    } else {
        rest
    };
    if ["slack", "sms", "sms_fallback", "imessage"].contains(&kind) && !rest.is_empty() {
        rest.to_owned()
    } else {
        kind.to_owned()
    }
}

/// A row of the sends being worked out.
struct Row {
    receiver: String,
    kind: String,
    target: String,
    group: Option<(String, String)>,
    configured: bool,
    sent_at: Option<DateTime<Utc>>,
    all_clear_at: Option<DateTime<Utc>>,
}

impl Row {
    fn new(receiver: String, kind: String, target: String, configured: bool) -> Row {
        Row {
            receiver,
            kind,
            target,
            group: None,
            configured,
            sent_at: None,
            all_clear_at: None,
        }
    }
}

/// The rows by receiver, each receiver once, in the order first found.
#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
    at: HashMap<String, usize>,
}

impl Rows {
    /// The row of `row`'s receiver: `row` itself unless the receiver has one already.
    fn add(&mut self, row: Row) -> &mut Row {
        let index = match self.at.get(&row.receiver) {
            Some(index) => *index,
            None => {
                self.at.insert(row.receiver.clone(), self.rows.len());
                self.rows.push(row);
                self.rows.len() - 1
            }
        };
        &mut self.rows[index]
    }
}

/// One row per receiver the monitor sends to now (its live groups in its order, then its own
/// delivery configs), then one per other receiver the ledger names for the firing, as the hosted
/// API's `firing_sends` works them out.
fn sends(
    receivers: &dyn Receivers,
    detail: &FiringDetail,
    failed: &[FailureView],
) -> Vec<SendView> {
    let mut rows = Rows::default();
    for group_id in &detail.monitor.notification_group_ids {
        let Some(group) = detail.groups.iter().find(|g| &g.id == group_id) else {
            continue;
        };
        for destination in &group.destinations {
            for receiver in receivers.test_receivers(destination) {
                let Some(key) = receiver.identity.clone().filter(|k| !k.is_empty()) else {
                    continue;
                };
                let target = display_target(&receiver.kind, &receiver.config);
                let mut row = Row::new(key, receiver.kind, target, true);
                row.group = Some((group.id.clone(), group.name.clone()));
                rows.add(row);
            }
        }
    }
    for config in &detail.monitor.delivery_configs {
        let kind = py_text(config.get("type"));
        let keys = if kind == "managed_monitors" {
            vec!["managed_monitors".to_owned()]
        } else {
            receivers.identities(config)
        };
        let empty = Map::new();
        let shown = config
            .get("config")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let target = display_target(&kind, shown);
        for key in keys.into_iter().filter(|k| !k.is_empty()) {
            rows.add(Row::new(key, kind.clone(), target.clone(), true));
        }
    }
    for entry in &detail.ledger {
        let Some((base, bucket)) = entry.receiver_key.rsplit_once(':') else {
            continue;
        };
        if base.is_empty() || !["firing", "resolved"].contains(&bucket) {
            continue;
        }
        let kind = base.split_once(':').map_or(base, |(kind, _)| kind);
        let row = rows.add(Row::new(
            base.to_owned(),
            kind.to_owned(),
            target_from_key(base),
            false,
        ));
        let slot = if bucket == "firing" {
            &mut row.sent_at
        } else {
            &mut row.all_clear_at
        };
        if slot.is_none_or(|known| entry.sent_at > known) {
            *slot = Some(entry.sent_at);
        }
    }
    let details = &detail.firing.evaluation_details;
    let reminders = details.get("reminders_sent").and_then(Value::as_object);
    let cards = details.get("slack_cards").and_then(Value::as_object);
    let failed_kinds: Vec<&str> = failed
        .iter()
        .filter(|f| FAILED.contains(&f.category.as_str()))
        .map(|f| f.kind.as_str())
        .collect();
    rows.rows
        .into_iter()
        .map(|row| {
            let status = if row.sent_at.is_some() {
                "sent"
            } else if failed_kinds.contains(&row.kind.as_str()) || failed_kinds.contains(&"any") {
                "failed"
            } else {
                "not_sent"
            };
            // A standard Slack card counts its reminders on the card itself; a grouped card keeps
            // its count on the group's anchor firing.
            let mut count = reminders
                .and_then(|r| r.get(&row.receiver))
                .filter(|c| !c.is_null());
            if count.is_none() && row.kind == "slack" {
                let channel = row.receiver.split_once(':').map_or("", |(_, c)| c);
                count = cards
                    .and_then(|c| c.get(channel))
                    .and_then(Value::as_object)
                    .and_then(|card| card.get("reminders"));
            }
            let (group_id, group_name) = row.group.unzip();
            SendView {
                receiver: row.receiver,
                kind: row.kind,
                target: row.target,
                group_id,
                group_name,
                configured: row.configured,
                sent_at: row.sent_at,
                reminders: count.map_or(0, python_int),
                all_clear_at: row.all_clear_at,
                status,
            }
        })
        .collect()
}

/// `int(count) if isinstance(count, int) else 0`: a whole number (or a boolean, which Python counts
/// as one) as it is, anything else none.
fn python_int(count: &Value) -> i64 {
    match count {
        Value::Bool(flag) => i64::from(*flag),
        Value::Number(number) => number.as_i64().unwrap_or(0),
        _ => 0,
    }
}

fn delivery_view(row: &DeliveryRecord) -> DeliveryView {
    DeliveryView {
        action: match row.action.as_str() {
            DISPATCH_RESOLVED => "all_clear",
            DISPATCH_REPEAT => "reminder",
            _ => "page",
        },
        status: row.status.clone(),
        attempts: row.attempts,
        last_error_kind: row.last_error_kind.clone(),
        created_at: row.created_at,
        finished_at: row.finished_at,
    }
}

fn store_failed(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "a monitor store read failed");
    ApiError::internal()
}

async fn get(ctx: Ctx) -> Result<Response, ApiError> {
    let monitoring = ctx.app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        ApiError::internal()
    })?;
    let query = DetailQuery {
        earlier: EARLIER_FIRINGS,
        also: ALSO_FIRING,
        also_lead: ALSO_FIRING_LEAD,
        now: ctx.app.clock().now(),
    };
    let detail = monitoring
        .store
        .firing_detail(ctx.param("monitor_id"), ctx.param("firing_id"), &query)
        .await
        .map_err(store_failed)?
        .ok_or_else(|| ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND))?;
    let delivery_failures = failures(&detail.firing.evaluation_details);
    let sends = sends(ctx.app.receivers().as_ref(), &detail, &delivery_failures);
    let firing = ListedFiring {
        firing: detail.firing.clone(),
        monitor_name: detail.monitor.name.clone(),
        monitor_deleted: detail.monitor.deleted_at.is_some(),
        monitor_severity: detail.monitor.severity.clone(),
    };
    let answer = DetailView {
        firing: listed_firing_view(&firing),
        sends,
        delivery_failures,
        deliveries: detail.deliveries.iter().map(delivery_view).collect(),
        earlier_firings: detail.earlier.iter().map(firing_view).collect(),
        also_firing: detail.also.iter().map(listed_firing_view).collect(),
        issue: None,
    };
    Ok(json_response(StatusCode::OK, &answer))
}

pub(crate) fn get_firing(ctx: Ctx) -> HandlerFuture {
    Box::pin(get(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failure_time_is_written_as_pydantic_writes_what_python_read() {
        let at = |text: &str| failure_time(text);
        assert_eq!(
            at("2026-11-01T10:00:00Z").as_deref(),
            Some("2026-11-01T10:00:00Z")
        );
        assert_eq!(
            at("2026-11-01T10:00:00+00:00").as_deref(),
            Some("2026-11-01T10:00:00Z")
        );
        assert_eq!(
            at("2026-11-01T10:00:00-00:00").as_deref(),
            Some("2026-11-01T10:00:00Z")
        );
        assert_eq!(
            at("2026-11-01T15:30:00.25+05:30").as_deref(),
            Some("2026-11-01T15:30:00.250000+05:30")
        );
        assert_eq!(
            at("2026-11-01T10:00:00-07:00").as_deref(),
            Some("2026-11-01T10:00:00-07:00")
        );
        assert_eq!(
            at("2026-11-01T10:00:00").as_deref(),
            Some("2026-11-01T10:00:00")
        );
        assert_eq!(at("yesterday"), None);
    }

    #[test]
    fn failures_keep_what_names_a_category_and_read_the_rest_as_python_does() {
        let details = json!({"notification_errors": [
            {"category": "permanent", "receiver_type": "webhook", "reason": "HTTP 410", "at": "2026-11-01T10:00:00Z"},
            {"category": "delayed", "reason": null},
            {"category": 7},
            "text",
            {"category": "exhausted", "receiver_type": "", "reason": 5, "at": 12}
        ]});
        let found = failures(&details);
        assert_eq!(found.len(), 3);
        assert_eq!(
            (
                found[0].kind.as_str(),
                found[0].reason.as_str(),
                found[0].at.as_deref()
            ),
            ("webhook", "HTTP 410", Some("2026-11-01T10:00:00Z"))
        );
        assert_eq!(
            (found[1].kind.as_str(), found[1].reason.as_str()),
            ("any", "")
        );
        assert_eq!(
            (
                found[2].kind.as_str(),
                found[2].reason.as_str(),
                found[2].at.as_deref()
            ),
            ("any", "5", None)
        );
        assert!(failures(&json!({"notification_errors": "none"})).is_empty());
    }

    #[test]
    fn a_receiver_is_shown_as_the_hosted_api_shows_it() {
        let config = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            display_target(
                "webhook",
                &config(json!({"url": "https://user:pw@Hooks.Example.com:8443/in?x=1"}))
            ),
            "hooks.example.com:8443"
        );
        assert_eq!(
            display_target(
                "webhook",
                &config(json!({"url": "https://hooks.example.com/in"}))
            ),
            "hooks.example.com"
        );
        assert_eq!(
            display_target(
                "webhook",
                &config(json!({"url": "https://hooks.example.com:x/in"}))
            ),
            "webhook"
        );
        assert_eq!(display_target("webhook", &config(json!({}))), "webhook");
        assert_eq!(
            display_target(
                "imessage",
                &config(json!({"email": "a@example.com", "user_id": "u1"}))
            ),
            "a@example.com"
        );
        assert_eq!(
            display_target(
                "email",
                &config(json!({"to": ["a@example.com", "b@example.com"]}))
            ),
            "a@example.com, b@example.com"
        );
        assert_eq!(
            display_target("pager", &config(json!({"label": "x"}))),
            "pager"
        );
        assert_eq!(target_from_key("slack:C0123"), "C0123");
        assert_eq!(
            target_from_key("imessage:email:a@example.com"),
            "a@example.com"
        );
        assert_eq!(target_from_key("imessage:"), "imessage");
        assert_eq!(target_from_key("webhook:0123456789abcdef"), "webhook");
        assert_eq!(target_from_key("sms_fallback:+14155550100"), "+14155550100");
    }

    #[test]
    fn a_reminder_count_is_a_whole_number_or_none() {
        assert_eq!(python_int(&json!(3)), 3);
        assert_eq!(python_int(&json!(true)), 1);
        assert_eq!(python_int(&json!(2.0)), 0);
        assert_eq!(python_int(&json!("2")), 0);
    }
}
