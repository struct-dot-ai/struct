//! Owned compact event batches over the event ring. No Python object, network client, or Python
//! callback enters this queue.
//!
//! A capture writes its record into the ring and returns; it takes no lock of the SDK's own and
//! never waits. The batcher, called by Rust delivery's senders, is the ring's one reader. Two
//! mutexes, neither ever taken by a capture:
//! - `taker` serialises readers while they walk and copy records out of the ring. Only a
//!   sender's take (with the host's lock released: CPython's GIL) and shutdown's `abandon` take
//!   it.
//! - `leases` holds the bookkeeping: batches in flight, the flush mark, records taken. Its
//!   sections are a few field updates, because threads holding the host's lock take it (`mark`,
//!   `stats`). Compression runs outside both.
//!
//! A capture and the controller's tick prove they are the ring's one writer with the host's
//! `OneWriter` proof (CPython: the interpreter lock), which the `*_as` methods take.
//!
//! The batcher resolves each record's plan slot under the plan table's lock (taken also by
//! registration, never by a capture), and builds a format 2 batch with the codec while it holds
//! `taker`: only the records the batch took leave the ring.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use struct_capture_core::ElapsedClock as _;
use struct_observation_core::event_ring::OneWriter;
use struct_observation_core::span_record::SpanView;

use crate::event_budget::Budget;
use crate::event_compact::{
    encode_batch, BatchRecord, CompactPlan, CompactResource, Encoded, RecordView, RingRecord,
    REFUSAL_REASONS,
};
#[cfg(test)]
use crate::event_ring::WakePoint;
use crate::event_ring::{footprint, Refusal, Ring, RingReader, MAX_RECORD};
use crate::guard;

mod health;
pub use health::{HealthBatch, HealthLimits, HealthSource, HEALTH_COUNTS, HEALTH_STAT_KEYS};

/// The refusals at admission: a capture's record never entered the ring.
pub const ADMISSION_CAUSES: [&str; 8] = [
    "queue_full",
    "queue_bytes_full",
    "queue_unprovisioned",
    "record_too_large",
    "queue_reentrant",
    "after_shutdown",
    "snapshot_failed",
    "compact_off",
];

/// Every loss cause, in the order the per-definition counters keep them. Each travels in the
/// batch trailer's reason totals; the codec takes any short snake_case name.
const CAUSES: [&str; REFUSAL_REASONS] = [
    "queue_full",
    "queue_bytes_full",
    "queue_unprovisioned",
    "record_too_large",
    "queue_reentrant",
    "after_shutdown",
    "snapshot_failed",
    "encode_failed",
    "shutdown_abandoned",
    "compact_off",
    // Metric outcomes, counted by instrument: a measurement
    // that added nothing, one sent to the overflow series past the series limit or for want of
    // provisioned room, an integer sum that became a float, and a series forgotten when idle.
    "invalid_measurement",
    "series_limit",
    "series_unprovisioned",
    "integer_overflow",
    "series_evicted",
    // Span outcomes, counted by the output's definition. A span's `record_too_large` and
    // `encode_failed` share the event reasons above.
    "span_limit",
    "no_open_span",
    "span_storage_full",
    "contribution_limit",
    "link_limit",
    "invalid_parent",
    "invalid_link",
    "span_ids_unavailable",
];

/// The keys of [`EventQueue::stats`], so an owner whose ring has not started reports the same
/// keys with zeros.
pub const STAT_KEYS: [&str; 42] = [
    "queue_full",
    "queue_bytes_full",
    "queue_unprovisioned",
    "record_too_large",
    "queue_reentrant",
    "after_shutdown",
    "snapshot_failed",
    "encode_failed",
    "shutdown_abandoned",
    "compact_off",
    "invalid_measurement",
    "series_limit",
    "series_unprovisioned",
    "integer_overflow",
    "series_evicted",
    "span_limit",
    "no_open_span",
    "span_storage_full",
    "contribution_limit",
    "link_limit",
    "invalid_parent",
    "invalid_link",
    "span_ids_unavailable",
    "metric_encode_failed",
    "metric_shutdown_abandoned",
    "abandoned_leases",
    "faults",
    "closed",
    "admitted",
    "batches",
    "disabled",
    "ring_queued_bytes",
    "ring_spare_bytes",
    "ring_spare_target",
    "ring_segments_faulted",
    "ring_segments_released",
    "ring_retired",
    "ring_keeper_faults",
    "outstanding_records",
    "outstanding_bytes",
    "queued_records",
    "in_flight_batches",
];

/// Adds the host's own process-wide refusal totals to a batch trailer's reason totals: refusals
/// made before any queue sees a record (CPython: `policy_unproven` and the fork refusals). Runs on
/// a sender thread under `taker`: it reads atomics and calls no host code.
pub type HostReasons = fn(&mut Vec<(&'static str, u64)>);

/// How often a waiting flush (and the test surface's `take`) looks at the ring again. Captures
/// send no signal, so such a wait polls.
const TAKE_POLL: Duration = Duration::from_millis(5);
/// gzip level 1: about half level 6's CPU per event
/// for nearly the same saving on Observation records.
const GZIP_LEVEL: u32 = 1;

#[derive(Clone, Copy)]
pub struct Limits {
    pub record_bytes: usize,
    pub batch_records: usize,
    pub batch_bytes: usize,
    pub delay: Duration,
}

/// Leases of metric point batches are keyed from here up, above every ring position: they
/// never hold back a flush of the ring, and the ring's records never sort among them.
const METRIC_LEASES: u64 = 1 << 63;

/// The batcher's metric work, under `taker`: the series memory across intervals, and points
/// folded from a handed-over set that have not gone into a batch yet.
#[derive(Default)]
struct MetricBatching {
    folder: crate::metrics::fold::Folder,
    pending: std::collections::VecDeque<crate::metrics::fold::Point>,
    next_lease: u64,
}

struct InFlight {
    /// Metric points a metric batch carries: not charged to the budget, but lost and counted
    /// `shutdown_abandoned` if shutdown abandons the batch.
    points: usize,
    count: usize,
    charge: usize,
    claimed: bool,
}

/// The reader's bookkeeping, under `leases`. Never held across a copy or compression.
struct Leases {
    in_flight: BTreeMap<u64, InFlight>,
    flush_through: u64,
    /// Records taken from the ring so far; with the ring's published count, what is queued.
    records_read: u64,
    /// Each sender sleeping in `take_until`: its token and the marks it wants waking at. The
    /// ring is given the earliest, so one sender's marks never hide another's.
    waiters: Vec<(u64, u64, u64)>,
    next_waiter: u64,
}

impl Leases {
    /// A sender is about to sleep: adds its marks. Returns its token for `disarm`.
    fn arm(&mut self, ring: &Ring, bytes: u64, records: u64) -> u64 {
        let token = self.next_waiter;
        self.next_waiter = self.next_waiter.wrapping_add(1);
        self.waiters.push((token, bytes, records));
        self.publish_wake(ring);
        token
    }

    /// The sender woke or left: its marks go, and the ring keeps only the others'.
    fn disarm(&mut self, ring: &Ring, token: u64) {
        self.waiters.retain(|(waiter, _, _)| *waiter != token);
        self.publish_wake(ring);
    }

    fn publish_wake(&self, ring: &Ring) {
        let earliest = self
            .waiters
            .iter()
            .fold(None, |least, &(_, bytes, records)| {
                Some(match least {
                    None => (bytes, records),
                    Some((b, r)) => (bytes.min(b), records.min(r)),
                })
            });
        ring.set_reader_wake(earliest);
    }
}

pub struct EventQueue {
    armed: u64,
    host_reasons: HostReasons,
    pub budget: Arc<Budget>,
    limits: Limits,
    /// The compact batch state: plans, stream and sequence.
    compact: Compact,
    ring: Arc<Ring>,
    /// The ring's one reader, so only its holder walks and hands back records.
    taker: Mutex<RingReader>,
    leases: Mutex<Leases>,
    wake: Condvar,
    closed: AtomicBool,
    /// Set by `abandon`. A reader that held `taker` when it was set abandons for it before handing
    /// anything back, and no batch is claimed after it.
    abandoning: AtomicBool,
    /// Runs while a reader still holds `taker`, just before it lets go: the window the
    /// abandonment handoff must survive.
    #[cfg(test)]
    before_unlock: Mutex<Option<Box<dyn Fn() + Send>>>,
    losses: [AtomicUsize; REFUSAL_REASONS],
    /// Metric points lost to `encode_failed` and `shutdown_abandoned`, counted here only, never
    /// in `losses`: the branch reads `losses` as its log counts, each counter on its own, and the
    /// trailer adds the two when it builds its reason totals.
    metric_losses: [AtomicUsize; 2],
    abandoned_leases: AtomicUsize,
    faults: AtomicUsize,
    admitted: AtomicUsize,
    /// When the oldest queued record makes a batch due by age, on `monotonic_nanos`; `u64::MAX`
    /// when the ring was empty. Written by the reader holding `taker`, after each look.
    next_due: AtomicU64,
    /// Moved by `wake_readers`: a reader waiting in `take_until` returns, so its sender can look
    /// at its shutdown deadline. A flush's own notification does not move it.
    interrupts: AtomicU64,
    /// The ring position of the host's last `withdraw`: event records written before it are never
    /// sent, and no batch holds records from both sides of it. 0 until the first.
    withdrawn: AtomicU64,
    /// Until when, on the suspend-aware clock (`SuspendAwareClock`), the host permits event
    /// batches to be sent (`permit`); `u64::MAX`, no limit, until it sets one.
    permit_until: AtomicU64,
    /// The host's own check before each event batch's first write, once it turns it on.
    fence: Fence,
    /// Health records, apart from the ring, once the host turns the lane on (`attach_health`).
    health: OnceLock<health::HealthLane>,
}

/// How long a sender waits for the host's answer before an event batch's first write. One that
/// doesn't come in time refuses the batch: nothing the host hasn't vouched for is sent.
pub const FENCE_WAIT: Duration = Duration::from_secs(2);

/// A question a sender asks the host just before an event batch's first write, and the host's
/// answer: whether what it recorded may still be sent (Ruby: whether every Observed method is
/// still the one it prepared). The host answers on its own thread (`fence_wait`,
/// `fence_answer`), so no sender calls into it. One answer covers every question asked before the
/// host started checking.
#[derive(Default)]
struct Fence {
    state: Mutex<FenceState>,
    asked: Condvar,
    answered: Condvar,
}

#[derive(Default)]
struct FenceState {
    on: bool,
    closed: bool,
    /// Questions asked so far, each numbered by this count.
    asked: u64,
    /// Every question up to this one is answered.
    answered: u64,
    /// Every question up to this one was refused.
    refused: u64,
}

/// The suspend-aware clock (`SuspendAwareClock`) now, `None` where it is unavailable or a read
/// fails. Tests move it ahead of `Instant` (`BOOT_AHEAD`), as a system suspend does.
fn boot_now() -> Option<u64> {
    let now = struct_capture_core::SuspendAwareClock::new().ok()?.now_ns();
    if now == u64::MAX {
        return None;
    }
    #[cfg(test)]
    let now = now.saturating_add(BOOT_AHEAD.load(Ordering::Acquire));
    Some(now)
}

/// Nanoseconds a test has moved the suspend-aware clock ahead, as a suspend moves
/// `CLOCK_BOOTTIME` but not `Instant`.
#[cfg(test)]
pub(crate) static BOOT_AHEAD: AtomicU64 = AtomicU64::new(0);

/// A permit's end on the suspend-aware clock, `within` after `now`. A failed clock read
/// (`u64::MAX`) permits nothing, and no sum reaches `u64::MAX`, which means "no limit".
fn permit_deadline(now: u64, within: Duration) -> u64 {
    if now == u64::MAX {
        return 0;
    }
    let within = u64::try_from(within.as_nanos()).unwrap_or(u64::MAX);
    now.saturating_add(within).min(u64::MAX - 1)
}

/// Why compact records stopped in this process. Stored once, at the transition; the first reason
/// stays.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum OffReason {
    /// Python turned compact off (`disable_compact`).
    Disabled = 1,
    /// No random bytes for a batch's seed.
    NoSeed = 2,
    /// The receiver has no compact route.
    RouteMissing = 3,
    /// The compact ring could not start.
    RingUnavailable = 4,
}

impl OffReason {
    /// The reason a stored code names; `None` for 0, compact still on.
    pub fn name(code: u8) -> Option<&'static str> {
        match code {
            1 => Some("disabled"),
            2 => Some("no_seed"),
            3 => Some("route_missing"),
            4 => Some("ring_unavailable"),
            _ => None,
        }
    }
}

/// The compact batch state: each record names its plan by slot; a batch is format 2, built by
/// the codec, which also decides where a batch is full. Only the reader holding `taker` builds a
/// batch.
struct Compact {
    resource: CompactResource,
    /// Random per queue, so per process: a forked child's fresh queue draws its own.
    stream: [u8; 16],
    /// The next batch's sequence: batches follow record order with no gaps.
    sequence: AtomicU64,
    /// The plans queued records name, by slot. Registration (off a caller's thread) and the
    /// batcher take this lock; a capture never does.
    plans: Mutex<PlanTable>,
    /// Plans whose binding is gone, not yet freed: the batcher looks for them only then.
    retiring: AtomicUsize,
    /// Set once and never cleared, to the [`OffReason`] that stopped it: this process produces
    /// no more compact records. 0 while it does.
    off: AtomicU8,
    batches: AtomicUsize,
    /// The controller's last tick on [`monotonic_nanos`], 0 before its first: shared with the
    /// owner, whose `retire` stores it each tick. A batch carries now minus it as its tick age.
    last_tick: Arc<AtomicU64>,
    /// Where the next batch's trailer starts among the live counters when they do not all fit:
    /// each value is cumulative, so carrying them in turn loses nothing.
    rotation: AtomicUsize,
    /// This SDK instance's metric tables, once a metric binding registered or self-metrics were
    /// reported: their sets are folded and sent in this stream's batches, and their last swap is
    /// the trailer's swap age.
    metrics: std::sync::OnceLock<Arc<crate::metrics::owner::Metrics>>,
    /// Only the batcher touches it, holding `taker`. Boxed: most queues never carry metrics.
    metric_batching: Box<Mutex<MetricBatching>>,
    /// Test surface: no OS random bytes for a batch seed while set.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    no_seed: AtomicBool,
}

impl Compact {
    /// Sixteen bytes from the OS for one batch's seed.
    fn seed(&self) -> Option<[u8; 16]> {
        #[cfg(any(test, feature = "adapter-test-surface"))]
        if self.no_seed.load(Ordering::Relaxed) {
            return None;
        }
        crate::event_id::os_random()
    }
}

#[derive(Default)]
struct PlanTable {
    slots: Vec<Option<Arc<CompactPlan>>>,
    free: Vec<u32>,
    /// Each registered definition's refusal counters, by encoding ID: one set per definition,
    /// whatever its bindings, so re-binding while a plan of it is registered never starts a new
    /// epoch. Registering it again after its last plan was freed does: a new epoch, while the old
    /// one's counters may still be retired.
    counters: std::collections::HashMap<[u8; 32], LiveCounters>,
    /// Counters of definitions no plan names any more, kept until ingest acknowledged a batch
    /// that carried their final value, up to [`MAX_RETIRED_COUNTERS`]. Under this table's lock,
    /// so one trailer never reads the same counter epoch both live and retired (one definition
    /// can appear twice, as an old retired epoch and a new live one).
    retired: std::collections::VecDeque<RetiredCounters>,
    /// Metric instruments that left the plan, by encoding ID, each with the collection sequence
    /// of the last set that can still hold its table: their counters are given up once the
    /// batcher has folded that set, so its final interval's outcomes are still theirs.
    leaving: Vec<([u8; 32], u64)>,
}

/// A compact batch's body and the epochs of the retired refusal counters its trailer carries.
type Framed = (Vec<u8>, Vec<u64>);

/// A ring record read back by the batcher before its plans are resolved.
enum Gathered<'b> {
    Event(RecordView<'b>),
    Span(SpanView<'b>),
}

/// A definition's counters as the trailer reads them: encoding ID, epoch, counts by reason.
type CounterSnapshot = ([u8; 32], u64, [u64; crate::event_compact::REFUSAL_REASONS]);

/// A definition's live counters and how many registered plans share them.
struct LiveCounters {
    counters: Arc<crate::event_compact::DefinitionRefusals>,
    plans: usize,
}

/// A definition's counts once no plan of it remains, final since no record names it any more.
struct RetiredCounters {
    encoding_id: [u8; 32],
    epoch: u64,
    counts: [u64; crate::event_compact::REFUSAL_REASONS],
}

/// The most retired definitions' counters kept for the trailer. When full of counters no acknowledged
/// batch has carried yet (a long delivery outage with heavy definition churn), the oldest goes
/// anyway: only its per-definition detail is lost, since its refusals stay in the reason totals.
const MAX_RETIRED_COUNTERS: usize = 256;

/// The most plans one compact queue names at once: every registered binding (at most 20,000)
/// and those retired whose records are still queued. Past it a binding does not register.
const MAX_PLAN_SLOTS: usize = 32_768;

/// A binding's hold on its plan's slot. Dropped with the binding, after every capture that used
/// it has written its record (each holds the binding while it captures), so the ring's write
/// position then is past every record naming the slot: the batcher frees the slot once `read`
/// passes it. Dropping never takes a lock, so it may happen on a caller's thread.
pub struct PlanSlot {
    queue: Arc<EventQueue>,
    plan: Arc<CompactPlan>,
    slot: u32,
}

impl PlanSlot {
    pub fn slot(&self) -> u32 {
        self.slot
    }
    pub fn plan(&self) -> &Arc<CompactPlan> {
        &self.plan
    }
}

impl Drop for PlanSlot {
    fn drop(&mut self) {
        if self.queue.armed != crate::fork::generation() {
            return;
        }
        // Counted first: a free that sees the plan retired then always has it counted, so its
        // subtraction can never leave the count above what is still retiring.
        self.queue.compact.retiring.fetch_add(1, Ordering::AcqRel);
        self.plan.retire_at(self.queue.ring.written());
    }
}

pub enum Offered {
    Handled,
    Fallback,
}

fn refusal_cause(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Full => "queue_full",
        Refusal::Unprovisioned => "queue_unprovisioned",
        Refusal::TooLarge => "record_too_large",
        Refusal::Reentrant => "queue_reentrant",
        // Before admission, so not `encode_failed`, which counts admitted records.
        Refusal::Encode => "snapshot_failed",
    }
}

/// What a record charges the shared budget: its footprint in the ring.
#[inline]
fn charge_of(body: usize) -> usize {
    u64::try_from(body)
        .ok()
        .and_then(footprint)
        .and_then(|span| usize::try_from(span).ok())
        .unwrap_or(usize::MAX)
}

/// Nanoseconds on the monotonic clock since its first reading in this process. A batch's age is
/// measured on it, so a wall clock that steps never holds a record back.
#[inline]
pub fn monotonic_nanos() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn gzip(raw: &[u8]) -> Option<Vec<u8>> {
    let mut encoder =
        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(GZIP_LEVEL));
    encoder.write_all(raw).ok()?;
    encoder.finish().ok()
}

impl EventQueue {
    /// The compact queue, charging the native output owner's record budget.
    /// `None` without randomness for its stream ID, or without a ring.
    pub fn new_compact(
        budget: Arc<Budget>,
        limits: Limits,
        resource: CompactResource,
        last_tick: Arc<AtomicU64>,
        host_reasons: HostReasons,
    ) -> Option<Arc<Self>> {
        let stream = crate::event_id::os_random()?;
        let ring = Ring::start()?;
        let reader = ring.reader()?;
        let limits = Limits {
            batch_records: limits
                .batch_records
                .min(struct_observation_codec::MAX_RECORDS),
            ..limits
        };
        Some(Arc::new(Self {
            armed: crate::fork::generation(),
            host_reasons,
            budget,
            limits,
            compact: Compact {
                resource,
                stream,
                sequence: AtomicU64::new(0),
                plans: Mutex::new(PlanTable::default()),
                retiring: AtomicUsize::new(0),
                off: AtomicU8::new(0),
                batches: AtomicUsize::new(0),
                last_tick,
                rotation: AtomicUsize::new(0),
                metrics: std::sync::OnceLock::new(),
                metric_batching: Box::default(),
                #[cfg(any(test, feature = "adapter-test-surface"))]
                no_seed: AtomicBool::new(false),
            },
            ring,
            taker: Mutex::new(reader),
            leases: Mutex::new(Leases {
                in_flight: BTreeMap::new(),
                flush_through: 0,
                records_read: 0,
                waiters: Vec::new(),
                next_waiter: 0,
            }),
            wake: Condvar::new(),
            closed: AtomicBool::new(false),
            abandoning: AtomicBool::new(false),
            #[cfg(test)]
            before_unlock: Mutex::new(None),
            losses: std::array::from_fn(|_| AtomicUsize::new(0)),
            metric_losses: std::array::from_fn(|_| AtomicUsize::new(0)),
            abandoned_leases: AtomicUsize::new(0),
            faults: AtomicUsize::new(0),
            admitted: AtomicUsize::new(0),
            next_due: AtomicU64::new(u64::MAX),
            interrupts: AtomicU64::new(0),
            withdrawn: AtomicU64::new(0),
            permit_until: AtomicU64::new(u64::MAX),
            fence: Fence::default(),
            health: OnceLock::new(),
        }))
    }

