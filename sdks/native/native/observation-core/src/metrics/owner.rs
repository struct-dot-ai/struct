//! A native owner's (SDK instance's) metric tables and the three threads that touch them.
//!
//! Captures and the controller reach the active set one at a time and never reentrantly: on
//! CPython because both hold the interpreter lock, on Node because both run on the main thread
//! and pass its one-writer proof (`MainThread`, through the `*_as` methods). A capture's clock
//! callback must not reach these tables either. The CPython roles:
//!
//! - **Captures** add into the active set with the interpreter lock held and nothing else: no
//!   lock of the SDK's own, no allocation, no wait (`Metrics::add`).
//! - **The controller**, holding the interpreter lock on its once-a-second tick, installs grown
//!   storage the keeper prepared (a bounded number of entries per tick), asks for more, and every
//!   collection interval swaps the active set for the spare: one pointer swap, then a single-slot
//!   handoff to delivery. Because no add runs without the interpreter lock, the old set is
//!   quiescent the moment the controller holds it.
//! - **The ring keeper**, a Rust thread that never takes the interpreter lock, allocates: grown
//!   storage, the spare set and its arena, and frees what was replaced (`Metrics::provision`).
//! - **Delivery's batcher** takes handed-over sets one at a time, serialises them, clears them and
//!   gives them back to become the next spare (`take_collected`, `give_back`).
//!
//! `shared` is locked only by the controller, the keeper and the batcher, each for a few pointer
//! moves; never by a capture.

use std::cell::UnsafeCell;

use crate::event_ring::OneWriter;
use std::collections::hash_map::RandomState;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use struct_observation_codec::Value;

use super::table::{Added, Instrument, Num, Table, TableSet, TableStorage, ARENA_MAX};
use super::table::{ARENA_START, SERIES_LIMIT};

/// Instruments one native owner (SDK instance) can have installed at once, as today's Python
/// output limit.
pub const MAX_INSTRUMENTS: usize = 1_000;
/// Entries the controller migrates into grown storage per tick, across all instruments.
pub const MIGRATE_PER_TICK: usize = 4_096;
/// How often the controller swaps sets, as today's reader exports.
pub const COLLECTION_INTERVAL_NS: u64 = 60_000_000_000;

/// Counts the controller keeps about collection itself, read into self-metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Collection {
    pub collections: u64,
    pub skipped: u64,
    pub table_unprovisioned: u64,
    pub growth_installed: u64,
    pub growth_discarded: u64,
}

/// Grown storage the keeper prepared for one table of one set.
struct Prepared {
    set: u64,
    slot: usize,
    instrument: Arc<Instrument>,
    storage: TableStorage,
}

/// The controller asking the keeper for larger storage for one table of the active set.
struct Growth {
    set: u64,
    slot: usize,
    instrument: Arc<Instrument>,
    series: usize,
}

#[derive(Default)]
struct Shared {
    /// The installed instruments by slot, for the keeper to give the spare a table for each.
    plan: Vec<Option<Arc<Instrument>>>,
    /// The series each slot needed in the last interval, to size its next table.
    needed: Vec<usize>,
    /// The arena the last interval used, to size the next one.
    arena_used: usize,
    spare: Option<Box<TableSet>>,
    /// The single-slot handoff to delivery.
    collected: Option<Box<TableSet>>,
    /// Sets delivery cleared and gave back; the keeper checks them against the plan.
    returned: Vec<TableSet>,
    growth: Vec<Growth>,
    prepared: Vec<Prepared>,
    /// Storage replaced by growth, and sets or tables no longer needed: freed by the keeper.
    garbage: Garbage,
    next_set_id: u64,
}

/// What the keeper frees, off the caller and outside `shared`'s lock.
#[derive(Default)]
struct Garbage {
    storage: Vec<TableStorage>,
    tables: Vec<Table>,
    sets: Vec<TableSet>,
}

