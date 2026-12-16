//! The read protocol: what the evaluation asks its caller for, and how the caller answers.
//!
//! The evaluation is written as Python's `async` code is, with one awaitable, a read. It runs
//! on no runtime: [`crate::Evaluation`] polls it with a no-op waker. When it awaits a read, the
//! request waits in a shared slot and the poll returns pending; the evaluation hands the request to
//! its caller, and the caller's answer goes into the slot before the next poll.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use crate::errors::{Fail, Refusal};
use crate::value::{ParamValue, Row, SettingValue};

/// One ClickHouse read: what Python passes to `ClickHouseReader.query(sql, parameters, settings)`.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadRequest {
    pub sql: String,
    /// The parameters, in the order Python adds them (`p0`, `p1`, ...).
    pub parameters: Vec<(String, ParamValue)>,
    /// The settings, in Python's order: the statement's own, then the runner's (the monitor limits,
    /// `readonly` and the scope's share setting, if any), then a retry's `use_skip_indexes`.
    pub settings: Vec<(String, SettingValue)>,
}

/// A read that failed, as the caller's ClickHouse client raised it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError {
    /// `str(exc)`.
    pub message: String,
    /// `type(exc).__name__`, used when the message is empty.
    pub type_name: String,
}

/// clickhouse-connect's text for a server error, before the server's code
/// (`clickhouse_client._SERVER_ERROR`, matched at the start of the text).
const SERVER_ERROR: &str = "Received ClickHouse exception, code: ";
/// `clickhouse_client._STOPPED_AT_LIMIT_CODES`: a query ClickHouse stopped at one of its own limits:
/// rows or bytes to read (TOO_MANY_ROWS 158, TOO_MANY_BYTES 307), time (TIMEOUT_EXCEEDED 159) and
/// result size (TOO_MANY_ROWS_OR_BYTES 396).
const STOPPED_AT_LIMIT_CODES: [u64; 4] = [158, 159, 307, 396];
/// `clickhouse_client._MEMORY_LIMIT_EXCEEDED`.
const MEMORY_LIMIT_EXCEEDED: u64 = 241;
/// `clickhouse_client._QUERY_MEMORY_LIMIT`'s two texts: the query's own memory limit.
const QUERY_MEMORY_LIMIT: [&str; 2] = [
    "DB::Exception: Query memory limit exceeded",
    "DB::Exception: Memory limit (for query) exceeded",
];
/// Python's `int()` of more digits than this raises `ValueError` (`sys.get_int_max_str_digits()`).
const INT_MAX_STR_DIGITS: usize = 4300;

impl ReadError {
    /// `_SERVER_ERROR.match(str(error))`: the server code the message starts with (`int()` of its
    /// digits, any Unicode decimal digits as `\d` matches them; one past `u64` reads as `u64::MAX`,
    /// none of the codes compared here) and the byte where the match ends; None without one.
    /// Refused where Python's answer can't be told here: a character after the digits outside ASCII
    /// (whether `\b` holds there depends on Python's Unicode tables), or more digits than `int()` reads.
    fn server_error(&self) -> Result<Option<(u64, usize)>, Refusal> {
        let text = self.message.as_str();
        let Some(rest) = text.strip_prefix(SERVER_ERROR) else {
            return Ok(None);
        };
        let (mut code, mut digits, mut end) = (0u64, 0usize, SERVER_ERROR.len());
        for c in rest.chars() {
            let Some(d) = crate::pyunicode::decimal(c) else {
                break;
            };
            code = code.saturating_mul(10).saturating_add(u64::from(d));
            digits += 1;
            end += c.len_utf8();
        }
        if digits == 0 {
            return Ok(None);
        }
        // `\b`: the digits end the text, or a character that isn't a word character follows them.
        match text.get(end..).and_then(|after| after.chars().next()) {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => return Ok(None),
            Some(c) if !c.is_ascii() => {
                return Err(Refusal::unsupported(
                    "a ClickHouse error whose code is followed by a character outside ASCII",
                ))
            }
            _ => {}
        }
        if digits > INT_MAX_STR_DIGITS {
            return Err(Refusal::unsupported(
                "a ClickHouse error code of more than 4,300 digits (Python's int() raises ValueError)",
            ));
        }
        Ok(Some((code, end)))
    }

