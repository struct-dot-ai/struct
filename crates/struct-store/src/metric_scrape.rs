//! Metric scrape endpoints in PostgreSQL ([`PgScrapeStore`]), over `metric_scrape_endpoints`.
//!
//! An add counts the endpoints and inserts in one transaction under a transaction-scoped
//! advisory lock on the table, so two adds at once never both take the last place; the name's
//! unique constraint answers for a name another endpoint has. A claim and a record are single
//! conditional updates: a claim takes an endpoint's minute only when its last scrape started at
//! least the gap before, so two processes never both scrape it, and a record writes only when no
//! later scrape is recorded. Every statement is unnamed, so the store works through PgBouncer in
//! transaction mode, each in a transaction of its own.

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::error::ErrorKind;
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row};
use struct_scrape::store::{EndpointRecord, ScrapeStore, StoreError};

use crate::Schema;

const COLUMNS: &str = "id, name, url, preset, auth_type, credentials, enabled, created_by, last_scrape_at, last_success_at, last_error, last_samples, created_at, updated_at";
/// The unique constraint on an endpoint's name.
const NAME_CONSTRAINT: &str = "uq_metric_scrape_endpoint_name";

/// The scrape endpoints on one pool and one schema.
#[derive(Clone)]
pub struct PgScrapeStore {
    pool: PgPool,
    table: String,
}

impl PgScrapeStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgScrapeStore {
        PgScrapeStore {
            pool,
            table: format!("{}.metric_scrape_endpoints", schema.quoted()),
        }
    }
}

fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError::Failed(error.to_string())
}

fn endpoint_of(row: &PgRow) -> Result<EndpointRecord, sqlx::Error> {
    Ok(EndpointRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        preset: row.try_get("preset")?,
        auth_type: row.try_get("auth_type")?,
        credentials: row.try_get("credentials")?,
        enabled: row.try_get("enabled")?,
        created_by: row.try_get("created_by")?,
        last_scrape_at: row.try_get("last_scrape_at")?,
        last_success_at: row.try_get("last_success_at")?,
        last_error: row.try_get("last_error")?,
        last_samples: row.try_get("last_samples")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

#[async_trait]
impl ScrapeStore for PgScrapeStore {
    async fn endpoints(&self, enabled_only: bool) -> Result<Vec<EndpointRecord>, StoreError> {
        let sql = format!(
            "SELECT {COLUMNS} FROM {}{} ORDER BY name",
            self.table,
            if enabled_only { " WHERE enabled" } else { "" }
        );
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter()
            .map(endpoint_of)
            .collect::<Result<_, _>>()
            .map_err(failed)
    }

    async fn add(
        &self,
        endpoint: EndpointRecord,
        limit: usize,
    ) -> Result<EndpointRecord, StoreError> {
        let mut tx = self.pool.begin().await.map_err(failed)?;
        q("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&self.table)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let count: i64 = q(&format!("SELECT count(*) FROM {}", self.table))
            .fetch_one(&mut *tx)
            .await
            .and_then(|row| row.try_get(0))
            .map_err(failed)?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= limit {
            return Err(StoreError::LimitReached);
        }
        let sql = format!(
            "INSERT INTO {} ({COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING {COLUMNS}",
            self.table
        );
        let inserted = q(&sql)
            .bind(&endpoint.id)
            .bind(&endpoint.name)
            .bind(&endpoint.url)
            .bind(&endpoint.preset)
            .bind(&endpoint.auth_type)
            .bind(&endpoint.credentials)
            .bind(endpoint.enabled)
            .bind(&endpoint.created_by)
            .bind(endpoint.last_scrape_at)
            .bind(endpoint.last_success_at)
            .bind(&endpoint.last_error)
            .bind(endpoint.last_samples)
            .bind(endpoint.created_at)
            .bind(endpoint.updated_at)
            .fetch_one(&mut *tx)
            .await;
        let row = match inserted {
            Ok(row) => row,
            Err(sqlx::Error::Database(error))
                if error.kind() == ErrorKind::UniqueViolation
                    && error.constraint() == Some(NAME_CONSTRAINT) =>
            {
                return Err(StoreError::NameTaken)
            }
            Err(error) => return Err(failed(error)),
        };
        let stored = endpoint_of(&row).map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(stored)
    }

    async fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<EndpointRecord>, StoreError> {
        let sql = format!(
            "UPDATE {} SET enabled = $2, updated_at = $3 WHERE id = $1 RETURNING {COLUMNS}",
            self.table
        );
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let row = q(&sql)
            .bind(id)
            .bind(enabled)
            .bind(at)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.as_ref().map(endpoint_of).transpose().map_err(failed)
    }

    async fn remove(&self, id: &str) -> Result<bool, StoreError> {
        let sql = format!("DELETE FROM {} WHERE id = $1", self.table);
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let done = q(&sql).bind(id).execute(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected() > 0)
    }

    async fn claim(&self, id: &str, at: DateTime<Utc>, gap: TimeDelta) -> Result<bool, StoreError> {
        let sql = format!(
            "UPDATE {} SET last_scrape_at = $2 WHERE id = $1 AND enabled AND (last_scrape_at IS NULL OR last_scrape_at <= $3)",
            self.table
        );
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let done = q(&sql)
            .bind(id)
            .bind(at)
            .bind(at - gap)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected() > 0)
    }

    async fn record(
        &self,
        id: &str,
        at: DateTime<Utc>,
        error: Option<&str>,
        samples: Option<i32>,
    ) -> Result<(), StoreError> {
        let sql = format!(
            "UPDATE {} SET last_scrape_at = $2, last_error = $3, last_samples = $4, \
             last_success_at = CASE WHEN $3::text IS NULL THEN $2 ELSE last_success_at END \
             WHERE id = $1 AND (last_scrape_at IS NULL OR last_scrape_at <= $2)",
            self.table
        );
        let mut tx = self.pool.begin().await.map_err(failed)?;
        q(&sql)
            .bind(id)
            .bind(at)
            .bind(error)
            .bind(samples)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }
}
