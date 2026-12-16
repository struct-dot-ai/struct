//! Read monitor model fields by column name.

use sqlx::postgres::PgRow;
use sqlx::Row;
use struct_monitors::model::{Firing, Monitor, Silence};
use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;

use crate::codec::{PgJson, PgTime};
use crate::sql::{row_owner, Tables};

type Decoded<T> = Result<T, sqlx::Error>;

pub(crate) fn time(row: &PgRow, column: &str) -> Decoded<struct_ql::Timestamp> {
    Ok(row.try_get::<PgTime, _>(column)?.0)
}

pub(crate) fn opt_time(row: &PgRow, column: &str) -> Decoded<Option<struct_ql::Timestamp>> {
    Ok(row.try_get::<Option<PgTime>, _>(column)?.map(|t| t.0))
}

pub(crate) fn json(row: &PgRow, column: &str) -> Decoded<struct_ql::json::Json> {
    Ok(row.try_get::<PgJson, _>(column)?.0)
}

fn int(row: &PgRow, column: &str) -> Decoded<i64> {
    Ok(i64::from(row.try_get::<i32, _>(column)?))
}

/// [`crate::sql::PAGE_UNATTEMPTED_OR_SENDING`]'s row: the page's delivery row and the replica sending
/// it, if any.
pub(crate) fn page_pending(row: &PgRow) -> Decoded<(String, Option<String>)> {
    Ok((row.try_get("id")?, row.try_get("sender")?))
}

/// A `monitors` row ([`crate::sql::get_monitor`]'s columns) on `tables`.
pub(crate) fn monitor(row: &PgRow, tables: &Tables) -> Decoded<Monitor> {
    Ok(Monitor {
        id: row.try_get("id")?,
        owner: row_owner(row, tables)?,
        name: row.try_get("name")?,
        severity: row.try_get("severity")?,
        source_type: row.try_get("source_type")?,
        source_config: json(row, "source_config")?,
        evaluation_window_seconds: int(row, "evaluation_window_seconds")?,
        cadence_seconds: int(row, "cadence_seconds")?,
        for_seconds: int(row, "for_seconds")?,
        recovery_for_seconds: int(row, "recovery_for_seconds")?,
        enabled: row.try_get("enabled")?,
        current_state: row.try_get("current_state")?,
        next_eval_at: time(row, "next_eval_at")?,
        last_evaluated_at: opt_time(row, "last_evaluated_at")?,
        evaluation_revision: row.try_get("evaluation_revision")?,
        retry_eval_at: opt_time(row, "retry_eval_at")?,
        failed_checks_in_a_row: int(row, "failed_checks_in_a_row")?,
        unhealthy_since: opt_time(row, "unhealthy_since")?,
        labels: json(row, "labels")?,
        group_by_keys: json(row, "group_by_keys")?,
        delivery_configs: json(row, "delivery_configs")?,
        notification_group_ids: json(row, "notification_group_ids")?,
        no_data_behavior: row.try_get("no_data_behavior")?,
        no_data_threshold_seconds: int(row, "no_data_threshold_seconds")?,
        group_expiry_seconds: int(row, "group_expiry_seconds")?,
        deleted_at: opt_time(row, "deleted_at")?,
        threshold: json(row, "threshold")?,
    })
}

/// A `monitor_firings` row (every column) on `tables`.
pub(crate) fn firing(row: &PgRow, tables: &Tables) -> Decoded<Firing> {
    Ok(Firing {
        id: row.try_get("id")?,
        owner: row_owner(row, tables)?,
        monitor_id: row.try_get("monitor_id")?,
        state: row.try_get("state")?,
        started_at: time(row, "started_at")?,
        ended_at: opt_time(row, "ended_at")?,
        query_value: row.try_get("query_value")?,
        evaluation_details: json(row, "evaluation_details")?,
        group_dimensions: json(row, "group_dimensions")?,
        fingerprint: row.try_get("fingerprint")?,
        created_at: time(row, "created_at")?,
        updated_at: time(row, "updated_at")?,
    })
}

/// A `monitor_silences` row, as far as a check reads it.
pub(crate) fn silence(row: &PgRow) -> Decoded<Silence> {
    Ok(Silence {
        id: row.try_get("id")?,
        monitor_id: row.try_get("monitor_id")?,
        silenced_until: time(row, "silenced_until")?,
    })
}

/// A `monitor_anomaly_bands` row as struct-ql's band (`MonitorRepository.anomaly_bands`).
pub(crate) fn anomaly_band(row: &PgRow) -> Decoded<AnomalyBand> {
    Ok(AnomalyBand {
        group_key: row.try_get("group_key")?,
        slot: i64::from(row.try_get::<i16, _>("slot")?),
        center: row.try_get("center")?,
        spread: row.try_get("spread")?,
        model: row.try_get("model")?,
        samples: int(row, "samples")?,
        trained_at: time(row, "trained_at")?,
    })
}

/// A `monitor_row_cursors` row as struct-ql's cursor: `ingested_at_us` as UTC microseconds (a value
/// outside Python's `datetime` fails, as `datetime.fromtimestamp` raises), `row_hash` as stored.
pub(crate) fn row_cursor(row: &PgRow) -> Decoded<RowCursor> {
    let micros: i64 = row.try_get("ingested_at_us")?;
    let ingested_at = struct_ql::Timestamp::from_unix_micros(micros).ok_or_else(|| {
        sqlx::Error::Decode(
            format!("ingested_at_us {micros} is outside Python's datetime range").into(),
        )
    })?;
    Ok(RowCursor {
        ingested_at,
        row_hash: row.try_get("row_hash")?,
    })
}
