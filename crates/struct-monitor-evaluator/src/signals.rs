//! Evaluator metrics and PostgreSQL load counters.
//!
//! Metrics retain the Python evaluator's names and labels. The extra `engine=rust`
//! label lets alert rules distinguish the two evaluators. Emission is best effort
//! so telemetry failures never stop a loop.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use struct_monitors::words::Words;

use crate::lag::ConsumerLagReading;
use crate::logline::{py_dict, py_fixed, truncate};

/// The label every metric carries on this evaluator.
pub const ENGINE: (&str, &str) = ("engine", "rust");
/// `source` on the per-replica gauges.
pub const SOURCE: &str = "evaluator";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MetricKind {
    /// An OpenTelemetry counter: Application Insights `customMetrics` rows with `valueSum`.
    Counter,
    /// A histogram, which the Python process also uses for its gauges (Azure takes the max).
    Histogram,
}

/// Every metric the Python evaluator process emits itself, by its exact name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Metric {
    DataDelayedTotal,
    ConsumerLagReadsTotal,
    HeartbeatTotal,
    LeaseExpiredTotal,
    WritebackRefusedTotal,
    SkippedPointsTotal,
    AbandonedChecksTotal,
    AbandonedStreakTotal,
    LeaseCapExceededTotal,
    /// A committed delivery claim returned more rows than the free places it asked for (a
    /// tripwire: the claim's pick runs only once, so it should never count).
    DeliveryClaimOverLimitTotal,
    /// Rust only, from `struct-monitors`: a committed transition owed a message and got no delivery
    /// row (a tripwire; the row commits in the transition's own transaction).
    DeliveryOwedMissingTotal,
    ChecksTotal,
    DeliveryUncertainTotal,
    DeliveryAttemptsTotal,
    LateMonitors,
    OldestLateSeconds,
    StaleMonitors,
    OldestLeaseSeconds,
    CatchupPoints,
    CatchupOldestSeconds,
    DataDelayedMonitors,
    DeliveryBacklog,
    DeliveryOldestPendingSeconds,
    DrainAgeSeconds,
    ClaimRoundSeconds,
    PostgresStatementsPerSecond,
    PostgresConnections,
    ConsumerLagSeconds,
    /// The check's own (the state machine's, `MetricsClient` in Python), through `join::CheckSignals`.
    FiringsTotal,
    EvaluationsTotal,
    EvaluationRetriesTotal,
    EvaluationDurationMs,
    /// Legacy parser counters. The current parser has no persistent prediction state.
    ParserDfaStates,
    ParserLexerDfaStates,
    ParserPredictionContexts,
    ParserDfaRebuilds,
    ParserDfaDeferredRebuilds,
}

