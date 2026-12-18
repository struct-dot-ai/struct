//! Walk-forward anomaly replay (`monitor_conditions._anomaly_replay`), run for
//! `POST /api/monitors/preview` on a condition whose detect has an anomaly leaf.
//!
//! Under one bounded budget ([`ANOMALY_REPLAY_BUDGET_SECONDS`], separate from the preview history's
//! own deadline), every read routed on the server's clock, as the hosted planner routes on its
//! wall clock:
//!
//! 1. When the anomaly target is grouped, counts its rows per group over the whole span
//!    (`days + ANOMALY_REPLAY_TRAINING_DAYS`), one check of a count document per logs or traces
//!    query it reads, as `_busiest_group_keys` does ([`busiest_group_keys`]), so only the
//!    `max_groups` busiest groups are read when there are more.
//! 2. Reads per-minute points (and count volumes) over that span with [`AnomalySeriesRun`] in the
//!    reader's [`ReadScope`](struct_ql::scope::ReadScope), with the rollup catalog and current
//!    Observation encodings when present. Each read's answer is turned into points on a replay
//!    worker ([`on_a_worker`]), so building the series, seconds of CPU for many groups, never holds
//!    the request past its deadline.
//! 3. Enforces the `max_groups` cap on the returned series (`_busiest_groups`) and runs
//!    [`struct_ql::anomaly::replay_anomaly_until`] on a blocking worker thread so the async runtime
//!    keeps serving. At most one replay a CPU runs at once ([`replay_workers`]); a worker keeps its
//!    place until its work ends, and stops at its next check once its caller stops waiting (the
//!    budget ran out, or the request is gone), so neither the work nor the series it holds
//!    outlives the request.
//!
//! A compound (`all`/`any`) detect, a failed or capacity-refused read, or a run past the budget
//! becomes [`AnomalyReplay::error`] — never failing the preview itself.
//!
//! The same read of points gives an anomaly monitor's alert card its chart: one group's points
//! over the chart's window ([`group_points`]).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::atomic::{self, AtomicBool};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use struct_ql::anomaly::{
    anomaly_leaf, replay_anomaly_until, AnomalySeries, AnomalySeriesOptions, AnomalySeriesRun,
    AnomalySeriesStep, ReplayOptions, ANOMALY_REPLAY_DAYS as QL_REPLAY_DAYS,
    ANOMALY_REPLAY_TRAINING_DAYS as QL_REPLAY_TRAINING_DAYS,
};
use struct_ql::compile::observation::{
    encodings_unavailable_text_in, PUBLISHED_DURING_EVERY_ATTEMPT,
};
use struct_ql::contract::{Anomaly, Comparator, Detect, Monitor, Query, Signal, Threshold};
use struct_ql::evaluate::{reads_encodings, Observations};
use struct_ql::limits::deadline_settings;
use struct_ql::omap::OMap;
use struct_ql::parse::{formula_refs, FilterNode};
use struct_ql::pyfmt::format_g;
use struct_ql::rollups::{RollupSpec, Routing};
use struct_ql::{ParseFailure, ReplayError};
use struct_ql::{Parser, ReadOutcome, ReadRequest, Timestamp};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::check::{self, Budget, Inputs, NotBuilt, Ran};
use super::encodings::{load_due_by, version_due_by, Unread};
use super::estimate::Deadline;
use super::{Telemetry, TelemetryReader};
use crate::time::Clock;
use struct_ql::limits::CONDITION_TIME_BUDGET_SECONDS as CHECK_BUDGET_SECONDS;

/// Replayed days for a preview (`monitor_conditions.ANOMALY_REPLAY_DAYS`).
pub const ANOMALY_REPLAY_DAYS: i64 = QL_REPLAY_DAYS;
/// Training days before the first replayed day (`monitor_conditions.ANOMALY_REPLAY_TRAINING_DAYS`).
pub const ANOMALY_REPLAY_TRAINING_DAYS: i64 = QL_REPLAY_TRAINING_DAYS;
/// Maximum number of groups replayed (`monitor_conditions.ANOMALY_REPLAY_MAX_GROUPS`).
pub const ANOMALY_REPLAY_MAX_GROUPS: usize = 20;
/// Whole replay budget in seconds (`monitor_conditions.ANOMALY_REPLAY_BUDGET_SECONDS`).
pub const ANOMALY_REPLAY_BUDGET_SECONDS: f64 = 60.0;

/// Truncation cap on an error message inside [`AnomalyReplay::error`] (`str(exc)[:300]`).
const ERROR_TEXT_MAX_CHARS: usize = 300;
/// Upper bound on encoding-version retry loops in case a fake clock never advances.
const MAX_ENCODING_ATTEMPTS: usize = 64;

