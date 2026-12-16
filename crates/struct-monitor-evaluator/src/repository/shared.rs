use std::collections::{HashMap, HashSet};

use futures::future::BoxFuture;
use struct_monitors::words::Words;

use crate::clock::Wall;
use crate::model::{
    ClaimRound, ClaimedDelivery, ClaimedJob, DeliveryIntent, DeliveryStatus, EvaluationHealth,
    LeaseToken, PollProgressProbe, PolledHold, WriteBackOutcome, WriteBackResult,
};

#[derive(Clone, Debug, PartialEq)]
pub enum RepoError {
    /// A check-lease renewal waited its whole bound for the context's claim lock (a
    /// claim held it) and renewed nothing. Every lease is as it was; nothing is known lost.
    ClaimLockBusy,
    /// The statement failed, or its answer was lost.
    Failed(String),
}

impl RepoError {
    /// This error's text in the caller's `words`; its `Display` is the default words' text.
    pub fn text(&self, words: Words) -> impl std::fmt::Display + '_ {
        Text { error: self, words }
    }
}

/// [`RepoError::text`].
struct Text<'a> {
    error: &'a RepoError,
    words: Words,
}

impl std::fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.error {
            RepoError::ClaimLockBusy => write!(
                f,
                "the{} claim lock stayed busy; nothing was renewed",
                self.words.possessive()
            ),
            RepoError::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl std::fmt::Display for RepoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.text(Words::default()), f)
    }
}

impl std::error::Error for RepoError {}

pub type RepoResult<T> = Result<T, RepoError>;

/// `claim_round`'s arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimRequest {
    pub context_key: String,
    pub replica: String,
    pub free_places: usize,
    /// Monitors this replica is checking in the context: never claimed again.
    pub running_here: Vec<String>,
    pub context_cap: i64,
    pub lease_seconds: i64,
    /// `now - watermark`: a point checked as of its own time is claimable once it is this old.
    pub hold_seconds: f64,
    pub lock_timeout_ms: i64,
    /// Lease nothing and take no claim lock: the claim CTE alone.
    pub probe: bool,
    /// Only for a context with poll state; without it the statement is today's.
    pub polled: Option<PolledHold>,
}

/// `renew`'s and `renew_deliveries`' arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct RenewRequest {
    pub context_key: String,
    pub replica: String,
    pub tokens: Vec<LeaseToken>,
    pub lease_seconds: i64,
}

/// `finish_check`'s arguments: the last write-back transaction of a check.
#[derive(Clone, Debug, PartialEq)]
pub struct FinishCheck {
    pub context_key: String,
    pub monitor_id: String,
    pub token: LeaseToken,
    pub claimed_due: Wall,
    pub outcome: WriteBackOutcome,
    pub intents: Vec<DeliveryIntent>,
    pub evaluated_at: Option<Wall>,
    pub check_at: Option<Wall>,
    pub retry_delay_seconds: Option<i64>,
    pub catch_up_horizon_seconds: Option<i64>,
    /// The gap marker: a closed `evaluation_error`
    /// firing row, as the check runner builds it.
    pub gap_marker: Option<serde_json::Value>,
    /// The latest accepted evaluation outcomes (`record_evaluation_outcome`), as the check builds them.
    pub observation: Option<serde_json::Value>,
    pub evaluation_revision: Option<uuid::Uuid>,
}

/// `claim_deliveries`' arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryClaim {
    pub context_key: String,
    pub replica: String,
    pub free_deliveries: usize,
    pub lease_seconds: i64,
    /// The fast path: only these rows, when they are claimable by the same rules.
    pub ids: Option<Vec<String>>,
}

/// `evaluation_health`'s arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct HealthRequest {
    pub context_key: String,
    pub hold_seconds: f64,
    pub resumed_at: Option<Wall>,
    pub late_grace_seconds: i64,
    pub stale_grace_seconds: i64,
    pub polled: Option<PolledHold>,
    /// The hold the catch-up figures are read with: `polled`, letting through only what the
    /// replica's previous sweep let through too (`health.rs:already_claimable`). When
    /// it differs from `polled`, the totals are read a second time with it.
    pub catch_up_polled: Option<PolledHold>,
}

