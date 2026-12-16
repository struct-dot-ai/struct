//! The webhook: an Alertmanager-style JSON body, signed, POSTed to the receiver's address.
//!
//! The body is the one Prometheus Alertmanager's webhook sends (version 4), with one alert, so a
//! receiver built for Alertmanager, Grafana OnCall or a Datadog event webhook takes Struct's alerts
//! as they are. Receivers check the signature over the exact bytes and parse the body, so both are
//! kept byte for byte as Struct has always sent them; the tests compare them with bodies recorded
//! from the existing sender.
//!
//! - **Body.** `{"alerts": [alert], "groupKey": <fingerprint>, "status": "firing"|"resolved",
//!   "version": "4"}`, written by [`crate::json`]. The alert's labels are the monitor's identity,
//!   severity and state, then the monitor's own labels, then the firing's group; its annotations
//!   are the summary, the description, the threshold, the value and what kind of alert it is.
//! - **Headers.** `Content-Type: application/json; charset=utf-8`, `User-Agent:
//!   Struct-Monitors/1.0`, and with a secret `X-Struct-Signature: sha256=<hex>`: HMAC-SHA256 of the
//!   body under the secret. The receiver's own headers follow and may set `Authorization` or replace
//!   the User-Agent, but never the signature, `Content-Type`, `Content-Length` or `Host`.
//! - **Where.** [`crate::destination`]'s checks run when the message is sent, and the connection is
//!   pinned to the addresses they allowed. Redirects are not followed, and no proxy is used.
//! - **Time.** The request has 10 seconds to the answer's headers. The status decides the outcome
//!   as soon as it arrives; one read of whatever of the answer's body has arrived follows, waiting
//!   at most a quarter of a second, and it can't change the outcome.
//! - **Outcome.** A 2xx is delivered. A 3xx or 4xx is permanent: the receiver is misconfigured. A
//!   5xx, a timeout or a failed connection is retriable. A refused address is permanent.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ring::hmac;
use serde::Deserialize;

use crate::delivery::Delivery;
use crate::destination::{self, Network, Resolve, SystemResolver};
use crate::json::Json;
use crate::outcome::Outcome;
use crate::receivers::Secret;
use crate::words;

/// The Alertmanager webhook version the body follows.
const VERSION: &str = "4";
/// `endsAt` of an alert still firing: the zero time, as Alertmanager writes it.
const STILL_FIRING_ENDS_AT: &str = "0001-01-01T00:00:00Z";
/// How long one request may take, from connecting to the end of the answer's headers.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the one read of an answer's body may wait, once the status has decided the outcome.
const ANSWER_READ: Duration = Duration::from_millis(250);
/// Reserved HTTP headers a receiver's own headers can't set or replace (lowercase -> canonical).
/// Rejected with HTTP 422 on save and still stripped defensively at dispatch time.
pub const RESERVED_HEADERS: [(&str, &str); 4] = [
    ("content-length", "Content-Length"),
    ("content-type", "Content-Type"),
    ("host", "Host"),
    ("x-struct-signature", "X-Struct-Signature"),
];
pub const SIGNATURE_HEADER: &str = "X-Struct-Signature";
pub const USER_AGENT: &str = "Struct-Monitors/1.0";
pub const CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// Where a webhook goes: an `https://` address, an optional secret that signs each body, and
/// headers of the receiver's own.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct Webhook {
    pub url: String,
    #[serde(default)]
    pub secret: Option<Secret>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl std::fmt::Debug for Webhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|name| (name.as_str(), "[redacted]"))
            .collect();
        f.debug_struct("Webhook")
            .field("url", &self.url)
            .field("secret", &self.secret)
            .field("headers", &redacted)
            .finish()
    }
}