/// Bounds for [`anomaly_replay`], defaulting to the hosted preview's constants.
#[derive(Clone, Copy, Debug)]
pub struct ReplayConfig {
    pub days: i64,
    pub budget_seconds: f64,
    pub max_groups: usize,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            days: ANOMALY_REPLAY_DAYS,
            budget_seconds: ANOMALY_REPLAY_BUDGET_SECONDS,
            max_groups: ANOMALY_REPLAY_MAX_GROUPS,
        }
    }
}

/// Walk-forward anomaly replay (`MonitorAnomalyReplay` in `contract/openapi.json`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnomalyReplay {
    pub days: i64,
    pub sensitivity: f64,
    pub evaluations: i64,
    pub episodes: i64,
    pub fires_per_week: f64,
    pub approved: bool,
    pub suggested_sensitivity: Option<f64>,
    pub episodes_by_group: BTreeMap<String, i64>,
    pub error: Option<String>,
    pub note: Option<String>,
}

impl AnomalyReplay {
    fn failed(days: i64, sensitivity: f64, error: impl Into<String>) -> Self {
        Self {
            days,
            sensitivity,
            evaluations: 0,
            episodes: 0,
            fires_per_week: 0.0,
            approved: false,
            suggested_sensitivity: None,
            episodes_by_group: BTreeMap::new(),
            error: Some(error.into()),
            note: None,
        }
    }
}

#[derive(Debug)]
enum ReplayStop {
    Timeout,
    Error(String),
}

fn format_replay_error(message: &str) -> String {
    let short: String = message.chars().take(ERROR_TEXT_MAX_CHARS).collect();
    format!("the replay couldn't run: {short}")
}

fn format_timeout_error(budget_seconds: f64) -> String {
    format!(
        "the replay didn't finish within {} s; preview fewer groups or a narrower filter",
        format_g(budget_seconds)
    )
}

fn log_outcome(replay: &AnomalyReplay) {
    tracing::info!(
        surface = "preview",
        outcome = if replay.error.is_some() {
            "error"
        } else {
            "ok"
        },
        episodes = replay.episodes,
        approved = replay.approved,
        "monitor.anomaly_replay_outcome"
    );
}

/// Run the 30-day walk-forward anomaly replay for `doc` ending at `end` (`None` when `doc` has no
/// anomaly detect).
#[allow(clippy::too_many_arguments)]
pub async fn anomaly_replay(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    doc: &Monitor,
    end: DateTime<Utc>,
    catalog: Vec<RollupSpec>,
    named_sets: HashMap<String, Vec<String>>,
    parser: Arc<dyn Parser>,
    config: ReplayConfig,
) -> Option<AnomalyReplay> {
    let leaf = anomaly_leaf(doc)?;
    let sensitivity = leaf.sensitivity;
    if matches!(doc.detect, Detect::Compound(_)) {
        // The replay decides the anomaly leaf alone; a rate for all/any would mislead.
        let replay = AnomalyReplay::failed(
            config.days,
            sensitivity,
            "the replay covers a detect that is one anomaly; an all/any detect isn't replayed yet",
        );
        log_outcome(&replay);
        return Some(replay);
    }

    let cadence_seconds = match struct_ql::contract::Duration::parse(&doc.cadence) {
        Ok(d) => d.seconds(),
        Err(err) => {
            let replay = AnomalyReplay::failed(
                config.days,
                sensitivity,
                format_replay_error(&err.to_string()),
            );
            log_outcome(&replay);
            return Some(replay);
        }
    };
    // The replayed checks fall on the cadence, as a preview's (and a live check's whole minute):
    // from an unaligned end, every replayed trigger window would count one per-minute point fewer.
    let step = cadence_seconds.max(60);
    let end_sec = end.timestamp() - end.timestamp().rem_euclid(step);
    let Some(aligned_end) = Timestamp::from_unix_micros(end_sec.saturating_mul(1_000_000)) else {
        let replay = AnomalyReplay::failed(
            config.days,
            sensitivity,
            format_replay_error("the replay end is outside the supported timestamp range"),
        );
        log_outcome(&replay);
        return Some(replay);
    };
    let span_days = config.days.saturating_add(ANOMALY_REPLAY_TRAINING_DAYS);
    let Some(start) = aligned_end.minus_seconds(span_days.saturating_mul(86_400)) else {
        let replay = AnomalyReplay::failed(
            config.days,
            sensitivity,
            format_replay_error("the replay start is outside the supported timestamp range"),
        );
        log_outcome(&replay);
        return Some(replay);
    };

    let deadline = Instant::now() + Duration::from_secs_f64(config.budget_seconds.max(0.0));
    // The hosted planner routes every read on its wall clock (`rollup_sql.rollup_planner`), not
    // on the replay's end: a rollup's retention is counted back from now.
    let Some(routed_at) = Timestamp::from_unix_micros(clock.now().timestamp_micros()) else {
        let replay = AnomalyReplay::failed(
            config.days,
            sensitivity,
            format_replay_error("the server's clock is outside the supported timestamp range"),
        );
        log_outcome(&replay);
        return Some(replay);
    };
    let routing = Routing {
        catalog,
        now: routed_at,
    };

    let outcome = run_replay(
        telemetry,
        clock,
        doc,
        leaf,
        start,
        aligned_end,
        cadence_seconds,
        routing,
        named_sets,
        parser,
        deadline,
        config,
    )
    .await;

    let replay = match outcome {
        Ok(replay) => replay,
        Err(ReplayStop::Timeout) => AnomalyReplay::failed(
            config.days,
            sensitivity,
            format_timeout_error(config.budget_seconds),
        ),
        Err(ReplayStop::Error(msg)) => {
            AnomalyReplay::failed(config.days, sensitivity, format_replay_error(&msg))
        }
    };
    log_outcome(&replay);
    Some(replay)
}

