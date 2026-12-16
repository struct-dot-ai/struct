//! Retry a transient ClickHouse failure once per scheduled check. Hold capacity refusals without
//! counting a failed check. Use [`ReadErrorClass`] for failed reads and inspect the message for
//! errors raised outside a read.

use struct_ql::Timestamp;

use crate::reader::ReadErrorClass;

/// How long after a failed first attempt its retry runs; monitors this frequent don't retry.
pub const CHECK_RETRY_DELAY_SECONDS: i64 = 60;
/// ClickHouse codes a retry can outlast: `TIMEOUT_EXCEEDED`.
pub const RETRYABLE_CLICKHOUSE_CODES: [u32; 1] = [159];
/// Codes that refuse a query for capacity: `TOO_MANY_SIMULTANEOUS_QUERIES`, `SERVER_OVERLOADED`.
pub const CAPACITY_REFUSAL_CODES: [u32; 2] = [202, 745];
const MEMORY_LIMIT_EXCEEDED: u32 = 241;
/// Local admission limit reported when all query slots are busy.
pub const QUERY_CAPACITY_BUSY: &str =
    "Struct's ClickHouse queries in this process are at their limit";
/// Prefix for a failure to load Observation encodings.
pub const ENCODINGS_UNAVAILABLE: &str = "Observation encodings unavailable: ";

const ERROR_PREFIXES: [&str; 3] = [
    "The condition's query timed out: ",
    "The condition check failed: ",
    "a query failed: ",
];
const TIME_BUDGET: &str = "the condition used its whole ";

/// A check's error: the text stored and the class decided on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckError {
    pub text: String,
    pub class: ReadErrorClass,
}

impl CheckError {
    /// A definition or result error classified by its message.
    pub fn own(text: impl Into<String>) -> CheckError {
        CheckError {
            text: text.into(),
            class: ReadErrorClass::Other,
        }
    }
}

/// `query_error_text`: the error without the evaluator's prefixes.
pub fn query_error_text(error: &str) -> &str {
    let mut text = error;
    loop {
        let mut stripped = false;
        for prefix in ERROR_PREFIXES {
            if let Some(rest) = text.strip_prefix(prefix) {
                text = rest;
                stripped = true;
            }
        }
        if !stripped {
            return text;
        }
    }
}

/// `Received ClickHouse exception, code: N` at the start of `text`: N.
pub fn server_code(text: &str) -> Option<u32> {
    let rest = text.strip_prefix("Received ClickHouse exception, code: ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    // `\b` after the digits: the next character isn't a word character.
    let next = rest.chars().nth(digits.chars().count());
    if digits.is_empty() || next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    digits.parse().ok()
}

fn login_memory_limit(text: &str) -> bool {
    text.contains("DB::Exception: User memory limit exceeded")
        || text.contains("DB::Exception: Memory limit (for user) exceeded")
}

/// Identify a ClickHouse capacity refusal in a failed query's message.
pub fn refused_for_capacity_text(text: &str) -> bool {
    if text.starts_with(QUERY_CAPACITY_BUSY) {
        return true;
    }
    match server_code(text) {
        Some(code) if CAPACITY_REFUSAL_CODES.contains(&code) => true,
        Some(MEMORY_LIMIT_EXCEEDED) => login_memory_limit(text),
        _ => false,
    }
}

/// Check the error text for a capacity refusal.
pub fn is_capacity_refusal_text(error: &str) -> bool {
    !error.is_empty() && refused_for_capacity_text(query_error_text(error))
}

fn network_error(text: &str) -> bool {
    let word_end = |rest: &str| {
        rest.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    };
    if let Some(rest) = text.strip_prefix("Network Error") {
        return word_end(rest);
    }
    for status in ["502", "503", "504"] {
        if let Some(rest) = text.strip_prefix(&format!("HTTP driver received HTTP status {status}"))
        {
            return word_end(rest);
        }
    }
    false
}

/// Check the error text for a retryable query failure.
pub fn is_retryable_query_error_text(error: &str) -> bool {
    if error.is_empty() {
        return false;
    }
    let text = query_error_text(error);
    if let Some(code) = server_code(text) {
        return RETRYABLE_CLICKHOUSE_CODES.contains(&code);
    }
    network_error(text) || text.starts_with(TIME_BUDGET) || text.starts_with(ENCODINGS_UNAVAILABLE)
}

/// A capacity refusal by ClickHouse or local admission does not count as a failed check.
pub fn is_capacity_refusal(error: &CheckError) -> bool {
    match &error.class {
        ReadErrorClass::Admission => true,
        ReadErrorClass::Server { code } => {
            CAPACITY_REFUSAL_CODES.contains(code)
                || (*code == MEMORY_LIMIT_EXCEEDED && login_memory_limit(&error.text))
        }
        ReadErrorClass::Network | ReadErrorClass::Budget => false,
        ReadErrorClass::Other => is_capacity_refusal_text(&error.text),
    }
}

/// Whether a failed check is transient: a timeout, the network, the time budget.
pub fn is_retryable_query_error(error: &CheckError) -> bool {
    match &error.class {
        ReadErrorClass::Server { code } => RETRYABLE_CLICKHOUSE_CODES.contains(code),
        ReadErrorClass::Network | ReadErrorClass::Budget => true,
        ReadErrorClass::Admission => false,
        ReadErrorClass::Other => is_retryable_query_error_text(&error.text),
    }
}

/// `ScheduledCheck`: which attempt of a scheduled check a run is, and the time it evaluates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledCheck {
    pub at: Timestamp,
    pub is_retry: bool,
    pub may_retry: bool,
}

