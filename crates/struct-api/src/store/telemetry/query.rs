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
    budget_stop, deadline_settings, time_budget_error, BudgetLimit, CONDITION_TIME_BUDGET_SECONDS,
};
use struct_ql::results::{
    Measured, QueryAnswer, QueryAsk, QueryEnd, QueryOptions, QueryReply, QueryRun, QueryStep,
    WidenedStep,
};
use struct_ql::rollups::{RollupSpec, Routing};
use struct_ql::scope::ReadScope;
use struct_ql::validate::{catalog_lookups, validate_condition, Catalog, Document, Validation};
use struct_ql::{
    ConditionError, Json, Parser, ReadError, ReadOutcome, ReadRequest, ReadSummary, RowValue,
    TextParser, Timestamp,
};
use tokio::time::Instant;

use super::encodings::{due_by, version_due_by, Unread};
use super::estimate::{
    estimate_reads, read_statements, walk_estimates, ESTIMATE_TIME_BUDGET_SECONDS,
};
use super::named_sets;
use super::names::{NamesUnchecked, NAME_CHECK_SECONDS};
use super::plan::{first_held, query_plan, reaches};
use super::Telemetry;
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
pub struct ResultValue(RowValue);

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
    /// `budgetStop` and `stepWidened`, always null. The hosted route sets them only on a read marked
    /// as a dashboard viewer's (`dashboard`): the dashboard read budget stopped it, or its time series
    /// was read at a wider step. This server runs a marked read as any other, so it answers both
    /// null, as the hosted route answers a read that is not marked.
    budget_stop: (),
    step_widened: (),
    bound_document: Option<Ordered>,
    names_unchecked: Option<NamesUnchecked>,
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
    )
    .await?;
    super::rollup_log::plans(&ran.planned);
    Ok(ran)
}

/// The document's run, read by read, with `options` (the members of the named sets it reads, the
/// rollups and any read budget) and the installation's Observation encodings when the telemetry has
/// a source of them, under `budget_seconds` or until `deadline` when one is given.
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
) -> Result<Ran, ApiError> {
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
    // document's error, with no plan.
    let past_budget = |asked: Vec<Option<ReadRequest>>| Ran {
        end: QueryEnd::Raised(struct_ql::ConditionError::new(
            time_budget_error(budget_seconds),
            "",
        )),
        planned: Vec::new(),
        asked,
        busy: false,
        logged: None,
        widened: None,
        summary: None,
        stop: budget.map(|_| BudgetLimit::Time),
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
                        match tokio::time::timeout(
                            left,
                            telemetry.reader.query_summarized(&request),
                        )
                        .await
                        {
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
                asked.push(None);
                let estimates = walk_estimates(
                    telemetry.reader.as_ref(),
                    statements,
                    deadline,
                    budget_seconds,
                )
                .await;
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
                    Err(Unread::Late) => return Ok(past_budget(asked)),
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
                    Err(Unread::Late) => return Ok(past_budget(asked)),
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
                } else if matches!(outcome.end, QueryEnd::Failed(_)) {
                    last_stop.map_err(|failure| unbuilt(Fail::Refused(failure)))?
                } else {
                    None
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
                        return Ok(Ran {
                            end: QueryEnd::Raised(error),
                            planned: Vec::new(),
                            asked,
                            busy: false,
                            logged: None,
                            widened: None,
                            summary: total,
                            stop: None,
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

/// `_validate`: the document checked against the names it uses, each looked up within 2 seconds,
/// with the names that couldn't be checked.
async fn checked(
    telemetry: &Telemetry,
    json: &Json,
) -> Result<(Validation, Option<NamesUnchecked>), ApiError> {
    let parser = parser();
    let lookups = catalog_lookups(json, &*parser).map_err(unbuilt)?;
    let (catalog, names_unchecked) = if lookups.is_empty() {
        (None, None)
    } else {
        let check = telemetry
            .names()
            .check(&lookups, Duration::from_secs_f64(NAME_CHECK_SECONDS))
            .await;
        let unchecked = (!check.unchecked.is_empty()).then(|| NamesUnchecked::of(&check.unchecked));
        (Some(check.catalog), unchecked)
    };
    let validation =
        validate_condition(json, catalog.as_ref().map(|c| c as &dyn Catalog), &*parser)
            .map_err(unbuilt)?;
    Ok((validation, names_unchecked))
}

/// The tool's answer (`QueryStructTelemetryTool._run`) for a document, its `boundDocument` set.
async fn answer(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    installation: &str,
    json: Json,
) -> Result<QueryResponse, ApiError> {
    let started = clock.now();
    let (validation, names_unchecked) = checked(telemetry, &json).await?;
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
        budget_stop: (),
        step_widened: (),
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
    // The planner reads the same clock: it decides which rollups still hold the range.
    // A trace without query inputs reads raw spans only. Keep the catalog when
    // the document also names queries, since their dependencies may use rollups.
    let rollups = if doc.result == ResultKind::Trace && doc.queries.is_empty() {
        Vec::new()
    } else {
        telemetry.rollup_catalog().await
    };
    let routing = Routing {
        catalog: rollups.clone(),
        now: now_ts,
    };
    let signals: Vec<(String, Signal)> = doc
        .queries
        .iter()
        .map(|q| (q.name.clone(), q.signal))
        .collect();
    let ran = run(
        telemetry,
        installation,
        scope.clone(),
        doc,
        now_ts,
        QueryOptions {
            named_sets,
            rollups: Some(routing),
            ..QueryOptions::default()
        },
        CONDITION_TIME_BUDGET_SECONDS,
        None,
    )
    .await?;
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
            if range.is_some() {
                // Only a range anchored to a deployment has one, and those are refused above.
                tracing::error!("a query run anchored a range it was not asked to");
                return Err(ApiError::internal());
            }
        }
        QueryEnd::Raised(error) => {
            // The document can't run: fix it. No plan.
            response.ok = false;
            response.errors = vec![presented_error(telemetry, error).to_string()];
            return Ok(response);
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
            response.error = Some(sanitized(&text));
        }
    }
    // What the telemetry no longer holds of each read's range, before the estimates: it decides
    // whether the answer is complete, an estimate only what it cost.
    let mut held = BTreeMap::new();
    let reaches = reaches(&ran.planned, &signals, now_ts);
    if response.error.is_none() && !reaches.is_empty() {
        let left = estimate_seconds(seconds_since(clock.as_ref(), started));
        if left >= 1.0 {
            held = first_held(
                clock.clone(),
                telemetry.reader.as_ref(),
                &scope,
                &rollups,
                &reaches,
                left.min(ESTIMATE_TIME_BUDGET_SECONDS),
            )
            .await;
        }
    }
    // Each read's row estimate, in what is left of the call: advisory, it never costs the answer.
    let mut estimates = Vec::new();
    let left = estimate_seconds(seconds_since(clock.as_ref(), started));
    if !ran.planned.is_empty() && left >= 1.0 {
        estimates = estimate_reads(
            clock.clone(),
            telemetry.reader.as_ref(),
            &read_statements(&ran.planned, &ran.asked),
            left.min(ESTIMATE_TIME_BUDGET_SECONDS),
        )
        .await;
    }
    response.plan = Some(query_plan(
        &ran.planned,
        &estimates,
        &signals,
        now_ts,
        &held,
        &scope.words.place,
    ));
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
        super::room::answer_by(ends, answer(telemetry, clock, installation, document)),
    )
    .await
    .map_err(|_| {
        ApiError::text(
            StatusCode::GATEWAY_TIMEOUT,
            "Tool 'query_struct_telemetry' timed out after 60s",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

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
