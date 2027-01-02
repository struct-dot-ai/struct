//! All-native Observation batches (format 2, `SOC2`) on `POST /v1/observations/batches`.
//!
//! Ingest holds no definitions for these batches. It checks a batch's format version and, with
//! the codec's [`parse`], its framing and limits: the header, the definition table, the trace
//! table and every record's frame, never a record's body. A batch that passes is queued byte
//! for byte as the SDK encoded it (after gzip is undone), keyed by its batch seed, with the
//! headers admission adds, on [`TOPIC`]: a partitioned queue sends a batch sent again to the same
//! partition, and a queue without partitions ignores the key; the Observation consumer reads it after the queue, looks its definitions up and
//! rebuilds OTLP. A batch is accepted or refused whole: whether a record's definition exists or
//! its values match is never ingest's question.
//!
//! Today's compact batches (`SOC1`) share the route and keep today's path, which rebuilds them
//! in ingest ([`crate::observations`]), until the SDK switches; then that path and its format
//! are deleted and `SOC1` gets [`Refusal::UnsupportedFormatVersion`] like any other version.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use struct_observation_codec::{
    format2::{is_format2, parse},
    DecodeError, Limit,
};
use tracing::{error, info, warn};

use crate::admission::Admission;
use crate::queue::RecordQueue;
use crate::state::Ingest;

/// Turns the path on: `on` accepts all-native batches, `off` or unset answers each one a
/// retryable `503` as soon as its format is known. The spec's deploy order is the Observation consumer, then ingest,
/// then the server switch, then the SDK; ingest may be deployed before the consumer, and this
/// is turned on only once the consumer reads [`TOPIC`], so no batch is acknowledged that nothing
/// will read.
pub const ENABLE_SETTING: &str = "INGEST_NATIVE_OBSERVATION_BATCHES";

/// Whether [`ENABLE_SETTING`] turns the path on: `on` or `off` in any case, around any
/// whitespace. Anything else is refused, so a typo never leaves the path in a state nobody chose.
pub fn enabled(setting: Result<String, std::env::VarError>) -> Result<bool, String> {
    match setting {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(value) if value.trim().eq_ignore_ascii_case("on") => Ok(true),
        Ok(value) if value.trim().eq_ignore_ascii_case("off") => Ok(false),
        Ok(value) => Err(format!("{ENABLE_SETTING} must be on or off, not {value:?}")),
        Err(e) => Err(format!("{ENABLE_SETTING}: {e}")),
    }
}

/// Why a batch that ingest would otherwise queue was answered with a retryable `503`. Each is
/// Struct's state, not the sender's fault: the SDK retries, and loses the batch only past its
/// retry budget. Counted ([`Waiting`]) and reported at WARN once per `Telemetry totals` tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// [`ENABLE_SETTING`] is not `on`: answered right after gunzip, before any other work.
    NotEnabled,
    /// The path is on, but the last check found [`TOPIC`] missing or not visible to ingest, or
    /// none has succeeded yet ([`watch_topic`]).
    TopicUnavailable,
    /// The batch needs the blocking pool and the state's configured number of checks
    /// ([`BLOCKING_CHECKS`] unless [`crate::state::Ingest::with_blocking_checks`] set another) are
    /// already running: overload, so the batch is sent again shortly.
    CheckBusy,
    /// The sink is the collector (the rollback path), which has no consumer to read a batch.
    NoQueue,
}

impl Wait {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotEnabled => "not_enabled",
            Self::TopicUnavailable => "topic_unavailable",
            Self::CheckBusy => "check_busy",
            Self::NoQueue => "no_queue",
        }
    }
}

impl IntoResponse for Wait {
    fn into_response(self) -> Response {
        let message = match self {
            Self::NotEnabled => "All-native Observation batches are not accepted yet; retry",
            Self::TopicUnavailable => "The Observation batch topic is not available; retry",
            Self::CheckBusy => "Too many Observation batch checks in progress; retry",
            Self::NoQueue => "Observation batches need the queue; retry",
        };
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", crate::limits::RETRY_AFTER_SECONDS)],
            [(crate::observations::ERROR_HEADER, self.reason())],
            message,
        )
            .into_response()
    }
}

