//! The segmented ring behind the compact Observation event queue.
//!
//! - **Producers** are captures. Every capture holds a [`OneWriter`] proof from its room check to
//!   its publish, so there is one producer at a time with no lock of the SDK's own: on CPython the
//!   interpreter lock, on Node the main thread, whose event loop runs one capture or controller
//!   tick at a time. A producer never waits: a record the ring has no room for is refused at once.
//! - **One reader** (the event queue's batcher) reads published records with acquire loads and
//!   advances `read` with a release store. It never blocks a producer.
//! - **The ring keeper**, a Rust thread named `struct-obs-ring`, pre-faults segments ahead of
//!   `write` and publishes how far they reach (`provisioned`), so a producer never takes a
//!   first-touch page fault, and returns the memory of segments nothing can still use. It never
//!   takes the interpreter lock. A build with no threads (WebAssembly) has no keeper: its ring is
//!   ordinary heap memory, already committed, and `provisioned` is raised to the whole window at
//!   start and whenever the reader hands bytes back.
//! - **The controller** lowers `provisioned` with the [`OneWriter`] proof held when the spare
//!   ahead of `write` has grown past the keeper's target, so that memory can be returned too.
//!
//! `write`, `published` and `read` are monotonic 64-bit byte counts; `provisioned` is an upper
//! bound the keeper raises and the controller lowers. A physical offset is a position modulo the
//! mapping's size. The invariant is
//! `read <= published <= write <= provisioned <= align_down(read, SEGMENT) + RING_BYTES`.
//! Everything is decided on positions, never on physical segments alone: once the ring wraps, one
//! physical segment can hold passed bytes of one lap and unread bytes of the next.

// With no threads (WebAssembly) there is no keeper, so its bookkeeping has no caller there.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, Thread};
#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};

/// Proof that the caller is the one writer of every Observation structure it is passed to: the
/// ring's one producer (no other capture, and no controller tick, can run between this caller's
/// room check and its publish), and the one caller of the metric tables' and output registry's
/// `*_as` methods.
///
/// # Safety
///
/// While a value of an implementing type exists, nothing else may call [`Ring::push`] or
/// [`Ring::retire`] on any ring, nor any `*_as` method of a `Metrics` or `MetricOutputs` the
/// proof is used with, from another thread or reentrantly. CPython constructs its token only in
/// its event-queue wrappers (`HeldQueue` in `struct-sdk-native`), whose callers hold the
/// interpreter lock throughout, the lock every CPython caller of the tables' unchecked methods
/// holds too. Node's proof is the main thread:
/// its WebAssembly core runs only there, with no threads, so its event loop runs one capture or
/// controller tick at a time. A proof must not be made anywhere that guarantee doesn't hold.
pub unsafe trait OneWriter: Copy {}

/// The mapping: 32 MiB of address space, reserved once, never taken from the heap.
#[cfg(not(target_family = "wasm"))]
pub const RING_BYTES: u64 = 32 << 20;
/// A WebAssembly build's ring is ordinary heap memory, committed for the life of the ring, so it
/// is smaller: 4 MiB.
#[cfg(target_family = "wasm")]
pub const RING_BYTES: u64 = 4 << 20;
/// The unit the keeper faults in and releases.
pub const SEGMENT: u64 = 256 << 10;
/// Every record, and every skip marker, starts with this header.
pub const HEADER: u64 = 16;
/// Records start on this alignment, so what is left before the end of the mapping is either
/// nothing or at least one header.
const ALIGN: u64 = 16;
/// The largest record, header included; a record may cross a segment boundary.
pub const MAX_RECORD: u64 = 64 << 10;
/// The spare the keeper keeps ahead of `write` when the ring is quiet.
pub const QUIET_SPARE: u64 = 1 << 20;
const SEGMENTS: usize = (RING_BYTES / SEGMENT) as usize;
const KIND_RECORD: u32 = 0;
const KIND_SKIP: u32 = 1;
#[cfg(not(target_family = "wasm"))]
const POLL_MIN: Duration = Duration::from_millis(10);
#[cfg(not(target_family = "wasm"))]
const POLL_MAX: Duration = Duration::from_secs(1);

/// Why a producer refused a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The record would pass the window over unread bytes: no provisioning could make room.
    Full,
    /// The record would pass `provisioned`, which the keeper has not raised far enough yet.
    Unprovisioned,
    /// Header and body over `MAX_RECORD`.
    TooLarge,
    /// A capture found another capture between its room check and its publish. Impossible while
    /// producers hold the [`OneWriter`] proof throughout; refused rather than trusted.
    Reentrant,
    /// The encoder did not fill the bytes it asked for. Nothing was published.
    Encode,
}

fn align_up(value: u64, to: u64) -> Option<u64> {
    let rest = value.checked_rem(to)?;
    if rest == 0 {
        Some(value)
    } else {
        value.checked_add(to.checked_sub(rest)?)
    }
}

/// Halfway from `from` to `to`, and never at or below `from` when `to` is above it.
fn midway(from: u64, to: u64) -> u64 {
    from.saturating_add(to.saturating_sub(from).div_ceil(2))
}

fn align_down(value: u64, to: u64) -> u64 {
    value.saturating_sub(value.checked_rem(to).unwrap_or(0))
}

fn physical(position: u64) -> u64 {
    position.checked_rem(RING_BYTES).unwrap_or(0)
}

fn segment_index(position: u64) -> usize {
    usize::try_from(physical(position).checked_div(SEGMENT).unwrap_or(0)).unwrap_or(0)
}

/// The reserved address range. Only `Ring` touches it, and only through the methods below.
struct Mapping {
    base: *mut u8,
    page: usize,
    /// The fork generation that reserved it. A forked child never has the mapping (it is excluded
    /// from fork), so it must never unmap the address range, which the child may have reused.
    generation: u64,
}

// SAFETY: the mapping is plain anonymous memory. Writers and readers coordinate through the
// ring's atomics; the pointer itself is never changed after reservation.
unsafe impl Send for Mapping {}
// SAFETY: as above; shared access is to disjoint byte ranges ordered by the ring's atomics.
unsafe impl Sync for Mapping {}

