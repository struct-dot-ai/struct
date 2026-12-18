//! Explore's saved queries in PostgreSQL: `struct-api`'s [`SavedQueryStore`] over the
//! `explore_saved_queries` table (`0048_explore_saved_queries.sql`) in the installation's schema.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, one per
//!   method.
//! - **The limit.** A save counts the rows and inserts under a transaction-level advisory lock on
//!   `explore_saved_queries:<schema>`, so two saves at once never both take the last place.
//! - **Who changes and deletes.** The statement itself names who may: a change matches the owner, a
//!   delete the owner or, for an administrator, a team query. A query made private meanwhile is not
//!   deleted by an administrator.
//! - **Order.** A tab's list sorts by name, then id, in the database's collation.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::saved_queries::{
    Added, SavedQueryChange, SavedQueryRecord, SavedQueryStore, TEAM,
};
use struct_api::store::StoreError;

use crate::Schema;

const COLUMNS: &str =
    "id, owner_user_id, signal, name, visibility, document_text, created_at, updated_at";

/// `struct-api`'s saved-query store, on one pool and one schema.
#[derive(Clone)]
pub struct PgSavedQueryStore {
    pool: PgPool,
    schema: Schema,
}

impl PgSavedQueryStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgSavedQueryStore {
        PgSavedQueryStore { pool, schema }
    }

    fn table(&self) -> String {
        format!("{}.explore_saved_queries", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        self.pool.begin().await.map_err(failed)
    }
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

fn record(row: &PgRow) -> Result<SavedQueryRecord, StoreError> {
    Ok(SavedQueryRecord {
        id: row.try_get("id").map_err(failed)?,
        owner_user_id: row.try_get("owner_user_id").map_err(failed)?,
        signal: row.try_get("signal").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        visibility: row.try_get("visibility").map_err(failed)?,
        document_text: row.try_get("document_text").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

#[async_trait]
impl SavedQueryStore for PgSavedQueryStore {
    async fn visible(
        &self,
        user_id: &str,
        signal: &str,
    ) -> Result<Vec<SavedQueryRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {} WHERE signal = $1 AND (visibility = $2 OR owner_user_id = $3) \
             ORDER BY name, id",
            self.table()
        )))
        .persistent(false)
        .bind(signal)
        .bind(TEAM)
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(record).collect()
    }

    async fn get(&self, id: &str) -> Result<Option<SavedQueryRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {} WHERE id = $1",
            self.table()
        )))
        .persistent(false)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.as_ref().map(record).transpose()
    }

    async fn add(&self, query: SavedQueryRecord, limit: u64) -> Result<Added, StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .persistent(false)
            .bind(format!("explore_saved_queries:{}", self.schema.name()))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {}",
            self.table()
        )))
        .persistent(false)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        if u64::try_from(count).unwrap_or(0) >= limit {
            return Ok(Added::Full);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} (id, owner_user_id, signal, name, visibility, document_text, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING {COLUMNS}",
            self.table()
        )))
        .persistent(false)
        .bind(&query.id)
        .bind(&query.owner_user_id)
        .bind(&query.signal)
        .bind(&query.name)
        .bind(&query.visibility)
        .bind(&query.document_text)
        .bind(query.created_at)
        .bind(query.updated_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        let stored = record(&row)?;
        tx.commit().await.map_err(failed)?;
        Ok(Added::Stored(stored))
    }

    async fn change(
        &self,
        id: &str,
        owner_user_id: &str,
        change: &SavedQueryChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SavedQueryRecord>, StoreError> {
        let (text, signal) = match &change.document {
            Some((text, signal)) => (Some(text.as_str()), Some(signal.as_str())),
            None => (None, None),
        };
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET name = COALESCE($3, name), visibility = COALESCE($4, visibility), \
             document_text = COALESCE($5, document_text), signal = COALESCE($6, signal), updated_at = $7 \
             WHERE id = $1 AND owner_user_id = $2 RETURNING {COLUMNS}",
            self.table()
        )))
        .persistent(false)
        .bind(id)
        .bind(owner_user_id)
        .bind(change.name.as_deref())
        .bind(change.visibility.as_deref())
        .bind(text)
        .bind(signal)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let changed = row.as_ref().map(record).transpose()?;
        tx.commit().await.map_err(failed)?;
        Ok(changed)
    }

    async fn remove(&self, id: &str, user_id: &str, admin: bool) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        let done = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE id = $1 AND (owner_user_id = $2 OR ($3 AND visibility = $4))",
            self.table()
        )))
        .persistent(false)
        .bind(id)
        .bind(user_id)
        .bind(admin)
        .bind(TEAM)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected() > 0)
    }
}
