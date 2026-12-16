//! The check loop claims monitors due in the installation's schema.
//!
//! Each claim returns the earliest remaining claimable time. A round re-checks at least every
//! `max_round_gap_seconds` (5 s); with nothing known due it probes without taking a lease,
//! followed at once by the real claim when it finds a monitor due. A wait that ends at a due
//! time gets 0-200 ms of jitter.
//!
//! **Places.** At most `check_places` (16) checks run at once; a finished check wakes the loop, and a
//! monitor whose write-back left it due again is claimed again at once.
//!
//! **Leases.** A check holds a 60 s lease, renewed every 20 s while it runs. A check that can't renew
//! is cancelled when its lease would end by this replica's clock. A renewal skips a row another
//! transaction holds (the check's own write, an edit of the monitor), so a renewal that extends
//! nothing for a check has not found its lease gone. The rule follows
//! `CheckLoop._may_be_lost` and `_lose_unless_live`: a check whose last write-back went through gave
//! its lease up (`ended`), and is never renewed, lost or cancelled at its deadline; a check in its
//! write phase is left alone (the fence refuses its next write); for any other, the pass reads
//! without a lock whether the lease is still live. Live, the row was only locked: nothing is lost
//! and the next pass comes `renew_busy_retry_seconds` later. Not live, the check is cancelled. A
//! renewal's answer, and a cancellation, apply to the check holding the lease token they were for:
//! never to a later check of the same monitor started while the renewal waited.
//!
//! **Shutdown**: stop claiming at once; let running checks finish within their deadlines; cancel
//! what is still running; only then release those leases.
//!
//! The installation uses the schema its store opened for the lifetime of the loop. Its
//! claim lock, next round, due time and backoff all use that same key.

mod driver;
mod installation;
mod running;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use tokio::task::JoinHandle;

use self::driver::{ClaimRequests, RenewalLeases};
use self::installation::{CheckControl, CheckExecution, CheckFactory};
use self::running::LeaseLoss;
use crate::backoff::{jitter, system_random, DependencyBackoff, Random};
use crate::check::{CheckOutcome, CheckRequest, CheckRunner, Lease, LeaseHandle, LeaseState};
use crate::clock::{seconds, seconds_between, Clock, Wall};
use crate::config::EvaluatorConfig;
use crate::event::Event;
use crate::heartbeats::HeartbeatStore;
use crate::in_flight::InFlight;
use crate::installation::Refresh;
use crate::logline::{iso, py_fixed};
use crate::model::{ClaimRound, ClaimedCheck, PolledHold};
#[cfg(test)]
use crate::repository::ClaimRequest;
use crate::repository::{EvaluatorRepository, RepoError, RepoResult};
use crate::signals::{Metric, Signals};
use crate::watermark::{report_data_delayed, TelemetryWatermark, Watermark};

/// How many held-back points a replica remembers having reported ("data delayed" once per point).
pub const REPORTED_HELD_POINTS: usize = 4096;
/// A renewal that can't reach Postgres cancels the check this long before its lease would end.
pub const LEASE_SAFETY_SECONDS: f64 = 2.0;
/// The deadline task wakes at the nearest deadline, and at least this often.
pub const DEADLINE_TICK_SECONDS: f64 = 0.25;

/// One context's checks due for renewal: the context, its nearest deadline, and each check's
/// monitor and lease token.
type DueRenewal = (String, f64, Vec<(String, uuid::Uuid)>);

/// Whether a probe found a monitor claimable now.
fn due_now(round: &ClaimRound) -> bool {
    match (round.on_evaluator, round.next_due_at, round.db_now) {
        (true, Some(next), Some(now)) => next <= now,
        _ => false,
    }
}

/// When the context next has a monitor due, by this replica's monotonic clock reading `now`
/// (`CheckLoop._due_time`): `now` plus the wait from the claim's database clock to its next due
/// time (not less than 0); never (infinity) off the evaluator or with nothing due. A round before
/// then is only a re-check, so it probes.
pub fn due_time(round: &ClaimRound, now: f64) -> f64 {
    match (round.on_evaluator, round.next_due_at, round.db_now) {
        (true, Some(next), Some(db_now)) => now + seconds_between(db_now, next).max(0.0),
        _ => f64::INFINITY,
    }
}

/// When the context is claimed again after `round`, by the monotonic clock reading `now`
/// (`CheckLoop._next_claim_time`): the round gap off the evaluator or with nothing due; while more
/// is due, at once if the claim leased anything, else after the busy-context retry; otherwise when
/// the next monitor is due, at most the round gap away.
pub fn next_claim_time(round: &ClaimRound, now: f64, config: &EvaluatorConfig) -> f64 {
    let gap = config.max_round_gap_seconds;
    let (true, Some(next), Some(db_now)) = (round.on_evaluator, round.next_due_at, round.db_now)
    else {
        return now + gap;
    };
    let wait = seconds_between(db_now, next);
    if wait <= 0.0 {
        // Still due: more than this claim's places, or at the context's cap, or rows held by
        // another transaction. Claim again as soon as a place frees; at the cap, a moment later.
        return if round.claimed.is_empty() {
            now + config.busy_context_retry_seconds
        } else {
            now
        };
    }
    now + wait.min(gap)
}

