//! One table set: a table per installed instrument, and the byte arena their new series' keys
//! go into.
//!
//! Every add runs with the interpreter lock held, from finding the series to updating it, so adds
//! from all threads are serialised in arrival order with no lock of the SDK's own. Nothing here
//! allocates, frees or grows on an add: a table's index, entries and histogram buckets, and the
//! set's arena, are provisioned off the caller (`TableStorage::provision`, by the ring keeper) and
//! installed by the controller. A new series that finds no room goes to the table's overflow
//! series, counted `series_unprovisioned`; one past the series limit, counted `series_limit`.

use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

use struct_observation_codec::Value;

/// Series per instrument per native metric owner (SDK instance; OpenTelemetry's default limit).
pub const SERIES_LIMIT: usize = 2_000;
/// The smallest index: 16 slots, so 8 entries at 50% load. A histogram starts here: each of its
/// series has a row of 160 bucket counts.
pub const MIN_SLOTS: usize = 16;
/// Where every other instrument starts: 64 slots, so 32 series before the keeper's first growth
/// (decided by the user on 2026-11-18, "all recommended confirmed"). Past 32 new series in the
/// first interval, the rest go to the overflow series until the keeper's growth is installed.
pub const START_SLOTS: usize = 64;
/// The largest index any instrument needs: its series limit at no more than 50% load.
pub const MAX_SLOTS: usize = 4_096;
/// A set's arena when nothing is known yet, and the most the keeper grows it to.
pub const ARENA_START: usize = 1 << 20;
pub const ARENA_MAX: usize = 8 << 20;

const TAG_INT: u8 = 0;
const TAG_FLOAT: u8 = 1;
const TAG_BOOL: u8 = 2;
const TAG_STR: u8 = 3;

/// The instrument kinds of SIL 0.1.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Counter,
    UpDownCounter,
    Gauge,
    Histogram,
}

impl Kind {
    /// Counters and histograms take only non-negative amounts.
    const fn nonnegative(self) -> bool {
        matches!(self, Self::Counter | Self::Histogram)
    }

    /// Delta for counters and histograms; cumulative for up-down counters and gauges, as today.
    pub const fn cumulative(self) -> bool {
        matches!(self, Self::UpDownCounter | Self::Gauge)
    }
}

/// What one instrument is, as its encoding defines it. Shared by every set's table for it, so a
/// set handed to delivery still names what its points are after the plan changes.
#[derive(Debug)]
pub struct Instrument {
    pub kind: Kind,
    /// Only controller reports, never application captures, write this instrument.
    pub self_metric: bool,
    /// The encoding the points are sent under.
    pub encoding_id: [u8; 32],
    /// Its definition, which a batch's entry names; `None` only in tests of the tables alone.
    pub definition: Option<Arc<struct_observation_codec::MetricDefinition>>,
    /// Which encoding fields are redacted: omitted from series keys and emitted as
    /// `FieldState::Redacted`. Empty when no field is redacted.
    pub masked: Box<[bool]>,
}

impl Instrument {
    fn buckets(&self) -> usize {
        match self.kind {
            Kind::Histogram => super::exponential::MAX_SIZE,
            _ => 0,
        }
    }

    /// The index a new table of this instrument starts with.
    fn start_slots(&self) -> usize {
        match self.kind {
            Kind::Histogram => MIN_SLOTS,
            _ => START_SLOTS,
        }
    }
}

/// A measurement or a sum, in Python's arithmetic: an integer until the first float.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    pub fn as_f64(self) -> f64 {
        match self {
            // Correctly rounded, as Python's `float(int)` is.
            Self::Int(value) => value as f64,
            Self::Float(value) => value,
        }
    }

    /// `self + other` as Python adds them, except that an integer sum that would leave 64 bits
    /// becomes the float of the exact sum (`overflowed` is set) instead of a big integer, which
    /// the wire's 64-bit integer could not carry.
    pub fn add(self, other: Self, overflowed: &mut bool) -> Self {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.checked_add(b).map_or_else(
                || {
                    *overflowed = true;
                    // Exact in 128 bits; rounded once, as Python's `float` of the big sum.
                    Self::Float(i128::from(a).wrapping_add(i128::from(b)) as f64)
                },
                Self::Int,
            ),
            (Self::Int(a), Self::Float(b)) => Self::Float(a as f64 + b),
            (Self::Float(a), Self::Int(b)) => Self::Float(a + b as f64),
            (Self::Float(a), Self::Float(b)) => Self::Float(a + b),
        }
    }

    fn negative(self) -> bool {
        match self {
            Self::Int(value) => value < 0,
            Self::Float(value) => value < 0.0,
        }
    }

    fn finite(self) -> bool {
        match self {
            Self::Int(_) => true,
            Self::Float(value) => value.is_finite(),
        }
    }
}