#[cfg(unix)]
impl Mapping {
    fn reserve() -> Option<Self> {
        let length = usize::try_from(RING_BYTES).ok()?;
        #[cfg(target_os = "linux")]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        // SAFETY: an anonymous private mapping at an address of the kernel's choosing; no file,
        // no existing memory is affected.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED || base.is_null() {
            return None;
        }
        // SAFETY: `sysconf` reads a constant of the running system.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|page| *page > 0 && length.checked_rem(*page) == Some(0))
            .unwrap_or(4096);
        let mapping = Self {
            base: base.cast(),
            page,
            generation: crate::generation::current(),
        };
        // A fork copies none of the ring: the parent's next write to a pre-faulted page is no
        // copy-on-write fault on a caller's thread, and the child never touches it (its fork
        // generation differs). On Linux the child gets the range wiped to zeros rather than left
        // out (`MADV_WIPEONFORK`, 4.14 and later), so a child made without the atfork handlers
        // (its generation unchanged) writes into zeroed memory instead of crashing; an older
        // kernel refuses it and the range is left out (`MADV_DONTFORK`). A first touch faults one
        // small page, and a release never splits a huge page. All advisory: a refusal leaves a
        // correct, if less frugal, ring.
        #[cfg(target_os = "linux")]
        // SAFETY: advice over the range this function just mapped.
        unsafe {
            if libc::madvise(base, length, libc::MADV_WIPEONFORK) != 0 {
                libc::madvise(base, length, libc::MADV_DONTFORK);
            }
            libc::madvise(base, length, libc::MADV_NOHUGEPAGE);
        }
        #[cfg(target_vendor = "apple")]
        // SAFETY: inheritance of the range this function just mapped.
        unsafe {
            libc::minherit(base, length, libc::VM_INHERIT_NONE);
        }
        Some(mapping)
    }

    fn at(&self, offset: u64) -> Option<*mut u8> {
        let offset = usize::try_from(offset).ok()?;
        if offset >= usize::try_from(RING_BYTES).ok()? {
            return None;
        }
        // SAFETY: `offset` is inside the mapping, checked above.
        Some(unsafe { self.base.add(offset) })
    }

    /// Touches every page of one segment, so later writes find them resident.
    fn fault_in(&self, segment: usize) {
        let Some(start) = u64::try_from(segment)
            .ok()
            .and_then(|s| s.checked_mul(SEGMENT))
        else {
            return;
        };
        #[cfg(target_vendor = "apple")]
        if let Some(address) = self.at(start) {
            // Tell the kernel the segment is in use again before touching it, so its accounting
            // counts the pages again after an earlier `MADV_FREE_REUSABLE`.
            // SAFETY: one whole segment inside the mapping.
            unsafe {
                libc::madvise(
                    address.cast(),
                    usize::try_from(SEGMENT).unwrap_or(0),
                    libc::MADV_FREE_REUSE,
                );
            }
        }
        let mut offset = 0_usize;
        let length = usize::try_from(SEGMENT).unwrap_or(0);
        while offset < length {
            if let Some(address) = u64::try_from(offset)
                .ok()
                .and_then(|o| start.checked_add(o))
                .and_then(|p| self.at(p))
            {
                // SAFETY: inside the mapping. The window rule guarantees no unread record lies in
                // this segment, so writing a zero byte changes nothing anyone reads.
                unsafe { std::ptr::write_volatile(address, 0) };
            }
            offset = offset.saturating_add(self.page);
        }
    }

    /// Returns one segment's memory to the system. The address range stays mapped.
    fn release(&self, segment: usize) {
        let Some(address) = u64::try_from(segment)
            .ok()
            .and_then(|s| s.checked_mul(SEGMENT))
            .and_then(|p| self.at(p))
        else {
            return;
        };
        let length = usize::try_from(SEGMENT).unwrap_or(0);
        #[cfg(target_os = "linux")]
        let advice = libc::MADV_DONTNEED;
        #[cfg(target_vendor = "apple")]
        let advice = libc::MADV_FREE_REUSABLE;
        #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
        let advice = libc::MADV_DONTNEED;
        // SAFETY: one whole segment inside the mapping, which nothing can still read (the window
        // rule) and no producer can write before the keeper faults it in again.
        unsafe {
            libc::madvise(address.cast(), length, advice);
        }
    }
}

#[cfg(unix)]
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.generation != crate::generation::current() {
            return;
        }
        if let Ok(length) = usize::try_from(RING_BYTES) {
            // SAFETY: the range this value reserved, in the process that reserved it. The last
            // owner of the ring is gone, so no producer, reader or keeper holds an address in it.
            unsafe {
                libc::munmap(self.base.cast(), length);
            }
        }
    }
}

/// A target with no `mmap` (WebAssembly): the ring is one heap allocation, committed and zeroed
/// when reserved, held for the ring's life. There is nothing to fault in or return, and no fork.
#[cfg(not(unix))]
impl Mapping {
    fn reserve() -> Option<Self> {
        let length = usize::try_from(RING_BYTES).ok()?;
        let memory: Box<[u8]> = vec![0_u8; length].into_boxed_slice();
        Some(Self {
            base: Box::into_raw(memory).cast::<u8>(),
            page: 4096,
            generation: crate::generation::current(),
        })
    }

    fn at(&self, offset: u64) -> Option<*mut u8> {
        let offset = usize::try_from(offset).ok()?;
        if offset >= usize::try_from(RING_BYTES).ok()? {
            return None;
        }
        // SAFETY: `offset` is inside the allocation, checked above.
        Some(unsafe { self.base.add(offset) })
    }

    fn fault_in(&self, _segment: usize) {}

    fn release(&self, _segment: usize) {}
}

#[cfg(not(unix))]
impl Drop for Mapping {
    fn drop(&mut self) {
        if let Ok(length) = usize::try_from(RING_BYTES) {
            let slice = std::ptr::slice_from_raw_parts_mut(self.base, length);
            // SAFETY: the allocation `reserve` leaked, with its length. The last owner of the ring
            // is gone, so no producer or reader holds an address in it.
            drop(unsafe { Box::from_raw(slice) });
        }
    }
}

/// The ring's one reader: the only way to read published records and hand their bytes back.
/// A ring gives out one (`Ring::reader`). A record borrows the reader, and `consume` takes it
/// mutably, so no record's bytes are still borrowed when they are handed back to producers.
pub struct RingReader {
    ring: Arc<Ring>,
}

impl RingReader {
    /// `read`, `published` and the records published so far.
    pub fn published(&self) -> (u64, u64, u64) {
        self.ring.published()
    }

    /// The published record at `position`, or `None` past the last or out of bounds.
    pub fn record(&self, position: u64, published: u64) -> Option<Record<'_>> {
        self.ring.record(position, published)
    }

    /// Hands the bytes before `position` back to producers.
    pub fn consume(&mut self, position: u64) {
        self.ring.consume(position);
    }
}

/// One published record, as the reader sees it.
pub struct Record<'a> {
    pub position: u64,
    /// The admission time the producer wrote, on the queue's monotonic clock.
    pub stamp: u64,
    pub body: &'a [u8],
    /// Where the next record (or skip marker) starts.
    pub next: u64,
}

