//! What a send came to, in the four classes the delivery queue acts on.
//!
//! | Class | The queue |
//! |---|---|
//! | Delivered | finishes the delivery |
//! | Dropped | finishes it without sending: there is nothing to say any more |
//! | Retriable | tries again later, no sooner than `retry_after` when the receiver set it |
//! | Permanent | finishes it: the receiver's configuration is wrong, and retrying won't help |
//!
//! Delivery is at least once per receiver: a retriable send may have reached its receiver (a
//! timeout after the request was written), and the next attempt sends it again.

use std::fmt;
use std::time::Duration;

use crate::delivery::SlackThread;

/// The class of an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Delivered,
    Dropped,
    Retriable,
    Permanent,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Delivered => "delivered",
            Class::Dropped => "dropped",
            Class::Retriable => "retriable",
            Class::Permanent => "permanent",
        }
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a send came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The receiver took it. A Slack message posted at the top of its channel names the thread it
    /// began, for the caller to keep: the firing's later messages reply in it.
    Delivered { thread: Option<SlackThread> },
    /// Not sent, and never will be. `reason` is a stable word, such as `closed_manually`.
    Dropped { reason: String },
    /// Not sent this time, or maybe sent (a timeout): try again. `kind` is a stable word for what
    /// failed, `error` says it for a person, and `retry_after` is how long the receiver asked to
    /// be left alone.
    Retriable {
        kind: String,
        error: String,
        retry_after: Option<Duration>,
    },
    /// Failed for good. `kind` is a stable word for what failed, `error` says it for a person.
    Permanent { kind: String, error: String },
}

impl Outcome {
    pub(crate) fn delivered() -> Outcome {
        Outcome::Delivered { thread: None }
    }

    pub(crate) fn retriable(kind: impl Into<String>, error: impl Into<String>) -> Outcome {
        Outcome::Retriable {
            kind: kind.into(),
            error: error.into(),
            retry_after: None,
        }
    }

    pub(crate) fn permanent(kind: impl Into<String>, error: impl Into<String>) -> Outcome {
        Outcome::Permanent {
            kind: kind.into(),
            error: error.into(),
        }
    }

    pub fn class(&self) -> Class {
        match self {
            Outcome::Delivered { .. } => Class::Delivered,
            Outcome::Dropped { .. } => Class::Dropped,
            Outcome::Retriable { .. } => Class::Retriable,
            Outcome::Permanent { .. } => Class::Permanent,
        }
    }

    /// The stable word for what happened: `delivered`, a drop's reason, or a failure's kind.
    pub fn kind(&self) -> &str {
        match self {
            Outcome::Delivered { .. } => "delivered",
            Outcome::Dropped { reason } => reason,
            Outcome::Retriable { kind, .. } | Outcome::Permanent { kind, .. } => kind,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Delivered { .. } => f.write_str("delivered"),
            Outcome::Dropped { reason } => write!(f, "dropped ({reason})"),
            Outcome::Retriable {
                kind,
                error,
                retry_after,
            } => {
                write!(f, "retriable ({kind}): {error}")?;
                if let Some(wait) = retry_after {
                    write!(f, "; retry after {}s", wait.as_secs())?;
                }
                Ok(())
            }
            Outcome::Permanent { kind, error } => write!(f, "permanent ({kind}): {error}"),
        }
    }
}