/// One series' value for the interval.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Aggregate {
    Sum(Num),
    /// A gauge's last value, with the set's measurement count when it was taken, so values
    /// merged into the overflow series keep the last one measured.
    Last {
        value: Num,
        order: u64,
    },
    /// A base-2 exponential histogram; its bucket counts live in the table's `buckets`, at the
    /// series' position.
    Histogram {
        count: u64,
        sum: Num,
        min: f64,
        max: f64,
        exponential: super::exponential::Exponential,
    },
}

impl Aggregate {
    fn empty(kind: Kind, first: Num) -> Self {
        match kind {
            Kind::Counter | Kind::UpDownCounter => Self::Sum(Num::Int(0)),
            Kind::Gauge => Self::Last {
                value: first,
                order: 0,
            },
            Kind::Histogram => Self::Histogram {
                count: 0,
                sum: Num::Int(0),
                min: f64::INFINITY,
                max: f64::NEG_INFINITY,
                exponential: super::exponential::Exponential::default(),
            },
        }
    }
}

/// One series of one table for the interval.
#[derive(Clone, Copy, Debug)]
pub struct Series {
    hash: u64,
    key_start: u32,
    key_len: u32,
    /// Its first measurement in this interval, Unix nanoseconds.
    pub first_ns: u64,
    pub aggregate: Aggregate,
}

/// Why a measurement went to the overflow series.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// The instrument already has its limit of series.
    Limit,
    /// No index room, entry or arena bytes were provisioned for a new series.
    Unprovisioned,
}

/// What an add did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    Existing,
    New,
    Overflowed(Overflow),
    /// A negative amount for a counter or histogram, a non-finite value, or a table the set does
    /// not have: nothing was added (`invalid_measurement`).
    Invalid,
}

/// Per-table counts for the interval, read by the controller at the swap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub invalid_measurement: u64,
    pub series_limit: u64,
    pub series_unprovisioned: u64,
    pub integer_overflow: u64,
}

/// A table's provisioned memory: its index, entries and histogram buckets. Built by the keeper,
/// installed by the controller, freed by the keeper.
#[derive(Debug)]
pub struct TableStorage {
    /// Entry position plus one; 0 is empty. A power of two in length.
    index: Box<[u32]>,
    /// Capacity is half the index, so an index never passes 50% load. Never grown on an add.
    entries: Vec<Series>,
    /// `entries.capacity() * buckets` counts, zeroed; empty for kinds other than histograms.
    buckets: Box<[u64]>,
}

impl TableStorage {
    /// Storage for at least `series` series (at most the series limit), rounded to a power of two.
    /// Runs off the caller: it allocates and zeroes.
    pub fn provision(instrument: &Instrument, series: usize) -> Self {
        let slots = Self::slots_for(series).max(instrument.start_slots());
        let capacity = slots / 2;
        Self {
            index: vec![0u32; slots].into_boxed_slice(),
            entries: Vec::with_capacity(capacity),
            buckets: vec![0u64; capacity.saturating_mul(instrument.buckets())].into_boxed_slice(),
        }
    }

    /// The index size that holds `series` series at no more than 50% load.
    pub fn slots_for(series: usize) -> usize {
        series
            .min(SERIES_LIMIT)
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(MAX_SLOTS)
            .clamp(MIN_SLOTS, MAX_SLOTS)
    }

    pub fn slots(&self) -> usize {
        self.index.len()
    }

    fn capacity(&self) -> usize {
        self.entries.capacity().min(self.index.len() / 2)
    }

