//! Run a condition query document (`run_query_document`, plan
//! §6.0, SEMANTICS.md §7): the same core as a monitor, over a time range, returning one result shape.
//!
//! A run is a state machine, as a monitor check is ([`crate::Evaluation`]): [`QueryRun::start`], then
//! [`QueryRun::resume`] with each answer until it is [`QueryStep::Done`] or [`QueryStep::Refused`].
//! Besides ClickHouse reads ([`QueryStep::NeedRead`]) it asks its caller for what Python's run reads
//! elsewhere ([`QueryStep::Need`]): the Observation encodings, when an encoding source is
//! registered (`with_current_encodings`: the version, the encodings unless it is 0, the run, then the
//! version again; a new version runs it again), and the deployment a range is anchored to.
//!
//! Ported result shapes: `scalar`, `table` (bounded in SQL by `TopGroups`, or sorted and cut here,
//! paged by cursor either way), `time_series` (sparse; `top` and `other`; a histogram metric's in
//! one statement, pooled per bucket, and in halves when ClickHouse stops it at the read's own size
//! limits), `trace` and `trace_summary` ([`crate::row_results`]), `fields`
//! ([`crate::fields_result`]), `distribution` ([`crate::distribution_result`]) and `raw`
//! ([`crate::raw_result`]): every shape. What a shape can't do exactly is refused as unsupported,
//! never approximated. A run's planned reads
//! (`capture_plans`) come back with its end, as the query tool's `plan` is built from them.
//!
//! A dashboard panel's read: with [`QueryOptions::budget`] every
//! statement carries the budget's limits for the signal it reads (`budget=`, `ReadBudget`), and with
//! [`QueryOptions::series_buckets`] a time series with more buckets per series than that is read at
//! the finest wider step of the heatmap's ladder ([`series_step`]), which the run's outcome names
//! ([`QueryOutcome::widened`]). Without them a run reads exactly as before.
//!
//! What stays with the caller, who owns the clock: the 60-second budget, or a read budget's call
//! deadline ([`crate::limits::ReadBudget::deadline_seconds`]) (capping each read's
//! `max_execution_time` at the time left, failing a read past it, the final check, and giving up the
//! encodings' rerun when the budget is gone), and `dense` series, `row_id`, `budget_seconds` and a
//! metric type cache, which the query tools never pass.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::compile::backend::TopGroups;
use crate::compile::decode::{Labels, Operand};
use crate::compile::formulas::lookup;
use crate::compile::observation::{encodings_unavailable_text_in, ObservationCatalog};
use crate::compile::runner::{Fits, NamedSets, PlannedRead, Runner};
use crate::compile::series::{sparse_series, OTHER_GROUP};
use crate::compile::spans::{bucket_count, Span};
use crate::contract::{DeploymentRef, Query, QueryDoc, ResultKind, Signal};
use crate::deployment_range::{
    anchor_found, lookup_ask, lookup_failed, unavailable, AnchoredRange, RangeDeployment,
};
use crate::distribution_result::{
    check_histogram_distribution, distribution, finest_days, finest_rung, first_day,
    heatmap_step_of, metric_distribution, thousands, Step,
};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::evaluate::{check_query_document, compute_queries, monitor_history_settings};
use crate::fields_result::fields;
use crate::interfaces::{EmptyCount, MetricType};
use crate::limits::ReadBudget;
use crate::omap::OMap;
use crate::paging::{cursor_token, read_cursor, Cursor, Key};
use crate::parser::Parser;
use crate::pyfmt::str_repr;
use crate::raw_result::raw;
use crate::rollups::Routing;
use crate::row_results::{row_result_reason, trace, trace_summary};
use crate::sansio::{Io, ReadOutcome, ReadRequest, ReadSummary};
use crate::scope::ReadScope;
use crate::time::Timestamp;
use crate::value::RowValue;

/// What a query run asks its caller besides a ClickHouse read.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryAsk {
    /// `ObservationCatalogs.version`: the encoding version (0: there are none).
    EncodingVersion,
    /// The encodings at the version just answered (`ObservationCatalogs.load`'s second
    /// read). Answer with [(ID, definition JSON) pairs](QueryReply::Encodings) or the
    /// [catalog](QueryReply::Catalog) already parsed from them.
    Encodings,
    /// `DeploymentLookup`: one of the recorded deployments the run reads, or none.
    Deployment(DeploymentRef),
    /// `estimate.estimate_read` of each statement, in order: how many rows ClickHouse expects each to
    /// read (`EXPLAIN ESTIMATE` of its SQL, sent with its parameters and settings, which reads no
    /// data; the `rows` of every table it names, summed). A raw result ordered by time asks it once,
    /// for the rest of its range after its first window ([`crate::windows`]); it is no planned read.
    /// Answer [`QueryReply::Estimates`].
    Estimate(Vec<ReadRequest>),
}

/// The caller's answer to a [`QueryAsk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryReply {
    EncodingVersion(i64),
    Encodings(Vec<(String, String)>),
    /// The parsed encodings at the version just read. The runner applies its scope.
    Catalog(Arc<ObservationCatalog>),
    Deployment(Option<RangeDeployment>),
    /// The read raised: the exception's class name (`type(exc).__name__`).
    Failed(String),
    /// Each statement's estimated rows, in the [`QueryAsk::Estimate`]'s order: None for one ClickHouse
    /// couldn't estimate (the estimate failed or ran out of the document's budget). `elapsed_ns` is
    /// the time ClickHouse said the estimates took, summed; None unless each said. An estimate
    /// parses and plans its statement without reading data, so this is the fixed part of what
    /// reading the statements costs ([`crate::windows`]).
    Estimates {
        rows: Vec<Option<i64>>,
        elapsed_ns: Option<u64>,
    },
}

/// What [`QueryRun::resume`] takes: the answer to the last step.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryAnswer {
    Read(ReadOutcome),
    Reply(QueryReply),
}

