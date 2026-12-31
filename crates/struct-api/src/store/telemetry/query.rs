//! Answering a query document as the hosted query route answers it (`telemetry_routes.query_telemetry`
//! and the `query_struct_telemetry` tool, `QueryStructTelemetryTool._run`).
//!
//! [`answer_document`] checks the document as the tool does (`_validate`): the names it uses are
//! looked up within 2 seconds ([`super::names`]), and `validate_condition` checks it against what
//! the lookups found (struct-ql's port); a name that couldn't be checked is listed in
//! `namesUnchecked`, and the document runs anyway. A document that needs fixing answers `ok: false`
//! with the errors; a monitor answers that this route runs query documents. A query document runs
//! with struct-ql's query engine (`QueryRun`), read by read: the rollup catalog (three reads, kept
//! 60 seconds), every read under the 60-second budget (each read's `max_execution_time` capped at the
//! time left), with the installation's Observation encodings when the telemetry has a source of
//! them ([`super::encodings`]: the engine reads the version and the encodings, reads typed records
//! beside today's rows, and runs again when the version changed meanwhile), then `plan`: one entry
//! per query and way it was read ([`super::plan`]), what of its range is older than the telemetry
//! holds, and each read's row estimate ([`super::estimate`]). A filter that reads a named set
//! (`IN catalog('<name>')`) reads the members the telemetry was given on the server clock's UTC
//! date, as the evaluator reads them ([`super::named_sets`]). A
//! `ConditionError` of the run is `ok: false` with its text and no plan; a read that failed is
//! `error`, with the plan; a read ClickHouse refused for capacity is `503 telemetry_query_busy`. The
//! call stops after 60 seconds with the hosted route's 504.
//!
//! Answered `501 not_built_yet` instead, before anything is read but the name lookups: a document
//! the hosted models refuse in a way this server can't word as they do (`struct_ql::validate`, which
//! includes the rare trace operators whose syntax error it can't word as the hosted parser does), a
//! filter the parser has no tree for, a range anchored to a deployment (this server records no
//! deployments), a named set on a date this build holds no members for, and what the query engine
//! refuses as unsupported. A document whose trace operators pass their checks is answered `ok: false`,
//! as the hosted route answers it: the query engine doesn't run trace operators.
//!
//! A dashboard viewer's read ([`answer_dashboard_document`], the open core's dashboard-read
//! operation) is answered the same way, with what the hosted route changes for a read marked
//! `dashboard`: its name lookups start but none is waited for, so a name not answered yet is
//! `pending`; the run's own reads go through the reader it is given for them, under the dashboard
//! read budget it is given (each statement's limits by the signal it reads, and the whole call the
//! budget's seconds from when the read started, its catalog read and its waits for room included;
//! the standard budget, [`struct_ql::limits::DASHBOARD_READ_BUDGET`], is 10 seconds and 10,000,000
//! rows read a statement and 15 seconds in all); a time series with more buckets per series than a
//! dashboard draws is read at a wider step (`stepWidened`); a read the budget stopped answers
//! `error` and `budgetStop`; no row estimate runs, so every `estimatedRows` is null; and the plan
//! adds `readRows`, the rows ClickHouse reported the run's reads read, and on each entry that read a
//! rollup `rollupsFrom`. Its rollup catalog, name lookups and the first hour each rollup holds are
//! read by the telemetry's own reader, and share its caches; a cold catalog's three reads and the
//! first-hour reads carry the budget's limits, their rows included, within what is left of the
//! call. A kept catalog is read again by no one, and a catalog read the budget stops is the read's
//! stop and keeps nothing ([`super::rollup_cache`]).

mod panels;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::header::{HeaderValue, RETRY_AFTER};
use http::StatusCode;
use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::Serialize;
use serde_json::Value;
use struct_ql::compile::runner::PlannedRead;
use struct_ql::contract::{QueryDoc, ResultKind, Signal};
use struct_ql::dashboards::variables::{bind_query_variables, BindError, Selection};
use struct_ql::errors::{Fail, Refusal};
use struct_ql::limits::{
    budget_stop, deadline_settings, time_budget_error, BudgetLimit, ReadBudget,
    CONDITION_TIME_BUDGET_SECONDS, DASHBOARD_SERIES_BUCKETS,
};
use struct_ql::pyfmt::format_g;
use struct_ql::results::{
    Measured, QueryAnswer, QueryAsk, QueryEnd, QueryOptions, QueryReply, QueryRun, QueryStep,
    WidenedStep,
};
use struct_ql::rollups::{rollups_from, RollupSpec, Routing, RAW};
use struct_ql::scope::ReadScope;
use struct_ql::validate::{catalog_lookups, validate_condition, Catalog, Document, Validation};
use struct_ql::{
    ConditionError, Json, Parser, ReadError, ReadOutcome, ReadRequest, ReadSummary, RowValue,
    TextParser, Timestamp,
};
use tokio::time::Instant;

use super::encodings::{due_by, version_due_by, Unread};
use super::estimate::{
    estimate_reads, read_statements, thousands, walk_estimates, ESTIMATE_TIME_BUDGET_SECONDS,
};
use super::named_sets;
use super::names::{NamesUnchecked, NAME_CHECK_SECONDS};
use super::plan::{first_held_under, query_plan, reaches};
use super::rollup_cache::CatalogStop;
use super::{Telemetry, TelemetryReader};
use crate::error::ApiError;
use crate::time::Clock;

/// How long the whole call may take (`CLICKHOUSE_MONITOR_TOOL_TIMEOUT_SECONDS`), past which the
/// hosted route answers 504.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Seconds of the call's time kept for the answer after its row estimates
/// (`telemetry._PROBE_ANSWER_SECONDS`).
const ANSWER_SECONDS: f64 = 2.0;
const KIND_REFUSAL: &str = "kind: this tool runs query documents; write kind \"query\" with a \
     range and a result (a monitor's window and detect belong in probe_condition)";
