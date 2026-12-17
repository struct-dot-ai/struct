//! SLOs in PostgreSQL: `struct-api`'s [`SloStore`] over the `slos` table, in the installation's
//! schema.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, so the store
//!   works through PgBouncer in transaction mode as well as directly (connect with
//!   [`crate::connect_options`]).
//! - **The last place.** [`SloStore::add`] counts the SLOs and inserts one in a transaction that
//!   holds the SLOs guard, a transaction-level advisory lock, one per schema: two adds at once never
//!   both take the last place.
//! - **One change at a time.** [`SloStore::write_lock`] holds a transaction of its own, with a
//!   transaction-level advisory lock, one per SLO and schema, taken with `pg_try_advisory_xact_lock`:
//!   it never waits for another change of the same SLO, and it holds one of the pool's connections
//!   until it is released. The change's own writes (the SLO's row, its two monitors) take one more
//!   connection, one write at a time.
//! - **The monitor locks on the lock's connection.** The lock lends its connection to the
//!   writes made under it ([`SloWriteLock::under`]). Its transaction marks a savepoint right after
//!   taking the SLO's lock. A monitor write of [`crate::PgMonitorStore`] on the same schema made
//!   under the lock first takes its own connection, then takes the monitor locks it takes (the
//!   notification groups' guard, the monitor's write guard) on the lock's connection, after that
//!   savepoint, as it would in its own transaction: the same keys, in the same order, waited for or
//!   tried as there. Its write commits on its own connection, and then the lock's transaction rolls
//!   back to the savepoint, which lets those locks go and keeps the SLO's. Rolling back to it twice
//!   is no different from once, so a write that goes before it finished (an error, or its request
//!   went) leaves it to a task of its own, which ends the write's transaction first, and the next
//!   write rolls back first whenever one may have gone before rolling back. When rolling back
//!   fails, the lock's transaction is dropped, which ends the SLO's lock too, and the writes still
//!   under it fail.
//! - **Committed only while the lock is held.** A write made under the lock (the SLO's row, a
//!   monitor's create, change or delete) confirms the lock after its own statements, so after any
//!   wait for a row, and commits only then, holding the lock's connection until it has: the
//!   transaction that holds the lock answers on it, so no other change holds the lock, and a change
//!   that takes it later writes after this write, never before. When the lock's connection does not
//!   answer (it ended, and the lock with it), the write is rolled back and fails
//!   ([`SloStoreError::LockLost`], or the monitor write's error), and the lock's transaction is
//!   dropped, so every write still under it fails too. A write made under no lock commits as it
//!   did.
//! - **Turns.** So that held locks never take every connection, a lock first takes one of the
//!   pool's [`SloTurns`]: one fewer than the pool's connections (one, on a pool of two; none on a
//!   pool of one, which can't serve a change). It never waits for one: with none free, the lock is
//!   refused busy at once, as with another change of the same SLO, and no change queues behind
//!   another. Every store on a pool, whatever its schema, shares that pool's turns, so the locks of
//!   all of them together leave a connection for the writes.
//! - **Lock names.** The SLOs guard is `slos:<schema>` and an SLO's write lock
//!   `slo-write:<schema>:<id>`, each through `hashtextextended(name, 0)`, so every copy of the
//!   server, of any version, takes the same locks.
//! - **Order.** Lists sort names by their bytes (`COLLATE "C"`), as the in-memory store does,
//!   whatever the database's collation.
//! - **Target.** `target_percent` is `numeric(6, 3)`; it is read and written in thousandths, so
//!   99.9 is 99900, exactly.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::slos::{
    lent, HeldLock, Lent, SloChange, SloRecord, SloStore, SloStoreError, SloWriteLock,
};
use struct_api::store::StoreError;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use crate::Schema;

/// How long an add waits for the SLOs guard before it fails.
const GUARD_WAIT: &str = "10s";

/// The unique constraint on an SLO's name.
const NAME_CONSTRAINT: &str = "uq_slo_name";

