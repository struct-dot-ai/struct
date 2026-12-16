//! The time limits of a check.
//!
//! The caller owns the clock: these are the numbers and the settings arithmetic it applies around
//! the reads the evaluation asks for (`ConditionDeadline`).
//!
//! A dashboard panel's read budget is here too: [`ReadBudget`],
//! [`DASHBOARD_READ_BUDGET`], [`budget_stop`], and the most buckets a dashboard's time series reads,
//! [`DASHBOARD_SERIES_BUCKETS`].

use crate::contract::Signal;
use crate::errors::Refusal;
use crate::omap::OMap;
use crate::sansio::ReadError;
use crate::value::SettingValue;

/// `limits.CONDITION_TIME_BUDGET_SECONDS`: one check's whole budget, across all its reads (D-10).
pub const CONDITION_TIME_BUDGET_SECONDS: f64 = 60.0;
/// `estimate.ESTIMATE_TIME_BUDGET_SECONDS`: a row estimate's budget.
pub const ESTIMATE_TIME_BUDGET_SECONDS: f64 = 10.0;
/// `evaluate.HISTORY_READ_SECONDS`: how long a history read (band training, a replay, a forecast
/// chart) may rerun after an Observation was published during it.
pub const HISTORY_READ_SECONDS: f64 = 600.0;
/// `evaluate.VERSION_READ_SECONDS`: a history read's version read after an attempt that outlasted
/// its deadline.
pub const VERSION_READ_SECONDS: f64 = 10.0;
/// `clickhouse_client.CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS`: every read's own cap.
pub const CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS: f64 = 30.0;
/// `limits.MIN_EXECUTION_TIME_SECONDS`: ClickHouse rounds a smaller `max_execution_time` to 0 (no limit).
pub const MIN_EXECUTION_TIME_SECONDS: f64 = 0.001;

/// `ConditionTimeBudgetError(budget)`'s text: the check's error once its budget is gone.
pub fn time_budget_error(budget_seconds: f64) -> String {
    format!(
        "the condition used its whole {} s time budget; shorten its windows, add a service.name filter, or filter and group on rollup dimensions so rollups serve it",
        crate::pyfmt::format_g(budget_seconds)
    )
}

/// `ConditionDeadline.query_settings`: a read's settings with `max_execution_time` capped at the
/// time left (`remaining_seconds`, floored to the millisecond) and at the 30 s client cap; a
/// caller's own value is kept only when lower and at least 1 ms. Err (the budget error's text) when
/// less than a second is left.
pub fn deadline_settings(
    settings: &[(String, SettingValue)],
    remaining_seconds: f64,
    budget_seconds: f64,
) -> Result<Vec<(String, SettingValue)>, String> {
    let left = (remaining_seconds.max(0.0) * 1000.0).floor() / 1000.0;
    if left < 1.0 {
        return Err(time_budget_error(budget_seconds));
    }
    let asked = match settings.iter().find(|(k, _)| k == "max_execution_time") {
        Some((_, SettingValue::Int(i))) => *i as f64,
        Some((_, SettingValue::Float(f))) => *f,
        Some((_, SettingValue::Str(s))) => crate::pyfmt::parse_float(s).unwrap_or(0.0),
        _ => 0.0,
    };
    let kept = if asked >= MIN_EXECUTION_TIME_SECONDS {
        asked
    } else {
        CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS
    };
    let cap = kept.min(CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS).min(left);
    let value = if cap.fract() == 0.0 {
        SettingValue::Int(cap as i64)
    } else {
        SettingValue::Float(cap)
    };
    let mut out: Vec<(String, SettingValue)> = settings.to_vec();
    match out.iter_mut().find(|(k, _)| k == "max_execution_time") {
        Some(slot) => slot.1 = value,
        None => out.push(("max_execution_time".into(), value)),
    }
    Ok(out)
}

// --------------------------------------------------------------------------- a read budget

/// `limits.ReadBudget`: how much one read may cost: seconds and rows read per statement, and seconds
/// for the whole call.
///
/// [`ReadBudget::query_settings`] gives every statement `max_execution_time`, and every statement but
/// a metrics one `max_rows_to_read`, so ClickHouse stops it at either: `TIMEOUT_EXCEEDED` (159) or
/// `TOO_MANY_ROWS` (158). A query run puts them on each statement by the signal of the read the
/// statement belongs to ([`crate::results::QueryOptions::budget`]). [`budget_stop`] says which limit
/// stopped a read.
///
/// What needs a clock stays with the caller: the call's deadline (`ReadBudget.deadline`, a
/// `ConditionDeadline` of [`ReadBudget::deadline_seconds`], which [`deadline_settings`] then caps each
/// statement at), the call's reads outside the run (`ReadBudget.reader`: its rollup catalog's, sent
/// with [`ReadBudget::query_settings`] for no signal, then capped the same way), and the wait for a
/// place in the process (`ReadBudget.admission`).
///
/// A metrics statement has no row limit: a cumulative metric's
/// statement first reads the hour before its window for each series' baseline, so narrowing the
/// range couldn't bring it under one; its time limits bound it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadBudget {
    /// Seconds per statement: its `max_execution_time`.
    pub statement_seconds: f64,
    /// Rows read per traces or logs statement: its `max_rows_to_read`.
    pub statement_rows: i64,
    /// Seconds for the whole call: its deadline.
    pub call_seconds: f64,
}

