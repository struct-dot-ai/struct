use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use struct_monitor_evaluator::app::{shutdown_signal, Readiness, EXIT_STARTUP_REFUSED};
use struct_monitor_evaluator::clickhouse::{admission::Admission, Login, Reader};
use struct_monitor_evaluator::clock::{Clock, SystemClock};
use struct_monitor_evaluator::config::{EvaluatorConfig, PIPELINE_EVALUATOR_RUST};
use struct_monitor_evaluator::event::Event;
use struct_monitor_evaluator::installation::{Evaluator, Parts};
use struct_monitor_evaluator::join::{CheckSignals, JoinedChecks};
use struct_monitor_evaluator::postgres::exec;
use struct_monitor_evaluator::signals::{PostgresLoad, Signals};
use struct_monitor_evaluator::watermark::{TelemetryWatermarkService, UnreadableConsumerLag};
use struct_monitors_postgres::PgStore;

use crate::band_training::{BandTrainer, BandTrainingConfig};
use crate::delivery::NativeSender;
use crate::settings::Settings;

/// The cleanup job's row in the installation's `monitor_evaluator_jobs`.
pub const CLEANUP_JOB: &str = "cleanup_stale_firings";
/// Connections the loops keep for their own statements (claims, renewals, the queue, health).
const CONTROL_CONNECTIONS: u32 = 3;
/// How long a statement waits for a pooled connection.
const POOL_TIMEOUT_SECONDS: u64 = 10;

/// The evaluator's numbers for `settings`: the monitor loops' own, but for what the settings name.
pub fn config(settings: &Settings) -> EvaluatorConfig {
    configured_scope(settings).0
}

fn configured_scope(settings: &Settings) -> (EvaluatorConfig, struct_ql::scope::ReadScope) {
    let mut config = EvaluatorConfig::new(settings.name.clone(), PIPELINE_EVALUATOR_RUST);
    config.check_places = settings.checks;
    config.delivery_places = settings.deliveries;
    config.assumed_lag_seconds = settings.assumed_lag_seconds;
    config.drain_seconds = settings.drain_seconds;
    config.cleanup_job = CLEANUP_JOB.to_string();
    // The installation's telemetry is its database's alone: no share setting, nothing held back.
    let scope = struct_ql::scope::ReadScope::single(settings.clickhouse.database.clone());
    config.read_scope = Some(scope.clone());
    (config, scope)
}

/// The evaluator and its installation-scoped background anomaly band trainer.
pub struct BuiltEvaluator {
    pub evaluator: Arc<Evaluator>,
    pub band_trainer: Arc<BandTrainer>,
    /// The alert card's mute menu clicks, taken with the evaluator's own sender.
    pub clicks: crate::delivery::clicks::CardClicks,
}

impl BuiltEvaluator {
    /// Run the monitor evaluator loops alongside the anomaly band-training loop until `stop` is
    /// set (0 after drain) or a supervised monitor loop dies (`EXIT_LOOP_DIED`).
    ///
    /// Both `stop` and an early exit of the monitor evaluator stop the band-training task cleanly
    /// so no background task leaks and shutdown drain never hangs.
    pub async fn run(self, stop: Arc<Event>, readiness: Readiness) -> u8 {
        let trainer_stop = Arc::new(Event::new());
        let forward_stop = {
            let stop = stop.clone();
            let trainer_stop = trainer_stop.clone();
            tokio::spawn(async move {
                stop.wait().await;
                trainer_stop.set();
            })
        };
        let trainer = self.band_trainer;
        let mut trainer_task = tokio::spawn({
            let trainer_stop = trainer_stop.clone();
            async move {
                trainer.run(trainer_stop).await;
            }
        });
        let exit_code = self.evaluator.run(stop, readiness).await;
        trainer_stop.set();
        forward_stop.abort();
        let drain_grace =
            Duration::from_secs_f64(self.evaluator.config.drain_seconds.clamp(1.0, 10.0));
        if tokio::time::timeout(drain_grace, &mut trainer_task)
            .await
            .is_err()
        {
            tracing::warn!(
                "struct_evaluator.band_training.shutdown_aborted: did not finish within drain grace"
            );
            trainer_task.abort();
            let _ = trainer_task.await;
        }
        exit_code
    }
}

/// The certificate authorities ClickHouse's certificate is checked against as well as the public
/// ones: the file `STRUCT_CLICKHOUSE_CA_FILE` names, or none. A file that can't be used is refused,
/// naming the setting and the file. Only these: the reader trusts no other file, such as
/// `SSL_CERT_FILE`.
pub fn clickhouse_authorities(
    settings: &Settings,
) -> Result<struct_telemetry::Authorities, String> {
    match &settings.clickhouse.ca_file {
        Some(path) => struct_telemetry::Authorities::read(path).map_err(|problem| {
            format!(
                "{} {}: {problem}",
                struct_telemetry::CA_FILE_VARIABLE,
                path.display()
            )
        }),
        None => Ok(struct_telemetry::Authorities::default()),
    }
}

/// The senders `settings` configure: webhooks and Slack, trusting the installation's own roots when
/// given, and reaching the networks it allows.
pub fn senders(settings: &Settings) -> Result<struct_notify::Notifier, String> {
    let roots = match &settings.webhook_ca_file {
        Some(path) => vec![std::fs::read(path)
            .map_err(|error| format!("STRUCT_WEBHOOK_CA_FILE {}: {error}", path.display()))?],
        None => Vec::new(),
    };
    let webhook = struct_notify::WebhookSettings {
        allowed_networks: settings.webhook_allowed_networks.clone(),
        extra_roots_pem: roots.clone(),
        ..struct_notify::WebhookSettings::default()
    };
    let mut slack = struct_notify::SlackSettings {
        extra_roots_pem: roots,
        ..struct_notify::SlackSettings::default()
    };
    if let Some(api) = &settings.slack_api_url {
        slack.api_base = api.clone();
    }
    struct_notify::Notifier::new(webhook, slack)
}

/// Run the evaluator until `stop` is set or a loop dies: 0 after a clean drain, 1 when a loop died, 3
/// when it can't start.
pub async fn run_until(settings: Settings, stop: Arc<Event>) -> u8 {
    let built = match senders(&settings) {
        Ok(notifier) => build(&settings, notifier).await,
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
    built.run(stop, Readiness::Off).await
}

/// Run the evaluator on its own until SIGTERM or SIGINT, then drain, as `examples/evaluator.rs`
/// does. It reports no readiness; the server's `evaluator` role builds the evaluator itself
/// ([`build`]) and reports on `/readyz`.
pub async fn run(settings: Settings) -> u8 {
    let stop = Arc::new(Event::new());
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            stop.set();
        });
    }
    run_until(settings, stop).await
}
