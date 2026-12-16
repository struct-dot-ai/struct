//! [`InstallationStore`] implements [`MonitorStore`] over PostgreSQL. The process shares one
//! [`PgStore`]. Each check binds its store to the installation where it was claimed via
//! [`PgStore::installation`].
//!
//! - **A read** is one statement in a transaction of its own, rolled back (`BEGIN`, the `SELECT`,
//!   `ROLLBACK`), on any pooled connection.
//! - **A fenced writer** is one transaction on a connection of its own: the fence first (the monitor row `FOR UPDATE`
//!   while the lease token is live; refused, it
//!   rolls back and returns [`StoreError::Fenced`]), its statements, the delivery row its commit owes,
//!   `COMMIT`, then the row
//!   read back on the same connection in a transaction of its own. A conditional update that matched
//!   nothing rolls back and returns `None`. No writer sets `next_eval_at` but the last write-back.
//! - **The write guard** ([`PgGuard`]) is a transaction held on a connection of its own for the
//!   whole write phase: the per-monitor advisory try-lock and any further locks. Its
//!   connection takes one of the store's guard slots, at most the pool's size less one, so a guard
//!   never holds the last connection needed by its writers. Without a free slot the guard
//!   immediately reports contention.
//! - **The last write-back** is one transaction: the fence, the latest-outcome record inside a
//!   savepoint whose failure is rolled back and reported, never fatal, the offered delivery rows, the
//!   gap marker, then the `monitors` update that alone moves `next_eval_at`.
//!
//! PgBouncer in transaction mode: every statement runs inside an explicit transaction and as sqlx's
//! *unnamed* prepared statement ([`q`]), so nothing outlives its transaction on the server
//! connection; the store sets no session state (the advisory lock is transaction-level); the times
//! come from `now()`, `clock_timestamp()` or bound timestamps. Connect with [`connect_options`].
//!
//! Every transaction is the meter module's `Tx`, so its statements, its end and the checkout under
//! it are counted by the store's [`StoreMeter`] ([`PgStore::with_meter`]).

use std::sync::Arc;

use sqlx::postgres::{PgArguments, PgConnectOptions, PgConnection, PgPool, PgRow, Postgres};
use sqlx::query::Query;
use sqlx::Row;
use struct_monitors::model::{
    Firing, Monitor, Silence, DELIVERY_ACTION_FIRING, DELIVERY_ACTION_REPEAT,
    DELIVERY_ACTION_RESOLVED, DELIVERY_PENDING, STATE_FIRING, STATE_NO_DATA, STATE_PENDING,
    STATE_UNHEALTHY,
};
use struct_monitors::monitor_evaluation_outcome_repository::{next_record, PriorOutcome};
use struct_monitors::monitor_evaluation_outcomes::EvaluationObservation;
use struct_monitors::monitor_evaluator_repository::{
    DeliveryIntent, WriteBackOutcome, CATCH_UP_HORIZON_SECONDS,
};
use struct_monitors::signals::{Level, Signals};
use struct_monitors::store::{
    CheckLifecycle, Committed, Fence, FenceRefusal, FinishCheck, GuardError, MonitorStore, Owed,
    PagePending, PageRead, RowBatch, StoreError, StoreResult, WriteBackResult,
};
use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::Timestamp;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::codec::{PgJson, PgTime};
use crate::errors::{db, describe, error_class, guard_db, python_text, statement_timed_out};
use crate::meter::{StoreMeter, Tx, Unmetered};
use crate::rows;
use crate::sql::{self, slot, MonitorRow, Tables};

/// `receiver_key LIKE '%:firing'`: a ledger row of a paging send.
const FIRING_BUCKET: &str = "%:firing";
/// The latest-outcome record's savepoint (`session.begin_nested()`).
const SAVEPOINT: &str = "SAVEPOINT monitor_outcome";
const RELEASE_SAVEPOINT: &str = "RELEASE SAVEPOINT monitor_outcome";
const ROLLBACK_TO_SAVEPOINT: &str = "ROLLBACK TO SAVEPOINT monitor_outcome";

/// Connect options for PgBouncer in transaction mode, as struct-ingest sets them: no
/// `extra_float_digits` startup parameter (PgBouncer refuses unknown ones) and no statement cache.
/// Both work on a direct connection too.
pub fn connect_options(url: &str) -> Result<PgConnectOptions, sqlx::Error> {
    Ok(url
        .parse::<PgConnectOptions>()?
        .extra_float_digits(None)
        .statement_cache_capacity(0))
}

/// A statement as sqlx's unnamed prepared statement. sqlx otherwise names one (`sqlx_s_N`) and,
/// with its statement cache enabled, retains it for reuse. sqlx 0.9 also uses unnamed statements
/// when the cache is off; disabling persistence keeps this safe if the cache is enabled later.
pub(crate) fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Value<'a> {
    Text(&'a str),
    Int(i32),
    Time(Timestamp),
}

/// Convert a 64-bit value to PostgreSQL `int4`. Out-of-range values produce `DataError`.
fn int4(name: &str, value: i64) -> StoreResult<i32> {
    i32::try_from(value).map_err(|_| {
        StoreError::Database(format!(
            "DataError: invalid input for query argument {name}: {value} (value out of int32 range)"
        ))
    })
}

/// A store error where the write guard reports its own.
pub(crate) fn guard_error(error: StoreError) -> GuardError {
    match error {
        StoreError::Database(text) => GuardError::Database(text),
        StoreError::Fenced(refusal) => GuardError::Database(format!("{refusal:?}")),
    }
}

/// How a read within a budget ended ([`InstallationStore::read_within`]).
enum Within {
    Rows(Vec<PgRow>),
    /// The statement cancelled at its timeout, or no time left once the transaction began.
    OutOfTime,
    /// The `BEGIN` cut off at the deadline, mid-exchange: its connection is closed, not returned.
    BeginCut,
    Failed(sqlx::Error),
}

/// End a transaction that failed or wrote nothing; a failure to roll back changes nothing for the
/// caller (sqlx drops a connection whose rollback failed when it returns to the pool).
pub(crate) async fn rollback(tx: Tx<'_>) {
    let _ = tx.rollback().await;
}

/// `expr`'s value, or roll `tx` back and return its error.
macro_rules! or_rollback {
    ($tx:ident, $expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(error) => {
                rollback($tx).await;
                return Err(error);
            }
        }
    };
}

/// The PostgreSQL store, shared by every installation it serves; [`PgStore::installation`] binds it to
/// one. Cheap to share: the pool, the guard slots, the signals and the meter are reference-counted.
#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
    guard_slots: Arc<Semaphore>,
    /// Where the store logs what it doesn't hand back: a write guard whose commit failed.
    signals: Option<Arc<dyn Signals>>,
    /// Where it counts its checkouts, statements and transactions; [`Unmetered`] until it is given
    /// one.
    meter: Arc<dyn StoreMeter>,
    pub(crate) layout: sql::Source,
}

