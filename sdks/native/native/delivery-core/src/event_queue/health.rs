//! The health lane: health records queued apart from the event ring and sent by a sender of their
//! own, so a report never waits behind captured events or their retries, and a full ring never
//! refuses one.
//!
//! The host turns the lane on with [`EventQueue::attach_health`] and offers each record with
//! [`EventQueue::offer_health`], naming one of the codec's built-in health plans by its slot in
//! the ring's plan table. Records wait, in the order offered, in a bounded queue of their own (its
//! own record and byte limits; no charge to the shared budget). [`HealthSource`] is Rust
//! delivery's source for them: a batch holds health records only, built with the codec under
//! `taker` like every other batch of the stream, so it takes the stream's next sequence and
//! carries the same trailer. Offering takes only this lane's own lock, held for a push or a swap
//! and never across a copy, an encode or an attempt; it never waits on a capture or a sender.
//!
//! A refusal (full, too large, after shutdown, unencodable) is counted in the lane's own counts
//! and against the record's built-in definition in the stream's per-definition counters, so the
//! trailer reports it; the ring's own admission counts, which the configuration request reports,
//! stay the event ring's.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{charge_of, gzip, monotonic_nanos, EventQueue, PlanSlot};
use crate::event_compact::{CompactPlan, CompactRecord};
use crate::event_ring::MAX_RECORD;
use crate::guard;

/// The health lane's own limits, set by the host.
#[derive(Clone, Copy, Debug)]
pub struct HealthLimits {
    /// Records waiting, at most.
    pub records: usize,
    /// Their encoded bytes, at most.
    pub bytes: usize,
    /// How long the oldest record waits for others to share its batch.
    pub delay: Duration,
}

/// What the lane counts, by name: `admitted`, then each refusal or loss cause.
pub const HEALTH_COUNTS: [&str; 8] = [
    "admitted",
    "queue_full",
    "queue_bytes_full",
    "record_too_large",
    "after_shutdown",
    "snapshot_failed",
    "encode_failed",
    "shutdown_abandoned",
];

/// The keys the lane adds to [`EventQueue::stats`] once it is on, so an owner whose ring has not
/// started reports the same keys with zeros: each of [`HEALTH_COUNTS`] as `health_<name>`, then
/// what waits and what is in flight.
pub const HEALTH_STAT_KEYS: [&str; 11] = [
    "health_admitted",
    "health_queue_full",
    "health_queue_bytes_full",
    "health_record_too_large",
    "health_after_shutdown",
    "health_snapshot_failed",
    "health_encode_failed",
    "health_shutdown_abandoned",
    "health_queued_records",
    "health_queued_bytes",
    "health_in_flight_records",
];

/// One record waiting: its number in the order offered, when it was offered and its bytes, as a
/// ring record holds them (its plan named by slot).
struct Queued {
    number: u64,
    stamp: u64,
    /// The plan slot its bytes name, pinned (`State::pinned`) until the record is framed.
    slot: u32,
    body: Vec<u8>,
}

/// What `wait` needs for the `mark` tokens from `first` to `last`: everything in the ring before
/// `ring`, and every health record numbered below `health`, settled.
#[derive(Clone, Copy)]
struct Targets {
    first: u64,
    last: u64,
    ring: u64,
    health: u64,
}

/// A batch being built, or built and not yet settled.
struct Lease {
    count: usize,
    /// Still being framed or compressed: no sender holds it yet, so its records are the lane's
    /// to count.
    framing: bool,
}

#[derive(Default)]
struct State {
    queued: VecDeque<Queued>,
    queued_bytes: usize,
    /// Records taken for a batch that is not framed yet, and their bytes. They still count
    /// against the lane's bounds, since those the codec leaves out go back to the queue.
    leased_records: usize,
    leased_bytes: usize,
    /// What the `mark` tokens not yet settled wait for, oldest first. Each target is moved up to
    /// the next point everything before which can settle at once: a batch still in flight
    /// starts there, or it is the next record not yet taken. Neighbours that then wait for the
    /// same are one entry. So what is kept is bounded by the batches in flight and the records
    /// still queued, in the ring and in the lane.
    marks: VecDeque<Targets>,
    /// Every token at or below this names a snapshot that has settled.
    settled_through: u64,
    /// The plan slots that records waiting or being framed name, with how many name each. The
    /// plan table frees none of them, even once their binding is gone.
    pinned: BTreeMap<u32, usize>,
    /// The next record's number.
    next: u64,
    /// Batches in flight, by their first record's number.
    in_flight: BTreeMap<u64, Lease>,
    /// A flush waits for every record numbered below this.
    flush_through: u64,
    /// Shutdown gave up on what is left: nothing more is taken.
    abandoned: bool,
}

impl State {
    /// The lowest number of a record that has not had its outcome yet.
    fn pending_from(&self) -> u64 {
        let queued = self
            .queued
            .front()
            .map_or(self.next, |record| record.number);
        self.in_flight
            .first_key_value()
            .map_or(queued, |(first, _)| queued.min(*first))
    }
}

pub(super) struct HealthLane {
    limits: HealthLimits,
    state: Mutex<State>,
    wake: Condvar,
    /// Moved by `wake_health`: a sender waiting in `take_health_until` returns to look at its
    /// shutdown deadline.
    interrupts: AtomicU64,
    closed: AtomicBool,
    counts: [AtomicUsize; HEALTH_COUNTS.len()],
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pause: Pause,
    /// Test surface: the next compression fails, once.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    fail_compress: AtomicBool,
}

/// Test surface: a step of the health sender's take where it stops until released, so a test
/// can bring shutdown's deadline there.
#[cfg(any(test, feature = "adapter-test-surface"))]
#[derive(Default)]
struct Pause {
    /// The step to stop at, and whether the sender is stopped there.
    at: Mutex<(Option<&'static str>, bool)>,
    moved: Condvar,
}

#[cfg(any(test, feature = "adapter-test-surface"))]
impl Pause {
    fn reach(&self, step: &'static str) {
        let Ok(mut at) = self.at.lock() else {
            return;
        };
        if at.0 != Some(step) {
            return;
        }
        at.1 = true;
        self.moved.notify_all();
        while at.0 == Some(step) {
            at = match self.moved.wait(at) {
                Ok(at) => at,
                Err(_) => return,
            };
        }
        at.1 = false;
        self.moved.notify_all();
    }
}

impl HealthLane {
    fn count(&self, name: &str, n: usize) {
        if let Some((_, counter)) = HEALTH_COUNTS
            .iter()
            .zip(&self.counts)
            .find(|(candidate, _)| **candidate == name)
        {
            counter.fetch_add(n, Ordering::Relaxed);
        }
    }