/// What `run_query_document` takes besides the document, the time and where it reads.
#[derive(Clone, Debug)]
pub struct QueryOptions {
    /// The members of each named set at this run (`named_sets=`), by name.
    pub named_sets: HashMap<String, Vec<String>>,
    /// `metric_types=`: types the caller knows; others are looked up.
    pub metric_types: Vec<(String, MetricType)>,
    /// `catalog` and `planner`: the scope's rollup catalog and the planner's clock; None: raw rows.
    pub rollups: Option<Routing>,
    /// An Observation encoding source is registered (`compile.observation._CATALOGS`).
    pub encodings: bool,
    /// A deployment lookup is passed (`deployments=`), as the query tools pass one.
    pub deployments: bool,
    /// `window_estimates=`: a raw result ordered by time may ask for ClickHouse's estimate of the
    /// rest of its range after its first window ([`QueryAsk::Estimate`]), as every run does unless
    /// told not to (a dashboard viewer's read). On by default.
    pub window_estimates: bool,
    /// `budget=` (a dashboard panel's read): every statement carries its limits for the
    /// signal it reads (`ReadBudget.query_settings`: a metrics statement has no row limit), a metric
    /// type lookup's included. The call's deadline is the caller's
    /// ([`ReadBudget::deadline_seconds`]). None: every statement keeps `MONITOR_HISTORY_SETTINGS`.
    pub budget: Option<ReadBudget>,
    /// `series_buckets=` (a dashboard panel's read): the most buckets a `time_series` may
    /// have per series. Past it the series is read at the finest wider step of the heatmap's ladder
    /// that fits ([`series_step`], chosen before any read), and [`QueryOutcome::widened`] says which.
    /// None: a series reads the document's step.
    pub series_buckets: Option<i64>,
}

impl Default for QueryOptions {
    fn default() -> QueryOptions {
        QueryOptions {
            named_sets: HashMap::new(),
            metric_types: Vec::new(),
            rollups: None,
            encodings: false,
            deployments: false,
            window_estimates: true,
            budget: None,
            series_buckets: None,
        }
    }
}

/// What the caller measured beside an answer ([`QueryRun::resume_measured`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Measured {
    /// What ClickHouse said the read answered read (its `X-ClickHouse-Summary`); None when it said
    /// nothing readable. Not read for a failed read, nor for a reply.
    pub summary: Option<ReadSummary>,
    /// The seconds left of the document's time budget as the caller answers; None when it keeps
    /// none.
    pub time_left: Option<f64>,
}

/// How `run_query_document` ended.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryEnd {
    /// It returned `value` (a `QueryResult`, as JSON-ready values: maps, lists, numbers, text), read
    /// at `eval_time` (a cursor's page reads at its first page's), over `range` when the document's
    /// range is anchored to a deployment.
    Result {
        value: RowValue,
        eval_time: Timestamp,
        range: Option<AnchoredRange>,
    },
    /// It raised `ConditionError`: the document can't run (before any read, or after some: an unknown
    /// metric, more than 1,000 groups, no such deployment).
    Raised(ConditionError),
    /// It raised `QueryFailed` with this text: a read, the encodings or the deployment lookup failed.
    Failed(String),
}

/// A finished run: how it ended, and every read it planned (`capture_plans`), in order.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryOutcome {
    pub end: QueryEnd,
    pub planned: Vec<PlannedRead>,
    /// `ResultPage.widened`: the step a time series was read at when its own gave more buckets than
    /// [`QueryOptions::series_buckets`] allowed, for the answer to echo; None when it read its own,
    /// and whenever the run didn't return a result. Boxed, so [`QueryStep::Done`] stays the size it
    /// was.
    pub widened: Option<Box<WidenedStep>>,
}

/// `results.WidenedStep`: a time series read at a wider step than its document's
/// ([`series_step`]): `step` is the step it was read at, `requested` the document's, and `buckets` the
/// buckets per series `requested` gives over the range, more than the reader takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidenedStep {
    pub step: String,
    pub requested: String,
    pub buckets: i64,
    /// `duration_seconds(step)`: a whole number of days past the longest duration a document may
    /// write (366d) has no `Duration`.
    seconds: i64,
}

impl WidenedStep {
    /// The seconds of the step read.
    pub fn seconds(&self) -> i64 {
        self.seconds
    }
}

/// What a [`QueryRun`] wants next, or how it ended.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryStep {
    /// Run this ClickHouse read and resume with [`QueryAnswer::Read`].
    NeedRead(ReadRequest),
    /// Answer this and resume with [`QueryAnswer::Reply`].
    Need(QueryAsk),
    Done(QueryOutcome),
    Refused(Refusal),
}

type Task = Pin<Box<dyn Future<Output = Result<QueryEnd, Refusal>> + Send>>;

/// One run of a query document, as a state machine.
pub struct QueryRun {
    task: Option<Task>,
    io: Io,
    awaiting: Option<bool>,
    planned: Arc<Mutex<Vec<PlannedRead>>>,
    /// The step [`series_step`] chose, once the run has chosen it.
    widened: Arc<Mutex<Option<WidenedStep>>>,
}

impl QueryRun {
    /// `run_query_document(doc, eval_time=..., ...)` before its first read: every read in `scope`,
    /// a result's cursors bound to `owner` (the one the caller reads for; a cursor returned for one
    /// owner is refused for another).
    pub fn new(
        doc: QueryDoc,
        eval_time: Timestamp,
        scope: ReadScope,
        owner: impl Into<String>,
        options: QueryOptions,
        parser: Arc<dyn Parser>,
    ) -> QueryRun {
        let io = Io::default();
        let planned = Arc::new(Mutex::new(Vec::new()));
        let widened = Arc::new(Mutex::new(None));
        let task: Task = Box::pin(run(
            doc,
            eval_time,
            scope,
            owner.into(),
            options,
            parser,
            io.clone(),
            Shared {
                planned: planned.clone(),
                widened: widened.clone(),
            },
        ));
        QueryRun {
            task: Some(task),
            io,
            awaiting: None,
            planned,
            widened,
        }
    }

    /// Run until the first ask, or the end.
    pub fn start(&mut self) -> QueryStep {
        if self.awaiting.is_some() {
            return QueryStep::Refused(Refusal::invalid(
                "the run is waiting for an answer: call resume",
            ));
        }
        self.poll()
    }