const BUSY_MESSAGE: &str = "Struct's telemetry reads are busy right now. Try again in 5 seconds.";

/// The members of the named sets `queries` read, on `now`'s date, or why they can't be read.
fn named_set_members(
    telemetry: &Telemetry,
    queries: &[struct_ql::contract::Query],
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Result<std::collections::HashMap<String, Vec<String>>, String> {
    named_sets::of_queries(telemetry.named_sets(), queries, now, parser)
}

/// A refusal's lines, naming the sets this telemetry holds.
fn presented_lines(telemetry: &Telemetry, lines: Vec<String>) -> Vec<String> {
    named_sets::presented_lines(telemetry.named_sets(), lines)
}

/// A refusal the language raised, naming the sets this telemetry holds.
fn presented_error(telemetry: &Telemetry, error: ConditionError) -> ConditionError {
    named_sets::presented_error(telemetry.named_sets(), error)
}

/// The one parser every query shares, with its caches.
fn parser() -> Arc<dyn Parser> {
    static PARSER: OnceLock<Arc<dyn Parser>> = OnceLock::new();
    PARSER.get_or_init(TextParser::shared).clone()
}

fn not_built(what: impl std::fmt::Display) -> ApiError {
    ApiError::typed(
        StatusCode::NOT_IMPLEMENTED,
        "not_built_yet",
        format!("This server does not do this yet: {what}"),
    )
}

/// A query's filter, re-printed with explicit parentheses, by query name.
pub struct ParsedFilters(Vec<(String, String)>);

impl Serialize for ParsedFilters {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, filter) in &self.0 {
            map.serialize_entry(name, filter)?;
        }
        map.end()
    }
}

/// A run's result as the hosted answer writes it: maps in order, NaN and the infinities as null.
pub struct ResultValue(pub(crate) RowValue);

impl Serialize for ResultValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn write<S: Serializer>(value: &RowValue, serializer: S) -> Result<S::Ok, S::Error> {
            struct Item<'a>(&'a RowValue);
            impl Serialize for Item<'_> {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    write(self.0, serializer)
                }
            }
            match value {
                RowValue::Null => serializer.serialize_none(),
                RowValue::Bool(b) => serializer.serialize_bool(*b),
                RowValue::Int(i) => serializer.serialize_i128(*i),
                RowValue::Float(f) if f.is_finite() => serializer.serialize_f64(*f),
                RowValue::Float(_) => serializer.serialize_none(),
                RowValue::Str(s) | RowValue::Decimal(s) => serializer.serialize_str(s),
                RowValue::DateTime(at) => serializer.serialize_str(&at.iso_us()),
                RowValue::Bytes(bytes) => serializer.serialize_str(&String::from_utf8_lossy(bytes)),
                RowValue::Array(items) => {
                    let mut seq = serializer.serialize_seq(Some(items.len()))?;
                    for item in items {
                        seq.serialize_element(&Item(item))?;
                    }
                    seq.end()
                }
                RowValue::Map(entries) => {
                    let mut map = serializer.serialize_map(Some(entries.len()))?;
                    for (key, item) in entries {
                        map.serialize_entry(key, &Item(item))?;
                    }
                    map.end()
                }
            }
        }
        write(&self.0, serializer)
    }
}

/// A document as it was sent, its objects' keys in their order.
pub struct Ordered(Json);

impl Serialize for Ordered {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        fn write<S: Serializer>(value: &Json, serializer: S) -> Result<S::Ok, S::Error> {
            struct Item<'a>(&'a Json);
            impl Serialize for Item<'_> {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    write(self.0, serializer)
                }
            }
            match value {
                Json::Null => serializer.serialize_none(),
                Json::Bool(b) => serializer.serialize_bool(*b),
                Json::Int(i) => serializer.serialize_i128(*i),
                Json::Float(f) => serializer.serialize_f64(*f),
                Json::Str(s) => serializer.serialize_str(s),
                Json::Array(items) => {
                    let mut seq = serializer.serialize_seq(Some(items.len()))?;
                    for item in items {
                        seq.serialize_element(&Item(item))?;
                    }
                    seq.end()
                }
                Json::Object(items) => {
                    let mut map = serializer.serialize_map(Some(items.len()))?;
                    for (key, item) in items {
                        map.serialize_entry(key, &Item(item))?;
                    }
                    map.end()
                }
            }
        }
        write(&self.0, serializer)
    }
}

/// The route's answer, `TelemetryQueryResponse`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResponse {
    ok: bool,
    errors: Vec<String>,
    parsed_filters: Option<ParsedFilters>,
    eval_time: Option<String>,
    range: Option<Value>,
    result: Option<ResultValue>,
    plan: Option<Value>,
    error: Option<String>,
    /// `budgetStop` and `stepWidened`, set only on a dashboard viewer's read
    /// ([`answer_dashboard_document`]): the dashboard read budget stopped it, or its time series was
    /// read at a wider step. Null on every other read, as the hosted route answers one.
    budget_stop: Option<BudgetStop>,
    step_widened: Option<StepWidened>,
    bound_document: Option<Ordered>,
    names_unchecked: Option<NamesUnchecked>,
}

/// `TelemetryQueryBudgetStop`: which limit of the dashboard read budget stopped a dashboard
/// viewer's read, and the same message as the answer's `error`.
#[derive(Serialize)]
pub struct BudgetStop {
    code: &'static str,
    limit: &'static str,
    message: String,
}

impl BudgetStop {
    /// `_budget_message`: what a dashboard card says for a read `budget` stopped at `limit`.
    fn of(budget: &ReadBudget, limit: BudgetLimit) -> BudgetStop {
        let reached = match limit {
            BudgetLimit::Rows => format!(
                "the dashboard limit of {} rows read per statement",
                thousands(budget.statement_rows)
            ),
            BudgetLimit::Time => format!(
                "the dashboard time limit: {} s per statement, {} s in all",
                format_g(budget.statement_seconds),
                format_g(budget.call_seconds)
            ),
        };
        BudgetStop {
            code: "telemetry_query_over_budget",
            limit: limit.as_str(),
            message: format!(
                "This read stopped at {reached}. Narrow the time range or the filter."
            ),
        }
    }
}

