use std::collections::{BTreeSet, HashMap, HashSet};

use uuid::Uuid;

use crate::clock::Wall;

/// A lease's token (`monitors.lease_token`, `monitor_delivery.lease_token`: `gen_random_uuid()`).
pub type LeaseToken = Uuid;

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedCheck {
    pub monitor_id: String,
    /// `next_eval_at` when claimed: the check's due point.
    pub due_at: Wall,
    pub retry_eval_at: Option<Wall>,
    pub lease_token: LeaseToken,
    pub lease_until: Wall,
    pub attempts: i32,
    /// The previous lease on this row ran out with its check unfinished (a replica died or
    /// stalled). A graceful release clears `claimed_at`, so it never counts.
    pub lease_expired: bool,
    pub cadence_seconds: Option<i32>,
    pub last_evaluated_at: Option<Wall>,
    /// The monitor reads polled cloud metrics and the poll never read this point.
    pub poll_overdue: bool,
}

/// A monitor that is due but waits for the telemetry watermark.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldPoint {
    pub monitor_id: String,
    pub due_at: Wall,
    /// It waits for the hosted cloud metric poll, not (only) for the collector.
    pub waits_for_poll: bool,
}

/// How far the hosted cloud metric poll has got in one context, for a claim. See
/// `PolledHold` in the Python repository for what each field means to the claim statement.
#[derive(Clone, Debug, PartialEq)]
pub struct PolledHold {
    /// A POSIX regular expression over the monitor's definition as text.
    pub pattern: String,
    /// Every pulled scope's points are read and stored before here; `None` when that is not known.
    pub stored_through: Option<Wall>,
    /// Every pulled scope has written the minutes before here; `None` when the evaluator can't say.
    pub read_through: Option<Wall>,
    /// Due points `start <= point < end` the poll will never read.
    pub unread: Vec<(Wall, Wall)>,
    pub landing_seconds: f64,
    pub bound_seconds: f64,
}

/// One pulled scope's cursor, as its row states it.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeCursor {
    pub row_id: String,
    pub provider: String,
    pub scope_id: String,
    pub region: String,
    /// `polled_through`: every read of the scope was written up to here.
    pub read_through: Wall,
    /// `updated_at`, by the database clock: the row's last write.
    pub written_by: Wall,
    /// The minutes the poll passed over, never to read them (`passed_over`), `[start, end)` each.
    pub passed_over: Vec<(Wall, Wall)>,
}

/// One context's pulled scopes that have something to pull.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PollReading {
    pub scopes: Vec<ScopeCursor>,
}

impl PollReading {
    /// The clouds that have a pulled scope.
    pub fn providers(&self) -> BTreeSet<String> {
        self.scopes
            .iter()
            .map(|scope| scope.provider.clone())
            .collect()
    }

    /// The earliest cursor: every pulled scope has written up to here.
    pub fn read_through(&self) -> Option<Wall> {
        self.scopes.iter().map(|scope| scope.read_through).min()
    }
}

/// Poll progress per context. A context in neither has no poll state; one in `failed`
/// couldn't be read, which is never "no poll state".
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PollProgressProbe {
    pub readings: HashMap<String, PollReading>,
    pub failed: HashSet<String>,
}

/// One claim in one context.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimRound {
    pub claimed: Vec<ClaimedCheck>,
    /// When the context's earliest unleased monitor becomes claimable; `None` when it has none.
    /// At or before `db_now`: more is due than this claim took.
    pub next_due_at: Option<Wall>,
    pub held: Vec<HeldPoint>,
    pub held_count: i64,
    /// False when the switch no longer names this evaluator: nothing is claimed here.
    pub on_evaluator: bool,
    /// The database clock when the claim ran.
    pub db_now: Option<Wall>,
    /// The live check leases a real claim counted under the context's claim lock before it leased
    /// any new ones. A count above the cap is a breach. `None` for a probe (counted unlocked).
    pub live_leases: Option<i64>,
}

impl ClaimRound {
    /// A round that claimed nothing and found nothing due.
    pub fn empty(db_now: Wall) -> Self {
        Self {
            claimed: Vec::new(),
            next_due_at: None,
            held: Vec::new(),
            held_count: 0,
            on_evaluator: true,
            db_now: Some(db_now),
            live_leases: None,
        }
    }
}

/// How a check ended, for the last write-back transaction.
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
            Self::Completed => "completed",
            Self::CompletedRetry => "completed_retry",
            Self::RetryScheduled => "retry_scheduled",
            Self::Skipped => "skipped",
            Self::LifecycleRefused => "lifecycle_refused",
            Self::Dropped => "dropped",
            Self::HorizonSkipped => "horizon_skipped",
        }
    }
}

/// Why the fence refused a check's write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceRefusal {
    /// The switch no longer names this evaluator.
    PipelineMoved,
    /// The token's lease expired or another replica took it.
    LeaseLost,
}

impl FenceRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PipelineMoved => "pipeline_moved",
            Self::LeaseLost => "lease_lost",
        }
    }
}

/// The last write-back transaction.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct WriteBackResult {
    pub refusal: Option<FenceRefusal>,
    /// The monitor's due time after it.
    pub next_eval_at: Option<Wall>,
    /// Rows this transaction wrote.
    pub delivery_ids: Vec<String>,
    /// The database clock when it committed.
    pub db_now: Option<Wall>,
}

/// `monitor_delivery.action`.
pub const DELIVERY_ACTION_FIRING: &str = "DISPATCH_FIRING";
pub const DELIVERY_ACTION_RESOLVED: &str = "DISPATCH_RESOLVED";
pub const DELIVERY_ACTION_REPEAT: &str = "DISPATCH_REPEAT";

/// `monitor_delivery.status` values a delivery finishes with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    Exhausted,
    Dropped,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Exhausted => "exhausted",
            Self::Dropped => "dropped",
        }
    }
}

/// One delivery row to write in a transition's own transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryIntent {
    pub monitor_id: String,
    pub firing_id: String,
    pub action: String,
    /// A repeat offered by a check: written only when one is due (see the Python class).
    pub repeat_receivers: Option<i32>,
    pub repeat_interval_seconds: Option<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedDelivery {
    pub id: String,
    pub monitor_id: String,
    pub firing_id: String,
    pub action: String,
    pub attempts: i32,
    pub lease_token: LeaseToken,
    pub lease_until: Wall,
    pub created_at: Wall,
    /// The previous attempt's lease ran out before it recorded an outcome: its send may have landed.
    pub uncertain: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LateMonitor {
    pub monitor_id: String,
    pub due_at: Wall,
    pub late_seconds: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StaleMonitor {
    pub monitor_id: String,
    pub since: Wall,
    pub stale_seconds: f64,
}

/// One context's late, stale, lease, catch-up and delivery figures.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct EvaluationHealth {
    pub late: Vec<LateMonitor>,
    pub stale: Vec<StaleMonitor>,
    /// Age of the oldest live check lease's claim; 0 when none.
    pub oldest_lease_seconds: f64,
    /// Missed grid points still to check.
    pub catch_up_points: i64,
    /// How far behind the most-behind monitor is; 0 when none.
    pub oldest_catch_up_seconds: f64,
    /// Due, waiting for the telemetry watermark ("data delayed").
    pub held: i64,
    pub deliveries_pending: i64,
    /// 0 when none.
    pub oldest_pending_delivery_seconds: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedJob {
    pub name: String,
    pub lease_token: LeaseToken,
    pub lease_until: Wall,
}
