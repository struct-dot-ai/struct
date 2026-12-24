//! Estimated rows for condition reads and the plan shown in query results and monitor previews.
//!
//! An estimate is ClickHouse's `EXPLAIN ESTIMATE` of a statement: the rows of the granules it would
//! read, from the primary-key and partition index (an upper bound, not a count), per table: every
//! table ([`RowEstimate::rows`]) and the raw telemetry tables ([`RowEstimate::raw_rows`], the
//! `otel_*` tables and the typed Observation tables). A statement's estimate adds the statements
//! that build its `IN` sets, which `EXPLAIN ESTIMATE` of the statement leaves out.
//!
//! An estimate never fails what asked for it: when ClickHouse can't estimate (a read fails, or the
//! estimates run out of their time) it is `None`. All of one call's estimates share its budget and
//! end within it, cancelling a read in flight included: they read for the budget less the 5
//! seconds kept for cancelling a read ([`CANCEL_WAIT_SECONDS`]), each read's `max_execution_time`
//! capped at the time left ([`Deadline`]), and read nothing when that is under a second. They read
//! cold, as a check at a new time would (`use_query_condition_cache` off).
//!
//! The API, kept stable for the routes that build on it:
//!
//! - [`estimate_reads`]: each read a query document's run made, estimated statement by statement
//!   (the query route's plan), and [`read_statements`], which takes those statements from a run.
//! - [`estimate_monitor`]: each query of a monitor, compiled for its window at a check's time, as
//!   the save-time row budget and the previews estimate it ([`RowEstimate::raw_rows`] is what the
//!   row budget counts). A check of traces or logs reads the typed Observation tables too when the
//!   telemetry has an encoding source, so its estimate does.
//! - [`estimate_read`] and [`estimate_statement`], under a [`Deadline`].
//! - [`plan_report`], [`plan_summary`] and [`with_estimates`]: the plan as the answers show it.
//!
//! The budgets are measured with the server's clock ([`crate::time::Clock`]), so a fixed clock
//! gives every read the same settings.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use struct_ql::compile::backend::Segment;
use struct_ql::contract::Monitor;
use struct_ql::estimate::{MonitorStatementOptions, MonitorStatements, MonitorStep};
use struct_ql::evaluate::reads_encodings;
use struct_ql::interfaces::QueryPlan;
use struct_ql::limits::{deadline_settings, time_budget_error};
use struct_ql::rollups::RAW;
use struct_ql::{
    ParamValue, Parser, ReadOutcome, ReadRequest, Refusal, Row, RowValue, SettingValue, Timestamp,
};
use tokio::time::Instant;

use super::encodings::{load_due_by, Unread};
use super::{QueryReadError, Telemetry, TelemetryReader};
use crate::time::Clock;

/// How long all of one call's estimates may take (`estimate.ESTIMATE_TIME_BUDGET_SECONDS`).
pub const ESTIMATE_TIME_BUDGET_SECONDS: f64 = 10.0;
/// Kept of an estimate's budget for cancelling a read at its end
/// (`clickhouse_client.CLICKHOUSE_CANCEL_WAIT_SECONDS`).
pub const CANCEL_WAIT_SECONDS: f64 = 5.0;
/// The raw telemetry tables' prefix (`estimate.RAW_TABLE_PREFIX`): `EXPLAIN ESTIMATE` names the
/// tables under the views, so a read through the logs view counts as `otel_logs`.
pub const RAW_TABLE_PREFIX: &str = "otel_";
/// The typed Observation tables, whose rows count as raw rows too
/// (`observation.OBSERVATION_RAW_TABLES`).
pub const OBSERVATION_RAW_TABLES: [&str; 2] = ["observation_events", "observation_spans"];

/// The rows ClickHouse expects one statement, or one query, to read: from every table, and from
/// the raw tables (`estimate.RowEstimate`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowEstimate {
    pub rows: i64,
    pub raw_rows: i64,
}

/// One call's time budget across all its reads (`limits.ConditionDeadline`), measured with a
/// server's clock: each read's `max_execution_time` is capped at the time left, a read is stopped
/// when the time runs out, and a read that finished after it is refused.
pub struct Deadline {
    clock: Arc<dyn Clock>,
    budget_seconds: f64,
    ends: DateTime<Utc>,
}

impl Deadline {
    pub fn new(clock: Arc<dyn Clock>, budget_seconds: f64) -> Deadline {
        let ends = clock.now() + chrono::Duration::microseconds((budget_seconds * 1e6) as i64);
        Deadline {
            clock,
            budget_seconds,
            ends,
        }
    }