    #[cfg(test)]
    pub(crate) fn test_ring(&self) -> &Ring {
        &self.ring
    }

    /// Lets the ring keeper wake Rust delivery's waiting senders. The keeper holds only a weak
    /// reference, so the queue's lifetime stays its owner's.
    pub fn connect_reader(self: &Arc<Self>) {
        let queue = Arc::downgrade(self);
        self.ring.set_reader_notify(Box::new(move || {
            if let Some(queue) = queue.upgrade() {
                // Under `leases`, which a sender holds from its last look until it sleeps, so
                // the wake-up cannot fall between the two.
                if let Ok(leases) = queue.leases.lock() {
                    queue.wake.notify_all();
                    #[cfg(test)]
                    queue.ring.probe(WakePoint::Notified);
                    drop(leases);
                }
            }
        }));
    }

    pub fn refuse(&self, cause: &str, count: usize) {
        if let Some((_, counter)) = CAUSES
            .iter()
            .zip(&self.losses)
            .find(|(candidate, _)| **candidate == cause)
        {
            counter.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Metric points lost to `encode_failed` or `shutdown_abandoned`: counted apart from events,
    /// so they are never counted as log records; the trailer's reason totals include them.
    pub fn refuse_points(&self, cause: &str, count: usize) {
        let index = match cause {
            "encode_failed" => 0,
            "shutdown_abandoned" => 1,
            _ => return,
        };
        if let Some(counter) = self.metric_losses.get(index) {
            counter.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// A span refused before it reached the ring (or an update before it reached its span),
    /// counted against the output's definition in the trailer. With the GIL held.
    pub fn refuse_span(&self, plan: &CompactPlan, cause: &str) {
        if self.armed == crate::fork::generation() {
            self.refuse_for(plan, cause);
        }
    }

    /// Whether the queue has closed (shutdown): a span started now would never be written.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// A refusal of one record of `plan`: added to the reason's total and to the plan's own
    /// counter, which the batch trailer carries per definition.
    pub fn refuse_for(&self, plan: &CompactPlan, cause: &str) {
        self.refuse(cause, 1);
        if let (Some(reason), Some(counters)) = (
            CAUSES.iter().position(|candidate| *candidate == cause),
            plan.counters.get(),
        ) {
            counters.add(reason, 1);
        }
    }

    pub fn compact_resource(&self) -> &CompactResource {
        &self.compact.resource
    }

    /// Records admitted so far. Captures write it under the GIL, one at a time, so a capture
    /// reading it before and after its own offer learns whether that offer was admitted.
    pub fn admitted_count(&self) -> usize {
        self.admitted.load(Ordering::Relaxed)
    }

    /// Whether this process has stopped producing compact records.
    pub fn compact_off(&self) -> bool {
        self.compact.off.load(Ordering::Relaxed) != 0
    }

    /// Why this process stopped producing compact records; `None` while it produces them.
    pub fn compact_off_reason(&self) -> Option<&'static str> {
        OffReason::name(self.compact.off.load(Ordering::Acquire))
    }

    /// Stop producing compact records for the life of this queue. Later events are refused and
    /// counted `compact_off`; records already queued are sent as they are. The first reason is
    /// kept.
    pub fn stop_compact(&self, reason: OffReason) {
        let _ =
            self.compact
                .off
                .compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Whether every plan slot is taken: registration then frees retired ones first.
    pub fn plan_slots_full(&self) -> bool {
        self.compact
            .plans
            .lock()
            .is_ok_and(|table| table.free.is_empty() && table.slots.len() >= MAX_PLAN_SLOTS)
    }

    /// Gives `plan` a slot that this queue's records can name it by. Off a caller's thread.
    /// `None` when every slot is taken (the binding then does not register).
    pub fn register_plan(self: &Arc<Self>, plan: Arc<CompactPlan>) -> Option<PlanSlot> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let mut table = self.compact.plans.lock().ok()?;
        let slot = match table.free.pop() {
            Some(slot) => slot,
            None if table.slots.len() < MAX_PLAN_SLOTS => {
                table.slots.push(None);
                u32::try_from(table.slots.len().checked_sub(1)?).ok()?
            }
            None => return None,
        };
        *table.slots.get_mut(usize::try_from(slot).ok()?)? = Some(Arc::clone(&plan));
        let live = table
            .counters
            .entry(plan.encoding_id())
            .or_insert_with(|| LiveCounters {
                counters: Arc::new(crate::event_compact::DefinitionRefusals::new()),
                plans: 0,
            });
        live.plans = live.plans.saturating_add(1);
        let _ = plan.counters.set(Arc::clone(&live.counters));
        drop(table);
        Some(PlanSlot {
            queue: Arc::clone(self),
            plan,
            slot,
        })
    }

    /// A metric instrument's counters, held while it is installed, as a plan holds its
    /// definition's: one set per encoding ID, so its trailer counters carry it per definition.
    pub fn hold_metric_counters(&self, id: [u8; 32]) {
        let Ok(mut table) = self.compact.plans.lock() else {
            return;
        };
        let live = table.counters.entry(id).or_insert_with(|| LiveCounters {
            counters: Arc::new(crate::event_compact::DefinitionRefusals::new()),
            plans: 0,
        });
        live.plans = live.plans.saturating_add(1);
    }

    /// Gives up a metric instrument's counters when it leaves the plan, once the batcher has
    /// folded `last`, the collection sequence of the last set that can hold its table: retired
    /// then, as a plan's are, once nothing holds them. A binding of the same encoding registered
    /// meanwhile keeps the same counters, so no new epoch starts.
    pub fn release_metric_counters(&self, id: [u8; 32], last: u64) {
        if let Ok(mut table) = self.compact.plans.lock() {
            table.leaving.push((id, last));
        }
    }

    /// Gives up the counters of instruments whose last set, up to `folded`, has been folded.
    fn release_left_metric_counters(compact: &Compact, folded: u64) {
        let Ok(mut table) = compact.plans.lock() else {
            return;
        };
        let PlanTable {
            counters,
            retired,
            leaving,
            ..
        } = &mut *table;
        leaving.retain(|(id, last)| {
            if *last > folded {
                return true;
            }
            Self::release_counters(counters, retired, *id);
            false
        });
    }

    /// Counts a metric outcome of one instrument: in the reason's total and the instrument's own
    /// counter. Called by the batcher, never a capture.
    fn count_metric(&self, compact: &Compact, id: [u8; 32], cause: &str, count: u64) {
        if count == 0 {
            return;
        }
        self.refuse(cause, usize::try_from(count).unwrap_or(usize::MAX));
        let Some(index) = CAUSES.iter().position(|candidate| *candidate == cause) else {
            return;
        };
        if let Ok(table) = compact.plans.lock() {
            if let Some(live) = table.counters.get(&id) {
                live.counters.add(index, count);
            }
        }
    }

    /// Writes one compact record into the ring, naming its plan by `slot`. Called with the
    /// host's one-writer proof (CPython: the interpreter lock held); never waits, and when there
    /// is no room refuses at once, counted. `Fallback` only in a forked child, which owns nothing
    /// here.
    pub fn offer_compact_as<W: OneWriter>(
        &self,
        writer: W,
        record: &impl RingRecord,
        slot: u32,
        plan: &CompactPlan,
    ) -> Offered {
        if self.armed != crate::fork::generation() {
            return Offered::Fallback;
        }
        if self.closed.load(Ordering::Acquire) {
            self.refuse_for(plan, "after_shutdown");
            return Offered::Handled;
        }
        // A host's own record type may fail while sizing itself: refused, nothing charged.
        let Ok(size) = guard::contain(|| record.encoded_len()) else {
            self.refuse_for(plan, "snapshot_failed");
            return Offered::Handled;
        };
        let charge = charge_of(size);
        let largest = usize::try_from(MAX_RECORD).unwrap_or(usize::MAX);
        if charge > self.limits.record_bytes.min(largest) {
            self.refuse_for(plan, "record_too_large");
            return Offered::Handled;
        }
        if let Err(reason) = self.budget.charge(1, charge) {
            self.refuse_for(plan, reason);
            return Offered::Handled;
        }
        let pushed = guard::contain(|| {
            self.ring.push(writer, size, monotonic_nanos(), |out| {
                record.write(slot, out)
            })
        })
        .unwrap_or(Err(Refusal::Encode));
        match pushed {
            Ok(()) => {
                // One writer (captures, under the writer proof): a store, not a locked increment.
                self.admitted.store(
                    self.admitted.load(Ordering::Relaxed).saturating_add(1),
                    Ordering::Relaxed,
                );
            }
            Err(refusal) => {
                self.budget.discharge(1, charge);
                self.refuse_for(plan, refusal_cause(refusal));
            }
        }
        Offered::Handled
    }

    /// Writes one ended span's record (`SpanRecord::encode`'s bytes) into the ring. As
    /// `offer_compact_as`: called with the one-writer proof, never waits, refuses at once and
    /// counts, against `refusal_plan` (the creator's) for its definition. Its contributions name
    /// their plans by slot; the batcher resolves them as it does an event's. `Fallback` when
    /// compact is off, and in a forked child: the span is not queued and the caller counts it.
    pub fn offer_span_as<W: OneWriter>(
        &self,
        writer: W,
        bytes: &[u8],
        refusal_plan: &CompactPlan,
    ) -> (Offered, bool) {
        if self.armed != crate::fork::generation() {
            return (Offered::Fallback, false);
        }
        // Compact is off: a span record has no other path, so one ending now is not queued for a
        // batch that would never be sent (the SDK reports `spans_unavailable`). Records already
        // queued drain as they are.
        if self.compact_off() {
            return (Offered::Fallback, false);
        }
        if self.closed.load(Ordering::Acquire) {
            self.refuse_for(refusal_plan, "after_shutdown");
            return (Offered::Handled, false);
        }
        // Anything else would be read back as an event naming a plan slot.
        if !SpanView::is_span(bytes) {
            self.refuse_for(refusal_plan, refusal_cause(Refusal::Encode));
            return (Offered::Handled, false);
        }
        let size = bytes.len();
        let charge = charge_of(size);
        let largest = usize::try_from(MAX_RECORD).unwrap_or(usize::MAX);
        if charge > self.limits.record_bytes.min(largest) {
            self.refuse_for(refusal_plan, "record_too_large");
            return (Offered::Handled, false);
        }
        if let Err(reason) = self.budget.charge(1, charge) {
            self.refuse_for(refusal_plan, reason);
            return (Offered::Handled, false);
        }
        let pushed = guard::contain(|| {
            self.ring.push(writer, size, monotonic_nanos(), |out| {
                if out.len() != bytes.len() {
                    return false;
                }
                out.copy_from_slice(bytes);
                true
            })
        })
        .unwrap_or(Err(Refusal::Encode));
        let admitted = match pushed {
            Ok(()) => {
                // One writer (captures, under the writer proof): a store, not a locked increment.
                self.admitted.store(
                    self.admitted.load(Ordering::Relaxed).saturating_add(1),
                    Ordering::Relaxed,
                );
                true
            }
            Err(refusal) => {
                self.budget.discharge(1, charge);
                self.refuse_for(refusal_plan, refusal_cause(refusal));
                false
            }
        };
        (Offered::Handled, admitted)
    }
    /// The controller's tick, with the one-writer proof: retire spare ring headroom.
    pub fn retire_as<W: OneWriter>(&self, writer: W) {
        if self.armed == crate::fork::generation() {
            self.ring.retire(writer);
        }
    }

    /// Hands the metric tables to this queue: the keeper provisions them from then on.
    pub fn attach_metrics(&self, metrics: Arc<crate::metrics::owner::Metrics>) {
        if self.compact.metrics.set(Arc::clone(&metrics)).is_ok() {
            let weak = Arc::downgrade(&metrics);
            self.ring.set_keeper_work(Box::new(move || {
                if let Some(metrics) = weak.upgrade() {
                    if metrics.wants_keeper() {
                        metrics.provision();
                    }
                }
            }));
            self.ring.wake_keeper();
        }
    }

    /// The metric tables' tick, with the one-writer proof; `force` swaps now (at exit).
    pub fn tick_metrics_as<W: OneWriter>(&self, writer: W, force: bool) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        let Some(metrics) = self.compact.metrics.get() else {
            return false;
        };
        // Stopped: what was measured before the stop is swapped out once more, then nothing,
        // so carried series are not re-sent to a route that can never take them.
        if self.compact_off() && metrics.active_series_as(writer) == 0 {
            return false;
        }
        let tick = metrics.tick_as(
            writer,
            crate::metrics::table::unix_now(),
            monotonic_nanos(),
            force,
        );
        if tick.asked {
            self.ring.wake_keeper();
        }
        if tick.swapped {
            self.ring.notify_reader();
        }
        tick.swapped
    }

    /// A due batch, unclaimed, waiting up to `timeout`: for tests and the test surface, which
    /// read the ring without Rust delivery.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn take(self: &Arc<Self>, timeout: Duration) -> Option<NativeEventBatch> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let until = Instant::now().checked_add(timeout)?;
        loop {
            if let Some(detached) = self.detach() {
                return detached.and_then(|(batch, records)| self.finish_batch(batch, &records));
            }
            let (read, published, _) = self.ring.published();
            if self.closed.load(Ordering::Acquire) && read == published {
                return None;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let leases = self.leases.lock().ok()?;
            drop(
                self.wake
                    .wait_timeout(leases, remaining.min(TAKE_POLL))
                    .ok()?,
            );
        }
    }

    /// Rust delivery's take: the next due batch, already claimed, waiting until `until` at most.
    /// Sleeps without a timer while the ring is empty, and until the oldest record is due while
    /// it is not; the ring keeper wakes it when the ring becomes non-empty or a full batch is
    /// ready, and a flush or `close` wakes it too. Captures send no signal. `None` on timeout,
    /// once closed and drained, and after shutdown abandoned.
    ///
    /// `interrupts` is what `wakes` returned before the caller decided to wait: a wake since
    /// then returns `None` at once, so shutdown is never slept through.
    pub fn take_until(
        self: &Arc<Self>,
        until: Instant,
        interrupts: u64,
    ) -> Option<NativeEventBatch> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        if self.interrupts.load(Ordering::Acquire) != interrupts {
            return None;
        }
        loop {
            match self.detach() {
                Some(Some((batch, records))) => {
                    if let Some(batch) = self.finish_batch(batch, &records) {
                        if batch.claim() {
                            return Some(batch);
                        }
                    }
                    continue;
                }
                Some(None) => return None,
                None => {}
            }
            let (read, published, _) = self.ring.published();
            if self.closed.load(Ordering::Acquire) && read == published {
                return None;
            }
            let now = Instant::now();
            if now >= until {
                return None;
            }
            let mut leases = self.leases.lock().ok()?;
            let (read, published, _) = self.ring.published();
            let empty = read == published;
            // Looked at under `leases`, which `close` notifies under: a close between the check
            // above and this lock is never slept through.
            if self.closed.load(Ordering::Acquire) {
                if empty {
                    return None;
                }
                drop(leases);
                continue;
            }
            // A record published after `detach` found the ring empty: `next_due` still says
            // nothing is queued, so look again rather than sleep on the full-batch marks.
            if !empty && self.next_due.load(Ordering::Relaxed) == u64::MAX {
                drop(leases);
                continue;
            }
            let records_read = leases.records_read;
            let batch_records = u64::try_from(self.limits.batch_records).unwrap_or(u64::MAX);
            let batch_bytes = u64::try_from(self.limits.batch_bytes).unwrap_or(u64::MAX);
            let (wake_bytes, wake_records) = if empty {
                (read.saturating_add(1), records_read.saturating_add(1))
            } else {
                (
                    read.saturating_add(batch_bytes),
                    records_read.saturating_add(batch_records),
                )
            };
            #[cfg(test)]
            self.ring.probe(WakePoint::BeforeArm);
            let token = leases.arm(&self.ring, wake_bytes, wake_records);
            #[cfg(test)]
            self.ring.probe(WakePoint::Armed);
            // Looked at again after arming: a record published before the keeper could see the
            // arm is caught here instead of being left to the keeper's next run.
            let (_, published, records) = self.ring.published();
            // A metric set handed over meanwhile is work too: the swap's wake-up may have come
            // before this arm.
            if published >= wake_bytes
                || records >= wake_records
                || leases.flush_through > read
                || self.metric_work_waiting()
            {
                #[cfg(test)]
                self.ring.probe(WakePoint::RecheckedDue);
                leases.disarm(&self.ring, token);
                drop(leases);
                continue;
            }
            let mut wait = until.saturating_duration_since(now);
            if !empty {
                let due = self.next_due.load(Ordering::Relaxed);
                let to_due = Duration::from_nanos(due.saturating_sub(monotonic_nanos()));
                wait = wait.min(to_due.max(Duration::from_millis(1)));
            }
            if self.interrupts.load(Ordering::Acquire) != interrupts {
                leases.disarm(&self.ring, token);
                return None;
            }
            #[cfg(test)]
            self.ring.probe(WakePoint::Waiting);
            let (mut leases, _) = match self.wake.wait_timeout(leases, wait) {
                Ok(woke) => woke,
                Err(poisoned) => poisoned.into_inner(),
            };
            leases.disarm(&self.ring, token);
            drop(leases);
            if self.interrupts.load(Ordering::Acquire) != interrupts {
                return None;
            }
        }
    }

    /// At the shutdown deadline: first abandons as `abandon` does, so no batch is claimed from
    /// here on and what is queued, or detached and still being compressed, is dropped and counted
    /// `shutdown_abandoned` here; then ends the lease of every batch a Rust sender claimed and has
    /// not settled, releasing its budget. Returns those claimed batches' records and metric
    /// points; their senders, still blocked in an attempt, will find the lease gone and count
    /// nothing.
    pub fn abandon_claimed(&self) -> (usize, usize) {
        self.abandon();
        let Ok(mut reader) = self.leases.lock() else {
            return (0, 0);
        };
        let mut records = 0_usize;
        let mut points = 0_usize;
        let budget = &self.budget;
        reader.in_flight.retain(|_, lease| {
            if !lease.claimed {
                return true;
            }
            budget.discharge(lease.count, lease.charge);
            records = records.saturating_add(lease.count);
            points = points.saturating_add(lease.points);
            false
        });
        self.wake.notify_all();
        (records, points)
    }

    /// How many times `wake_readers` has run, for `take_until`.
    pub fn wakes(&self) -> u64 {
        self.interrupts.load(Ordering::Acquire)
    }

    /// Wakes every sender waiting in `take_until`, so it looks at the time and the ring again.
    pub fn wake_readers(&self) {
        self.interrupts.fetch_add(1, Ordering::AcqRel);
        if let Ok(leases) = self.leases.lock() {
            self.wake.notify_all();
            drop(leases);
        }
    }

    /// Closed, nothing left in the ring to take, and no metric work waiting or in flight.
    pub fn drained(&self) -> bool {
        let (read, published, _) = self.ring.published();
        self.closed.load(Ordering::Acquire)
            && read == published
            && self
                .leases
                .lock()
                .map_or(true, |leases| self.metrics_idle(&leases))
    }

    /// Detaches one batch's records when one is due: `None` when nothing is due, `Some(None)` on
    /// a fault. The records are copied and framed under `taker` alone; `leases` is held only to
    /// read the flush mark and to record the batch and move `read` in one step.
    fn detach(self: &Arc<Self>) -> Option<Option<(NativeEventBatch, Vec<u8>)>> {
        let Ok(mut taker) = self.taker.lock() else {
            return Some(None);
        };
        let detached = self.detach_locked(&mut taker);
        #[cfg(test)]
        if let Ok(hook) = self.before_unlock.lock() {
            if let Some(hook) = hook.as_ref() {
                hook();
            }
        }
        drop(taker);
        // `abandon` sets its flag and then tries `taker`; a reader lets `taker` go and then reads
        // the flag. With a full fence on both sides, one of them sees the other, so whichever
        // does runs the abandonment: it is never lost between a reader's last look and its
        // unlock. A batch detached meanwhile was abandoned with the rest; dropping it settles
        // nothing twice.
        fence(Ordering::SeqCst);
        if self.abandoning.load(Ordering::Relaxed) {
            if let Ok(mut taker) = self.taker.try_lock() {
                self.abandon_locked(&mut taker);
                drop(taker);
            }
            return Some(None);
        }
        detached
    }

    /// `detach`'s work, with `taker` held.
    fn detach_locked(
        self: &Arc<Self>,
        reader: &mut RingReader,
    ) -> Option<Option<(NativeEventBatch, Vec<u8>)>> {
        if self.abandoning.load(Ordering::Acquire) {
            self.abandon_locked(reader);
            return Some(None);
        }
        // A handed-over metric set goes first: one a minute, and the controller waits on its slot.
        if let Some(found) = self.detach_metrics(&self.compact) {
            return Some(found);
        }
        let (read, published, published_records) = reader.published();
        let Some(first) = reader.record(read, published) else {
            self.next_due.store(u64::MAX, Ordering::Relaxed);
            // Nothing queued: a plan retired since the last batch has no record left to name it.
            self.free_retired_plans(read);
            return None;
        };
        let (flush_through, records_read) = {
            let leases = self.leases.lock().ok()?;
            (leases.flush_through, leases.records_read)
        };
        let queued_records = published_records.saturating_sub(records_read);
        let now = monotonic_nanos();
        let delay = u64::try_from(self.limits.delay.as_nanos()).unwrap_or(u64::MAX);
        let due = self.closed.load(Ordering::Acquire)
            || first.position < flush_through
            || queued_records >= u64::try_from(self.limits.batch_records).unwrap_or(u64::MAX)
            || published.saturating_sub(read)
                >= u64::try_from(self.limits.batch_bytes).unwrap_or(u64::MAX)
            || now.saturating_sub(first.stamp) >= delay;
        if !due {
            self.next_due
                .store(first.stamp.saturating_add(delay), Ordering::Relaxed);
            // Nothing leaves yet, but a plan retired with nothing left queued before `read` is
            // free now.
            self.free_retired_plans(read);
            return None;
        }
        let first_position = first.position;
        let mut count = 0_usize;
        let mut charge = 0_usize;
        let mut position = read;
        // Framed under `taker`: the codec decides how many records a batch takes, and only those
        // leave the ring. Each entry: its end position, charge and body.
        let mut gathered: Vec<(u64, usize, &[u8])> = Vec::new();
        let withdrawn = self.withdrawn.load(Ordering::Acquire);
        while count < self.limits.batch_records {
            if count > 0 && first_position < withdrawn && position >= withdrawn {
                break;
            }
            let Some(record) = reader.record(position, published) else {
                break;
            };
            let record_charge = charge_of(record.body.len());
            if count > 0 && charge.saturating_add(record_charge) > self.limits.batch_bytes {
                break;
            }
            gathered.push((record.next, record_charge, record.body));
            count = count.saturating_add(1);
            charge = charge.saturating_add(record_charge);
            position = record.next;
        }
        let (taken, framed) = self.frame_compact(&gathered);
        // At least one record leaves the ring: a batch, or a record that can never be one.
        let taken = taken.clamp(1, gathered.len().max(1));
        let kept = gathered.get(..taken).unwrap_or_default();
        count = kept.len();
        charge = kept
            .iter()
            .fold(0_usize, |total, (_, c, _)| total.saturating_add(*c));
        position = kept.last().map_or(position, |(next, _, _)| *next);
        // The batch's body and the retired refusal counters it carries, dropped once ingest
        // acknowledges it.
        let Some((records, carried)) = framed else {
            // Unencodable: preparation rules this out, so it is a fault. The record leaves the
            // ring counted `encode_failed`, and the rest stay.
            let Ok(mut leases) = self.leases.lock() else {
                return Some(None);
            };
            reader.consume(position);
            leases.records_read = leases
                .records_read
                .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
            drop(leases);
            self.budget.discharge(count, charge);
            self.refuse("encode_failed", count);
            self.free_retired_plans(position);
            return Some(None);
        };
        let Ok(mut leases) = self.leases.lock() else {
            return Some(None);
        };
        // The bytes are copied out: hand the ring space back to producers. The budget charge stays
        // with the batch until it settles. Recorded and consumed in one step, so a flush waiter
        // never sees the records in neither place.
        reader.consume(position);
        leases.records_read = leases
            .records_read
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        leases.in_flight.insert(
            first_position,
            InFlight {
                points: 0,
                count,
                charge,
                claimed: false,
            },
        );
        drop(leases);
        self.free_retired_plans(position);
        // `abandon` ran while this reader copied: abandon for it, this batch included, so nothing
        // is delivered after shutdown gave up on it.
        if self.abandoning.load(Ordering::Acquire) {
            self.abandon_locked(reader);
            return Some(None);
        }
        Some(Some((
            NativeEventBatch {
                queue: self.clone(),
                first: first_position,
                count,
                #[cfg(any(test, feature = "adapter-test-surface"))]
                charge,
                points: 0,
                body: Vec::new(),
                carried,
            },
            records,
        )))
    }

    /// Compresses a detached batch, holding no lock. A batch that cannot be encoded settles at
    /// once and counts its records `encode_failed`.
    fn finish_batch(
        &self,
        mut batch: NativeEventBatch,
        records: &[u8],
    ) -> Option<NativeEventBatch> {
        match gzip(records) {
            Some(body) => {
                batch.body = body;
                Some(batch)
            }
            None => {
                if batch.settle(true) {
                    self.refuse("encode_failed", batch.count);
                    self.refuse_points("encode_failed", batch.points);
                }
                None
            }
        }
    }

    /// Whether a handed-over metric set waits for a sender. No lock a capture takes.
    fn metric_work_waiting(&self) -> bool {
        self.compact
            .metrics
            .get()
            .is_some_and(|metrics| metrics.has_collected())
    }

    /// Whether the metric tables have nothing waiting for the batcher: no handed-over set, no
    /// folded points and no metric batch in flight. A closed queue's senders keep going until
    /// it is, so the final interval swapped at exit is sent within the drain.
    fn metrics_idle(&self, leases: &Leases) -> bool {
        let compact = &self.compact;
        let Some(metrics) = compact.metrics.get() else {
            return true;
        };
        let pending = compact
            .metric_batching
            .try_lock()
            .is_ok_and(|state| !state.pending.is_empty());
        !metrics.has_collected()
            && !pending
            && leases
                .in_flight
                .last_key_value()
                .is_none_or(|(key, _)| *key < METRIC_LEASES)
    }

    /// One batch of metric points, under `taker`: a handed-over set is folded into the series
    /// memory first (and given back to become the next spare), then its points are encoded in
    /// as many batches as they need, one per call, each taking the stream's next sequence.
    /// `None` when there is nothing to send.
    fn detach_metrics(
        self: &Arc<Self>,
        compact: &Compact,
    ) -> Option<Option<(NativeEventBatch, Vec<u8>)>> {
        let metrics = compact.metrics.get()?;
        let mut state = compact.metric_batching.lock().ok()?;
        if state.pending.is_empty() {
            let set = metrics.take_collected()?;
            let points = state.folder.fold(&set);
            // Each instrument's outcomes, from its table and from the fold, by its definition.
            for (_, table) in set.tables() {
                let id = table.instrument.encoding_id;
                let counts = table.counts;
                self.count_metric(
                    compact,
                    id,
                    "invalid_measurement",
                    counts.invalid_measurement,
                );
                self.count_metric(compact, id, "series_limit", counts.series_limit);
                self.count_metric(
                    compact,
                    id,
                    "series_unprovisioned",
                    counts.series_unprovisioned,
                );
                self.count_metric(compact, id, "integer_overflow", counts.integer_overflow);
            }
            for (instrument, counts) in state.folder.take_counts() {
                let id = instrument.encoding_id;
                self.count_metric(compact, id, "series_limit", counts.series_limit);
                self.count_metric(
                    compact,
                    id,
                    "series_unprovisioned",
                    counts.series_unprovisioned,
                );
                self.count_metric(compact, id, "integer_overflow", counts.integer_overflow);
                self.count_metric(compact, id, "series_evicted", counts.series_evicted);
            }
            Self::release_left_metric_counters(compact, set.sequence);
            metrics.give_back(*set);
            state.pending.extend(points);
            if state.pending.is_empty() {
                return None;
            }
        }
        let Some(seed) = compact.seed() else {
            let dropped = state.pending.len();
            state.pending.clear();
            // As for event batches: no seed stops compact for good.
            self.stop_compact(OffReason::NoSeed);
            self.refuse_points("encode_failed", dropped);
            return Some(None);
        };
        let sequence = compact.sequence.load(Ordering::Relaxed);
        let base = state.pending.front().map_or(0, |point| point.time_ns);
        let encoder = compact
            .resource
            .encoder(compact.stream, sequence, seed, base)?;
        let reasons = self.reason_totals();
        // The per-definition counters ride metric batches too, so a process that only records
        // metrics reports them; live and retired read together under the plan table's lock.
        let (mut live, retired): (Vec<CounterSnapshot>, Vec<CounterSnapshot>) =
            match compact.plans.lock() {
                Ok(table) => (
                    table
                        .counters
                        .iter()
                        .map(|(id, live)| (*id, live.counters.epoch, live.counters.snapshot()))
                        .filter(|(_, _, counts)| counts.iter().any(|count| *count > 0))
                        .collect(),
                    table
                        .retired
                        .iter()
                        .map(|kept| (kept.encoding_id, kept.epoch, kept.counts))
                        .collect(),
                ),
                Err(_) => (Vec::new(), Vec::new()),
            };
        live.sort_unstable_by_key(|(id, _, _)| *id);
        let (counters, carried) = Self::trailer_counters(compact, &live, &retired, &reasons);
        let trailer = struct_observation_codec::format2::Trailer {
            liveness: self.liveness(compact),
            refusals: struct_observation_codec::format2::Refusals {
                reasons: &reasons,
                counters: &counters,
            },
        };
        let encoded = crate::metrics::encode::encode(encoder, &mut state.pending, &trailer);
        if encoded.dropped > 0 {
            self.refuse_points("encode_failed", encoded.dropped);
        }
        let body = encoded.body?;
        compact
            .sequence
            .store(sequence.saturating_add(1), Ordering::Relaxed);
        compact.batches.fetch_add(1, Ordering::Relaxed);
        let lease = METRIC_LEASES.saturating_add(state.next_lease);
        state.next_lease = state.next_lease.wrapping_add(1);
        drop(state);
        let Ok(mut leases) = self.leases.lock() else {
            return Some(None);
        };
        leases.in_flight.insert(
            lease,
            InFlight {
                points: encoded.taken,
                count: 0,
                charge: 0,
                claimed: false,
            },
        );
        drop(leases);
        Some(Some((
            NativeEventBatch {
                queue: self.clone(),
                first: lease,
                count: 0,
                #[cfg(any(test, feature = "adapter-test-surface"))]
                charge: 0,
                points: encoded.taken,
                body: Vec::new(),
                carried,
            },
            body,
        )))
    }

    /// Every refusal reason's total for the stream (this queue) since it started, as a batch's
    /// trailer carries them; the process's own refusals made before any queue sees a record are
    /// in it too ([`HostReasons`]; CPython: captures whose policy read could not be proved, and
    /// those refused after a fork).
    fn reason_totals(&self) -> Vec<(&'static str, u64)> {
        let read =
            |count: &AtomicUsize| u64::try_from(count.load(Ordering::Relaxed)).unwrap_or(u64::MAX);
        let mut reasons: Vec<(&str, u64)> = CAUSES
            .iter()
            .zip(&self.losses)
            .map(|(cause, count)| (*cause, read(count)))
            .collect();
        // Metric points lost the same ways, counted apart from events.
        for (cause, count) in ["encode_failed", "shutdown_abandoned"]
            .iter()
            .zip(&self.metric_losses)
        {
            if let Some(total) = reasons.iter_mut().find(|(reason, _)| reason == cause) {
                total.1 = total.1.saturating_add(read(count));
            }
        }
        (self.host_reasons)(&mut reasons);
        if let Some(metrics) = self.compact.metrics.get() {
            let (skipped, unprovisioned) = metrics.process_counts();
            reasons.push(("metric_collection_skipped", skipped));
            reasons.push(("metric_table_unprovisioned", unprovisioned));
        }
        reasons
    }

    /// The controller's tick and metric swap ages, read now on the monotonic clock.
    fn liveness(&self, compact: &Compact) -> struct_observation_codec::format2::Liveness {
        let tick = compact.last_tick.load(Ordering::Relaxed);
        struct_observation_codec::format2::Liveness {
            tick_age_ns: (tick != 0).then(|| monotonic_nanos().saturating_sub(tick)),
            swap_age_ns: compact
                .metrics
                .get()
                .and_then(|metrics| metrics.last_swap())
                .map(|swap| monotonic_nanos().saturating_sub(swap)),
        }
    }

    /// Builds a compact batch from the gathered records, under `taker`: how many it took (from
    /// the front, at least one) and its bytes, or `None` for a first record that can never be
    /// encoded. Draws the batch's seed; the sequence moves only when a batch is made.
    fn frame_compact(&self, gathered: &[(u64, usize, &[u8])]) -> (usize, Option<Framed>) {
        let compact = &self.compact;
        let Some(seed) = compact.seed() else {
            // No randomness, no event IDs that can't collide: stop compact. What is queued
            // leaves as unencodable, one record a batch, so shutdown is never stuck behind it.
            self.stop_compact(OffReason::NoSeed);
            return (1, None);
        };
        // The plans are resolved under the table's lock and held by reference counts while the
        // batch is encoded, so registration never waits behind an encode. Each record's plans
        // start at its index into `plans`: one for an event, one per contribution for a span.
        let mut plans: Vec<Arc<CompactPlan>> = Vec::with_capacity(gathered.len());
        let mut records: Vec<(Gathered<'_>, usize)> = Vec::with_capacity(gathered.len());
        // The trailer's per-definition counters, live and retired, read together under the
        // table's lock so no counter epoch is read as both.
        let mut live: Vec<CounterSnapshot>;
        let retired: Vec<CounterSnapshot>;
        {
            let Ok(table) = compact.plans.lock() else {
                return (1, None);
            };
            live = table
                .counters
                .iter()
                .map(|(id, live)| (*id, live.counters.epoch, live.counters.snapshot()))
                .filter(|(_, _, counts)| counts.iter().any(|count| *count > 0))
                .collect();
            retired = table
                .retired
                .iter()
                .map(|kept| (kept.encoding_id, kept.epoch, kept.counts))
                .collect();
            let resolve = |slot: u32| {
                usize::try_from(slot)
                    .ok()
                    .and_then(|slot| table.slots.get(slot))
                    .and_then(Option::as_ref)
                    .map(Arc::clone)
            };
            // A record that does not parse, or names a plan that is gone, ends the run: as the
            // next batch's first record it leaves the ring as unencodable.
            for (_, _, body) in gathered {
                let start = plans.len();
                if SpanView::is_span(body) {
                    let Some(view) = SpanView::parse(body) else {
                        break;
                    };
                    plans.extend(
                        view.contributions
                            .iter()
                            .map_while(|contribution| resolve(contribution.plan)),
                    );
                    if plans.len().saturating_sub(start) != view.contributions.len() {
                        plans.truncate(start);
                        break;
                    }
                    records.push((Gathered::Span(view), start));
                } else {
                    let Some(view) = RecordView::parse(body) else {
                        break;
                    };
                    let Some(plan) = resolve(view.slot) else {
                        break;
                    };
                    plans.push(plan);
                    records.push((Gathered::Event(view), start));
                }
            }
        }
        let views: Vec<BatchRecord<'_, '_>> = records
            .into_iter()
            .map_while(|(record, start)| {
                let named = plans.get(start..)?;
                Some(match record {
                    Gathered::Event(view) => {
                        BatchRecord::Event(named.first().map(Arc::as_ref)?, view)
                    }
                    Gathered::Span(view) => {
                        let named = named.get(..view.contributions.len())?;
                        BatchRecord::Span(view, named)
                    }
                })
            })
            .collect();
        if views.is_empty() {
            return (1, None);
        }
        let sequence = compact.sequence.load(Ordering::Relaxed);
        // What the batch says about the process, read now: every refusal reason's total for the
        // stream (this queue) since it started, and the controller's tick and metric swap ages.
        // The process's own refusals made before any queue sees a record are in it too: captures
        // whose policy read could not be proved, and those refused after a fork.
        let reasons = self.reason_totals();
        // In encoding-ID order, so the rotation through them is the same from batch to batch.
        live.sort_unstable_by_key(|(id, _, _)| *id);
        let (counters, carried) = Self::trailer_counters(compact, &live, &retired, &reasons);
        let trailer = struct_observation_codec::format2::Trailer {
            liveness: self.liveness(compact),
            refusals: struct_observation_codec::format2::Refusals {
                reasons: &reasons,
                counters: &counters,
            },
        };
        match encode_batch(
            &compact.resource,
            compact.stream,
            sequence,
            seed,
            &views,
            &trailer,
        ) {
            Encoded::Batch {
                body,
                taken,
                counted,
            } => {
                compact
                    .sequence
                    .store(sequence.saturating_add(1), Ordering::Relaxed);
                compact.batches.fetch_add(1, Ordering::Relaxed);
                // Sent without its counters: it acknowledges none of them.
                let carried = if counted { carried } else { Vec::new() };
                (taken, Some((body, carried)))
            }
            Encoded::Unencodable => (1, None),
        }
    }

    /// Frees retired plans whose records have all left the ring, if the plan table is free now:
    /// for registration, which runs off a caller's thread and calls this only when a plan would
    /// not otherwise fit. `wait: false` skips a batcher holding the table, which frees them
    /// itself after its consume or on its next look. Safe beside a batcher: it
    /// resolves plans before it consumes, so `read` has not yet passed the records it resolved.
    pub fn collect_retired_plans(&self, wait: bool) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let compact = &self.compact;
        let (read, _, _) = self.ring.published();
        // `wait` only off the GIL: the batcher holds the table for a lookup, not an encode.
        let table = if wait {
            compact.plans.lock().ok()
        } else {
            compact.plans.try_lock().ok()
        };
        if let Some(table) = table {
            self.free_retired_in(table, read);
        }
    }

    /// Frees the slot of every retired plan whose records have all left the ring (`read` is at
    /// or past where its binding was dropped). Under `taker`, after a consume.
    fn free_retired_plans(&self, read: u64) {
        let compact = &self.compact;
        if compact.retiring.load(Ordering::Acquire) == 0 {
            return;
        }
        let Ok(table) = compact.plans.lock() else {
            return;
        };
        self.free_retired_in(table, read);
    }

    fn free_retired_in(&self, mut table: std::sync::MutexGuard<'_, PlanTable>, read: u64) {
        let compact = &self.compact;
        if compact.retiring.load(Ordering::Acquire) == 0 {
            return;
        }
        let PlanTable {
            slots,
            free,
            counters,
            retired,
            ..
        } = &mut *table;
        let due: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.as_ref().is_some_and(|plan| plan.retired_by(read)))
            .map(|(index, _)| index)
            .collect();
        if due.is_empty() {
            return;
        }
        // Read after the retirements above: a health record offered under a slot before its
        // binding let it go is seen here, and the slot stays until that record is framed.
        let pinned = self.health_pinned_slots();
        let mut retired_plans: Vec<Arc<CompactPlan>> = Vec::new();
        let mut freed = 0_usize;
        for index in due {
            let Ok(slot) = u32::try_from(index) else {
                continue;
            };
            if pinned.contains(&slot) {
                continue;
            }
            if let Some(plan) = slots.get_mut(index).and_then(Option::take) {
                retired_plans.push(plan);
            }
            free.push(slot);
            freed = freed.saturating_add(1);
        }
        for plan in &retired_plans {
            Self::release_counters(counters, retired, plan.encoding_id());
        }
        if freed > 0 {
            let _ = compact
                .retiring
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    Some(n.saturating_sub(freed))
                });
        }
    }

    /// A freed plan gives up its definition's counters: when it was the last plan of the
    /// definition, they move to the retired list if they ever counted a refusal.
    fn release_counters(
        counters: &mut std::collections::HashMap<[u8; 32], LiveCounters>,
        retired: &mut std::collections::VecDeque<RetiredCounters>,
        id: [u8; 32],
    ) {
        let Some(live) = counters.get_mut(&id) else {
            return;
        };
        live.plans = live.plans.saturating_sub(1);
        if live.plans > 0 {
            return;
        }
        let Some(live) = counters.remove(&id) else {
            return;
        };
        let counts = live.counters.snapshot();
        if counts.iter().all(|count| *count == 0) {
            return;
        }
        if retired.len() >= MAX_RETIRED_COUNTERS {
            retired.pop_front();
        }
        retired.push_back(RetiredCounters {
            encoding_id: id,
            epoch: live.counters.epoch,
            counts,
        });
    }

    /// The per-definition counters a batch's trailer carries, and the epochs of the retired
    /// ones among them. Every live and kept retired definition's nonzero counters when they fit
    /// the trailer's room; when not, the retired go first (whole definitions, oldest first, as
    /// many as fit), and the live fill what is left, carried in turn from where the last batch
    /// stopped. Called by the batcher only.
    fn trailer_counters(
        compact: &Compact,
        live: &[CounterSnapshot],
        retired: &[CounterSnapshot],
        reasons: &[(&str, u64)],
    ) -> (
        Vec<struct_observation_codec::format2::RefusalCounter>,
        Vec<u64>,
    ) {
        use struct_observation_codec::format2::{
            refusals_len, RefusalCounter, Refusals, MAX_REFUSAL_BYTES,
        };
        let counters_of = |(encoding_id, epoch, counts): &CounterSnapshot| {
            counts
                .iter()
                .enumerate()
                .filter(|(_, count)| **count > 0)
                .map(|(reason, count)| RefusalCounter {
                    encoding_id: *encoding_id,
                    epoch: *epoch,
                    reason,
                    count: *count,
                })
                .collect::<Vec<_>>()
        };
        let fits = |counters: &[RefusalCounter]| {
            refusals_len(&Refusals { reasons, counters })
                .is_ok_and(|bytes| bytes <= MAX_REFUSAL_BYTES)
        };
        // The longest prefix of `items` that fits after `carried`, found by halving: each
        // counter adds a bounded few bytes, so whether a prefix fits only falls as it grows.
        let longest = |carried: &[RefusalCounter], items: &[Vec<RefusalCounter>]| {
            let (mut low, mut high) = (0_usize, items.len());
            while low < high {
                let middle = low.saturating_add(high).saturating_add(1) / 2;
                let mut trial = carried.to_vec();
                trial.extend(
                    items
                        .get(..middle)
                        .unwrap_or_default()
                        .iter()
                        .flatten()
                        .cloned(),
                );
                if fits(&trial) {
                    low = middle;
                } else {
                    high = middle.saturating_sub(1);
                }
            }
            low
        };
        let retired_sets: Vec<Vec<RefusalCounter>> = retired.iter().map(counters_of).collect();
        let live_sets: Vec<Vec<RefusalCounter>> = live.iter().map(counters_of).collect();
        let mut all: Vec<RefusalCounter> = retired_sets.iter().flatten().cloned().collect();
        all.extend(live_sets.iter().flatten().cloned());
        if fits(&all) {
            return (all, retired.iter().map(|(_, epoch, _)| *epoch).collect());
        }
        let kept = longest(&[], &retired_sets);
        let mut carried: Vec<RefusalCounter> = retired_sets
            .get(..kept)
            .unwrap_or_default()
            .iter()
            .flatten()
            .cloned()
            .collect();
        let epochs: Vec<u64> = retired
            .get(..kept)
            .unwrap_or_default()
            .iter()
            .map(|(_, epoch, _)| *epoch)
            .collect();
        if live_sets.is_empty() {
            return (carried, epochs);
        }
        let start = compact
            .rotation
            .load(Ordering::Relaxed)
            .checked_rem(live_sets.len())
            .unwrap_or(0);
        let mut rotated = live_sets.get(start..).unwrap_or_default().to_vec();
        rotated.extend_from_slice(live_sets.get(..start).unwrap_or_default());
        let run = longest(&carried, &rotated);
        carried.extend(
            rotated
                .get(..run)
                .unwrap_or_default()
                .iter()
                .flatten()
                .cloned(),
        );
        compact
            .rotation
            .store(start.saturating_add(run.max(1)), Ordering::Relaxed);
        (carried, epochs)
    }

    /// Ingest acknowledged a batch that carried these retired counters' final values: they are
    /// dropped.
    fn counters_acknowledged(&self, epochs: &[u64]) {
        if epochs.is_empty() {
            return;
        }
        if let Ok(mut table) = self.compact.plans.lock() {
            table.retired.retain(|kept| !epochs.contains(&kept.epoch));
        }
    }

    #[cfg(test)]
    pub fn flush(&self, timeout: Duration) -> bool {
        let Some(target) = self.mark() else {
            return false;
        };
        self.wait(target, timeout)
    }

    /// A token for `wait`: the ring's position now and, with the health lane on, the health
    /// records offered so far.
    pub fn mark(&self) -> Option<usize> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let mut leases = self.leases.lock().ok()?;
        let (read, published, _) = self.ring.published();
        leases.flush_through = leases.flush_through.max(published);
        // Everything before this has settled: what `wait` looks at.
        let ring_settled = leases
            .in_flight
            .first_key_value()
            .map_or(read, |(first, _)| read.min(*first));
        // A ring position before which everything can settle at once: where a batch in flight
        // starts, or what is not read yet. Batches read later start at `read` or after it.
        let ring_next = |position: u64| {
            if position > read {
                return position;
            }
            leases
                .in_flight
                .range(position..)
                .next()
                .map_or(read, |(first, _)| (*first).min(read))
        };
        // Under `leases`, so concurrent marks take their two snapshots in one order.
        let token = self.mark_health(published, ring_settled, ring_next);
        self.wake.notify_all();
        drop(leases);
        usize::try_from(token).ok()
    }

    pub fn wait(&self, target: usize, timeout: Duration) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        let Ok(target) = u64::try_from(target) else {
            return false;
        };
        let (target, health) = self.mark_targets(target);
        let Some(until) = Instant::now().checked_add(timeout) else {
            return false;
        };
        let Ok(mut leases) = self.leases.lock() else {
            return false;
        };
        loop {
            let (read, _, _) = self.ring.published();
            if read >= target
                && leases
                    .in_flight
                    .first_key_value()
                    .is_none_or(|(position, _)| *position >= target)
                && self.health_flushed(health)
            {
                return true;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let Ok((next, _)) = self.wake.wait_timeout(leases, remaining.min(TAKE_POLL)) else {
                return false;
            };
            leases = next;
        }
    }

    /// The host withdrew what it has captured so far (a stop, replacement or withdrawal of its
    /// configuration, or a lapsed lease): no event record written before now is sent. Queued
    /// records still leave the ring in batches that settle `retired`, and a batch a sender holds
    /// settles `retired` before its next attempt. A request whose first write started is not
    /// recalled.
    pub fn withdraw(&self) {
        self.withdrawn
            .fetch_max(self.ring.written(), Ordering::AcqRel);
    }

    /// Event batches may be sent for `within` from now and no longer: the host's lease on its
    /// configuration. Each `permit` replaces the last. Measured on a clock that keeps counting
    /// through system suspend, as the host's lease does; where none exists, nothing is permitted.
    pub fn permit(&self, within: Duration) {
        let until = boot_now().map_or(0, |now| permit_deadline(now, within));
        self.permit_until.store(until, Ordering::Release);
    }

    /// `permit` with an absolute end on the suspend-aware clock, read by the host itself, so a
    /// pause between the host's reading and this call cannot lengthen the grant. 0 permits
    /// nothing; no end is later than `within` from now.
    pub fn permit_until(&self, until: u64, within: Duration) {
        let cap = boot_now().map_or(0, |now| permit_deadline(now, within));
        self.permit_until.store(until.min(cap), Ordering::Release);
    }

    /// Whether an event batch whose first record is at `first` may be sent now; `writing`, just
    /// before its first write, when the host's fence is asked too.
    fn sendable(&self, first: u64, writing: bool) -> bool {
        self.permitted(first)
            && (!writing
                || (self.fenced(crate::delivery::http::host_wait(FENCE_WAIT, false))
                    && self.permitted(first)))
    }

    fn permitted(&self, first: u64) -> bool {
        if first < self.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let until = self.permit_until.load(Ordering::Acquire);
        until == u64::MAX || boot_now().is_some_and(|now| now < until)
    }

    /// Turns the host's fence on or off. While on, every event batch's first write waits for the
    /// host's answer (`fence_wait`, `fence_answer`); off, no batch waits, and a waiting one goes
    /// ahead.
    pub fn fence_on(&self, on: bool) {
        let Ok(mut state) = self.fence.state.lock() else {
            return;
        };
        state.on = on;
        drop(state);
        self.fence.answered.notify_all();
    }

    /// A sender's question to the host, waiting up to `wait` for the answer. True when the fence
    /// is off or the host allowed every question up to this one.
    fn fenced(&self, wait: Duration) -> bool {
        let fence = &self.fence;
        let Ok(mut state) = fence.state.lock() else {
            return false;
        };
        if !state.on {
            return true;
        }
        if state.closed {
            return false;
        }
        state.asked = state.asked.saturating_add(1);
        let asked = state.asked;
        fence.asked.notify_all();
        let Some(until) = Instant::now().checked_add(wait) else {
            return false;
        };
        loop {
            if !state.on {
                return true;
            }
            if state.refused >= asked || state.closed {
                return false;
            }
            if state.answered >= asked {
                return true;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                crate::delivery::http::host_wait_lapsed(FENCE_WAIT, false);
                return false;
            }
            let Ok((next, _)) = fence.answered.wait_timeout(state, remaining) else {
                return false;
            };
            state = next;
        }
    }

    /// The host's side: waits up to `wait` for a sender's question. `Some(n)` when questions up to
    /// `n` wait for an answer; `None` on timeout, or once shutdown abandoned what was left
    /// (`abandon`). A `close` keeps the fence: the drain that follows is still checked.
    pub fn fence_wait(&self, wait: Duration) -> Option<u64> {
        let fence = &self.fence;
        let mut state = fence.state.lock().ok()?;
        let until = Instant::now().checked_add(wait)?;
        loop {
            if state.closed {
                return None;
            }
            if state.asked > state.answered {
                return Some(state.asked);
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, _) = fence.asked.wait_timeout(state, remaining).ok()?;
            state = next;
        }
    }

    /// The host's answer to every question up to `through`, checked after `fence_wait` returned
    /// it: allowed, or refused (the host withdraws what it recorded before refusing).
    pub fn fence_answer(&self, through: u64, allowed: bool) {
        let Ok(mut state) = self.fence.state.lock() else {
            return;
        };
        let through = through.min(state.asked);
        state.answered = state.answered.max(through);
        if !allowed {
            state.refused = state.refused.max(through);
        }
        drop(state);
        self.fence.answered.notify_all();
    }

    pub fn close(&self) {
        if self.armed == crate::fork::generation() {
            self.closed.store(true, Ordering::Release);
            self.ring.stop();
            self.close_health();
            // Under `leases`, which a waiting reader checks `closed` under: none sleeps past it.
            let leases = self.leases.lock();
            self.wake.notify_all();
            drop(leases);
        }
    }

    /// Drops what is queued and every batch no sender has claimed. Called with the interpreter
    /// lock held, so no capture is between its room check and its publish. Never waits: a reader
    /// copying records out holds `taker`, and abandons in its place when it finishes the copy.
    pub fn abandon(&self) {
        if self.armed != crate::fork::generation() {
            return;
        }
        // The drain is over: the host's fence thread stops waiting.
        if let Ok(mut fence) = self.fence.state.lock() {
            fence.closed = true;
        }
        self.fence.asked.notify_all();
        self.fence.answered.notify_all();
        self.abandoning.store(true, Ordering::Release);
        self.abandon_health();
        // Pairs with the fence a reader runs after letting `taker` go (see `detach`).
        fence(Ordering::SeqCst);
        let Ok(mut taker) = self.taker.try_lock() else {
            return;
        };
        self.abandon_locked(&mut taker);
        drop(taker);
    }

    /// `abandon`'s work, by whoever holds `taker`.
    fn abandon_locked(&self, ring_reader: &mut RingReader) {
        if let Ok(mut reader) = self.leases.lock() {
            let (read, published, _) = ring_reader.published();
            let mut position = read;
            let mut queued = 0_usize;
            let mut queued_charge = 0_usize;
            while let Some(record) = ring_reader.record(position, published) {
                queued = queued.saturating_add(1);
                queued_charge = queued_charge.saturating_add(charge_of(record.body.len()));
                position = record.next;
            }
            ring_reader.consume(position);
            reader.records_read = reader
                .records_read
                .saturating_add(u64::try_from(queued).unwrap_or(u64::MAX));
            self.budget.discharge(queued, queued_charge);
            // Nothing names a retired plan any more: its share goes back now.
            self.free_retired_plans(position);
            let mut abandoned = queued;
            let mut points = 0usize;
            let budget = &self.budget;
            reader.in_flight.retain(|_, lease| {
                if lease.claimed {
                    return true;
                }
                // Claimed leases belong to their sender until shutdown's deadline
                // (`abandon_claimed`). Unclaimed leases include compression and the window before
                // a sender claims.
                budget.discharge(lease.count, lease.charge);
                abandoned = abandoned.saturating_add(lease.count);
                points = points.saturating_add(lease.points);
                false
            });
            // Metric points the batcher had not sent, and a handed-over set it had not taken.
            if let Ok(mut state) = self.compact.metric_batching.lock() {
                points = points.saturating_add(state.pending.len());
                state.pending.clear();
            }
            if let Some(metrics) = self.compact.metrics.get() {
                if let Some(set) = metrics.take_collected() {
                    points = points.saturating_add(set.series_count());
                    metrics.give_back(*set);
                }
            }
            self.refuse("shutdown_abandoned", abandoned);
            self.refuse_points("shutdown_abandoned", points);
            self.wake.notify_all();
        }
    }

    pub fn stats(&self) -> BTreeMap<String, usize> {
        let mut result = BTreeMap::new();
        if self.armed != crate::fork::generation() {
            result.insert("inherited".into(), 1);
            return result;
        }
        for (cause, value) in CAUSES.iter().zip(&self.losses) {
            result.insert((*cause).into(), value.load(Ordering::Relaxed));
        }
        for (name, value) in ["metric_encode_failed", "metric_shutdown_abandoned"]
            .iter()
            .zip(&self.metric_losses)
        {
            result.insert((*name).into(), value.load(Ordering::Relaxed));
        }
        result.insert(
            "abandoned_leases".into(),
            self.abandoned_leases.load(Ordering::Relaxed),
        );
        result.insert("faults".into(), self.faults.load(Ordering::Relaxed));
        result.insert(
            "closed".into(),
            usize::from(self.closed.load(Ordering::Acquire)),
        );
        result.insert("admitted".into(), self.admitted.load(Ordering::Relaxed));
        result.insert(
            "batches".into(),
            self.compact.batches.load(Ordering::Relaxed),
        );
        result.insert("disabled".into(), usize::from(self.compact_off()));
        for (key, value) in self.ring.stats() {
            result.insert(key.into(), value);
        }
        if let Ok(reader) = self.leases.lock() {
            let (_, _, published_records) = self.ring.published();
            let queued = usize::try_from(published_records.saturating_sub(reader.records_read))
                .unwrap_or(usize::MAX);
            let (flying, flying_bytes) =
                reader
                    .in_flight
                    .values()
                    .fold((0_usize, 0_usize), |(n, b), lease| {
                        (
                            n.saturating_add(lease.count),
                            b.saturating_add(lease.charge),
                        )
                    });
            // Read under `leases`, with the leases themselves: a reader that consumes records and
            // records their lease in between can't have its bytes counted twice.
            let (read, published, _) = self.ring.published();
            let queued_bytes =
                usize::try_from(published.saturating_sub(read)).unwrap_or(usize::MAX);
            result.insert("outstanding_records".into(), queued.saturating_add(flying));
            result.insert(
                "outstanding_bytes".into(),
                queued_bytes.saturating_add(flying_bytes),
            );
            result.insert("queued_records".into(), queued);
            result.insert("in_flight_batches".into(), reader.in_flight.len());
        } else {
            result.insert("faults".into(), 1);
        }
        self.health_stats(&mut result);
        result
    }
}