impl Garbage {
    fn is_empty(&self) -> bool {
        self.storage.is_empty() && self.tables.is_empty() && self.sets.is_empty()
    }
}

/// The active set. Only ever touched by the tables' one writer.
struct Active(UnsafeCell<Option<Box<TableSet>>>);

// SAFETY: every access is through `Metrics::with_active`, whose contract is serialized,
// non-reentrant access by the tables' one writer (CPython: the interpreter lock, the main
// interpreter only, so one holder at a time; Node: the main thread's one-writer proof), and no
// reference into the set outlives the accessor call that took it.
unsafe impl Sync for Active {}

/// A native owner's (SDK instance's) metric tables.
pub struct Metrics {
    active: Active,
    shared: Mutex<Shared>,
    hasher: RandomState,
    generation: u64,
    /// The controller's last swap, on the process's monotonic clock; 0 before the first.
    last_swap: AtomicU64,
    /// Swaps skipped, and instrument tables that could not be had: the trailer's owner-wide
    /// `metric_collection_skipped` and `metric_table_unprovisioned`.
    skipped: AtomicU64,
    table_unprovisioned: AtomicU64,
    /// Swaps done, so a removed instrument's slot is reused only after its table was handed over.
    swaps: AtomicU64,
    /// The controller's bookkeeping, kept beside the active set and touched only by the one
    /// writer (CPython: with the interpreter lock; Node: on the main thread).
    controller: UnsafeCell<Controller>,
}

// SAFETY: `controller` follows the same rule as `active`: only the controller, as the tables'
// one writer (CPython's interpreter lock or Node's one-writer proof), reads or writes it, and no
// reference survives the accessor call.
unsafe impl Sync for Metrics {}

#[derive(Default)]
struct Controller {
    plan: Vec<Option<Arc<Instrument>>>,
    sequence: u64,
    interval_started_mono: u64,
    collection: Collection,
    /// Growth the keeper is preparing, so a table is asked for once.
    pending: Vec<bool>,
}