impl Metric {
    pub const ALL: [Metric; 37] = [
        Metric::DataDelayedTotal,
        Metric::ConsumerLagReadsTotal,
        Metric::HeartbeatTotal,
        Metric::LeaseExpiredTotal,
        Metric::WritebackRefusedTotal,
        Metric::SkippedPointsTotal,
        Metric::AbandonedChecksTotal,
        Metric::AbandonedStreakTotal,
        Metric::LeaseCapExceededTotal,
        Metric::DeliveryClaimOverLimitTotal,
        Metric::DeliveryOwedMissingTotal,
        Metric::ChecksTotal,
        Metric::DeliveryUncertainTotal,
        Metric::DeliveryAttemptsTotal,
        Metric::LateMonitors,
        Metric::OldestLateSeconds,
        Metric::StaleMonitors,
        Metric::OldestLeaseSeconds,
        Metric::CatchupPoints,
        Metric::CatchupOldestSeconds,
        Metric::DataDelayedMonitors,
        Metric::DeliveryBacklog,
        Metric::DeliveryOldestPendingSeconds,
        Metric::DrainAgeSeconds,
        Metric::ClaimRoundSeconds,
        Metric::PostgresStatementsPerSecond,
        Metric::PostgresConnections,
        Metric::ConsumerLagSeconds,
        Metric::FiringsTotal,
        Metric::EvaluationsTotal,
        Metric::EvaluationRetriesTotal,
        Metric::EvaluationDurationMs,
        Metric::ParserDfaStates,
        Metric::ParserLexerDfaStates,
        Metric::ParserPredictionContexts,
        Metric::ParserDfaRebuilds,
        Metric::ParserDfaDeferredRebuilds,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::DataDelayedTotal => "monitor_evaluator_data_delayed_total",
            Self::ConsumerLagReadsTotal => "monitor_evaluator_consumer_lag_reads_total",
            Self::HeartbeatTotal => "monitor_evaluator_heartbeat_total",
            Self::LeaseExpiredTotal => "monitor_evaluator_lease_expired_total",
            Self::WritebackRefusedTotal => "monitor_evaluator_writeback_refused_total",
            Self::SkippedPointsTotal => "monitor_evaluator_skipped_points_total",
            Self::AbandonedChecksTotal => "monitor_evaluator_abandoned_checks_total",
            Self::AbandonedStreakTotal => "monitor_evaluator_abandoned_streak_total",
            Self::LeaseCapExceededTotal => "monitor_evaluator_lease_cap_exceeded_total",
            Self::DeliveryClaimOverLimitTotal => {
                "monitor_evaluator_delivery_claim_over_limit_total"
            }
            Self::DeliveryOwedMissingTotal => "monitor_evaluator_delivery_owed_missing_total",
            Self::ChecksTotal => "monitor_evaluator_checks_total",
            Self::DeliveryUncertainTotal => "monitor_delivery_uncertain_total",
            Self::DeliveryAttemptsTotal => "monitor_delivery_attempts_total",
            Self::LateMonitors => "monitor_evaluator_late_monitors",
            Self::OldestLateSeconds => "monitor_evaluator_oldest_late_seconds",
            Self::StaleMonitors => "monitor_evaluator_stale_monitors",
            Self::OldestLeaseSeconds => "monitor_evaluator_oldest_lease_seconds",
            Self::CatchupPoints => "monitor_evaluator_catchup_points",
            Self::CatchupOldestSeconds => "monitor_evaluator_catchup_oldest_seconds",
            Self::DataDelayedMonitors => "monitor_evaluator_data_delayed_monitors",
            Self::DeliveryBacklog => "monitor_delivery_backlog",
            Self::DeliveryOldestPendingSeconds => "monitor_delivery_oldest_pending_seconds",
            Self::DrainAgeSeconds => "monitor_evaluator_drain_age_seconds",
            Self::ClaimRoundSeconds => "monitor_evaluator_claim_round_seconds",
            Self::PostgresStatementsPerSecond => "monitor_evaluator_postgres_statements_per_second",
            Self::PostgresConnections => "monitor_evaluator_postgres_connections",
            Self::ConsumerLagSeconds => "monitor_evaluator_consumer_lag_seconds",
            Self::FiringsTotal => "monitor_firings_total",
            Self::EvaluationsTotal => "monitor_evaluations_total",
            Self::EvaluationRetriesTotal => "monitor_evaluation_retries_total",
            Self::EvaluationDurationMs => "monitor_evaluation_duration_ms",
            Self::ParserDfaStates => "monitor_evaluator_parser_dfa_states",
            Self::ParserLexerDfaStates => "monitor_evaluator_parser_lexer_dfa_states",
            Self::ParserPredictionContexts => "monitor_evaluator_parser_prediction_contexts",
            Self::ParserDfaRebuilds => "monitor_evaluator_parser_dfa_rebuilds",
            Self::ParserDfaDeferredRebuilds => "monitor_evaluator_parser_dfa_deferred_rebuilds",
        }
    }

    /// The metric with this name, as the check names its metrics.
    pub fn from_name(name: &str) -> Option<Metric> {
        Metric::ALL.into_iter().find(|metric| metric.name() == name)
    }

    pub fn kind(self) -> MetricKind {
        if self.name().ends_with("_total") {
            MetricKind::Counter
        } else {
            MetricKind::Histogram
        }
    }
}