impl Drop for EventQueue {
    fn drop(&mut self) {
        if self.armed == crate::fork::generation() {
            self.ring.stop();
            // Unread records still hold budget that a surviving `EventExportBudget` shares.
            self.abandon();
        }
    }
}

/// One compact batch, leased from the ring until it settles. CPython's test surface wraps it in a
/// Python class, where native tests read batches through `ObservationEvents.take`.
pub struct NativeEventBatch {
    queue: Arc<EventQueue>,
    first: u64,
    count: usize,
    /// What it charges the budget: read only by tests and the test surface (its lease releases
    /// the charge in production).
    #[cfg(any(test, feature = "adapter-test-surface"))]
    charge: usize,
    /// Metric points a metric batch carries; its lease charges nothing to the event budget.
    points: usize,
    body: Vec<u8>,
    /// The epochs of the retired refusal counters its trailer carries.
    carried: Vec<u64>,
}

impl NativeEventBatch {
    /// The batch's bytes: a gzip-compressed format 2 batch.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// The event and span records it carries.
    pub fn count(&self) -> usize {
        self.count
    }

    /// What it charges the budget: for tests and the test surface.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn charge(&self) -> usize {
        self.charge
    }

    /// The ring sequence of its first record.
    pub fn first_seq(&self) -> u64 {
        self.first
    }
}

