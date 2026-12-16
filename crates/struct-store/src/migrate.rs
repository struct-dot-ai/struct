//! Bringing a schema to the migrations this build carries.
//!
//! Every pending migration runs in one transaction, which also holds the schema's migration lock
//! and records each migration in the schema's `_sqlx_migrations` ledger (sqlx's own layout, so
//! `sqlx migrate info` can read it). Either the schema reaches this build's last migration or
//! nothing of the run is kept.
//!
//! sqlx's own `Migrator::run` is not used because it does not work through PgBouncer in
//! transaction mode: its lock is a session advisory lock, its ledger is found through the
//! session's `search_path`, and its statements are named prepared statements. Here the lock is
//! the transaction's (`pg_try_advisory_xact_lock`), `search_path` and `lock_timeout` are the
//! transaction's (`set_config(..., true)`), every statement runs inside the transaction, and every
//! statement with parameters is unnamed (`persistent(false)`). Nothing is left on the connection
//! when the transaction ends, so the same code runs directly and through PgBouncer.
//!
//! Statements go through the `Executor` methods, whose futures are boxed and `Send`, rather than
//! the generic `execute`/`fetch_*` of sqlx's query types: rustc cannot prove the future of a
//! function holding those across an await `Send`, and `migrate` must run on a spawned task.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::time::{Duration, Instant};

use sqlx::migrate::{Migration, Migrator};
use sqlx::postgres::PgConnection;
use sqlx::{Executor, PgPool, Row};

use crate::schema::Schema;

/// Every migration this build carries, embedded from `migrations/` when the crate compiles.
///
/// A migration file runs as written, with `search_path` set to the schema; nothing in it is
/// substituted. Its names are therefore unqualified.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// How [`migrate`] behaves when the schema is busy or ahead of this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrateOptions {
    /// How long to wait while another process migrates the same schema. The wait polls, so it
    /// holds no connection between attempts.
    pub lock_wait: Duration,
    /// The longest one statement waits for a lock on a table (PostgreSQL's `lock_timeout`, for
    /// this transaction only). Past it the run fails and changes nothing, rather than queueing
    /// every query on that table behind it.
    pub lock_timeout: Duration,
    /// Start on a schema that a newer build has migrated further. Off by default: such a schema
    /// may hold changes this build does not understand. When the newer migrations only add
    /// things, as they should, turning it on lets an older copy start during a rolling upgrade.
    pub allow_newer_database: bool,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        MigrateOptions {
            lock_wait: Duration::from_secs(300),
            lock_timeout: Duration::from_secs(30),
            allow_newer_database: false,
        }
    }
}

/// What one run did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationReport {
    /// The versions this run applied, in order. Empty when the schema was already at this build's
    /// last migration.
    pub applied: Vec<i64>,
    /// How many of this build's migrations the schema had before the run.
    pub already_applied: usize,
    /// Versions the schema has that this build does not carry. Only ever non-empty with
    /// [`MigrateOptions::allow_newer_database`].
    pub newer: Vec<i64>,
}

#[derive(Debug)]
pub enum MigrateError {
    /// Another process held the schema's migration lock for all of [`MigrateOptions::lock_wait`].
    LockWait { schema: String, waited: Duration },
    /// The schema has migrations this build does not carry: a newer build migrated it.
    DatabaseIsNewer { versions: Vec<i64> },
    /// An applied migration's text is not this build's. Released migrations must never change.
    Changed { version: i64 },
    /// The ledger records a migration that failed part-way, which only another tool can leave.
    Dirty { version: i64 },
    /// The schema has a later migration but not this one.
    Missing { version: i64, after: i64 },
    /// A migration marked `-- no-transaction`. Every migration here runs in one transaction.
    NeedsNoTransaction { version: i64 },
    /// A migration failed. Nothing of this run was kept.
    Failed {
        version: i64,
        description: String,
        source: sqlx::Error,
    },
    /// PostgreSQL could not be reached or refused one of the runner's own statements.
    Database(sqlx::Error),
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrateError::LockWait { schema, waited } => write!(
                f,
                "another process is still migrating schema {schema:?} after {waited:?}"
            ),
            MigrateError::DatabaseIsNewer { versions } => write!(
                f,
                "the database has migrations this build does not have ({versions:?}): it was \
                 migrated by a newer build"
            ),
            MigrateError::Changed { version } => write!(
                f,
                "migration {version} in the database is not this build's migration {version}"
            ),
            MigrateError::Dirty { version } => {
                write!(f, "migration {version} failed part-way in an earlier run")
            }
            MigrateError::Missing { version, after } => write!(
                f,
                "migration {version} was never applied, but migration {after} was"
            ),
            MigrateError::NeedsNoTransaction { version } => write!(
                f,
                "migration {version} must run outside a transaction, which this runner does not do"
            ),
            MigrateError::Failed {
                version,
                description,
                source,
            } => write!(f, "migration {version} ({description}) failed: {source}"),
            MigrateError::Database(source) => write!(f, "{source}"),
        }
    }
}

