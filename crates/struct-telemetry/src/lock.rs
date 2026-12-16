//! The run lock: one process at a time changes the schema.
//!
//! ClickHouse has no locks, but creating a table is atomic: of two processes that create the same
//! table, one succeeds and the other is told it exists. The lock is the table
//! `<database>.struct_migrations_lock`, created with a comment that names its holder, a string
//! unique to the process. The process that created it holds it until it drops it.
//!
//! - **Waiting.** A process that finds the lock held waits for it to be dropped, up to
//!   [`LockSettings::wait`], then gives up and names the holder.
//! - **No takeover.** Nothing drops another process's lock on its own. ClickHouse can't drop or
//!   rename a table only if it is still a given one, so a process that took over a lock it judged
//!   abandoned could remove a slow holder's lock, or a newer one, while both run. A lock left by a
//!   process that died stays until [`unlock`] drops it by its holder's name, once whoever runs Struct
//!   knows that process is gone.
//! - **Ownership.** After creating the table the process reads it back and holds the lock only if
//!   the comment is its own. Before each statement it checks the table is still the one it created
//!   (its UUID and comment), so a lock dropped by [`unlock`] stops the holder before its next
//!   statement. Every statement can run again, so a migration that stops part-way is applied again
//!   from its first statement by whoever holds the lock next.

use std::time::Duration;

use serde::Deserialize;

use crate::client::{codes, quote, ClickHouse, Error};

/// The lock table's name.
pub const TABLE: &str = "struct_migrations_lock";

/// How the runner waits for the lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockSettings {
    /// How long to wait for another process's lock before giving up.
    pub wait: Duration,
    /// How often a waiter looks again.
    pub poll: Duration,
}

impl Default for LockSettings {
    fn default() -> Self {
        LockSettings {
            wait: Duration::from_secs(600),
            poll: Duration::from_secs(1),
        }
    }
}

