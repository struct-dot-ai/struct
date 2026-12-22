//! The runner: brings a database to the head of the migrations and keeps it there.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::authorities::Authorities;
use crate::client::{quote, ClickHouse, Connection, Error};
use crate::dedup;
use crate::lock::{self, LockError, LockSettings};
use crate::migrations::{self, Applied, Migration, PlanError};
use crate::statistics;

/// The table that records each applied migration.
pub const STATE_TABLE: &str = "struct_migrations";

/// Where the migrations go and how the runner behaves.
#[derive(Clone, Debug)]
pub struct Config {
    pub connection: Connection,
    /// The database Struct's tables live in; created if it doesn't exist.
    pub database: String,
    pub lock: LockSettings,
}

impl Config {
    /// A configuration with the default lock settings and a 30-minute statement timeout.
    pub fn new(endpoint: &str, user: &str, password: &str, database: &str) -> Config {
        Config {
            connection: Connection {
                endpoint: endpoint.to_string(),
                user: user.to_string(),
                password: password.to_string(),
                timeout: Duration::from_secs(1800),
            },
            database: database.to_string(),
            lock: LockSettings::default(),
        }
    }
}

/// Why the database couldn't be brought to the head.
#[derive(Debug)]
pub enum MigrateError {
    /// The configured database name isn't a plain identifier.
    BadDatabaseName(String),
    ClickHouse(Error),
    Lock(LockError),
    Plan(PlanError),
    /// A statement failed; the migration runs again from its first statement next time.
    Statement {
        migration: String,
        index: usize,
        total: usize,
        error: Error,
    },
    /// Asked to stop ([`Runner::migrate_unless`]) before the run finished. The lock is released,
    /// or was never taken; a migration stopped part-way runs again from its first statement next
    /// time.
    Stopped,
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrateError::BadDatabaseName(name) => write!(
                f,
                "{name:?} can't be a database name: use letters, digits and underscores"
            ),
            MigrateError::ClickHouse(error) => error.fmt(f),
            MigrateError::Lock(error) => error.fmt(f),
            MigrateError::Plan(error) => error.fmt(f),
            MigrateError::Statement {
                migration,
                index,
                total,
                error,
            } => write!(
                f,
                "migration {migration} failed at statement {index} of {total}; it runs again from \
                 its first statement next time: {error}"
            ),
            MigrateError::Stopped => write!(
                f,
                "asked to stop before the migrations finished; the migration lock is not held, and \
                 the next run carries on"
            ),
        }
    }
}

impl std::error::Error for MigrateError {}

impl From<Error> for MigrateError {
    fn from(error: Error) -> Self {
        MigrateError::ClickHouse(error)
    }
}

impl From<LockError> for MigrateError {
    fn from(error: LockError) -> Self {
        match error {
            LockError::Stopped => MigrateError::Stopped,
            error => MigrateError::Lock(error),
        }
    }
}

/// What a run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The migrations it applied, in order, such as `0001_baseline`.
    pub applied: Vec<String>,
    /// The tables it set the deduplication window on.
    pub deduplication_set: Vec<String>,
    /// The tables it switched automatic statistics off on.
    pub statistics_off: Vec<String>,
    /// The tables whose change failed or went unconfirmed: ClickHouse refused it, gave no answer
    /// in time, the reply was lost, or a gateway answered instead. Their automatic statistics may
    /// still be on (after a lost reply or a gateway's answer, ClickHouse may have applied the
    /// change); the run carries on, and the next run checks again.
    pub statistics_kept: Vec<String>,
}

/// Where a database stands, read without changing anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub applied: Vec<Applied>,
    /// The migrations still to apply, or why the database can't be brought to the head.
    pub pending: Result<Vec<String>, PlanError>,
    /// Who holds the migration lock, if anyone.
    pub lock_holder: Option<String>,
}

/// Applies the migrations to one database.
pub struct Runner {
    clickhouse: ClickHouse,
    database: String,
    lock: LockSettings,
    holder: String,
}

