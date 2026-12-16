use std::future::Future;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use struct_monitors::words::Words;

use super::{
    CleanupCounts, CleanupSteps, HandOver, Orphan, FIRING_RETENTION_SECONDS,
    NOTIFICATION_RETENTION_SECONDS, ORPHANS_PER_CONTEXT, RECONCILE_GRACE_SECONDS,
    RECONCILE_LOOKBACK_SECONDS,
};
use crate::backoff::{jitter, DependencyBackoff, Random};
use crate::clock::{add_seconds, Clock, Wall};
use crate::config::EvaluatorConfig;
use crate::logline::py_fixed;
use crate::model::{ClaimedJob, DeliveryIntent, DELIVERY_ACTION_RESOLVED};
use crate::repository::{EvaluatorRepository, RepoError, RepoResult};

const LOG_TARGET: &str = "struct_monitor_evaluator::housekeeping";

pub(super) trait Dispatch: Send + Sync + 'static {
    fn engine(&self) -> Engine<'_>;
    fn visit(
        &self,
        engine: &Engine<'_>,
        now: Wall,
        counts: &mut CleanupCounts,
    ) -> impl Future<Output = ()> + Send;
}

pub(super) struct Engine<'a> {
    pub(super) repository: &'a dyn EvaluatorRepository,
    pub(super) steps: &'a dyn CleanupSteps,
    pub(super) hand_over: &'a HandOver,
    pub(super) config: &'a EvaluatorConfig,
    pub(super) clock: &'a dyn Clock,
    pub(super) rng: &'a dyn Random,
    pub(super) job: &'a Mutex<Option<ClaimedJob>>,
}

/// Aborts the job lease's renewal task however the run ends, a cancelled run included.
struct RenewalGuard(tokio::task::JoinHandle<()>);

impl Drop for RenewalGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Engine<'_> {
    fn job(&self) -> std::sync::MutexGuard<'_, Option<ClaimedJob>> {
        match self.job.lock() {
            Ok(job) => job,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(super) fn held(&self) -> Option<ClaimedJob> {
        self.job().clone()
    }

    pub(super) async fn run(&self, dispatch: &Arc<impl Dispatch>) {
        let mut backoff = DependencyBackoff::new();
        let mut delay = jitter(self.config.cleanup_poll_seconds, self.rng);
        loop {
            self.clock.sleep(delay).await;
            match self.run_once(dispatch).await {
                Ok(_) => {
                    backoff.succeeded();
                    delay = self.config.cleanup_poll_seconds + jitter(5.0, self.rng);
                }
                Err(error) => {
                    delay = backoff.failed();
                    tracing::event!(
                        target: LOG_TARGET,
                        tracing::Level::WARN,
                        exception.message = %error,
                        "monitor_evaluator.cleanup_failed retry_in={}s",
                        py_fixed(delay, 1)
                    );
                }
            }
        }
    }

    pub(super) async fn run_once(&self, dispatch: &Arc<impl Dispatch>) -> Result<bool, RepoError> {
        let claimed = self
            .repository
            .claim_job(
                self.config.cleanup_job.clone(),
                self.config.replica.clone(),
                self.config.lease_seconds,
            )
            .await?;
        let Some(job) = claimed else {
            return Ok(false);
        };
        *self.job() = Some(job.clone());
        let renewing = {
            let this = dispatch.clone();
            let job = job.clone();
            RenewalGuard(tokio::spawn(async move { this.engine().renew(job).await }))
        };
        let counts = self.cleanup(dispatch.as_ref()).await;
        let finished = self
            .repository
            .finish_job(job, self.config.cleanup_every_seconds)
            .await;
        drop(renewing);
        *self.job() = None;
        finished?;
        tracing::info!(
            target: LOG_TARGET,
            "monitor_evaluator.cleanup_done {}",
            counts.as_python()
        );
        Ok(true)
    }

    async fn renew(&self, job: ClaimedJob) {
        loop {
            self.clock.sleep(self.config.renew_after_seconds).await;
            match self
                .repository
                .renew_job(job.clone(), self.config.lease_seconds)
                .await
            {
                Ok(None) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        "monitor_evaluator.cleanup_lease_lost: another replica may take the job; it is safe to run twice"
                    );
                    return;
                }
                Ok(Some(_)) => {}
                Err(error) => tracing::event!(
                    target: LOG_TARGET,
                    tracing::Level::WARN,
                    exception.message = %error,
                    "monitor_evaluator.cleanup_lease_renew_failed"
                ),
            }
        }
    }

    async fn release(&self, job: ClaimedJob) {
        if let Err(error) = self.repository.release_job(job).await {
            tracing::event!(
                target: LOG_TARGET,
                tracing::Level::WARN,
                exception.message = %error,
                "monitor_evaluator.cleanup_release_failed: its lease runs out instead"
            );
        }
    }

    pub(super) async fn release_held(&self) {
        let held = self.job().take();
        if let Some(job) = held {
            self.release(job).await;
        }
    }

    pub(super) async fn cleanup(&self, dispatch: &impl Dispatch) -> CleanupCounts {
        let now = self.clock.now();
        let mut counts = CleanupCounts::default();
        dispatch.visit(self, now, &mut counts).await;
        counts
    }

    pub(super) async fn cleanup_checks(&self, schema: &str, now: Wall, counts: &mut CleanupCounts) {
        InstallationCheckCleanup {
            schema,
            steps: self.steps,
            pipeline: &self.config.pipeline,
            repository: self.repository,
            hand_over: self.hand_over,
            words: self.config.words,
        }
        .run(now, |key, count| match key {
            "stale_pending_closed" => counts.stale_pending_closed += count,
            "notifications_deleted" => counts.notifications_deleted += count,
            "firings_deleted" => counts.firings_deleted += count,
            _ => counts.orphaned_all_clears_enqueued += count,
        })
        .await;
    }

    pub(super) async fn cleanup_deliveries(&self, schema: &str, counts: &mut CleanupCounts) {
        let cleanup = InstallationDeliveryCleanup {
            schema,
            repository: self.repository,
            words: self.config.words,
        };
        if let Some(deleted) = cleanup.run(self.config.delivery_retention_seconds).await {
            counts.deliveries_deleted += deleted;
        }
    }
}