impl std::fmt::Debug for PgStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStore")
            .field("pool", &self.pool)
            .field("guard_slots", &self.guard_slots.available_permits())
            .field("signals", &self.signals.is_some())
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

/// A held write guard: its transaction (its advisory lock and any further locks), its
/// guard slot, and whose it is. Released with [`MonitorStore::release_write_guard`] (commit); dropped
/// unreleased, as a cancelled check drops it, sqlx rolls the transaction back as the connection
/// returns to the pool, and the meter counts that end as the guard is dropped.
pub struct PgGuard {
    transaction: Tx<'static>,
    monitor_id: String,
    _slot: OwnedSemaphorePermit,
}

impl std::fmt::Debug for PgGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgGuard")
    }
}

impl PgGuard {
    pub(crate) fn held(
        transaction: Tx<'static>,
        monitor_id: &str,
        slot: OwnedSemaphorePermit,
    ) -> Self {
        Self {
            transaction,
            monitor_id: monitor_id.to_string(),
            _slot: slot,
        }
    }
}

impl PgStore {
    pub(crate) fn guard_capacity(pool: &PgPool) -> Result<usize, String> {
        let ceiling = usize::try_from(pool.options().get_max_connections()).unwrap_or(usize::MAX);
        if ceiling < 2 {
            return Err(format!(
                "a monitor store needs a pool of at least 2 connections (one for the write guard, one for \
                 its writers), not {ceiling}"
            ));
        }
        Ok(ceiling - 1)
    }

    pub(crate) fn slots(count: usize) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(count.min(Semaphore::MAX_PERMITS)))
    }

    pub(crate) fn assemble(pool: PgPool, guard_slots: Arc<Semaphore>, layout: sql::Source) -> Self {
        Self {
            pool,
            guard_slots,
            signals: None,
            meter: Arc::new(Unmetered),
            layout,
        }
    }

    /// The store, logging through `signals` (the evaluator's) what it doesn't hand back to the
    /// check: a write guard whose commit failed (`monitor_evaluator.write_guard_release_failed`, with
    /// the formatted database error). Without signals that failure goes unlogged.
    pub fn with_signals(mut self, signals: Arc<dyn Signals>) -> PgStore {
        self.signals = Some(signals);
        self
    }

    /// The store, counting in `meter` every checkout it takes, statement it sends and transaction it
    /// ends, at the boundaries [`StoreMeter`] names (the evaluator's `monitor_evaluator.postgres_load`,
    /// its `work` pool). Without a meter it counts nothing.
    pub fn with_meter(mut self, meter: Arc<dyn StoreMeter>) -> PgStore {
        self.meter = meter;
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) fn bind_installation(&self, schema: &str, layout: sql::Source) -> InstallationStore {
        InstallationStore {
            pool: self.pool.clone(),
            guard_slots: Arc::clone(&self.guard_slots),
            signals: self.signals.clone(),
            meter: Arc::clone(&self.meter),
            layout,
            installation: schema.to_string(),
        }
    }
}

/// One installation's store ([`PgStore::installation`]): the [`MonitorStore`] a check runs on. Every
/// handle made from a [`PgStore`] shares its pool, guard slots, signals and meter.
#[derive(Clone)]
pub struct InstallationStore {
    pub(crate) pool: PgPool,
    guard_slots: Arc<Semaphore>,
    signals: Option<Arc<dyn Signals>>,
    pub(crate) meter: Arc<dyn StoreMeter>,
    pub(crate) layout: sql::Source,
    pub(crate) installation: String,
}

impl std::fmt::Debug for InstallationStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallationStore")
            .field("pool", &self.pool)
            .field("guard_slots", &self.guard_slots.available_permits())
            .field("signals", &self.signals.is_some())
            .field("layout", &self.layout)
            .field("installation", &self.installation)
            .finish_non_exhaustive()
    }
}

impl InstallationStore {
    /// One statement's rows, in a read transaction of its own that ends within `budget_seconds`; none
    /// when the budget ran out first. The budget is a deadline on this process's clock, carried
    /// through each step: waiting for a pool connection; the `BEGIN` (through PgBouncer it waits there
    /// for a server connection), whose connection, cut off mid-exchange, is closed rather than
    /// returned to the pool; and, on the server, the statement, whose `statement_timeout` (set for the
    /// transaction alone) covers its lock waits too. A statement the server cancelled at that timeout
    /// (`57014`, `canceling statement due to statement timeout`) is run out too, and the rollback hands
    /// its connection back clean: a client that stopped waiting would leave the statement running and
    /// the connection out until it ended. Any other failure is the database's.
    async fn read_within(
        &self,
        query: Query<'_, Postgres, PgArguments>,
        budget_seconds: f64,
    ) -> StoreResult<Option<Vec<PgRow>>> {
        let budget = if budget_seconds.is_finite() {
            std::time::Duration::from_secs_f64(budget_seconds.clamp(0.0, 86_400.0))
        } else {
            std::time::Duration::from_secs(86_400)
        };
        let deadline = tokio::time::Instant::now() + budget;
        let Ok(acquired) = tokio::time::timeout_at(deadline, self.pool.acquire()).await else {
            return Ok(None);
        };
        let mut conn = acquired.map_err(db)?;
        self.meter.checkout();
        let read = self.read_on(&mut conn, query, deadline).await;
        if matches!(read, Within::BeginCut) {
            conn.close_on_drop();
        }
        match read {
            Within::Rows(rows) => Ok(Some(rows)),
            Within::BeginCut | Within::OutOfTime => Ok(None),
            Within::Failed(error) => Err(db(error)),
        }
    }

    /// [`InstallationStore::read_within`]'s transaction, on the connection it took.
    async fn read_on(
        &self,
        conn: &mut PgConnection,
        query: Query<'_, Postgres, PgArguments>,
        deadline: tokio::time::Instant,
    ) -> Within {
        let mut tx = match tokio::time::timeout_at(deadline, Tx::begin(conn, &self.meter)).await {
            Err(_) => return Within::BeginCut,
            Ok(Err(error)) => return Within::Failed(error),
            Ok(Ok(tx)) => tx,
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            rollback(tx).await;
            return Within::OutOfTime;
        }
        // Whole milliseconds, at least one (`0` turns the timeout off) and at most `int4`'s range.
        let millis = left.as_millis().clamp(1, 2_147_483_647).to_string();
        if let Err(error) = tx
            .execute(q("SELECT set_config('statement_timeout', $1, true)").bind(&millis))
            .await
        {
            rollback(tx).await;
            return Within::Failed(error);
        }
        let rows = tx.fetch_all(query).await;
        rollback(tx).await;
        match rows {
            Ok(rows) => Within::Rows(rows),
            Err(error) if statement_timed_out(&error) => Within::OutOfTime,
            Err(error) => Within::Failed(error),
        }
    }

