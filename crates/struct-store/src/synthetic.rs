//! `struct-api`'s synthetic monitor store ([`SyntheticStore`]) in PostgreSQL, on the
//! `synthetic_monitors` table.
//!
//! A run is claimed and recorded in one statement each, so any number of copies of the server can
//! run the schedule at once: the claim moves `next_run_at` only where it is still due, and the
//! record is fenced on `last_run_at` and counts the failed runs in a row from the row itself.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_api::synthetic::store::{
    Expected, RunRecord, SyntheticChange, SyntheticRecord, SyntheticStore, SyntheticStoreError,
};

use crate::Schema;

/// How long an add waits for the synthetic monitors' guard before it fails.
const GUARD_WAIT: &str = "10s";

/// The unique constraint on a synthetic monitor's name.
const NAME_CONSTRAINT: &str = "uq_synthetic_monitor_name";

/// A synthetic monitor's columns as [`record_from_row`] reads them.
const COLUMNS: &str =
    "id, name, url, method, headers, interval_seconds::bigint AS interval_seconds, \
     timeout_seconds::bigint AS timeout_seconds, assertions, locations, enabled, alert_monitor_id, \
     created_by, next_run_at, consecutive_failures::bigint AS consecutive_failures, last_run_at, \
     last_success_at, last_status_code::bigint AS last_status_code, \
     last_duration_ms::bigint AS last_duration_ms, last_error, created_at, updated_at";

/// What a change compares, after its id, when it is given a definition to expect: the URL, the
/// method, the sealed headers and the assertions, as `$2` to `$5`, and `$6` whether to compare.
const EXPECTING: &str = "($6::boolean IS NOT TRUE OR (url = $2 AND method = $3 \
     AND headers IS NOT DISTINCT FROM $4 AND assertions = $5::jsonb))";

/// The synthetic monitor store on one pool and one schema.
#[derive(Clone)]
pub struct PgSyntheticStore {
    pool: PgPool,
    schema: Schema,
}

