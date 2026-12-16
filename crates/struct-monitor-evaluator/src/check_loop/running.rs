use std::sync::Arc;

use super::{Event, Lease, LeaseState, RunningCheck, Unfinished, LEASE_SAFETY_SECONDS};

pub(super) fn claimed_lease(claim_started: f64, lease_seconds: i64) -> Arc<Lease> {
    Arc::new(Lease::new(LeaseState {
        claimed_mono: claim_started,
        // Counted from before the claim statement, so this replica never believes in a lease
        // longer than the database gave it.
        deadline: claim_started + lease_seconds as f64 - LEASE_SAFETY_SECONDS,
        renewed_mono: claim_started,
        writing: false,
        ended: false,
        lost: false,
        shutting_down: false,
    }))
}

pub(super) fn renewable(lease: &Lease, started: f64) -> bool {
    let lease = lease.get();
    !(lease.lost || lease.shutting_down || lease.ended)
        && (lease.writing || started < lease.deadline)
}

pub(super) fn renewed(lease: &Lease, started: f64, lease_seconds: i64) {
    lease.update(|state| {
        // Cancelled while this renewal ran: never brought back.
        if !(state.lost || state.shutting_down) {
            state.renewed_mono = started;
            state.deadline = started + lease_seconds as f64 - LEASE_SAFETY_SECONDS;
        }
    });
}

/// Whether a check's local deadline cancels it (`_deadline_applies`): not while it writes (its fence
/// and write budget bound it), nor once its lease ended (its last write-back gave it up), is
/// lost or is shutting down.
fn deadline_applies(lease: &LeaseState) -> bool {
    !(lease.writing || lease.ended || lease.lost || lease.shutting_down)
}

/// The lease's half of `CheckLoop._may_be_lost`: a renewal that extended nothing may mean
/// the lease is gone only while the check hasn't given it up itself (`ended`: its last write-back went
/// through), doesn't write (its own write holds the row the renewal skipped, and the fence refuses a
/// write under a lease that is in fact gone), and isn't lost or shutting down. The other half, that
/// the check still runs as its monitor's check, is the token's lookup ([`super::InstallationRenewal::may_be_lost`]).
pub(super) fn lease_may_be_lost(lease: &LeaseState) -> bool {
    !(lease.ended || lease.writing || lease.lost || lease.shutting_down)
}

#[derive(Clone, Copy)]
pub(super) enum LeaseLoss {
    Deadline(f64),
    Renewal,
}

impl LeaseLoss {
    pub(super) fn applies(self, lease: &LeaseState) -> bool {
        match self {
            Self::Deadline(now) => deadline_applies(lease) && now >= lease.deadline,
            Self::Renewal => lease_may_be_lost(lease),
        }
    }

    fn mark_lost(self, lease: &Lease) -> bool {
        lease.update(|state| {
            let lost = self.applies(state);
            if lost {
                state.lost = true;
            }
            lost
        })
    }

    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Deadline(_) => "its lease ran out before it could be renewed",
            Self::Renewal => "the renewal found the lease gone",
        }
    }
}

impl RunningCheck {
    pub(super) fn holds(&self, token: uuid::Uuid) -> bool {
        self.claimed.lease_token == token
    }

    pub(super) fn may_finish(&self, token: uuid::Uuid, lease: &Lease) -> bool {
        self.holds(token) && !lease.get().shutting_down
    }

    pub(super) fn due_for_renewal(&self, now: f64, renew_after: f64) -> Option<f64> {
        let lease = self.lease.get();
        if lease.shutting_down || lease.lost || lease.ended {
            return None;
        }
        if !lease.writing && now >= lease.deadline {
            return None; // its lease may be gone: never renew it after the deadline
        }
        (now - lease.renewed_mono >= renew_after).then_some(lease.deadline)
    }

    pub(super) fn deadline(&self) -> Option<f64> {
        let lease = self.lease.get();
        deadline_applies(&lease).then_some(lease.deadline)
    }

    pub(super) fn lose(&self, token: uuid::Uuid, loss: LeaseLoss) -> Option<(String, Arc<Event>)> {
        if !self.holds(token) || !loss.mark_lost(&self.lease) {
            return None;
        }
        Some((self.context_key.clone(), self.cancel.clone()))
    }

    pub(super) fn stop(&self, monitor_id: &str) -> Option<Unfinished> {
        if self.done.is_set() {
            return None;
        }
        self.lease.update(|lease| lease.shutting_down = true);
        Some(Unfinished {
            monitor_id: monitor_id.to_string(),
            context_key: self.context_key.clone(),
            token: self.claimed.lease_token,
            cancel: self.cancel.clone(),
            done: self.done.clone(),
        })
    }
}
