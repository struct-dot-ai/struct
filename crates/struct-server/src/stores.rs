//! The two databases, brought to head before any role runs.
//!
//! 1. **PostgreSQL**: connect, waiting up to `STRUCT_STORE_WAIT_SECONDS` while it does not answer,
//!    then apply struct-store's migrations to the configured schema.
//! 2. **ClickHouse**: apply struct-telemetry's table definitions to the configured database,
//!    waiting the same way while it cannot be reached.
//!
//! Both are safe when several copies of the server start together: struct-store's migrations
//! take a transaction-level lock in PostgreSQL, and struct-telemetry's runner takes a lock table
//! in ClickHouse, so one copy applies what is pending and the others find it done. A store that
//! answers but refuses (a wrong password, a database that does not exist, a migration that fails)
//! stops the start at once; only a store that does not answer is waited for. A ClickHouse whose
//! TLS certificate is refused stops it at once too, since waiting doesn't change a certificate.
//! Every failure says what was tried, and why, and never a password.
//!
//! **A held lock.** A start waits up to `STRUCT_MIGRATION_LOCK_WAIT_SECONDS` while another process
//! holds a database's migration lock, then gives up. PostgreSQL frees its lock when the holder's
//! session ends, so it never outlives a process. ClickHouse's lock is a table that stays when its
//! holder dies part-way: the error then names the holder, says since when it holds the lock, and
//! gives the command that clears it, `struct-server migrate --unlock '<holder>'`. Nothing clears
//! a lock by itself, since another copy may be starting at the same moment and still hold it.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use sqlx::postgres::{PgConnection, PgPoolOptions};
use sqlx::{Connection, PgPool};
use struct_api::store::KeyStore;
use struct_store::{MigrateOptions, PgKeyStore};
use tokio::sync::watch;

use struct_telemetry::ProbeError;

use crate::config::{self, Config};

/// Whether a stop has been asked for: start-up's waits watch it, so a signal that comes while a
/// store does not answer, or while another process holds a migration lock, ends the start at
/// once. Nothing that is changing a database is cut short.
#[derive(Clone, Debug)]
pub struct Stopping {
    stopped: Option<watch::Receiver<bool>>,
    /// When the stop was asked for, and how long after it start-up may take to return.
    deadline: Option<(Arc<Mutex<Option<Instant>>>, Duration)>,
}

impl Stopping {
    /// Set when `stopped` holds `true`.
    pub fn new(stopped: watch::Receiver<bool>) -> Stopping {
        Stopping {
            stopped: Some(stopped),
            deadline: None,
        }
    }

    /// Set when `stopped` holds `true`, after `asked_at` records when; start-up then returns
    /// within `budget` of that moment.
    pub fn within(
        stopped: watch::Receiver<bool>,
        asked_at: Arc<Mutex<Option<Instant>>>,
        budget: Duration,
    ) -> Stopping {
        Stopping {
            stopped: Some(stopped),
            deadline: Some((asked_at, budget)),
        }
    }

    /// Never set; for tests.
    pub fn never() -> Stopping {
        Stopping {
            stopped: None,
            deadline: None,
        }
    }

    pub fn is_set(&self) -> bool {
        self.stopped
            .as_ref()
            .is_some_and(|stopped| *stopped.borrow())
    }

    /// Resolves once a stop was asked for and start-up's time after it has run out; never
    /// without a [`Stopping::within`] budget.
    pub async fn out_of_time(&self) {
        self.wait().await;
        match &self.deadline {
            Some((asked_at, budget)) => {
                let asked = asked_at
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .unwrap_or_else(Instant::now);
                tokio::time::sleep_until((asked + *budget).into()).await;
            }
            None => std::future::pending().await,
        }
    }