/// How long the loop sleeps after a round (`CheckLoop._sleep_seconds`), from what the loop knows:
/// 0 while stopping; the round gap with no context or no free place (a finished check or a new
/// roster wakes it); else the wait for the soonest context's next round (one never claimed
/// is due now), at most the gap, plus `jitter(wake_jitter_seconds)` when it waits at all.
pub fn sleep_seconds_for(
    config: &EvaluatorConfig,
    stopping: bool,
    context_keys: &[String],
    free_places: usize,
    next_round_at: &HashMap<String, f64>,
    now: f64,
    rng: &dyn Random,
) -> f64 {
    sleep_until(config, stopping, free_places, now, rng, || {
        next_listed_round(context_keys, next_round_at)
    })
}

fn next_listed_round(members: &[String], next_round_at: &HashMap<String, f64>) -> Option<f64> {
    (!members.is_empty()).then(|| {
        members
            .iter()
            .map(|entry_key| next_round_at.get(entry_key).copied().unwrap_or(0.0))
            .fold(f64::INFINITY, f64::min)
    })
}

fn sleep_until(
    config: &EvaluatorConfig,
    stopping: bool,
    free_places: usize,
    now: f64,
    rng: &dyn Random,
    soonest: impl FnOnce() -> Option<f64>,
) -> f64 {
    let gap = config.max_round_gap_seconds;
    if stopping {
        return 0.0;
    }
    if free_places == 0 {
        return gap;
    }
    let Some(soonest) = soonest() else {
        return gap;
    };
    let delay = (soonest - now).max(0.0).min(gap);
    if delay > 0.0 {
        delay + jitter(config.wake_jitter_seconds, rng)
    } else {
        0.0
    }
}

/// A running check, as the loop holds it.
pub struct RunningCheck {
    pub context_key: String,
    pub claimed: ClaimedCheck,
    pub lease: Arc<Lease>,
    cancel: Arc<Event>,
    done: Arc<Event>,
}

/// Why a claim's checks are handed back, never started ([`CheckControl::release_claimed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandBack {
    /// The claim was sent before shutdown began and returned after it.
    Stopping,
    /// The claim was sent while its context was on the check list and returned after it left.
    Left,
}

/// A check still running when the drain's budget ran out.
struct Unfinished {
    monitor_id: String,
    context_key: String,
    token: uuid::Uuid,
    cancel: Arc<Event>,
    done: Arc<Event>,
}

/// Held points already reported, oldest first, bounded.
#[derive(Default)]
struct ReportedHeld {
    order: VecDeque<(String, Wall)>,
    seen: HashSet<(String, Wall)>,
}

impl ReportedHeld {
    /// Whether this point is new; remembers it.
    fn first_time(&mut self, key: (String, Wall)) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        self.seen.insert(key.clone());
        self.order.push_back(key);
        while self.order.len() > REPORTED_HELD_POINTS {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

#[derive(Default)]
struct LoopState {
    running: HashMap<String, RunningCheck>,
    next_round_at: HashMap<String, f64>,
    /// When each context next has a monitor due, as far as this replica knows (monotonic); a round
    /// before then is only a re-check, so it probes.
    due_known_at: HashMap<String, f64>,
    backoffs: HashMap<String, DependencyBackoff>,
    stopping: bool,
    claims_ok: bool,
    last_watermark: Option<TelemetryWatermark>,
    reported_held: ReportedHeld,
    last_switch_heartbeat: Option<(f64, bool)>,
    switch_heartbeat: Option<JoinHandle<()>>,
}

pub(crate) trait CheckProgress: Send + Sync {
    fn hold(&self, id: &str, watermark: &TelemetryWatermark) -> Option<PolledHold>;
    fn read_through(&self, id: &str) -> Option<Wall>;
    fn overdue_error(&self, id: &str, point: Wall) -> String;
}

/// Claims and runs checks; see the module docs.
pub struct CheckLoop {
    checks: CheckFactory,
    refresh: Arc<Refresh>,
    watermark: Arc<dyn Watermark>,
    config: Arc<EvaluatorConfig>,
    clock: Arc<dyn Clock>,
    signals: Signals,
    poll_progress: Arc<dyn CheckProgress>,
    heartbeats: Option<Arc<dyn HeartbeatStore>>,
    rng: Arc<dyn Random>,
    wake: Event,
    /// Set once a claim round has run with every listed context's claim succeeding: readiness.
    pub first_round: Event,
    /// Claims sent and not yet started or handed back: the drain waits for none.
    claims: InFlight,
    state: Mutex<LoopState>,
}

struct InstallationClaim<'a> {
    requests: ClaimRequests<'a>,
    hold: f64,
    polled: Option<&'a PolledHold>,
}

impl InstallationClaim<'_> {
    async fn claim_checks(&self) -> Option<(f64, RepoResult<ClaimRound>)> {
        let mut claim_started = self.requests.begin()?;
        // Only re-checking (nothing known due yet): probe first, without the claim lock.
        let probe = self.requests.should_probe(claim_started);
        let mut claimed = self
            .requests
            .claim(self.hold, probe, self.polled.cloned())
            .await;
        if let Ok(round) = &claimed {
            if probe && due_now(round) {
                // The probe leased nothing; the real claim it calls for is new work.
                claim_started = self.requests.begin()?;
                claimed = self
                    .requests
                    .claim(self.hold, false, self.polled.cloned())
                    .await;
            }
        }
        Some((claim_started, claimed))
    }
}

