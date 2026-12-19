//! Evaluate a monitor at one evaluation time, in aggregate mode
//! or each new row.
//!
//! 1. Each query runs over its window `(t - w, t]` (its own `window` overrides the monitor's;
//!    `shift: s` moves it to `(t - s - w, t - s]`), as one value per group.
//! 2. Formulas combine the queries per group with the union rule: a missing count, distinct count
//!    or rate reads 0, any other missing value is null, and division by zero is null.
//! 3. `detect` decides per group. A null value never fires.
//!
//! Ported: `check_condition`, `check_queries`, `monitor_spans`, `compute`, `detect_groups` (a
//! threshold with or without `minShareOfGroups`, an anomaly, a forecast, and `all`/`any` of them),
//! `_evaluate_with` (with semijoins, anomaly bands and forecasts), `_each_new_row` and `plans_of`.
//! With a rollup catalog (`EvaluateOptions::rollups`) every query is planned as
//! `rollup_sql.rollup_planner` plans it, and split queries are merged (`compile::backend`).
//!
//! What stays with the caller, who owns the clock and the I/O: the 60-second check budget
//! (`ConditionDeadline`: capping `max_execution_time` at the time left, failing a read that runs
//! past it, and the final `deadline.check()`), the encodings version check around the evaluation
//! (`with_current_encodings`), and a `MetricTypeCache` (pass its fresh entries in, store
//! [`Evaluation::looked_up_metric_types`] after).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use crate::anomaly::{
    detect_leaf, series_with_runner, AnomalyBand, AnomalyDecision, MAX_WITHIN_SECONDS,
};
use crate::compile::backend::{compile_query, CompileRequest};
use crate::compile::decode::{parse_group_key, Labels, Operand};
use crate::compile::formulas::{compare, eval_formula, lookup};
use crate::compile::raw::{new_rows_sql, typed_new_rows_sql, WAITING_FIRST};
use crate::compile::runner::{semijoin_names, Fits, LookedUpType, NamedSets, Runner};
use crate::compile::series::dependencies;
use crate::compile::spans::Span;
use crate::compile::sql::{default_resolver, filter_sql, group_exprs, FilterEnv, Params};
use crate::contract::{
    Anomaly, Comparator, Compound, CompoundKind, Detect, Forecast, Leaf, Monitor, Query, Signal,
    Threshold,
};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::forecast::{check_forecasts, forecast_decisions, ForecastDecision};
use crate::interfaces::{
    ConditionResult, EmptyCount, GroupEvidence, GroupResult, HistogramSource, LeafEvidence,
    MetricType, NewRows, QueryPlan, RawRow, RowCursor,
};
use crate::omap::OMap;
use crate::parser::{call, Parser};
use crate::pyfmt::str_repr;
use crate::sansio::{Io, ReadOutcome, ReadRequest};
use crate::scope::ReadScope;
use crate::time::Timestamp;
use crate::value::SettingValue;

/// `MONITOR_QUERY_SETTINGS`, with `max_execution_time` as
/// `ConditionDeadline.query_settings` leaves it while 30 seconds or more of the check's budget remain.
pub fn monitor_query_settings() -> Vec<(String, SettingValue)> {
    vec![
        ("max_execution_time".into(), SettingValue::Int(30)),
        ("max_result_rows".into(), SettingValue::Int(5000)),
        (
            "result_overflow_mode".into(),
            SettingValue::Str("throw".into()),
        ),
        ("max_memory_usage".into(), SettingValue::Int(500_000_000)),
        (
            "max_bytes_to_read".into(),
            SettingValue::Int(10_000_000_000),
        ),
        ("readonly".into(), SettingValue::Int(1)),
    ]
}

/// `monitor_results.MAX_RESULT_GROUPS`.
pub const MAX_RESULT_GROUPS: usize = 1000;
/// `evaluate.WORST_GROUPS`.
const WORST_GROUPS: usize = 10;

/// The Observation encodings at this check (`with_current_encodings`' `observations`).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Observations {
    /// No encoding source is registered, or no query reads traces or logs: every read is today's
    /// rows only.
    #[default]
    NoSource,
    /// The catalog the caller read for this attempt
    /// ([`ObservationCatalog::from_encodings`](crate::compile::observation::ObservationCatalog::from_encodings)):
    /// traces and logs reads also read the typed Observation rows of its encodings.
    Catalog(Arc<crate::compile::observation::ObservationCatalog>),
}

/// What `evaluate_condition` takes besides the document, the time and where it reads.
#[derive(Clone, Debug)]
pub struct EvaluateOptions {
    /// `empty_count`: what an ungrouped count, distinct count, sum or rate reads over no rows.
    pub empty_count: EmptyCount,
    /// `metric_types`: types the caller knows (from describe_telemetry); others are looked up.
    pub metric_types: Vec<(String, MetricType)>,
    /// A `MetricTypeCache`'s entries for this scope read within its TTL, or None without a cache.
    pub cached_metric_types: Option<Vec<(String, LookedUpType)>>,
    /// The members of each named set at this check (`resolve_named_set`), by name.
    pub named_sets: HashMap<String, Vec<String>>,
    /// `catalog` and `planner`: the scope's rollup catalog and the planner's clock (the caller
    /// reads the catalog, see [`crate::rollups`]); None: every query reads raw rows
    /// (`raw_planner`).
    pub rollups: Option<crate::rollups::Routing>,
    pub observations: Observations,
    /// An each-new-row monitor's stored cursor (`cursor=`), None on its first check. A bare time
    /// (Python's `datetime` cursor) is a cursor without a hash.
    pub cursor: Option<RowCursor>,
    /// An anomaly monitor's stored bands (`bands=`: the current version's `monitor_anomaly_bands`
    /// rows), None when none are loaded.
    pub bands: Option<Vec<AnomalyBand>>,
}

impl Default for EvaluateOptions {
    fn default() -> EvaluateOptions {
        EvaluateOptions {
            empty_count: EmptyCount::Zero,
            metric_types: Vec::new(),
            cached_metric_types: None,
            named_sets: HashMap::new(),
            rollups: None,
            observations: Observations::NoSource,
            cursor: None,
            bands: None,
        }
    }
}

/// What an [`Evaluation`] wants next, or how it ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Run this read and [`Evaluation::resume`] with its rows or its failure.
    NeedRead(ReadRequest),
    /// The check's result (an evaluation error is a result with `error` set, as in Python).
    Done(ConditionResult),
    /// Stopped without a result: what Python raises, or what this crate doesn't run yet.
    Refused(Refusal),
}

type Outcome = Result<ConditionResult, Refusal>;
type Task = Pin<Box<dyn Future<Output = (Outcome, Vec<(String, LookedUpType)>)> + Send>>;

/// One check of a monitor, as a state machine: [`Evaluation::start`], then [`Evaluation::resume`]
/// with each read's answer until it is done.
pub struct Evaluation {
    task: Option<Task>,
    io: Io,
    awaiting: bool,
    looked_up: Vec<(String, LookedUpType)>,
}

impl Evaluation {
    /// `evaluate_condition(doc, eval_time, ...)` before its first read, every read in `scope`.
    pub fn new(
        doc: Monitor,
        eval_time: Timestamp,
        scope: ReadScope,
        options: EvaluateOptions,
        parser: Arc<dyn Parser>,
    ) -> Evaluation {
        let io = Io::default();
        let task: Task = Box::pin(run(doc, eval_time, scope, options, parser, io.clone()));
        Evaluation {
            task: Some(task),
            io,
            awaiting: false,
            looked_up: Vec::new(),
        }
    }

    /// Run until the first read, or the end.
    pub fn start(&mut self) -> Step {
        if self.awaiting {
            return Step::Refused(Refusal::invalid(
                "the evaluation is waiting for a read's answer: call resume",
            ));
        }
        self.poll()
    }

