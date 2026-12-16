//! Timing, capacity and lease settings for the monitor evaluator.

use crate::watermark::ASSUMED_LAG_SECONDS;

/// A lease is 60 s unless renewed (every 20 s by the evaluator).
pub const LEASE_SECONDS: i64 = 60;
/// At most 10 live check leases per context across the fleet.
pub const CONTEXT_CHECK_CAP: i64 = 10;
/// A claim (and a renewal) waits at most this long for the context's claim lock.
pub const CLAIM_LOCK_TIMEOUT_MS: i64 = 2_000;
/// Late = due more than 2 minutes ago with no live lease; stale = last completed check
/// older than its cadence plus 2 minutes.
pub const LATE_GRACE_SECONDS: i64 = 120;
pub const STALE_GRACE_SECONDS: i64 = 120;
/// Missed points are caught up for 24 hours; older ones are skipped and counted.
pub const CATCH_UP_HORIZON_SECONDS: i64 = 24 * 3600;
/// How many held-back points one claim reports, for the "data delayed" signal.
pub const HELD_POINTS_REPORTED: i64 = 50;
/// The longest a due point waits for the hosted cloud metric poll: the poll's 3-hour
/// catch-up, its settle time, the 8 minutes a read's points can take to be written, a 2-minute
/// reading and a minute's margin.
pub const POLL_HOLD_BOUND_SECONDS: f64 = (3 * 3600 + 1200) as f64;
/// Connections in the reserved control pool; the default of
/// `MONITOR_EVALUATOR_CONTROL_POOL_SIZE`.
pub const CONTROL_POOL_SIZE: u32 = 3;
/// A switch row older than this in `old` is no longer delivered for: the 24-hour retry window
/// plus an hour.
pub const OLD_DELIVERED_FOR_SECONDS: i64 = 25 * 3600;

/// `public.monitor_pipeline.state` values, including the legacy evaluator state
/// and the separate state for the Rust evaluator.
pub const PIPELINE_OLD: &str = "old";
pub const PIPELINE_DRAINING: &str = "draining";
pub const PIPELINE_EVALUATOR: &str = "evaluator";
pub const PIPELINE_EVALUATOR_RUST: &str = "evaluator_rust";
/// The Python evaluator's leased six-hourly cleanup job row in `public.monitor_evaluator_jobs`.
pub const JOB_CLEANUP_STALE_FIRINGS: &str = "cleanup_stale_firings";

/// The cleanup job row of the evaluator of `pipeline` (one per evaluator, seeded by the pipeline-state
/// migration): the Python evaluator keeps `cleanup_stale_firings`; any other is
/// `cleanup_stale_firings_<pipeline>`, so this one's is `cleanup_stale_firings_evaluator_rust`.
pub fn cleanup_job_name(pipeline: &str) -> String {
    if pipeline == PIPELINE_EVALUATOR {
        JOB_CLEANUP_STALE_FIRINGS.to_string()
    } else {
        format!("{JOB_CLEANUP_STALE_FIRINGS}_{pipeline}")
    }
}