type CleanupStep<'a> = BoxFuture<'a, Result<i64, String>>;

struct InstallationCheckCleanup<'a> {
    schema: &'a str,
    steps: &'a dyn CleanupSteps,
    pipeline: &'a str,
    repository: &'a dyn EvaluatorRepository,
    hand_over: &'a HandOver,
    words: Words,
}

impl InstallationCheckCleanup<'_> {
    async fn run(&self, now: Wall, mut counted: impl FnMut(&str, i64)) {
        let steps: [(&str, CleanupStep<'_>); 4] = [
            ("stale_pending_closed", self.close_stale_pending(now)),
            (
                "notifications_deleted",
                self.delete_old_notifications(add_seconds(now, -NOTIFICATION_RETENTION_SECONDS)),
            ),
            (
                "firings_deleted",
                self.delete_old_firings(add_seconds(now, -FIRING_RETENTION_SECONDS)),
            ),
            (
                "orphaned_all_clears_enqueued",
                Box::pin(self.enqueue_orphans(now)),
            ),
        ];
        for (key, step) in steps {
            match step.await {
                Ok(count) => counted(key, count),
                Err(error) => self.report_failed(key, &error),
            }
        }
    }

    async fn enqueue_orphans(&self, now: Wall) -> Result<i64, String> {
        let orphans = self.find_orphans(now).await?;
        let intents: Vec<DeliveryIntent> = orphans
            .into_iter()
            .map(|orphan| DeliveryIntent {
                monitor_id: orphan.monitor_id,
                firing_id: orphan.firing_id,
                action: DELIVERY_ACTION_RESOLVED.to_string(),
                repeat_receivers: None,
                repeat_interval_seconds: None,
            })
            .collect();
        if intents.is_empty() {
            return Ok(0);
        }
        let written = self
            .enqueue_resolutions(intents)
            .await
            .map_err(|error| error.to_string())?;
        if !written.is_empty() {
            self.hand_over(&written);
        }
        Ok(written.len() as i64)
    }

    fn close_stale_pending(&self, now: Wall) -> CleanupStep<'_> {
        self.steps
            .close_stale_pending(self.schema.to_string(), now, self.pipeline.to_string())
    }

    fn delete_old_notifications(&self, cutoff: Wall) -> CleanupStep<'_> {
        self.steps
            .delete_old_notifications(self.schema.to_string(), cutoff)
    }

    fn delete_old_firings(&self, cutoff: Wall) -> CleanupStep<'_> {
        self.steps
            .delete_old_firings(self.schema.to_string(), cutoff)
    }

    fn find_orphans(&self, now: Wall) -> BoxFuture<'_, Result<Vec<Orphan>, String>> {
        self.steps.find_orphaned_all_clears(
            self.schema.to_string(),
            add_seconds(now, -RECONCILE_LOOKBACK_SECONDS),
            add_seconds(now, -RECONCILE_GRACE_SECONDS),
            ORPHANS_PER_CONTEXT,
        )
    }

    fn enqueue_resolutions(
        &self,
        intents: Vec<DeliveryIntent>,
    ) -> BoxFuture<'_, RepoResult<Vec<String>>> {
        self.repository
            .enqueue_resolutions(self.schema.to_string(), intents)
    }

    fn hand_over(&self, written: &[String]) {
        tracing::info!(
            target: LOG_TARGET,
            "monitor_evaluator.orphaned_all_clears_enqueued{} rows={}",
            self.words.field(self.schema),
            written.len()
        );
        (self.hand_over)(self.schema, written);
    }

    fn report_failed(&self, key: &str, error: &str) {
        tracing::event!(
            target: LOG_TARGET,
            tracing::Level::ERROR,
            exception.message = %error,
            "monitor_evaluator.cleanup_step_failed{} step={}",
            self.words.field(self.schema),
            key
        );
    }
}

struct InstallationDeliveryCleanup<'a> {
    schema: &'a str,
    repository: &'a dyn EvaluatorRepository,
    words: Words,
}

impl InstallationDeliveryCleanup<'_> {
    async fn run(&self, retention_seconds: i64) -> Option<i64> {
        match self.delete_finished_deliveries(retention_seconds).await {
            Ok(deleted) => Some(i64::try_from(deleted).unwrap_or(i64::MAX)),
            Err(error) => {
                self.report_failed(error);
                None
            }
        }
    }

    fn delete_finished_deliveries(&self, retention_seconds: i64) -> BoxFuture<'_, RepoResult<u64>> {
        self.repository
            .delete_finished_deliveries(self.schema.to_string(), retention_seconds)
    }

    fn report_failed(&self, error: RepoError) {
        tracing::event!(
            target: LOG_TARGET,
            tracing::Level::ERROR,
            exception.message = %error,
            "monitor_evaluator.cleanup_step_failed{} step=deliveries_deleted",
            self.words.field(self.schema)
        );
    }
}