    /// `clickhouse_client.server_error_code(error)`: the ClickHouse server code the message starts
    /// with, or None. Only the leading server-error line counts.
    pub(crate) fn server_error_code(&self) -> Result<Option<u64>, Refusal> {
        Ok(self.server_error()?.map(|(code, _)| code))
    }

    /// `clickhouse_client.stopped_at_limit(error)`: whether ClickHouse stopped the query at one of
    /// the query's own limits (time, rows or bytes to read, result size, its own memory), after
    /// reading up to it. A capacity refusal is not one, nor the login's or the server's memory total.
    pub(crate) fn stopped_at_limit(&self) -> Result<bool, Refusal> {
        let Some((code, end)) = self.server_error()? else {
            return Ok(false);
        };
        if STOPPED_AT_LIMIT_CODES.contains(&code) {
            return Ok(true);
        }
        Ok(code == MEMORY_LIMIT_EXCEEDED
            && self
                .message
                .get(end..)
                .is_some_and(|after| QUERY_MEMORY_LIMIT.iter().any(|t| after.contains(t))))
    }
}

/// The caller's answer to a [`ReadRequest`].
#[derive(Clone, Debug, PartialEq)]
pub enum ReadOutcome {
    Rows(Vec<Row>),
    Failed(ReadError),
}

/// What ClickHouse said one read read: its `X-ClickHouse-Summary` response header, final when the
/// statement was sent with `wait_end_of_query` (`clickhouse_client.ReadSummary`, one query's part).
/// `elapsed_ns` is the server's own time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadSummary {
    pub read_rows: u64,
    pub read_bytes: u64,
    pub elapsed_ns: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Slot {
    pub(crate) pending: Option<ReadRequest>,
    pub(crate) answer: Option<ReadOutcome>,
    /// A query run's other asks (its encodings, its deployment), and their answers.
    pub(crate) asked: Option<crate::results::QueryAsk>,
    pub(crate) replied: Option<crate::results::QueryReply>,
    /// Every ask placed so far, reads and the others: the index the next one gets.
    pub(crate) steps: usize,
    /// What ClickHouse said each read a query run was answered read, in order: None for one it said
    /// nothing readable about, or that failed (`capture_read_summary`'s unreported).
    pub(crate) summaries: Vec<Option<ReadSummary>>,
    /// The seconds left of the document's time budget as of the last answer, when the caller keeps
    /// one (`ConditionDeadline.remaining`).
    pub(crate) time_left: Option<f64>,
}

/// The evaluation's side of the slot.
#[derive(Clone, Debug, Default)]
pub(crate) struct Io {
    pub(crate) slot: Arc<Mutex<Slot>>,
}

impl Io {
    /// Ask the caller for one read and wait for its answer.
    pub(crate) fn read(&self, request: ReadRequest) -> ReadFuture {
        ReadFuture {
            slot: Arc::clone(&self.slot),
            request: Some(request),
        }
    }

    /// Ask the caller something other than a read (a query run's encodings or deployment).
    pub(crate) fn ask(&self, ask: crate::results::QueryAsk) -> AskFuture {
        AskFuture {
            slot: Arc::clone(&self.slot),
            ask: Some(ask),
        }
    }

    /// The index the next ask gets, in the order the caller answers them.
    pub(crate) fn next_step(&self) -> usize {
        self.slot.lock().map_or(0, |slot| slot.steps)
    }

    /// How many reads have been answered so far: where a capture of their summaries starts
    /// (`capture_read_summary`).
    pub(crate) fn answered(&self) -> usize {
        self.slot.lock().map_or(0, |slot| slot.summaries.len())
    }

    /// What ClickHouse said each read answered since `from` ([`Io::answered`]) read, in order.
    pub(crate) fn summaries_since(&self, from: usize) -> Vec<Option<ReadSummary>> {
        self.slot
            .lock()
            .map(|slot| slot.summaries.get(from..).unwrap_or_default().to_vec())
            .unwrap_or_default()
    }

