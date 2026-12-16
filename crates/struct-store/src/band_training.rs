//! Anomaly monitor band training store for one installation: reads condition monitors and their
//! training states, and replaces one monitor's fitted bands in PostgreSQL.
//!
//! Every method runs in one explicit transaction with unnamed statements, so it works through
//! PgBouncer in transaction mode as well as directly (connect with [`crate::connect_options`]).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgArguments, PgPool};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_ql::band_training::{band_version, BandRow, TrainedState};
use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::Schema;

/// A store failure returned by [`BandTrainingStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BandTrainingStoreError(pub String);

impl fmt::Display for BandTrainingStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BandTrainingStoreError {}

/// Boxed future returned by [`BandTrainingStore`] methods.
pub type StoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, BandTrainingStoreError>> + Send + 'a>>;

/// Persistence needed by one installation's anomaly band-training loop.
pub trait BandTrainingStore: Send + Sync {
    /// All enabled, non-deleted `source_type = 'condition'` monitors (`id`, condition document).
    fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>>;

    /// One enabled, non-deleted `source_type = 'condition'` monitor's condition document, or
    /// `None` if missing, disabled, deleted, or not a condition monitor.
    fn condition_document<'a>(&'a self, monitor_id: &'a str) -> StoreFuture<'a, Option<Json>>;

    /// All recorded training states from `monitor_anomaly_band_trainings`.
    fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>>;

    /// Replace all anomaly bands for `monitor_id` and record its training state in one
    /// transaction, serialized on the monitor's row (`FOR UPDATE`).
    ///
    /// Returns `Ok(false)` without writing anything when the monitor is missing, disabled,
    /// deleted, or its condition document's [`band_version`] no longer matches `version`, or when
    /// the bands stored for this `version` were trained later than `trained_at`, so a slower run
    /// never puts older bands back.
    /// Upserts `monitor_anomaly_band_trainings` even when `rows` is empty so a monitor without
    /// data waits for its daily retrain.
    fn replace_bands<'a>(
        &'a self,
        monitor_id: &'a str,
        version: &'a str,
        rows: &'a [BandRow],
        trained_at: DateTime<Utc>,
    ) -> StoreFuture<'a, bool>;
}

/// PostgreSQL [`BandTrainingStore`] over one pool and one installation schema.
#[derive(Clone)]
pub struct PgBandTrainingStore {
    pool: PgPool,
    schema: Schema,
}

