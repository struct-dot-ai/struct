//! Evaluator repository types and scheduling arithmetic. [`write_back_due`] computes the final
//! write-back's `next_eval_at` for tests and the in-memory store using exact microseconds to
//! match PostgreSQL `numeric`.

use struct_ql::Timestamp;

/// A lease is 60 s unless renewed.
pub const LEASE_SECONDS: i64 = 60;
/// Points older than this are skipped, not checked.
pub const CATCH_UP_HORIZON_SECONDS: i64 = 24 * 3600;
/// How long to wait before rechecking a monitor after a lifecycle refusal.
pub const LIFECYCLE_RECHECK_SECONDS: i64 = 60;

/// `WriteBackOutcome`: how a check ended, for the last write-back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteBackOutcome {
    Completed,
    CompletedRetry,
    RetryScheduled,
    Skipped,
    LifecycleRefused,
    Dropped,
    HorizonSkipped,
}

impl WriteBackOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            WriteBackOutcome::Completed => "completed",
            WriteBackOutcome::CompletedRetry => "completed_retry",
            WriteBackOutcome::RetryScheduled => "retry_scheduled",
            WriteBackOutcome::Skipped => "skipped",
            WriteBackOutcome::LifecycleRefused => "lifecycle_refused",
            WriteBackOutcome::Dropped => "dropped",
            WriteBackOutcome::HorizonSkipped => "horizon_skipped",
        }
    }
}

/// `ClaimedCheck`: one leased monitor, as the claim returned it.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedCheck {
    pub monitor_id: String,
    /// `next_eval_at` when claimed: the check's due point.
    pub due_at: Timestamp,
    pub retry_eval_at: Option<Timestamp>,
    pub lease_token: String,
    pub lease_until: Timestamp,
    pub attempts: i64,
    /// The previous lease ran out with its check unfinished.
    pub lease_expired: bool,
    pub cadence_seconds: Option<i64>,
    pub last_evaluated_at: Option<Timestamp>,
    /// The cloud metric poll never read this point.
    pub poll_overdue: bool,
}

/// `DeliveryIntent`: one delivery row to write. `id` is the row's id if it is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryIntent {
    pub id: String,
    pub monitor_id: String,
    pub firing_id: String,
    pub action: String,
    /// A repeat is written only when one is due: fewer `:firing` ledger rows than this.
    pub repeat_receivers: Option<i64>,
    /// ... or the stalest send at least this old (None: never, for a message sent once per receiver).
    pub repeat_interval_seconds: Option<i64>,
}

const MICROS: i128 = 1_000_000;

/// `t + micros`, saturating at the type's range.
pub fn add_micros(t: Timestamp, micros: i128) -> Timestamp {
    let total = i128::from(t.unix_micros()).saturating_add(micros);
    let clamped = i64::try_from(total).unwrap_or(if total < 0 { i64::MIN } else { i64::MAX });
    Timestamp::from_unix_micros(clamped).unwrap_or(t)
}

/// `a - b` in microseconds.
pub fn micros_between(a: Timestamp, b: Timestamp) -> i128 {
    i128::from(a.unix_micros()) - i128::from(b.unix_micros())
}

fn ceil_div(a: i128, b: i128) -> i128 {
    let q = a.div_euclid(b);
    if a.rem_euclid(b) == 0 {
        q
    } else {
        q + 1
    }
}

/// `next_grid_point`: `base + step × (max(floor((now − base) / step), 0) + 1)`.
pub fn next_grid_point(base: Timestamp, cadence_seconds: i64, now: Timestamp) -> Timestamp {
    let step = i128::from(cadence_seconds.max(1)) * MICROS;
    let points = micros_between(now, base).div_euclid(step).max(0) + 1;
    add_micros(base, step * points)
}

/// `next_catch_up_point`: `base + step × max(ceil((now − horizon − base) / step), 1)`.
pub fn next_catch_up_point(
    base: Timestamp,
    cadence_seconds: i64,
    horizon_seconds: i64,
    now: Timestamp,
) -> Timestamp {
    let step = i128::from(cadence_seconds.max(1)) * MICROS;
    let behind = micros_between(now, base) - i128::from(horizon_seconds) * MICROS;
    let points = ceil_div(behind, step).max(1);
    add_micros(base, step * points)
}