impl CheckLoop {
    fn claim_failed(&self, control: &CheckControl<'_>, error: RepoError) {
        let context_key = control.context_key();
        let mut state = self.state();
        let mut backoff = state.backoffs.remove(context_key).unwrap_or_default();
        let delay = backoff.failed();
        let failures = backoff.failures();
        state.due_known_at.remove(context_key);
        // Kept only for a context still listed: one that left while its claim ran keeps nothing.
        if control.listed() {
            state.backoffs.insert(context_key.to_string(), backoff);
            state
                .next_round_at
                .insert(context_key.to_string(), self.clock.monotonic() + delay);
        }
        drop(state);
        tracing::warn!(
            exception.message = %error,
            "monitor_evaluator.claim_failed{} failures={} retry_in={}s",
            self.config.words.field(context_key),
            failures,
            py_fixed(delay, 1)
        );
    }

    fn claim_succeeded(&self, control: &CheckControl<'_>, next_claim: f64, due_known_at: f64) {
        let context_key = control.context_key();
        let mut state = self.state();
        // Succeeded: a backoff with no failures is a fresh one (`DependencyBackoff::succeeded`).
        state.backoffs.remove(context_key);
        if control.listed() {
            state
                .next_round_at
                .insert(context_key.to_string(), next_claim);
            state
                .due_known_at
                .insert(context_key.to_string(), due_known_at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_owner(
        repository: Arc<dyn EvaluatorRepository>,
        runner: Arc<dyn CheckRunner>,
        refresh: Arc<Refresh>,
        watermark: Arc<dyn Watermark>,
        config: Arc<EvaluatorConfig>,
        clock: Arc<dyn Clock>,
        signals: Signals,
        poll_progress: Arc<dyn CheckProgress>,
        heartbeats: Option<Arc<dyn HeartbeatStore>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            checks: CheckFactory::new(repository, runner),
            refresh,
            watermark,
            config,
            clock,
            signals,
            poll_progress,
            heartbeats,
            rng: system_random(),
            wake: Event::new(),
            first_round: Event::new(),
            claims: InFlight::new(),
            state: Mutex::new(LoopState {
                claims_ok: true,
                ..LoopState::default()
            }),
        })
    }

    /// The same loop with its jitter pinned (tests).
    pub fn with_rng(self: Arc<Self>, rng: Arc<dyn Random>) -> Arc<Self> {
        match Arc::try_unwrap(self) {
            Ok(mut inner) => {
                inner.rng = rng;
                Arc::new(inner)
            }
            Err(shared) => shared,
        }
    }

    fn control(&self, _context_key: &str) -> CheckControl<'_> {
        self.checks.control(&self.refresh, &self.config)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LoopState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn wake(&self) {
        self.wake.set();
    }

    /// Whether every listed context's latest claim succeeded (the heartbeat's `claims_ok`).
    pub fn claims_ok(&self) -> bool {
        self.state().claims_ok
    }

    pub fn free_places(&self) -> usize {
        self.config
            .check_places
            .saturating_sub(self.state().running.len())
    }

    /// Monitors being checked now.
    pub fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.state().running.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// The lease of a running check (tests and the write phase).
    pub fn lease_of(&self, monitor_id: &str) -> Option<Arc<Lease>> {
        self.state()
            .running
            .get(monitor_id)
            .map(|running| running.lease.clone())
    }

    /// Wait until the running check of `monitor_id` has ended (tests).
    pub async fn wait_for(&self, monitor_id: &str) {
        let done = self
            .state()
            .running
            .get(monitor_id)
            .map(|running| running.done.clone());
        if let Some(done) = done {
            done.wait().await;
        }
    }

    /// Wait until every running check has ended (tests).
    pub async fn wait_for_all(&self) {
        let dones: Vec<Arc<Event>> = self
            .state()
            .running
            .values()
            .map(|running| running.done.clone())
            .collect();
        futures::future::join_all(dones.iter().map(|done| done.wait())).await;
    }

    pub fn next_round_at(&self, context_key: &str) -> Option<f64> {
        self.state().next_round_at.get(context_key).copied()
    }

    pub fn failures(&self, context_key: &str) -> u32 {
        self.state()
            .backoffs
            .get(context_key)
            .map(DependencyBackoff::failures)
            .unwrap_or(0)
    }

    fn stopping(&self) -> bool {
        self.state().stopping
    }

    /// Claim rounds until shutdown. Never exits on a dependency error.
    pub async fn run(self: Arc<Self>) {
        while self.refresh.current().is_none() && !self.stopping() {
            self.clock
                .wait(&self.wake, self.config.max_round_gap_seconds)
                .await;
            self.wake.clear();
        }
        while !self.stopping() {
            self.wake.clear();
            self.claim_round().await;
            let delay = self.sleep_seconds();
            if delay > 0.0 {
                self.clock.wait(&self.wake, delay).await;
            }
        }
    }

    /// One round over the due contexts. Returns `claims_ok`: whether every listed context's
    /// latest claim succeeded. One waiting out a failed claim's backoff counts as failing.
    pub async fn claim_round(self: &Arc<Self>) -> bool {
        let schema = self.refresh.schema.as_str();
        let started = self.clock.monotonic();
        {
            let watermark = self.watermark.current().await;
            self.state().last_watermark = Some(watermark.clone());
            let hold = seconds_between(watermark.at, self.clock.now()).max(0.0);
            self.claim_due(schema, hold, &watermark).await;
            self.signals.gauge(
                Metric::ClaimRoundSeconds,
                self.clock.monotonic() - started,
                Vec::new(),
            );
        }
        let round_ok = {
            let mut state = self.state();
            let ok = !state
                .backoffs
                .get(schema)
                .is_some_and(|backoff| backoff.failures() > 0);
            state.claims_ok = ok;
            ok
        };
        self.record_switch_heartbeat(round_ok);
        if round_ok && !self.first_round.is_set() {
            self.first_round.set();
        }
        round_ok
    }

    /// The heartbeat the staff switch reads: every claim round, at most every
    /// `switch_heartbeat_every_seconds` unless `claims_ok` changed. Written off the loop, so a slow
    /// Redis never delays a claim.
    fn record_switch_heartbeat(&self, claims_ok: bool) {
        let Some(store) = self.heartbeats.clone() else {
            return;
        };
        let now = self.clock.monotonic();
        let mut state = self.state();
        // Once draining, the last word is the draining heartbeat ([`Self::record_draining_heartbeat`]).
        if state.stopping {
            return;
        }
        if let Some((at, ok)) = state.last_switch_heartbeat {
            if ok == claims_ok && now - at < self.config.switch_heartbeat_every_seconds {
                return;
            }
        }
        if state
            .switch_heartbeat
            .as_ref()
            .map(|task| !task.is_finished())
            .unwrap_or(false)
        {
            return;
        }
        state.last_switch_heartbeat = Some((now, claims_ok));
        let replica = self.config.replica.clone();
        state.switch_heartbeat = Some(tokio::spawn(async move {
            store.record(replica, claims_ok).await
        }));
    }

    async fn claim_due(
        self: &Arc<Self>,
        context_key: &str,
        hold: f64,
        watermark: &TelemetryWatermark,
    ) -> bool {
        if self.stopping() || self.free_places() == 0 {
            return false;
        }
        let now = self.clock.monotonic();
        if self
            .state()
            .next_round_at
            .get(context_key)
            .copied()
            .unwrap_or(0.0)
            > now
        {
            return true;
        }
        let polled = self.poll_progress.hold(context_key, watermark);
        self.claim_in(context_key, hold, watermark, polled).await;
        true
    }

    async fn claim_in(
        self: &Arc<Self>,
        context_key: &str,
        hold: f64,
        watermark: &TelemetryWatermark,
        polled: Option<PolledHold>,
    ) -> bool {
        let control = self.control(context_key);
        // Held until what this claim returns is started or handed back (`in_flight`).
        let _claiming = self.claims.begin();
        let installation = InstallationClaim {
            requests: ClaimRequests::new(self, &control),
            hold,
            polled: polled.as_ref(),
        };
        let Some((claim_started, claimed)) = installation.claim_checks().await else {
            return false;
        };
        let round = match claimed {
            Ok(round) => round,
            Err(error) => {
                self.claim_failed(&control, error);
                return false;
            }
        };
        // Sent before shutdown began, returned after: its checks are handed back, never started.
        if self.stopping() {
            control
                .release_claimed(&round.claimed, HandBack::Stopping)
                .await;
            return false;
        }
        // Sent while the context was listed, returned after it left: its checks are handed back
        // too (another owner, or this one once the context is listed again, claims them at
        // once), and nothing is kept for it.
        if !control.listed() {
            control
                .release_claimed(&round.claimed, HandBack::Left)
                .await;
            return false;
        }
        let next_claim = next_claim_time(&round, self.clock.monotonic(), &self.config);
        let due_known_at = due_time(&round, self.clock.monotonic());
        self.report_over_cap(control.context_key(), &round);
        self.claim_succeeded(&control, next_claim, due_known_at);
        for claimed in round.claimed.iter().cloned() {
            self.start(control.context_key(), claimed, claim_started, Some(hold));
        }
        self.report_held(control.context_key(), &round, watermark, polled.is_some());
        true
    }

    /// The cap's tripwire: a real claim returns the live check leases it counted under the
    /// context's claim lock. More than the cap means the cap broke; that
    /// claim leased nothing. A probe's count is unlocked, so it returns none.
    fn report_over_cap(&self, context_key: &str, round: &ClaimRound) {
        let Some(live) = round.live_leases else {
            return;
        };
        let cap = self.config.context_cap;
        if live <= cap {
            return;
        }
        tracing::error!(
            "monitor_evaluator.check_lease_cap_exceeded{} live={} cap={}: a claim counted more live check \
             leases than the{} cap under its claim lock, and leased nothing",
            self.config.words.field(&context_key),
            live,
            cap,
            self.config.words.possessive()
        );
        self.signals.count(
            Metric::LeaseCapExceededTotal,
            vec![("evaluation_context", context_key.to_string())],
            1.0,
        );
    }

    /// How long the loop sleeps after a round ([`sleep_seconds_for`] of this loop's state).
    pub fn sleep_seconds(&self) -> f64 {
        let schema = self.refresh.schema.as_str();
        let now = self.clock.monotonic();
        let state = self.state();
        sleep_until(
            &self.config,
            state.stopping,
            self.config.check_places.saturating_sub(state.running.len()),
            now,
            self.rng.as_ref(),
            || {
                let next = state.next_round_at.get(schema).copied().unwrap_or(0.0);
                Some(f64::INFINITY.min(next))
            },
        )
    }

    /// "Data delayed": each held-back point once (per replica), not counted late.
    fn report_held(
        &self,
        context_key: &str,
        round: &ClaimRound,
        watermark: &TelemetryWatermark,
        polled: bool,
    ) {
        for point in &round.held {
            let first = self
                .state()
                .reported_held
                .first_time((point.monitor_id.clone(), point.due_at));
            if !first {
                continue;
            }
            if point.waits_for_poll && polled {
                let read_through = self.poll_progress.read_through(context_key);
                report_data_delayed(
                    &self.signals,
                    context_key,
                    &point.monitor_id,
                    point.due_at,
                    watermark,
                    true,
                    read_through,
                );
            } else {
                report_data_delayed(
                    &self.signals,
                    context_key,
                    &point.monitor_id,
                    point.due_at,
                    watermark,
                    false,
                    None,
                );
            }
        }
    }

    // -- one check -------------------------------------------------------------

    fn start(
        self: &Arc<Self>,
        check_key: &str,
        claimed: ClaimedCheck,
        claim_started: f64,
        hold_seconds: Option<f64>,
    ) {
        let lease = running::claimed_lease(claim_started, self.config.lease_seconds);
        // A point the poll never read: the runner records it as a failed check.
        let poll_error = claimed
            .poll_overdue
            .then(|| self.poll_progress.overdue_error(check_key, claimed.due_at));
        let cancel = Arc::new(Event::new());
        let done = Arc::new(Event::new());
        // In the map before the task can run, so its end always finds it.
        self.state().running.insert(
            claimed.monitor_id.clone(),
            RunningCheck {
                context_key: check_key.to_string(),
                claimed: claimed.clone(),
                lease: lease.clone(),
                cancel: cancel.clone(),
                done: done.clone(),
            },
        );
        let request = CheckRequest {
            context_key: check_key.to_string(),
            claimed,
            lease: LeaseHandle::new(lease.clone(), self.clock.clone()),
            hold_seconds,
            poll_error,
        };
        let this = self.clone();
        tokio::spawn(async move {
            this.check(request, lease, cancel).await;
            done.set();
        });
    }

    async fn check(self: Arc<Self>, request: CheckRequest, lease: Arc<Lease>, cancel: Arc<Event>) {
        let execution = self.checks.execution(request);
        let (context_key, claimed) = execution.identity();
        let check = InstallationCheck {
            config: &self.config,
            signals: &self.signals,
            context_key: &context_key,
            claimed: &claimed,
        };
        let outcome = check.execute(execution, &lease, &cancel).await;
        {
            let mut state = self.state();
            if state
                .running
                .get(&claimed.monitor_id)
                .is_some_and(|check| check.may_finish(claimed.lease_token, &lease))
            {
                state.running.remove(&claimed.monitor_id);
            }
        }
        self.after_check(&context_key, outcome.as_ref());
    }
}

struct InstallationCheck<'a> {
    config: &'a EvaluatorConfig,
    signals: &'a Signals,
    context_key: &'a str,
    claimed: &'a ClaimedCheck,
}