    /// Resolves once a stop is asked for; never, for [`Stopping::never`].
    pub async fn wait(&self) {
        match &self.stopped {
            Some(stopped) => {
                let mut stopped = stopped.clone();
                if stopped.wait_for(|stop| *stop).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            None => std::future::pending().await,
        }
    }

    /// `Err(Stopped)` once a stop is asked for.
    pub fn check(&self) -> Result<(), StartError> {
        if self.is_set() {
            Err(StartError::Stopped)
        } else {
            Ok(())
        }
    }
}

/// Run `work` unless a stop is asked for first. Only for work that is safe to drop part-way.
async fn unless_stopped<T>(
    stopping: &Stopping,
    work: impl Future<Output = Result<T, StartError>>,
) -> Result<T, StartError> {
    tokio::select! {
        biased;
        () = stopping.wait() => Err(StartError::Stopped),
        done = work => done,
    }
}

/// Why the server could not start.
#[derive(Debug)]
pub enum StartError {
    /// A stop was asked for before the start finished; not a failure.
    Stopped,
    /// PostgreSQL did not answer for the whole wait.
    PostgresUnreachable {
        target: String,
        attempts: u32,
        waited: Duration,
        last: String,
    },
    /// PostgreSQL answered but refused the connection.
    PostgresRefused { target: String, error: String },
    PostgresMigrations {
        schema: String,
        target: String,
        error: String,
    },
    /// ClickHouse could not be reached for the whole wait.
    ClickHouseUnreachable {
        url: String,
        database: String,
        user: String,
        attempts: u32,
        waited: Duration,
        last: String,
    },
    ClickHouseMigrations {
        url: String,
        database: String,
        error: String,
    },
    /// ClickHouse's TLS certificate was refused, which waiting doesn't change.
    ClickHouseCertificate {
        url: String,
        /// `STRUCT_CLICKHOUSE_CA_FILE`, when it names one.
        ca_file: Option<PathBuf>,
        /// What the connection said, each cause in turn.
        error: String,
    },
    /// Another process held ClickHouse's migration lock for the whole wait.
    ClickHouseLocked {
        url: String,
        database: String,
        holder: String,
        /// When the lock was taken, as ClickHouse recorded it, if it could still be read.
        since: Option<String>,
        waited: Duration,
    },
    /// The role asked for runs nothing in this build; not a failure.
    NothingToRun(String),
    /// Anything else, already in plain words.
    Other(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::PostgresUnreachable {
                target,
                attempts,
                waited,
                last,
            } => write!(
                f,
                "PostgreSQL did not answer: tried {target} ({}) {} over {}s; the last attempt \
                 said: {last}",
                config::POSTGRES_URL,
                counted(*attempts),
                waited.as_secs()
            ),
            StartError::PostgresRefused { target, error } => write!(
                f,
                "PostgreSQL at {target} ({}) refused the connection: {error}",
                config::POSTGRES_URL
            ),
            StartError::PostgresMigrations {
                schema,
                target,
                error,
            } => write!(
                f,
                "the PostgreSQL schema {schema:?} at {target} could not be brought to head: {error}"
            ),
            StartError::ClickHouseUnreachable {
                url,
                database,
                user,
                attempts,
                waited,
                last,
            } => write!(
                f,
                "ClickHouse did not answer: tried {url} ({}), database {database}, user {user}, \
                 {} over {}s; the last attempt said: {last}",
                config::CLICKHOUSE_URL,
                counted(*attempts),
                waited.as_secs()
            ),
            StartError::ClickHouseMigrations {
                url,
                database,
                error,
            } => write!(
                f,
                "the ClickHouse database {database} at {url} could not be brought to head: {error}"
            ),
            StartError::ClickHouseCertificate {
                url,
                ca_file,
                error,
            } => {
                write!(
                    f,
                    "ClickHouse's TLS certificate was refused, which waiting does not change: \
                     tried {url} ({}), and the connection said: {error}. ",
                    config::CLICKHOUSE_URL
                )?;
                match ca_file {
                    None => write!(
                        f,
                        "Struct checks it against the public certificate authorities only; for a \
                         certificate a private authority signed, name a PEM file of that \
                         authority in {}",
                        config::CLICKHOUSE_CA_FILE
                    ),
                    Some(path) => write!(
                        f,
                        "Struct checks it against the public certificate authorities and those in \
                         {} ({})",
                        path.display(),
                        config::CLICKHOUSE_CA_FILE
                    ),
                }
            }
            StartError::ClickHouseLocked {
                url,
                database,
                holder,
                since,
                waited,
            } => write!(
                f,
                "another process holds the migration lock of the ClickHouse database {database} \
                 at {url}{}, and this start gave up after waiting {}s ({}). The holder: {holder}. \
                 If that process is gone, clear the lock with: {}",
                since
                    .as_deref()
                    .map(|since| format!(", since {since}"))
                    .unwrap_or_default(),
                waited.as_secs(),
                config::MIGRATION_LOCK_WAIT_SECONDS,
                unlock_command(holder)
            ),
            StartError::Stopped => f.write_str("a stop was asked for before the start finished"),
            StartError::NothingToRun(message) | StartError::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for StartError {}

/// The command that clears a ClickHouse migration lock left by `holder`, quoted for a shell.
pub fn unlock_command(holder: &str) -> String {
    format!(
        "struct-server migrate --unlock '{}'",
        holder.replace('\'', "'\\''")
    )
}

/// "1 attempt", "2 attempts".
fn counted(attempts: u32) -> String {
    if attempts == 1 {
        "1 attempt".to_string()
    } else {
        format!("{attempts} attempts")
    }
}

/// PostgreSQL at head: the key store over it, and the pool to close at the end.
pub struct Postgres {
    pub keys: Arc<dyn KeyStore>,
    pub pool: Option<PgPool>,
}

/// What start-up brings to head before any role runs. [`RealStores`] talks to PostgreSQL and
/// ClickHouse; tests give fakes.
pub trait Stores: Send {
    /// Connect to PostgreSQL and bring its schema to head.
    fn postgres(
        &mut self,
        stopping: &Stopping,
    ) -> impl Future<Output = Result<Postgres, StartError>> + Send;

    /// Bring ClickHouse's database to head.
    fn clickhouse(
        &mut self,
        stopping: &Stopping,
    ) -> impl Future<Output = Result<(), StartError>> + Send;
}

/// The stores the settings name.
pub struct RealStores {
    config: Config,
}

impl RealStores {
    pub fn new(config: &Config) -> RealStores {
        RealStores {
            config: config.clone(),
        }
    }
}

impl Stores for RealStores {
    async fn postgres(&mut self, stopping: &Stopping) -> Result<Postgres, StartError> {
        let pool = unless_stopped(
            stopping,
            connect_postgres(&self.config.postgres, self.config.store_wait),
        )
        .await?;
        // A migration run dropped part-way rolls back and frees its lock: it may be cut short.
        unless_stopped(
            stopping,
            migrate_postgres(
                &pool,
                &self.config.postgres,
                self.config.migration_lock_wait,
            ),
        )
        .await?;
        Ok(Postgres {
            keys: Arc::new(PgKeyStore::new(
                pool.clone(),
                self.config.postgres.schema.clone(),
            )),
            pool: Some(pool),
        })
    }

    async fn clickhouse(&mut self, stopping: &Stopping) -> Result<(), StartError> {
        migrate_clickhouse(
            &self.config.clickhouse,
            self.config.store_wait,
            self.config.migration_lock_wait,
            stopping,
        )
        .await
    }
}

/// The pause before the next attempt: doubling from half a second, at most 5 seconds, and never
/// past the end of the wait.
fn pause(attempt: u32, left: Duration) -> Duration {
    let doubling = Duration::from_millis(500) * 2u32.saturating_pow(attempt.saturating_sub(1));
    doubling.min(Duration::from_secs(5)).min(left)
}

/// Whether a failed connection is PostgreSQL not answering yet, worth waiting for, rather than an
/// answer that will not change.
fn postgres_not_answering(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        // The server is starting, shutting down, or out of connections for now.
        sqlx::Error::Database(error) => {
            matches!(error.code().as_deref(), Some("57P03" | "57P01" | "53300"))
        }
        _ => false,
    }
}

/// The longest one connection attempt may take, however long the wait.
const CONNECT_ATTEMPT: Duration = Duration::from_secs(10);

/// A pool on the configured PostgreSQL, once it answers.
///
/// Each attempt is one connection of its own, so a refusal is seen at once and named as it is;
/// sqlx's pool would retry a refused connection itself until its own timeout and report only that
/// it timed out. Once one connects, the pool opens its connections as they are needed.
pub async fn connect_postgres(
    postgres: &config::Postgres,
    wait: Duration,
) -> Result<PgPool, StartError> {
    let options = struct_store::connect_options(postgres.url.expose())
        .map_err(|error| StartError::Other(format!("{}: {error}", config::POSTGRES_URL)))?;
    let started = Instant::now();
    let mut attempts = 0;
    loop {
        attempts += 1;
        let left = wait.saturating_sub(started.elapsed());
        let limit = left.clamp(Duration::from_secs(1), CONNECT_ATTEMPT);
        let error = match tokio::time::timeout(limit, PgConnection::connect_with(&options)).await {
            Ok(Ok(connection)) => {
                let _ = connection.close().await;
                tracing::info!(
                    target = %postgres.target,
                    attempts,
                    "connected to PostgreSQL"
                );
                return Ok(PgPoolOptions::new()
                    .max_connections(postgres.connections)
                    .acquire_timeout(CONNECT_ATTEMPT)
                    .connect_lazy_with(options));
            }
            Ok(Err(error)) if !postgres_not_answering(&error) => {
                return Err(StartError::PostgresRefused {
                    target: postgres.target.clone(),
                    error: error.to_string(),
                });
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!("no answer within {}s", limit.as_secs()),
        };
        let waited = started.elapsed();
        if waited >= wait {
            return Err(StartError::PostgresUnreachable {
                target: postgres.target.clone(),
                attempts,
                waited,
                last: error,
            });
        }
        let next = pause(attempts, wait - waited);
        tracing::warn!(
            target = %postgres.target,
            attempt = attempts,
            error = %error,
            retry_in_ms = next.as_millis() as u64,
            "PostgreSQL does not answer yet"
        );
        tokio::time::sleep(next).await;
    }
}

/// struct-store's migrations, applied to the configured schema.
pub async fn migrate_postgres(
    pool: &PgPool,
    postgres: &config::Postgres,
    lock_wait: Duration,
) -> Result<(), StartError> {
    let started = Instant::now();
    let options = MigrateOptions {
        lock_wait,
        ..MigrateOptions::default()
    };
    let report = struct_store::migrate(pool, &postgres.schema, &options)
        .await
        .map_err(|error| StartError::PostgresMigrations {
            schema: postgres.schema.name().to_string(),
            target: postgres.target.clone(),
            error: match error {
                struct_store::MigrateError::LockWait { waited, .. } => format!(
                    "another process held its migration lock for all of {}s ({}); PostgreSQL \
                     frees that lock when the process's session ends, so start again once it has \
                     finished",
                    waited.as_secs(),
                    config::MIGRATION_LOCK_WAIT_SECONDS
                ),
                other => other.to_string(),
            },
        })?;
    let at = struct_store::MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0);
    tracing::info!(
        schema = postgres.schema.name(),
        applied = ?report.applied,
        already_applied = report.already_applied,
        version = at,
        ms = started.elapsed().as_millis() as u64,
        "PostgreSQL is at head"
    );
    Ok(())
}

/// Whether a migration failed only because ClickHouse did not answer, or a gateway in front of it
/// answered instead: worth trying again with the same runner, whose lock, if it took one and could
/// not let it go, is still its own.
fn transient(error: &struct_telemetry::MigrateError) -> bool {
    use struct_telemetry::{LockError, MigrateError};
    match error {
        MigrateError::ClickHouse(error)
        | MigrateError::Lock(LockError::ClickHouse(error))
        | MigrateError::Statement { error, .. } => error.unanswered(),
        _ => false,
    }
}

/// struct-telemetry's tables, applied to the configured database.
///
/// Each attempt first asks ClickHouse a question with a short timeout, so an endpoint that takes
/// the connection and never answers is given up on when the wait ends; the migration itself may
/// then take as long as it needs. An attempt whose TLS handshake refuses ClickHouse's certificate
/// ends the start at once, saying why; any other attempt that gets no answer is told with its
/// causes. While another process holds the migration lock, this waits for it here, where a stop
/// may end the wait, rather than inside the runner, where it could not.
pub async fn migrate_clickhouse(
    clickhouse: &config::ClickHouse,
    wait: Duration,
    lock_wait: Duration,
    stopping: &Stopping,
) -> Result<(), StartError> {
    let mut settings = runner_config(clickhouse);
    settings.lock.wait = lock_wait;
    let runner = runner(clickhouse, settings)?;
    let probe = clickhouse_client(clickhouse, CONNECT_ATTEMPT).map_err(|error| {
        StartError::ClickHouseMigrations {
            url: clickhouse.url.clone(),
            database: clickhouse.database.clone(),
            error: error.to_string(),
        }
    })?;
    let started = Instant::now();
    let mut attempts = 0;
    let mut may_hold_lock = false;
    let result: Result<(), StartError> = async {
        loop {
            stopping.check()?;
            attempts += 1;
            let left = wait.saturating_sub(started.elapsed());
            let limit = left.clamp(Duration::from_secs(1), CONNECT_ATTEMPT);
            let asked = unless_stopped(stopping, async {
                Ok(tokio::time::timeout(limit, probe.probe()).await)
            })
            .await?;
            let error = match asked {
                Ok(Ok(())) => {
                    wait_for_lock(&runner, clickhouse, lock_wait, stopping).await?;
                    // Asked to stop, the runner gives up its wait or stops before its next statement
                    // and releases the lock, so a stop never leaves one behind.
                    match runner.migrate_unless(&|| stopping.is_set()).await {
                        Ok(report) => {
                            tracing::info!(
                                url = %clickhouse.url,
                                database = %clickhouse.database,
                                applied = ?report.applied,
                                deduplication_set = report.deduplication_set.len(),
                                statistics_off = report.statistics_off.len(),
                                statistics_kept = report.statistics_kept.len(),
                                attempts,
                                ms = started.elapsed().as_millis() as u64,
                                "ClickHouse is at head"
                            );
                            return Ok(());
                        }
                        Err(struct_telemetry::MigrateError::Lock(
                            struct_telemetry::LockError::Timeout { holder, waited },
                        )) => {
                            return Err(StartError::ClickHouseLocked {
                                url: clickhouse.url.clone(),
                                database: clickhouse.database.clone(),
                                holder,
                                since: lock_since(clickhouse).await,
                                waited,
                            });
                        }
                        Err(struct_telemetry::MigrateError::Stopped) => {
                            return Err(StartError::Stopped)
                        }
                        Err(error) if transient(&error) => {
                            may_hold_lock = true;
                            error.to_string()
                        }
                        Err(error) => {
                            return Err(StartError::ClickHouseMigrations {
                                url: clickhouse.url.clone(),
                                database: clickhouse.database.clone(),
                                error: error.to_string(),
                            })
                        }
                    }
                }
                Ok(Err(ProbeError::Unanswered(unanswered))) if unanswered.certificate_refused => {
                    return Err(StartError::ClickHouseCertificate {
                        url: clickhouse.url.clone(),
                        ca_file: clickhouse.ca_file.clone(),
                        error: unanswered.causes,
                    })
                }
                Ok(Err(ProbeError::Unanswered(unanswered))) => unanswered.causes,
                Ok(Err(ProbeError::Answered(error))) if error.unanswered() => error.to_string(),
                Ok(Err(ProbeError::Answered(error))) => {
                    return Err(StartError::ClickHouseMigrations {
                        url: clickhouse.url.clone(),
                        database: clickhouse.database.clone(),
                        error: error.to_string(),
                    })
                }
                Err(_) => format!("no answer within {}s", limit.as_secs()),
            };
            let waited = started.elapsed();
            if waited >= wait {
                return Err(StartError::ClickHouseUnreachable {
                    url: clickhouse.url.clone(),
                    database: clickhouse.database.clone(),
                    user: clickhouse.user.clone(),
                    attempts,
                    waited,
                    last: error,
                });
            }
            let next = pause(attempts, wait - waited);
            tracing::warn!(
                url = %clickhouse.url,
                attempt = attempts,
                error = %error,
                retry_in_ms = next.as_millis() as u64,
                "ClickHouse does not answer yet"
            );
            unless_stopped(stopping, async {
                tokio::time::sleep(next).await;
                Ok(())
            })
            .await?;
        }
    }
    .await;
    // An attempt whose lock's release went unanswered may have left this runner's lock; a start
    // that ends without another attempt drops it, if it is still this runner's, within a bound
    // and before a stop's deadline.
    if result.is_err() && may_hold_lock {
        let dropped = tokio::select! {
            dropped = tokio::time::timeout(CONNECT_ATTEMPT, runner.unlock(runner.holder())) => {
                matches!(dropped, Ok(Ok(true)))
            }
            () = stopping.out_of_time() => false,
        };
        tracing::info!(
            url = %clickhouse.url,
            dropped,
            "dropping this start's own ClickHouse migration lock, if it is still there"
        );
    }
    result
}

/// While another process holds ClickHouse's migration lock, wait here, a stop ending the wait,
/// for up to `lock_wait`; then say who holds it. The runner waits again should the lock be taken
/// between this look and its own.
async fn wait_for_lock(
    runner: &struct_telemetry::Runner,
    clickhouse: &config::ClickHouse,
    lock_wait: Duration,
    stopping: &Stopping,
) -> Result<(), StartError> {
    let started = Instant::now();
    let mut said = false;
    loop {
        let holder = match runner.status().await {
            Ok(status) => status.lock_holder,
            // Read again by the migration, which says what is wrong.
            Err(_) => return Ok(()),
        };
        // This runner's own lock, left by an attempt whose last replies were lost, is taken
        // over or dropped by the runner itself.
        let Some(holder) = holder.filter(|holder| holder != runner.holder()) else {
            return Ok(());
        };
        let waited = started.elapsed();
        if waited >= lock_wait {
            return Err(StartError::ClickHouseLocked {
                url: clickhouse.url.clone(),
                database: clickhouse.database.clone(),
                holder,
                since: lock_since(clickhouse).await,
                waited,
            });
        }
        if !said {
            tracing::info!(holder = %holder, "waiting for the ClickHouse migration lock");
            said = true;
        }
        unless_stopped(stopping, async {
            tokio::time::sleep(Duration::from_secs(1).min(lock_wait - waited)).await;
            Ok(())
        })
        .await?;
    }
}

/// A ClickHouse client for the server's own statements, each answered within `timeout`, trusting
/// `STRUCT_CLICKHOUSE_CA_FILE`'s certificate authorities as well as the public ones.
fn clickhouse_client(
    clickhouse: &config::ClickHouse,
    timeout: Duration,
) -> Result<struct_telemetry::ClickHouse, struct_telemetry::Error> {
    struct_telemetry::ClickHouse::new(struct_telemetry::Connection {
        endpoint: clickhouse.url.clone(),
        user: clickhouse.user.clone(),
        password: clickhouse.password.expose().to_string(),
        timeout,
    })?
    .trusting(&clickhouse.authorities)
}

/// The runner's settings for the configured ClickHouse.
fn runner_config(clickhouse: &config::ClickHouse) -> struct_telemetry::Config {
    struct_telemetry::Config::new(
        &clickhouse.url,
        &clickhouse.user,
        clickhouse.password.expose(),
        &clickhouse.database,
    )
}

/// The runner, trusting `STRUCT_CLICKHOUSE_CA_FILE`'s certificate authorities as well as the
/// public ones.
fn runner(
    clickhouse: &config::ClickHouse,
    settings: struct_telemetry::Config,
) -> Result<struct_telemetry::Runner, StartError> {
    struct_telemetry::Runner::new(settings)
        .and_then(|runner| runner.trusting(&clickhouse.authorities))
        .map_err(|error| StartError::ClickHouseMigrations {
            url: clickhouse.url.clone(),
            database: clickhouse.database.clone(),
            error: error.to_string(),
        })
}

/// When the migration lock table was made, in UTC, if it is there and can be read.
async fn lock_since(clickhouse: &config::ClickHouse) -> Option<String> {
    let client = clickhouse_client(clickhouse, Duration::from_secs(10)).ok()?;
    let sql = format!(
        "SELECT formatDateTime(metadata_modification_time, '%Y-%m-%dT%H:%i:%SZ', 'UTC') AS since \
         FROM system.tables WHERE database = {} AND name = {}",
        struct_telemetry::client::quote(&clickhouse.database),
        struct_telemetry::client::quote(struct_telemetry::lock::TABLE)
    );
    let rows: Vec<serde_json::Value> = client.rows(&sql, &[]).await.ok()?;
    rows.first()?.get("since")?.as_str().map(str::to_string)
}

/// What `struct-server migrate --unlock` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unlocked {
    /// The lock was `holder`'s, and it is gone.
    Cleared,
    /// Nobody holds the lock.
    Free,
    /// Another process holds it now, not the one named.
    HeldBy(String),
}

/// Clear ClickHouse's migration lock if `holder` holds it. Never clears another holder's lock.
pub async fn unlock_clickhouse(
    clickhouse: &config::ClickHouse,
    holder: &str,
) -> Result<Unlocked, StartError> {
    let runner = runner(clickhouse, runner_config(clickhouse))?;
    let failed = |error: struct_telemetry::MigrateError| StartError::ClickHouseMigrations {
        url: clickhouse.url.clone(),
        database: clickhouse.database.clone(),
        error: error.to_string(),
    };
    if runner.unlock(holder).await.map_err(failed)? {
        return Ok(Unlocked::Cleared);
    }
    Ok(match runner.status().await.map_err(failed)?.lock_holder {
        None => Unlocked::Free,
        Some(other) => Unlocked::HeldBy(other),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn config(vars: &[(&str, &str)]) -> Config {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Config::from_vars(|name| vars.get(name).cloned()).unwrap()
    }

    /// A port nothing listens on: bound, then let go.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn a_migration_clickhouse_did_not_answer_is_tried_again_and_one_it_refused_is_not() {
        use struct_telemetry::{Error, LockError, MigrateError};
        let server = |code, status| Error::Server {
            code,
            name: None,
            status,
            message: String::new(),
        };
        let gateway = || server(None, 502);
        assert!(transient(&MigrateError::ClickHouse(gateway())));
        assert!(transient(&MigrateError::Lock(LockError::ClickHouse(
            server(None, 504)
        ))));
        assert!(transient(&MigrateError::Statement {
            migration: "0001_baseline".into(),
            index: 1,
            total: 2,
            error: Error::Transport("connection closed".into()),
        }));
        assert!(!transient(&MigrateError::ClickHouse(server(
            Some(497),
            500
        ))));
        assert!(!transient(&MigrateError::ClickHouse(server(None, 500))));
    }

    #[test]
    fn a_held_lock_names_its_holder_since_when_and_the_command_that_clears_it() {
        let holder = "host=box pid=7 started_ms=1 id=00ff struct-telemetry=0.1.0";
        let error = StartError::ClickHouseLocked {
            url: "http://127.0.0.1:8123".into(),
            database: "default".into(),
            holder: holder.into(),
            since: Some("2026-12-04T01:00:00Z".into()),
            waited: Duration::from_secs(300),
        };
        assert_eq!(
            error.to_string(),
            "another process holds the migration lock of the ClickHouse database default at \
             http://127.0.0.1:8123, since 2026-12-04T01:00:00Z, and this start gave up after \
             waiting 300s (STRUCT_MIGRATION_LOCK_WAIT_SECONDS). The holder: host=box pid=7 \
             started_ms=1 id=00ff struct-telemetry=0.1.0. If that process is gone, clear the lock \
             with: struct-server migrate --unlock 'host=box pid=7 started_ms=1 id=00ff \
             struct-telemetry=0.1.0'"
        );
        assert_eq!(
            unlock_command("it's"),
            "struct-server migrate --unlock 'it'\\''s'"
        );
    }

    #[tokio::test]
    async fn clickhouse_that_takes_the_connection_and_never_answers_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                held.push(connection);
            }
        });
        let config = config(&[
            (config::POSTGRES_URL, "postgresql://struct@127.0.0.1/struct"),
            (config::CLICKHOUSE_URL, &format!("http://127.0.0.1:{port}")),
            (config::STORE_WAIT_SECONDS, "2"),
        ]);
        let started = Instant::now();
        let error = migrate_clickhouse(
            &config.clickhouse,
            config.store_wait,
            config.migration_lock_wait,
            &Stopping::never(),
        )
        .await
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let message = error.to_string();
        assert!(
            message.starts_with("ClickHouse did not answer"),
            "{message}"
        );
        assert!(message.contains("no answer within"), "{message}");
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_for_postgresql_at_once() {
        let port = closed_port();
        let config = config(&[
            (
                config::POSTGRES_URL,
                &format!("postgresql://struct@127.0.0.1:{port}/struct"),
            ),
            (config::STORE_WAIT_SECONDS, "60"),
        ]);
        let (ask, asked) = watch::channel(false);
        let mut stores = RealStores::new(&config);
        let waiting = tokio::spawn(async move {
            let stopping = Stopping::new(asked);
            stores.postgres(&stopping).await.map(|_| ())
        });
        tokio::time::sleep(Duration::from_millis(700)).await;
        let asked_at = Instant::now();
        ask.send(true).unwrap();
        let result = waiting.await.unwrap();
        assert!(matches!(result, Err(StartError::Stopped)), "{result:?}");
        assert!(asked_at.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn the_pause_doubles_up_to_five_seconds_and_never_past_the_wait() {
        let left = Duration::from_secs(60);
        let pauses: Vec<u64> = (1..=6)
            .map(|attempt| pause(attempt, left).as_millis() as u64)
            .collect();
        assert_eq!(pauses, vec![500, 1000, 2000, 4000, 5000, 5000]);
        assert_eq!(
            pause(4, Duration::from_millis(300)),
            Duration::from_millis(300)
        );
    }

    #[tokio::test]
    async fn postgresql_that_does_not_answer_is_waited_for_then_named() {
        let port = closed_port();
        let config = config(&[
            (
                config::POSTGRES_URL,
                &format!("postgresql://struct:s3cret-pw@127.0.0.1:{port}/struct"),
            ),
            (config::STORE_WAIT_SECONDS, "1"),
        ]);
        let started = Instant::now();
        let error = connect_postgres(&config.postgres, config.store_wait)
            .await
            .unwrap_err();
        assert!(started.elapsed() >= Duration::from_secs(1));
        let message = error.to_string();
        assert!(
            message.starts_with(&format!(
                "PostgreSQL did not answer: tried 127.0.0.1:{port}, database struct, user struct \
                 (STRUCT_POSTGRES_URL) "
            )),
            "{message}"
        );
        assert!(!message.contains("s3cret-pw"), "{message}");
        let StartError::PostgresUnreachable { attempts, .. } = error else {
            panic!("{error:?}")
        };
        assert!(attempts >= 2, "{attempts}");
    }

    /// A certificate authority made for one test: its certificate and key.
    fn authority() -> (rcgen::Certificate, rcgen::KeyPair) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        (params.self_signed(&key).unwrap(), key)
    }

    /// `authority`'s certificate in a PEM file of its own.
    fn pem_file(authority: &rcgen::Certificate, name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("struct-server-stores-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, authority.pem()).unwrap();
        path
    }

    /// A stand-in ClickHouse over TLS on 127.0.0.1, its certificate signed by `signer`, answering
    /// `1` to whatever it is asked: its port.
    async fn clickhouse_over_tls(signer: &(rcgen::Certificate, rcgen::KeyPair)) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &signer.0, &signer.1)
            .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        );
        // The ring provider reqwest's rustls uses too; post-quantum key exchange doesn't matter to
        // a stand-in.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((connection, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // A client that refuses the certificate ends the handshake here.
                    let Ok(mut stream) = acceptor.accept(connection).await else {
                        return;
                    };
                    let mut request = [0u8; 65536];
                    let _ = stream.read(&mut request).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n1\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        port
    }

    async fn migrate_within(config: &Config, limit: Duration) -> StartError {
        tokio::time::timeout(
            limit,
            migrate_clickhouse(
                &config.clickhouse,
                config.store_wait,
                config.migration_lock_wait,
                &Stopping::never(),
            ),
        )
        .await
        .expect("the start ended within its limit")
        .unwrap_err()
    }

    #[tokio::test]
    async fn a_refused_certificate_stops_the_start_at_once_and_says_why() {
        let signer = authority();
        let port = clickhouse_over_tls(&signer).await;
        let url = format!("https://127.0.0.1:{port}");
        let without = config(&[
            (config::POSTGRES_URL, "postgresql://struct@127.0.0.1/struct"),
            (config::CLICKHOUSE_URL, &url),
            (config::STORE_WAIT_SECONDS, "60"),
        ]);
        let error = migrate_within(&without, Duration::from_secs(10)).await;
        assert!(
            matches!(error, StartError::ClickHouseCertificate { .. }),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(
            message.starts_with(&format!(
                "ClickHouse's TLS certificate was refused, which waiting does not change: tried \
                 {url} (STRUCT_CLICKHOUSE_URL), and the connection said: error sending request"
            )),
            "{message}"
        );
        assert!(
            message.contains("invalid peer certificate: UnknownIssuer. "),
            "{message}"
        );
        assert!(
            message.ends_with(
                "Struct checks it against the public certificate authorities only; for a \
                 certificate a private authority signed, name a PEM file of that authority in \
                 STRUCT_CLICKHOUSE_CA_FILE"
            ),
            "{message}"
        );

        // Another authority's file changes nothing, and the message names it.
        let other = pem_file(&authority().0, "other.pem");
        let with_other = config(&[
            (config::POSTGRES_URL, "postgresql://struct@127.0.0.1/struct"),
            (config::CLICKHOUSE_URL, &url),
            (config::CLICKHOUSE_CA_FILE, other.to_str().unwrap()),
            (config::STORE_WAIT_SECONDS, "60"),
        ]);
        let message = migrate_within(&with_other, Duration::from_secs(10))
            .await
            .to_string();
        assert!(
            message.ends_with(&format!(
                "Struct checks it against the public certificate authorities and those in {} \
                 (STRUCT_CLICKHOUSE_CA_FILE)",
                other.display()
            )),
            "{message}"
        );

        // The signer's file is trusted: the start gets past the handshake, to the stand-in's
        // answers, which are not a ClickHouse's.
        let signer_file = pem_file(&signer.0, "signer.pem");
        let trusted = config(&[
            (config::POSTGRES_URL, "postgresql://struct@127.0.0.1/struct"),
            (config::CLICKHOUSE_URL, &url),
            (config::CLICKHOUSE_CA_FILE, signer_file.to_str().unwrap()),
            (config::STORE_WAIT_SECONDS, "2"),
            (config::MIGRATION_LOCK_WAIT_SECONDS, "1"),
        ]);
        let error = migrate_within(&trusted, Duration::from_secs(20)).await;
        assert!(
            matches!(error, StartError::ClickHouseMigrations { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn clickhouse_that_does_not_answer_is_waited_for_then_named() {
        let port = closed_port();
        let config = config(&[
            (config::POSTGRES_URL, "postgresql://struct@127.0.0.1/struct"),
            (config::CLICKHOUSE_URL, &format!("http://127.0.0.1:{port}")),
            (config::CLICKHOUSE_PASSWORD, "ch-s3cret"),
            (config::STORE_WAIT_SECONDS, "1"),
        ]);
        let error = migrate_clickhouse(
            &config.clickhouse,
            config.store_wait,
            config.migration_lock_wait,
            &Stopping::never(),
        )
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with(&format!(
                "ClickHouse did not answer: tried http://127.0.0.1:{port} (STRUCT_CLICKHOUSE_URL), \
                 database default, user default, "
            )),
            "{message}"
        );
        assert!(!message.contains("ch-s3cret"), "{message}");
        // The last attempt's cause is told, not only that the request failed.
        assert!(
            message.contains("the last attempt said: error sending request: "),
            "{message}"
        );
        assert!(
            matches!(error, StartError::ClickHouseUnreachable { .. }),
            "{error:?}"
        );
    }
}