/// Batches answered with each [`Wait`] since the last `Telemetry totals` tick.
#[derive(Default)]
pub struct Waiting {
    not_enabled: AtomicU64,
    topic_unavailable: AtomicU64,
    check_busy: AtomicU64,
    no_queue: AtomicU64,
}

impl Waiting {
    fn counter(&self, wait: Wait) -> &AtomicU64 {
        match wait {
            Wait::NotEnabled => &self.not_enabled,
            Wait::TopicUnavailable => &self.topic_unavailable,
            Wait::CheckBusy => &self.check_busy,
            Wait::NoQueue => &self.no_queue,
        }
    }

    /// Count `wait` and return its answer.
    pub fn answer(&self, wait: Wait) -> Response {
        self.counter(wait).fetch_add(1, Ordering::Relaxed);
        wait.into_response()
    }

    /// The counts since the last call, as (not enabled, topic unavailable, check busy, no
    /// queue).
    pub fn take(&self) -> (u64, u64, u64, u64) {
        (
            self.not_enabled.swap(0, Ordering::Relaxed),
            self.topic_unavailable.swap(0, Ordering::Relaxed),
            self.check_busy.swap(0, Ordering::Relaxed),
            self.no_queue.swap(0, Ordering::Relaxed),
        )
    }
}

/// Batches framed on the blocking pool at once per replica, unless the state is given another
/// count ([`crate::state::Ingest::with_blocking_checks`]). Each check owns one of these permits
/// until it ends, even after its sender hangs up, so cancelled requests cannot pile up checks
/// (and their batches, up to 1 MiB each) beyond this. A check takes well under a millisecond of
/// CPU, but it holds its permit while it waits for a blocking thread and a core, which on a
/// machine shared with a busy ClickHouse can take far longer; past the count a batch gets a
/// retryable `503`.
pub const BLOCKING_CHECKS: usize = 4;

/// Holds blocking checks until opened. Tests only, to observe checks still running after their
/// senders hang up; never set when deployed.
#[derive(Default)]
pub struct CheckGate {
    open: std::sync::Mutex<bool>,
    opened: std::sync::Condvar,
}

impl CheckGate {
    /// Wait until [`Self::open`], at most 10 s so a test that forgets cannot hang.
    pub fn wait(&self) {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let _open = self
            .opened
            .wait_timeout_while(open, Duration::from_secs(10), |open| !*open)
            .unwrap_or_else(|e| e.into_inner());
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn open(&self) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.opened.notify_all();
    }
}

/// How long [`watch_topic`] waits after each check before the next while the path is on. A
/// check itself waits for the broker as long as the queue's `topic_visible` allows.
pub const TOPIC_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Check once whether [`TOPIC`] exists and ingest's user may see it (describe), and record it
/// in `ready`. Seeing is not writing: a missing write permission is found by the send, which
/// fails at once (`TopicAuthorizationFailed`) and answers `503`. A
/// broker that cannot answer leaves `ready` as it was, so a short outage neither opens nor
/// closes the path (the send itself answers `503` then). Logs only when the answer changes.
pub async fn check_topic(queue: &dyn RecordQueue, ready: &AtomicBool) {
    match queue.topic_visible(TOPIC).await {
        Ok(writable) => {
            let was = ready.swap(writable, Ordering::Relaxed);
            if writable && !was {
                info!(
                    topic = TOPIC,
                    "All-native Observation batch topic is visible"
                );
            } else if !writable && was {
                error!(
                    topic = TOPIC,
                    "All-native Observation batch topic is missing or not visible; batches wait"
                );
            }
        }
        Err(e) => warn!(
            topic = TOPIC,
            error = %e,
            "Could not check the all-native Observation batch topic"
        ),
    }
}