#[allow(clippy::too_many_arguments)]
async fn run_replay(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    doc: &Monitor,
    leaf: &Anomaly,
    start: Timestamp,
    aligned_end: Timestamp,
    cadence_seconds: i64,
    routing: Routing,
    named_sets: HashMap<String, Vec<String>>,
    parser: Arc<dyn Parser>,
    deadline: Instant,
    config: ReplayConfig,
) -> Result<AnomalyReplay, ReplayStop> {
    let (only_groups, counted_groups) = busiest_group_keys(
        telemetry,
        clock,
        doc,
        leaf,
        aligned_end,
        config.days.saturating_add(ANOMALY_REPLAY_TRAINING_DAYS),
        routing.clone(),
        named_sets.clone(),
        parser.as_ref(),
        deadline,
        config.max_groups,
    )
    .await?;

    let series = read_anomaly_series(
        telemetry,
        doc,
        start,
        aligned_end,
        only_groups,
        BTreeSet::new(),
        routing,
        named_sets,
        parser,
        deadline,
        config.budget_seconds,
    )
    .await?;

    let (series, read_groups) = busiest_groups(series, config.max_groups);
    let total_groups = counted_groups.max(read_groups);

    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(ReplayStop::Timeout);
    }
    let direction = leaf.direction.clone();
    let sensitivity = leaf.sensitivity;
    let share = leaf.trigger.share;
    let within_seconds = leaf.trigger.within.seconds();
    let options = ReplayOptions {
        days: config.days,
        cadence_seconds,
        ..ReplayOptions::default()
    };

    let replayed = on_a_worker(replay_workers(), deadline, move |keep_going| {
        replay_anomaly_until(
            &series,
            &direction,
            sensitivity,
            share,
            within_seconds,
            aligned_end,
            &options,
            keep_going,
        )
    })
    .await?;
    let report = match replayed {
        Ok(report) => report,
        // Told to stop: its caller stopped waiting, which only the budget's end makes it do here.
        Err(ReplayError::Stopped) => return Err(ReplayStop::Timeout),
        Err(err) => return Err(ReplayStop::Error(err.to_string())),
    };

    let note = (total_groups > config.max_groups).then(|| {
        format!(
            "replayed the {} groups with the most events, of {total_groups}",
            config.max_groups
        )
    });
    let episodes_by_group: BTreeMap<String, i64> =
        report.episodes_by_group.into_vec().into_iter().collect();

    Ok(AnomalyReplay {
        days: report.days,
        sensitivity: report.sensitivity,
        evaluations: report.evaluations,
        episodes: report.episodes,
        fires_per_week: report.fires_per_week,
        approved: report.approved,
        suggested_sensitivity: report.suggested_sensitivity,
        episodes_by_group,
        error: None,
        note,
    })
}

/// The places for replays in this process: one a CPU. A replay waits for one within its own
/// budget.
fn replay_workers() -> Arc<Semaphore> {
    static WORKERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let cpus = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
            Arc::new(Semaphore::new(cpus))
        })
        .clone()
}

/// Sets its flag when dropped: when the caller's future ends, by an answer, by its deadline, or
/// because the request that awaited it is gone.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, atomic::Ordering::Relaxed);
    }
}

