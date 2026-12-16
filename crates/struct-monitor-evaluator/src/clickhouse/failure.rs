//! A failed read: its text, as the Python reader raises it, and its class.
//!
//! Stored error text decides retries, capacity holds and who hears about an episode, and both
//! evaluators write it to the same rows. So a failure ClickHouse answered reads exactly as
//! clickhouse-connect words it (`build_http_error`: `Received ClickHouse exception, code: N, server
//! response: <the body, stripped> (for url <url>)`), and Struct QL's
//! `query_error` normalises it as Python's `_query_error` does. A failure with no answer (a refused or
//! reset connection, a timeout, DNS, TLS) can't read as aiohttp's would, so it keeps Python's prefix,
//! `Network Error: `, and Python's matchers class it as they class Python's. Each failure also carries
//! its [`FailureClass`], computed here with ports of those matchers (verified against them in
//! `tests/data/clickhouse/error_classes.json`), so callers decide on the class, never on wording.

use struct_monitors::words::Words;
use struct_ql::compile::runner::query_error;
use struct_ql::pyfmt::is_space;
use struct_ql::ReadError;

/// `clients.clickhouse_admission.QUERY_CAPACITY_BUSY`.
pub const QUERY_CAPACITY_BUSY: &str =
    "Struct's ClickHouse queries in this process are at their limit";
/// `services.conditions.errors.ENCODINGS_UNAVAILABLE`.
pub const ENCODINGS_UNAVAILABLE: &str = "Observation encodings unavailable: ";
/// The prefixes the evaluator puts before a query's error (`monitor_check_retry._ERROR_PREFIXES`).
const ERROR_PREFIXES: [&str; 3] = [
    "The condition's query timed out: ",
    "The condition check failed: ",
    "a query failed: ",
];
const SERVER_ERROR: &str = "Received ClickHouse exception, code: ";
const TIME_BUDGET: &str = "the condition used its whole ";

/// What a failed read means to the check that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    /// ClickHouse, or this process's admission, refused it for capacity (`is_capacity_refusal`): the
    /// check is held and asks again (AGENT-MONITOR-70); nothing is recorded.
    CapacityRefusal,
    /// A retry can outlast it (`is_retryable_query_error`): a timeout, the network, the check's time
    /// budget. A check whose cadence allows retries once, a minute later.
    Transient,
    /// ClickHouse 25.8's skip-index bug (`_skip_index_bug`): Struct QL itself reads once more without
    /// skip indexes; only that read's failure, if any, counts.
    SkipIndexRetry,
    /// Anything else: the check records `evaluation_error` at once.
    Other,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::CapacityRefusal => "capacity_refusal",
            FailureClass::Transient => "transient",
            FailureClass::SkipIndexRetry => "skip_index_retry",
            FailureClass::Other => "other",
        }
    }
}

/// A read that failed, with what the check needs to decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadFailure {
    /// As the Python reader raises it (`str(exc)`, `type(exc).__name__`): what Struct QL takes.
    pub error: ReadError,
    pub class: FailureClass,
    /// `stopped_at_limit`: ClickHouse stopped the query at one of its own limits after reading up to it.
    pub stopped_at_limit: bool,
    /// Whether the read reached ClickHouse (a refusal before sending, such as admission, never did).
    pub sent: bool,
}

impl ReadFailure {
    pub fn new(message: String, type_name: &str, sent: bool) -> ReadFailure {
        let class = classify(&message);
        let stopped_at_limit = stopped_at_limit(&message);
        ReadFailure {
            error: ReadError {
                message,
                type_name: type_name.to_string(),
            },
            class,
            stopped_at_limit,
            sent,
        }
    }

    /// The text a check stores for it: Struct QL's (`_query_error`'s) `a query failed: ...`.
    pub fn stored_text(&self) -> String {
        query_error(&self.error)
    }
}