    /// Answer the last step, and run until the next one, or the end: as a reader that sends no
    /// read summaries and keeps no budget answers ([`QueryRun::resume_measured`]).
    pub fn resume(&mut self, answer: QueryAnswer) -> QueryStep {
        self.resume_measured(answer, Measured::default())
    }

    /// [`QueryRun::resume`], with what the caller measured: what ClickHouse said the read read, and
    /// the seconds left of the document's budget. A raw result ordered by time sizes its windows by
    /// them ([`crate::windows`]); nothing else reads them.
    pub fn resume_measured(&mut self, answer: QueryAnswer, measured: Measured) -> QueryStep {
        let Some(read) = self.awaiting.take() else {
            return QueryStep::Refused(Refusal::invalid("no step is waiting for an answer"));
        };
        let Ok(mut slot) = self.io.slot.lock() else {
            return QueryStep::Refused(Refusal::invalid("the read slot was poisoned"));
        };
        match (read, answer) {
            (true, QueryAnswer::Read(outcome)) => {
                // A failed read is unreported, whatever the caller passes.
                let summary = match &outcome {
                    ReadOutcome::Rows(_) => measured.summary,
                    ReadOutcome::Failed(_) => None,
                };
                slot.summaries.push(summary);
                slot.answer = Some(outcome);
            }
            (false, QueryAnswer::Reply(reply)) => slot.replied = Some(reply),
            _ => {
                return QueryStep::Refused(Refusal::invalid(
                    "the answer isn't of the kind the step asked for",
                ))
            }
        }
        slot.time_left = measured.time_left;
        drop(slot);
        self.poll()
    }

    /// Every read the run has planned so far (`capture_plans`), in order: what a caller that stops
    /// the run before its end still has of it.
    pub fn planned(&self) -> Vec<PlannedRead> {
        self.planned.lock().map(|p| p.clone()).unwrap_or_default()
    }

    fn poll(&mut self) -> QueryStep {
        let Some(task) = self.task.as_mut() else {
            return QueryStep::Refused(Refusal::invalid("the run has finished"));
        };
        let mut cx = Context::from_waker(Waker::noop());
        match task.as_mut().poll(&mut cx) {
            Poll::Ready(outcome) => {
                self.task = None;
                let planned = self.planned.lock().map(|p| p.clone()).unwrap_or_default();
                match outcome {
                    Ok(end) => {
                        // Python keeps the page, and so the wider step, only when the run returns.
                        let widened = match end {
                            QueryEnd::Result { .. } => self
                                .widened
                                .lock()
                                .ok()
                                .and_then(|w| w.clone())
                                .map(Box::new),
                            _ => None,
                        };
                        QueryStep::Done(QueryOutcome {
                            end,
                            planned,
                            widened,
                        })
                    }
                    Err(refusal) => QueryStep::Refused(refusal),
                }
            }
            Poll::Pending => {
                let (read, ask) = match self.io.slot.lock() {
                    Ok(mut slot) => (slot.pending.take(), slot.asked.take()),
                    Err(_) => (None, None),
                };
                match (read, ask) {
                    (Some(request), None) => {
                        self.awaiting = Some(true);
                        QueryStep::NeedRead(request)
                    }
                    (None, Some(ask)) => {
                        self.awaiting = Some(false);
                        QueryStep::Need(ask)
                    }
                    _ => {
                        self.task = None;
                        QueryStep::Refused(Refusal::invalid(
                            "the run stopped without one ask for its caller",
                        ))
                    }
                }
            }
        }
    }
}

/// A `ConditionError`, `QueryFailed` or refusal as the run's end.
fn end_of(fail: Fail) -> Result<QueryEnd, Refusal> {
    match fail {
        Fail::Condition(e) => Ok(QueryEnd::Raised(e)),
        Fail::QueryFailed(text) => Ok(QueryEnd::Failed(text)),
        Fail::Refused(r) => Err(r),
    }
}

/// `results._Paging`: what a result needs to read after a cursor and to write the next one.
pub(crate) struct Paging<'a> {
    pub(crate) doc: &'a QueryDoc,
    pub(crate) owner: &'a str,
    pub(crate) eval_time: Timestamp,
    pub(crate) cursor: Option<Cursor>,
    pub(crate) anchored: Option<AnchoredRange>,
}

impl Paging<'_> {
    /// `_Paging.token`: the cursor after a row at `keys`, `row`.
    pub(crate) fn token(&self, keys: Vec<Key>, row: &str) -> Option<String> {
        cursor_token(
            self.doc,
            self.owner,
            &Cursor {
                eval_time: self.eval_time,
                keys,
                row: row.to_string(),
                tie: String::new(),
                seen: 0,
                content: None,
                anchor: self.anchored.as_ref().map(AnchoredRange::anchor),
            },
        )
    }
}

/// The result shapes this port runs.
fn ported(result: ResultKind) -> bool {
    matches!(
        result,
        ResultKind::Scalar
            | ResultKind::Table
            | ResultKind::TimeSeries
            | ResultKind::Trace
            | ResultKind::TraceSummary
            | ResultKind::Raw
            | ResultKind::Fields
            | ResultKind::Distribution
    )
}

/// The shapes that return a query's rows (`raw`, `trace_summary`, `distribution`, `fields`).
fn row_result(result: ResultKind) -> bool {
    matches!(
        result,
        ResultKind::Raw | ResultKind::TraceSummary | ResultKind::Distribution | ResultKind::Fields
    )
}

/// `Runner.resolve_semijoins(..., raw_keys=True)`, as a row result resolves its `IN query('Q')`
/// targets: a target without an aggregation, `having` or `perEntity` (not on metrics) reads its
/// rows' distinct keys (`Runner.raw_keys`).
async fn resolve_row_semijoins(
    runner: &mut Runner,
    doc: &QueryDoc,
    span: Span,
) -> Result<(), Fail> {
    let mut spans: OMap<String, Span> = OMap::new();
    for q in &doc.queries {
        spans.insert(q.name.clone(), shifted(span, q)?);
    }
    runner
        .resolve_semijoins_with(&doc.queries, &spans, true)
        .await
}

/// What a run keeps for its outcome besides its end: every read it planned, and the step
/// [`series_step`] chose.
struct Shared {
    planned: Arc<Mutex<Vec<PlannedRead>>>,
    widened: Arc<Mutex<Option<WidenedStep>>>,
}

