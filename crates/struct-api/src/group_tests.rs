//! What a notification group's test is sent with.
//!
//! `POST /notification-groups/{group_id}/test` sends a marked test message to every destination of
//! a group and reports what each send came to. The installation's receivers
//! ([`crate::receivers::Receivers`]) expand each destination into [`TestReceiver`]s and say what a
//! send to each came to ([`TestResult`]); by default the route works out what to send and how to
//! report it, as the hosted API does, and the sending itself is behind [`GroupTestSender`], which
//! the server gives with [`crate::App::with_group_tests`]. [`NotifyGroupTestSender`] sends with
//! `struct-notify`'s webhook and Slack senders, the ones the evaluator sends alerts with.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value};
use struct_notify::destination::BoxFuture;
use struct_notify::slack::Message;
use struct_notify::{
    Delivery, Outcome, PagerDuty, PagerDutySender, PagerDutySettings, Slack, SlackSender,
    SlackSettings, Webhook, WebhookSender, WebhookSettings,
};

use crate::store::monitoring::{Monitoring, Resolve};

/// How long one destination's send may take before it is reported as timed out: a minute, as the
/// hosted API bounds each send of a test.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);

/// Sends one test message to one destination.
#[async_trait]
pub trait GroupTestSender: Send + Sync + 'static {
    /// Send the test page `delivery` to `webhook`: its address checked, the body signed and
    /// POSTed, the answer classified.
    async fn webhook(&self, delivery: &Delivery, webhook: &Webhook) -> Outcome;

    /// Post `message` at the top of `slack`'s channel.
    async fn slack(&self, slack: &Slack, message: &Message) -> Outcome;

    /// Send the test event `delivery` to `pagerduty`.
    async fn pagerduty(&self, _delivery: &Delivery, _pagerduty: &PagerDuty) -> Outcome {
        Outcome::Permanent {
            kind: "pagerduty_not_configured".into(),
            error: "PagerDuty test delivery is not configured on this server.".into(),
        }
    }
}

/// What the group test route sends with.
#[derive(Clone)]
pub struct GroupTests {
    pub sender: Arc<dyn GroupTestSender>,
    /// The address of the installation's web app: a test page links to its notification groups
    /// (`<web_url>/settings?tab=notification-groups`). None: the page links nowhere.
    pub web_url: Option<String>,
    /// How long one destination's send may take: [`ATTEMPT_TIMEOUT`].
    pub attempt_timeout: Duration,
}

impl GroupTests {
    /// Tests sent with `sender`, linking nowhere, each send bounded by [`ATTEMPT_TIMEOUT`].
    pub fn new(sender: Arc<dyn GroupTestSender>) -> GroupTests {
        GroupTests {
            sender,
            web_url: None,
            attempt_timeout: ATTEMPT_TIMEOUT,
        }
    }
}

/// One receiver a group's test sends to: a destination, or the part of one a send reaches (one
/// number of an SMS destination).
#[derive(Debug, Clone, PartialEq)]
pub struct TestReceiver {
    /// The destination's kind (`type`), as the answer names it.
    pub kind: String,
    /// What a send to it reads: the destination's config, or the part of it this receiver is.
    pub config: Map<String, Value>,
    /// Who it is, so a receiver named twice is sent to once (its first destination); none for a
    /// receiver without an address, which is never taken for another.
    pub identity: Option<String>,
}

/// What a test to one receiver came to, as the answer reports it: `{type, target, ok, error,
/// errorCode}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    #[serde(rename = "type")]
    pub kind: String,
    /// What the answer shows of the receiver: never a secret.
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

impl TestResult {
    /// The receiver took the test.
    pub fn delivered(kind: impl Into<String>, target: String) -> TestResult {
        TestResult {
            kind: kind.into(),
            target,
            ok: true,
            error: None,
            error_code: None,
        }
    }

    /// The test did not reach the receiver: why, in words, and as a code.
    pub fn failed(
        kind: impl Into<String>,
        target: String,
        error: impl Into<String>,
        code: impl Into<String>,
    ) -> TestResult {
        TestResult {
            kind: kind.into(),
            target,
            ok: false,
            error: Some(error.into()),
            error_code: Some(code.into()),
        }
    }
}