    /// One statement's rows, in a read transaction of its own.
    pub(crate) async fn read(
        &self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> StoreResult<Vec<PgRow>> {
        let mut tx = Tx::begin_pooled(&self.pool, &self.meter)
            .await
            .map_err(db)?;
        let rows = tx.fetch_all(query).await;
        rollback(tx).await;
        rows.map_err(db)
    }

    /// A writer's connection, counted as a checkout, and the installation's tables.
    async fn writer(&self) -> StoreResult<(sqlx::pool::PoolConnection<Postgres>, Tables)> {
        let schema = self.tables()?;
        let conn = self.pool.acquire().await.map_err(db)?;
        self.meter.checkout();
        Ok((conn, schema))
    }
}

pub(crate) fn first<T>(
    rows: Vec<PgRow>,
    decode: impl Fn(&PgRow) -> Result<T, sqlx::Error>,
) -> StoreResult<Option<T>> {
    rows.first().map(decode).transpose().map_err(db)
}

fn all<T>(
    rows: Vec<PgRow>,
    decode: impl Fn(&PgRow) -> Result<T, sqlx::Error>,
) -> StoreResult<Vec<T>> {
    rows.iter()
        .map(decode)
        .collect::<Result<_, _>>()
        .map_err(db)
}

/// Begin a writer's transaction with the fence (`fence_check_statement`; on one installation's tables
/// the leased monitor row alone). Refused: rolled back.
async fn begin_fenced<'c>(
    conn: &'c mut PgConnection,
    meter: &Arc<dyn StoreMeter>,
    schema: &Tables,
    fence: &Fence,
) -> StoreResult<Tx<'c>> {
    let statement = sql::FENCE.prepare(schema)?;
    let query = statement.bind(&[
        (slot::OWNER, Value::Text(schema.raw())),
        (slot::MONITOR, Value::Text(&fence.monitor_id)),
        (slot::TOKEN, Value::Text(&fence.token)),
    ])?;
    let mut tx = Tx::begin(conn, meter).await.map_err(db)?;
    let checked = tx
        .fetch_optional(query)
        .await
        .map_err(db)
        .and_then(|row| sql::refusal(row.as_ref(), &fence.pipeline, schema));
    match checked {
        Ok(None) => Ok(tx),
        Ok(Some(refused)) => {
            rollback(tx).await;
            Err(StoreError::Fenced(refused))
        }
        Err(error) => {
            rollback(tx).await;
            Err(error)
        }
    }
}

/// The row as it is after the writer's commit, read on the writer's connection
/// (`session.refresh`, `SELECT ... WHERE id`).
async fn read_back(
    conn: &mut PgConnection,
    meter: &Arc<dyn StoreMeter>,
    schema: &Tables,
    firing_id: &str,
) -> StoreResult<Option<Firing>> {
    let mut tx = Tx::begin(conn, meter).await.map_err(db)?;
    let text = sql::firing_by_id(schema);
    let row = tx.fetch_optional(q(&text).bind(firing_id)).await;
    rollback(tx).await;
    row.map_err(db)?
        .map(|r| rows::firing(&r, schema))
        .transpose()
        .map_err(db)
}

/// A created firing read back; `session.refresh` raises when the row is gone.
async fn read_back_created(
    conn: &mut PgConnection,
    meter: &Arc<dyn StoreMeter>,
    schema: &Tables,
    firing_id: &str,
) -> StoreResult<Firing> {
    read_back(conn, meter, schema, firing_id)
        .await?
        .ok_or_else(|| {
            // `session.refresh` of a row that is gone raises `InvalidRequestError`.
            StoreError::Database(format!(
                "InvalidRequestError: firing {firing_id} was gone right after its insert committed"
            ))
        })
}

async fn insert_firing(tx: &mut Tx<'_>, schema: &Tables, firing: &Firing) -> StoreResult<()> {
    let text = sql::insert_firing(schema);
    tx.execute(
        q(&text)
            .bind(&firing.id)
            .bind(&firing.monitor_id)
            .bind(&firing.state)
            .bind(PgTime(firing.started_at))
            .bind(firing.ended_at.map(PgTime))
            .bind(firing.query_value)
            .bind(PgJson(firing.evaluation_details.clone()))
            .bind(PgJson(firing.group_dimensions.clone()))
            .bind(&firing.fingerprint)
            .bind(firing.owner.effective())
            .bind(PgTime(firing.created_at))
            .bind(PgTime(firing.updated_at)),
    )
    .await
    .map_err(db)?;
    Ok(())
}

async fn update_monitor_state(
    tx: &mut Tx<'_>,
    schema: &str,
    row: MonitorRow,
    new_state: &str,
    at: Timestamp,
    id: &str,
) -> StoreResult<()> {
    let text = sql::update_monitor_state(schema, row);
    tx.execute(q(&text).bind(new_state).bind(PgTime(at)).bind(id))
        .await
        .map_err(db)?;
    Ok(())
}

/// One page or all-clear row (`insert_delivery_statement`); its id when written, none when the
/// unique index already holds the firing's row of that action.
#[allow(clippy::too_many_arguments)]
async fn insert_delivery(
    tx: &mut Tx<'_>,
    schema: &Tables,
    owner: &str,
    id: &str,
    monitor_id: &str,
    firing_id: &str,
    action: &str,
) -> StoreResult<Option<String>> {
    let statement = sql::INSERT_DELIVERY.prepare(schema)?;
    let query = statement.bind(&[
        (slot::ID, Value::Text(id)),
        (slot::MONITOR, Value::Text(monitor_id)),
        (slot::FIRING, Value::Text(firing_id)),
        (slot::ACTION, Value::Text(action)),
        (slot::STATUS, Value::Text(DELIVERY_PENDING)),
        (slot::ATTEMPTS, Value::Int(0)),
        (slot::OWNER, Value::Text(owner)),
    ])?;
    let row = tx.fetch_optional(query).await.map_err(db)?;
    row.map(|r| r.try_get::<String, _>("id"))
        .transpose()
        .map_err(db)
}