impl std::error::Error for MigrateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MigrateError::Failed { source, .. } | MigrateError::Database(source) => Some(source),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for MigrateError {
    fn from(source: sqlx::Error) -> Self {
        MigrateError::Database(source)
    }
}

/// Bring `schema` to this build's last migration, creating the schema if it does not exist.
///
/// Safe to run at every start, by any number of processes at once: one applies what is pending
/// while the others wait for its lock and then find nothing to do.
pub async fn migrate(
    pool: &PgPool,
    schema: &Schema,
    options: &MigrateOptions,
) -> Result<MigrationReport, MigrateError> {
    let migrations: Vec<Migration> = MIGRATOR.iter().cloned().collect();
    migrate_with(pool, schema, options, &migrations).await
}

/// [`migrate`] with the given migrations instead of this build's; for tests.
#[doc(hidden)]
pub async fn migrate_with(
    pool: &PgPool,
    schema: &Schema,
    options: &MigrateOptions,
    migrations: &[Migration],
) -> Result<MigrationReport, MigrateError> {
    if let Some(m) = migrations.iter().find(|m| m.no_tx) {
        return Err(MigrateError::NeedsNoTransaction { version: m.version });
    }
    let started = Instant::now();
    let mut pause = Duration::from_millis(50);
    loop {
        let mut tx = pool.begin().await?;
        // Read committed, whatever the database's default: each statement after the lock must
        // see what the lock's last holder committed.
        (&mut *tx)
            .execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .await?;
        let locked: bool = (&mut *tx)
            .fetch_one(
                sqlx::query("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                    .persistent(false)
                    .bind(lock_key(schema)),
            )
            .await?
            .try_get(0)?;
        if locked {
            return match apply_locked(&mut tx, schema, options, migrations).await {
                Ok(report) => {
                    tx.commit().await?;
                    Ok(report)
                }
                Err(error) => {
                    // Ending the transaction ends its lock too; the error is what matters.
                    let _ = tx.rollback().await;
                    Err(error)
                }
            };
        }
        tx.rollback().await?;
        let waited = started.elapsed();
        if waited >= options.lock_wait {
            return Err(MigrateError::LockWait {
                schema: schema.name().to_string(),
                waited,
            });
        }
        tokio::time::sleep(pause.min(options.lock_wait - waited)).await;
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

/// The advisory lock's key, before hashing: one per schema, so installations in different
/// schemas of one database never wait for each other.
pub(crate) fn lock_key(schema: &Schema) -> String {
    format!("struct-store migrations {}", schema.name())
}

async fn apply_locked(
    conn: &mut PgConnection,
    schema: &Schema,
    options: &MigrateOptions,
    migrations: &[Migration],
) -> Result<MigrationReport, MigrateError> {
    let quoted = schema.quoted();
    // This schema, then the session's temporary schema. PostgreSQL searches pg_catalog first, and
    // pg_temp before everything unless the path names it: a temporary table left on a pooled
    // connection would otherwise capture an unqualified name in a migration. Both settings end
    // with the transaction.
    (&mut *conn)
        .execute(
            sqlx::query(
                "SELECT set_config('search_path', $1, true), set_config('lock_timeout', $2, true)",
            )
            .persistent(false)
            .bind(format!("{quoted}, pg_temp"))
            .bind(format!("{}ms", options.lock_timeout.as_millis())),
        )
        .await?;
    // A schema that exists is used as it is, so a role that may not create schemas can be given
    // one made for it.
    let exists: bool = (&mut *conn)
        .fetch_one(
            sqlx::query("SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)")
                .persistent(false)
                .bind(schema.name().to_string()),
        )
        .await?
        .try_get(0)?;
    if !exists {
        let create = format!("CREATE SCHEMA {quoted}");
        (&mut *conn)
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(create)))
            .await?;
    }
    // Looked up before it is created, so a start with nothing to apply makes no DDL at all and
    // needs no privilege to create anything.
    let ledger_exists: bool = (&mut *conn)
        .fetch_one(
            sqlx::query("SELECT to_regclass($1) IS NOT NULL")
                .persistent(false)
                .bind(format!("{quoted}._sqlx_migrations")),
        )
        .await?
        .try_get(0)?;
    if !ledger_exists {
        let ddl = ledger_ddl(schema);
        (&mut *conn)
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(ddl)))
            .await?;
    }
    let select = format!(
        "SELECT version, checksum, success FROM {quoted}._sqlx_migrations ORDER BY version"
    );
    let mut applied = Vec::new();
    for row in (&mut *conn)
        .fetch_all(sqlx::query(sqlx::AssertSqlSafe(select)).persistent(false))
        .await?
    {
        applied.push(Applied {
            version: row.try_get(0)?,
            checksum: row.try_get(1)?,
            success: row.try_get(2)?,
        });
    }
    let plan = plan(&applied, migrations, options.allow_newer_database)?;
    let record = format!(
        "INSERT INTO {quoted}._sqlx_migrations \
         (version, description, success, checksum, execution_time) \
         VALUES ($1, $2, true, $3, $4)"
    );
    let mut done = Vec::with_capacity(plan.pending.len());
    for migration in plan.pending {
        let started = Instant::now();
        (&mut *conn)
            .execute(sqlx::raw_sql(migration.sql.clone()))
            .await
            .map_err(|source| MigrateError::Failed {
                version: migration.version,
                description: migration.description.to_string(),
                source,
            })?;
        // sqlx's ledger keeps nanoseconds.
        let nanos = i64::try_from(started.elapsed().as_nanos()).unwrap_or(i64::MAX);
        (&mut *conn)
            .execute(
                sqlx::query(sqlx::AssertSqlSafe(record.as_str()))
                    .persistent(false)
                    .bind(migration.version)
                    .bind(migration.description.to_string())
                    .bind(migration.checksum.to_vec())
                    .bind(nanos),
            )
            .await?;
        done.push(migration.version);
    }
    Ok(MigrationReport {
        applied: done,
        already_applied: plan.already_applied,
        newer: plan.newer,
    })
}

