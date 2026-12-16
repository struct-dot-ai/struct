use futures::future::BoxFuture;

use crate::clock::Wall;
use crate::model::ClaimedDelivery;

/// Why the server did nothing for a row (`MonitorDeliveryRefusal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No such row in that context, or no such context.
    NotFound,
    /// The row is already delivered, exhausted or dropped.
    NotPending,
    /// The row's lease token is another one, or there is none.
    LeaseNotHeld,
    /// The token is the row's, but its lease ran out (by the database clock).
    LeaseExpired,
    /// Live, but with less than the server needs to send within it (35 s).
    LeaseTooShort,
    /// That server is stopping and takes no new send or mark: ask again at once, another answers.
    ShuttingDown,
    /// The row (or, for a mark, its firing) couldn't be read or locked within the server's budget:
    /// ask again after a short wait, while the lease allows.
    Unavailable,
}

impl Refusal {
    pub fn parse(text: &str) -> Option<Refusal> {
        Some(match text {
            "not_found" => Refusal::NotFound,
            "not_pending" => Refusal::NotPending,
            "lease_not_held" => Refusal::LeaseNotHeld,
            "lease_expired" => Refusal::LeaseExpired,
            "lease_too_short" => Refusal::LeaseTooShort,
            "shutting_down" => Refusal::ShuttingDown,
            "unavailable" => Refusal::Unavailable,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::NotFound => "not_found",
            Refusal::NotPending => "not_pending",
            Refusal::LeaseNotHeld => "lease_not_held",
            Refusal::LeaseExpired => "lease_expired",
            Refusal::LeaseTooShort => "lease_too_short",
            Refusal::ShuttingDown => "shutting_down",
            Refusal::Unavailable => "unavailable",
        }
    }
}

/// What a send of one row came to: the server's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum SendOutcome {
    /// Every receiver got it, or had it already: finished `delivered`.
    Delivered,
    /// Every receiver failed for good (AGENT-NOTIFY-5): finished `delivered` with `permanent`; the
    /// server annotated the firing and counted it.
    Permanent,
    /// Not sent and never will be: finished `dropped` with the reason (`firing_gone`,
    /// `closed_manually`, or the context's lifecycle refusal, such as `lifecycle_paused`).
    Dropped { reason: String },
    /// Not sent this time: retried on the delivery retry schedule. `error_kind` is `retriable`,
    /// `lifecycle_unavailable`, `handoffs_unavailable`, `read_timeout` or `send_timeout`; `error` (at most 500
    /// characters) is what the 24-hour mark quotes; `flagged_delayed` says the firing already carries
    /// this row's 15-minute mark (`delayedFlagged`, false when the server didn't read the firing).
    Retry {
        error_kind: String,
        error: Option<String>,
        flagged_delayed: bool,
    },
    /// Not sent this time, and a receiver asked to be left alone this long (Slack's `Retry-After`):
    /// retried on the schedule, no sooner than that. Only one installation's native senders answer
    /// it; the API server's route never does.
    RetryAfter {
        error_kind: String,
        error: Option<String>,
        retry_after_seconds: f64,
    },
    /// The server did nothing for the row, and says why.
    Refused(Refusal),
}

/// No answer to record: the server certainly never acted on the request (`NotSent`: it was never
/// reached, or turned the request away before its handler ran), or it may have (`Unknown`: a
/// timeout, a dropped connection, a 5xx, an answer that can't be read).
#[derive(Clone, Debug, PartialEq)]
pub enum SendError {
    NotSent(String),
    Unknown(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(error) => write!(f, "not sent: {error}"),
            Self::Unknown(error) => write!(f, "no answer: {error}"),
        }
    }
}

/// The two marks a row still undelivered gets on its firing (`MonitorDeliveryMark`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Annotation {
    /// 15 minutes after it was queued; once per row (the server leaves a firing that has it alone).
    Delayed,
    /// 24 hours after it was queued, asked for before the row is finished `exhausted`.
    Exhausted,
}

impl Annotation {
    pub fn as_str(self) -> &'static str {
        match self {
            Annotation::Delayed => "delayed",
            Annotation::Exhausted => "exhausted",
        }
    }
}

/// A mark to write, under the row's lease. The server words the note: the 15-minute
/// `delayed_note(<id>)`, or `not delivered in 24 hours: <error, else error_kind>`.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryNote {
    pub mark: Annotation,
    pub context_key: String,
    pub row: ClaimedDelivery,
    /// The lease the row is held under now; the request ends with it.
    pub lease_until: Wall,
    /// `exhausted`: the last attempt's error kind (required by the route).
    pub error_kind: Option<String>,
    /// `exhausted`: the last attempt's error, when it had one.
    pub error: Option<String>,
}

/// What a mark request came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Annotated {
    /// This call wrote the mark.
    Written,
    /// Not written: the firing already has this row's delayed mark, or the write failed.
    NotWritten,
    /// The server did nothing: the row isn't under this lease (see [`Refusal`]).
    Refused(Refusal),
}

/// Sends one leased row, and writes its marks.
pub trait DeliverySender: Send + Sync {
    /// Send `row` of `context_key` under the lease that ends at `lease_until`: one request, answered by
    /// then or not at all.
    fn send(
        &self,
        context_key: String,
        row: ClaimedDelivery,
        lease_until: Wall,
    ) -> BoxFuture<'_, Result<SendOutcome, SendError>>;
    fn annotate(&self, note: DeliveryNote) -> BoxFuture<'_, Result<Annotated, String>>;
}

/// Stands in where no sender is configured: nothing is sent, so every row waits, retried.
#[derive(Debug, Default)]
pub struct StubSender;

impl DeliverySender for StubSender {
    fn send(
        &self,
        _context_key: String,
        _row: ClaimedDelivery,
        _lease_until: Wall,
    ) -> BoxFuture<'_, Result<SendOutcome, SendError>> {
        Box::pin(async {
            Err(SendError::NotSent(
                "no delivery sender is configured".to_string(),
            ))
        })
    }

    fn annotate(&self, _note: DeliveryNote) -> BoxFuture<'_, Result<Annotated, String>> {
        Box::pin(async { Ok(Annotated::NotWritten) })
    }
}