/// clickhouse-connect's text for an answer that wasn't a success (`build_http_error`, with
/// `show_clickhouse_errors` on, as the server runs it): `url` is the client's `scheme://host:port`.
/// The whole body: 1.7.2's `format_error` reads `max_error_size`'s value, which stays unset at its
/// default (1024), so it never cuts (the recorded 1,900-character syntax error shows it); `_query_error`
/// keeps the first 1000 characters later.
pub fn server_error_text(
    status: u16,
    exception_code: Option<&str>,
    body: &[u8],
    url: &str,
) -> String {
    let full = decode_backslashreplace(body);
    let body = python_strip(&full);
    let mut text = match exception_code.filter(|code| !code.is_empty()) {
        Some(code) => format!("Received ClickHouse exception, code: {code}"),
        None => format!("HTTP driver received HTTP status {status}"),
    };
    if !body.is_empty() {
        text.push_str(", server response: ");
        text.push_str(body);
    }
    text.push_str(&format!(" (for url {url})"));
    text
}

/// `bytes.decode(errors="backslashreplace")`: each byte of an invalid UTF-8 sequence as `\xNN`.
pub fn decode_backslashreplace(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                return out;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                let bad = error
                    .error_len()
                    .unwrap_or(after.len())
                    .max(1)
                    .min(after.len());
                for byte in &after[..bad] {
                    out.push_str(&format!("\\x{byte:02x}"));
                }
                rest = &after[bad..];
            }
        }
    }
}

/// `str.strip()`: Python's whitespace off both ends.
fn python_strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// The text for a failure without an answer, as aiohttp's would start: `Network Error: <what>`.
pub fn network_error_text(what: &str) -> String {
    format!("Network Error: {what}")
}

/// aiohttp's `ConnectionTimeoutError` (`Connection timeout to host {req.url}`) as clickhouse-connect raises
/// it: no connection within the connect deadline, from the pool or newly made. `url` is the request's URL
/// as aiohttp names it ([`super::request::python_url`]).
pub fn connection_timeout_text(url: &str) -> String {
    network_error_text(&format!("Connection timeout to host {url}"))
}

/// aiohttp's `SocketTimeoutError` as clickhouse-connect raises it: nothing read for the client's 60 s
/// (`send_receive_timeout`, aiohttp's `sock_read`) once the request was sent.
pub const READ_TIMEOUT_TEXT: &str = "Network Error: Timeout on reading data from socket";

/// `QueryCapacityBusy`'s text: the read waited past its workload's limit for a place; never sent.
pub fn capacity_busy_text(words: Words, context_key: &str, waited_seconds: f64) -> String {
    let display_key = if context_key.is_empty() {
        "-"
    } else {
        context_key
    };
    format!(
        "{QUERY_CAPACITY_BUSY} (monitor workload{}); waited {waited_seconds:.1} s; try again",
        words.aside(display_key)
    )
}

/// The class of a failed read, from its text as the Python reader raises it.
pub fn classify(message: &str) -> FailureClass {
    if skip_index_bug(message) {
        return FailureClass::SkipIndexRetry;
    }
    let stored = query_error(&ReadError {
        message: message.to_string(),
        type_name: String::new(),
    });
    if is_capacity_refusal(&stored) {
        FailureClass::CapacityRefusal
    } else if is_retryable_query_error(&stored) {
        FailureClass::Transient
    } else {
        FailureClass::Other
    }
}

/// `runner._skip_index_bug`, on the read's own text.
pub fn skip_index_bug(message: &str) -> bool {
    message.contains("NOT_FOUND_COLUMN_IN_BLOCK") && message.contains("arrayElement(")
}

