//! PostgreSQL operations and typed outcomes for a single monitor check. The in-memory store
//! models the same behavior.
//!
//! A store is bound to one installation's tables, so no method names an installation: a caller with
//! several makes a store for each, and a check runs on the store of the installation it claimed in.
//!
//! Every writer takes the check's [`Fence`] and starts its transaction with it
//! (`fence_check_statement`). Where a pipeline switch is configured, first lock its row `FOR SHARE`:
//! it must name `fence.pipeline`, else [`FenceRefusal::PipelineMoved`]. With no switch or a matching
//! pipeline, the monitor row `FOR UPDATE` must hold `fence.token`'s live lease, else
//! [`FenceRefusal::LeaseLost`]. A refused writer rolls back and returns [`StoreError::Fenced`].
//! No writer moves `next_eval_at`; [`MonitorStore::finish_check`] does.
//!
//! Methods return `impl Future + Send`.

use std::future::Future;

use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::model::{Firing, Monitor, Silence};
use crate::monitor_evaluation_outcomes::EvaluationObservation;
use crate::monitor_evaluator_repository::{DeliveryIntent, WriteBackOutcome};

/// The check's lease, which every writer's fence checks on its store's installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fence {
    pub monitor_id: String,
    /// The claim's `lease_token` (a UUID, as text).
    pub token: String,
    /// Pipeline label, either `evaluator` or `evaluator_rust`.
    pub pipeline: String,
}

/// `FenceRefusal`: why the fence refused a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceRefusal {
    /// The switch row no longer names this pipeline or is missing.
    PipelineMoved,
    /// The lease expired or another replica holds the monitor.
    LeaseLost,
}

impl FenceRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            FenceRefusal::PipelineMoved => "pipeline_moved",
            FenceRefusal::LeaseLost => "lease_lost",
        }
    }
}

/// How a store call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The fence refused the write; the transaction rolled back.
    Fenced(FenceRefusal),
    /// Other database or connection errors fail the check.
    Database(String),
}

impl StoreError {
    /// What the store said: the driver's text, or the fence's refusal.
    pub fn text(&self) -> &str {
        match self {
            StoreError::Fenced(refusal) => refusal.as_str(),
            StoreError::Database(text) => text,
        }
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckLifecycle {
    Active,
    Unavailable,
    Paused,
}

/// Why the write guard wasn't taken (`grouping_write_guard`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardError {
    /// Another holder has the advisory lock, or no connection was free (`MonitorGroupingBusy`).
    Busy,
    /// The switch row names another pipeline (`MonitorPipelineMoved`), with the state it names.
    PipelineMoved(String),
    Database(String),
}

/// The in-memory store's [`MonitorStore::Guard`]: which guard it holds for which monitor of its
/// installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteGuard {
    pub monitor_id: String,
    /// The store's own handle for the guard's transaction.
    pub handle: u64,
}

/// The delivery row a writing transaction owes (`owe_delivery`, `owe_resolution`), with the id it
/// would get. [`crate::host::Host::new_uuid`] supplies IDs before insertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owed {
    /// Nothing, and no commit line.
    Nothing,
    /// A page: the commit opens a firing in a paging state or flips one to `firing`. With an id,
    /// insert its `DISPATCH_FIRING` row (`ON CONFLICT DO NOTHING`); without (silenced) none. The commit
    /// line is the page's either way.
    Page { delivery_id: Option<String> },
    /// A close: insert `DISPATCH_RESOLVED` when it is owed (a `:firing` ledger row of the firing, or a
    /// pending delivery row of it). `all_clear` gives the close its commit line, owed or not.
    Resolution {
        delivery_id: String,
        all_clear: bool,
    },
    /// A close that owes no row of its own but is an all-clear (a change to each-new-row mode).
    AllClearLine,
}

/// A writing transaction's result once it committed: its value, the delivery ids it wrote, and
/// whether it owed a delivery row.
#[derive(Clone, Debug, PartialEq)]
pub struct Committed<T> {
    pub value: T,
    pub delivery_ids: Vec<String>,
    /// The transaction owed a page or all-clear row (`owe_delivery`'s `action`): a page with an id,
    /// or a close whose all-clear its own query found owed. If `row_owed` is true but `delivery_ids`
    /// is empty, the check logs and counts a missing delivery row.
    pub row_owed: bool,
}

impl<T> Committed<T> {
    /// A commit whose rows are `delivery_ids`, each one it owed (none: it owed none).
    pub fn new(value: T, delivery_ids: Vec<String>) -> Committed<T> {
        Committed::owing(value, false, delivery_ids)
    }

