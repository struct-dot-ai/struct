use struct_monitors::monitor_evaluator_repository::WriteBackOutcome;

use super::{
    Exported, Tables, WRITE_BACK_COMPLETED, WRITE_BACK_COMPLETED_HORIZON,
    WRITE_BACK_COMPLETED_RETRY, WRITE_BACK_COMPLETED_RETRY_HORIZON, WRITE_BACK_DROPPED,
    WRITE_BACK_HORIZON_SKIPPED_HORIZON, WRITE_BACK_LIFECYCLE_REFUSED, WRITE_BACK_RETRY_SCHEDULED,
    WRITE_BACK_SKIPPED,
};

pub(crate) enum Part {
    OwnerColumn,
    FiringOwnerColumn,
    EncodingFilter,
    OutcomeFilter,
    CursorOwner,
    FiringOwner,
    OutcomeOwner,
}

/// The write-back statement of `outcome`; `horizon`: a completed check with the catch-up horizon.
/// `HORIZON_SKIPPED` happens only with one.
pub(crate) fn write_back(outcome: WriteBackOutcome, horizon: bool) -> &'static Exported {
    match (outcome, horizon) {
        (WriteBackOutcome::Completed, false) => &WRITE_BACK_COMPLETED,
        (WriteBackOutcome::Completed, true) => &WRITE_BACK_COMPLETED_HORIZON,
        (WriteBackOutcome::CompletedRetry, false) => &WRITE_BACK_COMPLETED_RETRY,
        (WriteBackOutcome::CompletedRetry, true) => &WRITE_BACK_COMPLETED_RETRY_HORIZON,
        (WriteBackOutcome::Skipped, _) => &WRITE_BACK_SKIPPED,
        (WriteBackOutcome::HorizonSkipped, _) => &WRITE_BACK_HORIZON_SKIPPED_HORIZON,
        (WriteBackOutcome::RetryScheduled, _) => &WRITE_BACK_RETRY_SCHEDULED,
        (WriteBackOutcome::LifecycleRefused, _) => &WRITE_BACK_LIFECYCLE_REFUSED,
        (WriteBackOutcome::Dropped, _) => &WRITE_BACK_DROPPED,
    }
}

/// The `monitors` columns [`struct_monitors::model::Monitor`] holds.
fn monitor_columns(s: &Tables) -> String {
    format!(
        "id, {}name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, for_seconds, recovery_for_seconds, enabled, current_state, \
         next_eval_at, last_evaluated_at, evaluation_revision::text AS evaluation_revision, retry_eval_at, \
         failed_checks_in_a_row, unhealthy_since, labels, group_by_keys, delivery_configs, notification_group_ids, \
         no_data_behavior, no_data_threshold_seconds, group_expiry_seconds, deleted_at, threshold",
        s.part(Part::OwnerColumn)
    )
}

/// Every `monitor_firings` column, as `MonitorFiringEntity` loads them.
fn firing_columns(s: &Tables) -> String {
    format!(
        "id, monitor_id, state, started_at, ended_at, query_value, evaluation_details, \
         group_dimensions, fingerprint, {}created_at, updated_at",
        s.part(Part::OwnerColumn)
    )
}

/// `MonitorRepository.get_by_id`: `$1` monitor.
pub(crate) fn get_monitor(s: &Tables) -> String {
    let columns = monitor_columns(s);
    format!("SELECT {columns} FROM {s}.monitors WHERE id = $1 AND deleted_at IS NULL")
}

/// `get_active_silence`: `$1` monitor, `$2` the time, `$3` the limit (1).
pub(crate) fn active_silence(s: &str) -> String {
    format!(
        "SELECT id, monitor_id, silenced_until FROM {s}.monitor_silences \
         WHERE monitor_id = $1 AND silenced_until > $2 ORDER BY silenced_until DESC LIMIT $3"
    )
}