/// The savepoint the lock's transaction marks right after taking the SLO's lock: the monitor locks
/// of the writes made under it come after it.
const SAVEPOINT: &str = "struct_slo_monitor_locks";
/// How long rolling back to the savepoint, or confirming the lock, may take before the SLO's lock
/// goes with it: longer than a write that went may still wait for the groups' guard there.
const SAVEPOINT_WAIT: Duration = Duration::from_secs(15);

/// An SLO's columns as [`slo_from_row`] reads them.
const COLUMNS: &str = "id, name, service, filter, indicator, latency_threshold_ms, \
     (target_percent * 1000)::integer AS target_thousandths, window_days, enabled, \
     fast_monitor_id, slow_monitor_id, created_by, updated_by, created_at, updated_at";

/// The turns at holding an SLO's write lock on one pool: one fewer than its connections. Make
/// them once per pool and give a clone to every store on it.
#[derive(Clone)]
pub struct SloTurns(Arc<Semaphore>);

impl SloTurns {
    pub fn for_pool(pool: &PgPool) -> SloTurns {
        let connections = pool.options().get_max_connections() as usize;
        SloTurns(Arc::new(Semaphore::new(connections.saturating_sub(1))))
    }

    /// A turn, if one is free now.
    fn take(&self) -> Option<OwnedSemaphorePermit> {
        self.0.clone().try_acquire_owned().ok()
    }
}

/// `struct-api`'s SLO store, on one pool and one schema.
#[derive(Clone)]
pub struct PgSloStore {
    pool: PgPool,
    schema: Schema,
    turns: SloTurns,
}

impl PgSloStore {
    /// The store of `schema`'s SLOs on `pool`, with the pool's turns.
    pub fn new(pool: PgPool, schema: Schema, turns: SloTurns) -> PgSloStore {
        PgSloStore {
            pool,
            schema,
            turns,
        }
    }

