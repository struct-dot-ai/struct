//! The evaluator's health signals.
//!
//! - **Heartbeat**, every 15 s per replica, with `claims_ok`; and the Postgres load (statements
//!   per second and connections checked out, per pool), logged every fourth heartbeat.
//! - **Per installation, once a minute**, read straight from the `monitors` and `monitor_delivery`
//!   rows: late and stale monitors (named in the log), the oldest live check lease, the catch-up
//!   backlog, points waiting for the watermark, and the delivery backlog.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use struct_monitors::words::Words;

use crate::backoff::DependencyBackoff;
use crate::clock::{seconds_between, Clock, Wall};
use crate::config::{EvaluatorConfig, LATE_GRACE_SECONDS, STALE_GRACE_SECONDS};
use crate::installation::Refresh;
use crate::logline::{iso, py_fixed};
use crate::model::{EvaluationHealth, LateMonitor, PolledHold, StaleMonitor};
use crate::parser_memory::ParserMemoryGuard;
use crate::repository::{EvaluatorRepository, HealthRequest, RepoError, RepoResult};
use crate::signals::{postgres_load_parts, LoadMeter, Metric, PostgresLoad, Signals};
use crate::watermark::{TelemetryWatermark, Watermark};

/// The load log line is written every this many heartbeats (once a minute).
const LOAD_LOG_EVERY: u64 = 4;

pub(crate) type ClaimsOk = Arc<dyn Fn() -> bool + Send + Sync>;

pub trait SweepDriver: Send + Sync {
    fn sweep<'a>(&'a self, sweep: Sweep<'a>) -> BoxFuture<'a, RepoResult<()>>;
}

pub struct Sweep<'a> {
    pub mono: f64,
    pub now: Wall,
    pub config: &'a EvaluatorConfig,
    pub signals: &'a Signals,
    watermark: &'a dyn Watermark,
    repository: &'a dyn EvaluatorRepository,
}

/// The heartbeat loop and the once-a-minute sweep.
pub struct Health {
    repository: Arc<dyn EvaluatorRepository>,
    driver: Arc<dyn SweepDriver>,
    claims_ok: ClaimsOk,
    watermark: Arc<dyn Watermark>,
    signals: Signals,
    load: Arc<PostgresLoad>,
    meter: Mutex<LoadMeter>,
    config: Arc<EvaluatorConfig>,
    clock: Arc<dyn Clock>,
    parser_memory: Arc<ParserMemoryGuard>,
    beats: Mutex<u64>,
}

impl Health {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_owner(
        repository: Arc<dyn EvaluatorRepository>,
        driver: Arc<dyn SweepDriver>,
        claims_ok: ClaimsOk,
        watermark: Arc<dyn Watermark>,
        signals: Signals,
        load: Arc<PostgresLoad>,
        config: Arc<EvaluatorConfig>,
        clock: Arc<dyn Clock>,
        parser_memory: Arc<ParserMemoryGuard>,
    ) -> Arc<Self> {
        let meter = LoadMeter::new(load.clone(), clock.monotonic());
        Arc::new(Self {
            repository,
            driver,
            claims_ok,
            watermark,
            signals,
            load,
            meter: Mutex::new(meter),
            config,
            clock,
            parser_memory,
            beats: Mutex::new(0),
        })
    }

    pub async fn heartbeats(self: Arc<Self>) {
        loop {
            self.beat();
            self.clock.sleep(self.config.heartbeat_every_seconds).await;
        }
    }

    pub fn beat(&self) {
        self.signals.heartbeat((self.claims_ok)());
        let rates = match self.meter.lock() {
            Ok(mut meter) => meter.rates(self.clock.monotonic()),
            Err(poisoned) => poisoned.into_inner().rates(self.clock.monotonic()),
        };
        let connections = self.load.connections();
        let mut total = 0.0;
        for (pool, rate) in &rates {
            total += rate.statements;
            let checked_out = connections
                .iter()
                .find(|(name, _)| name == pool)
                .map(|(_, count)| *count)
                .unwrap_or(0);
            self.signals.gauge(
                Metric::PostgresConnections,
                checked_out as f64,
                vec![("pool", pool.clone())],
            );
        }
        self.signals
            .gauge(Metric::PostgresStatementsPerSecond, total, Vec::new());
        let beats = match self.beats.lock() {
            Ok(mut beats) => {
                *beats += 1;
                *beats
            }
            Err(poisoned) => {
                let mut beats = poisoned.into_inner();
                *beats += 1;
                *beats
            }
        };
        if beats % LOAD_LOG_EVERY == 0 {
            let (pools, connections) = postgres_load_parts(&rates, &connections);
            tracing::info!(
                "monitor_evaluator.postgres_load replica={} statements_per_second={} {} connections={}",
                self.config.replica,
                py_fixed(total, 2),
                pools,
                connections
            );
        }
    }

    pub async fn sweeps(self: Arc<Self>) {
        let mut backoff = DependencyBackoff::new();
        loop {
            let delay = match self.sweep().await {
                Ok(()) => {
                    backoff.succeeded();
                    self.config.health_every_seconds
                }
                Err(error) => {
                    let delay = backoff.failed();
                    tracing::warn!(
                        exception.message = %error,
                        "monitor_evaluator.health_sweep_failed retry_in={}s",
                        py_fixed(delay, 1)
                    );
                    delay
                }
            };
            self.clock.sleep(delay).await;
        }
    }

