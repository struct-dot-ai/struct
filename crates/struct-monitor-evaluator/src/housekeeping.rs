//! A leased cleanup job runs every six hours for the contexts on this evaluator.
//!
//! One row in `public.monitor_evaluator_jobs` (`cleanup_stale_firings`) holds the job's
//! `next_run_at` and a lease like a monitor's, so one replica runs it at a time. The replica that
//! takes it renews the lease while it runs and moves `next_run_at` only when it finishes; one that
//! dies mid-run leaves the job to another once the lease expires (the job is safe to run twice).
//!
//! Per context: close stale `pending` firings; delete old ledger rows and closed firings; enqueue
//! the all-clears closed, announced firings are still missing (handed to the delivery loop); and,
//! in every context the delivery loop serves, delete finished delivery rows older than 7 days.
//! The firing and ledger steps are the state machine's ([`CleanupSteps`]).

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use self::engine::{Dispatch, Engine};
use crate::backoff::{system_random, Random};
use crate::clock::{Clock, Wall};
use crate::config::EvaluatorConfig;
use crate::installation::Refresh;
use crate::logline::py_dict;
use crate::model::ClaimedJob;
use crate::repository::{EvaluatorRepository, RepoError};

mod engine;

const NOTIFICATION_RETENTION_SECONDS: f64 = 30.0 * 86_400.0;
const FIRING_RETENTION_SECONDS: f64 = 180.0 * 86_400.0;
const ORPHANS_PER_CONTEXT: i64 = 200;
/// `MonitorEvaluationService._RECONCILE_LOOKBACK_SECONDS` and `_RECONCILE_GRACE_SECONDS`.
pub const RECONCILE_LOOKBACK_SECONDS: f64 = 86_400.0;
pub const RECONCILE_GRACE_SECONDS: f64 = 300.0;

/// A closed, announced firing still missing its all-clear.
#[derive(Clone, Debug, PartialEq)]
pub struct Orphan {
    pub monitor_id: String,
    pub firing_id: String,
}

/// The firing and ledger steps of the cleanup (today's `monitor.cleanup_stale_firings`).
pub trait CleanupSteps: Send + Sync {
    /// `close_stale_pending(context_key, now, pipeline=…)`, under the switch barrier.
    fn close_stale_pending(
        &self,
        context_key: String,
        now: Wall,
        pipeline: String,
    ) -> BoxFuture<'_, Result<i64, String>>;
    /// `MonitorNotificationRepository.delete_older_than(context_key, cutoff)`.
    fn delete_old_notifications(
        &self,
        context_key: String,
        cutoff: Wall,
    ) -> BoxFuture<'_, Result<i64, String>>;
    /// `delete_old_firings(context_key, cutoff)`.
    fn delete_old_firings(
        &self,
        context_key: String,
        cutoff: Wall,
    ) -> BoxFuture<'_, Result<i64, String>>;
    /// `find_orphaned_all_clears(context_key, closed_after, closed_before, limit)`.
    fn find_orphaned_all_clears(
        &self,
        context_key: String,
        closed_after: Wall,
        closed_before: Wall,
        limit: i64,
    ) -> BoxFuture<'_, Result<Vec<Orphan>, String>>;
}

/// A stub that fails each cleanup step so the job logs the failure and continues.
#[derive(Debug, Default)]
pub struct StubCleanupSteps;

impl CleanupSteps for StubCleanupSteps {
    fn close_stale_pending(
        &self,
        _: String,
        _: Wall,
        _: String,
    ) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async { Err("not built yet".to_string()) })
    }
    fn delete_old_notifications(&self, _: String, _: Wall) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async { Err("not built yet".to_string()) })
    }
    fn delete_old_firings(&self, _: String, _: Wall) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async { Err("not built yet".to_string()) })
    }
    fn find_orphaned_all_clears(
        &self,
        _: String,
        _: Wall,
        _: Wall,
        _: i64,
    ) -> BoxFuture<'_, Result<Vec<Orphan>, String>> {
        Box::pin(async { Err("not built yet".to_string()) })
    }
}

/// What one cleanup did, in the order the `cleanup_done` line lists it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupCounts {
    pub stale_pending_closed: i64,
    pub notifications_deleted: i64,
    pub firings_deleted: i64,
    pub orphaned_all_clears_enqueued: i64,
    pub deliveries_deleted: i64,
}

impl CleanupCounts {
    /// Python's `%s` of the counts dict.
    pub fn as_python(&self) -> String {
        py_dict(&[
            (
                "stale_pending_closed",
                self.stale_pending_closed.to_string(),
            ),
            (
                "notifications_deleted",
                self.notifications_deleted.to_string(),
            ),
            ("firings_deleted", self.firings_deleted.to_string()),
            (
                "orphaned_all_clears_enqueued",
                self.orphaned_all_clears_enqueued.to_string(),
            ),
            ("deliveries_deleted", self.deliveries_deleted.to_string()),
        ])
    }
}

pub(crate) type HandOver = Arc<dyn Fn(&str, &[String]) + Send + Sync>;

/// Runs the cleanup job when this replica holds its lease.
pub struct Housekeeping {
    repository: Arc<dyn EvaluatorRepository>,
    refresh: Arc<Refresh>,
    steps: Arc<dyn CleanupSteps>,
    hand_over: HandOver,
    config: Arc<EvaluatorConfig>,
    clock: Arc<dyn Clock>,
    rng: Arc<dyn Random>,
    job: Mutex<Option<ClaimedJob>>,
}

impl Housekeeping {
    pub(crate) fn for_owner(
        repository: Arc<dyn EvaluatorRepository>,
        refresh: Arc<Refresh>,
        steps: Arc<dyn CleanupSteps>,
        hand_over: HandOver,
        config: Arc<EvaluatorConfig>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            repository,
            refresh,
            steps,
            hand_over,
            config,
            clock,
            rng: system_random(),
            job: Mutex::new(None),
        })
    }

    /// The job this replica holds now, if any.
    pub fn held(&self) -> Option<ClaimedJob> {
        self.engine().held()
    }

    /// Ask for the job every `cleanup_poll_seconds`; never exits on a dependency error.
    pub async fn run(self: Arc<Self>) {
        self.engine().run(&self).await;
    }

    /// Run the cleanup if it is due and this replica gets its lease; whether it ran.
    pub async fn run_once(self: &Arc<Self>) -> Result<bool, RepoError> {
        self.engine().run_once(self).await
    }

    /// Shutdown: free the job's lease at once if this replica holds it (a run cut short by shutdown).
    pub async fn release_held(&self) {
        self.engine().release_held().await;
    }

    pub async fn cleanup(&self) -> CleanupCounts {
        self.engine().cleanup(self).await
    }
}

impl Dispatch for Housekeeping {
    fn engine(&self) -> Engine<'_> {
        Engine {
            repository: self.repository.as_ref(),
            steps: self.steps.as_ref(),
            hand_over: &self.hand_over,
            config: &self.config,
            clock: self.clock.as_ref(),
            rng: self.rng.as_ref(),
            job: &self.job,
        }
    }

    async fn visit(&self, engine: &Engine<'_>, now: Wall, counts: &mut CleanupCounts) {
        if let Some(schema) = self.refresh.current() {
            engine.cleanup_checks(schema, now, counts).await;
        }
        if let Some(schema) = self.refresh.current() {
            engine.cleanup_deliveries(schema, counts).await;
        }
    }
}

#[cfg(test)]
mod tests;