impl NativeEventBatch {
    /// Claims the lease for its sender: shutdown's `abandon` then leaves it to that sender until
    /// the deadline. False after shutdown abandoned, or once claimed.
    pub fn claim(&self) -> bool {
        guard::contain(|| {
            if self.queue.armed != crate::fork::generation() {
                return false;
            }
            let Ok(mut reader) = self.queue.leases.lock() else {
                return false;
            };
            let Some(lease) = reader.in_flight.get_mut(&self.first) else {
                return false;
            };
            if lease.claimed || self.queue.abandoning.load(Ordering::Acquire) {
                return false;
            }
            lease.claimed = true;
            true
        })
        .unwrap_or(false)
    }

    /// Settles the lease as delivered: what Rust delivery's `settle` does, for tests and the test
    /// surface.
    #[cfg(any(test, feature = "adapter-test-surface"))]
    pub fn finish(&self) {
        let _ = guard::contain(|| self.settle(true));
    }

    fn settle(&self, accounted: bool) -> bool {
        if self.queue.armed != crate::fork::generation() {
            return false;
        }
        let reader = if std::thread::panicking() {
            self.queue.leases.try_lock().ok()
        } else {
            self.queue.leases.lock().ok()
        };
        if let Some(mut reader) = reader {
            self.settle_locked(&mut reader, accounted)
        } else {
            self.queue.faults.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    fn settle_locked(&self, reader: &mut Leases, accounted: bool) -> bool {
        let Some(lease) = reader.in_flight.remove(&self.first) else {
            return false;
        };
        if !accounted {
            self.queue
                .abandoned_leases
                .fetch_add(lease.count, Ordering::Relaxed);
        }
        // Release the shared allowance before waking flush waiters.
        self.queue.budget.discharge(lease.count, lease.charge);
        self.queue.wake.notify_all();
        true
    }
}

impl crate::delivery::Batch for NativeEventBatch {
    fn body(&self) -> &[u8] {
        &self.body
    }
    fn records(&self) -> usize {
        self.count
    }
    fn points(&self) -> usize {
        self.points
    }
    fn send_gate(&self) -> Option<crate::delivery::SendGate> {
        // A metric batch's `first` is its lease, not a ring position; the host's withdrawal and
        // lease cover event records only.
        if self.points > 0 {
            return None;
        }
        let (queue, first) = (Arc::clone(&self.queue), self.first);
        Some(Arc::new(move |writing| {
            guard::contain(|| queue.sendable(first, writing)).unwrap_or(false)
        }))
    }
    fn accepted(&self) {
        // Ingest has the counters' final values: they need not be carried again.
        let _ = guard::contain(|| self.queue.counters_acknowledged(&self.carried));
    }
    fn settle(self: Box<Self>) -> bool {
        // Settled here; the drop that follows finds the lease gone and settles nothing.
        guard::contain(|| NativeEventBatch::settle(&self, true)).unwrap_or(false)
    }
}

/// The event queue as the keeper of the metric instruments' per-definition counters.
impl crate::metrics::binding::MetricCounters for EventQueue {
    fn hold_metric_counters(&self, id: [u8; 32]) {
        EventQueue::hold_metric_counters(self, id);
    }

    fn release_metric_counters(&self, id: [u8; 32], last: u64) {
        EventQueue::release_metric_counters(self, id, last);
    }
}

/// The ring's batcher as Rust delivery's source.
pub struct RingSource(pub Arc<EventQueue>);

impl crate::delivery::Source for RingSource {
    fn take(&self, until: Instant, seen: u64) -> Option<Box<dyn crate::delivery::Batch>> {
        self.0
            .take_until(until, seen)
            .map(|batch| Box::new(batch) as Box<dyn crate::delivery::Batch>)
    }
    fn wakes(&self) -> u64 {
        self.0.wakes()
    }
    fn drained(&self) -> bool {
        self.0.drained()
    }
    fn wake(&self) {
        self.0.wake_readers();
    }
    fn abandon_in_hand(&self) -> (usize, usize) {
        self.0.abandon_claimed()
    }
    fn route_missing(&self) {
        self.0.stop_compact(OffReason::RouteMissing);
    }
}

impl Drop for NativeEventBatch {
    fn drop(&mut self) {
        let _ = guard::contain(|| self.settle(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_budget::Budget;
    use crate::event_compact::tests::{
        big_record, plan, record, record_at, resource, wide_record, ENCODING,
    };
    use crate::event_compact::CompactRecord;
    use crate::testing::Held as _;
    use flate2::read::GzDecoder;
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use prost::Message;
    use std::io::Read;
    use std::time::{SystemTime, UNIX_EPOCH};
    use struct_observation_codec::EncodingDefinition;

    fn now_nanos() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
            .unwrap_or(0)
    }

    /// A compact queue with its own budget, and one registered plan's slot to offer records
    /// under. The slot holds the queue too: drop it before expecting the queue to go.
    fn queue_with(records: usize, bytes: usize, limits: Limits) -> (Arc<EventQueue>, PlanSlot) {
        let budget = Arc::new(Budget::new(records, bytes));
        let queue = EventQueue::new_compact(
            budget,
            limits,
            resource(),
            Arc::new(AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .unwrap();
        let slot = queue.register_plan(plan()).expect("a slot");
        (queue, slot)
    }

    fn queue() -> (Arc<EventQueue>, PlanSlot) {
        queue_with(
            2,
            16384,
            Limits {
                record_bytes: 8192,
                batch_records: 2,
                batch_bytes: 16384,
                delay: Duration::ZERO,
            },
        )
    }

    /// Offers `record` once under `slot`, as a capture does.
    fn put(queue: &EventQueue, slot: &PlanSlot, record: &CompactRecord) -> Offered {
        queue.offer_compact(record, slot.slot(), slot.plan())
    }

    /// A small record of the slot's plan.
    fn small(slot: &PlanSlot, value: i64) -> CompactRecord {
        record(slot.plan(), value, 1)
    }

    /// What one small record charges: its footprint in the ring.
    fn small_charge() -> usize {
        charge_of(record(&plan(), 1, 1).encoded_len())
    }

    /// The ring bytes of a delivered batch, decompressed.
    fn unzipped(batch: &NativeEventBatch) -> Vec<u8> {
        let mut raw = Vec::new();
        GzDecoder::new(batch.body.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        raw
    }

    /// A host's record type whose sizing panics is refused once and charged nothing, and the
    /// next record is admitted and delivered.
    #[test]
    fn a_record_whose_size_panics_is_refused_and_the_next_is_admitted() {
        struct Panicking;
        impl RingRecord for Panicking {
            fn encoded_len(&self) -> usize {
                panic!("the host's record could not size itself")
            }
            fn write(&self, _slot: u32, _out: &mut [u8]) -> bool {
                false
            }
        }
        let _panics = struct_observation_core::guard::panicking_test();
        let (queue, slot) = queue();
        assert!(matches!(
            queue.offer_compact(&Panicking, slot.slot(), slot.plan()),
            Offered::Handled
        ));
        assert_eq!(queue.stats()["snapshot_failed"], 1);
        assert_eq!(queue.stats()["admitted"], 0);
        assert!(queue.budget.refusal(2, 16384).is_none(), "nothing charged");
        put(&queue, &slot, &small(&slot, 1));
        assert_eq!(queue.stats()["admitted"], 1);
        let batch = queue.take(Duration::ZERO).expect("the next record's batch");
        assert_eq!(batch.count, 1);
        batch.finish();
        assert!(queue.budget.refusal(2, 16384).is_none());
    }

    /// Owned and borrowed records of one-field plans, interleaved, publish in order and decode
    /// alike: values, states, overlay, revision and time, with no trace context or enclosing
    /// span on a borrowed one. A borrowed record's sources can go as soon as its offer returns,
    /// and offering one allocates nothing once the queue is set up.
    #[test]
    fn owned_and_borrowed_records_publish_in_order_and_decode_alike() {
        use crate::event_compact::tests::one_field;
        use crate::event_compact::FieldRef;
        use crate::testing::allocations_in;
        use struct_capture_core::SafeValue;
        use struct_observation_codec::format2::{self, FieldValue, Value};
        let (queue, _) = queue_with(
            4096,
            4 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 512,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        let strings = queue.register_plan(one_field("string")).unwrap();
        let ints = queue.register_plan(one_field("int")).unwrap();
        let text = SafeValue::Str("owned".into());
        let owned_text = strings
            .plan()
            .capture("def_1", Some("ovl_1"), 4, (0, 0, 0), |_| Some(Ok(&text)))
            .unwrap()
            .with_capture_time(1_000);
        put(&queue, &strings, &owned_text);
        {
            let (value, overlay) = (String::from("borrowed"), String::from("ovl_2"));
            let record = strings
                .plan()
                .single("def_1", Some(&overlay), 5, 1_001, FieldRef::Str(&value))
                .unwrap();
            queue.offer_compact(&record, strings.slot(), strings.plan());
        }
        {
            let kept = String::from("kept start");
            let record = strings
                .plan()
                .single("def_1", None, 5, 1_002, FieldRef::Truncated(&kept))
                .unwrap();
            queue.offer_compact(&record, strings.slot(), strings.plan());
        }
        let count = SafeValue::Int(42);
        let owned_int = ints
            .plan()
            .capture("def_1", None, 6, (0, 0, 0), |_| Some(Ok(&count)))
            .unwrap()
            .with_capture_time(1_003);
        put(&queue, &ints, &owned_int);
        let borrowed_int = ints
            .plan()
            .single("def_1", None, 6, 1_004, FieldRef::Int(-7))
            .unwrap();
        queue.offer_compact(&borrowed_int, ints.slot(), ints.plan());
        assert_eq!(queue.stats()["admitted"], 5);

        let batch = queue.take(Duration::ZERO).expect("a batch");
        let raw = unzipped(&batch);
        let parsed = format2::parse(&raw).unwrap();
        let decoded: Vec<_> = parsed
            .records
            .iter()
            .map(|frame| {
                let event = format2::decode_event(&parsed, frame.body).unwrap();
                let binding = parsed.entries[event.slot as usize].binding;
                (
                    binding.overlay_id.map(str::to_owned),
                    binding.publication_revision,
                    event.time_unix_nano,
                    event.trace.is_none() && event.enclosing_span_id.is_none(),
                    event.fields,
                )
            })
            .collect();
        let expected = [
            (
                Some("ovl_1"),
                4,
                1_000,
                FieldValue::Value(Value::Str("owned")),
            ),
            (
                Some("ovl_2"),
                5,
                1_001,
                FieldValue::Value(Value::Str("borrowed")),
            ),
            (None, 5, 1_002, FieldValue::Truncated("kept start")),
            (None, 6, 1_003, FieldValue::Value(Value::Int(42))),
            (None, 6, 1_004, FieldValue::Value(Value::Int(-7))),
        ];
        assert_eq!(decoded.len(), expected.len());
        for (
            (overlay, revision, time, plain, fields),
            (want_overlay, want_revision, want_time, want),
        ) in decoded.iter().zip(expected)
        {
            assert_eq!(overlay.as_deref(), want_overlay);
            assert_eq!((*revision, *time), (want_revision, want_time));
            assert!(plain, "no trace context or enclosing span");
            assert_eq!(fields.as_slice(), [want]);
        }
        batch.finish();

        let allocations = allocations_in(|| {
            for n in 0..1_000 {
                let record = ints
                    .plan()
                    .single("def_1", None, 6, 2_000 + n, FieldRef::Int(n as i64))
                    .unwrap();
                queue.offer_compact(&record, ints.slot(), ints.plan());
            }
        });
        assert_eq!(allocations, 0, "a borrowed offer allocated");
        assert_eq!(queue.stats()["admitted"], 1_005);
    }

    /// Every way a borrowed offer can fail is refused at once and counted, keeps no charge, and
    /// leaves the queue taking the next valid record: a write that fails or panics, a full
    /// budget, and shutdown.
    #[test]
    fn a_refused_borrowed_offer_leaves_the_queue_taking_the_next() {
        use crate::event_compact::tests::one_field;
        use crate::event_compact::FieldRef;
        struct Failing {
            panics: bool,
        }
        impl RingRecord for Failing {
            fn encoded_len(&self) -> usize {
                16
            }
            fn write(&self, _slot: u32, _out: &mut [u8]) -> bool {
                assert!(!self.panics, "the host's record could not write itself");
                false
            }
        }
        let _panics = struct_observation_core::guard::panicking_test();
        let (queue, _) = queue_with(
            1,
            16384,
            Limits {
                record_bytes: 8192,
                batch_records: 8,
                batch_bytes: 16384,
                delay: Duration::ZERO,
            },
        );
        let ints = queue.register_plan(one_field("int")).unwrap();
        let offer = |value: i64| {
            let record = ints
                .plan()
                .single("def_1", None, 1, 1, FieldRef::Int(value))
                .unwrap();
            queue.offer_compact(&record, ints.slot(), ints.plan())
        };
        for panics in [false, true] {
            assert!(matches!(
                queue.offer_compact(&Failing { panics }, ints.slot(), ints.plan()),
                Offered::Handled
            ));
        }
        assert_eq!(queue.stats()["snapshot_failed"], 2);
        assert!(
            queue.budget.refusal(1, 16384).is_none(),
            "both charges came back"
        );
        assert!(
            queue.take(Duration::ZERO).is_none(),
            "nothing was published"
        );

        // One record fills the budget; the next is refused until it is delivered.
        offer(1);
        offer(2);
        assert_eq!(queue.stats()["queue_full"], 1);
        let batch = queue.take(Duration::ZERO).expect("the admitted record");
        assert_eq!(batch.count, 1);
        batch.finish();
        offer(3);
        assert_eq!(queue.stats()["admitted"], 2);
        let batch = queue
            .take(Duration::ZERO)
            .expect("the record after the refusal");
        assert_eq!(batch.count, 1);
        batch.finish();

        queue.close();
        offer(4);
        assert_eq!(queue.stats()["after_shutdown"], 1);
        assert_eq!(queue.stats()["admitted"], 2);
        assert!(queue.budget.refusal(1, 16384).is_none());
    }

    /// A clock read that fails between `SuspendAwareClock::new` and the deadline permits
    /// nothing, and stays refused once the clock reads again; no deadline means "no limit".
    #[test]
    fn a_failed_clock_read_permits_nothing() {
        use crate::delivery::Batch as _;
        assert_eq!(permit_deadline(u64::MAX, Duration::from_secs(60)), 0);
        assert_eq!(permit_deadline(5, Duration::MAX), u64::MAX - 1);
        assert_eq!(permit_deadline(5, Duration::from_nanos(10)), 15);
        let (queue, slot) = queue_with(
            8,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 8,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).expect("a batch");
        let gate = batch.send_gate().expect("an event batch has a gate");
        queue.permit_until.store(
            permit_deadline(u64::MAX, Duration::from_secs(3600)),
            Ordering::Release,
        );
        assert!(!gate(false), "the failed read's permit refuses");
        assert!(
            !gate(false),
            "and still refuses with the clock reading again"
        );
        batch.finish();
    }

    /// An absolute permit ends when it says, however late it arrives; it is capped at `within`
    /// from now.
    #[test]
    fn an_absolute_permit_is_not_lengthened_by_a_late_call() {
        use crate::delivery::Batch as _;
        let (queue, slot) = queue_with(
            8,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 8,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).expect("a batch");
        let gate = batch.send_gate().expect("an event batch has a gate");
        let now = boot_now().expect("a suspend-aware clock");
        queue.permit_until(now.saturating_sub(1), Duration::from_secs(3600));
        assert!(!gate(false), "an end already past permits nothing");
        queue.permit_until(now + 60_000_000_000, Duration::from_secs(3600));
        assert!(gate(false));
        queue.permit_until(u64::MAX - 1, Duration::from_secs(1));
        let until = queue.permit_until.load(Ordering::Acquire);
        assert!(
            until <= boot_now().expect("clock") + 1_000_000_000,
            "capped"
        );
        queue.permit_until(0, Duration::from_secs(3600));
        assert!(!gate(false), "0 permits nothing");
        batch.finish();
    }

    /// With the fence on, a first write waits for the host: allowed, refused, or unanswered in
    /// time (refused). Off, nothing waits. Closing ends the host's wait.
    #[test]
    fn the_fence_asks_the_host_before_a_first_write() {
        use crate::delivery::Batch as _;
        let (queue, slot) = queue_with(
            8,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 8,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).expect("a batch");
        let gate = batch.send_gate().expect("an event batch has a gate");
        assert!(gate(true), "off: no question");
        assert_eq!(queue.fence_wait(Duration::ZERO), None);

        queue.fence_on(true);
        assert!(gate(false), "only the first write asks");
        let answer = |allowed: bool| {
            let host = Arc::clone(&queue);
            std::thread::spawn(move || {
                let asked = host.fence_wait(Duration::from_secs(5)).expect("a question");
                host.fence_answer(asked, allowed);
                asked
            })
        };
        let host = answer(true);
        assert!(gate(true), "allowed");
        assert_eq!(host.join().expect("host"), 1);
        let host = answer(false);
        assert!(!gate(true), "refused");
        assert_eq!(host.join().expect("host"), 2);
        let started = Instant::now();
        assert!(!queue.fenced(Duration::from_millis(50)), "unanswered");
        assert!(started.elapsed() >= Duration::from_millis(50));
        queue.fence_answer(u64::MAX, true);

        queue.fence_on(false);
        assert!(gate(true), "off again");
        queue.fence_on(true);
        queue.close();
        let host = answer(true);
        assert!(
            gate(true),
            "a close keeps the fence: the drain is still asked"
        );
        host.join().expect("host");
        queue.abandon();
        assert_eq!(queue.fence_wait(Duration::from_secs(5)), None);
        assert!(!gate(true), "abandoned with the fence on");
        batch.finish();
    }

    /// A withdrawal splits batches at its ring position and makes every batch before it unsendable;
    /// a permit in the past makes every event batch unsendable until the next.
    #[test]
    fn withdrawn_records_never_share_a_batch_with_later_ones_and_permits_end_sending() {
        use crate::delivery::Batch as _;
        let (queue, slot) = queue_with(
            8,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 8,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        put(&queue, &slot, &small(&slot, 2));
        queue.withdraw();
        put(&queue, &slot, &small(&slot, 3));
        let withdrawn = queue.take(Duration::ZERO).expect("the withdrawn batch");
        assert_eq!(withdrawn.count(), 2);
        assert!(!withdrawn.send_gate().expect("an event batch has a gate")(
            false
        ));
        let fresh = queue.take(Duration::ZERO).expect("the later batch");
        assert_eq!(fresh.count(), 1);
        let gate = fresh.send_gate().expect("an event batch has a gate");
        assert!(gate(false));
        queue.permit(Duration::ZERO);
        assert!(
            !gate(false),
            "an expired permit refuses the batch it was taken under too"
        );
        queue.permit(Duration::from_secs(60));
        assert!(gate(false), "a renewed permit allows it again");
        withdrawn.finish();
        fresh.finish();
    }

    #[test]
    fn queued_bytes_trigger_delivery_before_delay() {
        let (queue, slot) = queue_with(
            3,
            32768,
            Limits {
                record_bytes: 8192,
                batch_records: 3,
                batch_bytes: 1,
                delay: Duration::from_secs(600),
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue
            .take(Duration::ZERO)
            .expect("byte threshold must wake delivery");
        batch.finish();
    }

    /// A reader waiting on an empty queue finds the first record within a poll, then its delay.
    #[test]
    fn a_waiting_take_finds_the_first_record() {
        // Captures send no signal, so a waiting `take` finds a record by polling: within one
        // `TAKE_POLL` of its arrival. Pinned here; the wall-clock bound below only catches a hang.
        assert!(TAKE_POLL <= Duration::from_millis(10), "{TAKE_POLL:?}");
        let (queue, slot) = queue_with(
            16,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 16,
                batch_bytes: 1 << 20,
                delay: Duration::from_millis(20),
            },
        );
        let waiter = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let started = Instant::now();
                let batch = queue.take(Duration::from_secs(60));
                (batch.map(|b| b.count), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        let (count, waited) = waiter.join().unwrap();
        assert_eq!(count, Some(1));
        assert!(waited < Duration::from_secs(30), "waited {waited:?}");
        queue.abandon();
    }

    #[test]
    fn in_flight_bytes_do_not_trigger_an_underfilled_queue() {
        let one = small_charge();
        let (queue, slot) = queue_with(
            3,
            32768,
            Limits {
                record_bytes: 8192,
                batch_records: 3,
                // Between one queued record and it plus one in flight.
                batch_bytes: one + one / 2,
                delay: Duration::from_secs(600),
            },
        );
        put(&queue, &slot, &small(&slot, 1));
        queue.mark();
        let batch = queue.take(Duration::ZERO).unwrap();
        put(&queue, &slot, &small(&slot, 1));
        assert!(queue.take(Duration::ZERO).is_none());
        batch.finish();
        queue.abandon();
    }

    /// Shutdown holds the GIL: it never waits for a reader copying records out. That reader sees
    /// the abandonment when it finishes and abandons in shutdown's place, delivering nothing.
    #[test]
    fn abandon_never_waits_for_a_copying_reader_which_then_abandons_in_its_place() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        queue.mark();
        let copying = queue.taker.lock().unwrap();
        let started = Instant::now();
        queue.abandon();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(queue.stats()["outstanding_records"], 1);
        drop(copying);
        assert!(queue.take(Duration::ZERO).is_none());
        assert_eq!(queue.stats()["outstanding_records"], 0);
        assert_eq!(queue.stats()["shutdown_abandoned"], 1);
    }

    /// A reader that finds nothing due is about to let `taker` go when shutdown abandons: the
    /// abandonment's `try_lock` fails, so the reader runs it after its unlock. The unread record
    /// is released and counted, never left charged.
    #[test]
    fn a_reader_letting_go_of_taker_runs_an_abandonment_it_raced() {
        let (queue, slot) = queue_with(
            2,
            16384,
            Limits {
                record_bytes: 8192,
                batch_records: 2,
                batch_bytes: 16384,
                delay: Duration::from_secs(600),
            },
        );
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        let weak = Arc::downgrade(&queue);
        *queue.before_unlock.lock().unwrap() = Some(Box::new(move || {
            if let Some(queue) = weak.upgrade() {
                queue.close();
                queue.abandon();
            }
        }));
        assert!(queue.take(Duration::ZERO).is_none());
        assert_eq!(queue.stats()["outstanding_records"], 0);
        assert_eq!(queue.stats()["shutdown_abandoned"], 1);
    }

    /// A batch detached before shutdown abandoned it is never claimed after.
    #[test]
    fn no_batch_is_claimed_once_shutdown_abandons() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        queue.mark();
        let batch = queue.take(Duration::ZERO).expect("one batch");
        let copying = queue.taker.lock().unwrap();
        queue.abandon();
        assert!(!batch.claim());
        drop(copying);
        drop(batch);
        assert_eq!(queue.stats()["outstanding_records"], 0);
    }

    /// The budget is shared with Python snapshots and can outlive the queue.
    #[test]
    fn dropping_the_queue_releases_its_unread_records_budget() {
        let budget = Arc::new(Budget::new(2, 16384));
        let shared = budget.clone();
        let queue = EventQueue::new_compact(
            budget,
            Limits {
                record_bytes: 8192,
                batch_records: 2,
                batch_bytes: 16384,
                delay: Duration::from_secs(600),
            },
            resource(),
            Arc::new(AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .unwrap();
        let slot = queue.register_plan(plan()).expect("a slot");
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        // The binding's slot holds the queue too: both go.
        drop(slot);
        drop(queue);
        assert!(shared.reserve(2, 1).is_ok());
    }

    /// A record whose event time is ahead of the wall clock by less than the delay (as after the
    /// clock steps back) waits the delay, not the delay plus the step; its event time is kept.
    #[test]
    fn a_batch_ages_on_the_monotonic_clock_never_the_event_time() {
        let delay = Duration::from_secs(1);
        let (queue, slot) = queue_with(
            2,
            16384,
            Limits {
                record_bytes: 8192,
                batch_records: 2,
                batch_bytes: 16384,
                delay,
            },
        );
        let ahead = now_nanos().saturating_add(600_000_000);
        put(&queue, &slot, &record_at(slot.plan(), 1, ahead));
        let started = Instant::now();
        let batch = queue
            .take(Duration::from_secs(10))
            .expect("released after the delay");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(900) && waited < Duration::from_millis(1450),
            "waited {waited:?}"
        );
        let mut raw = Vec::new();
        GzDecoder::new(batch.body.as_slice())
            .read_to_end(&mut raw)
            .unwrap();
        let definition = Arc::new(EncodingDefinition::from_json(ENCODING.as_bytes()).unwrap());
        let rebuilt =
            crate::event_compact::rebuild_batch(&raw, &|_| Some(definition.clone())).unwrap();
        let request = ExportLogsServiceRequest::decode(rebuilt.otlp.as_slice()).unwrap();
        assert_eq!(
            request.resource_logs[0].scope_logs[0].log_records[0].time_unix_nano,
            ahead
        );
        batch.finish();
    }

    /// A reader holding its mutexes (as a descheduled sender would) never stops a capture.
    #[test]
    fn a_held_reader_never_blocks_or_diverts_a_capture() {
        let (queue, slot) = queue();
        let _taker = queue.taker.lock().unwrap();
        let _leases = queue.leases.lock().unwrap();
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        assert_eq!(queue.admitted.load(Ordering::Relaxed), 1);
    }

    /// Calls made with the GIL held (`mark`, `stats`), and a sender's claim and settle, never
    /// wait for a reader that is copying records out, which holds only `taker`.
    #[test]
    fn calls_holding_the_gil_never_wait_for_a_copying_reader() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        queue.mark();
        let batch = queue.take(Duration::ZERO).expect("one batch");
        let taker = queue.taker.lock().unwrap();
        assert!(queue.mark().is_some());
        assert_eq!(queue.stats()["in_flight_batches"], 1);
        assert!(batch.claim());
        batch.finish();
        assert_eq!(queue.stats()["outstanding_records"], 0);
        drop(taker);
    }

    #[test]
    fn native_and_python_reservations_share_the_same_limit() {
        let (queue, slot) = queue();
        let python = queue.budget.reserve(1, 1).expect("first reservation");
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 2)),
            Offered::Handled
        ));
        assert_eq!(queue.stats()["queue_full"], 1);
        assert_eq!(queue.stats()["outstanding_records"], 1);
        let batch = queue.take(Duration::ZERO).expect("one event");
        assert!(!queue.flush(Duration::ZERO));
        batch.finish();
        batch.finish();
        assert!(queue.flush(Duration::ZERO));
        assert!(queue.budget.refusal(2, 1).is_some());
        python.release();
        assert!(queue.budget.refusal(2, 1).is_none());
    }

    #[test]
    fn a_record_over_the_limit_is_refused_as_too_large() {
        let (queue, slot) = queue_with(
            2,
            16384,
            Limits {
                record_bytes: 1024,
                batch_records: 2,
                batch_bytes: 16384,
                delay: Duration::ZERO,
            },
        );
        // About 4 kB, over the configured 1 kB.
        assert!(matches!(
            put(&queue, &slot, &big_record(slot.plan(), 1)),
            Offered::Handled
        ));
        assert_eq!(queue.stats()["record_too_large"], 1);
        assert!(queue.budget.refusal(2, 16384).is_none());
        assert!(matches!(
            put(&queue, &slot, &small(&slot, 1)),
            Offered::Handled
        ));
        assert_eq!(queue.stats()["admitted"], 1);
    }

    #[test]
    fn a_record_over_64_kib_is_refused_whatever_the_configured_limit() {
        let (queue, _slot) = queue_with(
            2,
            4 << 20,
            Limits {
                record_bytes: 1 << 20,
                batch_records: 2,
                batch_bytes: 4 << 20,
                delay: Duration::ZERO,
            },
        );
        // Twenty 4 kB strings: past the ring's 64 KiB.
        let (wide, big) = wide_record(20);
        assert!(big.encoded_len() > 64 << 10, "{}", big.encoded_len());
        let wide = queue.register_plan(wide).expect("a slot");
        assert!(matches!(put(&queue, &wide, &big), Offered::Handled));
        assert_eq!(queue.stats()["record_too_large"], 1);
        // Fifteen fit.
        let (narrower, fits) = wide_record(15);
        let narrower = queue.register_plan(narrower).expect("a slot");
        put(&queue, &narrower, &fits);
        assert_eq!(queue.stats()["admitted"], 1);
    }

    #[test]
    fn an_unclaimed_batch_releases_ownership_and_reports_the_loss() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).expect("one event");
        drop(batch);
        assert!(queue.flush(Duration::ZERO));
        assert_eq!(queue.stats()["abandoned_leases"], 1);
        assert!(queue.budget.refusal(2, 1).is_none());
    }

    #[test]
    fn shutdown_revokes_a_detached_batch_before_its_sender_claims_it() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).expect("detached event");
        queue.close();
        queue.abandon();
        assert_eq!(queue.stats()["outstanding_records"], 0);
        assert_eq!(queue.stats()["outstanding_bytes"], 0);
        assert_eq!(queue.stats()["shutdown_abandoned"], 1);
        assert!(queue.flush(Duration::ZERO));
        assert!(queue.budget.refusal(2, 16384).is_none());
        assert!(!batch.claim());
        batch.finish();
        drop(batch);
        assert_eq!(queue.stats()["shutdown_abandoned"], 1);
        assert_eq!(queue.stats()["abandoned_leases"], 0);
    }

    #[test]
    fn a_claimed_batch_keeps_its_sender_during_abandonment() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        let batch = queue.take(Duration::ZERO).unwrap();
        assert!(batch.claim());
        assert!(!batch.claim());
        queue.close();
        queue.abandon();
        assert_eq!(queue.stats()["outstanding_records"], 1);
        assert_eq!(queue.stats()["shutdown_abandoned"], 0);
        batch.finish();
        assert_eq!(queue.stats()["outstanding_records"], 0);
        assert!(queue.budget.refusal(2, 16384).is_none());
    }

