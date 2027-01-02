//! Run a condition's queries: plan each one, compile it, read, decode.
//!
//! Ported: the raw planner and the rollup planner's routing (`plan` passes a query's segments to the
//! compiler), `Runner.execute` (with the skip-index retry and `_query_error`),
//! `resolve_metric_types` and the type lookup, `plan`, `request`, `compile`, `decode` and `run`, and
//! `zero_when_missing` and `without_empty_groups`. Reads go through the read protocol
//! (`crate::sansio`): the caller runs them.
//! `raw_keys` (a query document's row-result targets) reads its target's distinct keys.
//! A dashboard read's budget (`Runner(budget=...)`) is put on each statement by the
//! signal of the read it belongs to (`Runner.limits`).
//! Not ported: other pluggable planners, `MetricTypeCache`'s sharing of one lookup between checks
//! (the caller passes the cache's fresh entries in and stores what was looked up) and
//! `capture_plans`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::compile::backend::{
    compile_query, merge_problem, tiling_problem, CompileRequest, CompiledQuery, RowShape, Segment,
    TopGroups, BACKEND_SOURCES, RAW,
};
use crate::compile::decode::{
    as_datetime_text, decode_values, pool_exponential_histograms, pool_histograms, Decoded, Operand,
};
use crate::compile::observation::ObservationCatalog;
use crate::compile::raw::{
    both_sources, compile_metric, metric_type_fits, metric_types_sql, observation_side,
};
use crate::compile::spans::Span;
use crate::compile::sql::{
    default_resolver, filter_sql, group_exprs, span_where, FieldResolver, FilterEnv, Params,
    ZERO_WHEN_MISSING,
};
use crate::contract::{MetricAggregation, Query, Signal};
use crate::derived::DerivedResolver;
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{resolve, view, FieldKind};
use crate::interfaces::{EmptyCount, HistogramSource, MetricType, QueryPlan};
use crate::json::Json;
use crate::limits::ReadBudget;
use crate::omap::OMap;
use crate::parse::semijoin_targets;
use crate::parser::{call, Parser};
use crate::pyfmt::{float_repr, split_whitespace, str_repr, strip};
use crate::results::{QueryAsk, QueryReply};
use crate::rollups::{
    late_arrivals_read, parse_late_arrivals, preserve_history_on_probe_failure,
    route_query_with_arrivals, RollupSpec,
};
use crate::sansio::{Io, ReadError, ReadOutcome, ReadRequest, ReadSummary};
use crate::scope::ReadScope;
use crate::time::Timestamp;
use crate::value::{ParamValue, Row, RowValue, SettingValue};

type LateProbeKey = (Signal, i64, i64, bool, bool, i64);

/// `runner.RAW_REASON`.
pub const RAW_REASON: &str = "rollup routing is off";

/// `runner.LookedUpType`: a type as the lookup finds it; `exponential_histogram` is a `histogram`
/// read from `metrics_exponential_histogram`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookedUpType {
    Gauge,
    Counter,
    UpdownCounter,
    Histogram,
    ExponentialHistogram,
}

impl LookedUpType {
    pub fn as_str(self) -> &'static str {
        match self {
            LookedUpType::Gauge => "gauge",
            LookedUpType::Counter => "counter",
            LookedUpType::UpdownCounter => "updown_counter",
            LookedUpType::Histogram => "histogram",
            LookedUpType::ExponentialHistogram => "exponential_histogram",
        }
    }

    pub fn parse(text: &str) -> Option<LookedUpType> {
        Some(match text {
            "gauge" => LookedUpType::Gauge,
            "counter" => LookedUpType::Counter,
            "updown_counter" => LookedUpType::UpdownCounter,
            "histogram" => LookedUpType::Histogram,
            "exponential_histogram" => LookedUpType::ExponentialHistogram,
            _ => return None,
        })
    }

    /// `runner.public_type`: what authors and validation see.
    pub fn public(self) -> MetricType {
        match self {
            LookedUpType::Gauge => MetricType::Gauge,
            LookedUpType::Counter => MetricType::Counter,
            LookedUpType::UpdownCounter => MetricType::UpdownCounter,
            LookedUpType::Histogram | LookedUpType::ExponentialHistogram => MetricType::Histogram,
        }
    }
}

/// `struct_metrics.STRUCT_METRIC_TYPES`: metrics Struct writes itself (synthetic monitors, all
/// gauges), whose type is a fact of the code that writes them. Names here are never looked up.
pub const STRUCT_METRIC_TYPES: [(&str, MetricType); 5] = [
    ("synthetic.monitor.success", MetricType::Gauge),
    ("synthetic.monitor.duration", MetricType::Gauge),
    ("synthetic.monitor.attempts", MetricType::Gauge),
    ("synthetic.monitor.consecutive_failures", MetricType::Gauge),
    ("synthetic.monitor.tls.days_remaining", MetricType::Gauge),
];

/// `named_sets.resolve_named_set` with the members the caller read at this check.
#[derive(Clone, Debug, Default)]
pub struct NamedSets {
    pub members: HashMap<String, Vec<String>>,
}

/// `contract.NAMED_SETS`.
pub const NAMED_SETS: [&str; 1] = ["deprecated_models"];

fn unknown_named_set(name: &str) -> Fail {
    Fail::Condition(ConditionError::new(
        format!("unknown named set {}", str_repr(name)),
        format!("use one of: {}", NAMED_SETS.join(", ")),
    ))
}

impl NamedSets {
    pub fn lookup(&self, name: &str) -> Result<Vec<String>, Fail> {
        if !NAMED_SETS.contains(&name) {
            return Err(unknown_named_set(name));
        }
        match self.members.get(name) {
            Some(members) => Ok(members.clone()),
            None => Err(Fail::Refused(Refusal::invalid(format!(
                "the members of named set {} weren't supplied",
                str_repr(name)
            )))),
        }
    }

    /// `evaluate._known_set`: the save check's lookup; the name must exist, members are read at each check.
    pub fn known(name: &str) -> Result<Vec<String>, Fail> {
        if NAMED_SETS.contains(&name) {
            Ok(Vec::new())
        } else {
            Err(unknown_named_set(name))
        }
    }
}

