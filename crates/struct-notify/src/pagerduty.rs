//! PagerDuty: alert events posted to PagerDuty Events API v2 with a routing key.
//!
//! Each PagerDuty receiver holds an Events API v2 routing key (a 32-character hexadecimal
//! integration key) and the PagerDuty service region (`us` or `eu`). The key is never logged.
//!
//! **How a firing's events relate.** Every event of one firing carries the same `dedup_key`
//! (`struct:firing:<firing_id>`):
//!
//! - A page or reminder posts `event_action: "trigger"`. PagerDuty deduplicates repeated triggers
//!   with the same `dedup_key` onto the open incident.
//! - An all-clear posts `event_action: "resolve"`, closing that incident.
//! - A test delivery or a breach that recovered before its page went out posts a low-severity
//!   (`info`) `trigger` immediately followed by a `resolve` with the same `dedup_key`, so
//!   PagerDuty records the event without leaving an open incident behind.
//!
//! **Outcomes.** A `2xx` answer (`202 Accepted`) is delivered; `429` is retriable after any
//! `Retry-After` PagerDuty gives; `3xx` and `4xx` (invalid routing key or malformed event) are
//! permanent; `5xx`, timeouts and transport errors are retriable.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::delivery::{Action, Delivery, Severity};
use crate::outcome::Outcome;
use crate::receivers::Secret;
use crate::words;

/// PagerDuty's US Events API v2 enqueue endpoint.
pub const PAGERDUTY_US_EVENTS_URL: &str = "https://events.pagerduty.com/v2/enqueue";
/// PagerDuty's EU Events API v2 enqueue endpoint.
pub const PAGERDUTY_EU_EVENTS_URL: &str = "https://events.eu.pagerduty.com/v2/enqueue";
/// How long one Events API v2 request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-request timeout for paired trigger + resolve sends (test and recovered deliveries)
/// so both HTTP calls fit cleanly within the 15s outer notifier deadline.
pub const PAIRED_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum cumulative wait across synchronous test-resolve retry backoff / Retry-After delays.
const TEST_RESOLVE_MAX_WAIT: Duration = Duration::from_secs(5);
/// The most of a PagerDuty response read into memory.
const ANSWER_BYTES: usize = 4096;
/// PagerDuty Events API v2 limits `payload.summary` to 1024 characters.
const MAX_SUMMARY_CHARS: usize = 1024;
/// PagerDuty Events API v2 limits `dedup_key` to 255 characters.
const MAX_DEDUP_KEY_CHARS: usize = 255;

/// Which PagerDuty Events API v2 region receives the event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PagerDutyRegion {
    #[default]
    Us,
    Eu,
}

impl PagerDutyRegion {
    pub fn as_str(&self) -> &'static str {
        match self {
            PagerDutyRegion::Us => "us",
            PagerDutyRegion::Eu => "eu",
        }
    }

    pub fn parse(value: &str) -> Option<PagerDutyRegion> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "us" => Some(PagerDutyRegion::Us),
            "eu" => Some(PagerDutyRegion::Eu),
            _ => None,
        }
    }
}

/// Where a PagerDuty alert goes: a routing key and its region.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PagerDuty {
    pub routing_key: Secret,
    #[serde(default)]
    pub region: PagerDutyRegion,
}

/// The installation's PagerDuty Events API v2 settings.
#[derive(Clone, Debug)]
pub struct PagerDutySettings {
    /// US Events API v2 enqueue URL: [`PAGERDUTY_US_EVENTS_URL`] by default.
    pub us_url: String,
    /// EU Events API v2 enqueue URL: [`PAGERDUTY_EU_EVENTS_URL`] by default.
    pub eu_url: String,
    /// Certificate authorities to trust besides the bundled public ones, PEM-encoded.
    pub extra_roots_pem: Vec<Vec<u8>>,
    /// How long one post may take: [`REQUEST_TIMEOUT`].
    pub request_timeout: Duration,
}

impl Default for PagerDutySettings {
    fn default() -> PagerDutySettings {
        PagerDutySettings {
            us_url: PAGERDUTY_US_EVENTS_URL.to_string(),
            eu_url: PAGERDUTY_EU_EVENTS_URL.to_string(),
            extra_roots_pem: Vec::new(),
            request_timeout: REQUEST_TIMEOUT,
        }
    }
}

