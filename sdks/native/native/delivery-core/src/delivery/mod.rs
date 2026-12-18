//! Rust delivery of Observation batches: `struct-obs-dlv` threads (two by default, or as many as
//! the host asks for) take batches from the ring's one batcher and send them to Struct. A host
//! that turns on the health lane also gets one `struct-obs-hlth` thread, which sends health
//! batches only, under a retry policy of its own: a health report never waits behind captured
//! events or their retries. No host thread and no host lock (CPython: the
//! interpreter lock) is involved in delivery: these threads never touch a host object.
//!
//! - **The batcher is the source's.** A [`Source`] hands out encoded, compressed batches
//!   (compact batches in wire format 2), waits without polling, and settles each batch exactly
//!   once.
//! - **Retries** follow the retry policy ([`retry`]): one 60 s budget per
//!   batch, the same bytes every attempt, backoff with jitter, `Retry-After` in both forms, the
//!   last attempt at the end of the budget, and a per-attempt timeout scaled by the body.
//! - **Shutdown** sets a deadline. An attempt that starts after it is set has its timeout cut to
//!   it, no backoff is waited past it, and a batch still in hand at it settles
//!   `shutdown_abandoned`. An attempt already running keeps its timeout, and its result counts
//!   unless shutdown has already abandoned its lease.
//! - **Faults.** Each thread starts with every signal blocked. A panic is caught at the thread's
//!   top, counted, and the thread runs again after a backoff; a thread that cannot start is
//!   counted, never raised.
#![forbid(unsafe_code)]

pub mod host_trust;
pub mod http;
pub mod retry;
pub mod status;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::guard;
use http::{Answer, Client, Reason, Route};
use retry::Policy;

/// `Delivery::new`'s data senders: two let delivery continue while one waits on a hung receiver.
pub const SENDERS: usize = 2;
/// How often a batch waiting out its backoff asks its send gate.
const GATE_SLICE: Duration = Duration::from_millis(250);
/// The first wait before a panicked sender runs again; doubles to `RESTART_MAX`.
const RESTART_MIN: Duration = Duration::from_millis(100);
const RESTART_MAX: Duration = Duration::from_secs(30);

/// One encoded batch, owned by the sender that took it until it settles.
pub trait Batch: Send {
    /// The request body, gzip'd once: every attempt sends the same bytes.
    fn body(&self) -> &[u8];
    /// The events it carries.
    fn records(&self) -> usize;
    /// The metric points it carries, counted apart from events: they are another signal.
    fn points(&self) -> usize {
        0
    }
    /// Ingest acknowledged the batch (a 2xx answer, partial success included): what its
    /// trailer carried has arrived.
    fn accepted(&self) {}
    /// Whether it may still be sent, for a batch its host can withdraw: asked before every
    /// attempt (`false`) and again just before the attempt's first write to the receiver, after
    /// connecting (`true`). A batch it refuses settles `retired` and gets no further attempt; a
    /// request whose first write already started is not recalled. `None`, always sendable.
    fn send_gate(&self) -> Option<SendGate> {
        None
    }
    /// Ends the batch's lease. False when shutdown had already settled it (abandoned), so its
    /// outcome must not be counted twice.
    fn settle(self: Box<Self>) -> bool;
}

/// A batch's [`Batch::send_gate`]: true while it may still be sent. Its argument is true when
/// asked just before the first write.
pub type SendGate = Arc<dyn Fn(bool) -> bool + Send + Sync>;

/// Where batches come from: the ring's one batcher.
pub trait Source: Send + Sync {
    /// The next due batch, waiting until `until` at most. Wakes, without polling, when the ring
    /// becomes non-empty, a full batch is ready, the oldest record's delay passes, a flush is
    /// asked for, or the source closes. `None` on timeout, once closed and drained, and at once
    /// if `wake` ran since `wakes` returned `seen`.
    fn take(&self, until: Instant, seen: u64) -> Option<Box<dyn Batch>>;
    /// How many times `wake` has run. Read before the caller looks at its deadline, so a wake
    /// between that look and `take` ends the wait instead of being slept through.
    fn wakes(&self) -> u64;
    /// Closed and nothing left to take.
    fn drained(&self) -> bool;
    /// Wakes every waiting `take`, for shutdown.
    fn wake(&self);
    /// At the shutdown deadline: ends the lease of every batch taken and not yet settled, so a
    /// sender still blocked in an attempt settles nothing later. Returns their records and
    /// metric points.
    fn abandon_in_hand(&self) -> (usize, usize);
    /// The receiver has no route for these batches (a final 404, 405 or 415): stop producing
    /// them. What is queued is still sent, and refused the same way.
    fn route_missing(&self) {}
}

/// How each admitted record ended, as the export branch counts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    Accepted,
    Rejected,
    RetryExhausted,
    ShutdownAbandoned,
    /// Its host withdrew it before the next attempt: no further attempts.
    Retired,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::RetryExhausted => "retry_exhausted",
            Self::ShutdownAbandoned => "shutdown_abandoned",
            Self::Retired => "retired",
        }
    }
}