/// The whole run: `run_query_document`.
#[allow(clippy::too_many_arguments)]
async fn run(
    doc: QueryDoc,
    eval_time: Timestamp,
    scope: ReadScope,
    owner: String,
    options: QueryOptions,
    parser: Arc<dyn Parser>,
    io: Io,
    shared: Shared,
) -> Result<QueryEnd, Refusal> {
    if let Err(fail) = check_query_document(&doc, &*parser, &scope) {
        return end_of(fail);
    }
    let cursor = match read_cursor(&doc, &owner) {
        Ok(c) => c,
        Err(fail) => return end_of(fail),
    };
    let t = cursor.as_ref().map_or(eval_time, |c| c.eval_time);
    let mut anchored = None;
    if doc.range.deployment.is_some() {
        if !options.deployments {
            return Ok(QueryEnd::Raised(unavailable()));
        }
        let pinned = cursor.as_ref().and_then(|c| c.anchor.clone());
        let ask = lookup_ask(&doc, pinned.as_ref())
            .ok_or_else(|| Refusal::invalid("a deployment range without a deployment"))?;
        let found = match ask_caller(&io, QueryAsk::Deployment(ask)).await? {
            QueryReply::Deployment(found) => found,
            QueryReply::Failed(class) => return end_of(lookup_failed(&class, &scope.words)),
            _ => {
                return Err(Refusal::invalid(
                    "a deployment lookup answered with something else",
                ))
            }
        };
        match anchor_found(&doc, t, found, pinned.as_ref(), &scope.words) {
            Ok(a) => anchored = Some(a),
            Err(fail) => return end_of(fail),
        }
    }
    if !ported(doc.result) {
        return Err(Refusal::unsupported(format!(
            "result {} of a query document",
            doc.result.as_str()
        )));
    }
    let paging = Paging {
        doc: &doc,
        owner: &owner,
        eval_time: t,
        cursor,
        anchored,
    };
    // Chosen before any read, from the document and its range alone, so every reader of the same
    // document and range (each layer of a chart, the dashboard and its save check) reads the same step.
    let widened = match options.series_buckets {
        None => None,
        Some(most) => {
            let span = match range_span(&doc, t, paging.anchored.as_ref()) {
                Ok(span) => span,
                Err(fail) => return end_of(fail),
            };
            match series_step(&doc, span, most) {
                Ok(widened) => widened,
                Err(fail) => return end_of(fail),
            }
        }
    };
    let step = widened.as_ref().map(WidenedStep::seconds);
    if let Ok(mut kept) = shared.widened.lock() {
        kept.clone_from(&widened);
    }
    let planned = shared.planned;
    let paging_ref = &paging;
    let attempt = |observations: Option<Arc<ObservationCatalog>>| {
        let mut runner = Runner::new(
            scope.clone(),
            io.clone(),
            &monitor_history_settings(),
            NamedSets {
                members: options.named_sets.clone(),
            },
            EmptyCount::Zero,
            &options.metric_types,
            None,
            parser.clone(),
        );
        runner.set_observations(observations);
        runner.routing = options.rollups.clone();
        runner.window_estimates = options.window_estimates;
        runner.budget = options.budget;
        runner.captured = Some(planned.clone());
        async move { run_document(&mut runner, paging_ref, t, step).await }
    };
    // Rerun when an Observation is published while the document runs. A trace reads spans whatever
    // its queries' signals.
    let signals: Vec<Signal> = if doc.result == ResultKind::Trace || doc.queries.is_empty() {
        vec![Signal::Traces]
    } else {
        doc.queries.iter().map(|q| q.signal).collect()
    };
    let reads_records = signals
        .iter()
        .any(|s| matches!(s, Signal::Traces | Signal::Logs));
    let value = if !options.encodings || !reads_records {
        attempt(None).await
    } else {
        let mut catalog = match load_catalog(&io).await? {
            Ok(c) => c,
            Err(class) => {
                return Ok(QueryEnd::Failed(encodings_unavailable_text_in(
                    &scope.words,
                    &class,
                )))
            }
        };
        loop {
            let value = attempt(Some(catalog.clone())).await;
            if value.is_err() {
                break value;
            }
            let version = match ask_caller(&io, QueryAsk::EncodingVersion).await? {
                QueryReply::EncodingVersion(v) => v,
                QueryReply::Failed(class) => {
                    return Ok(QueryEnd::Failed(encodings_unavailable_text_in(
                        &scope.words,
                        &class,
                    )))
                }
                _ => {
                    return Err(Refusal::invalid(
                        "a version read answered with something else",
                    ))
                }
            };
            if version == catalog.version {
                break value;
            }
            catalog = match load_catalog(&io).await? {
                Ok(c) => c,
                Err(class) => {
                    return Ok(QueryEnd::Failed(encodings_unavailable_text_in(
                        &scope.words,
                        &class,
                    )))
                }
            };
        }
    };
    match value {
        Ok(value) => Ok(QueryEnd::Result {
            value,
            eval_time: t,
            range: paging.anchored.clone(),
        }),
        Err(fail) => end_of(fail),
    }
}

/// Ask the caller something other than a read.
async fn ask_caller(io: &Io, ask: QueryAsk) -> Result<QueryReply, Refusal> {
    io.ask(ask).await.map_err(|fail| match fail {
        Fail::Refused(r) => r,
        other => Refusal::invalid(format!("an ask failed: {other:?}")),
    })
}

/// `ObservationCatalogs.load`: the version, then the encodings unless it is 0.
/// Err: the class of what a read raised (or of what reading the encodings raised).
async fn load_catalog(io: &Io) -> Result<Result<Arc<ObservationCatalog>, String>, Refusal> {
    let version = match ask_caller(io, QueryAsk::EncodingVersion).await? {
        QueryReply::EncodingVersion(v) => v,
        QueryReply::Failed(class) => return Ok(Err(class)),
        _ => {
            return Err(Refusal::invalid(
                "a version read answered with something else",
            ))
        }
    };
    if version == 0 {
        return Ok(Ok(Arc::new(ObservationCatalog::empty())));
    }
    let encodings = match ask_caller(io, QueryAsk::Encodings).await? {
        QueryReply::Catalog(catalog) => {
            if catalog.version != version {
                return Err(Refusal::invalid(
                    "the catalog is for a different encoding version",
                ));
            }
            return Ok(Ok(catalog));
        }
        QueryReply::Encodings(e) => e,
        QueryReply::Failed(class) => return Ok(Err(class)),
        _ => {
            return Err(Refusal::invalid(
                "an encodings read answered with something else",
            ))
        }
    };
    // The encodings the typed rows can't hold are left out (Python logs them).
    Ok(ObservationCatalog::from_encodings(version, &encodings)
        .map(|(catalog, _skipped)| Arc::new(catalog))
        .map_err(|e| e.class))
}