/// Every timing and capacity the evaluator uses.
#[derive(Clone, Debug, PartialEq)]
pub struct EvaluatorConfig {
    /// The name written to `lease_owner`.
    pub replica: String,
    /// The `monitor_pipeline` state this evaluator owns (`evaluator_rust`; the Python one is
    /// `evaluator`). Every claim, fence and delivery claim compares the row with it.
    pub pipeline: String,
    /// Checks at once per replica (the 10-per-context cap is the claim's).
    pub check_places: usize,
    pub context_cap: i64,
    /// Write phases at once (each holds the write guard and a state transaction).
    pub write_back_limit: usize,
    /// Delivery rows being sent at once (receivers one after another within a row).
    pub delivery_places: usize,
    /// Lease length, renewal interval, the check's overall cap from the claim, and the
    /// write-back's budget (including retries while the write guard is busy).
    pub lease_seconds: i64,
    pub renew_after_seconds: f64,
    /// A renewal never waits for its context's claim lock; when a claim holds it or is
    /// queued for it, the renewal loop comes back this soon instead of after its usual interval.
    pub renew_busy_retry_seconds: f64,
    pub check_cap_seconds: f64,
    pub write_back_budget_seconds: f64,
    /// How long a check whose query ClickHouse refuses for capacity waits in its place.
    pub held_query_budget_seconds: f64,
    /// The roster's refresh, and the longest a context waits between claim
    /// rounds when nothing in it is due.
    pub roster_refresh_seconds: f64,
    pub max_round_gap_seconds: f64,
    /// Two replicas waking for the same due time spread their claims over this much.
    pub wake_jitter_seconds: f64,
    /// A context that is due but whose claim took nothing is tried again after this long.
    pub busy_context_retry_seconds: f64,
    /// The delivery loop's backstop poll; the fast path covers normal sends.
    pub delivery_backstop_seconds: f64,
    /// Missed points are caught up for this long.
    pub catch_up_horizon_seconds: i64,
    /// The health signals, and the heartbeat (also the Postgres-load interval).
    pub health_every_seconds: f64,
    pub heartbeat_every_seconds: f64,
    /// How often the leased cleanup job runs, how often a replica asks for it, and
    /// delivery-row retention.
    pub cleanup_every_seconds: i64,
    pub cleanup_poll_seconds: f64,
    pub delivery_retention_seconds: i64,
    /// Agent wakes after a check, all within this budget; and each triage start. On this
    /// evaluator both belong to the API server's send route and the check; kept for the check.
    pub wake_budget_seconds: f64,
    pub triage_start_timeout_seconds: f64,
    /// How long a retiring replica lets running checks and deliveries
    /// finish before it cancels them and releases their leases (`WORKER_GRACEFUL_SHUTDOWN_SECONDS`).
    pub drain_seconds: f64,
    /// The floor of every lag reading and the lag assumed when it can't be read.
    pub assumed_lag_seconds: f64,
    /// The heartbeat the staff switch reads: each claim round records one, at most this often
    /// unless `claims_ok` changes.
    pub switch_heartbeat_every_seconds: f64,
    /// Rust only: past this many shared prediction contexts the process restarts itself
    /// (`MONITOR_EVALUATOR_PARSER_CONTEXTS_LIMIT`, [`crate::parser_memory`]).
    pub parser_contexts_limit: usize,
    /// The cleanup job's row in `monitor_evaluator_jobs`: [`cleanup_job_name`] of the pipeline, unless
    /// set otherwise (one installation's evaluator takes the one row its schema has).
    pub cleanup_job: String,
    /// The scope used by check conditions and catalog reads. The installation's process sets it
    /// from the same configured database as the ClickHouse reader.
    pub read_scope: Option<struct_ql::scope::ReadScope>,
    /// How the lines name the share of the tables they are about (`struct_monitors::words`): none by
    /// default, as one installation's; the cloud's process gives its own.
    pub words: struct_monitors::words::Words,
}

impl EvaluatorConfig {
    /// Default settings for `replica` on `pipeline`.
    pub fn new(replica: impl Into<String>, pipeline: impl Into<String>) -> Self {
        let pipeline = pipeline.into();
        Self {
            replica: replica.into(),
            cleanup_job: cleanup_job_name(&pipeline),
            read_scope: None,
            words: struct_monitors::words::Words::default(),
            pipeline,
            check_places: 16,
            context_cap: CONTEXT_CHECK_CAP,
            write_back_limit: 3,
            delivery_places: 4,
            lease_seconds: LEASE_SECONDS,
            renew_after_seconds: 20.0,
            renew_busy_retry_seconds: 0.5,
            check_cap_seconds: 120.0,
            write_back_budget_seconds: 20.0,
            held_query_budget_seconds: 45.0,
            roster_refresh_seconds: 60.0,
            max_round_gap_seconds: 5.0,
            wake_jitter_seconds: 0.2,
            busy_context_retry_seconds: 1.0,
            delivery_backstop_seconds: 30.0,
            catch_up_horizon_seconds: CATCH_UP_HORIZON_SECONDS,
            health_every_seconds: 60.0,
            heartbeat_every_seconds: 15.0,
            cleanup_every_seconds: 6 * 3600,
            cleanup_poll_seconds: 60.0,
            delivery_retention_seconds: 7 * 86_400,
            wake_budget_seconds: 5.0,
            triage_start_timeout_seconds: 2.0,
            drain_seconds: 240.0,
            assumed_lag_seconds: ASSUMED_LAG_SECONDS,
            switch_heartbeat_every_seconds: 5.0,
            parser_contexts_limit: crate::parser_memory::DEFAULT_PARSER_CONTEXTS_LIMIT as usize,
        }
    }