/// Deterministic PagerDuty `dedup_key` for one firing or test delivery.
pub fn dedup_key(delivery: &Delivery) -> String {
    let raw = if delivery.test {
        format!("struct:test:{}", delivery.firing.id)
    } else {
        format!("struct:firing:{}", delivery.firing.id)
    };
    words::first_characters(&raw, MAX_DEDUP_KEY_CHARS).to_string()
}

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "critical",
        Severity::Warning => "warning",
        Severity::Info => "info",
    }
}

fn group_summary(group: &BTreeMap<String, String>) -> Option<String> {
    if group.is_empty() {
        return None;
    }
    let joined = group
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ");
    (!joined.is_empty()).then_some(joined)
}

fn alert_class(delivery: &Delivery) -> &'static str {
    if delivery.test {
        "test"
    } else if delivery.firing.no_data {
        "no_data"
    } else if delivery.firing.new_rows.is_some() {
        "each_new_row"
    } else {
        "monitor"
    }
}

/// Assemble a PagerDuty Events API v2 `trigger` body for `delivery`.
pub fn render_trigger(
    delivery: &Delivery,
    routing_key: &str,
    dedup: &str,
    now: DateTime<Utc>,
) -> Value {
    let monitor = &delivery.monitor;
    let firing = &delivery.firing;
    let status = words::dispatch_status(delivery);
    let recovered = words::recovered_breach(delivery);
    let group_text = group_summary(&firing.group);

    let (summary, severity) = if delivery.test {
        (
            format!("[Test] {} — Struct alert delivery check", monitor.name),
            "info",
        )
    } else if let Some(rec) = &recovered {
        (
            format!("[RECOVERED] {} — {}", monitor.name, rec.label),
            "info",
        )
    } else {
        let sev_upper = severity_name(monitor.severity).to_ascii_uppercase();
        let base = if firing.no_data && status != "resolved" {
            format!(
                "{} [no data {}]",
                monitor.name,
                words::silent_for(firing, now)
            )
        } else {
            format!("{} [{status}]", monitor.name)
        };
        let mut line = format!("[{sev_upper}] {base}");
        if let Some(group) = &group_text {
            line.push_str(&format!(" ({group})"));
        }
        (line, severity_name(monitor.severity))
    };

    let mut labels = Map::new();
    labels.insert("alertname".into(), Value::String(monitor.name.clone()));
    labels.insert("monitor_id".into(), Value::String(monitor.id.clone()));
    labels.insert("monitor_name".into(), Value::String(monitor.name.clone()));
    labels.insert(
        "severity".into(),
        Value::String(severity_name(monitor.severity).to_string()),
    );
    labels.insert("state".into(), Value::String(status.to_string()));
    for (k, v) in &monitor.labels {
        labels.insert(k.clone(), Value::String(v.clone()));
    }
    for (k, v) in &firing.group {
        labels.insert(k.clone(), Value::String(v.clone()));
    }

    let fallback_source = if monitor.name.is_empty() {
        "struct"
    } else {
        monitor.name.as_str()
    };
    let source = labels
        .get("service.name")
        .and_then(Value::as_str)
        .or_else(|| labels.get("service").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_source)
        .to_owned();
    let component = labels
        .get("service.name")
        .and_then(Value::as_str)
        .or_else(|| labels.get("service").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut custom_details = Map::new();
    custom_details.insert("monitor_id".into(), Value::String(monitor.id.clone()));
    custom_details.insert("monitor_name".into(), Value::String(monitor.name.clone()));
    custom_details.insert("firing_id".into(), Value::String(firing.id.clone()));
    custom_details.insert("state".into(), Value::String(status.to_string()));
    custom_details.insert(
        "description".into(),
        Value::String(
            monitor
                .description
                .clone()
                .unwrap_or_else(|| summary.clone()),
        ),
    );
    custom_details.insert(
        "threshold".into(),
        Value::String(words::threshold(monitor.threshold.as_ref())),
    );
    if let Some(value) = firing.value {
        custom_details.insert("value".into(), Value::String(words::number(value)));
    }
    if delivery.action == Action::Repeat && !delivery.test {
        custom_details.insert("reminder".into(), Value::Bool(true));
    }
    if let Some(rec) = &recovered {
        custom_details.insert("recovered_before_notified".into(), Value::Bool(true));
        custom_details.insert(
            "recovered_breach".into(),
            Value::String(rec.sentence.clone()),
        );
    }
    if firing.no_data {
        custom_details.insert("no_data_alert".into(), Value::String("true".into()));
    }
    if let Some(batch) = &firing.new_rows {
        custom_details.insert(
            "new_row_count".into(),
            Value::String(batch.count.to_string()),
        );
        custom_details.insert(
            "new_rows".into(),
            Value::String(words::new_row_lines(firing, 10).join("\n")),
        );
    }
    if let Some(dep) = &delivery.deprecation {
        custom_details.insert("deprecated_model".into(), Value::String(dep.model.clone()));
        custom_details.insert("retirement".into(), Value::String(words::retirement(dep)));
        if let Some(replacement) = words::replacement(dep) {
            custom_details.insert(
                "recommended_replacement".into(),
                Value::String(replacement.to_string()),
            );
        }
    }
    custom_details.insert("labels".into(), Value::Object(labels));

    let mut payload = Map::new();
    payload.insert(
        "summary".into(),
        Value::String(words::first_characters(&summary, MAX_SUMMARY_CHARS).to_string()),
    );
    payload.insert(
        "source".into(),
        Value::String(words::first_characters(&source, MAX_SUMMARY_CHARS).to_string()),
    );
    payload.insert("severity".into(), Value::String(severity.to_string()));
    payload.insert(
        "timestamp".into(),
        Value::String(words::rfc3339_seconds(firing.started_at)),
    );
    payload.insert(
        "class".into(),
        Value::String(alert_class(delivery).to_string()),
    );
    payload.insert("custom_details".into(), Value::Object(custom_details));
    if let Some(comp) = component {
        payload.insert(
            "component".into(),
            Value::String(words::first_characters(&comp, MAX_SUMMARY_CHARS).to_string()),
        );
    }
    if let Some(group) = group_text {
        payload.insert(
            "group".into(),
            Value::String(words::first_characters(&group, MAX_SUMMARY_CHARS).to_string()),
        );
    }

    let mut body = Map::new();
    body.insert("routing_key".into(), Value::String(routing_key.to_string()));
    body.insert("event_action".into(), Value::String("trigger".into()));
    body.insert("dedup_key".into(), Value::String(dedup.to_string()));
    body.insert("payload".into(), Value::Object(payload));
    body.insert("client".into(), Value::String("Struct".into()));
    if let Some(href) = words::link(delivery) {
        let text = if delivery.test {
            "View notification groups in Struct"
        } else {
            "View monitor in Struct"
        };
        body.insert("client_url".into(), Value::String(href.clone()));
        body.insert("links".into(), json!([{ "href": href, "text": text }]));
    }
    Value::Object(body)
}

/// Assemble a PagerDuty Events API v2 `resolve` body.
pub fn render_resolve(routing_key: &str, dedup: &str) -> Value {
    json!({
        "routing_key": routing_key,
        "event_action": "resolve",
        "dedup_key": dedup,
    })
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(seconds.min(3600)))
}

