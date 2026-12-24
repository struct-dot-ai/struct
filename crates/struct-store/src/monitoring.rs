//! Monitors and notification groups in PostgreSQL: `struct-api`'s [`MonitorStore`] over the tables
//! of `0001_monitors.sql` and `0002_notification_groups.sql`, in the installation's schema.
//!
//! Every method is one explicit transaction, and every statement in it is unnamed, so the store
//! works through PgBouncer in transaction mode as well as directly (connect with
//! [`crate::connect_options`]). A method that checks rows and then changes them takes the
//! notification groups' guard first: a transaction-level advisory lock, so a group edit and a
//! monitor save that attaches groups never both pass a check the other is about to break.
//!
//! An update of a monitor, a silence and the end of one then take the monitor's write guard, the
//! lock a check of the evaluator holds while it reads the monitor again and writes its result
//! (`monitor-grouping:<schema>:<monitor>`, the evaluator's store's key on one installation's
//! tables). It is tried once, never waited for: while a check holds it, the write answers busy
//! and writes nothing, as the hosted API's writes do.
//!
//! A monitor's create or update made under an SLO's write lock on the same schema (an SLO keeping
//! its burn alerts in step) takes those two locks on the SLO lock's connection instead, until its
//! write commits or rolls back, so a change of an SLO needs one connection for every lock it holds
//! and one for its writes ([`crate::slos`]). Its own transaction is begun first, then
//! the locks are taken as they are here: the same keys, in the same order, waited for or tried.
//! Such a write, and a delete made under the lock, commits only once the SLO's lock is confirmed
//! after its statements, and fails otherwise, writing nothing.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_api::store::monitoring::{
    close_plan, close_reason, is_no_data_alert, is_unhealthy_episode, overall_state,
    python_isoformat, AnomalyBandRecord, AnomalyBandSummary, AttachedMonitor, CloseFirings,
    FiringQuery, FiringRecord, FiringRedispatched, FiringResolved, GroupCreated, GroupDeleted,
    GroupRecord, GroupUpdate, GroupUpdated, GroupsCheck, ListedFiring, MonitorChange,
    MonitorChanged, MonitorCreated, MonitorRecord, MonitorStore, RowCursorRecord, SilenceChanged,
    SilenceRecord, DISPATCH_FIRING, DISPATCH_REPEAT, DISPATCH_RESOLVED, STATE_NO_DATA,
    STATE_RESOLVED, STATE_UNHEALTHY, SUPERSEDED_BY_REDISPATCH,
};
use struct_api::store::monitoring::{
    DeliveryRecord, DetailQuery, FiringDetail, GroupMoved, MoveCheck, MovingMonitor,
    NotificationRecord,
};
use struct_api::store::StoreError;

use crate::slos::{lent_to, MonitorWrite};
use crate::Schema;

/// How long a write waits for the notification groups' guard before it fails.
const GUARD_WAIT: &str = "10s";

/// `struct-api`'s monitor and notification group store, on one pool and one schema.
#[derive(Clone)]
pub struct PgMonitorStore {
    pool: PgPool,
    schema: Schema,
}

impl PgMonitorStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgMonitorStore {
        PgMonitorStore { pool, schema }
    }

    fn table(&self, name: &str) -> String {
        format!("{}.{name}", self.schema.quoted())
    }

    /// The guard's key: one per installation's schema.
    fn guard_key(&self) -> String {
        format!("notification-groups:{}", self.schema.name())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        self.pool.begin().await.map_err(failed)
    }

    /// Take the notification groups' guard for the rest of the transaction.
    async fn hold_guard(&self, tx: &mut Transaction<'static, Postgres>) -> Result<(), StoreError> {
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_WAIT)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        q("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(self.guard_key())
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// A monitor's write guard's key, as the evaluator's checks name it on one installation's
    /// tables: the schema's name, then the monitor's id.
    fn write_guard_key(&self, monitor_id: &str) -> String {
        format!("monitor-grouping:{}:{monitor_id}", self.schema.name())
    }

    /// Try once to take a monitor's write guard for the rest of the transaction: false when a
    /// check, or another write, holds it.
    async fn try_write_guard(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
    ) -> Result<bool, StoreError> {
        q("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(self.write_guard_key(monitor_id))
            .fetch_one(&mut **tx)
            .await
            .and_then(|row| row.try_get::<bool, _>(0))
            .map_err(failed)
    }

    /// A monitor write's transaction, its locks taken in it, or, under an SLO's write lock on this
    /// schema, on that lock's connection until it commits or rolls back.
    async fn begin_write(&self) -> Result<MonitorWrite, StoreError> {
        Ok(MonitorWrite::new(
            self.begin().await?,
            lent_to(&self.schema),
        ))
    }

    /// [`Self::hold_guard`] for `write`, where it takes its locks. On the SLO lock's connection,
    /// the write's own statements still wait as long for their row locks as beside the guard.
    async fn hold_guard_for(&self, write: &mut MonitorWrite) -> Result<(), StoreError> {
        if !write.is_lent() {
            return self.hold_guard(write).await;
        }
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_WAIT)
            .execute(&mut ***write)
            .await
            .map_err(failed)?;
        write.wait_lent(&self.guard_key(), GUARD_WAIT).await
    }

    /// [`Self::try_write_guard`] for `write`, where it takes its locks.
    async fn try_write_guard_for(
        &self,
        write: &mut MonitorWrite,
        monitor_id: &str,
    ) -> Result<bool, StoreError> {
        if !write.is_lent() {
            return self.try_write_guard(write, monitor_id).await;
        }
        write.try_lent(&self.write_guard_key(monitor_id)).await
    }

    fn group_columns() -> &'static str {
        "id, name, description, destinations, deleted_at, created_by, updated_by, created_at, \
         updated_at"
    }

    async fn live_group_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        id: &str,
        lock: bool,
    ) -> Result<Option<GroupRecord>, StoreError> {
        let sql = format!(
            "SELECT {} FROM {} WHERE id = $1 AND deleted_at IS NULL{}",
            Self::group_columns(),
            self.table("notification_groups"),
            if lock { " FOR UPDATE" } else { "" }
        );
        let row = q(&sql)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(group_from_row).transpose()
    }

    async fn name_taken_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        name: &str,
        except: Option<&str>,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT 1 FROM {} WHERE name = $1 AND deleted_at IS NULL AND id <> $2 LIMIT 1",
            self.table("notification_groups")
        );
        let row = q(&sql)
            .bind(name)
            .bind(except.unwrap_or(""))
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(row.is_some())
    }

    /// The live monitors that attach a group, by name.
    async fn using_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        group_id: &str,
        lock: bool,
    ) -> Result<Vec<Using>, StoreError> {
        let sql = format!(
            "SELECT id, name, delivery_configs, notification_group_ids, labels FROM {} \
             WHERE deleted_at IS NULL AND notification_group_ids @> jsonb_build_array($1::text) \
             ORDER BY name, id{}",
            self.table("monitors"),
            if lock { " FOR UPDATE" } else { "" }
        );
        let rows = q(&sql)
            .bind(group_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(failed)?;
        rows.iter()
            .map(|row| {
                let configs: Value = row.try_get("delivery_configs").map_err(failed)?;
                let ids: Value = row.try_get("notification_group_ids").map_err(failed)?;
                Ok(Using {
                    id: row.try_get("id").map_err(failed)?,
                    name: row.try_get("name").map_err(failed)?,
                    delivery_configs: json_list(configs),
                    group_ids: json_texts(ids),
                    labels: row.try_get("labels").map_err(failed)?,
                })
            })
            .collect()
    }
}

/// A live monitor that attaches a group, as the group's writes read it.
struct Using {
    id: String,
    name: String,
    delivery_configs: Vec<Value>,
    group_ids: Vec<String>,
    labels: Value,
}

