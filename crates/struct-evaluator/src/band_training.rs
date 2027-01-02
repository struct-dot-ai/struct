//! Automatic anomaly monitor band training for one installation.
//!
//! Runs alongside the monitor evaluator loops on a configurable sweep interval (first pass
//! immediately after startup, stopping cleanly on the shared shutdown [`Event`]):
//!
//! 1. Lists all enabled, non-deleted `source_type = 'condition'` monitors and their recorded
//!    training states from PostgreSQL.
//! 2. Selects due anomaly monitors (`anomaly_target` is `Ok(Some(_))` and `training_due` returns
//!    `Some(reason)`), ordered by priority `new` -> `edited` -> `daily` and then monitor ID.
//! 3. For each due monitor:
//!    - Reads the installation's ClickHouse rollup catalog (best-effort, falling back to raw rows
//!      on failure).
//!    - When grouped (`count_document` returns `Some`), runs the count query via Struct QL in
//!      `ReadScope::single(database)` and picks the busiest `MAX_GROUPS` via
//!      `busiest_groups_from_table`.
//!    - Runs `AnomalySeriesRun` over the last 30 days in `ReadScope::single(database)` (narrowed
//!      by `only_groups` when capped).
//!    - Fits each group's bands with `fit_bands` inside `tokio::task::spawn_blocking` so CPU work
//!      never blocks the async runtime. One installation has no deployments or incidents tables
//!      yet, so `excluded_windows` is empty (`&[]`).
//!    - Persists the fitted rows and training state in one transaction via `replace_bands`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use struct_monitor_evaluator::clickhouse::budget::{CheckBudget, CHECK_BUDGET_SECONDS};
use struct_monitor_evaluator::clickhouse::Reader;
use struct_monitor_evaluator::clock::Clock;
use struct_monitor_evaluator::event::Event;
use struct_monitor_evaluator::join::{timestamp, ProcessHost};
use struct_ql::anomaly::{fit_bands, AnomalySeriesOptions, AnomalySeriesRun, AnomalySeriesStep};
use struct_ql::band_training::{
    anomaly_target, band_version, busiest_groups_from_table, count_document, drop_excluded,
    history_start, training_due, BandRow, TrainedState, TrainingOutcome, HISTORY_DAYS, MAX_GROUPS,
};
use struct_ql::json::Json;
use struct_ql::results::{
    QueryAnswer, QueryAsk, QueryEnd, QueryOptions, QueryReply, QueryRun, QueryStep,
};
use struct_ql::rollups::{
    catalog_from_rows_with_cutovers, catalog_reads_in, cutovers_read_in, is_missing_table_error,
    Routing,
};
use struct_ql::scope::ReadScope;
use struct_ql::validate::{validate_condition, Document};
use struct_ql::{Parser, ReadOutcome, ReadRequest, Row, Timestamp};
use struct_store::BandTrainingStore;

const MICROS_PER_SECOND: i64 = 1_000_000;
/// Time budget for one rollup catalog read (outside the condition budget).
pub const CATALOG_READ_BUDGET_SECONDS: f64 = 30.0;
/// Time budget for the busiest-groups count query (`CONDITION_TIME_BUDGET_SECONDS`).
pub const COUNT_READ_BUDGET_SECONDS: f64 = CHECK_BUDGET_SECONDS;
/// Time budget across all chunked reads of one 30-day anomaly history (`HISTORY_READ_SECONDS`).
pub const HISTORY_READ_BUDGET_SECONDS: f64 = 600.0;

/// Executes one Struct QL ClickHouse read under a time budget.
pub trait ClickHouseRunner: Send + Sync {
    fn read<'a>(
        &'a self,
        request: &'a ReadRequest,
        budget: &'a CheckBudget,
    ) -> BoxFuture<'a, ReadOutcome>;
}

impl ClickHouseRunner for Reader {
    fn read<'a>(
        &'a self,
        request: &'a ReadRequest,
        budget: &'a CheckBudget,
    ) -> BoxFuture<'a, ReadOutcome> {
        Box::pin(async move {
            // One installation: the reader holds `ReadScope::single(database)` with no share.
            Reader::read(self, "", request, budget).await.into_outcome()
        })
    }
}

/// Configuration for [`BandTrainer`].
#[derive(Clone, Debug)]
pub struct BandTrainingConfig {
    pub database: String,
    pub sweep_interval: Duration,
    pub max_groups: usize,
    pub catalog_read_budget_seconds: f64,
    pub count_read_budget_seconds: f64,
    pub history_read_budget_seconds: f64,
}

impl BandTrainingConfig {
    pub fn new(database: impl Into<String>, sweep_interval: Duration) -> BandTrainingConfig {
        BandTrainingConfig {
            database: database.into(),
            sweep_interval,
            max_groups: MAX_GROUPS,
            catalog_read_budget_seconds: CATALOG_READ_BUDGET_SECONDS,
            count_read_budget_seconds: COUNT_READ_BUDGET_SECONDS,
            history_read_budget_seconds: HISTORY_READ_BUDGET_SECONDS,
        }
    }
}

/// An anomaly monitor due for training and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueMonitor {
    pub monitor_id: String,
    pub reason: &'static str,
}

/// Outcome category for one monitor's training run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandTrainingStatus {
    Trained,
    Stale,
    Skipped,
    Failed,
}

impl BandTrainingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BandTrainingStatus::Trained => "trained",
            BandTrainingStatus::Stale => "stale",
            BandTrainingStatus::Skipped => "skipped",
            BandTrainingStatus::Failed => "failed",
        }
    }
}

/// Result of attempting to train one due monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BandTrainingReport {
    pub monitor_id: String,
    pub reason: &'static str,
    pub status: BandTrainingStatus,
    pub outcome: TrainingOutcome,
    pub error: Option<String>,
    pub duration_ms: u64,
}

fn empty_outcome() -> TrainingOutcome {
    TrainingOutcome {
        groups: 0,
        bands: 0,
        points: 0,
        dropped_points: 0,
        dropped_groups: 0,
    }
}

fn reason_priority(reason: &str) -> u8 {
    match reason {
        "new" => 0,
        "edited" => 1,
        "daily" => 2,
        _ => 3,
    }
}

/// Select anomaly monitors due for training at `now`, ordered by priority (`new`, then `edited`,
/// then `daily`) and then ascending monitor ID.
pub fn select_due(
    monitors: &[(String, Json)],
    states: &HashMap<String, TrainedState>,
    now: Timestamp,
) -> Vec<DueMonitor> {
    let mut due = Vec::new();
    for (monitor_id, document) in monitors {
        match anomaly_target(document) {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(raised) => {
                tracing::warn!(
                    monitor_id = %monitor_id,
                    error_class = raised.class,
                    error = %raised.text,
                    "struct_evaluator.band_training.unreadable_document"
                );
                continue;
            }
        }
        let version = band_version(document);
        if let Some(reason) = training_due(monitor_id, &version, states.get(monitor_id), now) {
            due.push(DueMonitor {
                monitor_id: monitor_id.clone(),
                reason,
            });
        }
    }
    due.sort_by(|a, b| {
        reason_priority(a.reason)
            .cmp(&reason_priority(b.reason))
            .then_with(|| a.monitor_id.cmp(&b.monitor_id))
    });
    due
}

/// Internal control flow for cancelling a training step cleanly when `stop` fires.
enum StepError {
    Stopped,
    Failed(String),
}