/// While the path is on, keep `ready` current: a batch is queued only while the last
/// successful check found [`TOPIC`]. Turning the setting on before the topic exists then costs a
/// fast retryable `503` per batch, never a request permit held for the producer's 10 s delivery
/// timeout, which could crowd out OTLP requests. A removed topic is noticed by the next
/// successful check; failed checks leave readiness unchanged.
pub async fn watch_topic(queue: Arc<dyn RecordQueue>, ready: Arc<AtomicBool>) {
    let mut first = true;
    loop {
        check_topic(queue.as_ref(), &ready).await;
        if first && !ready.load(Ordering::Relaxed) {
            error!(
                topic = TOPIC,
                "All-native Observation batch topic is missing or not visible at start; batches wait"
            );
        }
        first = false;
        tokio::time::sleep(TOPIC_CHECK_INTERVAL).await;
    }
}

/// Start [`watch_topic`] when the path is on and the sink has a queue for these batches. The
/// caller aborts it when shutdown begins: a check it starts late could hold the exit.
pub fn watch<A: Admission>(state: &Ingest<A>) -> Option<tokio::task::JoinHandle<()>> {
    match state.sink.batch_queue() {
        Some(queue) if state.native_batches => Some(tokio::spawn(watch_topic(
            queue.clone(),
            state.native_topic_ready.clone(),
        ))),
        _ => None,
    }
}

/// Where accepted batches are queued. Read by the Observation consumer; the otlp topics stay
/// the collector's.
pub const TOPIC: &str = "observation-batches";
/// The largest batch checked on the async runtime; a larger one is checked on the blocking
/// pool. Ordinary batches cost about 5 µs per 1,000 records, and the codec refuses a crafted
/// header as soon as its rebuilt size passes 128 KiB, at most about 0.14 ms (`framing_cost`).
/// The pool for larger batches is a margin should the codec's costs change.
pub const INLINE_CHECK_MAX_BYTES: usize = 16 * 1024;
/// How the route's totals are labelled in `Telemetry totals` for these batches, and the queued
/// record's `x-struct-encoding` (its `x-struct-signal` is `observations`, as for a compact batch).
pub const TOTALS_ENCODING: &str = "native";

/// Which path a batch on the Observation batch route takes, by its first four bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `SOC1`: today's compact batch, rebuilt in ingest.
    Compact,
    /// `SOC2`: checked by its frames and queued for the consumer.
    Native,
    /// Anything else, including a body too short to say.
    Unsupported,
}

/// The format a batch says it is in. Only the magic is read.
pub fn format_of(batch: &[u8]) -> Format {
    if is_format2(batch) {
        Format::Native
    } else if batch.get(..4) == Some(struct_observation_codec::MAGIC.as_slice()) {
        Format::Compact
    } else {
        Format::Unsupported
    }
}

/// Why a batch was refused whole. Every refusal is permanent: the same bytes can never pass, so
/// the SDK counts the batch abandoned and does not retry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Neither format this route reads: `400`.
    UnsupportedFormatVersion,
    /// The header, a table or a record frame does not read: `400`.
    Malformed(&'static str),
    /// Over a count or size limit of the format (records, definition entries, traces, refusal
    /// counts, the rebuilt header): `400`.
    OverLimit(Limit),
    /// The batch as encoded is over the format's 1 MiB: `413`.
    TooLarge,
}

impl Refusal {
    /// The value of `x-struct-observation-error` ([`crate::observations::ERROR_HEADER`]).
    pub fn reason(&self) -> &'static str {
        match self {
            Self::UnsupportedFormatVersion => "unsupported_format_version",
            Self::Malformed(_) => "malformed_batch",
            Self::OverLimit(_) => "limit_exceeded",
            Self::TooLarge => "batch_too_large",
        }
    }
}

impl Refusal {
    /// What the codec said, for the log line: a fixed text, never anything the sender wrote.
    pub fn detail(&self) -> String {
        match self {
            Self::UnsupportedFormatVersion => "neither SOC1 nor SOC2".to_string(),
            Self::Malformed(why) => (*why).to_string(),
            Self::OverLimit(limit) => format!("{limit:?}"),
            Self::TooLarge => "over 1 MiB".to_string(),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let reason = [(crate::observations::ERROR_HEADER, self.reason())];
        match self {
            Self::UnsupportedFormatVersion => (
                StatusCode::BAD_REQUEST,
                reason,
                "Observation batch format version is not supported",
            )
                .into_response(),
            Self::Malformed(why) => (
                StatusCode::BAD_REQUEST,
                reason,
                format!("Observation batch is malformed: {why}"),
            )
                .into_response(),
            Self::OverLimit(limit) => (
                StatusCode::BAD_REQUEST,
                reason,
                format!("Observation batch exceeds a format limit: {limit:?}"),
            )
                .into_response(),
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                reason,
                "Observation batch exceeds 1 MiB before compression",
            )
                .into_response(),
        }
    }
}