impl Runner {
    pub fn new(config: Config) -> Result<Runner, MigrateError> {
        if !valid_name(&config.database) {
            return Err(MigrateError::BadDatabaseName(config.database));
        }
        Ok(Runner {
            clickhouse: ClickHouse::new(config.connection)?,
            database: config.database,
            lock: config.lock,
            holder: holder(),
        })
    }

    /// This runner, its client trusting `authorities` as well as the public certificate
    /// authorities ([`ClickHouse::trusting`]).
    pub fn trusting(mut self, authorities: &Authorities) -> Result<Runner, MigrateError> {
        self.clickhouse = self.clickhouse.trusting(authorities)?;
        Ok(self)
    }

    /// Bring the database to the head: apply every migration it lacks, in order, under the lock,
    /// then make sure the tables writers insert into drop a retried insert; a database already at
    /// the head skips this and takes no lock. Then, outside the lock, make sure
    /// [`statistics::TABLES`] build no automatic statistics: a best-effort step whose failure is
    /// reported and never fails the run.
    pub async fn migrate(&self) -> Result<Report, MigrateError> {
        self.migrate_unless(&|| false).await
    }

    /// [`Runner::migrate`], stopping early once `stopped` returns true: while it waits for the
    /// lock, and before each statement it would send. A run that stops releases the lock and
    /// returns [`MigrateError::Stopped`], so a process asked to stop part-way leaves no lock behind
    /// for the next to wait on.
    pub async fn migrate_unless(
        &self,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<Report, MigrateError> {
        let built_in = migrations::all();
        self.prepare().await?;
        let pending =
            migrations::plan(&built_in, &self.applied().await?).map_err(MigrateError::Plan)?;
        if pending.is_empty()
            && dedup::missing(&self.clickhouse, &self.database)
                .await?
                .is_empty()
        {
            tracing::info!(
                database = self.database,
                "the telemetry schema is at its head"
            );
            let mut report = Report::default();
            self.switch_statistics_off(&mut report, stopped).await?;
            return Ok(report);
        }
        let lock = lock::acquire_unless(
            &self.clickhouse,
            &self.database,
            &self.holder,
            self.lock,
            stopped,
        )
        .await?;
        let result = self.migrate_locked(&built_in, &lock, stopped).await;
        let released = lock.release(&self.clickhouse).await;
        let mut report = result?;
        released?;
        self.switch_statistics_off(&mut report, stopped).await?;
        Ok(report)
    }

    /// Switch automatic statistics off on [`statistics::TABLES`] that still build them, without
    /// the lock: the change is the same however often or concurrently it is sent, and every run
    /// checks again. Statistics off only saves merge CPU, so any failure (a refusal, no answer
    /// within [`statistics::WAIT`], a lost reply or a gateway's error) is logged, and the run
    /// carries on. A failed check changes nothing and reports no table; a failed change reports
    /// its table in [`Report::statistics_kept`]. A stop ends it with
    /// [`MigrateError::Stopped`], abandoning a check or change still waiting for its answer.
    async fn switch_statistics_off(
        &self,
        report: &mut Report,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), MigrateError> {
        let missing = within_unless(
            statistics::missing(&self.clickhouse, &self.database),
            stopped,
        )
        .await?;
        let tables = match missing {
            Ok(Ok(tables)) => tables,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not check automatic statistics; the next start tries again");
                return Ok(());
            }
            Err(_) => {
                tracing::warn!(
                    "no answer while checking automatic statistics; the next start tries again"
                );
                return Ok(());
            }
        };
        for table in tables {
            if stopped() {
                return Err(MigrateError::Stopped);
            }
            let sent = within_unless(
                self.clickhouse
                    .execute(&statistics::statement(&self.database, &table), &[]),
                stopped,
            )
            .await?;
            let error = match sent {
                Ok(Ok(())) => {
                    report.statistics_off.push(table);
                    continue;
                }
                Ok(Err(error)) if statistics::unsupported(&error) => {
                    tracing::info!("this ClickHouse builds no automatic statistics");
                    break;
                }
                Ok(Err(error)) => error.to_string(),
                Err(_) => format!("no answer within {}s", statistics::WAIT.as_secs()),
            };
            tracing::warn!(
                table,
                error,
                "could not confirm automatic statistics were switched off; they may still be on, \
                 and the next start checks again"
            );
            report.statistics_kept.push(table);
        }
        if !report.statistics_off.is_empty() {
            tracing::info!(
                tables = report.statistics_off.join(", "),
                "switched automatic statistics off"
            );
        }
        Ok(())
    }