/// Labels as the Python attribute dicts: string to string.
pub type Labels = Vec<(&'static str, String)>;

/// A metrics sink can forward values to OpenTelemetry or record them in tests.
pub trait MetricsSink: Send + Sync {
    fn add(&self, metric: Metric, value: f64, labels: &Labels);
    fn record(&self, metric: Metric, value: f64, labels: &Labels);
}

/// Counters and gauges, with this replica's name on the ones that are per replica
/// (`EvaluatorSignals`). `None` records nothing, as the Python metrics client outside production.
#[derive(Clone)]
pub struct Signals {
    sink: Option<Arc<dyn MetricsSink>>,
    pub replica: String,
    words: Words,
}

impl Signals {
    pub fn new(sink: Option<Arc<dyn MetricsSink>>, replica: impl Into<String>) -> Self {
        Self {
            sink,
            replica: replica.into(),
            words: Words::default(),
        }
    }

    /// These signals, whose lines name the share of the tables as `words` say.
    pub fn with_words(mut self, words: Words) -> Self {
        self.words = words;
        self
    }

    /// How the lines logged with these signals name the share of the tables: none by default.
    pub fn words(&self) -> Words {
        self.words
    }

    /// Records nothing.
    pub fn silent(replica: impl Into<String>) -> Self {
        Self::new(None, replica)
    }

    fn with_engine(labels: Labels) -> Labels {
        let mut labels = labels;
        labels.push((ENGINE.0, ENGINE.1.to_string()));
        labels
    }

    /// A counter; nothing for a value at or below zero.
    pub fn count(&self, metric: Metric, labels: Labels, value: f64) {
        if value <= 0.0 {
            return;
        }
        if let Some(sink) = &self.sink {
            sink.add(metric, value, &Self::with_engine(labels));
        }
    }

    /// `MetricsClient.record_histogram`: a histogram sample with the caller's labels only, as the check's
    /// `monitor_evaluation_duration_ms` is recorded (`evaluation_context`, `template_id`, `result`).
    pub fn histogram(&self, metric: Metric, value: f64, labels: Labels) {
        if let Some(sink) = &self.sink {
            sink.record(metric, value, &Self::with_engine(labels));
        }
    }

    /// A gauge as the metrics client records one: a histogram sample, with `replica` and
    /// `source=evaluator`.
    pub fn gauge(&self, metric: Metric, value: f64, labels: Labels) {
        if let Some(sink) = &self.sink {
            let mut all: Labels = vec![
                ("replica", self.replica.clone()),
                ("source", SOURCE.to_string()),
            ];
            all.extend(labels);
            sink.record(metric, value, &Self::with_engine(all));
        }
    }

    pub fn heartbeat(&self, claims_ok: bool) {
        self.count(
            Metric::HeartbeatTotal,
            vec![
                ("replica", self.replica.clone()),
                (
                    "claims_ok",
                    if claims_ok { "true" } else { "false" }.to_string(),
                ),
            ],
            1.0,
        );
    }
}

/// The consumer-lag log line is written at most this often.
pub const LAG_LOG_EVERY_SECONDS: f64 = 60.0;

/// What each read of the consumer lag reports (`ConsumerLagSignals`): the read's outcome, each
/// group's lag, and at most once a minute a log line: `monitor_evaluator.consumer_lag` while reads
/// work, `monitor_evaluator.consumer_lag_unreadable` with the count of failed reads while they
/// don't. Never raises.
pub struct ConsumerLagSignals {
    signals: Signals,
    monotonic: Box<dyn Fn() -> f64 + Send + Sync>,
    state: Mutex<LagLogState>,
}

#[derive(Default)]
struct LagLogState {
    logged_at: Option<f64>,
    failing_since: Option<f64>,
    failed: u64,
    last_error: Option<String>,
}

impl ConsumerLagSignals {
    pub fn new(signals: Signals, monotonic: Box<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            signals,
            monotonic,
            state: Mutex::new(LagLogState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LagLogState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// One read's report: `(reading, None)` after one that worked, `(None, why)` after one that failed.
    pub fn report(&self, reading: Option<&ConsumerLagReading>, error: Option<&str>) {
        let outcome = if reading.is_some() { "ok" } else { "failed" };
        self.signals.count(
            Metric::ConsumerLagReadsTotal,
            vec![
                ("replica", self.signals.replica.clone()),
                ("outcome", outcome.to_string()),
            ],
            1.0,
        );
        let Some(reading) = reading else {
            self.failure(error);
            return;
        };
        {
            let mut state = self.state();
            state.failing_since = None;
            state.failed = 0;
        }
        for group in &reading.groups {
            self.signals.gauge(
                Metric::ConsumerLagSeconds,
                group.lag_seconds,
                vec![("group", group.group.clone())],
            );
        }
        let now = (self.monotonic)();
        let due = {
            let mut state = self.state();
            let due = state
                .logged_at
                .map(|at| now - at >= LAG_LOG_EVERY_SECONDS)
                .unwrap_or(true);
            if due {
                state.logged_at = Some(now);
            }
            due
        };
        if due {
            if let Some(worst) = reading.worst() {
                tracing::info!(
                    "monitor_evaluator.consumer_lag replica={} lag_seconds={} worst_group={} records_behind={} \
                     partitions_behind={} records_read={}",
                    self.signals.replica,
                    py_fixed(reading.lag_seconds, 1),
                    worst.group,
                    worst.records_behind,
                    worst.partitions_behind,
                    reading.records_read
                );
            }
        }
    }

    /// Count a failed read; at most once a minute, say how many. The first failure is the
    /// watermark's `telemetry_watermark.lag_unreadable` line.
    fn failure(&self, error: Option<&str>) {
        let now = (self.monotonic)();
        let mut state = self.state();
        state.failed += 1;
        state.last_error = error.map(str::to_string);
        match state.failing_since {
            None => state.failing_since = Some(now),
            Some(since) if now - since >= LAG_LOG_EVERY_SECONDS => {
                tracing::warn!(
                    "monitor_evaluator.consumer_lag_unreadable replica={} failed_reads={} seconds={} last_error={}",
                    self.signals.replica,
                    state.failed,
                    py_fixed(now - since, 0),
                    truncate(state.last_error.as_deref().unwrap_or("None"), 400)
                );
                state.failing_since = Some(now);
                state.failed = 0;
            }
            Some(_) => {}
        }
    }
}

/// One pool's traffic.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PoolLoad {
    pub statements: u64,
    pub transactions: u64,
    pub checkouts: u64,
}

type ConnectionsProbe = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// What this process sends to Postgres, per pool (`PostgresLoad`): `statements`, the
/// `transactions` they end, and the pool `checkouts`. The Python process counts them with
/// SQLAlchemy's events; here the control repository (`postgres::exec::Meter`) and the check's store
/// (`PgStore::with_meter`, the `work` pool) count them at the same boundaries. [`Self::connections`]
/// is the one reading of each pool's checked-out connections that a heartbeat gives both the gauge
/// and the `monitor_evaluator.postgres_load` line.
#[derive(Default)]
pub struct PostgresLoad {
    pools: Mutex<BTreeMap<String, PoolLoad>>,
    /// In the order the pools were watched, as the Python process lists them.
    probes: Mutex<Vec<(String, ConnectionsProbe)>>,
}

impl PostgresLoad {
    pub fn new() -> Self {
        Self::default()
    }

    fn pools(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PoolLoad>> {
        match self.pools.lock() {
            Ok(pools) => pools,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Count `pool`'s traffic, and read its checked-out connections with `connections`.
    pub fn watch(&self, pool: &str, connections: ConnectionsProbe) {
        self.pools().entry(pool.to_string()).or_default();
        let mut probes = match self.probes.lock() {
            Ok(probes) => probes,
            Err(poisoned) => poisoned.into_inner(),
        };
        probes.retain(|(name, _)| name != pool);
        probes.push((pool.to_string(), connections));
    }

    pub fn statement(&self, pool: &str) {
        self.pools().entry(pool.to_string()).or_default().statements += 1;
    }

    pub fn transaction(&self, pool: &str) {
        self.pools()
            .entry(pool.to_string())
            .or_default()
            .transactions += 1;
    }

    pub fn checkout(&self, pool: &str) {
        self.pools().entry(pool.to_string()).or_default().checkouts += 1;
    }

    pub fn totals(&self) -> BTreeMap<String, PoolLoad> {
        self.pools().clone()
    }

    /// Connections checked out of each pool right now; a pool that can't say is left out.
    pub fn connections(&self) -> Vec<(String, u64)> {
        let probes = match self.probes.lock() {
            Ok(probes) => probes,
            Err(poisoned) => poisoned.into_inner(),
        };
        probes
            .iter()
            .filter_map(|(pool, probe)| probe().map(|count| (pool.clone(), count)))
            .collect()
    }
}

/// Per-second rates of one pool between two readings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PoolRates {
    pub statements: f64,
    pub transactions: f64,
    pub checkouts: f64,
}

/// Turns [`PostgresLoad`] totals into per-second rates between two readings (`LoadMeter`).
pub struct LoadMeter {
    load: Arc<PostgresLoad>,
    last: (f64, BTreeMap<String, PoolLoad>),
}

impl LoadMeter {
    pub fn new(load: Arc<PostgresLoad>, now: f64) -> Self {
        let totals = load.totals();
        Self {
            load,
            last: (now, totals),
        }
    }

    pub fn rates(&mut self, now: f64) -> BTreeMap<String, PoolRates> {
        let totals = self.load.totals();
        let (then, before) = std::mem::replace(&mut self.last, (now, totals.clone()));
        let elapsed = (now - then).max(1e-9);
        totals
            .iter()
            .map(|(pool, load)| {
                let prior = before.get(pool).copied().unwrap_or_default();
                (
                    pool.clone(),
                    PoolRates {
                        statements: load.statements.saturating_sub(prior.statements) as f64
                            / elapsed,
                        transactions: load.transactions.saturating_sub(prior.transactions) as f64
                            / elapsed,
                        checkouts: load.checkouts.saturating_sub(prior.checkouts) as f64 / elapsed,
                    },
                )
            })
            .collect()
    }
}

/// The `monitor_evaluator.postgres_load` line's pools and connections parts.
pub fn postgres_load_parts(
    rates: &BTreeMap<String, PoolRates>,
    connections: &[(String, u64)],
) -> (String, String) {
    let pools: Vec<String> = rates
        .iter()
        .map(|(pool, rate)| {
            format!(
                "{pool}=[statements {}/s, transactions {}/s, checkouts {}/s]",
                py_fixed(rate.statements, 2),
                py_fixed(rate.transactions, 2),
                py_fixed(rate.checkouts, 2)
            )
        })
        .collect();
    let connections: Vec<(String, String)> = connections
        .iter()
        .map(|(pool, count)| (pool.clone(), count.to_string()))
        .collect();
    (pools.join(" "), py_dict(&connections))
}

/// What a recording sink kept: each metric's name, value and labels.
pub type Recorded = Vec<(String, f64, BTreeMap<String, String>)>;

/// A sink that keeps what it was given (the Python tests' `Counter`).
#[derive(Default)]
pub struct RecordingMetrics {
    pub counts: Mutex<Recorded>,
    pub gauges: Mutex<Recorded>,
}

impl RecordingMetrics {
    fn labels(labels: &Labels) -> BTreeMap<String, String> {
        labels
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    /// The sum of a counter's values whose labels include every `(key, value)` given.
    pub fn total(&self, name: &str, labels: &[(&str, &str)]) -> f64 {
        let counts = match self.counts.lock() {
            Ok(counts) => counts,
            Err(poisoned) => poisoned.into_inner(),
        };
        counts
            .iter()
            .filter(|(metric, _, attributes)| {
                metric == name
                    && labels.iter().all(|(key, value)| {
                        attributes.get(*key).map(String::as_str) == Some(*value)
                    })
            })
            .map(|(_, value, _)| value)
            .sum()
    }

    pub fn gauges(&self) -> Recorded {
        match self.gauges.lock() {
            Ok(gauges) => gauges.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn counts(&self) -> Recorded {
        match self.counts.lock() {
            Ok(counts) => counts.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl MetricsSink for RecordingMetrics {
    fn add(&self, metric: Metric, value: f64, labels: &Labels) {
        let entry = (metric.name().to_string(), value, Self::labels(labels));
        match self.counts.lock() {
            Ok(mut counts) => counts.push(entry),
            Err(poisoned) => poisoned.into_inner().push(entry),
        }
    }

    fn record(&self, metric: Metric, value: f64, labels: &Labels) {
        let entry = (metric.name().to_string(), value, Self::labels(labels));
        match self.gauges.lock() {
            Ok(mut gauges) => gauges.push(entry),
            Err(poisoned) => poisoned.into_inner().push(entry),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lag::GroupLag;

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn the_names_are_the_python_processs_and_each_is_a_counter_or_a_histogram() {
        assert_eq!(
            Metric::HeartbeatTotal.name(),
            "monitor_evaluator_heartbeat_total"
        );
        assert_eq!(
            Metric::DeliveryOldestPendingSeconds.name(),
            "monitor_delivery_oldest_pending_seconds"
        );
        let counters = Metric::ALL
            .iter()
            .filter(|metric| metric.kind() == MetricKind::Counter)
            .count();
        assert_eq!((counters, Metric::ALL.len() - counters), (17, 20));
        let names: std::collections::BTreeSet<&str> =
            Metric::ALL.iter().map(|metric| metric.name()).collect();
        assert_eq!(names.len(), Metric::ALL.len());
    }

    #[test]
    fn gauges_carry_the_replica_and_source_and_every_metric_the_engine() {
        let sink = Arc::new(RecordingMetrics::default());
        let signals = Signals::new(Some(sink.clone()), "eval-a");
        signals.gauge(
            Metric::LateMonitors,
            2.0,
            vec![("evaluation_context", "t_demo123".to_string())],
        );
        signals.heartbeat(false);
        signals.count(
            Metric::SkippedPointsTotal,
            vec![("evaluation_context", "t".to_string())],
            0.0,
        ); // nothing
        assert_eq!(
            sink.gauges(),
            vec![(
                "monitor_evaluator_late_monitors".to_string(),
                2.0,
                labels(&[
                    ("replica", "eval-a"),
                    ("source", "evaluator"),
                    ("evaluation_context", "t_demo123"),
                    ("engine", "rust")
                ])
            )]
        );
        assert_eq!(
            sink.counts(),
            vec![(
                "monitor_evaluator_heartbeat_total".to_string(),
                1.0,
                labels(&[
                    ("replica", "eval-a"),
                    ("claims_ok", "false"),
                    ("engine", "rust")
                ])
            )]
        );
        Signals::silent("eval-a").heartbeat(true); // records nothing, raises nothing
    }

    /// `test_each_read_counts_its_outcome_records_every_groups_lag_and_logs_once_a_minute` (metrics part).
    #[test]
    fn each_read_counts_its_outcome_and_records_every_groups_lag_but_a_failure_none() {
        let sink = Arc::new(RecordingMetrics::default());
        let clock = Arc::new(Mutex::new(100.0_f64));
        let reader_clock = clock.clone();
        let report = ConsumerLagSignals::new(
            Signals::new(Some(sink.clone()), "eval-a"),
            Box::new(move || *reader_clock.lock().unwrap()),
        );
        let reading = ConsumerLagReading {
            lag_seconds: 570.0,
            groups: vec![
                GroupLag {
                    group: "struct-collector-traces-proto".into(),
                    lag_seconds: 570.0,
                    records_behind: 42,
                    partitions_behind: 3,
                },
                GroupLag {
                    group: "struct-collector-logs-json".into(),
                    lag_seconds: 0.0,
                    records_behind: 0,
                    partitions_behind: 0,
                },
            ],
            records_read: 3,
        };
        report.report(Some(&reading), None);
        *clock.lock().unwrap() += 30.0;
        report.report(Some(&reading), None);
        report.report(None, Some("KafkaConnectionError: Unable to bootstrap"));
        let outcomes: Vec<String> = sink
            .counts()
            .into_iter()
            .map(|(_, _, labels)| labels["outcome"].clone())
            .collect();
        assert_eq!(outcomes, vec!["ok", "ok", "failed"]);
        assert!(sink
            .counts()
            .iter()
            .all(|(_, _, labels)| labels["replica"] == "eval-a"));
        let gauges: Vec<(f64, String)> = sink
            .gauges()
            .into_iter()
            .map(|(_, value, labels)| (value, labels["group"].clone()))
            .collect();
        assert_eq!(gauges.len(), 4); // a failed read records no lag: rule N, not a zero
        assert_eq!(
            gauges[0],
            (570.0, "struct-collector-traces-proto".to_string())
        );
    }

    #[test]
    fn the_load_meter_turns_totals_into_rates_and_the_line_reads_as_pythons() {
        let load = Arc::new(PostgresLoad::new());
        load.watch("work", Box::new(|| Some(3)));
        load.watch("control", Box::new(|| Some(1)));
        let mut meter = LoadMeter::new(load.clone(), 0.0);
        for _ in 0..30 {
            load.statement("control");
        }
        load.transaction("control");
        load.checkout("work");
        let rates = meter.rates(15.0);
        assert_eq!(rates["control"].statements, 2.0);
        let (pools, connections) = postgres_load_parts(&rates, &load.connections());
        assert_eq!(
            pools,
            "control=[statements 2.00/s, transactions 0.07/s, checkouts 0.00/s] \
             work=[statements 0.00/s, transactions 0.00/s, checkouts 0.07/s]"
        );
        assert_eq!(connections, "{'work': 3, 'control': 1}");
    }
}