/// `TelemetryQueryStepWidened`: the step a dashboard viewer's time series was read at instead of
/// its document's, and the buckets per series the document's step gives over the range.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepWidened {
    step: String,
    requested_step: String,
    requested_buckets: i64,
}

impl StepWidened {
    fn of(widened: &WidenedStep) -> StepWidened {
        StepWidened {
            step: widened.step.clone(),
            requested_step: widened.requested.clone(),
            requested_buckets: widened.buckets,
        }
    }
}

/// `_stopped`: a dashboard viewer's read stopped at `budget`'s `limit`: `error` says which limit,
/// in that budget's numbers, and what to narrow, and `budgetStop` is the typed reason the viewer
/// recognises.
fn stopped(response: &mut QueryResponse, budget: &ReadBudget, limit: BudgetLimit) {
    let stop = BudgetStop::of(budget, limit);
    response.error = Some(stop.message.clone());
    response.budget_stop = Some(stop);
}

/// `_sanitize_clickhouse_error`: a failure's text without the client's URL and the server's
/// version at its end.
fn sanitized(message: &str) -> String {
    let mut text = message.trim_end();
    if text.ends_with(')') {
        if let Some(start) = text.rfind("(for url ") {
            if !text[start..].trim_end_matches(')').contains(')') {
                text = text[..start].trim_end();
            }
        }
    }
    if text.ends_with("))") {
        if let Some(start) = text.rfind("(version ") {
            let inner = &text[start + "(version ".len()..text.len() - 2];
            if inner.matches('(').count() == 1 && !inner.contains(')') {
                text = text[..start].trim_end();
            }
        }
    }
    text.trim().to_string()
}

/// How a run ended, every read it planned (`capture_plans`), everything it asked for in order (each
/// read as asked, before the budget capped its time; `None` for an encodings ask, which the plans'
/// read indices count too), whether its last failed read was refused for capacity, and what a log
/// line says of that failure ([`super::QueryReadError::logged`]): never ClickHouse's words, which the
/// answer carries.
pub(crate) struct Ran {
    pub(crate) end: QueryEnd,
    pub(crate) planned: Vec<PlannedRead>,
    asked: Vec<Option<ReadRequest>>,
    busy: bool,
    logged: Option<String>,
    /// The step a time series was read at when it was wider than asked.
    widened: Option<Box<WidenedStep>>,
    /// What ClickHouse reported for the run's reads, added up; kept only under a read budget.
    summary: Option<ReadSummary>,
    /// Which limit of the read budget stopped the run, if one did.
    stop: Option<BudgetLimit>,
}

/// `run_query_document(doc, eval_time=now, catalog=catalog, budget_seconds=budget_seconds)`, for a
/// caller that reads a document's result its own way: the document run read by read under its own
/// budget, over the rollups in `catalog` (none: raw rows only), with the members of the named sets
/// it reads and the installation's Observation encodings when the telemetry has a source of them.
/// Refused as the query route refuses what the engine can't run.
pub(crate) async fn run_document(
    telemetry: &Telemetry,
    installation: &str,
    doc: QueryDoc,
    now: DateTime<Utc>,
    catalog: Vec<RollupSpec>,
    budget_seconds: f64,
) -> Result<Ran, ApiError> {
    let named_sets = named_sets::of_queries(telemetry.named_sets(), &doc.queries, now, &*parser())
        .map_err(|reason| not_built(format_args!("{reason}.")))?;
    let now = Timestamp::from_unix_micros(now.timestamp_micros()).ok_or_else(ApiError::internal)?;
    let routing = Routing { catalog, now };
    let scope = telemetry.scope().clone();
    let ran = run(
        telemetry,
        installation,
        scope,
        doc,
        now,
        QueryOptions {
            named_sets,
            rollups: Some(routing),
            ..QueryOptions::default()
        },
        budget_seconds,
        None,
        None,
    )
    .await?;
    super::rollup_log::plans(&ran.planned);
    Ok(ran)
}