/// `evaluate.reusable_type`'s answer for a check of threshold leaves: whether it can read metric
/// `name` as `mtype` (every metric query on that metric fits the type).
pub struct Fits {
    pub metrics: Vec<MetricAggregation>,
    /// The metrics an anomaly's or a forecast's series reads: those refuse a histogram.
    pub series: HashSet<String>,
}

impl Fits {
    pub fn fits(&self, name: &str, mtype: MetricType) -> bool {
        if mtype == MetricType::Histogram && self.series.contains(name) {
            return false;
        }
        self.metrics
            .iter()
            .filter(|m| m.metric == name)
            .all(|m| metric_type_fits(m, mtype))
    }
}

/// `runner.semijoin_names`: the queries others filter on with `IN query('Q')`, in document order.
pub fn semijoin_names(queries: &[Query], parser: &dyn Parser) -> Result<Vec<String>, Fail> {
    let mut named: HashSet<String> = HashSet::new();
    for q in queries {
        if let Some(text) = q.filter_text() {
            named.extend(semijoin_targets(&call::filter(parser, text)?));
        }
    }
    Ok(queries
        .iter()
        .filter(|q| named.contains(&q.name))
        .map(|q| q.name.clone())
        .collect())
}

/// `runner.zero_when_missing`: a missing group of this query reads 0 (a count, distinct count or rate).
pub fn zero_when_missing(query: &Query, parser: &dyn Parser) -> Result<bool, Fail> {
    if query.signal == Signal::Metrics || query.per_entity.is_some() {
        return Ok(false);
    }
    let agg = call::aggregation(parser, query.aggregation_or("count()"))?;
    Ok(ZERO_WHEN_MISSING.contains(&agg.func.as_str()))
}

/// `runner.without_empty_groups`: rows whose group values are all non-empty.
pub fn without_empty_groups(rows: Vec<Row>, keys: usize) -> Vec<Row> {
    if keys == 0 {
        return rows;
    }
    rows.into_iter()
        .filter(|r| {
            (0..keys).all(|i| match r.get(&format!("g{i}")) {
                None | Some(RowValue::Null) => false,
                Some(RowValue::Str(s)) => !s.is_empty(),
                Some(_) => true,
            })
        })
        .collect()
}

/// `runner._query_error`: a ClickHouse failure as one line, without the client's URL and version suffixes.
pub fn query_error(error: &ReadError) -> String {
    let joined = split_whitespace(&error.message)
        .collect::<Vec<_>>()
        .join(" ");
    let text = if joined.is_empty() {
        error.type_name.clone()
    } else {
        joined
    };
    let text = strip_suffix_version(&strip_suffix_url(&text)).to_string();
    let text = strip(&text);
    let cut: String = text.chars().take(1000).collect();
    format!("a query failed: {cut}")
}

/// `_URL_SUFFIX.sub("", text)`: `\s*\(for url [^)]*\)\s*$`. `text` has single spaces and no edge ones.
fn strip_suffix_url(text: &str) -> String {
    if !text.ends_with(')') {
        return text.to_string();
    }
    let body_end = text.len() - 1;
    for (at, _) in text.match_indices("(for url ") {
        let inner = text.get(at + "(for url ".len()..body_end).unwrap_or(")");
        if !inner.contains(')') && at + "(for url ".len() <= body_end {
            let start = if text.get(..at).is_some_and(|b| b.ends_with(' ')) {
                at - 1
            } else {
                at
            };
            return text.get(..start).unwrap_or("").to_string();
        }
    }
    text.to_string()
}

/// `_VERSION_SUFFIX.sub("", text)`: `\s*\(version [^(]*\([^)]*\)\)\s*$`.
fn strip_suffix_version(text: &str) -> String {
    let trimmed_end = text.trim_end_matches(crate::pyfmt::is_space);
    let Some(body) = trimmed_end.strip_suffix("))") else {
        return text.to_string();
    };
    for (at, _) in text.match_indices("(version ") {
        let Some(rest) = body.get(at + "(version ".len()..) else {
            continue;
        };
        // [^(]* then \( then [^)]*
        let Some(open) = rest.find('(') else { continue };
        let tail = rest.get(open + 1..).unwrap_or(")");
        if !tail.contains(')') {
            let before = text.get(..at).unwrap_or("");
            let start = before.trim_end_matches(crate::pyfmt::is_space).len();
            return text.get(..start).unwrap_or("").to_string();
        }
    }
    text.to_string()
}

/// `runner._skip_index_bug`: ClickHouse 25.8's NOT_FOUND_COLUMN_IN_BLOCK on `arrayElement(...)`.
fn skip_index_bug(error: &ReadError) -> bool {
    error.message.contains("NOT_FOUND_COLUMN_IN_BLOCK") && error.message.contains("arrayElement(")
}

/// `{**first, **second}`: a key of both keeps its first place and takes the second value.
fn merged(
    first: &[(String, SettingValue)],
    second: &[(String, SettingValue)],
) -> Vec<(String, SettingValue)> {
    let mut out: OMap<String, SettingValue> = first.iter().cloned().collect();
    for (k, v) in second {
        out.insert(k.clone(), v.clone());
    }
    out.into_vec()
}

/// `runner.PlannedRead`: one read a runner planned (or a caller read directly): the query, the plan
/// it read with (after any fallback to raw rows), its span, the segments each source read (empty:
/// `plan.source` read the whole span), and the indexes of the reads it ran, in the order the run
/// asked for them (`capture_plans`; a statement retried without skip indexes counts once, as its
/// retry).
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedRead {
    pub query: String,
    pub plan: QueryPlan,
    pub span: Span,
    pub segments: Vec<Segment>,
    pub reads: Vec<usize>,
    /// For each read in `reads`, the statements that built its `IN` sets, which ClickHouse also
    /// reads (`ReadStatement.set_reads`, `CompiledQuery.set_reads`): a row estimate counts them.
    pub set_reads: Vec<Vec<String>>,
}