/// Why the lock couldn't be taken or kept.
#[derive(Debug)]
pub enum LockError {
    /// Another process held the lock for the whole wait.
    Timeout {
        holder: String,
        waited: Duration,
    },
    /// The lock this process held was dropped, or replaced, by someone else.
    Lost,
    /// Asked to stop while waiting for the lock; it was not taken.
    Stopped,
    ClickHouse(Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Timeout { holder, waited } => write!(
                f,
                "another process has held the migration lock ({TABLE}) for {}s: {holder}. If that \
                 process is gone, unlock the migrations with this holder",
                waited.as_secs()
            ),
            LockError::Lost => write!(
                f,
                "the migration lock ({TABLE}) was dropped while this process held it; it stopped \
                 before its next statement"
            ),
            LockError::Stopped => write!(
                f,
                "asked to stop while waiting for the migration lock ({TABLE}); it was not taken"
            ),
            LockError::ClickHouse(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LockError {}

impl From<Error> for LockError {
    fn from(error: Error) -> Self {
        LockError::ClickHouse(error)
    }
}

/// The lock table as it is now.
#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Seen {
    uuid: String,
    comment: String,
}

/// A held lock. Release it with [`Lock::release`]; a lock that is never released stays until
/// [`unlock`] drops it.
#[derive(Debug)]
pub struct Lock {
    database: String,
    uuid: String,
    holder: String,
}

fn lock_table(database: &str) -> String {
    format!("{database}.{TABLE}")
}

/// How often a wait for the lock looks whether it was asked to stop.
const STOP_CHECK: Duration = Duration::from_millis(100);

/// Take the lock, waiting while another process holds it.
pub async fn acquire(
    clickhouse: &ClickHouse,
    database: &str,
    holder: &str,
    settings: LockSettings,
) -> Result<Lock, LockError> {
    acquire_unless(clickhouse, database, holder, settings, &|| false).await
}

/// [`acquire`], giving up with [`LockError::Stopped`] once `stopped` returns true while it waits.
pub async fn acquire_unless(
    clickhouse: &ClickHouse,
    database: &str,
    holder: &str,
    settings: LockSettings,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<Lock, LockError> {
    let started = tokio::time::Instant::now();
    let mut last_report: Option<tokio::time::Instant> = None;
    loop {
        let created = clickhouse
            .execute(
                &format!(
                    "CREATE TABLE {} (created DateTime64(3, 'UTC') DEFAULT now64(3)) \
                     ENGINE = MergeTree ORDER BY tuple() COMMENT {}",
                    lock_table(database),
                    quote(holder)
                ),
                &[],
            )
            .await;
        match created {
            Ok(()) => {}
            Err(error) if error.code() == Some(codes::TABLE_ALREADY_EXISTS) => {}
            Err(error) => return Err(error.into()),
        }
        // Whether this process created it or not, the table's comment says whose it is.
        match look(clickhouse, database).await? {
            Some(seen) if seen.comment == holder => {
                tracing::info!(holder, "took the migration lock");
                return Ok(Lock {
                    database: database.to_string(),
                    uuid: seen.uuid,
                    holder: holder.to_string(),
                });
            }
            Some(seen) => {
                let waited = started.elapsed();
                if waited >= settings.wait {
                    return Err(LockError::Timeout {
                        holder: seen.comment,
                        waited,
                    });
                }
                if last_report.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
                    tracing::info!(holder = seen.comment, "waiting for the migration lock");
                    last_report = Some(tokio::time::Instant::now());
                }
                let next = tokio::time::Instant::now() + settings.poll;
                loop {
                    if stopped() {
                        return Err(LockError::Stopped);
                    }
                    let now = tokio::time::Instant::now();
                    if now >= next {
                        break;
                    }
                    tokio::time::sleep(STOP_CHECK.min(next - now)).await;
                }
            }
            None => {} // dropped between the two statements: try again at once
        }
    }
}

/// The lock table's UUID and comment, if it exists.
async fn look(clickhouse: &ClickHouse, database: &str) -> Result<Option<Seen>, Error> {
    let rows: Vec<Seen> = clickhouse
        .rows(
            &format!(
                "SELECT toString(uuid) AS uuid, comment FROM system.tables \
                 WHERE database = {} AND name = {}",
                quote(database),
                quote(TABLE)
            ),
            &[],
        )
        .await?;
    Ok(rows.into_iter().next())
}

/// Who holds the lock, if anyone.
pub async fn holder(clickhouse: &ClickHouse, database: &str) -> Result<Option<String>, Error> {
    Ok(look(clickhouse, database).await?.map(|seen| seen.comment))
}

/// Drop a lock left behind by `holder`, a process that is gone; `false` when the lock isn't
/// `holder`'s (it is free, or another process holds it now).
pub async fn unlock(clickhouse: &ClickHouse, database: &str, holder: &str) -> Result<bool, Error> {
    match look(clickhouse, database).await? {
        Some(seen) if seen.comment == holder => {
            clickhouse
                .execute(
                    &format!("DROP TABLE IF EXISTS {} SYNC", lock_table(database)),
                    &[],
                )
                .await?;
            tracing::warn!(holder, "unlocked the migrations");
            Ok(true)
        }
        _ => Ok(false),
    }
}

impl Lock {
    /// Fail unless the lock table is still the one this process created.
    pub async fn check(&self, clickhouse: &ClickHouse) -> Result<(), LockError> {
        match look(clickhouse, &self.database).await? {
            Some(seen) if seen.uuid == self.uuid && seen.comment == self.holder => Ok(()),
            _ => Err(LockError::Lost),
        }
    }

    /// Drop the lock table. No other process drops it while this one holds it, so it is still
    /// this process's unless someone unlocked it by hand.
    pub async fn release(self, clickhouse: &ClickHouse) -> Result<(), LockError> {
        self.check(clickhouse).await?;
        clickhouse
            .execute(
                &format!("DROP TABLE IF EXISTS {} SYNC", lock_table(&self.database)),
                &[],
            )
            .await?;
        tracing::info!("released the migration lock");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiter_looks_often_and_waits_long() {
        let settings = LockSettings::default();
        assert!(settings.poll <= Duration::from_secs(1));
        assert!(settings.wait >= Duration::from_secs(300));
    }

    #[test]
    fn a_timeout_names_the_holder_and_how_to_free_it() {
        let error = LockError::Timeout {
            holder: "host=a pid=1".into(),
            waited: Duration::from_secs(600),
        };
        let text = error.to_string();
        assert!(text.contains("host=a pid=1") && text.contains("unlock"));
    }
}