    fn compress(&self, raw: &[u8]) -> Option<Vec<u8>> {
        #[cfg(any(test, feature = "adapter-test-surface"))]
        if self.fail_compress.swap(false, Ordering::Relaxed) {
            return None;
        }
        gzip(raw)
    }
}

/// One batch of health records, leased from the lane until it settles.
pub struct HealthBatch {
    queue: Arc<EventQueue>,
    first: u64,
    count: usize,
    body: Vec<u8>,
    carried: Vec<u64>,
}

impl HealthBatch {
    /// The batch's bytes: a gzip-compressed format 2 batch.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The health records it carries.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Ends the lease. False when shutdown had already ended it. `accounted: false` (dropped
    /// unsettled, a fault) counts its records `abandoned_leases`.
    fn settle(&self, accounted: bool) -> bool {
        if self.queue.armed != crate::fork::generation() {
            return false;
        }
        let Some(lane) = self.queue.health.get() else {
            return false;
        };
        let state = if std::thread::panicking() {
            lane.state.try_lock().ok()
        } else {
            lane.state.lock().ok()
        };
        let Some(mut state) = state else {
            self.queue.faults.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let Some(lease) = state.in_flight.remove(&self.first) else {
            return false;
        };
        if !accounted {
            self.queue
                .abandoned_leases
                .fetch_add(lease.count, Ordering::Relaxed);
        }
        lane.wake.notify_all();
        true
    }
}

impl crate::delivery::Batch for HealthBatch {
    fn body(&self) -> &[u8] {
        &self.body
    }
    fn records(&self) -> usize {
        self.count
    }
    fn accepted(&self) {
        let _ = guard::contain(|| self.queue.counters_acknowledged(&self.carried));
    }
    fn settle(self: Box<Self>) -> bool {
        guard::contain(|| HealthBatch::settle(&self, true)).unwrap_or(false)
    }
}

impl Drop for HealthBatch {
    fn drop(&mut self) {
        let _ = guard::contain(|| self.settle(false));
    }
}

/// One record naming `slot` no longer needs it.
fn unpin(state: &mut State, slot: u32) {
    if let Some(pins) = state.pinned.get_mut(&slot) {
        *pins = pins.saturating_sub(1);
        if *pins == 0 {
            state.pinned.remove(&slot);
        }
    }
}

/// The health lane as Rust delivery's source: health batches only.
pub struct HealthSource(pub Arc<EventQueue>);

impl crate::delivery::Source for HealthSource {
    fn take(&self, until: Instant, seen: u64) -> Option<Box<dyn crate::delivery::Batch>> {
        self.0
            .take_health_until(until, seen)
            .map(|batch| Box::new(batch) as Box<dyn crate::delivery::Batch>)
    }
    fn wakes(&self) -> u64 {
        self.0
            .health
            .get()
            .map_or(0, |lane| lane.interrupts.load(Ordering::Acquire))
    }
    fn drained(&self) -> bool {
        self.0.health_drained()
    }
    fn wake(&self) {
        self.0.wake_health();
    }
    fn abandon_in_hand(&self) -> (usize, usize) {
        (self.0.abandon_claimed_health(), 0)
    }
    fn route_missing(&self) {
        self.0.stop_compact(super::OffReason::RouteMissing);
    }
}

impl EventQueue {
    /// Turns the health lane on with `limits`. Once only; later calls change nothing.
    pub fn attach_health(&self, limits: HealthLimits) {
        let _ = self.health.set(HealthLane {
            limits,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            interrupts: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            counts: std::array::from_fn(|_| AtomicUsize::new(0)),
            #[cfg(any(test, feature = "adapter-test-surface"))]
            pause: Pause::default(),
            #[cfg(any(test, feature = "adapter-test-surface"))]
            fail_compress: AtomicBool::new(false),
        });
    }

    /// Whether the health lane is on.
    pub fn has_health(&self) -> bool {
        self.health.get().is_some()
    }

    /// Queues one health record, which names `slot`'s plan, one of the codec's built-in health
    /// plans. True if it was admitted; a refusal is counted. Never waits on a capture or a
    /// sender: it takes only the lane's own lock, which nothing holds across work. False, and
    /// nothing counted, in a forked child or without the lane.
    pub fn offer_health(&self, slot: &PlanSlot, record: &CompactRecord) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        let Some(lane) = self.health.get() else {
            return false;
        };
        let plan = slot.plan();
        let refuse = |cause: &str| {
            lane.count(cause, 1);
            self.count_for(plan, cause);
            false
        };
        if lane.closed.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
            return refuse("after_shutdown");
        }
        let size = record.encoded_len();
        let largest = usize::try_from(MAX_RECORD).unwrap_or(usize::MAX);
        if charge_of(size) > self.limits.record_bytes.min(largest) {
            return refuse("record_too_large");
        }
        let mut body = vec![0_u8; size];
        if !record.write(slot.slot(), &mut body) {
            return refuse("snapshot_failed");
        }
        let Ok(mut state) = lane.state.lock() else {
            return refuse("snapshot_failed");
        };
        // Again under the lock: a close between the first look and here has let the sender go
        // once it found the lane empty, so nothing admitted now would be sent.
        if state.abandoned || lane.closed.load(Ordering::Acquire) {
            drop(state);
            return refuse("after_shutdown");
        }
        if state.queued.len().saturating_add(state.leased_records) >= lane.limits.records {
            drop(state);
            return refuse("queue_full");
        }
        if state
            .queued_bytes
            .saturating_add(state.leased_bytes)
            .saturating_add(size)
            > lane.limits.bytes
        {
            drop(state);
            return refuse("queue_bytes_full");
        }
        let number = state.next;
        state.next = number.saturating_add(1);
        state.queued_bytes = state.queued_bytes.saturating_add(size);
        state.queued.push_back(Queued {
            number,
            stamp: monotonic_nanos(),
            slot: slot.slot(),
            body,
        });
        let pins = state.pinned.entry(slot.slot()).or_default();
        *pins = pins.saturating_add(1);
        lane.wake.notify_all();
        drop(state);
        lane.count("admitted", 1);
        true
    }

    /// A health refusal or loss against its built-in definition's counter, which the trailer
    /// carries.
    /// Not in the ring's admission counts.
    fn count_for(&self, plan: &CompactPlan, cause: &str) {
        if let (Some(reason), Some(counters)) = (
            super::CAUSES
                .iter()
                .position(|candidate| *candidate == cause),
            plan.counters.get(),
        ) {
            counters.add(reason, 1);
        }
    }