// --------------------------------------------------------------------------- one attempt

/// `results.range_span`: `last: d` is `(t - d, t]`; `start`/`end` is `[start, end)`; a deployment
/// range is the `[start, end)` it resolved to.
fn range_span(
    doc: &QueryDoc,
    t: Timestamp,
    anchored: Option<&AnchoredRange>,
) -> Result<Span, Fail> {
    if doc.range.deployment.is_some() {
        return match anchored {
            Some(a) => Ok(a.span()),
            None => Err(ConditionError::new(
                "range.deployment: the deployment wasn't resolved",
                "run the document through run_query_document",
            )
            .into()),
        };
    }
    if let Some(last) = &doc.range.last {
        return Span::window(t, last.seconds()).ok_or_else(|| {
            Refusal::invalid(
                "the range leaves the times Python can represent (Python raises OverflowError)",
            )
            .into()
        });
    }
    match (&doc.range.start, &doc.range.end) {
        (Some(start), Some(end)) => Ok(Span::absolute(start.instant, end.instant)),
        _ => Err(
            Refusal::invalid("a range without `last`, `start` and `end`, or a deployment").into(),
        ),
    }
}

/// `results.series_step`: the step a `time_series` is read at when it may have at most
/// `most` buckets per series over the unshifted `span` (the buckets it is labelled with), or None when
/// its own step fits, or it isn't a time series.
///
/// Past `most`, the finest step of the heatmap's ladder wider than its own that fits, else the finest
/// whole number of days (`_finest_step`): exactly `most` buckets keeps the document's step. The
/// choice reads the document's step and range only, never its shifts, so every reader of one step
/// and range lands on one step: a chart's shifted layer reads the same step as its unshifted twin. A
/// shift must then be a whole number of that step, as of any step (`read_buckets`): one that isn't
/// is refused before any read, naming the step Struct widened to, rather than read at another step
/// its twin doesn't share.
///
/// Refused as invalid where Python raises something other than `ConditionError`: a bucket count past
/// `datetime`'s range (`OverflowError`), and a `most` of 0 (`ZeroDivisionError`).
pub fn series_step(doc: &QueryDoc, span: Span, most: i64) -> Result<Option<WidenedStep>, Fail> {
    let requested = match &doc.step {
        Some(step) if doc.result == ResultKind::TimeSeries => Step::of(step),
        _ => return Ok(None),
    };
    let overflow = || -> Fail {
        Refusal::invalid(
            "a time series step's buckets leave the times Python can represent (Python raises OverflowError)",
        )
        .into()
    };
    let buckets = bucket_count(&span, requested.seconds).ok_or_else(overflow)?;
    if buckets <= most {
        return Ok(None);
    }
    let spans = [span];
    let found =
        match finest_rung(&spans, &requested, most).map_err(|_| overflow())? {
            Some(found) => Some(found),
            None if most == 0 => return Err(Refusal::invalid(
                "a time series of at most 0 buckets per series (Python raises ZeroDivisionError)",
            )
            .into()),
            None => {
                // Never refused here: `most` isn't 0 (above), and a span inside `datetime`'s years 1
                // to 9999 is far under 64 bits of seconds. The refusal only stands in for a panic.
                let first = first_day(&span, requested.seconds, most).map_err(|problem| {
                    Fail::from(Refusal::invalid(format!("a time series range {problem}")))
                })?;
                finest_days(&spans, first, most)
            }
        };
    let Some(step) = found else {
        // Only a range out to datetime's year 9999 gets here.
        return Err(ConditionError::new(
            format!(
                "a {} step gives {} buckets per series over this range, and no wider step keeps it to {}",
                requested.text,
                thousands(buckets),
                thousands(most)
            ),
            "use a shorter range",
        )
        .into());
    };
    for q in &doc.queries {
        let Some(shift) = &q.shift else {
            continue;
        };
        if shift.seconds().rem_euclid(step.seconds) != 0 {
            return Err(ConditionError::new(
                format!(
                    "query {}: shift {} isn't a whole number of {} steps (Struct widened {} to {} to fit a dashboard's {} buckets per series; {} gives {} over this range), so its buckets wouldn't line up",
                    str_repr(&q.name),
                    shift.text(),
                    step.text,
                    requested.text,
                    step.text,
                    thousands(most),
                    requested.text,
                    thousands(buckets)
                ),
                "use a shift that is a multiple of the step, a step that divides the shift, or a shorter range",
            )
            .into());
        }
    }
    Ok(Some(WidenedStep {
        step: step.text,
        requested: requested.text,
        buckets,
        seconds: step.seconds,
    }))
}

/// `results._shift`: the query's span moved earlier by its `shift`.
pub(crate) fn shifted(span: Span, q: &Query) -> Result<Span, Fail> {
    match &q.shift {
        None => Ok(span),
        Some(shift) => span.shifted(shift.seconds()).ok_or_else(|| {
            Refusal::invalid("a shifted range leaves the times Python can represent (Python raises OverflowError)").into()
        }),
    }
}