    async fn migrate_locked(
        &self,
        built_in: &[Migration],
        lock: &lock::Lock,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<Report, MigrateError> {
        // Read again under the lock: another process may have applied them while this one waited.
        let pending =
            migrations::plan(built_in, &self.applied().await?).map_err(MigrateError::Plan)?;
        let mut report = Report::default();
        for migration in pending {
            self.apply(&migration, lock, stopped).await?;
            report.applied.push(migration.to_string());
        }
        for table in dedup::missing(&self.clickhouse, &self.database).await? {
            if stopped() {
                return Err(MigrateError::Stopped);
            }
            lock.check(&self.clickhouse).await?;
            self.clickhouse
                .execute(&dedup::statement(&self.database, &table), &[])
                .await?;
            report.deduplication_set.push(table);
        }
        if !report.deduplication_set.is_empty() {
            tracing::info!(
                tables = report.deduplication_set.join(", "),
                window = dedup::WINDOW,
                "set the deduplication window"
            );
        }
        Ok(report)
    }

    async fn apply(
        &self,
        migration: &Migration,
        lock: &lock::Lock,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), MigrateError> {
        let statements = migration.statements(&self.database);
        let total = statements.len();
        tracing::info!(%migration, statements = total, "applying a migration");
        let started = Instant::now();
        for (index, statement) in statements.iter().enumerate() {
            if stopped() {
                tracing::info!(
                    %migration,
                    statement = index + 1,
                    total,
                    "asked to stop; the migration runs again from its first statement next time"
                );
                return Err(MigrateError::Stopped);
            }
            lock.check(&self.clickhouse).await?;
            self.clickhouse
                .execute(statement, &[])
                .await
                .map_err(|error| MigrateError::Statement {
                    migration: migration.to_string(),
                    index: index + 1,
                    total,
                    error,
                })?;
        }
        lock.check(&self.clickhouse).await?;
        self.clickhouse
            .execute(
                &format!(
                    "INSERT INTO {}.{STATE_TABLE} (version, name, checksum, applied_by) \
                     VALUES ({}, {}, {}, {})",
                    self.database,
                    migration.version,
                    quote(migration.name),
                    quote(&migration.checksum()),
                    quote(&self.holder)
                ),
                &[("async_insert", "0")],
            )
            .await?;
        tracing::info!(%migration, ms = started.elapsed().as_millis() as u64, "applied a migration");
        Ok(())
    }

    /// Create the database and the state table if they don't exist.
    async fn prepare(&self) -> Result<(), MigrateError> {
        #[derive(Deserialize)]
        struct Count {
            n: u64,
        }
        let exists: Vec<Count> = self
            .clickhouse
            .rows(
                &format!(
                    "SELECT count() AS n FROM system.databases WHERE name = {}",
                    quote(&self.database)
                ),
                &[],
            )
            .await?;
        if exists.first().map(|row| row.n) != Some(1) {
            tracing::info!(database = self.database, "creating the database");
            self.clickhouse
                .execute(
                    &format!("CREATE DATABASE IF NOT EXISTS {}", self.database),
                    &[],
                )
                .await?;
        }
        self.clickhouse
            .execute(
                &format!(
                    "CREATE TABLE IF NOT EXISTS {}.{STATE_TABLE} (\
                     version UInt32, name String, checksum String, \
                     applied_at DateTime64(3, 'UTC') DEFAULT now64(3), applied_by String) \
                     ENGINE = MergeTree ORDER BY version",
                    self.database
                ),
                &[],
            )
            .await?;
        Ok(())
    }

    /// What the database records as applied. A migration recorded twice (its record sent again)
    /// appears twice; [`migrations::plan`] refuses any record whose checksum differs.
    async fn applied(&self) -> Result<Vec<Applied>, MigrateError> {
        let rows: Vec<Applied> = self
            .clickhouse
            .rows(
                &format!(
                    "SELECT version, name, checksum FROM {}.{STATE_TABLE} ORDER BY version",
                    self.database
                ),
                &[("select_sequential_consistency", "1")],
            )
            .await?;
        Ok(rows)
    }

    /// Drop a migration lock left behind by `holder`, a process that is gone (the holder a
    /// timeout names, or [`Status::lock_holder`]). `false` when the lock isn't `holder`'s: it is
    /// free, or another process holds it now. Never unlock a process that may still be running.
    pub async fn unlock(&self, holder: &str) -> Result<bool, MigrateError> {
        Ok(lock::unlock(&self.clickhouse, &self.database, holder).await?)
    }

    /// Where the database stands; changes nothing.
    pub async fn status(&self) -> Result<Status, MigrateError> {
        #[derive(Deserialize)]
        struct Exists {
            name: String,
            comment: String,
        }
        let tables: Vec<Exists> = self
            .clickhouse
            .rows(
                &format!(
                    "SELECT name, comment FROM system.tables WHERE database = {} AND name IN ({}, {})",
                    quote(&self.database),
                    quote(STATE_TABLE),
                    quote(lock::TABLE)
                ),
                &[],
            )
            .await?;
        let applied = if tables.iter().any(|t| t.name == STATE_TABLE) {
            self.applied().await?
        } else {
            Vec::new()
        };
        let pending = migrations::plan(&migrations::all(), &applied)
            .map(|pending| pending.iter().map(ToString::to_string).collect());
        let lock_holder = tables
            .into_iter()
            .find(|t| t.name == lock::TABLE)
            .map(|t| t.comment);
        Ok(Status {
            applied,
            pending,
            lock_holder,
        })
    }
}

/// Letters, digits and underscores, not starting with a digit.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Who this process is, for the lock and the state table: host, process and start time.
fn holder() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown-host".into());
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    // Two processes must never share a holder: the lock is whoever's name is on it.
    let nonce = RandomState::new().build_hasher().finish();
    format!(
        "host={host} pid={} started_ms={started} id={nonce:016x} struct-telemetry={}",
        std::process::id(),
        env!("CARGO_PKG_VERSION")
    )
}