    /// Seconds left in the budget (never negative).
    pub fn remaining(&self) -> f64 {
        let left = (self.ends - self.clock.now())
            .num_microseconds()
            .unwrap_or(0);
        (left.max(0) as f64) / 1e6
    }

    fn spent(&self) -> QueryReadError {
        QueryReadError::other(
            "ConditionTimeBudgetError",
            time_budget_error(self.budget_seconds),
        )
    }

    /// Run `request` under the budget (`ConditionDeadline.reader`'s query): its settings with
    /// `max_execution_time` capped at the time left, bounded by the time left, and refused when it
    /// finished after the budget ran out.
    pub async fn read(
        &self,
        reader: &dyn TelemetryReader,
        mut request: ReadRequest,
    ) -> Result<Vec<Row>, QueryReadError> {
        request.settings =
            deadline_settings(&request.settings, self.remaining(), self.budget_seconds)
                .map_err(|_| self.spent())?;
        let left = self.remaining();
        if left <= 0.0 {
            return Err(self.spent());
        }
        let rows = tokio::time::timeout(Duration::from_secs_f64(left), reader.query(&request))
            .await
            .map_err(|_| self.spent())??;
        if self.remaining() <= 0.0 {
            return Err(self.spent());
        }
        Ok(rows)
    }
}