/// The document's run, read by read, with `options` (the members of the named sets it reads, the
/// rollups and any read budget) and the installation's Observation encodings when the telemetry has
/// a source of them, under `budget_seconds` or until `deadline` when one is given. A dashboard
/// viewer's read gives `lane`, the reader of the run's own reads (else the telemetry's reader reads
/// them), a stop at its call's time keeps what the run read before it, and a raise straight after a
/// read its budget stopped is that stop ([`run_stop`]).
#[allow(clippy::too_many_arguments)]
async fn run(
    telemetry: &Telemetry,
    installation: &str,
    scope: ReadScope,
    doc: QueryDoc,
    now: Timestamp,
    mut options: QueryOptions,
    budget_seconds: f64,
    deadline: Option<Instant>,
    lane: Option<&dyn TelemetryReader>,
) -> Result<Ran, ApiError> {
    let reader = lane.unwrap_or(telemetry.reader.as_ref());
    let viewer = lane.is_some();
    let encodings = telemetry.encodings();
    options.encodings = encodings.is_some();
    let budget = options.budget;
    let mut query = QueryRun::new(doc, now, scope, installation, options, parser());
    let deadline =
        deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs_f64(budget_seconds));
    let budget_error = || ReadError {
        message: time_budget_error(budget_seconds),
        type_name: "ConditionTimeBudgetError".into(),
    };
    // An encodings read past the budget raises the budget's own error (`_encodings_read`): the
    // document's error, with no plan. A dashboard viewer's read stops at its time limit instead,
    // with a plan of every read the run planned before the stop (`capture_plans`) and what those
    // reads reported.
    let past_budget =
        |planned: Vec<PlannedRead>, asked: Vec<Option<ReadRequest>>, total: Option<ReadSummary>| {
            Ran {
                end: QueryEnd::Raised(struct_ql::ConditionError::new(
                    time_budget_error(budget_seconds),
                    "",
                )),
                planned: if viewer { planned } else { Vec::new() },
                asked,
                busy: false,
                logged: None,
                widened: None,
                summary: total.filter(|_| viewer),
                stop: budget.map(|_| BudgetLimit::Time),
            }
        };
    // Under a read budget: what the reads reported so far, and whether the last read's failure was
    // a stop at one of the budget's limits.
    let mut total: Option<ReadSummary> = None;
    let mut last_stop = Ok(None);
    // Whether the last read that failed was refused for capacity, and what a log line says of it.
    let mut last_failure_busy = false;
    let mut last_failure_logged: Option<String> = None;
    let mut asked: Vec<Option<ReadRequest>> = Vec::new();
    // The encoding version the run's last version ask was answered with.
    let mut version = 0;
    // What is left of the budget as an answer goes back: a raw result ordered by time sizes its
    // windows by it (`struct_ql::windows`).
    let measured = |summary: Option<ReadSummary>| Measured {
        summary,
        time_left: Some(
            deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64(),
        ),
    };
    let mut step = query.start();
    loop {
        step = match step {
            QueryStep::NeedRead(mut request) => {
                asked.push(Some(request.clone()));
                let left = deadline.saturating_duration_since(Instant::now());
                let mut summary = None;
                let outcome = match deadline_settings(
                    &request.settings,
                    left.as_secs_f64(),
                    budget_seconds,
                ) {
                    Err(_) => ReadOutcome::Failed(budget_error()),
                    Ok(settings) => {
                        request.settings = settings;
                        match tokio::time::timeout(left, reader.query_summarized(&request)).await {
                            Err(_) => ReadOutcome::Failed(budget_error()),
                            Ok(Ok((rows, said))) => {
                                summary = said;
                                ReadOutcome::Rows(rows)
                            }
                            Ok(Err(failure)) => {
                                last_failure_busy = failure.busy;
                                last_failure_logged = Some(failure.logged);
                                ReadOutcome::Failed(failure.error)
                            }
                        }
                    }
                };
                if let ReadOutcome::Failed(e) = &outcome {
                    if e.type_name == "ConditionTimeBudgetError" {
                        last_failure_busy = false;
                        last_failure_logged = Some(e.message.clone());
                    }
                }
                if budget.is_some() {
                    last_stop = match &outcome {
                        ReadOutcome::Failed(error) => budget_stop(error, Some(&request.settings)),
                        ReadOutcome::Rows(_) => Ok(None),
                    };
                    if let Some(said) = summary {
                        total = Some(match total {
                            None => said,
                            Some(old) => ReadSummary {
                                read_rows: old.read_rows.saturating_add(said.read_rows),
                                read_bytes: old.read_bytes.saturating_add(said.read_bytes),
                                elapsed_ns: old.elapsed_ns.saturating_add(said.elapsed_ns),
                            },
                        });
                    }
                }
                query.resume_measured(QueryAnswer::Read(outcome), measured(summary))
            }
            // A raw result's walk asks once how much the rest of its range reads; no planned read.
            // It waits for room at the login's query cap as the run's reads do, under the call's
            // `room::answer_by` (`answer_document`).
            QueryStep::Need(QueryAsk::Estimate(statements)) => {
                // A dashboard viewer's stop is the failed read straight before the end, if any.
                if viewer {
                    last_stop = Ok(None);
                }
                asked.push(None);
                let estimates = walk_estimates(reader, statements, deadline, budget_seconds).await;
                query.resume_measured(
                    QueryAnswer::Reply(QueryReply::Estimates {
                        rows: estimates.0,
                        elapsed_ns: estimates.1,
                    }),
                    measured(None),
                )
            }
            // The encodings' reads are due by the run's deadline: one past it raises the budget's
            // error, one that fails answers the failure's class, which the run words as
            // `ENCODINGS_UNAVAILABLE`.
            QueryStep::Need(QueryAsk::EncodingVersion) if encodings.is_some() => {
                last_stop = Ok(None);
                let Some(source) = encodings else {
                    return Err(ApiError::internal());
                };
                asked.push(None);
                let reply = match version_due_by(source, deadline).await {
                    Err(Unread::Late) => return Ok(past_budget(query.planned(), asked, total)),
                    Ok(read) => {
                        version = read;
                        QueryReply::EncodingVersion(read)
                    }
                    Err(Unread::Failed(class)) => {
                        last_failure_logged = Some(class.clone());
                        QueryReply::Failed(class)
                    }
                };
                query.resume_measured(QueryAnswer::Reply(reply), measured(None))
            }
            QueryStep::Need(QueryAsk::Encodings) if encodings.is_some() => {
                last_stop = Ok(None);
                let Some(source) = encodings else {
                    return Err(ApiError::internal());
                };
                asked.push(None);
                let source = source.clone();
                let read = async move { source.query_encodings(version).await };
                let reply = match due_by(deadline, read).await {
                    Err(Unread::Late) => return Ok(past_budget(query.planned(), asked, total)),
                    Ok(reply) => reply,
                    Err(Unread::Failed(class)) => {
                        last_failure_logged = Some(class.clone());
                        QueryReply::Failed(class)
                    }
                };
                query.resume_measured(QueryAnswer::Reply(reply), measured(None))
            }
            QueryStep::Need(ask) => {
                // No deployment lookup is given, and the encodings only with a source, so the
                // engine asks for neither otherwise.
                tracing::error!(?ask, "a query run asked for what it was not given");
                return Err(ApiError::internal());
            }
            QueryStep::Done(outcome) => {
                // The final check: the work after the last read counts toward the budget too.
                let late =
                    matches!(outcome.end, QueryEnd::Result { .. }) && Instant::now() >= deadline;
                let stop = if late {
                    budget.map(|_| BudgetLimit::Time)
                } else {
                    run_stop(&outcome.end, viewer, last_stop)?
                };
                let end = if late {
                    QueryEnd::Raised(struct_ql::ConditionError::new(
                        time_budget_error(budget_seconds),
                        "",
                    ))
                } else {
                    outcome.end
                };
                return Ok(Ran {
                    end,
                    planned: outcome.planned,
                    asked,
                    busy: last_failure_busy,
                    logged: last_failure_logged,
                    widened: if late { None } else { outcome.widened },
                    summary: total,
                    stop,
                });
            }
            QueryStep::Refused(refusal) => {
                return Err(match refusal {
                    Refusal::Unsupported { feature } => {
                        not_built(format_args!("running a query document with {feature}."))
                    }
                    Refusal::NoTree { what, text } => not_built(format_args!(
                        "reading this {what} as the hosted API does: {text}"
                    )),
                    Refusal::Condition(error) => {
                        let end = QueryEnd::Raised(error);
                        return Ok(Ran {
                            stop: run_stop(&end, viewer, last_stop)?,
                            end,
                            planned: Vec::new(),
                            asked,
                            busy: false,
                            logged: None,
                            widened: None,
                            summary: total,
                        });
                    }
                    Refusal::Invalid { problem } => {
                        tracing::error!(%problem, "a query run stopped");
                        ApiError::internal()
                    }
                })
            }
        };
    }
}

