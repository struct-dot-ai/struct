//! The table of invocations that started and haven't finished. Active and cleanup-pending
//! entries share one allowance, so stopping and re-enabling can't build up uncounted state.
//!
//! The first of a terminal callback and a stop to take the lock decides the outcome. If the
//! terminal wins, its evidence stands. If the stop wins, the operation closes incomplete,
//! with no later reads and no completed duration. A stop also reaches an invocation that has
//! reserved a slot but not committed, so a start in progress can't slip past it.
//!
//! The lock is only ever held for Rust bookkeeping, never across a call into Python. Metadata
//! leaves the table by value or clone, so nothing the adapter stores in `M` is dropped under
//! the lock, where a Python destructor could run. `M`'s `Clone` runs under the lock, so it
//! must be something like an `Arc`: it can't run Python, and it can't panic.

#![forbid(unsafe_code)]

use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::admission::{AdmissionRefusal, CountByteBudget};
use crate::limits::TrackingLimits;
use crate::value::StartSlots;

/// Shared by every table, so a table built after a fork can't reissue a serial the old table
/// handed out, and a child's copy of the counter only moves forward from the parent's.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

/// A process-local handle. `serial` is never reissued, so a stale handle can't reach a slot
/// that has since been reused, or an entry in another table.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InvocationId {
    index: u32,
    serial: u64,
}

impl InvocationId {
    pub fn serial(self) -> u64 {
        self.serial
    }
}

/// Whether a stopped invocation still needs bookkeeping once its span has been closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupObligation {
    /// Nothing is left to do, so a stop frees the slot immediately.
    None,
    /// Context must be restored in the execution that owns it, so the slot stays occupied
    /// until [`InvocationTable::finish_cleanup`].
    ContextRestore,
}

struct Active<M> {
    serial: u64,
    meta: M,
    slots: StartSlots,
    started_ns: u64,
    obligation: CleanupObligation,
    /// Bytes charged for this entry beyond its fixed size.
    value_bytes: usize,
    meta_bytes: usize,
}

enum Slot<M> {
    Free,
    Reserved {
        meta: M,
        stopped: bool,
    },
    Active(Active<M>),
    AwaitingCleanup {
        serial: u64,
        meta: M,
        meta_bytes: usize,
    },
}

struct Inner<M> {
    slots: Vec<Slot<M>>,
    free: Vec<u32>,
    budget: CountByteBudget,
    active: usize,
    awaiting_cleanup: usize,
    admitted_total: u64,
    refused_count_total: u64,
    refused_bytes_total: u64,
    refused_stopped_total: u64,
}

/// Why [`Reservation::commit`] didn't admit an invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitRefusal {
    /// The saved values don't fit in the byte allowance.
    Bytes,
    /// A stop matched this invocation before it committed. The stop came first, so the caller
    /// undoes whatever it set up since reserving, with the metadata this returns.
    Stopped,
}

/// Point-in-time counts for health reporting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrackingSnapshot {
    pub entries: usize,
    pub bytes: usize,
    pub active: usize,
    pub awaiting_cleanup: usize,
    pub admitted_total: u64,
    pub refused_count_total: u64,
    pub refused_bytes_total: u64,
    pub refused_stopped_total: u64,
    /// Slots ever allocated. Finished slots are reused, so this never exceeds `max_entries`.
    pub slots_allocated: usize,
}

/// The evidence a terminal callback gets when it wins.
#[derive(Debug)]
pub struct Completed<M> {
    pub meta: M,
    pub slots: StartSlots,
    pub started_ns: u64,
}

/// What a terminal callback may do.
#[derive(Debug)]
pub enum TerminalOutcome<M> {
    /// The terminal won: read the end phase and emit. The slot is free.
    Completed(Completed<M>),
    /// A stop won: restore context with `meta` and emit nothing. The slot is free.
    StoppedFirst(M),
    /// Already finished, or a handle from before this table.
    Stale,
}