/// What delivery has done, read by the export branch's stats and the configuration request.
#[derive(Default)]
struct Tally {
    /// Records per (outcome, `error.type` of the batch's last failure, or empty).
    outcomes: BTreeMap<(Outcome, String), u64>,
    /// Metric points, the same way.
    points: BTreeMap<(Outcome, String), u64>,
    /// Records that may have reached the server although their batch ended unacknowledged.
    acceptance_unknown: u64,
    /// Accepted records whose reply could not say how many were refused.
    rejection_unknown: u64,
    last_failure: Option<Reason>,
    /// When the last failure happened, on `monotonic_nanos`.
    last_failure_at: u64,
    /// The start probe's answer: `None` until it ran, else whether Struct's batch route answered
    /// (any HTTP status) or why not.
    probe: Option<Result<(), Reason>>,
}

/// The current routing set's client, and its version.
type Current = Option<(u64, Arc<Client>)>;

struct Shared {
    /// The fork generation these threads were started in. A forked child never uses them.
    armed: u64,
    source: Arc<dyn Source>,
    route: Route,
    policy: Policy,
    routing: Mutex<Current>,
    /// The shutdown deadline, once `close` set one.
    halt: Mutex<Option<Instant>>,
    halted: Condvar,
    tally: Mutex<Tally>,
    /// Wall-clock milliseconds of the last accepted batch; 0 for never.
    last_success_ms: AtomicU64,
    /// The same on the monotonic clock (`monotonic_nanos`), for ages; 0 for never.
    last_success_at: AtomicU64,
    /// Batches a sender holds and has not settled.
    in_hand: AtomicUsize,
    /// Each held batch: an ID, its records, and whether it may have reached the server (some of
    /// a request was written in the attempt now running, set by the HTTP layer; or an earlier
    /// attempt may have arrived). Shutdown notes these, and only these, `acceptance_unknown`.
    holds: Mutex<Vec<(u64, u64, Arc<http::Wire>)>>,
    next_hold: AtomicU64,
    attempts: AtomicU64,
    batches: AtomicU64,
    panics: AtomicU64,
    spawn_failures: AtomicU64,
    rng: AtomicU64,
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

impl Shared {
    /// Records of held batches that may have reached the server.
    #[cfg(test)]
    fn maybe_in_hand(&self) -> u64 {
        self.holds.lock().map_or(0, |holds| {
            holds
                .iter()
                .filter(|(_, _, flag)| flag.is_written())
                .map(|(_, records, _)| *records)
                .fold(0_u64, u64::saturating_add)
        })
    }

    fn deadline(&self) -> Option<Instant> {
        self.halt.lock().ok().and_then(|halt| *halt)
    }

    /// At shutdown's deadline: gives up every held batch, so no later write of any starts (one in
    /// progress keeps its timeout).
    /// Returns the records of those that may have arrived, each counted here once (a sender's
    /// panic then counts none of them).
    fn abandon_unwritten(&self) -> u64 {
        self.holds.lock().map_or(0, |holds| {
            holds
                .iter()
                .filter(|(_, _, flag)| flag.abandon())
                .map(|(_, records, _)| *records)
                .fold(0_u64, u64::saturating_add)
        })
    }

    /// A draw in `[0, 1)`, for jitter only: xorshift seeded from the OS.
    /// Advanced with a compare-and-swap, so two senders drawing at once get different draws.
    fn uniform(&self) -> f64 {
        let step = |mut x: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut seen = self.rng.load(Ordering::Relaxed);
        let x = loop {
            let next = step(seen);
            match self
                .rng
                .compare_exchange_weak(seen, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break next,
                Err(current) => seen = current,
            }
        };
        (x >> 11) as f64 / (1_u64 << 53) as f64
    }

    /// Counts a settled batch's records. Counted only if the batch was still this sender's: a
    /// lease shutdown already abandoned was counted there.
    fn settle(
        &self,
        held: &mut Held<'_>,
        batch: Box<dyn Batch>,
        outcome: Outcome,
        reason: Option<Reason>,
        unknown: bool,
    ) {
        let records = u64::try_from(batch.records()).unwrap_or(u64::MAX);
        let points = u64::try_from(batch.points()).unwrap_or(u64::MAX);
        // Counted before the lease ends: a flush the lease releases then always finds its
        // outcome. Lock order: `tally`, then the source's own locks.
        let Ok(mut tally) = self.tally.lock() else {
            held.maybe(false);
            let _ = batch.settle();
            return;
        };
        // Cleared while `tally` is held, so shutdown never reads it for a batch already gone.
        held.maybe(false);
        if !batch.settle() {
            return;
        }
        {
            let cause = match outcome {
                Outcome::Rejected | Outcome::RetryExhausted => {
                    reason.map(Reason::metric).unwrap_or_default()
                }
                _ => String::new(),
            };
            if points > 0 {
                let entry = tally.points.entry((outcome, cause.clone())).or_default();
                *entry = entry.saturating_add(points);
            }
            let entry = tally.outcomes.entry((outcome, cause)).or_default();
            *entry = entry.saturating_add(records);
            if unknown {
                tally.acceptance_unknown = tally.acceptance_unknown.saturating_add(records);
            }
        }
    }