/// `get_active_firing` (`DESC`, `$3` the limit 1) and `get_active_firings` (`ASC`, no limit): open
/// rows but `$2` (`unhealthy`). Equal `started_at` values have no tie-breaker.
pub(crate) fn open_firings_but(s: &Tables, newest_only: bool) -> String {
    let order = if newest_only {
        "ORDER BY started_at DESC LIMIT $3"
    } else {
        "ORDER BY started_at ASC"
    };
    let columns = firing_columns(s);
    format!(
        "SELECT {columns} FROM {s}.monitor_firings \
         WHERE monitor_id = $1 AND ended_at IS NULL AND state != $2 {order}"
    )
}

/// `get_open_no_data_range` (`DESC`, `$3` the limit 1) and `get_open_unhealthy_episodes` (`ASC`):
/// open rows in state `$2`.
pub(crate) fn open_firings_in(s: &Tables, newest_only: bool) -> String {
    let order = if newest_only {
        "ORDER BY started_at DESC LIMIT $3"
    } else {
        "ORDER BY started_at ASC"
    };
    let columns = firing_columns(s);
    format!(
        "SELECT {columns} FROM {s}.monitor_firings \
         WHERE monitor_id = $1 AND ended_at IS NULL AND state = $2 {order}"
    )
}

/// `get_active_firing_for_group`: `$1` monitor, `$2` `unhealthy`, `$3` the dimensions (`jsonb`
/// equality), `$4` the limit 1.
pub(crate) fn active_firing_for_group(s: &Tables) -> String {
    let columns = firing_columns(s);
    format!(
        "SELECT {columns} FROM {s}.monitor_firings \
         WHERE monitor_id = $1 AND ended_at IS NULL AND state != $2 AND group_dimensions = $3 \
         ORDER BY started_at DESC LIMIT $4"
    )
}

/// `session.get` / `session.refresh` / the writers' read-back after their commit: `$1` firing.
pub(crate) fn firing_by_id(s: &Tables) -> String {
    let columns = firing_columns(s);
    format!("SELECT {columns} FROM {s}.monitor_firings WHERE id = $1")
}

/// `was_announced`: `$1` monitor, `$2` firing, `$3` `%:firing`, `$4` the limit 1.
pub(crate) fn was_announced(s: &str) -> String {
    format!(
        "SELECT id FROM {s}.monitor_notifications \
         WHERE monitor_id = $1 AND firing_id = $2 AND receiver_key LIKE $3 LIMIT $4"
    )
}

/// `find_closed_announced_unresolved` with a monitor (`_closed_announced_unresolved_stmt`): `$1`
/// monitor, `$2`/`$3` the close window, `$4` the limit.
pub(crate) fn closed_announced_unresolved(s: &Tables) -> String {
    let owner = s.part(Part::FiringOwnerColumn);
    format!(
        "SELECT DISTINCT f.id, f.monitor_id, f.state, f.started_at, f.ended_at, f.query_value, \
         f.evaluation_details, f.group_dimensions, f.fingerprint, {owner}f.created_at, f.updated_at \
         FROM {s}.monitor_firings AS f \
         JOIN {s}.monitor_notifications AS a ON a.firing_id = f.id AND a.receiver_key LIKE '%:firing' \
         AND a.monitor_id = $1 \
         LEFT OUTER JOIN {s}.monitor_notifications AS r ON r.firing_id = f.id \
         AND r.receiver_type = a.receiver_type \
         AND r.receiver_key = (regexp_replace(a.receiver_key, ':firing$', '') || ':resolved') AND r.monitor_id = $1 \
         WHERE f.state IN ('resolved', 'expired') AND f.ended_at IS NOT NULL AND f.ended_at > $2 \
         AND f.ended_at <= $3 AND r.id IS NULL AND NOT (f.evaluation_details ? 'each_new_row') \
         AND f.monitor_id = $1 ORDER BY f.ended_at ASC LIMIT $4"
    )
}