    /// The slot holding `hash`'s entry, or the empty slot where it would go.
    fn probe(&self, hash: u64, mut matches: impl FnMut(&Series) -> bool) -> Probe {
        let mask = self.index.len().saturating_sub(1);
        // The index is a power of two and never more than half full, so the walk ends at an
        // empty slot within its length.
        let mut slot = (hash as usize) & mask;
        for _ in 0..self.index.len() {
            match self.index.get(slot).copied() {
                Some(0) | None => return Probe::Empty(slot),
                Some(entry) => {
                    let position = entry.saturating_sub(1) as usize;
                    if let Some(series) = self.entries.get(position) {
                        if series.hash == hash && matches(series) {
                            return Probe::Found(position);
                        }
                    }
                }
            }
            slot = slot.wrapping_add(1) & mask;
        }
        Probe::Full
    }

    /// Moves every entry of `old` into `self` (which has room for them), rebuilding the index
    /// from the stored hashes. Returns `old`, emptied, for the keeper to free. The controller
    /// calls it with the interpreter lock held; it allocates nothing.
    fn migrate_from(&mut self, mut old: Self, buckets: usize) -> Option<Self> {
        if old.entries.len() > self.capacity() {
            return Some(old);
        }
        for (position, series) in old.entries.iter().enumerate() {
            let Probe::Empty(slot) = self.probe(series.hash, |_| false) else {
                return Some(old);
            };
            let entry = u32::try_from(self.entries.len().saturating_add(1)).ok()?;
            if let Some(cell) = self.index.get_mut(slot) {
                *cell = entry;
            }
            let start = position.checked_mul(buckets)?;
            let counts = old.buckets.get(start..start.checked_add(buckets)?)?;
            let target = self.entries.len().checked_mul(buckets)?;
            self.buckets
                .get_mut(target..target.checked_add(buckets)?)?
                .copy_from_slice(counts);
            // Within capacity: checked above.
            self.entries.push(*series);
        }
        old.entries.clear();
        Some(old)
    }
}

enum Probe {
    Found(usize),
    Empty(usize),
    Full,
}

/// One instrument's table in one set.
#[derive(Debug)]
pub struct Table {
    pub instrument: Arc<Instrument>,
    storage: TableStorage,
    overflow: Option<Series>,
    /// The overflow series' histogram bucket counts; empty for the other kinds.
    overflow_buckets: Box<[u64]>,
    pub counts: Counts,
    /// New series admitted since the controller last looked, for the growth rate.
    new_since_look: usize,
}

impl Table {
    /// Runs off the caller: it allocates the overflow series' buckets.
    pub fn new(instrument: Arc<Instrument>, storage: TableStorage) -> Self {
        let overflow_buckets = vec![0u64; instrument.buckets()].into_boxed_slice();
        Self {
            instrument,
            storage,
            overflow: None,
            overflow_buckets,
            counts: Counts::default(),
            new_since_look: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.storage.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.storage.entries.is_empty()
    }

    pub fn slots(&self) -> usize {
        self.storage.slots()
    }

    /// The series admitted since the last call, for the controller's growth decision.
    pub fn take_new_series(&mut self) -> usize {
        std::mem::take(&mut self.new_since_look)
    }

    /// Installs larger storage, moving this table's series into it. Returns the old storage for
    /// the keeper to free, or `Err(storage)` when the new one is not larger or cannot hold them.
    pub fn grow(&mut self, mut larger: TableStorage) -> Result<TableStorage, TableStorage> {
        if larger.slots() <= self.storage.slots() || larger.capacity() < self.len() {
            return Err(larger);
        }
        let buckets = self.instrument.buckets();
        let old = std::mem::replace(&mut self.storage, TableStorage::empty());
        match larger.migrate_from(old, buckets) {
            Some(old) if old.entries.is_empty() => {
                self.storage = larger;
                Ok(old)
            }
            // Never expected: capacity was checked. Put the old storage back untouched.
            Some(old) => {
                self.storage = old;
                Err(larger)
            }
            None => {
                self.storage = larger;
                Err(TableStorage::empty())
            }
        }
    }

    /// The admitted series of the interval, in admission order; `overflow()` returns overflow
    /// separately.
    pub fn series(&self) -> impl Iterator<Item = (&Series, Option<&[u64]>)> {
        let buckets = self.instrument.buckets();
        self.storage
            .entries
            .iter()
            .enumerate()
            .map(move |(position, series)| {
                let counts = (buckets > 0)
                    .then(|| {
                        let start = position.checked_mul(buckets)?;
                        self.storage.buckets.get(start..start.checked_add(buckets)?)
                    })
                    .flatten();
                (series, counts)
            })
    }

    /// The overflow series and its bucket counts (empty unless a histogram).
    pub fn overflow(&self) -> Option<(&Series, &[u64])> {
        Some((self.overflow.as_ref()?, &self.overflow_buckets))
    }

    /// Empties the table for its next interval, keeping its storage.
    pub fn clear(&mut self) {
        self.storage.index.fill(0);
        let used = self
            .storage
            .entries
            .len()
            .saturating_mul(self.instrument.buckets());
        if let Some(counts) = self.storage.buckets.get_mut(..used) {
            counts.fill(0);
        }
        self.storage.entries.clear();
        self.overflow_buckets.fill(0);
        self.overflow = None;
        self.counts = Counts::default();
        self.new_since_look = 0;
    }
}

impl TableStorage {
    fn empty() -> Self {
        Self {
            index: Box::new([]),
            entries: Vec::new(),
            buckets: Box::new([]),
        }
    }
}

/// The keys of every series a set admitted, back to back, provisioned off the caller.
#[derive(Debug)]
pub struct Arena {
    bytes: Vec<u8>,
    pub(super) prefaulted: bool,
}

impl Arena {
    pub fn provision(capacity: usize) -> Self {
        // Reserve the entire budget, but a set with only the SDK's own
        // counters needs resident pages only for the keys the controller adds.
        Self {
            bytes: Vec::with_capacity(capacity.min(ARENA_MAX)),
            prefaulted: false,
        }
    }