/// The members of each named set a filter can read (`IN catalog('<name>')`), by name, at the moment
/// they are asked for.
pub type NamedSetMembers = Arc<dyn Fn() -> HashMap<String, Vec<String>> + Send + Sync>;

/// The members of every named set the condition language knows, as `host` answers them for a
/// check: the evaluator's own timeline on its clock's UTC date. A set `host` holds no members for
/// is left out, so a filter that reads it is refused as a check of it is.
pub fn named_set_members(host: &ProcessHost) -> HashMap<String, Vec<String>> {
    struct_ql::compile::runner::NAMED_SETS
        .iter()
        .filter_map(|name| {
            host.members(name)
                .map(|members| ((*name).to_owned(), members))
        })
        .collect()
}

/// One installation's anomaly band trainer.
pub struct BandTrainer {
    store: Arc<dyn BandTrainingStore>,
    clickhouse: Arc<dyn ClickHouseRunner>,
    parser: Arc<dyn Parser>,
    clock: Arc<dyn Clock>,
    config: BandTrainingConfig,
    named_sets: NamedSetMembers,
}

impl BandTrainer {
    pub fn new(
        store: Arc<dyn BandTrainingStore>,
        clickhouse: Arc<dyn ClickHouseRunner>,
        parser: Arc<dyn Parser>,
        clock: Arc<dyn Clock>,
        config: BandTrainingConfig,
    ) -> BandTrainer {
        BandTrainer {
            store,
            clickhouse,
            parser,
            clock,
            config,
            named_sets: Arc::new(HashMap::new),
        }
    }

    /// This trainer, reading named sets' members from `members`, as the evaluator's checks read
    /// them ([`named_set_members`]); without it, a filter that reads a named set can't be trained.
    pub fn with_named_sets(mut self, members: NamedSetMembers) -> BandTrainer {
        self.named_sets = members;
        self
    }

    /// Run the background band-training loop until `stop` fires.
    ///
    /// Runs the first sweep immediately on startup, then waits `sweep_interval` between sweeps.
    /// Errors on individual monitors or sweeps are logged and never crash the loop.
    pub async fn run(&self, stop: Arc<Event>) {
        tracing::info!(
            sweep_interval_seconds = self.config.sweep_interval.as_secs_f64(),
            database = %self.config.database,
            "struct_evaluator.band_training.started"
        );
        while !stop.is_set() {
            let _ = self.run_sweep(&stop).await;
            if stop.is_set() {
                break;
            }
            tokio::select! {
                biased;
                _ = stop.wait() => break,
                _ = tokio::time::sleep(self.config.sweep_interval) => {}
            }
        }
        tracing::info!("struct_evaluator.band_training.stopped");
    }

