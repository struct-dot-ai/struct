//! The description of one delivery: everything a message says, read by the caller when it sends.
//!
//! A queued delivery names a monitor, one of its firings and an action. The caller (the evaluator's
//! delivery queue) reads the monitor and the firing as they are when it sends, fills a
//! [`Delivery`], and hands it to a sender. Rendering is a pure function of the description and the
//! time of the send, so the same description always renders the same message at the same moment.
//!
//! The fields follow what Struct's senders have always read when they render: the monitor, its
//! threshold (the condition in words, such as `> 500`), the values that breached or cleared, the
//! firing's times and how it closed, the action, and the address links start with.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a delivery tells its receivers about the firing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// The firing opened: the page.
    Page,
    /// The firing closed: the all-clear.
    AllClear,
    /// The firing is still open: a reminder.
    Repeat,
}

/// How urgent a monitor's alerts are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    /// The word as monitors store it: `info`, `warning` or `critical`.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
    }
}

/// How a threshold compares the value it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparator {
    Gt,
    Lt,
    Gte,
    Lte,
    Eq,
    Neq,
}

impl Comparator {
    /// The symbol messages show: `>`, `<`, `>=`, `<=`, `=` or `!=`.
    pub fn symbol(self) -> &'static str {
        match self {
            Comparator::Gt => ">",
            Comparator::Lt => "<",
            Comparator::Gte => ">=",
            Comparator::Lte => "<=",
            Comparator::Eq => "=",
            Comparator::Neq => "!=",
        }
    }
}

/// The line a monitor's value crosses: the condition in words, such as `> 500`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Threshold {
    pub comparator: Comparator,
    pub value: f64,
}

/// The monitor whose firing this is, as it is when the message is sent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    /// What the monitor is for, in its author's words.
    #[serde(default)]
    pub description: Option<String>,
    pub severity: Severity,
    /// The author's labels, sent with every alert so receivers can route on them.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The line the monitor's value crosses. None for a monitor without one (one that alerts on
    /// each new row, for example).
    #[serde(default)]
    pub threshold: Option<Threshold>,
}

/// One row of an each-new-row alert, as the check read it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewRow {
    /// The row's time, as stored.
    pub timestamp: String,
    /// The row's `service.name`.
    #[serde(default)]
    pub service: Option<String>,
    /// The row's severity text.
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub body: String,
}

/// The rows an each-new-row alert carries: how many matched, and the first of them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewRows {
    /// Every new row the check found, including those not listed.
    pub count: u64,
    #[serde(default)]
    pub rows: Vec<NewRow>,
}

/// One episode of a monitor: from the check that opened it to the one that closed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Firing {
    pub id: String,
    /// Stable for the monitor and its group: receivers group alerts by it.
    pub fingerprint: String,
    pub started_at: DateTime<Utc>,
    /// When it closed; None while it is open.
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    /// The value the check read, when it read one.
    #[serde(default)]
    pub value: Option<f64>,
    /// The group this firing is for, in a grouped monitor (`service.name = checkout`).
    #[serde(default)]
    pub group: BTreeMap<String, String>,
    /// Why it closed, as the evaluator records it: `manual` (a person resolved it),
    /// `monitor_disabled`, `monitor_deleted`, `no_data_timeout`, `data_resumed`,
    /// `checks_succeeded`, or another reason.
    #[serde(default)]
    pub resolved_reason: Option<String>,
    /// Who resolved it by hand: an email address or a name.
    #[serde(default)]
    pub resolved_by: Option<String>,
    /// Opened because the monitor's data went silent, not because a value crossed its threshold.
    #[serde(default)]
    pub no_data: bool,
    /// For a no-data alert: when the silence began (else the firing's start counts).
    #[serde(default)]
    pub no_data_since: Option<DateTime<Utc>>,
    /// Closed as expired: its group stopped reporting, which is not a recovery.
    #[serde(default)]
    pub expired: bool,
    /// For an expired firing: when its group last had data.
    #[serde(default)]
    pub missing_since: Option<DateTime<Utc>>,
    /// The monitor itself can't run: its checks fail with this error. Not a breach.
    #[serde(default)]
    pub cannot_run: Option<String>,
    /// An each-new-row alert's rows.
    #[serde(default)]
    pub new_rows: Option<NewRows>,
}

/// A model the alert is about that its provider retires, with when, and what replaces it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Deprecation {
    pub model: String,
    /// The earliest retirement date, `2026-10-23`.
    pub eol_at: String,
    /// The one provider that retires it, when only one does.
    #[serde(default)]
    pub provider: Option<String>,
    /// Every provider's date, soonest first, when several retire it: `azure 2026-10-16, openai
    /// 2026-10-23`.
    #[serde(default)]
    pub eol_by_provider: Option<String>,
    /// What to move to.
    #[serde(default)]
    pub replacement: Option<String>,
}

/// The Slack message that began a firing's thread at one receiver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackThread {
    /// The channel the receiver named when the thread began.
    pub channel: String,
    /// The channel's ID, as Slack answered it.
    pub channel_id: String,
    /// The message's timestamp, which names it.
    pub ts: String,
}

/// One message to send.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub action: Action,
    pub monitor: Monitor,
    pub firing: Firing,
    /// The firing closed before its page was delivered: the one message says the breach is over,
    /// and no separate all-clear follows.
    #[serde(default)]
    pub recovered: bool,
    /// A test message, sent to check a receiver: it links to the receivers' settings rather than
    /// to a monitor.
    #[serde(default)]
    pub test: bool,
    /// The address of the installation's web app, which links in messages start with. None: no
    /// links.
    #[serde(default)]
    pub web_url: Option<String>,
    /// The model the alert is about, when its provider retires it.
    #[serde(default)]
    pub deprecation: Option<Deprecation>,
    /// The thread this firing already began at each Slack receiver, by receiver ID: an all-clear or
    /// a reminder replies in it.
    #[serde(default)]
    pub threads: BTreeMap<String, SlackThread>,
}

/// Why a firing closed when a person closed it: a page for it is not sent.
const CLOSED_BY_A_PERSON: [&str; 3] = ["manual", "monitor_disabled", "monitor_deleted"];

impl Delivery {
    /// Why this delivery is not sent at all, if it isn't: a page or a reminder for a firing a person
    /// has closed (resolved by hand, or the monitor disabled or deleted). The all-clear still goes.
    pub fn dropped(&self) -> Option<&'static str> {
        let closed_by_a_person = self.firing.ended_at.is_some()
            && self
                .firing
                .resolved_reason
                .as_deref()
                .is_some_and(|reason| CLOSED_BY_A_PERSON.contains(&reason));
        (self.action != Action::AllClear && closed_by_a_person).then_some("closed_manually")
    }
}