/// The installation's webhook settings.
#[derive(Clone, Debug)]
pub struct WebhookSettings {
    /// Networks webhooks may reach although they are not public, for receivers inside the
    /// installation's network. Empty: public addresses only.
    pub allowed_networks: Vec<Network>,
    /// Certificate authorities to trust besides the bundled public ones, PEM-encoded, for receivers
    /// whose certificate a private authority signed.
    pub extra_roots_pem: Vec<Vec<u8>>,
    /// Labels every alert of this installation carries, as Prometheus' external labels: under the
    /// monitor's identity, its own labels and its group, which replace them.
    pub external_labels: BTreeMap<String, String>,
    /// How long one request may take: [`REQUEST_TIMEOUT`].
    pub request_timeout: Duration,
}

impl Default for WebhookSettings {
    fn default() -> WebhookSettings {
        WebhookSettings {
            allowed_networks: Vec::new(),
            extra_roots_pem: Vec::new(),
            external_labels: BTreeMap::new(),
            request_timeout: REQUEST_TIMEOUT,
        }
    }
}

/// A webhook request, rendered: the body, and the headers Struct sets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub body: Vec<u8>,
    /// In the order they are sent, each name once.
    pub headers: Vec<(String, String)>,
}

/// The webhook's labels: routing keys for the receiver.
fn labels(delivery: &Delivery, external: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let monitor = &delivery.monitor;
    let mut out = external.clone();
    for (key, value) in [
        ("alertname", monitor.name.as_str()),
        ("monitor_id", monitor.id.as_str()),
        ("monitor_name", monitor.name.as_str()),
        ("severity", monitor.severity.as_str()),
        ("state", words::dispatch_status(delivery)),
    ] {
        out.insert(key.to_string(), value.to_string());
    }
    for (key, value) in monitor.labels.iter().chain(&delivery.firing.group) {
        out.insert(key.clone(), value.clone());
    }
    out
}

/// The webhook's annotations: what a person reads.
fn annotations(delivery: &Delivery, now: DateTime<Utc>) -> BTreeMap<String, String> {
    let monitor = &delivery.monitor;
    let firing = &delivery.firing;
    let status = words::dispatch_status(delivery);
    let no_data_timeout = words::no_data_timeout(firing);
    let cannot_run = words::cannot_run_text(delivery);
    let recovered = words::recovered_breach(delivery);
    let summary = if let Some(recovered) = &recovered {
        format!("{} [{}]", monitor.name, recovered.label)
    } else if let Some(health) = words::cannot_run_status(delivery) {
        let label = if health == "can't run" {
            "cannot run"
        } else {
            health
        };
        format!("{} [{label}]", monitor.name)
    } else if firing.expired {
        format!("{} [stopped reporting]", monitor.name)
    } else if firing.no_data && status != "resolved" {
        format!(
            "{} [no data {}]",
            monitor.name,
            words::silent_for(firing, now)
        )
    } else if no_data_timeout {
        format!("{} [data resumed]", monitor.name)
    } else {
        format!("{} [{status}]", monitor.name)
    };
    let description = monitor
        .description
        .clone()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| summary.clone());
    let mut out = BTreeMap::new();
    out.insert(
        "threshold".into(),
        words::threshold(monitor.threshold.as_ref()),
    );
    if let Some(recovered) = &recovered {
        out.insert("recovered_before_notified".into(), "true".into());
        out.insert("recovered_breach".into(), recovered.sentence.clone());
    }
    if let Some(value) = firing.value {
        out.insert("value".into(), words::number(value));
    }
    if firing.no_data {
        out.insert("no_data_alert".into(), "true".into());
    }
    if no_data_timeout {
        out.insert("resolved_reason".into(), "no_data_timeout".into());
    }
    if firing.expired {
        out.insert("resolved_reason".into(), "expired".into());
        out.insert(
            "stopped_reporting".into(),
            words::stopped_reporting(firing, now),
        );
    }
    out.insert("summary".into(), summary);
    out.insert("description".into(), description);
    if let Some(text) = cannot_run {
        out.insert("unhealthy".into(), "true".into());
        out.insert("unhealthy_reason".into(), text.clone());
        out.insert("description".into(), text);
    }
    if let Some(new_rows) = &firing.new_rows {
        out.insert("new_row_count".into(), new_rows.count.to_string());
        out.insert(
            "new_rows".into(),
            words::new_row_lines(firing, 10).join("\n"),
        );
    }
    if let Some(deprecation) = &delivery.deprecation {
        out.insert("deprecated_model".into(), deprecation.model.clone());
        out.insert("retirement".into(), words::retirement(deprecation));
        if let Some(replacement) = words::replacement(deprecation) {
            out.insert("recommended_replacement".into(), replacement.to_string());
        }
    }
    out
}