/// `runner.Runner`: executes one evaluation's queries in one scope and collects plans and notes.
pub struct Runner {
    /// Where the reads go and what they are kept to.
    pub scope: ReadScope,
    io: Io,
    /// The runner's own settings, with the scope's.
    pub settings: Vec<(String, SettingValue)>,
    pub named_sets: NamedSets,
    pub empty_count: EmptyCount,
    pub metric_types: HashMap<String, MetricType>,
    /// Histogram metrics read from `metrics_exponential_histogram`.
    pub exponential_histograms: HashSet<String>,
    /// Names a caller typed `histogram`: the lookup still finds their table.
    unsourced: HashSet<String>,
    /// A `MetricTypeCache`'s fresh entries for this scope, when the caller keeps one.
    pub cached_types: Option<HashMap<String, LookedUpType>>,
    /// What this check's lookups found, for the caller's cache (`MetricTypeCache.put`).
    pub looked_up: Vec<(String, LookedUpType)>,
    pub notes: Vec<Json>,
    pub plans: OMap<String, QueryPlan>,
    pub semijoins: HashMap<String, Vec<String>>,
    pub parser: Arc<dyn Parser>,
    /// The Observation encodings at this check (`Runner.observations`); None without a source.
    pub observations: Option<Arc<crate::compile::observation::ObservationCatalog>>,
    /// The scope's rollup catalog and the planner's clock; None: every query reads raw rows.
    pub routing: Option<crate::rollups::Routing>,
    /// Every read this runner plans, when its caller keeps them (`capture_plans`); a query run keeps
    /// one list across its attempts.
    pub(crate) captured: Option<Arc<std::sync::Mutex<Vec<PlannedRead>>>>,
    /// The captured read the statements now running belong to (`Runner._reading`).
    reading: Option<usize>,
    /// The `IN` set reads of the statement about to run ([`Runner::execute_compiled`]).
    next_set_reads: Vec<String>,
    /// `_raw(window_estimates=)`: a raw result ordered by time may ask for ClickHouse's estimate of
    /// the rest of its range ([`crate::windows`]). On unless the run's options turn it off.
    pub(crate) window_estimates: bool,
    /// A dashboard read's budget (`Runner.budget`), put on each statement by the signal
    /// it reads ([`Runner::limits`]); None: every statement keeps [`Runner::settings`].
    pub(crate) budget: Option<ReadBudget>,
    /// The signal of the read the statements now running belong to (`Runner._signal`, set by
    /// [`Runner::plan`] and [`Runner::direct_read`]): a runner runs one read at a time, so every
    /// statement after a read is planned, until the next, reads its signal. None before the first.
    signal: Option<Signal>,
    /// Only scalar and table query documents try a checked delta sum. Monitor
    /// reads keep the statements their save-time estimates account for.
    pub(crate) try_delta_sums: bool,
    /// Probe for late-arriving rows before reading rollups; off for save-time estimates.
    pub(crate) probe_late_rows: bool,
    /// Cached late-arrival probes for this runner, keyed by `(signal, span, max_grain_seconds)`.
    probed_late_arrivals: HashMap<LateProbeKey, Result<BTreeMap<Timestamp, Timestamp>, String>>,
}

