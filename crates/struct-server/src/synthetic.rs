//! The synthetic monitors' schedule in the server: once a minute, a run of each one that is due,
//! claimed in PostgreSQL so that copies running together make each run once, and its points written
//! where ingest hands telemetry on ([`OtlpMetricWriter`]). It runs beside the evaluator, which
//! alerts on those points through the monitors synthetic monitors own.

use std::sync::Arc;

use sqlx::PgPool;
use struct_api::synthetic::rounds::{run_rounds, LOG_TARGET};
use struct_api::synthetic::{Runner, Synthetics};
use struct_store::PgSyntheticStore;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;

use crate::config::Config;
use crate::kafka::KafkaQueue;
use crate::logging::LogRole;
use crate::metrics::OtlpMetricWriter;

/// The synthetic monitors on `pool`, sent as `config` says.
pub fn synthetics(config: &Config, pool: &PgPool) -> Synthetics {
    Synthetics::new(
        Arc::new(PgSyntheticStore::new(
            pool.clone(),
            config.postgres.schema.clone(),
        )),
        config.synthetic_http.clone(),
        config.credentials.clone(),
    )
}

/// The schedule, running.
pub struct Schedule {
    pub task: Option<JoinHandle<()>>,
    stop: watch::Sender<bool>,
}

/// Start the schedule on `pool`, writing its points through `producer` when this process has
/// Kafka's producer already.
pub fn start(
    config: &Config,
    pool: &PgPool,
    producer: Option<Arc<KafkaQueue>>,
) -> Result<Schedule, String> {
    let writer = OtlpMetricWriter::for_server(config, producer)
        .map_err(|error| format!("the synthetic monitors' metric writer: {error}"))?;
    tracing::info!(target: LOG_TARGET, writer = writer.name(), "synthetic_monitor.schedule_started");
    let runner = Runner {
        synthetics: synthetics(config, pool),
        writer: Arc::new(writer),
    };
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(
        run_rounds(runner, async move {
            let _ = stopped.wait_for(|stop| *stop).await;
        })
        .instrument(LogRole::Evaluator.span()),
    );
    Ok(Schedule {
        task: Some(task),
        stop,
    })
}

impl Schedule {
    /// Start no more rounds; one under way finishes.
    pub fn begin_stop(&self) {
        let _ = self.stop.send(true);
    }

    /// Wait until `deadline` for the round under way to finish; past it, its runs end with the
    /// process, and are due again once their time is up.
    pub async fn stop(mut self, deadline: Instant) {
        self.begin_stop();
        let Some(task) = self.task.take() else {
            return;
        };
        let abort = task.abort_handle();
        match tokio::time::timeout_at(deadline, task).await {
            Ok(_) => tracing::info!(target: LOG_TARGET, "the synthetic monitors' schedule stopped"),
            Err(_) => {
                abort.abort();
                tracing::warn!(
                    target: LOG_TARGET,
                    "the synthetic monitors' round had not finished by the stop deadline; its \
                     unrecorded runs are due again once their time is up"
                );
            }
        }
    }
}