    #[test]
    fn shutdown_releases_queued_charges_without_an_export_attempt() {
        let (queue, slot) = queue();
        put(&queue, &slot, &small(&slot, 1));
        queue.close();
        queue.abandon();
        assert_eq!(queue.stats()["shutdown_abandoned"], 1);
        assert!(queue.flush(Duration::ZERO));
        assert!(queue.budget.refusal(2, 1).is_none());
    }

    /// Records flow through many laps of the ring with a reader on another thread.
    fn slow_queue(batch_records: usize, delay: Duration) -> (Arc<EventQueue>, PlanSlot) {
        let (queue, slot) = queue_with(
            1000,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records,
                batch_bytes: 1 << 20,
                delay,
            },
        );
        queue.connect_reader();
        (queue, slot)
    }

    fn take_in_thread(
        queue: &Arc<EventQueue>,
        wait: Duration,
    ) -> std::thread::JoinHandle<(Option<usize>, Duration)> {
        let queue = Arc::clone(queue);
        std::thread::spawn(move || {
            let started = Instant::now();
            let batch = queue.take_until(started + wait, queue.wakes());
            let count = batch.map(|batch| {
                let count = batch.count;
                crate::delivery::Batch::settle(Box::new(batch));
                count
            });
            (count, started.elapsed())
        })
    }

    #[test]
    fn an_idle_sender_sleeps_until_the_keeper_sees_a_record() {
        let (queue, slot) = slow_queue(512, Duration::ZERO);
        let taker = take_in_thread(&queue, Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        put(&queue, &slot, &small(&slot, 1));
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, Some(1));
        // The keeper's longest poll is a second.
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_second_sender_waiting_for_a_full_batch_does_not_hide_the_first() {
        // One sender sleeps on the empty ring, to be woken by the first record; another then
        // sleeps waiting for a full batch. The first record still wakes the first sender.
        let (queue, slot) = slow_queue(512, Duration::ZERO);
        let taker = take_in_thread(&queue, Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        let other = {
            let mut leases = queue.leases.lock().unwrap();
            leases.arm(&queue.ring, u64::MAX - 1, u64::MAX - 1)
        };
        put(&queue, &slot, &small(&slot, 1));
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, Some(1));
        assert!(took < Duration::from_millis(1500), "{took:?}");
        // The other sender leaves: nothing is left armed, so the keeper wakes no one.
        let mut leases = queue.leases.lock().unwrap();
        leases.disarm(&queue.ring, other);
        assert!(leases.waiters.is_empty());
    }

    #[test]
    fn a_waiting_take_with_nothing_queued_returns_at_its_deadline() {
        let (queue, _slot) = slow_queue(512, Duration::ZERO);
        let (count, took) = take_in_thread(&queue, Duration::from_millis(300))
            .join()
            .unwrap();
        assert_eq!(count, None);
        assert!(took >= Duration::from_millis(290), "{took:?}");
    }

    #[test]
    fn a_sender_waits_for_the_oldest_record_to_be_due() {
        let (queue, slot) = slow_queue(512, Duration::from_millis(400));
        put(&queue, &slot, &small(&slot, 1));
        let (count, took) = take_in_thread(&queue, Duration::from_secs(5))
            .join()
            .unwrap();
        assert_eq!(count, Some(1));
        assert!(took >= Duration::from_millis(350), "{took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_full_batch_wakes_a_sender_before_the_delay() {
        let (queue, slot) = slow_queue(2, Duration::from_secs(30));
        put(&queue, &slot, &small(&slot, 1));
        let taker = take_in_thread(&queue, Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
        put(&queue, &slot, &small(&slot, 2));
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, Some(2));
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn native_batches_are_gzip_level_one() {
        // gzip's header records the fastest setting (XFL = 4) for level 1.
        let body = gzip(&[7_u8; 4096]).expect("gzip");
        assert_eq!(&body[..3], &[0x1f, 0x8b, 8]);
        assert_eq!(body[8], 4);
    }

    #[test]
    fn an_owner_before_its_ring_starts_reports_a_live_queues_keys() {
        let (queue, _slot) = queue();
        let live: Vec<String> = queue.stats().into_keys().collect();
        let mut idle: Vec<String> = STAT_KEYS.iter().map(|key| (*key).to_owned()).collect();
        idle.sort_unstable();
        assert_eq!(live, idle);
    }

    #[test]
    fn compact_off_keeps_its_first_reason() {
        let (queue, _slot) = queue();
        assert_eq!(queue.compact_off_reason(), None);
        assert_eq!(queue.stats()["disabled"], 0);
        queue.stop_compact(OffReason::RouteMissing);
        queue.stop_compact(OffReason::Disabled);
        assert!(queue.compact_off());
        assert_eq!(queue.compact_off_reason(), Some("route_missing"));
        assert_eq!(queue.stats()["disabled"], 1);
    }

    #[test]
    fn a_full_batch_by_bytes_wakes_a_sender_before_the_delay() {
        // About 4 kB each: one is short of a batch's bytes, two pass them.
        let big = charge_of(big_record(&plan(), 0).encoded_len());
        let (queue, slot) = queue_with(
            1000,
            1 << 20,
            Limits {
                record_bytes: 8192,
                batch_records: 512,
                batch_bytes: big + big / 2,
                delay: Duration::from_secs(30),
            },
        );
        queue.connect_reader();
        put(&queue, &slot, &big_record(slot.plan(), 0));
        let taker = take_in_thread(&queue, Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
        put(&queue, &slot, &big_record(slot.plan(), 1));
        let (count, took) = taker.join().unwrap();
        assert!(count.is_some_and(|count| count >= 1), "{count:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_record_published_as_a_sender_goes_idle_is_taken_when_due() {
        // The record lands after `detach` found the ring empty and before the sender waits: the
        // sender must not then sleep on full-batch marks it will never reach.
        let (queue, slot) = slow_queue(512, Duration::from_millis(100));
        let weak = Arc::downgrade(&queue);
        let (index, plan) = (slot.slot(), Arc::clone(slot.plan()));
        let once = AtomicBool::new(true);
        *queue.before_unlock.lock().unwrap() = Some(Box::new(move || {
            if once.swap(false, Ordering::AcqRel) {
                if let Some(queue) = weak.upgrade() {
                    queue.offer_compact(&record(&plan, 1, 1), index, &plan);
                }
            }
        }));
        let (count, took) = take_in_thread(&queue, Duration::from_secs(10))
            .join()
            .unwrap();
        assert_eq!(count, Some(1));
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_delivery_wake_ends_a_long_wait_on_an_empty_ring() {
        // Shutdown and an owner dropped without it wake the senders this way: the wait ends at
        // once, so the sender can look at its deadline, not an hour later.
        let (queue, _slot) = slow_queue(512, Duration::from_secs(30));
        let taker = take_in_thread(&queue, Duration::from_secs(10));
        // Woken until it returns: a reader that starts late reads the count after a wake and
        // must see the next one.
        while !taker.is_finished() {
            queue.wake_readers();
            std::thread::sleep(Duration::from_millis(20));
        }
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, None);
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_wake_before_the_wait_starts_is_not_slept_through() {
        // A sender reads the wake count, then its deadline; shutdown wakes in between. The
        // take that follows returns at once instead of sleeping out its hour.
        let (queue, _slot) = slow_queue(512, Duration::ZERO);
        let seen = queue.wakes();
        queue.wake_readers();
        let started = Instant::now();
        assert!(queue
            .take_until(started + Duration::from_secs(3600), seen)
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        // With the current count, the same take waits as before.
        let (count, waited) = take_in_thread(&queue, Duration::from_millis(100))
            .join()
            .expect("join");
        assert_eq!(count, None);
        assert!(waited >= Duration::from_millis(100));
    }

    #[test]
    fn a_dropped_owner_lets_go_of_the_ring() {
        // Rust delivery over the real ring, its senders idle on an empty queue: dropping the
        // owner with no shutdown ends both senders, so nothing holds the queue but the test.
        // A check against hangs over the real source; the exact interleaving the wake count
        // guards is pinned by `a_sender_reads_the_wake_count_before_its_deadline`.
        for _ in 0..20 {
            let (queue, slot) = slow_queue(512, Duration::ZERO);
            // The binding's slot holds the queue too; it goes first, as the owner's would.
            drop(slot);
            let route = crate::delivery::http::Route::new(
                "http://127.0.0.1:9/v1/observations/batches",
                &[],
                crate::delivery::http::COMPACT,
            )
            .expect("route");
            let delivery = crate::delivery::Delivery::new(
                Arc::new(RingSource(Arc::clone(&queue))),
                route,
                crate::delivery::retry::Policy::default(),
            );
            delivery.set_routing(
                1,
                crate::delivery::http::Routing::default()
                    .client(Vec::new(), false, crate::delivery::http::TEST_USER_AGENT)
                    .into(),
            );
            assert_eq!(delivery.start(), 2);
            drop(delivery);
            let until = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&queue) > 1 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(Arc::strong_count(&queue), 1);
        }
    }

    #[test]
    fn close_wakes_a_sender_waiting_for_a_far_delay() {
        let (queue, slot) = slow_queue(512, Duration::from_secs(30));
        put(&queue, &slot, &small(&slot, 1));
        let taker = take_in_thread(&queue, Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
        queue.close();
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, Some(1));
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_flush_wakes_a_waiting_sender() {
        let (queue, slot) = slow_queue(512, Duration::from_secs(30));
        put(&queue, &slot, &small(&slot, 1));
        let taker = take_in_thread(&queue, Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
        let target = queue.mark().unwrap();
        let (count, took) = taker.join().unwrap();
        assert_eq!(count, Some(1));
        assert!(took < Duration::from_millis(500), "{took:?}");
        assert!(queue.wait(target, Duration::from_secs(1)));
    }

    #[test]
    fn shutdown_ends_a_rust_held_batch_once_and_releases_its_budget() {
        let (queue, slot) = slow_queue(512, Duration::ZERO);
        put(&queue, &slot, &small(&slot, 1));
        put(&queue, &slot, &small(&slot, 2));
        let batch = queue
            .take_until(Instant::now() + Duration::from_secs(5), queue.wakes())
            .expect("a batch");
        assert_eq!(batch.count, 2);
        // Shutdown's own abandon leaves a claimed batch to its sender...
        queue.abandon();
        assert_eq!(queue.stats()["in_flight_batches"], 1);
        // ...until the deadline gives up on it.
        assert_eq!(queue.abandon_claimed(), (2, 0));
        assert_eq!(queue.stats()["outstanding_records"], 0);
        assert!(!crate::delivery::Batch::settle(Box::new(batch)));
        // The whole allowance is free again.
        assert!(queue.budget.charge(1000, 1 << 20).is_ok());
        queue.budget.discharge(1000, 1 << 20);
    }

    #[test]
    fn a_batch_still_being_compressed_at_the_deadline_is_never_claimed_after() {
        // A sender has detached a batch and is compressing it when the deadline comes: the
        // deadline gives it up with the rest, and the sender's claim afterwards fails.
        let (queue, slot) = slow_queue(512, Duration::ZERO);
        put(&queue, &slot, &small(&slot, 1));
        put(&queue, &slot, &small(&slot, 2));
        let Some(Some((batch, records))) = queue.detach() else {
            panic!("a detached batch");
        };
        assert_eq!(queue.abandon_claimed(), (0, 0));
        assert_eq!(queue.stats()["outstanding_records"], 0);
        // Counted once, by the abandon, and not again by the owner's own abandon after.
        assert_eq!(queue.stats()["shutdown_abandoned"], 2);
        queue.abandon();
        assert_eq!(queue.stats()["shutdown_abandoned"], 2);
        let batch = queue.finish_batch(batch, &records);
        assert!(batch.is_none_or(|batch| !batch.claim()));
        assert!(queue.budget.charge(1000, 1 << 20).is_ok());
        queue.budget.discharge(1000, 1 << 20);
    }

    #[test]
    fn many_laps_with_a_concurrent_reader_lose_nothing() {
        let (queue, slot) = queue_with(
            10_000,
            32 << 20,
            Limits {
                record_bytes: 65536,
                batch_records: 512,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
        );
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let queue = Arc::clone(&queue);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut seen = 0_usize;
                while !stop.load(Ordering::Acquire) || queue.stats()["queued_records"] > 0 {
                    if let Some(batch) = queue.take(Duration::from_millis(10)) {
                        seen += batch.count;
                        batch.finish();
                    }
                }
                seen
            })
        };
        // About 4 kB each, so 40,000 of them go round the ring many times.
        let payload = big_record(slot.plan(), 1);
        let mut admitted = 0;
        let started = Instant::now();
        while admitted < 40_000 && started.elapsed() < Duration::from_secs(60) {
            let before = queue.admitted.load(Ordering::Relaxed);
            put(&queue, &slot, &payload);
            if queue.admitted.load(Ordering::Relaxed) > before {
                admitted += 1;
            } else {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        stop.store(true, Ordering::Release);
        assert_eq!(reader.join().unwrap(), admitted);
        assert!(admitted == 40_000, "admitted {admitted}");
        queue.close();
    }

    mod compact {
        use super::*;
        use crate::event_compact::tests::{
            big_record, contribution, counted, large_offer, plan, plan_in, record, span_bytes,
            span_plan, ENCODING, SPAN_CREATOR, SPAN_UPDATE,
        };
        use crate::event_compact::{
            CompactPlan, CompactRecord, EncodingAllowance, MAX_BATCH_DEFINITION_BYTES,
        };
        use opentelemetry_proto::tonic::common::v1::any_value;
        use std::collections::{HashMap, HashSet};
        use struct_capture_core::SafeValue;

        fn roomy(batch_records: usize) -> Arc<EventQueue> {
            let budget = Arc::new(Budget::new(10_000, 1 << 26));
            EventQueue::new_compact(
                budget,
                Limits {
                    record_bytes: 65536,
                    batch_records,
                    batch_bytes: 1 << 25,
                    delay: Duration::ZERO,
                },
                crate::event_compact::tests::resource(),
                Arc::new(AtomicU64::new(0)),
                crate::testing::host_reasons,
            )
            .unwrap()
        }

        /// Offers until admitted: under a loaded test run the keeper can be late to provision,
        /// and a refusal there (`queue_unprovisioned`) is not what these tests are about.
        fn offer(queue: &EventQueue, slot: &PlanSlot, record: CompactRecord) {
            for _ in 0..1000 {
                let before = queue.admitted.load(Ordering::Relaxed);
                assert!(matches!(
                    queue.offer_compact(&record, slot.slot(), slot.plan()),
                    Offered::Handled
                ));
                if queue.admitted.load(Ordering::Relaxed) > before
                    || queue.closed.load(Ordering::Acquire)
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("never admitted: {:?}", queue.stats());
        }

        fn raw(batch: &NativeEventBatch) -> Vec<u8> {
            let mut raw = Vec::new();
            GzDecoder::new(batch.body.as_slice())
                .read_to_end(&mut raw)
                .unwrap();
            raw
        }

        /// (stream ID, sequence, seed, record count) of a compact lease's body.
        fn identity(batch: &NativeEventBatch) -> ([u8; 16], u64, [u8; 16], usize) {
            let raw = raw(batch);
            let definition = Arc::new(EncodingDefinition::from_json(ENCODING.as_bytes()).unwrap());
            let decoded =
                crate::event_compact::rebuild_batch(&raw, &|_| Some(definition.clone())).unwrap();
            assert!(
                decoded.sequence < 128,
                "the seed offset assumes a one-byte sequence"
            );
            let seed = struct_observation_codec::format2::parse(&raw)
                .unwrap()
                .header
                .seed;
            (
                decoded.stream_id,
                decoded.sequence,
                seed,
                decoded.record_count,
            )
        }

        /// The ring bytes a lease's records took: where the next lease starts.
        fn charge_of_records(batch: &NativeEventBatch) -> u64 {
            u64::try_from(batch.charge).unwrap()
        }

        /// The `count` attribute of each record in a lease's batch, decoded with the codec.
        fn counts(batch: &NativeEventBatch) -> Vec<i64> {
            let definition = Arc::new(EncodingDefinition::from_json(ENCODING.as_bytes()).unwrap());
            let decoded =
                crate::event_compact::rebuild_batch(&raw(batch), &|_| Some(definition.clone()))
                    .unwrap();
            let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice()).unwrap();
            request.resource_logs[0].scope_logs[0]
                .log_records
                .iter()
                .map(|record| {
                    let count = record.attributes.iter().find(|a| a.key == "count").unwrap();
                    match count.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(any_value::Value::IntValue(v)) => *v,
                        other => panic!("count is an integer: {other:?}"),
                    }
                })
                .collect()
        }

        fn registered(queue: &Arc<EventQueue>, plan: &Arc<CompactPlan>) -> PlanSlot {
            queue.register_plan(Arc::clone(plan)).expect("a slot")
        }

        /// A queue whose records over 1 kB are refused `record_too_large`.
        fn small_records() -> Arc<EventQueue> {
            let budget = Arc::new(Budget::new(10_000, 1 << 26));
            EventQueue::new_compact(
                budget,
                Limits {
                    record_bytes: 1024,
                    batch_records: 4096,
                    batch_bytes: 1 << 25,
                    delay: Duration::ZERO,
                },
                crate::event_compact::tests::resource(),
                Arc::new(AtomicU64::new(0)),
                crate::testing::host_reasons,
            )
            .unwrap()
        }

        /// What a batch's trailer says: each reason's total, each per-definition counter as
        /// (encoding ID, epoch, reason, count), and the tick age.
        type TrailerView = (
            HashMap<String, u64>,
            Vec<([u8; 32], u64, String, u64)>,
            Option<u64>,
        );

        fn trailer(batch: &NativeEventBatch) -> TrailerView {
            let raw = raw(batch);
            let parsed = struct_observation_codec::format2::parse(&raw).unwrap();
            let header = &parsed.header;
            (
                header
                    .refusal_reasons()
                    .map(|(reason, count)| (reason.to_string(), count))
                    .collect(),
                header
                    .refusal_counters()
                    .map(|c| (c.encoding_id, c.epoch, c.reason.to_string(), c.count))
                    .collect(),
                header.liveness.tick_age_ns,
            )
        }

        fn epoch(plan: &CompactPlan) -> u64 {
            plan.counters.get().expect("registered").epoch
        }

        /// A batch's per-definition counters for one reason.
        fn too_large(counters: &[([u8; 32], u64, String, u64)]) -> Vec<([u8; 32], u64, u64)> {
            counters
                .iter()
                .filter(|counter| counter.2 == "record_too_large")
                .map(|counter| (counter.0, counter.1, counter.3))
                .collect()
        }

        #[test]
        fn a_refused_record_counts_for_its_reason_and_its_definition_and_the_tick_age_follows_the_controller(
        ) {
            let queue = small_records();
            let plan = plan();
            let slot = registered(&queue, &plan);
            offer(&queue, &slot, record(&plan, 1, 1));
            for value in 0..3 {
                assert!(matches!(
                    queue.offer_compact(&big_record(&plan, value), slot.slot(), &plan),
                    Offered::Handled
                ));
            }
            let batch = queue.take(Duration::ZERO).unwrap();
            let (reasons, counters, tick_age) = trailer(&batch);
            // Every reason is carried, with its total for the stream: the queue's own, the
            // unproven policy reads and the fork refusals.
            for cause in CAUSES.iter().chain(&["policy_unproven"]) {
                assert!(reasons.contains_key(*cause), "{cause}: {reasons:?}");
            }
            assert_eq!(reasons["record_too_large"], 3);
            assert_eq!(reasons["queue_full"], 0);
            assert_eq!(
                too_large(&counters),
                [(plan.encoding_id(), epoch(&plan), 3)]
            );
            // No controller tick yet: no age.
            assert_eq!(tick_age, None);
            batch.finish();
            // The controller ticks: the next batch carries its age, cumulative counts unchanged.
            queue
                .compact
                .last_tick
                .store(monotonic_nanos(), Ordering::Relaxed);
            offer(&queue, &slot, record(&plan, 2, 1));
            let batch = queue.take(Duration::ZERO).unwrap();
            let (reasons, counters, tick_age) = trailer(&batch);
            assert_eq!(reasons["record_too_large"], 3);
            assert_eq!(too_large(&counters).len(), 1);
            assert!(
                tick_age.is_some_and(|age| age < 60_000_000_000),
                "{tick_age:?}"
            );
            batch.finish();
        }

        #[test]
        fn plans_of_one_definition_share_its_counters_until_the_last_of_them_is_freed() {
            let queue = small_records();
            let (first, second) = (plan(), plan());
            let (first_slot, second_slot) =
                (registered(&queue, &first), registered(&queue, &second));
            assert_eq!(
                epoch(&first),
                epoch(&second),
                "one counter set per definition"
            );
            for (slot, plan) in [(&first_slot, &first), (&second_slot, &second)] {
                offer(&queue, slot, record(plan, 1, 1));
                assert!(matches!(
                    queue.offer_compact(&big_record(plan, 0), slot.slot(), plan),
                    Offered::Handled
                ));
            }
            let id = first.encoding_id();
            let shared = epoch(&first);
            let batch = queue.take(Duration::ZERO).unwrap();
            assert_eq!(too_large(&trailer(&batch).1), [(id, shared, 2)]);
            assert!(batch.carried.is_empty(), "{:?}", batch.carried);
            batch.finish();
            // One plan goes: the definition still has a plan, so its counters stay live.
            drop(first_slot);
            drop(first);
            offer(&queue, &second_slot, record(&second, 2, 1));
            let batch = queue.take(Duration::ZERO).unwrap();
            batch.finish();
            offer(&queue, &second_slot, record(&second, 3, 1));
            let batch = queue.take(Duration::ZERO).unwrap();
            assert_eq!(too_large(&trailer(&batch).1), [(id, shared, 2)]);
            assert!(batch.carried.is_empty(), "{:?}", batch.carried);
            batch.finish();
            // The last goes: the counters retire with their final count, once, never twice.
            drop(second_slot);
            drop(second);
            let third = plan_in("eu");
            let third_slot = registered(&queue, &third);
            let mut retired_in = Vec::new();
            for value in 0..2 {
                offer(&queue, &third_slot, record(&third, value, 1));
                let batch = queue.take(Duration::ZERO).unwrap();
                let carried = too_large(&trailer(&batch).1);
                assert!(carried.len() <= 1, "{carried:?}");
                retired_in.push(batch.carried.clone());
                batch.finish();
            }
            assert!(
                retired_in.last().unwrap().contains(&shared),
                "{retired_in:?}"
            );
        }

        #[test]
        fn a_freed_definitions_counters_are_carried_until_a_batch_that_carried_them_is_acknowledged(
        ) {
            use crate::delivery::Batch as _;
            let queue = small_records();
            let first = plan_in("eu");
            let slot = registered(&queue, &first);
            offer(&queue, &slot, record(&first, 1, 1));
            assert!(matches!(
                queue.offer_compact(&big_record(&first, 0), slot.slot(), &first),
                Offered::Handled
            ));
            // A second reason for the same definition: acknowledgement retires the whole
            // definition, both reasons together.
            queue.refuse_for(&first, "queue_full");
            let (id, first_epoch) = (first.encoding_id(), epoch(&first));
            queue.take(Duration::ZERO).unwrap().finish();
            // Its binding goes; the next look frees the plan and retires its counters.
            drop(slot);
            drop(first);
            let second = plan();
            let other = registered(&queue, &second);
            assert_ne!(
                epoch(&second),
                first_epoch,
                "each definition has its own epoch"
            );
            let mut carried_in = Vec::new();
            for value in 0..3 {
                offer(&queue, &other, record(&second, value, 1));
                let batch = queue.take(Duration::ZERO).unwrap();
                let (_, counters, _) = trailer(&batch);
                assert!(
                    too_large(&counters).contains(&(id, first_epoch, 1)),
                    "batch {value}: {counters:?}"
                );
                assert!(
                    counters.contains(&(id, first_epoch, "queue_full".to_string(), 1)),
                    "batch {value}: {counters:?}"
                );
                carried_in.push(batch.carried.clone());
                if value == 2 {
                    // Ingest acknowledged a batch that carried them: they go.
                    batch.accepted();
                }
                batch.finish();
            }
            // Once freed, the first definition's counters are carried as retired.
            assert!(
                carried_in.last().unwrap().contains(&first_epoch),
                "{carried_in:?}"
            );
            offer(&queue, &other, record(&second, 9, 1));
            let batch = queue.take(Duration::ZERO).unwrap();
            let (reasons, counters, _) = trailer(&batch);
            assert!(
                counters.iter().all(|counter| counter.1 != first_epoch),
                "{counters:?}"
            );
            // The reason total keeps every refusal for the life of the stream.
            assert_eq!(reasons["record_too_large"], 1);
            batch.finish();
            // The definition comes back: a new counter, a new epoch.
            let again = plan_in("eu");
            let _again_slot = registered(&queue, &again);
            assert_ne!(epoch(&again), first_epoch);
        }

        #[test]
        fn counters_past_the_trailers_room_carry_the_retired_first_and_every_live_one_in_turn() {
            let queue = small_records();
            let anchor = plan();
            let anchor_slot = registered(&queue, &anchor);
            let refuse = |plan: &Arc<CompactPlan>, slot: &PlanSlot| {
                assert!(matches!(
                    queue.offer_compact(&big_record(plan, 0), slot.slot(), plan),
                    Offered::Handled
                ));
            };
            // 300 definitions each refuse one record, then go: their counters retire, and past
            // the 256 kept the oldest 44 are dropped.
            let mut retired_epochs = Vec::new();
            let gone: Vec<(Arc<CompactPlan>, PlanSlot)> = (0..300)
                .map(|index| {
                    let plan = plan_in(&format!("r{index}"));
                    let slot = registered(&queue, &plan);
                    refuse(&plan, &slot);
                    retired_epochs.push(epoch(&plan));
                    (plan, slot)
                })
                .collect();
            drop(gone);
            offer(&queue, &anchor_slot, record(&anchor, 0, 1));
            queue.take(Duration::ZERO).unwrap().finish();
            // 2,000 live definitions with one refusal each: more than the trailer's 64 KiB.
            let live: Vec<(Arc<CompactPlan>, PlanSlot)> = (0..2000)
                .map(|index| {
                    let plan = plan_in(&format!("l{index}"));
                    let slot = registered(&queue, &plan);
                    refuse(&plan, &slot);
                    (plan, slot)
                })
                .collect();
            let live_epochs: HashSet<u64> = live.iter().map(|(plan, _)| epoch(plan)).collect();
            let kept: HashSet<u64> = retired_epochs[44..].iter().copied().collect();
            let mut seen_live = HashSet::new();
            for value in 1..5 {
                offer(&queue, &anchor_slot, record(&anchor, value, 1));
                let batch = queue.take(Duration::ZERO).unwrap();
                let (reasons, counters, _) = trailer(&batch);
                assert_eq!(reasons["record_too_large"], 2300);
                let epochs: HashSet<u64> = counters.iter().map(|counter| counter.1).collect();
                // Every kept retired definition, and none of the dropped ones.
                assert!(kept.is_subset(&epochs));
                assert!(retired_epochs[..44]
                    .iter()
                    .all(|gone| !epochs.contains(gone)));
                assert_eq!(batch.carried.iter().copied().collect::<HashSet<_>>(), kept);
                // Some live definitions, not all: the rest wait their turn.
                let carried: HashSet<u64> = epochs.intersection(&live_epochs).copied().collect();
                assert!(!carried.is_empty() && carried.len() < live_epochs.len());
                seen_live.extend(carried);
                // Not acknowledged: the retired stay for the next batch.
                batch.finish();
            }
            assert_eq!(
                seen_live, live_epochs,
                "every live definition is carried in turn"
            );
            drop(live);
        }

        /// A rebuilt record: its event name, severity number and string-valued attributes.
        type HealthRow = (String, i32, Vec<(String, String)>);

        #[test]
        fn health_records_travel_under_the_built_ins_and_rebuild_with_the_stream_id() {
            use crate::event_compact::BuiltinValue as V;
            use opentelemetry_proto::tonic::{
                collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value as Any,
            };
            use prost::Message;
            use struct_observation_codec::format2::health;
            let queue = roomy(8);
            let resource = queue.compact_resource();
            let condition = Arc::new(CompactPlan::builtin(health::condition(), resource).unwrap());
            let representative =
                Arc::new(CompactPlan::builtin(health::representative_id(), resource).unwrap());
            let condition_slot = registered(&queue, &condition);
            let representative_slot = registered(&queue, &representative);
            let record = |plan: &Arc<CompactPlan>, values: &[V<'_>]| {
                plan.builtin_record(values).expect("a record")
            };
            offer(
                &queue,
                &condition_slot,
                record(
                    &condition,
                    &[
                        V::Str(""),
                        V::Str("owner:o1"),
                        V::Str("expired"),
                        V::Str("expired"),
                        V::Int(3),
                        V::Int(0),
                    ],
                ),
            );
            offer(
                &queue,
                &representative_slot,
                record(
                    &representative,
                    &[V::Str("owner:o1"), V::Int(3), V::Str("obs-9")],
                ),
            );
            offer(
                &queue,
                &condition_slot,
                record(
                    &condition,
                    &[
                        V::Str("obs-1"),
                        V::Str("binding:obs-1:baseline"),
                        V::Str("incompatible"),
                        V::Str("parameter_not_found"),
                        V::Int(4),
                        V::Int(2),
                    ],
                ),
            );
            // A value its field can't hold, or a string past the bound, makes no record.
            assert!(condition.builtin_record(&[V::Int(1)]).is_none());
            let long = "k".repeat(4097);
            assert!(representative
                .builtin_record(&[V::Str(&long), V::Int(1), V::Str("o")])
                .is_none());
            assert!(representative
                .builtin_record(&[V::Int(1), V::Int(1), V::Str("o")])
                .is_none());
            let batch = queue.take(Duration::ZERO).unwrap();
            let raw = raw(&batch);
            // No lookup: the built-ins are known to the rebuild, as to the consumer.
            let rebuilt = crate::event_compact::rebuild_batch(&raw, &|_| None).unwrap();
            assert_eq!(rebuilt.record_count, 3);
            let stream: String = rebuilt
                .stream_id
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let request = ExportLogsServiceRequest::decode(rebuilt.otlp.as_slice()).unwrap();
            let rows: Vec<HealthRow> = request
                .resource_logs
                .iter()
                .flat_map(|logs| &logs.scope_logs)
                .flat_map(|scope| &scope.log_records)
                .map(|record| {
                    // Every record has its own event ID, derived from the batch's seed.
                    assert!(record
                        .attributes
                        .iter()
                        .any(|attribute| attribute.key == "log.record.uid"));
                    let attributes = record
                        .attributes
                        .iter()
                        .filter(|attribute| attribute.key != "log.record.uid")
                        .map(|attribute| {
                            let value =
                                match attribute.value.as_ref().and_then(|v| v.value.as_ref()) {
                                    Some(Any::StringValue(text)) => text.clone(),
                                    Some(Any::IntValue(number)) => number.to_string(),
                                    other => format!("{other:?}"),
                                };
                            (attribute.key.clone(), value)
                        })
                        .collect();
                    (
                        record.event_name.clone(),
                        record.severity_number,
                        attributes,
                    )
                })
                .collect();
            let pairs = |items: &[(&str, &str)]| -> Vec<(String, String)> {
                items
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                    .collect()
            };
            assert_eq!(
                rows,
                [
                    (
                        "struct.observations.health".to_string(),
                        9, // INFO: an expired condition
                        pairs(&[
                            ("struct.observations.observation_id", ""),
                            ("struct.observations.condition_key", "owner:o1"),
                            ("struct.observations.reason", "expired"),
                            ("struct.observations.code", "expired"),
                            ("struct.observations.process_sequence", "3"),
                            ("struct.observations.overflow_count", "0"),
                            ("struct.observations.stream_id", &stream),
                        ]),
                    ),
                    (
                        "struct.observations.health.representative_id".to_string(),
                        9,
                        pairs(&[
                            ("struct.observations.condition_key", "owner:o1"),
                            ("struct.observations.process_sequence", "3"),
                            ("struct.observations.observation_id", "obs-9"),
                            ("struct.observations.stream_id", &stream),
                        ]),
                    ),
                    (
                        "struct.observations.health".to_string(),
                        13, // WARN
                        pairs(&[
                            ("struct.observations.observation_id", "obs-1"),
                            (
                                "struct.observations.condition_key",
                                "binding:obs-1:baseline"
                            ),
                            ("struct.observations.reason", "incompatible"),
                            ("struct.observations.code", "parameter_not_found"),
                            ("struct.observations.process_sequence", "4"),
                            ("struct.observations.overflow_count", "2"),
                            ("struct.observations.stream_id", &stream),
                        ]),
                    ),
                ]
            );
            batch.finish();
        }

        #[test]
        fn every_batch_has_a_fresh_seed_one_stream_and_the_next_sequence() {
            let queue = roomy(1);
            let plan = plan();
            let slot = registered(&queue, &plan);
            let mut seen = Vec::new();
            for value in 0..4 {
                offer(&queue, &slot, record(&plan, value, 1));
                let batch = queue.take(Duration::ZERO).unwrap();
                let built = batch.body.clone();
                assert!(batch.claim());
                assert_eq!(batch.body, built);
                seen.push(identity(&batch));
                batch.finish();
            }
            let streams: HashSet<_> = seen.iter().map(|s| s.0).collect();
            let seeds: HashSet<_> = seen.iter().map(|s| s.2).collect();
            assert_eq!(streams.len(), 1);
            assert_eq!(seeds.len(), 4);
            assert!(!seeds.contains(&seen[0].0));
            assert_eq!(seen.iter().map(|s| s.1).collect::<Vec<_>>(), [0, 1, 2, 3]);
            assert_eq!(queue.stats()["batches"], 4);
            assert_eq!(queue.stats()["admitted"], 4);
            // Another queue, as a forked worker's fresh owner has, draws its own stream.
            let other = roomy(1);
            let other_slot = registered(&other, &plan);
            offer(&other, &other_slot, record(&plan, 9, 1));
            let batch = other.take(Duration::ZERO).unwrap();
            assert!(!streams.contains(&identity(&batch).0));
            batch.finish();
        }

        #[test]
        fn a_compact_record_is_charged_its_ring_footprint() {
            let queue = roomy(8);
            let plan = plan();
            let slot = registered(&queue, &plan);
            let record = record(&plan, 1, 1);
            let expected = charge_of(record.encoded_len());
            offer(&queue, &slot, record);
            assert_eq!(queue.stats()["outstanding_bytes"], expected);
            assert!(expected < 128, "{expected}");
            let batch = queue.take(Duration::ZERO).unwrap();
            assert_eq!(batch.charge, expected);
            batch.finish();
            assert_eq!(queue.stats()["outstanding_bytes"], 0);
        }

        #[test]
        fn records_a_full_batch_leaves_out_stay_in_the_ring_in_order() {
            let queue = roomy(4096);
            let plan = plan();
            let slot = registered(&queue, &plan);
            for value in 0..400 {
                offer(&queue, &slot, big_record(&plan, value));
            }
            let reserved = queue.stats()["outstanding_bytes"];
            let target = queue.mark().unwrap();
            let first = queue.take(Duration::ZERO).unwrap();
            // 400 records of 4 kB pass the format's 1 MiB batch: the lease holds what fit, and
            // the rest never left the ring.
            assert!(first.count > 200 && first.count < 400, "{}", first.count);
            assert_eq!(identity(&first).3, first.count);
            let stats = queue.stats();
            assert_eq!(stats["queued_records"], 400 - first.count);
            assert_eq!(stats["outstanding_records"], 400);
            assert_eq!(stats["outstanding_bytes"], reserved);
            assert_eq!(stats["in_flight_batches"], 1);
            let second = queue.take(Duration::ZERO).unwrap();
            assert_eq!(first.count + second.count, 400);
            assert_eq!(second.first, first.first + charge_of_records(&first));
            assert_eq!((identity(&first).1, identity(&second).1), (0, 1));
            // Both batches together hold every record once, in the order captured.
            let mut values = counts(&first);
            values.extend(counts(&second));
            assert_eq!(values, (0..400).collect::<Vec<i64>>());
            assert!(first.claim() && second.claim());
            first.finish();
            assert!(!queue.wait(target, Duration::ZERO));
            second.finish();
            assert!(queue.wait(target, Duration::ZERO));
            assert_eq!(queue.stats()["outstanding_bytes"], 0);
            assert_eq!(queue.stats()["encode_failed"], 0);
            assert!(queue.budget.refusal(10_000, 1 << 26).is_none());
        }

        #[test]
        fn two_readers_keep_record_order_and_sequences_without_gaps() {
            let queue = roomy(4096);
            let plan = plan();
            let slot = registered(&queue, &plan);
            for value in 0..400 {
                offer(&queue, &slot, big_record(&plan, value));
            }
            let target = queue.mark().unwrap();
            let delivered = AtomicUsize::new(0);
            let batches = Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        while delivered.load(Ordering::Acquire) < 400 {
                            let Some(batch) = queue.take(Duration::from_millis(20)) else {
                                continue;
                            };
                            assert!(batch.claim());
                            batches.lock().unwrap().push((
                                identity(&batch).1,
                                batch.first,
                                batch.count,
                            ));
                            delivered.fetch_add(batch.count, Ordering::AcqRel);
                            batch.finish();
                        }
                    });
                }
                assert!(queue.wait(target, Duration::from_secs(60)));
                // A flush marked before returns only once every record was delivered.
                assert_eq!(delivered.load(Ordering::Acquire), 400);
            });
            let stats = queue.stats();
            assert_eq!(
                (stats["outstanding_records"], stats["encode_failed"]),
                (0, 0)
            );
            assert!(queue.budget.refusal(10_000, 1 << 26).is_none());
            let mut batches = batches.into_inner().unwrap();
            batches.sort_unstable();
            assert!(batches.len() >= 2, "{batches:?}");
            // Sequence order is ring order, with no gap.
            let mut last = None;
            for (index, (sequence, first, _)) in batches.iter().enumerate() {
                assert_eq!(*sequence, index as u64, "{batches:?}");
                assert!(last.is_none_or(|last| *first > last), "{batches:?}");
                last = Some(*first);
            }
            assert_eq!(batches.iter().map(|b| b.2).sum::<usize>(), 400);
        }

        #[test]
        fn a_batch_names_at_most_ingests_bound_of_distinct_definitions() {
            let offers: Vec<_> = (0..40).map(large_offer).collect();
            let allowance = EncodingAllowance::new(usize::MAX);
            let definitions: HashMap<[u8; 32], Arc<EncodingDefinition>> = offers
                .iter()
                .map(|(_, _, definition)| (definition.encoding_id(), definition.clone()))
                .collect();
            let queue = roomy(4096);
            let plans: Vec<_> = offers
                .into_iter()
                .map(|(plan, bytes, _)| {
                    let plan = allowance.admit(plan, bytes).unwrap();
                    let slot = registered(&queue, &plan);
                    (plan, slot)
                })
                .collect();
            for value in 0..120 {
                let (plan, slot) = &plans[value % 40];
                offer(&queue, slot, counted(plan, value as i64));
            }
            let (mut sequences, mut delivered) = (Vec::new(), Vec::new());
            while let Some(batch) = queue.take(Duration::ZERO) {
                assert!(batch.claim());
                let named = Mutex::new(HashSet::new());
                let decoded = crate::event_compact::rebuild_batch(&raw(&batch), &|id| {
                    named.lock().unwrap().insert(*id);
                    definitions.get(id).cloned()
                })
                .expect("every batch decodes");
                let named_bytes: usize = named
                    .into_inner()
                    .unwrap()
                    .iter()
                    .map(|id| definitions[id].canonical_bytes().len())
                    .sum();
                assert!(named_bytes <= MAX_BATCH_DEFINITION_BYTES, "{named_bytes}");
                assert_eq!(decoded.record_count, batch.count);
                sequences.push(decoded.sequence);
                let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice()).unwrap();
                for record in &request.resource_logs[0].scope_logs[0].log_records {
                    let count = record.attributes.iter().find(|a| a.key == "count").unwrap();
                    let Some(any_value::Value::IntValue(v)) =
                        count.value.as_ref().and_then(|v| v.value.as_ref())
                    else {
                        panic!("count is an integer");
                    };
                    delivered.push(*v);
                }
                batch.finish();
            }
            assert_eq!(delivered, (0..120).collect::<Vec<i64>>());
            assert!(sequences.len() >= 3, "{sequences:?}");
            assert_eq!(sequences, (0..sequences.len() as u64).collect::<Vec<_>>());
        }

        #[test]
        fn a_retired_plan_keeps_its_room_until_its_last_queued_record_is_gone() {
            // Delivery is slow: nothing is taken while the snapshot is replaced 800 times. Each
            // replacement registers a 60 kB definition, captures three events and unregisters.
            const MAX: usize = 8 * 1024 * 1024;
            let allowance = EncodingAllowance::new(MAX);
            let queue = roomy(4096);
            let (mut admitted, mut refused, mut size) = (0usize, 0usize, 0usize);
            for index in 0..800 {
                let (plan, bytes, _) = large_offer(index);
                size = bytes;
                let Some(plan) = allowance.admit(plan, bytes) else {
                    refused += 1;
                    continue;
                };
                admitted += 1;
                let slot = registered(&queue, &plan);
                for value in 0..3 {
                    offer(&queue, &slot, counted(&plan, value));
                }
                // Unregistered: the binding and its slot go. The ring's plan table holds the
                // plan until its records leave.
                drop(slot);
                drop(plan);
                assert!(allowance.held() <= MAX);
            }
            assert_eq!(admitted, MAX / size);
            assert_eq!(refused, 800 - admitted);
            assert_eq!(allowance.held(), admitted * size);
            assert_eq!(queue.stats()["queued_records"], admitted * 3);
            // One batch leaves: the plans only its records held give their room back, before
            // the lease is even settled.
            let batch = queue.take(Duration::ZERO).expect("a batch");
            let after_one = allowance.held();
            assert!(after_one < admitted * size && after_one > 0, "{after_one}");
            assert_eq!((admitted * size - after_one) % size, 0);
            batch.finish();
            drop(batch);
            while let Some(batch) = queue.take(Duration::ZERO) {
                batch.finish();
            }
            assert_eq!(allowance.held(), 0);
            // A live binding's plan is never freed, however far the reader gets.
            let (plan, bytes, _) = large_offer(900);
            let plan = allowance.admit(plan, bytes).unwrap();
            let slot = registered(&queue, &plan);
            drop(plan);
            offer(&queue, &slot, counted(slot.plan(), 1));
            queue.take(Duration::ZERO).unwrap().finish();
            assert_eq!(allowance.held(), size);
            // Its slot is reused after it is freed; the queue's own drop frees the rest.
            drop(slot);
            drop(queue);
            assert_eq!(allowance.held(), 0);
        }

        #[test]
        fn a_plan_retired_while_the_ring_is_idle_is_freed_by_the_next_look() {
            let allowance = EncodingAllowance::new(1 << 20);
            let (plan, bytes, _) = large_offer(1);
            let plan = allowance.admit(plan, bytes).unwrap();
            let queue = roomy(8);
            let slot = registered(&queue, &plan);
            drop(plan);
            offer(&queue, &slot, counted(slot.plan(), 1));
            queue.take(Duration::ZERO).unwrap().finish();
            // The binding goes after its records left: nothing will build a batch again.
            drop(slot);
            assert_eq!(allowance.held(), bytes);
            assert!(queue.take(Duration::ZERO).is_none());
            assert_eq!(allowance.held(), 0);
            assert_eq!(queue.compact.retiring.load(Ordering::Acquire), 0);
            // And its slot is reused by the next registration.
            let (again, bytes, _) = large_offer(2);
            let again = registered(&queue, &allowance.admit(again, bytes).unwrap());
            assert_eq!(again.slot(), 0);
        }

        #[test]
        fn shutdown_returns_the_share_of_a_plan_only_queued_records_held() {
            let allowance = EncodingAllowance::new(1 << 20);
            let (plan, bytes, _) = large_offer(3);
            let queue = roomy(8);
            let slot = registered(&queue, &allowance.admit(plan, bytes).unwrap());
            offer(&queue, &slot, counted(slot.plan(), 1));
            drop(slot);
            assert_eq!(allowance.held(), bytes);
            queue.close();
            queue.abandon();
            assert_eq!(allowance.held(), 0);
            assert_eq!(queue.stats()["shutdown_abandoned"], 1);
        }

        #[test]
        fn with_no_seed_queued_records_fail_one_by_one_and_compact_stops() {
            let queue = roomy(8);
            let plan = plan();
            let slot = registered(&queue, &plan);
            offer(&queue, &slot, record(&plan, 1, 1));
            offer(&queue, &slot, record(&plan, 2, 1));
            let target = queue.mark().unwrap();
            queue.compact.no_seed.store(true, Ordering::Relaxed);
            assert!(!queue.compact_off());
            assert!(queue.take(Duration::ZERO).is_none());
            assert!(queue.take(Duration::ZERO).is_none());
            assert!(queue.compact_off());
            assert_eq!(queue.compact_off_reason(), Some("no_seed"));
            let stats = queue.stats();
            assert_eq!((stats["encode_failed"], stats["queued_records"]), (2, 0));
            assert_eq!(stats["disabled"], 1);
            assert_eq!(stats["batches"], 0);
            assert!(queue.wait(target, Duration::ZERO));
            assert!(queue.budget.refusal(10_000, 1 << 26).is_none());
        }

        #[test]
        fn records_left_when_random_bytes_return_are_still_sent() {
            let queue = roomy(1);
            let plan = plan();
            let slot = registered(&queue, &plan);
            offer(&queue, &slot, record(&plan, 1, 1));
            offer(&queue, &slot, record(&plan, 2, 1));
            let target = queue.mark().unwrap();
            queue.compact.no_seed.store(true, Ordering::Relaxed);
            assert!(queue.take(Duration::ZERO).is_none());
            queue.compact.no_seed.store(false, Ordering::Relaxed);
            // Compact stays off for new events, but the record still queued goes in a batch.
            let batch = queue
                .take(Duration::ZERO)
                .expect("the queued record's batch");
            assert!(batch.claim());
            batch.finish();
            assert!(queue.compact_off());
            let stats = queue.stats();
            assert_eq!((stats["encode_failed"], stats["batches"]), (1, 1));
            assert!(queue.wait(target, Duration::ZERO));
        }

        #[test]
        fn flush_and_shutdown_cover_compact_records_like_any_other() {
            let queue = roomy(1);
            let plan = plan();
            let slot = registered(&queue, &plan);
            offer(&queue, &slot, record(&plan, 1, 1));
            let target = queue.mark().unwrap();
            assert!(!queue.wait(target, Duration::ZERO));
            let batch = queue.take(Duration::ZERO).unwrap();
            assert!(batch.claim());
            assert!(!queue.wait(target, Duration::ZERO));
            batch.finish();
            assert!(queue.wait(target, Duration::ZERO));
            // Queued and unclaimed compact work is abandoned and released at shutdown.
            offer(&queue, &slot, record(&plan, 2, 1));
            let unclaimed = queue.take(Duration::ZERO).unwrap();
            offer(&queue, &slot, record(&plan, 3, 1));
            queue.close();
            queue.abandon();
            assert_eq!(queue.stats()["shutdown_abandoned"], 2);
            assert_eq!(queue.stats()["outstanding_records"], 0);
            assert!(queue.budget.refusal(10_000, 1 << 26).is_none());
            assert!(!unclaimed.claim());
            assert!(matches!(
                queue.offer_compact(&record(&plan, 4, 1), slot.slot(), &plan),
                Offered::Handled
            ));
            assert_eq!(queue.stats()["after_shutdown"], 1);
        }

        /// Offers a span record until admitted, as `offer` does an event's.
        fn offer_span(queue: &EventQueue, bytes: &[u8], creator: &CompactPlan) {
            for _ in 0..1000 {
                let before = queue.admitted.load(Ordering::Relaxed);
                assert!(matches!(
                    queue.offer_span(bytes, creator).0,
                    Offered::Handled
                ));
                if queue.admitted.load(Ordering::Relaxed) > before {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("never admitted: {:?}", queue.stats());
        }

        /// A plan's own count of refusals for one reason.
        fn counted_for(plan: &CompactPlan, cause: &str) -> u64 {
            let reason = CAUSES.iter().position(|c| *c == cause).unwrap();
            plan.counters.get().expect("registered").snapshot()[reason]
        }

        #[test]
        fn a_span_record_travels_in_ring_order_with_events_naming_each_plan_by_slot() {
            use struct_observation_codec::format2::{decode_event, decode_span, parse, RecordKind};
            let queue = roomy(4096);
            let event_plan = plan();
            let (creator, update) = (span_plan(SPAN_CREATOR), span_plan(SPAN_UPDATE));
            let event_slot = registered(&queue, &event_plan);
            let creator_slot = registered(&queue, &creator);
            let update_slot = registered(&queue, &update);
            let (job, retries) = (SafeValue::Str("job-1".into()), SafeValue::Int(1));
            let first = contribution(&creator, 3, None, &[("job.id", Ok(&job))]);
            let second = contribution(&update, 4, None, &[("retries", Ok(&retries))]);
            let span = span_bytes(
                0x42,
                "",
                &[
                    (creator_slot.slot(), 0, &first),
                    (update_slot.slot(), 0, &second),
                ],
            );
            offer(&queue, &event_slot, record(&event_plan, 1, 1));
            offer_span(&queue, &span, &creator);
            offer(&queue, &event_slot, record(&event_plan, 2, 1));
            let batch = queue.take(Duration::ZERO).unwrap();
            assert_eq!(batch.count, 3);
            let raw = raw(&batch);
            let parsed = parse(&raw).unwrap();
            assert_eq!(
                parsed.records.iter().map(|r| r.kind).collect::<Vec<_>>(),
                [RecordKind::Event, RecordKind::Span, RecordKind::Event]
            );
            let decoded = decode_span(&parsed, parsed.records[1].body).unwrap();
            assert_eq!(decoded.trace_id, 0x42u128.to_be_bytes());
            assert_eq!(decoded.contributions.len(), 2);
            for (contribution, plan, revision) in decoded
                .contributions
                .iter()
                .zip([(&creator, 3), (&update, 4)])
                .map(|(c, (p, r))| (c, p, r))
            {
                let entry = &parsed.entries[contribution.slot as usize];
                assert_eq!(entry.encoding_id, plan.encoding_id());
                assert_eq!(entry.binding.publication_revision, revision);
            }
            let event = decode_event(&parsed, parsed.records[2].body).unwrap();
            assert_eq!(
                parsed.entries[event.slot as usize].encoding_id,
                event_plan.encoding_id()
            );
            batch.finish();
            let stats = queue.stats();
            assert_eq!((stats["outstanding_bytes"], stats["encode_failed"]), (0, 0));
        }

        #[test]
        fn a_span_naming_a_freed_plan_leaves_the_ring_unencodable_and_what_follows_is_sent() {
            let queue = roomy(4096);
            let event_plan = plan();
            let event_slot = registered(&queue, &event_plan);
            let gone = span_plan(SPAN_UPDATE);
            let gone_slot = registered(&queue, &gone);
            let named = gone_slot.slot();
            let values = contribution(&gone, 1, None, &[]);
            drop(gone_slot);
            // Nothing queued names it, so the next look frees its slot.
            assert!(queue.take(Duration::ZERO).is_none());
            assert_eq!(queue.compact.retiring.load(Ordering::Acquire), 0);
            offer_span(
                &queue,
                &span_bytes(0x42, "", &[(named, 0, &values)]),
                &event_plan,
            );
            offer(&queue, &event_slot, record(&event_plan, 7, 1));
            let target = queue.mark().unwrap();
            // The span is the first record and can never be encoded: it leaves alone, counted.
            assert!(queue.take(Duration::ZERO).is_none());
            let stats = queue.stats();
            assert_eq!((stats["encode_failed"], stats["queued_records"]), (1, 1));
            let batch = queue.take(Duration::ZERO).expect("the event after it");
            assert_eq!(counts(&batch), [7]);
            batch.finish();
            assert!(queue.wait(target, Duration::ZERO));
            assert!(queue.budget.refusal(10_000, 1 << 26).is_none());
        }

        #[test]
        fn a_span_offer_refuses_at_once_and_counts_against_the_creators_definition() {
            let job = SafeValue::Str("job-1".into());
            // Over the record limit, and bytes that are not a span record.
            let queue = small_records();
            let creator = span_plan(SPAN_CREATOR);
            let slot = registered(&queue, &creator);
            let values = contribution(&creator, 1, None, &[("job.id", Ok(&job))]);
            let large = span_bytes(0x42, &"m".repeat(2000), &[(slot.slot(), 0, &values)]);
            assert!(matches!(
                queue.offer_span(&large, &creator).0,
                Offered::Handled
            ));
            assert!(matches!(
                queue.offer_span(&[0; 32], &creator).0,
                Offered::Handled
            ));
            let stats = queue.stats();
            assert_eq!(
                (stats["record_too_large"], stats["snapshot_failed"]),
                (1, 1)
            );
            assert_eq!(counted_for(&creator, "record_too_large"), 1);
            assert_eq!(counted_for(&creator, "snapshot_failed"), 1);
            // After shutdown.
            queue.close();
            let small = span_bytes(0x42, "", &[(slot.slot(), 0, &values)]);
            assert!(matches!(
                queue.offer_span(&small, &creator).0,
                Offered::Handled
            ));
            assert_eq!(queue.stats()["after_shutdown"], 1);
            assert_eq!(counted_for(&creator, "after_shutdown"), 1);
            assert_eq!(queue.stats()["admitted"], 0);

            // A shared budget with room for one record.
            let budget = Arc::new(Budget::new(1, 1 << 26));
            let queue = EventQueue::new_compact(
                budget,
                Limits {
                    record_bytes: 65536,
                    batch_records: 8,
                    batch_bytes: 1 << 25,
                    delay: Duration::ZERO,
                },
                crate::event_compact::tests::resource(),
                Arc::new(AtomicU64::new(0)),
                crate::testing::host_reasons,
            )
            .unwrap();
            let creator = span_plan(SPAN_CREATOR);
            let slot = registered(&queue, &creator);
            let small = span_bytes(0x42, "", &[(slot.slot(), 0, &values)]);
            offer_span(&queue, &small, &creator);
            assert!(matches!(
                queue.offer_span(&small, &creator).0,
                Offered::Handled
            ));
            assert_eq!(queue.stats()["queue_full"], 1);
            assert_eq!(counted_for(&creator, "queue_full"), 1);
            // The admitted one is delivered and gives its charge back.
            let batch = queue.take(Duration::ZERO).unwrap();
            assert_eq!(batch.count, 1);
            batch.finish();
            assert_eq!(queue.stats()["outstanding_bytes"], 0);
        }
    }
}