/// Which limit of its read budget stopped a run that ended on time without a result: the stop of
/// its last step when that step was a read that failed (`last`, [`budget_stop`] of that read; `None`
/// after any other step). It counts for a failed end, and for a dashboard viewer's read (`viewer`)
/// also for a raise straight after that read: the run raised the read's error (Python's chain of
/// exceptions holds it), so the hosted route answers it as the budget's stop. Any other read
/// that raised has no stop.
fn run_stop(
    end: &QueryEnd,
    viewer: bool,
    last: Result<Option<BudgetLimit>, Refusal>,
) -> Result<Option<BudgetLimit>, ApiError> {
    match end {
        QueryEnd::Failed(_) => last,
        QueryEnd::Raised(_) if viewer => last,
        _ => Ok(None),
    }
    .map_err(|failure| unbuilt(Fail::Refused(failure)))
}

/// `bind_query_variables` over the shared parser: `document` with the dashboard variables'
/// `selections` bound into its filters, or why the hosted route refuses the binding. One whose answer
/// this server can't tell is `501 not_built_yet`.
pub fn bind_variables(
    document: &Json,
    selections: &[Selection],
) -> Result<Result<Json, BindError>, ApiError> {
    bind_query_variables(document, selections, &*parser()).map_err(unbuilt)
}

/// Why a document can't be answered as the hosted route answers it, as `501 not_built_yet`.
fn unbuilt(fail: Fail) -> ApiError {
    match fail {
        Fail::Refused(Refusal::Unsupported { feature }) => not_built(format_args!("{feature}.")),
        Fail::Refused(Refusal::NoTree { what, text }) => not_built(format_args!(
            "reading this {what} as the hosted API does: {text}"
        )),
        Fail::Refused(Refusal::Invalid { problem }) => {
            tracing::error!(%problem, "checking a query document stopped");
            ApiError::internal()
        }
        other => {
            tracing::error!(?other, "checking a query document failed");
            ApiError::internal()
        }
    }
}

/// Seconds the call's row estimates and history reads may spend (`telemetry._estimate_seconds`):
/// what is left of its 60 seconds after `elapsed`, less [`ANSWER_SECONDS`] for the answer.
fn estimate_seconds(elapsed: f64) -> f64 {
    CALL_TIMEOUT.as_secs_f64() - elapsed - ANSWER_SECONDS
}

fn seconds_since(clock: &dyn Clock, started: DateTime<Utc>) -> f64 {
    (clock.now() - started)
        .num_microseconds()
        .map_or(f64::MAX, |us| us as f64 / 1e6)
}

/// `_validate`: the document checked against the names it uses, each looked up within `wait`,
/// with the names that couldn't be checked.
async fn checked(
    telemetry: &Telemetry,
    json: &Json,
    wait: Duration,
) -> Result<(Validation, Option<NamesUnchecked>), ApiError> {
    let parser = parser();
    let lookups = catalog_lookups(json, &*parser).map_err(unbuilt)?;
    let (catalog, names_unchecked) = if lookups.is_empty() {
        (None, None)
    } else {
        let check = telemetry.names().check(&lookups, wait).await;
        let unchecked = (!check.unchecked.is_empty()).then(|| NamesUnchecked::of(&check.unchecked));
        (Some(check.catalog), unchecked)
    };
    let validation =
        validate_condition(json, catalog.as_ref().map(|c| c as &dyn Catalog), &*parser)
            .map_err(unbuilt)?;
    Ok((validation, names_unchecked))
}

/// A dashboard viewer's read: the reader of its run's own reads, the dashboard read budget it runs
/// under, and when that budget ends.
struct DashboardRead<'a> {
    lane: &'a dyn TelemetryReader,
    budget: ReadBudget,
    deadline: Instant,
}