/// `ObservationRepository.encoding_version`: `$1` owner (one installation's table holds one row, and
/// `$1` is bound but unused).
pub(crate) fn encoding_version(s: &Tables) -> String {
    let owner = s.part(Part::EncodingFilter);
    format!("SELECT version FROM {s}.observation_encoding_versions{owner}")
}

/// `ObservationRepository.list_encodings`: `$1` owner (bound but unused on one installation's tables).
pub(crate) fn encodings(s: &Tables) -> String {
    let owner = s.part(Part::EncodingFilter);
    format!(
        "SELECT encoding_id, definition_json FROM {s}.observation_encodings{owner} \
         ORDER BY encoding_id"
    )
}

/// `MonitorRepository.anomaly_bands`: the bands of one document version, in no order.
/// `$1` monitor, `$2` version.
pub(crate) fn anomaly_bands(s: &Tables) -> String {
    let owner = s.part(Part::OwnerColumn);
    format!(
        "SELECT monitor_id, group_key, slot, monitor_version, center, spread, model, samples, trained_at, \
         {owner}created_at, updated_at FROM {s}.monitor_anomaly_bands \
         WHERE monitor_id = $1 AND monitor_version = $2"
    )
}

/// `MonitorRepository.row_cursor` (`session.get`): `$1` monitor.
pub(crate) fn row_cursor(s: &Tables) -> String {
    let owner = s.part(Part::OwnerColumn);
    format!(
        "SELECT monitor_id, ingested_at_us, row_hash, {owner}created_at, updated_at \
         FROM {s}.monitor_row_cursors WHERE monitor_id = $1"
    )
}

/// `save_row_batch`'s first cursor: `$1` monitor, `$2` micros, `$3` row hash, `$4` owner (bound but
/// unused on one installation's tables), `$5` the machine's clock (`created_at`, `updated_at`). A cursor
/// already stored meanwhile returns nothing.
pub(crate) fn insert_row_cursor(s: &Tables) -> String {
    let (column, value) = (s.part(Part::OwnerColumn), s.part(Part::CursorOwner));
    format!(
        "INSERT INTO {s}.monitor_row_cursors (monitor_id, ingested_at_us, row_hash, {column}created_at, \
         updated_at) VALUES ($1, $2, $3, {value}$5, $5) ON CONFLICT (monitor_id) DO NOTHING RETURNING monitor_id"
    )
}

/// `save_row_batch`'s compare-and-set: `$1` micros, `$2` row hash, `$3` the machine's clock, `$4`
/// monitor, `$5`/`$6` the cursor this check read. A cursor moved meanwhile returns nothing.
pub(crate) fn move_row_cursor(s: &str) -> String {
    format!(
        "UPDATE {s}.monitor_row_cursors SET ingested_at_us = $1, row_hash = $2, updated_at = $3 \
         WHERE monitor_id = $4 AND ingested_at_us = $5 AND row_hash IS NOT DISTINCT FROM $6 \
         RETURNING monitor_id"
    )
}

// ---- the state writers --------------------------------------------------------------------------

/// The ORM's `INSERT` of a `MonitorFiringEntity`: every column, `$1`..`$12` in this order (`$10`, the
/// owner, bound but unused on one installation's tables).
pub(crate) fn insert_firing(s: &Tables) -> String {
    let (column, value) = (s.part(Part::OwnerColumn), s.part(Part::FiringOwner));
    format!(
        "INSERT INTO {s}.monitor_firings (id, monitor_id, state, started_at, ended_at, query_value, \
         evaluation_details, group_dimensions, fingerprint, {column}created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, {value}$11, $12)"
    )
}

/// Which `monitors` row a state writer's monitor update names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MonitorRow {
    /// `WHERE id = $3` (`create_firing_with_monitor_state`).
    ById,
    /// Require `WHERE id = $3 AND deleted_at IS NULL` for a metadata-only update.
    Live,
    /// `WHERE id IN (SELECT monitor_id FROM monitor_firings WHERE id = $3)` (the closes, the flip,
    /// the hold's patch).
    OfFiring,
}