impl PgMonitorStore {
    async fn live_monitor_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        id: &str,
        lock: bool,
    ) -> Result<Option<MonitorRecord>, StoreError> {
        let sql = format!(
            "SELECT {MONITOR_COLUMNS} FROM {} WHERE id = $1 AND deleted_at IS NULL{}",
            self.table("monitors"),
            if lock { " FOR UPDATE" } else { "" }
        );
        let row = q(&sql)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(monitor_from_row).transpose()
    }

    async fn monitor_name_taken_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        name: &str,
        except: &str,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT 1 FROM {} WHERE name = $1 AND deleted_at IS NULL AND id <> $2 LIMIT 1",
            self.table("monitors")
        );
        let row = q(&sql)
            .bind(name)
            .bind(except)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(row.is_some())
    }

    /// The live groups among `ids`, in the order of the ids, each once.
    async fn live_groups_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        ids: &[String],
    ) -> Result<Vec<GroupRecord>, StoreError> {
        let mut found = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if let Some(group) = self.live_group_in(tx, id, false).await? {
                found.push(group);
            }
        }
        Ok(found)
    }

    /// A monitor's open firings, oldest first.
    async fn open_firings_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {} WHERE monitor_id = $1 AND ended_at IS NULL \
             ORDER BY started_at ASC",
            self.table("monitor_firings")
        );
        let rows = q(&sql)
            .bind(monitor_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(failed)?;
        rows.iter().map(firing_from_row).collect()
    }

    /// End every recovery hold of a monitor's open firings and set its state from them again.
    async fn retire_holds_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let open = self.open_firings_in(tx, monitor_id).await?;
        let held: Vec<&FiringRecord> = open
            .iter()
            .filter(|f| {
                f.state != STATE_UNHEALTHY && struct_api::store::monitoring::in_recovery_hold(f)
            })
            .collect();
        if held.is_empty() {
            return Ok(());
        }
        let patch = format!(
            "UPDATE {} SET evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             '{{\"recovery\": null}}'::jsonb, updated_at = $2 WHERE id = $1 AND ended_at IS NULL",
            self.table("monitor_firings")
        );
        for firing in held {
            q(&patch)
                .bind(&firing.id)
                .bind(now)
                .execute(&mut **tx)
                .await
                .map_err(failed)?;
        }
        let open = self.open_firings_in(tx, monitor_id).await?;
        let alerts: Vec<&FiringRecord> =
            open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
        let sql = format!(
            "UPDATE {} SET current_state = $2, updated_at = $3 WHERE id = $1 AND deleted_at IS NULL",
            self.table("monitors")
        );
        q(&sql)
            .bind(monitor_id)
            .bind(overall_state(&alerts))
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Whether a receiver was paged about a firing: a `:firing` row in the ledger.
    async fn announced_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
        firing_id: &str,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT 1 FROM {} WHERE monitor_id = $1 AND firing_id = $2 AND receiver_key LIKE '%:firing' \
             LIMIT 1",
            self.table("monitor_notifications")
        );
        Ok(q(&sql)
            .bind(monitor_id)
            .bind(firing_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?
            .is_some())
    }

    /// Queue a closed firing's all-clear in `monitor_delivery` for the evaluator to send, when a
    /// receiver was paged about it (a `:firing` row in the ledger) and none is queued already.
    async fn queue_all_clear_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
        firing_id: &str,
    ) -> Result<(), StoreError> {
        if !self.announced_in(tx, monitor_id, firing_id).await? {
            return Ok(());
        }
        let queue_sql = format!(
            "INSERT INTO {} (id, monitor_id, firing_id, action, status, attempts, next_attempt_at, \
             created_at, updated_at) VALUES (pg_catalog.gen_random_uuid()::text, $1, $2, $3, 'pending', 0, \
             clock_timestamp(), clock_timestamp(), clock_timestamp()) \
             ON CONFLICT (firing_id, action) WHERE action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED') \
             DO NOTHING",
            self.table("monitor_delivery")
        );
        q(&queue_sql)
            .bind(monitor_id)
            .bind(firing_id)
            .bind(DISPATCH_RESOLVED)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Whether an evaluator's send of the firing holds a delivery lease, by the database's clock as
    /// the evaluator's claims read it; when none does, the firing's delivery rows are locked for
    /// the rest of the transaction, so no claim takes one meanwhile and no attempt finishes one.
    /// A leased row is never locked here: the evaluator renews its leases with `SKIP LOCKED`, and a
    /// renewal that skipped a send in flight would take its lease for lost.
    async fn sending_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        firing_id: &str,
    ) -> Result<bool, StoreError> {
        let deliveries = self.table("monitor_delivery");
        let leased = format!(
            "SELECT 1 FROM {deliveries} WHERE firing_id = $1 AND status = 'pending' \
             AND lease_until > clock_timestamp() LIMIT 1"
        );
        if q(&leased)
            .bind(firing_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?
            .is_some()
        {
            return Ok(true);
        }
        // Locked without waiting: a row another transaction holds (a claim committing, a send
        // being recorded) is a send in flight, and waiting on it would hold the firing's other
        // rows, which the evaluator's lease renewals skip when locked.
        let locked = format!(
            "SELECT status = 'pending' AND coalesce(lease_until > clock_timestamp(), false) AS sending \
             FROM {deliveries} WHERE firing_id = $1 FOR UPDATE NOWAIT"
        );
        let rows = match q(&locked).bind(firing_id).fetch_all(&mut **tx).await {
            Ok(rows) => rows,
            Err(error) if is_lock_not_available(&error) => return Ok(true),
            Err(error) => return Err(failed(error)),
        };
        for row in &rows {
            if row.try_get::<bool, _>("sending").map_err(failed)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Close what `close` closes, queue each announced firing's all-clear in `monitor_delivery`
    /// for the evaluator to send, and write the monitor's state, as the hosted API's close does.
    async fn close_firings_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        monitor_id: &str,
        close: &CloseFirings,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        if matches!(close, CloseFirings::None) {
            return Ok(());
        }
        let open = self.open_firings_in(tx, monitor_id).await?;
        let plan = close_plan(&open, close);
        let reason = close_reason(close);
        let close_sql = format!(
            "UPDATE {} SET state = $2, ended_at = $3, updated_at = $3, \
             evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || $4 \
             WHERE id = $1 AND ended_at IS NULL",
            self.table("monitor_firings")
        );
        for id in &plan.resolve {
            let closed = q(&close_sql)
                .bind(id)
                .bind(STATE_RESOLVED)
                .bind(now)
                .bind(serde_json::json!({ "resolved_reason": reason }))
                .execute(&mut **tx)
                .await
                .map_err(failed)?;
            if closed.rows_affected() == 0 {
                continue;
            }
            self.queue_all_clear_in(tx, monitor_id, id).await?;
        }
        if let Some(id) = &plan.no_data_range {
            q(&close_sql)
                .bind(id)
                .bind(STATE_NO_DATA)
                .bind(now)
                .bind(serde_json::json!({ "closed_reason": reason }))
                .execute(&mut **tx)
                .await
                .map_err(failed)?;
        }
        if !plan.writes_state {
            return Ok(());
        }
        let state = match close {
            CloseFirings::All { .. } => STATE_RESOLVED,
            _ => {
                let open = self.open_firings_in(tx, monitor_id).await?;
                let alerts: Vec<&FiringRecord> =
                    open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
                overall_state(&alerts)
            }
        };
        let sql = format!(
            "UPDATE {} SET last_evaluated_at = greatest(last_evaluated_at, $2), next_eval_at = $3, \
             current_state = $4, updated_at = $2 WHERE id = $1 AND deleted_at IS NULL",
            self.table("monitors")
        );
        q(&sql)
            .bind(monitor_id)
            .bind(now)
            .bind(now + chrono::Duration::seconds(60))
            .bind(state)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }
}

/// A statement that is never prepared by name: PgBouncer may run the next one elsewhere.
/// The filters of a list of firings across monitors (`f`, joined to its monitor `m`), as the hosted
/// API's `operator_filter_clauses` writes them for the list and its summary alike: an alert row has
/// no `unhealthy` key in its details whatever its value, a no-data alert's flag reads as the text
/// `true`, and the search is `ILIKE` with `%`, `_` and `\` escaped. `$5` and `$6` are the caller's
/// own ([`bind_listed_firings`]).
const LISTED_FIRINGS_WHERE: &str = "WHERE ($7 OR m.deleted_at IS NULL) \
     AND ($1::text IS NULL OR f.monitor_id = $1) \
     AND (NOT $2 OR f.ended_at IS NULL) AND ($3::timestamptz IS NULL OR f.started_at >= $3) \
     AND ($4::timestamptz IS NULL OR f.started_at <= $4) \
     AND (cardinality($8::text[]) = 0 OR f.state = ANY($8::text[])) \
     AND (NOT $9 OR (NOT COALESCE(f.evaluation_details ? 'unhealthy', false) \
          AND (f.state IN ('firing', 'resolved', 'expired') \
               OR (f.state = 'pending' AND f.ended_at IS NULL)))) \
     AND ($10::boolean IS NULL OR $10 = \
          (COALESCE(f.evaluation_details ->> 'no_data_alert', 'false') = 'true' \
           OR COALESCE(f.evaluation_details ->> 'floor_silence', 'false') = 'true')) \
     AND (cardinality($11::text[]) = 0 OR COALESCE(m.severity, 'warning') = ANY($11::text[])) \
     AND ($12::text IS NULL OR m.name ILIKE $12 ESCAPE '\\' \
          OR f.group_dimensions::text ILIKE $12 ESCAPE '\\')";

/// `sql` with `query`'s filters bound where [`LISTED_FIRINGS_WHERE`] reads them, and `fifth` and
/// `sixth` as `$5` and `$6`.
fn bind_listed_firings<'q>(
    sql: &'q str,
    query: &'q FiringQuery,
    fifth: i64,
    sixth: i64,
) -> Query<'q, Postgres, PgArguments> {
    let pattern = query.search.as_deref().map(|text| {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        format!("%{escaped}%")
    });
    q(sql)
        .bind(&query.monitor_id)
        .bind(query.open_only)
        .bind(query.since)
        .bind(query.until)
        .bind(fifth)
        .bind(sixth)
        .bind(query.include_deleted)
        .bind(&query.states)
        .bind(query.alerts_only)
        .bind(query.no_data_alert)
        .bind(&query.severities)
        .bind(pattern)
}

fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

fn json_list(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

fn json_texts(value: Value) -> Vec<String> {
    json_list(value)
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn group_from_row(row: &PgRow) -> Result<GroupRecord, StoreError> {
    let destinations: Value = row.try_get("destinations").map_err(failed)?;
    Ok(GroupRecord {
        id: row.try_get("id").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        description: row.try_get("description").map_err(failed)?,
        destinations: json_list(destinations),
        deleted_at: row.try_get("deleted_at").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        updated_by: row.try_get("updated_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

/// The `monitors` columns a [`MonitorRecord`] holds.
const MONITOR_COLUMNS: &str = "id, name, description, severity, source_type, source_config, \
     evaluation_window_seconds, cadence_seconds, threshold, for_seconds, recovery_for_seconds, \
     enabled, silenced_until, current_state, next_eval_at, last_evaluated_at, labels, \
     group_by_keys, delivery_configs, notification_group_ids, no_data_behavior, \
     no_data_threshold_seconds, group_expiry_seconds, deleted_at, created_by, updated_by, \
     created_at, updated_at, failed_checks_in_a_row, last_check_error, unhealthy_since";

/// A firing that fired (`fired_row_clause`): in a fired state and not an unhealthy episode, whose
/// details hold the key `unhealthy`. Details that are null are not one either.
const FIRED: &str = "(state IN ('firing', 'resolved', 'expired') \
     AND NOT coalesce(evaluation_details ? 'unhealthy', false))";

/// The `monitor_firings` columns a [`FiringRecord`] holds.
/// A row that is, or was, an alert (the hosted API's `alert_row_clause`), its columns named after
/// `prefix`: not an unhealthy episode, whose details hold the key `unhealthy` whatever its value
/// (details that are null are not one either), and fired, or pending and still open.
fn alert_row(prefix: &str) -> String {
    format!(
        "(NOT coalesce({prefix}evaluation_details ? 'unhealthy', false) \
         AND ({prefix}state IN ('firing', 'resolved', 'expired') \
              OR ({prefix}state = 'pending' AND {prefix}ended_at IS NULL)))"
    )
}

const FIRING_COLUMNS: &str = "id, monitor_id, state, started_at, ended_at, query_value, \
     evaluation_details, group_dimensions, fingerprint, created_at, updated_at";

fn monitor_from_row(row: &PgRow) -> Result<MonitorRecord, StoreError> {
    let get_int = |column: &str| -> Result<i64, StoreError> {
        row.try_get::<i32, _>(column).map(i64::from).map_err(failed)
    };
    let group_by_keys: Value = row.try_get("group_by_keys").map_err(failed)?;
    let delivery_configs: Value = row.try_get("delivery_configs").map_err(failed)?;
    let group_ids: Value = row.try_get("notification_group_ids").map_err(failed)?;
    Ok(MonitorRecord {
        id: row.try_get("id").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        description: row.try_get("description").map_err(failed)?,
        severity: row.try_get("severity").map_err(failed)?,
        source_type: row.try_get("source_type").map_err(failed)?,
        source_config: row.try_get("source_config").map_err(failed)?,
        evaluation_window_seconds: get_int("evaluation_window_seconds")?,
        cadence_seconds: get_int("cadence_seconds")?,
        threshold: row.try_get("threshold").map_err(failed)?,
        for_seconds: get_int("for_seconds")?,
        recovery_for_seconds: get_int("recovery_for_seconds")?,
        enabled: row.try_get("enabled").map_err(failed)?,
        silenced_until: row.try_get("silenced_until").map_err(failed)?,
        current_state: row.try_get("current_state").map_err(failed)?,
        next_eval_at: row.try_get("next_eval_at").map_err(failed)?,
        last_evaluated_at: row.try_get("last_evaluated_at").map_err(failed)?,
        labels: row.try_get("labels").map_err(failed)?,
        group_by_keys: json_texts(group_by_keys),
        delivery_configs: json_list(delivery_configs),
        notification_group_ids: json_texts(group_ids),
        no_data_behavior: row.try_get("no_data_behavior").map_err(failed)?,
        no_data_threshold_seconds: get_int("no_data_threshold_seconds")?,
        group_expiry_seconds: get_int("group_expiry_seconds")?,
        deleted_at: row.try_get("deleted_at").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        updated_by: row.try_get("updated_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
        failed_checks_in_a_row: get_int("failed_checks_in_a_row")?,
        last_check_error: row.try_get("last_check_error").map_err(failed)?,
        unhealthy_since: row.try_get("unhealthy_since").map_err(failed)?,
    })
}

fn firing_from_row(row: &PgRow) -> Result<FiringRecord, StoreError> {
    Ok(FiringRecord {
        id: row.try_get("id").map_err(failed)?,
        monitor_id: row.try_get("monitor_id").map_err(failed)?,
        state: row.try_get("state").map_err(failed)?,
        started_at: row.try_get("started_at").map_err(failed)?,
        ended_at: row.try_get("ended_at").map_err(failed)?,
        query_value: row.try_get("query_value").map_err(failed)?,
        evaluation_details: row.try_get("evaluation_details").map_err(failed)?,
        group_dimensions: row.try_get("group_dimensions").map_err(failed)?,
        fingerprint: row.try_get("fingerprint").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

/// Whether a database error is the live-name index refusing a second monitor of one name.
fn is_monitor_name_collision(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.constraint())
        .is_some_and(|c| c == "ix_monitors_name_unique")
}

/// Whether a lock wait ended unsatisfied (`NOWAIT`, or `lock_timeout` run out).
fn is_lock_not_available(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .is_some_and(|code| code == "55P03")
}

fn i32_of(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

/// Whether a database error is the live-name index refusing a second group of one name.
fn is_name_collision(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|e| e.constraint())
        .is_some_and(|c| c == "ix_notification_groups_name_unique")
}

#[async_trait]
impl MonitorStore for PgMonitorStore {
    async fn live_groups(&self) -> Result<Vec<GroupRecord>, StoreError> {
        let sql = format!(
            "SELECT {} FROM {} WHERE deleted_at IS NULL ORDER BY name, id",
            Self::group_columns(),
            self.table("notification_groups")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter().map(group_from_row).collect()
    }

    async fn group(&self, id: &str) -> Result<Option<GroupRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let group = self.live_group_in(&mut tx, id, false).await?;
        tx.rollback().await.map_err(failed)?;
        Ok(group)
    }

    async fn group_monitor_counts(&self) -> Result<BTreeMap<String, u64>, StoreError> {
        let sql = format!(
            "SELECT attached.group_id, count(DISTINCT m.id) AS monitors FROM {} m \
             CROSS JOIN LATERAL jsonb_array_elements_text(\
                 CASE WHEN jsonb_typeof(m.notification_group_ids) = 'array' \
                      THEN m.notification_group_ids ELSE '[]'::jsonb END) AS attached(group_id) \
             WHERE m.deleted_at IS NULL GROUP BY attached.group_id",
            self.table("monitors")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter()
            .map(|row| {
                let id: String = row.try_get("group_id").map_err(failed)?;
                let count: i64 = row.try_get("monitors").map_err(failed)?;
                Ok((id, count.max(0) as u64))
            })
            .collect()
    }

    async fn monitors_using_group(&self, id: &str) -> Result<Vec<(String, String)>, StoreError> {
        let mut tx = self.begin().await?;
        let using = self.using_in(&mut tx, id, false).await?;
        tx.rollback().await.map_err(failed)?;
        Ok(using
            .into_iter()
            .map(|monitor| (monitor.id, monitor.name))
            .collect())
    }

    async fn create_group(&self, group: GroupRecord) -> Result<GroupCreated, StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        if self.name_taken_in(&mut tx, &group.name, None).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupCreated::NameTaken);
        }
        let sql = format!(
            "INSERT INTO {} (id, name, description, destinations, deleted_at, created_by, \
             updated_by, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            self.table("notification_groups")
        );
        let inserted = q(&sql)
            .bind(&group.id)
            .bind(&group.name)
            .bind(&group.description)
            .bind(Value::Array(group.destinations.clone()))
            .bind(group.deleted_at)
            .bind(&group.created_by)
            .bind(&group.updated_by)
            .bind(group.created_at)
            .bind(group.updated_at)
            .execute(&mut *tx)
            .await;
        match inserted {
            Ok(_) => {}
            // The index is the last word on names, should a writer without the guard get there.
            Err(error) if is_name_collision(&error) => return Ok(GroupCreated::NameTaken),
            Err(error) => return Err(failed(error)),
        }
        tx.commit().await.map_err(failed)?;
        Ok(GroupCreated::Created(group))
    }

    async fn update_group(
        &self,
        id: &str,
        update: GroupUpdate<'_>,
    ) -> Result<GroupUpdated, StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        let Some(existing) = self.live_group_in(&mut tx, id, true).await? else {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupUpdated::NotFound);
        };
        if let Some(name) = &update.name {
            if *name != existing.name && self.name_taken_in(&mut tx, name, Some(id)).await? {
                tx.rollback().await.map_err(failed)?;
                return Ok(GroupUpdated::NameTaken);
            }
        }
        let using = self.using_in(&mut tx, id, false).await?;
        let mut changed = existing.clone();
        if let Some(edit) = update.destinations {
            let mut attached = Vec::with_capacity(using.len());
            // Each other group read once, however many of the monitors attach it.
            let mut groups: BTreeMap<String, Option<GroupRecord>> = BTreeMap::new();
            for monitor in &using {
                let mut other_groups = Vec::new();
                for group_id in monitor.group_ids.iter().filter(|g| g.as_str() != id) {
                    if !groups.contains_key(group_id) {
                        let group = self.live_group_in(&mut tx, group_id, false).await?;
                        groups.insert(group_id.clone(), group);
                    }
                    if let Some(Some(group)) = groups.get(group_id) {
                        other_groups.push(group.clone());
                    }
                }
                attached.push(AttachedMonitor {
                    id: monitor.id.clone(),
                    name: monitor.name.clone(),
                    delivery_configs: monitor.delivery_configs.clone(),
                    other_groups,
                });
            }
            match edit(&existing, &attached) {
                Ok(destinations) => changed.destinations = destinations,
                Err(refusal) => {
                    tx.rollback().await.map_err(failed)?;
                    return Ok(GroupUpdated::Refused(refusal));
                }
            }
        }
        if let Some(expected) = update.expected_updated_at {
            if existing.updated_at != expected {
                tx.rollback().await.map_err(failed)?;
                return Ok(GroupUpdated::Changed {
                    updated_at: existing.updated_at,
                });
            }
        }
        if let Some(name) = update.name {
            changed.name = name;
        }
        if let Some(description) = update.description {
            changed.description = description;
        }
        changed.updated_by = update.updated_by;
        changed.updated_at = update.now;
        let sql = format!(
            "UPDATE {} SET name = $2, description = $3, destinations = $4, updated_by = $5, \
             updated_at = $6 WHERE id = $1",
            self.table("notification_groups")
        );
        let written = q(&sql)
            .bind(id)
            .bind(&changed.name)
            .bind(&changed.description)
            .bind(Value::Array(changed.destinations.clone()))
            .bind(&changed.updated_by)
            .bind(changed.updated_at)
            .execute(&mut *tx)
            .await;
        match written {
            Ok(_) => {}
            Err(error) if is_name_collision(&error) => return Ok(GroupUpdated::NameTaken),
            Err(error) => return Err(failed(error)),
        }
        tx.commit().await.map_err(failed)?;
        Ok(GroupUpdated::Updated {
            group: changed,
            monitor_count: using.len() as u64,
        })
    }

    async fn delete_group(
        &self,
        id: &str,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupDeleted, StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        if self.live_group_in(&mut tx, id, true).await?.is_none() {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupDeleted::NotFound);
        }
        let using = self.using_in(&mut tx, id, false).await?;
        if !using.is_empty() {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupDeleted::InUse {
                monitors: using.into_iter().map(|monitor| monitor.name).collect(),
            });
        }
        let sql = format!(
            "UPDATE {} SET deleted_at = $2, updated_at = $2, updated_by = $3 WHERE id = $1",
            self.table("notification_groups")
        );
        q(&sql)
            .bind(id)
            .bind(now)
            .bind(deleted_by)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(GroupDeleted::Deleted)
    }

    async fn move_and_delete_group(
        &self,
        id: &str,
        targets: &[String],
        check: MoveCheck<'_>,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupMoved, StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        if self.live_group_in(&mut tx, id, true).await?.is_none() {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupMoved::NotFound);
        }
        let found = self.live_groups_in(&mut tx, targets).await?;
        let missing: Vec<String> = targets
            .iter()
            .filter(|target| !found.iter().any(|group| &group.id == *target))
            .cloned()
            .collect();
        if !missing.is_empty() {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupMoved::UnknownTargets(missing));
        }
        // Locked, so a monitor's own save waits for the move, then finds it changed.
        let using = self.using_in(&mut tx, id, true).await?;
        // Each group read once, however many of the monitors attach it.
        let mut groups: BTreeMap<String, Option<GroupRecord>> = BTreeMap::new();
        let mut moving = Vec::with_capacity(using.len());
        for monitor in using {
            let after =
                struct_api::store::monitoring::moved_group_ids(&monitor.group_ids, id, targets);
            let mut live = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for group_id in &after {
                if !seen.insert(group_id.as_str()) {
                    continue;
                }
                if !groups.contains_key(group_id) {
                    let group = self.live_group_in(&mut tx, group_id, false).await?;
                    groups.insert(group_id.clone(), group);
                }
                if let Some(Some(group)) = groups.get(group_id) {
                    live.push(group.clone());
                }
            }
            moving.push(MovingMonitor {
                id: monitor.id,
                name: monitor.name,
                delivery_configs: monitor.delivery_configs,
                group_ids: after,
                groups: live,
                labels: monitor.labels,
            });
        }
        if let Err(refusal) = check(&moving) {
            tx.rollback().await.map_err(failed)?;
            return Ok(GroupMoved::Refused(refusal));
        }
        let sql = format!(
            "UPDATE {} SET notification_group_ids = $2, updated_at = $3, updated_by = $4 \
             WHERE id = $1",
            self.table("monitors")
        );
        for monitor in &moving {
            q(&sql)
                .bind(&monitor.id)
                .bind(serde_json::json!(monitor.group_ids))
                .bind(now)
                .bind(deleted_by)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
        }
        let sql = format!(
            "UPDATE {} SET deleted_at = $2, updated_at = $2, updated_by = $3 WHERE id = $1",
            self.table("notification_groups")
        );
        q(&sql)
            .bind(id)
            .bind(now)
            .bind(deleted_by)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(GroupMoved::Moved {
            monitors: moving.into_iter().map(|m| (m.id, m.name)).collect(),
        })
    }

    async fn live_monitors(&self) -> Result<Vec<MonitorRecord>, StoreError> {
        let sql = format!(
            "SELECT {MONITOR_COLUMNS} FROM {} WHERE deleted_at IS NULL ORDER BY created_at DESC, id",
            self.table("monitors")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter().map(monitor_from_row).collect()
    }

    async fn monitor(&self, id: &str) -> Result<Option<MonitorRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let monitor = self.live_monitor_in(&mut tx, id, false).await?;
        tx.rollback().await.map_err(failed)?;
        Ok(monitor)
    }

    async fn monitor_named(&self, name: &str) -> Result<Option<MonitorRecord>, StoreError> {
        let sql = format!(
            "SELECT {MONITOR_COLUMNS} FROM {} WHERE name = $1 AND deleted_at IS NULL LIMIT 1",
            self.table("monitors")
        );
        let mut tx = self.begin().await?;
        let row = q(&sql)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        row.as_ref().map(monitor_from_row).transpose()
    }

    async fn band_summaries(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, AnomalyBandSummary>, StoreError> {
        if monitor_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let sql = format!(
            "SELECT monitor_id, monitor_version, min(trained_at) AS oldest, \
             count(DISTINCT group_key) AS groups FROM {} WHERE monitor_id = ANY($1) \
             GROUP BY monitor_id, monitor_version",
            self.table("monitor_anomaly_bands")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(monitor_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        let mut summaries: BTreeMap<String, AnomalyBandSummary> = BTreeMap::new();
        for row in &rows {
            let monitor_id: String = row.try_get("monitor_id").map_err(failed)?;
            let version: String = row.try_get("monitor_version").map_err(failed)?;
            let oldest: DateTime<Utc> = row.try_get("oldest").map_err(failed)?;
            let groups: i64 = row.try_get("groups").map_err(failed)?;
            let summary = summaries.entry(monitor_id).or_default();
            summary.oldest_trained_at.insert(version.clone(), oldest);
            summary.groups.insert(version, groups);
        }
        Ok(summaries)
    }

    async fn review_facts(
        &self,
        week_ago: DateTime<Utc>,
        quarter_ago: DateTime<Utc>,
    ) -> Result<BTreeMap<String, struct_api::store::monitoring::ReviewFacts>, StoreError> {
        // One scan of 90 days plus the open rows: a firing that started before the 90 days but
        // closed this week still counts its delivery problems of this week.
        let sql = format!(
            "SELECT monitor_id, \
             count(*) FILTER (WHERE {FIRED} AND started_at >= $1) AS fired_week, \
             max(started_at) FILTER (WHERE {FIRED} AND started_at >= $2) AS last_fired, \
             count(*) FILTER (WHERE {FIRED} AND ended_at IS NULL) AS open, \
             jsonb_agg(evaluation_details -> 'notification_errors') FILTER ( \
                 WHERE evaluation_details ? 'notification_errors' \
                 AND (ended_at IS NULL OR ended_at >= $1)) AS errors \
             FROM {} WHERE started_at >= $2 OR ended_at IS NULL OR ended_at >= $1 \
             GROUP BY monitor_id",
            self.table("monitor_firings")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(week_ago)
            .bind(quarter_ago)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        let mut facts = BTreeMap::new();
        for row in &rows {
            let monitor_id: String = row.try_get("monitor_id").map_err(failed)?;
            let errors: Option<Value> = row.try_get("errors").map_err(failed)?;
            facts.insert(
                monitor_id,
                struct_api::store::monitoring::ReviewFacts {
                    fired_week: row.try_get("fired_week").map_err(failed)?,
                    last_fired: row.try_get("last_fired").map_err(failed)?,
                    open: row.try_get("open").map_err(failed)?,
                    errors: match errors {
                        Some(Value::Array(lists)) => lists,
                        _ => Vec::new(),
                    },
                },
            );
        }
        Ok(facts)
    }

    async fn last_fired(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, DateTime<Utc>>, StoreError> {
        if monitor_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let sql = format!(
            "SELECT monitor_id, max(started_at) AS last FROM {} \
             WHERE monitor_id = ANY($1) AND {FIRED} GROUP BY monitor_id",
            self.table("monitor_firings")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(monitor_ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        let mut last = BTreeMap::new();
        for row in &rows {
            let monitor_id: String = row.try_get("monitor_id").map_err(failed)?;
            let at: Option<DateTime<Utc>> = row.try_get("last").map_err(failed)?;
            if let Some(at) = at {
                last.insert(monitor_id, at);
            }
        }
        Ok(last)
    }

    async fn firing_detail(
        &self,
        monitor_id: &str,
        firing_id: &str,
        query: &DetailQuery,
    ) -> Result<Option<FiringDetail>, StoreError> {
        let monitors = self.table("monitors");
        let firings = self.table("monitor_firings");
        let mut tx = self.begin().await?;
        let sql = format!("SELECT {MONITOR_COLUMNS} FROM {monitors} WHERE id = $1");
        let Some(row) = q(&sql)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?
        else {
            tx.rollback().await.map_err(failed)?;
            return Ok(None);
        };
        let monitor = monitor_from_row(&row)?;
        let sql =
            format!("SELECT {FIRING_COLUMNS} FROM {firings} WHERE id = $1 AND monitor_id = $2");
        let Some(row) = q(&sql)
            .bind(firing_id)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?
        else {
            tx.rollback().await.map_err(failed)?;
            return Ok(None);
        };
        let firing = firing_from_row(&row)?;
        let groups = self
            .live_groups_in(&mut tx, &monitor.notification_group_ids)
            .await?;
        let sql = format!(
            "SELECT id, monitor_id, firing_id, fingerprint, receiver_type, receiver_key, sent_at \
             FROM {} WHERE monitor_id = $1 AND firing_id = $2 ORDER BY sent_at, id",
            self.table("monitor_notifications")
        );
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(firing_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        let ledger = rows
            .iter()
            .map(|row| {
                Ok(NotificationRecord {
                    id: row.try_get("id").map_err(failed)?,
                    monitor_id: row.try_get("monitor_id").map_err(failed)?,
                    firing_id: row.try_get("firing_id").map_err(failed)?,
                    fingerprint: row.try_get("fingerprint").map_err(failed)?,
                    receiver_type: row.try_get("receiver_type").map_err(failed)?,
                    receiver_key: row.try_get("receiver_key").map_err(failed)?,
                    sent_at: row.try_get("sent_at").map_err(failed)?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let sql = format!(
            "SELECT action, status, attempts, last_error_kind, created_at, finished_at FROM {} \
             WHERE firing_id = $1 ORDER BY created_at, id",
            self.table("monitor_delivery")
        );
        let rows = q(&sql)
            .bind(firing_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        let deliveries = rows
            .iter()
            .map(|row| {
                let attempts: i32 = row.try_get("attempts").map_err(failed)?;
                Ok(DeliveryRecord {
                    action: row.try_get("action").map_err(failed)?,
                    status: row.try_get("status").map_err(failed)?,
                    attempts: i64::from(attempts),
                    last_error_kind: row.try_get("last_error_kind").map_err(failed)?,
                    created_at: row.try_get("created_at").map_err(failed)?,
                    finished_at: row.try_get("finished_at").map_err(failed)?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {firings} WHERE monitor_id = $1 AND fingerprint = $2 \
             AND started_at <= $3 AND id <> $4 AND {} \
             ORDER BY started_at DESC, id DESC LIMIT $5",
            alert_row("")
        );
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(&firing.fingerprint)
            .bind(firing.started_at)
            .bind(&firing.id)
            .bind(i64::try_from(query.earlier).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        let earlier = rows
            .iter()
            .map(firing_from_row)
            .collect::<Result<Vec<_>, StoreError>>()?;
        let columns: Vec<String> = FIRING_COLUMNS
            .split(", ")
            .map(|c| format!("f.{c}"))
            .collect();
        let sql = format!(
            "SELECT {}, m.name AS monitor_name, m.severity AS monitor_severity \
             FROM {firings} f JOIN {monitors} m ON m.id = f.monitor_id \
             WHERE m.deleted_at IS NULL AND f.monitor_id <> $1 AND f.started_at <= $3 \
             AND (f.ended_at IS NULL OR f.ended_at >= $2) AND {} \
             ORDER BY f.started_at DESC, f.id DESC LIMIT $4",
            columns.join(", "),
            alert_row("f.")
        );
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(firing.started_at - query.also_lead)
            .bind(firing.ended_at.unwrap_or(query.now))
            .bind(i64::try_from(query.also).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        let also = rows
            .iter()
            .map(|row| {
                Ok(ListedFiring {
                    firing: firing_from_row(row)?,
                    monitor_name: row.try_get("monitor_name").map_err(failed)?,
                    monitor_deleted: false,
                    monitor_severity: row.try_get("monitor_severity").map_err(failed)?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        tx.rollback().await.map_err(failed)?;
        Ok(Some(FiringDetail {
            monitor,
            firing,
            groups,
            ledger,
            deliveries,
            earlier,
            also,
        }))
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> Result<Vec<AnomalyBandRecord>, StoreError> {
        let sql = format!(
            "SELECT monitor_id, group_key, slot, monitor_version, center, spread, model, samples, \
             trained_at FROM {} WHERE monitor_id = $1 AND monitor_version = $2 \
             ORDER BY group_key, slot",
            self.table("monitor_anomaly_bands")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(version)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter()
            .map(|row| {
                Ok(AnomalyBandRecord {
                    monitor_id: row.try_get("monitor_id").map_err(failed)?,
                    group_key: row.try_get("group_key").map_err(failed)?,
                    slot: i64::from(row.try_get::<i16, _>("slot").map_err(failed)?),
                    monitor_version: row.try_get("monitor_version").map_err(failed)?,
                    center: row.try_get("center").map_err(failed)?,
                    spread: row.try_get("spread").map_err(failed)?,
                    model: row.try_get("model").map_err(failed)?,
                    samples: i64::from(row.try_get::<i32, _>("samples").map_err(failed)?),
                    trained_at: row.try_get("trained_at").map_err(failed)?,
                })
            })
            .collect()
    }

    async fn row_cursor(&self, monitor_id: &str) -> Result<Option<RowCursorRecord>, StoreError> {
        let sql = format!(
            "SELECT ingested_at_us, row_hash FROM {} WHERE monitor_id = $1",
            self.table("monitor_row_cursors")
        );
        let mut tx = self.begin().await?;
        let row = q(&sql)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        row.map(|row| {
            Ok(RowCursorRecord {
                ingested_at_us: row.try_get("ingested_at_us").map_err(failed)?,
                row_hash: row.try_get("row_hash").map_err(failed)?,
            })
        })
        .transpose()
    }

    async fn create_monitor(
        &self,
        monitor: MonitorRecord,
        groups: Option<GroupsCheck<'_>>,
    ) -> Result<MonitorCreated, StoreError> {
        let mut tx = self.begin_write().await?;
        let mut monitor = monitor;
        if let Some(check) = groups {
            self.hold_guard_for(&mut tx).await?;
            let found = self
                .live_groups_in(&mut tx, &monitor.notification_group_ids)
                .await?;
            match check(&found) {
                Ok(ids) => monitor.notification_group_ids = ids,
                Err(refusal) => {
                    tx.rollback().await.map_err(failed)?;
                    return Ok(MonitorCreated::Refused(refusal));
                }
            }
        }
        if self
            .monitor_name_taken_in(&mut tx, &monitor.name, "")
            .await?
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(MonitorCreated::NameTaken);
        }
        let sql = format!(
            "INSERT INTO {} (id, name, description, severity, source_type, source_config, \
             evaluation_window_seconds, cadence_seconds, threshold, for_seconds, \
             recovery_for_seconds, enabled, silenced_until, current_state, next_eval_at, \
             last_evaluated_at, labels, group_by_keys, delivery_configs, notification_group_ids, \
             no_data_behavior, no_data_threshold_seconds, group_expiry_seconds, deleted_at, \
             created_by, updated_by, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, \
             $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, \
             $25, $26, $27, $28)",
            self.table("monitors")
        );
        let inserted = q(&sql)
            .bind(&monitor.id)
            .bind(&monitor.name)
            .bind(&monitor.description)
            .bind(&monitor.severity)
            .bind(&monitor.source_type)
            .bind(&monitor.source_config)
            .bind(i32_of(monitor.evaluation_window_seconds))
            .bind(i32_of(monitor.cadence_seconds))
            .bind(&monitor.threshold)
            .bind(i32_of(monitor.for_seconds))
            .bind(i32_of(monitor.recovery_for_seconds))
            .bind(monitor.enabled)
            .bind(monitor.silenced_until)
            .bind(&monitor.current_state)
            .bind(monitor.next_eval_at)
            .bind(monitor.last_evaluated_at)
            .bind(&monitor.labels)
            .bind(serde_json::json!(monitor.group_by_keys))
            .bind(Value::Array(monitor.delivery_configs.clone()))
            .bind(serde_json::json!(monitor.notification_group_ids))
            .bind(&monitor.no_data_behavior)
            .bind(i32_of(monitor.no_data_threshold_seconds))
            .bind(i32_of(monitor.group_expiry_seconds))
            .bind(monitor.deleted_at)
            .bind(&monitor.created_by)
            .bind(&monitor.updated_by)
            .bind(monitor.created_at)
            .bind(monitor.updated_at)
            .execute(&mut **tx)
            .await;
        match inserted {
            Ok(_) => {}
            Err(error) if is_monitor_name_collision(&error) => {
                return Ok(MonitorCreated::NameTaken)
            }
            Err(error) => return Err(failed(error)),
        }
        let stored = self.live_monitor_in(&mut tx, &monitor.id, false).await?;
        tx.commit().await?;
        Ok(MonitorCreated::Created(Box::new(stored.unwrap_or(monitor))))
    }

    async fn update_monitor(
        &self,
        id: &str,
        change: MonitorChange<'_>,
    ) -> Result<MonitorChanged, StoreError> {
        let mut tx = self.begin_write().await?;
        if change.groups.is_some() {
            self.hold_guard_for(&mut tx).await?;
        }
        if !self.try_write_guard_for(&mut tx, id).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(MonitorChanged::Busy);
        }
        let Some(current) = self.live_monitor_in(&mut tx, id, true).await? else {
            tx.rollback().await.map_err(failed)?;
            return Ok(MonitorChanged::NotFound);
        };
        if !current.same_authoring(change.expected)
            || change
                .expected_updated_at
                .is_some_and(|at| at != current.updated_at)
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(MonitorChanged::Changed);
        }
        let mut changed = change.changed;
        if let Some(check) = change.groups {
            let found = self
                .live_groups_in(&mut tx, &changed.notification_group_ids)
                .await?;
            match check(&found) {
                Ok(ids) => changed.notification_group_ids = ids,
                Err(refusal) => {
                    tx.rollback().await.map_err(failed)?;
                    return Ok(MonitorChanged::Refused(refusal));
                }
            }
        }
        if changed.name != current.name
            && self
                .monitor_name_taken_in(&mut tx, &changed.name, id)
                .await?
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(MonitorChanged::NameTaken);
        }
        // The authoring columns only: what the evaluator writes stays as it is now.
        let sql = format!(
            "UPDATE {} SET name = $2, description = $3, severity = $4, source_type = $5, \
             source_config = $6, evaluation_window_seconds = $7, cadence_seconds = $8, \
             threshold = $9, for_seconds = $10, recovery_for_seconds = $11, enabled = $12, \
             silenced_until = $13, labels = $14, group_by_keys = $15, delivery_configs = $16, \
             notification_group_ids = $17, no_data_behavior = $18, \
             no_data_threshold_seconds = $19, group_expiry_seconds = $20, updated_by = $21, \
             updated_at = $22 WHERE id = $1",
            self.table("monitors")
        );
        let written = q(&sql)
            .bind(id)
            .bind(&changed.name)
            .bind(&changed.description)
            .bind(&changed.severity)
            .bind(&changed.source_type)
            .bind(&changed.source_config)
            .bind(i32_of(changed.evaluation_window_seconds))
            .bind(i32_of(changed.cadence_seconds))
            .bind(&changed.threshold)
            .bind(i32_of(changed.for_seconds))
            .bind(i32_of(changed.recovery_for_seconds))
            .bind(changed.enabled)
            .bind(changed.silenced_until)
            .bind(&changed.labels)
            .bind(serde_json::json!(changed.group_by_keys))
            .bind(Value::Array(changed.delivery_configs.clone()))
            .bind(serde_json::json!(changed.notification_group_ids))
            .bind(&changed.no_data_behavior)
            .bind(i32_of(changed.no_data_threshold_seconds))
            .bind(i32_of(changed.group_expiry_seconds))
            .bind(&changed.updated_by)
            .bind(change.now)
            .execute(&mut **tx)
            .await;
        match written {
            Ok(_) => {}
            Err(error) if is_monitor_name_collision(&error) => {
                return Ok(MonitorChanged::NameTaken)
            }
            Err(error) => return Err(failed(error)),
        }
        if change.retire_holds {
            self.retire_holds_in(&mut tx, id, change.now).await?;
        }
        self.close_firings_in(&mut tx, id, &change.close, change.now)
            .await?;
        let stored = self.live_monitor_in(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(stored.map_or(MonitorChanged::NotFound, |monitor| {
            MonitorChanged::Updated(Box::new(monitor))
        }))
    }

    async fn delete_monitor(&self, id: &str, now: DateTime<Utc>) -> Result<bool, StoreError> {
        let mut tx = self.begin_write().await?;
        if self.live_monitor_in(&mut tx, id, true).await?.is_none() {
            tx.rollback().await.map_err(failed)?;
            return Ok(false);
        }
        self.close_firings_in(
            &mut tx,
            id,
            &CloseFirings::All {
                reason: "monitor_deleted",
            },
            now,
        )
        .await?;
        let sql = format!(
            "UPDATE {} SET deleted_at = $2, updated_at = $2 WHERE id = $1 AND deleted_at IS NULL",
            self.table("monitors")
        );
        let deleted = q(&sql)
            .bind(id)
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        tx.commit().await?;
        Ok(deleted.rows_affected() == 1)
    }

    async fn write_guard_busy(&self, monitor_id: &str) -> Result<bool, StoreError> {
        let mut tx = self.begin_write().await?;
        let taken = self.try_write_guard_for(&mut tx, monitor_id).await?;
        // Let it go at once: the write takes it again for itself.
        tx.rollback().await.map_err(failed)?;
        Ok(!taken)
    }

    async fn silence_monitor(
        &self,
        silence: SilenceRecord,
        updated_by: Option<String>,
    ) -> Result<SilenceChanged<SilenceRecord>, StoreError> {
        let mut tx = self.begin().await?;
        if !self.try_write_guard(&mut tx, &silence.monitor_id).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(SilenceChanged::Busy);
        }
        if self
            .live_monitor_in(&mut tx, &silence.monitor_id, true)
            .await?
            .is_none()
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(SilenceChanged::NotFound);
        }
        let sql = format!(
            "INSERT INTO {} (id, monitor_id, silenced_until, reason, created_by, created_at, \
             updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            self.table("monitor_silences")
        );
        q(&sql)
            .bind(&silence.id)
            .bind(&silence.monitor_id)
            .bind(silence.silenced_until)
            .bind(&silence.reason)
            .bind(&silence.created_by)
            .bind(silence.created_at)
            .bind(silence.updated_at)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let sql = format!(
            "UPDATE {} SET silenced_until = $2, updated_at = $3, \
             updated_by = coalesce($4, updated_by) WHERE id = $1",
            self.table("monitors")
        );
        q(&sql)
            .bind(&silence.monitor_id)
            .bind(silence.silenced_until)
            .bind(silence.created_at)
            .bind(updated_by)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(SilenceChanged::Done(silence))
    }

    async fn unsilence_monitor(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SilenceChanged<bool>, StoreError> {
        let mut tx = self.begin().await?;
        if !self.try_write_guard(&mut tx, id).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(SilenceChanged::Busy);
        }
        let Some(monitor) = self.live_monitor_in(&mut tx, id, true).await? else {
            tx.rollback().await.map_err(failed)?;
            return Ok(SilenceChanged::NotFound);
        };
        let was_silenced = monitor.silenced_until.is_some_and(|until| until > now);
        let sql = format!(
            "UPDATE {} SET silenced_until = $2, updated_at = $2 WHERE monitor_id = $1 AND silenced_until > $2",
            self.table("monitor_silences")
        );
        let ended = q(&sql)
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .rows_affected();
        let sql = format!(
            "UPDATE {} SET silenced_until = NULL, updated_at = $2 WHERE id = $1",
            self.table("monitors")
        );
        q(&sql)
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(SilenceChanged::Done(was_silenced || ended > 0))
    }

    async fn monitor_firings(
        &self,
        monitor_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {} WHERE monitor_id = $1 ORDER BY started_at DESC, id DESC \
             LIMIT $2 OFFSET $3",
            self.table("monitor_firings")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .bind(i64::try_from(offset).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter().map(firing_from_row).collect()
    }

    async fn recent_firings(&self, query: &FiringQuery) -> Result<Vec<ListedFiring>, StoreError> {
        let columns: Vec<String> = FIRING_COLUMNS
            .split(", ")
            .map(|c| format!("f.{c}"))
            .collect();
        let sql = format!(
            "SELECT {}, m.name AS monitor_name, m.deleted_at IS NOT NULL AS monitor_deleted, \
             m.severity AS monitor_severity FROM {} f JOIN {} m ON m.id = f.monitor_id \
             {LISTED_FIRINGS_WHERE} ORDER BY f.started_at DESC, f.id DESC LIMIT $5 OFFSET $6",
            columns.join(", "),
            self.table("monitor_firings"),
            self.table("monitors")
        );
        let mut tx = self.begin().await?;
        let rows = bind_listed_firings(
            &sql,
            query,
            i64::try_from(query.limit).unwrap_or(i64::MAX),
            i64::try_from(query.offset).unwrap_or(i64::MAX),
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter()
            .map(|row| {
                Ok(ListedFiring {
                    firing: firing_from_row(row)?,
                    monitor_name: row.try_get("monitor_name").map_err(failed)?,
                    monitor_deleted: row.try_get("monitor_deleted").map_err(failed)?,
                    monitor_severity: row.try_get("monitor_severity").map_err(failed)?,
                })
            })
            .collect()
    }

    async fn firing_summary(
        &self,
        query: &FiringQuery,
        bucket_seconds: i64,
        slices: i64,
    ) -> Result<Vec<(i64, i64, i64)>, StoreError> {
        // The slice as the hosted API's `summarize_for_operator` works it out: whole slices since
        // `since` ($3), the last one also holding what started at its end.
        let sql = format!(
            "SELECT least(floor(extract(epoch FROM f.started_at - $3::timestamptz) / $5::bigint)::bigint, \
             $6::bigint - 1) AS slice, count(*) AS total, \
             count(*) FILTER (WHERE f.ended_at IS NULL) AS open \
             FROM {} f JOIN {} m ON m.id = f.monitor_id {LISTED_FIRINGS_WHERE} \
             GROUP BY slice ORDER BY slice",
            self.table("monitor_firings"),
            self.table("monitors")
        );
        let mut tx = self.begin().await?;
        let rows = bind_listed_firings(&sql, query, bucket_seconds, slices)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("slice").map_err(failed)?,
                    row.try_get("total").map_err(failed)?,
                    row.try_get("open").map_err(failed)?,
                ))
            })
            .collect()
    }

    async fn overlapping_firings(
        &self,
        monitor_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {} WHERE monitor_id = $1 AND started_at <= $3 \
             AND (ended_at IS NULL OR ended_at >= $2) ORDER BY started_at DESC, id DESC LIMIT $4",
            self.table("monitor_firings")
        );
        let mut tx = self.begin().await?;
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(start)
            .bind(end)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.rollback().await.map_err(failed)?;
        rows.iter().map(firing_from_row).collect()
    }

    async fn resolve_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        details: Value,
        now: DateTime<Utc>,
    ) -> Result<FiringResolved, StoreError> {
        let mut tx = self.begin().await?;
        if self
            .live_monitor_in(&mut tx, monitor_id, true)
            .await?
            .is_none()
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringResolved::NotFound);
        }
        let firings = self.table("monitor_firings");
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {firings} WHERE id = $1 AND monitor_id = $2 FOR UPDATE"
        );
        let Some(row) = q(&sql)
            .bind(firing_id)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?
        else {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringResolved::NotFound);
        };
        let firing = firing_from_row(&row)?;
        if firing.ended_at.is_some() {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringResolved::AlreadyClosed(Box::new(firing)));
        }
        let sql = format!(
            "UPDATE {firings} SET state = $2, ended_at = $3, updated_at = $3, \
             evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || $4 \
             WHERE id = $1 AND ended_at IS NULL RETURNING {FIRING_COLUMNS}"
        );
        let row = q(&sql)
            .bind(firing_id)
            .bind(STATE_RESOLVED)
            .bind(now)
            .bind(&details)
            .fetch_one(&mut *tx)
            .await
            .map_err(failed)?;
        let closed = firing_from_row(&row)?;
        if !is_unhealthy_episode(&closed) {
            let open = self.open_firings_in(&mut tx, monitor_id).await?;
            let alerts: Vec<&FiringRecord> =
                open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
            let sql = format!(
                "UPDATE {} SET last_evaluated_at = greatest(last_evaluated_at, $2), \
                 current_state = $3, updated_at = $2 WHERE id = $1 AND deleted_at IS NULL",
                self.table("monitors")
            );
            q(&sql)
                .bind(monitor_id)
                .bind(now)
                .bind(overall_state(&alerts))
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
        }
        if is_no_data_alert(&closed) {
            let sql = format!(
                "UPDATE {firings} SET evaluation_details = \
                 (coalesce(evaluation_details, '{{}}'::jsonb) - 'triggered_alert' - 'triggered_resolution') \
                 || jsonb_build_object('acknowledged_at', $2::text) \
                 WHERE id = (SELECT id FROM {firings} WHERE monitor_id = $1 AND ended_at IS NULL \
                 AND state = $3 ORDER BY started_at DESC LIMIT 1)"
            );
            q(&sql)
                .bind(monitor_id)
                .bind(python_isoformat(now))
                .bind(STATE_NO_DATA)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
        }
        self.queue_all_clear_in(&mut tx, monitor_id, firing_id)
            .await?;
        tx.commit().await.map_err(failed)?;
        Ok(FiringResolved::Resolved(Box::new(closed)))
    }

    async fn redispatch_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        _now: DateTime<Utc>,
    ) -> Result<FiringRedispatched, StoreError> {
        let mut tx = self.begin().await?;
        // The monitor first, then the firing, then its delivery rows: the order a close, a delete
        // and the evaluator's check take them, so none of them waits on this in a cycle, and a
        // reminder the evaluator queues under the monitor's lock is seen here. The monitor may be
        // deleted: re-sending a deleted monitor's all-clear is what this is for.
        let sql = format!(
            "SELECT 1 FROM {} WHERE id = $1 FOR UPDATE",
            self.table("monitors")
        );
        if q(&sql)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?
            .is_none()
        {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringRedispatched::NotFound);
        }
        // Holding the monitor, wait at most two seconds for the firing: one held longer is being
        // worked on by another writer, as a send in flight is.
        q("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        // Locked, so a close of the firing, or another re-dispatch of it, waits for this one.
        let sql = format!(
            "SELECT {FIRING_COLUMNS} FROM {} WHERE id = $1 AND monitor_id = $2 FOR UPDATE",
            self.table("monitor_firings")
        );
        let found = match q(&sql)
            .bind(firing_id)
            .bind(monitor_id)
            .fetch_optional(&mut *tx)
            .await
        {
            Ok(found) => found,
            Err(error) if is_lock_not_available(&error) => {
                tx.rollback().await.map_err(failed)?;
                return Ok(FiringRedispatched::Sending);
            }
            Err(error) => return Err(failed(error)),
        };
        let Some(row) = found else {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringRedispatched::NotFound);
        };
        let firing = firing_from_row(&row)?;
        let open = firing.ended_at.is_none();
        if !open && !self.announced_in(&mut tx, monitor_id, firing_id).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringRedispatched::NeverAnnounced);
        }
        if self.sending_in(&mut tx, firing_id).await? {
            tx.rollback().await.map_err(failed)?;
            return Ok(FiringRedispatched::Sending);
        }
        let action = if open {
            DISPATCH_FIRING
        } else {
            DISPATCH_RESOLVED
        };
        let deliveries = self.table("monitor_delivery");
        // The row as the evaluator's queue starts one: pending from its first attempt, due now,
        // its 24 hours of retries counted from now, and no lease or outcome of an earlier send. The
        // new `created_at` is what sends a page again: the evaluator counts a receiver told of a
        // page only when its `:firing` ledger row is at least as recent, so the ledger is left as
        // it is and the firing's all-clear stays owed to everyone paged. Both are the database's
        // clock.
        let sql = format!(
            "INSERT INTO {deliveries} (id, monitor_id, firing_id, action, status, attempts, \
             next_attempt_at, created_at, updated_at) VALUES (pg_catalog.gen_random_uuid()::text, $1, $2, \
             $3, 'pending', 0, clock_timestamp(), clock_timestamp(), clock_timestamp()) \
             ON CONFLICT (firing_id, action) WHERE action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED') \
             DO UPDATE SET status = 'pending', attempts = 0, next_attempt_at = clock_timestamp(), \
             last_error_kind = NULL, lease_owner = NULL, lease_token = NULL, lease_until = NULL, \
             finished_at = NULL, created_at = clock_timestamp(), updated_at = clock_timestamp()"
        );
        q(&sql)
            .bind(monitor_id)
            .bind(firing_id)
            .bind(action)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        // Finished as the evaluator finishes a row it drops: no lease left, the reason kept.
        let sql = format!(
            "UPDATE {deliveries} SET status = 'dropped', last_error_kind = $2, lease_owner = NULL, \
             lease_token = NULL, lease_until = NULL, finished_at = clock_timestamp(), \
             updated_at = clock_timestamp() WHERE firing_id = $1 AND action = $3 AND status = 'pending'"
        );
        q(&sql)
            .bind(firing_id)
            .bind(SUPERSEDED_BY_REDISPATCH)
            .bind(DISPATCH_REPEAT)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(FiringRedispatched::Queued {
            firing: Box::new(firing),
            action,
        })
    }
}
