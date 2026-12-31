//! The senders behind one interface, for the evaluator's delivery queue.
//!
//! The queue owns everything about when: which delivery is next, its lease, its retries and how
//! long it keeps trying. It reads the [`Delivery`] and the monitor's receivers when it sends, and
//! asks [`Notifier::deliver`] to send to them before a deadline it takes from its lease. The
//! notifier starts no send that could outlast the deadline, bounds each send, sends to at most
//! [`Limits::concurrency`] receivers at once, and answers one outcome for the delivery with one for
//! each receiver:
//!
//! - **dropped** when the delivery has nothing to say any more ([`Delivery::dropped`]);
//! - **retriable** when any receiver's send was, so the next attempt sends again (to the receivers
//!   the caller hasn't recorded as served);
//! - **permanent** when every receiver failed for good;
//! - **delivered** otherwise, including when there was no receiver.
//!
//! The evaluator's sender trait can stand on this with a thin adapter, in the evaluator, that
//! depends on this crate and not the other way round:
//!
//! ```text
//! fn send(&self, row: ClaimedDelivery, lease_until: Wall) -> BoxFuture<Result<SendOutcome, SendError>> {
//!     // The firing is gone: there is nothing to describe.
//!     let Some(delivery) = store.delivery(&row)? else { return Ok(Dropped { reason: "firing_gone" }) };
//!     // Receivers the row already reached are left out (delivery is at least once per receiver).
//!     let (receivers, skipped) = store.receivers_not_yet_served(&row)?;
//!     // Leave time after the sends to record them before the lease ends.
//!     let report = notifier.deliver(&delivery, &receivers, deadline(lease_until) - recording).await;
//!     store.record(&row, &report.sends)?; // each receiver's outcome, and a Slack thread a page began
//!     Ok(match report.outcome {
//!         Outcome::Delivered { .. } => SendOutcome::Delivered,
//!         Outcome::Permanent { .. } if skipped > 0 => SendOutcome::Delivered,
//!         Outcome::Permanent { .. } => SendOutcome::Permanent,
//!         Outcome::Dropped { reason } => SendOutcome::Dropped { reason },
//!         // The next attempt waits for the later of the queue's schedule and `retry_after`.
//!         Outcome::Retriable { kind, error, retry_after } => SendOutcome::Retry { kind, error, retry_after },
//!     })
//! }
//! ```

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::delivery::Delivery;
use crate::outcome::{Class, Outcome};
use crate::pagerduty::{PagerDutySender, PagerDutySettings};
use crate::receivers::{Destination, Receiver, Receivers};
use crate::slack::{SlackSender, SlackSettings};
use crate::webhook::{WebhookSender, WebhookSettings};

/// How a delivery's sends are bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most one receiver's send may take, its checks included. A send is only started when
    /// this much time is left before the deadline.
    pub per_send: Duration,
    /// How many receivers are sent to at once.
    pub concurrency: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            per_send: Duration::from_secs(15),
            concurrency: 10,
        }
    }
}

/// One receiver's send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub receiver_id: String,
    /// `webhook` or `slack`.
    pub kind: &'static str,
    pub outcome: Outcome,
    pub took: Duration,
}

/// What a delivery came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The delivery's outcome, for the queue.
    pub outcome: Outcome,
    /// Each receiver's, in the order the receivers were given.
    pub sends: Vec<Sent>,
}

impl Report {
    /// The report of `sends`, made elsewhere too: the delivery's outcome combined from theirs as
    /// [`Notifier::deliver`] combines its own (retriable when any is, permanent when every one
    /// failed for good, else delivered).
    pub fn of(sends: Vec<Sent>) -> Report {
        Report {
            outcome: combined(&sends),
            sends,
        }
    }
}

/// Sends deliveries to webhook, Slack, and PagerDuty receivers.
#[derive(Clone, Debug)]
pub struct Notifier {
    webhook: WebhookSender,
    slack: SlackSender,
    pagerduty: PagerDutySender,
    limits: Limits,
}

impl Notifier {
    pub fn new(webhook: WebhookSettings, slack: SlackSettings) -> Result<Notifier, String> {
        let extra_roots_pem = webhook.extra_roots_pem.clone();
        let pagerduty = PagerDutySender::new(PagerDutySettings {
            extra_roots_pem,
            ..PagerDutySettings::default()
        })?;
        Ok(Notifier {
            webhook: WebhookSender::new(webhook)?,
            slack: SlackSender::new(slack)?,
            pagerduty,
            limits: Limits::default(),
        })
    }

    pub fn from_senders(webhook: WebhookSender, slack: SlackSender, limits: Limits) -> Notifier {
        let pagerduty = PagerDutySender::new(PagerDutySettings::default())
            .expect("default PagerDuty settings are valid");
        Notifier {
            webhook,
            slack,
            pagerduty,
            limits,
        }
    }

    pub fn with_pagerduty(mut self, pagerduty: PagerDutySender) -> Notifier {
        self.pagerduty = pagerduty;
        self
    }