    /// Answer the read the last step asked for, and run until the next one, or the end.
    pub fn resume(&mut self, outcome: ReadOutcome) -> Step {
        if !self.awaiting {
            return Step::Refused(Refusal::invalid("no read is waiting for an answer"));
        }
        match self.io.slot.lock() {
            Ok(mut slot) => slot.answer = Some(outcome),
            Err(_) => return Step::Refused(Refusal::invalid("the read slot was poisoned")),
        }
        self.awaiting = false;
        self.poll()
    }

    /// The metric types this check looked up (to keep in a `MetricTypeCache`), once it is done.
    pub fn looked_up_metric_types(&self) -> &[(String, LookedUpType)] {
        &self.looked_up
    }

    fn poll(&mut self) -> Step {
        let Some(task) = self.task.as_mut() else {
            return Step::Refused(Refusal::invalid("the evaluation has finished"));
        };
        let mut cx = Context::from_waker(Waker::noop());
        match task.as_mut().poll(&mut cx) {
            Poll::Ready((outcome, looked_up)) => {
                self.task = None;
                self.looked_up = looked_up;
                match outcome {
                    Ok(result) => Step::Done(result),
                    Err(refusal) => Step::Refused(refusal),
                }
            }
            Poll::Pending => {
                let pending = match self.io.slot.lock() {
                    Ok(mut slot) => slot.pending.take(),
                    Err(_) => None,
                };
                match pending {
                    Some(request) => {
                        self.awaiting = true;
                        Step::NeedRead(request)
                    }
                    None => {
                        self.task = None;
                        Step::Refused(Refusal::invalid(
                            "the evaluation stopped without asking for a read",
                        ))
                    }
                }
            }
        }
    }
}

/// The whole check: `check_condition`, then `evaluate_condition`'s attempt.
async fn run(
    doc: Monitor,
    t: Timestamp,
    scope: ReadScope,
    options: EvaluateOptions,
    parser: Arc<dyn Parser>,
    io: Io,
) -> (Outcome, Vec<(String, LookedUpType)>) {
    // What decoding the stored document would refuse (validate_condition's text checks), first.
    match crate::validate::decode_problems(&doc, &*parser) {
        Ok(problems) if !problems.is_empty() => {
            return (
                Err(Refusal::Condition(crate::validate::decode_error(&problems))),
                Vec::new(),
            )
        }
        Ok(_) => {}
        Err(fail) => return (Err(refusal(fail)), Vec::new()),
    }
    if let Err(fail) = check_condition(&doc, &*parser) {
        return (Err(refusal(fail)), Vec::new());
    }
    let cached = options
        .cached_metric_types
        .as_ref()
        .map(|c| c.iter().cloned().collect::<HashMap<_, _>>());
    let mut runner = Runner::new(
        scope,
        io,
        &monitor_query_settings(),
        NamedSets {
            members: options.named_sets.clone(),
        },
        options.empty_count,
        &options.metric_types,
        cached,
        parser,
    );
    if let Observations::Catalog(catalog) = &options.observations {
        runner.set_observations(Some(catalog.clone()));
    }
    runner.routing = options.rollups.clone();
    let outcome = if doc.mode == "each_new_row" {
        each_new_row(&mut runner, &doc, t, options.cursor.clone()).await
    } else {
        evaluate_with(&mut runner, &doc, t, options.bands.as_deref()).await
    };
    (outcome, std::mem::take(&mut runner.looked_up))
}

fn refusal(fail: Fail) -> Refusal {
    match fail {
        Fail::Condition(e) => Refusal::Condition(e),
        Fail::QueryFailed(text) => Refusal::Condition(ConditionError::from_text(text)),
        Fail::Refused(r) => r,
    }
}

/// `evaluate._unsupported`.
fn unsupported(what: &str, fix: &str) -> ConditionError {
    ConditionError::new(format!("{what} isn't supported yet"), fix)
}

/// `evaluate.check_condition` for a monitor: the save-time compile check, needing no ClickHouse.
pub fn check_condition(doc: &Monitor, parser: &dyn Parser) -> Result<(), Fail> {
    if !doc.trace_operators.is_empty() {
        return Err(unsupported(
            "trace operators",
            "express the condition with traces queries and formulas",
        )
        .into());
    }
    if doc.mode == "each_new_row" {
        check_each_new_row(doc, parser)?;
    }
    let leaves: Vec<Leaf> = match &doc.detect {
        Detect::Compound(c) => c.conditions.clone(),
        Detect::Threshold(l) => vec![Leaf::Threshold(l.clone())],
        Detect::Anomaly(l) => vec![Leaf::Anomaly(l.clone())],
        Detect::Forecast(l) => vec![Leaf::Forecast(l.clone())],
        Detect::Outlier(l) => vec![Leaf::Outlier(l.clone())],
        Detect::Composite { .. } => {
            return Err(unsupported(
                "detect kind 'composite'",
                "use a threshold, an anomaly or a linear forecast",
            )
            .into());
        }
    };
    for leaf in &leaves {
        if let Leaf::Outlier(_) = leaf {
            return Err(unsupported(
                "detect kind 'outlier'",
                "use a threshold, an anomaly or a linear forecast",
            )
            .into());
        }
        if let (Detect::Compound(c), Leaf::Threshold(t)) = (&doc.detect, leaf) {
            if t.min_share_of_groups.is_some() {
                return Err(unsupported(
                    &format!("minShareOfGroups inside {}", c.kind.as_str()),
                    "use it on a single threshold, or remove it so the leaf decides per group",
                )
                .into());
            }
        }
    }
    check_anomaly(doc, &leaves, parser)?;
    let forecasts: Vec<&Forecast> = leaves
        .iter()
        .filter_map(|l| match l {
            Leaf::Forecast(f) => Some(f),
            _ => None,
        })
        .collect();
    check_forecasts(doc, &forecasts, parser)?;
    // A window or shift too long to represent.
    let jan_2026 = Timestamp::from_civil(2026, 1, 1, 0, 0, 0, 0)
        .ok_or_else(|| Refusal::invalid("2026-01-01 isn't a time"))?;
    monitor_spans(doc, jan_2026)?;
    check_queries(&doc.queries, parser)?;
    for f in &doc.formulas {
        call::formula(parser, &f.expression)?;
    }
    Ok(())
}