/// One invocation closed by [`InvocationTable::stop_where`].
#[derive(Debug)]
pub struct Stopped<M> {
    pub id: InvocationId,
    pub meta: M,
    /// True when the slot stays occupied until [`InvocationTable::finish_cleanup`].
    pub cleanup_retained: bool,
}

pub struct InvocationTable<M> {
    inner: Mutex<Inner<M>>,
}

impl<M> InvocationTable<M> {
    /// Fixed charge per entry. Metadata and saved values are charged on top.
    const ENTRY_BYTES: usize = size_of::<Slot<M>>();

    pub fn new(limits: TrackingLimits) -> Self {
        // `InvocationId` indexes slots with a u32, so more entries could never be addressed.
        let max_entries = limits.max_entries.min(u32::MAX as usize);
        Self {
            inner: Mutex::new(Inner {
                slots: Vec::new(),
                free: Vec::new(),
                budget: CountByteBudget::new(max_entries, limits.max_bytes),
                active: 0,
                awaiting_cleanup: 0,
                admitted_total: 0,
                refused_count_total: 0,
                refused_bytes_total: 0,
                refused_stopped_total: 0,
            }),
        }
    }

    // A panic can't leave the bookkeeping half-updated in a way that matters more than losing
    // capture altogether, and a poisoned lock must not take the host down with it.
    fn lock(&self) -> MutexGuard<'_, Inner<M>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a slot before anything is read, so a full table costs the caller no reads and a
    /// refused start isn't mistaken for a lost match. Dropping the reservation returns it.
    pub fn reserve(&self, meta: M) -> Result<Reservation<'_, M>, (AdmissionRefusal, M)> {
        let mut inner = self.lock();
        if let Err(refusal) = inner.budget.try_reserve(1, Self::ENTRY_BYTES) {
            inner.count_refusal(refusal);
            return Err((refusal, meta));
        }
        let index = match inner.free.pop() {
            Some(index) => index,
            None => {
                // The budget's count never exceeds u32::MAX entries, so this always fits.
                let index = u32::try_from(inner.slots.len()).unwrap_or(u32::MAX);
                inner.slots.push(Slot::Free);
                index
            }
        };
        inner.set(
            index,
            Slot::Reserved {
                meta,
                stopped: false,
            },
        );
        Ok(Reservation {
            table: self,
            index,
            live: true,
        })
    }

    /// A terminal callback. See [`TerminalOutcome`].
    pub fn complete(&self, id: InvocationId) -> TerminalOutcome<M> {
        let mut inner = self.lock();
        match inner.take_if_live(id) {
            Some(Slot::Active(entry)) => {
                inner.active = inner.active.saturating_sub(1);
                inner.release_slot(id.index, entry.charged());
                TerminalOutcome::Completed(Completed {
                    meta: entry.meta,
                    slots: entry.slots,
                    started_ns: entry.started_ns,
                })
            }
            Some(Slot::AwaitingCleanup {
                meta, meta_bytes, ..
            }) => {
                inner.awaiting_cleanup = inner.awaiting_cleanup.saturating_sub(1);
                inner.release_slot(id.index, meta_bytes);
                TerminalOutcome::StoppedFirst(meta)
            }
            _ => TerminalOutcome::Stale,
        }
    }

    /// Closes matching active invocations incomplete and releases their saved values at once.
    /// A matching reservation is marked instead, so its commit refuses; it isn't in the result,
    /// because its own callback handles it. The predicate runs under the lock, so it must be
    /// plain Rust.
    pub fn stop_where(&self, mut matches: impl FnMut(&M) -> bool) -> Vec<Stopped<M>>
    where
        M: Clone,
    {
        // Declared before the guard, so if `matches` panics this drops after the unlock.
        let mut stopped = Vec::new();
        let mut inner = self.lock();
        for position in 0..inner.slots.len() {
            let index = u32::try_from(position).unwrap_or(u32::MAX);
            if let Some(Slot::Reserved { meta, stopped }) = inner.slot_mut(index) {
                if matches(meta) {
                    *stopped = true;
                }
                continue;
            }
            let hit =
                matches!(inner.slot(index), Some(Slot::Active(entry)) if matches(&entry.meta));
            if !hit {
                continue;
            }
            let Some(Slot::Active(entry)) = inner.replace(index, Slot::Free) else {
                continue;
            };
            inner.active = inner.active.saturating_sub(1);
            let id = InvocationId {
                index,
                serial: entry.serial,
            };
            match entry.obligation {
                CleanupObligation::None => {
                    inner.release_slot(index, entry.charged());
                    stopped.push(Stopped {
                        id,
                        meta: entry.meta,
                        cleanup_retained: false,
                    });
                }
                CleanupObligation::ContextRestore => {
                    inner.budget.release(0, entry.value_bytes);
                    inner.awaiting_cleanup = inner.awaiting_cleanup.saturating_add(1);
                    stopped.push(Stopped {
                        id,
                        meta: entry.meta.clone(),
                        cleanup_retained: true,
                    });
                    inner.set(
                        index,
                        Slot::AwaitingCleanup {
                            serial: entry.serial,
                            meta: entry.meta,
                            meta_bytes: entry.meta_bytes,
                        },
                    );
                }
            }
        }
        stopped
    }

    /// Frees a stopped invocation's slot once its context work is done. A second call, or a
    /// call for an active invocation, changes nothing.
    pub fn finish_cleanup(&self, id: InvocationId) -> Option<M> {
        let mut inner = self.lock();
        if !matches!(inner.slot_for(id), Some(Slot::AwaitingCleanup { .. })) {
            return None;
        }
        match inner.take_if_live(id) {
            Some(Slot::AwaitingCleanup {
                meta, meta_bytes, ..
            }) => {
                inner.awaiting_cleanup = inner.awaiting_cleanup.saturating_sub(1);
                inner.release_slot(id.index, meta_bytes);
                Some(meta)
            }
            _ => None,
        }
    }

    /// Frees an invocation whose owner is gone, such as a coroutine that was collected. It
    /// returns the metadata and no evidence, because an abandoned operation didn't succeed.
    pub fn abandon(&self, id: InvocationId) -> Option<M> {
        match self.complete(id) {
            TerminalOutcome::Completed(completed) => Some(completed.meta),
            TerminalOutcome::StoppedFirst(meta) => Some(meta),
            TerminalOutcome::Stale => None,
        }
    }

    pub fn snapshot(&self) -> TrackingSnapshot {
        let inner = self.lock();
        TrackingSnapshot {
            entries: inner.budget.count(),
            bytes: inner.budget.bytes(),
            active: inner.active,
            awaiting_cleanup: inner.awaiting_cleanup,
            admitted_total: inner.admitted_total,
            refused_count_total: inner.refused_count_total,
            refused_bytes_total: inner.refused_bytes_total,
            refused_stopped_total: inner.refused_stopped_total,
            slots_allocated: inner.slots.len(),
        }
    }
}