    /// Run one full pass: find every due anomaly monitor and train each in priority order.
    pub async fn run_sweep(&self, stop: &Event) -> Vec<BandTrainingReport> {
        if stop.is_set() {
            return Vec::new();
        }
        let monitors = match self.store.condition_monitors().await {
            Ok(monitors) => monitors,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "struct_evaluator.band_training.list_monitors_failed"
                );
                return Vec::new();
            }
        };
        if monitors.is_empty() || stop.is_set() {
            return Vec::new();
        }
        let states = match self.store.training_states().await {
            Ok(states) => states,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "struct_evaluator.band_training.list_states_failed"
                );
                return Vec::new();
            }
        };
        let now = timestamp(self.clock.now());
        let due = select_due(&monitors, &states, now);
        if due.is_empty() {
            return Vec::new();
        }
        tracing::info!(
            due = due.len(),
            "struct_evaluator.band_training.sweep_started"
        );
        let mut reports = Vec::with_capacity(due.len());
        for item in &due {
            if stop.is_set() {
                break;
            }
            let Some(report) = self.train_one(item, stop).await else {
                break;
            };
            reports.push(report);
        }
        reports
    }

    /// Train one due monitor. Returns `None` if interrupted by `stop` before completion.
    pub async fn train_one(&self, due: &DueMonitor, stop: &Event) -> Option<BandTrainingReport> {
        let started = Instant::now();
        let result = self.train_inner(&due.monitor_id, stop).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok((status, outcome)) => {
                tracing::info!(
                    monitor_id = %due.monitor_id,
                    reason = due.reason,
                    status = status.as_str(),
                    groups = outcome.groups,
                    bands = outcome.bands,
                    points = outcome.points,
                    dropped_points = outcome.dropped_points,
                    dropped_groups = outcome.dropped_groups,
                    duration_ms,
                    "struct_evaluator.band_training.monitor_done"
                );
                Some(BandTrainingReport {
                    monitor_id: due.monitor_id.clone(),
                    reason: due.reason,
                    status,
                    outcome,
                    error: None,
                    duration_ms,
                })
            }
            Err(StepError::Stopped) => None,
            Err(StepError::Failed(error)) => {
                tracing::warn!(
                    monitor_id = %due.monitor_id,
                    reason = due.reason,
                    error = %error,
                    duration_ms,
                    "struct_evaluator.band_training.monitor_failed"
                );
                Some(BandTrainingReport {
                    monitor_id: due.monitor_id.clone(),
                    reason: due.reason,
                    status: BandTrainingStatus::Failed,
                    outcome: empty_outcome(),
                    error: Some(error),
                    duration_ms,
                })
            }
        }
    }

    async fn train_inner(
        &self,
        monitor_id: &str,
        stop: &Event,
    ) -> Result<(BandTrainingStatus, TrainingOutcome), StepError> {
        if stop.is_set() {
            return Err(StepError::Stopped);
        }
        let Some(doc) = self
            .store
            .condition_document(monitor_id)
            .await
            .map_err(|error| StepError::Failed(error.to_string()))?
        else {
            return Ok((BandTrainingStatus::Skipped, empty_outcome()));
        };
        let target = match anomaly_target(&doc) {
            Ok(Some(target)) => target,
            Ok(None) => return Ok((BandTrainingStatus::Skipped, empty_outcome())),
            Err(raised) => {
                return Err(StepError::Failed(format!(
                    "{}: {}",
                    raised.class, raised.text
                )));
            }
        };

        let now_utc = self.clock.now();
        let now = timestamp(now_utc);
        let start = history_start(now)
            .map_err(|error| StepError::Failed(format!("history_start overflow: {error}")))?;
        let end = start
            .plus_micros(HISTORY_DAYS * 86_400 * MICROS_PER_SECOND)
            .ok_or_else(|| StepError::Failed("history end timestamp overflow".into()))?;
        let scope = ReadScope::single(self.config.database.clone());
        // The members a check of this monitor reads `IN catalog('<name>')` with, today.
        let named_sets = (self.named_sets)();

        // Best-effort rollup catalog read; falls back to None (raw rows) on failure.
        let routing = self.read_rollup_catalog(&scope, now, stop).await?;

        let mut only_groups: Option<Vec<String>> = None;
        let mut dropped_groups = 0usize;
        if let Some(count_doc) = count_document(&doc, &target, start, end) {
            let (busiest, total) = self
                .read_busiest_groups(
                    &count_doc,
                    now,
                    &scope,
                    routing.clone(),
                    named_sets.clone(),
                    stop,
                )
                .await?;
            if total > self.config.max_groups {
                dropped_groups = total - self.config.max_groups;
                only_groups = Some(busiest);
            }
        }

        let points = self
            .read_anomaly_series(
                &doc,
                start,
                end,
                &scope,
                only_groups,
                routing,
                named_sets,
                stop,
            )
            .await?;

        if stop.is_set() {
            return Err(StepError::Stopped);
        }

        // Fit bands off the async runtime so CPU work does not stall evaluator loops.
        // One installation has no deployments or incidents tables yet, so `excluded_windows` is
        // empty (`&[]`).
        let (rows, groups_count, points_count, dropped_points) =
            tokio::task::spawn_blocking(move || {
                let excluded_windows: &[(Timestamp, Timestamp)] = &[];
                let (kept, dropped_points) = drop_excluded(&points, excluded_windows);
                let groups_count = kept.len();
                let mut points_count = 0usize;
                let mut rows = Vec::new();
                for (group_key, values) in kept.into_vec() {
                    points_count += values.len();
                    for band in fit_bands(&values, now)
                        .map_err(|error| format!("fit_bands timestamp overflow: {error}"))?
                    {
                        rows.push(BandRow {
                            group_key: group_key.clone(),
                            slot: band.slot,
                            center: band.center,
                            spread: band.spread,
                            model: band.model,
                            samples: band.samples,
                        });
                    }
                }
                Ok::<_, String>((rows, groups_count, points_count, dropped_points))
            })
            .await
            .map_err(|error| StepError::Failed(format!("band fitting task failed: {error}")))?
            .map_err(StepError::Failed)?;

        if stop.is_set() {
            return Err(StepError::Stopped);
        }

        let version = band_version(&doc);
        let replaced = self
            .store
            .replace_bands(monitor_id, &version, &rows, now_utc)
            .await
            .map_err(|error| StepError::Failed(error.to_string()))?;

        let status = if replaced {
            BandTrainingStatus::Trained
        } else {
            BandTrainingStatus::Stale
        };
        let outcome = TrainingOutcome {
            groups: groups_count,
            bands: rows.len(),
            points: points_count,
            dropped_points,
            dropped_groups,
        };
        Ok((status, outcome))
    }

    async fn read_rollup_catalog(
        &self,
        scope: &ReadScope,
        now: Timestamp,
        stop: &Event,
    ) -> Result<Option<Routing>, StepError> {
        let mut answers: Vec<Vec<Row>> = Vec::with_capacity(4);
        let budget = CheckBudget::start(self.config.catalog_read_budget_seconds);
        let mut reads = catalog_reads_in(scope);
        let cutovers_index = reads.len();
        reads.push(cutovers_read_in(scope));
        for (index, (sql, settings)) in reads.into_iter().enumerate() {
            let request = ReadRequest {
                sql,
                parameters: Vec::new(),
                settings,
            };
            let outcome = self.read_or_stop(&request, &budget, stop).await?;
            match outcome {
                ReadOutcome::Rows(rows) => answers.push(rows),
                ReadOutcome::Failed(error)
                    if index == cutovers_index && is_missing_table_error(&error) =>
                {
                    answers.push(Vec::new());
                }
                ReadOutcome::Failed(error) => {
                    tracing::warn!(
                        error = %error.message,
                        "struct_evaluator.band_training.rollup_catalog_failed: falling back to raw rows"
                    );
                    return Ok(None);
                }
            }
        }
        let [overflow, refreshes, changes, cutovers] = answers.as_slice() else {
            return Ok(None);
        };
        match catalog_from_rows_with_cutovers(overflow, refreshes, changes, cutovers) {
            Ok(catalog) => Ok(Some(Routing { catalog, now })),
            Err(error) => {
                tracing::warn!(
                    error = %error.text(),
                    "struct_evaluator.band_training.rollup_catalog_unreadable: falling back to raw rows"
                );
                Ok(None)
            }
        }
    }

    async fn read_busiest_groups(
        &self,
        count_doc: &Json,
        now: Timestamp,
        scope: &ReadScope,
        routing: Option<Routing>,
        named_sets: HashMap<String, Vec<String>>,
        stop: &Event,
    ) -> Result<(Vec<String>, usize), StepError> {
        let validation = validate_condition(count_doc, None, self.parser.as_ref())
            .map_err(|error| StepError::Failed(format!("count query refused: {error:?}")))?;
        let query_doc = match validation.document {
            Some(Document::Query(doc)) if validation.ok => doc,
            _ => {
                return Err(StepError::Failed(format!(
                    "group count query is invalid: {}",
                    validation.errors.join("; ")
                )));
            }
        };
        let options = QueryOptions {
            rollups: routing,
            named_sets,
            ..QueryOptions::default()
        };
        let mut run = QueryRun::new(
            query_doc,
            now,
            scope.clone(),
            "",
            options,
            self.parser.clone(),
        );
        let budget = CheckBudget::start(self.config.count_read_budget_seconds);
        let mut step = run.start();
        loop {
            step = match step {
                QueryStep::NeedRead(request) => {
                    let outcome = self.read_or_stop(&request, &budget, stop).await?;
                    run.resume(QueryAnswer::Read(outcome))
                }
                QueryStep::Need(ask) => {
                    let reply = match ask {
                        QueryAsk::EncodingVersion => QueryReply::EncodingVersion(0),
                        QueryAsk::Encodings => QueryReply::Encodings(Vec::new()),
                        QueryAsk::Deployment(_) => QueryReply::Deployment(None),
                        // Only a raw result ordered by time asks for row estimates, and a count
                        // reads none; were it to, each is answered unknown, as one ClickHouse
                        // couldn't make.
                        QueryAsk::Estimate(statements) => QueryReply::Estimates {
                            rows: vec![None; statements.len()],
                            elapsed_ns: None,
                        },
                    };
                    run.resume(QueryAnswer::Reply(reply))
                }
                QueryStep::Done(outcome) => match outcome.end {
                    QueryEnd::Result { value, .. } => {
                        return Ok(busiest_groups_from_table(&value, self.config.max_groups));
                    }
                    QueryEnd::Raised(error) => {
                        return Err(StepError::Failed(error.text().to_string()));
                    }
                    QueryEnd::Failed(message) => return Err(StepError::Failed(message)),
                },
                QueryStep::Refused(refusal) => {
                    return Err(StepError::Failed(format!(
                        "group count query refused: {refusal:?}"
                    )));
                }
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_anomaly_series(
        &self,
        doc: &Json,
        start: Timestamp,
        end: Timestamp,
        scope: &ReadScope,
        only_groups: Option<Vec<String>>,
        routing: Option<Routing>,
        named_sets: HashMap<String, Vec<String>>,
        stop: &Event,
    ) -> Result<struct_ql::omap::OMap<String, Vec<(Timestamp, f64)>>, StepError> {
        let validation = validate_condition(doc, None, self.parser.as_ref())
            .map_err(|error| StepError::Failed(format!("monitor document refused: {error:?}")))?;
        let monitor_doc = match validation.document {
            Some(Document::Monitor(doc)) if validation.ok => doc,
            _ => {
                return Err(StepError::Failed(format!(
                    "monitor document is invalid: {}",
                    validation.errors.join("; ")
                )));
            }
        };
        let options = AnomalySeriesOptions {
            only_groups,
            rollups: routing,
            named_sets,
            ..AnomalySeriesOptions::default()
        };
        let mut run = AnomalySeriesRun::new(
            monitor_doc,
            start,
            end,
            scope.clone(),
            options,
            self.parser.clone(),
        );
        let budget = CheckBudget::start(self.config.history_read_budget_seconds);
        let mut step = run.start();
        loop {
            step = match step {
                AnomalySeriesStep::NeedRead(request) => {
                    let outcome = self.read_or_stop(&request, &budget, stop).await?;
                    run.resume(outcome)
                }
                AnomalySeriesStep::Done(series) => return Ok(series.points),
                AnomalySeriesStep::Failed(message) => return Err(StepError::Failed(message)),
                AnomalySeriesStep::Refused(refusal) => {
                    return Err(StepError::Failed(format!(
                        "anomaly series refused: {refusal:?}"
                    )));
                }
            };
        }
    }

    async fn read_or_stop(
        &self,
        request: &ReadRequest,
        budget: &CheckBudget,
        stop: &Event,
    ) -> Result<ReadOutcome, StepError> {
        if stop.is_set() {
            return Err(StepError::Stopped);
        }
        tokio::select! {
            biased;
            _ = stop.wait() => Err(StepError::Stopped),
            outcome = self.clickhouse.read(request, budget) => Ok(outcome),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use chrono::{DateTime, TimeZone, Utc};
    use struct_monitor_evaluator::clock::Wall;
    use struct_ql::band_training::stagger_hour;
    use struct_ql::{ReadError, RowValue, TextParser};
    use struct_store::{BandTrainingStoreError, StoreFuture};

    use super::*;

    struct FixedClock {
        now: Mutex<Wall>,
    }

    impl FixedClock {
        fn new(now: DateTime<Utc>) -> Arc<FixedClock> {
            Arc::new(FixedClock {
                now: Mutex::new(now),
            })
        }
    }

    impl Clock for FixedClock {
        fn now(&self) -> Wall {
            *self.now.lock().unwrap()
        }

        fn monotonic(&self) -> f64 {
            0.0
        }

        fn sleep(&self, _seconds: f64) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }

        fn wait<'a>(&'a self, event: &'a Event, _seconds: f64) -> BoxFuture<'a, bool> {
            Box::pin(async move { event.is_set() })
        }
    }

    #[derive(Default)]
    struct FakeStoreState {
        monitors: BTreeMap<String, Json>,
        states: HashMap<String, TrainedState>,
        bands: HashMap<String, Vec<BandRow>>,
        replace_calls: Vec<(String, String, usize, DateTime<Utc>)>,
        stale_monitors: Vec<String>,
    }

    struct FakeStore {
        state: Mutex<FakeStoreState>,
    }

    impl FakeStore {
        fn new(monitors: Vec<(&str, Json)>) -> Arc<FakeStore> {
            let mut state = FakeStoreState::default();
            for (id, doc) in monitors {
                state.monitors.insert(id.to_string(), doc);
            }
            Arc::new(FakeStore {
                state: Mutex::new(state),
            })
        }
    }

    impl BandTrainingStore for FakeStore {
        fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>> {
            let items = self
                .state
                .lock()
                .unwrap()
                .monitors
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Box::pin(async move { Ok(items) })
        }

        fn condition_document<'a>(&'a self, monitor_id: &'a str) -> StoreFuture<'a, Option<Json>> {
            let doc = self.state.lock().unwrap().monitors.get(monitor_id).cloned();
            Box::pin(async move { Ok(doc) })
        }

        fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>> {
            let states = self.state.lock().unwrap().states.clone();
            Box::pin(async move { Ok(states) })
        }

        fn replace_bands<'a>(
            &'a self,
            monitor_id: &'a str,
            version: &'a str,
            rows: &'a [BandRow],
            trained_at: DateTime<Utc>,
        ) -> StoreFuture<'a, bool> {
            let mut state = self.state.lock().unwrap();
            state.replace_calls.push((
                monitor_id.to_string(),
                version.to_string(),
                rows.len(),
                trained_at,
            ));
            if state.stale_monitors.iter().any(|id| id == monitor_id) {
                return Box::pin(async { Ok(false) });
            }
            let Some(doc) = state.monitors.get(monitor_id) else {
                return Box::pin(async { Ok(false) });
            };
            if band_version(doc) != version {
                return Box::pin(async { Ok(false) });
            }
            state.bands.insert(monitor_id.to_string(), rows.to_vec());
            state.states.insert(
                monitor_id.to_string(),
                TrainedState {
                    version: version.to_string(),
                    trained_at: timestamp(trained_at),
                },
            );
            Box::pin(async { Ok(true) })
        }
    }

    type Responder = Box<dyn Fn(&ReadRequest) -> ReadOutcome + Send + Sync>;

    struct FakeClickHouse {
        requests: Mutex<Vec<ReadRequest>>,
        respond: Responder,
    }

    impl FakeClickHouse {
        fn new(respond: impl Fn(&ReadRequest) -> ReadOutcome + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(FakeClickHouse {
                requests: Mutex::new(Vec::new()),
                respond: Box::new(respond),
            })
        }

        fn requests(&self) -> Vec<ReadRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl ClickHouseRunner for FakeClickHouse {
        fn read<'a>(
            &'a self,
            request: &'a ReadRequest,
            _budget: &'a CheckBudget,
        ) -> BoxFuture<'a, ReadOutcome> {
            self.requests.lock().unwrap().push(request.clone());
            let outcome = (self.respond)(request);
            Box::pin(async move { outcome })
        }
    }

    fn ungrouped_anomaly_doc(filter: &str) -> Json {
        Json::parse(&format!(
            r#"{{
                "version": "struct-condition/1",
                "kind": "monitor",
                "queries": [
                    {{
                        "name": "A",
                        "signal": "logs",
                        "filter": "{filter}",
                        "aggregation": "count()",
                        "window": "5m"
                    }}
                ],
                "detect": {{
                    "kind": "anomaly",
                    "on": "A",
                    "direction": "above"
                }}
            }}"#
        ))
        .unwrap()
    }

    fn grouped_anomaly_doc() -> Json {
        Json::parse(
            r#"{
                "version": "struct-condition/1",
                "kind": "monitor",
                "queries": [
                    {
                        "name": "A",
                        "signal": "logs",
                        "filter": "severity = 'ERROR'",
                        "aggregation": "count()",
                        "groupBy": ["service.name"],
                        "window": "5m"
                    }
                ],
                "detect": {
                    "kind": "anomaly",
                    "on": "A",
                    "direction": "above"
                }
            }"#,
        )
        .unwrap()
    }

    fn threshold_doc() -> Json {
        Json::parse(
            r#"{
                "version": "struct-condition/1",
                "kind": "monitor",
                "queries": [
                    {
                        "name": "A",
                        "signal": "logs",
                        "aggregation": "count()",
                        "window": "5m"
                    }
                ],
                "detect": {
                    "kind": "threshold",
                    "on": "A",
                    "operator": ">",
                    "value": 10
                }
            }"#,
        )
        .unwrap()
    }

    fn row(pairs: Vec<(&str, RowValue)>) -> Row {
        Row::new(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn recent_series_rows(end: Timestamp, hours: i64, group: Option<&str>) -> Vec<Row> {
        let mut rows = Vec::new();
        let total_minutes = hours * 60;
        for m in 0..total_minutes {
            let offset = (total_minutes - m) * 60 * MICROS_PER_SECOND;
            let at = Timestamp::from_unix_micros(end.unix_micros() - offset).unwrap();
            let value = 10.0 + ((m % 17) as f64);
            let mut cols = vec![
                ("b", RowValue::DateTime(at)),
                ("value", RowValue::Float(value)),
            ];
            if let Some(svc) = group {
                cols.push(("g0", RowValue::Str(svc.to_string())));
            }
            rows.push(row(cols));
        }
        rows
    }

    /// The members a filter's `IN catalog('deprecated_models')` reads, as a check gets them.
    fn deprecated_models() -> NamedSetMembers {
        Arc::new(|| {
            HashMap::from([(
                "deprecated_models".to_string(),
                vec!["model-old-1".to_string(), "model-old-2".to_string()],
            )])
        })
    }

    fn param_strings(value: &struct_ql::ParamValue, out: &mut Vec<String>) {
        match value {
            struct_ql::ParamValue::Str(text) => out.push(text.clone()),
            struct_ql::ParamValue::Array(items) => {
                items.iter().for_each(|item| param_strings(item, out))
            }
            _ => {}
        }
    }

    /// Whether a read binds the named set's members.
    fn reads_members(request: &ReadRequest) -> bool {
        let mut strings = Vec::new();
        for (_, value) in &request.parameters {
            param_strings(value, &mut strings);
        }
        strings.iter().any(|text| text == "model-old-1")
            && strings.iter().any(|text| text == "model-old-2")
    }

    fn named_set_doc(set: &str, group_by: Option<&str>) -> Json {
        let group = group_by
            .map(|key| format!(r#", "groupBy": ["{key}"]"#))
            .unwrap_or_default();
        Json::parse(&format!(
            r#"{{
                "version": "struct-condition/1",
                "kind": "monitor",
                "queries": [
                    {{
                        "name": "A",
                        "signal": "traces",
                        "filter": "gen_ai.request.model IN catalog('{set}')",
                        "aggregation": "count()",
                        "window": "5m"{group}
                    }}
                ],
                "detect": {{"kind": "anomaly", "on": "A", "direction": "above"}}
            }}"#
        ))
        .unwrap()
    }

    /// Scripted ClickHouse for a named-set monitor: every read of the data must bind the set's
    /// members; the busiest-groups count answers one group, the series 30 hours of points.
    fn named_set_clickhouse(now: Timestamp, group: Option<&'static str>) -> Arc<FakeClickHouse> {
        FakeClickHouse::new(move |request| {
            if request.sql.contains("rollup_") || request.sql.contains("ingested_at_cutovers") {
                return ReadOutcome::Rows(Vec::new());
            }
            assert!(
                reads_members(request),
                "a read of the data without the set's members: {} {:?}",
                request.sql,
                request.parameters
            );
            if !request.sql.contains("toStartOfInterval") {
                return ReadOutcome::Rows(vec![row(vec![
                    ("g0", RowValue::Str("api".into())),
                    ("value", RowValue::Int(100)),
                ])]);
            }
            ReadOutcome::Rows(recent_series_rows(now, 30, group))
        })
    }

    #[tokio::test]
    async fn a_monitor_that_reads_a_named_set_is_trained_with_its_members() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        for group in [None, Some("api")] {
            let doc = named_set_doc("deprecated_models", group.map(|_| "service.name"));
            let store = FakeStore::new(vec![("m1", doc)]);
            let clickhouse = named_set_clickhouse(now, group);
            let trainer = BandTrainer::new(
                store.clone(),
                clickhouse.clone(),
                TextParser::shared(),
                FixedClock::new(now_utc),
                BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
            )
            .with_named_sets(deprecated_models());
            let reports = trainer.run_sweep(&Event::new()).await;
            assert_eq!(reports.len(), 1);
            assert_eq!(
                reports[0].status,
                BandTrainingStatus::Trained,
                "grouped: {}, error: {:?}",
                group.is_some(),
                reports[0].error
            );
            assert!(reports[0].outcome.bands > 0);
            // The grouped monitor counted its groups first; both read the set's members.
            let data_reads = clickhouse
                .requests()
                .iter()
                .filter(|request| !request.sql.contains("rollup_"))
                .count();
            assert!(data_reads > 1);
            assert!(!store.state.lock().unwrap().bands["m1"].is_empty());
        }
    }

    #[tokio::test]
    async fn a_named_set_without_members_or_unknown_is_refused_and_trains_nothing() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        // No members supplied: refused as a check is, before any read of the data.
        // An unknown set: refused even with the known set's members supplied.
        for (set, members) in [
            ("deprecated_models", None),
            ("retired_models", Some(deprecated_models())),
        ] {
            let store = FakeStore::new(vec![("m1", named_set_doc(set, None))]);
            let clickhouse = named_set_clickhouse(now, None);
            let mut trainer = BandTrainer::new(
                store.clone(),
                clickhouse.clone(),
                TextParser::shared(),
                FixedClock::new(now_utc),
                BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
            );
            if let Some(members) = members {
                trainer = trainer.with_named_sets(members);
            }
            let reports = trainer.run_sweep(&Event::new()).await;
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].status, BandTrainingStatus::Failed, "{set}");
            let error = reports[0].error.clone().unwrap_or_default();
            assert!(error.contains(set), "{set}: {error}");
            assert!(
                clickhouse.requests().iter().all(|request| {
                    request.sql.contains("rollup_") || request.sql.contains("ingested_at_cutovers")
                }),
                "{set}: no read of the data"
            );
            assert!(store.state.lock().unwrap().replace_calls.is_empty());
        }
    }

    #[test]
    fn select_due_orders_new_then_edited_then_daily_then_id() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
        let now = timestamp(now_utc);

        let doc_a = ungrouped_anomaly_doc("service.name = 'a'");
        let doc_b = ungrouped_anomaly_doc("service.name = 'b'");
        let doc_c = ungrouped_anomaly_doc("service.name = 'c'");
        let doc_d = ungrouped_anomaly_doc("service.name = 'd'");
        let doc_e = ungrouped_anomaly_doc("service.name = 'e'");
        let doc_fresh = ungrouped_anomaly_doc("service.name = 'fresh'");

        // Find a monitor ID whose stagger hour is 12 UTC for the 23h-old daily case.
        let stagger_id = (0..1000)
            .map(|i| format!("m_daily_stagger_{i}"))
            .find(|id| stagger_hour(id) == 12)
            .unwrap();

        let monitors = vec![
            ("m_threshold".to_string(), threshold_doc()),
            ("m_bad".to_string(), Json::Int(42)),
            ("m_fresh".to_string(), doc_fresh.clone()),
            (stagger_id.clone(), doc_e.clone()),
            ("m_daily_old".to_string(), doc_d.clone()),
            ("m_edited_b".to_string(), doc_b.clone()),
            ("m_edited_a".to_string(), doc_c.clone()),
            ("m_new_b".to_string(), doc_a.clone()),
            ("m_new_a".to_string(), doc_a.clone()),
        ];

        let mut states = HashMap::new();
        states.insert(
            "m_fresh".to_string(),
            TrainedState {
                version: band_version(&doc_fresh),
                trained_at: timestamp(now_utc - chrono::Duration::hours(2)),
            },
        );
        states.insert(
            "m_edited_a".to_string(),
            TrainedState {
                version: "old_version_0000".to_string(),
                trained_at: timestamp(now_utc - chrono::Duration::minutes(5)),
            },
        );
        states.insert(
            "m_edited_b".to_string(),
            TrainedState {
                version: "old_version_1111".to_string(),
                trained_at: timestamp(now_utc - chrono::Duration::minutes(5)),
            },
        );
        states.insert(
            "m_daily_old".to_string(),
            TrainedState {
                version: band_version(&doc_d),
                trained_at: timestamp(now_utc - chrono::Duration::hours(26)),
            },
        );
        states.insert(
            stagger_id.clone(),
            TrainedState {
                version: band_version(&doc_e),
                trained_at: timestamp(
                    now_utc - chrono::Duration::hours(23) - chrono::Duration::minutes(5),
                ),
            },
        );

        let due = select_due(&monitors, &states, now);
        let mut expected_daily = ["m_daily_old".to_string(), stagger_id];
        expected_daily.sort();

        assert_eq!(
            due,
            vec![
                DueMonitor {
                    monitor_id: "m_new_a".to_string(),
                    reason: "new",
                },
                DueMonitor {
                    monitor_id: "m_new_b".to_string(),
                    reason: "new",
                },
                DueMonitor {
                    monitor_id: "m_edited_a".to_string(),
                    reason: "edited",
                },
                DueMonitor {
                    monitor_id: "m_edited_b".to_string(),
                    reason: "edited",
                },
                DueMonitor {
                    monitor_id: expected_daily[0].clone(),
                    reason: "daily",
                },
                DueMonitor {
                    monitor_id: expected_daily[1].clone(),
                    reason: "daily",
                },
            ]
        );
    }

    #[tokio::test]
    async fn ungrouped_monitor_fits_bands_and_replaces_end_to_end() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let doc = ungrouped_anomaly_doc("severity = 'ERROR'");
        let expected_version = band_version(&doc);
        let store = FakeStore::new(vec![("m1", doc)]);

        let clickhouse = FakeClickHouse::new(move |req| {
            // Catalog reads target `telemetry.rollup_*` (from ReadScope::single("telemetry"))
            // and fail -> best-effort fallback to None (raw rows).
            if req.sql.contains("rollup_") {
                assert!(
                    req.sql.contains("telemetry.rollup_"),
                    "expected telemetry.rollup_* in catalog SQL: {}",
                    req.sql
                );
                return ReadOutcome::Failed(ReadError {
                    message: "rollup tables missing".into(),
                    type_name: "DatabaseError".into(),
                });
            }
            // Telemetry views are read in the connection's database with no share setting.
            assert!(
                req.sql.contains("FROM logs"),
                "expected FROM logs in SQL: {}",
                req.sql
            );
            assert!(
                !req.settings.iter().any(|(k, _)| k.contains("SQL_struct_")),
                "single-installation scope must not send share settings: {:?}",
                req.settings
            );
            ReadOutcome::Rows(recent_series_rows(now, 30, None))
        });

        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse.clone(),
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );

        let stop = Event::new();
        let reports = trainer.run_sweep(&stop).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].monitor_id, "m1");
        assert_eq!(reports[0].reason, "new");
        assert_eq!(reports[0].status, BandTrainingStatus::Trained);
        assert_eq!(reports[0].outcome.groups, 1);
        assert!(reports[0].outcome.bands > 0);
        assert!(reports[0].outcome.points >= 30 * 60);
        assert_eq!(reports[0].outcome.dropped_points, 0);
        assert_eq!(reports[0].outcome.dropped_groups, 0);

        // Verify ungrouped monitor did NOT run a count_document query: 1 failed catalog read +
        // only bucketed `toStartOfInterval` anomaly series reads.
        let reqs = clickhouse.requests();
        assert_eq!(reqs.iter().filter(|r| r.sql.contains("rollup_")).count(), 1);
        let non_catalog: Vec<&ReadRequest> =
            reqs.iter().filter(|r| !r.sql.contains("rollup_")).collect();
        assert!(!non_catalog.is_empty());
        assert!(
            non_catalog
                .iter()
                .all(|r| r.sql.contains("toStartOfInterval")),
            "ungrouped monitor should not run a table count query"
        );

        let state = store.state.lock().unwrap();
        assert_eq!(state.replace_calls.len(), 1);
        assert_eq!(state.replace_calls[0].0, "m1");
        assert_eq!(state.replace_calls[0].1, expected_version);
        assert_eq!(state.replace_calls[0].3, now_utc);
        assert!(!state.bands["m1"].is_empty());
        assert_eq!(state.states["m1"].version, expected_version);
    }

    #[tokio::test]
    async fn grouped_monitor_caps_busiest_groups_and_passes_only_groups() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let doc = grouped_anomaly_doc();
        let store = FakeStore::new(vec![("m_grouped", doc)]);

        let clickhouse = FakeClickHouse::new(move |req| {
            // Return empty rollup catalog cleanly.
            if req.sql.contains("rollup_") {
                return ReadOutcome::Rows(Vec::new());
            }
            // Count query has no `toStartOfInterval` (table aggregation).
            if !req.sql.contains("toStartOfInterval") {
                return ReadOutcome::Rows(vec![
                    row(vec![
                        ("g0", RowValue::Str("svc-tiny".into())),
                        ("value", RowValue::Int(10)),
                    ]),
                    row(vec![
                        ("g0", RowValue::Str("svc-busiest".into())),
                        ("value", RowValue::Int(500)),
                    ]),
                    row(vec![
                        ("g0", RowValue::Str("svc-mid".into())),
                        ("value", RowValue::Int(100)),
                    ]),
                    row(vec![
                        ("g0", RowValue::Str("svc-second".into())),
                        ("value", RowValue::Int(300)),
                    ]),
                    row(vec![
                        ("g0", RowValue::Str("svc-small".into())),
                        ("value", RowValue::Int(50)),
                    ]),
                ]);
            }
            // AnomalySeriesRun query must include `only_groups` narrowing for the top 2 groups!
            assert!(
                req.sql.contains("has("),
                "expected only_groups has(...) filter in series SQL: {}",
                req.sql
            );
            let mut rows = recent_series_rows(now, 30, Some("svc-busiest"));
            rows.extend(recent_series_rows(now, 30, Some("svc-second")));
            ReadOutcome::Rows(rows)
        });

        let mut config = BandTrainingConfig::new("telemetry", Duration::from_secs(60));
        config.max_groups = 2;

        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse.clone(),
            TextParser::shared(),
            FixedClock::new(now_utc),
            config,
        );

        let stop = Event::new();
        let reports = trainer.run_sweep(&stop).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, BandTrainingStatus::Trained);
        assert_eq!(reports[0].outcome.groups, 2);
        assert_eq!(reports[0].outcome.dropped_groups, 3);
        assert!(reports[0].outcome.bands > 0);

        let state = store.state.lock().unwrap();
        let trained_groups: std::collections::BTreeSet<String> = state.bands["m_grouped"]
            .iter()
            .map(|r| r.group_key.clone())
            .collect();
        assert_eq!(
            trained_groups,
            std::collections::BTreeSet::from([
                "service.name=svc-busiest".to_string(),
                "service.name=svc-second".to_string(),
            ])
        );
    }

    #[tokio::test]
    async fn empty_series_still_records_training_state() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        // A grouped monitor with no rows produces zero groups and zero fitted bands, yet
        // replace_bands must still record training state so the monitor waits for daily retrain.
        let doc = grouped_anomaly_doc();
        let expected_version = band_version(&doc);
        let store = FakeStore::new(vec![("m_empty", doc)]);

        let clickhouse = FakeClickHouse::new(|_req| ReadOutcome::Rows(Vec::new()));

        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse,
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );

        let stop = Event::new();
        let reports = trainer.run_sweep(&stop).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, BandTrainingStatus::Trained);
        assert_eq!(reports[0].outcome.bands, 0);

        {
            let state = store.state.lock().unwrap();
            assert_eq!(state.replace_calls.len(), 1);
            assert_eq!(state.replace_calls[0].2, 0);
            assert_eq!(state.states["m_empty"].version, expected_version);
        }

        // Second sweep at the same timestamp sees the recorded state and skips retraining.
        let second = trainer.run_sweep(&stop).await;
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn stale_version_reports_stale_without_overwriting() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let doc = ungrouped_anomaly_doc("severity = 'ERROR'");
        let store = FakeStore::new(vec![("m_stale", doc)]);
        store
            .state
            .lock()
            .unwrap()
            .stale_monitors
            .push("m_stale".to_string());

        let clickhouse = FakeClickHouse::new(move |req| {
            if req.sql.contains("rollup_") {
                return ReadOutcome::Rows(Vec::new());
            }
            ReadOutcome::Rows(recent_series_rows(now, 30, None))
        });

        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse,
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );

        let stop = Event::new();
        let reports = trainer.run_sweep(&stop).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, BandTrainingStatus::Stale);

        let state = store.state.lock().unwrap();
        assert!(!state.bands.contains_key("m_stale"));
        assert!(!state.states.contains_key("m_stale"));
    }

    #[tokio::test]
    async fn error_on_one_monitor_does_not_stop_later_monitors() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let doc_fail = ungrouped_anomaly_doc("service.name = 'broken'");
        let doc_ok = ungrouped_anomaly_doc("service.name = 'healthy'");
        let store = FakeStore::new(vec![("m_1_fail", doc_fail), ("m_2_ok", doc_ok)]);

        let clickhouse = FakeClickHouse::new(move |req| {
            if req.sql.contains("rollup_") {
                return ReadOutcome::Rows(Vec::new());
            }
            let is_broken = req
                .parameters
                .iter()
                .any(|(_, v)| matches!(v, struct_ql::ParamValue::Str(s) if s == "broken"));
            if is_broken {
                return ReadOutcome::Failed(ReadError {
                    message: "simulated ClickHouse failure".into(),
                    type_name: "OperationalError".into(),
                });
            }
            ReadOutcome::Rows(recent_series_rows(now, 30, None))
        });

        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse,
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );

        let stop = Event::new();
        let reports = trainer.run_sweep(&stop).await;
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].monitor_id, "m_1_fail");
        assert_eq!(reports[0].status, BandTrainingStatus::Failed);
        assert!(reports[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("simulated ClickHouse failure"));
        assert_eq!(reports[1].monitor_id, "m_2_ok");
        assert_eq!(reports[1].status, BandTrainingStatus::Trained);
        assert!(!store.state.lock().unwrap().bands["m_2_ok"].is_empty());
    }

    #[tokio::test]
    async fn background_loop_runs_immediately_and_stops_cleanly_on_stop_event() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let doc = ungrouped_anomaly_doc("severity = 'ERROR'");
        let store = FakeStore::new(vec![("m_bg", doc)]);
        let done_signal = Arc::new(Event::new());

        let clickhouse = FakeClickHouse::new(move |req| {
            if req.sql.contains("rollup_") {
                return ReadOutcome::Rows(Vec::new());
            }
            ReadOutcome::Rows(recent_series_rows(now, 30, None))
        });

        struct SignalingStore {
            inner: Arc<FakeStore>,
            done: Arc<Event>,
        }

        impl BandTrainingStore for SignalingStore {
            fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>> {
                self.inner.condition_monitors()
            }

            fn condition_document<'a>(
                &'a self,
                monitor_id: &'a str,
            ) -> StoreFuture<'a, Option<Json>> {
                self.inner.condition_document(monitor_id)
            }

            fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>> {
                self.inner.training_states()
            }

            fn replace_bands<'a>(
                &'a self,
                monitor_id: &'a str,
                version: &'a str,
                rows: &'a [BandRow],
                trained_at: DateTime<Utc>,
            ) -> StoreFuture<'a, bool> {
                let fut = self
                    .inner
                    .replace_bands(monitor_id, version, rows, trained_at);
                let done = self.done.clone();
                Box::pin(async move {
                    let result = fut.await;
                    done.set();
                    result
                })
            }
        }

        let trainer = Arc::new(BandTrainer::new(
            Arc::new(SignalingStore {
                inner: store.clone(),
                done: done_signal.clone(),
            }),
            clickhouse,
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(3600)),
        ));

        let stop = Arc::new(Event::new());
        let handle = tokio::spawn({
            let trainer = trainer.clone();
            let stop = stop.clone();
            async move {
                trainer.run(stop).await;
            }
        });

        // First pass runs immediately despite the 1-hour sweep interval. The bound is a minute, far
        // short of the interval, so a busy machine fitting the bands slowly can't fail the test.
        tokio::time::timeout(Duration::from_secs(60), done_signal.wait())
            .await
            .expect("first band-training sweep should run immediately");
        assert!(store.state.lock().unwrap().states.contains_key("m_bg"));

        // Firing stop wakes the loop out of its hour-long sleep and exits cleanly.
        stop.set();
        tokio::time::timeout(Duration::from_secs(60), handle)
            .await
            .expect("band-training loop should exit promptly on stop")
            .expect("band-training task should not panic");
    }

    #[tokio::test]
    async fn stop_event_cancels_in_flight_clickhouse_read_cleanly() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let doc = ungrouped_anomaly_doc("severity = 'ERROR'");
        let store = FakeStore::new(vec![("m_hang", doc)]);
        let read_started = Arc::new(Event::new());

        struct HangingClickHouse {
            started: Arc<Event>,
        }

        impl ClickHouseRunner for HangingClickHouse {
            fn read<'a>(
                &'a self,
                _request: &'a ReadRequest,
                _budget: &'a CheckBudget,
            ) -> BoxFuture<'a, ReadOutcome> {
                let started = self.started.clone();
                Box::pin(async move {
                    started.set();
                    std::future::pending::<ReadOutcome>().await
                })
            }
        }

        let trainer = Arc::new(BandTrainer::new(
            store.clone(),
            Arc::new(HangingClickHouse {
                started: read_started.clone(),
            }),
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        ));

        let stop = Arc::new(Event::new());
        let handle = tokio::spawn({
            let trainer = trainer.clone();
            let stop = stop.clone();
            async move {
                trainer.run(stop).await;
            }
        });

        // The read never ends by itself, so a bound of a minute still shows the stop cancels it; a
        // tighter one fails on a busy machine.
        tokio::time::timeout(Duration::from_secs(60), read_started.wait())
            .await
            .expect("ClickHouse read should start");
        stop.set();
        tokio::time::timeout(Duration::from_secs(60), handle)
            .await
            .expect("in-flight ClickHouse read should cancel promptly on stop")
            .expect("band-training task should not panic");
        assert!(store.state.lock().unwrap().replace_calls.is_empty());
    }

    #[tokio::test]
    async fn store_error_on_list_does_not_panic_or_exit() {
        struct BrokenStore;

        impl BandTrainingStore for BrokenStore {
            fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>> {
                Box::pin(async { Err(BandTrainingStoreError("db down".into())) })
            }

            fn condition_document<'a>(
                &'a self,
                _monitor_id: &'a str,
            ) -> StoreFuture<'a, Option<Json>> {
                Box::pin(async { Err(BandTrainingStoreError("db down".into())) })
            }

            fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>> {
                Box::pin(async { Err(BandTrainingStoreError("db down".into())) })
            }

            fn replace_bands<'a>(
                &'a self,
                _monitor_id: &'a str,
                _version: &'a str,
                _rows: &'a [BandRow],
                _trained_at: DateTime<Utc>,
            ) -> StoreFuture<'a, bool> {
                Box::pin(async { Err(BandTrainingStoreError("db down".into())) })
            }
        }

        let trainer = BandTrainer::new(
            Arc::new(BrokenStore),
            FakeClickHouse::new(|_| ReadOutcome::Rows(Vec::new())),
            TextParser::shared(),
            FixedClock::new(Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap()),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );
        let stop = Event::new();
        assert!(trainer.run_sweep(&stop).await.is_empty());
    }

    #[tokio::test]
    async fn band_trainer_probes_late_arrivals_classifies_cutover_errors_and_cancels_cleanly() {
        let now_utc = Utc.with_ymd_and_hms(2026, 12, 8, 14, 0, 0).unwrap();
        let now = timestamp(now_utc);
        let t = |s: &str| RowValue::DateTime(Timestamp::parse_iso(s).unwrap());
        let refreshes = vec![
            row(vec![
                ("view", RowValue::Str("span_metrics_1m_refresh".into())),
                ("covered_until", t("2026-12-08T14:00:00Z")),
                ("last_success_time", t("2026-12-08T14:00:30Z")),
            ]),
            row(vec![
                ("view", RowValue::Str("span_metrics_1m_sweep".into())),
                ("covered_until", RowValue::Null),
                ("last_success_time", t("2026-12-08T13:05:00Z")),
            ]),
        ];
        let changes = vec![row(vec![
            ("RollupFamily", RowValue::Str("span_metrics".into())),
            (
                "Dimension",
                RowValue::Str("struct.capture.completion".into()),
            ),
            ("Since", t("2026-01-01T00:00:00Z")),
        ])];
        let cutovers = vec![row(vec![
            ("RawTable", RowValue::Str("otel_traces".into())),
            ("Since", t("2026-01-01T00:00:00Z")),
        ])];

        let doc = || {
            Json::parse(
                r#"{
                    "version": "struct-condition/1",
                    "kind": "monitor",
                    "queries": [{"name": "A", "signal": "traces", "filter": "service.name = 'api'", "aggregation": "count()", "window": "5m"}],
                    "detect": {"kind": "anomaly", "on": "A", "direction": "above"}
                }"#,
            )
            .unwrap()
        };

        // 1. Non-empty arrival bounds: BandTrainer probes traces_ingested_at and splits dirty minute.
        let store = FakeStore::new(vec![("m-probe", doc())]);
        let (r, ch, cu) = (refreshes.clone(), changes.clone(), cutovers.clone());
        let clickhouse = FakeClickHouse::new(move |request| {
            if request.sql.contains("rollup_overflow") {
                ReadOutcome::Rows(Vec::new())
            } else if request.sql.contains("rollup_refreshes") {
                ReadOutcome::Rows(r.clone())
            } else if request.sql.contains("rollup_dimension_changes") {
                ReadOutcome::Rows(ch.clone())
            } else if request.sql.contains("ingested_at_cutovers") {
                ReadOutcome::Rows(cu.clone())
            } else if request.sql.contains("traces_ingested_at") {
                ReadOutcome::Rows(vec![row(vec![
                    ("minute", t("2026-12-08T13:50:00Z")),
                    ("latest", t("2026-12-08T14:00:10Z")),
                ])])
            } else {
                ReadOutcome::Rows(recent_series_rows(now, 30, None))
            }
        });
        let trainer = BandTrainer::new(
            store.clone(),
            clickhouse.clone(),
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );
        let reports = trainer.run_sweep(&Event::new()).await;
        assert_eq!(reports[0].status, BandTrainingStatus::Trained);
        let sqls: Vec<String> = clickhouse.requests().into_iter().map(|r| r.sql).collect();
        assert!(sqls
            .iter()
            .any(|s| s.contains("FROM telemetry.ingested_at_cutovers")));
        assert!(sqls.iter().any(|s| s.contains("FROM traces_ingested_at")));
        assert!(sqls
            .iter()
            .any(|s| s.contains("FROM span_metrics_1m") && s.contains("FROM traces")));

        // 2. Missing cutovers (code 60) keeps R1 without probing; ACCESS_DENIED falls back to raw.
        for (code, msg, expect_rollup) in [
            (60, "Code: 60. UNKNOWN_TABLE", true),
            (497, "Code: 497. ACCESS_DENIED", false),
        ] {
            let store = FakeStore::new(vec![("m-cut", doc())]);
            let (r, ch) = (refreshes.clone(), changes.clone());
            let ch_client = FakeClickHouse::new(move |request| {
                if request.sql.contains("rollup_overflow") {
                    ReadOutcome::Rows(Vec::new())
                } else if request.sql.contains("rollup_refreshes") {
                    ReadOutcome::Rows(r.clone())
                } else if request.sql.contains("rollup_dimension_changes") {
                    ReadOutcome::Rows(ch.clone())
                } else if request.sql.contains("ingested_at_cutovers") {
                    ReadOutcome::Failed(ReadError {
                        message: msg.into(),
                        type_name: "DatabaseError".into(),
                    })
                } else {
                    ReadOutcome::Rows(recent_series_rows(now, 30, None))
                }
            });
            let trainer = BandTrainer::new(
                store,
                ch_client.clone(),
                TextParser::shared(),
                FixedClock::new(now_utc),
                BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
            );
            let reports = trainer.run_sweep(&Event::new()).await;
            assert_eq!(
                reports[0].status,
                BandTrainingStatus::Trained,
                "code {code}"
            );
            let sqls: Vec<String> = ch_client.requests().into_iter().map(|r| r.sql).collect();
            assert_eq!(
                sqls.iter().any(|s| s.contains("FROM span_metrics_1m")),
                expect_rollup,
                "code {code}"
            );
        }

        // 3. Cancellation during the late-arrival probe writes no replacement bands.
        let store = FakeStore::new(vec![("m-cancel", doc())]);
        let stop = Arc::new(Event::new());
        let stop_on_probe = Arc::clone(&stop);
        let ch_cancel = FakeClickHouse::new(move |request| {
            if request.sql.contains("rollup_overflow") {
                ReadOutcome::Rows(Vec::new())
            } else if request.sql.contains("rollup_refreshes") {
                ReadOutcome::Rows(refreshes.clone())
            } else if request.sql.contains("rollup_dimension_changes") {
                ReadOutcome::Rows(changes.clone())
            } else if request.sql.contains("ingested_at_cutovers") {
                ReadOutcome::Rows(cutovers.clone())
            } else if request.sql.contains("traces_ingested_at") {
                stop_on_probe.set();
                ReadOutcome::Rows(Vec::new())
            } else {
                ReadOutcome::Rows(recent_series_rows(now, 30, None))
            }
        });
        let trainer = BandTrainer::new(
            store.clone(),
            ch_cancel,
            TextParser::shared(),
            FixedClock::new(now_utc),
            BandTrainingConfig::new("telemetry", Duration::from_secs(60)),
        );
        let _ = trainer.run_sweep(&stop).await;
        assert!(store.state.lock().unwrap().replace_calls.is_empty());
    }
}