    /// Apply the replica, pipeline, drain budget, assumed lag and parser context limit
    /// from the process settings. Keep the other defaults.
    pub fn from_settings(settings: &crate::settings::Settings) -> Self {
        let mut config = Self::new(settings.replica.clone(), settings.pipeline.clone());
        config.drain_seconds = f64::from(settings.graceful_shutdown_seconds);
        config.assumed_lag_seconds = settings.assumed_lag_seconds;
        config.parser_contexts_limit = settings.parser_contexts_limit as usize;
        config
    }

    /// How often the renewal loops look for leases due a renewal: a quarter of the renewal
    /// interval, between 0.5 and 5 s.
    pub fn renewal_interval_seconds(&self) -> f64 {
        (self.renew_after_seconds / 4.0).clamp(0.5, 5.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_numbers_are_the_plans() {
        let config = EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST);
        assert_eq!(
            (
                config.check_places,
                config.context_cap,
                config.write_back_limit,
                config.delivery_places
            ),
            (16, 10, 3, 4)
        );
        assert_eq!(
            (
                config.lease_seconds,
                config.renew_after_seconds,
                config.renew_busy_retry_seconds
            ),
            (60, 20.0, 0.5)
        );
        assert_eq!(
            (config.check_cap_seconds, config.write_back_budget_seconds),
            (120.0, 20.0)
        );
        assert_eq!(config.held_query_budget_seconds, 45.0);
        assert_eq!(
            (config.roster_refresh_seconds, config.max_round_gap_seconds),
            (60.0, 5.0)
        );
        assert_eq!(
            (
                config.wake_jitter_seconds,
                config.busy_context_retry_seconds
            ),
            (0.2, 1.0)
        );
        assert_eq!(config.delivery_backstop_seconds, 30.0);
        assert_eq!(config.catch_up_horizon_seconds, 86_400);
        assert_eq!(
            (config.health_every_seconds, config.heartbeat_every_seconds),
            (60.0, 15.0)
        );
        assert_eq!(
            (config.cleanup_every_seconds, config.cleanup_poll_seconds),
            (21_600, 60.0)
        );
        assert_eq!(config.delivery_retention_seconds, 604_800);
        assert_eq!(
            (config.drain_seconds, config.assumed_lag_seconds),
            (240.0, 120.0)
        );
        assert_eq!(config.switch_heartbeat_every_seconds, 5.0);
        assert_eq!(config.renewal_interval_seconds(), 5.0);
        assert_eq!(POLL_HOLD_BOUND_SECONDS, 12_000.0);
        // One cleanup job row per evaluator: the Python one keeps its name.
        assert_eq!(
            cleanup_job_name(PIPELINE_EVALUATOR),
            "cleanup_stale_firings"
        );
        assert_eq!(
            cleanup_job_name(PIPELINE_EVALUATOR_RUST),
            "cleanup_stale_firings_evaluator_rust"
        );
        assert_eq!(config.cleanup_job, "cleanup_stale_firings_evaluator_rust");
        assert!(POLL_HOLD_BOUND_SECONDS < CATCH_UP_HORIZON_SECONDS as f64);
    }
}