/// `evaluate._check_anomaly`: one anomaly `on` per monitor (its bands are stored per group, not per
/// query), a trigger window of at most 24 hours, and whole-minute shifts on what it reads.
fn check_anomaly(doc: &Monitor, leaves: &[Leaf], parser: &dyn Parser) -> Result<(), Fail> {
    let anomalies: Vec<&Anomaly> = leaves
        .iter()
        .filter_map(|l| match l {
            Leaf::Anomaly(a) => Some(a),
            _ => None,
        })
        .collect();
    let ons: BTreeSet<&str> = anomalies.iter().map(|a| a.on.as_str()).collect();
    if ons.len() > 1 {
        return Err(ConditionError::new(
            format!(
                "the anomaly leaves watch different values ({}), but a monitor's bands are stored per group only",
                ons.iter().copied().collect::<Vec<_>>().join(", ")
            ),
            "use one anomaly leaf, or the same `on` in every anomaly leaf",
        )
        .into());
    }
    for a in &anomalies {
        if a.trigger.within.seconds() > MAX_WITHIN_SECONDS {
            return Err(ConditionError::new(
                format!(
                    "anomaly trigger within {} is over the 24h limit: every check reads the window's per-minute points",
                    a.trigger.within.text()
                ),
                "use a trigger within of 24h or less",
            )
            .into());
        }
    }
    if let Some(first) = anomalies.first() {
        let (queries, _) = dependencies(
            &doc.queries,
            &doc.formulas,
            &[first.on.as_str()],
            true,
            parser,
        )?;
        for q in &queries {
            if let Some(shift) = &q.shift {
                if shift.seconds() % 60 != 0 {
                    return Err(ConditionError::new(
                        format!("query {}: shift {} isn't a whole number of minutes, and anomaly points are per minute", str_repr(&q.name), shift.text()),
                        "use a shift in whole minutes",
                    )
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// `evaluate._check_each_new_row`.
fn check_each_new_row(doc: &Monitor, parser: &dyn Parser) -> Result<(), Fail> {
    let Some(q) = doc.queries.first() else {
        return Ok(());
    };
    let threshold_on_query = matches!(&doc.detect, Detect::Threshold(t) if t.on == q.name && t.min_share_of_groups.is_none());
    if !threshold_on_query {
        return Err(unsupported(
            "mode each_new_row with a detect other than a threshold on its query",
            &format!("use detect {{\"kind\": \"threshold\", \"on\": \"{}\", \"op\": \">\", \"value\": 0}}", q.name),
        )
        .into());
    }
    if !doc.formulas.is_empty() {
        return Err(unsupported(
            "formulas in mode each_new_row",
            "remove them: the threshold compares how many new rows a check emits",
        )
        .into());
    }
    if call::aggregation(parser, q.aggregation_or("count()"))?.func != "count" {
        let shown = q.aggregation.clone().unwrap_or_else(|| "None".into());
        return Err(unsupported(
            &format!("aggregation {shown} in mode each_new_row"),
            "use count(): each new row is emitted once",
        )
        .into());
    }
    let options = [
        ("groupBy", !q.group_by.is_empty()),
        ("perEntity", q.per_entity.is_some()),
        ("having", q.having_text().is_some()),
        ("shift", q.shift.is_some()),
    ];
    if let Some((option, _)) = options.iter().find(|(_, set)| *set) {
        return Err(unsupported(
            &format!("{option} in mode each_new_row"),
            &format!("remove {option}: each new row is emitted on its own"),
        )
        .into());
    }
    Ok(())
}

/// `evaluate.check_queries`: compile every query once, statically.
fn check_queries(queries: &[Query], parser: &dyn Parser) -> Result<(), Fail> {
    let jan_2026 = Timestamp::from_civil(2026, 1, 1, 0, 0, 0, 0)
        .ok_or_else(|| Refusal::invalid("2026-01-01 isn't a time"))?;
    let span = Span::window(jan_2026, 300)
        .ok_or_else(|| Refusal::invalid("the check window isn't a time"))?;
    // IN query('Q') compiles here against an empty value list.
    let semijoins: HashMap<String, Vec<String>> = queries
        .iter()
        .map(|q| (q.name.clone(), Vec::new()))
        .collect();
    let known = |name: &str| NamedSets::known(name);
    for q in queries {
        if q.signal == Signal::Metrics {
            if q.having_text().is_some() {
                return Err(unsupported(
                    &format!("query {}: having on a metrics query", str_repr(&q.name)),
                    "remove it and compare the value in detect",
                )
                .into());
            }
            let env = FilterEnv {
                named_sets: &known,
                resolver: &default_resolver,
                semijoins: Some(&semijoins),
                parser,
            };
            filter_sql(q.filter.as_deref(), Signal::Metrics, &Params::new(), &env)?;
            group_exprs(Signal::Metrics, &q.group_by, &default_resolver)?;
            continue;
        }
        let request = CompileRequest {
            query: q,
            span,
            named_sets: &known,
            step: None,
            per_series: false,
            metric_type: None,
            histogram_source: HistogramSource::Explicit,
            empty_count: EmptyCount::Zero,
            semijoins: &semijoins,
            parser,
            observations: None,
            segments: &[],
            top: None,
        };
        compile_query(&request, crate::compile::backend::RAW)?;
    }
    Ok(())
}

/// `evaluate.monitor_spans`: each query's window at `t`, `(t - s - w, t - s]` (SEMANTICS §1).
pub fn monitor_spans(doc: &Monitor, t: Timestamp) -> Result<OMap<String, Span>, ConditionError> {
    let mut out = OMap::new();
    for q in &doc.queries {
        let Some(window) = q.window.as_ref().or(doc.window.as_ref()) else {
            return Err(ConditionError::new(
                format!("query {} has no window", str_repr(&q.name)),
                "set \"window\" on the monitor or the query",
            ));
        };
        let end = match &q.shift {
            Some(shift) => t.minus_seconds(shift.seconds()),
            None => Some(t),
        };
        match end.and_then(|end| Span::window(end, window.seconds())) {
            Some(span) => out.insert(q.name.clone(), span),
            None => {
                return Err(ConditionError::new(
                    format!(
                        "query {}: its window ({}) and shift ({}) reach outside the times Struct can read",
                        str_repr(&q.name),
                        window.text(),
                        q.shift.as_ref().map_or("none", |s| s.text())
                    ),
                    "use a window and a shift of at most 366 days",
                ))
            }
        }
    }
    Ok(out)
}

/// `evaluate.compute`: every query over its span, then every formula in order.
async fn compute(
    runner: &mut Runner,
    doc: &Monitor,
    spans: &OMap<String, Span>,
    now: Timestamp,
) -> Result<OMap<String, Operand>, Fail> {
    compute_queries(runner, &doc.queries, &doc.formulas, spans, now).await
}

/// `evaluate.compute(runner, queries, formulas, spans, now)`: every query over its span (those an
/// `IN query('Q')` reads first, in document order), then every formula in order.
pub(crate) async fn compute_queries(
    runner: &mut Runner,
    queries: &[Query],
    formulas: &[crate::contract::Formula],
    spans: &OMap<String, Span>,
    now: Timestamp,
) -> Result<OMap<String, Operand>, Fail> {
    let targets = semijoin_names(queries, &*runner.parser)?;
    // The targets first, in document order (Python's stable sort on `name not in targets`).
    let mut order: Vec<&Query> = queries
        .iter()
        .filter(|q| targets.contains(&q.name))
        .collect();
    order.extend(queries.iter().filter(|q| !targets.contains(&q.name)));
    let mut results: OMap<String, Operand> = OMap::new();
    for q in order {
        let span = *spans
            .get(&q.name)
            .ok_or_else(|| Refusal::invalid(format!("no span for query {}", q.name)))?;
        let operand = runner.run(q, span).await?;
        if targets.contains(&q.name) {
            runner.keep_semijoin_values(q, &operand)?;
        }
        results.insert(q.name.clone(), operand);
    }
    for f in formulas {
        let tree = call::formula(&*runner.parser, &f.expression)?;
        let operand = eval_formula(&tree, &results, now)?;
        results.insert(f.name.clone(), operand);
    }
    Ok(results)
}

/// `evaluate.check_condition` for a query document: the save-time compile check, needing no
/// ClickHouse (`_check_query_document`, `check_queries`, every formula).
pub fn check_query_document(
    doc: &crate::contract::QueryDoc,
    parser: &dyn Parser,
    scope: &ReadScope,
) -> Result<(), Fail> {
    use crate::contract::ResultKind;
    if !doc.trace_operators.is_empty() {
        return Err(unsupported(
            "trace operators",
            "express the condition with traces queries and formulas",
        )
        .into());
    }
    let outputs = doc.resolved_outputs();
    let target = outputs
        .first()
        .and_then(|o| doc.queries.iter().find(|q| &q.name == o));
    if doc.result == ResultKind::TraceSummary || doc.count.is_some() {
        if let Some(t) = target.filter(|t| t.signal != Signal::Traces) {
            return Err(ConditionError::new(
                format!(
                    "{} needs a traces query, and {} reads {}",
                    if doc.count.is_some() {
                        "count traces"
                    } else {
                        "trace_summary"
                    },
                    str_repr(&t.name),
                    t.signal.as_str()
                ),
                "set the query's \"signal\" to \"traces\"",
            )
            .into());
        }
    }
    if doc.result == ResultKind::Raw {
        if let Some(t) = target {
            if t.signal == Signal::Metrics {
                return Err(ConditionError::new(
                    "result raw reads individual rows, which metrics queries don't have",
                    "use result scalar, table or time_series for metrics, or a traces or logs query",
                )
                .into());
            }
            let names = t
                .select
                .iter()
                .flatten()
                .chain(t.order.iter().flatten().map(|o| &o.by));
            for name in names {
                if crate::compile::decode::hidden(name, scope) {
                    return Err(ConditionError::new(
                        format!("field {} isn't available", str_repr(name)),
                        "use another field; describe_telemetry lists them",
                    )
                    .into());
                }
            }
        }
    }
    if let (ResultKind::TimeSeries, Some(step)) = (doc.result, &doc.step) {
        for q in &doc.queries {
            if let Some(shift) = &q.shift {
                if shift.seconds() % step.seconds() != 0 {
                    return Err(ConditionError::new(
                        format!(
                            "query {}: shift {} isn't a whole number of {} steps, so its buckets wouldn't line up",
                            str_repr(&q.name),
                            shift.text(),
                            step.text()
                        ),
                        "use a shift that is a multiple of the step, or a step that divides the shift",
                    )
                    .into());
                }
            }
        }
    }
    check_queries(&doc.queries, parser)?;
    for f in &doc.formulas {
        call::formula(parser, &f.expression)?;
    }
    Ok(())
}

fn threshold_evidence(leaf: &Threshold, value: Option<f64>, fires: bool) -> LeafEvidence {
    LeafEvidence {
        kind: "threshold".into(),
        on: leaf.on.clone(),
        value,
        fires,
        op: Some(leaf.op.as_str().into()),
        limit: Some(leaf.value),
        ..LeafEvidence::default()
    }
}

/// A leaf decided per group outside the window results (`evaluate.LeafDecision`).
#[derive(Clone, Debug, PartialEq)]
pub enum LeafDecision {
    Anomaly(AnomalyDecision),
    Forecast(ForecastDecision),
}

impl LeafDecision {
    fn value(&self) -> Option<f64> {
        match self {
            LeafDecision::Anomaly(a) => a.value,
            LeafDecision::Forecast(f) => f.value,
        }
    }

    fn fires(&self) -> bool {
        match self {
            LeafDecision::Anomaly(a) => a.fires,
            LeafDecision::Forecast(f) => f.fires,
        }
    }
}

/// Each decided leaf's decisions by group, by the leaf's index.
pub type Decided = OMap<usize, OMap<String, LeafDecision>>;

/// `evaluate._leaf_evidence`: one leaf's evidence: a threshold's comparison, an anomaly's band.
fn leaf_evidence(
    leaf: &Leaf,
    value: Option<f64>,
    fires: bool,
    decision: Option<&LeafDecision>,
) -> Result<LeafEvidence, Fail> {
    match leaf {
        Leaf::Threshold(t) => Ok(threshold_evidence(t, value, fires)),
        Leaf::Anomaly(a) => {
            let base = LeafEvidence {
                kind: "anomaly".into(),
                on: a.on.clone(),
                value,
                fires,
                ..LeafEvidence::default()
            };
            Ok(match decision {
                Some(LeafDecision::Anomaly(d)) => LeafEvidence {
                    center: d.center,
                    low: d.low,
                    high: d.high,
                    left: d.left.map(str::to_string),
                    outside: Some(d.outside),
                    counted: Some(d.counted),
                    state: Some(d.state.to_string()),
                    ..base
                },
                _ => base,
            })
        }
        Leaf::Forecast(f) => {
            let d = match decision {
                Some(LeafDecision::Forecast(d)) => Some(d),
                _ => None,
            };
            Ok(LeafEvidence {
                kind: "forecast".into(),
                on: f.on.clone(),
                value,
                fires,
                op: Some(f.op.as_str().into()),
                limit: Some(f.value),
                horizon_seconds: Some(f.horizon.seconds()),
                slope_per_hour: d.and_then(|d| d.slope_per_hour),
                fitted_now: d.and_then(|d| d.fitted_now),
                crossing_at: d.and_then(|d| d.crossing_at),
                points: d.map(|d| d.points),
                ..LeafEvidence::default()
            })
        }
        other => Err(ConditionError::new(
            format!(
                "detect kind {} inside all/any isn't supported yet",
                str_repr(other.kind())
            ),
            "use threshold or anomaly leaves",
        )
        .into()),
    }
}

/// `evaluate._decision_for`: a group's decision; an ungrouped leaf's single decision broadcasts.
fn decision_for<'a>(
    decisions: &'a OMap<String, LeafDecision>,
    g: &str,
) -> Option<&'a LeafDecision> {
    decisions.get(&g.to_string()).or_else(|| {
        let only_ungrouped = decisions.len() == 1 && decisions.contains_key(&String::new());
        if only_ungrouped {
            decisions.get(&String::new())
        } else {
            None
        }
    })
}

/// `evaluate._operands`: every query's and formula's value for group `g`, by name.
fn operands(results: &OMap<String, Operand>, g: &str) -> Vec<(String, Option<f64>)> {
    results
        .iter()
        .map(|(name, operand)| (name.clone(), lookup(operand, g)))
        .collect()
}

/// `evaluate._worst`: up to `WORST_GROUPS` of `groups` with their values, furthest past `op` first.
fn worst(
    values: &OMap<String, Option<f64>>,
    groups: &[String],
    op: Comparator,
) -> Vec<(String, f64)> {
    let lowest = matches!(op, Comparator::Lt | Comparator::Le);
    let mut ranked: Vec<(String, f64)> = groups
        .iter()
        .filter_map(|g| values.get(g).copied().flatten().map(|v| (g.clone(), v)))
        .collect();
    ranked.sort_by(|a, b| {
        let (ka, kb) = if lowest { (a.1, b.1) } else { (-a.1, -b.1) };
        ka.partial_cmp(&kb)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(WORST_GROUPS);
    ranked
}

fn operand_of<'a>(results: &'a OMap<String, Operand>, name: &str) -> Result<&'a Operand, Fail> {
    results.get(&name.to_string()).ok_or_else(|| {
        Refusal::invalid(format!(
            "detect reads {}, which nothing computed (Python raises KeyError)",
            str_repr(name)
        ))
        .into()
    })
}

/// `evaluate.detect_groups`: `detect` per group over the computed queries and formulas, sorted by
/// group key. A leaf in `decided` (an anomaly) takes its per-group decisions from there.
pub fn detect_groups(
    doc: &Monitor,
    results: &OMap<String, Operand>,
    decided: &Decided,
    labels_by_group: &OMap<String, Labels>,
    parser: &dyn Parser,
) -> Result<Vec<GroupResult>, Fail> {
    let named = |g: &str| -> Labels {
        labels_by_group
            .get(&g.to_string())
            .filter(|l| !l.is_empty())
            .cloned()
            .unwrap_or_else(|| parse_group_key(g))
    };
    let single = match &doc.detect {
        Detect::Anomaly(a) => Some(Leaf::Anomaly(a.clone())),
        Detect::Forecast(f) => Some(Leaf::Forecast(f.clone())),
        _ => None,
    };
    match &doc.detect {
        Detect::Anomaly(_) | Detect::Forecast(_) => {
            let Some(leaf) = single else {
                return Ok(Vec::new());
            };
            let mut sorted: Vec<(&String, &LeafDecision)> = decided
                .get(&0)
                .map(|d| d.iter().collect())
                .unwrap_or_default();
            sorted.sort_by(|x, y| x.0.cmp(y.0));
            let mut out = Vec::with_capacity(sorted.len());
            for (g, dec) in sorted {
                out.push(GroupResult {
                    key: g.clone(),
                    labels: named(g),
                    value: dec.value(),
                    breach: dec.fires(),
                    missing: dec.value().is_none(),
                    leaves: None,
                    evidence: Some(GroupEvidence {
                        leaves: vec![leaf_evidence(&leaf, dec.value(), dec.fires(), Some(dec))?],
                        operands: Vec::new(),
                        breaching: None,
                        considered: None,
                        min_share: None,
                        worst: Vec::new(),
                    }),
                });
            }
            Ok(out)
        }
        Detect::Threshold(d) => threshold_groups(d, results),
        Detect::Compound(c) => compound_groups(doc, c, results, decided, &named, parser),
        other => Err(ConditionError::new(
            format!("detect kind {} isn't supported yet", str_repr(other.kind())),
            "use a threshold",
        )
        .into()),
    }
}

fn threshold_groups(
    d: &Threshold,
    results: &OMap<String, Operand>,
) -> Result<Vec<GroupResult>, Fail> {
    let on = operand_of(results, &d.on)?;
    if let Some(min_share) = d.min_share_of_groups {
        let considered: Vec<String> = on
            .values
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(g, _)| g.clone())
            .collect();
        let firing: Vec<String> = considered
            .iter()
            .filter(|g| compare(on.values.get(g).copied().flatten(), d.op, d.value))
            .cloned()
            .collect();
        let share = if considered.is_empty() {
            0.0
        } else {
            firing.len() as f64 / considered.len() as f64
        };
        let share_fires = !considered.is_empty() && share >= min_share;
        let breadth = GroupEvidence {
            leaves: vec![threshold_evidence(d, Some(share), share_fires)],
            operands: Vec::new(),
            breaching: Some(firing.len() as i64),
            considered: Some(considered.len() as i64),
            min_share: Some(min_share),
            worst: worst(&on.values, &firing, d.op),
        };
        return Ok(vec![GroupResult {
            key: String::new(),
            labels: Vec::new(),
            value: Some(share),
            breach: share_fires,
            missing: considered.is_empty(),
            leaves: None,
            evidence: Some(breadth),
        }]);
    }
    let mut sorted: Vec<(&String, &Option<f64>)> = on.values.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    Ok(sorted
        .into_iter()
        .map(|(g, v)| {
            let breach = compare(*v, d.op, d.value);
            GroupResult {
                key: g.clone(),
                labels: on.labels.get(g).cloned().unwrap_or_default(),
                value: *v,
                breach,
                missing: v.is_none(),
                leaves: None,
                evidence: Some(GroupEvidence {
                    leaves: vec![threshold_evidence(d, *v, breach)],
                    operands: operands(results, g),
                    breaching: None,
                    considered: None,
                    min_share: None,
                    worst: Vec::new(),
                }),
            }
        })
        .collect())
}

/// `evaluate._on_grouped`: whether `name` reads, directly or through formulas, a query with a `groupBy`.
fn on_grouped(doc: &Monitor, name: &str, parser: &dyn Parser) -> Result<bool, Fail> {
    let (queries, _) = dependencies(&doc.queries, &doc.formulas, &[name], true, parser)?;
    Ok(queries.iter().any(|q| !q.group_by.is_empty()))
}

fn compound_groups(
    doc: &Monitor,
    d: &Compound,
    results: &OMap<String, Operand>,
    decided: &Decided,
    named: &dyn Fn(&str) -> Labels,
    parser: &dyn Parser,
) -> Result<Vec<GroupResult>, Fail> {
    let mut grouped: Vec<BTreeSet<String>> = Vec::new();
    for (i, leaf) in d.conditions.iter().enumerate() {
        if decided.contains_key(&i) {
            continue;
        }
        let operand = operand_of(results, leaf.on())?;
        if !operand.keys.is_empty() {
            grouped.push(operand.values.keys().cloned().collect());
        }
    }
    for (i, decisions) in decided.iter() {
        let on = d
            .conditions
            .get(*i)
            .map(Leaf::on)
            .ok_or_else(|| Refusal::invalid("a decided leaf out of range"))?;
        if on_grouped(doc, on, parser)? {
            grouped.push(decisions.keys().cloned().collect());
        }
    }
    let groups: BTreeSet<String> = if grouped.is_empty() {
        BTreeSet::from([String::new()])
    } else {
        grouped.into_iter().flatten().collect()
    };
    let mut out = Vec::with_capacity(groups.len());
    for g in &groups {
        let mut values: Vec<Option<f64>> = Vec::new();
        let mut fires: Vec<bool> = Vec::new();
        let mut evidence: Vec<LeafEvidence> = Vec::new();
        for (i, leaf) in d.conditions.iter().enumerate() {
            if let Some(decisions) = decided.get(&i) {
                let dec = decision_for(decisions, g);
                let value = dec.and_then(LeafDecision::value);
                let fire = dec.is_some_and(LeafDecision::fires);
                values.push(value);
                fires.push(fire);
                evidence.push(leaf_evidence(leaf, value, fire, dec)?);
            } else {
                let v = lookup(operand_of(results, leaf.on())?, g);
                let fire = match leaf {
                    Leaf::Threshold(t) => compare(v, t.op, t.value),
                    other => {
                        return Err(ConditionError::new(
                            format!(
                                "detect kind {} inside all/any isn't supported yet",
                                str_repr(other.kind())
                            ),
                            "use threshold or anomaly leaves",
                        )
                        .into())
                    }
                };
                values.push(v);
                fires.push(fire);
                evidence.push(leaf_evidence(leaf, v, fire, None)?);
            }
        }
        let mut labels: Labels = Vec::new();
        for (i, leaf) in d.conditions.iter().enumerate() {
            if !decided.contains_key(&i) && labels.is_empty() {
                labels = operand_of(results, leaf.on())?
                    .labels
                    .get(g)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        if labels.is_empty() {
            labels = named(g);
        }
        let breach = match d.kind {
            CompoundKind::All => fires.iter().all(|f| *f),
            CompoundKind::Any => fires.iter().any(|f| *f),
        };
        out.push(GroupResult {
            key: g.clone(),
            labels,
            value: values.first().copied().flatten(),
            breach,
            missing: values.iter().all(Option::is_none),
            leaves: Some(fires),
            evidence: Some(GroupEvidence {
                leaves: evidence,
                operands: operands(results, g),
                breaching: None,
                considered: None,
                min_share: None,
                worst: Vec::new(),
            }),
        });
    }
    Ok(out)
}

/// `limits.check_group_count` for a monitor's check.
fn check_group_count(count: usize) -> Result<(), ConditionError> {
    if count > MAX_RESULT_GROUPS {
        return Err(ConditionError::new(
            format!(
                "the condition returned {count} groups, over the {MAX_RESULT_GROUPS}-group limit"
            ),
            "narrow its filter, or group by fewer or less varied fields",
        ));
    }
    Ok(())
}

/// `evaluate.plans_of`: each query's recorded plan, in document order.
fn plans_of(doc: &Monitor, runner: &Runner) -> Vec<QueryPlan> {
    doc.queries
        .iter()
        .filter_map(|q| runner.plans.get(&q.name).cloned())
        .collect()
}

/// `evaluate._evaluate_with` for the aggregate mode of threshold leaves. A failed query or a
/// `ConditionError` makes the check's `error`; anything else stops it.
async fn evaluate_with(
    runner: &mut Runner,
    doc: &Monitor,
    t: Timestamp,
    bands: Option<&[AnomalyBand]>,
) -> Outcome {
    match windowed_check(runner, doc, t, bands).await {
        Ok((groups, results)) => Ok(ConditionResult {
            eval_time: t,
            groups,
            notes: runner.notes.clone(),
            plans: plans_of(doc, runner),
            error: None,
            ungrouped: results
                .iter()
                .filter(|(_, operand)| operand.keys.is_empty())
                .map(|(name, operand)| {
                    (
                        name.clone(),
                        operand.values.get(&String::new()).copied().flatten(),
                    )
                })
                .collect(),
            new_rows: None,
        }),
        Err(Fail::Condition(e)) => Ok(error_result(runner, doc, t, e.text().to_string())),
        Err(Fail::QueryFailed(text)) => Ok(error_result(runner, doc, t, text)),
        Err(Fail::Refused(r)) => Err(r),
    }
}

/// Whether a check of `doc` reads the Observation encodings (`with_current_encodings`):
/// with an encoding source registered, only when a query reads traces or logs.
pub fn reads_encodings(doc: &Monitor) -> bool {
    doc.queries
        .iter()
        .any(|q| matches!(q.signal, Signal::Traces | Signal::Logs))
}

/// `evaluate_condition`'s answer when the encodings couldn't be read (or kept changing until the
/// deadline): the check's error, with no groups; an each-new-row cursor stays where it was.
pub fn unavailable_result(
    doc: &Monitor,
    eval_time: Timestamp,
    cursor: Option<RowCursor>,
    error: String,
) -> ConditionResult {
    if doc.mode == "each_new_row" {
        return rows_result(
            eval_time,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(error),
            Vec::new(),
            cursor,
        );
    }
    ConditionResult {
        eval_time,
        groups: Vec::new(),
        notes: Vec::new(),
        plans: Vec::new(),
        error: Some(error),
        ungrouped: Vec::new(),
        new_rows: None,
    }
}

fn error_result(runner: &Runner, doc: &Monitor, t: Timestamp, error: String) -> ConditionResult {
    ConditionResult {
        eval_time: t,
        groups: Vec::new(),
        notes: runner.notes.clone(),
        plans: plans_of(doc, runner),
        error: Some(error),
        ungrouped: Vec::new(),
        new_rows: None,
    }
}

/// `MONITOR_HISTORY_SETTINGS`: the monitor settings with room for
/// 100,000 rows (a history read's points).
pub fn monitor_history_settings() -> Vec<(String, SettingValue)> {
    monitor_query_settings()
        .into_iter()
        .map(|(k, v)| {
            if k == "max_result_rows" {
                (k, SettingValue::Int(100_000))
            } else {
                (k, v)
            }
        })
        .collect()
}

/// The leaves of the detect, as `_evaluate_with` lists them.
fn detect_leaves(doc: &Monitor) -> Vec<Leaf> {
    match &doc.detect {
        Detect::Compound(c) => c.conditions.clone(),
        Detect::Threshold(l) => vec![Leaf::Threshold(l.clone())],
        Detect::Anomaly(l) => vec![Leaf::Anomaly(l.clone())],
        Detect::Forecast(l) => vec![Leaf::Forecast(l.clone())],
        Detect::Outlier(l) => vec![Leaf::Outlier(l.clone())],
        Detect::Composite { .. } => Vec::new(),
    }
}

/// `evaluate.reusable_type`'s inputs: every metric query, and the metrics an anomaly's per-minute
/// series reads, which can't be read as a histogram.
fn fits_for(doc: &Monitor, leaves: &[Leaf], parser: &dyn Parser) -> Result<Fits, Fail> {
    let mut series = std::collections::HashSet::new();
    for leaf in leaves {
        // An anomaly follows a filter's IN query('Q') to its target; a forecast reads the target once.
        let (on, follow) = match leaf {
            Leaf::Anomaly(a) => (a.on.as_str(), true),
            Leaf::Forecast(f) => (f.on.as_str(), false),
            _ => continue,
        };
        {
            let (queries, _) = dependencies(&doc.queries, &doc.formulas, &[on], follow, parser)?;
            series.extend(
                queries
                    .iter()
                    .filter_map(|q| q.metric.as_ref().map(|m| m.metric.clone())),
            );
        }
    }
    Ok(Fits {
        metrics: doc
            .queries
            .iter()
            .filter_map(|q| q.metric.clone())
            .collect(),
        series,
    })
}

async fn windowed_check(
    runner: &mut Runner,
    doc: &Monitor,
    t: Timestamp,
    bands: Option<&[AnomalyBand]>,
) -> Result<(Vec<GroupResult>, OMap<String, Operand>), Fail> {
    let leaves = detect_leaves(doc);
    let names: Vec<String> = doc
        .queries
        .iter()
        .filter_map(|q| q.metric.as_ref().map(|m| m.metric.clone()))
        .collect();
    let parser = runner.parser.clone();
    let fits = fits_for(doc, &leaves, &*parser)?;
    runner.resolve_metric_types(&names, &fits).await?;
    let anomalies: Vec<(usize, &Anomaly)> = leaves
        .iter()
        .enumerate()
        .filter_map(|(i, l)| match l {
            Leaf::Anomaly(a) => Some((i, a)),
            _ => None,
        })
        .collect();
    let mut decided: Decided = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    let forecasts: Vec<(usize, &Forecast)> = leaves
        .iter()
        .enumerate()
        .filter_map(|(i, l)| match l {
            Leaf::Forecast(f) => Some((i, f)),
            _ => None,
        })
        .collect();
    if !forecasts.is_empty() || !anomalies.is_empty() {
        // Their bucketed reads filter on an IN query('Q') target read over its own window at t.
        let spans = monitor_spans(doc, t)?;
        runner.resolve_semijoins(&doc.queries, &spans).await?;
    }
    if !forecasts.is_empty() {
        let saved = runner.use_settings(&monitor_history_settings()); // up to 1,440 buckets per group
        let out = forecast_decisions(runner, doc, &forecasts, t).await;
        runner.restore_settings(saved);
        for (i, decisions) in out?.into_vec() {
            decided.insert(
                i,
                decisions
                    .into_vec()
                    .into_iter()
                    .map(|(g, d)| (g, LeafDecision::Forecast(d)))
                    .collect(),
            );
        }
    }
    if !anomalies.is_empty() {
        let longest = anomalies
            .iter()
            .map(|(_, a)| a.trigger.within.seconds())
            .max()
            .unwrap_or(0);
        let known: BTreeSet<String> = bands
            .unwrap_or(&[])
            .iter()
            .map(|b| b.group_key.clone())
            .collect();
        let start = t
            .minus_seconds(longest)
            .ok_or_else(|| Refusal::invalid("the anomaly window leaves the representable times"))?;
        let saved = runner.use_settings(&monitor_history_settings());
        let series = series_with_runner(runner, doc, start, t, &known).await;
        runner.restore_settings(saved);
        let series = series?;
        for (i, leaf) in &anomalies {
            let (decisions, notes) = detect_leaf(&series, leaf, bands, t);
            decided.insert(
                *i,
                decisions
                    .into_vec()
                    .into_iter()
                    .map(|(g, d)| (g, LeafDecision::Anomaly(d)))
                    .collect(),
            );
            for n in notes {
                if !runner.notes.contains(&n) {
                    runner.notes.push(n);
                }
            }
        }
        labels = series.labels.clone();
    }
    let windowed = matches!(doc.detect, Detect::Threshold(_))
        || (matches!(doc.detect, Detect::Compound(_)) && decided.len() < leaves.len());
    let results = if windowed {
        let spans = monitor_spans(doc, t)?;
        compute(runner, doc, &spans, t).await?
    } else {
        OMap::new()
    };
    let groups = detect_groups(doc, &results, &decided, &labels, &*parser)?;
    check_group_count(groups.len())?;
    Ok((groups, results))
}

// --------------------------------------------------------------------------- each new row

/// `evaluate.EACH_NEW_ROW_LAG`: rows ingested in the last 30 s wait for the next check.
pub const EACH_NEW_ROW_LAG_SECONDS: i64 = 30;
/// `evaluate.LATE_LIMIT`: rows with `Timestamp` at or before `after - 6h` aren't read.
pub const LATE_LIMIT_SECONDS: i64 = 6 * 3600;
/// `evaluate.CATALOG_WAIT`: how long a typed event whose catalog rows aren't seen yet holds the cursor.
pub const CATALOG_WAIT_SECONDS: i64 = 5 * 60;
/// `evaluate.MAX_NEW_ROWS`: one check emits at most this many rows.
pub const MAX_NEW_ROWS: usize = 1000;
/// `evaluate.EACH_NEW_ROW_REASON`.
pub const EACH_NEW_ROW_REASON: &str = "each new row reads raw logs by ingestion time";
/// `evaluate.ROW_CURSOR_V2_PREFIX`.
pub const ROW_CURSOR_V2_PREFIX: &str = "v2:";

fn rows_result(
    t: Timestamp,
    groups: Vec<GroupResult>,
    notes: Vec<crate::json::Json>,
    plans: Vec<QueryPlan>,
    error: Option<String>,
    rows: Vec<RawRow>,
    cursor: Option<RowCursor>,
) -> ConditionResult {
    ConditionResult {
        eval_time: t,
        groups,
        notes,
        plans,
        error,
        ungrouped: Vec::new(),
        new_rows: Some(NewRows { rows, cursor }),
    }
}

/// `evaluate._row_groups`: one group `""`, how many rows this check emits, against the threshold.
fn row_groups(doc: &Monitor, n: usize) -> Result<Vec<GroupResult>, Fail> {
    let Detect::Threshold(d) = &doc.detect else {
        return Err(unsupported(
            "mode each_new_row with a detect other than a threshold on its query",
            "use a threshold on the query",
        )
        .into());
    };
    let value = n as f64;
    Ok(vec![GroupResult {
        key: String::new(),
        labels: Vec::new(),
        value: Some(value),
        breach: compare(Some(value), d.op, d.value),
        missing: false,
        leaves: None,
        evidence: None,
    }])
}

fn invalid_row(what: &str) -> Fail {
    Fail::Refused(Refusal::invalid(format!(
        "a new row's {what} isn't what the read selects (Python raises)"
    )))
}

fn row_time(row: &crate::value::Row, column: &str) -> Result<Timestamp, Fail> {
    row.get(column)
        .and_then(crate::compile::decode::as_datetime)
        .ok_or_else(|| invalid_row(column))
}

fn row_text(row: &crate::value::Row, column: &str) -> Result<String, Fail> {
    row.get(column)
        .ok_or_else(|| invalid_row(column))?
        .py_str()
        .map_err(|_| invalid_row(column))
}

/// `evaluate._new_row`: an emitted row, its attributes without the hidden keys; a typed row's refs
/// and field states built from its encoding (`catalog`).
fn new_row(
    r: &crate::value::Row,
    catalog: Option<&crate::compile::observation::ObservationCatalog>,
    scope: &ReadScope,
) -> Result<RawRow, Fail> {
    use crate::value::RowValue;
    let mut attributes: Vec<(String, RowValue)> = match r
        .get("LogAttributes")
        .ok_or_else(|| invalid_row("LogAttributes"))?
    {
        RowValue::Map(items) => items
            .iter()
            .filter(|(k, _)| !scope.hides(k))
            .cloned()
            .collect(),
        // Python's `.items()` raises on anything but a map.
        _ => return Err(invalid_row("LogAttributes")),
    };
    if let Some(catalog) = catalog {
        use crate::compile::observation::{typed_event_metadata, States, CAPTURE_METADATA};
        attributes.retain(|(k, _)| !CAPTURE_METADATA.contains(&k.as_str()));
        let int_or_zero = |name: &str| -> Result<i128, Fail> {
            match r.get(name) {
                Some(v) if v.truthy() => v.py_int().map_err(|_| invalid_row(name)),
                _ => Ok(0),
            }
        };
        let text_or_empty = |name: &str| -> Result<String, Fail> {
            match r.get(name) {
                Some(v) if v.truthy() => v.py_str().map_err(|_| invalid_row(name)),
                _ => Ok(String::new()),
            }
        };
        let metadata = typed_event_metadata(
            catalog,
            int_or_zero("EncodingId")?,
            &text_or_empty("BindingObservationId")?,
            &text_or_empty("BindingOwner")?,
            int_or_zero("BindingRevision")?,
            States {
                pack: int_or_zero("StatePack")?,
                tail: &match r.get("TailStates") {
                    Some(v) => crate::raw_result::tail_states(v, "TailStates")?,
                    None => Vec::new(),
                },
            },
        );
        for (k, v) in metadata.into_iter().filter(|(k, _)| !scope.hides(k)) {
            attributes.push((k, RowValue::Str(v)));
        }
    }
    let field = |name: &str| r.get(name).cloned().ok_or_else(|| invalid_row(name));
    Ok(RawRow {
        id: row_text(r, "h")?,
        fields: vec![
            (
                "timestamp".into(),
                RowValue::Str(row_time(r, "Timestamp")?.iso_us()),
            ),
            (
                "ingested_at".into(),
                RowValue::Str(row_time(r, "ingested")?.iso_us()),
            ),
            ("service.name".into(), field("ServiceName")?),
            ("severity_text".into(), field("SeverityText")?),
            ("body".into(), field("Body")?),
            ("trace_id".into(), field("TraceId")?),
            ("span_id".into(), field("SpanId")?),
            ("attributes".into(), RowValue::Map(attributes)),
        ],
    })
}

/// `evaluate._each_new_row`: every matching log row ingested since `cursor`, emitted once
/// (Decision 8; SEMANTICS §6 by ingestion time). The rows read are those after the cursor in
/// (ingestion microsecond, row hash) order and ingested by `t - 30 s`; a first check reads the
/// window. Over `MAX_NEW_ROWS` the check emits the first that many and the next continues after
/// the last. With Observation encodings, the typed events after the same cursor are merged into
/// the same stream (`typed_new_rows_sql`).
async fn each_new_row(
    runner: &mut Runner,
    doc: &Monitor,
    t: Timestamp,
    cursor: Option<RowCursor>,
) -> Outcome {
    let refused = |r: Fail| match r {
        Fail::Refused(r) => r,
        Fail::Condition(e) => Refusal::Condition(e),
        Fail::QueryFailed(text) => Refusal::Condition(ConditionError::from_text(text)),
    };
    let Some(q) = doc.queries.first() else {
        return Err(Refusal::invalid("an each-new-row monitor without a query"));
    };
    let out_of_range =
        || Refusal::invalid("the check's time is outside the times Python can represent");
    let upto = t
        .minus_seconds(EACH_NEW_ROW_LAG_SECONDS)
        .ok_or_else(out_of_range)?;
    let after = match &cursor {
        Some(c) => c.clone(),
        None => {
            let window = q
                .window
                .as_ref()
                .or(doc.window.as_ref())
                .map_or(300, |w| w.seconds());
            RowCursor {
                ingested_at: t.minus_seconds(window).ok_or_else(out_of_range)?,
                row_hash: None,
            }
        }
    };
    runner.plans.insert(
        q.name.clone(),
        QueryPlan {
            query: q.name.clone(),
            source: crate::compile::backend::RAW.to_string(),
            estimated_rows: None,
            reason: Some(EACH_NEW_ROW_REASON.to_string()),
        },
    );
    if after.ingested_at > upto || (after.ingested_at == upto && after.row_hash.is_none()) {
        return Ok(rows_result(
            t,
            row_groups(doc, 0).map_err(refused)?,
            Vec::new(),
            plans_of(doc, runner),
            None,
            Vec::new(),
            Some(after),
        ));
    }
    // A partial hash is an ordering boundary: a V1 one finishes its microsecond in V1's order first.
    let legacy_hash = after
        .row_hash
        .as_ref()
        .is_some_and(|h| !h.starts_with(ROW_CURSOR_V2_PREFIX));
    let read_upto = if legacy_hash { after.ingested_at } else { upto };
    let after_hash: Option<String> = after.row_hash.as_ref().map(|h| {
        h.strip_prefix(ROW_CURSOR_V2_PREFIX)
            .unwrap_or(h)
            .to_string()
    });
    let start = after.ingested_at;
    let observations = runner.observations.clone();
    let named_sets = runner.named_sets.clone();
    let lookup = move |name: &str| named_sets.lookup(name);
    let parser = runner.parser.clone();
    let empty_count = runner.empty_count;
    // A statement's request lives only while its SQL is built (it isn't Send across a read).
    let build = |params: &Params, typed: bool| -> Result<Option<String>, Fail> {
        let no_semijoins = HashMap::new();
        let request = CompileRequest {
            query: q,
            span: Span {
                start,
                end: read_upto,
                lo_inc: false,
                hi_inc: true,
            },
            named_sets: &lookup,
            step: None,
            per_series: false,
            metric_type: None,
            histogram_source: HistogramSource::Explicit,
            empty_count,
            semijoins: &no_semijoins,
            parser: &*parser,
            observations: observations.as_deref(),
            segments: &[],
            top: None,
        };
        let oldest = start
            .minus_seconds(LATE_LIMIT_SECONDS)
            .ok_or_else(|| Fail::Refused(out_of_range()))?;
        if !typed {
            return new_rows_sql(
                &request,
                start,
                after_hash.as_deref(),
                read_upto,
                oldest,
                MAX_NEW_ROWS + 1,
                params,
                legacy_hash,
            )
            .map(Some);
        }
        let since = t
            .minus_seconds(CATALOG_WAIT_SECONDS)
            .ok_or_else(|| Fail::Refused(out_of_range()))?;
        typed_new_rows_sql(
            &request,
            start,
            after_hash.as_deref(),
            read_upto,
            oldest,
            MAX_NEW_ROWS + 1,
            params,
            Some(if since > start { since } else { start }),
        )
    };
    let read = async {
        let params = Params::new();
        // Today's rows always have a read (only the typed one may be absent).
        let Some(sql) = build(&params, false)? else {
            return Err(Fail::Refused(Refusal::invalid(
                "no read of today's new rows",
            )));
        };
        let mut rows: Vec<(crate::value::Row, bool)> = runner
            .execute(sql, params.into_values(), &[])
            .await?
            .into_iter()
            .map(|r| (r, false))
            .collect();
        let mut read_upto = read_upto;
        // One stream, one cursor: the typed events after the same cursor in the same order, merged.
        // A V1 cursor first finishes its microsecond on today's rows only.
        let typed_params = Params::new();
        let typed_sql = if legacy_hash {
            None
        } else {
            build(&typed_params, true)?
        };
        if let Some(typed_sql) = typed_sql {
            let typed_rows = runner
                .execute(typed_sql, typed_params.into_values(), &[])
                .await?;
            let mut waits: Vec<Timestamp> = Vec::new();
            for r in &typed_rows {
                match r.get(WAITING_FIRST) {
                    None | Some(crate::value::RowValue::Null) => {}
                    Some(v) => waits.push(
                        crate::compile::decode::as_datetime(v)
                            .ok_or_else(|| invalid_row(WAITING_FIRST))?,
                    ),
                }
            }
            rows.extend(
                typed_rows
                    .into_iter()
                    .filter(|r| r.get("h").is_some_and(crate::value::RowValue::truthy))
                    .map(|r| (r, true)),
            );
            if let Some(hold) = waits.iter().min().copied() {
                if hold <= start {
                    return Ok((Vec::new(), read_upto, true));
                }
                let mut kept = Vec::with_capacity(rows.len());
                for (r, typed) in rows {
                    if row_time(&r, "ingested")? < hold {
                        kept.push((r, typed));
                    }
                }
                rows = kept;
                let before_hold = hold
                    .plus_micros(-1)
                    .ok_or_else(|| Fail::Refused(out_of_range()))?;
                if before_hold < read_upto {
                    read_upto = before_hold;
                }
            }
            let mut keyed = Vec::with_capacity(rows.len());
            for (r, typed) in rows {
                keyed.push((row_time(&r, "ingested")?, row_text(&r, "h")?, r, typed));
            }
            keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            rows = keyed
                .into_iter()
                .map(|(_, _, r, typed)| (r, typed))
                .collect();
        }
        Ok::<_, Fail>((rows, read_upto, false))
    };
    let (rows, read_upto) = match read.await {
        Ok((_, _, true)) => {
            // The first typed event this replica can't return yet is at or before the cursor: wait.
            return Ok(rows_result(
                t,
                row_groups(doc, 0).map_err(refused)?,
                runner.notes.clone(),
                plans_of(doc, runner),
                None,
                Vec::new(),
                Some(after),
            ));
        }
        Ok((rows, read_upto, false)) => (rows, read_upto),
        Err(Fail::Condition(e)) => {
            return Ok(rows_result(
                t,
                Vec::new(),
                runner.notes.clone(),
                plans_of(doc, runner),
                Some(e.text().to_string()),
                Vec::new(),
                cursor.as_ref().map(|_| after.clone()),
            ));
        }
        Err(Fail::QueryFailed(text)) => {
            return Ok(rows_result(
                t,
                Vec::new(),
                runner.notes.clone(),
                plans_of(doc, runner),
                Some(text),
                Vec::new(),
                cursor.as_ref().map(|_| after.clone()),
            ));
        }
        Err(Fail::Refused(r)) => return Err(r),
    };
    let mut rows = rows;
    let mut next_cursor = RowCursor {
        ingested_at: read_upto,
        row_hash: None,
    };
    if rows.len() > MAX_NEW_ROWS {
        rows.truncate(MAX_NEW_ROWS);
        let (last, _) = rows.last().ok_or_else(|| Refusal::invalid("no last row"))?;
        let last_hash = row_text(last, "h").map_err(refused)?;
        next_cursor = RowCursor {
            ingested_at: row_time(last, "ingested").map_err(refused)?,
            row_hash: Some(if legacy_hash {
                last_hash
            } else {
                format!("{ROW_CURSOR_V2_PREFIX}{last_hash}")
            }),
        };
        runner.notes.push(crate::json::object(vec![
            ("kind", crate::json::Json::Str("each_new_row_more".into())),
            (
                "message",
                crate::json::Json::Str(format!(
                    "More than {MAX_NEW_ROWS} new rows: the rest come with the next check."
                )),
            ),
        ]));
    }
    let mut keyed = Vec::with_capacity(rows.len());
    for (r, typed) in &rows {
        keyed.push((
            row_time(r, "Timestamp").map_err(refused)?,
            row_text(r, "h").map_err(refused)?,
            r,
            *typed,
        ));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut emitted = Vec::with_capacity(keyed.len());
    for (_, _, r, typed) in keyed {
        let catalog = if typed { observations.as_deref() } else { None };
        emitted.push(new_row(r, catalog, &runner.scope).map_err(refused)?);
    }
    let groups = row_groups(doc, emitted.len()).map_err(refused)?;
    Ok(rows_result(
        t,
        groups,
        runner.notes.clone(),
        plans_of(doc, runner),
        None,
        emitted,
        Some(next_cursor),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn an_evaluation_can_move_between_threads() {
        assert_send::<Evaluation>();
    }
}
