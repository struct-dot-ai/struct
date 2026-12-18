//! `POST /notification-groups/{group_id}/test`: a marked test message to every destination of a
//! group, and what each send came to, as the hosted API sends and reports them
//! (`MonitorDispatchService.test_notification_group`).
//!
//! The group's destinations expand into receivers as a monitor's sends expand them, and a receiver
//! named twice is sent to once (its first destination). A Slack channel is one receiver, whatever
//! tokens name it, tested with its first destination's token, as the evaluator posts alerts to it.
//! A webhook gets the test page: the alert of
//! a monitor named `[Test] <group>` (info, `> 0`) whose firing reads 1, marked as a test and linking
//! to the notification groups. A Slack channel gets a message of its own that says the group can
//! post there. SMS and iMessage belong to the hosted service: their destinations are reported as
//! not configured, as a hosted server without them reports them. Ten sends run at once, each
//! bounded by [`GroupTests::attempt_timeout`]; nothing is stored. `ok` is true when there was a
//! receiver and every send was delivered.
//!
//! That is what [`crate::receivers::ServerReceivers`] does: the installation's receivers expand each
//! destination ([`crate::receivers::Receivers::test_receivers`]) and send to each receiver
//! ([`crate::receivers::Receivers::test`]), and [`expanded`] and [`sent`] are their defaults. The
//! route itself runs the sends, so the limit of ten at once, each send's time and the order of the
//! answer hold for whatever receivers the server has.
//!
//! What a failed send reports is the hosted API's: a webhook's failure is "Webhook delivery
//! failed." with the reason as its code (`ssrf_<why>`, `webhook_http_<status>`,
//! `webhook_transport`, `webhook_timeout`, `missing_url`), so no address or answer leaks into it;
//! Slack's refusal is "slack send failed: <Slack's error>" with `slack_<error>`, an answer that is
//! not Slack's "slack send failed: unknown_error" with `slack_error`, and a Slack that can't be
//! reached "slack send unexpected error: <why>" with `slack_unexpected`, where the why is this
//! server's words, not the hosted API's.

use std::collections::{BTreeMap, BTreeSet};

use axum::response::Response;
use chrono::{DateTime, Utc};
use futures_util::stream::{self, StreamExt};
use futures_util::FutureExt;
use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Map, Value};
use struct_notify::slack::Message;
use struct_notify::{
    Action, Comparator, Delivery, Firing, Monitor, Outcome, PagerDuty, PagerDutyRegion, Secret,
    Severity, Slack, Threshold, Webhook,
};

use super::monitors_receivers::{py_strip, url_netloc};
use super::notification_groups::{monitoring, store_failed, NOT_FOUND};
use crate::error::{json_response, ApiError};
use crate::group_tests::{GroupTests, TestReceiver, TestResult};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::GroupRecord;

/// At most this many sends run at once, as the hosted API's dispatch runs them.
const SENDS_AT_ONCE: usize = 10;
/// What any webhook failure reports: never the address, the receiver's answer or the error.
const WEBHOOK_FAILED: &str = "Webhook delivery failed.";
const TIMED_OUT: &str = "Delivery timed out before the destination answered.";
const UNEXPECTED: &str = "Delivery failed unexpectedly.";

/// Python's `str(value or "")` of a stored value: text as it is, nothing for what Python reads as
/// false.
pub(crate) fn py_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(items)) if items.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// A receiver of `kind` reading `config`, as the hosted API's `group_delivery_configs` expands a
/// group's destinations: a Slack channel, a webhook, an iMessage recipient, or one number of an SMS
/// destination. Who it is is keyed as the hosted API's `delivery_receiver_identity` keys it; none
/// for a receiver without an address, which is never taken for another.
fn receiver(kind: &str, config: Map<String, Value>) -> TestReceiver {
    let text = |key: &str| py_text(config.get(key));
    let stripped = |key: &str| Some(py_strip(&text(key)).to_owned()).filter(|t| !t.is_empty());
    let identity = match kind {
        "slack" => stripped("channel").map(|channel| format!("slack:{channel}")),
        "webhook" => {
            stripped("url").map(|url| format!("webhook:{}", &sha256_hex(url.as_bytes())[..16]))
        }
        "sms" => stripped("number").map(|number| format!("sms:{number}")),
        "pagerduty" => stripped("service_id")
            .or_else(|| stripped("serviceId"))
            .map(|id| format!("pagerduty:service:{id}"))
            .or_else(|| {
                stripped("routing_key")
                    .or_else(|| stripped("routingKey"))
                    .map(|key| format!("pagerduty:key:{}", &sha256_hex(key.as_bytes())[..16]))
            }),
        _ => stripped("user_id")
            .map(|user| format!("imessage:user:{user}"))
            .or_else(|| stripped("chat_id").map(|chat| format!("imessage:chat:{chat}")))
            .or_else(|| {
                stripped("email").map(|email| format!("imessage:email:{}", email.to_lowercase()))
            }),
    };
    TestReceiver {
        kind: kind.to_owned(),
        config,
        identity,
    }
}