    /// Before publishing a capture table, touch the unused suffix off the
    /// application thread. Earlier self-metric series keep their key offsets.
    fn prefault(&mut self) {
        if !self.prefaulted {
            let used = self.bytes.len();
            self.bytes.resize(self.bytes.capacity(), 0xa5);
            self.bytes.truncate(used);
            self.prefaulted = true;
        }
    }

    pub fn used(&self) -> usize {
        self.bytes.len()
    }

    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    fn key(&self, start: u32, len: u32) -> Option<&[u8]> {
        let start = start as usize;
        self.bytes.get(start..start.checked_add(len as usize)?)
    }

    /// Appends `key`'s bytes if they fit in the provisioned capacity, never growing it.
    fn append(&mut self, key: &[Value<'_>]) -> Option<(u32, u32)> {
        let len = key_len(key)?;
        let start = self.bytes.len();
        if self.bytes.capacity().saturating_sub(start) < len {
            return None;
        }
        let start32 = u32::try_from(start).ok()?;
        let len32 = u32::try_from(len).ok()?;
        feed_key(key, |chunk| self.bytes.extend_from_slice(chunk));
        Some((start32, len32))
    }

    pub fn clear(&mut self) {
        self.bytes.clear();
    }
}

/// A key's encoded length: per value a tag byte and its payload (8 bytes for numbers, 1 for a
/// boolean, a 4-byte length and the UTF-8 bytes for a string).
fn key_len(key: &[Value<'_>]) -> Option<usize> {
    key.iter().try_fold(0usize, |total, value| {
        let payload = match value {
            Value::Int(_) | Value::Float(_) => 8,
            Value::Bool(_) => 1,
            Value::Str(text) => text.len().checked_add(4)?,
        };
        total.checked_add(payload)?.checked_add(1)
    })
}

/// Feeds a key's encoding to `sink`, in pieces. The same pieces hash, compare and copy a key, so
/// the three always agree. A float is canonical: `-0.0` is `0.0`, as Python's `0.0 == -0.0`
/// makes them one series today. Tags keep `True`, `1` and `1.0` apart, as today.
fn feed_key(key: &[Value<'_>], mut sink: impl FnMut(&[u8])) {
    for value in key {
        match value {
            Value::Int(number) => {
                sink(&[TAG_INT]);
                sink(&number.to_le_bytes());
            }
            Value::Float(number) => {
                let canonical = if *number == 0.0 { 0.0f64 } else { *number };
                sink(&[TAG_FLOAT]);
                sink(&canonical.to_bits().to_le_bytes());
            }
            Value::Bool(flag) => sink(&[TAG_BOOL, u8::from(*flag)]),
            Value::Str(text) => {
                sink(&[TAG_STR]);
                sink(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_le_bytes());
                sink(text.as_bytes());
            }
        }
    }
}

/// Whether `stored` is exactly `key`'s encoding.
fn key_equals(stored: &[u8], key: &[Value<'_>]) -> bool {
    let mut rest = stored;
    let mut same = true;
    feed_key(key, |chunk| {
        if !same {
            return;
        }
        match (rest.get(..chunk.len()), rest.get(chunk.len()..)) {
            (Some(head), Some(tail)) if head == chunk => rest = tail,
            _ => same = false,
        }
    });
    same && rest.is_empty()
}

/// Decodes one stored key back into values, borrowing the arena's strings.
pub fn decode_key(mut bytes: &[u8]) -> Option<Vec<Value<'_>>> {
    let mut values = Vec::new();
    while let Some((&tag, rest)) = bytes.split_first() {
        let (value, rest) = match tag {
            TAG_INT => {
                let (raw, rest) = rest.split_first_chunk::<8>()?;
                (Value::Int(i64::from_le_bytes(*raw)), rest)
            }
            TAG_FLOAT => {
                let (raw, rest) = rest.split_first_chunk::<8>()?;
                (Value::Float(f64::from_bits(u64::from_le_bytes(*raw))), rest)
            }
            TAG_BOOL => {
                let (raw, rest) = rest.split_first()?;
                (Value::Bool(*raw != 0), rest)
            }
            TAG_STR => {
                let (raw, rest) = rest.split_first_chunk::<4>()?;
                let len = u32::from_le_bytes(*raw) as usize;
                let text = std::str::from_utf8(rest.get(..len)?).ok()?;
                (Value::Str(text), rest.get(len..)?)
            }
            _ => return None,
        };
        values.push(value);
        bytes = rest;
    }
    Some(values)
}

/// A native owner's (SDK instance's) table set for one interval.
#[derive(Debug)]
pub struct TableSet {
    /// Indexed by the instrument's slot in the installed plan.
    tables: Vec<Option<Box<Table>>>,
    arena: Arena,
    hasher: std::collections::hash_map::RandomState,
    /// Which set this is, for life: a prepared index names the set it was sized for.
    pub id: u64,
    /// When this set became the active one (Unix nanoseconds); 0 until then.
    pub start_ns: u64,
    /// When it was collected (Unix nanoseconds): its points' time. 0 until then.
    pub end_ns: u64,
    /// Its collection sequence, set at the swap that hands it to delivery.
    pub sequence: u64,
    /// The fork generation it was built in. A child never reads its parent's sets.
    pub generation: u64,
    /// Measurements added to it, in order: a gauge's value carries its own.
    measured: u64,
}

impl TableSet {
    /// An empty set with room for `instruments` table slots and an arena of `arena` bytes.
    /// Runs off the caller.
    pub fn provision(
        id: u64,
        instruments: usize,
        arena: usize,
        hasher: std::collections::hash_map::RandomState,
        generation: u64,
    ) -> Self {
        let mut tables = Vec::with_capacity(instruments);
        tables.resize_with(instruments, || None);
        Self {
            tables,
            arena: Arena::provision(arena),
            hasher,
            id,
            start_ns: 0,
            end_ns: 0,
            sequence: 0,
            generation,
            measured: 0,
        }
    }

    pub fn arena(&self) -> &Arena {
        &self.arena
    }

    pub fn table(&self, slot: usize) -> Option<&Table> {
        self.tables.get(slot)?.as_deref()
    }

    pub fn table_mut(&mut self, slot: usize) -> Option<&mut Table> {
        self.tables.get_mut(slot)?.as_deref_mut()
    }

    pub fn has_table(&self, slot: usize, instrument: &Arc<Instrument>) -> bool {
        self.table(slot)
            .is_some_and(|table| Arc::ptr_eq(&table.instrument, instrument))
    }

    /// Puts `table` in `slot`, returning what was there. Fails (giving the table back) when the
    /// set has no such slot: slots are provisioned with the set, never grown here.
    pub fn set_table(
        &mut self,
        slot: usize,
        table: Box<Table>,
    ) -> Result<Option<Box<Table>>, Box<Table>> {
        match self.tables.get_mut(slot) {
            Some(cell) => {
                if !table.instrument.self_metric {
                    self.arena.prefault();
                }
                Ok(cell.replace(table))
            }
            None => Err(table),
        }
    }

    pub fn take_table(&mut self, slot: usize) -> Option<Box<Table>> {
        self.tables.get_mut(slot)?.take()
    }

    pub fn tables(&self) -> impl Iterator<Item = (usize, &Table)> {
        self.tables
            .iter()
            .enumerate()
            .filter_map(|(slot, table)| Some((slot, &**table.as_ref()?)))
    }

    pub fn tables_mut(&mut self) -> impl Iterator<Item = (usize, &mut Table)> {
        self.tables
            .iter_mut()
            .enumerate()
            .filter_map(|(slot, table)| Some((slot, &mut **table.as_mut()?)))
    }

    /// A series' encoded key, borrowed from the arena (`decode_key` reads it).
    pub fn key_bytes(&self, series: &Series) -> Option<&[u8]> {
        self.arena.key(series.key_start, series.key_len)
    }

    /// Gives the set a larger arena when it has less than `capacity`. Off the caller: the keeper
    /// does it to a returned set before it becomes the spare.
    pub fn ensure_arena(&mut self, capacity: usize) {
        if self.arena.capacity() < capacity.min(ARENA_MAX) {
            self.arena = Arena::provision(capacity);
            // A returned set can already hold the next interval's capture tables.
            if self
                .tables()
                .any(|(_, table)| !table.instrument.self_metric)
            {
                self.arena.prefault();
            }
        }
    }

    /// How many series, overflow series included, the set holds: what is lost if it is never sent.
    pub fn series_count(&self) -> usize {
        self.tables()
            .map(|(_, table)| {
                table
                    .len()
                    .saturating_add(usize::from(table.overflow().is_some()))
            })
            .fold(0usize, usize::saturating_add)
    }

    /// Empties every table and the arena for the set's next interval.
    pub fn clear(&mut self) {
        for table in self.tables.iter_mut().flatten() {
            table.clear();
        }
        self.arena.clear();
        self.start_ns = 0;
        self.end_ns = 0;
        self.sequence = 0;
    }

    /// Adds one measurement of `value` to the series `key` of the instrument in `slot`. Called
    /// with the interpreter lock held, on the caller's thread: it allocates nothing and never
    /// waits. `now` gives Unix nanoseconds and is read only for a series new in this interval.
    pub fn add(
        &mut self,
        slot: usize,
        key: &[Value<'_>],
        value: Num,
        now: impl FnOnce() -> u64,
    ) -> Added {
        self.measured = self.measured.wrapping_add(1);
        let order = self.measured;
        let Some(Some(table)) = self.tables.get_mut(slot) else {
            return Added::Invalid;
        };
        let kind = table.instrument.kind;
        if !value.finite() || (kind.nonnegative() && value.negative()) {
            table.counts.invalid_measurement = table.counts.invalid_measurement.saturating_add(1);
            return Added::Invalid;
        }
        // The caller's clock, read at most once: for a series new in this interval, or for the
        // overflow series it falls into. No other clock is read while the table is borrowed.
        let mut now = Some(now);
        let mut read = None;
        let mut clock = move || -> u64 {
            if let Some(stamp) = read {
                return stamp;
            }
            let stamp = now.take().map_or(0, |now| now());
            read = Some(stamp);
            stamp
        };
        let mut hasher = self.hasher.build_hasher();
        feed_key(key, |chunk| hasher.write(chunk));
        let hash = hasher.finish();
        let arena = &self.arena;
        let probe = table.storage.probe(hash, |series| {
            arena
                .key(series.key_start, series.key_len)
                .is_some_and(|stored| key_equals(stored, key))
        });
        let buckets = table.instrument.buckets();
        let (position, outcome) = match probe {
            Probe::Found(position) => (Some(position), Added::Existing),
            Probe::Empty(slot_index) => {
                match Self::admit(
                    table,
                    &mut self.arena,
                    slot_index,
                    hash,
                    key,
                    value,
                    &mut clock,
                ) {
                    Ok(position) => (Some(position), Added::New),
                    Err(reason) => (None, Added::Overflowed(reason)),
                }
            }
            Probe::Full => (None, Added::Overflowed(Overflow::Unprovisioned)),
        };
        let mut overflowed = false;
        match (position, outcome) {
            (Some(position), _) => {
                let storage = &mut table.storage;
                // Split borrows: the entry and its bucket counts are different fields.
                let counts = if buckets > 0 {
                    position
                        .checked_mul(buckets)
                        .and_then(|start| Some(start..start.checked_add(buckets)?))
                        .and_then(|range| storage.buckets.get_mut(range))
                } else {
                    None
                };
                if let Some(series) = storage.entries.get_mut(position) {
                    accumulate(&mut series.aggregate, value, order, counts, &mut overflowed);
                }
            }
            (None, Added::Overflowed(reason)) => {
                match reason {
                    Overflow::Limit => {
                        table.counts.series_limit = table.counts.series_limit.saturating_add(1);
                    }
                    Overflow::Unprovisioned => {
                        table.counts.series_unprovisioned =
                            table.counts.series_unprovisioned.saturating_add(1);
                    }
                }
                let overflow = table.overflow.get_or_insert_with(|| Series {
                    hash: 0,
                    key_start: 0,
                    key_len: 0,
                    first_ns: clock(),
                    aggregate: Aggregate::empty(kind, value),
                });
                let counts = (buckets > 0).then_some(&mut *table.overflow_buckets);
                accumulate(
                    &mut overflow.aggregate,
                    value,
                    order,
                    counts,
                    &mut overflowed,
                );
            }
            (None, _) => {}
        }
        if overflowed {
            table.counts.integer_overflow = table.counts.integer_overflow.saturating_add(1);
        }
        outcome
    }

    fn admit(
        table: &mut Table,
        arena: &mut Arena,
        slot_index: usize,
        hash: u64,
        key: &[Value<'_>],
        first: Num,
        now: &mut impl FnMut() -> u64,
    ) -> Result<usize, Overflow> {
        let len = table.storage.entries.len();
        if len >= SERIES_LIMIT {
            return Err(Overflow::Limit);
        }
        if len >= table.storage.capacity() {
            return Err(Overflow::Unprovisioned);
        }
        let entry = u32::try_from(len.saturating_add(1)).map_err(|_| Overflow::Unprovisioned)?;
        let (key_start, key_len) = arena.append(key).ok_or(Overflow::Unprovisioned)?;
        let cell = table
            .storage
            .index
            .get_mut(slot_index)
            .ok_or(Overflow::Unprovisioned)?;
        *cell = entry;
        // Within capacity: checked above, so this never reallocates.
        table.storage.entries.push(Series {
            hash,
            key_start,
            key_len,
            first_ns: now(),
            aggregate: Aggregate::empty(table.instrument.kind, first),
        });
        table.new_since_look = table.new_since_look.saturating_add(1);
        Ok(len)
    }
}

/// Unix nanoseconds, for a caller with no clock of its own to pass `add` (CPython's built-in
/// metrics). A new series and the overflow series read the clock the caller passes.
pub fn unix_now() -> u64 {
    crate::wall_clock::unix_now_ns().unwrap_or(0)
}

/// Adds one measurement to an aggregate, as OpenTelemetry's Python SDK does: a sum adds in
/// arrival order, a gauge keeps the last value, an exponential histogram counts a zero in its
/// zero count and anything else in its base-2 bucket (rescaling as needed) and keeps its sum, min
/// and max.
fn accumulate(
    aggregate: &mut Aggregate,
    value: Num,
    order: u64,
    buckets: Option<&mut [u64]>,
    overflowed: &mut bool,
) {
    match aggregate {
        Aggregate::Sum(sum) => *sum = sum.add(value, overflowed),
        Aggregate::Last { .. } => *aggregate = Aggregate::Last { value, order },
        Aggregate::Histogram {
            count,
            sum,
            min,
            max,
            exponential,
        } => {
            *count = count.saturating_add(1);
            *sum = sum.add(value, overflowed);
            let measured = value.as_f64();
            *min = min.min(measured);
            *max = max.max(measured);
            // Values are never negative here: the caller refuses them for histograms.
            if measured == 0.0 {
                exponential.zero_count = exponential.zero_count.saturating_add(1);
            } else if let Some(buckets) = buckets {
                exponential.record(buckets, measured);
            }
        }
    }
}