    fn settle_accepted(&self, held: &mut Held<'_>, batch: Box<dyn Batch>, rejected: Option<u64>) {
        let records = u64::try_from(batch.records()).unwrap_or(u64::MAX);
        let points = u64::try_from(batch.points()).unwrap_or(u64::MAX);
        batch.accepted();
        let Ok(mut tally) = self.tally.lock() else {
            held.maybe(false);
            let _ = batch.settle();
            return;
        };
        // Cleared while `tally` is held, so shutdown never reads it for a batch already gone.
        held.maybe(false);
        if !batch.settle() {
            // Shutdown already counted it: a late answer changes nothing it reported.
            return;
        }
        self.last_success_ms.store(wall_ms(), Ordering::Relaxed);
        self.last_success_at.store(
            crate::event_queue::monotonic_nanos().max(1),
            Ordering::Relaxed,
        );
        {
            let refused = rejected.unwrap_or(0).min(records);
            if rejected.is_none() {
                tally.rejection_unknown = tally.rejection_unknown.saturating_add(records);
            }
            if refused > 0 {
                let entry = tally
                    .outcomes
                    .entry((Outcome::Rejected, String::new()))
                    .or_default();
                *entry = entry.saturating_add(refused);
            }
            let accepted = records.saturating_sub(refused);
            if accepted > 0 {
                let entry = tally
                    .outcomes
                    .entry((Outcome::Accepted, String::new()))
                    .or_default();
                *entry = entry.saturating_add(accepted);
            }
            // A batch carries events or metric points, never both, so a refusal count names
            // whichever it carries.
            if points > 0 {
                let refused = rejected.unwrap_or(0).min(points);
                for (outcome, count) in [
                    (Outcome::Rejected, refused),
                    (Outcome::Accepted, points.saturating_sub(refused)),
                ] {
                    if count > 0 {
                        let entry = tally.points.entry((outcome, String::new())).or_default();
                        *entry = entry.saturating_add(count);
                    }
                }
            }
        }
    }

    fn note_failure(&self, reason: Reason) {
        if let Ok(mut tally) = self.tally.lock() {
            tally.last_failure = Some(reason);
            tally.last_failure_at = crate::event_queue::monotonic_nanos();
        }
    }

    /// Waits until `ends`; false as soon as shutdown would end first.
    fn sleep_until(&self, ends: Instant) -> bool {
        self.sleep_until_within(ends, ends)
    }

    /// `sleep_until(ends)`, waking at `wake` (no later than `ends`) to look again.
    fn sleep_until_within(&self, wake: Instant, ends: Instant) -> bool {
        let Ok(mut halt) = self.halt.lock() else {
            return false;
        };
        loop {
            if halt.is_some_and(|deadline| ends >= deadline) {
                return false;
            }
            let remaining = wake.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            let Ok((next, _)) = self.halted.wait_timeout(halt, remaining) else {
                return false;
            };
            halt = next;
        }
    }

    /// The client of the routing set current now.
    fn current(&self) -> Current {
        self.routing.lock().ok().and_then(|current| current.clone())
    }

    /// The next batch, or `None` when delivery is over: shut down and drained, or past the
    /// deadline. While nothing is queued it waits up to an hour at a time, woken by the source.
    fn acquire(&self) -> Option<Box<dyn Batch>> {
        loop {
            // Before the deadline is read: `close` sets the deadline, then wakes, so a close
            // that this read of the deadline misses shows up as a wake `take` won't sleep past.
            let seen = self.source.wakes();
            let now = Instant::now();
            let deadline = self.deadline();
            if deadline.is_some_and(|deadline| now >= deadline) {
                return None;
            }
            // With no deadline, a long wait: the source wakes it when there is work.
            let until = deadline
                .unwrap_or_else(|| now.checked_add(Duration::from_secs(3600)).unwrap_or(now));
            match self.source.take(until, seen) {
                Some(batch) => {
                    self.batches.fetch_add(1, Ordering::Relaxed);
                    return Some(batch);
                }
                // Closed and empty: delivery is over, with or without a deadline.
                None if self.source.drained() => return None,
                // A source that answers at once without being drained (a poisoned lock, say)
                // is never spun on.
                None if Instant::now() < until => {
                    let pause = Instant::now()
                        .checked_add(Duration::from_millis(10))
                        .unwrap_or(until);
                    if !self.sleep_until(pause) {
                        return None;
                    }
                }
                None => {}
            }
        }
    }

