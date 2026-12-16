//! Monitors' latest checks in PostgreSQL: `struct-api`'s [`EvaluationStore`] over `monitors` and
//! `monitor_evaluation_outcomes` (`0001_monitors.sql`), in the installation's schema.
//!
//! A read is one transaction, read-only and repeatable-read, with a two-second statement timeout,
//! so its three steps see one snapshot; every statement in it is unnamed, so it works through
//! PgBouncer in transaction mode as well as directly. The statements are the hosted API's: the
//! outcome's service projection is read in SQL, so no step reads a monitor's whole list of groups.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::evaluations::{
    EvaluationRead, EvaluationStore, HeaderRead, MonitorHeader, ReadError, ABSENT_POSITION,
    EMPTY_SERVICE, MAX_MONITORS, MISSING_SERVICE, PROJECTION_VERSION,
};
use struct_api::store::StoreError;

use crate::Schema;

/// `struct-api`'s latest-evaluation store, on one pool and one schema.
#[derive(Clone)]
pub struct PgEvaluationStore {
    pool: PgPool,
    schema: Schema,
}

impl PgEvaluationStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgEvaluationStore {
        PgEvaluationStore { pool, schema }
    }
}

/// A statement that is never prepared by name: PgBouncer may run the next one elsewhere.
fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

/// A failed statement: one PostgreSQL cancelled for its timeout (57014) ran out of time.
fn failed(error: sqlx::Error) -> ReadError {
    if let sqlx::Error::Database(database) = &error {
        if database.code().as_deref() == Some("57014") {
            return ReadError::TimedOut;
        }
    }
    ReadError::Failed(StoreError(error.to_string()))
}