impl InstallationCheck<'_> {
    async fn execute(
        &self,
        execution: CheckExecution<'_>,
        lease: &Lease,
        cancel: &Event,
    ) -> Option<CheckOutcome> {
        let cap = self.config.check_cap_seconds + self.config.write_back_budget_seconds;
        let run = std::panic::AssertUnwindSafe(execution.run()).catch_unwind();
        let mut outcome: Option<CheckOutcome> = None;
        tokio::select! {
            biased;
            _ = cancel.wait() => {
                let state = lease.get();
                if state.lost || state.shutting_down {
                    self.signals.count(Metric::ChecksTotal, self.labels("cancelled"), 1.0);
                }
            }
            ended = tokio::time::timeout(seconds(cap), run) => match ended {
                Err(_) => {
                    // Past its cap: the query was cancelled. The lease runs out and the claim's
                    // abandoned-check count and backoff apply.
                    self.report_over_cap();
                    self.signals.count(Metric::ChecksTotal, self.labels("cancelled"), 1.0);
                }
                Ok(Ok(Ok(finished))) => outcome = Some(finished),
                Ok(Ok(Err(error))) => {
                    // A dependency failed mid-check: the result is dropped and the lease runs out, so
                    // another claim checks the point again.
                    self.report_failed(&error);
                    self.signals.count(Metric::ChecksTotal, self.labels("failed"), 1.0);
                }
                Ok(Err(_)) => {
                    self.report_panicked();
                    self.signals.count(Metric::ChecksTotal, self.labels("failed"), 1.0);
                }
            },
        }
        outcome
    }

    fn labels(&self, outcome: &str) -> crate::signals::Labels {
        vec![
            ("evaluation_context", self.context_key.to_string()),
            ("outcome", outcome.to_string()),
        ]
    }

    fn report_over_cap(&self) {
        tracing::error!(
            "monitor_evaluator.check_over_cap{} monitor_id={} cap={}s: cancelled; its lease runs out",
            self.config.words.field(self.context_key),
            self.claimed.monitor_id,
            py_fixed(self.config.check_cap_seconds, 0)
        );
    }

    fn report_failed(&self, error: &crate::check::CheckError) {
        tracing::error!(
            exception.message = %error,
            "monitor_evaluator.check_failed{} monitor_id={} due_at={}",
            self.config.words.field(self.context_key),
            self.claimed.monitor_id,
            iso(self.claimed.due_at)
        );
    }

    fn report_panicked(&self) {
        tracing::error!(
            exception.message = "the check panicked",
            "monitor_evaluator.check_failed{} monitor_id={} due_at={}",
            self.config.words.field(self.context_key),
            self.claimed.monitor_id,
            iso(self.claimed.due_at)
        );
    }
}