/// Run `work` on a blocking thread, inside the caller's span, holding one of `workers`' places for
/// as long as it runs, and answer what it returns, or [`ReplayStop::Timeout`] once `deadline` passes, the wait for a place
/// included. `work` is handed `keep_going`, which answers false once this future has stopped
/// waiting: the work stops at its next question instead of running on, and work that had not
/// started yet does nothing.
async fn on_a_worker<T, W>(
    workers: Arc<Semaphore>,
    deadline: Instant,
    work: W,
) -> Result<T, ReplayStop>
where
    T: Send + 'static,
    W: FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
{
    let place = match tokio::time::timeout_at(deadline, workers.acquire_owned()).await {
        Ok(Ok(place)) => place,
        Ok(Err(closed)) => return Err(ReplayStop::Error(closed.to_string())),
        Err(_) => return Err(ReplayStop::Timeout),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_when_done = StopOnDrop(stop.clone());
    let handle = crate::logging::spawn_blocking_in_span(move || {
        let _place = place;
        let keep_going = move || !stop.load(atomic::Ordering::Relaxed);
        work(&keep_going)
    });
    match tokio::time::timeout_at(deadline, handle).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(join_error)) => Err(ReplayStop::Error(join_error.to_string())),
        Err(_) => Err(ReplayStop::Timeout),
    }
}

/// One ClickHouse read under the replay's shared `deadline`, capping `max_execution_time` at the
/// remaining budget when `budget_seconds >= 1.0`.
async fn read_under_deadline(
    reader: &dyn TelemetryReader,
    mut request: ReadRequest,
    deadline: Instant,
    budget_seconds: f64,
) -> Result<ReadOutcome, ReplayStop> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ReplayStop::Timeout);
    }
    if budget_seconds >= 1.0 {
        request.settings = deadline_settings(&request.settings, left.as_secs_f64(), budget_seconds)
            .map_err(|_| ReplayStop::Timeout)?;
    }
    let result = match tokio::time::timeout_at(deadline, reader.query(&request)).await {
        Ok(res) => res,
        Err(_) => return Err(ReplayStop::Timeout),
    };
    if Instant::now() >= deadline {
        return Err(ReplayStop::Timeout);
    }
    match result {
        Ok(rows) => Ok(ReadOutcome::Rows(rows)),
        Err(failure) => Ok(ReadOutcome::Failed(failure.error)),
    }
}

/// `monitor_conditions._busiest_group_keys`: the `limit` groups with the most rows over the replay's
/// read, before it reads their series. One `count()` by the query's own `groupBy` over the whole
/// span, per logs or traces query the anomaly's `on` reads (its formula's queries, summed), each a
/// check of a count document at `end`, as Python evaluates it. `(None, n)` when the anomaly isn't
/// grouped, has at most `limit` groups, or reads a metric (the series read then reads every group,
/// and the cap applies after it). A count check that ends in an error is the replay's error, as
/// Python raises it: a formula whose query filters `IN query('Q')` can't be counted without `Q`.
#[allow(clippy::too_many_arguments)]
async fn busiest_group_keys(
    telemetry: &Telemetry,
    clock: Arc<dyn Clock>,
    doc: &Monitor,
    leaf: &Anomaly,
    end: Timestamp,
    span_days: i64,
    routing: Routing,
    named_sets: HashMap<String, Vec<String>>,
    parser: &dyn Parser,
    deadline: Instant,
    limit: usize,
) -> Result<(Option<Vec<String>>, usize), ReplayStop> {
    let queries = counted_queries(doc, leaf, parser)?;
    if queries.is_empty() {
        return Ok((None, 0));
    }
    let window = struct_ql::contract::Duration::parse(&format!("{span_days}d"))
        .map_err(ReplayStop::Error)?;
    let mut totals: Vec<(String, f64)> = Vec::new();
    for query in queries {
        // The count document holds this query alone, so a filter that reads `IN query('Q')` can't
        // compile: Python's check ends there with the compiler's error (`sql._semijoin_sql`), which
        // this server's check, validating the document first, would word differently.
        if let Some(target) = query
            .filter_text()
            .and_then(|text| parser.filter(text).ok())
            .and_then(|node| first_semijoin(&node).map(str::to_owned))
        {
            let error = struct_ql::ConditionError::new(
                format!(
                    "`IN query({})` needs {target}'s values, and this read didn't compute them",
                    struct_ql::pyfmt::str_repr(&target)
                ),
                format!(
                    "read {target} first; a planned rollup can't serve a semijoin, so it reads raw rows"
                ),
            );
            return Err(ReplayStop::Error(error.to_string()));
        }
        let counted = Query {
            aggregation: Some("count()".into()),
            metric: None,
            per_entity: None,
            having: None,
            window: None,
            shift: None,
            select: None,
            order: None,
            limit: None,
            ..query.clone()
        };
        let count_doc = Monitor {
            queries: vec![counted.clone()],
            formulas: Vec::new(),
            trace_operators: Vec::new(),
            mode: "aggregate".into(),
            window: Some(window.clone()),
            detect: Detect::Threshold(Threshold {
                on: counted.name.clone(),
                op: Comparator::Gt,
                value: 0.0,
                min_share_of_groups: None,
            }),
            ..doc.clone()
        };
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        let own = Deadline::new(clock.clone(), CHECK_BUDGET_SECONDS);
        let outer = Deadline::new(clock.clone(), left);
        let inputs = Inputs {
            named_sets: named_sets.clone(),
            ..Inputs::default()
        };
        let budget = Budget {
            own: &own,
            outer: Some(&outer),
        };
        let checked = check::run(telemetry, count_doc, end, routing.clone(), inputs, budget);
        let ran = match tokio::time::timeout_at(deadline, checked).await {
            Err(_) => return Err(ReplayStop::Timeout),
            Ok(Err(NotBuilt(reason))) => return Err(ReplayStop::Error(reason)),
            Ok(Ok(ran)) => ran,
        };
        let result = match ran {
            Ran::Done { result, .. } => result,
            Ran::Raised { text, .. } => return Err(ReplayStop::Error(text)),
        };
        if let Some(error) = result.error {
            return Err(ReplayStop::Error(error));
        }
        for group in result.groups {
            let Some(value) = group.value.filter(|_| !group.missing) else {
                continue;
            };
            match totals.iter_mut().find(|(key, _)| *key == group.key) {
                Some((_, total)) => *total += value,
                None => totals.push((group.key, value)),
            }
        }
    }
    let total = totals.len();
    if total <= limit {
        return Ok((None, total));
    }
    totals.sort_by(|(a_key, a), (b_key, b)| {
        b.partial_cmp(a)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a_key.cmp(b_key))
    });
    Ok((
        Some(totals.into_iter().take(limit).map(|(key, _)| key).collect()),
        total,
    ))
}