impl PgBandTrainingStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgBandTrainingStore {
        PgBandTrainingStore { pool, schema }
    }

    fn table(&self, name: &str) -> String {
        format!("{}.{name}", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, BandTrainingStoreError> {
        self.pool.begin().await.map_err(failed)
    }
}

impl BandTrainingStore for PgBandTrainingStore {
    fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT id, source_config FROM {} \
                 WHERE source_type = 'condition' AND enabled = true AND deleted_at IS NULL \
                 ORDER BY id",
                self.table("monitors")
            );
            let mut tx = self.begin().await?;
            let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
            tx.rollback().await.map_err(failed)?;
            rows.iter()
                .map(|row| {
                    let id: String = row.try_get("id").map_err(failed)?;
                    let config: Value = row.try_get("source_config").map_err(failed)?;
                    let condition = condition_from_config(&config)?;
                    Ok((id, condition))
                })
                .collect()
        })
    }

    fn condition_document<'a>(&'a self, monitor_id: &'a str) -> StoreFuture<'a, Option<Json>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT source_config FROM {} \
                 WHERE id = $1 AND source_type = 'condition' AND enabled = true \
                 AND deleted_at IS NULL",
                self.table("monitors")
            );
            let mut tx = self.begin().await?;
            let row = q(&sql)
                .bind(monitor_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
            tx.rollback().await.map_err(failed)?;
            row.map(|row| {
                let config: Value = row.try_get("source_config").map_err(failed)?;
                condition_from_config(&config)
            })
            .transpose()
        })
    }

    fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT monitor_id, monitor_version, trained_at FROM {}",
                self.table("monitor_anomaly_band_trainings")
            );
            let mut tx = self.begin().await?;
            let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
            tx.rollback().await.map_err(failed)?;
            let mut states = HashMap::with_capacity(rows.len());
            for row in &rows {
                let monitor_id: String = row.try_get("monitor_id").map_err(failed)?;
                let version: String = row.try_get("monitor_version").map_err(failed)?;
                let trained_at: DateTime<Utc> = row.try_get("trained_at").map_err(failed)?;
                states.insert(
                    monitor_id,
                    TrainedState {
                        version,
                        trained_at: to_timestamp(trained_at)?,
                    },
                );
            }
            Ok(states)
        })
    }

    fn replace_bands<'a>(
        &'a self,
        monitor_id: &'a str,
        version: &'a str,
        rows: &'a [BandRow],
        trained_at: DateTime<Utc>,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let band_count = i32::try_from(rows.len()).map_err(|_| {
                BandTrainingStoreError(format!("band row count out of range: {}", rows.len()))
            })?;
            let mut group_keys = Vec::with_capacity(rows.len());
            let mut slots = Vec::with_capacity(rows.len());
            let mut centers = Vec::with_capacity(rows.len());
            let mut spreads = Vec::with_capacity(rows.len());
            let mut models = Vec::with_capacity(rows.len());
            let mut samples = Vec::with_capacity(rows.len());
            for row in rows {
                let slot = i16::try_from(row.slot).map_err(|_| {
                    BandTrainingStoreError(format!("band slot out of range: {}", row.slot))
                })?;
                let sample_count = i32::try_from(row.samples).map_err(|_| {
                    BandTrainingStoreError(format!("band samples out of range: {}", row.samples))
                })?;
                group_keys.push(row.group_key.as_str());
                slots.push(slot);
                centers.push(row.center);
                spreads.push(row.spread);
                models.push(row.model);
                samples.push(sample_count);
            }

            let now = Utc::now();
            let mut tx = self.begin().await?;
            let lock_sql = format!(
                "SELECT source_config FROM {} \
                 WHERE id = $1 AND source_type = 'condition' AND enabled = true \
                 AND deleted_at IS NULL FOR UPDATE",
                self.table("monitors")
            );
            let Some(row) = q(&lock_sql)
                .bind(monitor_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?
            else {
                tx.rollback().await.map_err(failed)?;
                return Ok(false);
            };
            let source_config: Value = row.try_get("source_config").map_err(failed)?;
            let condition = condition_from_config(&source_config)?;
            if band_version(&condition) != version {
                tx.rollback().await.map_err(failed)?;
                return Ok(false);
            }
            // Several evaluator copies can train one monitor at once, and the one that read its
            // telemetry earlier can commit last. Under the monitor's lock, a result of this version
            // older than the one stored leaves the stored bands and time in place; a result of
            // another version always replaces them (the check above made sure this one is current).
            let state_sql = format!(
                "SELECT monitor_version, trained_at FROM {} WHERE monitor_id = $1",
                self.table("monitor_anomaly_band_trainings")
            );
            let stored = q(&state_sql)
                .bind(monitor_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(failed)?;
            if let Some(stored) = stored {
                let stored_version: String = stored.try_get("monitor_version").map_err(failed)?;
                let stored_at: DateTime<Utc> = stored.try_get("trained_at").map_err(failed)?;
                if stored_version == version && stored_at > trained_at {
                    tx.rollback().await.map_err(failed)?;
                    return Ok(false);
                }
            }

            let delete_sql = format!(
                "DELETE FROM {} WHERE monitor_id = $1",
                self.table("monitor_anomaly_bands")
            );
            q(&delete_sql)
                .bind(monitor_id)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;

            if !rows.is_empty() {
                let insert_sql = format!(
                    "INSERT INTO {} \
                     (monitor_id, group_key, slot, monitor_version, center, spread, model, \
                      samples, trained_at, created_at, updated_at) \
                     SELECT $1, r.group_key, r.slot, $4, r.center, r.spread, r.model, \
                            r.samples, $9, $10, $10 \
                     FROM unnest(\
                         $2::text[], \
                         $3::smallint[], \
                         $5::double precision[], \
                         $6::double precision[], \
                         $7::text[], \
                         $8::integer[]\
                     ) AS r(group_key, slot, center, spread, model, samples)",
                    self.table("monitor_anomaly_bands")
                );
                q(&insert_sql)
                    .bind(monitor_id)
                    .bind(&group_keys)
                    .bind(&slots)
                    .bind(version)
                    .bind(&centers)
                    .bind(&spreads)
                    .bind(&models)
                    .bind(&samples)
                    .bind(trained_at)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(failed)?;
            }

            // Always upsert training state, even when `rows` is empty, so a monitor with no data
            // waits for its daily retrain instead of retrying on every sweep.
            let training_sql = format!(
                "INSERT INTO {} \
                 (monitor_id, monitor_version, trained_at, bands, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $5) \
                 ON CONFLICT (monitor_id) DO UPDATE SET \
                     monitor_version = EXCLUDED.monitor_version, \
                     trained_at = EXCLUDED.trained_at, \
                     bands = EXCLUDED.bands, \
                     updated_at = EXCLUDED.updated_at",
                self.table("monitor_anomaly_band_trainings")
            );
            q(&training_sql)
                .bind(monitor_id)
                .bind(version)
                .bind(trained_at)
                .bind(band_count)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;

            tx.commit().await.map_err(failed)?;
            Ok(true)
        })
    }
}

/// Unnamed statement for PgBouncer transaction-mode compatibility.
fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> BandTrainingStoreError {
    BandTrainingStoreError(error.to_string())
}

fn condition_from_config(config: &Value) -> Result<Json, BandTrainingStoreError> {
    let Some(condition) = config.get("condition") else {
        return Ok(Json::Object(Vec::new()));
    };
    if condition.is_null() {
        return Ok(Json::Object(Vec::new()));
    }
    Json::parse(&condition.to_string())
        .map_err(|error| BandTrainingStoreError(format!("invalid condition JSON: {error}")))
}

fn to_timestamp(at: DateTime<Utc>) -> Result<Timestamp, BandTrainingStoreError> {
    Timestamp::from_unix_micros(at.timestamp_micros())
        .ok_or_else(|| BandTrainingStoreError(format!("trained_at timestamp out of range: {at}")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn condition_from_config_defaults_missing_or_null_to_empty_object() {
        assert_eq!(condition_from_config(&json!({})), Ok(Json::Object(vec![])));
        assert_eq!(
            condition_from_config(&json!({"condition": null})),
            Ok(Json::Object(vec![]))
        );
        let parsed = condition_from_config(&json!({
            "condition": {"version": "struct-condition/1", "kind": "monitor"}
        }))
        .unwrap();
        assert_eq!(parsed.get("kind"), Some(&Json::Str("monitor".to_string())));
    }

    #[test]
    fn to_timestamp_round_trips_microseconds() {
        let dt = DateTime::parse_from_rfc3339("2026-12-08T15:30:45.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        let ts = to_timestamp(dt).unwrap();
        assert_eq!(ts.unix_micros(), dt.timestamp_micros());
    }
}