impl CheckLoop {
    /// A place freed: wake the loop, and claim in this context when its monitor is due again (a
    /// context no longer listed keeps nothing here: its check ended after it left).
    pub fn after_check(&self, context_key: &str, outcome: Option<&CheckOutcome>) {
        let now = self.clock.monotonic();
        if let Some(outcome) = outcome {
            if let Some(result) = &outcome.write_back {
                if let (Some(next), Some(db_now)) = (result.next_eval_at, result.db_now) {
                    let mut wait = seconds_between(db_now, next);
                    if outcome.as_of {
                        let estimate = self.watermark_estimate();
                        wait += seconds_between(estimate, self.clock.now()).max(0.0);
                    }
                    let due = now + wait.max(0.0);
                    let mut state = self.state();
                    let control = self.control(context_key);
                    if !control.listed() {
                        drop(state);
                        self.wake.set();
                        return;
                    }
                    let context_key = control.context_key();
                    let round = state
                        .next_round_at
                        .get(context_key)
                        .copied()
                        .unwrap_or(due)
                        .min(due);
                    state.next_round_at.insert(context_key.to_string(), round);
                    let known = state
                        .due_known_at
                        .get(context_key)
                        .copied()
                        .unwrap_or(due)
                        .min(due);
                    state.due_known_at.insert(context_key.to_string(), known);
                }
            }
        }
        self.wake.set();
    }