    pub async fn sweep(&self) -> Result<(), RepoError> {
        // Preserve the gauge series during upgrades. The current parser reports zero.
        let cache = struct_ql::parser::prediction_cache();
        for (metric, value) in [
            (Metric::ParserDfaStates, cache.parser_states),
            (Metric::ParserLexerDfaStates, cache.lexer_states),
            (Metric::ParserPredictionContexts, cache.contexts),
            (Metric::ParserDfaRebuilds, cache.resets),
            (Metric::ParserDfaDeferredRebuilds, cache.deferred),
        ] {
            self.signals.gauge(metric, value as f64, Vec::new());
        }
        self.parser_memory.check(cache.contexts).await;
        let mono = self.clock.monotonic();
        let now = self.clock.now();
        self.driver
            .sweep(Sweep {
                mono,
                now,
                config: &self.config,
                signals: &self.signals,
                watermark: self.watermark.as_ref(),
                repository: self.repository.as_ref(),
            })
            .await
    }
}

impl SweepDriver for Refresh {
    fn sweep<'a>(&'a self, sweep: Sweep<'a>) -> BoxFuture<'a, RepoResult<()>> {
        Box::pin(async move {
            let schema = self.current();
            let (_, hold) = sweep.watermark().await;
            if let Some(schema) = schema {
                let polled = self.hold(schema);
                let catch_up_polled = polled.clone();
                sweep
                    .read_health(schema, None, hold, polled, catch_up_polled)
                    .await;
            }
            Ok(())
        })
    }
}

impl Sweep<'_> {
    pub async fn watermark(&self) -> (TelemetryWatermark, f64) {
        let watermark = self.watermark.current().await;
        let hold = seconds_between(watermark.at, self.now).max(0.0);
        (watermark, hold)
    }

    pub async fn read_health(
        &self,
        context_key: &str,
        resumed_at: Option<Wall>,
        hold: f64,
        polled: Option<PolledHold>,
        catch_up_polled: Option<PolledHold>,
    ) {
        let request = HealthRequest {
            context_key: context_key.to_string(),
            hold_seconds: hold,
            resumed_at,
            late_grace_seconds: LATE_GRACE_SECONDS,
            stale_grace_seconds: STALE_GRACE_SECONDS,
            polled,
            catch_up_polled,
        };
        InstallationHealth {
            context_key,
            signals: self.signals,
            words: self.config.words,
        }
        .report(self.repository.evaluation_health(request).await);
    }
}

struct InstallationHealth<'a> {
    context_key: &'a str,
    signals: &'a Signals,
    words: Words,
}

impl InstallationHealth<'_> {
    fn report(&self, read: RepoResult<Option<EvaluationHealth>>) {
        let health = match read {
            Ok(Some(health)) => health,
            // The context's row no longer names this evaluator: another one reports it.
            Ok(None) => return,
            Err(error) => {
                self.report_failed(error);
                return;
            }
        };
        self.gauge(Metric::LateMonitors, health.late.len() as f64);
        let oldest_late = health
            .late
            .iter()
            .map(|late| late.late_seconds)
            .fold(0.0, f64::max);
        self.gauge(Metric::OldestLateSeconds, oldest_late);
        self.gauge(Metric::StaleMonitors, health.stale.len() as f64);
        self.gauge(Metric::OldestLeaseSeconds, health.oldest_lease_seconds);
        self.gauge(Metric::CatchupPoints, health.catch_up_points as f64);
        self.gauge(Metric::CatchupOldestSeconds, health.oldest_catch_up_seconds);
        self.gauge(Metric::DataDelayedMonitors, health.held as f64);
        self.gauge(Metric::DeliveryBacklog, health.deliveries_pending as f64);
        self.gauge(
            Metric::DeliveryOldestPendingSeconds,
            health.oldest_pending_delivery_seconds,
        );
        for late in health.late.iter().take(20) {
            self.report_late(late);
        }
        for stale in health.stale.iter().take(20) {
            self.report_stale(stale);
        }
    }

    fn gauge(&self, metric: Metric, value: f64) {
        self.signals.gauge(
            metric,
            value,
            vec![("evaluation_context", self.context_key.to_string())],
        );
    }

    fn report_failed(&self, error: RepoError) {
        tracing::warn!(
            exception.message = %error,
            "monitor_evaluator.health_read_failed{}",
            self.words.field(self.context_key)
        );
    }

    fn report_late(&self, late: &LateMonitor) {
        tracing::warn!(
            "monitor_evaluator.monitor_late{} monitor_id={} due_at={} late_seconds={}",
            self.words.field(self.context_key),
            late.monitor_id,
            iso(late.due_at),
            py_fixed(late.late_seconds, 0)
        );
    }

    fn report_stale(&self, stale: &StaleMonitor) {
        tracing::warn!(
            "monitor_evaluator.monitor_stale{} monitor_id={} since={} stale_seconds={}",
            self.words.field(self.context_key),
            stale.monitor_id,
            iso(stale.since),
            py_fixed(stale.stale_seconds, 0)
        );
    }
}
