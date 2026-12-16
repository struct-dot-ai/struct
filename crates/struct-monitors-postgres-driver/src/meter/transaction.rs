//! [`StoreMeter`] tracks `monitor_evaluator.postgres_load` for [`PgStore`](crate::PgStore) using
//! SQLAlchemy event boundaries. Count a checkout when the pool supplies a connection, a statement
//! just before sending it and a transaction when issuing `COMMIT` or `ROLLBACK`. Savepoint
//! commands count as statements. `BEGIN` counts as neither.
//!
//! The store sends nothing but through a [`Tx`], which counts each statement it sends and its own
//! end, once.

use std::sync::Arc;

use sqlx::postgres::{PgArguments, PgConnection, PgPool, PgQueryResult, PgRow, Postgres};
use sqlx::query::Query;
use sqlx::{Connection, Execute, Transaction};

/// Where a store counts what it sends; [`PgStore::with_meter`](crate::PgStore::with_meter) sets it,
/// and a store without one counts nothing. Called on the store's task between its awaits: cheap, and
/// never blocking.
pub trait StoreMeter: Send + Sync {
    /// The pool handed a connection out. A pool that runs out of time hands none out.
    fn checkout(&self);
    /// A statement is about to be sent: once, whether it then succeeds or fails. One that is never
    /// sent (a value that doesn't encode, a statement after one that failed, a schema that can't
    /// be named) is never counted.
    fn statement(&self);
    /// A transaction's `COMMIT` or `ROLLBACK` is about to be sent, or the transaction was dropped open
    /// (a cancelled check) and sqlx queued its `ROLLBACK`: once per transaction.
    fn transaction(&self);
}

/// Counts nothing: a store's meter until it is given one.
pub(crate) struct Unmetered;

impl StoreMeter for Unmetered {
    fn checkout(&self) {}
    fn statement(&self) {}
    fn transaction(&self) {}
}

/// A transaction of the store's: every statement sent through it counted right before it is sent,
/// and its end counted once, at [`Tx::commit`] or [`Tx::rollback`] or, dropped open, at the
/// `ROLLBACK` sqlx queues then.
pub(crate) struct Tx<'c> {
    transaction: Transaction<'c, Postgres>,
    end: End,
}

/// A transaction's end, counted once: when it is asked for, or when the transaction is dropped
/// without it.
struct End {
    meter: Arc<dyn StoreMeter>,
    counted: bool,
}

impl End {
    fn new(meter: &Arc<dyn StoreMeter>) -> End {
        End {
            meter: Arc::clone(meter),
            counted: false,
        }
    }

    fn count(&mut self) {
        if !self.counted {
            self.counted = true;
            self.meter.transaction();
        }
    }

    fn disarm(&mut self) {
        self.counted = true;
    }
}

impl Drop for End {
    fn drop(&mut self) {
        // Dropped open: sqlx queued the `ROLLBACK`, sent as the connection is next used or returned.
        self.count();
    }
}

impl<'c> Tx<'c> {
    /// `BEGIN` on a connection the caller holds (a writer's, counted when it was checked out).
    pub(crate) async fn begin(
        conn: &'c mut PgConnection,
        meter: &Arc<dyn StoreMeter>,
    ) -> Result<Tx<'c>, sqlx::Error> {
        let mut end = End::new(meter);
        match conn.begin().await {
            Ok(transaction) => Ok(Tx { transaction, end }),
            Err(error) => {
                end.disarm();
                Err(error)
            }
        }
    }
}

impl Tx<'static> {
    /// `pool.begin()` with its two steps apart: a connection from `pool`, counted as a checkout
    /// once it is handed out, then `BEGIN` on it.
    pub(crate) async fn begin_pooled(
        pool: &PgPool,
        meter: &Arc<dyn StoreMeter>,
    ) -> Result<Tx<'static>, sqlx::Error> {
        let conn = pool.acquire().await?;
        meter.checkout();
        // What `Pool::begin` runs on the connection it acquired. Holding `End` across `BEGIN`
        // counts the rollback sqlx 0.9 queues when `BEGIN` is cancelled mid-flight, while
        // disarming it on `Err` avoids counting a failed `BEGIN` that never started a transaction.
        let mut end = End::new(meter);
        match Transaction::begin(conn, None).await {
            Ok(transaction) => Ok(Tx { transaction, end }),
            Err(error) => {
                end.disarm();
                Err(error)
            }
        }
    }
}

impl Tx<'_> {
    /// `query`, counted and ready to send. Its arguments are taken first: a value that didn't encode
    /// is the error sqlx returns before it sends anything (`Error::Encode`), and no statement is
    /// counted. Every statement of the store is sqlx's unnamed one (`persistent(false)`).
    fn sending<'q>(
        &self,
        mut query: Query<'q, Postgres, PgArguments>,
    ) -> Result<Query<'q, Postgres, PgArguments>, sqlx::Error> {
        let arguments = Execute::take_arguments(&mut query)
            .map_err(sqlx::Error::Encode)?
            .unwrap_or_default();
        let sql = Execute::sql(query);
        self.end.meter.statement();
        Ok(sqlx::query_with(sql, arguments).persistent(false))
    }

    pub(crate) async fn execute(
        &mut self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<PgQueryResult, sqlx::Error> {
        let query = self.sending(query)?;
        query.execute(&mut *self.transaction).await
    }

    pub(crate) async fn fetch_optional(
        &mut self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<Option<PgRow>, sqlx::Error> {
        let query = self.sending(query)?;
        query.fetch_optional(&mut *self.transaction).await
    }

    pub(crate) async fn fetch_one(
        &mut self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<PgRow, sqlx::Error> {
        let query = self.sending(query)?;
        query.fetch_one(&mut *self.transaction).await
    }

    pub(crate) async fn fetch_all(
        &mut self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<Vec<PgRow>, sqlx::Error> {
        let query = self.sending(query)?;
        query.fetch_all(&mut *self.transaction).await
    }

    /// `COMMIT`, counted as it is issued; one that fails ends the transaction all the same.
    pub(crate) async fn commit(self) -> Result<(), sqlx::Error> {
        let Tx {
            transaction,
            mut end,
        } = self;
        end.count();
        transaction.commit().await
    }

    /// `ROLLBACK`, counted as it is issued.
    pub(crate) async fn rollback(self) -> Result<(), sqlx::Error> {
        let Tx {
            transaction,
            mut end,
        } = self;
        end.count();
        transaction.rollback().await
    }
}