impl<M> Active<M> {
    fn charged(&self) -> usize {
        self.value_bytes.saturating_add(self.meta_bytes)
    }
}

impl<M> Inner<M> {
    fn slot(&self, index: u32) -> Option<&Slot<M>> {
        self.slots.get(usize::try_from(index).ok()?)
    }

    fn slot_mut(&mut self, index: u32) -> Option<&mut Slot<M>> {
        self.slots.get_mut(usize::try_from(index).ok()?)
    }

    fn slot_for(&self, id: InvocationId) -> Option<&Slot<M>> {
        let slot = self.slot(id.index)?;
        let serial = match slot {
            Slot::Active(entry) => entry.serial,
            Slot::AwaitingCleanup { serial, .. } => *serial,
            Slot::Free | Slot::Reserved { .. } => return None,
        };
        (serial == id.serial).then_some(slot)
    }

    fn set(&mut self, index: u32, value: Slot<M>) {
        self.replace(index, value);
    }

    fn replace(&mut self, index: u32, value: Slot<M>) -> Option<Slot<M>> {
        let slot = self.slots.get_mut(usize::try_from(index).ok()?)?;
        Some(std::mem::replace(slot, value))
    }

    fn take_if_live(&mut self, id: InvocationId) -> Option<Slot<M>> {
        self.slot_for(id)?;
        self.replace(id.index, Slot::Free)
    }