impl Runner {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        scope: ReadScope,
        io: Io,
        settings: &[(String, SettingValue)],
        named_sets: NamedSets,
        empty_count: EmptyCount,
        metric_types: &[(String, MetricType)],
        cached_types: Option<HashMap<String, LookedUpType>>,
        parser: Arc<dyn Parser>,
    ) -> Runner {
        let metric_types: HashMap<String, MetricType> = metric_types.iter().cloned().collect();
        let unsourced = metric_types
            .iter()
            .filter(|(_, t)| **t == MetricType::Histogram)
            .map(|(n, _)| n.clone())
            .collect();
        let settings = merged(settings, &scope.settings());
        Runner {
            scope,
            io,
            settings,
            named_sets,
            empty_count,
            metric_types,
            exponential_histograms: HashSet::new(),
            unsourced,
            cached_types,
            looked_up: Vec::new(),
            notes: Vec::new(),
            plans: OMap::new(),
            semijoins: HashMap::new(),
            parser,
            observations: None,
            routing: None,
            captured: None,
            reading: None,
            next_set_reads: Vec::new(),
            window_estimates: true,
            budget: None,
            signal: None,
            try_delta_sums: false,
            probe_late_rows: true,
            probed_late_arrivals: HashMap::new(),
        }
    }

    /// `runner._captured`: add `read` to the caller's list and make it the one statements belong to.
    fn capture(&mut self, read: PlannedRead) {
        self.reading = None;
        if let Some(list) = &self.captured {
            if let Ok(mut reads) = list.lock() {
                reads.push(read);
                self.reading = Some(reads.len() - 1);
            }
        }
    }

    /// Read the Observation encodings as `catalog`, their typed records stamped as the
    /// scope stamps them (Python's catalog always stamps the shared form's attribute).
    pub(crate) fn set_observations(&mut self, catalog: Option<Arc<ObservationCatalog>>) {
        let stamp = self.scope.stamp();
        self.observations = catalog.map(|c| {
            if c.stamp == stamp {
                c
            } else {
                Arc::new(c.with_stamp(stamp))
            }
        });
    }

    /// `Runner.direct_read`: record a raw-rows read of `signal` its caller compiles itself (a row
    /// result's rows), as a planned one is recorded; before the read, so a read that fails is recorded
    /// too.
    pub(crate) fn direct_read(&mut self, name: &str, span: Span, reason: &str, signal: Signal) {
        let plan = QueryPlan {
            query: name.to_string(),
            source: RAW.to_string(),
            estimated_rows: None,
            reason: Some(reason.to_string()),
        };
        if !self.plans.contains_key(&name.to_string()) {
            self.plans.insert(name.to_string(), plan.clone());
        }
        self.capture(PlannedRead {
            query: name.to_string(),
            plan,
            span,
            segments: Vec::new(),
            reads: Vec::new(),
            set_reads: Vec::new(),
        });
        self.signal = Some(signal);
    }

    /// `Runner.request`: `query`'s compile request over `span`, read whole (no step, no segments),
    /// handed to `f`.
    pub(crate) fn with_request<T>(
        &self,
        query: &Query,
        span: Span,
        f: impl FnOnce(&CompileRequest) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        self.with_full_request(query, span, None, false, &[], None, f)
    }

    /// `Runner.request(query, span, step)`: `query`'s compile request over `span`, per bucket of
    /// `step` when given (no segments), handed to `f`.
    pub(crate) fn with_step_request<T>(
        &self,
        query: &Query,
        span: Span,
        step: Option<i64>,
        f: impl FnOnce(&CompileRequest) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        self.with_full_request(query, span, step, false, &[], None, f)
    }

    /// `Runner.request` with every argument: `query`'s compile request over `span`, handed to `f`.
    #[allow(clippy::too_many_arguments)]
    fn with_full_request<T>(
        &self,
        query: &Query,
        span: Span,
        step: Option<i64>,
        per_series: bool,
        segments: &[Segment],
        top: Option<&TopGroups>,
        f: impl FnOnce(&CompileRequest) -> Result<T, Fail>,
    ) -> Result<T, Fail> {
        let metric_type = match &query.metric {
            Some(m) => Some(self.metric_type(&m.metric)?),
            None => None,
        };
        let histogram_source = match &query.metric {
            Some(m) if self.exponential_histograms.contains(&m.metric) => {
                HistogramSource::Exponential
            }
            _ => HistogramSource::Explicit,
        };
        let named_sets = &self.named_sets;
        let lookup = move |name: &str| named_sets.lookup(name);
        let request = CompileRequest {
            query,
            span,
            named_sets: &lookup,
            step,
            per_series,
            metric_type,
            histogram_source,
            empty_count: self.empty_count,
            semijoins: &self.semijoins,
            parser: &*self.parser,
            observations: self.observations.as_deref(),
            segments,
            top,
        };
        f(&request)
    }

    /// Note that the statement about to run is read number `index` of the run, with the reads that
    /// build its `IN` sets.
    fn note_statement(&self, index: usize, retry: bool, set_reads: &[String]) {
        let (Some(list), Some(at)) = (&self.captured, self.reading) else {
            return;
        };
        if let Ok(mut reads) = list.lock() {
            if let Some(read) = reads.get_mut(at) {
                if retry {
                    read.reads.pop();
                    read.set_reads.pop();
                }
                read.reads.push(index);
                read.set_reads.push(set_reads.to_vec());
            }
        }
    }

    /// `Runner.limits`: the runner's own settings for a statement of the read now running, as a
    /// statement without settings of its own is sent with them: [`Runner::settings`], and under a
    /// budget its limits for that read's signal (`ReadBudget.query_settings`: a metrics statement
    /// gets no row limit).
    pub(crate) fn limits(&self) -> Vec<(String, SettingValue)> {
        match &self.budget {
            None => merged(&[], &self.settings),
            Some(budget) => budget.query_settings(&self.settings, self.signal),
        }
    }

    /// How many reads have been answered so far: where a capture of what they read starts
    /// (`capture_read_summary`).
    pub(crate) fn answered(&self) -> usize {
        self.io.answered()
    }

    /// What ClickHouse said each read answered since `from` ([`Runner::answered`]) read, in order;
    /// None for one it said nothing readable about.
    pub(crate) fn summaries_since(&self, from: usize) -> Vec<Option<ReadSummary>> {
        self.io.summaries_since(from)
    }

    /// The seconds left of the document's time budget as of the last answer, when the caller keeps
    /// one (`ConditionDeadline.remaining`).
    pub(crate) fn time_left(&self) -> Option<f64> {
        self.io.time_left()
    }

    /// `estimate_read` of each of `statements` (outside `capture_plans`: no planned read), summed:
    /// None when there is none, or any of them has no estimate; and the seconds ClickHouse took to
    /// estimate them, when it said (`TimeWalk.estimated`'s arguments).
    pub(crate) async fn estimate(
        &self,
        statements: Vec<ReadRequest>,
    ) -> Result<(Option<i128>, Option<f64>), Fail> {
        let asked = statements.len();
        match self.io.ask(QueryAsk::Estimate(statements)).await? {
            QueryReply::Estimates { rows, elapsed_ns } if rows.len() == asked => {
                let seconds = elapsed_ns.map(|ns| ns as f64 / 1e9);
                let mut total: i128 = 0;
                for row in &rows {
                    let Some(row) = row else {
                        return Ok((None, seconds));
                    };
                    total += i128::from(*row);
                }
                Ok(((!rows.is_empty()).then_some(total), seconds))
            }
            // `estimate_read` answers None for any failure.
            QueryReply::Failed(_) => Ok((None, None)),
            _ => Err(
                Refusal::invalid("the answer to an estimate isn't one estimate a statement").into(),
            ),
        }
    }

    /// `Runner.execute_compiled`: run a compiled statement with its own settings, keeping the reads
    /// that build its `IN` sets beside it ([`PlannedRead::set_reads`]).
    pub(crate) async fn execute_compiled(
        &mut self,
        compiled: CompiledQuery,
    ) -> Result<Vec<Row>, Fail> {
        self.next_set_reads = compiled.set_reads;
        self.execute(compiled.sql, compiled.parameters, &compiled.settings)
            .await
    }

    /// [`Runner::execute_compiled`], with a failed read's error instead of `QueryFailed`.
    pub(crate) async fn execute_compiled_or_cause(
        &mut self,
        compiled: CompiledQuery,
    ) -> Result<Result<Vec<Row>, ReadError>, Fail> {
        self.next_set_reads = compiled.set_reads;
        self.execute_or_cause(compiled.sql, compiled.parameters, &compiled.settings)
            .await
    }

    /// `Runner.execute`: run `sql` with the runner's settings ([`Runner::limits`]) over the
    /// statement's; a read that hits the ClickHouse skip-index bug is retried once without skip
    /// indexes. Any failure is `QueryFailed`.
    pub(crate) async fn execute(
        &mut self,
        sql: String,
        parameters: Vec<(String, ParamValue)>,
        settings: &[(String, SettingValue)],
    ) -> Result<Vec<Row>, Fail> {
        match self.execute_or_cause(sql, parameters, settings).await? {
            Ok(rows) => Ok(rows),
            Err(cause) => Err(Fail::QueryFailed(query_error(&cause))),
        }
    }

    /// [`Runner::execute`], with a failed read's error instead of the `QueryFailed` raised from it:
    /// the exception that is its `__cause__` (the retry's, when a retry failed).
    pub(crate) async fn execute_or_cause(
        &mut self,
        sql: String,
        parameters: Vec<(String, ParamValue)>,
        settings: &[(String, SettingValue)],
    ) -> Result<Result<Vec<Row>, ReadError>, Fail> {
        let run_settings = merged(settings, &self.limits());
        let set_reads = std::mem::take(&mut self.next_set_reads);
        self.note_statement(self.io.next_step(), false, &set_reads);
        let first = self
            .io
            .read(ReadRequest {
                sql: sql.clone(),
                parameters: parameters.clone(),
                settings: run_settings.clone(),
            })
            .await?;
        let error = match first {
            ReadOutcome::Rows(rows) => return Ok(Ok(rows)),
            ReadOutcome::Failed(e) => e,
        };
        if !skip_index_bug(&error) {
            return Ok(Err(error));
        }
        let retry = merged(
            &run_settings,
            &[("use_skip_indexes".to_string(), SettingValue::Int(0))],
        );
        self.note_statement(self.io.next_step(), true, &set_reads);
        Ok(
            match self
                .io
                .read(ReadRequest {
                    sql,
                    parameters,
                    settings: retry,
                })
                .await?
            {
                ReadOutcome::Rows(rows) => Ok(rows),
                ReadOutcome::Failed(e) => Err(e),
            },
        )
    }

    /// `Runner.resolve_metric_types`: look up the type of every metric not already known, in one lookup.
    pub(crate) async fn resolve_metric_types(
        &mut self,
        names: &[String],
        fits: &Fits,
    ) -> Result<(), Fail> {
        let wanted: HashSet<String> = names.iter().cloned().collect();
        // A metric Struct writes itself is known without a sample (a caller's own type wins): its type
        // is a fact of the code that writes it, so it is never looked up.
        for (name, mtype) in STRUCT_METRIC_TYPES {
            if wanted.contains(name) {
                self.metric_types.entry(name.to_string()).or_insert(mtype);
            }
        }
        let sourcing: HashSet<String> = wanted.intersection(&self.unsourced).cloned().collect();
        let mut missing: Vec<String> = wanted
            .iter()
            .filter(|n| !self.metric_types.contains_key(*n) || sourcing.contains(*n))
            .cloned()
            .collect();
        missing.sort();
        if !missing.is_empty() {
            if let Some(cache) = &self.cached_types {
                let cached: OMap<String, LookedUpType> = missing
                    .iter()
                    .filter_map(|n| cache.get(n).map(|t| (n.clone(), *t)))
                    .filter(|(n, t)| fits.fits(n, t.public()))
                    .collect();
                self.keep(&cached, &sourcing);
                missing.retain(|n| !cached.contains_key(n));
            }
        }
        if missing.is_empty() {
            self.unsourced.retain(|n| !sourcing.contains(n));
            return Ok(());
        }
        let found = self.look_up_metric_types(&missing).await?;
        self.looked_up
            .extend(found.iter().map(|(n, t)| (n.clone(), *t)));
        self.keep(&found, &sourcing);
        self.unsourced.retain(|n| !sourcing.contains(n));
        Ok(())
    }

    /// `Runner._keep`.
    fn keep(&mut self, found: &OMap<String, LookedUpType>, given: &HashSet<String>) {
        for (name, looked_up) in found.iter() {
            if given.contains(name) {
                if *looked_up == LookedUpType::ExponentialHistogram {
                    self.exponential_histograms.insert(name.clone());
                }
                continue;
            }
            self.metric_types.insert(name.clone(), looked_up.public());
            if *looked_up == LookedUpType::ExponentialHistogram {
                self.exponential_histograms.insert(name.clone());
            } else {
                self.exponential_histograms.remove(name);
            }
        }
    }

    /// `Runner._look_up_metric_types`: the last day's samples first, then the whole retention for
    /// the names they lack. Its statements read the metric tables (`_signal` "metrics"); the signal
    /// of the read before it is put back after, as Python's `finally` does.
    async fn look_up_metric_types(
        &mut self,
        names: &[String],
    ) -> Result<OMap<String, LookedUpType>, Fail> {
        self.reading = None; // a type lookup belongs to no planned read
        let signal = self.signal.replace(Signal::Metrics); // it reads the metric tables
        let found = self.look_up_metric_types_read(names).await;
        self.signal = signal;
        found
    }

    /// [`Runner::look_up_metric_types`]' reads.
    async fn look_up_metric_types_read(
        &mut self,
        names: &[String],
    ) -> Result<OMap<String, LookedUpType>, Fail> {
        let params = Params::new();
        let sql = metric_types_sql(names, &params, true);
        let mut found = metric_types_found(&self.execute(sql, params.into_values(), &[]).await?)?;
        let older: Vec<String> = names
            .iter()
            .filter(|n| !found.contains_key(*n))
            .cloned()
            .collect();
        if !older.is_empty() {
            let params = Params::new();
            let sql = metric_types_sql(&older, &params, false);
            for (n, t) in
                metric_types_found(&self.execute(sql, params.into_values(), &[]).await?)?.into_vec()
            {
                found.insert(n, t);
            }
        }
        Ok(found)
    }

    /// `Runner.metric_type`.
    pub(crate) fn metric_type(&self, name: &str) -> Result<MetricType, ConditionError> {
        self.metric_types.get(name).copied().ok_or_else(|| {
            ConditionError::new(
                format!(
                    "unknown metric {}: the {} has no samples of it",
                    str_repr(name),
                    self.scope.words.owner
                ),
                "check the name with describe_telemetry (signal metrics); a metric that hasn't reported yet can't be evaluated",
            )
        })
    }

    /// Probe for minutes in `span` with late-arriving rows for `signal`, cached per
    /// `(signal, span, max_grain_seconds)` across queries of one runner.
    async fn probe_late_arrivals(
        &mut self,
        signal: Signal,
        span: Span,
        catalog: &[RollupSpec],
        max_grain_seconds: i64,
        now: Timestamp,
    ) -> Result<Result<BTreeMap<Timestamp, Timestamp>, String>, Fail> {
        let key: LateProbeKey = (
            signal,
            span.start.unix_micros(),
            span.end.unix_micros(),
            span.lo_inc,
            span.hi_inc,
            max_grain_seconds,
        );
        if let Some(cached) = self.probed_late_arrivals.get(&key) {
            return Ok(cached.clone());
        }
        let has_observations = self
            .observations
            .as_ref()
            .is_some_and(|obs| !obs.of(signal).is_empty());
        let outcome = match late_arrivals_read(
            signal,
            span,
            catalog,
            max_grain_seconds,
            has_observations,
            now,
        ) {
            None => Ok(BTreeMap::new()),
            Some(request) => {
                // A probe belongs to no planned read, while still running under the signal's limits.
                self.reading = None;
                let prev_signal = self.signal.replace(signal);
                let answer = self
                    .execute_or_cause(request.sql, request.parameters, &request.settings)
                    .await;
                self.signal = prev_signal;
                match answer? {
                    Ok(rows) => parse_late_arrivals(&rows).map_err(|e| {
                        format!("late-row probe returned unreadable rows: {}", e.text())
                    }),
                    Err(cause) => Err(format!("late-row probe failed ({})", cause.type_name)),
                }
            }
        };
        self.probed_late_arrivals.insert(key, outcome.clone());
        Ok(outcome)
    }

    /// `Runner.plan`: the query's plan and segments for this check (the first plan is recorded).
    /// Without rollup routing, the whole span from raw rows (`raw_planner`). With it, the rollup
    /// planner's route (probing for late-arriving rows when bounds are present); a failed probe,
    /// or a route whose segments don't tile the span, name a source without a backend, or split a
    /// query whose aggregations don't merge falls back to raw rows, with the reason.
    async fn plan(
        &mut self,
        query: &Query,
        span: Span,
        step: Option<i64>,
    ) -> Result<(QueryPlan, Vec<Segment>), Fail> {
        if let Some(m) = &query.metric {
            self.metric_type(&m.metric)?;
        }
        let raw_plan = |reason: String| QueryPlan {
            query: query.name.clone(),
            source: RAW.to_string(),
            estimated_rows: None,
            reason: Some(reason),
        };
        let routing = self.routing.clone();
        let (mut plan, mut segments) = match routing {
            None => (raw_plan(RAW_REASON.to_string()), Vec::new()),
            Some(routing) => {
                let parser = self.parser.clone();
                let words = self.scope.words.clone();
                let initial = route_query_with_arrivals(
                    query,
                    span,
                    Some(&routing.catalog),
                    routing.now,
                    step,
                    &*parser,
                    &words,
                    None,
                );
                let route = match initial {
                    Ok(route) if route.source != RAW && self.probe_late_rows => {
                        let max_grain = routing
                            .catalog
                            .iter()
                            .filter(|s| s.signal == query.signal && route.rollups.contains(&s.name))
                            .map(|s| s.grain_seconds)
                            .max()
                            .unwrap_or(60);
                        match self
                            .probe_late_arrivals(
                                query.signal,
                                span,
                                &routing.catalog,
                                max_grain,
                                routing.now,
                            )
                            .await?
                        {
                            Ok(arrivals) if arrivals.is_empty() => Ok(route),
                            Ok(arrivals) => match route_query_with_arrivals(
                                query,
                                span,
                                Some(&routing.catalog),
                                routing.now,
                                step,
                                &*parser,
                                &words,
                                Some(&arrivals),
                            ) {
                                Err(Fail::Condition(_)) => {
                                    match preserve_history_on_probe_failure(&route, routing.now) {
                                        Some(preserved) => Ok(preserved),
                                        None => Err(Fail::Condition(ConditionError::new(
                                            "ConditionError",
                                            "",
                                        ))),
                                    }
                                }
                                other => other,
                            },
                            Err(why) => {
                                match preserve_history_on_probe_failure(&route, routing.now) {
                                    Some(preserved) => Ok(preserved),
                                    None => Err(Fail::Condition(ConditionError::new(why, ""))),
                                }
                            }
                        }
                    }
                    other => other,
                };
                match route {
                    Ok(route) if route.source == RAW => (route.plan(), Vec::new()),
                    Ok(route) => (route.plan(), route.segments),
                    // The planner only picks a faster source: raw rows are always right.
                    Err(Fail::Condition(e)) => {
                        let detail = if e.message.starts_with("late-row probe") {
                            e.message.clone()
                        } else {
                            "ConditionError".to_string()
                        };
                        let failed = raw_plan(format!("the planner failed ({detail})"));
                        self.plans.setdefault(query.name.clone(), failed.clone());
                        self.capture(PlannedRead {
                            query: query.name.clone(),
                            plan: failed.clone(),
                            span,
                            segments: Vec::new(),
                            reads: Vec::new(),
                            set_reads: Vec::new(),
                        });
                        self.signal = Some(query.signal);
                        return Ok((failed, Vec::new()));
                    }
                    Err(other) => return Err(other),
                }
            }
        };
        if !segments.is_empty() {
            if let Some(bad) = tiling_problem(&segments, &span) {
                plan.source = RAW.to_string();
                plan.reason = Some(format!("planned segments that {bad}"));
                segments.clear();
            }
        }
        let sources: BTreeSet<String> = if segments.is_empty() {
            BTreeSet::from([plan.source.clone()])
        } else {
            segments.iter().map(|s| s.source.clone()).collect()
        };
        let only_raw = sources.len() == 1 && sources.contains(RAW);
        if only_raw {
            segments.clear();
            plan.source = RAW.to_string();
        }
        let missing: Vec<&str> = sources
            .iter()
            .map(String::as_str)
            .filter(|s| !BACKEND_SOURCES.contains(s))
            .collect();
        let parser = self.parser.clone();
        let problem = if only_raw {
            None
        } else {
            merge_problem(query, &*parser)?
        };
        if !missing.is_empty() {
            plan.reason = Some(format!(
                "planned {}, but no compile backend is registered for it",
                missing.join(", ")
            ));
            plan.source = RAW.to_string();
            segments.clear();
        } else if let Some(problem) = problem {
            plan.reason = Some(format!("planned {}, but {problem}", plan.source));
            plan.source = RAW.to_string();
            segments.clear();
        }
        self.plans.setdefault(query.name.clone(), plan.clone());
        self.capture(PlannedRead {
            query: query.name.clone(),
            plan: plan.clone(),
            span,
            segments: segments.clone(),
            reads: Vec::new(),
            set_reads: Vec::new(),
        });
        self.signal = Some(query.signal);
        Ok((plan, segments))
    }

    /// `Runner.compile`: plan `query` over `span` and compile it for the planned source.
    pub(crate) async fn compile(
        &mut self,
        query: &Query,
        span: Span,
        step: Option<i64>,
        per_series: bool,
    ) -> Result<CompiledQuery, Fail> {
        let (plan, segments) = self.plan(query, span, step).await?;
        self.with_full_request(query, span, step, per_series, &segments, None, |request| {
            compile_query(request, &plan.source)
        })
    }

    /// `Runner.using_settings`: the reads that follow run with `settings` (with the scope's share);
    /// the caller restores the saved ones after (Python's context manager).
    pub(crate) fn use_settings(
        &mut self,
        settings: &[(String, SettingValue)],
    ) -> Vec<(String, SettingValue)> {
        let share = self.scope.settings();
        std::mem::replace(&mut self.settings, merged(settings, &share))
    }

    /// Put back what [`Runner::use_settings`] returned.
    pub(crate) fn restore_settings(&mut self, saved: Vec<(String, SettingValue)>) {
        self.settings = saved;
    }

    /// `Runner.resolve_semijoins`: run every query another one filters on with `IN query('Q')` (over
    /// its span) and keep its group values; a target already read keeps its values.
    pub(crate) async fn resolve_semijoins(
        &mut self,
        queries: &[Query],
        spans: &OMap<String, Span>,
    ) -> Result<(), Fail> {
        self.resolve_semijoins_with(queries, spans, false).await
    }

    /// `Runner.resolve_semijoins(..., raw_keys=raw_keys)`: with `raw_keys` (a row result's targets), a
    /// target without an aggregation, `having` or `perEntity` (not on metrics) reads its rows' distinct
    /// keys ([`Runner::raw_keys`]) instead of an implicit aggregate.
    pub(crate) async fn resolve_semijoins_with(
        &mut self,
        queries: &[Query],
        spans: &OMap<String, Span>,
        raw_keys: bool,
    ) -> Result<(), Fail> {
        for name in semijoin_names(queries, &*self.parser.clone())? {
            if self.semijoins.contains_key(&name) {
                continue;
            }
            let Some(query) = queries.iter().find(|q| q.name == name) else {
                continue;
            };
            let span = *spans
                .get(&name)
                .ok_or_else(|| Refusal::invalid(format!("no span for semijoin target {name}")))?;
            // A row-result target without an aggregate selects evidence keys, including incomplete
            // spans. Completed-operation rollups can't supply that set.
            let evidence_keys = raw_keys
                && query.signal != Signal::Metrics
                && query.aggregation.is_none()
                && query.having.is_none()
                && query.per_entity.is_none();
            let operand = if evidence_keys {
                self.raw_keys(query, span).await?
            } else {
                self.run(query, span).await?
            };
            self.keep_semijoin_values(query, &operand)?;
        }
        Ok(())
    }

    /// `Runner.raw_keys`: distinct group keys from all matching raw evidence, without an implicit
    /// aggregate: today's rows, and the typed rows beside them when there are encodings of the
    /// signal (incomplete spans kept, as today). Recorded as a direct read of the whole span.
    pub(crate) async fn raw_keys(&mut self, query: &Query, span: Span) -> Result<Operand, Fail> {
        self.direct_read(
            &query.name,
            span,
            "row-evidence semijoin keys read all raw rows",
            query.signal,
        );
        let params = Params::new();
        let sql = self.with_request(query, span, |request| {
            let typed = observation_side(request, &params, None)?;
            let derived = DerivedResolver::new(&query.derived, &default_resolver, &params);
            let resolver = |s: Signal, n: &str| derived.resolve(s, n);
            let groups = group_exprs(query.signal, &query.group_by, &resolver)?;
            let Some(typed) = typed else {
                let mut selects: Vec<String> = groups
                    .iter()
                    .enumerate()
                    .map(|(i, e)| format!("{e} AS g{i}"))
                    .collect();
                selects.push("1 AS value".to_string());
                let mut where_ = span_where(&params, &span, "Timestamp", Some(query.signal));
                where_.push(filter_sql(
                    query.filter.as_deref(),
                    query.signal,
                    &params,
                    &FilterEnv {
                        named_sets: request.named_sets,
                        resolver: &resolver,
                        semijoins: Some(request.semijoins),
                        parser: request.parser,
                    },
                )?);
                return Ok(format!(
                    "SELECT DISTINCT {} FROM {} WHERE {}",
                    selects.join(", "),
                    view(query.signal),
                    where_.join(" AND ")
                ));
            };
            let columns = |resolver: FieldResolver| -> Result<Vec<String>, Fail> {
                Ok(group_exprs(query.signal, &query.group_by, resolver)?
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| format!("{e} AS g{i}"))
                    .collect())
            };
            let union = both_sources(request, &params, &typed, &columns, false)?;
            let mut keys: Vec<String> = (0..groups.len()).map(|i| format!("g{i}")).collect();
            keys.push("1 AS value".to_string());
            Ok(format!(
                "SELECT DISTINCT {} FROM ({union})",
                keys.join(", ")
            ))
        })?;
        let rows = self.execute(sql, params.into_values(), &[]).await?;
        let rows = without_empty_groups(rows, query.group_by.len());
        let (values, labels) = decode_values(&rows, &query.group_by)?;
        Ok(Operand {
            values,
            keys: query.group_by.clone(),
            zero_when_missing: false,
            labels,
        })
    }

    /// `Runner.keep_semijoin_values`: keep `query`'s group values (its one `groupBy` field, after
    /// `having`) for `IN query('…')` filters. A timestamp group is ClickHouse text, so its values
    /// are kept as Unix seconds (`repr` of the float), the number a timestamp field compares.
    pub(crate) fn keep_semijoin_values(
        &mut self,
        query: &Query,
        operand: &Operand,
    ) -> Result<(), Fail> {
        let Some(key) = query.group_by.first() else {
            return Ok(());
        };
        let mut values: BTreeSet<String> = BTreeSet::new();
        for g in operand.values.keys().filter(|g| !g.is_empty()) {
            let label = operand
                .labels
                .get(g)
                .and_then(|l| l.iter().find(|(k, _)| k == key))
                .map_or("", |(_, v)| v.as_str());
            values.insert(label.to_string());
        }
        if resolve(query.signal, key)?.kind == FieldKind::Time {
            let mut seconds = BTreeSet::new();
            for v in values.iter().filter(|v| !v.is_empty()) {
                let t = as_datetime_text(v).ok_or_else(|| {
                    Refusal::invalid(format!("the timestamp group value {} doesn't read as a time (Python raises ValueError)", str_repr(v)))
                })?;
                seconds.insert(float_repr(t.timestamp()));
            }
            values = seconds;
        }
        self.semijoins
            .insert(query.name.clone(), values.into_iter().collect());
        Ok(())
    }

    /// `Runner.decode`: one read's rows of `query` (over a span, or one bucket of a time series) as a
    /// value and labels per group: a histogram's series pooled (`decode.pool_histograms`, its notes
    /// added to [`Runner::notes`]), any other shape's values as read.
    pub(crate) fn decode(
        &mut self,
        query: &Query,
        shape: RowShape,
        rows: &[Row],
    ) -> Result<Decoded, Fail> {
        match (shape, &query.metric) {
            (RowShape::Histogram, Some(m)) => {
                pool_histograms(rows, &query.group_by, &m.space, &mut self.notes, &m.metric)
            }
            (RowShape::ExponentialHistogram, Some(m)) => {
                pool_exponential_histograms(rows, &query.group_by, &m.space, &m.metric)
            }
            _ => decode_values(rows, &query.group_by),
        }
    }

    /// `Runner.run`: one value per group of `query` over `span`. An ungrouped query with no row reads
    /// 0 when it's an event count, distinct count or rate and `empty_count` is `zero`, else null.
    pub(crate) async fn run(&mut self, query: &Query, span: Span) -> Result<Operand, Fail> {
        self.run_top(query, span, None).await
    }

    /// `Runner.run(query, span, top=top)`: with `top`, at least the table's first groups.
    pub(crate) async fn run_top(
        &mut self,
        query: &Query,
        span: Span,
        top: Option<&TopGroups>,
    ) -> Result<Operand, Fail> {
        let (plan, segments) = self.plan(query, span, None).await?;
        let (compiled, delta) =
            self.with_full_request(query, span, None, false, &segments, top, |request| {
                if self.try_delta_sums
                    && query.signal == Signal::Metrics
                    && plan.source == RAW
                    && segments.is_empty()
                {
                    compile_metric(request, true)
                } else {
                    Ok((compile_query(request, &plan.source)?, None))
                }
            })?;
        let shape = compiled.shape;
        let rows = if let Some(delta) = delta {
            let rows = self.execute_compiled(delta).await?;
            // A single uncertain group invalidates the entire answer. Never splice snapshots.
            if rows
                .iter()
                .all(|row| matches!(row.get("exact_delta"), Some(RowValue::Int(1))))
            {
                rows
            } else {
                self.execute_compiled(compiled).await?
            }
        } else {
            self.execute_compiled(compiled).await?
        };
        let rows = without_empty_groups(rows, query.group_by.len());
        let (mut values, mut labels) = self.decode(query, shape, &rows)?;
        let zero = zero_when_missing(query, &*self.parser)?;
        let empty = String::new();
        if query.group_by.is_empty()
            && !values.contains_key(&empty)
            && (query.signal == Signal::Metrics || query.having_text().is_none())
        {
            values.insert(
                empty.clone(),
                if zero && self.empty_count == EmptyCount::Zero {
                    Some(0.0)
                } else {
                    None
                },
            );
            labels.insert(empty, Vec::new());
        }
        Ok(Operand {
            values,
            keys: query.group_by.clone(),
            zero_when_missing: zero,
            labels,
        })
    }
}