impl Metrics {
    /// The tables, with an empty active set started now. Runs on the thread that arms
    /// Observations, never a caller's.
    pub fn new(generation: u64, now_unix: u64, now_mono: u64) -> Self {
        let hasher = RandomState::new();
        let mut active =
            TableSet::provision(0, MAX_INSTRUMENTS, ARENA_START, hasher.clone(), generation);
        active.start_ns = now_unix;
        let shared = Shared {
            plan: vec![None; MAX_INSTRUMENTS],
            needed: vec![0; MAX_INSTRUMENTS],
            next_set_id: 1,
            ..Shared::default()
        };
        Self {
            active: Active(UnsafeCell::new(Some(Box::new(active)))),
            shared: Mutex::new(shared),
            hasher,
            generation,
            last_swap: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            table_unprovisioned: AtomicU64::new(0),
            swaps: AtomicU64::new(0),
            controller: UnsafeCell::new(Controller {
                plan: vec![None; MAX_INSTRUMENTS],
                pending: vec![false; MAX_INSTRUMENTS],
                interval_started_mono: now_mono,
                ..Controller::default()
            }),
        }
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        // A poisoned lock means a panic was contained while it was held; its data is plain
        // pointers and counts, still consistent enough to carry on.
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// # Safety
    /// The caller is the tables' one writer for the whole call (CPython: the interpreter lock is
    /// held; Node: the main thread's one-writer proof), and `body` runs no Python and nothing that
    /// reaches another `with_active` or `with_controller`.
    unsafe fn with_active<R>(&self, body: impl FnOnce(&mut TableSet) -> R) -> Option<R> {
        // SAFETY: see the function contract.
        let active = unsafe { &mut *self.active.0.get() };
        active.as_deref_mut().map(body)
    }

    /// # Safety
    /// As `with_active`.
    unsafe fn with_controller<R>(&self, body: impl FnOnce(&mut Controller) -> R) -> R {
        // SAFETY: see the function contract.
        body(unsafe { &mut *self.controller.get() })
    }

    /// Adds one measurement on the caller's thread. Allocates nothing and never waits. A process
    /// that forked since these tables were made adds nothing: a child never writes its parent's
    /// tables.
    ///
    /// # Safety
    /// The caller is the tables' one writer for the whole call (CPython: the interpreter lock is
    /// held; Node: the main thread's one-writer proof), and `now` doesn't reach these tables.
    pub unsafe fn add(
        &self,
        slot: usize,
        key: &[Value<'_>],
        value: Num,
        now: impl FnOnce() -> u64,
    ) -> Added {
        if self.generation != crate::generation::current() {
            return Added::Invalid;
        }
        // SAFETY: the caller holds the interpreter lock; `add` runs no Python.
        unsafe { self.with_active(|set| set.add(slot, key, value, now)) }.unwrap_or(Added::Invalid)
    }

    /// Counts a measurement that added nothing (`invalid_measurement`): a value that is not a
    /// number or an attribute not captured as its type.
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: the interpreter lock; Node: the main thread).
    pub unsafe fn count_invalid(&self, slot: usize) {
        // SAFETY: the caller holds the interpreter lock; nothing here runs Python.
        unsafe {
            self.with_active(|set| {
                if let Some(table) = set.table_mut(slot) {
                    table.counts.invalid_measurement =
                        table.counts.invalid_measurement.saturating_add(1);
                }
            });
        }
    }

    /// The controller's monotonic time of its last swap, for the batch trailer's swap age.
    pub fn last_swap(&self) -> Option<u64> {
        Some(self.last_swap.load(Ordering::Relaxed)).filter(|swap| *swap != 0)
    }

    /// Installs `instrument` in `slot`, giving the active set and the spare an empty table for
    /// it, before any binding that adds to it is installed. The tables are the minimum size,
    /// allocated here on the controller, never on a caller. An instrument already in the slot is
    /// replaced: its series in the active set are dropped, and a set already handed to delivery
    /// keeps its own table.
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: the interpreter lock; Node: the main thread).
    pub unsafe fn install(&self, slot: usize, instrument: Arc<Instrument>) -> bool {
        if slot >= MAX_INSTRUMENTS {
            return false;
        }
        let fresh = || {
            Box::new(Table::new(
                Arc::clone(&instrument),
                TableStorage::provision(&instrument, 0),
            ))
        };
        // SAFETY: the interpreter lock is held; nothing below runs Python.
        let replaced = unsafe { self.with_active(|set| set.set_table(slot, fresh())) };
        let Some(Ok(replaced)) = replaced else {
            return false;
        };
        // SAFETY: as above.
        unsafe {
            self.with_controller(|controller| {
                if let Some(cell) = controller.plan.get_mut(slot) {
                    *cell = Some(Arc::clone(&instrument));
                }
                if let Some(pending) = controller.pending.get_mut(slot) {
                    *pending = false;
                }
            });
        }
        let mut shared = self.shared();
        if let Some(cell) = shared.plan.get_mut(slot) {
            *cell = Some(Arc::clone(&instrument));
        }
        if let Some(cell) = shared.needed.get_mut(slot) {
            *cell = 0;
        }
        if let Some(spare) = shared.spare.as_deref_mut() {
            if let Ok(Some(old)) = spare.set_table(slot, fresh()) {
                shared.garbage.tables.push(*old);
            }
        }
        if let Some(old) = replaced {
            shared.garbage.tables.push(*old);
        }
        // Growth asked for the replaced table is stale: its instrument no longer matches.
        true
    }

