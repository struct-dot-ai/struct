//! Start-up, the roles in one process, and the stop.
//!
//! **Start**, in this order. A failure at any step ends the start before any role serves:
//!
//! 1. PostgreSQL: connect, and bring the schema to head.
//! 2. ClickHouse: bring the database to head. Where ingest runs and `STRUCT_KAFKA_BROKERS` is set,
//!    the missing Kafka topics are made too.
//! 3. First start: the administrator key, where the API runs, and the secret ingest keys are
//!    signed with, where the API or ingest runs. Copies starting together store one of each.
//! 4. The roles: the API, ingest with the Observation consumer on its batches (ingest's queue, or
//!    the batch topic in Kafka), and the evaluator with the synthetic monitors' schedule.
//! 5. The listeners: `STRUCT_PORT`, and `STRUCT_INGEST_PORT` when ingest has a port of its own.
//!    Each serves `/readyz` and `/healthz` for the whole process.
//!
//! **Stop**, within `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` of the signal:
//!
//! 1. `/readyz` answers 503, so a load balancer stops sending, and the evaluator is told to stop:
//!    its checks and sends in flight finish beside the listeners' drain.
//! 2. The listeners take no new connections and finish the requests in flight, until the drain
//!    deadline: the budget less two seconds, and at least half of it. Requests still open then end
//!    unanswered, and their senders retry.
//! 3. Ingest stops its own tasks and lets go of its queue; the Observation consumer writes what
//!    is queued. With Kafka, ingest gives its records up to a second to reach the brokers, and the
//!    consumer finishes its batch in flight and leaves its group; Kafka keeps the rest.
//! 4. The evaluator's loops and the synthetic monitors' round under way have stopped, or the
//!    deadline has come.
//! 5. PostgreSQL's connections close.

use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::Next;
use axum::Router;
use sqlx::PgPool;
use struct_api::auth::bootstrap::{
    ensure_admin_key, ensure_signing_secret, AdminKeyOutcome, AdminKeySource,
};
use struct_api::auth::signing::Verifier;
use struct_api::store::KeyStore;
use struct_api::time::{Clock, SystemClock};
use struct_ingest::installation::InMemoryDefinitions;
use struct_observations::store::MemoryEncodings;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;
use tracing::Instrument;
use tracing_appender::non_blocking::ErrorCounter;

use crate::cli::Role;
use crate::config::{self, Config};
use crate::definitions::PgDefinitions;
use crate::ingest::IngestRole;
use crate::kafka::{self, KafkaQueue};
use crate::logging::LogRole;
use crate::metrics::OtlpMetricWriter;
use crate::observations::PgEncodings;
use crate::readiness::{Readiness, RoleState};
use crate::slack;
use crate::stores::{StartError, Stopping, Stores};
use crate::web::{self, WebApp};
use crate::{api, evaluator, scrape, synthetic};

/// What the stop keeps for the last steps, after the drain.
const AFTER_DRAIN: Duration = Duration::from_secs(2);

/// Wrap every request of `router`, its fallback included, in `role`'s log span.
pub fn in_role(router: Router, role: LogRole) -> Router {
    router.layer(axum::middleware::from_fn(
        move |request: Request, next: Next| {
            let span = role.span();
            async move { next.run(request).instrument(span).await }
        },
    ))
}

/// Where the server listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Addresses {
    /// `STRUCT_PORT`: the API, ingest unless it has its own port, and readiness.
    pub main: SocketAddr,
    /// `STRUCT_INGEST_PORT`, when ingest has its own port.
    pub ingest: Option<SocketAddr>,
}

/// One listener's server.
struct Server {
    name: &'static str,
    handle: Option<JoinHandle<()>>,
}

/// The server, started.
pub struct Running {
    shutdown_timeout: Duration,
    readiness: Readiness,
    addresses: Addresses,
    stop_serving: watch::Sender<bool>,
    servers: Vec<Server>,
    ingest: Option<IngestRole>,
    evaluator: Option<evaluator::Evaluator>,
    /// The metric scrapes, beside the evaluator.
    scrapes: Option<scrape::ScrapeLoop>,
    /// The synthetic monitors' schedule, beside the evaluator.
    schedule: Option<synthetic::Schedule>,
    /// The API's builds of published Observation configurations, retried on a timer.
    sweep: Option<JoinHandle<()>>,
    pool: Option<PgPool>,
}