/// `monitor_check_retry.query_error_text`: the text without the evaluator's prefixes.
pub fn query_error_text(error: &str) -> &str {
    let mut text = error;
    loop {
        match ERROR_PREFIXES
            .iter()
            .find(|prefix| text.starts_with(*prefix))
        {
            Some(prefix) => text = &text[prefix.len()..],
            None => return text,
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `_SERVER_ERROR.match(text)`: `Received ClickHouse exception, code: (\d+)\b` at the start, and where it ends.
fn server_code(text: &str) -> Option<(u64, usize)> {
    let rest = text.strip_prefix(SERVER_ERROR)?;
    let digits = rest
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(at, c)| at + c.len_utf8())?;
    if rest[digits..].chars().next().is_some_and(is_word) {
        return None;
    }
    let code = rest[..digits].parse().ok()?;
    Some((code, SERVER_ERROR.len() + digits))
}

/// `clickhouse_client.refused_for_capacity`.
pub fn refused_for_capacity(text: &str) -> bool {
    if text.starts_with(QUERY_CAPACITY_BUSY) {
        return true;
    }
    match server_code(text) {
        Some((202 | 745, _)) => true,
        Some((241, end)) => {
            let after = &text[end..];
            after.contains("DB::Exception: User memory limit exceeded")
                || after.contains("DB::Exception: Memory limit (for user) exceeded")
        }
        _ => false,
    }
}

/// `clickhouse_client.stopped_at_limit`, on the read's own text.
pub fn stopped_at_limit(message: &str) -> bool {
    match server_code(message) {
        Some((158 | 159 | 307 | 396, _)) => true,
        Some((241, end)) => {
            let after = &message[end..];
            after.contains("DB::Exception: Query memory limit exceeded")
                || after.contains("DB::Exception: Memory limit (for query) exceeded")
        }
        _ => false,
    }
}

/// `monitor_check_retry.is_capacity_refusal`, on a stored error.
pub fn is_capacity_refusal(error: &str) -> bool {
    !error.is_empty() && refused_for_capacity(query_error_text(error))
}

/// `monitor_check_retry.is_retryable_query_error`, on a stored error.
pub fn is_retryable_query_error(error: &str) -> bool {
    if error.is_empty() {
        return false;
    }
    let text = query_error_text(error);
    if let Some((code, _)) = server_code(text) {
        return code == 159;
    }
    network_error(text) || text.starts_with(TIME_BUDGET) || text.starts_with(ENCODINGS_UNAVAILABLE)
}

/// `_NETWORK_ERROR.match(text)`: `Network Error\b` or `HTTP driver received HTTP status 50[234]\b`.
fn network_error(text: &str) -> bool {
    let bounded = |rest: &str| !rest.chars().next().is_some_and(is_word);
    if let Some(rest) = text.strip_prefix("Network Error") {
        return bounded(rest);
    }
    if let Some(rest) = text.strip_prefix("HTTP driver received HTTP status 50") {
        let mut chars = rest.chars();
        return matches!(chars.next(), Some('2' | '3' | '4')) && bounded(chars.as_str());
    }
    false
}

/// Whose fix a can't-check error is (`monitor_cant_check.cant_check_cause`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CantCheckCause {
    /// Struct's: nobody in the context is told.
    Struct,
    /// The monitor's author's: the time budget, or too many groups.
    Author,
}

/// `cant_check_cause`, on a stored error.
pub fn cant_check_cause(error: &str) -> CantCheckCause {
    let text = query_error_text(error);
    if time_budget_text(text) || group_limit_text(text) {
        CantCheckCause::Author
    } else {
        CantCheckCause::Struct
    }
}

/// `the condition used its whole [\d.]+ s time budget`, at the start.
fn time_budget_text(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(TIME_BUDGET) else {
        return false;
    };
    let number = rest
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit() || *c == '.')
        .last()
        .map(|(at, c)| at + c.len_utf8())
        .unwrap_or(0);
    number > 0 && rest[number..].starts_with(" s time budget")
}

/// `the condition returned \d+ groups, over the \d+-group limit`, at the start.
fn group_limit_text(text: &str) -> bool {
    fn digits(text: &str) -> Option<&str> {
        let end = text
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_digit())
            .last()
            .map(|(at, c)| at + c.len_utf8())?;
        Some(&text[end..])
    }
    text.strip_prefix("the condition returned ")
        .and_then(digits)
        .and_then(|rest| rest.strip_prefix(" groups, over the "))
        .and_then(digits)
        .is_some_and(|rest| rest.starts_with("-group limit"))
}