/// The queries [`busiest_group_keys`] counts: the one the anomaly's `on` names, or the ones its
/// formula reads, each once in the formula's order. None when one of them isn't grouped or reads a
/// metric: the series read then reads every group, and the cap applies after it.
fn counted_queries<'d>(
    doc: &'d Monitor,
    leaf: &Anomaly,
    parser: &dyn Parser,
) -> Result<Vec<&'d Query>, ReplayStop> {
    let mut names: Vec<String> = if doc.queries.iter().any(|q| q.name == leaf.on) {
        vec![leaf.on.clone()]
    } else {
        match doc.formulas.iter().find(|f| f.name == leaf.on) {
            None => Vec::new(),
            Some(formula) => match parser.formula(&formula.expression) {
                Ok(node) => formula_refs(&node)
                    .into_iter()
                    .filter(|name| doc.queries.iter().any(|q| &q.name == name))
                    .collect(),
                Err(ParseFailure::Syntax(error)) => {
                    return Err(ReplayStop::Error(error.to_string()))
                }
                Err(ParseFailure::Unavailable) => {
                    return Err(ReplayStop::Error(format!(
                        "the formula {} couldn't be parsed",
                        formula.name
                    )))
                }
            },
        }
    };
    let mut seen = HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    let queries: Vec<&Query> = names
        .iter()
        .filter_map(|name| doc.queries.iter().find(|q| &q.name == name))
        .collect();
    if queries
        .iter()
        .any(|q| q.group_by.is_empty() || q.signal == Signal::Metrics)
    {
        return Ok(Vec::new());
    }
    Ok(queries)
}

/// The query the first `IN query('Q')` of a filter reads, in the order it compiles.
fn first_semijoin(node: &FilterNode) -> Option<&str> {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => items.iter().find_map(first_semijoin),
        FilterNode::Not(item) => first_semijoin(item),
        FilterNode::InQuery { query, .. } => Some(query),
        _ => None,
    }
}