/// What [`check`] found in a batch it accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    /// How many records it holds.
    pub records: usize,
    /// The 16 random bytes the SDK draws once per batch and sends unchanged on every retry: the
    /// batch's key on the queue, so a resent batch lands on the partition it landed on before.
    pub seed: [u8; 16],
}

/// Check a `SOC2` batch without definitions and return its record count and seed. Never reads
/// a record's body, never panics, and allocates only the codec's entry and frame lists.
pub fn check(batch: &[u8]) -> Result<Checked, Refusal> {
    match parse(batch) {
        Ok(parsed) => Ok(Checked {
            records: parsed.records.len(),
            seed: parsed.header.seed,
        }),
        Err(DecodeError::LimitExceeded(Limit::BatchBytes)) => Err(Refusal::TooLarge),
        Err(DecodeError::LimitExceeded(limit)) => Err(Refusal::OverLimit(limit)),
        Err(DecodeError::Malformed(why)) => Err(Refusal::Malformed(why)),
        // `parse` looks nothing up, so it never answers this; refuse rather than accept.
        Err(DecodeError::UnknownDefinitions(_)) => Err(Refusal::Malformed("unexpected lookup")),
    }
}

/// The answer to a batch the queue acknowledged: `202`, no body. The whole batch is accepted.
pub fn accepted() -> Response {
    StatusCode::ACCEPTED.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_magic_picks_the_path() {
        assert_eq!(format_of(b"SOC2rest"), Format::Native);
        assert_eq!(format_of(b"SOC1rest"), Format::Compact);
        for other in [
            &b"SOC3rest"[..],
            b"SOC0",
            b"SOC",
            b"",
            b"{\"resourceLogs\":[]}",
        ] {
            assert_eq!(format_of(other), Format::Unsupported, "{other:?}");
        }
    }

    #[test]
    fn every_refusal_is_permanent_and_named() {
        let cases = [
            (Refusal::UnsupportedFormatVersion, StatusCode::BAD_REQUEST),
            (Refusal::Malformed("truncated"), StatusCode::BAD_REQUEST),
            (Refusal::OverLimit(Limit::Records), StatusCode::BAD_REQUEST),
            (Refusal::TooLarge, StatusCode::PAYLOAD_TOO_LARGE),
        ];
        for (refusal, status) in cases {
            let response = refusal.into_response();
            assert_eq!(response.status(), status, "{refusal:?}");
            assert_eq!(
                response.headers()[crate::observations::ERROR_HEADER],
                refusal.reason()
            );
            assert!(response.headers().get("retry-after").is_none());
        }
    }

    #[test]
    fn the_path_is_off_unless_turned_on() {
        use std::env::VarError;
        assert_eq!(enabled(Err(VarError::NotPresent)), Ok(false));
        assert_eq!(enabled(Ok("off".into())), Ok(false));
        assert_eq!(enabled(Ok(" on ".into())), Ok(true));
        assert_eq!(enabled(Ok("ON".into())), Ok(true));
        assert_eq!(enabled(Ok("Off".into())), Ok(false));
        for typo in ["", "true", "1", "yes", "onn"] {
            assert!(enabled(Ok(typo.into())).is_err(), "{typo:?}");
        }
        for wait in [
            Wait::NotEnabled,
            Wait::TopicUnavailable,
            Wait::CheckBusy,
            Wait::NoQueue,
        ] {
            let response = wait.into_response();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response.headers()["retry-after"],
                crate::limits::RETRY_AFTER_SECONDS
            );
            assert_eq!(
                response.headers()[crate::observations::ERROR_HEADER],
                wait.reason()
            );
        }
    }

    #[test]
    fn an_empty_body_is_not_a_batch() {
        assert_eq!(check(b""), Err(Refusal::Malformed("not a SOC2 batch")));
    }
}