/// Clears a flag when dropped, whatever the way out.
struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// A record's footprint in the ring: its header and body, rounded up to `ALIGN`. The queue charges
/// the shared budget by the same figure.
pub fn footprint(body: u64) -> Option<u64> {
    align_up(HEADER.checked_add(body)?, ALIGN)
}

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakePoint {
    Parking,
    BeforeClear,
    Cleared,
    BeforeArm,
    Armed,
    RecheckedDue,
    Waiting,
    Kick { already_pending: bool },
    Notified,
}

pub struct Ring {
    map: Mapping,
    /// Moved by the one producer, under the interpreter lock.
    write: AtomicU64,
    /// Released by the producer after a record's bytes are written; acquired by the reader.
    published: AtomicU64,
    /// Records published so far; counts only, for the reader's batch threshold.
    published_records: AtomicU64,
    /// Released by the reader after it has copied records out; acquired by the producer.
    read: AtomicU64,
    /// Raised only by the keeper, lowered only by the controller under the interpreter lock.
    provisioned: AtomicU64,
    /// The spare the keeper wants ahead of `write`, in bytes; the controller retires above it.
    spare_target: AtomicU64,
    /// A producer whose record ends at or past this position wakes the keeper once: half of what
    /// was left between `write` and `provisioned` is used. Always above `write` when set, so a
    /// ring whose window is full (nothing left to raise) wakes the keeper a bounded number of
    /// times, not once per record. Set by the keeper after each run, and by the controller when
    /// it lowers `provisioned`.
    kick_at: AtomicU64,
    /// Set by the producer that wakes the keeper; cleared by the keeper when it runs.
    kicked: AtomicBool,
    /// Bytes refused `queue_unprovisioned`: demand the keeper's rate must count, or a ring that
    /// refuses would look quiet to it.
    refused_bytes: AtomicU64,
    reserving: AtomicBool,
    /// Set once the one [`RingReader`] has been given out.
    reader_taken: AtomicBool,
    /// Rust delivery waiting for work: whether any sender sleeps in the batcher, and the
    /// earliest marks at which one of them wants waking (the ring became non-empty, or a full
    /// batch is ready). Captures never signal delivery; the keeper checks these on every run.
    reader_waiting: AtomicBool,
    reader_wake_bytes: AtomicU64,
    reader_wake_records: AtomicU64,
    reader_notify: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Other provisioning the keeper does on every run, off the caller: the metric tables' spare
    /// sets, grown indexes and frees. Set once; it never takes the interpreter lock.
    keeper_work: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    stop: AtomicBool,
    keeper: Mutex<Option<JoinHandle<()>>>,
    keeper_thread: std::sync::OnceLock<Thread>,
    #[cfg(feature = "test-support")]
    wake_probe: std::sync::OnceLock<Box<dyn Fn(WakePoint) + Send + Sync>>,
    /// Keeper bookkeeping exported in stats: segments faulted in and released, loop faults.
    faulted: AtomicUsize,
    released: AtomicUsize,
    keeper_faults: AtomicUsize,
    retired: AtomicUsize,
}

impl Ring {
    /// Reserves the mapping, faults in the quiet spare and starts the keeper. Runs on the thread
    /// that arms Observations, never a caller's. `None` if the mapping or the keeper thread can't
    /// be had; the caller treats that as a configuration that cannot arm.
    pub fn start() -> Option<Arc<Self>> {
        Self::start_with(true)
    }

    pub(crate) fn start_with(keeper: bool) -> Option<Arc<Self>> {
        let ring = Arc::new(Self {
            map: Mapping::reserve()?,
            write: AtomicU64::new(0),
            published: AtomicU64::new(0),
            published_records: AtomicU64::new(0),
            read: AtomicU64::new(0),
            provisioned: AtomicU64::new(0),
            spare_target: AtomicU64::new(QUIET_SPARE),
            kick_at: AtomicU64::new(QUIET_SPARE / 2),
            kicked: AtomicBool::new(false),
            refused_bytes: AtomicU64::new(0),
            reserving: AtomicBool::new(false),
            reader_taken: AtomicBool::new(false),
            reader_waiting: AtomicBool::new(false),
            reader_wake_bytes: AtomicU64::new(u64::MAX),
            reader_wake_records: AtomicU64::new(u64::MAX),
            reader_notify: std::sync::OnceLock::new(),
            keeper_work: std::sync::OnceLock::new(),
            stop: AtomicBool::new(false),
            keeper: Mutex::new(None),
            keeper_thread: std::sync::OnceLock::new(),
            #[cfg(feature = "test-support")]
            wake_probe: std::sync::OnceLock::new(),
            faulted: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            keeper_faults: AtomicUsize::new(0),
            retired: AtomicUsize::new(0),
        });
        ring.provision(keeper)
    }

    /// No threads: the memory is committed already, so the whole window is provisioned now, and
    /// again as the reader hands bytes back (`kick`).
    #[cfg(target_family = "wasm")]
    fn provision(self: Arc<Self>, _keeper: bool) -> Option<Arc<Self>> {
        self.raise(&mut [true; SEGMENTS], RING_BYTES);
        Some(self)
    }

    /// Faults in the quiet spare and, with `keeper`, starts the keeper thread.
    #[cfg(not(target_family = "wasm"))]
    fn provision(self: Arc<Self>, keeper: bool) -> Option<Arc<Self>> {
        let ring = self;
        let mut resident = [false; SEGMENTS];
        ring.raise(&mut resident, QUIET_SPARE);
        if !keeper {
            return Some(ring);
        }
        let keeper = Arc::clone(&ring);
        let handle = std::thread::Builder::new()
            .name("struct-obs-ring".into())
            .spawn(move || keeper.keep(resident))
            .ok()?;
        let _ = ring.keeper_thread.set(handle.thread().clone());
        if let Ok(mut slot) = ring.keeper.lock() {
            *slot = Some(handle);
        }
        Some(ring)
    }

    /// The ring's one reader, the first time it is asked for; `None` after.
    pub fn reader(self: &Arc<Self>) -> Option<RingReader> {
        if self.reader_taken.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(RingReader {
            ring: Arc::clone(self),
        })
    }