#[async_trait]
impl EvaluationStore for PgEvaluationStore {
    async fn begin(&self) -> Result<Box<dyn EvaluationRead>, ReadError> {
        let mut tx = self.pool.begin().await.map_err(failed)?;
        q("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        q("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        Ok(Box::new(PgEvaluationRead {
            tx,
            monitors: format!("{}.monitors", self.schema.quoted()),
            outcomes: format!("{}.monitor_evaluation_outcomes", self.schema.quoted()),
        }))
    }
}

/// One read; its transaction rolls back when it is dropped.
struct PgEvaluationRead {
    tx: Transaction<'static, Postgres>,
    monitors: String,
    outcomes: String,
}

/// The projection's columns (`jsonb_to_record` of it when it is an object).
const PROJECTION: &str = "jsonb_to_record(CASE WHEN jsonb_typeof(o.service_projection) = 'object' \
     THEN o.service_projection END) AS projection(generation jsonb, scopes jsonb, \
     limited_scopes jsonb, unscoped_limitations jsonb)";

/// A scope's bucket has a current group, or its newest absent group is not yet expired.
fn live(bucket: &str) -> String {
    format!(
        "coalesce({bucket}[0][0] IS NOT NULL OR (({bucket}[1][0]) ->> 1)::bigint > facts.cutoff, \
         false)"
    )
}

/// A scope's bucket's oldest absent group has expired.
fn expired(bucket: &str) -> String {
    format!("coalesce((({bucket}[1][-1]) ->> 1)::bigint <= facts.cutoff, false)")
}

fn header_from_row(row: &PgRow, with_keys: bool) -> Result<MonitorHeader, sqlx::Error> {
    let int =
        |name: &str| -> Result<i64, sqlx::Error> { Ok(i64::from(row.try_get::<i32, _>(name)?)) };
    let json = |name: &str| -> Result<Option<Value>, sqlx::Error> { row.try_get(name) };
    Ok(MonitorHeader {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        enabled: row.try_get("enabled")?,
        source_type: row.try_get("source_type")?,
        source_config: row.try_get("source_config")?,
        cadence_seconds: int("cadence_seconds")?,
        evaluation_window_seconds: int("evaluation_window_seconds")?,
        threshold: row.try_get("threshold")?,
        group_by_keys: row.try_get("group_by_keys")?,
        group_expiry_seconds: int("group_expiry_seconds")?,
        evaluation_revision: row.try_get("evaluation_revision")?,
        check_at: row.try_get::<Option<DateTime<Utc>>, _>("check_at")?,
        evaluated_at: row.try_get("evaluated_at")?,
        completed_at: row.try_get("completed_at")?,
        last_success_at: row.try_get("last_success_at")?,
        status: row.try_get("status")?,
        limitations: json("limitations")?,
        absent_overflow_at: row.try_get("absent_overflow_at")?,
        projection_available: row.try_get("projection_available")?,
        exact_match: row.try_get("exact_match")?,
        exact_expired: row.try_get("exact_expired")?,
        missing_service: row.try_get("missing_service")?,
        empty_service: row.try_get("empty_service")?,
        unscoped_expired: row.try_get("unscoped_expired")?,
        exact_limitations: if with_keys {
            json("exact_limitations")?
        } else {
            None
        },
        missing_service_limitations: if with_keys {
            json("missing_service_limitations")?
        } else {
            None
        },
        empty_service_limitations: if with_keys {
            json("empty_service_limitations")?
        } else {
            None
        },
        unscoped_limitations: if with_keys {
            json("unscoped_limitations")?
        } else {
            None
        },
    })
}

#[async_trait]
impl EvaluationRead for PgEvaluationRead {
    async fn headers(
        &mut self,
        read: &HeaderRead<'_>,
    ) -> Result<(Vec<MonitorHeader>, bool), ReadError> {
        let selected = read.monitor_id.is_none() && !read.service_keys.is_empty();
        let with_keys = !read.service_keys.is_empty();
        let columns = "id, name, enabled, source_type, source_config, cadence_seconds, \
             evaluation_window_seconds, threshold, group_by_keys, group_expiry_seconds, \
             evaluation_revision";
        // $1 read_at µs, $2 the service keys, then the definitions' own.
        let definitions = match read.monitor_id {
            Some(_) => format!(
                "SELECT {columns} FROM {} WHERE deleted_at IS NULL AND id = $3 ORDER BY id LIMIT 1",
                self.monitors
            ),
            None if selected => format!(
                "SELECT {columns} FROM {} WHERE deleted_at IS NULL \
                 AND source_type IN ('condition', 'template') AND enabled IS true \
                 ORDER BY id LIMIT {}",
                self.monitors,
                MAX_MONITORS + 1
            ),
            None => format!(
                "SELECT {columns} FROM {} WHERE deleted_at IS NULL \
                 AND source_type IN ('condition', 'template'){} ORDER BY id LIMIT $4",
                self.monitors,
                if read.after.is_some() {
                    " AND id > $3"
                } else {
                    ""
                }
            ),
        };
        let bounded = if selected {
            format!(
                "candidate_monitors AS MATERIALIZED ({definitions}), \
                 bounded_monitors AS MATERIALIZED (SELECT candidate_monitors.*, \
                 count(*) OVER () AS candidate_count FROM candidate_monitors ORDER BY id LIMIT {MAX_MONITORS})"
            )
        } else {
            format!("bounded_monitors AS MATERIALIZED ({definitions})")
        };
        let wanted = "unnest($2::text[]) AS wanted(key)";
        let (exact, exact_expired) = if with_keys {
            (
                format!(
                    "CASE WHEN projection.scopes ?| $2::text[] THEN EXISTS (SELECT 1 FROM {wanted} \
                     WHERE {}) ELSE false END",
                    live("projection.scopes[wanted.key]")
                ),
                format!(
                    "CASE WHEN projection.scopes ?| $2::text[] THEN EXISTS (SELECT 1 FROM {wanted} \
                     WHERE {}) ELSE false END",
                    expired("projection.scopes[wanted.key]")
                ),
            )
        } else {
            ("false".to_owned(), "false".to_owned())
        };
        let limitation_columns = if with_keys {
            let codes = |predicate: &str, name: &str| {
                format!(
                    "CASE WHEN facts.available THEN (SELECT jsonb_agg(limited.key) FROM \
                     jsonb_each(projection.limited_scopes) AS limited WHERE {predicate}) END AS {name}, "
                )
            };
            format!(
                "{}{}{}CASE WHEN facts.available THEN projection.unscoped_limitations END AS \
                 unscoped_limitations, ",
                codes("limited.value ?| $2::text[]", "exact_limitations"),
                codes(
                    &format!("limited.value ? '{MISSING_SERVICE}'"),
                    "missing_service_limitations"
                ),
                codes(
                    &format!("limited.value ? '{EMPTY_SERVICE}'"),
                    "empty_service_limitations"
                ),
            )
        } else {
            String::new()
        };
        let missing = format!("projection.scopes['{MISSING_SERVICE}']");
        let empty = format!("projection.scopes['{EMPTY_SERVICE}']");
        let sql = format!(
            "WITH {bounded} \
             SELECT b.id, b.name, b.enabled, b.source_type, b.source_config, b.cadence_seconds, \
             b.evaluation_window_seconds, b.threshold, b.group_by_keys, b.group_expiry_seconds, \
             b.evaluation_revision::text AS evaluation_revision, {candidate_count} \
             o.check_at, o.evaluated_at, o.completed_at, o.last_success_at, o.status, o.limitations, \
             o.absent_overflow_at, {limitation_columns}\
             facts.available AS projection_available, \
             CASE WHEN facts.available THEN {exact} ELSE false END AS exact_match, \
             CASE WHEN facts.available THEN {exact_expired} ELSE false END AS exact_expired, \
             CASE WHEN facts.available THEN {missing_live} ELSE false END AS missing_service, \
             CASE WHEN facts.available THEN {empty_live} ELSE false END AS empty_service, \
             CASE WHEN facts.available THEN {missing_expired} OR {empty_expired} ELSE false END \
             AS unscoped_expired \
             FROM bounded_monitors b \
             LEFT JOIN {outcomes} o ON o.monitor_id = b.id \
             AND o.evaluation_revision IS NOT DISTINCT FROM b.evaluation_revision AND b.enabled IS true \
             LEFT JOIN LATERAL {PROJECTION} ON true \
             CROSS JOIN LATERAL (SELECT coalesce(projection.generation = jsonb_build_array({PROJECTION_VERSION}, \
             (EXTRACT(epoch FROM o.check_at) * 1000000)::bigint, \
             (EXTRACT(epoch FROM o.completed_at) * 1000000)::bigint, o.evaluation_revision) \
             AND jsonb_typeof(projection.scopes) = 'object', false) AS available, \
             $1::bigint - b.group_expiry_seconds::bigint * 1000000 AS cutoff) AS facts \
             ORDER BY b.id",
            candidate_count = if selected { "b.candidate_count," } else { "" },
            missing_live = live(&missing),
            empty_live = live(&empty),
            missing_expired = expired(&missing),
            empty_expired = expired(&empty),
            outcomes = self.outcomes,
        );
        let mut statement = q(&sql)
            .bind(read.read_at.timestamp_micros())
            .bind(read.service_keys.to_vec());
        statement = match read.monitor_id {
            Some(id) => statement.bind(id.to_owned()),
            None if selected => statement,
            None => statement
                .bind(read.after.map(str::to_owned))
                .bind(i64::try_from(read.limit + 1).unwrap_or(i64::MAX)),
        };
        let rows = statement.fetch_all(&mut *self.tx).await.map_err(failed)?;
        let headers = rows
            .iter()
            .map(|row| header_from_row(row, with_keys))
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?;
        let scan_limited = selected
            && match rows.first() {
                Some(row) => {
                    let count: i64 = row.try_get("candidate_count").map_err(failed)?;
                    count > MAX_MONITORS as i64
                }
                None => false,
            };
        Ok((headers, scan_limited))
    }

