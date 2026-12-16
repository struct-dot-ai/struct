//! For PgBouncer transaction pooling, execute each statement in an explicit
//! transaction using an unnamed sqlx prepared statement (`persistent(false)`).
//! The probe's `SET LOCAL` and the claim's `set_config(..., true)` apply only
//! to the current transaction.

use futures::TryStreamExt;
use sqlx::postgres::{PgArguments, PgConnection, PgPool, PgRow};
use sqlx::{Arguments, Connection, Either, Executor, Postgres, Transaction};

use super::bound::Bound;

/// One statement's rows, and the count its command tag ends with (`SELECT 3`, `UPDATE 1`,
/// `INSERT 0 1`; 0 for one without, `SET`).
#[derive(Debug, Default)]
pub struct Ran {
    pub rows: Vec<PgRow>,
    pub count: u64,
}

/// Where a statement, a transaction and a pool checkout are counted for
/// `monitor_evaluator.postgres_load`, and for which pool. Each is counted where Python's SQLAlchemy
/// events fire: a checkout once a connection is actually handed out (`checkout`), a statement right
/// before it is sent (`before_cursor_execute`), a transaction when it ends (`commit`, `rollback`).
/// A pool that times out counts nothing; a statement that fails stops the count there. The check's
/// store counts on it too ([`struct_monitors_postgres::StoreMeter`], pool `work`).
#[derive(Clone, Default)]
pub struct Meter {
    pub load: Option<std::sync::Arc<crate::signals::PostgresLoad>>,
    pub pool: &'static str,
}

impl Meter {
    pub fn statement(&self) {
        if let Some(load) = &self.load {
            load.statement(self.pool);
        }
    }

    pub fn transaction(&self) {
        if let Some(load) = &self.load {
            load.transaction(self.pool);
        }
    }

    pub fn checkout(&self) {
        if let Some(load) = &self.load {
            load.checkout(self.pool);
        }
    }
}

/// Count store checkouts, statements and transactions against the work pool.
impl struct_monitors_postgres::StoreMeter for Meter {
    fn checkout(&self) {
        Meter::checkout(self);
    }

    fn statement(&self) {
        Meter::statement(self);
    }

    fn transaction(&self) {
        Meter::transaction(self);
    }
}

/// Connections a pool has handed out now: its size less those idle (SQLAlchemy's `checkedout()`).
pub fn checked_out(pool: &PgPool) -> u64 {
    u64::from(pool.size()).saturating_sub(pool.num_idle() as u64)
}

/// [`run`], counted once it is sent.
pub async fn run_metered(
    conn: &mut PgConnection,
    bound: &Bound,
    meter: &Meter,
) -> Result<Ran, sqlx::Error> {
    run_counted(conn, bound, Some(meter)).await
}

/// [`transaction`], counted: the checkout once a connection is handed out, each statement as it is
/// sent, and the transaction as it ends.
pub async fn transaction_metered(
    pool: &PgPool,
    statements: &[Bound],
    end: End,
    meter: &Meter,
) -> Result<Vec<Ran>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    meter.checkout();
    counted_on_connection(&mut conn, statements, end, Some(meter)).await
}

/// End `tx` as `end` says, counting the transaction's end (Python's `commit`/`rollback` events).
pub async fn finish(
    tx: Transaction<'_, Postgres>,
    end: End,
    meter: &Meter,
) -> Result<(), sqlx::Error> {
    meter.transaction();
    match end {
        End::Commit => tx.commit().await,
        End::Rollback => tx.rollback().await,
    }
}

/// Run `bound` on `conn`, which is inside the caller's transaction.
pub async fn run(conn: &mut PgConnection, bound: &Bound) -> Result<Ran, sqlx::Error> {
    run_counted(conn, bound, None).await
}

async fn run_counted(
    conn: &mut PgConnection,
    bound: &Bound,
    meter: Option<&Meter>,
) -> Result<Ran, sqlx::Error> {
    let mut arguments = PgArguments::default();
    for param in &bound.params {
        arguments.add(param).map_err(sqlx::Error::Encode)?;
    }
    if let Some(meter) = meter {
        meter.statement();
    }
    let query =
        sqlx::query_with(sqlx::AssertSqlSafe(bound.sql.as_str()), arguments).persistent(false);
    let mut stream = conn.fetch_many(query);
    let mut ran = Ran::default();
    while let Some(item) = stream.try_next().await? {
        match item {
            Either::Left(done) => ran.count += done.rows_affected(),
            Either::Right(row) => ran.rows.push(row),
        }
    }
    Ok(ran)
}

/// How a transaction ends when every statement ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Commit,
    Rollback,
}

/// `statements` in one transaction on a connection of `pool`, in order, then `end`. On an error the
/// transaction rolls back and the error is returned (Python's session raises and rolls back).
pub async fn transaction(
    pool: &PgPool,
    statements: &[Bound],
    end: End,
) -> Result<Vec<Ran>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    on_connection(&mut conn, statements, end).await
}

/// [`transaction`] on a connection the caller holds (the probe runs its transactions on one).
pub async fn on_connection(
    conn: &mut PgConnection,
    statements: &[Bound],
    end: End,
) -> Result<Vec<Ran>, sqlx::Error> {
    counted_on_connection(conn, statements, end, None).await
}

async fn counted_on_connection(
    conn: &mut PgConnection,
    statements: &[Bound],
    end: End,
    meter: Option<&Meter>,
) -> Result<Vec<Ran>, sqlx::Error> {
    let none = Meter::default();
    let meter_or_none = meter.unwrap_or(&none);
    let mut tx = conn.begin().await?;
    let mut results = Vec::with_capacity(statements.len());
    for bound in statements {
        match run_counted(&mut tx, bound, meter).await {
            Ok(ran) => results.push(ran),
            Err(error) => {
                let _ = finish(tx, End::Rollback, meter_or_none).await;
                return Err(error);
            }
        }
    }
    finish(tx, end, meter_or_none).await?;
    Ok(results)
}