/// The combined writers' monitor update: `$1` state, `$2` the check's point (`last_evaluated_at`
/// never moves back; `updated_at`), `$3` the monitor or firing. `next_eval_at` is assigned to itself,
/// as `scheduled_next_eval_at` leaves it on the evaluator: only the last write-back moves it.
pub(crate) fn update_monitor_state(s: &str, row: MonitorRow) -> String {
    let filter = match row {
        MonitorRow::ById => "id = $3".to_string(),
        MonitorRow::Live => "id = $3 AND deleted_at IS NULL".to_string(),
        MonitorRow::OfFiring => {
            format!("id IN (SELECT monitor_id FROM {s}.monitor_firings WHERE id = $3)")
        }
    };
    format!(
        "UPDATE {s}.monitors SET current_state = $1, next_eval_at = next_eval_at, \
         last_evaluated_at = greatest(last_evaluated_at, $2), updated_at = $2 WHERE {filter}"
    )
}

/// The closes (`close_firing_with_monitor_state`, `close_firing_only`, `close_firing`): `$1` the
/// terminal state, `$2` `ended_at`, `$3` `updated_at`, `$4` firing, and with a patch `$5`, merged at
/// the top level (`_evaluation_details_merge`). Only an open row closes.
pub(crate) fn close_firing(s: &str, with_patch: bool) -> String {
    let patch = if with_patch {
        "evaluation_details = (coalesce(evaluation_details, '{}'::jsonb) || $5), "
    } else {
        ""
    };
    format!(
        "UPDATE {s}.monitor_firings SET state = $1, ended_at = $2, {patch}updated_at = $3 \
         WHERE id = $4 AND ended_at IS NULL"
    )
}

/// The pending-to-firing flip: `$1` `firing`, `$2` `query_value`, `$3` `updated_at`, `$4` firing,
/// `$5` `pending`. Only a row still pending and open flips.
pub(crate) fn flip_pending(s: &str) -> String {
    format!(
        "UPDATE {s}.monitor_firings SET state = $1, query_value = $2, updated_at = $3 \
         WHERE id = $4 AND state = $5 AND ended_at IS NULL"
    )
}

/// `patch_open_firing_details[_with_monitor_state]`: `$1` the patch, `$2` `updated_at`, `$3` firing.
pub(crate) fn patch_open_firing(s: &str) -> String {
    format!(
        "UPDATE {s}.monitor_firings SET evaluation_details = (coalesce(evaluation_details, '{{}}'::jsonb) || $1), \
         updated_at = $2 WHERE id = $3 AND ended_at IS NULL"
    )
}

/// `_mark_no_data_range_triggered`'s write: the whole merged document, `updated_at` from the
/// column's `onupdate` (`now()`). `$1` the document, `$2` firing.
pub(crate) fn set_firing_details(s: &str) -> String {
    format!(
        "UPDATE {s}.monitor_firings SET evaluation_details = $1, updated_at = now() WHERE id = $2"
    )
}

/// `record_failed_check`'s count: `$1` the error (4,000 characters), `$2` the evaluation id, `$3` the
/// kept window (`$[last - 31 to last]`, bound, never spliced), `$4` monitor. A check already counted,
/// or a deleted monitor, matches nothing.
pub(crate) fn count_failed_check(s: &str) -> String {
    format!(
        "UPDATE {s}.monitors SET failed_checks_in_a_row = (failed_checks_in_a_row + 1), last_check_error = $1, \
         counted_check_ids = jsonb_path_query_array(coalesce(counted_check_ids, '[]'::jsonb) || to_jsonb(CAST($2 AS text)), \
         CAST($3 AS jsonpath)), updated_at = now() \
         WHERE id = $4 AND deleted_at IS NULL AND NOT (coalesce(counted_check_ids, '[]'::jsonb) ? $2) \
         RETURNING failed_checks_in_a_row, unhealthy_since"
    )
}