    async fn scope_positions(
        &mut self,
        monitor_ids: &[String],
        service_keys: &[String],
    ) -> Result<BTreeMap<String, Value>, ReadError> {
        if monitor_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let scopes = if service_keys.is_empty() {
            "projection.scopes".to_owned()
        } else {
            "(SELECT jsonb_object_agg(wanted.key, projection.scopes[wanted.key]) FROM \
             unnest($2::text[]) AS wanted(key) WHERE projection.scopes ? wanted.key)"
                .to_owned()
        };
        let sql = format!(
            "SELECT o.monitor_id, {scopes} AS scopes FROM {} o JOIN LATERAL {PROJECTION} ON true \
             WHERE o.monitor_id = ANY($1::text[])",
            self.outcomes
        );
        let mut wanted = service_keys.to_vec();
        wanted.extend([MISSING_SERVICE.to_owned(), EMPTY_SERVICE.to_owned()]);
        let mut statement = q(&sql).bind(monitor_ids.to_vec());
        if !service_keys.is_empty() {
            statement = statement.bind(wanted);
        }
        let rows = statement.fetch_all(&mut *self.tx).await.map_err(failed)?;
        let mut found = BTreeMap::new();
        for row in &rows {
            let id: String = row.try_get("monitor_id").map_err(failed)?;
            let scopes: Option<Value> = row.try_get("scopes").map_err(failed)?;
            found.insert(id, scopes.unwrap_or(Value::Null));
        }
        Ok(found)
    }

    async fn groups_at_positions(
        &mut self,
        positions: &[(String, i64)],
    ) -> Result<BTreeMap<(String, i64), Value>, ReadError> {
        if positions.is_empty() {
            return Ok(BTreeMap::new());
        }
        let requested: Vec<Value> = positions
            .iter()
            .map(|(id, position)| serde_json::json!({"monitor_id": id, "position": position}))
            .collect();
        let sql = format!(
            "SELECT requested.monitor_id, requested.position, CASE WHEN requested.position < \
             {ABSENT_POSITION} THEN o.groups[requested.position] ELSE \
             o.absent_groups[requested.position - {ABSENT_POSITION}] END AS value \
             FROM jsonb_to_recordset($1::jsonb) AS requested(monitor_id varchar, position integer) \
             JOIN {} o ON o.monitor_id = requested.monitor_id",
            self.outcomes
        );
        let rows = q(&sql)
            .bind(Value::Array(requested))
            .fetch_all(&mut *self.tx)
            .await
            .map_err(failed)?;
        let mut found = BTreeMap::new();
        for row in &rows {
            let id: String = row.try_get("monitor_id").map_err(failed)?;
            let position: i32 = row.try_get("position").map_err(failed)?;
            let value: Option<Value> = row.try_get("value").map_err(failed)?;
            if let Some(value) = value.filter(|v| !v.is_null()) {
                found.insert((id, i64::from(position)), value);
            }
        }
        Ok(found)
    }
}