    /// Brings back the instrument in `slot` that `remove` took out of the plan since the last
    /// swap, keeping the active table and the interval it has gathered (so its series, gauge
    /// order and counts stay one table's). False when the active table is not that encoding's.
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: the interpreter lock; Node: the main thread).
    pub unsafe fn revive(&self, slot: usize, instrument: Arc<Instrument>) -> bool {
        // SAFETY: the interpreter lock is held; nothing below runs Python.
        let same = unsafe {
            self.with_active(|set| {
                set.table(slot)
                    .is_some_and(|table| table.instrument.encoding_id == instrument.encoding_id)
            })
        };
        if same != Some(true) {
            return false;
        }
        // SAFETY: as above.
        unsafe {
            self.with_controller(|controller| {
                if let Some(cell) = controller.plan.get_mut(slot) {
                    *cell = Some(Arc::clone(&instrument));
                }
            });
        }
        let mut shared = self.shared();
        if let Some(cell) = shared.plan.get_mut(slot) {
            *cell = Some(Arc::clone(&instrument));
        }
        if let Some(spare) = shared.spare.as_deref_mut() {
            let table = Box::new(Table::new(
                Arc::clone(&instrument),
                TableStorage::provision(&instrument, 0),
            ));
            if let Ok(Some(old)) = spare.set_table(slot, table) {
                shared.garbage.tables.push(*old);
            }
        }
        true
    }

    /// Removes the instrument in `slot` from the plan. Its table stays in the active set until
    /// the next swap, so the interval it has gathered is still sent, as today's instruments'
    /// are; it leaves the spare now, and the slot is not reused before that swap
    /// (`swaps_done`).
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: the interpreter lock; Node: the main thread).
    pub unsafe fn remove(&self, slot: usize) {
        // SAFETY: the interpreter lock is held; nothing below runs Python.
        unsafe {
            self.with_controller(|controller| {
                if let Some(cell) = controller.plan.get_mut(slot) {
                    *cell = None;
                }
            });
        }
        let mut shared = self.shared();
        if let Some(cell) = shared.plan.get_mut(slot) {
            *cell = None;
        }
        if let Some(table) = shared
            .spare
            .as_deref_mut()
            .and_then(|spare| spare.take_table(slot))
        {
            shared.garbage.tables.push(*table);
        }
    }

    /// How many swaps have handed a set over: a slot freed before the latest one is free.
    pub fn swaps_done(&self) -> u64 {
        self.swaps.load(Ordering::Relaxed)
    }

    /// The controller's tick, holding the interpreter lock. Installs prepared growth, asks for
    /// more, and swaps sets when an interval has passed (or `force`, at exit). Returns whether
    /// it asked the keeper for work, so the caller can wake it.
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: the interpreter lock; Node: the main thread).
    pub unsafe fn tick(&self, now_unix: u64, now_mono: u64, force: bool) -> Tick {
        let mut shared = self.shared();
        let mut tick = Tick::default();
        // SAFETY: the interpreter lock is held; nothing below runs Python. The two cells are
        // distinct, and neither closure reaches the other's accessor.
        unsafe {
            self.with_controller(|controller| {
                self.with_active(|active| {
                    Self::install_growth(controller, active, &mut shared);
                    tick.asked = Self::ask_growth(controller, active, &mut shared);
                });
                let due = now_mono.saturating_sub(controller.interval_started_mono)
                    >= COLLECTION_INTERVAL_NS;
                if due || force {
                    // The interpreter lock is held (this function's contract) and the active
                    // cell's closure above has returned, as `swap` requires.
                    tick.swapped = self.swap(controller, &mut shared, now_unix, now_mono);
                    tick.asked = true;
                }
            });
        }
        tick
    }

    fn install_growth(controller: &mut Controller, active: &mut TableSet, shared: &mut Shared) {
        let mut budget = MIGRATE_PER_TICK;
        let mut waiting = Vec::new();
        for prepared in shared.prepared.drain(..) {
            let current =
                active.id == prepared.set && active.has_table(prepared.slot, &prepared.instrument);
            if !current {
                if let Some(pending) = controller.pending.get_mut(prepared.slot) {
                    *pending = false;
                }
                controller.collection.growth_discarded =
                    controller.collection.growth_discarded.saturating_add(1);
                shared.garbage.storage.push(prepared.storage);
                continue;
            }
            let Some(table) = active.table_mut(prepared.slot) else {
                continue;
            };
            if table.len() > budget {
                waiting.push(prepared);
                continue;
            }
            budget = budget.saturating_sub(table.len());
            if let Some(pending) = controller.pending.get_mut(prepared.slot) {
                *pending = false;
            }
            match table.grow(prepared.storage) {
                Ok(old) => {
                    controller.collection.growth_installed =
                        controller.collection.growth_installed.saturating_add(1);
                    shared.garbage.storage.push(old);
                }
                Err(unused) => shared.garbage.storage.push(unused),
            }
        }
        shared.prepared = waiting;
    }

    /// Asks the keeper for larger storage for each table past a quarter of its slots (half of
    /// its entries), sized from how fast it gained series since the last tick, more than one
    /// doubling at a time when needed.
    fn ask_growth(controller: &mut Controller, active: &mut TableSet, shared: &mut Shared) -> bool {
        let mut asked = false;
        let set = active.id;
        for (slot, table) in active.tables_mut() {
            let gained = table.take_new_series();
            let len = table.len();
            let pending = controller.pending.get(slot).copied().unwrap_or(true);
            if pending || len >= SERIES_LIMIT || len.saturating_mul(4) < table.slots() {
                continue;
            }
            // Enough room for what it holds, plus several ticks at its recent rate, and at least
            // a doubling.
            let series = len
                .saturating_add(gained.saturating_mul(4))
                .max(len.saturating_mul(2));
            if TableStorage::slots_for(series) <= table.slots() {
                continue;
            }
            shared.growth.push(Growth {
                set,
                slot,
                instrument: Arc::clone(&table.instrument),
                series,
            });
            if let Some(cell) = controller.pending.get_mut(slot) {
                *cell = true;
            }
            asked = true;
        }
        asked
    }

    /// Swaps the active set for the spare and hands the old one to delivery. Skipped, and counted,
    /// when no spare is ready or the handoff slot is still full.
    ///
    /// # Safety
    /// The interpreter lock is held, and no other reference into the active cell is live.
    unsafe fn swap(
        &self,
        controller: &mut Controller,
        shared: &mut Shared,
        now_unix: u64,
        now_mono: u64,
    ) -> bool {
        if shared.collected.is_some() {
            controller.collection.skipped = controller.collection.skipped.saturating_add(1);
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Some(mut spare) = shared.spare.take() else {
            controller.collection.skipped = controller.collection.skipped.saturating_add(1);
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        // Every installed instrument must have its table in the set swapped in, and no other.
        for (slot, instrument) in controller.plan.iter().enumerate() {
            match instrument {
                Some(instrument) if !spare.has_table(slot, instrument) => {
                    let table = Box::new(Table::new(
                        Arc::clone(instrument),
                        TableStorage::provision(instrument, 0),
                    ));
                    match spare.set_table(slot, table) {
                        Ok(Some(old)) => shared.garbage.tables.push(*old),
                        Ok(None) => {}
                        Err(table) => {
                            shared.garbage.tables.push(*table);
                            controller.collection.table_unprovisioned =
                                controller.collection.table_unprovisioned.saturating_add(1);
                            self.table_unprovisioned.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                None => {
                    if let Some(old) = spare.take_table(slot) {
                        shared.garbage.tables.push(*old);
                    }
                }
                Some(_) => {}
            }
        }
        spare.start_ns = now_unix;
        // SAFETY: the controller holds the interpreter lock (`tick`'s contract), and this is the
        // only reference into the active cell.
        let active = unsafe { &mut *self.active.0.get() };
        let Some(mut old) = active.replace(spare) else {
            return false;
        };
        controller.sequence = controller.sequence.saturating_add(1);
        old.sequence = controller.sequence;
        old.end_ns = now_unix;
        for (slot, table) in old.tables() {
            if let Some(cell) = shared.needed.get_mut(slot) {
                *cell = table.len();
            }
        }
        shared.arena_used = old.arena().used();
        shared.collected = Some(old);
        controller.interval_started_mono = now_mono;
        controller.collection.collections = controller.collection.collections.saturating_add(1);
        // Growth asked for the old set is discarded when it arrives; the new set's tables are
        // sized from what the old ones needed.
        controller.pending.fill(false);
        self.last_swap.store(now_mono.max(1), Ordering::Relaxed);
        self.swaps.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// The controller's collection counts.
    ///
    /// # Safety
    /// The interpreter lock is held.
    #[cfg(test)]
    pub unsafe fn collection(&self) -> Collection {
        // SAFETY: see the function contract.
        unsafe { self.with_controller(|controller| controller.collection) }
    }

    /// The keeper's work, never holding the interpreter lock: prepares asked-for growth, makes
    /// sure a spare set is ready with a table for every installed instrument, and frees what was
    /// replaced. Allocation and freeing happen outside `shared`'s lock.
    pub fn provision(&self) {
        let (growth, returned, garbage, plan, needed, arena_used, need_spare, id) = {
            let mut shared = self.shared();
            let need_spare = shared.spare.is_none() && shared.returned.is_empty();
            let id = shared.next_set_id;
            if need_spare {
                shared.next_set_id = id.saturating_add(1);
            }
            (
                std::mem::take(&mut shared.growth),
                std::mem::take(&mut shared.returned),
                std::mem::take(&mut shared.garbage),
                shared.plan.clone(),
                shared.needed.clone(),
                shared.arena_used,
                need_spare,
                id,
            )
        };
        drop(garbage);
        let prepared: Vec<Prepared> = growth
            .into_iter()
            .map(|growth| Prepared {
                storage: TableStorage::provision(&growth.instrument, growth.series),
                set: growth.set,
                slot: growth.slot,
                instrument: growth.instrument,
            })
            .collect();
        let arena = arena_used
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(ARENA_MAX)
            .clamp(ARENA_START, ARENA_MAX);
        let mut spares: Vec<TableSet> = returned;
        if need_spare {
            spares.push(TableSet::provision(
                id,
                MAX_INSTRUMENTS,
                arena,
                self.hasher.clone(),
                self.generation,
            ));
        }
        let mut dropped = Vec::new();
        for set in &mut spares {
            // A returned set gets the room the last interval needed, as a new one would.
            set.ensure_arena(arena);
            Self::fit_to_plan(set, &plan, &needed, &mut dropped);
        }
        let mut shared = self.shared();
        shared.prepared.extend(prepared);
        for set in spares {
            // The plan may have changed while the lock was released; the controller checks the
            // spare again at the swap, so a stale table is never written.
            if shared.spare.is_none() {
                shared.spare = Some(Box::new(set));
            } else {
                shared.garbage.sets.push(set);
            }
        }
        shared.garbage.tables.extend(dropped);
    }

    /// Gives `set` a table, sized from last interval's need, for every instrument in `plan`, and
    /// takes out tables for instruments no longer in it.
    fn fit_to_plan(
        set: &mut TableSet,
        plan: &[Option<Arc<Instrument>>],
        needed: &[usize],
        dropped: &mut Vec<Table>,
    ) {
        for (slot, instrument) in plan.iter().enumerate() {
            match instrument {
                Some(instrument)
                    if !set.has_table(slot, instrument)
                        || set.table(slot).is_some_and(|table| {
                            table.slots()
                                < TableStorage::slots_for(needed.get(slot).copied().unwrap_or(0))
                        }) =>
                {
                    let series = needed.get(slot).copied().unwrap_or(0);
                    let table = Box::new(Table::new(
                        Arc::clone(instrument),
                        TableStorage::provision(instrument, series),
                    ));
                    match set.set_table(slot, table) {
                        Ok(Some(old)) => dropped.push(*old),
                        Ok(None) => {}
                        Err(table) => dropped.push(*table),
                    }
                }
                None => {
                    if let Some(old) = set.take_table(slot) {
                        dropped.push(*old);
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// Delivery's batcher takes the handed-over set, if one is waiting.
    pub fn take_collected(&self) -> Option<Box<TableSet>> {
        self.shared().collected.take()
    }

    /// Delivery's batcher gives a serialised set back. It is cleared here, off the caller, and
    /// the keeper makes it the next spare.
    pub fn give_back(&self, mut set: TableSet) {
        set.clear();
        let mut shared = self.shared();
        if set.generation == self.generation {
            shared.returned.push(set);
        } else {
            shared.garbage.sets.push(set);
        }
    }

    /// The series the active set holds, for counting an interval exit could not hand over.
    ///
    /// # Safety
    /// The caller is the tables' one writer (CPython: it holds the interpreter lock).
    pub unsafe fn active_series_unchecked(&self) -> usize {
        // SAFETY: per this function's contract; nothing here runs host code.
        unsafe { self.with_active(|set| set.series_count()) }.unwrap_or(0)
    }

    /// Swaps skipped and instrument tables not had, since the tables were made.
    pub fn process_counts(&self) -> (u64, u64) {
        (
            self.skipped.load(Ordering::Relaxed),
            self.table_unprovisioned.load(Ordering::Relaxed),
        )
    }

    /// Whether a collected set waits in the handoff slot for the batcher.
    pub fn has_collected(&self) -> bool {
        self.shared().collected.is_some()
    }

    /// Whether a swap now would hand a set over, not be skipped and counted.
    pub fn can_swap(&self) -> bool {
        let shared = self.shared();
        shared.collected.is_none() && shared.spare.is_some()
    }

    /// Whether the keeper has work: growth asked for, garbage to free, or no spare ready.
    pub fn wants_keeper(&self) -> bool {
        let shared = self.shared();
        !shared.growth.is_empty()
            || !shared.garbage.is_empty()
            || !shared.returned.is_empty()
            || shared.spare.is_none()
    }
}

impl Metrics {
    /// `add` for a caller holding the one-writer proof (Node's main thread). The time is a value
    /// read before the call: a clock closure would run caller code while the active table is
    /// borrowed, and could reenter these tables.
    pub fn add_as<W: OneWriter>(
        &self,
        _writer: W,
        slot: usize,
        key: &[Value<'_>],
        value: Num,
        now_unix: u64,
    ) -> Added {
        // SAFETY: the proof makes its holder the tables' one writer, and no caller code runs
        // while the tables are borrowed.
        unsafe { self.add(slot, key, value, || now_unix) }
    }

    /// `active_series_unchecked` for a caller holding the one-writer proof.
    pub fn active_series_as<W: OneWriter>(&self, _writer: W) -> usize {
        // SAFETY: the proof makes its holder the tables' one writer.
        unsafe { self.active_series_unchecked() }
    }

    /// `tick` for a caller holding the one-writer proof (Node: its main thread; CPython: the
    /// interpreter lock, through the event queue's metric tick), whose contract makes it the only
    /// caller of these tables' `*_as` methods.
    pub fn tick_as<W: OneWriter>(
        &self,
        _writer: W,
        now_unix: u64,
        now_mono: u64,
        force: bool,
    ) -> Tick {
        // SAFETY: the proof makes its holder the tables' one writer.
        unsafe { self.tick(now_unix, now_mono, force) }
    }
}

/// What a controller tick did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// The keeper has work: wake it.
    pub asked: bool,
    /// A set was handed to delivery: wake a sender.
    pub swapped: bool,
}