impl PgSyntheticStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgSyntheticStore {
        PgSyntheticStore { pool, schema }
    }

    fn table(&self) -> String {
        format!("{}.synthetic_monitors", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, SyntheticStoreError> {
        self.pool.begin().await.map_err(failed)
    }

    /// The rows `sql` returns, in a transaction of their own.
    async fn records(
        &self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<Vec<SyntheticRecord>, SyntheticStoreError> {
        let mut tx = self.begin().await?;
        let rows = query
            .fetch_all(&mut *tx)
            .await
            .map_err(name_taken_or_failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(record_from_row).collect()
    }
}

#[async_trait]
impl SyntheticStore for PgSyntheticStore {
    async fn list(&self, enabled_only: bool) -> Result<Vec<SyntheticRecord>, SyntheticStoreError> {
        let sql = format!(
            "SELECT {COLUMNS} FROM {} WHERE enabled OR NOT $1 ORDER BY name COLLATE \"C\", id",
            self.table()
        );
        self.records(q(&sql).bind(enabled_only)).await
    }

    async fn get(&self, id: &str) -> Result<Option<SyntheticRecord>, SyntheticStoreError> {
        let sql = format!("SELECT {COLUMNS} FROM {} WHERE id = $1", self.table());
        Ok(self.records(q(&sql).bind(id)).await?.into_iter().next())
    }

    async fn add(
        &self,
        record: SyntheticRecord,
        limit: usize,
    ) -> Result<SyntheticRecord, SyntheticStoreError> {
        let mut tx = self.begin().await?;
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_WAIT)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        q("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("synthetic_monitors:{}", self.schema.name()))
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
            return Err(SyntheticStoreError::LimitReached);
        }
        let sql = format!(
            "INSERT INTO {} (id, name, url, method, headers, interval_seconds, timeout_seconds, \
             assertions, locations, enabled, alert_monitor_id, created_by, next_run_at, \
             created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, now(), now()) \
             RETURNING {COLUMNS}",
            self.table()
        );
        let row = q(&sql)
            .bind(&record.id)
            .bind(&record.name)
            .bind(&record.url)
            .bind(&record.method)
            .bind(&record.headers)
            .bind(int(record.interval_seconds)?)
            .bind(int(record.timeout_seconds)?)
            .bind(&record.assertions)
            .bind(Value::from(record.locations.clone()))
            .bind(record.enabled)
            .bind(&record.alert_monitor_id)
            .bind(&record.created_by)
            .bind(record.next_run_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(name_taken_or_failed)?;
        let stored = record_from_row(&row)?;
        tx.commit().await.map_err(failed)?;
        Ok(stored)
    }

    async fn change(
        &self,
        id: &str,
        change: &SyntheticChange,
        expecting: Option<&Expected>,
    ) -> Result<Option<SyntheticRecord>, SyntheticStoreError> {
        let expected = expecting.cloned();
        let bind_expected = |query: Query<'static, Postgres, PgArguments>| {
            query
                .bind(expected.as_ref().map(|e| e.url.clone()))
                .bind(expected.as_ref().map(|e| e.method.clone()))
                .bind(expected.as_ref().and_then(|e| e.headers.clone()))
                .bind(expected.as_ref().map(|e| e.assertions.clone()))
                .bind(expected.is_some())
        };
        if change.is_empty() {
            let sql = format!(
                "SELECT {COLUMNS} FROM {} WHERE id = $1 AND {EXPECTING}",
                self.table()
            );
            let query = bind_expected(q_owned(sql).bind(id.to_owned()));
            return Ok(self.records(query).await?.into_iter().next());
        }
        // Each column: `$n` whether to write it and `$n+1` its value.
        let sql = format!(
            "UPDATE {} SET \
             name = CASE WHEN $7 THEN $8 ELSE name END, \
             url = CASE WHEN $9 THEN $10 ELSE url END, \
             method = CASE WHEN $11 THEN $12 ELSE method END, \
             headers = CASE WHEN $13 THEN $14 ELSE headers END, \
             interval_seconds = CASE WHEN $15 THEN $16 ELSE interval_seconds END, \
             timeout_seconds = CASE WHEN $17 THEN $18 ELSE timeout_seconds END, \
             assertions = CASE WHEN $19 THEN $20::jsonb ELSE assertions END, \
             enabled = CASE WHEN $21 THEN $22 ELSE enabled END, \
             alert_monitor_id = CASE WHEN $23 THEN $24 ELSE alert_monitor_id END, \
             next_run_at = CASE WHEN $25 THEN $26 ELSE next_run_at END, \
             updated_at = now() \
             WHERE id = $1 AND {EXPECTING} RETURNING {COLUMNS}",
            self.table()
        );
        let c = change;
        let query = bind_expected(q_owned(sql).bind(id.to_owned()))
            .bind(c.name.is_some())
            .bind(c.name.clone())
            .bind(c.url.is_some())
            .bind(c.url.clone())
            .bind(c.method.is_some())
            .bind(c.method.clone())
            .bind(c.headers.is_some())
            .bind(c.headers.clone().flatten())
            .bind(c.interval_seconds.is_some())
            .bind(c.interval_seconds.map(int).transpose()?)
            .bind(c.timeout_seconds.is_some())
            .bind(c.timeout_seconds.map(int).transpose()?)
            .bind(c.assertions.is_some())
            .bind(c.assertions.clone())
            .bind(c.enabled.is_some())
            .bind(c.enabled)
            .bind(c.alert_monitor_id.is_some())
            .bind(c.alert_monitor_id.clone().flatten())
            .bind(c.next_run_at.is_some())
            .bind(c.next_run_at.flatten());
        Ok(self.records(query).await?.into_iter().next())
    }

    async fn remove(&self, id: &str) -> Result<bool, SyntheticStoreError> {
        let sql = format!("DELETE FROM {} WHERE id = $1", self.table());
        let mut tx = self.begin().await?;
        let done = q(&sql).bind(id).execute(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected() > 0)
    }

    async fn due(&self, at: DateTime<Utc>) -> Result<Vec<SyntheticRecord>, SyntheticStoreError> {
        let sql = format!(
            "SELECT {COLUMNS} FROM {} WHERE enabled AND (next_run_at IS NULL OR next_run_at <= $1) \
             ORDER BY next_run_at NULLS FIRST, id",
            self.table()
        );
        self.records(q(&sql).bind(at)).await
    }

    async fn claim(
        &self,
        id: &str,
        due_at: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Option<SyntheticRecord>, SyntheticStoreError> {
        let sql = format!(
            "UPDATE {} SET next_run_at = $3 WHERE id = $1 AND enabled \
             AND (next_run_at IS NULL OR next_run_at <= $2) RETURNING {COLUMNS}",
            self.table()
        );
        let query = q(&sql).bind(id).bind(due_at).bind(until);
        Ok(self.records(query).await?.into_iter().next())
    }

    async fn record_run(
        &self,
        id: &str,
        run: &RunRecord,
    ) -> Result<Option<i64>, SyntheticStoreError> {
        let sql = format!(
            "UPDATE {} SET last_run_at = $2, last_error = $3, last_status_code = $4, \
             last_duration_ms = $5, next_run_at = $6, \
             consecutive_failures = CASE WHEN $7 THEN 0 ELSE consecutive_failures + 1 END, \
             last_success_at = CASE WHEN $7 THEN $2 ELSE last_success_at END \
             WHERE id = $1 AND (last_run_at IS NULL OR last_run_at <= $2) \
             RETURNING consecutive_failures::bigint",
            self.table()
        );
        let mut tx = self.begin().await?;
        let row = q(&sql)
            .bind(id)
            .bind(run.at)
            .bind(&run.error)
            .bind(run.status_code.map(int).transpose()?)
            .bind(run.duration_ms.map(int).transpose()?)
            .bind(run.next_run_at)
            .bind(run.passed)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.map(|row| row.try_get::<i64, _>(0).map_err(failed))
            .transpose()
    }
}

fn record_from_row(row: &PgRow) -> Result<SyntheticRecord, SyntheticStoreError> {
    let locations: Value = row.try_get("locations").map_err(failed)?;
    Ok(SyntheticRecord {
        id: row.try_get("id").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        url: row.try_get("url").map_err(failed)?,
        method: row.try_get("method").map_err(failed)?,
        headers: row.try_get("headers").map_err(failed)?,
        interval_seconds: row.try_get("interval_seconds").map_err(failed)?,
        timeout_seconds: row.try_get("timeout_seconds").map_err(failed)?,
        assertions: row.try_get("assertions").map_err(failed)?,
        locations: locations
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        enabled: row.try_get("enabled").map_err(failed)?,
        alert_monitor_id: row.try_get("alert_monitor_id").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        next_run_at: row.try_get("next_run_at").map_err(failed)?,
        consecutive_failures: row.try_get("consecutive_failures").map_err(failed)?,
        last_run_at: row.try_get("last_run_at").map_err(failed)?,
        last_success_at: row.try_get("last_success_at").map_err(failed)?,
        last_status_code: row.try_get("last_status_code").map_err(failed)?,
        last_duration_ms: row.try_get("last_duration_ms").map_err(failed)?,
        last_error: row.try_get("last_error").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

/// An integer column's value, which the routes keep well within range.
fn int(value: i64) -> Result<i32, SyntheticStoreError> {
    i32::try_from(value)
        .map_err(|_| SyntheticStoreError::Failed(format!("{value} is out of range")))
}

fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn q_owned(sql: String) -> Query<'static, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> SyntheticStoreError {
    SyntheticStoreError::Failed(error.to_string())
}

/// A taken name as [`SyntheticStoreError::NameTaken`]; anything else as a failure.
fn name_taken_or_failed(error: sqlx::Error) -> SyntheticStoreError {
    let taken = error.as_database_error().is_some_and(|e| {
        e.code().as_deref() == Some("23505") && e.constraint() == Some(NAME_CONSTRAINT)
    });
    if taken {
        SyntheticStoreError::NameTaken
    } else {
        failed(error)
    }
}