/// A repeat row when one is due (`insert_delivery_statement` for `DISPATCH_REPEAT`).
async fn insert_repeat(
    tx: &mut Tx<'_>,
    schema: &Tables,
    owner: &str,
    intent: &DeliveryIntent,
) -> StoreResult<Option<String>> {
    let receivers = intent.repeat_receivers;
    let interval = intent
        .repeat_interval_seconds
        .filter(|_| receivers.is_some());
    let statement = match (receivers, interval) {
        (None, _) => &sql::INSERT_DELIVERY_REPEAT,
        (Some(_), None) => &sql::INSERT_DELIVERY_REPEAT_RECEIVERS,
        (Some(_), Some(_)) => &sql::INSERT_DELIVERY_REPEAT_INTERVAL,
    };
    let mut values = vec![
        (slot::ID, Value::Text(&intent.id)),
        (slot::OWNER, Value::Text(owner)),
        (slot::MONITOR, Value::Text(&intent.monitor_id)),
        (slot::FIRING, Value::Text(&intent.firing_id)),
        (slot::ACTION, Value::Text(&intent.action)),
        (slot::STATUS, Value::Text(DELIVERY_PENDING)),
        (slot::ATTEMPTS, Value::Int(0)),
    ];
    if let Some(receivers) = receivers {
        values.push((
            slot::RECEIVERS,
            Value::Int(int4("repeat_receivers", receivers)?),
        ));
    }
    if let Some(interval) = interval {
        values.push((
            slot::INTERVAL,
            Value::Int(int4("repeat_interval", interval)?),
        ));
    }
    let prepared = statement.prepare(schema)?;
    let query = prepared.bind(&values)?;
    let row = tx.fetch_optional(query).await.map_err(db)?;
    row.map(|r| r.try_get::<String, _>("id"))
        .transpose()
        .map_err(db)
}

/// One offered intent of the last write-back (`insert_deliveries`).
async fn insert_intent(
    tx: &mut Tx<'_>,
    schema: &Tables,
    owner: &str,
    intent: &DeliveryIntent,
) -> StoreResult<Option<String>> {
    match intent.action.as_str() {
        DELIVERY_ACTION_REPEAT => insert_repeat(tx, schema, owner, intent).await,
        DELIVERY_ACTION_FIRING | DELIVERY_ACTION_RESOLVED => {
            insert_delivery(
                tx,
                schema,
                owner,
                &intent.id,
                &intent.monitor_id,
                &intent.firing_id,
                &intent.action,
            )
            .await
        }
        other => Err(StoreError::Database(format!(
            "ValueError: No delivery row for action {other:?}"
        ))),
    }
}

/// The row a writer's commit owes (`owe_delivery`, `owe_resolution`), in its transaction: whether it
/// owed one, and the ids written (none when the unique index already held the firing's row of that
/// action). A page owes its row unless silenced; a close owes its all-clear when a receiver was paged
/// for the firing or a page or repeat of it is still queued.
async fn owe(
    tx: &mut Tx<'_>,
    schema: &Tables,
    owner: &str,
    monitor_id: &str,
    firing_id: &str,
    owed: &Owed,
) -> StoreResult<(bool, Vec<String>)> {
    let (id, action) = match owed {
        Owed::Nothing | Owed::AllClearLine | Owed::Page { delivery_id: None } => {
            return Ok((false, Vec::new()))
        }
        Owed::Page {
            delivery_id: Some(id),
        } => (id, DELIVERY_ACTION_FIRING),
        Owed::Resolution { delivery_id, .. } => {
            let text = sql::resolution_owed(schema);
            let row = tx
                .fetch_one(
                    q(&text)
                        .bind(monitor_id)
                        .bind(firing_id)
                        .bind(FIRING_BUCKET)
                        .bind(DELIVERY_PENDING),
                )
                .await
                .map_err(db)?;
            let owed: Option<bool> = row.try_get("owed").map_err(db)?;
            if owed != Some(true) {
                return Ok((false, Vec::new()));
            }
            (delivery_id, DELIVERY_ACTION_RESOLVED)
        }
    };
    let written = insert_delivery(tx, schema, owner, id, monitor_id, firing_id, action).await?;
    Ok((true, written.into_iter().collect()))
}

/// `if evaluation_details_patch:`: a close merges a patch only when it isn't empty.
fn close_patch(patch: Option<&Json>) -> Option<&Json> {
    patch.filter(|p| p.truthy())
}

/// The closes' firing update: rows changed (0 or 1).
async fn close_open_firing(
    tx: &mut Tx<'_>,
    schema: &str,
    firing_id: &str,
    terminal_state: &str,
    ended_at: Timestamp,
    updated_at: Timestamp,
    patch: Option<&Json>,
) -> StoreResult<u64> {
    let patch = close_patch(patch);
    let text = sql::close_firing(schema, patch.is_some());
    let mut query = q(&text)
        .bind(terminal_state)
        .bind(PgTime(ended_at))
        .bind(PgTime(updated_at))
        .bind(firing_id);
    if let Some(patch) = patch {
        query = query.bind(PgJson(patch.clone()));
    }
    Ok(tx.execute(query).await.map_err(db)?.rows_affected())
}

async fn flip_pending(
    tx: &mut Tx<'_>,
    schema: &str,
    firing_id: &str,
    query_value: Option<f64>,
    updated_at: Timestamp,
) -> StoreResult<u64> {
    let text = sql::flip_pending(schema);
    Ok(tx
        .execute(
            q(&text)
                .bind(STATE_FIRING)
                .bind(query_value)
                .bind(PgTime(updated_at))
                .bind(firing_id)
                .bind(STATE_PENDING),
        )
        .await
        .map_err(db)?
        .rows_affected())
}

async fn patch_open_firing(
    tx: &mut Tx<'_>,
    schema: &str,
    firing_id: &str,
    patch: &Json,
    updated_at: Timestamp,
) -> StoreResult<u64> {
    let text = sql::patch_open_firing(schema);
    Ok(tx
        .execute(
            q(&text)
                .bind(PgJson(patch.clone()))
                .bind(PgTime(updated_at))
                .bind(firing_id),
        )
        .await
        .map_err(db)?
        .rows_affected())
}

/// Why `record_evaluation_outcome` stopped: a database error (`SQLAlchemyError`: rolled back to the
/// savepoint, logged, the write-back goes on) or anything else (raised: the whole write-back fails).
enum OutcomeFailure {
    Database(sqlx::Error),
    Raised(String),
}