/// `_add_rollups_from`: each plan entry that read a rollup gets `rollupsFrom`, from when the
/// rollups it read hold its query's data ([`rollups_from`]), so a dashboard viewer knows before a
/// wider read whether rollups serve it. An entry of a query the document doesn't name, or whose
/// rollups hold none of it, gets none.
fn add_rollups_from(
    plan: &mut Value,
    queries: &[struct_ql::contract::Query],
    rollups: &[RollupSpec],
    now: Timestamp,
    scope: &ReadScope,
) -> Result<(), ApiError> {
    let Some(items) = plan.get_mut("queries").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for item in items {
        let used: Vec<&str> = item
            .get("segments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|segment| segment.get("source").and_then(Value::as_str))
            .filter(|source| *source != RAW)
            .collect();
        let query = item
            .get("query")
            .and_then(Value::as_str)
            .and_then(|name| queries.iter().find(|query| query.name == name));
        let Some(query) = query.filter(|_| !used.is_empty()) else {
            continue;
        };
        let read: Vec<RollupSpec> = rollups
            .iter()
            .filter(|spec| used.contains(&spec.name.as_str()))
            .cloned()
            .collect();
        let held = rollups_from(query, &read, now, &*parser(), &scope.words).map_err(unbuilt)?;
        if let (Some(held), Value::Object(item)) = (held, item) {
            item.insert(
                "rollupsFrom".into(),
                Value::String(held.isoformat().replace("+00:00", "Z")),
            );
        }
    }
    Ok(())
}

/// The answer to a run that raised `error`. A dashboard viewer's read its budget stopped (`stop`,
/// the limit and the budget) has a fine document: `error` and `budgetStop` say which limit, and the
/// answer goes on to its plan (`false`). Any other raise is the document's to fix: `ok: false` with
/// the error and no plan, the answer complete (`true`).
fn raised(
    telemetry: &Telemetry,
    response: &mut QueryResponse,
    error: ConditionError,
    stop: Option<(BudgetLimit, ReadBudget)>,
) -> bool {
    match stop {
        Some((limit, budget)) => {
            stopped(response, &budget, limit);
            false
        }
        None => {
            response.ok = false;
            response.errors = vec![presented_error(telemetry, error).to_string()];
            true
        }
    }
}

/// The tool's answer (`QueryStructTelemetryTool._run`) for a document, its `boundDocument` set; a
/// dashboard viewer's read's when `dashboard` is given.
async fn answer(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    installation: &str,
    json: Json,
    dashboard: Option<DashboardRead<'_>>,
) -> Result<QueryResponse, ApiError> {
    let started = clock.now();
    // `_validate`: the names the check looks up, each within 2 seconds; a dashboard viewer's read
    // waits for none.
    let wait = match dashboard {
        Some(_) => Duration::ZERO,
        None => Duration::from_secs_f64(NAME_CHECK_SECONDS),
    };
    let (validation, names_unchecked) = checked(telemetry, &json, wait).await?;
    let mut response = QueryResponse {
        ok: validation.ok,
        errors: presented_lines(telemetry, validation.errors),
        parsed_filters: (!validation.parsed_filters.is_empty())
            .then_some(ParsedFilters(validation.parsed_filters)),
        eval_time: None,
        range: None,
        result: None,
        plan: None,
        error: None,
        budget_stop: None,
        step_widened: None,
        bound_document: Some(Ordered(json)),
        names_unchecked,
    };
    let doc = match validation.document {
        _ if !validation.ok => return Ok(response),
        Some(Document::Query(doc)) => doc,
        Some(Document::Monitor(_)) => {
            response.ok = false;
            response.errors = vec![KIND_REFUSAL.into()];
            return Ok(response);
        }
        None => {
            tracing::error!("a valid document came back without its model");
            return Err(ApiError::internal());
        }
    };
    if doc.range.deployment.is_some() {
        return Err(not_built(
            "ranges anchored to a deployment: this server records no deployments.",
        ));
    }
    let now = clock.now();
    let named_sets = named_set_members(telemetry, &doc.queries, now, &*parser())
        .map_err(|reason| not_built(format_args!("{reason}.")))?;
    let now_ts =
        Timestamp::from_unix_micros(now.timestamp_micros()).ok_or_else(ApiError::internal)?;
    // The reader's scope: for one installation's tables no read setting names a share of them,
    // typed records carry no share attribute, no attribute is held back, and the catalog reads name
    // the reader's database.
    let scope = telemetry.scope().clone();
    let signals: Vec<(String, Signal)> = doc
        .queries
        .iter()
        .map(|q| (q.name.clone(), q.signal))
        .collect();
    let queries = match dashboard {
        Some(_) => doc.queries.clone(),
        None => Vec::new(),
    };
    // The planner reads the same clock: it decides which rollups still hold the range.
    // A trace without query inputs reads raw spans only. Keep the catalog when
    // the document also names queries, since their dependencies may use rollups. A dashboard
    // viewer's read reads it always, under its budget and within its call: a catalog read the
    // budget stops is the read's stop, and no plan entry.
    let rollups = match &dashboard {
        Some(marked) => match telemetry
            .rollup_catalog_within(&marked.budget, marked.deadline)
            .await
        {
            Ok(rollups) => rollups,
            Err(CatalogStop::Unreadable(refusal)) => return Err(unbuilt(Fail::Refused(refusal))),
            Err(CatalogStop::Budget(limit)) => {
                stopped(&mut response, &marked.budget, limit);
                let mut plan = query_plan(
                    &[],
                    &[],
                    &signals,
                    now_ts,
                    &BTreeMap::new(),
                    &scope.words.place,
                );
                plan["readRows"] = Value::Null;
                response.plan = Some(plan);
                return Ok(response);
            }
        },
        None if doc.result == ResultKind::Trace && doc.queries.is_empty() => Vec::new(),
        None => telemetry.rollup_catalog().await,
    };
    let routing = Routing {
        catalog: rollups.clone(),
        now: now_ts,
    };
    // A dashboard viewer's read runs under its budget, its time series no wider than a dashboard
    // draws, and asks for no row estimate.
    let (options, budget_seconds, deadline, lane) = match &dashboard {
        Some(marked) => (
            QueryOptions {
                named_sets,
                rollups: Some(routing),
                window_estimates: false,
                budget: Some(marked.budget),
                series_buckets: Some(DASHBOARD_SERIES_BUCKETS),
                ..QueryOptions::default()
            },
            marked.budget.call_seconds,
            Some(marked.deadline),
            Some(marked.lane),
        ),
        None => (
            QueryOptions {
                named_sets,
                rollups: Some(routing),
                ..QueryOptions::default()
            },
            CONDITION_TIME_BUDGET_SECONDS,
            None,
            None,
        ),
    };
    let ran = run(
        telemetry,
        installation,
        scope.clone(),
        doc,
        now_ts,
        options,
        budget_seconds,
        deadline,
        lane,
    )
    .await?;
    let viewer = dashboard.as_ref().map(|marked| marked.budget);
    super::rollup_log::plans(&ran.planned);
    response.ok = true;
    match ran.end {
        QueryEnd::Result {
            value,
            eval_time,
            range,
        } => {
            response.eval_time = Some(eval_time.isoformat());
            response.result = Some(ResultValue(value));
            if viewer.is_some() {
                response.step_widened = ran.widened.as_deref().map(StepWidened::of);
            }
            if range.is_some() {
                // Only a range anchored to a deployment has one, and those are refused above.
                tracing::error!("a query run anchored a range it was not asked to");
                return Err(ApiError::internal());
            }
        }
        QueryEnd::Raised(error) => {
            if raised(telemetry, &mut response, error, ran.stop.zip(viewer)) {
                return Ok(response);
            }
        }
        QueryEnd::Failed(text) => {
            if ran.busy {
                return Err(ApiError::typed(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "telemetry_query_busy",
                    BUSY_MESSAGE,
                )
                .with_header(RETRY_AFTER, HeaderValue::from(5u32)));
            }
            // The answer carries the failure as the hosted API's does, ClickHouse's words
            // included; the log line says only what failed.
            let logged = ran.logged.as_deref().unwrap_or(&text);
            tracing::warn!(error = %logged, "a query document could not run");
            match ran.stop.zip(viewer) {
                Some((limit, budget)) => stopped(&mut response, &budget, limit),
                None => response.error = Some(sanitized(&text)),
            }
        }
    }
    // What the telemetry no longer holds of each read's range, before the estimates: it decides
    // whether the answer is complete, an estimate only what it cost. A dashboard viewer's reads
    // of it carry the read budget's limits, within what is left of its call.
    let mut held = BTreeMap::new();
    let reaches = reaches(&ran.planned, &signals, now_ts);
    if response.error.is_none() && !reaches.is_empty() {
        let mut left = estimate_seconds(seconds_since(clock.as_ref(), started));
        if let Some(marked) = &dashboard {
            left = left.min(
                marked
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64(),
            );
        }
        if left >= 1.0 {
            held = first_held_under(
                clock.clone(),
                telemetry.reader.as_ref(),
                &scope,
                &rollups,
                &reaches,
                left.min(ESTIMATE_TIME_BUDGET_SECONDS),
                viewer.as_ref(),
            )
            .await;
        }
    }
    // Each read's row estimate, in what is left of the call: advisory, it never costs the answer.
    // A dashboard viewer's read runs none.
    let mut estimates = Vec::new();
    let left = estimate_seconds(seconds_since(clock.as_ref(), started));
    if viewer.is_none() && !ran.planned.is_empty() && left >= 1.0 {
        estimates = estimate_reads(
            clock.clone(),
            telemetry.reader.as_ref(),
            &read_statements(&ran.planned, &ran.asked),
            left.min(ESTIMATE_TIME_BUDGET_SECONDS),
        )
        .await;
    }
    let mut plan = query_plan(
        &ran.planned,
        &estimates,
        &signals,
        now_ts,
        &held,
        &scope.words.place,
    );
    if viewer.is_some() {
        plan["readRows"] = serde_json::json!(ran.summary.map(|said| said.read_rows));
        add_rollups_from(&mut plan, &queries, &rollups, now_ts, &scope)?;
    }
    response.plan = Some(plan);
    Ok(response)
}

/// Answer `document` for `installation` (what a result's cursor is bound to), at `clock`'s time, as
/// the hosted query route answers it. The call stops after 60 seconds with the hosted route's 504
/// (a read of the encodings still waiting then is left to end at the run's deadline in the store:
/// [`super::encodings::due_by`]). The document is read in its own order (`struct_ql::Json`): an
/// object's keys keep it, as the hosted checks list unknown keys and the answer echoes the
/// document.
pub async fn answer_document(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    installation: &str,
    document: Json,
) -> Result<QueryResponse, ApiError> {
    // The document's reads wait for room at the login's query cap only while the call's 60 seconds
    // still leave a whole query to run.
    let ends = tokio::time::Instant::now() + CALL_TIMEOUT;
    tokio::time::timeout(
        CALL_TIMEOUT,
        super::room::answer_by(ends, answer(telemetry, clock, installation, document, None)),
    )
    .await
    .map_err(|_| timed_out())?
}

/// [`answer_document`] for a dashboard viewer's read (a request marked `dashboard`), as the hosted
/// route answers one: the open core's dashboard-read operation (module docs). Its run's own reads
/// go through `lane`, which must read the telemetry's own scope; everything else it reads, the
/// telemetry reads, with its caches. It runs under `budget`, counted from `started`, when the read
/// began: the call stops the budget's call seconds after it, and its reads wait for room at their
/// login's query cap only while that still leaves one whole statement of the budget to run (under
/// the standard budget, [`struct_ql::limits::DASHBOARD_READ_BUDGET`], 15 seconds and 10: until 5
/// seconds after the read began). A budget whose seconds or rows aren't positive is the caller's
/// fault, answered 500 with nothing read: ClickHouse would take a limit of 0 for none.
pub(crate) async fn answer_dashboard_document(
    telemetry: &Telemetry,
    lane: &dyn TelemetryReader,
    budget: ReadBudget,
    clock: Arc<dyn Clock>,
    installation: &str,
    document: Json,
    started: Instant,
) -> Result<QueryResponse, ApiError> {
    if lane.scope() != telemetry.scope() {
        tracing::error!(
            "a dashboard read was given a reader of another scope than its telemetry's"
        );
        return Err(ApiError::internal());
    }
    let seconds = |value: f64| {
        (value > 0.0)
            .then(|| Duration::try_from_secs_f64(value).ok())
            .flatten()
    };
    let deadline =
        seconds(budget.deadline_seconds(None)).and_then(|call| started.checked_add(call));
    let (Some(deadline), Some(statement), true) = (
        deadline,
        seconds(budget.statement_seconds),
        budget.statement_rows > 0,
    ) else {
        tracing::error!("a dashboard read was given a budget without positive seconds and rows");
        return Err(ApiError::internal());
    };
    let marked = DashboardRead {
        lane,
        budget,
        deadline,
    };
    tokio::time::timeout(
        CALL_TIMEOUT,
        super::room::answer_by_leaving(
            deadline,
            statement,
            answer(telemetry, clock, installation, document, Some(marked)),
        ),
    )
    .await
    .map_err(|_| timed_out())?
}

/// The hosted route's 504 for a call past its 60 seconds.
fn timed_out() -> ApiError {
    ApiError::text(
        StatusCode::GATEWAY_TIMEOUT,
        "Tool 'query_struct_telemetry' timed out after 60s",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_ql::limits::DASHBOARD_READ_BUDGET;

    fn empty_response() -> QueryResponse {
        QueryResponse {
            ok: true,
            errors: Vec::new(),
            parsed_filters: None,
            eval_time: None,
            range: None,
            result: None,
            plan: None,
            error: None,
            budget_stop: None,
            step_widened: None,
            bound_document: None,
            names_unchecked: None,
        }
    }

    /// A raise straight after a read the budget stopped is a dashboard viewer's read's stop: 200
    /// with `error` and `budgetStop`, `ok` still true, as the hosted route answers it. The panel
    /// reader and the SLO reads, which aren't a viewer's, take no stop from a raise.
    #[test]
    fn a_raise_after_a_read_the_budget_stopped_is_a_dashboard_read_s_stop() {
        let error = ConditionError::new(
            "a query failed: Code: 158. DB::Exception: Limit for rows exceeded. (TOO_MANY_ROWS)",
            "",
        );
        let raise = QueryEnd::Raised(error.clone());
        let after_rows = || Ok(Some(BudgetLimit::Rows));
        assert_eq!(
            run_stop(&raise, true, after_rows()).unwrap(),
            Some(BudgetLimit::Rows)
        );
        assert_eq!(run_stop(&raise, false, after_rows()).unwrap(), None);
        let failed = QueryEnd::Failed("a query failed".into());
        for viewer in [true, false] {
            assert_eq!(
                run_stop(&failed, viewer, Ok(Some(BudgetLimit::Time))).unwrap(),
                Some(BudgetLimit::Time)
            );
        }

        let telemetry = Telemetry::for_cases(None).unwrap();
        let mut response = empty_response();
        let stop = run_stop(&raise, true, after_rows()).unwrap();
        let done = raised(
            &telemetry,
            &mut response,
            error,
            stop.zip(Some(DASHBOARD_READ_BUDGET)),
        );
        assert!(!done, "the answer goes on to its plan");
        let answer = serde_json::to_value(&response).unwrap();
        let message = "This read stopped at the dashboard limit of 10,000,000 rows read per \
                       statement. Narrow the time range or the filter.";
        assert_eq!(answer["ok"], serde_json::json!(true));
        assert_eq!(answer["errors"], serde_json::json!([]));
        assert_eq!(answer["error"], serde_json::json!(message));
        assert_eq!(
            answer["budgetStop"],
            serde_json::json!({"code": "telemetry_query_over_budget", "limit": "rows", "message": message})
        );
    }

    /// A raise with no read the budget stopped straight before it (the last step read rows, or
    /// was no read) is the document's to fix, for a dashboard viewer's read too: `ok: false` with
    /// the error and no `budgetStop`.
    #[test]
    fn a_raise_after_no_stopped_read_is_the_document_s_to_fix() {
        let error = ConditionError::new("unknown metric 'queue.depth'", "check the name");
        let raise = QueryEnd::Raised(error.clone());
        for viewer in [true, false] {
            assert_eq!(run_stop(&raise, viewer, Ok(None)).unwrap(), None);
        }
        let telemetry = Telemetry::for_cases(None).unwrap();
        let mut response = empty_response();
        assert!(raised(&telemetry, &mut response, error, None));
        let answer = serde_json::to_value(&response).unwrap();
        assert_eq!(answer["ok"], serde_json::json!(false));
        assert_eq!(answer["budgetStop"], Value::Null);
        assert_eq!(answer["error"], Value::Null);
        assert_eq!(answer["errors"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_failure_loses_the_client_url_and_the_server_version() {
        assert_eq!(
            sanitized("a query failed: Code: 60. DB::Exception: no table. (UNKNOWN_TABLE) (version 26.6.8.7 (official build))"),
            "a query failed: Code: 60. DB::Exception: no table. (UNKNOWN_TABLE)"
        );
        assert_eq!(
            sanitized("a query failed: boom (for url http://h:8123)"),
            "a query failed: boom"
        );
        assert_eq!(sanitized("a query failed: (x)"), "a query failed: (x)");
    }

    #[test]
    fn a_result_keeps_its_order_and_writes_nan_as_null() {
        let value = RowValue::Map(vec![
            ("z".into(), RowValue::Float(f64::NAN)),
            ("a".into(), RowValue::Int(i128::MAX)),
        ]);
        assert_eq!(
            serde_json::to_string(&ResultValue(value)).unwrap(),
            format!("{{\"z\":null,\"a\":{}}}", i128::MAX)
        );
    }
}