    /// A commit that owed a delivery row (`row_owed`) and wrote `delivery_ids`. A store that keeps the
    /// row with its transition returns an owed row's id unless the unique index already held the
    /// firing's row of that action.
    pub fn owing(value: T, row_owed: bool, delivery_ids: Vec<String>) -> Committed<T> {
        Committed {
            row_owed: row_owed || !delivery_ids.is_empty(),
            value,
            delivery_ids,
        }
    }
}

/// A firing's page a check waits for ([`MonitorStore::page_pending`]): its `DISPATCH_FIRING` row is
/// still `pending` and either no attempt took it (`attempts` 0: never claimed, or handed back unsent)
/// or an attempt holds it under a lease that hasn't ended (a send under way, the first or a later one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PagePending {
    pub firing_id: String,
    /// The page's delivery row.
    pub delivery_id: String,
    /// The replica whose live lease holds the row (a send under way there); none: no attempt holds it.
    pub sender: Option<String>,
}

/// What a store read of a firing's page found ([`MonitorStore::page_pending`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageRead {
    /// No page of the firing is unattempted or being sent: none was written, or no attempt holds it
    /// now (finished, retried later, or its lease ran out).
    NotPending,
    /// The page is unattempted or being sent.
    Pending(PagePending),
    /// The read's budget ran out before the store could tell: no connection in time, or the statement
    /// cancelled at its timeout. The wait's bound, not a database failure.
    OutOfTime,
}

/// The last write-back's inputs (`MonitorEvaluatorRepository.finish_check`).
#[derive(Clone, Debug, PartialEq)]
pub struct FinishCheck {
    pub claimed_due: Timestamp,
    pub outcome: WriteBackOutcome,
    /// Rows owed by transitions that committed nothing (repeats, re-offers, re-driven all-clears).
    pub intents: Vec<DeliveryIntent>,
    /// The completion time (`COMPLETED`, `COMPLETED_RETRY`).
    pub evaluated_at: Option<Timestamp>,
    /// The checked point (`RETRY_SCHEDULED`'s `retry_eval_at`, and the outcome record's `check_at`).
    pub check_at: Option<Timestamp>,
    pub retry_delay_seconds: Option<i64>,
    pub catch_up_horizon_seconds: Option<i64>,
    /// Firings to insert as they are (the gap marker).
    pub extra_rows: Vec<Firing>,
    pub observation: Option<EvaluationObservation>,
    pub evaluation_revision: Option<String>,
}

impl FinishCheck {
    /// A write-back that records nothing but the outcome's due time and the cleared lease.
    pub fn bare(claimed_due: Timestamp, outcome: WriteBackOutcome) -> FinishCheck {
        FinishCheck {
            claimed_due,
            outcome,
            intents: Vec::new(),
            evaluated_at: None,
            check_at: None,
            retry_delay_seconds: None,
            catch_up_horizon_seconds: None,
            extra_rows: Vec::new(),
            observation: None,
            evaluation_revision: None,
        }
    }
}

/// `WriteBackResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct WriteBackResult {
    /// The fence's refusal: nothing was written.
    pub refusal: Option<FenceRefusal>,
    pub next_eval_at: Option<Timestamp>,
    /// The delivery rows this transaction wrote.
    pub delivery_ids: Vec<String>,
    /// The database clock when it ran (`clock_timestamp()`).
    pub db_now: Option<Timestamp>,
    /// The outcome record's savepoint rolled back with this error class (logged as
    /// `monitor.outcome_write_failed`); the write-back went on.
    pub outcome_write_failed: Option<String>,
}

impl WriteBackResult {
    pub fn refused(refusal: FenceRefusal) -> WriteBackResult {
        WriteBackResult {
            refusal: Some(refusal),
            next_eval_at: None,
            delivery_ids: Vec::new(),
            db_now: None,
            outcome_write_failed: None,
        }
    }
}

/// PostgreSQL operations for a single check on one installation's tables.
pub trait MonitorStore: Send + Sync {
    /// Hold the advisory lock and optional pipeline switch row lock (`FOR SHARE`) for the guard
    /// transaction. [`MonitorStore::release_write_guard`] commits it. Dropping an unreleased
    /// guard must end the transaction and release both locks even on cancellation.
    type Guard: Send;

    // ---- reads (each its own transaction, no fence) ------------------------------------------------

    /// Whether the check can proceed at this point, read afresh on each call.
    fn check_lifecycle(&self) -> impl Future<Output = StoreResult<CheckLifecycle>> + Send;