/// `record_evaluation_outcome`'s statements, inside the savepoint.
async fn upsert_outcome(
    tx: &mut Tx<'_>,
    schema: &Tables,
    fence: &Fence,
    revision: Option<&str>,
    check_at: Timestamp,
    completed_at: Timestamp,
    observation: &EvaluationObservation,
) -> Result<(), OutcomeFailure> {
    let text = sql::outcome_prior(schema);
    let row = tx
        .fetch_optional(
            q(&text)
                .bind(&fence.monitor_id)
                .bind(schema.raw())
                .bind(revision),
        )
        .await
        .map_err(OutcomeFailure::Database)?;
    let Some(row) = row else {
        // Disabled, deleted or edited since the query: no record.
        return Ok(());
    };
    let read = || -> Result<(i64, Option<PriorOutcome>), sqlx::Error> {
        let expiry = i64::from(row.try_get::<i32, _>("group_expiry_seconds")?);
        let stored: Option<String> = row.try_get("outcome_monitor_id")?;
        let prior = match stored {
            None => None,
            Some(_) => Some(PriorOutcome {
                evaluation_revision: row.try_get("evaluation_revision")?,
                check_at: rows::time(&row, "check_at")?,
                groups: rows::json(&row, "groups")?,
                absent_groups: rows::json(&row, "absent_groups")?,
                absent_overflow_at: rows::opt_time(&row, "absent_overflow_at")?,
                last_success_at: rows::opt_time(&row, "last_success_at")?,
            }),
        };
        Ok((expiry, prior))
    };
    let (expiry, prior) = read().map_err(OutcomeFailure::Database)?;
    let record = next_record(
        prior.as_ref(),
        revision,
        check_at,
        completed_at,
        observation,
        expiry,
    )
    .map_err(OutcomeFailure::Raised)?;
    let Some(record) = record else {
        // The stored record holds this revision's check at or after this one.
        return Ok(());
    };
    let text = sql::upsert_outcome(schema);
    tx.execute(
        q(&text)
            .bind(&fence.monitor_id)
            .bind(record.evaluation_revision.as_deref())
            .bind(PgTime(record.check_at))
            .bind(record.evaluated_at.map(PgTime))
            .bind(PgTime(record.completed_at))
            .bind(&record.status)
            .bind(PgJson(record.limitations))
            .bind(record.last_success_at.map(PgTime))
            .bind(PgJson(record.groups))
            .bind(PgJson(record.absent_groups))
            .bind(record.absent_overflow_at.map(PgTime))
            .bind(PgJson(record.service_projection))
            .bind(schema.raw())
            .bind(PgTime(record.updated_at)),
    )
    .await
    .map_err(OutcomeFailure::Database)?;
    Ok(())
}

/// The latest-outcome record in its savepoint (`session.begin_nested()`): its error class when a
/// statement failed and the savepoint was rolled back, so the write-back goes on. The savepoint's
/// statements are counted as statements, as SQLAlchemy sends them through its cursor.
async fn record_outcome(
    tx: &mut Tx<'_>,
    schema: &Tables,
    fence: &Fence,
    revision: Option<&str>,
    check_at: Timestamp,
    completed_at: Timestamp,
    observation: &EvaluationObservation,
) -> StoreResult<Option<String>> {
    tx.execute(q(SAVEPOINT)).await.map_err(db)?;
    let recorded = upsert_outcome(
        &mut *tx,
        schema,
        fence,
        revision,
        check_at,
        completed_at,
        observation,
    )
    .await;
    let failed = match recorded {
        Ok(()) => match tx.execute(q(RELEASE_SAVEPOINT)).await {
            Ok(_) => return Ok(None),
            Err(error) => error,
        },
        Err(OutcomeFailure::Database(error)) => error,
        Err(OutcomeFailure::Raised(text)) => return Err(StoreError::Database(text)),
    };
    tx.execute(q(ROLLBACK_TO_SAVEPOINT)).await.map_err(|e| {
        StoreError::Database(format!("{} (after {})", describe(&e), describe(&failed)))
    })?;
    Ok(Some(error_class(&failed)))
}

/// `write_back_statement`: the next due time and the database clock, or none when the token no longer
/// holds the row (which the fence's lock rules out).
async fn write_back(
    tx: &mut Tx<'_>,
    schema: &Tables,
    fence: &Fence,
    finish: &FinishCheck,
) -> StoreResult<Option<(Timestamp, Timestamp)>> {
    let horizon = finish.catch_up_horizon_seconds;
    let completed = matches!(
        finish.outcome,
        WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry
    );
    let statement = sql::write_back(finish.outcome, completed && horizon.is_some());
    let mut values = vec![
        (slot::MONITOR, Value::Text(&fence.monitor_id)),
        (slot::TOKEN, Value::Text(&fence.token)),
    ];
    if !matches!(finish.outcome, WriteBackOutcome::Dropped) {
        values.push((slot::DUE, Value::Time(finish.claimed_due)));
    }
    match finish.outcome {
        WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry => {
            let Some(completed_at) = finish.evaluated_at else {
                return Err(StoreError::Database(format!(
                    "ValueError: A {} write-back records when the check completed",
                    finish.outcome.as_str()
                )));
            };
            values.push((slot::EVALUATED, Value::Time(completed_at)));
            if let Some(h) = horizon {
                values.push((slot::HORIZON, Value::Int(int4("horizon_seconds", h)?)));
            }
        }
        WriteBackOutcome::RetryScheduled => {
            let (Some(check_at), Some(delay)) = (finish.check_at, finish.retry_delay_seconds)
            else {
                return Err(StoreError::Database(
                    "ValueError: A scheduled retry records the failed check's time and the retry delay"
                        .into(),
                ));
            };
            values.push((slot::CHECK_AT, Value::Time(check_at)));
            values.push((slot::DELAY, Value::Int(int4("retry_delay", delay)?)));
        }
        WriteBackOutcome::HorizonSkipped => {
            let h = horizon.unwrap_or(CATCH_UP_HORIZON_SECONDS);
            values.push((slot::HORIZON, Value::Int(int4("horizon_seconds", h)?)));
        }
        // The recheck delay is fixed (`LIFECYCLE_RECHECK_SECONDS`); a skipped or dropped
        // check binds nothing more.
        WriteBackOutcome::LifecycleRefused
        | WriteBackOutcome::Skipped
        | WriteBackOutcome::Dropped => {}
    }
    let prepared = statement.prepare(schema)?;
    let query = prepared.bind(&values)?;
    let row = tx.fetch_optional(query).await.map_err(db)?;
    row.map(|r| Ok((rows::time(&r, "next_eval_at")?, rows::time(&r, "db_now")?)))
        .transpose()
        .map_err(db)
}

impl MonitorStore for InstallationStore {
    type Guard = PgGuard;

    // ---- reads ------------------------------------------------------------------------------------

    async fn check_lifecycle(&self) -> StoreResult<CheckLifecycle> {
        self.lifecycle().await
    }

    async fn get_monitor(&self, monitor_id: &str) -> StoreResult<Option<Monitor>> {
        let tables = self.tables()?;
        let text = sql::get_monitor(&tables);
        let rows = self.read(q(&text).bind(monitor_id)).await?;
        first(rows, |r| rows::monitor(r, &tables))
    }

    async fn active_silence(
        &self,
        monitor_id: &str,
        at: Timestamp,
    ) -> StoreResult<Option<Silence>> {
        let tables = self.tables()?;
        let text = sql::active_silence(&tables);
        let query = q(&text).bind(monitor_id).bind(PgTime(at)).bind(1_i64);
        first(self.read(query).await?, rows::silence)
    }