    /// The seconds left of the document's time budget as of the last answer, when the caller keeps
    /// one.
    pub(crate) fn time_left(&self) -> Option<f64> {
        self.slot.lock().ok().and_then(|slot| slot.time_left)
    }
}

pub(crate) struct AskFuture {
    slot: Arc<Mutex<Slot>>,
    ask: Option<crate::results::QueryAsk>,
}

impl Future for AskFuture {
    type Output = Result<crate::results::QueryReply, Fail>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Ok(mut slot) = this.slot.lock() else {
            return Poll::Ready(Err(poisoned()));
        };
        if let Some(ask) = this.ask.take() {
            slot.asked = Some(ask);
            slot.steps += 1;
            return Poll::Pending;
        }
        match slot.replied.take() {
            Some(reply) => Poll::Ready(Ok(reply)),
            None => Poll::Pending,
        }
    }
}

pub(crate) struct ReadFuture {
    slot: Arc<Mutex<Slot>>,
    request: Option<ReadRequest>,
}

fn poisoned() -> Fail {
    Fail::Refused(Refusal::invalid("the read slot was poisoned"))
}

impl Future for ReadFuture {
    type Output = Result<ReadOutcome, Fail>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Ok(mut slot) = this.slot.lock() else {
            return Poll::Ready(Err(poisoned()));
        };
        if let Some(request) = this.request.take() {
            slot.pending = Some(request);
            slot.steps += 1;
            return Poll::Pending;
        }
        match slot.answer.take() {
            Some(answer) => Poll::Ready(Ok(answer)),
            None => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(message: &str) -> ReadError {
        ReadError {
            message: message.into(),
            type_name: "RuntimeError".into(),
        }
    }

    /// `stopped_at_limit` and `server_error_code` as Python answers them for each text (probed with
    /// its ClickHouse client), or refused where this port can't tell Python's answer.
    #[test]
    fn server_codes_read_as_python_reads_them() {
        let p = SERVER_ERROR;
        let answered: [(String, bool, Option<u64>); 15] = [
            (format!("{p}396, x"), true, Some(396)),
            (format!("{p}396"), true, Some(396)),
            (format!("{p}0396,"), true, Some(396)),
            (format!("{p}{}396,", "0".repeat(4296)), true, Some(396)),
            (format!("{p}396a"), false, None),
            (format!("{p}396_"), false, None),
            (format!("{p}\u{663}\u{669}\u{666}, x"), true, Some(396)),
            (
                format!("{p}159, Code: 159. (TIMEOUT_EXCEEDED)"),
                true,
                Some(159),
            ),
            (
                format!("{p}202, Code: 202. (TOO_MANY_SIMULTANEOUS_QUERIES)"),
                false,
                Some(202),
            ),
            (
                format!("{p}241, Code: 241. DB::Exception: Query memory limit exceeded"),
                true,
                Some(241),
            ),
            (
                format!("{p}241 DB::Exception: Memory limit (for query) exceeded"),
                true,
                Some(241),
            ),
            (
                format!("{p}241, DB::Exception: Memory limit (for user) exceeded"),
                false,
                Some(241),
            ),
            (
                format!("DB::Exception: Query memory limit exceeded {p}241"),
                false,
                None,
            ),
            (format!(" {p}396"), false, None),
            (format!("{p} 396"), false, None),
        ];
        for (text, stopped, code) in answered {
            let e = read(&text);
            assert_eq!(e.stopped_at_limit(), Ok(stopped), "{text:.80}");
            assert_eq!(e.server_error_code(), Ok(code), "{text:.80}");
        }
        // Python: `\b` after the digits holds before U+0301 and fails before U+00B2; not told here.
        // More than 4,300 digits, leading zeros too: int() raises ValueError.
        for text in [
            format!("{p}396\u{301}"),
            format!("{p}396\u{b2}"),
            format!("{p}{}", "0".repeat(4301)),
        ] {
            let e = read(&text);
            assert!(
                matches!(e.stopped_at_limit(), Err(Refusal::Unsupported { .. })),
                "{text:.80}"
            );
            assert!(matches!(
                e.server_error_code(),
                Err(Refusal::Unsupported { .. })
            ));
        }
    }
}