/// `results._run_document`: the document's result at `t`. A time series reads at `step` seconds
/// when given ([`series_step`]), else at its own.
async fn run_document(
    runner: &mut Runner,
    paging: &Paging<'_>,
    t: Timestamp,
    step: Option<i64>,
) -> Result<RowValue, Fail> {
    let doc = paging.doc;
    let metrics: Vec<crate::contract::MetricAggregation> = doc
        .queries
        .iter()
        .filter_map(|q| q.metric.clone())
        .collect();
    let names: Vec<String> = metrics.iter().map(|m| m.metric.clone()).collect();
    // With no metric type cache, which types fit only matters to a cache.
    runner
        .resolve_metric_types(
            &names,
            &Fits {
                metrics,
                series: std::collections::HashSet::new(),
            },
        )
        .await?;
    let span = range_span(doc, t, paging.anchored.as_ref())?;
    let mut heatmap = None;
    if doc.result == ResultKind::Distribution {
        // Refused before distribution rows are read, and a histogram metric before any data is.
        heatmap = heatmap_step_of(doc, span)?;
        if doc.reads_histogram_metric() {
            check_histogram_distribution(runner, doc)?;
        }
    }
    if row_result(doc.result) {
        resolve_row_semijoins(runner, doc, span).await?;
    }
    if doc.result == ResultKind::Trace {
        // One trace's spans, not a query's.
        runner.direct_read("trace", span, &row_result_reason("trace"), Signal::Traces);
        return trace(runner, doc, span).await;
    }
    let outputs = doc.resolved_outputs();
    if row_result(doc.result) {
        let first = outputs.first().cloned().unwrap_or_default();
        let Some(q) = doc.queries.iter().find(|q| q.name == first) else {
            return Err(ConditionError::new(
                format!(
                    "result {} returns a query's rows, and {} isn't a query",
                    doc.result.as_str(),
                    str_repr(&first)
                ),
                "set `output` to a query name",
            )
            .into());
        };
        let rows_span = shifted(span, q)?;
        runner.direct_read(
            &q.name,
            rows_span,
            &row_result_reason(doc.result.as_str()),
            q.signal,
        );
        return match doc.result {
            ResultKind::TraceSummary => trace_summary(runner, q, rows_span, paging).await,
            ResultKind::Raw => raw(runner, q, rows_span, paging).await,
            ResultKind::Fields => {
                let traces = doc.count.as_deref() == Some("traces");
                fields(runner, q, rows_span, traces).await
            }
            // Both read the unshifted range: a heatmap's steps keep its labels.
            ResultKind::Distribution if q.signal == Signal::Metrics => {
                metric_distribution(runner, doc, q, span).await
            }
            ResultKind::Distribution => distribution(runner, doc, q, span, heatmap).await,
            other => Err(Refusal::unsupported(format!(
                "result {} of a query document",
                other.as_str()
            ))
            .into()),
        };
    }
    if doc.result == ResultKind::TimeSeries {
        let (value, groups) = time_series(runner, doc, span, &outputs, t, step).await?;
        crate::limits::check_group_count(
            groups,
            Some("time_series"),
            outputs_a_query(doc, &outputs),
        )?;
        return Ok(value);
    }
    runner.try_delta_sums = true;
    let mut top = top_groups(doc, &outputs);
    let results: OMap<String, Operand> = match (&mut top, doc.queries.first()) {
        (Some(top), Some(q)) => {
            if let Some(c) = &paging.cursor {
                top.after = Some((c.keys.clone(), c.row.clone()));
            }
            let operand = runner.run_top(q, shifted(span, q)?, Some(top)).await?;
            let mut results = OMap::new();
            results.insert(q.name.clone(), operand);
            results
        }
        _ => {
            let mut spans: OMap<String, Span> = OMap::new();
            for q in &doc.queries {
                spans.insert(q.name.clone(), shifted(span, q)?);
            }
            compute_queries(runner, &doc.queries, &doc.formulas, &spans, t).await?
        }
    };
    let operand = |name: &str| -> Result<&Operand, Fail> {
        results.get(&name.to_string()).ok_or_else(|| {
            Refusal::invalid(format!(
                "output {} was never computed (Python raises KeyError)",
                str_repr(name)
            ))
            .into()
        })
    };
    let mut groups: BTreeSet<String> = BTreeSet::new();
    for o in &outputs {
        groups.extend(operand(o)?.values.keys().cloned());
    }
    let mut rows: Vec<TableRow> = Vec::with_capacity(groups.len());
    for g in &groups {
        let mut values: OMap<String, Option<f64>> = OMap::new();
        for o in &outputs {
            values.insert(o.clone(), lookup(operand(o)?, g));
        }
        rows.push(TableRow {
            group: g.clone(),
            values,
        });
    }
    if doc.result == ResultKind::Scalar {
        crate::limits::check_group_count(
            rows.len(),
            Some("scalar"),
            outputs_a_query(doc, &outputs),
        )?;
        return Ok(table_result(&rows, false, &[], None));
    }
    let by_name: HashMap<&str, &Query> = doc.queries.iter().map(|q| (q.name.as_str(), q)).collect();
    let order = outputs
        .iter()
        .filter_map(|o| by_name.get(o.as_str()))
        .find_map(|q| q.order.as_ref().filter(|o| !o.is_empty()));
    let terms: Vec<(String, String)> = match order {
        Some(order) => order
            .iter()
            .map(|o| (o.by.clone(), o.direction.clone()))
            .collect(),
        None => vec![(
            outputs.first().cloned().unwrap_or_default(),
            "desc".to_string(),
        )],
    };
    let limit = outputs
        .iter()
        .filter_map(|o| by_name.get(o.as_str()))
        .find_map(|q| q.limit.filter(|l| *l != 0));
    let agg_names: Vec<(String, Option<String>)> = outputs
        .iter()
        .filter_map(|o| {
            by_name
                .get(o.as_str())
                .map(|q| (o.clone(), q.aggregation.clone()))
        })
        .collect();
    let mut labels: HashMap<String, Labels> = HashMap::new();
    for o in &outputs {
        for (g, lab) in operand(o)?.labels.iter() {
            labels.insert(g.clone(), lab.clone());
        }
    }
    let terms_of = TermValues {
        agg_names: &agg_names,
        labels: &labels,
    };
    let mut ordered = sort_table(rows, &terms, &terms_of)?;
    if let Some(cursor) = &paging.cursor {
        // Every group is here unless the read was bounded, and a bounded read starts after the cursor
        // in SQL by this same rule, so this then drops nothing.
        if cursor.keys.len() != terms.len() {
            return Err(cursor_mismatch().into());
        }
        let mut kept = Vec::with_capacity(ordered.len());
        for row in ordered {
            let position = terms_of.position(&row, &terms)?;
            if follows(&position, &row.group, &terms, cursor)? {
                kept.push(row);
            }
        }
        ordered = kept;
    }
    let cut = match limit {
        Some(l) => usize::try_from(l).unwrap_or(usize::MAX),
        None => ordered.len(),
    };
    let table: Vec<TableRow> = ordered.iter().take(cut).cloned().collect();
    crate::limits::check_group_count(table.len(), Some("table"), outputs_a_query(doc, &outputs))?;
    let mut next = None;
    let truncated = limit.is_some() && ordered.len() > cut;
    if truncated {
        if let Some(last) = table.last() {
            next = paging.token(
                terms_of
                    .position(last, &terms)?
                    .into_iter()
                    .map(Term::key)
                    .collect(),
                &last.group,
            );
        }
    }
    Ok(table_result(
        &table,
        true,
        &[("truncated", truncated)],
        next,
    ))
}