impl ReadBudget {
    /// `ReadBudget.query_settings(settings, signal)`: `settings` with this budget's per-statement
    /// limits in place of their own: `max_execution_time`, and `max_rows_to_read` unless the statement
    /// reads `signal` metrics, which has no row limit. A statement read for no one query (None: a
    /// call's rollup catalog, a plan's history) keeps it. A key already there keeps its place; a new
    /// one goes last, as in Python's dict.
    ///
    /// `max_execution_time` is sent as an integer when it is a whole number of seconds, as
    /// [`DASHBOARD_READ_BUDGET`]'s int 10 is, and as every statement's is once the call's deadline
    /// caps it ([`deadline_settings`]).
    pub fn query_settings(
        &self,
        settings: &[(String, SettingValue)],
        signal: Option<Signal>,
    ) -> Vec<(String, SettingValue)> {
        let mut out: OMap<String, SettingValue> = settings.iter().cloned().collect();
        out.insert(
            "max_execution_time".into(),
            seconds_value(self.statement_seconds),
        );
        if signal == Some(Signal::Metrics) {
            return out
                .into_vec()
                .into_iter()
                .filter(|(k, _)| k != "max_rows_to_read")
                .collect();
        }
        out.insert(
            "max_rows_to_read".into(),
            SettingValue::Int(self.statement_rows),
        );
        out.into_vec()
    }

    /// `ReadBudget.deadline(seconds)`'s budget: the seconds the call's deadline gives from now,
    /// [`ReadBudget::call_seconds`], or `seconds` when the caller has less left (`min(seconds,
    /// call_seconds)`). The caller keeps the clock: it caps each statement with [`deadline_settings`]
    /// and this budget, and fails a read past it with [`time_budget_error`] of it.
    pub fn deadline_seconds(&self, seconds: Option<f64>) -> f64 {
        match seconds {
            // Python's `min(seconds, call_seconds)`: the first unless the second is smaller.
            Some(seconds) if self.call_seconds < seconds => self.call_seconds,
            Some(seconds) => seconds,
            None => self.call_seconds,
        }
    }
}

/// A number of seconds as a setting: an integer when whole (as Python's int), else a float.
fn seconds_value(seconds: f64) -> SettingValue {
    if seconds.fract() == 0.0 && seconds.abs() < 9.0e15 {
        SettingValue::Int(seconds as i64)
    } else {
        SettingValue::Float(seconds)
    }
}

/// `limits.DASHBOARD_READ_BUDGET`: a read made for a dashboard panel: 10 s and 10,000,000 rows
/// read per statement (the rows for traces and logs statements only), 15 s for the
/// call. Explore, the CLI, MCP and the API keep the general limits (`MONITOR_HISTORY_SETTINGS`'
/// 30 s per statement and [`CONDITION_TIME_BUDGET_SECONDS`] for the call).
pub const DASHBOARD_READ_BUDGET: ReadBudget = ReadBudget {
    statement_seconds: 10.0,
    statement_rows: 10_000_000,
    call_seconds: 15.0,
};

/// `limits.DASHBOARD_SERIES_BUCKETS`: the most buckets per series a dashboard's time series draws.
/// Past it, the dashboard's read and its save check read at the
/// finest wider step that fits ([`crate::results::series_step`]). It equals
/// `series.MAX_DENSE_BUCKETS` only by chance, and the two stay apart: that one bounds the
/// buckets a dense series holds and refuses past it; this one is how many points a dashboard shows,
/// and widens.
pub const DASHBOARD_SERIES_BUCKETS: i64 = 1_500;

/// `limits.BudgetLimit`: which limit of a read budget stopped a read: its rows, or its time (a
/// statement's or the call's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetLimit {
    Rows,
    Time,
}

impl BudgetLimit {
    /// Python's literal: `"rows"` or `"time"`.
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetLimit::Rows => "rows",
            BudgetLimit::Time => "time",
        }
    }
}