    /// Sends one batch until it has its outcome.
    fn deliver(&self, batch: Box<dyn Batch>, client: &mut Current) {
        let mut held = Held::new(self, batch.records());
        self.deliver_held(batch, client, &mut held);
    }

    fn deliver_held(&self, batch: Box<dyn Batch>, client: &mut Current, held: &mut Held<'_>) {
        let started = Instant::now();
        let budget_ends = started.checked_add(self.policy.budget).unwrap_or(started);
        let base = self.policy.attempt_timeout(batch.body().len());
        let mut attempt = 0_u32;
        let mut maybe_delivered = false;
        let mut last: Option<Reason> = None;
        let gate = batch.send_gate();
        loop {
            let now = Instant::now();
            let close_remaining = self
                .deadline()
                .map(|deadline| deadline.saturating_duration_since(now));
            if close_remaining.is_some_and(|remaining| remaining.is_zero()) {
                self.settle(
                    held,
                    batch,
                    Outcome::ShutdownAbandoned,
                    last,
                    maybe_delivered,
                );
                return;
            }
            if gate.as_ref().is_some_and(|gate| !gate(false)) {
                self.settle(held, batch, Outcome::Retired, last, maybe_delivered);
                return;
            }
            let mut timeout = close_remaining.map_or(base, |remaining| base.min(remaining));
            if attempt > 0 {
                // The first attempt always runs, however little budget is left.
                let budget_left = budget_ends.saturating_duration_since(now);
                if budget_left.is_zero() {
                    self.settle(held, batch, Outcome::RetryExhausted, last, maybe_delivered);
                    return;
                }
                timeout = timeout.min(budget_left);
            }
            // The set current as this attempt starts. A changed set drops this sender's hold on
            // the old client first; its pool closes once its last holder lets it go.
            let current = self.current();
            if client.as_ref().map(|(version, _)| *version) != current.as_ref().map(|(v, _)| *v) {
                *client = current;
            }
            let Some((_, sender)) = client.as_ref() else {
                // No routing set yet: Python pushes one before starting the threads, so this is
                // a fault. Treated as a failed attempt, retried within the budget.
                last = Some(Reason::Setup);
                self.note_failure(Reason::Setup);
                attempt = attempt.saturating_add(1);
                if let Err(outcome) = self.back_off(attempt, None, budget_ends, gate.as_ref()) {
                    self.settle(held, batch, outcome, last, maybe_delivered);
                    return;
                }
                continue;
            };
            self.attempts.fetch_add(1, Ordering::Relaxed);
            let answer = sender.send_watched(
                &self.route,
                batch.body(),
                timeout,
                Some(&held.flag),
                gate.as_ref(),
            );
            attempt = attempt.saturating_add(1);
            match answer {
                Answer::Accepted { rejected } => {
                    self.settle_accepted(held, batch, rejected);
                    return;
                }
                Answer::Withdrawn => {
                    self.settle(held, batch, Outcome::Retired, last, maybe_delivered);
                    return;
                }
                Answer::Rejected { reason } => {
                    if matches!(reason, Reason::Status(404 | 405 | 415)) {
                        self.source.route_missing();
                    }
                    self.note_failure(reason);
                    self.settle(
                        held,
                        batch,
                        Outcome::Rejected,
                        Some(reason),
                        maybe_delivered,
                    );
                    return;
                }
                Answer::Retryable {
                    retry_after,
                    maybe_delivered: maybe,
                    reason,
                } => {
                    self.note_failure(reason);
                    last = Some(reason);
                    maybe_delivered |= maybe;
                    held.maybe(maybe_delivered);
                    if let Err(outcome) =
                        self.back_off(attempt, retry_after, budget_ends, gate.as_ref())
                    {
                        self.settle(held, batch, outcome, last, maybe_delivered);
                        return;
                    }
                }
            }
        }
    }

    /// Waits out the backoff before attempt `attempt + 1`. `Err` with the batch's outcome when it
    /// must end now: the budget can't cover another attempt (`retry_exhausted`), shutdown would
    /// end before the wait does (`shutdown_abandoned`), or its send gate refused it while it
    /// waited (`retired`), asked every `GATE_SLICE`, so a withdrawn or expired batch lets go of
    /// its records within that rather than at its next attempt.
    fn back_off(
        &self,
        attempt: u32,
        retry_after: Option<f64>,
        budget_ends: Instant,
        gate: Option<&SendGate>,
    ) -> Result<(), Outcome> {
        let now = Instant::now();
        let remaining = budget_ends.saturating_duration_since(now).as_secs_f64();
        let delay = self
            .policy
            .next_delay(attempt, retry_after, remaining, self.uniform())
            .ok_or(Outcome::RetryExhausted)?;
        let ends = Duration::try_from_secs_f64(delay)
            .ok()
            .and_then(|delay| now.checked_add(delay))
            .unwrap_or(now);
        loop {
            let wake = Instant::now()
                .checked_add(GATE_SLICE)
                .map_or(ends, |slice| slice.min(ends));
            if !self.sleep_until_within(wake, ends) {
                return Err(Outcome::ShutdownAbandoned);
            }
            if wake >= ends {
                return Ok(());
            }
            if gate.is_some_and(|gate| !gate(false)) {
                return Err(Outcome::Retired);
            }
        }
    }

