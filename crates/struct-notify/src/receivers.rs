//! Where a monitor's alerts go, behind a trait: the store implements it, and
//! [`InMemoryReceivers`] does for tests and for an installation configured in memory.
//!
//! A receiver's secret (a webhook's signing secret, a Slack bot token) comes only from here, in
//! the [`Receiver`] handed to a sender. It is never logged: [`Secret`] prints as `[redacted]`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::RwLock;

use serde::Deserialize;

use crate::destination::BoxFuture;
use crate::pagerduty::PagerDuty;
use crate::slack::Slack;
use crate::webhook::Webhook;

/// A secret value: it prints as `[redacted]` and is never serialized.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    /// The value, for the one place that sends it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Where one receiver's messages go.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Destination {
    Webhook(Webhook),
    Slack(Slack),
    #[serde(rename = "pagerduty")]
    PagerDuty(PagerDuty),
}

impl Destination {
    /// `webhook`, `slack`, or `pagerduty`.
    pub fn kind(&self) -> &'static str {
        match self {
            Destination::Webhook(_) => "webhook",
            Destination::Slack(_) => "slack",
            Destination::PagerDuty(_) => "pagerduty",
        }
    }
}

/// One receiver of a monitor's alerts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Receiver {
    /// Stable while the receiver exists: the caller keys what it records per receiver (what was
    /// sent, a Slack thread) by it.
    pub id: String,
    pub destination: Destination,
}

/// Reads the receivers of a monitor's alerts.
pub trait Receivers: Send + Sync {
    /// The receivers `monitor_id`'s alerts go to, as they are now.
    fn for_monitor<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Receiver>, String>>;
}

/// Receivers held in memory.
#[derive(Debug, Default)]
pub struct InMemoryReceivers {
    by_monitor: RwLock<BTreeMap<String, Vec<Receiver>>>,
}

impl InMemoryReceivers {
    pub fn new() -> InMemoryReceivers {
        InMemoryReceivers::default()
    }

    /// Send `monitor_id`'s alerts to `receiver` as well; a receiver with the same ID is replaced.
    pub fn attach(&self, monitor_id: &str, receiver: Receiver) {
        let mut by_monitor = self.by_monitor.write().expect("the receivers' lock");
        let receivers = by_monitor.entry(monitor_id.to_string()).or_default();
        receivers.retain(|existing| existing.id != receiver.id);
        receivers.push(receiver);
    }

    /// Stop sending `monitor_id`'s alerts to the receiver `receiver_id`.
    pub fn detach(&self, monitor_id: &str, receiver_id: &str) {
        let mut by_monitor = self.by_monitor.write().expect("the receivers' lock");
        if let Some(receivers) = by_monitor.get_mut(monitor_id) {
            receivers.retain(|existing| existing.id != receiver_id);
            if receivers.is_empty() {
                by_monitor.remove(monitor_id);
            }
        }
    }
}

impl Receivers for InMemoryReceivers {
    fn for_monitor<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Receiver>, String>> {
        let found = self
            .by_monitor
            .read()
            .map(|by_monitor| by_monitor.get(monitor_id).cloned().unwrap_or_default())
            .map_err(|_| "the receivers' lock is poisoned".to_string());
        Box::pin(async move { found })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_prints() {
        let receiver = Receiver {
            id: "pager".into(),
            destination: Destination::Slack(Slack {
                channel: "C0123456789".into(),
                token: Secret::new("xoxb-not-a-real-token"),
                signing_secret: None,
            }),
        };
        let printed = format!("{receiver:?}");
        assert!(!printed.contains("xoxb"), "{printed}");
        assert!(printed.contains("[redacted]"), "{printed}");
    }

    #[tokio::test]
    async fn in_memory_receivers_attach_replace_and_detach() {
        let receivers = InMemoryReceivers::new();
        let hook = |url: &str| Receiver {
            id: "hook".into(),
            destination: Destination::Webhook(Webhook {
                url: url.into(),
                secret: None,
                headers: BTreeMap::new(),
            }),
        };
        receivers.attach("m1", hook("https://one.example/"));
        receivers.attach("m1", hook("https://two.example/"));
        let found = receivers.for_monitor("m1").await.unwrap();
        assert_eq!(found, vec![hook("https://two.example/")]);
        assert!(receivers.for_monitor("m2").await.unwrap().is_empty());
        receivers.detach("m1", "hook");
        assert!(receivers.for_monitor("m1").await.unwrap().is_empty());
        // A monitor left without receivers leaves nothing behind.
        assert!(receivers.by_monitor.read().unwrap().is_empty());
    }
}