/// Posts alert events to PagerDuty Events API v2.
#[derive(Clone)]
pub struct PagerDutySender {
    client: reqwest::Client,
    us_url: Arc<str>,
    eu_url: Arc<str>,
    timeout: Duration,
}

impl std::fmt::Debug for PagerDutySender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagerDutySender")
            .field("us_url", &self.us_url)
            .field("eu_url", &self.eu_url)
            .finish_non_exhaustive()
    }
}

impl PagerDutySender {
    pub fn new(settings: PagerDutySettings) -> Result<PagerDutySender, String> {
        reqwest::Url::parse(&settings.us_url)
            .map_err(|error| format!("the PagerDuty US events address can't be read: {error}"))?;
        reqwest::Url::parse(&settings.eu_url)
            .map_err(|error| format!("the PagerDuty EU events address can't be read: {error}"))?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(settings.request_timeout)
            .retry(reqwest::retry::never())
            .user_agent("Struct-Monitors/1.0");
        for pem in &settings.extra_roots_pem {
            for root in reqwest::Certificate::from_pem_bundle(pem).map_err(|error| {
                format!("a PagerDuty certificate authority can't be read: {error}")
            })? {
                builder = builder.add_root_certificate(root);
            }
        }
        let client = builder
            .build()
            .map_err(|error| format!("the PagerDuty client could not be built: {error}"))?;
        Ok(PagerDutySender {
            client,
            us_url: settings.us_url.into(),
            eu_url: settings.eu_url.into(),
            timeout: settings.request_timeout,
        })
    }