/// `runner._metric_types_found`: each name's type; a name in several views takes the exponential
/// histogram, then the explicit histogram, then the sum, then the gauge.
fn metric_types_found(rows: &[Row]) -> Result<OMap<String, LookedUpType>, Fail> {
    let invalid = |p: String| Fail::Refused(Refusal::invalid(p));
    let mut best: OMap<String, (u8, LookedUpType)> = OMap::new();
    for r in rows {
        let text = |name: &str| -> Result<String, Fail> {
            r.get(name)
                .ok_or_else(|| {
                    invalid(format!(
                        "a type row has no {name:?} (Python raises KeyError)"
                    ))
                })?
                .py_str()
                .map_err(|e| invalid(e.0))
        };
        let kind = text("kind")?;
        let mtype = match kind.as_str() {
            "gauge" => LookedUpType::Gauge,
            "histogram" => LookedUpType::Histogram,
            "exponential_histogram" => LookedUpType::ExponentialHistogram,
            _ => {
                let mono = r.get("mono").ok_or_else(|| {
                    invalid("a type row has no \"mono\" (Python raises KeyError)".into())
                })?;
                if mono.truthy() {
                    LookedUpType::Counter
                } else {
                    LookedUpType::UpdownCounter
                }
            }
        };
        let name = text("name")?;
        let rank = match kind.as_str() {
            "gauge" => 0,
            "sum" => 1,
            "histogram" => 2,
            "exponential_histogram" => 3,
            other => {
                return Err(invalid(format!(
                    "a type row's kind {other:?} isn't a view (Python raises KeyError)"
                )))
            }
        };
        if best.get(&name).is_none_or(|(r0, _)| rank > *r0) {
            best.insert(name, (rank, mtype));
        }
    }
    Ok(best
        .into_vec()
        .into_iter()
        .map(|(n, (_, t))| (n, t))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(message: &str) -> ReadError {
        ReadError {
            message: message.into(),
            type_name: "RuntimeError".into(),
        }
    }

    #[test]
    fn query_errors_drop_the_client_suffixes() {
        assert_eq!(
            query_error(&err(
                "Code: 241. DB::Exception: Memory limit exceeded (for url http://ch:8123)"
            )),
            "a query failed: Code: 241. DB::Exception: Memory limit exceeded"
        );
        assert_eq!(
            query_error(&err("Code: 241.\n  DB::Exception: x. (MEMORY_LIMIT_EXCEEDED) (version 25.8.1.1 (official build))")),
            "a query failed: Code: 241. DB::Exception: x. (MEMORY_LIMIT_EXCEEDED)"
        );
        assert_eq!(query_error(&err("  ")), "a query failed: RuntimeError");
        assert_eq!(
            query_error(&err("a (for url x) b")),
            "a query failed: a (for url x) b"
        );
    }
}