    /// The last watermark the loop read, for scheduling only (the claim re-reads it).
    fn watermark_estimate(&self) -> Wall {
        self.state()
            .last_watermark
            .as_ref()
            .map(|watermark| watermark.at)
            .unwrap_or_else(|| self.clock.now())
    }

    // -- leases ----------------------------------------------------------------

    /// Renew running checks' leases, and cancel each check whose lease would end before it was
    /// renewed. Never exits on a dependency error.
    ///
    /// Two tasks: [`CheckLoop::deadlines`] does no I/O, so a check is cancelled at its
    /// local deadline whatever a renewal is doing. The renewal passes ([`CheckLoop::renew_once`])
    /// come every `renew_after_seconds / 4` (at most 5 s, at least 0.5 s), or
    /// `renew_busy_retry_seconds` after a pass that found a context's claim lock busy or a live
    /// lease's row locked.
    pub async fn renewals(self: Arc<Self>) {
        let interval = self.config.renewal_interval_seconds();
        let deadlines = {
            let this = self.clone();
            tokio::spawn(async move { this.deadlines().await })
        };
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _deadlines = AbortOnDrop(deadlines);
        let mut delay = interval;
        loop {
            self.clock.sleep(delay).await;
            let busy = self.renew_once().await;
            delay = if busy {
                interval.min(self.config.renew_busy_retry_seconds)
            } else {
                interval
            };
        }
    }

    /// One renewal pass: each context's due checks in one renewal, one context at a time (one
    /// control connection), the context whose check is nearest its deadline first. A renewal never
    /// waits for a lock. A busy claim lock skips the context after one round trip; a lease the
    /// renewal didn't extend adds an unlocked live-lease read before the next context. A check
    /// already past its deadline is left to [`CheckLoop::deadlines`], and one whose lease ended is
    /// never renewed.
    /// Returns whether a context's claim lock was busy, or a lease a renewal didn't extend was live
    /// (its row locked): either way the next pass comes sooner.
    pub async fn renew_once(&self) -> bool {
        let now = self.clock.monotonic();
        let mut due: Vec<DueRenewal> = {
            let state = self.state();
            let mut by_context: HashMap<String, (f64, Vec<(String, uuid::Uuid)>)> = HashMap::new();
            for (monitor_id, running) in &state.running {
                let Some(deadline) = running.due_for_renewal(now, self.config.renew_after_seconds)
                else {
                    continue;
                };
                let entry = by_context
                    .entry(running.context_key.clone())
                    .or_insert((f64::INFINITY, Vec::new()));
                entry.0 = entry.0.min(deadline);
                entry
                    .1
                    .push((monitor_id.clone(), running.claimed.lease_token));
            }
            by_context
                .into_iter()
                .map(|(entry_key, (nearest, mut checks))| {
                    checks.sort();
                    (entry_key, nearest, checks)
                })
                .collect()
        };
        due.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let mut busy = false;
        for (context_key, _, checks) in due {
            let started = self.clock.monotonic();
            let control = self.control(&context_key);
            let installation = InstallationRenewal {
                leases: RenewalLeases::due(self, &control, started, checks),
            };
            if installation
                .renew_checks(|report| self.report_renewal(&control, report))
                .await
            {
                busy = true;
            }
        }
        self.enforce_deadlines();
        busy
    }
}

struct InstallationRenewal<'a> {
    leases: RenewalLeases<'a>,
}