/// Sends with `struct-notify`: a webhook as the evaluator sends an alert's (its address checked when
/// it is sent, the connection pinned to the addresses checked, the body signed), a Slack message
/// with the destination's bot token, and a PagerDuty Events API v2 test event.
#[derive(Clone, Debug)]
pub struct NotifyGroupTestSender {
    webhook: WebhookSender,
    slack: SlackSender,
    pagerduty: PagerDutySender,
}

impl NotifyGroupTestSender {
    /// The senders of `monitoring`'s installation. Webhooks may reach the networks it allows
    /// (`webhook_networks`, added to `webhook.allowed_networks`) besides public addresses, and their
    /// names are resolved by its resolver, as a save checks them.
    pub fn new(
        monitoring: &Monitoring,
        mut webhook: WebhookSettings,
        slack: SlackSettings,
    ) -> Result<NotifyGroupTestSender, String> {
        for network in &monitoring.webhook_networks {
            webhook.allowed_networks.push(
                network
                    .to_string()
                    .parse()
                    .map_err(|error| format!("the webhook network {network}: {error}"))?,
            );
        }
        let extra_roots_pem = webhook.extra_roots_pem.clone();
        let resolver = Arc::new(Resolver(Arc::clone(&monitoring.resolver)));
        Ok(NotifyGroupTestSender {
            webhook: WebhookSender::with_resolver(webhook, resolver)?,
            slack: SlackSender::new(slack)?,
            pagerduty: PagerDutySender::new(PagerDutySettings {
                extra_roots_pem,
                ..PagerDutySettings::default()
            })?,
        })
    }
}

#[async_trait]
impl GroupTestSender for NotifyGroupTestSender {
    async fn webhook(&self, delivery: &Delivery, webhook: &Webhook) -> Outcome {
        // A test page is rendered as of its firing's start, which is the moment of the test.
        self.webhook
            .send(delivery, webhook, delivery.firing.started_at)
            .await
    }

    async fn slack(&self, slack: &Slack, message: &Message) -> Outcome {
        self.slack.post(slack, message).await
    }

    async fn pagerduty(&self, delivery: &Delivery, pagerduty: &PagerDuty) -> Outcome {
        self.pagerduty
            .send(delivery, pagerduty, delivery.firing.started_at)
            .await
    }
}

/// The installation's resolver, as `struct-notify` asks for addresses.
struct Resolver(Arc<dyn Resolve>);

impl struct_notify::Resolve for Resolver {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            self.0
                .lookup(host, port)
                .await
                .map_err(std::io::Error::other)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::monitoring::Network;
    use serde_json::json;

    fn page() -> Delivery {
        serde_json::from_value(json!({
            "action": "page",
            "monitor": {"id": "test_mon_0", "name": "[Test] On-call", "severity": "info"},
            "firing": {"id": "test_0", "fingerprint": "f", "started_at": "2026-12-03T00:00:00Z"},
            "test": true,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_webhook_reaches_the_networks_the_installation_allows_and_no_others() {
        // A loopback port nothing listens on: an allowed send fails to connect, nothing more.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let webhook = Webhook {
            url: format!("https://127.0.0.1:{port}/hook"),
            secret: None,
            headers: Default::default(),
        };
        let send = |networks: &[&str]| {
            let mut monitoring = Monitoring::in_memory();
            monitoring.webhook_networks = networks
                .iter()
                .map(|text| Network::parse(text).unwrap())
                .collect();
            let sender = NotifyGroupTestSender::new(
                &monitoring,
                WebhookSettings::default(),
                SlackSettings::default(),
            )
            .unwrap();
            let webhook = webhook.clone();
            async move { sender.webhook(&page(), &webhook).await }
        };
        assert_eq!(send(&[]).await.kind(), "ssrf_unsafe_ip_literal");
        assert_eq!(send(&["10.0.0.0/8"]).await.kind(), "ssrf_unsafe_ip_literal");
        assert_eq!(
            send(&["fd00::/8", "127.0.0.0/8"]).await.kind(),
            "webhook_transport"
        );
        assert_eq!(send(&["127.0.0.1"]).await.kind(), "webhook_transport");
    }

    #[test]
    fn networks_are_written_as_they_are_read() {
        for text in ["10.0.0.0/8", "fd00::/8", "192.168.1.7/32", "::1/128"] {
            assert_eq!(Network::parse(text).unwrap().to_string(), text);
        }
        assert_eq!(
            Network::parse("192.168.1.7").unwrap().to_string(),
            "192.168.1.7/32"
        );
    }
}