    /// Deliver `delivery` to `pagerduty`, rendered as of `now`.
    pub async fn send(
        &self,
        delivery: &Delivery,
        pagerduty: &PagerDuty,
        now: DateTime<Utc>,
    ) -> Outcome {
        let key = pagerduty.routing_key.expose().trim();
        if key.is_empty() {
            return Outcome::permanent(
                "missing_routing_key",
                "the PagerDuty receiver has no routing key",
            );
        }
        let url = match pagerduty.region {
            PagerDutyRegion::Us => self.us_url.as_ref(),
            PagerDutyRegion::Eu => self.eu_url.as_ref(),
        };
        let dedup = dedup_key(delivery);
        let paired_timeout = self.timeout.min(PAIRED_REQUEST_TIMEOUT);
        if delivery.test {
            let trigger = render_trigger(delivery, key, &dedup, now);
            let resolve = render_resolve(key, &dedup);
            let first = self.post_body(url, &trigger, paired_timeout).await;
            if !matches!(first, Outcome::Delivered { .. }) {
                // If PagerDuty may have accepted the trigger before the reply timed out or
                // disconnected, attempt one bounded best-effort resolve on the same dedup_key.
                if matches!(first.kind(), "pagerduty_timeout" | "pagerduty_transport") {
                    let cleanup_timeout = paired_timeout.min(Duration::from_secs(3));
                    let _ = self.post_body(url, &resolve, cleanup_timeout).await;
                }
                return first;
            }
            let delays = [Duration::from_millis(500), Duration::from_millis(1500)];
            let mut remaining_wait = TEST_RESOLVE_MAX_WAIT;
            let mut last = self.post_body(url, &resolve, paired_timeout).await;
            for delay in delays {
                if matches!(last, Outcome::Delivered { .. }) {
                    return last;
                }
                let Outcome::Retriable { retry_after, .. } = &last else {
                    break;
                };
                if let Some(ra) = *retry_after {
                    if ra > remaining_wait {
                        return Outcome::permanent(
                            "pagerduty_test_resolve_failed",
                            format!(
                                "PagerDuty accepted the test trigger (dedup_key={dedup}), but \
                                 automatic resolve was rate-limited with Retry-After={}s \
                                 (exceeds test cleanup budget); resolve that test incident in \
                                 PagerDuty.",
                                ra.as_secs()
                            ),
                        );
                    }
                }
                let wait = retry_after.map_or(delay, |ra| delay.max(ra));
                if wait > remaining_wait {
                    break;
                }
                remaining_wait = remaining_wait.saturating_sub(wait);
                tokio::time::sleep(wait).await;
                last = self.post_body(url, &resolve, paired_timeout).await;
            }
            if matches!(last, Outcome::Delivered { .. }) {
                return last;
            }
            return Outcome::permanent(
                "pagerduty_test_resolve_failed",
                format!(
                    "PagerDuty accepted the test trigger (dedup_key={dedup}), but automatic \
                     resolve failed ({last}); resolve that test incident in PagerDuty."
                ),
            );
        }
        if delivery.recovered {
            let trigger = render_trigger(delivery, key, &dedup, now);
            let first = self.post_body(url, &trigger, paired_timeout).await;
            if !matches!(first, Outcome::Delivered { .. }) {
                return first;
            }
            let resolve = render_resolve(key, &dedup);
            return self.post_body(url, &resolve, paired_timeout).await;
        }
        match delivery.action {
            Action::AllClear => {
                let resolve = render_resolve(key, &dedup);
                self.post_body(url, &resolve, self.timeout).await
            }
            Action::Page | Action::Repeat => {
                let trigger = render_trigger(delivery, key, &dedup, now);
                self.post_body(url, &trigger, self.timeout).await
            }
        }
    }