/// Read the anomaly target's per-minute series over `[start, end)` in the reader's `ReadScope`,
/// wrapping in `with_current_encodings` when the telemetry has an encodings source and `doc` reads
/// traces or logs.
#[allow(clippy::too_many_arguments)]
async fn read_anomaly_series(
    telemetry: &Telemetry,
    doc: &Monitor,
    start: Timestamp,
    end: Timestamp,
    only_groups: Option<Vec<String>>,
    groups: BTreeSet<String>,
    routing: Routing,
    named_sets: HashMap<String, Vec<String>>,
    parser: Arc<dyn Parser>,
    deadline: Instant,
    budget_seconds: f64,
) -> Result<AnomalySeries, ReplayStop> {
    let Some(source) = telemetry.encodings().filter(|_| reads_encodings(doc)) else {
        return attempt_anomaly_series(
            telemetry,
            doc.clone(),
            start,
            end,
            only_groups,
            groups,
            routing,
            named_sets,
            Observations::NoSource,
            parser,
            deadline,
            budget_seconds,
        )
        .await;
    };

    let words = &telemetry.scope().words;
    let mut catalog = match load_due_by(source, deadline).await {
        Ok(catalog) => catalog,
        Err(Unread::Late) => return Err(ReplayStop::Timeout),
        Err(Unread::Failed(class)) => {
            return Err(ReplayStop::Error(encodings_unavailable_text_in(
                words, &class,
            )));
        }
    };

    for _ in 0..MAX_ENCODING_ATTEMPTS {
        let series = attempt_anomaly_series(
            telemetry,
            doc.clone(),
            start,
            end,
            only_groups.clone(),
            groups.clone(),
            routing.clone(),
            named_sets.clone(),
            Observations::Catalog(catalog.clone()),
            parser.clone(),
            deadline,
            budget_seconds,
        )
        .await?;
        let version = match version_due_by(source, deadline).await {
            Ok(version) => version,
            Err(Unread::Late) => return Err(ReplayStop::Timeout),
            Err(Unread::Failed(class)) => {
                return Err(ReplayStop::Error(encodings_unavailable_text_in(
                    words, &class,
                )));
            }
        };
        if version == catalog.version {
            return Ok(series);
        }
        if Instant::now() >= deadline {
            return Err(ReplayStop::Timeout);
        }
        catalog = match load_due_by(source, deadline).await {
            Ok(catalog) => catalog,
            Err(Unread::Late) => return Err(ReplayStop::Timeout),
            Err(Unread::Failed(class)) => {
                return Err(ReplayStop::Error(encodings_unavailable_text_in(
                    words, &class,
                )));
            }
        };
    }

    Err(ReplayStop::Error(PUBLISHED_DURING_EVERY_ATTEMPT.to_owned()))
}

#[allow(clippy::too_many_arguments)]
async fn attempt_anomaly_series(
    telemetry: &Telemetry,
    doc: Monitor,
    start: Timestamp,
    end: Timestamp,
    only_groups: Option<Vec<String>>,
    groups: BTreeSet<String>,
    routing: Routing,
    named_sets: HashMap<String, Vec<String>>,
    observations: Observations,
    parser: Arc<dyn Parser>,
    deadline: Instant,
    budget_seconds: f64,
) -> Result<AnomalySeries, ReplayStop> {
    let options = AnomalySeriesOptions {
        groups,
        only_groups,
        named_sets,
        rollups: Some(routing),
        observations,
        ..AnomalySeriesOptions::default()
    };
    let mut run =
        AnomalySeriesRun::new(doc, start, end, telemetry.scope().clone(), options, parser);
    let mut step = run.start();
    loop {
        step = match step {
            AnomalySeriesStep::NeedRead(request) => {
                let outcome = read_under_deadline(
                    telemetry.reader.as_ref(),
                    request,
                    deadline,
                    budget_seconds,
                )
                .await?;
                // Each answer becomes points on a replay worker, not on this task: the last one
                // builds every group's whole series, CPU work that can run for seconds, and that
                // this task could neither stop at the deadline nor leave for the router to stop.
                // A worker whose caller has stopped waiting doesn't start it.
                let resumed = on_a_worker(
                    replay_workers(),
                    deadline,
                    move |keep_going: &dyn Fn() -> bool| {
                        keep_going().then(|| {
                            let next = run.resume(outcome);
                            (run, next)
                        })
                    },
                )
                .await?;
                let Some((resumed, next)) = resumed else {
                    return Err(ReplayStop::Timeout);
                };
                run = resumed;
                next
            }
            AnomalySeriesStep::Done(series) => return Ok(series),
            AnomalySeriesStep::Failed(message) => return Err(ReplayStop::Error(message)),
            AnomalySeriesStep::Refused(refusal) => {
                return Err(ReplayStop::Error(refusal.to_string()));
            }
        };
    }
}

/// One group's per-minute points of the anomaly's `on` over the complete minutes in `(start, end]`,
/// as an alert card's chart reads them (the hosted card's `anomaly_points`, under one deadline of
/// `budget_seconds`): a `banded` group reads 0 in its quiet minutes, as a known group does, and the
/// read is narrowed to the group unless it is the ungrouped `""`. The error says why there are none.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn group_points(
    telemetry: &Telemetry,
    doc: &Monitor,
    start: Timestamp,
    end: Timestamp,
    group: &str,
    banded: bool,
    routing: Routing,
    named_sets: HashMap<String, Vec<String>>,
    parser: Arc<dyn Parser>,
    budget_seconds: f64,
) -> Result<Vec<(Timestamp, f64)>, String> {
    let deadline = Instant::now() + Duration::from_secs_f64(budget_seconds.max(0.0));
    let groups = if banded {
        BTreeSet::from([group.to_owned()])
    } else {
        BTreeSet::new()
    };
    let only_groups = (!group.is_empty()).then(|| vec![group.to_owned()]);
    let series = read_anomaly_series(
        telemetry,
        doc,
        start,
        end,
        only_groups,
        groups,
        routing,
        named_sets,
        parser,
        deadline,
        budget_seconds,
    )
    .await;
    match series {
        Ok(series) => Ok(series
            .points
            .get(&group.to_owned())
            .cloned()
            .unwrap_or_default()),
        Err(ReplayStop::Timeout) => Err(format!(
            "the points weren't read within {} s",
            format_g(budget_seconds)
        )),
        Err(ReplayStop::Error(message)) => Err(message),
    }
}