fn object(map: BTreeMap<String, String>) -> Json {
    Json::Object(
        map.into_iter()
            .map(|(key, value)| (key, Json::Text(value)))
            .collect(),
    )
}

/// The body, as the receiver gets it and as the signature covers it.
pub fn body(
    delivery: &Delivery,
    external_labels: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Vec<u8> {
    let status = words::dispatch_status(delivery);
    let firing = &delivery.firing;
    let ends_at = if status == "resolved" {
        words::rfc3339_seconds(firing.ended_at.unwrap_or(firing.started_at))
    } else {
        STILL_FIRING_ENDS_AT.to_string()
    };
    let alert = BTreeMap::from([
        (
            "annotations".to_string(),
            object(annotations(delivery, now)),
        ),
        ("endsAt".to_string(), Json::text(ends_at)),
        ("fingerprint".to_string(), Json::text(&firing.fingerprint)),
        (
            "generatorURL".to_string(),
            Json::text(words::link(delivery).unwrap_or_default()),
        ),
        (
            "labels".to_string(),
            object(labels(delivery, external_labels)),
        ),
        (
            "startsAt".to_string(),
            Json::text(words::rfc3339_seconds(firing.started_at)),
        ),
        ("status".to_string(), Json::text(status)),
    ]);
    Json::Object(BTreeMap::from([
        ("alerts".to_string(), Json::Array(vec![Json::Object(alert)])),
        ("groupKey".to_string(), Json::text(&firing.fingerprint)),
        ("status".to_string(), Json::text(status)),
        ("version".to_string(), Json::text(VERSION)),
    ]))
    .to_bytes()
}

/// `sha256=<hex>`: HMAC-SHA256 of `body` under `secret`.
pub fn signature(secret: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, body);
    let hex: String = tag
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256={hex}")
}

/// The request for `webhook`: its body and the headers Struct sets.
pub fn render(
    delivery: &Delivery,
    webhook: &Webhook,
    external_labels: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Rendered {
    let body = body(delivery, external_labels, now);
    let mut headers = vec![
        ("Content-Type".to_string(), CONTENT_TYPE.to_string()),
        ("User-Agent".to_string(), USER_AGENT.to_string()),
    ];
    if let Some(secret) = webhook.secret.as_ref().filter(|secret| !secret.is_empty()) {
        headers.push((
            SIGNATURE_HEADER.to_string(),
            signature(secret.expose(), &body),
        ));
    }
    for (name, value) in &webhook.headers {
        if RESERVED_HEADERS
            .iter()
            .any(|(lower, _)| name.eq_ignore_ascii_case(lower))
        {
            continue;
        }
        // Header names compare without case: the receiver's header takes the place of Struct's,
        // with the receiver's spelling.
        match headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            Some(entry) => *entry = (name.clone(), value.clone()),
            None => headers.push((name.clone(), value.clone())),
        }
    }
    Rendered { body, headers }
}

/// Sends webhooks.
#[derive(Clone)]
pub struct WebhookSender {
    settings: Arc<WebhookSettings>,
    roots: Arc<Vec<reqwest::Certificate>>,
    resolver: Arc<dyn Resolve>,
}

impl std::fmt::Debug for WebhookSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookSender")
            .field("allowed_networks", &self.settings.allowed_networks)
            .finish_non_exhaustive()
    }
}

impl WebhookSender {
    /// A sender with the operating system's resolver.
    pub fn new(settings: WebhookSettings) -> Result<WebhookSender, String> {
        WebhookSender::with_resolver(settings, Arc::new(SystemResolver))
    }