/// `work`'s output, or `Err(Elapsed)` once [`statistics::WAIT`] passes without it. A stop asked
/// for meanwhile abandons it at once with [`MigrateError::Stopped`]: only for work that is safe to
/// drop part-way.
async fn within_unless<T>(
    work: impl std::future::Future<Output = T>,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<Result<T, tokio::time::error::Elapsed>, MigrateError> {
    const LOOK: std::time::Duration = std::time::Duration::from_millis(50);
    let deadline = tokio::time::Instant::now() + statistics::WAIT;
    let mut work = std::pin::pin!(tokio::time::timeout_at(deadline, work));
    loop {
        if stopped() {
            return Err(MigrateError::Stopped);
        }
        if let Ok(done) = tokio::time::timeout(LOOK, &mut work).await {
            return Ok(done);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_name_is_a_plain_identifier() {
        for good in ["default", "struct", "telemetry_2", "_x"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", "2nd", "a-b", "a.b", "a b", "a`b", "default; DROP"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_bad_database_name_is_refused_before_anything_is_sent() {
        let config = Config::new("http://localhost:1", "u", "p", "a;b");
        assert!(matches!(
            Runner::new(config),
            Err(MigrateError::BadDatabaseName(_))
        ));
    }

    #[test]
    fn the_holder_names_its_process_and_is_unique() {
        let (one, two) = (holder(), holder());
        assert!(one.contains(&format!("pid={}", std::process::id())));
        assert_ne!(
            one, two,
            "two runners in one process still hold the lock apart"
        );
    }
}