impl TestReceiver {
    fn text(&self, key: &str) -> String {
        py_text(self.config.get(key))
    }

    /// What the answer shows of the receiver: a Slack channel, a webhook's network location (never
    /// its path or query), a phone number, an iMessage recipient's label.
    fn target(&self) -> String {
        match self.kind.as_str() {
            "slack" => self.text("channel"),
            "webhook" => url_netloc(&self.text("url"))
                .filter(|netloc| !netloc.is_empty())
                .unwrap_or_else(|| "webhook".into()),
            "sms" => self.text("number"),
            "pagerduty" => {
                let region = self.text("region");
                let region_label = if region.eq_ignore_ascii_case("eu") {
                    "EU"
                } else {
                    "US"
                };
                ["service_name", "label", "service_id"]
                    .iter()
                    .map(|key| self.text(key))
                    .find(|text| !text.is_empty())
                    .unwrap_or_else(|| format!("PagerDuty ({region_label})"))
            }
            _ => ["label", "email", "user_id", "chat_id"]
                .iter()
                .map(|key| self.text(key))
                .find(|text| !text.is_empty())
                .unwrap_or_default(),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The receivers one stored destination of a group expands into, in order: a Slack channel, a
/// webhook, an iMessage recipient, one per number of an SMS destination, and none for another kind.
/// The default of [`crate::receivers::Receivers::test_receivers`].
pub(crate) fn expanded(destination: &Value) -> Vec<TestReceiver> {
    let config = destination
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match destination.get("type").and_then(Value::as_str) {
        Some(kind @ ("slack" | "webhook" | "imessage" | "pagerduty")) => {
            vec![receiver(kind, config)]
        }
        Some("sms") => config
            .get("numbers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|number| {
                let mut one = Map::new();
                one.insert("number".into(), number.clone());
                receiver("sms", one)
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Each receiver once: the first destination that reaches it.
fn once_each(receivers: Vec<TestReceiver>) -> Vec<TestReceiver> {
    let mut seen = BTreeSet::new();
    receivers
        .into_iter()
        .filter(|receiver| {
            receiver
                .identity
                .as_ref()
                .is_none_or(|key| seen.insert(key.clone()))
        })
        .collect()
}

/// The first 16 hex digits of a new random id, as the hosted API cuts `uuid4().hex`.
fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_owned()
}

/// The test page: a firing of a monitor that exists only for the test.
fn test_page(group: &GroupRecord, now: DateTime<Utc>, web_url: Option<String>) -> Delivery {
    let firing_id = format!("test_{}", short_id());
    let fingerprint = sha256_hex(firing_id.as_bytes())[..32].to_owned();
    Delivery {
        action: Action::Page,
        monitor: Monitor {
            id: format!("test_mon_{}", short_id()),
            name: format!("[Test] {}", group.name),
            description: Some(format!(
                "Test alert delivery for notification group {}.",
                group.name
            )),
            severity: Severity::Info,
            labels: BTreeMap::new(),
            threshold: Some(Threshold {
                comparator: Comparator::Gt,
                value: 0.0,
            }),
        },
        firing: Firing {
            id: firing_id,
            fingerprint,
            started_at: now,
            ended_at: None,
            value: Some(1.0),
            group: BTreeMap::new(),
            resolved_reason: None,
            resolved_by: None,
            no_data: false,
            no_data_since: None,
            expired: false,
            missing_since: None,
            cannot_run: None,
            new_rows: None,
        },
        recovered: false,
        test: true,
        web_url,
        deprecation: None,
        threads: BTreeMap::new(),
    }
}

/// Text put in mrkdwn: `&`, `<` and `>` escaped, in that order.
fn escape_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The Slack message: the group can post to this channel.
fn slack_message(group_name: &str) -> Message {
    let name = escape_mrkdwn(group_name);
    Message {
        text: format!("[Test] Struct alert delivery check for notification group \"{name}\"."),
        blocks: json!([{
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": format!(
                    ":white_check_mark: *[Test] Struct alert delivery check*\nNotification group \
                     *{name}* is wired and able to post to this channel."
                ),
            },
        }]),
    }
}

/// A webhook receiver's address, secret and headers, as the hosted sender reads them: the secret
/// is `hmac_secret`, or `hmacSecret` in a row saved before it was renamed; headers that are not
/// text are left out.
fn webhook(config: &Map<String, Value>, url: String) -> Webhook {
    let secret = ["hmac_secret", "hmacSecret"]
        .iter()
        .map(|key| py_text(config.get(*key)))
        .find(|secret| !secret.is_empty());
    let headers = config
        .get("headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    Webhook {
        url,
        secret: secret.map(Secret::new),
        headers,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TestAnswer {
    group_id: String,
    group_name: String,
    ok: bool,
    results: Vec<TestResult>,
}

/// What a failed webhook send reports, and its code.
fn webhook_failure(kind: &str) -> (&'static str, String) {
    match kind {
        // A header HTTP can't carry: the hosted sender fails before it sends, outside its handler.
        "webhook_invalid_header" => (UNEXPECTED, "delivery_failed".into()),
        _ => (WEBHOOK_FAILED, kind.into()),
    }
}

/// What a failed Slack post reports, and its code.
fn slack_failure(kind: &str, error: &str) -> (String, String) {
    let unexpected = || {
        (
            format!("slack send unexpected error: {error}"),
            "slack_unexpected".to_owned(),
        )
    };
    match kind {
        "missing_channel" => ("Slack channel is empty".into(), "invalid_channel".into()),
        // The post didn't get an answer from Slack: it failed, timed out, or was too long.
        "slack_transport" | "slack_timeout" | "slack_answer_too_large" => unexpected(),
        // An answer that is not Slack's, so it names no error.
        _ if kind.starts_with("slack_http_") => (
            "slack send failed: unknown_error".into(),
            "slack_error".into(),
        ),
        // Slack's refusal, a rate limit among them.
        _ => match kind.strip_prefix("slack_") {
            Some(code) => (format!("slack send failed: {code}"), kind.into()),
            None => unexpected(),
        },
    }
}

/// What one receiver's send came to.
fn reported(kind: &str, target: String, outcome: Outcome) -> TestResult {
    match outcome {
        Outcome::Delivered { .. } => TestResult::delivered(kind, target),
        // A send is dropped only for a firing a person closed, which a test's never is.
        Outcome::Dropped { reason } => {
            tracing::warn!(%reason, "a notification group test's send was dropped");
            TestResult::failed(kind, target, UNEXPECTED, "delivery_failed")
        }
        Outcome::Retriable {
            kind: word, error, ..
        }
        | Outcome::Permanent { kind: word, error } => {
            if kind == "webhook" {
                let (text, code) = webhook_failure(&word);
                TestResult::failed(kind, target, text, code)
            } else if kind == "pagerduty" {
                TestResult::failed(kind, target, error, word)
            } else {
                let (text, code) = slack_failure(&word, &error);
                TestResult::failed(kind, target, text, code)
            }
        }
    }
}

/// Send to one receiver: a webhook and a Slack channel with `tests.sender`, an SMS or iMessage
/// receiver reported as not configured. The route bounds it by the attempt's time ([`bounded`]).
/// The default of [`crate::receivers::Receivers::test`].
pub(crate) async fn sent(
    receiver: &TestReceiver,
    tests: &GroupTests,
    page: &Delivery,
    message: &Message,
) -> TestResult {
    let target = receiver.target();
    let sent = match receiver.kind.as_str() {
        "slack" => {
            let channel = py_strip(&receiver.text("channel")).to_owned();
            if channel.is_empty() {
                return TestResult::failed(
                    "slack",
                    target,
                    "Slack channel is empty",
                    "invalid_channel",
                );
            }
            let slack = Slack {
                channel,
                token: Secret::new(receiver.text("bot_token")),
                signing_secret: None,
            };
            tests.sender.slack(&slack, message).await
        }
        "webhook" => {
            let url = py_strip(&receiver.text("url")).to_owned();
            if url.is_empty() {
                return TestResult::failed("webhook", target, WEBHOOK_FAILED, "missing_url");
            }
            let webhook = webhook(&receiver.config, url);
            tests.sender.webhook(page, &webhook).await
        }
        "pagerduty" => {
            let service_id = py_strip(&receiver.text("service_id")).to_owned();
            if !service_id.is_empty() {
                return TestResult::failed(
                    "pagerduty",
                    target,
                    "Connected PagerDuty services are not configured on this server",
                    "pagerduty_not_configured",
                );
            }
            let routing_key = ["routing_key", "routingKey"]
                .iter()
                .map(|key| py_strip(&receiver.text(key)).to_owned())
                .find(|key| !key.is_empty())
                .unwrap_or_default();
            if routing_key.is_empty() {
                return TestResult::failed(
                    "pagerduty",
                    target,
                    "PagerDuty destination has no routing key configured.",
                    "missing_routing_key",
                );
            }
            let Some(region) = PagerDutyRegion::parse(&receiver.text("region")) else {
                return TestResult::failed(
                    "pagerduty",
                    target,
                    "Unsupported PagerDuty region.",
                    "invalid_region",
                );
            };
            let pagerduty = PagerDuty {
                routing_key: Secret::new(routing_key),
                region,
            };
            tests.sender.pagerduty(page, &pagerduty).await
        }
        "sms" => {
            return TestResult::failed(
                "sms",
                target,
                "SMS is not configured on this server",
                "sms_not_configured",
            )
        }
        _ => {
            return TestResult::failed(
                "imessage",
                target,
                "iMessage delivery is not enabled on this server",
                "imessage_not_configured",
            )
        }
    };
    reported(&receiver.kind, target, sent)
}

/// One receiver's send through the server's receivers, bounded by `tests`' attempt time, which
/// starts when the send does: one still running then is stopped and reported as timed out, named
/// by its target (for a kind the server's receivers add, the first of its config's `label`,
/// `email`, `user_id` and `chat_id` that is set).
async fn bounded(
    installed: &dyn crate::receivers::Receivers,
    receiver: &TestReceiver,
    tests: &GroupTests,
    page: &Delivery,
    message: &Message,
) -> TestResult {
    let send = installed.test(receiver, tests, page, message);
    match tokio::time::timeout(tests.attempt_timeout, send).await {
        Ok(result) => result,
        Err(_elapsed) => TestResult::failed(
            receiver.kind.clone(),
            receiver.target(),
            TIMED_OUT,
            "timeout",
        ),
    }
}

fn group_tests(ctx: &Ctx) -> Result<GroupTests, ApiError> {
    ctx.app.group_tests().cloned().ok_or_else(|| {
        tracing::error!(
            "notification group tests are not configured: the server was built without their senders"
        );
        ApiError::internal()
    })
}

async fn test(ctx: Ctx) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let monitoring = monitoring(&ctx)?;
    let tests = group_tests(&ctx)?;
    let id = ctx.param("group_id");
    let Some(group) = monitoring.store.group(id).await.map_err(store_failed)? else {
        return Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    let page = test_page(&group, ctx.app.clock().now(), tests.web_url.clone());
    let message = slack_message(&group.name);
    let installed = ctx.app.receivers().as_ref();
    let receivers = once_each(
        group
            .destinations
            .iter()
            .flat_map(|destination| installed.test_receivers(destination))
            .collect(),
    );
    // Ten sends at once, and the next one starts whenever any of them finishes (as the hosted
    // dispatch's semaphore lets it); the answers are put back in the destinations' order.
    let sends: Vec<_> = receivers
        .iter()
        .enumerate()
        .map(|(at, receiver)| {
            bounded(installed, receiver, &tests, &page, &message).map(move |result| (at, result))
        })
        .collect();
    let mut finished: Vec<(usize, TestResult)> = stream::iter(sends)
        .buffer_unordered(SENDS_AT_ONCE)
        .collect()
        .await;
    finished.sort_by_key(|(at, _)| *at);
    let results: Vec<TestResult> = finished.into_iter().map(|(_, result)| result).collect();
    let delivered = results.iter().filter(|result| result.ok).count();
    tracing::info!(
        group_id = %group.id,
        test = %page.firing.id,
        delivered,
        receivers = results.len(),
        actor = %caller.actor(),
        "notification group test sent"
    );
    Ok(json_response(
        StatusCode::OK,
        &TestAnswer {
            group_id: group.id.clone(),
            group_name: group.name.clone(),
            ok: !results.is_empty() && delivered == results.len(),
            results,
        },
    ))
}

pub(crate) fn test_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(test(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver(kind: &'static str, config: Value) -> TestReceiver {
        super::receiver(kind, config.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn a_failure_reports_the_hosted_words_and_code() {
        let slack = |kind: &str, error: &str| slack_failure(kind, error);
        assert_eq!(
            slack(
                "slack_channel_not_found",
                "Slack refused the message: channel_not_found"
            ),
            (
                "slack send failed: channel_not_found".to_owned(),
                "slack_channel_not_found".to_owned()
            )
        );
        // A destination without a bot token, refused before anything is sent: as Slack answers a
        // post without one.
        assert_eq!(
            slack("slack_not_authed", "the Slack receiver has no bot token"),
            (
                "slack send failed: not_authed".to_owned(),
                "slack_not_authed".to_owned()
            )
        );
        assert_eq!(
            slack("slack_ratelimited", "Slack is rate limiting this app"),
            (
                "slack send failed: ratelimited".to_owned(),
                "slack_ratelimited".to_owned()
            )
        );
        assert_eq!(
            slack(
                "slack_http_502",
                "Slack answered HTTP 502 without a usable result"
            ),
            (
                "slack send failed: unknown_error".to_owned(),
                "slack_error".to_owned()
            )
        );
        for kind in ["slack_transport", "slack_timeout", "slack_answer_too_large"] {
            assert_eq!(
                slack(kind, "why"),
                (
                    "slack send unexpected error: why".to_owned(),
                    "slack_unexpected".to_owned()
                )
            );
        }
        assert_eq!(
            webhook_failure("ssrf_unsafe_resolved_ip"),
            (WEBHOOK_FAILED, "ssrf_unsafe_resolved_ip".to_owned())
        );
        assert_eq!(
            webhook_failure("webhook_invalid_header"),
            (UNEXPECTED, "delivery_failed".to_owned())
        );
    }

    #[test]
    fn a_webhook_shows_its_network_location_and_never_its_path() {
        let target = |url: &str| receiver("webhook", json!({ "url": url })).target();
        assert_eq!(
            target("https://hooks.example.com/services/T1?token=x"),
            "hooks.example.com"
        );
        assert_eq!(
            target(" https://ops@hooks.example.com:8443/x"),
            "ops@hooks.example.com:8443"
        );
        assert_eq!(target("https://[::1]:8443/x"), "[::1]:8443");
        assert_eq!(target("https://[fe80::1%25eth0]/x"), "[fe80::1%25eth0]");
        assert_eq!(target("https://[v1.zone]/x"), "[v1.zone]");
        // Where Python's urlsplit refuses the address, or finds no network location.
        for refused in [
            "https://[10.0.0.1]/x",
            "https://[::1/x",
            "https://::1]/x",
            "https://a[::1]/x",
            "https://[::1]x/",
            "https://[nope]/x",
            "hooks.example.com/x",
            "",
        ] {
            assert_eq!(target(refused), "webhook", "{refused}");
        }
        assert_eq!(receiver("webhook", json!({})).target(), "webhook");
    }

    #[test]
    fn a_receiver_named_twice_is_sent_to_once() {
        let receivers = vec![
            receiver("slack", json!({"channel": "C0RECEIVER"})),
            receiver(
                "webhook",
                json!({"url": "https://a.example.com/x", "hmac_secret": "1"}),
            ),
            receiver("slack", json!({"channel": " C0RECEIVER "})),
            receiver(
                "webhook",
                json!({"url": "https://a.example.com/x ", "hmac_secret": "2"}),
            ),
            receiver("slack", json!({"channel": "  "})),
            receiver("slack", json!({})),
            receiver("sms", json!({"number": "+14155550100"})),
            receiver("sms", json!({"number": " +14155550100"})),
            receiver("imessage", json!({"email": "Ops@Example.com"})),
            receiver(
                "imessage",
                json!({"email": "ops@example.com", "label": "Ops"}),
            ),
        ];
        let kept: Vec<(String, String)> = once_each(receivers)
            .iter()
            .map(|r| (r.kind.to_owned(), r.target()))
            .collect();
        assert_eq!(
            kept,
            [
                ("slack", "C0RECEIVER"),
                ("webhook", "a.example.com"),
                ("slack", "  "),
                ("slack", ""),
                ("sms", "+14155550100"),
                ("imessage", "Ops@Example.com"),
            ]
            .map(|(k, t)| (k.to_owned(), t.to_owned()))
        );
        let first = receiver(
            "webhook",
            json!({"url": "https://a.example.com/x", "hmac_secret": "1"}),
        );
        assert_eq!(
            webhook(&first.config, "https://a.example.com/x".into())
                .secret
                .map(|secret| secret.expose().to_owned()),
            Some("1".to_owned())
        );
    }

    #[test]
    fn a_slack_channel_named_with_two_tokens_is_tested_once_with_the_first() {
        let slack = |channel: &str, token: &str| {
            receiver("slack", json!({"channel": channel, "bot_token": token}))
        };
        let kept: Vec<(String, String)> = once_each(vec![
            slack("C0RECEIVER", "xoxb-first"),
            slack("C0RECEIVER", "xoxb-second"),
            slack(" C0RECEIVER ", " xoxb-first "),
            slack("C0OTHER", "xoxb-second"),
        ])
        .iter()
        .map(|r| (r.target(), r.text("bot_token")))
        .collect();
        // One test per channel, as alerts are posted: one post, with the first destination's token.
        assert_eq!(
            kept,
            [("C0RECEIVER", "xoxb-first"), ("C0OTHER", "xoxb-second")]
                .map(|(channel, token)| (channel.to_owned(), token.to_owned()))
        );
    }

    #[test]
    fn the_slack_message_escapes_the_group_name() {
        let message = slack_message("Pay & <ops>");
        assert_eq!(
            message.text,
            "[Test] Struct alert delivery check for notification group \"Pay &amp; &lt;ops&gt;\"."
        );
        assert_eq!(
            message.blocks,
            json!([{"type": "section", "text": {"type": "mrkdwn", "text":
                ":white_check_mark: *[Test] Struct alert delivery check*\nNotification group \
                 *Pay &amp; &lt;ops&gt;* is wired and able to post to this channel."}}])
        );
    }

    #[test]
    fn the_test_page_is_a_marked_firing_of_a_monitor_made_for_it() {
        let group = GroupRecord {
            id: "g1".into(),
            name: "On-call".into(),
            description: None,
            destinations: Vec::new(),
            deleted_at: None,
            created_by: None,
            updated_by: None,
            created_at: DateTime::<Utc>::MIN_UTC,
            updated_at: DateTime::<Utc>::MIN_UTC,
        };
        let now = DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let page = test_page(&group, now, None);
        assert!(page.test);
        assert_eq!(page.monitor.name, "[Test] On-call");
        let id = page.firing.id.strip_prefix("test_").unwrap();
        assert!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            page.firing.fingerprint,
            &sha256_hex(page.firing.id.as_bytes())[..32]
        );
        assert_eq!(page.monitor.id.len(), "test_mon_".len() + 16);
        assert_eq!(page.firing.value, Some(1.0));
        assert_eq!(page.firing.started_at, now);
    }

    #[tokio::test]
    async fn without_senders_the_route_answers_500() {
        let case: crate::conformance::Case = serde_json::from_value(json!({
            "name": "a server built without senders",
            "route": "POST /api/notification-groups/{group_id}/test",
            "source": "written",
            "credential": "admin",
            "stored": {"notificationGroups": [{
                "id": "g1", "name": "On-call", "destinations": [],
                "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T10:00:00Z"
            }]},
            "request": {"method": "POST", "path": "/api/notification-groups/g1/test"},
            "response": {"status": 500}
        }))
        .unwrap();
        let answer = crate::conformance::answer(&case).await.unwrap();
        assert_eq!(answer.status, 500);
        assert_eq!(
            answer.json().unwrap(),
            json!({"detail": "Internal Server Error"})
        );
    }
}