impl ScheduledCheck {
    /// `retries(error)`: this attempt's failure is retried instead of recorded.
    pub fn retries(&self, error: Option<&CheckError>) -> bool {
        self.may_retry && error.is_some_and(is_retryable_query_error)
    }

    /// `transition_at(source_type)`: a retry's transitions use the failed check's time.
    pub fn transition_at(&self, source_type: &str) -> Option<Timestamp> {
        (self.is_retry && (source_type == "condition" || source_type == "template"))
            .then_some(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(code: u32, text: &str) -> CheckError {
        CheckError {
            text: text.into(),
            class: ReadErrorClass::Server { code },
        }
    }

    #[test]
    fn transient_clickhouse_errors_are_retryable() {
        let timeout = "a query failed: Received ClickHouse exception, code: 159, server response: Code: 159. \
                       DB::Exception: Timeout exceeded: elapsed 30.1 seconds. (TIMEOUT_EXCEEDED)";
        assert!(is_retryable_query_error(&server(159, timeout)));
        assert!(is_retryable_query_error_text(timeout));
        let network = CheckError {
            text: "a query failed: Network Error: [Errno 104] Connection reset by peer".into(),
            class: ReadErrorClass::Network,
        };
        assert!(is_retryable_query_error(&network));
        assert!(is_retryable_query_error_text(&network.text));
        let budget = CheckError {
            text: format!(
                "a query failed: {}",
                struct_ql::limits::time_budget_error(60.0)
            ),
            class: ReadErrorClass::Budget,
        };
        assert!(is_retryable_query_error(&budget));
        assert!(is_retryable_query_error_text(&budget.text));
    }

    #[test]
    fn definition_and_query_mistakes_are_not_retryable() {
        let memory = "a query failed: Received ClickHouse exception, code: 241, server response: Code: 241. \
                      DB::Exception: Query memory limit exceeded";
        assert!(!is_retryable_query_error(&server(241, memory)));
        assert!(!is_retryable_query_error(&CheckError::own(
            "Monitor definition does not compile: sourceConfig: missing"
        )));
        // A query's own text echoing a code later never counts.
        assert!(!is_retryable_query_error_text(
            "a query failed: Code: 62. Syntax error near 'TIMEOUT_EXCEEDED' code: 159"
        ));
    }

    #[test]
    fn a_capacity_refusal_is_held_and_never_one_of_the_retries() {
        let refused = "a query failed: Received ClickHouse exception, code: 202, server response: Code: 202. \
                       DB::Exception: Too many simultaneous queries for user telemetry_reader.";
        let e = server(202, refused);
        assert!(is_capacity_refusal(&e));
        assert!(!is_retryable_query_error(&e));
        assert!(is_capacity_refusal_text(refused));
        let login_memory =
            "a query failed: Received ClickHouse exception, code: 241, server response: \
                            Code: 241. DB::Exception: User memory limit exceeded: would use 9 GiB";
        assert!(is_capacity_refusal(&server(241, login_memory)));
        let admission = CheckError {
            text: format!("a query failed: {QUERY_CAPACITY_BUSY}; try again"),
            class: ReadErrorClass::Admission,
        };
        assert!(is_capacity_refusal(&admission));
        assert!(is_capacity_refusal_text(&admission.text));
        assert!(!is_capacity_refusal(&CheckError {
            text: "a query failed: Network Error: [Errno 104] Connection reset by peer".into(),
            class: ReadErrorClass::Network
        }));
    }

    #[test]
    fn only_a_retryable_failure_of_a_first_attempt_retries() {
        let at = Timestamp::parse_iso("2026-10-02T12:00:00Z").unwrap();
        let first = ScheduledCheck {
            at,
            is_retry: false,
            may_retry: true,
        };
        let network = CheckError {
            text: "a query failed: Network Error: x".into(),
            class: ReadErrorClass::Network,
        };
        assert!(first.retries(Some(&network)));
        assert!(!first.retries(None));
        let retry = ScheduledCheck {
            at,
            is_retry: true,
            may_retry: false,
        };
        assert!(!retry.retries(Some(&network)));
        assert_eq!(retry.transition_at("condition"), Some(at));
        assert_eq!(retry.transition_at("template"), Some(at));
        assert_eq!(retry.transition_at("raw_sql"), None);
        assert_eq!(first.transition_at("condition"), None);
    }

    #[test]
    fn prefixes_are_stripped_in_any_order() {
        assert_eq!(
            query_error_text("The condition's query timed out: a query failed: x"),
            "x"
        );
        assert_eq!(
            server_code("Received ClickHouse exception, code: 2021x"),
            None
        );
        assert_eq!(
            server_code("Received ClickHouse exception, code: 202, x"),
            Some(202)
        );
    }
}