/// Start the stores, the roles and the listeners, in that order. A stop asked for while a store
/// does not answer or a lock is held ends the start with [`StartError::Stopped`].
pub async fn start(
    role: Role,
    config: &Config,
    stores: &mut impl Stores,
    dropped_lines: ErrorCounter,
    stopping: &Stopping,
) -> Result<Running, StartError> {
    let started = Instant::now();
    // The evaluator's own settings are checked before anything else is done.
    let evaluator_settings = if role.runs_evaluator() {
        Some(evaluator::settings(config)?)
    } else {
        None
    };
    // So is the web app's build, which the API's port serves.
    let web_app = match (&config.web_dir, role.runs_api()) {
        (Some(dir), true) => {
            Some(Arc::new(WebApp::load(dir).map_err(|error| {
                StartError::Other(format!("{} {error}", config::WEB_DIR))
            })?))
        }
        _ => None,
    };

    // 1 and 2: both databases at head, and the topics ingest writes to.
    let postgres = stores.postgres(stopping).await?;
    stores.clickhouse(stopping).await?;
    let producer = match (&config.kafka, role.runs_ingest()) {
        (Some(settings), true) => {
            kafka::ensure_topics(settings, &kafka::topics(), config.store_wait, stopping).await?;
            Some(Arc::new(
                KafkaQueue::new(settings).map_err(StartError::Other)?,
            ))
        }
        _ => None,
    };
    stopping.check()?;
    let keys = postgres.keys.clone();

    // 3: first start.
    if role.runs_api() {
        admin_key(config, keys.as_ref(), &SystemClock).await?;
    }
    let signing_secret = if role.runs_api() || role.runs_ingest() {
        Some(
            ensure_signing_secret(keys.as_ref(), None)
                .await
                .map_err(|error| {
                    StartError::Other(format!(
                        "the secret ingest keys are signed with could not be made ready: {error}"
                    ))
                })?,
        )
    } else {
        None
    };

    stopping.check()?;
    // The listeners are bound before any role starts a task, so a port that is taken stops the
    // start with nothing left running; they serve once every role has started.
    let main_listener = bind(config.main_address(), config::PORT).await?;
    let ingest_listener = match (role.runs_ingest(), config.ingest_address()) {
        (true, Some(address)) => Some(bind(address, config::INGEST_PORT).await?),
        _ => None,
    };

    // 4: the roles. With Kafka, nothing in this process writes to the collector.
    let collector = if role.runs_ingest() && config.kafka.is_none() {
        collector_address(&config.collector_url)
    } else {
        None
    };
    let readiness = Readiness::new(Some(keys.clone()), collector, producer.clone());
    let scrape_producer = producer.clone();
    let mut builder = None;
    let mut api_app = None;
    let api_router = match (&signing_secret, role.runs_api()) {
        (Some(secret), true) => {
            readiness.set("api", RoleState::Starting);
            // Every store the routes need, in PostgreSQL and ClickHouse, where ingest, the
            // consumer and the evaluator read them too; in memory when the stores are fakes.
            let (app, sweeps) = api::with_stores(
                api::app(config, keys.clone(), secret.clone()),
                config,
                postgres.pool.as_ref(),
            )
            .map_err(StartError::Other)?;
            builder = sweeps;
            api_app = Some(app.clone());
            let router = api::router(config, app);
            Some(match web_app {
                Some(web_app) => web::serve(router, web_app),
                None => router,
            })
        }
        _ => None,
    };
    // The synthetic monitors' schedule writes through ingest's producer when there is one.
    let schedule_producer = producer.clone();
    let ingest = match (&signing_secret, role.runs_ingest()) {
        (Some(secret), true) => {
            readiness.set("ingest", RoleState::Starting);
            readiness.set("observations", RoleState::Starting);
            let verifier = Verifier::new([secret.clone()]);
            // Definitions from PostgreSQL; in memory, and empty, when the stores are fakes.
            Some(match &postgres.pool {
                Some(pool) => IngestRole::start(
                    config,
                    keys.clone(),
                    verifier,
                    Arc::new(PgDefinitions::new(pool.clone(), &config.postgres.schema)),
                    PgEncodings::new(pool.clone(), &config.postgres.schema),
                    dropped_lines,
                    producer,
                )?,
                None => IngestRole::start(
                    config,
                    keys.clone(),
                    verifier,
                    Arc::new(InMemoryDefinitions::new()),
                    MemoryEncodings::new(),
                    dropped_lines,
                    producer,
                )?,
            })
        }
        _ => None,
    };
    // The evaluator runs on the stores' PostgreSQL; fake stores have none to give it. Slack's clicks
    // on its alert cards come where it runs.
    let clicks = slack::Clicks::default();
    let schedule = match (&evaluator_settings, &postgres.pool) {
        (Some(_), Some(pool)) => {
            Some(synthetic::start(config, pool, schedule_producer).map_err(StartError::Other)?)
        }
        _ => None,
    };
    let evaluator = match (evaluator_settings, &postgres.pool) {
        (Some(settings), Some(_)) => {
            // Serving once its first round of checks has run; the evaluator says so itself.
            readiness.set("evaluator", RoleState::Starting);
            let template_names = evaluator::template_names(api_app.as_ref());
            let series =
                evaluator::chart_series(api_app, config, keys.clone(), postgres.pool.as_ref());
            let sources = struct_evaluator::CardSources {
                units: series.clone().map(|api| api as _),
                series: series.map(|api| api as _),
                template_names,
            };
            Some(evaluator::start(
                settings,
                readiness.clone(),
                sources,
                clicks.clone(),
            ))
        }
        (Some(_), None) if role == Role::Evaluator => {
            return Err(StartError::NothingToRun(
                "the evaluator needs PostgreSQL, and these stores have none".into(),
            ));
        }
        (Some(_), None) => {
            tracing::info!("these stores have no PostgreSQL, so the evaluator does not run");
            None
        }
        (None, _) => None,
    };
    // Metric scrapes run where the evaluator does, on the same PostgreSQL, and write where ingest
    // hands metrics on.
    let scrapes = match (&evaluator, &postgres.pool) {
        (Some(_), Some(pool)) => {
            let writer =
                OtlpMetricWriter::for_server(config, scrape_producer).map_err(|error| {
                    StartError::Other(format!("the metric scrapes' writer: {error}"))
                })?;
            tracing::info!(writes_to = writer.name(), "metric scrapes run every minute");
            Some(scrape::start(
                scrape::scrapes(config, Some(pool)),
                Arc::new(writer),
            ))
        }
        _ => None,
    };

    // 5: the listeners serve, and the API builds what earlier publications left unbuilt.
    let sweep = builder.map(|builder| builder.sweep(api::BUILD_SWEEP));
    let mut main = readiness.routes();
    let mut ingest_router = None;
    if let Some(ingest) = &ingest {
        if ingest_listener.is_some() {
            ingest_router = Some(readiness.routes().merge(ingest.router()));
        } else {
            main = main.merge(ingest.router());
        }
    }
    if let Some(api) = api_router {
        main = main.merge(api);
    }
    if evaluator.is_some() {
        main = main.merge(slack::router(clicks));
    }
    let addresses = Addresses {
        main: local_address(&main_listener)?,
        ingest: ingest_listener.as_ref().map(local_address).transpose()?,
    };
    let (stop_serving, stopped) = watch::channel(false);
    let mut servers = vec![serve("main", main_listener, main, stopped.clone())];
    if let (Some(listener), Some(router)) = (ingest_listener, ingest_router) {
        servers.push(serve("ingest", listener, router, stopped));
    }
    for (name, runs) in [
        ("api", role.runs_api()),
        ("ingest", role.runs_ingest()),
        ("observations", role.runs_ingest()),
    ] {
        if runs {
            readiness.set(name, RoleState::Serving);
        }
    }
    tracing::info!(
        role = role.name(),
        address = %addresses.main,
        ingest_address = ?addresses.ingest,
        ms = started.elapsed().as_millis() as u64,
        "struct-server is serving"
    );
    Ok(Running {
        shutdown_timeout: config.shutdown_timeout,
        readiness,
        addresses,
        stop_serving,
        servers,
        ingest,
        evaluator,
        scrapes,
        schedule,
        sweep,
        pool: postgres.pool,
    })
}