    /// One request to the batch route at start, so a process whose delivery cannot reach Struct
    /// says so on its next configuration request even before it has a batch to send. Any HTTP
    /// answer means the route is reachable. Never retried.
    fn probe(&self) {
        let Some((_, client)) = self.current() else {
            return;
        };
        let answer = client.probe(&self.route);
        if let Ok(mut tally) = self.tally.lock() {
            tally.probe = Some(answer);
        }
    }

    /// One sender's life: batches until delivery is over.
    fn run(&self) {
        let mut client: Current = None;
        while self.armed == crate::fork::generation() {
            let Some(batch) = self.acquire() else {
                return;
            };
            self.deliver(batch, &mut client);
        }
    }

    /// The sender thread's top: runs `run`, and after a panic counts it and runs it again after
    /// a backoff, until delivery is over.
    fn sender(self: &Arc<Self>, probe: bool) {
        crate::event_ring::block_signals();
        if probe {
            let _ = guard::contain(|| self.probe());
        }
        let mut wait = RESTART_MIN;
        loop {
            match guard::contain(|| self.run()) {
                Ok(()) => return,
                Err(_) => {
                    self.panics.fetch_add(1, Ordering::Relaxed);
                    let ends = Instant::now()
                        .checked_add(wait)
                        .unwrap_or_else(Instant::now);
                    if !self.sleep_until(ends) {
                        return;
                    }
                    wait = wait.saturating_mul(2).min(RESTART_MAX);
                }
            }
        }
    }
}

/// The delivery owner: its threads and their shared state, for the data senders and, when the
/// host turned it on, the health lane's one sender.
pub struct Delivery {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// How many data senders `start` keeps running.
    senders: usize,
    health: Option<Lane>,
}

/// The health lane's sender: its own shared state (source, retry policy, outcomes) and thread.
struct Lane {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// How many senders run, of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Started {
    pub data: usize,
    pub health: usize,
}

/// What `Delivery::stats` reports.
pub struct Stats {
    pub outcomes: Vec<(&'static str, String, u64)>,
    /// Metric points by outcome and cause, as `outcomes`.
    pub points: Vec<(&'static str, String, u64)>,
    pub acceptance_unknown: u64,
    pub rejection_unknown: u64,
    pub last_failure: Option<Reason>,
    pub last_success_ms: u64,
    /// Seconds since the last accepted batch, the last failure, and the probe's answer.
    pub success_age: Option<f64>,
    pub failure_age: Option<f64>,
    /// When those two happened, on `monotonic_nanos`: lanes read one after the other compare
    /// these, as their ages come from different clock readings.
    pub success_at: Option<u64>,
    pub failure_at: Option<u64>,
    pub probe: Option<Result<(), Reason>>,
    pub counters: [(&'static str, u64); 6],
    /// The health lane's sender, read the same way, when the lane is on.
    pub health: Option<Box<Stats>>,
}

impl Shared {
    fn new(source: Arc<dyn Source>, route: Route, policy: Policy) -> Self {
        let mut bytes = [0_u8; 8];
        let seed = if getrandom::fill(&mut bytes).is_ok() {
            u64::from_le_bytes(bytes)
        } else {
            0x9E37_79B9_7F4A_7C15
        } | 1;
        Self {
            armed: crate::fork::generation(),
            source,
            route,
            policy,
            routing: Mutex::new(None),
            halt: Mutex::new(None),
            halted: Condvar::new(),
            tally: Mutex::new(Tally::default()),
            last_success_ms: AtomicU64::new(0),
            last_success_at: AtomicU64::new(0),
            in_hand: AtomicUsize::new(0),
            holds: Mutex::new(Vec::new()),
            next_hold: AtomicU64::new(0),
            attempts: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            spawn_failures: AtomicU64::new(0),
            rng: AtomicU64::new(seed),
        }
    }

    /// Makes `client` the routing set every later attempt uses. Sets can arrive out of order
    /// (the poller, and a ring that starts later handing over the last one it saw): an older set
    /// never replaces a newer one.
    fn set_routing(&self, version: u64, client: Arc<Client>) {
        if let Ok(mut current) = self.routing.lock() {
            if current.as_ref().is_none_or(|(held, _)| version > *held) {
                *current = Some((version, client));
            }
        }
    }

    /// Sets the shutdown deadline, unless an earlier one is set, and wakes every sender.
    fn close_at(&self, deadline: Instant) {
        if let Ok(mut halt) = self.halt.lock() {
            if halt.is_none_or(|current| deadline < current) {
                *halt = Some(deadline);
            }
        }
        self.halted.notify_all();
        self.source.wake();
    }

    /// Starts senders named `name` until `count` run in `threads`; the first to start probes
    /// the route when `probe`. A thread that cannot start is counted. Returns how many run.
    fn spawn(
        self: &Arc<Self>,
        threads: &Mutex<Vec<JoinHandle<()>>>,
        count: usize,
        name: &str,
        probe: bool,
    ) -> usize {
        let Ok(mut threads) = threads.lock() else {
            return 0;
        };
        let mut tries = 0;
        while threads.len() < count && tries < count {
            tries = tries.saturating_add(1);
            let shared = Arc::clone(self);
            // The first sender that starts probes, even if an earlier spawn failed.
            let probe = probe && threads.is_empty();
            match std::thread::Builder::new()
                .name(name.into())
                .spawn(move || shared.sender(probe))
            {
                Ok(handle) => threads.push(handle),
                Err(_) => {
                    self.spawn_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        threads.len()
    }

    /// Waits until every sender in `threads` has ended, or `until`. True if they all did.
    fn join(&self, threads: &Mutex<Vec<JoinHandle<()>>>, until: Instant) -> bool {
        loop {
            let Ok(mut held) = threads.lock() else {
                return false;
            };
            let (finished, running): (Vec<_>, Vec<_>) =
                held.drain(..).partition(JoinHandle::is_finished);
            *held = running;
            for handle in finished {
                let _ = handle.join();
            }
            if held.is_empty() {
                return true;
            }
            drop(held);
            if Instant::now() >= until {
                return false;
            }
            self.source.wake();
            // Join has no timeout in std; the senders end within one wake of the deadline.
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Shutdown's second half for the senders in `threads`: waits until the deadline, then gives
    /// up on what they still hold, counted `shutdown_abandoned`. True if every one ended.
    fn finish(&self, threads: &Mutex<Vec<JoinHandle<()>>>) -> bool {
        let until = self.deadline().unwrap_or_else(Instant::now);
        if self.join(threads, until) {
            return true;
        }
        // Counted under `tally`, as a sender counts a settle: a sender that settles its batch
        // first counts it, and then nothing is left here to abandon.
        let Ok(mut tally) = self.tally.lock() else {
            return false;
        };
        // Each held batch is given up now, so its sender can't write it after shutdown returns;
        // those with some of a request written may have arrived.
        let maybe = self.abandon_unwritten();
        let (records, points) = self.source.abandon_in_hand();
        let records = u64::try_from(records).unwrap_or(u64::MAX);
        let points = u64::try_from(points).unwrap_or(u64::MAX);
        if points > 0 {
            let entry = tally
                .points
                .entry((Outcome::ShutdownAbandoned, String::new()))
                .or_default();
            *entry = entry.saturating_add(points);
        }
        if records > 0 {
            let entry = tally
                .outcomes
                .entry((Outcome::ShutdownAbandoned, String::new()))
                .or_default();
            *entry = entry.saturating_add(records);
            // Only a batch with an attempt on the wire, or an earlier one that may have arrived,
            // may have reached the server.
            tally.acceptance_unknown = tally.acceptance_unknown.saturating_add(maybe.min(records));
        }
        false
    }

    fn release_routing(&self) {
        if let Ok(mut current) = self.routing.lock() {
            *current = None;
        }
    }

    fn stats(&self, threads: &Mutex<Vec<JoinHandle<()>>>) -> Stats {
        // Both times are read under `tally`, where outcomes are written, and the clock after
        // them: the two ages come from one reading, so their order is the outcomes' order.
        let age = |now: u64, at: u64| (at > 0).then(|| now.saturating_sub(at) as f64 / 1e9);
        let (
            outcomes,
            points,
            acceptance_unknown,
            rejection_unknown,
            last_failure,
            success_at,
            failure_at,
            success_age,
            failure_age,
            probe,
        ) = match self.tally.lock() {
            Ok(tally) => {
                let success_at = self.last_success_at.load(Ordering::Acquire);
                let failure_at = tally.last_failure_at.max(1);
                let now = crate::event_queue::monotonic_nanos();
                (
                    tally
                        .outcomes
                        .iter()
                        .map(|((outcome, cause), count)| (outcome.name(), cause.clone(), *count))
                        .collect(),
                    tally
                        .points
                        .iter()
                        .map(|((outcome, cause), count)| (outcome.name(), cause.clone(), *count))
                        .collect(),
                    tally.acceptance_unknown,
                    tally.rejection_unknown,
                    tally.last_failure,
                    (success_at > 0).then_some(success_at),
                    tally.last_failure.map(|_| failure_at),
                    age(now, success_at),
                    tally.last_failure.and(age(now, failure_at)),
                    tally.probe,
                )
            }
            Err(_) => (
                Vec::new(),
                Vec::new(),
                0,
                0,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
        };
        let running = threads
            .lock()
            .map(|threads| threads.iter().filter(|t| !t.is_finished()).count())
            .unwrap_or(0);
        Stats {
            outcomes,
            points,
            acceptance_unknown,
            rejection_unknown,
            last_failure,
            last_success_ms: self.last_success_ms.load(Ordering::Relaxed),
            success_age,
            failure_age,
            success_at,
            failure_at,
            probe,
            counters: [
                ("attempts", self.attempts.load(Ordering::Relaxed)),
                ("batches", self.batches.load(Ordering::Relaxed)),
                ("sender_panics", self.panics.load(Ordering::Relaxed)),
                (
                    "sender_spawn_failures",
                    self.spawn_failures.load(Ordering::Relaxed),
                ),
                (
                    "in_hand",
                    u64::try_from(self.in_hand.load(Ordering::Acquire)).unwrap_or(u64::MAX),
                ),
                ("senders", u64::try_from(running).unwrap_or(u64::MAX)),
            ],
            health: None,
        }
    }
}

/// A forked child's copy of the parent's join handles is leaked, never dropped: dropping one can
/// free the parent's thread parker on the child's side of the fork, which aborts on macOS (as
/// `Ring::drop` does for the keeper). No lock is taken: the parent may have held it at the fork.
fn forget_threads(threads: &mut Mutex<Vec<JoinHandle<()>>>) {
    if let Ok(threads) = threads.get_mut() {
        for handle in threads.drain(..) {
            std::mem::forget(handle);
        }
    }
}

impl Delivery {
    /// [`SENDERS`] data senders, and no health lane.
    pub fn new(source: Arc<dyn Source>, route: Route, policy: Policy) -> Self {
        Self {
            shared: Arc::new(Shared::new(source, route, policy)),
            threads: Mutex::new(Vec::new()),
            senders: SENDERS,
            health: None,
        }
    }

    /// `data_senders` data senders (at least one), and the health lane's one sender, which takes
    /// `health`'s batches only and retries them under `health_policy`, sharing no backoff or
    /// outcome with data. Both send on `route` through the same routing set
    /// ([`Delivery::set_routing`]); each sender holds at most one connection at a time. One
    /// `close` sets the deadline for both; `finish` is true only when both have ended.
    pub fn with_health(
        data: Arc<dyn Source>,
        route: Route,
        data_policy: Policy,
        data_senders: usize,
        health: Arc<dyn Source>,
        health_policy: Policy,
    ) -> Self {
        Self {
            shared: Arc::new(Shared::new(data, route.clone(), data_policy)),
            threads: Mutex::new(Vec::new()),
            senders: data_senders.max(1),
            health: Some(Lane {
                shared: Arc::new(Shared::new(health, route, health_policy)),
                threads: Mutex::new(Vec::new()),
            }),
        }
    }

    fn inherited(&self) -> bool {
        self.shared.armed != crate::fork::generation()
    }

    /// Makes `client` the routing set every later attempt uses.
    pub fn set_routing(&self, version: u64, client: Arc<Client>) {
        if self.inherited() {
            return;
        }
        if let Some(lane) = &self.health {
            lane.shared.set_routing(version, Arc::clone(&client));
        }
        self.shared.set_routing(version, client);
    }

    /// Starts the data senders not yet running, and the health sender if the lane is on.
    /// Returns how many data senders run. A thread that cannot start is counted; delivery runs
    /// with fewer.
    pub fn start(&self) -> usize {
        self.start_lanes().data
    }

    /// `start`, reporting the data senders and the health sender that run apart.
    pub fn start_lanes(&self) -> Started {
        if self.inherited() {
            return Started::default();
        }
        if self.deadline().is_some() {
            // Shutting down: a sender started now would only end again.
            return Started::default();
        }
        // The first data sender probes the route once, before its first batch.
        let data = self
            .shared
            .spawn(&self.threads, self.senders, "struct-obs-dlv", true);
        let health = self.health.as_ref().map_or(0, |lane| {
            lane.shared
                .spawn(&lane.threads, 1, "struct-obs-hlth", false)
        });
        Started { data, health }
    }

    /// Sets the shutdown deadline `timeout` from now and wakes every sender. What is queued is
    /// still sent until then.
    pub fn close(&self, timeout: Duration) {
        if self.inherited() {
            return;
        }
        let now = Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        self.shared.close_at(deadline);
        if let Some(lane) = &self.health {
            lane.shared.close_at(deadline);
        }
    }

    /// Shutdown: sends what is queued until `timeout` from now, then gives up on whatever a sender
    /// still holds, counted `shutdown_abandoned` (an attempt blocked on a hung receiver can't be
    /// cut short, so its sender finishes later and counts nothing). True if every sender ended.
    #[cfg(test)]
    pub fn shutdown(&self, timeout: Duration) -> bool {
        self.close(timeout);
        self.finish()
    }

    /// Shutdown's second half, after `close`: waits for the senders until the deadline `close`
    /// set, then abandons what they still hold. True if every sender, data and health, ended.
    pub fn finish(&self) -> bool {
        if self.inherited() {
            return true;
        }
        let data = self.shared.finish(&self.threads);
        let health = self
            .health
            .as_ref()
            .is_none_or(|lane| lane.shared.finish(&lane.threads));
        data && health
    }

    fn deadline(&self) -> Option<Instant> {
        self.shared.deadline()
    }

    /// After shutdown: lets go of the routing set's client, so its pool and idle connections
    /// close once no sender still holds it.
    pub fn release_routing(&self) {
        // No lock in a forked child: the parent may have held it at the fork.
        if self.inherited() {
            return;
        }
        self.shared.release_routing();
        if let Some(lane) = &self.health {
            lane.shared.release_routing();
        }
    }

    /// Waits until every sender has ended, or `until`. True if they all did.
    pub fn join(&self, until: Instant) -> bool {
        if self.inherited() {
            return true;
        }
        let data = self.shared.join(&self.threads, until);
        let health = self
            .health
            .as_ref()
            .is_none_or(|lane| lane.shared.join(&lane.threads, until));
        data && health
    }

    #[cfg(test)]
    pub fn in_hand(&self) -> usize {
        self.shared.in_hand.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> Stats {
        if self.inherited() {
            return Stats {
                outcomes: Vec::new(),
                points: Vec::new(),
                acceptance_unknown: 0,
                rejection_unknown: 0,
                last_failure: None,
                last_success_ms: 0,
                success_age: None,
                failure_age: None,
                success_at: None,
                failure_at: None,
                probe: None,
                counters: [
                    ("attempts", 0),
                    ("batches", 0),
                    ("sender_panics", 0),
                    ("sender_spawn_failures", 0),
                    ("in_hand", 0),
                    ("senders", 0),
                ],
                health: None,
            };
        }
        let mut stats = self.shared.stats(&self.threads);
        stats.health = self
            .health
            .as_ref()
            .map(|lane| Box::new(lane.shared.stats(&lane.threads)));
        stats
    }
}

impl Drop for Delivery {
    /// The owner is gone (garbage collected, or never shut down): the senders are asked to end,
    /// without a join. A waiting sender ends at once; one in an attempt keeps that attempt's
    /// timeout and ends after it returns. Whatever is still queued is not sent. In a forked child the parent's
    /// join handles are leaked, never dropped: dropping one can free the parent's thread parker
    /// on the child's side of the fork, which aborts on macOS (as `Ring::drop` does for the
    /// keeper). No lock is taken: the parent may have held it at the fork.
    fn drop(&mut self) {
        if self.inherited() {
            forget_threads(&mut self.threads);
            if let Some(lane) = &mut self.health {
                forget_threads(&mut lane.threads);
            }
            return;
        }
        self.close(Duration::ZERO);
    }
}

/// A batch a sender holds, for the counts shutdown reads. Dropped when the sender is done with
/// the batch, however it ends, a panic included.
struct Held<'a> {
    shared: &'a Shared,
    id: u64,
    records: u64,
    /// Set by the HTTP layer when a request is written; set or cleared here between attempts.
    flag: Arc<http::Wire>,
}

impl<'a> Held<'a> {
    fn new(shared: &'a Shared, records: usize) -> Self {
        shared.in_hand.fetch_add(1, Ordering::AcqRel);
        let id = shared.next_hold.fetch_add(1, Ordering::Relaxed);
        let records = u64::try_from(records).unwrap_or(u64::MAX);
        let flag = Arc::new(http::Wire::default());
        if let Ok(mut holds) = shared.holds.lock() {
            holds.push((id, records, Arc::clone(&flag)));
        }
        Self {
            shared,
            id,
            records,
            flag,
        }
    }

    /// Whether the batch may have reached the server, as of the attempts that ended.
    fn maybe(&mut self, maybe: bool) {
        self.flag.set_maybe(maybe);
    }
}

impl Drop for Held<'_> {
    /// A panic notes the batch `acceptance_unknown` only while it is still written and not given
    /// up: once shutdown counted it, the wire state says so, and it is not counted again. If the
    /// deadline falls in the moment between the batch's lease ending and this drop, the note is
    /// left out (its records still have their outcome).
    fn drop(&mut self) {
        if std::thread::panicking() {
            // The batch's lease ends as an internal fault; it may still have reached the server.
            // Under `tally`, as shutdown counts, and through the wire state: whichever gives the
            // batch up first counts it, once.
            if let Ok(mut tally) = self.shared.tally.lock() {
                if self.flag.abandon() {
                    tally.acceptance_unknown =
                        tally.acceptance_unknown.saturating_add(self.records);
                }
            }
        }
        if let Ok(mut holds) = self.shared.holds.lock() {
            holds.retain(|(id, _, _)| *id != self.id);
        }
        self.shared.in_hand.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests;