/// `results._outputs_a_query`: whether a query is among `outputs` (a table's `limit` comes from one).
fn outputs_a_query(doc: &QueryDoc, outputs: &[String]) -> bool {
    doc.queries.iter().any(|q| outputs.contains(&q.name))
}

/// `results._top_groups`: the SQL bound for a table whose one grouped traces or logs query is its
/// only output, else None.
fn top_groups(doc: &QueryDoc, outputs: &[String]) -> Option<TopGroups> {
    if doc.result != ResultKind::Table || !doc.formulas.is_empty() || doc.queries.len() != 1 {
        return None;
    }
    let q = doc.queries.first()?;
    let limit = q.limit.filter(|l| *l != 0)?;
    if outputs != [q.name.clone()]
        || q.group_by.is_empty()
        || q.signal == Signal::Metrics
        || q.per_entity.is_some()
    {
        return None;
    }
    if q.signal == Signal::Logs && q.group_by.iter().any(|k| k == "kind" || k == "status") {
        // Free-text attributes that decode.surface maps: distinct stored groups can be one key.
        return None;
    }
    let terms: Vec<(String, String)> = match q.order.as_ref().filter(|o| !o.is_empty()) {
        Some(order) => order
            .iter()
            .map(|o| (o.by.clone(), o.direction.clone()))
            .collect(),
        None => vec![(q.name.clone(), "desc".to_string())],
    };
    let mut order = Vec::with_capacity(terms.len());
    for (by, direction) in terms {
        if by == q.name || q.aggregation.as_deref() == Some(by.as_str()) {
            order.push(("value".to_string(), direction));
        } else {
            let i = q.group_by.iter().position(|k| *k == by)?;
            order.push((format!("g{i}"), direction));
        }
    }
    Some(TopGroups {
        order,
        limit,
        after: None,
    })
}

/// `interfaces.TableRow`.
#[derive(Clone, Debug)]
struct TableRow {
    group: String,
    values: OMap<String, Option<f64>>,
}

/// One `order` term's value for a table row: an output's value, or a group field's text.
#[derive(Clone, Debug, PartialEq)]
enum Term {
    Value(Option<f64>),
    Text(String),
}

impl Term {
    fn key(self) -> Key {
        match self {
            Term::Value(Some(v)) => Key::Float(v),
            Term::Value(None) => Key::None,
            Term::Text(t) => Key::Str(t),
        }
    }

    fn is_none(&self) -> bool {
        matches!(self, Term::Value(None))
    }
}

/// What `results._term_value` reads a term from.
struct TermValues<'a> {
    agg_names: &'a [(String, Option<String>)],
    labels: &'a HashMap<String, Labels>,
}

impl TermValues<'_> {
    /// `results._term_value`: an output's value, an output query's aggregation text, or a group
    /// field's text from the group's labels.
    fn value(&self, row: &TableRow, by: &str) -> Result<Term, Fail> {
        if let Some(v) = row.values.get(&by.to_string()) {
            return Ok(Term::Value(*v));
        }
        for (o, a) in self.agg_names {
            if a.as_deref() == Some(by) {
                return Ok(Term::Value(row.values.get(o).copied().flatten()));
            }
        }
        if let Some(text) = self
            .labels
            .get(&row.group)
            .and_then(|parts| parts.iter().find(|(k, _)| k == by))
            .map(|(_, v)| v.clone())
        {
            return Ok(Term::Text(text));
        }
        Err(ConditionError::new(
            format!(
                "order by {} is not an output, aggregation or group field of this result",
                str_repr(by)
            ),
            "order by one of those",
        )
        .into())
    }

    fn position(&self, row: &TableRow, terms: &[(String, String)]) -> Result<Vec<Term>, Fail> {
        terms.iter().map(|(by, _)| self.value(row, by)).collect()
    }
}

/// Python's `<` between two present term values of one term.
fn term_order(a: &Term, b: &Term) -> Result<std::cmp::Ordering, Fail> {
    match (a, b) {
        (Term::Value(Some(x)), Term::Value(Some(y))) => {
            Ok(x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal))
        }
        (Term::Text(x), Term::Text(y)) => Ok(x.cmp(y)),
        _ => Err(
            Refusal::invalid("a table term mixes numbers and text (Python raises TypeError)")
                .into(),
        ),
    }
}