impl Running {
    pub fn addresses(&self) -> Addresses {
        self.addresses
    }

    pub fn readiness(&self) -> &Readiness {
        &self.readiness
    }

    /// Resolves when a role's task ends by itself, which before a stop is always a failure; says
    /// which and how.
    pub async fn failed(&mut self) -> String {
        let servers = &mut self.servers;
        let mut reader = self.ingest.as_mut().map(|ingest| &mut ingest.consumer.task);
        let mut evaluator = self.evaluator.as_mut().map(|evaluator| &mut evaluator.task);
        let mut schedule = self.schedule.as_mut().map(|schedule| &mut schedule.task);
        poll_fn(|cx| {
            for server in servers.iter_mut() {
                if let Some(handle) = server.handle.as_mut() {
                    if let Poll::Ready(result) = Pin::new(handle).poll(cx) {
                        server.handle = None;
                        return Poll::Ready(ended(
                            &format!("the {} listener", server.name),
                            result,
                        ));
                    }
                }
            }
            if let Some(slot) = reader.as_mut() {
                if let Some(handle) = slot.as_mut() {
                    if let Poll::Ready(result) = Pin::new(handle).poll(cx) {
                        **slot = None;
                        return Poll::Ready(ended("the Observation consumer", result));
                    }
                }
            }
            if let Some(slot) = evaluator.as_mut() {
                if let Some(handle) = slot.as_mut() {
                    if let Poll::Ready(result) = Pin::new(handle).poll(cx) {
                        **slot = None;
                        let what = "the evaluator";
                        return Poll::Ready(match result {
                            Ok(code) => format!("{what} stopped by itself with code {code}"),
                            Err(error) => ended(what, Err(error)),
                        });
                    }
                }
            }
            if let Some(slot) = schedule.as_mut() {
                if let Some(handle) = slot.as_mut() {
                    if let Poll::Ready(result) = Pin::new(handle).poll(cx) {
                        **slot = None;
                        return Poll::Ready(ended("the synthetic monitors' schedule", result));
                    }
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Stop every role in order, within the shutdown budget.
    pub async fn stop(self) {
        let deadline = Instant::now() + self.shutdown_timeout;
        self.stop_by(deadline).await;
    }

    /// Stop every role in order, by `deadline`.
    pub async fn stop_by(mut self, deadline: Instant) {
        let started = Instant::now();
        let budget = deadline.saturating_duration_since(started);
        let drain_deadline = started + budget.saturating_sub(AFTER_DRAIN).max(budget / 2);
        self.readiness.stopping();
        // The evaluator drains beside the listeners.
        if let Some(evaluator) = &self.evaluator {
            evaluator.begin_stop();
        }
        if let Some(schedule) = &self.schedule {
            schedule.begin_stop();
        }
        tracing::info!(
            budget_ms = budget.as_millis() as u64,
            "stopping: /readyz answers 503, and the listeners finish the requests in flight and \
             take no more"
        );
        let _ = self.stop_serving.send(true);
        let mut drained = true;
        for server in &mut self.servers {
            let Some(handle) = server.handle.take() else {
                continue;
            };
            let abort = handle.abort_handle();
            if tokio::time::timeout_at(drain_deadline, handle)
                .await
                .is_err()
            {
                abort.abort();
                drained = false;
                tracing::warn!(
                    listener = server.name,
                    "requests still open at the drain deadline end unanswered"
                );
            }
        }
        // A build cut short is taken up again by the next start's sweep once its lease ends.
        if let Some(sweep) = self.sweep.take() {
            sweep.abort();
        }
        if let Some(ingest) = self.ingest.take() {
            ingest
                .stop(deadline)
                .instrument(LogRole::Ingest.span())
                .await;
        }
        if let Some(scrapes) = self.scrapes.take() {
            scrapes
                .stop(deadline)
                .instrument(LogRole::Evaluator.span())
                .await;
        }
        if let Some(evaluator) = self.evaluator.take() {
            evaluator
                .stop(deadline)
                .instrument(LogRole::Evaluator.span())
                .await;
        }
        if let Some(schedule) = self.schedule.take() {
            schedule
                .stop(deadline)
                .instrument(LogRole::Evaluator.span())
                .await;
        }
        if let Some(pool) = self.pool.take() {
            if tokio::time::timeout_at(deadline, pool.close())
                .await
                .is_err()
            {
                tracing::warn!("PostgreSQL's connections did not close before the stop deadline");
            }
        }
        tracing::info!(
            drained,
            ms = started.elapsed().as_millis() as u64,
            "struct-server stopped"
        );
    }
}

fn ended(what: &str, result: Result<(), JoinError>) -> String {
    match result {
        Ok(()) => format!("{what} stopped by itself"),
        Err(error) if error.is_panic() => format!("{what} panicked"),
        Err(error) => format!("{what} ended: {error}"),
    }
}

async fn bind(address: SocketAddr, variable: &str) -> Result<TcpListener, StartError> {
    TcpListener::bind(address).await.map_err(|error| {
        StartError::Other(format!(
            "could not listen on {address} ({variable}): {error}"
        ))
    })
}

fn local_address(listener: &TcpListener) -> Result<SocketAddr, StartError> {
    listener
        .local_addr()
        .map_err(|error| StartError::Other(format!("a listener has no address: {error}")))
}

/// Serve `router` until the stop is asked for, then finish the requests in flight.
fn serve(
    name: &'static str,
    listener: TcpListener,
    router: Router,
    mut stopped: watch::Receiver<bool>,
) -> Server {
    let handle = tokio::spawn(
        async move {
            let stop = async move {
                let _ = stopped.wait_for(|stop| *stop).await;
            };
            if let Err(error) = axum::serve(listener, router)
                .with_graceful_shutdown(stop)
                .await
            {
                tracing::error!(listener = name, %error, "a listener failed");
            }
        }
        .instrument(LogRole::Server.span()),
    );
    Server {
        name,
        handle: Some(handle),
    }
}

/// The collector's host and port, for readiness.
fn collector_address(url: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    Some((host.to_string(), url.port_or_known_default()?))
}

/// The administrator key, made or taken at first start.
async fn admin_key(
    config: &Config,
    keys: &dyn KeyStore,
    clock: &dyn Clock,
) -> Result<(), StartError> {
    let source = match &config.admin_key_file {
        Some(file) => {
            let key = std::fs::read_to_string(file).map_err(|error| {
                StartError::Other(format!(
                    "{} {} could not be read: {error}",
                    config::ADMIN_KEY_FILE,
                    file.display()
                ))
            })?;
            AdminKeySource::Given(key)
        }
        None => {
            std::fs::create_dir_all(&config.data_dir).map_err(|error| {
                StartError::Other(format!(
                    "the data directory {} ({}) could not be made: {error}",
                    config.data_dir.display(),
                    config::DATA_DIR
                ))
            })?;
            AdminKeySource::WriteTo(config.admin_key_path())
        }
    };
    let outcome = ensure_admin_key(keys, clock, source)
        .await
        .map_err(|error| match &config.admin_key_file {
            Some(file) => StartError::Other(format!(
                "{} {}: {error}",
                config::ADMIN_KEY_FILE,
                file.display()
            )),
            None => StartError::Other(format!(
                "the administrator key could not be made ready: {error}"
            )),
        })?;
    match outcome {
        AdminKeyOutcome::AlreadyStored => tracing::info!("the administrator key is stored"),
        AdminKeyOutcome::StoredByAnotherServer => tracing::info!(
            "another copy of Struct stored the administrator key first, and wrote it to a file \
             in its own data directory"
        ),
        // The API logs these itself, with the file.
        AdminKeyOutcome::Created { .. }
        | AdminKeyOutcome::TakenFromFile { .. }
        | AdminKeyOutcome::Given { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_collector_is_checked_where_its_url_points() {
        assert_eq!(
            collector_address("http://127.0.0.1:4318"),
            Some(("127.0.0.1".to_string(), 4318))
        );
        assert_eq!(
            collector_address("https://collector.example.com"),
            Some(("collector.example.com".to_string(), 443))
        );
        assert_eq!(
            collector_address("http://[::1]:4318"),
            Some(("::1".to_string(), 4318))
        );
    }
}