    async fn active_firing(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        let tables = self.tables()?;
        let text = sql::open_firings_but(&tables, true);
        let query = q(&text).bind(monitor_id).bind(STATE_UNHEALTHY).bind(1_i64);
        first(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn active_firings(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        let tables = self.tables()?;
        let text = sql::open_firings_but(&tables, false);
        let query = q(&text).bind(monitor_id).bind(STATE_UNHEALTHY);
        all(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn active_firing_for_group(
        &self,
        monitor_id: &str,
        dimensions: &Json,
    ) -> StoreResult<Option<Firing>> {
        let tables = self.tables()?;
        let text = sql::active_firing_for_group(&tables);
        let query = q(&text)
            .bind(monitor_id)
            .bind(STATE_UNHEALTHY)
            .bind(PgJson(dimensions.clone()))
            .bind(1_i64);
        first(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn open_no_data_range(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        let tables = self.tables()?;
        let text = sql::open_firings_in(&tables, true);
        let query = q(&text).bind(monitor_id).bind(STATE_NO_DATA).bind(1_i64);
        first(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn open_unhealthy_episodes(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        let tables = self.tables()?;
        let text = sql::open_firings_in(&tables, false);
        let query = q(&text).bind(monitor_id).bind(STATE_UNHEALTHY);
        all(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn was_announced(&self, monitor_id: &str, firing_id: &str) -> StoreResult<bool> {
        let tables = self.tables()?;
        let text = sql::was_announced(&tables);
        let query = q(&text)
            .bind(monitor_id)
            .bind(firing_id)
            .bind(FIRING_BUCKET)
            .bind(1_i64);
        Ok(!self.read(query).await?.is_empty())
    }

    async fn closed_announced_unresolved(
        &self,
        monitor_id: &str,
        closed_after: Timestamp,
        closed_before: Timestamp,
        limit: usize,
    ) -> StoreResult<Vec<Firing>> {
        let tables = self.tables()?;
        let text = sql::closed_announced_unresolved(&tables);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let query = q(&text)
            .bind(monitor_id)
            .bind(PgTime(closed_after))
            .bind(PgTime(closed_before))
            .bind(limit);
        all(self.read(query).await?, |r| rows::firing(r, &tables))
    }

    async fn encoding_version(&self) -> StoreResult<i64> {
        let text = sql::encoding_version(&self.tables()?);
        let rows = self.read(q(&text).bind(&self.installation)).await?;
        let version = first(rows, |r| r.try_get::<i64, _>("version"))?;
        // `version or 0`.
        Ok(version.unwrap_or(0))
    }

    fn driver_error_class(&self, error: &StoreError) -> String {
        crate::errors::driver_error_class(error)
    }

    async fn encodings(&self) -> StoreResult<Vec<(String, String)>> {
        let text = sql::encodings(&self.tables()?);
        let rows = self.read(q(&text).bind(&self.installation)).await?;
        all(rows, |r| {
            Ok((r.try_get("encoding_id")?, r.try_get("definition_json")?))
        })
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> StoreResult<Vec<AnomalyBand>> {
        let text = sql::anomaly_bands(&self.tables()?);
        let mut tx = Tx::begin_pooled(&self.pool, &self.meter)
            .await
            .map_err(db)?;
        let rows = tx.fetch_all(q(&text).bind(monitor_id).bind(version)).await;
        rollback(tx).await;
        match rows {
            Ok(rows) => all(rows, rows::anomaly_band),
            // A schema without the table yet has no bands: the monitor is learning. Any
            // other error fails the check.
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => Ok(Vec::new()),
            Err(error) => Err(db(error)),
        }
    }

    async fn row_cursor(&self, monitor_id: &str) -> StoreResult<Option<RowCursor>> {
        let text = sql::row_cursor(&self.tables()?);
        first(
            self.read(q(&text).bind(monitor_id)).await?,
            rows::row_cursor,
        )
    }

    /// The contracts' `page_unattempted_or_sending`, alone in a read transaction
    /// that ends within `budget_seconds`: at most one row, as a firing has one page row
    /// (`uq_monitor_delivery_firing_action`). The budget is one deadline, carried through each step
    /// ([`InstallationStore::read_within`]): what is left of it bounds the wait for a connection, the
    /// `BEGIN` and, on the server, the statement (`statement_timeout`, which covers its lock waits).
    /// Run out, the read is [`PageRead::OutOfTime`], and nothing of it is left on a connection; any
    /// other failure is the database's.
    async fn page_pending(&self, firing_id: &str, budget_seconds: f64) -> StoreResult<PageRead> {
        let tables = self.tables()?;
        let statement = sql::PAGE_UNATTEMPTED_OR_SENDING.prepare(&tables)?;
        let query = statement.bind(&[(slot::FIRING, Value::Text(firing_id))])?;
        let Some(rows) = self.read_within(query, budget_seconds).await? else {
            return Ok(PageRead::OutOfTime);
        };
        let found = first(rows, rows::page_pending)?;
        Ok(found.map_or(PageRead::NotPending, |(delivery_id, sender)| {
            PageRead::Pending(PagePending {
                firing_id: firing_id.to_string(),
                delivery_id,
                sender,
            })
        }))
    }

    // ---- the write guard ------------------------------------------------------------------------

    async fn write_guard(&self, monitor_id: &str, pipeline: &str) -> Result<PgGuard, GuardError> {
        let lock = self.lock_tables();
        let statement = sql::WRITE_GUARD_LOCK.prepare(&lock).map_err(guard_error)?;
        // `background_connection_slot(wait=False)`: no slot free is busy at once.
        let Ok(slot) = Arc::clone(&self.guard_slots).try_acquire_owned() else {
            return Err(GuardError::Busy);
        };
        let mut tx = Tx::begin_pooled(&self.pool, &self.meter)
            .await
            .map_err(guard_db)?;
        let key = format!("monitor-grouping:{}:{monitor_id}", self.installation);
        let acquired = match statement.bind(&[(slot::KEY, Value::Text(&key))]) {
            Ok(query) => tx
                .fetch_one(query)
                .await
                .and_then(|row| row.try_get::<bool, _>(0))
                .map_err(guard_db),
            Err(error) => Err(guard_error(error)),
        };
        match acquired {
            Ok(true) => {}
            Ok(false) => {
                rollback(tx).await;
                return Err(GuardError::Busy);
            }
            Err(error) => {
                rollback(tx).await;
                return Err(error);
            }
        }
        self.complete_guard(tx, slot, monitor_id, pipeline).await
    }

    async fn release_write_guard(&self, guard: PgGuard) {
        // The guard makes no writes. A failed commit releases locks when the transaction or
        // connection ends. Preserve the check result and log the error only when signals
        // are configured.
        let PgGuard {
            transaction,
            monitor_id,
            _slot,
        } = guard;
        if let Err(error) = transaction.commit().await {
            if let Some(signals) = &self.signals {
                signals.log(
                    Level::Error,
                    &format!(
                        "monitor_evaluator.write_guard_release_failed{} monitor_id={monitor_id}: {}",
                        signals.words().field(&self.installation),
                        python_text(&error)
                    ),
                );
            }
        }
    }

    async fn abandon_write_guard(&self, guard: PgGuard) {
        // Roll back after a failed write phase. Preserve the original failure if rollback also
        // fails.
        let _ = guard.transaction.rollback().await;
    }

    // ---- fenced writers -------------------------------------------------------------------------

    async fn create_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing: &Firing,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Firing>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        or_rollback!(tx, insert_firing(&mut tx, &s, firing).await);
        or_rollback!(
            tx,
            update_monitor_state(
                &mut tx,
                &s,
                MonitorRow::ById,
                new_monitor_state,
                last_evaluated_at,
                &firing.monitor_id,
            )
            .await
        );
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                firing.owner.effective(),
                &firing.monitor_id,
                &firing.id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back_created(&mut conn, &self.meter, &s, &firing.id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn close_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let closed = or_rollback!(
            tx,
            close_open_firing(
                &mut tx,
                &s,
                firing_id,
                terminal_state,
                ended_at,
                last_evaluated_at,
                patch,
            )
            .await
        );
        if closed == 0 {
            rollback(tx).await;
            return Ok(Committed::new(None, Vec::new()));
        }
        or_rollback!(
            tx,
            update_monitor_state(
                &mut tx,
                &s,
                MonitorRow::OfFiring,
                new_monitor_state,
                last_evaluated_at,
                firing_id,
            )
            .await
        );
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                firing_id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back(&mut conn, &self.meter, &s, firing_id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn update_monitor_metadata_only(
        &self,
        fence: &Fence,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<()> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        or_rollback!(
            tx,
            update_monitor_state(
                &mut tx,
                &s,
                MonitorRow::Live,
                new_monitor_state,
                last_evaluated_at,
                &fence.monitor_id,
            )
            .await
        );
        tx.commit().await.map_err(db)
    }

    async fn transition_pending_to_firing_atomic(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let flipped = or_rollback!(
            tx,
            flip_pending(&mut tx, &s, firing_id, query_value, last_evaluated_at).await
        );
        if flipped == 0 {
            rollback(tx).await;
            return Ok(Committed::new(None, Vec::new()));
        }
        or_rollback!(
            tx,
            update_monitor_state(
                &mut tx,
                &s,
                MonitorRow::OfFiring,
                new_monitor_state,
                last_evaluated_at,
                firing_id,
            )
            .await
        );
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                firing_id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back(&mut conn, &self.meter, &s, firing_id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn create_firing_only(
        &self,
        fence: &Fence,
        firing: &Firing,
        owed: &Owed,
    ) -> StoreResult<Committed<Firing>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        or_rollback!(tx, insert_firing(&mut tx, &s, firing).await);
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                firing.owner.effective(),
                &firing.monitor_id,
                &firing.id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back_created(&mut conn, &self.meter, &s, &firing.id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn close_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let closed = or_rollback!(
            tx,
            close_open_firing(
                &mut tx,
                &s,
                firing_id,
                terminal_state,
                ended_at,
                ended_at,
                patch
            )
            .await
        );
        if closed == 0 {
            rollback(tx).await;
            return Ok(Committed::new(None, Vec::new()));
        }
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                firing_id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back(&mut conn, &self.meter, &s, firing_id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn transition_pending_to_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        now: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let flipped = or_rollback!(
            tx,
            flip_pending(&mut tx, &s, firing_id, query_value, now).await
        );
        if flipped == 0 {
            rollback(tx).await;
            return Ok(Committed::new(None, Vec::new()));
        }
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                firing_id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back(&mut conn, &self.meter, &s, firing_id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn patch_open_firing_details(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        now: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let patched = or_rollback!(
            tx,
            patch_open_firing(&mut tx, &s, firing_id, patch, now).await
        );
        if patched == 0 {
            rollback(tx).await;
            return Ok(None);
        }
        tx.commit().await.map_err(db)?;
        read_back(&mut conn, &self.meter, &s, firing_id).await
    }

    async fn patch_open_firing_details_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let patched = or_rollback!(
            tx,
            patch_open_firing(&mut tx, &s, firing_id, patch, last_evaluated_at).await
        );
        if patched == 0 {
            rollback(tx).await;
            return Ok(None);
        }
        or_rollback!(
            tx,
            update_monitor_state(
                &mut tx,
                &s,
                MonitorRow::OfFiring,
                new_monitor_state,
                last_evaluated_at,
                firing_id,
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        read_back(&mut conn, &self.meter, &s, firing_id).await
    }

    async fn close_firing(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let closed = or_rollback!(
            tx,
            close_open_firing(
                &mut tx,
                &s,
                firing_id,
                terminal_state,
                ended_at,
                wall_now,
                patch
            )
            .await
        );
        if closed == 0 {
            rollback(tx).await;
            return Ok(Committed::new(None, Vec::new()));
        }
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                firing_id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back(&mut conn, &self.meter, &s, firing_id).await?;
        Ok(Committed::owing(stored, row_owed, written))
    }

    async fn mark_no_data_range_triggered(
        &self,
        fence: &Fence,
        firing_id: &str,
        key: &str,
        extra: &Json,
    ) -> StoreResult<()> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        // Read by ID without locking the row.
        let text = sql::firing_by_id(&s);
        let row = or_rollback!(
            tx,
            tx.fetch_optional(q(&text).bind(firing_id))
                .await
                .map_err(db)
        );
        let range = or_rollback!(
            tx,
            row.map(|r| rows::firing(&r, &s)).transpose().map_err(db)
        );
        let Some(range) = range.filter(Firing::is_open) else {
            rollback(tx).await;
            return Ok(());
        };
        let mut merged = struct_monitors::pyjson::merge(
            &range.evaluation_details,
            &Json::Object(vec![(key.to_string(), Json::Bool(true))]),
        );
        if extra.truthy() {
            merged = struct_monitors::pyjson::merge(&merged, extra);
        }
        let text = sql::set_firing_details(&s);
        or_rollback!(
            tx,
            tx.execute(q(&text).bind(PgJson(merged)).bind(firing_id))
                .await
                .map_err(db)
        );
        tx.commit().await.map_err(db)
    }

    async fn record_failed_check(
        &self,
        fence: &Fence,
        error: &str,
        unhealthy_after: i64,
        episode: &Firing,
        check_id: &str,
        keep_check_ids: usize,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        // `error[:4000]`: characters, as Python slices.
        let kept_error: String = error.chars().take(4000).collect();
        let window = format!(
            "$[last - {} to last]",
            i128::try_from(keep_check_ids).unwrap_or(i128::MAX) - 1
        );
        let text = sql::count_failed_check(&s);
        let counted = or_rollback!(
            tx,
            tx.fetch_optional(
                q(&text)
                    .bind(&kept_error)
                    .bind(check_id)
                    .bind(&window)
                    .bind(&fence.monitor_id),
            )
            .await
            .map_err(db)
        );
        let opens = match counted {
            None => false,
            Some(row) => {
                let read = (|| -> Result<bool, sqlx::Error> {
                    let failed = i64::from(row.try_get::<i32, _>("failed_checks_in_a_row")?);
                    let since = rows::opt_time(&row, "unhealthy_since")?;
                    Ok(since.is_none() && failed >= unhealthy_after)
                })();
                or_rollback!(tx, read.map_err(db))
            }
        };
        if !opens {
            // Counted (or not, for a gone monitor or a counted check): committed, no episode.
            tx.commit().await.map_err(db)?;
            return Ok(Committed::new(None, Vec::new()));
        }
        or_rollback!(tx, insert_firing(&mut tx, &s, episode).await);
        let text = sql::set_unhealthy_since(&s);
        or_rollback!(
            tx,
            tx.execute(
                q(&text)
                    .bind(PgTime(episode.started_at))
                    .bind(&fence.monitor_id),
            )
            .await
            .map_err(db)
        );
        let (row_owed, written) = or_rollback!(
            tx,
            owe(
                &mut tx,
                &s,
                &self.installation,
                &fence.monitor_id,
                &episode.id,
                owed
            )
            .await
        );
        tx.commit().await.map_err(db)?;
        let stored = read_back_created(&mut conn, &self.meter, &s, &episode.id).await?;
        Ok(Committed::owing(Some(stored), row_owed, written))
    }

    async fn clear_failed_checks(&self, fence: &Fence) -> StoreResult<()> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        let text = sql::clear_failed_checks(&s);
        or_rollback!(
            tx,
            tx.execute(q(&text).bind(&fence.monitor_id))
                .await
                .map_err(db)
        );
        tx.commit().await.map_err(db)
    }

    async fn save_row_batch(
        &self,
        fence: &Fence,
        cursor: Option<&RowCursor>,
        read_cursor: Option<&RowCursor>,
        firing: Option<&Firing>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> StoreResult<Committed<RowBatch>> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = begin_fenced(&mut conn, &self.meter, &s, fence).await?;
        if let Some(cursor) = cursor {
            // The compare-and-set: the cursor this check read must still be the stored one (none:
            // none stored yet), so two overlapping checks never emit the same rows twice. The row is
            // stamped with the machine's clock.
            let micros = cursor.ingested_at.unix_micros();
            let stored = match read_cursor {
                None => {
                    let text = sql::insert_row_cursor(&s);
                    tx.fetch_optional(
                        q(&text)
                            .bind(&fence.monitor_id)
                            .bind(micros)
                            .bind(cursor.row_hash.as_deref())
                            .bind(&self.installation)
                            .bind(PgTime(wall_now)),
                    )
                    .await
                }
                Some(read) => {
                    let text = sql::move_row_cursor(&s);
                    tx.fetch_optional(
                        q(&text)
                            .bind(micros)
                            .bind(cursor.row_hash.as_deref())
                            .bind(PgTime(wall_now))
                            .bind(&fence.monitor_id)
                            .bind(read.ingested_at.unix_micros())
                            .bind(read.row_hash.as_deref()),
                    )
                    .await
                }
            };
            if or_rollback!(tx, stored.map_err(db)).is_none() {
                // `StaleRowCursor`: another check moved the cursor; nothing is written.
                rollback(tx).await;
                return Ok(Committed::new(RowBatch::Stale, Vec::new()));
            }
        }
        let (mut row_owed, mut written) = (false, Vec::new());
        if let Some(firing) = firing {
            or_rollback!(tx, insert_firing(&mut tx, &s, firing).await);
            (row_owed, written) = or_rollback!(
                tx,
                owe(
                    &mut tx,
                    &s,
                    &self.installation,
                    &fence.monitor_id,
                    &firing.id,
                    owed
                )
                .await
            );
        }
        tx.commit().await.map_err(db)?;
        let stored = match firing {
            Some(firing) => Some(Box::new(
                read_back_created(&mut conn, &self.meter, &s, &firing.id).await?,
            )),
            None => None,
        };
        Ok(Committed::owing(RowBatch::Saved(stored), row_owed, written))
    }

    // ---- the last write-back and the release ------------------------------------------------------

    async fn finish_check(
        &self,
        fence: &Fence,
        finish: &FinishCheck,
    ) -> StoreResult<WriteBackResult> {
        let (mut conn, s) = self.writer().await?;
        let mut tx = match begin_fenced(&mut conn, &self.meter, &s, fence).await {
            Ok(tx) => tx,
            // A refusal is the write-back's answer, not an error (`WriteBackResult(refusal=...)`).
            Err(StoreError::Fenced(refusal)) => return Ok(WriteBackResult::refused(refusal)),
            Err(error) => return Err(error),
        };
        let completed = matches!(
            finish.outcome,
            WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry
        );
        let mut outcome_write_failed = None;
        if let (true, Some(observation)) = (completed, finish.observation.as_ref()) {
            let (Some(check_at), Some(completed_at)) = (finish.check_at, finish.evaluated_at)
            else {
                rollback(tx).await;
                return Err(StoreError::Database(
                    "AssertionError: a completed write-back without its check and completion times"
                        .into(),
                ));
            };
            outcome_write_failed = or_rollback!(
                tx,
                record_outcome(
                    &mut tx,
                    &s,
                    fence,
                    finish.evaluation_revision.as_deref(),
                    check_at,
                    completed_at,
                    observation,
                )
                .await
            );
        }
        let mut written = Vec::new();
        for intent in &finish.intents {
            if let Some(id) = or_rollback!(
                tx,
                insert_intent(&mut tx, &s, &self.installation, intent).await
            ) {
                written.push(id);
            }
        }
        for row in &finish.extra_rows {
            or_rollback!(tx, insert_firing(&mut tx, &s, row).await);
        }
        let updated = or_rollback!(tx, write_back(&mut tx, &s, fence, finish).await);
        let Some((next_eval_at, db_now)) = updated else {
            // The fence holds the row, so this can't happen; never commit half.
            rollback(tx).await;
            return Ok(WriteBackResult::refused(FenceRefusal::LeaseLost));
        };
        tx.commit().await.map_err(db)?;
        Ok(WriteBackResult {
            refusal: None,
            next_eval_at: Some(next_eval_at),
            delivery_ids: written,
            db_now: Some(db_now),
            outcome_write_failed,
        })
    }

    async fn release(&self, monitor_id: &str, token: &str) -> StoreResult<bool> {
        let tables = self.tables()?;
        let statement = sql::RELEASE.prepare(&tables)?;
        let query = statement.bind(&[
            (slot::MONITOR, Value::Text(monitor_id)),
            (slot::TOKEN, Value::Text(token)),
        ])?;
        let mut tx = Tx::begin_pooled(&self.pool, &self.meter)
            .await
            .map_err(db)?;
        let released = or_rollback!(tx, tx.fetch_optional(query).await.map_err(db));
        tx.commit().await.map_err(db)?;
        Ok(released.is_some())
    }
}
