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
//! - **The alert card's chart** reads the monitor's series as the API's monitor chart reads it
//!   (`GET /monitors/{id}/timeseries`, [`struct_api::routes::chart_series`], and a roll-up card's
//!   groups with [`struct_api::routes::group_chart_series`], an anomaly card's points and bands with
//!   [`struct_api::routes::band_evidence`]): with the API's own
//!   state where this process serves the API, and otherwise with that state built for it on the same
//!   stores. A template monitor's card is worded with its template's display name from the API's
//!   template catalog ([`template_names`]).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;

use std::sync::Arc;
use std::time::Duration;
use struct_evaluator::delivery::cards::ChartSeries;
use struct_evaluator::delivery::units::{MetricDisplay, MetricUnits, Monitor};

use struct_monitor_evaluator::app::{Readiness as OwnReadiness, EXIT_STARTUP_REFUSED};
use struct_monitor_evaluator::event::Event;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;

use crate::api;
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

/// The alert card's chart series and its metrics' units, read with `app` (the API's, when this
/// process serves it) or with the API's stores built for the evaluator; `None`, said once, when they
/// can't be.
pub fn chart_series(
    app: Option<struct_api::App>,
    config: &Config,
    keys: Arc<dyn struct_api::store::KeyStore>,
    pool: Option<&sqlx::PgPool>,
) -> Option<Arc<ApiSeries>> {
    let app = match app {
        Some(app) => app,
        None => {
            // Never signs or verifies a key: it reads monitors and telemetry only.
            let secret = match struct_api::auth::signing::SigningSecret::generate("charts") {
                Ok(secret) => secret,
                Err(error) => {
                    tracing::warn!("alert cards have no chart: {error}");
                    return None;
                }
            };
            match api::with_stores(api::app(config, keys, secret), config, pool) {
                Ok((app, _)) => app,
                Err(error) => {
                    tracing::warn!("alert cards have no chart: the API's stores: {error}");
                    return None;
                }
            }
        }
    };
    Some(Arc::new(ApiSeries(app)))
}

/// The display name of each template the API offers (its monitor catalog: `app`'s, or Struct's own
/// where this process doesn't serve the API), by id, for a template monitor's alert card.
pub fn template_names(app: Option<&struct_api::App>) -> BTreeMap<String, String> {
    match app {
        Some(app) => app.monitor_catalog().template_names(),
        None => struct_api::MonitorCatalog::default().template_names(),
    }
}

/// The API's monitor chart and metric catalog, as the alert card reads them.
pub struct ApiSeries(struct_api::App);

impl MetricUnits for ApiSeries {
    fn read(
        &self,
        condition: &Monitor,
    ) -> Pin<Box<dyn Future<Output = Result<MetricDisplay, String>> + Send + 'static>> {
        let (app, condition) = (self.0.clone(), condition.clone());
        Box::pin(async move { struct_api::routes::metric_labels(&app, &condition).await })
    }
}

impl ChartSeries for ApiSeries {
    fn read(
        &self,
        monitor_id: &str,
        window_seconds: i64,
        bucket_seconds: i64,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'static>> {
        let app = self.0.clone();
        let monitor_id = monitor_id.to_string();
        Box::pin(async move {
            struct_api::routes::chart_series(
                &app,
                &monitor_id,
                Some(window_seconds),
                Some(bucket_seconds),
            )
            .await
            .map_err(|status| format!("the monitor's chart answered HTTP {status}"))
        })
    }

    fn read_groups(
        &self,
        monitor_id: &str,
        end: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'static>> {
        let app = self.0.clone();
        let monitor_id = monitor_id.to_string();
        Box::pin(async move {
            struct_api::routes::group_chart_series(&app, &monitor_id, end)
                .await
                .map_err(|status| format!("the monitor's chart answered HTTP {status}"))
        })
    }

    fn read_band(
        &self,
        monitor_id: &str,
        group: &[(String, serde_json::Value)],
        started_at: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
        budget_seconds: f64,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'static>> {
        let app = self.0.clone();
        let monitor_id = monitor_id.to_string();
        let group = group.to_vec();
        Box::pin(async move {
            struct_api::routes::band_evidence(
                &app,
                &monitor_id,
                &group,
                started_at,
                end,
                budget_seconds,
            )
            .await
        })
    }
}

/// Start the evaluator's loops. The role is serving, on `/readyz`, once its first round of checks
/// has run, which is when the evaluator itself counts as ready; until then it is starting. It has
/// no readiness port of its own: `/readyz` answers for it.
pub fn start(
    settings: struct_evaluator::Settings,
    readiness: Readiness,
    sources: struct_evaluator::CardSources,
    clicks: crate::slack::Clicks,
) -> Evaluator {
    let stop = Arc::new(Event::new());
    let running = stop.clone();
    let task = tokio::spawn(
        async move {
            let built = match struct_evaluator::senders(&settings) {
                Ok(notifier) => struct_evaluator::build_with(&settings, notifier, sources).await,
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
            clicks.set(built.clicks.clone());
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
