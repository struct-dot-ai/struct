//! Struct's alert senders: a signed webhook and Slack.
//!
//! When a monitor's firing needs a message, the evaluator's delivery queue reads what the message
//! is about into a [`Delivery`]: the monitor, its threshold, the values that breached or cleared,
//! the firing's times and how it closed, the action (page, all-clear or reminder) and the address
//! links start with. Rendering is pure: [`webhook::render`] and [`slack::render`] turn a delivery
//! and the time of the send into the message. Sending is separate and small: [`WebhookSender`] and
//! [`SlackSender`] send one message to one receiver and classify the answer into the four
//! [`Outcome`] classes the queue acts on, and [`Notifier`] sends one delivery to each of a
//! monitor's receivers before a deadline.
//!
//! The queue, its leases and its retries belong to the caller; this crate knows nothing about a
//! database. Receivers come in through the [`Receivers`] trait, with [`InMemoryReceivers`] for
//! tests and small installations.

pub mod delivery;
pub mod destination;
mod json;
pub mod notifier;
pub mod outbound;
pub mod outcome;
pub mod pagerduty;
pub mod receivers;
pub mod slack;
pub mod slack_signature;
pub mod webhook;
mod words;

pub use delivery::{
    Action, Comparator, Delivery, Deprecation, Firing, Monitor, NewRow, NewRows, Severity,
    SlackThread, Threshold,
};
pub use destination::{Network, Refused, Resolve, SystemResolver};
pub use notifier::{Limits, Notifier, Report, Sent};
pub use outcome::{Class, Outcome};
pub use pagerduty::{PagerDuty, PagerDutyRegion, PagerDutySender, PagerDutySettings};
pub use receivers::{Destination, InMemoryReceivers, Receiver, Receivers, Secret};
pub use slack::{Post, Slack, SlackSender, SlackSettings, Update};
pub use webhook::{Webhook, WebhookSender, WebhookSettings};