/// `estimate._COLD`: what every estimate is read with beside the statement's own settings.
fn cold(settings: &[(String, SettingValue)]) -> Vec<(String, SettingValue)> {
    let mut out = settings.to_vec();
    for (key, value) in struct_ql::estimate::cold_settings() {
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

/// `EXPLAIN ESTIMATE sql` under `deadline` (`estimate.estimate_read`): the rows ClickHouse expects
/// it to read, or `None` when it can't say. Pass the parameters and settings the statement itself
/// runs with.
pub async fn estimate_read(
    deadline: &Deadline,
    reader: &dyn TelemetryReader,
    sql: &str,
    parameters: &[(String, ParamValue)],
    settings: &[(String, SettingValue)],
) -> Option<RowEstimate> {
    let request = ReadRequest {
        sql: format!("EXPLAIN ESTIMATE {sql}"),
        parameters: parameters.to_vec(),
        settings: settings.to_vec(),
    };
    let rows = match deadline.read(reader, request).await {
        Ok(rows) => rows,
        Err(failure) => {
            tracing::warn!(
                "condition row estimate unavailable: {}",
                failure.error.type_name
            );
            return None;
        }
    };
    summed(rows)
}

/// What `EXPLAIN ESTIMATE` answered, summed (`estimate_read`'s count): the rows of every table it
/// names, and of the raw telemetry tables. `None` when a count is not a number.
fn summed(rows: Vec<Row>) -> Option<RowEstimate> {
    let (mut total, mut raw) = (0i64, 0i64);
    for row in rows {
        let count = match row.get("rows") {
            None | Some(RowValue::Null) => continue,
            Some(value) => match value.py_int().ok().and_then(|n| i64::try_from(n).ok()) {
                Some(count) => count,
                None => {
                    tracing::warn!("condition row estimate unavailable: a count is not a number");
                    return None;
                }
            },
        };
        total += count;
        let table = match row.get("table") {
            Some(value) if value.truthy() => value.py_str().unwrap_or_default(),
            _ => String::new(),
        };
        if table.starts_with(RAW_TABLE_PREFIX) || OBSERVATION_RAW_TABLES.contains(&table.as_str()) {
            raw += count;
        }
    }
    Some(RowEstimate {
        rows: total,
        raw_rows: raw,
    })
}

/// `estimate_read` of each statement a raw result's walk asks about (`QueryAsk::Estimate`: the rest
/// of its range after its first window), through the document's reader as the hosted walk asks: each
/// `EXPLAIN ESTIMATE` under the document's budget, which ends at `deadline` and is `budget_seconds`
/// long, its `max_execution_time` capped at the time left. Each statement's rows, summed over the
/// tables it names; `None` for one that fails or runs out of the budget. Beside them, the
/// nanoseconds ClickHouse said the estimates took, summed: `None` unless each said.
pub async fn walk_estimates(
    reader: &dyn TelemetryReader,
    statements: Vec<ReadRequest>,
    deadline: Instant,
    budget_seconds: f64,
) -> (Vec<Option<i64>>, Option<u64>) {
    let mut out = Vec::with_capacity(statements.len());
    let mut elapsed = Some(0u64);
    for statement in statements {
        let (rows, ns) = walk_estimate(reader, statement, deadline, budget_seconds).await;
        out.push(rows);
        elapsed = elapsed.zip(ns).map(|(total, ns)| total.saturating_add(ns));
    }
    let any = !out.is_empty();
    (out, elapsed.filter(|_| any))
}

async fn walk_estimate(
    reader: &dyn TelemetryReader,
    statement: ReadRequest,
    deadline: Instant,
    budget_seconds: f64,
) -> (Option<i64>, Option<u64>) {
    let unavailable = |class: &str| {
        tracing::warn!("condition row estimate unavailable: {class}");
        (None, None)
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let Ok(settings) = deadline_settings(&statement.settings, left.as_secs_f64(), budget_seconds)
    else {
        return unavailable("ConditionTimeBudgetError");
    };
    let request = ReadRequest {
        sql: format!("EXPLAIN ESTIMATE {}", statement.sql),
        parameters: statement.parameters,
        settings,
    };
    match tokio::time::timeout(left, reader.query_summarized(&request)).await {
        Ok(Ok((rows, said))) => (
            summed(rows).map(|estimate| estimate.rows),
            said.map(|summary| summary.elapsed_ns),
        ),
        Ok(Err(failure)) => unavailable(&failure.error.type_name),
        Err(_) => unavailable("ConditionTimeBudgetError"),
    }
}

/// [`estimate_read`] of `sql` plus the reads that build its `IN` sets (`set_reads`, with the same
/// parameters), summed (`estimate.estimate_statement`); `None` if any of them can't be estimated.
pub async fn estimate_statement(
    deadline: &Deadline,
    reader: &dyn TelemetryReader,
    sql: &str,
    parameters: &[(String, ParamValue)],
    settings: &[(String, SettingValue)],
    set_reads: &[String],
) -> Option<RowEstimate> {
    let (mut rows, mut raw) = (0i64, 0i64);
    for statement in std::iter::once(sql).chain(set_reads.iter().map(String::as_str)) {
        let estimate = estimate_read(deadline, reader, statement, parameters, settings).await?;
        rows += estimate.rows;
        raw += estimate.raw_rows;
    }
    Some(RowEstimate {
        rows,
        raw_rows: raw,
    })
}

/// One statement a read ran (`runner.ReadStatement`): the read as it was asked for, before a
/// deadline capped its time, and the statements that built its `IN` sets.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadStatement {
    pub request: ReadRequest,
    pub set_reads: Vec<String>,
}

/// Each planned read's statements, from what its run asked for in order (`asked`, indexed as
/// [`struct_ql::compile::runner::PlannedRead::reads`] counts them: every ask, a read or not, takes the
/// next index; `None` for an ask that is not a read, such as the encodings').
pub fn read_statements(
    planned: &[struct_ql::compile::runner::PlannedRead],
    asked: &[Option<ReadRequest>],
) -> Vec<Vec<ReadStatement>> {
    planned
        .iter()
        .map(|read| {
            read.reads
                .iter()
                .enumerate()
                .filter_map(|(k, index)| {
                    asked.get(*index)?.as_ref().map(|request| ReadStatement {
                        request: request.clone(),
                        set_reads: read.set_reads.get(k).cloned().unwrap_or_default(),
                    })
                })
                .collect()
        })
        .collect()
}

/// Each read's estimated rows (every table it read), in order (`estimate.estimate_reads`): the
/// estimate of each statement it ran, its `IN` set reads included, with the parameters and settings
/// it ran with, summed. A read's estimate is `None` when it ran no statement, or ClickHouse couldn't
/// estimate one of them in time; the estimates stop when the budget runs out.
pub async fn estimate_reads(
    clock: Arc<dyn Clock>,
    reader: &dyn TelemetryReader,
    reads: &[Vec<ReadStatement>],
    budget_seconds: f64,
) -> Vec<Option<i64>> {
    // Estimates the answer goes without: each read tried once at the login's query cap.
    super::room::advisory(async move {
        let mut out = vec![None; reads.len()];
        let seconds = budget_seconds - CANCEL_WAIT_SECONDS;
        if seconds < 1.0 {
            return out;
        }
        let deadline = Deadline::new(clock, seconds);
        for (slot, statements) in out.iter_mut().zip(reads) {
            let mut rows = Vec::new();
            let mut complete = true;
            for statement in statements {
                if deadline.remaining() < 1.0 {
                    return out;
                }
                match estimate_statement(
                    &deadline,
                    reader,
                    &statement.request.sql,
                    &statement.request.parameters,
                    &cold(&statement.request.settings),
                    &statement.set_reads,
                )
                .await
                {
                    Some(estimate) => rows.push(estimate.rows),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete && !rows.is_empty() {
                *slot = Some(rows.iter().sum());
            }
        }
        out
    })
    .await
}

/// Each query's estimate for a check of `doc` at `eval_time` over `telemetry`, by query name in the
/// document's order (`estimate.estimate_monitor`): each query planned over the rollup catalog the
/// check would read (`options.rollups`) and compiled for its window, then estimated with the reads
/// that build its `IN` sets. With the telemetry's encoding source, a check of traces or logs reads
/// the typed Observation tables too, so their encodings are loaded within the estimates' budget and
/// each query is compiled with its typed side; when they can't be loaded, no query is estimated. A
/// query's estimate is `None` when it can't be made: its metric's type can't be read, it filters
/// with `IN query('Q')`, it doesn't compile, ClickHouse refuses the `EXPLAIN`, or the estimates
/// used up `budget_seconds`. An each-new-row monitor has none. Refused only where the language
/// can't compile a query for a reason of its own (a named set whose members weren't given).
pub async fn estimate_monitor(
    clock: Arc<dyn Clock>,
    telemetry: &Telemetry,
    doc: &Monitor,
    eval_time: Timestamp,
    options: MonitorStatementOptions,
    parser: Arc<dyn Parser>,
    budget_seconds: f64,
) -> Result<Vec<(String, Option<RowEstimate>)>, Refusal> {
    // Estimates the answer goes without: each read tried once at the login's query cap.
    super::room::advisory(async move {
    let reader = telemetry.reader.as_ref();
    let mut out: Vec<(String, Option<RowEstimate>)> =
        doc.queries.iter().map(|q| (q.name.clone(), None)).collect();
    let seconds = budget_seconds - CANCEL_WAIT_SECONDS;
    if doc.mode == "each_new_row" || seconds < 1.0 {
        return Ok(out);
    }
    let deadline = Deadline::new(clock, seconds);
    let observations = match telemetry.encodings().filter(|_| reads_encodings(doc)) {
        None => None,
        Some(source) => {
            let ends = Instant::now() + Duration::from_secs_f64(deadline.remaining());
            match load_due_by(source, ends).await {
                Ok(catalog) => Some(catalog),
                Err(Unread::Failed(class)) => {
                    tracing::warn!(%class, "condition row estimate: Observation encodings unavailable");
                    return Ok(out);
                }
                Err(Unread::Late) => {
                    tracing::warn!(
                        "condition row estimate: Observation encodings not read in time"
                    );
                    return Ok(out);
                }
            }
        }
    };
    let mut compile = MonitorStatements::with_observations(
        doc.clone(),
        eval_time,
        options,
        observations,
        parser,
    );
    let mut step = compile.start();
    let statements = loop {
        step = match step {
            MonitorStep::NeedRead(request) => {
                let outcome = match deadline.read(reader, request).await {
                    Ok(rows) => ReadOutcome::Rows(rows),
                    Err(failure) => ReadOutcome::Failed(failure.error),
                };
                compile.resume(outcome)
            }
            MonitorStep::Done(statements) => break statements,
            MonitorStep::Refused(refusal) => return Err(refusal),
        };
    };
    for ((_, slot), (_, statement)) in out.iter_mut().zip(statements) {
        if let Some(statement) = statement {
            *slot = estimate_statement(
                &deadline,
                reader,
                &statement.sql,
                &statement.parameters,
                &statement.settings,
                &statement.set_reads,
            )
            .await;
        }
    }
    Ok(out)
    })
    .await
}

/// `plans` with `estimated_rows` set from `estimates`, by query name (`estimate.with_estimates`).
pub fn with_estimates(plans: &[QueryPlan], estimates: &[(String, Option<i64>)]) -> Vec<QueryPlan> {
    plans
        .iter()
        .map(|plan| {
            let mut plan = plan.clone();
            if let Some((_, rows)) = estimates.iter().rev().find(|(name, _)| *name == plan.query) {
                plan.estimated_rows = *rows;
            }
            plan
        })
        .collect()
}

/// `estimate._iso`: a time as `datetime.isoformat()` writes it in UTC, `Z` for its offset.
fn iso(at: Timestamp) -> String {
    at.isoformat().replace("+00:00", "Z")
}

/// A number with Python's `{:,}` thousands separators.
pub(super) fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// The plan as the answers show it (`estimate.plan_report`): one entry per plan with its source,
/// estimated rows and reason, and, for a plan `routes` names (by query; the last of a name wins),
/// the time segments each source reads; `estimatedRows`, the total, `null` when any plan has none;
/// and `summary` ([`plan_summary`]).
pub fn plan_report(plans: &[QueryPlan], routes: &[(String, Vec<Segment>)]) -> Value {
    let mut queries = Vec::new();
    for plan in plans {
        let mut item = Map::new();
        item.insert("query".into(), json!(plan.query));
        item.insert("source".into(), json!(plan.source));
        item.insert("estimatedRows".into(), json!(plan.estimated_rows));
        item.insert("reason".into(), json!(plan.reason));
        if let Some((_, segments)) = routes.iter().rev().find(|(query, _)| *query == plan.query) {
            let segments: Vec<Value> = segments
                .iter()
                .map(|segment| {
                    json!({
                        "source": segment.source,
                        "start": iso(segment.span.start),
                        "end": iso(segment.span.end),
                        "startInclusive": segment.span.lo_inc,
                        "endInclusive": segment.span.hi_inc,
                    })
                })
                .collect();
            item.insert("segments".into(), Value::Array(segments));
        }
        queries.push(Value::Object(item));
    }
    let total = plans
        .iter()
        .map(|plan| plan.estimated_rows)
        .sum::<Option<i64>>();
    json!({
        "queries": queries,
        "estimatedRows": total,
        "summary": plan_summary(plans),
    })
}

/// One line per plan (`estimate.plan_summary`): `A: R1, about 1,530 rows` or
/// `B: raw rows, about 12 rows (why)`.
pub fn plan_summary(plans: &[QueryPlan]) -> String {
    plans
        .iter()
        .map(|plan| {
            let rows = plan
                .estimated_rows
                .map(|rows| format!(", about {} rows", thousands(rows)))
                .unwrap_or_default();
            if plan.source == RAW {
                let reason = plan
                    .reason
                    .as_deref()
                    .filter(|reason| !reason.is_empty())
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                format!("{}: raw rows{rows}{reason}", plan.query)
            } else {
                format!("{}: {}{rows}", plan.query, plan.source)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::telemetry::{Arrival, ReadError};
    use crate::time::FixedClock;
    use async_trait::async_trait;
    use std::sync::Mutex;
    use struct_ql::compile::spans::Span;

    struct Explain {
        asked: Mutex<Vec<ReadRequest>>,
        answer: fn(&str) -> Result<Vec<Row>, QueryReadError>,
    }

    #[async_trait]
    impl TelemetryReader for Explain {
        async fn service_arrivals(
            &self,
            _since: DateTime<Utc>,
            _until: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<Arrival>, ReadError> {
            Ok(Vec::new())
        }

        async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
            self.asked.lock().unwrap().push(request.clone());
            (self.answer)(&request.sql)
        }

        async fn query_bound(
            &self,
            _read: &crate::store::telemetry::Read,
        ) -> Result<Vec<Row>, QueryReadError> {
            unreachable!("these reads send no bound statement")
        }

        fn scope(&self) -> &struct_ql::scope::ReadScope {
            static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
                std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("telemetry"));
            &SCOPE
        }
    }

    fn estimate_row(table: &str, rows: i128) -> Row {
        Row::new(vec![
            ("database".into(), RowValue::Str("telemetry".into())),
            ("table".into(), RowValue::Str(table.into())),
            ("parts".into(), RowValue::Int(1)),
            ("rows".into(), RowValue::Int(rows)),
            ("marks".into(), RowValue::Int(1)),
        ])
    }

    fn clock() -> Arc<dyn Clock> {
        Arc::new(FixedClock::new(
            DateTime::parse_from_rfc3339("2026-12-03T14:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ))
    }

    fn statement(sql: &str, set_reads: &[&str]) -> ReadStatement {
        ReadStatement {
            request: ReadRequest {
                sql: sql.into(),
                parameters: vec![("p0".into(), ParamValue::Int(1))],
                settings: vec![
                    ("max_execution_time".into(), SettingValue::Int(30)),
                    ("readonly".into(), SettingValue::Int(1)),
                ],
            },
            set_reads: set_reads.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn each_read_sums_its_statements_and_their_set_reads() {
        let reader = Explain {
            asked: Mutex::new(Vec::new()),
            answer: |sql| {
                Ok(if sql.contains("FROM logs") {
                    vec![estimate_row("otel_logs", 1_200)]
                } else if sql.contains("FAIL") {
                    return Err(QueryReadError::server(Some(62), "Code: 62. Syntax error"));
                } else {
                    vec![
                        estimate_row("otel_traces", 10),
                        estimate_row("span_metrics_1m", 5),
                    ]
                })
            },
        };
        let reads = vec![
            vec![
                statement("SELECT 1 FROM logs", &[]),
                statement("SELECT 2 FROM traces", &["SELECT 3 FROM traces"]),
            ],
            vec![statement("SELECT FAIL", &[])],
            vec![],
        ];
        let estimates = estimate_reads(clock(), &reader, &reads, 10.0).await;
        assert_eq!(estimates, vec![Some(1_230), None, None]);
        let asked = reader.asked.lock().unwrap().clone();
        assert_eq!(asked[0].sql, "EXPLAIN ESTIMATE SELECT 1 FROM logs");
        assert_eq!(asked[2].sql, "EXPLAIN ESTIMATE SELECT 3 FROM traces");
        // The read's own settings, its time capped at what is left of the 5 seconds of reads, read cold.
        assert_eq!(
            asked[0].settings,
            vec![
                ("max_execution_time".to_owned(), SettingValue::Int(5)),
                ("readonly".to_owned(), SettingValue::Int(1)),
                ("use_query_condition_cache".to_owned(), SettingValue::Int(0)),
            ]
        );
    }

    #[tokio::test]
    async fn too_little_time_estimates_nothing() {
        let reader = Explain {
            asked: Mutex::new(Vec::new()),
            answer: |_| Ok(Vec::new()),
        };
        let reads = vec![vec![statement("SELECT 1", &[])]];
        assert_eq!(
            estimate_reads(clock(), &reader, &reads, 5.9).await,
            vec![None]
        );
        assert!(reader.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn raw_rows_count_the_raw_and_typed_tables() {
        let reader = Explain {
            asked: Mutex::new(Vec::new()),
            answer: |_| {
                Ok(vec![
                    estimate_row("otel_traces", 7),
                    estimate_row("observation_spans", 3),
                    estimate_row("span_metrics_1h", 100),
                ])
            },
        };
        let deadline = Deadline::new(clock(), 5.0);
        let estimate = estimate_read(&deadline, &reader, "SELECT 1", &[], &[]).await;
        assert_eq!(
            estimate,
            Some(RowEstimate {
                rows: 110,
                raw_rows: 10
            })
        );
    }

    fn plan(query: &str, source: &str, rows: Option<i64>, reason: Option<&str>) -> QueryPlan {
        QueryPlan {
            query: query.into(),
            source: source.into(),
            estimated_rows: rows,
            reason: reason.map(str::to_owned),
        }
    }

    #[test]
    fn the_report_lists_each_plan_with_its_segments_and_the_total() {
        let at = |text: &str| Timestamp::parse_iso(text).unwrap();
        let segments = vec![Segment {
            source: "R1".into(),
            span: Span {
                start: at("2026-12-03T11:00:00Z"),
                end: at("2026-12-03T12:59:59.5Z"),
                lo_inc: true,
                hi_inc: false,
            },
        }];
        let plans = [
            plan("A", "R1", Some(1_530), None),
            plan("B", "raw", Some(12), Some("a percentile")),
        ];
        let report = plan_report(&plans, &[("A".into(), segments)]);
        assert_eq!(
            report,
            json!({
                "queries": [
                    {"query": "A", "source": "R1", "estimatedRows": 1530, "reason": null, "segments": [
                        {"source": "R1", "start": "2026-12-03T11:00:00Z", "end": "2026-12-03T12:59:59.500000Z",
                         "startInclusive": true, "endInclusive": false}
                    ]},
                    {"query": "B", "source": "raw", "estimatedRows": 12, "reason": "a percentile"}
                ],
                "estimatedRows": 1542,
                "summary": "A: R1, about 1,530 rows\nB: raw rows, about 12 rows (a percentile)"
            })
        );
        let unknown = plan_report(&[plan("A", "raw", None, None)], &[]);
        assert_eq!(unknown["estimatedRows"], Value::Null);
        assert_eq!(unknown["summary"], "A: raw rows");
    }

    #[test]
    fn thousands_are_separated_as_python_separates_them() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(12_345_678), "12,345,678");
    }
}
