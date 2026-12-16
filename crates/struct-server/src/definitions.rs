//! Encoding definitions in PostgreSQL, for compact Observation batches: ingest's
//! [`DefinitionStore`] over the installation's `observation_encodings` table, where publishing an
//! Observation stores its definitions.
//!
//! - **One transaction per batch.** All of a batch's lookups run in one transaction under a
//!   `statement_timeout` of ingest's [`STATEMENT_TIMEOUT`], and no query starts with less than that
//!   left before the batch stops waiting ([`query_may_start`]): PostgreSQL cancels a stalled query
//!   before the batch gives up on it.
//! - **Nothing held afterwards.** When a lookup returns, its connection is back in the pool; when
//!   it fails part-way or is dropped, the connection is closed rather than returned, so ingest can
//!   give the batch's fetch slot to the next one at once.
//! - **Bounded.** IDs are read one at a time, and reading stops after the answer that takes the
//!   text read past what the batch may hold.
//! - **PgBouncer.** Every statement is unnamed and the timeout is the transaction's own.

use sqlx::pool::PoolConnection;
use sqlx::postgres::PgConnection;
use sqlx::{Connection, PgPool, Postgres, Row};
use struct_ingest::observations::{
    query_may_start, DefinitionFuture, DefinitionStore, STATEMENT_TIMEOUT,
};
use struct_store::Schema;
use tokio::time::Instant;

const NO_TIME_FOR_A_QUERY: &str = "no time left for another definition query";

/// The installation's encoding definitions, in its schema.
pub struct PgDefinitions {
    pool: PgPool,
    /// `"<schema>".observation_encodings`.
    table: String,
}

impl PgDefinitions {
    pub fn new(pool: PgPool, schema: &Schema) -> PgDefinitions {
        PgDefinitions {
            pool,
            table: format!("{}.observation_encodings", schema.quoted()),
        }
    }
}

/// The connection one lookup uses: handed back with [`Held::release`] once its transaction has
/// ended, and closed if it is dropped any other way.
struct Held(Option<PoolConnection<Postgres>>);

impl Held {
    async fn release(mut self) {
        if let Some(mut connection) = self.0.take() {
            connection.return_to_pool().await;
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            drop(connection.detach());
        }
    }
}

fn failed(error: sqlx::Error) -> String {
    format!("Database error: {error}")
}

/// The lookups in one transaction. The outer error means the transaction did not end cleanly and
/// the connection must not be reused; the inner one is the lookup's answer.
async fn in_transaction(
    connection: &mut PgConnection,
    table: &str,
    encoding_ids: &[String],
    max_bytes: usize,
    deadline: Instant,
    found: &mut Vec<Option<String>>,
) -> Result<Result<(), String>, sqlx::Error> {
    let mut transaction = connection.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .persistent(false)
        .bind(format!("{}ms", STATEMENT_TIMEOUT.as_millis()))
        .execute(&mut *transaction)
        .await?;
    let sql = format!("SELECT definition_json FROM {table} WHERE encoding_id = $1");
    let sql = sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(sql.as_str()));
    let mut bytes = 0usize;
    let mut answer = Ok(());
    for encoding_id in encoding_ids {
        if bytes > max_bytes {
            break;
        }
        if !query_may_start(deadline) {
            answer = Err(NO_TIME_FOR_A_QUERY.to_string());
            break;
        }
        match sqlx::query(sql.clone())
            .persistent(false)
            .bind(encoding_id)
            .fetch_optional(&mut *transaction)
            .await
        {
            Ok(row) => {
                let text = match row {
                    Some(row) => Some(row.try_get::<String, _>(0)?),
                    None => None,
                };
                bytes = bytes.saturating_add(text.as_ref().map_or(0, String::len));
                found.push(text);
            }
            Err(error) => {
                answer = Err(failed(error));
                break;
            }
        }
    }
    // Only reads happened. After a statement failed, PostgreSQL has already aborted the
    // transaction, and either of these ends it.
    match answer {
        Ok(()) => transaction.commit().await?,
        Err(_) => transaction.rollback().await?,
    }
    Ok(answer)
}

impl DefinitionStore<()> for PgDefinitions {
    fn lookup<'a>(
        &'a self,
        _sender: &'a (),
        encoding_ids: &'a [String],
        max_bytes: usize,
        deadline: Instant,
        found: &'a mut Vec<Option<String>>,
    ) -> DefinitionFuture<'a, ()> {
        Box::pin(async move {
            if !query_may_start(deadline) {
                return Err(NO_TIME_FOR_A_QUERY.to_string());
            }
            let mut held = Held(Some(self.pool.acquire().await.map_err(failed)?));
            let Some(connection) = held.0.as_mut() else {
                return Err("the lookup's connection was already handed back".to_string());
            };
            let answer = in_transaction(
                connection,
                &self.table,
                encoding_ids,
                max_bytes,
                deadline,
                found,
            )
            .await
            .map_err(failed)?;
            held.release().await;
            answer
        })
    }

    fn source(&self) -> &'static str {
        "postgres"
    }
}