/// Cut `series` to its `limit` groups with the most events (volume if non-empty, else sum of
/// points; NaN-safe), returning `(trimmed_series, original_group_count)` (matching
/// `monitor_conditions._busiest_groups`).
fn busiest_groups(series: AnomalySeries, limit: usize) -> (AnomalySeries, usize) {
    let total = series.points.len();
    if total <= limit {
        return (series, total);
    }

    let mut ranked: Vec<(String, f64)> = series
        .points
        .keys()
        .map(|group| {
            let source = series
                .volumes
                .as_ref()
                .and_then(|volumes| volumes.get(group))
                .filter(|points| !points.is_empty())
                .or_else(|| series.points.get(group))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let weight: f64 = source
                .iter()
                .filter_map(|(_, value)| (!value.is_nan()).then_some(*value))
                .sum();
            (group.clone(), weight)
        })
        .collect();
    ranked.sort_by(|(_, a), (_, b)| b.partial_cmp(a).unwrap_or(Ordering::Equal));
    let kept: HashSet<String> = ranked
        .into_iter()
        .take(limit)
        .map(|(group, _)| group)
        .collect();

    let mut points = OMap::new();
    for (group, pts) in series.points.into_vec() {
        if kept.contains(&group) {
            points.insert(group, pts);
        }
    }
    let volumes = series.volumes.map(|volumes| {
        let mut out = OMap::new();
        for (group, pts) in volumes.into_vec() {
            if kept.contains(&group) {
                out.insert(group, pts);
            }
        }
        out
    });
    let mut labels = OMap::new();
    for (group, group_labels) in series.labels.into_vec() {
        if kept.contains(&group) {
            labels.insert(group, group_labels);
        }
    }

    (
        AnomalySeries {
            points,
            volumes,
            labels,
            expected_scale: series.expected_scale,
        },
        total,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work that runs until it is told to stop, then says so.
    fn until_told(ended: Arc<AtomicBool>) -> impl FnOnce(&dyn Fn() -> bool) + Send + 'static {
        move |keep_going| {
            while keep_going() {
                std::thread::sleep(Duration::from_millis(2));
            }
            ended.store(true, atomic::Ordering::SeqCst);
        }
    }

    /// Wait up to five seconds of wall time for `workers` to have `places` free again.
    async fn places_come_back(workers: &Arc<Semaphore>, places: usize) {
        let since = std::time::Instant::now();
        while workers.available_permits() < places {
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "a worker kept its place after its caller stopped waiting"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_worker_past_its_deadline_stops_and_gives_its_place_back() {
        let workers = Arc::new(Semaphore::new(1));
        let ended = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_millis(50);
        let answer = on_a_worker(workers.clone(), deadline, until_told(ended.clone())).await;
        assert!(matches!(answer, Err(ReplayStop::Timeout)));
        places_come_back(&workers, 1).await;
        assert!(ended.load(atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_worker_whose_request_is_gone_stops_and_gives_its_place_back() {
        let workers = Arc::new(Semaphore::new(1));
        let ended = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(600);
        // The router stops waiting for the request: the handler's future is dropped.
        let run = on_a_worker(workers.clone(), deadline, until_told(ended.clone()));
        assert!(tokio::time::timeout(Duration::from_millis(50), run)
            .await
            .is_err());
        places_come_back(&workers, 1).await;
        assert!(ended.load(atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn work_waits_for_a_place_within_its_deadline_and_never_starts_after_it() {
        let workers = Arc::new(Semaphore::new(1));
        let taken = workers.clone().acquire_owned().await.unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let flag = started.clone();
        let answer = on_a_worker(
            workers.clone(),
            Instant::now() + Duration::from_millis(50),
            move |_: &dyn Fn() -> bool| flag.store(true, atomic::Ordering::SeqCst),
        )
        .await;
        assert!(matches!(answer, Err(ReplayStop::Timeout)));
        drop(taken);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!started.load(atomic::Ordering::SeqCst));
        // A place that frees up in time is taken, and the work's answer comes back.
        let answer = on_a_worker(
            workers.clone(),
            Instant::now() + Duration::from_secs(5),
            |keep_going: &dyn Fn() -> bool| keep_going(),
        )
        .await;
        assert!(matches!(answer, Ok(true)));
        places_come_back(&workers, 1).await;
    }

    /// A condition document, as a monitor stores one.
    fn document(condition: serde_json::Value) -> Monitor {
        Monitor::from_json(&struct_ql::Json::parse(&condition.to_string()).expect("json"))
            .expect("a condition document")
    }

    fn counted(condition: serde_json::Value) -> Vec<String> {
        let doc = document(condition);
        let Detect::Anomaly(leaf) = &doc.detect else {
            panic!("an anomaly detect")
        };
        counted_queries(&doc, leaf, check::parser().as_ref())
            .expect("counted")
            .into_iter()
            .map(|q| q.name.clone())
            .collect()
    }

    #[test]
    fn only_grouped_logs_and_traces_are_counted_before_their_series_is_read() {
        let anomaly = |on: &str| {
            serde_json::json!({"kind": "anomaly", "on": on, "direction": "above", "sensitivity": 3.0,
                               "trigger": {"share": 0.8, "within": "15m"}})
        };
        let traces = |name: &str, group_by: serde_json::Value| {
            serde_json::json!({"name": name, "signal": "traces", "filter": "service.name = 'api'",
                               "aggregation": "count()", "groupBy": group_by})
        };
        let condition = |queries: serde_json::Value, formulas: serde_json::Value, on: &str| {
            serde_json::json!({"version": "struct-condition/1", "kind": "monitor", "window": "15m",
                               "cadence": "5m", "queries": queries, "formulas": formulas,
                               "detect": anomaly(on)})
        };
        let grouped = serde_json::json!(["http.route"]);
        // One grouped traces query: counted.
        assert_eq!(
            counted(condition(
                serde_json::json!([traces("A", grouped.clone())]),
                serde_json::json!([]),
                "A"
            )),
            ["A"]
        );
        // Ungrouped: not counted.
        assert!(counted(condition(
            serde_json::json!([traces("A", serde_json::json!([]))]),
            serde_json::json!([]),
            "A"
        ))
        .is_empty());
        // A formula's queries, each once, in the formula's order.
        assert_eq!(
            counted(condition(
                serde_json::json!([traces("E", grouped.clone()), traces("T", grouped.clone())]),
                serde_json::json!([{"name": "rate", "expression": "T / (E + T) + E", "unit": "1"}]),
                "rate"
            )),
            ["T", "E"]
        );
        // A metric: not counted, alone or in a formula with a traces query.
        let metric = serde_json::json!({"name": "M", "signal": "metrics", "groupBy": ["http.route"],
                                        "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}});
        assert!(counted(condition(
            serde_json::json!([metric.clone()]),
            serde_json::json!([]),
            "M"
        ))
        .is_empty());
        assert!(counted(condition(
            serde_json::json!([metric, traces("T", grouped)]),
            serde_json::json!([{"name": "per", "expression": "M / T", "unit": "1"}]),
            "per"
        ))
        .is_empty());
    }

    #[test]
    fn busiest_groups_keeps_highest_weight_and_prefers_volumes_over_points() {
        let ts = Timestamp::from_unix_micros(1_760_000_000_000_000).unwrap();
        let mut points = OMap::new();
        let mut volumes = OMap::new();
        let mut labels = OMap::new();
        for i in 0..5 {
            let g = format!("service.name=s{i}");
            // Points alone would rank s0 highest (100 - i), while volumes rank s4 highest.
            points.insert(g.clone(), vec![(ts, (100 - i) as f64), (ts, f64::NAN)]);
            volumes.insert(g.clone(), vec![(ts, (i * 10) as f64), (ts, f64::NAN)]);
            labels.insert(g, vec![("service.name".into(), format!("s{i}"))]);
        }
        let series = AnomalySeries {
            points,
            volumes: Some(volumes),
            labels,
            expected_scale: None,
        };
        let (trimmed, total) = busiest_groups(series, 2);
        assert_eq!(total, 5);
        let kept: Vec<&str> = trimmed.points.keys().map(String::as_str).collect();
        assert_eq!(kept, vec!["service.name=s3", "service.name=s4"]);
        assert_eq!(trimmed.volumes.as_ref().unwrap().len(), 2);
        assert_eq!(trimmed.labels.len(), 2);
    }

    #[test]
    fn error_truncates_to_300_chars_safely() {
        let long = "é".repeat(400);
        let formatted = format_replay_error(&long);
        assert!(formatted.starts_with("the replay couldn't run: "));
        let tail = formatted.strip_prefix("the replay couldn't run: ").unwrap();
        assert_eq!(tail.chars().count(), 300);
    }

    #[test]
    fn timeout_formats_budget_with_python_g_format() {
        assert_eq!(
            format_timeout_error(60.0),
            "the replay didn't finish within 60 s; preview fewer groups or a narrower filter"
        );
        assert_eq!(
            format_timeout_error(0.05),
            "the replay didn't finish within 0.05 s; preview fewer groups or a narrower filter"
        );
    }
}
