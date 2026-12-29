//! Recorded deployments in PostgreSQL: `struct-api`'s [`DeploymentStore`] over the `deployments` table
//! (`0049_deployments.sql`) in the installation's schema.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, one per
//!   method.
//! - **A repeat.** The table's own unique constraint decides which of several calls with one key is
//!   kept, so calls at once keep one row and every one of them answers it.
//! - **The commit replaced.** The insert itself reads it, unless the caller gave one.
//! - **Names.** PostgreSQL lowercases both sides of a comparison, so a name always finds itself
//!   whatever the database's locale does with its letters.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::deployments::{DeploymentQuery, DeploymentRecord, DeploymentStore, SUCCESS};
use struct_api::store::StoreError;

use crate::Schema;

const COLUMNS: &str = "id, source, external_id, repository_owner, repository_name, environment, \
                       sha, previous_sha, status, deployed_at, created_at";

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
        self.pool.begin().await.map_err(failed)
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
        let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} ({COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8, ( \
                 SELECT sha FROM {table} \
                 WHERE lower(repository_owner) = lower($4) AND lower(repository_name) = lower($5) \
                   AND environment = $6 AND source = $2 AND status = $12 AND deployed_at < $10 \
                 ORDER BY deployed_at DESC, created_at DESC, id DESC LIMIT 1 \
             )), $9, $10, $11) \
             ON CONFLICT (source, external_id) DO NOTHING RETURNING {COLUMNS}"
        )))
        .persistent(false)
        .bind(&deployment.id)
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
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let row = match inserted {
            Some(row) => row,
            None => sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLUMNS} FROM {table} WHERE source = $1 AND external_id = $2"
            )))
            .persistent(false)
            .bind(&deployment.source)
            .bind(&deployment.external_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(failed)?,
        };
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
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.as_ref().map(record).transpose()
    }

    async fn list(&self, query: &DeploymentQuery) -> Result<Vec<DeploymentRecord>, StoreError> {
        let (owner, name) = match &query.repository {
            Some((owner, name)) => (Some(owner), Some(name)),
            None => (None, None),
        };
        let mut tx = self.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM {} \
             WHERE ($1::text IS NULL OR lower(repository_owner) = lower($1)) \
               AND ($2::text IS NULL OR lower(repository_name) = lower($2)) \
               AND ($3::text IS NULL OR environment = $3) \
               AND ($4::text IS NULL OR status = $4) \
               AND ($5::timestamptz IS NULL OR deployed_at >= $5) \
               AND ($6::timestamptz IS NULL OR deployed_at <= $6) \
             ORDER BY deployed_at DESC, id DESC LIMIT $7 OFFSET $8",
            self.table()
        )))
        .persistent(false)
        .bind(owner)
        .bind(name)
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