    /// Rust delivery's health take: the next due health batch, claimed, waiting until `until` at
    /// most. A batch is due once the oldest record has waited the lane's delay, a batch's worth
    /// waits, a flush asks for it, or the lane is closing. `None` on timeout, once closed and
    /// drained, after shutdown abandoned, and at once if `wake_health` ran since `interrupts`.
    pub fn take_health_until(
        self: &Arc<Self>,
        until: Instant,
        interrupts: u64,
    ) -> Option<HealthBatch> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let lane = self.health.get()?;
        loop {
            let mut state = lane.state.lock().ok()?;
            // Everything below is read under the lock `offer_health`, `mark`, `close` and
            // `wake_health` notify under, so none of them is slept through.
            if lane.interrupts.load(Ordering::Acquire) != interrupts || state.abandoned {
                return None;
            }
            let closing = lane.closed.load(Ordering::Acquire);
            let due_at = match state.queued.front() {
                None if closing => return None,
                None => None,
                Some(oldest) => {
                    let delay = u64::try_from(lane.limits.delay.as_nanos()).unwrap_or(u64::MAX);
                    let due_at = oldest.stamp.saturating_add(delay);
                    let due = closing
                        || oldest.number < state.flush_through
                        || state.queued.len() >= self.limits.batch_records
                        || state.queued_bytes >= self.limits.batch_bytes
                        || monotonic_nanos() >= due_at;
                    if due {
                        let records = self.lease_health(&mut state);
                        drop(state);
                        if let Some(batch) = self.build_health(lane, records) {
                            #[cfg(any(test, feature = "adapter-test-surface"))]
                            lane.pause.reach("claim");
                            if let Some(batch) = Self::claim_health(lane, batch) {
                                return Some(batch);
                            }
                        }
                        continue;
                    }
                    Some(due_at)
                }
            };
            let now = Instant::now();
            if now >= until {
                return None;
            }
            let mut wait = until.saturating_duration_since(now);
            if let Some(due_at) = due_at {
                let to_due = Duration::from_nanos(due_at.saturating_sub(monotonic_nanos()));
                wait = wait.min(to_due.max(Duration::from_millis(1)));
            }
            drop(lane.wake.wait_timeout(state, wait).ok()?);
        }
    }

    /// Moves a batch's worth of records out of the lane and leases them, under its lock, so a
    /// flush waiter never sees them in neither place.
    fn lease_health(&self, state: &mut State) -> Vec<Queued> {
        let mut taken = Vec::new();
        let mut charge = 0_usize;
        while taken.len() < self.limits.batch_records {
            let Some(next) = state.queued.front() else {
                break;
            };
            let next_charge = charge_of(next.body.len());
            if !taken.is_empty() && charge.saturating_add(next_charge) > self.limits.batch_bytes {
                break;
            }
            let Some(record) = state.queued.pop_front() else {
                break;
            };
            state.queued_bytes = state.queued_bytes.saturating_sub(record.body.len());
            charge = charge.saturating_add(next_charge);
            taken.push(record);
        }
        state.leased_records = state.leased_records.saturating_add(taken.len());
        state.leased_bytes = taken.iter().fold(state.leased_bytes, |total, record| {
            total.saturating_add(record.body.len())
        });
        if let Some(first) = taken.first() {
            state.in_flight.insert(
                first.number,
                Lease {
                    count: taken.len(),
                    framing: true,
                },
            );
        }
        taken
    }

    /// Builds one batch from `records` under `taker`, as the ring's batches are built: the codec
    /// decides how many it takes, and the rest go back to the front of the lane in order.
    fn build_health(
        self: &Arc<Self>,
        lane: &HealthLane,
        records: Vec<Queued>,
    ) -> Option<HealthBatch> {
        let first = records.first()?.number;
        let leased = records.len();
        let leased_bytes = records.iter().fold(0_usize, |total, record| {
            total.saturating_add(record.body.len())
        });
        let (taken, framed) = {
            let taker = self.taker.lock();
            let gathered: Vec<(u64, usize, &[u8])> = records
                .iter()
                .map(|record| {
                    (
                        record.number,
                        charge_of(record.body.len()),
                        record.body.as_slice(),
                    )
                })
                .collect();
            let framed = self.frame_compact(&gathered);
            drop(taker);
            framed
        };
        // As `detach`: an `abandon` that found `taker` held left the ring's abandonment to its
        // holder, which was this lane's batcher.
        fence(Ordering::SeqCst);
        if self.abandoning.load(Ordering::Relaxed) {
            if let Ok(mut taker) = self.taker.try_lock() {
                self.abandon_locked(&mut taker);
                drop(taker);
            }
        }
        // Unencodable: preparation rules this out, so it is a fault. The first record goes,
        // counted `encode_failed`; the rest go back.
        let count = if framed.is_some() {
            taken.clamp(1, records.len())
        } else {
            1
        };
        let mut rest = records;
        let kept: Vec<Queued> = rest.drain(..count.min(rest.len())).collect();
        // Lost records count against their definitions while they still pin their plans, so the
        // counters are live and no retirement has taken them before the loss.
        let lost_plans = if framed.is_none() {
            self.plans_of(&kept)
        } else {
            Vec::new()
        };
        let mut state = lane.state.lock().ok()?;
        state.leased_records = state.leased_records.saturating_sub(leased);
        state.leased_bytes = state.leased_bytes.saturating_sub(leased_bytes);
        // Shutdown gave up on the lane while the batch was built. Its deadline ended the lease
        // and counted every record (`abandon_claimed_health`); otherwise the lease is still here
        // and its records are counted now, once.
        let lease = state.in_flight.remove(&first);
        if lease.is_none() || state.abandoned {
            for record in kept.iter().chain(&rest) {
                unpin(&mut state, record.slot);
            }
            drop(state);
            if lease.is_some() {
                lane.count("shutdown_abandoned", kept.len().saturating_add(rest.len()));
            }
            return None;
        }
        for record in rest.into_iter().rev() {
            state.queued_bytes = state.queued_bytes.saturating_add(record.body.len());
            state.queued.push_front(record);
        }
        let Some((body, carried)) = framed else {
            for plan in &lost_plans {
                self.count_for(plan, "encode_failed");
            }
            for record in &kept {
                unpin(&mut state, record.slot);
            }
            lane.wake.notify_all();
            drop(state);
            lane.count("encode_failed", kept.len());
            return None;
        };
        // Still the lane's while it is compressed: `claim_health` hands it to the sender. Its
        // records no longer hold the lane's room, but keep their slots until it is compressed.
        state.in_flight.insert(
            first,
            Lease {
                count: kept.len(),
                framing: true,
            },
        );
        lane.wake.notify_all();
        drop(state);
        #[cfg(any(test, feature = "adapter-test-surface"))]
        lane.pause.reach("compress");
        let compressed = lane.compress(&body);
        let lost_plans = if compressed.is_none() {
            self.plans_of(&kept)
        } else {
            Vec::new()
        };
        let mut state = lane.state.lock().ok()?;
        // Unless shutdown's deadline has ended the lease and counted its records.
        let lost = compressed.is_none() && state.in_flight.remove(&first).is_some();
        if lost {
            for plan in &lost_plans {
                self.count_for(plan, "encode_failed");
            }
            lane.wake.notify_all();
        }
        for record in &kept {
            unpin(&mut state, record.slot);
        }
        drop(state);
        if lost {
            lane.count("encode_failed", kept.len());
        }
        Some(HealthBatch {
            queue: Arc::clone(self),
            first,
            count: kept.len(),
            body: compressed?,
            carried,
        })
    }

    /// The plans `records` name, from the plan table: those their pinned slots still hold.
    fn plans_of(&self, records: &[Queued]) -> Vec<Arc<CompactPlan>> {
        let Ok(table) = self.compact.plans.lock() else {
            return Vec::new();
        };
        records
            .iter()
            .filter_map(|record| {
                usize::try_from(record.slot)
                    .ok()
                    .and_then(|slot| table.slots.get(slot))
                    .and_then(Option::as_ref)
                    .map(Arc::clone)
            })
            .collect()
    }

    /// Hands a built and compressed batch to its sender, as the ring's `claim` does: under the
    /// lane's lock, only while its lease survives and shutdown has not given up on the lane.
    /// The deadline counted a lease it ended; one shutdown left in place is counted here, once.
    fn claim_health(lane: &HealthLane, batch: HealthBatch) -> Option<HealthBatch> {
        let mut state = lane.state.lock().ok()?;
        let abandoned = state.abandoned;
        match state.in_flight.get_mut(&batch.first) {
            Some(lease) if !abandoned => {
                lease.framing = false;
                drop(state);
                Some(batch)
            }
            Some(_) => {
                state.in_flight.remove(&batch.first);
                lane.wake.notify_all();
                drop(state);
                lane.count("shutdown_abandoned", batch.count);
                None
            }
            None => {
                drop(state);
                None
            }
        }
    }

    /// Closed, nothing waiting and nothing in flight in the health lane (or no lane).
    pub fn health_drained(&self) -> bool {
        let Some(lane) = self.health.get() else {
            return true;
        };
        lane.closed.load(Ordering::Acquire)
            && lane.state.lock().map_or(true, |state| {
                state.abandoned || (state.queued.is_empty() && state.in_flight.is_empty())
            })
    }

    /// Wakes the health sender, so it looks at the time and the lane again.
    pub fn wake_health(&self) {
        let Some(lane) = self.health.get() else {
            return;
        };
        lane.interrupts.fetch_add(1, Ordering::AcqRel);
        if let Ok(state) = lane.state.lock() {
            lane.wake.notify_all();
            drop(state);
        }
    }

    /// No more health records: what is queued is still sent.
    pub(super) fn close_health(&self) {
        if let Some(lane) = self.health.get() {
            lane.closed.store(true, Ordering::Release);
            if let Ok(state) = lane.state.lock() {
                lane.wake.notify_all();
                drop(state);
            }
        }
    }

    /// Drops what is queued; a batch being built or held by its sender stays leased until it
    /// returns or the deadline (`abandon_claimed_health`). Never waits on a sender.
    pub(super) fn abandon_health(&self) {
        let Some(lane) = self.health.get() else {
            return;
        };
        let Ok(mut state) = lane.state.lock() else {
            return;
        };
        state.abandoned = true;
        let queued = state.queued.len();
        let slots: Vec<u32> = state.queued.iter().map(|record| record.slot).collect();
        for slot in slots {
            unpin(&mut state, slot);
        }
        state.queued.clear();
        state.queued_bytes = 0;
        state.leased_records = 0;
        state.leased_bytes = 0;
        lane.wake.notify_all();
        drop(state);
        lane.count("shutdown_abandoned", queued);
    }

    /// At the shutdown deadline: also ends every health lease. A batch still being framed or
    /// compressed never reached a sender, so the lane counts its records `shutdown_abandoned`. Returns the records
    /// of the batches senders hold, which delivery counts `shutdown_abandoned`. Neither the
    /// framing nor the sender, when it returns, counts them again.
    pub fn abandon_claimed_health(&self) -> usize {
        self.abandon_health();
        let Some(lane) = self.health.get() else {
            return 0;
        };
        let Ok(mut state) = lane.state.lock() else {
            return 0;
        };
        let (mut framing, mut held) = (0_usize, 0_usize);
        for lease in state.in_flight.values() {
            let into = if lease.framing {
                &mut framing
            } else {
                &mut held
            };
            *into = into.saturating_add(lease.count);
        }
        state.in_flight.clear();
        lane.wake.notify_all();
        drop(state);
        lane.count("shutdown_abandoned", framing);
        held
    }

    /// `mark`'s token for the ring position `published`: with the lane on, a flush also covers
    /// every health record offered so far, and the token adds their count. Both parts only
    /// grow, so a token names one snapshot of both, which the lane keeps for `wait` until it
    /// settles. `ring_settled` is the ring position everything before which has settled, and
    /// `ring_next(position)` the next point at or after `position` everything before which can
    /// settle at once. Without the lane, the ring position itself.
    pub(super) fn mark_health(
        &self,
        published: u64,
        ring_settled: u64,
        ring_next: impl Fn(u64) -> u64,
    ) -> u64 {
        let Some(lane) = self.health.get() else {
            return published;
        };
        let Ok(mut state) = lane.state.lock() else {
            return published;
        };
        let health = state.next;
        state.flush_through = state.flush_through.max(health);
        let token = published.saturating_add(health);
        if state.marks.back().is_none_or(|last| last.last < token) {
            state.marks.push_back(Targets {
                first: token,
                last: token,
                ring: published,
                health,
            });
        }
        let marks = std::mem::take(&mut state.marks);
        // Health records below `taken` are in batches whose records are fixed; a batch still
        // being built may give some back, and queued ones may leave in any split.
        let taken = state
            .in_flight
            .iter()
            .filter(|(_, lease)| lease.framing)
            .map(|(first, _)| *first)
            .chain(state.queued.front().map(|record| record.number))
            .fold(state.next, u64::min);
        let health_next = |number: u64| {
            if number > taken {
                return number;
            }
            state
                .in_flight
                .range(number..)
                .find(|(_, lease)| !lease.framing)
                .map_or(taken, |(first, _)| (*first).min(taken))
        };
        let health_settled = state.pending_from();
        let mut kept: VecDeque<Targets> = VecDeque::with_capacity(marks.len());
        let mut settled_through = state.settled_through;
        for mut targets in marks {
            targets.ring = ring_next(targets.ring);
            targets.health = health_next(targets.health);
            if targets.ring <= ring_settled && targets.health <= health_settled {
                settled_through = settled_through.max(targets.last);
                continue;
            }
            match kept.back_mut() {
                Some(before) if before.ring == targets.ring && before.health == targets.health => {
                    before.last = targets.last;
                }
                _ => kept.push_back(targets),
            }
        }
        state.marks = kept;
        state.settled_through = settled_through;
        lane.wake.notify_all();
        token
    }

    /// What `wait(token)` waits for: the ring position, and the health records numbered below
    /// the second part. A token at or below `settled_through` waits for nothing, and any other
    /// token `mark` made for what its entry says. A token between two entries was never made:
    /// it waits for no more than the later one. A token above every mark was never made either:
    /// it is taken as a ring position, with every health record offered so far.
    pub(super) fn mark_targets(&self, token: u64) -> (u64, Option<u64>) {
        let Some(lane) = self.health.get() else {
            return (token, None);
        };
        let Ok(state) = lane.state.lock() else {
            return (token, None);
        };
        if token <= state.settled_through {
            return (0, Some(0));
        }
        let at = state.marks.partition_point(|targets| targets.last < token);
        match state.marks.get(at) {
            Some(targets) if targets.first <= token => (targets.ring, Some(targets.health)),
            Some(targets) => (targets.ring.min(token), Some(targets.health.min(token))),
            None => (token, Some(state.next)),
        }
    }

    /// Whether every health record numbered below `target` has had its outcome.
    pub(super) fn health_flushed(&self, target: Option<u64>) -> bool {
        let Some(target) = target else {
            return true;
        };
        self.health.get().is_none_or(|lane| {
            lane.state.lock().map_or(true, |state| {
                state.abandoned || state.pending_from() >= target
            })
        })
    }

    /// The plan slots health records still need: those waiting or being framed name them.
    pub(super) fn health_pinned_slots(&self) -> std::collections::BTreeSet<u32> {
        self.health
            .get()
            .and_then(|lane| {
                lane.state
                    .lock()
                    .ok()
                    .map(|state| state.pinned.keys().copied().collect())
            })
            .unwrap_or_default()
    }

    /// The lane's counts, and what waits or is in flight now, for `stats`.
    pub(super) fn health_stats(&self, into: &mut BTreeMap<String, usize>) {
        let Some(lane) = self.health.get() else {
            return;
        };
        for (key, counter) in HEALTH_STAT_KEYS.iter().zip(&lane.counts) {
            into.insert((*key).into(), counter.load(Ordering::Relaxed));
        }
        if let Ok(state) = lane.state.lock() {
            into.insert("health_queued_records".into(), state.queued.len());
            into.insert("health_queued_bytes".into(), state.queued_bytes);
            into.insert(
                "health_in_flight_records".into(),
                state
                    .in_flight
                    .values()
                    .fold(0_usize, |total, lease| total.saturating_add(lease.count)),
            );
        }
    }

    /// Test surface: a due health batch without a sender, waiting up to `timeout`.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn take_health(self: &Arc<Self>, timeout: Duration) -> Option<HealthBatch> {
        let lane = self.health.get()?;
        let until = Instant::now().checked_add(timeout)?;
        let seen = lane.interrupts.load(Ordering::Acquire);
        self.take_health_until(until, seen)
    }

    /// Test surface: the health sender stops at `step` of its take, `"compress"` (framed, before
    /// compression) or `"claim"` (compressed, before it takes the batch), until `None` lets it
    /// go on.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn pause_health_at(&self, step: Option<&'static str>) {
        if let Some(lane) = self.health.get() {
            if let Ok(mut at) = lane.pause.at.lock() {
                at.0 = step;
                lane.pause.moved.notify_all();
            }
        }
    }

    /// Test surface: while `deny` is set, no batch of the stream gets OS random bytes for its
    /// seed, so none can be framed.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn deny_batch_seed(&self, deny: bool) {
        self.compact.no_seed.store(deny, Ordering::Relaxed);
    }

    /// Test surface: the next health batch to be compressed fails compression and is lost.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn fail_next_health_compression(&self) {
        if let Some(lane) = self.health.get() {
            lane.fail_compress.store(true, Ordering::Relaxed);
        }
    }

    /// Test surface: how many plan slots health records still pin.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn health_pinned_slot_count(&self) -> usize {
        self.health_pinned_slots().len()
    }

    /// Test surface: waits up to `timeout` for the health sender to stop at its step.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn health_paused(&self, timeout: Duration) -> bool {
        let Some(lane) = self.health.get() else {
            return false;
        };
        let Ok(at) = lane.pause.at.lock() else {
            return false;
        };
        lane.pause
            .moved
            .wait_timeout_while(at, timeout, |at| !at.1)
            .is_ok_and(|(at, _)| at.1)
    }

    /// Test surface: how many entries the lane keeps for `mark` tokens not yet settled.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn marks_kept(&self) -> usize {
        self.health
            .get()
            .and_then(|lane| lane.state.lock().ok().map(|state| state.marks.len()))
            .unwrap_or(0)
    }

    /// Test surface: settles a batch taken with `take_health` as delivered.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn finish_health(batch: &HealthBatch) {
        let _ = guard::contain(|| batch.settle(true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_budget::Budget;
    use crate::event_compact::tests::{plan, record, resource, ENCODING};
    use crate::event_compact::{BuiltinValue as V, CompactPlan};
    use crate::event_queue::{Limits, Offered};
    use crate::testing::Held as _;
    use flate2::read::GzDecoder;
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
    use prost::Message;
    use std::io::Read;
    use std::sync::atomic::AtomicU64;
    use struct_observation_codec::format2::health;
    use struct_observation_codec::EncodingDefinition;

    /// More marks than a fixed memory of recent tokens would hold.
    const MANY: i64 = 1024;

    const LANE: HealthLimits = HealthLimits {
        records: 64,
        bytes: 1 << 20,
        delay: Duration::ZERO,
    };

    /// A queue whose shared budget takes `ring_records` captured records, with the health lane
    /// on, its condition plan and an ordinary plan registered.
    fn lane(
        ring_records: usize,
        batch_records: usize,
        limits: HealthLimits,
    ) -> (Arc<EventQueue>, PlanSlot, PlanSlot) {
        let queue = EventQueue::new_compact(
            Arc::new(Budget::new(ring_records, 1 << 20)),
            Limits {
                record_bytes: 65536,
                batch_records,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
            resource(),
            Arc::new(AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .unwrap();
        queue.attach_health(limits);
        let condition =
            Arc::new(CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap());
        let condition = queue.register_plan(condition).unwrap();
        let event = queue.register_plan(plan()).unwrap();
        (queue, condition, event)
    }

    /// A health condition record whose process sequence is `sequence`.
    fn condition(slot: &PlanSlot, sequence: i64) -> CompactRecord {
        slot.plan()
            .builtin_record(&[
                V::Str("obs-1"),
                V::Str("binding:obs-1"),
                V::Str("recovered"),
                V::Str(""),
                V::Int(sequence),
                V::Int(0),
            ])
            .unwrap()
    }

    fn raw(body: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        GzDecoder::new(body).read_to_end(&mut raw).unwrap();
        raw
    }

    /// (stream ID, sequence, each record's event name and process sequence or `count`).
    fn decode(body: &[u8]) -> ([u8; 16], u64, Vec<(String, i64)>) {
        let definition = Arc::new(EncodingDefinition::from_json(ENCODING.as_bytes()).unwrap());
        let rebuilt =
            crate::event_compact::rebuild_batch(&raw(body), &|_| Some(definition.clone())).unwrap();
        let request = ExportLogsServiceRequest::decode(rebuilt.otlp.as_slice()).unwrap();
        let rows = request
            .resource_logs
            .iter()
            .flat_map(|logs| &logs.scope_logs)
            .flat_map(|scope| &scope.log_records)
            .map(|record| {
                let number = record
                    .attributes
                    .iter()
                    .find(|a| a.key == "struct.observations.process_sequence" || a.key == "count")
                    .and_then(|a| a.value.as_ref()?.value.as_ref())
                    .map(|value| match value {
                        Any::IntValue(number) => *number,
                        other => panic!("an integer: {other:?}"),
                    })
                    .unwrap();
                (record.event_name.clone(), number)
            })
            .collect();
        (rebuilt.stream_id, rebuilt.sequence, rows)
    }

    /// Offers a captured record until the keeper has provisioned room for it.
    fn capture(queue: &EventQueue, slot: &PlanSlot, count: i64) -> bool {
        for _ in 0..1000 {
            let before = queue.admitted_count();
            assert!(matches!(
                queue.offer_compact(&record(slot.plan(), count, 1), slot.slot(), slot.plan()),
                Offered::Handled
            ));
            if queue.admitted_count() > before {
                return true;
            }
            if queue.stats().get("queue_full").copied().unwrap_or(0) > 0 {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn take(queue: &Arc<EventQueue>) -> HealthBatch {
        queue
            .take_health(Duration::from_secs(5))
            .expect("a health batch")
    }

    #[test]
    fn a_full_ring_refuses_no_health_record_and_health_leaves_in_its_own_batches() {
        let (queue, condition_slot, event) = lane(2, 512, LANE);
        assert!(capture(&queue, &event, 1));
        assert!(capture(&queue, &event, 2));
        // The shared budget is spent: the next capture is refused, health is not.
        assert!(!capture(&queue, &event, 3));
        assert_eq!(queue.stats()["queue_full"], 1);
        for sequence in 1..=3 {
            assert!(queue.offer_health(&condition_slot, &condition(&condition_slot, sequence)));
        }
        let health = take(&queue);
        let (health_stream, health_sequence, rows) = decode(health.body());
        let names = vec!["struct.observations.health".to_string(); 3];
        assert_eq!(
            rows.iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>(),
            names
        );
        assert_eq!(rows.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 2, 3]);
        EventQueue::finish_health(&health);
        // The captured events go in the ring's own batch, on the same stream, with the next
        // sequence number: one stream, no number used twice.
        let events = queue.take(Duration::from_secs(5)).unwrap();
        let (stream, sequence, rows) = decode(events.body());
        assert_eq!(rows.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(stream, health_stream);
        assert_eq!(sequence, health_sequence + 1);
        events.finish();
        let stats = queue.stats();
        assert_eq!(stats["health_admitted"], 3);
        assert_eq!(stats["health_queue_full"], 0);
        assert_eq!(stats["admitted"], 2);
    }

    #[test]
    fn the_lane_adds_exactly_its_stat_keys() {
        let (queue, _, _) = lane(16, 512, LANE);
        let mut added: Vec<String> = queue
            .stats()
            .into_keys()
            .filter(|key| key.starts_with("health_"))
            .collect();
        let mut keys: Vec<String> = HEALTH_STAT_KEYS.iter().map(|key| (*key).into()).collect();
        added.sort_unstable();
        keys.sort_unstable();
        assert_eq!(added, keys);
    }

    #[test]
    fn records_leave_in_the_order_offered_a_batch_at_a_time() {
        let (queue, slot, _) = lane(16, 2, LANE);
        for sequence in 1..=5 {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
        }
        let mut seen = Vec::new();
        for _ in 0..3 {
            let batch = take(&queue);
            seen.extend(decode(batch.body()).2.into_iter().map(|(_, n)| n));
            EventQueue::finish_health(&batch);
        }
        assert_eq!(seen, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn past_its_bounds_the_lane_refuses_and_counts_against_the_definition() {
        let (queue, slot, _) = lane(16, 512, HealthLimits { records: 2, ..LANE });
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        assert!(queue.offer_health(&slot, &condition(&slot, 2)));
        assert!(!queue.offer_health(&slot, &condition(&slot, 3)));
        let one = condition(&slot, 1).encoded_len();
        let (bytes, bytes_slot, _) = lane(
            16,
            512,
            HealthLimits {
                bytes: one + one / 2,
                ..LANE
            },
        );
        assert!(bytes.offer_health(&bytes_slot, &condition(&bytes_slot, 1)));
        assert!(!bytes.offer_health(&bytes_slot, &condition(&bytes_slot, 2)));
        let stats = queue.stats();
        assert_eq!(stats["health_queue_full"], 1);
        assert_eq!(stats["health_queued_records"], 2);
        // The ring's own admission counts, which the configuration request reports, stay the
        // ring's; the definition's counter, which the trailer carries, has the refusal.
        assert_eq!(stats["queue_full"], 0);
        let counted = slot.plan().counters.get().unwrap().snapshot();
        let full = super::super::CAUSES
            .iter()
            .position(|cause| *cause == "queue_full")
            .unwrap();
        assert_eq!(counted[full], 1);
        assert_eq!(bytes.stats()["health_queue_bytes_full"], 1);
    }

    #[test]
    fn a_record_lost_to_an_unbuildable_batch_counts_against_its_definition_in_the_trailer() {
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        // No random bytes for the batch seed: the record's batch can't be built, and it is lost.
        queue.deny_batch_seed(true);
        assert!(queue.take_health(Duration::ZERO).is_none());
        queue.deny_batch_seed(false);
        assert!(queue.offer_health(&slot, &condition(&slot, 2)));
        let stats = queue.stats();
        assert_eq!(
            (
                stats["health_encode_failed"],
                stats["health_queued_records"]
            ),
            (1, 1)
        );
        // The ring's own counts, which the configuration request reports, stay the ring's.
        assert_eq!(stats["encode_failed"], 0);
        let batch = take(&queue);
        let rows = decode(batch.body()).2;
        assert_eq!(rows.iter().map(|row| row.1).collect::<Vec<_>>(), [2]);
        assert_eq!(
            definition_counters(batch.body(), slot.plan().encoding_id()),
            [("encode_failed".to_string(), 1)]
        );
        EventQueue::finish_health(&batch);
    }

    /// A batch trailer's per-definition counters for the definition `id`, as (reason, count).
    fn definition_counters(body: &[u8], id: [u8; 32]) -> Vec<(String, u64)> {
        let raw = raw(body);
        let parsed = struct_observation_codec::format2::parse(&raw).unwrap();
        parsed
            .header
            .refusal_counters()
            .filter(|counter| counter.encoding_id == id)
            .map(|counter| (counter.reason.to_string(), counter.count))
            .collect()
    }

    #[test]
    fn a_compression_failure_loses_only_the_framed_records_each_counted_once_through_retirement() {
        const BOUND: usize = 3 << 19;
        let (queue, slot, event) = lane(
            16,
            512,
            HealthLimits {
                records: 512,
                bytes: BOUND,
                delay: Duration::ZERO,
            },
        );
        let id = slot.plan().encoding_id();
        // Filling the lane also refuses a record at its byte bound; only the losses matter here.
        let failed = |body: &[u8]| {
            definition_counters(body, id)
                .into_iter()
                .filter(|(reason, _)| reason == "encode_failed")
                .map(|(_, count)| count)
                .collect::<Vec<_>>()
        };
        let number = slot.slot();
        let long = "k".repeat(4096);
        let large = |sequence| {
            slot.plan()
                .builtin_record(&[
                    V::Str(&long),
                    V::Str(&long),
                    V::Str("recovered"),
                    V::Str(&long),
                    V::Int(sequence),
                    V::Int(0),
                ])
                .unwrap()
        };
        // More than one batch's bytes, so the codec leaves a suffix of the leased records out.
        let mut offered = 0;
        while offered < 512 && queue.offer_health(&slot, &large(offered)) {
            offered += 1;
        }
        queue.pause_health_at(Some("compress"));
        let taking = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || queue.take_health(Duration::from_secs(5)))
        };
        assert!(queue.health_paused(Duration::from_secs(5)));
        // The framed records no longer hold the lane's room while they are compressed.
        assert!(queue.offer_health(&slot, &large(offered)));
        offered += 1;
        // The binding lets go while the batch is compressed: its records still pin the plan.
        drop(slot);
        queue.collect_retired_plans(true);
        assert!(queue.health_pinned_slots().contains(&number));
        queue.fail_next_health_compression();
        queue.pause_health_at(None);
        let first = taking.join().unwrap().expect("the suffix's first batch");
        let lost = queue.stats()["health_encode_failed"];
        let offered = usize::try_from(offered).unwrap();
        assert!(lost > 1 && lost < offered, "lost {lost} of {offered}");
        // The suffix leaves once, in order, each trailer counting every lost record once.
        let mut seen = Vec::new();
        let mut batch = Some(first);
        while let Some(held) = batch {
            assert_eq!(failed(held.body()), [lost as u64]);
            seen.extend(decode(held.body()).2.into_iter().map(|(_, n)| n));
            EventQueue::finish_health(&held);
            batch = queue.take_health(Duration::from_millis(100));
        }
        let expected: Vec<i64> = (lost..offered).map(|n| i64::try_from(n).unwrap()).collect();
        assert_eq!(seen, expected);
        let stats = queue.stats();
        assert_eq!(
            (
                stats["health_encode_failed"],
                stats["health_queued_records"],
                stats["health_in_flight_records"],
                stats["encode_failed"],
            ),
            (lost, 0, 0, 0)
        );
        assert!(queue.health_pinned_slots().is_empty());
        // Freed now, the definition's counters retire: the next batch carries them, unchanged.
        queue.collect_retired_plans(true);
        assert!(capture(&queue, &event, 1));
        let ring = queue
            .take(Duration::from_secs(5))
            .expect("the ring's batch");
        assert_eq!(failed(ring.body()), [lost as u64]);
        ring.finish();
    }

    #[test]
    fn a_batch_being_compressed_leaves_the_lanes_room_to_the_next_record() {
        let one = {
            let (_queue, slot, _) = lane(16, 512, LANE);
            condition(&slot, 1).encoded_len()
        };
        let by_records = HealthLimits { records: 1, ..LANE };
        let by_bytes = HealthLimits { bytes: one, ..LANE };
        for (limits, fails) in [
            (by_records, false),
            (by_records, true),
            (by_bytes, false),
            (by_bytes, true),
        ] {
            let (queue, slot, _) = lane(16, 512, limits);
            let id = slot.plan().encoding_id();
            assert!(queue.offer_health(&slot, &condition(&slot, 1)));
            // The lane is full until its record is framed.
            assert!(!queue.offer_health(&slot, &condition(&slot, 9)));
            queue.pause_health_at(Some("compress"));
            let taking = {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || queue.take_health(Duration::from_secs(5)))
            };
            assert!(queue.health_paused(Duration::from_secs(5)));
            // Framed: the next record fits while the first is compressed.
            assert!(queue.offer_health(&slot, &condition(&slot, 2)));
            assert!(!queue.offer_health(&slot, &condition(&slot, 9)));
            let refused =
                queue.stats()["health_queue_full"] + queue.stats()["health_queue_bytes_full"];
            assert_eq!(refused, 2, "fails: {fails}");
            if fails {
                queue.fail_next_health_compression();
            }
            queue.pause_health_at(None);
            let mut seen = Vec::new();
            let mut lost = Vec::new();
            let mut batch = taking.join().unwrap();
            while let Some(held) = batch {
                seen.extend(decode(held.body()).2.into_iter().map(|(_, n)| n));
                lost.push(
                    definition_counters(held.body(), id)
                        .into_iter()
                        .filter(|(reason, _)| reason == "encode_failed")
                        .map(|(_, count)| count)
                        .sum::<u64>(),
                );
                EventQueue::finish_health(&held);
                batch = queue.take_health(Duration::from_millis(50));
            }
            if fails {
                assert_eq!((seen, lost), (vec![2], vec![1]));
            } else {
                assert_eq!((seen, lost), (vec![1, 2], vec![0, 0]));
            }
            // The room comes back once the batches settle.
            assert!(queue.offer_health(&slot, &condition(&slot, 3)));
            EventQueue::finish_health(&take(&queue));
            let stats = queue.stats();
            assert_eq!(
                (
                    stats["health_encode_failed"],
                    stats["health_queued_records"],
                    stats["health_in_flight_records"],
                    stats["encode_failed"],
                ),
                (usize::from(fails), 0, 0, 0)
            );
            assert!(queue.health_pinned_slots().is_empty());
        }
    }

    #[test]
    fn shutdown_while_a_failing_batch_is_compressed_counts_its_records_once_as_abandoned() {
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        assert!(queue.offer_health(&slot, &condition(&slot, 2)));
        queue.pause_health_at(Some("compress"));
        let taking = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || queue.take_health(Duration::from_secs(5)).is_some())
        };
        assert!(queue.health_paused(Duration::from_secs(5)));
        // The deadline: no sender holds the batch, so the lane counts its records.
        assert_eq!(queue.abandon_claimed_health(), 0);
        queue.fail_next_health_compression();
        queue.pause_health_at(None);
        assert!(!taking.join().unwrap());
        let stats = queue.stats();
        assert_eq!(
            (
                stats["health_shutdown_abandoned"],
                stats["health_encode_failed"],
                stats["health_queued_records"],
                stats["health_in_flight_records"],
            ),
            (2, 0, 0, 0)
        );
        assert!(queue.health_pinned_slots().is_empty());
        let counted = slot.plan().counters.get().unwrap().snapshot();
        let failed = super::super::CAUSES
            .iter()
            .position(|cause| *cause == "encode_failed")
            .unwrap();
        assert_eq!(counted[failed], 0);
    }

    #[test]
    fn a_flush_covers_health_records_until_their_batch_settles() {
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        let target = queue.mark().unwrap();
        assert!(!queue.wait(target, Duration::from_millis(20)));
        let batch = take(&queue);
        assert!(!queue.wait(target, Duration::from_millis(20)));
        EventQueue::finish_health(&batch);
        assert!(queue.wait(target, Duration::from_secs(1)));
    }

    #[test]
    fn each_mark_waits_for_its_own_snapshot_of_ring_and_health() {
        let (queue, slot, event) = lane(16, 512, LANE);
        // Two marks at the same ring position, a health record each.
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        let first = queue.mark().unwrap();
        EventQueue::finish_health(&take(&queue));
        assert!(queue.offer_health(&slot, &condition(&slot, 2)));
        let second = queue.mark().unwrap();
        assert!(queue.wait(first, Duration::from_secs(1)));
        assert!(!queue.wait(second, Duration::from_millis(20)));
        let held = take(&queue);
        // A captured record after it: a third mark covers both lanes.
        assert!(capture(&queue, &event, 1));
        let third = queue.mark().unwrap();
        EventQueue::finish_health(&held);
        assert!(queue.wait(second, Duration::from_secs(1)));
        assert!(queue.wait(first, Duration::from_secs(1)));
        assert!(!queue.wait(third, Duration::from_millis(20)));
        queue
            .take(Duration::from_secs(5))
            .expect("the ring's batch")
            .finish();
        assert!(queue.wait(third, Duration::from_secs(1)));
    }

    #[test]
    fn records_the_codec_leaves_out_go_back_within_the_lanes_bounds() {
        const BOUND: usize = 3 << 19;
        let (queue, slot, _) = lane(
            16,
            512,
            HealthLimits {
                records: 512,
                bytes: BOUND,
                delay: Duration::ZERO,
            },
        );
        let long = "k".repeat(4096);
        let large = |sequence| {
            slot.plan()
                .builtin_record(&[
                    V::Str(&long),
                    V::Str(&long),
                    V::Str("recovered"),
                    V::Str(&long),
                    V::Int(sequence),
                    V::Int(0),
                ])
                .unwrap()
        };
        let mut offered = 0;
        while queue.offer_health(&slot, &large(offered)) {
            offered += 1;
        }
        let health = queue.health.get().unwrap();
        // A batch's worth leased, then the lane refilled while it is framed.
        let leased = queue.lease_health(&mut health.state.lock().unwrap());
        let taken = leased.len();
        let mut refilled = 0;
        while queue.offer_health(&slot, &large(offered + refilled)) {
            refilled += 1;
        }
        let batch = queue.build_health(health, leased).unwrap();
        assert!(
            batch.count() < taken,
            "the codec framed {} of {taken}",
            batch.count()
        );
        let stats = queue.stats();
        assert!(stats["health_queued_bytes"] <= BOUND, "{stats:?}");
        assert!(stats["health_queued_records"] <= 512, "{stats:?}");
        // Every admitted record leaves once.
        let mut sent = batch.count();
        EventQueue::finish_health(&batch);
        while let Some(batch) = queue.take_health(Duration::from_millis(100)) {
            sent += batch.count();
            EventQueue::finish_health(&batch);
        }
        let admitted = usize::try_from(offered + refilled).unwrap();
        assert_eq!(
            (sent, queue.stats()["health_admitted"]),
            (admitted, admitted)
        );
    }

    #[test]
    fn a_settled_token_returns_at_once_after_many_later_marks() {
        let (queue, slot, _) = lane(16, 512, LANE);
        let mut first = None;
        for sequence in 0..=MANY {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            first.get_or_insert(queue.mark().unwrap());
            EventQueue::finish_health(&take(&queue));
        }
        let first = first.unwrap();
        // Everything it covered has settled: it returns at once.
        assert!(queue.wait(first, Duration::ZERO));
        // A token no mark made waits for what it names as a ring position, and times out.
        assert!(!queue.wait(usize::MAX, Duration::from_millis(20)));
    }

    #[test]
    fn a_settled_snapshot_stays_settled_while_later_health_waits_and_marks_pile_up() {
        let limits = HealthLimits {
            records: 4096,
            bytes: 1 << 22,
            delay: Duration::ZERO,
        };
        let (queue, slot, event) = lane(4096, 1, limits);
        let settle_ring = |queue: &Arc<EventQueue>| {
            queue
                .take(Duration::from_secs(5))
                .expect("the ring's batch")
                .finish();
        };
        // A snapshot with one captured record and no health, settled.
        assert!(capture(&queue, &event, 1));
        let old = queue.mark().unwrap();
        settle_ring(&queue);
        assert!(queue.wait(old, Duration::ZERO));
        // A later health batch its sender holds, and a mark that covers it.
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        let held = take(&queue);
        let covering = queue.mark().unwrap();
        // Many marks over captured records that each settle.
        for count in 0..=MANY {
            assert!(capture(&queue, &event, count));
            queue.mark().unwrap();
            settle_ring(&queue);
        }
        assert!(queue.wait(old, Duration::ZERO));
        assert!(!queue.wait(covering, Duration::ZERO));
        // A mark after each new health record, all of them queued behind the held batch.
        for sequence in 2..=MANY + 1 {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            queue.mark().unwrap();
        }
        assert!(queue.wait(old, Duration::ZERO));
        assert!(!queue.wait(covering, Duration::ZERO));
        EventQueue::finish_health(&held);
        assert!(queue.wait(covering, Duration::ZERO));
    }

    #[test]
    fn a_wait_that_succeeded_keeps_succeeding_as_more_marks_follow() {
        let limits = HealthLimits {
            records: 4096,
            bytes: 1 << 22,
            delay: Duration::ZERO,
        };
        let (queue, slot, event) = lane(16, 1, limits);
        assert!(capture(&queue, &event, 1));
        queue
            .take(Duration::from_secs(5))
            .expect("the ring's batch")
            .finish();
        // Health record #0 held by its sender; T covers it.
        assert!(queue.offer_health(&slot, &condition(&slot, 0)));
        let held = take(&queue);
        let t = queue.mark().unwrap();
        // A mark per health record while #0 is held.
        for sequence in 1..=MANY {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            queue.mark().unwrap();
        }
        assert!(!queue.wait(t, Duration::ZERO));
        EventQueue::finish_health(&held);
        assert!(queue.wait(t, Duration::ZERO));
        // Later marks over records still queued; T stays settled.
        for sequence in 0..3 {
            assert!(queue.offer_health(&slot, &condition(&slot, 2000 + sequence)));
            queue.mark().unwrap();
            assert!(queue.wait(t, Duration::ZERO));
        }
    }

    #[test]
    fn a_snapshot_still_waiting_after_many_later_marks_settles_when_only_its_own_work_does() {
        let limits = HealthLimits {
            records: 4096,
            bytes: 1 << 22,
            delay: Duration::ZERO,
        };
        let (queue, slot, event) = lane(16, 1, limits);
        assert!(capture(&queue, &event, 1));
        queue
            .take(Duration::from_secs(5))
            .expect("the ring's batch")
            .finish();
        // Health record #0 held by its sender; T covers it. Then many more marks, each after a
        // health record that stays queued, all while #0 is held.
        assert!(queue.offer_health(&slot, &condition(&slot, 0)));
        let held = take(&queue);
        let t = queue.mark().unwrap();
        for sequence in 1..=MANY + 1 {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            queue.mark().unwrap();
        }
        assert!(!queue.wait(t, Duration::ZERO));
        // Only #0 settles: T's own snapshot is complete, though later health still waits.
        EventQueue::finish_health(&held);
        assert!(queue.wait(t, Duration::ZERO));
        for sequence in 0..3 {
            assert!(queue.offer_health(&slot, &condition(&slot, 5000 + sequence)));
            queue.mark().unwrap();
            assert!(queue.wait(t, Duration::ZERO));
        }
    }

    fn kept(queue: &Arc<EventQueue>) -> usize {
        queue.marks_kept()
    }

    #[test]
    fn what_the_lane_keeps_for_marks_is_bounded_by_the_work_still_pending() {
        let limits = HealthLimits {
            records: 4096,
            bytes: 1 << 22,
            delay: Duration::ZERO,
        };
        let (queue, slot, event) = lane(16, 1, limits);
        // Settled as they go: nothing is kept.
        for count in 0..MANY {
            assert!(capture(&queue, &event, count));
            queue.mark().unwrap();
            queue
                .take(Duration::from_secs(5))
                .expect("the ring's batch")
                .finish();
        }
        queue.mark().unwrap();
        assert!(kept(&queue) <= 1, "{}", kept(&queue));
        // Health held and queued behind it: at most an entry per queued record, and the marks
        // waiting on the held batch alone are one.
        assert!(queue.offer_health(&slot, &condition(&slot, 0)));
        let held = take(&queue);
        let first = queue.mark().unwrap();
        for sequence in 1..=MANY {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            queue.mark().unwrap();
        }
        let queued = queue.stats()["health_queued_records"];
        assert!(kept(&queue) <= queued + 2, "{} for {queued}", kept(&queue));
        assert!(!queue.wait(first, Duration::ZERO));
        EventQueue::finish_health(&held);
        assert!(queue.wait(first, Duration::ZERO));
    }

    #[test]
    fn a_held_first_batch_keeps_a_fixed_few_marks_however_long_later_work_settles() {
        let limits = HealthLimits {
            records: 4,
            bytes: 1 << 16,
            delay: Duration::ZERO,
        };
        // Room for two captured records: the held batch and one more.
        let (queue, slot, event) = lane(2, 1, limits);
        assert!(capture(&queue, &event, 0));
        let held = queue.take(Duration::from_secs(5)).expect("batch A");
        let first = queue.mark().unwrap();
        let mut middle = None;
        for cycle in 0..MANY * 2 {
            assert!(capture(&queue, &event, cycle + 1));
            queue.mark().unwrap();
            queue
                .take(Duration::from_secs(5))
                .expect("a later batch")
                .finish();
            assert!(queue.offer_health(&slot, &condition(&slot, cycle)));
            let mark = queue.mark().unwrap();
            EventQueue::finish_health(&take(&queue));
            if cycle == MANY {
                middle = Some(mark);
            }
            assert!(kept(&queue) <= 4, "cycle {cycle}: {}", kept(&queue));
        }
        let middle = middle.unwrap();
        assert!(!queue.wait(first, Duration::ZERO));
        assert!(!queue.wait(middle, Duration::ZERO));
        // Only A was ever pending: once it settles, every old wait does.
        held.finish();
        assert!(queue.wait(first, Duration::ZERO));
        assert!(queue.wait(middle, Duration::ZERO));
        let last = queue.mark().unwrap();
        assert!(queue.wait(last, Duration::ZERO));
        assert!(kept(&queue) <= 1, "{}", kept(&queue));
    }

    #[test]
    fn the_settled_start_of_a_step_stays_settled_while_its_later_data_waits() {
        let limits = HealthLimits {
            records: 4096,
            bytes: 1 << 22,
            delay: Duration::ZERO,
        };
        let (queue, slot, event) = lane(16, 1, limits);
        let settle_ring = |queue: &Arc<EventQueue>| {
            queue
                .take(Duration::from_secs(5))
                .expect("the ring's batch")
                .finish();
        };
        // No health yet: a settled mark, then a mark over a record still queued.
        assert!(capture(&queue, &event, 1));
        let early = queue.mark().unwrap();
        settle_ring(&queue);
        assert!(capture(&queue, &event, 2));
        let late = queue.mark().unwrap();
        // Many marks after it; their health records stay queued.
        for sequence in 1..=MANY {
            assert!(queue.offer_health(&slot, &condition(&slot, sequence)));
            queue.mark().unwrap();
        }
        assert!(queue.wait(early, Duration::ZERO));
        assert!(!queue.wait(late, Duration::ZERO));
        settle_ring(&queue);
        assert!(queue.wait(late, Duration::ZERO));
        // A further mark; both stay settled.
        assert!(queue.offer_health(&slot, &condition(&slot, 5000)));
        queue.mark().unwrap();
        assert!(queue.wait(early, Duration::ZERO));
        assert!(queue.wait(late, Duration::ZERO));
    }

    #[test]
    fn a_queued_health_record_keeps_its_slot_after_the_binding_lets_it_go() {
        let (queue, _, _) = lane(16, 512, LANE);
        let plan =
            Arc::new(CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap());
        let slot = queue.register_plan(plan).unwrap();
        let number = slot.slot();
        assert!(queue.offer_health(&slot, &condition(&slot, 7)));
        drop(slot);
        queue.collect_retired_plans(true);
        let batch = take(&queue);
        let (_, _, rows) = decode(batch.body());
        assert_eq!(rows.len(), 1);
        assert_eq!(queue.stats()["health_encode_failed"], 0);
        EventQueue::finish_health(&batch);
        // Framed: the slot is the table's to free again.
        assert!(queue.health_pinned_slots().is_empty());
        queue.collect_retired_plans(true);
        let again = queue
            .register_plan(Arc::new(
                CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap(),
            ))
            .unwrap();
        assert_eq!(again.slot(), number);
    }

    #[test]
    fn an_offer_that_meets_a_close_under_the_lock_is_refused() {
        let (queue, slot, _) = lane(16, 512, LANE);
        let health = queue.health.get().unwrap();
        let held = health.state.lock().unwrap();
        let offering = {
            let queue = Arc::clone(&queue);
            let record = condition(&slot, 1);
            let slot = queue.register_plan(Arc::clone(slot.plan())).unwrap();
            std::thread::spawn(move || queue.offer_health(&slot, &record))
        };
        // The offer has passed its first look and waits for the lock; the lane closes meanwhile.
        std::thread::sleep(Duration::from_millis(50));
        health.closed.store(true, Ordering::Release);
        drop(held);
        assert!(!offering.join().unwrap());
        let stats = queue.stats();
        assert_eq!(
            (
                stats["health_after_shutdown"],
                stats["health_queued_records"]
            ),
            (1, 0)
        );
    }

    #[test]
    fn shutdown_sends_what_waits_then_abandons_and_refuses_what_comes_after() {
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        queue.close();
        assert!(!queue.health_drained());
        assert!(!queue.offer_health(&slot, &condition(&slot, 2)));
        // Closing makes what waits due at once.
        let batch = take(&queue);
        EventQueue::finish_health(&batch);
        assert!(queue.health_drained());
        assert!(queue.take_health(Duration::from_millis(10)).is_none());
        let (abandoned, abandoned_slot, _) = lane(16, 512, LANE);
        assert!(abandoned.offer_health(&abandoned_slot, &condition(&abandoned_slot, 1)));
        assert!(abandoned.offer_health(&abandoned_slot, &condition(&abandoned_slot, 2)));
        abandoned.abandon();
        assert!(abandoned.take_health(Duration::from_millis(10)).is_none());
        let stats = abandoned.stats();
        assert_eq!(stats["health_shutdown_abandoned"], 2);
        assert_eq!(queue.stats()["health_after_shutdown"], 1);
    }

    #[test]
    fn a_batch_held_at_the_deadline_is_given_up_once() {
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        assert!(queue.offer_health(&slot, &condition(&slot, 2)));
        let batch = take(&queue);
        assert_eq!(queue.abandon_claimed_health(), 2);
        // The sender's late settle finds the lease gone and counts nothing again.
        assert!(!batch.settle(true));
    }

    #[test]
    fn a_batch_still_being_framed_when_shutdown_gives_up_is_counted_once_by_the_lane() {
        for deadline in [true, false] {
            let (queue, slot, _) = lane(16, 512, LANE);
            assert!(queue.offer_health(&slot, &condition(&slot, 1)));
            // Its sender has leased the record and waits for `taker` to frame it.
            let held = queue.taker.lock().unwrap();
            let taking = {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || queue.take_health(Duration::from_secs(5)).is_some())
            };
            let leased = || {
                queue
                    .health
                    .get()
                    .unwrap()
                    .state
                    .lock()
                    .unwrap()
                    .leased_records
            };
            let start = Instant::now();
            while leased() == 0 && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(leased(), 1);
            if deadline {
                // No sender holds it: the lane counts it, and delivery has nothing to count.
                assert_eq!(queue.abandon_claimed_health(), 0);
                assert_eq!(queue.stats()["health_shutdown_abandoned"], 1);
            } else {
                queue.abandon_health();
                assert_eq!(queue.stats()["health_shutdown_abandoned"], 0);
            }
            drop(held);
            assert!(!taking.join().unwrap());
            if !deadline {
                assert_eq!(queue.abandon_claimed_health(), 0);
            }
            let stats = queue.stats();
            assert_eq!(
                (
                    stats["health_shutdown_abandoned"],
                    stats["health_queued_records"],
                    stats["health_encode_failed"],
                ),
                (1, 0, 0)
            );
            assert!(queue.health_pinned_slots().is_empty());
        }
    }

    #[test]
    fn a_batch_built_but_not_yet_claimed_is_the_lanes_to_count_at_shutdown() {
        for deadline in [true, false] {
            let (queue, slot, _) = lane(16, 512, LANE);
            assert!(queue.offer_health(&slot, &condition(&slot, 1)));
            let health = queue.health.get().unwrap();
            // Framed and compressed, not yet handed to the sender: the state the batch is in
            // while `gzip` runs and until `claim_health` takes the lane's lock.
            let records = queue.lease_health(&mut health.state.lock().unwrap());
            let built = queue.build_health(health, records).expect("built");
            assert!(!built.body().is_empty());
            if deadline {
                // No sender holds it: delivery has nothing to count, the lane counts it.
                assert_eq!(queue.abandon_claimed_health(), 0);
            } else {
                queue.abandon_health();
            }
            assert!(EventQueue::claim_health(health, built).is_none());
            if !deadline {
                assert_eq!(queue.abandon_claimed_health(), 0);
            }
            let stats = queue.stats();
            assert_eq!(
                (
                    stats["health_shutdown_abandoned"],
                    stats["health_queued_records"],
                    stats["health_in_flight_records"],
                    stats["abandoned_leases"],
                ),
                (1, 0, 0, 0),
                "deadline: {deadline}"
            );
        }
        // Claimed, it is the sender's: the deadline returns its records to delivery.
        let (queue, slot, _) = lane(16, 512, LANE);
        assert!(queue.offer_health(&slot, &condition(&slot, 1)));
        let held = take(&queue);
        assert_eq!(queue.abandon_claimed_health(), 1);
        assert_eq!(queue.stats()["health_shutdown_abandoned"], 0);
        assert!(!held.settle(true));
    }

    #[test]
    fn without_the_lane_a_health_record_is_not_taken() {
        let queue = EventQueue::new_compact(
            Arc::new(Budget::new(4, 1 << 20)),
            Limits {
                record_bytes: 65536,
                batch_records: 8,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
            resource(),
            Arc::new(AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .unwrap();
        let plan =
            Arc::new(CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap());
        let slot = queue.register_plan(plan).unwrap();
        assert!(!queue.has_health());
        assert!(!queue.offer_health(&slot, &condition(&slot, 1)));
        assert!(queue.health_drained());
    }
}