    /// Writes one record, encoded by `encode` into exactly `size` bytes, and publishes it. Called
    /// with the [`OneWriter`] proof held (on CPython, after every Python call the capture makes).
    /// Nothing here can release the lock or wait.
    pub fn push<W: OneWriter>(
        &self,
        _writer: W,
        size: usize,
        stamp: u64,
        encode: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(), Refusal> {
        let body = u64::try_from(size).map_err(|_| Refusal::TooLarge)?;
        // `MAX_RECORD` is a multiple of `ALIGN`, so the rounded footprint fits exactly when the
        // unrounded one does.
        let length = footprint(body).ok_or(Refusal::TooLarge)?;
        if length > MAX_RECORD {
            return Err(Refusal::TooLarge);
        }
        // Producers hold the one-writer proof, so only this thread could be inside already (a
        // capture made while encoding): plain loads and stores, no locked read-modify-write on
        // every capture.
        if self.reserving.load(Ordering::Relaxed) {
            return Err(Refusal::Reentrant);
        }
        self.reserving.store(true, Ordering::Relaxed);
        // Cleared on every way out, a panic inside `encode` included: left set, every later
        // capture would be refused as reentrant.
        let clear = ClearOnDrop(&self.reserving);
        let result = self.reserve_and_write(body, length, stamp, encode);
        drop(clear);
        result
    }

    fn reserve_and_write(
        &self,
        body: u64,
        length: u64,
        stamp: u64,
        encode: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(), Refusal> {
        let write = self.write.load(Ordering::Relaxed);
        let provisioned = self.provisioned.load(Ordering::Acquire);
        let to_end = RING_BYTES.saturating_sub(physical(write));
        let skip = if length > to_end { to_end } else { 0 };
        let end = write
            .checked_add(skip)
            .and_then(|p| p.checked_add(length))
            .ok_or(Refusal::Full)?;
        if end > provisioned {
            let window =
                align_down(self.read.load(Ordering::Acquire), SEGMENT).saturating_add(RING_BYTES);
            if end > window {
                return Err(Refusal::Full);
            }
            self.refused_bytes.fetch_add(length, Ordering::Relaxed);
            self.kick();
            return Err(Refusal::Unprovisioned);
        }
        let start = write.checked_add(skip).ok_or(Refusal::Full)?;
        let body_len = usize::try_from(body).map_err(|_| Refusal::TooLarge)?;
        let body_at = self
            .map
            .at(physical(start).checked_add(HEADER).ok_or(Refusal::Full)?)
            .ok_or(Refusal::Full)?;
        // SAFETY: `[start, end)` is below `provisioned`, so it lies inside the mapping (a record
        // never straddles its end: `skip` moved it to the start), its pages are faulted in, and the
        // window rule keeps every unread byte outside it. Only this producer writes there.
        let target = unsafe { std::slice::from_raw_parts_mut(body_at, body_len) };
        if !encode(target) {
            return Err(Refusal::Encode);
        }
        if skip > 0 {
            self.header(write, KIND_SKIP, skip.saturating_sub(HEADER), 0)?;
        }
        self.header(start, KIND_RECORD, body, stamp)?;
        self.write.store(end, Ordering::Relaxed);
        // One writer (the producer, holding the proof): a store, not a locked increment.
        let records = self
            .published_records
            .load(Ordering::Relaxed)
            .saturating_add(1);
        self.published_records.store(records, Ordering::Relaxed);
        self.published.store(end, Ordering::Release);
        if (!cfg!(target_family = "wasm") && self.crossed_reader_mark(write, end, records))
            || end >= self.kick_at.load(Ordering::Relaxed)
        {
            self.kick();
        }
        Ok(())
    }

    fn crossed_reader_mark(&self, write: u64, end: u64, records: u64) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        let bytes = self.reader_wake_bytes.load(Ordering::Relaxed);
        (write < bytes && end >= bytes)
            || records == self.reader_wake_records.load(Ordering::Relaxed)
    }

    /// Gives the keeper more work to do on every run. Only the first call takes effect.
    pub fn set_keeper_work(&self, work: Box<dyn Fn() + Send + Sync>) {
        let _ = self.keeper_work.set(work);
    }

    /// Wakes the keeper for work the controller asked for. Never called by a capture.
    pub fn wake_keeper(&self) {
        self.kick();
    }

    #[cfg(feature = "test-support")]
    pub fn probe_without_timed_polls(&self, probe: impl Fn(WakePoint) + Send + Sync + 'static) {
        let _ = self.wake_probe.set(Box::new(probe));
    }

    #[cfg(feature = "test-support")]
    pub fn probe(&self, point: WakePoint) {
        if let Some(probe) = self.wake_probe.get() {
            probe(point);
        }
    }

    /// Wakes a sender waiting in the batcher, for work that is not in the ring: a handed-over
    /// metric set. Never called by a capture.
    pub fn notify_reader(&self) {
        if self.reader_waiting.load(Ordering::SeqCst) {
            if let Some(notify) = self.reader_notify.get() {
                notify();
            }
        }
    }

    /// Wakes the keeper, at most once between its runs. A writer requests provisioning or
    /// crosses a sleeping reader's mark, never signalling delivery itself. With no keeper
    /// thread (WebAssembly), raises `provisioned` to the window in place: its memory is committed,
    /// so that is a few atomic updates.
    #[cfg(target_family = "wasm")]
    fn kick(&self) {
        self.raise(&mut [true; SEGMENTS], RING_BYTES);
        self.arm_kick();
    }

    #[cfg(not(target_family = "wasm"))]
    fn kick(&self) {
        #[cfg(feature = "test-support")]
        self.probe(WakePoint::Kick {
            already_pending: self.kicked.load(Ordering::Relaxed),
        });
        if !self.kicked.swap(true, Ordering::AcqRel) {
            if let Some(thread) = self.keeper_thread.get() {
                thread.unpark();
            }
        }
    }

    fn header(&self, position: u64, kind: u32, length: u64, stamp: u64) -> Result<(), Refusal> {
        let at = self.map.at(physical(position)).ok_or(Refusal::Full)?;
        let length = u32::try_from(length).map_err(|_| Refusal::TooLarge)?;
        let mut bytes = [0_u8; 16];
        let (head, tail) = bytes.split_at_mut(8);
        let (len_bytes, kind_bytes) = head.split_at_mut(4);
        len_bytes.copy_from_slice(&length.to_le_bytes());
        kind_bytes.copy_from_slice(&kind.to_le_bytes());
        tail.copy_from_slice(&stamp.to_le_bytes());
        // SAFETY: 16 bytes at a 16-aligned position below `provisioned`, inside the mapping and
        // outside every unread byte, as in `reserve_and_write`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len()) };
        Ok(())
    }

    /// The producer's write position. Every record written so far ends at or below it.
    pub fn written(&self) -> u64 {
        self.write.load(Ordering::Acquire)
    }

    /// The reader's view: `read`, `published` and the records published so far.
    pub fn published(&self) -> (u64, u64, u64) {
        (
            self.read.load(Ordering::Relaxed),
            self.published.load(Ordering::Acquire),
            self.published_records.load(Ordering::Relaxed),
        )
    }

    /// The published record at `position`, skipping a skip marker there. Reached through the one
    /// [`RingReader`]. Every bound is checked here, whatever the caller passes: `position` must lie
    /// in `[read, published)` as this ring itself has them, and the header and body inside the
    /// mapping. Within those bounds the bytes are published and no producer writes them until
    /// `read` passes them, which only the reader's `consume` does.
    fn record(&self, position: u64, published: u64) -> Option<Record<'_>> {
        let published = published.min(self.published.load(Ordering::Acquire));
        if position < self.read.load(Ordering::Acquire) {
            return None;
        }
        let mut at = position;
        loop {
            if at >= published {
                return None;
            }
            // The whole header published and inside the mapping, before any byte of it is read: a
            // producer may be writing just past `published`. A position in a record's middle reads
            // published bytes as a header, and is still bounded below.
            if at.checked_add(HEADER)? > published || physical(at).checked_add(HEADER)? > RING_BYTES
            {
                return None;
            }
            let head = self.map.at(physical(at))?;
            let mut bytes = [0_u8; 16];
            // SAFETY: a published header inside the mapping. The acquire load of `published`
            // orders the producer's writes before this read.
            unsafe { std::ptr::copy_nonoverlapping(head, bytes.as_mut_ptr(), bytes.len()) };
            let (head_bytes, stamp_bytes) = bytes.split_at(8);
            let (len_bytes, kind_bytes) = head_bytes.split_at(4);
            let length = u64::from(u32::from_le_bytes(len_bytes.try_into().ok()?));
            let kind = u32::from_le_bytes(kind_bytes.try_into().ok()?);
            let stamp = u64::from_le_bytes(stamp_bytes.try_into().ok()?);
            let span = align_up(HEADER.checked_add(length)?, ALIGN)?;
            if kind == KIND_SKIP {
                at = at.checked_add(span)?;
                continue;
            }
            let end = at.checked_add(span)?;
            if end > published
                || physical(at).checked_add(HEADER)?.checked_add(length)? > RING_BYTES
            {
                return None;
            }
            let body_at = self.map.at(physical(at).checked_add(HEADER)?)?;
            // SAFETY: the record's body, published and inside the mapping (records never straddle
            // its end). The producer never writes there again until `read` passes it.
            let body =
                unsafe { std::slice::from_raw_parts(body_at, usize::try_from(length).ok()?) };
            return Some(Record {
                position: at,
                stamp,
                body,
                next: end,
            });
        }
    }