    /// `MonitorRepository.get_by_id`: the monitor unless soft-deleted.
    fn get_monitor(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Option<Monitor>>> + Send;

    /// `MonitorSilenceRepository.get_active_silence`: the latest-ending silence still in effect at `at`.
    fn active_silence(
        &self,
        monitor_id: &str,
        at: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<Silence>>> + Send;

    /// `get_active_firing`: the newest open firing that isn't an unhealthy episode.
    fn active_firing(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Option<Firing>>> + Send;

    /// `get_active_firings`: every open firing but unhealthy episodes, oldest first.
    fn active_firings(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Vec<Firing>>> + Send;

    /// `get_active_firing_for_group`: the newest open non-episode firing whose `group_dimensions`
    /// equals `dimensions` as `jsonb`.
    fn active_firing_for_group(
        &self,
        monitor_id: &str,
        dimensions: &Json,
    ) -> impl Future<Output = StoreResult<Option<Firing>>> + Send;

    /// `get_open_no_data_range`: the newest open `no_data` row.
    fn open_no_data_range(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Option<Firing>>> + Send;

    /// `get_open_unhealthy_episodes`: open `unhealthy` rows, oldest first.
    fn open_unhealthy_episodes(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Vec<Firing>>> + Send;

    /// `MonitorNotificationRepository.was_announced`: a `:firing` ledger row of the firing exists.
    fn was_announced(
        &self,
        monitor_id: &str,
        firing_id: &str,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// `find_closed_announced_unresolved`: closed (`resolved`, `expired`) firings in
    /// `(closed_after, closed_before]` with a paged receiver lacking its `:resolved` row, no each-new-row
    /// batches, oldest close first, at most `limit`.
    fn closed_announced_unresolved(
        &self,
        monitor_id: &str,
        closed_after: Timestamp,
        closed_before: Timestamp,
        limit: usize,
    ) -> impl Future<Output = StoreResult<Vec<Firing>>> + Send;

    /// `ObservationRepository.encoding_version`: the installation's encoding version (0 without a row).
    fn encoding_version(&self) -> impl Future<Output = StoreResult<i64>> + Send;

    // ---- the write guard --------------------------------------------------------------------------

    /// `grouping_write_guard`: take the `monitor-grouping` advisory lock for this installation and
    /// monitor, then lock the switch row `FOR SHARE` if a pipeline switch is configured. Hold the
    /// locks until the guard is released.
    fn write_guard(
        &self,
        monitor_id: &str,
        pipeline: &str,
    ) -> impl Future<Output = Result<Self::Guard, GuardError>> + Send;

    /// End the guard's transaction (commit; it wrote nothing).
    fn release_write_guard(&self, guard: Self::Guard) -> impl Future<Output = ()> + Send;

    /// End the guard transaction after a fence refusal or database error. The guard itself makes
    /// no writes, so the default delegates to [`MonitorStore::release_write_guard`].
    fn abandon_write_guard(&self, guard: Self::Guard) -> impl Future<Output = ()> + Send {
        self.release_write_guard(guard)
    }

    // ---- fenced writers (each one transaction) ----------------------------------------------------

    /// `MonitorFiringRepository.create_firing_with_monitor_state`.
    fn create_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing: &Firing,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Firing>>> + Send;

    /// `close_firing_with_monitor_state`; `None` (rolled back) when the firing was already closed.
    #[allow(clippy::too_many_arguments)]
    fn close_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `update_monitor_metadata_only` (skips a deleted monitor).
    fn update_monitor_metadata_only(
        &self,
        fence: &Fence,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// `transition_pending_to_firing_atomic`; `None` when the row was no longer pending.
    fn transition_pending_to_firing_atomic(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `create_firing_only`.
    fn create_firing_only(
        &self,
        fence: &Fence,
        firing: &Firing,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Firing>>> + Send;

    /// `close_firing_only` (`updated_at = ended_at`).
    fn close_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `transition_pending_to_firing_only` (`updated_at = now`).
    fn transition_pending_to_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        now: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `patch_open_firing_details` (`updated_at = now`); `None` when closed.
    fn patch_open_firing_details(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<Firing>>> + Send;

    /// `patch_open_firing_details_with_monitor_state`; `None` when closed (nothing written).
    fn patch_open_firing_details_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> impl Future<Output = StoreResult<Option<Firing>>> + Send;

    /// `close_firing`: `updated_at` is `wall_now`, the machine's clock.
    #[allow(clippy::too_many_arguments)]
    fn close_firing(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `MonitorEvaluationService._mark_no_data_range_triggered`: on an open row, store
    /// `evaluation_details` with `key: true` and `extra` set, and `updated_at = now()`; a missing or
    /// closed row writes nothing.
    fn mark_no_data_range_triggered(
        &self,
        fence: &Fence,
        firing_id: &str,
        key: &str,
        extra: &Json,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// `MonitorRepository.record_failed_check`: count the failed check (once per `check_id`); at
    /// `unhealthy_after`, insert `episode` and set `unhealthy_since`. Returns the stored episode.
    #[allow(clippy::too_many_arguments)]
    fn record_failed_check(
        &self,
        fence: &Fence,
        error: &str,
        unhealthy_after: i64,
        episode: &Firing,
        check_id: &str,
        keep_check_ids: usize,
        owed: &Owed,
    ) -> impl Future<Output = StoreResult<Committed<Option<Firing>>>> + Send;

    /// `MonitorRepository.clear_failed_checks`.
    fn clear_failed_checks(&self, fence: &Fence) -> impl Future<Output = StoreResult<()>> + Send;

    // ---- the last write-back and the release -------------------------------------------------------

    /// `MonitorEvaluatorRepository.finish_check`. A fence refusal is `Ok` with `refusal` set.
    fn finish_check(
        &self,
        fence: &Fence,
        finish: &FinishCheck,
    ) -> impl Future<Output = StoreResult<WriteBackResult>> + Send;

    /// `MonitorEvaluatorRepository.release`: end a live lease now, taking back the claim's attempt.
    fn release(
        &self,
        monitor_id: &str,
        token: &str,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    // ---- added in the second sitting (each new row, anomaly bands, Observation encodings) ---------

    /// Whether the firing's page is unattempted or being sent ([`PageRead`]),
    /// read within `budget_seconds`, from acquiring a connection to the statement's end: past it the
    /// answer is [`PageRead::OutOfTime`], and nothing of the read is left running. The dispatcher reads
    /// the firing once, as a page's attempt begins, and a page whose firing has closed by then goes out
    /// as one recovered breach with no all-clear after it. No row records that read, so the page's
    /// delivery row is a proxy. If the host sets a deadline, the check waits up to that deadline
    /// before closing the firing on recovery while the page is unattempted or held by a live send
    /// lease. An attempt can end before the server reads the firing (a crash after the claim, a
    /// request that never reached the server), so a later retry may still announce one recovered
    /// breach. By default
    /// [`PageRead::NotPending`]: the default skips waiting.
    fn page_pending(
        &self,
        firing_id: &str,
        budget_seconds: f64,
    ) -> impl Future<Output = StoreResult<PageRead>> + Send {
        let _ = (firing_id, budget_seconds);
        std::future::ready(Ok(PageRead::NotPending))
    }

    /// Classify database failures for messages such as `Observation encodings unavailable: ...
    /// couldn't be read (<class>)`. Use SQLAlchemy and psycopg 3.1.18 class
    /// names: `OperationalError` (SQLSTATE classes 08, 40, 53, 55 and 57, and a connection the server
    /// dropped or the client closed), `ProgrammingError` (42), `DataError` (22), `IntegrityError`
    /// (23), `InternalError` (XX), `TimeoutError` (no pool connection in time). The default,
    /// `OperationalError`, is a lost connection's.
    fn driver_error_class(&self, error: &StoreError) -> String {
        let _ = error;
        "OperationalError".to_string()
    }

    /// `ObservationRepository.list_encodings`: every stored encoding of the installation, `(encoding
    /// id, definition JSON)`, by id.
    fn encodings(&self) -> impl Future<Output = StoreResult<Vec<(String, String)>>> + Send;

    /// `MonitorRepository.anomaly_bands`: the monitor's bands for `version` (`band_version` of its
    /// document); none when the table doesn't exist yet (SQLSTATE 42P01).
    fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> impl Future<Output = StoreResult<Vec<AnomalyBand>>> + Send;

    /// `MonitorRepository.row_cursor`: an each-new-row monitor's stored cursor, none before its first
    /// check.
    fn row_cursor(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = StoreResult<Option<RowCursor>>> + Send;

    /// `MonitorRepository.save_row_batch`: the cursor compare-and-set (the stored cursor must still be
    /// `read_cursor`; none: none stored yet) and, when rows came, the batch firing with its owed page,
    /// in one fenced transaction. A cursor another check moved meanwhile is [`RowBatch::Stale`] and
    /// writes nothing (`StaleRowCursor`).
    fn save_row_batch(
        &self,
        fence: &Fence,
        cursor: Option<&RowCursor>,
        read_cursor: Option<&RowCursor>,
        firing: Option<&Firing>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> impl Future<Output = StoreResult<Committed<RowBatch>>> + Send;
}

/// What `save_row_batch` did.
#[derive(Clone, Debug, PartialEq)]
pub enum RowBatch {
    /// Stored: the cursor moved and the batch firing, when there was one, inserted.
    Saved(Option<Box<Firing>>),
    /// `StaleRowCursor`: the stored cursor wasn't the one this check read; nothing was written.
    Stale,
}
