use super::check_driver::CheckDriver;
use super::{MonitorEvaluator, RefreshDriver};

/// After a loop dies, running work gets this long before it is cancelled and released.
pub const QUICK_DRAIN_SECONDS: f64 = 30.0;

impl<D: CheckDriver, R: RefreshDriver> MonitorEvaluator<D, R> {
    /// The deploy walkthrough's order: stop claiming, let work finish, cancel, release, exit.
    pub async fn shutdown(
        &self,
        tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)>,
        quick: bool,
    ) {
        let budget = if quick {
            self.config.drain_seconds.min(QUICK_DRAIN_SECONDS)
        } else {
            self.config.drain_seconds
        };
        let deadline = self.clock.monotonic() + budget;
        self.check_loop.stop_claiming();
        self.delivery_loop.stop_claiming();
        // Peers and the staff switch stop counting this replica now (a draining heartbeat).
        self.check_loop.record_draining_heartbeat().await;
        // Lease renewals keep running while checks and deliveries finish.
        tokio::join!(
            self.check_loop.drain(deadline),
            self.delivery_loop.drain(deadline)
        );
        for (_, task) in &tasks {
            task.abort();
        }
        for (_, task) in tasks {
            let _ = task.await;
        }
        // A cleanup run cut short holds the job's lease still: free it at once.
        self.housekeeping.release_held().await;
        tracing::info!(
            target: "struct_monitor_evaluator::app",
            "monitor_evaluator.stopped replica={}",
            self.config.replica
        );
    }
}