    /// Hands the bytes before `position` back to producers. Reached through the one
    /// [`RingReader`], whose `&mut` borrow means no record it handed out is still borrowed.
    /// `position` is clamped to `[read, published]`, so `read` never moves back or past what was
    /// published.
    ///
    /// When `provisioned` had reached the window, nothing a producer does before its next refusal
    /// would wake the keeper, and that refusal would lose a record. So the reader wakes it, from
    /// the reader's thread (a Rust sender's), never a caller's.
    fn consume(&self, position: u64) {
        let before = self.read.load(Ordering::Relaxed);
        let position = position
            .max(before)
            .min(self.published.load(Ordering::Acquire));
        self.read.store(position, Ordering::Release);
        let window = align_down(before, SEGMENT).saturating_add(RING_BYTES);
        if self.provisioned.load(Ordering::Acquire) >= window {
            self.kick();
        }
    }

    /// Retires headroom: called by the controller with the [`OneWriter`] proof held, so no producer
    /// is between its room check and its write. Lowers `provisioned` to the keeper's target above
    /// `write` when it is at least one segment over it. The keeper then returns that memory.
    pub fn retire<W: OneWriter>(&self, _writer: W) {
        let write = self.write.load(Ordering::Relaxed);
        let provisioned = self.provisioned.load(Ordering::Acquire);
        let target = self.spare_target.load(Ordering::Relaxed);
        let Some(floor) = align_up(write, SEGMENT).and_then(|w| w.checked_add(target)) else {
            return;
        };
        if provisioned.saturating_sub(write) < target.saturating_add(SEGMENT)
            || floor >= provisioned
        {
            return;
        }
        if self
            .provisioned
            .compare_exchange(provisioned, floor, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.kick_at.store(midway(write, floor), Ordering::Relaxed);
            self.retired.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// How the keeper wakes Rust delivery: set once by the batcher that reads this ring.
    pub fn set_reader_notify(&self, notify: Box<dyn Fn() + Send + Sync>) {
        let _ = self.reader_notify.set(notify);
    }

    /// The marks the senders sleeping in the batcher wait for: wake them once `published`
    /// reaches the bytes or the published records reach the records. The batcher passes the
    /// earliest of every sleeping sender's own marks, and `None` once none sleeps. Called with
    /// the batcher's lock held; a sender rechecks the ring after arming and before it sleeps.
    /// The paired fences here and in `crossed_reader_mark` prevent the sender and publisher
    /// from both missing the other's update.
    pub fn set_reader_wake(&self, wake: Option<(u64, u64)>) {
        match wake {
            Some((bytes, records)) => {
                self.reader_wake_bytes.store(bytes, Ordering::SeqCst);
                self.reader_wake_records.store(records, Ordering::SeqCst);
                self.reader_waiting.store(true, Ordering::SeqCst);
                std::sync::atomic::fence(Ordering::SeqCst);
            }
            None => {
                self.reader_waiting.store(false, Ordering::SeqCst);
                self.reader_wake_bytes.store(u64::MAX, Ordering::SeqCst);
                self.reader_wake_records.store(u64::MAX, Ordering::SeqCst);
            }
        }
    }

    /// The keeper's check, on every run: level-triggered, so a wake-up it missed is made on its
    /// next run, at most one poll (1 s) later.
    fn wake_reader_if_due(&self) {
        if !self.reader_waiting.load(Ordering::SeqCst) {
            return;
        }
        let published = self.published.load(Ordering::SeqCst);
        let records = self.published_records.load(Ordering::SeqCst);
        if published >= self.reader_wake_bytes.load(Ordering::SeqCst)
            || records >= self.reader_wake_records.load(Ordering::SeqCst)
        {
            if let Some(notify) = self.reader_notify.get() {
                notify();
            }
        }
    }

    /// Stops the keeper. It exits within one poll; nothing waits for it.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.keeper_thread.get() {
            thread.unpark();
        }
    }

