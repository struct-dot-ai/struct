//! Statements for one installation. Bind every position, even when the text skips it.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Run,
    Job,
    Store,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Caller,
    Null,
    Int4(i32),
    Float8(f64),
    Text(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    Declared,
    Text,
    Int,
    Float,
    Time,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Parameter {
    /// One-based position. A caller value is supplied at this same position.
    pub position: usize,
    /// Contract type. A store may bind text for a cast, including a null.
    pub pg_type: &'static str,
    pub binding: Binding,
    pub value: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: &'static str,
    pub pg_type: &'static str,
}

#[derive(Debug)]
pub struct Statement {
    pub name: &'static str,
    pub form: Form,
    pub parameters: &'static [Parameter],
    pub columns: &'static [Column],
    parts: &'static [&'static str],
}

impl Statement {
    /// Supply an unquoted schema name. Values are never interpolated.
    pub fn render(&self, schema: &str) -> Result<String, &'static str> {
        if schema.is_empty() || schema.len() > 63 || schema.contains('\0') {
            return Err("a schema name must be 1 to 63 bytes without NUL");
        }
        let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
        Ok(self.parts.join(&quoted))
    }
}

pub static STATEMENTS: [Statement; 43] = [
    include!("run_claim_deliveries.rs"),
    include!("run_claim_deliveries_ids.rs"),
    include!("job_claim_job.rs"),
    include!("run_claim_lock.rs"),
    include!("run_claim_lock_shared.rs"),
    include!("run_claim_round.rs"),
    include!("run_close_stale_pending.rs"),
    include!("run_delete_finished_deliveries.rs"),
    include!("run_delete_old_firings.rs"),
    include!("run_delete_old_notifications.rs"),
    include!("run_find_orphaned_all_clears.rs"),
    include!("run_finish_delivery.rs"),
    include!("job_finish_job.rs"),
    include!("run_health_totals.rs"),
    include!("run_insert_delivery.rs"),
    include!("run_late.rs"),
    include!("run_live_check_leases.rs"),
    include!("run_release.rs"),
    include!("run_release_delivery_sent.rs"),
    include!("run_release_delivery_unsent.rs"),
    include!("job_release_job.rs"),
    include!("run_renew_checks.rs"),
    include!("run_renew_deliveries.rs"),
    include!("job_renew_job.rs"),
    include!("run_retry_delivery.rs"),
    include!("run_stale.rs"),
    include!("store_write_guard_lock.rs"),
    include!("store_fence.rs"),
    include!("store_insert_delivery.rs"),
    include!("store_insert_delivery_repeat.rs"),
    include!("store_insert_delivery_repeat_receivers.rs"),
    include!("store_insert_delivery_repeat_interval.rs"),
    include!("store_release.rs"),
    include!("store_write_back_completed.rs"),
    include!("store_write_back_completed_horizon.rs"),
    include!("store_write_back_completed_retry.rs"),
    include!("store_write_back_completed_retry_horizon.rs"),
    include!("store_write_back_skipped.rs"),
    include!("store_write_back_horizon_skipped_horizon.rs"),
    include!("store_write_back_retry_scheduled.rs"),
    include!("store_write_back_lifecycle_refused.rs"),
    include!("store_write_back_dropped.rs"),
    include!("store_page_unattempted_or_sending.rs"),
];
