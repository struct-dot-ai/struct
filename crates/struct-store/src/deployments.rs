//! Recorded deployments in PostgreSQL: `struct-api`'s [`DeploymentStore`] over the `deployments` table
//! (`0049_deployments.sql`) in the installation's schema.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, one per
//!   method.
//! - **A repeat.** Calls with one key take turns under a transaction-level advisory lock, and each
//!   looks for the key before it inserts. So calls at once keep one row that every one of them answers,
//!   and what a repeat says otherwise is never checked. The table's unique constraint stands behind it.
//! - **The commit replaced.** The insert itself reads it, unless the caller gave one.
//! - **Names.** The server writes and asks for each name's [`name_key`], so PostgreSQL compares plain
//!   text and its locale changes nothing.
//! - **Waiting.** PostgreSQL ends a statement after [`STATEMENT_LIMIT`]. A call dropped while it waits
//!   for a lock gives its connection back by then, and its transaction is rolled back.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::deployments::{
    name_key, DeploymentQuery, DeploymentRecord, DeploymentStore, SUCCESS,
};
use struct_api::store::StoreError;

use crate::Schema;

const COLUMNS: &str = "id, source, external_id, repository_owner, repository_name, environment, \
                       sha, previous_sha, status, deployed_at, created_at";

/// How long one statement may take, waiting for a lock included.
const STATEMENT_LIMIT: &str = "2s";

/// `struct-api`'s deployment store, on one pool and one schema.
#[derive(Clone)]
pub struct PgDeploymentStore {
    pool: PgPool,
    schema: Schema,
}

impl PgDeploymentStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgDeploymentStore {
        PgDeploymentStore { pool, schema }
    }

    fn table(&self) -> String {
        format!("{}.deployments", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        let mut tx = self.pool.begin().await.map_err(failed)?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .persistent(false)
            .bind(STATEMENT_LIMIT)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        Ok(tx)
    }
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

fn record(row: &PgRow) -> Result<DeploymentRecord, StoreError> {
    Ok(DeploymentRecord {
        id: row.try_get("id").map_err(failed)?,
        source: row.try_get("source").map_err(failed)?,
        external_id: row.try_get("external_id").map_err(failed)?,
        repository_owner: row.try_get("repository_owner").map_err(failed)?,
        repository_name: row.try_get("repository_name").map_err(failed)?,
        environment: row.try_get("environment").map_err(failed)?,
        sha: row.try_get("sha").map_err(failed)?,
        previous_sha: row.try_get("previous_sha").map_err(failed)?,
        status: row.try_get("status").map_err(failed)?,
        deployed_at: row.try_get("deployed_at").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
    })
}

#[async_trait]
impl DeploymentStore for PgDeploymentStore {
    async fn record(&self, deployment: DeploymentRecord) -> Result<DeploymentRecord, StoreError> {
        let table = self.table();
        let mut tx = self.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .persistent(false)
            .bind(format!(
                "deployments:{}:{}:{}",
                self.schema.name(),
                deployment.source,
                deployment.external_id
            ))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let first = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {table} WHERE source = $1 AND external_id = $2"
        )))
        .persistent(false)
        .bind(&deployment.source)
        .bind(&deployment.external_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        if let Some(first) = first {
            tx.commit().await.map_err(failed)?;
            return record(&first);
        }
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} ({COLUMNS}, owner_key, name_key) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8, ( \
                 SELECT sha FROM {table} \
                 WHERE owner_key = $13 AND name_key = $14 AND environment = $6 \
                   AND status = $12 AND deployed_at < $10 \
                 ORDER BY deployed_at DESC, created_at DESC, id DESC LIMIT 1 \
             )), $9, $10, $11, $13, $14) RETURNING {COLUMNS}"
        )))
        .persistent(false)
        .bind(deployment.id.to_ascii_lowercase())
        .bind(&deployment.source)
        .bind(&deployment.external_id)
        .bind(&deployment.repository_owner)
        .bind(&deployment.repository_name)
        .bind(&deployment.environment)
        .bind(&deployment.sha)
        .bind(&deployment.previous_sha)
        .bind(&deployment.status)
        .bind(deployment.deployed_at)
        .bind(deployment.created_at)
        .bind(SUCCESS)
        .bind(name_key(&deployment.repository_owner))
        .bind(name_key(&deployment.repository_name))
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        let kept = record(&row)?;
        tx.commit().await.map_err(failed)?;
        Ok(kept)
    }

    async fn get(&self, id: &str) -> Result<Option<DeploymentRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {} WHERE id = $1",
            self.table()
        )))
        .persistent(false)
        .bind(id.to_ascii_lowercase())
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.as_ref().map(record).transpose()
    }

    async fn list(&self, query: &DeploymentQuery) -> Result<Vec<DeploymentRecord>, StoreError> {
        let repository = query.repository.as_ref();
        let mut tx = self.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {} \
             WHERE ($1::text IS NULL OR owner_key = $1) \
               AND ($2::text IS NULL OR name_key = $2) \
               AND ($3::text IS NULL OR environment = $3) \
               AND ($4::text IS NULL OR status = $4) \
               AND ($5::timestamptz IS NULL OR deployed_at >= $5) \
               AND ($6::timestamptz IS NULL OR deployed_at <= $6) \
             ORDER BY deployed_at DESC, id DESC LIMIT $7 OFFSET $8",
            self.table()
        )))
        .persistent(false)
        .bind(repository.map(|(owner, _)| name_key(owner)))
        .bind(repository.map(|(_, name)| name_key(name)))
        .bind(&query.environment)
        .bind(&query.status)
        .bind(query.since)
        .bind(query.until)
        .bind(i64::from(query.limit))
        .bind(i64::try_from(query.offset).unwrap_or(i64::MAX))
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(record).collect()
    }
}