impl InstallationRenewal<'_> {
    async fn renew_checks(&self, report: impl FnOnce(RenewalReport)) -> bool {
        let checks = self.leases.count();
        if checks == 0 {
            return false;
        }
        let unextended = match self.leases.renew().await {
            Ok(unextended) => unextended,
            Err(RepoError::ClaimLockBusy) => {
                // A claim holds the context's claim lock or is queued for it. Nothing was
                // renewed and nothing is known lost: each check keeps its deadline, the pass goes on
                // to the next context, and the next pass comes sooner.
                report(RenewalReport::Busy(checks));
                return true;
            }
            Err(error) => {
                report(RenewalReport::Failed(checks, error));
                return false;
            }
        };
        !unextended.is_empty() && self.lose_unless_live(&unextended, report).await
    }

    /// `CheckLoop._may_be_lost`: whether a renewal that extended nothing for the check of
    /// `monitor_id` holding `token` may mean its lease is gone. Not once that check has ended: it is
    /// no longer its monitor's running check, so no task is left to cancel (a later check of the
    /// monitor holds a token of its own). Nor when its lease says otherwise ([`running::lease_may_be_lost`]).
    fn may_be_lost(&self, monitor_id: &str, token: uuid::Uuid) -> bool {
        self.leases.may_be_lost(monitor_id, token)
    }

    /// `CheckLoop._lose_unless_live`: a renewal extended nothing for `checks`. It skips a
    /// row another transaction holds, so each lease is either gone or only locked: read which are
    /// still live, without a lock, and cancel the checks whose lease is gone. A live one keeps its
    /// deadline and is asked again on the next pass; returns whether there was one, so that pass comes
    /// sooner. A read that fails loses nothing: the deadlines stand.
    async fn lose_unless_live(
        &self,
        checks: &[(String, uuid::Uuid)],
        report: impl FnOnce(RenewalReport),
    ) -> bool {
        let live = match self.leases.live_check_leases(checks).await {
            Ok(live) => live,
            Err(error) => {
                report(RenewalReport::LiveReadFailed(checks.len(), error));
                return false;
            }
        };
        let mut locked = 0;
        for (monitor_id, token) in checks {
            // It ended, gave its lease up or began writing while the read ran: left alone.
            if !self.may_be_lost(monitor_id, *token) {
                continue;
            }
            if live.contains(token) {
                locked += 1;
            } else {
                self.leases.lose(monitor_id, *token);
            }
        }
        if locked > 0 {
            report(RenewalReport::Locked(locked));
        }
        locked > 0
    }
}

enum RenewalReport {
    Busy(usize),
    Failed(usize, RepoError),
    LiveReadFailed(usize, RepoError),
    Locked(usize),
}

impl CheckLoop {
    fn report_renewal(&self, control: &CheckControl<'_>, report: RenewalReport) {
        match report {
            RenewalReport::LiveReadFailed(checks, error) => tracing::warn!(
                exception.message = %error,
                "monitor_evaluator.renew_failed{} checks={}: could not read whether the leases a \
                 renewal did not extend are live",
                self.config.words.field(control.context_key()),
                checks
            ),
            RenewalReport::Busy(checks) => tracing::warn!(
                "monitor_evaluator.renew_busy{} checks={}: a claim holds the{} claim \
                 lock or is queued for it; nothing renewed, trying again in {}s",
                self.config.words.field(control.context_key()),
                checks,
                self.config.words.possessive(),
                crate::logline::py_fixed(self.config.renew_busy_retry_seconds, 1)
            ),
            RenewalReport::Failed(checks, error) => tracing::warn!(
                exception.message = %error,
                "monitor_evaluator.renew_failed{} checks={}",
                self.config.words.field(control.context_key()),
                checks
            ),
            RenewalReport::Locked(locked) => tracing::info!(
                "monitor_evaluator.renew_locked{} checks={}: another transaction holds the row; the \
                 lease is live and nothing was renewed, trying again in {}s",
                self.config.words.field(control.context_key()),
                locked,
                py_fixed(self.config.renew_busy_retry_seconds, 1)
            ),
        }
    }
}

impl CheckLoop {
    /// Cancel each check at its local deadline ([`CheckLoop::enforce_deadlines`]), waking at the
    /// nearest deadline or every [`DEADLINE_TICK_SECONDS`]. No I/O: no renewal, claim or lock delays it.
    pub async fn deadlines(self: Arc<Self>) {
        loop {
            self.enforce_deadlines();
            let now = self.clock.monotonic();
            let nearest = {
                let state = self.state();
                state
                    .running
                    .values()
                    .filter_map(RunningCheck::deadline)
                    .fold(now + DEADLINE_TICK_SECONDS, f64::min)
            };
            self.clock
                .sleep((nearest - now).clamp(0.0, DEADLINE_TICK_SECONDS))
                .await;
        }
    }

    /// A check that couldn't renew never outlives its lease (its write phase is fenced instead).
    pub fn enforce_deadlines(&self) {
        let deadline = LeaseLoss::Deadline(self.clock.monotonic());
        let expired: Vec<(String, uuid::Uuid)> = {
            let state = self.state();
            let mut checks: Vec<(String, uuid::Uuid)> = state
                .running
                .iter()
                .filter(|(_, running)| deadline.applies(&running.lease.get()))
                .map(|(monitor_id, running)| (monitor_id.clone(), running.claimed.lease_token))
                .collect();
            checks.sort();
            checks
        };
        for (monitor_id, token) in expired {
            // Read again as it is marked: a renewal may have landed, or the check begun writing.
            self.lose(&monitor_id, token, deadline);
        }
    }

    /// The lease of the running check of `monitor_id` that holds `token`: none once that check has
    /// ended, even while a later check of the same monitor runs (its lease is its own).
    fn lease_held(&self, monitor_id: &str, token: uuid::Uuid) -> Option<Arc<Lease>> {
        self.state()
            .running
            .get(monitor_id)
            .filter(|running| running.holds(token))
            .map(|running| running.lease.clone())
    }