    fn table(&self) -> String {
        format!("{}.slos", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, SloStoreError> {
        self.pool.begin().await.map_err(failed)
    }

    /// Commit `tx`, a write of this store, after its statements. Made under an SLO's write lock on
    /// this schema ([`lent_to`]), it commits only once that lock is confirmed, and rolls back
    /// otherwise (`LockLost`).
    async fn commit_write(&self, tx: Transaction<'static, Postgres>) -> Result<(), SloStoreError> {
        let Some(connection) = lent_to(&self.schema) else {
            return tx.commit().await.map_err(failed);
        };
        match connection.confirm().await {
            Ok(_held) => tx.commit().await.map_err(failed),
            Err(_) => {
                let _ = tx.rollback().await;
                Err(SloStoreError::LockLost)
            }
        }
    }
}

#[async_trait]
impl SloStore for PgSloStore {
    async fn slos(&self, service: Option<&str>) -> Result<Vec<SloRecord>, SloStoreError> {
        let sql = format!(
            "SELECT {COLUMNS} FROM {} WHERE $1::text IS NULL OR service = $1 \
             ORDER BY name COLLATE \"C\"",
            self.table()
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(service)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(slo_from_row).collect()
    }

    async fn slo(&self, id: &str) -> Result<Option<SloRecord>, SloStoreError> {
        let sql = format!("SELECT {COLUMNS} FROM {} WHERE id = $1", self.table());
        let mut tx = self.begin().await?;
        let row = q(&sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.as_ref().map(slo_from_row).transpose()
    }

    async fn add(&self, slo: SloRecord, limit: usize) -> Result<SloRecord, SloStoreError> {
        let mut tx = self.begin().await?;
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_WAIT)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        q("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("slos:{}", self.schema.name()))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let count: i64 = q(&format!("SELECT count(*) FROM {}", self.table()))
            .fetch_one(&mut *tx)
            .await
            .map_err(failed)?
            .try_get(0)
            .map_err(failed)?;
        if count >= i64::try_from(limit).unwrap_or(i64::MAX) {
            tx.rollback().await.map_err(failed)?;
            return Err(SloStoreError::LimitReached);
        }
        let sql = format!(
            "INSERT INTO {} (id, name, service, filter, indicator, latency_threshold_ms, \
             target_percent, window_days, enabled, fast_monitor_id, slow_monitor_id, created_by, \
             updated_by, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, ($7::integer)::numeric / 1000, $8, $9, $10, $11, $12, \
             $13, $14, $15) RETURNING {COLUMNS}",
            self.table()
        );
        let row = q(&sql)
            .bind(&slo.id)
            .bind(&slo.name)
            .bind(&slo.service)
            .bind(&slo.filter)
            .bind(&slo.indicator)
            .bind(slo.latency_threshold_ms)
            .bind(slo.target_thousandths)
            .bind(slo.window_days)
            .bind(slo.enabled)
            .bind(&slo.fast_monitor_id)
            .bind(&slo.slow_monitor_id)
            .bind(&slo.created_by)
            .bind(&slo.updated_by)
            .bind(slo.created_at)
            .bind(slo.updated_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(name_taken_or_failed)?;
        let stored = slo_from_row(&row)?;
        self.commit_write(tx).await?;
        Ok(stored)
    }

    async fn change(
        &self,
        id: &str,
        change: &SloChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SloRecord>, SloStoreError> {
        if change.is_empty() {
            return self.slo(id).await;
        }
        let mut sets: Vec<String> = Vec::new();
        let mut binds: Vec<Bind> = vec![Bind::Text(Some(id.to_owned()))];
        let mut set = |column: &str, cast: &str, bind: Bind| {
            binds.push(bind);
            sets.push(format!(
                "{column} = {}",
                cast.replace('$', &format!("${}", binds.len()))
            ));
        };
        if let Some(name) = &change.name {
            set("name", "$", Bind::Text(Some(name.clone())));
        }
        if let Some(service) = &change.service {
            set("service", "$", Bind::Text(Some(service.clone())));
        }
        if let Some(filter) = &change.filter {
            set("filter", "$", Bind::Text(filter.clone()));
        }
        if let Some(indicator) = &change.indicator {
            set("indicator", "$", Bind::Text(Some(indicator.clone())));
        }
        if let Some(threshold) = change.latency_threshold_ms {
            set("latency_threshold_ms", "$", Bind::Int(threshold));
        }
        if let Some(target) = change.target_thousandths {
            set(
                "target_percent",
                "($::integer)::numeric / 1000",
                Bind::Int(Some(target)),
            );
        }
        if let Some(days) = change.window_days {
            set("window_days", "$", Bind::Int(Some(days)));
        }
        if let Some(enabled) = change.enabled {
            set("enabled", "$", Bind::Bool(enabled));
        }
        if let Some(monitor) = &change.fast_monitor_id {
            set("fast_monitor_id", "$", Bind::Text(monitor.clone()));
        }
        if let Some(monitor) = &change.slow_monitor_id {
            set("slow_monitor_id", "$", Bind::Text(monitor.clone()));
        }
        if let Some(by) = &change.updated_by {
            set("updated_by", "$", Bind::Text(by.clone()));
        }
        set("updated_at", "$", Bind::Time(now));
        let sql = format!(
            "UPDATE {} SET {} WHERE id = $1 RETURNING {COLUMNS}",
            self.table(),
            sets.join(", ")
        );
        let mut query = q(&sql);
        for bind in binds {
            query = match bind {
                Bind::Text(value) => query.bind(value),
                Bind::Int(value) => query.bind(value),
                Bind::Bool(value) => query.bind(value),
                Bind::Time(value) => query.bind(value),
            };
        }
        let mut tx = self.begin().await?;
        let row = query
            .fetch_optional(&mut *tx)
            .await
            .map_err(name_taken_or_failed)?;
        let changed = row.as_ref().map(slo_from_row).transpose()?;
        self.commit_write(tx).await?;
        Ok(changed)
    }

    async fn remove(&self, id: &str) -> Result<bool, SloStoreError> {
        let sql = format!("DELETE FROM {} WHERE id = $1", self.table());
        let mut tx = self.begin().await?;
        let done = q(&sql).bind(id).execute(&mut *tx).await.map_err(failed)?;
        self.commit_write(tx).await?;
        Ok(done.rows_affected() == 1)
    }

    async fn write_lock(&self, id: &str) -> Result<SloWriteLock, SloStoreError> {
        let Some(turn) = self.turns.take() else {
            return Err(SloStoreError::Busy);
        };
        let mut tx = self.begin().await?;
        let held: bool = q("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("slo-write:{}:{id}", self.schema.name()))
            .fetch_one(&mut *tx)
            .await
            .map_err(failed)?
            .try_get(0)
            .map_err(failed)?;
        if !held {
            tx.rollback().await.map_err(failed)?;
            return Err(SloStoreError::Busy);
        }
        q(&format!("SAVEPOINT {SAVEPOINT}"))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        Ok(SloWriteLock::new(PgLock {
            connection: Arc::new(LockConnection {
                schema: self.schema.name().to_owned(),
                state: Arc::new(Mutex::new(LockState {
                    tx: Some(tx),
                    open: false,
                })),
            }),
            _turn: turn,
        }))
    }
}

/// A held write lock: the connection whose transaction holds its advisory lock, lent to the writes
/// made under it, and the store's turn. Released, the transaction rolls back, which ends the lock
/// and every monitor lock taken on it (a rollback that fails ends with its connection, which ends
/// them too); dropped, the transaction is dropped, and sqlx rolls it back when its connection goes
/// back to the pool. The turn goes with it.
struct PgLock {
    connection: Arc<LockConnection>,
    _turn: OwnedSemaphorePermit,
}

#[async_trait]
impl HeldLock for PgLock {
    async fn release(self: Box<Self>) {
        let tx = self.connection.state.lock().await.tx.take();
        if let Some(tx) = tx {
            let _ = tx.rollback().await;
        }
    }

    fn lends(&self) -> Option<Lent> {
        Some(self.connection.clone())
    }

    async fn holds(&self) -> bool {
        self.connection.confirm().await.is_ok()
    }
}

impl Drop for PgLock {
    fn drop(&mut self) {
        match self.connection.state.clone().try_lock_owned() {
            Ok(mut state) => state.tx = None,
            // A monitor write still holds the connection: the lock goes once it lets it go.
            Err(_) => {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    let state = self.connection.state.clone();
                    runtime.spawn(async move { state.lock().await.tx = None });
                }
            }
        }
    }
}

/// A write lock's connection, as it lends it to the monitor writes made under it.
pub(crate) struct LockConnection {
    /// The schema whose SLO the lock is: only that schema's monitor writes take their locks here.
    schema: String,
    state: Arc<Mutex<LockState>>,
}

impl LockConnection {
    /// The lock's connection, once the lock is confirmed on it, held by the caller until it lets
    /// it go: a write under the lock commits meanwhile.
    async fn confirm(&self) -> Result<OwnedMutexGuard<LockState>, StoreError> {
        let mut state = self.state.clone().lock_owned().await;
        close(&mut state).await;
        confirm(&mut state).await?;
        Ok(state)
    }
}

pub(crate) struct LockState {
    /// The transaction that holds the SLO's lock; none once the lock went.
    tx: Option<Transaction<'static, Postgres>>,
    /// Whether a monitor write may have taken locks after the savepoint since the transaction last
    /// rolled back to it.
    open: bool,
}

/// The lock's connection lent to the current task's writes, when they are made under an SLO's
/// write lock on `schema`.
pub(crate) fn lent_to(schema: &Schema) -> Option<Arc<LockConnection>> {
    lent()
        .and_then(|lent| lent.downcast::<LockConnection>().ok())
        .filter(|connection| connection.schema == schema.name())
}

/// One monitor write's transaction, with where its monitor locks are taken: in it, or, made under
/// an SLO's write lock ([`lent_to`]), on that lock's connection after its savepoint, which the
/// write holds to itself from the first lock taken until it commits or rolls back. Dereferences to
/// the write's own transaction.
pub(crate) struct MonitorWrite {
    /// Taken only by [`MonitorWrite::commit`], [`MonitorWrite::rollback`] and the drop, which end
    /// the write.
    tx: Option<Transaction<'static, Postgres>>,
    lent: Option<Arc<LockConnection>>,
    /// The lock's connection, from this write's first lock on it.
    held: Option<OwnedMutexGuard<LockState>>,
}

impl MonitorWrite {
    pub(crate) fn new(
        tx: Transaction<'static, Postgres>,
        lent: Option<Arc<LockConnection>>,
    ) -> MonitorWrite {
        MonitorWrite {
            tx: Some(tx),
            lent,
            held: None,
        }
    }

    /// Whether its monitor locks are taken on an SLO lock's connection.
    pub(crate) fn is_lent(&self) -> bool {
        self.lent.is_some()
    }

    /// The lock's transaction, held from this write's first lock on it, once the locks of a write
    /// that went before it finished are let go.
    async fn lock_tx(&mut self) -> Result<&mut Transaction<'static, Postgres>, StoreError> {
        if self.held.is_none() {
            let Some(connection) = &self.lent else {
                return Err(StoreError("no SLO write lock is lent to this write".into()));
            };
            let mut state = connection.state.clone().lock_owned().await;
            close(&mut state).await;
            if state.tx.is_none() {
                return Err(lock_gone());
            }
            state.open = true;
            self.held = Some(state);
        }
        self.held
            .as_mut()
            .and_then(|state| state.tx.as_mut())
            .ok_or_else(lock_gone)
    }

    /// Wait for `key`'s lock on the SLO lock's connection, `wait` at most.
    pub(crate) async fn wait_lent(&mut self, key: &str, wait: &str) -> Result<(), StoreError> {
        let tx = self.lock_tx().await?;
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(wait)
            .execute(&mut **tx)
            .await
            .map_err(store_failed)?;
        q("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut **tx)
            .await
            .map_err(store_failed)?;
        Ok(())
    }

    /// Try once for `key`'s lock on the SLO lock's connection: false when another session holds it.
    pub(crate) async fn try_lent(&mut self, key: &str) -> Result<bool, StoreError> {
        let tx = self.lock_tx().await?;
        q("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .fetch_one(&mut **tx)
            .await
            .and_then(|row| row.try_get::<bool, _>(0))
            .map_err(store_failed)
    }

    /// Let the locks it took on the SLO lock's connection go, and the connection with them.
    async fn leave(&mut self) {
        if let Some(mut state) = self.held.take() {
            close(&mut state).await;
        }
    }

    /// The SLO's lock this write is made under, if any, confirmed on its connection, which the
    /// write holds from then on until it ends.
    async fn confirm(&mut self) -> Result<(), StoreError> {
        if self.held.is_none() {
            let Some(connection) = &self.lent else {
                return Ok(());
            };
            let mut state = connection.state.clone().lock_owned().await;
            close(&mut state).await;
            self.held = Some(state);
        }
        match self.held.as_mut() {
            Some(state) => confirm(state).await,
            None => Err(lock_gone()),
        }
    }

    /// Commit the write, then let its locks go. Made under an SLO's write lock, it commits only
    /// once that lock is confirmed, and else rolls back and fails.
    pub(crate) async fn commit(mut self) -> Result<(), StoreError> {
        if let Err(gone) = self.confirm().await {
            if let Some(tx) = self.tx.take() {
                let _ = tx.rollback().await;
            }
            self.leave().await;
            return Err(gone);
        }
        let committed = match self.tx.take() {
            Some(tx) => tx.commit().await.map_err(store_failed),
            None => Ok(()),
        };
        self.leave().await;
        committed
    }

    /// Roll the write back, then let its locks go.
    pub(crate) async fn rollback(mut self) -> Result<(), sqlx::Error> {
        let rolled = match self.tx.take() {
            Some(tx) => tx.rollback().await,
            None => Ok(()),
        };
        self.leave().await;
        rolled
    }
}

impl Deref for MonitorWrite {
    type Target = Transaction<'static, Postgres>;

    fn deref(&self) -> &Self::Target {
        self.tx
            .as_ref()
            .expect("a write's transaction lasts as long as the write")
    }
}

impl DerefMut for MonitorWrite {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.tx
            .as_mut()
            .expect("a write's transaction lasts as long as the write")
    }
}

impl Drop for MonitorWrite {
    fn drop(&mut self) {
        // Gone before it committed or rolled back (an error, or its request went), holding the
        // lock's connection: a task of its own ends its transaction, then lets its locks go.
        let Some(mut state) = self.held.take() else {
            return;
        };
        let tx = self.tx.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(tx) = tx {
                    let _ = tx.rollback().await;
                }
                close(&mut state).await;
            });
        }
    }
}

/// Roll the lock's transaction back to its savepoint, letting the locks the monitor writes took
/// after it go, unless none may have since it last did. Until it has, it is still to do: a rollback
/// that went half done is done again by the next write or ended with the lock. When it fails, or
/// takes longer than [`SAVEPOINT_WAIT`], the lock's transaction is dropped, which ends the SLO's
/// lock with them.
async fn close(state: &mut LockState) {
    if !state.open {
        return;
    }
    if let Some(tx) = state.tx.as_mut() {
        let rolled_back = tokio::time::timeout(
            SAVEPOINT_WAIT,
            q(&format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")).execute(&mut **tx),
        )
        .await;
        if !matches!(rolled_back, Ok(Ok(_))) {
            state.tx = None;
        }
    }
    state.open = false;
}

/// Confirm the lock `state` holds: its transaction still answers on its connection, within
/// [`SAVEPOINT_WAIT`], so it still holds the SLO's lock. When it doesn't, the transaction is
/// dropped, and the lock is gone.
async fn confirm(state: &mut LockState) -> Result<(), StoreError> {
    let Some(tx) = state.tx.as_mut() else {
        return Err(lock_gone());
    };
    let answered = tokio::time::timeout(SAVEPOINT_WAIT, q("SELECT 1").execute(&mut **tx)).await;
    if matches!(answered, Ok(Ok(_))) {
        return Ok(());
    }
    state.tx = None;
    Err(lock_gone())
}

fn lock_gone() -> StoreError {
    StoreError("the SLO's write lock went before this write".into())
}

fn store_failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

/// One value a change binds, in the order its statement numbers them.
enum Bind {
    Text(Option<String>),
    Int(Option<i32>),
    Bool(bool),
    Time(DateTime<Utc>),
}

fn slo_from_row(row: &PgRow) -> Result<SloRecord, SloStoreError> {
    Ok(SloRecord {
        id: row.try_get("id").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        service: row.try_get("service").map_err(failed)?,
        filter: row.try_get("filter").map_err(failed)?,
        indicator: row.try_get("indicator").map_err(failed)?,
        latency_threshold_ms: row.try_get("latency_threshold_ms").map_err(failed)?,
        target_thousandths: row.try_get("target_thousandths").map_err(failed)?,
        window_days: row.try_get("window_days").map_err(failed)?,
        enabled: row.try_get("enabled").map_err(failed)?,
        fast_monitor_id: row.try_get("fast_monitor_id").map_err(failed)?,
        slow_monitor_id: row.try_get("slow_monitor_id").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        updated_by: row.try_get("updated_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> SloStoreError {
    SloStoreError::Failed(error.to_string())
}

/// A taken name as [`SloStoreError::NameTaken`]; anything else as a failure.
fn name_taken_or_failed(error: sqlx::Error) -> SloStoreError {
    let taken = error.as_database_error().is_some_and(|e| {
        e.code().as_deref() == Some("23505") && e.constraint() == Some(NAME_CONSTRAINT)
    });
    if taken {
        SloStoreError::NameTaken
    } else {
        failed(error)
    }
}