/// `limits._TOO_MANY_ROWS` and `_TIMEOUT_EXCEEDED`: ClickHouse's codes for a statement stopped at
/// `max_rows_to_read` and at `max_execution_time`.
const TOO_MANY_ROWS: u64 = 158;
const TIMEOUT_EXCEEDED: u64 = 159;

/// The class names of clickhouse-connect's `DatabaseError` and its subclasses (clickhouse-connect
/// 1.7.2's `driver/exceptions.py`, and the server's `QueryCapacityBusy`): the errors whose leading
/// server line `budget_stop` reads a code from.
const DATABASE_ERRORS: [&str; 9] = [
    "DatabaseError",
    "DataError",
    "OperationalError",
    "IntegrityError",
    "InternalError",
    "ProgrammingError",
    "NotSupportedError",
    "StreamClosedError",
    "QueryCapacityBusy",
];

/// `limits.budget_stop(error)`: which limit of its [`ReadBudget`] stopped a read that ran under one,
/// or None for any other failure.
///
/// `error` is what the read was answered with (`ReadOutcome::Failed`), and `sent` the settings the
/// read was sent with when a query run asked for it ([`crate::ReadRequest::settings`]: Python's
/// `QueryFailed.statement_settings`, before the deadline's cap, which changes only the time); None
/// for a read the run didn't send (a call's rollup catalog, raised directly).
///
/// Rows: ClickHouse stopped a statement at the `max_rows_to_read` it was sent (158). Time: it stopped
/// one at `max_execution_time` (159), or the call's deadline ran out (`ConditionTimeBudgetError`). A
/// code counts only from a ClickHouse error's leading server line (`server_error_code`). A 158 for a
/// statement sent with no row limit (a metrics statement) didn't come from the budget and is None, as
/// are a capacity refusal, a memory or bytes limit and every other failure. Refused where the code
/// itself can't be read as Python reads it.
pub fn budget_stop(
    error: &ReadError,
    sent: Option<&[(String, SettingValue)]>,
) -> Result<Option<BudgetLimit>, Refusal> {
    if error.type_name == "ConditionTimeBudgetError" {
        return Ok(Some(BudgetLimit::Time));
    }
    // The failed statement, as the run sent it, had no row limit.
    let row_limited = sent.is_none_or(|s| s.iter().any(|(k, _)| k == "max_rows_to_read"));
    if !DATABASE_ERRORS.contains(&error.type_name.as_str()) {
        return Ok(None);
    }
    Ok(match error.server_error_code()? {
        Some(TOO_MANY_ROWS) if row_limited => Some(BudgetLimit::Rows),
        Some(TIMEOUT_EXCEEDED) => Some(BudgetLimit::Time),
        _ => None,
    })
}

/// `limits._NARROW`, `_PAGE` and `_PAGES`: what a query document does about more than
/// `MAX_RESULT_GROUPS` groups.
const NARROW: &str = "narrow its filter, or group by fewer or less varied fields";

fn page_fix(output_query: bool) -> String {
    let page = format!(
        "a `limit` (at most {}) and page: run the same document again with each result's `nextCursor` as that query's `cursor` until a result has none",
        crate::evaluate::MAX_RESULT_GROUPS
    );
    if output_query {
        format!("give the output query {page}")
    } else {
        format!("list one of its queries that has the formula's groupBy in \"output\" beside it and give that query {page}")
    }
}

/// `limits._group_limit_fix`: the fix for a query document's `result` (None: a monitor's check).
fn group_limit_fix(result: Option<&str>, output_query: bool) -> String {
    let pages = page_fix(output_query);
    match result {
        Some("table") => format!("to read every group, {pages}; or {NARROW}"),
        Some("scalar") => format!("to read every group, use \"result\": \"table\", {pages}; or {NARROW}"),
        Some("time_series") => format!(
            "a time series has no pages: narrow its filter, group by fewer or less varied fields, or filter it to the groups you need (a table with a `limit` ranks them); for each group's value over the whole range, use \"result\": \"table\", {pages}"
        ),
        _ => NARROW.to_string(),
    }
}

/// `limits.check_group_count(count, result, output_query=...)`: more than `MAX_RESULT_GROUPS` groups
/// is a `ConditionGroupLimitError`, with the fix `result` can apply.
pub fn check_group_count(
    count: usize,
    result: Option<&str>,
    output_query: bool,
) -> Result<(), crate::errors::ConditionError> {
    let max = crate::evaluate::MAX_RESULT_GROUPS;
    if count > max {
        return Err(crate::errors::ConditionError::new(
            format!("the condition returned {count} groups, over the {max}-group limit"),
            group_limit_fix(result, output_query),
        ));
    }
    Ok(())
}