    /// Frees a slot and returns its charge: the fixed entry size plus `extra_bytes`.
    fn release_slot(&mut self, index: u32, extra_bytes: usize) {
        self.budget.release(
            1,
            InvocationTable::<M>::ENTRY_BYTES.saturating_add(extra_bytes),
        );
        self.set(index, Slot::Free);
        self.free.push(index);
    }

    fn count_refusal(&mut self, refusal: AdmissionRefusal) {
        match refusal {
            AdmissionRefusal::Count => {
                self.refused_count_total = self.refused_count_total.saturating_add(1)
            }
            AdmissionRefusal::Bytes => {
                self.refused_bytes_total = self.refused_bytes_total.saturating_add(1)
            }
        }
    }
}

/// A held slot, charged for its fixed size until commit. Commit it with the saved values, or
/// drop it when the start condition filters the invocation.
///
/// The commit is what a stop orders against, so set up any span and context before calling it.
/// The metadata needs to reach them, for example an `Arc` holding a cell for the context token.
/// A refusal hands it back for undoing, and a stop after the commit finds them in place.
pub struct Reservation<'t, M> {
    table: &'t InvocationTable<M>,
    index: u32,
    live: bool,
}

impl<M> Reservation<'_, M> {
    /// Charges the saved values and metadata, then admits the invocation. Refusal returns the
    /// metadata and frees the slot.
    pub fn commit(
        mut self,
        slots: StartSlots,
        meta_bytes: usize,
        started_ns: u64,
        obligation: CleanupObligation,
    ) -> Result<InvocationId, (CommitRefusal, Option<M>)> {
        let value_bytes = slots.owned_bytes();
        let charge = value_bytes.saturating_add(meta_bytes);
        let mut inner = self.table.lock();
        self.live = false;
        let Some(Slot::Reserved { meta, stopped }) = inner.replace(self.index, Slot::Free) else {
            // A reservation owns its slot, so this is never expected.
            return Err((CommitRefusal::Stopped, None));
        };
        if stopped {
            inner.refused_stopped_total = inner.refused_stopped_total.saturating_add(1);
            inner.release_slot(self.index, 0);
            return Err((CommitRefusal::Stopped, Some(meta)));
        }
        if let Err(refusal) = inner.budget.try_reserve(0, charge) {
            inner.count_refusal(refusal);
            inner.release_slot(self.index, 0);
            return Err((CommitRefusal::Bytes, Some(meta)));
        }
        let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        inner.active = inner.active.saturating_add(1);
        inner.admitted_total = inner.admitted_total.saturating_add(1);
        inner.set(
            self.index,
            Slot::Active(Active {
                serial,
                meta,
                slots,
                started_ns,
                obligation,
                value_bytes,
                meta_bytes,
            }),
        );
        Ok(InvocationId {
            index: self.index,
            serial,
        })
    }
}

impl<M> Drop for Reservation<'_, M> {
    fn drop(&mut self) {
        if !self.live {
            return;
        }
        // Bound so its metadata is dropped after the lock is released.
        let _released = {
            let mut inner = self.table.lock();
            let slot = inner.replace(self.index, Slot::Free);
            inner.release_slot(self.index, 0);
            slot
        };
    }
}