/// Claims, leases, the last write-back, the delivery queue, the cleanup job's lease and the
/// health reads. Implementations hold the pipeline name every switch check compares with.
pub trait EvaluatorRepository: Send + Sync {
    /// `claim_round`: lease the context's oldest due monitors (two statements: the claim lock,
    /// bounded by `lock_timeout_ms`, then the claim CTE), or with `probe` the CTE alone.
    fn claim_round(&self, request: ClaimRequest) -> BoxFuture<'_, RepoResult<ClaimRound>>;
    /// `renew`: extend this replica's live check leases; returns the new `lease_until` per token
    /// renewed. It skips a row another transaction holds (the check's own write, an edit of the
    /// monitor), so a token missing from the answer is gone or only locked:
    /// [`EvaluatorRepository::live_check_leases`] tells them apart. A renewal takes the
    /// context's claim lock shared first and may answer [`RepoError::ClaimLockBusy`].
    fn renew(&self, request: RenewRequest) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>>;
    /// `live_check_leases`: which of `tokens` still hold a live check lease for
    /// `replica`. It takes no lock and waits for none, so a row another transaction holds is read as
    /// last committed. No tokens: no statement.
    fn live_check_leases(
        &self,
        context_key: String,
        replica: String,
        tokens: Vec<LeaseToken>,
    ) -> BoxFuture<'_, RepoResult<HashSet<LeaseToken>>>;
    /// `release`: end a live lease now, due time unchanged, taking back the claim's `attempts`
    /// increment; whether this replica still held it.
    fn release(
        &self,
        context_key: String,
        monitor_id: String,
        token: LeaseToken,
    ) -> BoxFuture<'_, RepoResult<bool>>;
    /// `finish_check`: the fence, the delivery rows owed by transitions that committed nothing,
    /// the gap marker, then the due time and the lease, committed together. Refused, it writes nothing.
    fn finish_check(&self, request: FinishCheck) -> BoxFuture<'_, RepoResult<WriteBackResult>>;
    /// `claim_deliveries`: lease up to `free_deliveries` due, unleased rows, only the oldest
    /// pending row of each firing, oldest first. On this evaluator the claim also checks that the
    /// context's delivery owner is this pipeline.
    fn claim_deliveries(
        &self,
        request: DeliveryClaim,
    ) -> BoxFuture<'_, RepoResult<Vec<ClaimedDelivery>>>;
    /// `renew_deliveries`: `renew` for delivery leases, without the claim lock.
    fn renew_deliveries(
        &self,
        request: RenewRequest,
    ) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>>;
    /// `finish_delivery`: record `delivered`, `exhausted` or `dropped`, only while this lease holds it.
    fn finish_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        status: DeliveryStatus,
        error_kind: Option<String>,
    ) -> BoxFuture<'_, RepoResult<bool>>;
    /// `retry_delivery`: the next attempt `retry_at_seconds` from now, the lease freed.
    fn retry_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        retry_at_seconds: f64,
        error_kind: String,
    ) -> BoxFuture<'_, RepoResult<bool>>;
    /// `release_delivery`: end a delivery lease now (shutdown). `sent` keeps the owner, so the next
    /// claim counts the row as uncertain.
    fn release_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        sent: bool,
    ) -> BoxFuture<'_, RepoResult<bool>>;
    /// `delete_finished_deliveries`: retention of delivered, exhausted and dropped rows.
    fn delete_finished_deliveries(
        &self,
        context_key: String,
        older_than_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<u64>>;
    /// `enqueue_resolutions`: the orphaned all-clear backstop's rows, one transaction; the ids written.
    fn enqueue_resolutions(
        &self,
        context_key: String,
        intents: Vec<DeliveryIntent>,
    ) -> BoxFuture<'_, RepoResult<Vec<String>>>;
    /// `claim_job`: lease the job when it is due and nobody holds it.
    fn claim_job(
        &self,
        name: String,
        replica: String,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<ClaimedJob>>>;
    /// `renew_job`: extend a live job lease; `None` when it was lost.
    fn renew_job(
        &self,
        job: ClaimedJob,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<Wall>>>;
    /// `finish_job`: move `next_run_at` and free the lease.
    fn finish_job(
        &self,
        job: ClaimedJob,
        next_run_in_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<bool>>;
    /// `release_job`: free the lease at once, leaving `next_run_at` (shutdown mid-run).
    fn release_job(&self, job: ClaimedJob) -> BoxFuture<'_, RepoResult<()>>;
    /// `evaluation_health`: late, stale and the aggregates, one read-only transaction, the catch-up
    /// figures by `catch_up_polled`. `None` when the context's switch row doesn't name this
    /// evaluator's pipeline as the statements run (`checks_owned_by` in each of them):
    /// another evaluator reports it.
    fn evaluation_health(
        &self,
        request: HealthRequest,
    ) -> BoxFuture<'_, RepoResult<Option<EvaluationHealth>>>;
}

/// How far the hosted cloud metric poll has got (`poll_progress`). Cloud only; the open-source
/// build has no poll state ([`NoPollProgress`]).
pub trait PollProgressSource: Send + Sync {
    fn poll_progress(
        &self,
        context_keys: Vec<String>,
    ) -> BoxFuture<'_, RepoResult<PollProgressProbe>>;
}

/// No context has poll state: every claim is the statement it always was.
#[derive(Debug, Default)]
pub struct NoPollProgress;

impl PollProgressSource for NoPollProgress {
    fn poll_progress(
        &self,
        _context_keys: Vec<String>,
    ) -> BoxFuture<'_, RepoResult<PollProgressProbe>> {
        Box::pin(async { Ok(PollProgressProbe::default()) })
    }
}