    /// The Slack sender, for messages of the caller's own ([`SlackSender::post_message`] and
    /// [`SlackSender::update_message`]).
    pub fn slack(&self) -> &SlackSender {
        &self.slack
    }

    /// How this notifier bounds its sends.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// One delivery's turns to send: [`Limits::concurrency`] of them, and at least one.
    pub fn permits(&self) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(self.limits.concurrency.max(1)))
    }

    /// Send `delivery` to one receiver, bounded by [`Limits::per_send`].
    pub async fn send(&self, delivery: &Delivery, receiver: &Receiver) -> Sent {
        let started = Instant::now();
        let now = Utc::now();
        let send = async {
            match &receiver.destination {
                Destination::Webhook(webhook) => self.webhook.send(delivery, webhook, now).await,
                Destination::Slack(slack) => {
                    self.slack.send(delivery, &receiver.id, slack, now).await
                }
                Destination::PagerDuty(pagerduty) => {
                    self.pagerduty.send(delivery, pagerduty, now).await
                }
            }
        };
        let outcome = match tokio::time::timeout(self.limits.per_send, send).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::retriable(
                "send_timeout",
                format!(
                    "send timed out after {}s",
                    self.limits.per_send.as_secs_f64()
                ),
            ),
        };
        let sent = Sent {
            receiver_id: receiver.id.clone(),
            kind: receiver.destination.kind(),
            outcome,
            took: started.elapsed(),
        };
        log(delivery, &sent);
        sent
    }

    /// Send `delivery` to each of `receivers`, starting no send after `deadline` less
    /// [`Limits::per_send`].
    pub async fn deliver(
        &self,
        delivery: &Delivery,
        receivers: &[Receiver],
        deadline: Instant,
    ) -> Report {
        self.deliver_with_permits(delivery, receivers, deadline, &self.permits())
            .await
    }

    /// [`Notifier::deliver`], each send taking its turn from `permits`, which the caller's own
    /// sends of the delivery share.
    pub async fn deliver_with_permits(
        &self,
        delivery: &Delivery,
        receivers: &[Receiver],
        deadline: Instant,
        permits: &Arc<Semaphore>,
    ) -> Report {
        if let Some(reason) = delivery.dropped() {
            return Report {
                outcome: Outcome::Dropped {
                    reason: reason.to_string(),
                },
                sends: Vec::new(),
            };
        }
        let notifier = Arc::new(self.clone());
        let delivery = Arc::new(delivery.clone());
        let mut running = JoinSet::new();
        for (index, receiver) in receivers.iter().cloned().enumerate() {
            let notifier = Arc::clone(&notifier);
            let delivery = Arc::clone(&delivery);
            let permits = Arc::clone(permits);
            running.spawn(async move {
                // The caller's own sends may keep a turn past their time, so one is waited for only
                // while a send could still start.
                let per_send = notifier.limits.per_send;
                let latest = deadline.checked_sub(per_send).unwrap_or(deadline);
                let turn = tokio::time::timeout_at(latest, permits.acquire_owned()).await;
                let sent = if turn.is_err() || Instant::now() + per_send > deadline {
                    let sent = Sent {
                        receiver_id: receiver.id.clone(),
                        kind: receiver.destination.kind(),
                        outcome: Outcome::retriable(
                            "deferred",
                            "deferred: too little time was left to send before the deadline",
                        ),
                        took: Duration::ZERO,
                    };
                    log(&delivery, &sent);
                    sent
                } else {
                    notifier.send(&delivery, &receiver).await
                };
                (index, sent)
            });
        }
        let mut sends: Vec<Option<Sent>> = vec![None; receivers.len()];
        while let Some(joined) = running.join_next().await {
            match joined {
                Ok((index, sent)) => sends[index] = Some(sent),
                Err(error) => tracing::error!(%error, "a send stopped without an outcome"),
            }
        }
        let sends: Vec<Sent> = sends
            .into_iter()
            .enumerate()
            .map(|(index, sent)| {
                sent.unwrap_or_else(|| Sent {
                    receiver_id: receivers[index].id.clone(),
                    kind: receivers[index].destination.kind(),
                    outcome: Outcome::retriable(
                        "send_failed",
                        "the send stopped without an outcome",
                    ),
                    took: Duration::ZERO,
                })
            })
            .collect();
        Report {
            outcome: combined(&sends),
            sends,
        }
    }

    /// [`Notifier::deliver`] to the receivers `receivers` has for the delivery's monitor. A read that
    /// fails, or isn't done by the deadline, is retriable: nothing was sent.
    pub async fn deliver_to_monitor(
        &self,
        delivery: &Delivery,
        receivers: &dyn Receivers,
        deadline: Instant,
    ) -> Report {
        let read = tokio::time::timeout_at(deadline, receivers.for_monitor(&delivery.monitor.id));
        let outcome = match read.await {
            Ok(Ok(found)) => return self.deliver(delivery, &found, deadline).await,
            Ok(Err(error)) => Outcome::retriable(
                "receivers_unavailable",
                format!("the monitor's receivers could not be read: {error}"),
            ),
            Err(_) => Outcome::retriable(
                "receivers_timeout",
                "the monitor's receivers weren't read before the deadline",
            ),
        };
        Report {
            outcome,
            sends: Vec::new(),
        }
    }
}