    pub fn stats(&self) -> [(&'static str, usize); 7] {
        let as_usize = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        let write = self.write.load(Ordering::Relaxed);
        let provisioned = self.provisioned.load(Ordering::Acquire);
        [
            (
                "ring_queued_bytes",
                as_usize(write.saturating_sub(self.read.load(Ordering::Acquire))),
            ),
            (
                "ring_spare_bytes",
                as_usize(provisioned.saturating_sub(write)),
            ),
            (
                "ring_spare_target",
                as_usize(self.spare_target.load(Ordering::Relaxed)),
            ),
            (
                "ring_segments_faulted",
                self.faulted.load(Ordering::Relaxed),
            ),
            (
                "ring_segments_released",
                self.released.load(Ordering::Relaxed),
            ),
            ("ring_retired", self.retired.load(Ordering::Relaxed)),
            (
                "ring_keeper_faults",
                self.keeper_faults.load(Ordering::Relaxed),
            ),
        ]
    }

    /// Raises `provisioned` toward `write + spare`, within the window, faulting in each segment
    /// before the release store that lets producers write to it.
    fn raise(&self, resident: &mut [bool; SEGMENTS], spare: u64) {
        let read = self.read.load(Ordering::Acquire);
        let window = align_down(read, SEGMENT).saturating_add(RING_BYTES);
        let write = self.write.load(Ordering::Relaxed);
        let current = self.provisioned.load(Ordering::Acquire);
        let goal = align_up(write.saturating_add(spare), SEGMENT)
            .unwrap_or(window)
            .min(window);
        if goal <= current {
            return;
        }
        // One segment at a time: each is published as soon as it is faulted in, so a writer that
        // is about to run out gains runway at once instead of waiting for the whole spare (about
        // 6 ms for 10 MiB, measured, which refused a burst's records meanwhile).
        let mut position = current;
        while position < goal {
            let segment = segment_index(position);
            if let Some(slot) = resident.get_mut(segment) {
                if !*slot {
                    self.map.fault_in(segment);
                    *slot = true;
                    self.faulted.fetch_add(1, Ordering::Relaxed);
                }
            }
            let next = position.saturating_add(SEGMENT);
            // A failed exchange means the controller lowered the bound meanwhile; the next poll
            // retries from the new value.
            if self
                .provisioned
                .compare_exchange(position, next, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            position = next;
        }
    }

    /// Sets the wake-up mark from the current bounds. If the controller lowered `provisioned`
    /// between the load and the store, the mark is set again from the lowered value, so a stale
    /// higher mark cannot survive a retire that raced it.
    fn arm_kick(&self) {
        let mut provisioned = self.provisioned.load(Ordering::Acquire);
        for _ in 0..2 {
            let write = self.write.load(Ordering::Relaxed);
            self.kick_at
                .store(midway(write, provisioned), Ordering::Relaxed);
            let now = self.provisioned.load(Ordering::Acquire);
            if now == provisioned {
                return;
            }
            provisioned = now;
        }
    }

    /// Returns every resident segment no position in `[align_down(read), provisioned)` maps to.
    fn release_outside(&self, resident: &mut [bool; SEGMENTS]) {
        // `provisioned` first: it can only be lowered by the controller or raised by this thread,
        // and `read` only advances, so this window can only be larger than the true one.
        let provisioned = self.provisioned.load(Ordering::Acquire);
        let low = align_down(self.read.load(Ordering::Acquire), SEGMENT);
        let mut keep = [false; SEGMENTS];
        let mut position = low;
        while position < provisioned {
            if let Some(slot) = keep.get_mut(segment_index(position)) {
                *slot = true;
            }
            position = position.saturating_add(SEGMENT);
        }
        for (segment, (is_resident, kept)) in resident.iter_mut().zip(keep).enumerate() {
            if *is_resident && !kept {
                self.map.release(segment);
                *is_resident = false;
                self.released.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn demand(&self) -> u64 {
        self.write
            .load(Ordering::Relaxed)
            .saturating_add(self.refused_bytes.load(Ordering::Relaxed))
    }

    #[cfg(not(target_family = "wasm"))]
    fn keep(self: Arc<Self>, mut resident: [bool; SEGMENTS]) {
        #[cfg(unix)]
        block_signals();
        let mut last_demand = self.demand();
        let mut last = Instant::now();
        while !self.stop.load(Ordering::Acquire)
            && self.map.generation == crate::generation::current()
        {
            // Acquire every coalesced kick before checking the marks. A later kick wakes the next run.
            self.kicked.swap(false, Ordering::AcqRel);
            #[cfg(feature = "test-support")]
            self.probe(WakePoint::Cleared);
            let outcome = crate::guard::contain(|| {
                let now = Instant::now();
                let demand = self.demand();
                let elapsed = now.saturating_duration_since(last).as_secs_f64().max(1e-6);
                // Bytes per second asked for since the last run, admitted or refused unprovisioned.
                let rate = (demand.saturating_sub(last_demand) as f64) / elapsed;
                last_demand = demand;
                last = now;
                // The spare: what the recent rate writes in two polls, at least the quiet minimum,
                // and never more than the mapping. The poll that follows is `spare / rate / 2`,
                // so under load it is the shortest one: the spare is two of those, not two of the
                // last poll's length, which after a quiet second would ask for the whole mapping
                // and fault 32 MiB in for one burst (measured: +27 MiB peak, +1.9 µs CPU a call).
                let wanted = (rate * POLL_MIN.as_secs_f64() * 2.0).min(RING_BYTES as f64) as u64;
                let spare = align_up(wanted.max(QUIET_SPARE), SEGMENT)
                    .unwrap_or(RING_BYTES)
                    .min(RING_BYTES);
                self.spare_target.store(spare, Ordering::Relaxed);
                self.raise(&mut resident, spare);
                self.release_outside(&mut resident);
                self.arm_kick();
                self.wake_reader_if_due();
                if let Some(work) = self.keeper_work.get() {
                    work();
                }
                // Wake before the spare can run out at the recent rate.
                let next = if rate > 0.0 {
                    Duration::try_from_secs_f64(spare as f64 / rate / 2.0).unwrap_or(POLL_MAX)
                } else {
                    POLL_MAX
                };
                next.clamp(POLL_MIN, POLL_MAX)
            });
            let poll = outcome.unwrap_or_else(|_| {
                self.keeper_faults.fetch_add(1, Ordering::Relaxed);
                POLL_MAX
            });
            #[cfg(feature = "test-support")]
            if let Some(probe) = self.wake_probe.get() {
                probe(WakePoint::Parking);
                loop {
                    std::thread::park();
                    if self.stop.load(Ordering::Acquire) || self.kicked.load(Ordering::Relaxed) {
                        break;
                    }
                }
                probe(WakePoint::BeforeClear);
                continue;
            }
            std::thread::park_timeout(poll);
        }
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.map.generation != crate::generation::current() {
            // A forked child frees a ring it inherited when the parent's Python owner is
            // collected there. The keeper thread, its parker and its join handle are the
            // parent's: dropping them would destroy the parker's semaphore on the child side of
            // fork, which libdispatch aborts on (macOS), and detach a thread the child doesn't
            // have. They are leaked instead. `get_mut` takes no lock a parent thread may have held.
            if let Some(thread) = self.keeper_thread.take() {
                std::mem::forget(thread);
            }
            if let Ok(handle) = self.keeper.get_mut() {
                if let Some(handle) = handle.take() {
                    std::mem::forget(handle);
                }
            }
        }
    }
}

/// The keeper takes no signal: CPython handles signals on its main thread, and a handler run on
/// this thread would interrupt pre-faulting for nothing.
#[cfg(unix)]
pub fn block_signals() {
    // SAFETY: `sigfillset` initialises the set; `pthread_sigmask` changes only this thread's mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut set);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests' one writer: each test drives its ring from its own thread only.
    #[derive(Clone, Copy)]
    struct TestWriter;

    // SAFETY: every ring here is pushed to and retired from one test's thread only.
    unsafe impl OneWriter for TestWriter {}

    /// A second proof, as another runtime's would be: the main thread's, beside the interpreter
    /// lock's.
    #[derive(Clone, Copy)]
    struct OtherWriter;

    // SAFETY: as `TestWriter`; the test that uses both writes from one thread, one at a time.
    unsafe impl OneWriter for OtherWriter {}

    #[test]
    fn the_reader_checks_every_bound_and_is_given_out_once() {
        let ring = Ring::start_with(false).unwrap();
        let mut reader = ring.reader().unwrap();
        assert!(ring.reader().is_none(), "one reader per ring");
        ring.push(TestWriter, 32, 1, |out| {
            out.fill(7);
            true
        })
        .unwrap();
        let (read, published, _) = reader.published();
        // Past what was published, a header straddling the mapping's end, or a forged bound: none.
        assert!(reader.record(RING_BYTES - 1, u64::MAX).is_none());
        assert!(reader.record(published, u64::MAX).is_none());
        // Nor any position whose header would reach past what was published.
        for back in 1..HEADER {
            assert!(
                reader.record(published - back, u64::MAX).is_none(),
                "{back}"
            );
        }
        let first = reader.record(read, u64::MAX).unwrap();
        assert_eq!((first.body.len(), first.next), (32, published));
        // Consuming past what was published stops at it; it never moves back.
        reader.consume(u64::MAX);
        assert_eq!(reader.published().0, published);
        reader.consume(0);
        assert_eq!(reader.published().0, published);
        assert!(
            reader.record(read, u64::MAX).is_none(),
            "consumed bytes are gone"
        );
        ring.stop();
    }

    #[test]
    fn the_ring_takes_any_one_writer_proof_and_keeps_one_order() {
        // The ring doesn't care which runtime proves it has one producer: records written under
        // either proof are read back in the order they were published, and either may retire.
        let ring = Ring::start_with(false).unwrap();
        for (index, fill) in [1_u8, 2, 3, 4].into_iter().enumerate() {
            let encode = |out: &mut [u8]| {
                out.fill(fill);
                true
            };
            let written = if index % 2 == 0 {
                ring.push(TestWriter, 32, u64::from(fill), encode)
            } else {
                ring.push(OtherWriter, 32, u64::from(fill), encode)
            };
            assert_eq!(written, Ok(()));
        }
        assert_eq!(
            drain(&ring),
            vec![(1, 32, 1), (2, 32, 2), (3, 32, 3), (4, 32, 4)]
        );
        ring.retire(OtherWriter);
        ring.retire(TestWriter);
        assert!(ring.provisioned.load(Ordering::Acquire) >= ring.written());
        // The flag a nested capture trips was cleared on every way out: the next push is admitted.
        assert_eq!(ring.push(OtherWriter, 16, 0, |_| true), Ok(()));
        ring.stop();
    }

    fn bytes(ring: &Ring, n: usize, fill: u8) -> Result<(), Refusal> {
        ring.push(TestWriter, n, 7, |out| {
            out.fill(fill);
            true
        })
    }

    fn drain(ring: &Ring) -> Vec<(u64, usize, u8)> {
        let (mut read, published, _) = ring.published();
        let mut out = Vec::new();
        while let Some(record) = ring.record(read, published) {
            out.push((record.stamp, record.body.len(), record.body[0]));
            read = record.next;
        }
        ring.consume(read);
        out
    }

    #[test]
    fn records_round_trip_and_wrap_with_a_skip_marker() {
        let ring = Ring::start_with(false).unwrap();
        // Fill most of a lap with 60 KiB records, draining as we go, so the writer reaches the
        // end of the mapping and wraps.
        let mut seen = 0;
        for i in 0..2000_u32 {
            let fill = (i % 251) as u8;
            loop {
                match bytes(&ring, 60 << 10, fill) {
                    Ok(()) => break,
                    Err(Refusal::Unprovisioned) => {
                        ring.raise(&mut [true; SEGMENTS], RING_BYTES);
                    }
                    Err(other) => panic!(
                        "{other:?} w={} r={} p={}",
                        ring.write.load(Ordering::Relaxed),
                        ring.read.load(Ordering::Relaxed),
                        ring.provisioned.load(Ordering::Relaxed)
                    ),
                }
            }
            for (stamp, len, first) in drain(&ring) {
                assert_eq!((stamp, len, first), (7, 60 << 10, fill));
                seen += 1;
            }
        }
        assert_eq!(seen, 2000);
        assert!(ring.write.load(Ordering::Relaxed) > 2 * RING_BYTES);
        ring.stop();
    }

    #[test]
    fn a_full_window_refuses_as_full_and_a_low_bound_as_unprovisioned() {
        let ring = Ring::start_with(false).unwrap();
        // Quiet spare only: 1 MiB provisioned.
        let mut admitted = 0_u64;
        loop {
            match bytes(&ring, 1000, 1) {
                Ok(()) => admitted += 1,
                Err(Refusal::Unprovisioned) => break,
                Err(other) => panic!("{other:?}"),
            }
        }
        assert!(admitted * 1008 <= QUIET_SPARE);
        // A refusal for want of provisioning wakes the keeper (the flag is cleared first: the
        // writes above already crossed the midway mark and set it).
        ring.kicked.store(false, Ordering::Relaxed);
        assert_eq!(bytes(&ring, 1000, 1), Err(Refusal::Unprovisioned));
        assert!(ring.kicked.load(Ordering::Relaxed));
        // Provision everything the window allows; nothing is read, so the ring fills.
        ring.raise(&mut [false; SEGMENTS], RING_BYTES);
        loop {
            match bytes(&ring, 1000, 1) {
                Ok(()) => admitted += 1,
                Err(Refusal::Full) => break,
                Err(other) => panic!("{other:?}"),
            }
        }
        assert!(admitted * 1024 > RING_BYTES - SEGMENT);
        assert_eq!(
            bytes(&ring, (MAX_RECORD - HEADER + 1) as usize, 0),
            Err(Refusal::TooLarge)
        );
        ring.stop();
    }

    #[test]
    fn retire_lowers_the_bound_and_never_below_write() {
        let ring = Ring::start_with(false).unwrap();
        ring.raise(&mut [false; SEGMENTS], 8 << 20);
        let before = ring.provisioned.load(Ordering::Acquire);
        assert!(before >= 8 << 20);
        // Unread records past the target: the bound must stay above them.
        for _ in 0..48 {
            bytes(&ring, 60_000, 1).unwrap();
        }
        let write = ring.write.load(Ordering::Relaxed);
        assert!(write > 2 * QUIET_SPARE);
        ring.retire(TestWriter);
        let after = ring.provisioned.load(Ordering::Acquire);
        assert_eq!(after, align_up(write, SEGMENT).unwrap() + QUIET_SPARE);
        assert!(after > write);
        // Already at the target: nothing to retire.
        ring.retire(TestWriter);
        assert_eq!(ring.provisioned.load(Ordering::Acquire), after);
        ring.stop();
    }

    #[test]
    fn release_keeps_every_segment_in_the_window() {
        let ring = Ring::start_with(false).unwrap();
        let mut resident = [true; SEGMENTS];
        ring.release_outside(&mut resident);
        // Window is [0, 1 MiB): 4 segments stay.
        assert_eq!(resident.iter().filter(|r| **r).count(), 4);
        assert!(resident[..4].iter().all(|r| *r));
        ring.stop();
    }

    #[test]
    fn a_nested_producer_is_refused() {
        let ring = Ring::start_with(false).unwrap();
        let mut inner = None;
        let outer = ring.push(TestWriter, 16, 0, |_| {
            inner = Some(ring.push(TestWriter, 16, 0, |_| true));
            true
        });
        assert_eq!(outer, Ok(()));
        assert_eq!(inner, Some(Err(Refusal::Reentrant)));
        ring.stop();
    }

    #[test]
    fn crossing_an_armed_record_or_byte_mark_kicks_the_keeper_once() {
        let size = footprint(32).unwrap();
        for marks in [
            (u64::MAX, 512),
            (512 * size, u64::MAX),
            (511 * size + 1, u64::MAX),
        ] {
            let ring = Ring::start_with(false).unwrap();
            ring.set_reader_wake(Some(marks));
            for _ in 0..511 {
                bytes(&ring, 32, 1).unwrap();
            }
            assert!(!ring.kicked.load(Ordering::Acquire));
            bytes(&ring, 32, 2).unwrap();
            assert!(ring.kicked.swap(false, Ordering::AcqRel), "{marks:?}");
            bytes(&ring, 32, 3).unwrap();
            assert!(!ring.kicked.load(Ordering::Acquire));
        }
    }

    #[test]
    fn only_current_reader_marks_kick_the_keeper() {
        let ring = Ring::start_with(false).unwrap();
        ring.set_reader_wake(Some((1, 1)));
        ring.set_reader_wake(None);
        bytes(&ring, 32, 1).unwrap();
        assert!(!ring.kicked.load(Ordering::Acquire));
        ring.set_reader_wake(Some((u64::MAX, 2)));
        assert_eq!(
            ring.push(TestWriter, 32, 0, |_| false),
            Err(Refusal::Encode)
        );
        assert!(!ring.kicked.load(Ordering::Acquire));
        bytes(&ring, 32, 2).unwrap();
        assert!(ring.kicked.load(Ordering::Acquire));
    }

    /// With the window full and nothing read, each keeper run halves what is left, so the writer
    /// wakes the keeper a bounded number of times before the ring is full, never once per record.
    #[test]
    fn a_full_window_wakes_the_keeper_a_bounded_number_of_times() {
        let ring = Ring::start_with(false).unwrap();
        ring.raise(&mut [false; SEGMENTS], RING_BYTES);
        let mut runs = 0;
        'fill: loop {
            ring.kicked.store(false, Ordering::Release);
            ring.arm_kick();
            runs += 1;
            assert!(runs < 40, "keeper woken {runs} times");
            loop {
                match bytes(&ring, 1000, 1) {
                    Ok(()) if ring.kicked.load(Ordering::Acquire) => break,
                    Ok(()) => {}
                    Err(Refusal::Full) => break 'fill,
                    Err(other) => panic!("{other:?}"),
                }
            }
        }
        assert!(ring.kick_at.load(Ordering::Relaxed) > QUIET_SPARE);
    }

    /// A reader that frees space in a full window wakes the keeper, so the next record is not
    /// refused for want of provisioning.
    #[test]
    fn a_reader_freeing_a_full_window_wakes_the_keeper() {
        let ring = Ring::start_with(false).unwrap();
        ring.raise(&mut [false; SEGMENTS], RING_BYTES);
        while bytes(&ring, 60 << 10, 1).is_ok() {}
        ring.kicked.store(false, Ordering::Release);
        drain(&ring);
        assert!(ring.kicked.load(Ordering::Acquire));
        // Below the window, a read wakes nobody.
        let quiet = Ring::start_with(false).unwrap();
        bytes(&quiet, 100, 1).unwrap();
        drain(&quiet);
        assert!(!quiet.kicked.load(Ordering::Acquire));
    }

    /// The keeper raises the bound on its own when a writer runs ahead of the quiet spare.
    #[test]
    fn the_keeper_provisions_ahead_of_a_writer() {
        let ring = Ring::start().unwrap();
        let started = Instant::now();
        let mut refused = 0;
        let mut written = 0_u64;
        while written < 4 * RING_BYTES && started.elapsed() < Duration::from_secs(20) {
            match bytes(&ring, 4000, 1) {
                Ok(()) => written += 4016,
                Err(Refusal::Unprovisioned) => {
                    refused += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(Refusal::Full) => {}
                Err(other) => panic!("{other:?}"),
            }
            drain(&ring);
        }
        assert!(
            written >= 4 * RING_BYTES,
            "wrote {written}, refused {refused}"
        );
        assert!(ring.faulted.load(Ordering::Relaxed) > SEGMENTS);
        assert!(ring.released.load(Ordering::Relaxed) > 0);
        ring.stop();
    }
}