    /// A sender that resolves names with `resolver`.
    pub fn with_resolver(
        settings: WebhookSettings,
        resolver: Arc<dyn Resolve>,
    ) -> Result<WebhookSender, String> {
        let mut roots = Vec::new();
        for pem in &settings.extra_roots_pem {
            let found = reqwest::Certificate::from_pem_bundle(pem).map_err(|error| {
                format!("a webhook certificate authority can't be read: {error}")
            })?;
            roots.extend(found);
        }
        Ok(WebhookSender {
            settings: Arc::new(settings),
            roots: Arc::new(roots),
            resolver,
        })
    }

    /// Send `delivery` to `webhook`, rendered as of `now`: the address checked, the body signed and
    /// POSTed, the answer classified.
    pub async fn send(
        &self,
        delivery: &Delivery,
        webhook: &Webhook,
        now: DateTime<Utc>,
    ) -> Outcome {
        let url = webhook.url.trim();
        if url.is_empty() {
            return Outcome::permanent("missing_url", "the webhook has no address");
        }
        let checked =
            match destination::check(url, &self.settings.allowed_networks, self.resolver.as_ref())
                .await
            {
                Ok(checked) => checked,
                Err(refused) => {
                    return Outcome::permanent(
                        format!("ssrf_{}", refused.reason),
                        format!(
                            "webhook URL failed the destination check: {}",
                            refused.message
                        ),
                    )
                }
            };
        let rendered = render(delivery, webhook, &self.settings.external_labels, now);
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &rendered.headers {
            let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                // UTF-8 as written, as the reference sends it; control characters are refused.
                reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
            ) else {
                return Outcome::permanent(
                    "webhook_invalid_header",
                    format!("the webhook's header {name:?} can't be sent"),
                );
            };
            headers.append(name, value);
        }
        let client = match self.client(&checked) {
            Ok(client) => client,
            Err(error) => return Outcome::retriable("webhook_transport", error),
        };
        let answer = client
            .post(checked.url.clone())
            .headers(headers)
            .body(rendered.body)
            .send()
            .await;
        let mut response = match answer {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Outcome::retriable(
                    "webhook_timeout",
                    format!(
                        "webhook timed out after {}s",
                        self.settings.request_timeout.as_secs_f64()
                    ),
                )
            }
            Err(error) => {
                return Outcome::retriable(
                    "webhook_transport",
                    format!("webhook transport error: {}", describe(&error)),
                )
            }
        };
        let status = response.status().as_u16();
        // The status decides. One read of what has arrived of the body follows, so a receiver's
        // short answer is taken before the connection closes; it waits briefly, reads one piece
        // at most, and whatever it meets doesn't change the outcome.
        let _ = tokio::time::timeout(ANSWER_READ, response.chunk()).await;
        match status {
            200..=299 => Outcome::delivered(),
            300..=499 => Outcome::permanent(
                format!("webhook_http_{status}"),
                format!("webhook returned HTTP {status}"),
            ),
            _ => Outcome::retriable(
                format!("webhook_http_{status}"),
                format!("webhook returned HTTP {status}"),
            ),
        }
    }

    /// A client for one send, pinned to the checked addresses.
    fn client(&self, checked: &destination::Checked) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_title_case_headers()
            .timeout(self.settings.request_timeout)
            // One attempt per send: the queue retries, so it can count what it retried.
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0);
        if let Some(domain) = &checked.domain {
            let port = checked.url.port_or_known_default().unwrap_or(443);
            let addresses: Vec<SocketAddr> = checked
                .addresses
                .iter()
                .map(|address| SocketAddr::new(*address, port))
                .collect();
            builder = builder.resolve_to_addrs(domain, &addresses);
        }
        for root in self.roots.iter() {
            builder = builder.add_root_certificate(root.clone());
        }
        builder
            .build()
            .map_err(|error| format!("the webhook client could not be built: {error}"))
    }
}

/// A transport error and its causes, without the address: a webhook's path or query can carry a
/// credential.
pub(crate) fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    if let Some(url) = error.url() {
        text = text.replace(&format!(" for url ({url})"), "");
        text = text.replace(url.as_str(), "<address>");
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
