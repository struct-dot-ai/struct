//! One check, behind a trait: the seam between the check loop and the check itself.
//!
//! [`CheckRunner`] runs one claimed check end to end. Production joins it to `struct-monitors`
//! ([`crate::join::JoinedChecks`]): that crate owns every rule of the check (which point a claim
//! covers, the claim-time counts, the capacity hold's budget, the outcome counts, the commit line),
//! so none of them is kept here as well. What stays here is what the check loop and the check share:
//! the lease as this replica knows it, the request and the outcome.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use crate::clock::Clock;
use crate::model::{ClaimedCheck, WriteBackResult};

/// One running check's lease, as this replica knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct LeaseState {
    pub claimed_mono: f64,
    /// Local monotonic time by which the lease has certainly ended unless renewed.
    pub deadline: f64,
    pub renewed_mono: f64,
    pub writing: bool,
    /// The check gave the lease up itself: its last write-back went through. Nothing is left to
    /// renew, to lose or to outlive.
    pub ended: bool,
    pub lost: bool,
    pub shutting_down: bool,
}

impl LeaseState {
    pub fn alive(&self, now: f64) -> bool {
        !self.lost && now < self.deadline
    }
}

/// A lease shared by the check loop (renewals, loss, shutdown) and the check (its write phase).
#[derive(Debug)]
pub struct Lease {
    state: Mutex<LeaseState>,
}

impl Lease {
    pub fn new(state: LeaseState) -> Self {
        Self {
            state: Mutex::new(state),
        }
    }

    pub fn get(&self) -> LeaseState {
        match self.state.lock() {
            Ok(state) => state.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn update<T>(&self, change: impl FnOnce(&mut LeaseState) -> T) -> T {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        change(&mut state)
    }
}

/// What a check holds of its lease: whether it is alive now, its write phase's mark (renewals
/// skip the row its own write-back holds), and its end (its last write-back gave it up).
#[derive(Clone)]
pub struct LeaseHandle {
    lease: Arc<Lease>,
    clock: Arc<dyn Clock>,
}

impl LeaseHandle {
    pub fn new(lease: Arc<Lease>, clock: Arc<dyn Clock>) -> Self {
        Self { lease, clock }
    }

    /// The lease's local deadline now (monotonic): renewals move it on.
    pub fn deadline(&self) -> f64 {
        self.lease.get().deadline
    }

    pub fn alive(&self) -> bool {
        self.lease.get().alive(self.clock.monotonic())
    }

    pub fn set_writing(&self, writing: bool) {
        self.lease.update(|state| state.writing = writing);
    }

    /// The check's last write-back went through, and the lease went with it
    /// (`EvaluatorCheckPolicy.finish`): whatever the check still does, this replica has no
    /// lease left to renew, to lose or to outlive.
    pub fn end(&self) {
        self.lease.update(|state| state.ended = true);
    }
}

/// One claimed check, as the check loop hands it over.
#[derive(Clone)]
pub struct CheckRequest {
    pub context_key: String,
    pub claimed: ClaimedCheck,
    pub lease: LeaseHandle,
    /// The watermark hold the claim used, for the commit line.
    pub hold_seconds: Option<f64>,
    /// What a `poll_overdue` claim's failed check is recorded with.
    pub poll_error: Option<String>,
}

/// What one claimed check ended as, for the loop and the metrics (`CheckOutcome`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct CheckOutcome {
    /// An `outcome` of `monitor_evaluator_checks_total`.
    pub outcome: String,
    pub write_back: Option<WriteBackResult>,
    pub delivery_ids: Vec<String>,
    /// The check evaluated its due point (its next one waits for the watermark).
    pub as_of: bool,
    pub refusal: Option<String>,
}

impl CheckOutcome {
    pub fn new(outcome: &str) -> Self {
        Self {
            outcome: outcome.to_string(),
            ..Self::default()
        }
    }
}

/// A dependency failed mid-check: the result is dropped and the lease runs out, so another claim
/// checks the point again.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckError(pub String);

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Runs one claimed check end to end (`CheckRunner.run`): the query as of the claim's point, the
/// state machine's fenced writes under the write slot, the last write-back, the fast-path
/// hand-over of the rows it wrote, the counts and the commit lines. A dependency error is an
/// `Err` (the loop leaves the lease to run out); the loop cancels it by dropping the future.
pub trait CheckRunner: Send + Sync {
    fn run(&self, request: CheckRequest) -> BoxFuture<'_, Result<CheckOutcome, CheckError>>;
}