/// sqlx's ledger table, as `sqlx migrate` creates it, in the schema.
pub(crate) fn ledger_ddl(schema: &Schema) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {}._sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
    success BOOLEAN NOT NULL,
    checksum BYTEA NOT NULL,
    execution_time BIGINT NOT NULL
)",
        schema.quoted()
    )
}

/// One row of the ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Applied {
    pub version: i64,
    pub checksum: Vec<u8>,
    pub success: bool,
}

#[derive(Debug)]
pub(crate) struct Plan<'m> {
    pub pending: Vec<&'m Migration>,
    pub already_applied: usize,
    pub newer: Vec<i64>,
}

/// What to apply, given the ledger, or why the schema can't be migrated by this build.
pub(crate) fn plan<'m>(
    applied: &[Applied],
    migrations: &'m [Migration],
    allow_newer_database: bool,
) -> Result<Plan<'m>, MigrateError> {
    if let Some(dirty) = applied.iter().find(|a| !a.success) {
        return Err(MigrateError::Dirty {
            version: dirty.version,
        });
    }
    let ups: Vec<&Migration> = migrations
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
        .collect();
    let known: BTreeSet<i64> = ups.iter().map(|m| m.version).collect();
    let newer: Vec<i64> = applied
        .iter()
        .map(|a| a.version)
        .filter(|v| !known.contains(v))
        .collect();
    if !newer.is_empty() && !allow_newer_database {
        return Err(MigrateError::DatabaseIsNewer { versions: newer });
    }
    let by_version: HashMap<i64, &Applied> = applied.iter().map(|a| (a.version, a)).collect();
    let last_applied = applied.iter().map(|a| a.version).max();
    let mut ordered = ups;
    ordered.sort_by_key(|m| m.version);
    let mut pending = Vec::new();
    let mut already_applied = 0;
    for migration in ordered {
        match by_version.get(&migration.version) {
            Some(row) if row.checksum.as_slice() != migration.checksum.as_ref() => {
                return Err(MigrateError::Changed {
                    version: migration.version,
                });
            }
            Some(_) => already_applied += 1,
            None => match last_applied {
                Some(after) if after > migration.version => {
                    return Err(MigrateError::Missing {
                        version: migration.version,
                        after,
                    });
                }
                _ => pending.push(migration),
            },
        }
    }
    Ok(Plan {
        pending,
        already_applied,
        newer,
    })
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sqlx::migrate::MigrationType;

    use super::*;

    fn migration(version: i64, sql: &'static str) -> Migration {
        Migration::new(
            version,
            Cow::Borrowed("test"),
            MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str(sql),
            false,
        )
    }

    fn applied(m: &Migration) -> Applied {
        Applied {
            version: m.version,
            checksum: m.checksum.to_vec(),
            success: true,
        }
    }

    fn three() -> Vec<Migration> {
        vec![
            migration(1, "CREATE TABLE a (x int);"),
            migration(2, "CREATE TABLE b (x int);"),
            migration(3, "CREATE TABLE c (x int);"),
        ]
    }

    fn versions(plan: &Plan<'_>) -> Vec<i64> {
        plan.pending.iter().map(|m| m.version).collect()
    }

    #[test]
    fn an_empty_ledger_applies_everything_in_order() {
        let mut migrations = three();
        migrations.reverse();
        let plan = plan(&[], &migrations, false).unwrap();
        assert_eq!(versions(&plan), vec![1, 2, 3]);
        assert_eq!(plan.already_applied, 0);
        assert!(plan.newer.is_empty());
    }

    #[test]
    fn a_schema_at_the_last_migration_applies_nothing() {
        let migrations = three();
        let ledger: Vec<Applied> = migrations.iter().map(applied).collect();
        let plan = plan(&ledger, &migrations, false).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.already_applied, 3);
    }

    #[test]
    fn a_schema_part_way_applies_the_rest() {
        let migrations = three();
        let ledger = vec![applied(&migrations[0])];
        let plan = plan(&ledger, &migrations, false).unwrap();
        assert_eq!(versions(&plan), vec![2, 3]);
        assert_eq!(plan.already_applied, 1);
    }

    #[test]
    fn a_newer_schema_is_refused_unless_allowed() {
        let migrations = three();
        let mut ledger: Vec<Applied> = migrations.iter().map(applied).collect();
        ledger.push(applied(&migration(4, "CREATE TABLE d (x int);")));
        ledger.push(applied(&migration(5, "CREATE TABLE e (x int);")));
        match plan(&ledger, &migrations, false) {
            Err(MigrateError::DatabaseIsNewer { versions }) => assert_eq!(versions, vec![4, 5]),
            other => panic!("{other:?}"),
        }
        let plan = plan(&ledger, &migrations, true).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.already_applied, 3);
        assert_eq!(plan.newer, vec![4, 5]);
    }

    #[test]
    fn a_changed_migration_is_refused() {
        let migrations = three();
        let mut ledger: Vec<Applied> = migrations.iter().map(applied).collect();
        ledger[1].checksum = migration(2, "CREATE TABLE b (y int);").checksum.to_vec();
        match plan(&ledger, &migrations, false) {
            Err(MigrateError::Changed { version }) => assert_eq!(version, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failed_migration_in_the_ledger_is_refused() {
        let migrations = three();
        let mut ledger = vec![applied(&migrations[0]), applied(&migrations[1])];
        ledger[1].success = false;
        match plan(&ledger, &migrations, true) {
            Err(MigrateError::Dirty { version }) => assert_eq!(version, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_gap_before_an_applied_migration_is_refused() {
        let migrations = three();
        let ledger = vec![applied(&migrations[0]), applied(&migrations[2])];
        match plan(&ledger, &migrations, false) {
            Err(MigrateError::Missing { version, after }) => assert_eq!((version, after), (2, 3)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_lock_and_the_ledger_belong_to_the_schema() {
        let schema = Schema::new("obs").unwrap();
        assert_eq!(lock_key(&schema), "struct-store migrations obs");
        assert!(ledger_ddl(&schema)
            .starts_with("CREATE TABLE IF NOT EXISTS \"obs\"._sqlx_migrations ("));
    }
}