/// The monitor row's scheduling columns as the fence locked them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DueRow {
    pub next_eval_at: Timestamp,
    pub retry_eval_at: Option<Timestamp>,
    pub cadence_seconds: i64,
}

/// The `next_eval_at` the last write-back leaves (`write_back_values`): moved only while it still
/// equals `claimed_due`.
pub fn write_back_due(
    outcome: WriteBackOutcome,
    row: &DueRow,
    claimed_due: Timestamp,
    db_now: Timestamp,
    catch_up_horizon_seconds: Option<i64>,
    retry_delay_seconds: Option<i64>,
) -> Timestamp {
    if row.next_eval_at != claimed_due {
        return row.next_eval_at;
    }
    let retry_base = row.retry_eval_at.unwrap_or(row.next_eval_at);
    match outcome {
        WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry => {
            let base = if outcome == WriteBackOutcome::Completed {
                row.next_eval_at
            } else {
                retry_base
            };
            match catch_up_horizon_seconds {
                None => next_grid_point(base, row.cadence_seconds, db_now),
                Some(h) => next_catch_up_point(base, row.cadence_seconds, h, db_now),
            }
        }
        WriteBackOutcome::RetryScheduled => add_micros(
            db_now,
            i128::from(retry_delay_seconds.unwrap_or(0)) * MICROS,
        ),
        WriteBackOutcome::Skipped => next_grid_point(row.next_eval_at, row.cadence_seconds, db_now),
        WriteBackOutcome::LifecycleRefused => {
            add_micros(db_now, i128::from(LIFECYCLE_RECHECK_SECONDS) * MICROS)
        }
        WriteBackOutcome::HorizonSkipped => next_catch_up_point(
            retry_base,
            row.cadence_seconds,
            catch_up_horizon_seconds.unwrap_or(CATCH_UP_HORIZON_SECONDS),
            db_now,
        ),
        WriteBackOutcome::Dropped => row.next_eval_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Timestamp {
        Timestamp::parse_iso(text).unwrap()
    }

    #[test]
    fn the_write_back_steps_on_the_grid_as_the_domain_page_says() {
        // A 60 s monitor due at 14:00:00 whose check finished at 14:02:05: the next point after now.
        let row = DueRow {
            next_eval_at: t("2026-11-10T14:00:00Z"),
            retry_eval_at: None,
            cadence_seconds: 60,
        };
        let now = t("2026-11-10T14:02:05Z");
        assert_eq!(
            write_back_due(
                WriteBackOutcome::Completed,
                &row,
                row.next_eval_at,
                now,
                None,
                None
            ),
            t("2026-11-10T14:03:00Z")
        );
        // Catching up: the next point after the checked one.
        assert_eq!(
            write_back_due(
                WriteBackOutcome::Completed,
                &row,
                row.next_eval_at,
                now,
                Some(86_400),
                None
            ),
            t("2026-11-10T14:01:00Z")
        );
        // A retry 60 s on, by the database clock.
        assert_eq!(
            write_back_due(
                WriteBackOutcome::RetryScheduled,
                &row,
                row.next_eval_at,
                now,
                None,
                Some(60)
            ),
            t("2026-11-10T14:03:05Z")
        );
        // An edit since the claim wins.
        assert_eq!(
            write_back_due(
                WriteBackOutcome::Completed,
                &row,
                t("2026-11-10T13:59:00Z"),
                now,
                None,
                None
            ),
            row.next_eval_at
        );
        // Older than the horizon: the first point inside it.
        let old = DueRow {
            next_eval_at: t("2026-11-08T14:00:00Z"),
            retry_eval_at: None,
            cadence_seconds: 300,
        };
        assert_eq!(
            write_back_due(
                WriteBackOutcome::HorizonSkipped,
                &old,
                old.next_eval_at,
                t("2026-11-10T14:02:05Z"),
                None,
                None
            ),
            t("2026-11-09T14:05:00Z")
        );
    }
}