    async fn post_body(&self, url: &str, body: &Value, timeout: Duration) -> Outcome {
        let raw = match serde_json::to_vec(body) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Outcome::permanent(
                    "pagerduty_encode",
                    format!("the PagerDuty payload could not be encoded: {error}"),
                );
            }
        };
        let response = match self
            .client
            .post(url)
            .timeout(timeout)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .body(raw)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Outcome::retriable(
                    "pagerduty_timeout",
                    format!("PagerDuty timed out after {}s", timeout.as_secs()),
                );
            }
            Err(_) => {
                return Outcome::retriable("pagerduty_transport", "PagerDuty transport error");
            }
        };
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers());
        // Drain a bounded slice of the response so connections can be reused.
        let mut response = response;
        let mut read = 0usize;
        while read < ANSWER_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => read = read.saturating_add(chunk.len()),
                _ => break,
            }
        }
        if (200..300).contains(&status) {
            return Outcome::delivered();
        }
        if status == 429 {
            return Outcome::Retriable {
                kind: "pagerduty_rate_limited".into(),
                error: "PagerDuty rate limited the alert event.".into(),
                retry_after,
            };
        }
        if (300..500).contains(&status) {
            return Outcome::permanent(
                format!("pagerduty_http_{status}"),
                format!("PagerDuty returned HTTP {status}."),
            );
        }
        Outcome::retriable(
            format!("pagerduty_http_{status}"),
            format!("PagerDuty returned HTTP {status}."),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::{Comparator, Firing, Monitor, Threshold};

    fn sample_delivery(action: Action, recovered: bool, test: bool) -> Delivery {
        let started = DateTime::parse_from_rfc3339("2026-12-08T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ended = (recovered || action == Action::AllClear)
            .then(|| started + chrono::Duration::minutes(5));
        Delivery {
            action,
            monitor: Monitor {
                id: "mon-1".into(),
                name: "Checkout errors".into(),
                description: Some("Checkout failed spans".into()),
                severity: Severity::Critical,
                labels: BTreeMap::from([("service.name".into(), "checkout".into())]),
                threshold: Some(Threshold {
                    comparator: Comparator::Gt,
                    value: 5.0,
                }),
            },
            firing: Firing {
                id: "firing-1".into(),
                fingerprint: "fp-1".into(),
                started_at: started,
                ended_at: ended,
                value: Some(30.0),
                group: BTreeMap::from([("env".into(), "prod".into())]),
                resolved_reason: None,
                resolved_by: None,
                no_data: false,
                no_data_since: None,
                expired: false,
                missing_since: None,
                cannot_run: None,
                new_rows: None,
            },
            recovered,
            test,
            web_url: Some("https://app.struct.ai".into()),
            deprecation: None,
            threads: BTreeMap::new(),
        }
    }

    #[test]
    fn renders_trigger_and_resolve_payloads() {
        let now = Utc::now();
        let d = sample_delivery(Action::Page, false, false);
        let dedup = dedup_key(&d);
        assert_eq!(dedup, "struct:firing:firing-1");
        let trigger = render_trigger(&d, "0123456789abcdef0123456789abcdef", &dedup, now);
        assert_eq!(trigger["event_action"], "trigger");
        assert_eq!(trigger["dedup_key"], "struct:firing:firing-1");
        assert_eq!(trigger["payload"]["severity"], "critical");
        assert_eq!(trigger["payload"]["source"], "checkout");
        assert_eq!(trigger["payload"]["group"], "env=prod");
        assert_eq!(
            trigger["client_url"],
            "https://app.struct.ai/monitors/mon-1"
        );

        let resolve = render_resolve("0123456789abcdef0123456789abcdef", &dedup);
        assert_eq!(
            resolve,
            json!({
                "routing_key": "0123456789abcdef0123456789abcdef",
                "event_action": "resolve",
                "dedup_key": "struct:firing:firing-1"
            })
        );
    }

    #[test]
    fn renders_recovered_and_test_triggers_as_info() {
        let now = Utc::now();
        let rec = sample_delivery(Action::Page, true, false);
        let body = render_trigger(
            &rec,
            "0123456789abcdef0123456789abcdef",
            &dedup_key(&rec),
            now,
        );
        assert_eq!(body["payload"]["severity"], "info");
        assert!(body["payload"]["summary"]
            .as_str()
            .unwrap()
            .starts_with("[RECOVERED]"));

        let test_d = sample_delivery(Action::Page, false, true);
        let test_body = render_trigger(
            &test_d,
            "0123456789abcdef0123456789abcdef",
            &dedup_key(&test_d),
            now,
        );
        assert_eq!(test_body["payload"]["severity"], "info");
        assert_eq!(test_body["dedup_key"], "struct:test:firing-1");
        assert_eq!(
            test_body["client_url"],
            "https://app.struct.ai/settings?tab=notification-groups"
        );
    }
}
