use std::collections::HashSet;

use futures::future::BoxFuture;

use super::running::{self, lease_may_be_lost};
use super::{CheckControl, CheckLoop, ClaimRound, LeaseLoss, PolledHold, RepoResult};

pub(super) struct ClaimRequests<'a> {
    check_loop: &'a CheckLoop,
    control: &'a CheckControl<'a>,
}

impl<'a> ClaimRequests<'a> {
    pub(super) fn new(check_loop: &'a CheckLoop, control: &'a CheckControl<'a>) -> Self {
        Self {
            check_loop,
            control,
        }
    }

    pub(super) fn begin(&self) -> Option<f64> {
        // A new claim only in a context on the check list now: the awaits before this one (the
        // watermark, the claims ahead of it in the round) give a move time to take it out, and its
        // departure dropped its next round, so it looks due.
        self.control
            .listed()
            .then(|| self.check_loop.clock.monotonic())
    }

    pub(super) fn should_probe(&self, claim_started: f64) -> bool {
        self.check_loop
            .state()
            .due_known_at
            .get(self.control.context_key())
            .copied()
            .unwrap_or(0.0)
            > claim_started
    }

    pub(super) async fn claim(
        &self,
        hold: f64,
        probe: bool,
        polled: Option<PolledHold>,
    ) -> RepoResult<ClaimRound> {
        let check_loop = self.check_loop;
        let running_here: Vec<String> = {
            let state = check_loop.state();
            let mut ids: Vec<String> = state
                .running
                .values()
                .filter(|running| running.context_key == self.control.context_key())
                .map(|running| running.claimed.monitor_id.clone())
                .collect();
            ids.sort();
            ids
        };
        let free_places = || check_loop.free_places();
        self.control
            .claim(running_here, free_places, hold, probe, polled)
            .await
    }
}

pub(super) struct RenewalLeases<'a> {
    check_loop: &'a CheckLoop,
    control: &'a CheckControl<'a>,
    started: f64,
    checks: Vec<(String, uuid::Uuid)>,
}

impl<'a> RenewalLeases<'a> {
    pub(super) fn due(
        check_loop: &'a CheckLoop,
        control: &'a CheckControl<'a>,
        started: f64,
        checks: Vec<(String, uuid::Uuid)>,
    ) -> Self {
        // Earlier renewals of this pass took time: a check that ended, gave its lease up, was
        // cancelled or passed its deadline meanwhile is not renewed (a later check of its
        // monitor has its own token).
        let checks = checks
            .into_iter()
            .filter(|(monitor_id, token)| {
                check_loop
                    .lease_held(monitor_id, *token)
                    .is_some_and(|lease| running::renewable(&lease, started))
            })
            .collect();
        Self {
            check_loop,
            control,
            started,
            checks,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.checks.len()
    }

    pub(super) async fn renew(&self) -> RepoResult<Vec<(String, uuid::Uuid)>> {
        let renewed = self.control.renew(&self.checks).await?;
        // Each answer goes to the check holding the token it was asked for, if it still
        // runs: that check may have ended while the renewal waited, and a later check of
        // the same monitor started under its own lease.
        let mut unextended = Vec::new();
        for (monitor_id, token) in &self.checks {
            let Some(lease) = self.check_loop.lease_held(monitor_id, *token) else {
                continue;
            };
            if renewed.contains_key(token) {
                running::renewed(&lease, self.started, self.check_loop.config.lease_seconds);
            } else if lease_may_be_lost(&lease.get()) {
                unextended.push((monitor_id.clone(), *token));
            }
        }
        Ok(unextended)
    }

    pub(super) fn live_check_leases(
        &self,
        checks: &[(String, uuid::Uuid)],
    ) -> BoxFuture<'_, RepoResult<HashSet<uuid::Uuid>>> {
        self.control.live_check_leases(checks)
    }

    pub(super) fn may_be_lost(&self, monitor_id: &str, token: uuid::Uuid) -> bool {
        self.check_loop
            .lease_held(monitor_id, token)
            .is_some_and(|lease| lease_may_be_lost(&lease.get()))
    }

    pub(super) fn lose(&self, monitor_id: &str, token: uuid::Uuid) {
        self.check_loop.lose(monitor_id, token, LeaseLoss::Renewal);
    }
}