/// `results.sort_table`: by every `order` term (stable sorts from the last term to the first), each
/// in its direction with no value last; first by group key.
fn sort_table(
    rows: Vec<TableRow>,
    terms: &[(String, String)],
    values: &TermValues,
) -> Result<Vec<TableRow>, Fail> {
    let mut out = rows;
    out.sort_by(|a, b| a.group.cmp(&b.group));
    for (by, direction) in terms.iter().rev() {
        let mut present: Vec<(Term, TableRow)> = Vec::new();
        let mut missing: Vec<TableRow> = Vec::new();
        for row in out {
            let v = values.value(&row, by)?;
            if v.is_none() {
                missing.push(row);
            } else {
                present.push((v, row));
            }
        }
        let mut failed = None;
        present.sort_by(|(a, _), (b, _)| {
            let ord = term_order(a, b).unwrap_or_else(|e| {
                failed = Some(e);
                std::cmp::Ordering::Equal
            });
            if direction == "desc" {
                ord.reverse()
            } else {
                ord
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        out = present.into_iter().map(|(_, r)| r).chain(missing).collect();
    }
    Ok(out)
}

/// `results._cursor_mismatch`.
pub(crate) fn cursor_mismatch() -> ConditionError {
    ConditionError::new(
        "the cursor doesn't fit this query's order",
        "remove `cursor` to read from the first row",
    )
}

/// Python's exact comparison of a float with a cursor's number (an int compares exactly).
fn compare_number(mine: f64, theirs: &Key) -> Option<std::cmp::Ordering> {
    match theirs {
        Key::Float(f) => mine.partial_cmp(f),
        Key::Int(i) => {
            // Exact: a float against an integer of 64 bits.
            let as_float = *i as f64;
            match mine.partial_cmp(&as_float) {
                Some(std::cmp::Ordering::Equal) => {
                    // `as_float` may have rounded: compare the integer with the float's own value.
                    if mine.fract() != 0.0 || !mine.is_finite() {
                        return mine.partial_cmp(&as_float);
                    }
                    let whole = mine as i128;
                    Some(whole.cmp(&i128::from(*i)))
                }
                other => other,
            }
        }
        _ => None,
    }
}

/// `results._follows`: whether a table row sorts after `cursor`'s row in `sort_table`'s order. The
/// first term that differs decides, in its direction, no value last; rows equal on every term
/// follow by group key; the cursor's own group never follows.
fn follows(
    position: &[Term],
    group: &str,
    terms: &[(String, String)],
    cursor: &Cursor,
) -> Result<bool, Fail> {
    if group == cursor.row {
        return Ok(false);
    }
    for (((_, direction), mine), theirs) in terms.iter().zip(position).zip(&cursor.keys) {
        let asc = direction == "asc";
        match (mine, theirs) {
            (Term::Value(None), Key::None) => continue,
            (Term::Value(None), _) => return Ok(true),
            (_, Key::None) => return Ok(false),
            (Term::Text(m), Key::Str(t)) => {
                if m != t {
                    return Ok((m > t) == asc);
                }
            }
            (Term::Text(_), _) | (_, Key::Str(_)) => return Err(cursor_mismatch().into()),
            (Term::Value(Some(m)), number) => match compare_number(*m, number) {
                Some(std::cmp::Ordering::Equal) => {}
                Some(ord) => return Ok((ord == std::cmp::Ordering::Greater) == asc),
                None => return Ok(asc),
            },
        }
    }
    Ok(group > cursor.row.as_str())
}

/// A `TableResult`: `rows`, `ordered`, then `truncated` and `nextCursor` when set.
fn table_result(
    rows: &[TableRow],
    ordered: bool,
    flags: &[(&str, bool)],
    next: Option<String>,
) -> RowValue {
    let rows = rows
        .iter()
        .map(|r| {
            obj(vec![
                ("group", RowValue::Str(r.group.clone())),
                (
                    "values",
                    RowValue::Map(r.values.iter().map(|(k, v)| (k.clone(), num(*v))).collect()),
                ),
            ])
        })
        .collect();
    let mut items = vec![
        ("rows", RowValue::Array(rows)),
        ("ordered", RowValue::Bool(ordered)),
    ];
    for (flag, set) in flags {
        if *set {
            items.push((flag, RowValue::Bool(true)));
        }
    }
    if let Some(token) = next {
        items.push(("nextCursor", RowValue::Str(token)));
    }
    obj(items)
}

pub(crate) fn obj(items: Vec<(&str, RowValue)>) -> RowValue {
    RowValue::Map(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn num(v: Option<f64>) -> RowValue {
    v.map_or(RowValue::Null, RowValue::Float)
}

/// `results._time_series`: each output per bucket that has a row in some query, then per group (a
/// ranked series' other last); `otherGroups` when the first output folded groups. The buckets are
/// `step` seconds wide when given ([`series_step`]), else the document's `step`. Returns the result
/// and how many groups its points name.
async fn time_series(
    runner: &mut Runner,
    doc: &QueryDoc,
    span: Span,
    outputs: &[String],
    t: Timestamp,
    step: Option<i64>,
) -> Result<(RowValue, usize), Fail> {
    let step = match step {
        Some(step) => step,
        None => doc
            .step
            .as_ref()
            .ok_or_else(|| Refusal::invalid("a time series without a step"))?
            .seconds(),
    };
    let series = sparse_series(runner, &doc.queries, &doc.formulas, span, step, t).await?;
    let mut points = Vec::new();
    let mut named: BTreeSet<String> = BTreeSet::new();
    for (b, results) in &series.operands {
        let operand = |name: &str| -> Result<&Operand, Fail> {
            results.get(&name.to_string()).ok_or_else(|| {
                Refusal::invalid(format!(
                    "output {} was never computed (Python raises KeyError)",
                    str_repr(name)
                ))
                .into()
            })
        };
        let mut groups: BTreeSet<String> = BTreeSet::new();
        for o in outputs {
            groups.extend(operand(o)?.values.keys().cloned());
        }
        // A ranked series' other comes last.
        let mut ordered: Vec<&String> = groups
            .iter()
            .filter(|g| g.as_str() != OTHER_GROUP)
            .collect();
        ordered.extend(groups.iter().filter(|g| g.as_str() == OTHER_GROUP));
        for g in ordered {
            let mut values: OMap<String, Option<f64>> = OMap::new();
            for o in outputs {
                values.insert(o.clone(), lookup(operand(o)?, g));
            }
            let first = outputs
                .first()
                .and_then(|o| values.get(o).copied())
                .flatten();
            named.insert(g.clone());
            points.push(obj(vec![
                ("bucket", RowValue::Str(b.iso())),
                ("group", RowValue::Str(g.clone())),
                ("value", num(first)),
                (
                    "values",
                    RowValue::Map(values.iter().map(|(k, v)| (k.clone(), num(*v))).collect()),
                ),
            ]));
        }
    }
    let mut items = vec![("points", RowValue::Array(points))];
    if let Some(first) = outputs.first() {
        if let Some(n) = series.other_groups.get(first) {
            items.push(("otherGroups", RowValue::Int(i128::from(*n))));
        }
    }
    Ok((obj(items), named.len()))
}
