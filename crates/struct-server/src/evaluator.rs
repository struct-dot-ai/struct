//! The evaluator role: the monitor evaluator for one installation (`struct-evaluator`), on the same
//! PostgreSQL schema and ClickHouse database as the rest of the server.
//!
//! - **Settings.** The evaluator takes the server's checked `STRUCT_POSTGRES_*`,
//!   `STRUCT_CLICKHOUSE_*` and `STRUCT_KAFKA_BROKERS`, and reads its own names from the environment:
//!   `STRUCT_EVALUATOR_*`, `STRUCT_WEB_URL`, `STRUCT_WEBHOOK_*` and `STRUCT_SLACK_*` (its crate lists
//!   them). A setting of its own that it cannot use stops the start.
//! - **Stopping.** It is told to stop when the server's stop begins, so its drain (checks and sends
//!   in flight finishing) runs beside the listeners' drain, and it gets until the stop's deadline.
//!   Its drain is cut to fit the server's stop budget. What it has not finished then is picked up
//!   again by the next start, or by another copy, once its leases run out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use struct_monitor_evaluator::app::{Readiness as OwnReadiness, EXIT_STARTUP_REFUSED};
use struct_monitor_evaluator::event::Event;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;

use crate::config::{self, Config};
use crate::logging::LogRole;
use crate::readiness::{Readiness, RoleState};
use crate::stores::StartError;

/// What the server keeps of its stop budget for after the evaluator's drain.
const AFTER_DRAIN: Duration = Duration::from_secs(1);

/// The running evaluator.
pub struct Evaluator {
    pub task: Option<JoinHandle<u8>>,
    stop: Arc<Event>,
}

/// The evaluator's settings: the server's shared ones, and its own from the environment.
pub fn settings(config: &Config) -> Result<struct_evaluator::Settings, StartError> {
    let shared: HashMap<&str, String> = HashMap::from([
        (
            config::POSTGRES_URL,
            config.postgres.url.expose().to_string(),
        ),
        (
            config::POSTGRES_SCHEMA,
            config.postgres.schema.name().to_string(),
        ),
        (config::CLICKHOUSE_URL, config.clickhouse.url.clone()),
        (config::CLICKHOUSE_USER, config.clickhouse.user.clone()),
        (
            config::CLICKHOUSE_PASSWORD,
            config.clickhouse.password.expose().to_string(),
        ),
        (
            config::CLICKHOUSE_DATABASE,
            config.clickhouse.database.clone(),
        ),
        (
            config::CLICKHOUSE_CA_FILE,
            config
                .clickhouse
                .ca_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        ),
        (
            config::KAFKA_BROKERS,
            config
                .kafka
                .as_ref()
                .map(|kafka| kafka.brokers.join(","))
                .unwrap_or_default(),
        ),
    ]);
    let get = |name: &str| match shared.get(name) {
        Some(value) if value.is_empty() => None,
        Some(value) => Some(value.clone()),
        None => std::env::var(name).ok(),
    };
    let mut settings = struct_evaluator::Settings::from_vars(get)
        .map_err(|error| StartError::Other(format!("the evaluator's settings: {error}")))?;
    let budget = config.shutdown_timeout.saturating_sub(AFTER_DRAIN);
    settings.drain_seconds = settings.drain_seconds.min(budget.as_secs_f64());
    Ok(settings)
}

/// Start the evaluator's loops. The role is serving, on `/readyz`, once its first round of checks
/// has run, which is when the evaluator itself counts as ready; until then it is starting. It has
/// no readiness port of its own: `/readyz` answers for it.
pub fn start(settings: struct_evaluator::Settings, readiness: Readiness) -> Evaluator {
    let stop = Arc::new(Event::new());
    let running = stop.clone();
    let task = tokio::spawn(
        async move {
            let built = match struct_evaluator::senders(&settings) {
                Ok(notifier) => struct_evaluator::build(&settings, notifier).await,
                Err(error) => Err(error),
            };
            let built = match built {
                Ok(built) => built,
                Err(error) => {
                    tracing::error!("struct_evaluator.refused_to_start: {error}");
                    return EXIT_STARTUP_REFUSED;
                }
            };
            tracing::info!(
                name = %settings.name,
                schema = %settings.schema,
                checks = settings.checks,
                deliveries = settings.deliveries,
                assumed_lag_seconds = settings.assumed_lag_seconds,
                band_training_interval_seconds = settings.band_training_interval_seconds,
                "struct_evaluator.started"
            );
            let first_round = built.evaluator.clone();
            // Ends with this task, however it ends: run's return, or the runtime dropping it.
            let _serving = AbortOnDrop(tokio::spawn(async move {
                first_round.check_loop.first_round.wait().await;
                readiness.set("evaluator", RoleState::Serving);
            }));
            built.run(running, OwnReadiness::Off).await
        }
        .instrument(LogRole::Evaluator.span()),
    );
    Evaluator {
        task: Some(task),
        stop,
    }
}

impl Evaluator {
    /// Tell the loops to stop: they finish what is in flight, for up to their drain.
    pub fn begin_stop(&self) {
        self.stop.set();
    }

    /// Wait until `deadline` for the loops to have stopped.
    pub async fn stop(mut self, deadline: Instant) {
        self.begin_stop();
        let Some(task) = self.task.take() else {
            return;
        };
        match tokio::time::timeout_at(deadline, task).await {
            Ok(Ok(0)) => tracing::info!("the evaluator stopped"),
            Ok(Ok(code)) => tracing::warn!(code, "the evaluator stopped with an error"),
            Ok(Err(error)) => tracing::error!(%error, "the evaluator's task failed"),
            Err(_) => {
                // Not aborted: that would cut its drain short and detach its loops' tasks, which
                // hold its pools. It finishes its drain (cut to the stop budget) and releases its
                // leases, or ends with the process, whose runtime stops right after.
                tracing::warn!(
                    "the evaluator had not stopped by the stop deadline; it finishes its drain, or \
                     its leases run out and the next start takes its monitors up again"
                );
            }
        }
    }
}

/// A task aborted when this is dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