    /// Cancel the running check of `monitor_id` that holds `token`, when `loss` applies to its lease: found
    /// by its token and marked lost under the locks, so never a later check of the same monitor, nor
    /// one that began writing or was cancelled meanwhile.
    fn lose(&self, monitor_id: &str, token: uuid::Uuid, loss: LeaseLoss) {
        let found = {
            let state = self.state();
            state
                .running
                .get(monitor_id)
                .and_then(|running| running.lose(token, loss))
        };
        let Some((context_key, cancel)) = found else {
            return;
        };
        tracing::warn!(
            "monitor_evaluator.lease_lost{} monitor_id={}: {}; cancelling the check",
            self.config.words.field(&context_key),
            monitor_id,
            loss.reason()
        );
        cancel.set();
    }

    // -- shutdown --------------------------------------------------------------

    pub fn stop_claiming(&self) {
        self.state().stopping = true;
        self.wake.set();
    }

    /// Shutdown began (SIGTERM or the parser-memory restart): after any heartbeat already on its way,
    /// one that says this replica is draining, so peers and the staff switch stop counting it at once
    /// rather than for the minute a heartbeat stays fresh. No healthy heartbeat follows it.
    pub async fn record_draining_heartbeat(&self) {
        let Some(store) = self.heartbeats.clone() else {
            return;
        };
        let in_flight = {
            let mut state = self.state();
            state.stopping = true;
            state.switch_heartbeat.take()
        };
        if let Some(task) = in_flight {
            let _ = task.await;
        }
        store.record_draining(self.config.replica.clone()).await;
    }

    /// Let running checks finish until `deadline_mono`, cancel the rest, then release their leases.
    /// Claims already sent are waited for first (within the same budget), so a check one of them
    /// returns is either handed back or seen here as running.
    pub async fn drain(&self, deadline_mono: f64) {
        self.stop_claiming();
        self.claims
            .settled(deadline_mono - self.clock.monotonic())
            .await;
        let pending: Vec<Arc<Event>> = self
            .state()
            .running
            .values()
            .map(|running| running.done.clone())
            .collect();
        // With no budget left, nothing still waiting to start is let start.
        let remaining = deadline_mono - self.clock.monotonic();
        if !pending.is_empty() && remaining > 0.0 {
            let wait = futures::future::join_all(pending.iter().map(|done| done.wait()));
            let _ = tokio::time::timeout(seconds(remaining), wait).await;
        }
        let unfinished: Vec<Unfinished> = {
            let state = self.state();
            let mut unfinished: Vec<Unfinished> = state
                .running
                .iter()
                .filter_map(|(monitor_id, running)| running.stop(monitor_id))
                .collect();
            unfinished.sort_by(|a, b| a.monitor_id.cmp(&b.monitor_id));
            unfinished
        };
        for check in &unfinished {
            check.cancel.set();
        }
        futures::future::join_all(unfinished.iter().map(|check| check.done.wait())).await;
        // Cancelled first, released only now: another replica takes each straight away.
        for check in &unfinished {
            self.control(&check.context_key)
                .release_unfinished(check)
                .await;
            // The check it cancelled, by its token.
            {
                let mut state = self.state();
                if state
                    .running
                    .get(&check.monitor_id)
                    .is_some_and(|running| running.holds(check.token))
                {
                    state.running.remove(&check.monitor_id);
                }
            }
        }
        if !unfinished.is_empty() {
            tracing::info!(
                "monitor_evaluator.drained_checks cancelled_and_released={}",
                unfinished.len()
            );
        }
    }
}

impl CheckControl<'_> {
    /// Checks a claim returned once shutdown had begun, or once its context had left the check list:
    /// handed back at once (`release`, the due point unchanged), never started.
    async fn release_claimed(&self, claimed: &[ClaimedCheck], why: HandBack) {
        let context_key = self.context_key();
        for check in claimed {
            if let Err(error) = self.release(&check.monitor_id, check.lease_token).await {
                tracing::warn!(
                    exception.message = %error,
                    "monitor_evaluator.release_failed{} monitor_id={}: its lease runs out instead",
                    self.words().field(&context_key),
                    check.monitor_id
                );
            }
        }
        if claimed.is_empty() {
            return;
        }
        match why {
            HandBack::Stopping => tracing::info!(
                "monitor_evaluator.claimed_after_stop{} released={}: a claim sent before shutdown began \
                 returned after it; its checks were handed back, not started",
                self.words().field(&context_key),
                claimed.len()
            ),
            HandBack::Left => tracing::info!(
                "monitor_evaluator.claimed_after_leaving{} released={}: a claim sent while the evaluation context \
                 was on this evaluator's check list returned after it left; its checks were handed back, not \
                 started",
                self.words().field(&context_key),
                claimed.len()
            ),
        }
    }

    async fn release_unfinished(&self, check: &Unfinished) {
        if let Err(error) = self.release(&check.monitor_id, check.token).await {
            tracing::warn!(
                exception.message = %error,
                "monitor_evaluator.release_failed{} monitor_id={}: its lease runs out instead",
                self.words().field(&check.context_key),
                check.monitor_id
            );
        }
    }
}

#[cfg(test)]
impl CheckLoop {
    /// Forget when each context is next due, so the next round claims in all of them.
    pub(crate) fn clear_next_rounds(&self) {
        self.state().next_round_at.clear();
    }

    /// How many contexts each per-context map holds: next rounds, due times, backoffs.
    pub(crate) fn kept(&self) -> [usize; 3] {
        let state = self.state();
        [
            state.next_round_at.len(),
            state.due_known_at.len(),
            state.backoffs.len(),
        ]
    }
}

#[cfg(test)]
mod tests;