/// The episode's `unhealthy_since`: `$1` its start, `$2` monitor.
pub(crate) fn set_unhealthy_since(s: &str) -> String {
    format!("UPDATE {s}.monitors SET unhealthy_since = $1, updated_at = now() WHERE id = $2")
}

/// `clear_failed_checks`: `$1` monitor.
pub(crate) fn clear_failed_checks(s: &str) -> String {
    format!(
        "UPDATE {s}.monitors SET failed_checks_in_a_row = 0, last_check_error = NULL, unhealthy_since = NULL, \
         updated_at = now() WHERE id = $1 AND (failed_checks_in_a_row != 0 OR unhealthy_since IS NOT NULL)"
    )
}

// ---- delivery rows ------------------------------------------------------------------------------

/// `owe_resolution`: is the close's all-clear owed? `$1` monitor, `$2` firing, `$3` `%:firing`, `$4`
/// `pending`.
pub(crate) fn resolution_owed(s: &str) -> String {
    format!(
        "SELECT (EXISTS (SELECT * FROM {s}.monitor_notifications WHERE monitor_id = $1 AND firing_id = $2 \
         AND receiver_key LIKE $3)) OR (EXISTS (SELECT * FROM {s}.monitor_delivery WHERE firing_id = $2 \
         AND status = $4)) AS owed"
    )
}

// ---- the latest-outcome record ------------------------------------------------------------------

/// `record_evaluation_outcome`'s read: the monitor (locked) if this revision still holds it, and its
/// record without `service_projection`. `$1` monitor, `$2` owner (bound but unused on one
/// installation's tables), `$3` revision.
pub(crate) fn outcome_prior(s: &Tables) -> String {
    let owner = s.part(Part::OutcomeFilter);
    format!(
        "SELECT m.group_expiry_seconds, o.monitor_id AS outcome_monitor_id, \
         o.evaluation_revision::text AS evaluation_revision, o.check_at, o.groups, o.absent_groups, \
         o.absent_overflow_at, o.last_success_at \
         FROM {s}.monitors AS m LEFT OUTER JOIN {s}.monitor_evaluation_outcomes AS o ON o.monitor_id = m.id \
         WHERE m.id = $1{owner} AND m.enabled IS true AND m.deleted_at IS NULL \
         AND m.evaluation_revision IS NOT DISTINCT FROM CAST($3 AS uuid) FOR UPDATE OF m"
    )
}

/// The record's upsert; the update sets what the insert does but `monitor_id` and the owner
/// (`created_at` keeps its first insert's default). `$1`..`$14` in the insert's column order (`$13`, the
/// owner, bound but unused on one installation's tables).
pub(crate) fn upsert_outcome(s: &Tables) -> String {
    let (column, value) = (s.part(Part::OwnerColumn), s.part(Part::OutcomeOwner));
    format!(
        "INSERT INTO {s}.monitor_evaluation_outcomes (monitor_id, evaluation_revision, check_at, evaluated_at, \
         completed_at, status, limitations, last_success_at, groups, absent_groups, absent_overflow_at, \
         service_projection, {column}updated_at) \
         VALUES ($1, CAST($2 AS uuid), $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, {value}$14) \
         ON CONFLICT (monitor_id) DO UPDATE SET evaluation_revision = excluded.evaluation_revision, \
         check_at = excluded.check_at, evaluated_at = excluded.evaluated_at, completed_at = excluded.completed_at, \
         status = excluded.status, limitations = excluded.limitations, last_success_at = excluded.last_success_at, \
         groups = excluded.groups, absent_groups = excluded.absent_groups, \
         absent_overflow_at = excluded.absent_overflow_at, service_projection = excluded.service_projection, \
         updated_at = excluded.updated_at"
    )
}