/// The delivery's outcome from its receivers'.
fn combined(sends: &[Sent]) -> Outcome {
    let retriable: Vec<&Sent> = sends
        .iter()
        .filter(|sent| sent.outcome.class() == Class::Retriable)
        .collect();
    if !retriable.is_empty() {
        let error = retriable
            .iter()
            .map(|sent| match &sent.outcome {
                Outcome::Retriable { error, .. } => {
                    format!("{} {}: {error}", sent.kind, sent.receiver_id)
                }
                other => format!("{} {}: {other}", sent.kind, sent.receiver_id),
            })
            .collect::<Vec<_>>()
            .join("; ");
        let retry_after = retriable
            .iter()
            .filter_map(|sent| match &sent.outcome {
                Outcome::Retriable { retry_after, .. } => *retry_after,
                _ => None,
            })
            .max();
        return Outcome::Retriable {
            kind: "retriable".into(),
            error,
            retry_after,
        };
    }
    let every_one_permanent = !sends.is_empty()
        && sends
            .iter()
            .all(|sent| sent.outcome.class() == Class::Permanent);
    if every_one_permanent {
        let error = sends
            .iter()
            .map(|sent| {
                format!(
                    "{} {}: {}",
                    sent.kind,
                    sent.receiver_id,
                    sent.outcome.kind()
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Outcome::permanent("permanent", error);
    }
    Outcome::delivered()
}

/// One line per send: the monitor, the firing, the receiver and what happened. Never an address, a
/// token or a secret.
fn log(delivery: &Delivery, sent: &Sent) {
    let took_ms = sent.took.as_millis() as u64;
    match &sent.outcome {
        Outcome::Delivered { .. } => tracing::info!(
            monitor = %delivery.monitor.id,
            firing = %delivery.firing.id,
            receiver = %sent.receiver_id,
            kind = sent.kind,
            took_ms,
            "alert delivered"
        ),
        outcome => tracing::warn!(
            monitor = %delivery.monitor.id,
            firing = %delivery.firing.id,
            receiver = %sent.receiver_id,
            kind = sent.kind,
            class = %outcome.class(),
            reason = outcome.kind(),
            took_ms,
            "alert not delivered: {outcome}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(outcome: Outcome) -> Sent {
        Sent {
            receiver_id: "r".into(),
            kind: "webhook",
            outcome,
            took: Duration::ZERO,
        }
    }

    #[test]
    fn a_delivery_is_retried_when_any_receiver_can_be() {
        let outcome = combined(&[
            sent(Outcome::delivered()),
            sent(Outcome::Retriable {
                kind: "slack_ratelimited".into(),
                error: "slow down".into(),
                retry_after: Some(Duration::from_secs(30)),
            }),
            sent(Outcome::permanent("webhook_http_404", "gone")),
        ]);
        assert_eq!(outcome.class(), Class::Retriable);
        let Outcome::Retriable { retry_after, .. } = outcome else {
            unreachable!()
        };
        assert_eq!(retry_after, Some(Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn a_send_waits_for_its_turn_only_while_it_could_still_start() {
        let delivery = serde_json::json!({
            "action": "page",
            "monitor": {"id": "m_1", "name": "Checkout errors", "severity": "critical"},
            "firing": {"id": "f_1", "fingerprint": "fp_1", "started_at": "2026-12-08T12:00:00Z"},
        });
        let delivery: Delivery = serde_json::from_value(delivery).unwrap();
        let slack = serde_json::json!({"channel": "C0ALERTS", "token": "a-token"});
        let receivers = [Receiver {
            id: "slack:C0ALERTS".into(),
            destination: Destination::Slack(serde_json::from_value(slack).unwrap()),
        }];
        let notifier = Notifier::new(WebhookSettings::default(), SlackSettings::default()).unwrap();
        // The caller's own sends keep every turn.
        let turns = Arc::new(Semaphore::new(0));
        let deadline = Instant::now() + notifier.limits().per_send + Duration::from_millis(100);
        let report = notifier.deliver_with_permits(&delivery, &receivers, deadline, &turns);
        let report = tokio::time::timeout(Duration::from_secs(5), report).await;
        let outcome = report.expect("an answer before the deadline").outcome;
        assert!(outcome.to_string().contains("deferred"), "{outcome}");
    }

    #[test]
    fn a_delivery_is_permanent_only_when_every_receiver_failed_for_good() {
        let one_failed = combined(&[
            sent(Outcome::delivered()),
            sent(Outcome::permanent("webhook_http_404", "gone")),
        ]);
        assert_eq!(one_failed.class(), Class::Delivered);
        let all_failed = combined(&[sent(Outcome::permanent("webhook_http_404", "gone"))]);
        assert_eq!(all_failed.class(), Class::Permanent);
        assert_eq!(combined(&[]).class(), Class::Delivered);
    }
}
