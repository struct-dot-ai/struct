//! The span table: every open Observation
//! span of one SDK owner (instance), in fixed slots. Each owner has its own.
//!
//! The owner serializes mutations through exclusive access to `SpanTable`: CPython holds the
//! interpreter lock, while Node runs on its main thread. The table has no lock of its own.
//!
//! - **Slots and generations.** A span lives in a slot named by its index and the slot's
//!   generation ([`SpanRef`]). Freeing a slot moves its generation, so a handle or invocation that
//!   still holds the older one names an ended span: every write compares it and refuses
//!   `no_open_span`. The caller builds its handle before the write phase, so it asks [`SpanTable::peek`]
//!   for the slot the next start takes and hands it back to [`SpanTable::start`], which refuses
//!   `span_limit` when that is no longer the slot it would take.
//! - **Start order.** Open spans form a doubly linked list in start order, oldest first, so expiry
//!   walks from the oldest end and stops at the first span that is not yet expired. A span leaves
//!   the list the moment it ends, so the list never holds more than the open spans.
//! - **Record size.** Each span carries an estimate of its ring record: a fixed header, its trace
//!   state and status message, each link and each contribution. A start whose first contribution
//!   and links already pass 64 KiB is refused `record_too_large` with no slot claimed; a later
//!   contribution, link or status message that would pass it is refused on its own, and the span
//!   is kept.
//! - **Storage.** The same estimate is what each open span is charged against the table's
//!   storage budget (8 MiB of slot and value storage by default), released when the span ends. A
//!   start the budget can't take is refused `span_limit`; a later write it can't take is refused
//!   `span_storage_full` on its own. The slot's string and list buffers come from a pool of spare
//!   buffers: [`SpanTable::end`] moves them out with the span (no copy) and
//!   [`SpanTable::recycle`] takes them back cleared, so a warmed table reuses their capacity.
//!   [`SpanTable::provision`], on the controller's tick (off the caller), reserves room for the
//!   next slots and tops the pool up. A write that finds no warmed capacity still allocates; a
//!   contribution's field bytes are allocated by its caller, and the table only counts them.

#![forbid(unsafe_code)]

use std::mem;

pub use struct_observation_codec::format2::StatusCode;

/// Open spans per SDK owner.
pub const CAPACITY: usize = 10_000;
/// Slot and value storage per SDK owner.
pub const STORAGE_BYTES: usize = 8 << 20;
/// The largest span record the ring takes.
pub const MAX_RECORD_BYTES: usize = 64 << 10;
/// Links per span, as the format allows.
pub const MAX_LINKS: usize = 4;
/// Contributions per span, as the format allows.
pub const MAX_CONTRIBUTIONS: usize = 256;
/// W3C's trace state limit. A longer one is not kept, which W3C allows.
pub const MAX_TRACE_STATE_BYTES: usize = 512;
/// The W3C sampled flag, always set on an Observation span.
pub const SAMPLED: u32 = 0x01;

/// The codec's `Completion` values: why a span's record was written.
pub const ENDED: u8 = 0;
pub const STOPPED: u8 = 1;
pub const EXPIRED: u8 = 2;
pub const SHUTDOWN: u8 = 3;

/// A record's IDs, parent, flags, times, status code, completion and counts, rounded up.
const RECORD_FIXED_BYTES: usize = 96;
/// A link's IDs, flags and counts, rounded up.
const LINK_FIXED_BYTES: usize = 40;
/// One link attribute's key length, tag and value length, rounded up.
const ATTRIBUTE_FIXED_BYTES: usize = 8;
/// A contribution's plan slot, completion and field length, rounded up.
const CONTRIBUTION_FIXED_BYTES: usize = 16;
/// Slots `provision` makes room for beyond those in use.
const PROVISION_AHEAD: usize = 64;
/// Spare buffers the pool keeps.
const SPARES: usize = 64;
/// Contributions a spare buffer has room for before it grows.
const WARM_CONTRIBUTIONS: usize = 8;
/// The end of the start-order list.
const NONE: u32 = u32::MAX;

/// A span's slot and the slot's generation when the span started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SpanRef {
    pub slot: u32,
    pub generation: u32,
}

/// Why the table refused a write, by its counted name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No free slot, the slot the caller expected is no longer the next one, or the storage
    /// budget can't take the start.
    SpanLimit,
    /// The span named has ended (its slot is free or its generation moved).
    NoOpenSpan,
    /// The write would take the span's record past 64 KiB.
    RecordTooLarge,
    /// The storage budget can't take the write; the span is kept.
    SpanStorageFull,
    /// The span already has 256 contributions.
    ContributionLimit,
    /// The span already has 4 links.
    LinkLimit,
}

impl Refusal {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpanLimit => "span_limit",
            Self::NoOpenSpan => "no_open_span",
            Self::RecordTooLarge => "record_too_large",
            Self::SpanStorageFull => "span_storage_full",
            Self::ContributionLimit => "contribution_limit",
            Self::LinkLimit => "link_limit",
        }
    }
}

/// A link attribute's value: the span record's own, in the shared crate.
pub use crate::span_record::AttributeValue as AttrValue;

/// A link from the span to another span.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub trace_id: u128,
    pub span_id: u64,
    pub trace_state: String,
    /// OTLP's link flags.
    pub flags: u32,
    pub attributes: Vec<(String, AttrValue)>,
}

impl Link {
    fn record_bytes(&self) -> usize {
        self.attributes.iter().fold(
            LINK_FIXED_BYTES.saturating_add(self.trace_state.len()),
            |bytes, (key, value)| {
                bytes
                    .saturating_add(ATTRIBUTE_FIXED_BYTES)
                    .saturating_add(key.len())
                    .saturating_add(value.record_bytes())
            },
        )
    }
}

/// One output's values on the span, in write order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contribution {
    /// The output's compact plan slot.
    pub plan: u32,
    /// One of [`ENDED`], [`STOPPED`], [`EXPIRED`], [`SHUTDOWN`].
    pub completion: u8,
    /// The captured fields, already encoded as the ring encodes them.
    pub fields: Vec<u8>,
}

impl Contribution {
    fn record_bytes(&self) -> usize {
        CONTRIBUTION_FIXED_BYTES.saturating_add(self.fields.len())
    }
}

/// What a span is started with, all fixed at start.
#[derive(Clone, Copy, Debug)]
pub struct SpanStart<'a> {
    /// Never zero.
    pub trace_id: u128,
    /// Never zero.
    pub span_id: u64,
    pub parent_span_id: Option<u64>,
    /// The W3C trace flags and OTLP's remote-parent bits; the table sets [`SAMPLED`].
    pub flags: u32,
    /// The parent's; one over [`MAX_TRACE_STATE_BYTES`] is not kept.
    pub trace_state: &'a str,
    pub start_unix_ns: u64,
    pub start_mono_ns: u64,
}

/// An open span's identity, as a child or the context needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpanIds<'a> {
    pub trace_id: u128,
    pub span_id: u64,
    pub flags: u32,
    pub trace_state: &'a str,
}

/// An ended span: everything its ring record needs, moved out of the slot. Hand it back to
/// [`SpanTable::recycle`] once the record is written.
#[derive(Debug)]
pub struct EndedSpan {
    pub trace_id: u128,
    pub span_id: u64,
    pub parent_span_id: Option<u64>,
    pub flags: u32,
    pub trace_state: String,
    pub start_unix_ns: u64,
    /// From the monotonic clock; zero if the end reads earlier than the start.
    pub duration_ns: u64,
    pub status_code: StatusCode,
    pub status_message: String,
    pub completion: u8,
    pub links: Vec<Link>,
    /// The creator's first, carrying the span's completion.
    pub contributions: Vec<Contribution>,
}

impl EndedSpan {
    /// The span's ring record, as both runtimes write it: every link and contribution, with the
    /// span's IDs, times, status and completion. `None` when it can't be encoded.
    pub fn record_bytes(&self) -> Option<Vec<u8>> {
        let links: Vec<crate::span_record::LinkRecord<'_>> = self
            .links
            .iter()
            .map(|link| crate::span_record::LinkRecord {
                trace_id: link.trace_id,
                span_id: link.span_id,
                trace_state: &link.trace_state,
                flags: link.flags,
                attributes: &link.attributes,
            })
            .collect();
        crate::span_record::SpanRecord {
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            flags: self.flags,
            trace_state: &self.trace_state,
            start_unix_ns: self.start_unix_ns,
            duration_ns: self.duration_ns,
            status_code: self.status_code as u8,
            status_message: &self.status_message,
            completion: self.completion,
            links,
            contributions: self
                .contributions
                .iter()
                .map(|c| (c.plan, c.completion, c.fields.as_slice()))
                .collect(),
        }
        .encode()
    }
}

/// A slot's growable storage, pooled across spans.
#[derive(Debug, Default)]
struct Buffers {
    trace_state: String,
    status_message: String,
    links: Vec<Link>,
    contributions: Vec<Contribution>,
}

impl Buffers {
    /// Allocates: only off the caller, from `provision`.
    fn warm() -> Self {
        Self {
            trace_state: String::with_capacity(MAX_TRACE_STATE_BYTES),
            status_message: String::new(),
            links: Vec::with_capacity(MAX_LINKS),
            contributions: Vec::with_capacity(WARM_CONTRIBUTIONS),
        }
    }

    fn clear(&mut self) {
        self.trace_state.clear();
        self.status_message.clear();
        self.links.clear();
        self.contributions.clear();
    }
}

#[derive(Debug)]
struct Slot {
    generation: u32,
    open: bool,
    /// The previous and next open span in start order, or [`NONE`].
    prev: u32,
    next: u32,
    trace_id: u128,
    span_id: u64,
    parent_span_id: Option<u64>,
    flags: u32,
    start_unix_ns: u64,
    start_mono_ns: u64,
    status_code: StatusCode,
    /// The record estimate, which is also what the span is charged.
    record_bytes: usize,
    buffers: Buffers,
}

impl Slot {
    fn vacant() -> Self {
        Self {
            generation: 0,
            open: false,
            prev: NONE,
            next: NONE,
            trace_id: 0,
            span_id: 0,
            parent_span_id: None,
            flags: 0,
            start_unix_ns: 0,
            start_mono_ns: 0,
            status_code: StatusCode::Unset,
            record_bytes: 0,
            buffers: Buffers::default(),
        }
    }
}

const fn at(index: u32) -> usize {
    index as usize
}

fn live(slots: &[Slot], span: SpanRef) -> Option<&Slot> {
    slots
        .get(at(span.slot))
        .filter(|slot| slot.open && slot.generation == span.generation)
}

fn live_mut(slots: &mut [Slot], span: SpanRef) -> Option<&mut Slot> {
    slots
        .get_mut(at(span.slot))
        .filter(|slot| slot.open && slot.generation == span.generation)
}

fn keep_trace_state(trace_state: &mut String) {
    if trace_state.len() > MAX_TRACE_STATE_BYTES {
        trace_state.clear();
    }
}

/// The span's record and the table's total after adding `added` bytes, or the refusal.
fn charge(
    record_bytes: usize,
    charged: usize,
    budget: usize,
    added: usize,
) -> Result<(usize, usize), Refusal> {
    let record = record_bytes.saturating_add(added);
    if record > MAX_RECORD_BYTES {
        return Err(Refusal::RecordTooLarge);
    }
    let total = charged.saturating_add(added);
    if total > budget {
        return Err(Refusal::SpanStorageFull);
    }
    Ok((record, total))
}

/// Every open span of one SDK owner in one fork generation.
#[derive(Debug)]
pub struct SpanTable {
    /// This table's identity, unique in the process and in every child forked from it (one SDK
    /// owner's table never shares it with another's): a handle naming another names no open
    /// span here.
    table_id: u64,
    capacity: usize,
    storage_bytes: usize,
    slots: Vec<Slot>,
    /// Free slot indices; the most recently freed is reused first.
    free: Vec<u32>,
    spares: Vec<Buffers>,
    oldest: u32,
    newest: u32,
    open_count: usize,
    charged: usize,
}

impl SpanTable {
    /// Allocates: build it off the caller.
    pub fn new(capacity: usize, storage_bytes: usize, table_id: u64) -> Self {
        let mut table = Self {
            table_id,
            capacity: capacity.min(at(NONE)),
            storage_bytes,
            slots: Vec::new(),
            free: Vec::new(),
            spares: Vec::with_capacity(SPARES),
            oldest: NONE,
            newest: NONE,
            open_count: 0,
            charged: 0,
        };
        table.provision();
        table
    }

    /// A table with part 1's limits.
    pub fn standard(table_id: u64) -> Self {
        Self::new(CAPACITY, STORAGE_BYTES, table_id)
    }

    pub fn table_id(&self) -> u64 {
        self.table_id
    }

    pub fn open_count(&self) -> usize {
        self.open_count
    }

    /// Bytes charged across the open spans.
    #[cfg(test)]
    pub fn charged_bytes(&self) -> usize {
        self.charged
    }

    /// Off the caller (the controller's tick): makes room for the next slots and the free list so
    /// starts and ends don't grow them, and tops the pool of spare buffers up.
    pub fn provision(&mut self) {
        let want = self
            .slots
            .len()
            .saturating_add(PROVISION_AHEAD)
            .min(self.capacity);
        self.slots.reserve(want.saturating_sub(self.slots.len()));
        // The free list never holds more than the slots there are.
        self.free.reserve(want.saturating_sub(self.free.len()));
        while self.spares.len() < SPARES {
            self.spares.push(Buffers::warm());
        }
    }

    /// The slot and generation the next start takes, changing nothing; `None` when no slot is
    /// free or the storage budget can't take even the smallest start.
    pub fn peek(&self) -> Option<SpanRef> {
        if self.charged.saturating_add(RECORD_FIXED_BYTES) > self.storage_bytes {
            return None;
        }
        self.next_ref()
    }

    fn next_ref(&self) -> Option<SpanRef> {
        if let Some(&slot) = self.free.last() {
            return self.slots.get(at(slot)).map(|vacant| SpanRef {
                slot,
                generation: vacant.generation,
            });
        }
        if self.slots.len() < self.capacity {
            return u32::try_from(self.slots.len()).ok().map(|slot| SpanRef {
                slot,
                generation: 0,
            });
        }
        None
    }

    /// Starts a span in the slot `expected` names, which [`Self::peek`] gave. Refused
    /// `link_limit` for more than four links (the plan authors at most four),
    /// `record_too_large` when the first contribution and links already pass 64 KiB, and
    /// `span_limit` when the storage budget can't take it or `expected` is no longer the next
    /// slot. A refused start claims nothing.
    pub fn start(
        &mut self,
        expected: SpanRef,
        start: SpanStart<'_>,
        first: Contribution,
        mut links: Vec<Link>,
    ) -> Result<SpanRef, Refusal> {
        if links.len() > MAX_LINKS {
            return Err(Refusal::LinkLimit);
        }
        for link in &mut links {
            keep_trace_state(&mut link.trace_state);
        }
        let trace_state = if start.trace_state.len() > MAX_TRACE_STATE_BYTES {
            ""
        } else {
            start.trace_state
        };
        let record = links.iter().map(Link::record_bytes).fold(
            RECORD_FIXED_BYTES
                .saturating_add(trace_state.len())
                .saturating_add(first.record_bytes()),
            usize::saturating_add,
        );
        if record > MAX_RECORD_BYTES {
            return Err(Refusal::RecordTooLarge);
        }
        let charged = self.charged.saturating_add(record);
        if charged > self.storage_bytes || self.next_ref() != Some(expected) {
            return Err(Refusal::SpanLimit);
        }
        if self.free.pop().is_none() {
            self.slots.push(Slot::vacant());
        }
        let mut buffers = self.spares.pop().unwrap_or_default();
        buffers.clear();
        buffers.trace_state.push_str(trace_state);
        buffers.links.append(&mut links);
        buffers.contributions.push(first);
        let Some(slot) = self.slots.get_mut(at(expected.slot)) else {
            // Never: `next_ref` named a slot that exists or was just pushed.
            return Err(Refusal::SpanLimit);
        };
        slot.open = true;
        slot.trace_id = start.trace_id;
        slot.span_id = start.span_id;
        slot.parent_span_id = start.parent_span_id;
        slot.flags = start.flags | SAMPLED;
        slot.start_unix_ns = start.start_unix_ns;
        slot.start_mono_ns = start.start_mono_ns;
        slot.status_code = StatusCode::Unset;
        slot.record_bytes = record;
        slot.buffers = buffers;
        self.link_newest(expected.slot);
        self.charged = charged;
        self.open_count = self.open_count.saturating_add(1);
        Ok(expected)
    }

    /// Adds a contribution after the span's others. Refused `no_open_span`, `contribution_limit`,
    /// `record_too_large` or `span_storage_full`; a refused one leaves the span as it was.
    pub fn contribute(&mut self, span: SpanRef, contribution: Contribution) -> Result<(), Refusal> {
        let slot = live_mut(&mut self.slots, span).ok_or(Refusal::NoOpenSpan)?;
        if slot.buffers.contributions.len() >= MAX_CONTRIBUTIONS {
            return Err(Refusal::ContributionLimit);
        }
        let (record, charged) = charge(
            slot.record_bytes,
            self.charged,
            self.storage_bytes,
            contribution.record_bytes(),
        )?;
        slot.buffers.contributions.push(contribution);
        slot.record_bytes = record;
        self.charged = charged;
        Ok(())
    }

    /// Adds a link in an unused link slot. Refused `no_open_span`, `link_limit`,
    /// `record_too_large` or `span_storage_full`; a refused one leaves the span as it was.
    pub fn add_link(&mut self, span: SpanRef, mut link: Link) -> Result<(), Refusal> {
        let slot = live_mut(&mut self.slots, span).ok_or(Refusal::NoOpenSpan)?;
        if slot.buffers.links.len() >= MAX_LINKS {
            return Err(Refusal::LinkLimit);
        }
        keep_trace_state(&mut link.trace_state);
        let (record, charged) = charge(
            slot.record_bytes,
            self.charged,
            self.storage_bytes,
            link.record_bytes(),
        )?;
        slot.buffers.links.push(link);
        slot.record_bytes = record;
        self.charged = charged;
        Ok(())
    }

    /// Sets the status with OpenTelemetry's `set_status` precedence: `unset` is ignored, `ok` is
    /// final, otherwise the last `error` wins. Only an `error` keeps its message. A call the
    /// precedence ignores is not refused. Refused `no_open_span`, or `record_too_large` or
    /// `span_storage_full` for a message the record or the budget can't take, keeping the status
    /// it had.
    pub fn set_status(
        &mut self,
        span: SpanRef,
        code: StatusCode,
        message: &str,
    ) -> Result<(), Refusal> {
        let slot = live_mut(&mut self.slots, span).ok_or(Refusal::NoOpenSpan)?;
        if slot.status_code == StatusCode::Ok || code == StatusCode::Unset {
            return Ok(());
        }
        let message = if code == StatusCode::Error {
            message
        } else {
            ""
        };
        let old = slot.buffers.status_message.len();
        let record = slot
            .record_bytes
            .saturating_sub(old)
            .saturating_add(message.len());
        let charged = self
            .charged
            .saturating_sub(old)
            .saturating_add(message.len());
        // A message no longer than the one it replaces always fits.
        if message.len() > old {
            if record > MAX_RECORD_BYTES {
                return Err(Refusal::RecordTooLarge);
            }
            if charged > self.storage_bytes {
                return Err(Refusal::SpanStorageFull);
            }
        }
        slot.status_code = code;
        slot.buffers.status_message.clear();
        slot.buffers.status_message.push_str(message);
        slot.record_bytes = record;
        self.charged = charged;
        Ok(())
    }

    #[cfg(test)]
    pub fn is_open(&self, span: SpanRef) -> bool {
        live(&self.slots, span).is_some()
    }

    pub fn ids(&self, span: SpanRef) -> Option<SpanIds<'_>> {
        live(&self.slots, span).map(|slot| SpanIds {
            trace_id: slot.trace_id,
            span_id: slot.span_id,
            flags: slot.flags,
            trace_state: &slot.buffers.trace_state,
        })
    }

    /// Ends the span: unlinks it from the start order, frees the slot, moves its generation and
    /// returns its data, moved out. The creator's contribution (the first) takes `completion`.
    /// `None` when the span already ended.
    pub fn end(&mut self, span: SpanRef, end_mono_ns: u64, completion: u8) -> Option<EndedSpan> {
        live(&self.slots, span)?;
        self.unlink(span.slot);
        let slot = self.slots.get_mut(at(span.slot))?;
        slot.open = false;
        slot.generation = slot.generation.wrapping_add(1);
        let record = mem::take(&mut slot.record_bytes);
        let mut buffers = mem::take(&mut slot.buffers);
        if let Some(first) = buffers.contributions.first_mut() {
            first.completion = completion;
        }
        let ended = EndedSpan {
            trace_id: slot.trace_id,
            span_id: slot.span_id,
            parent_span_id: slot.parent_span_id,
            flags: slot.flags,
            trace_state: buffers.trace_state,
            start_unix_ns: slot.start_unix_ns,
            duration_ns: end_mono_ns.saturating_sub(slot.start_mono_ns),
            status_code: slot.status_code,
            status_message: buffers.status_message,
            completion,
            links: buffers.links,
            contributions: buffers.contributions,
        };
        self.charged = self.charged.saturating_sub(record);
        self.open_count = self.open_count.saturating_sub(1);
        self.free.push(span.slot);
        Some(ended)
    }

    /// Takes an ended span's buffers back into the pool, cleared, once its record is written.
    /// Past the pool's size they are dropped.
    pub fn recycle(&mut self, ended: EndedSpan) {
        if self.spares.len() >= SPARES {
            return;
        }
        let mut buffers = Buffers {
            trace_state: ended.trace_state,
            status_message: ended.status_message,
            links: ended.links,
            contributions: ended.contributions,
        };
        buffers.clear();
        self.spares.push(buffers);
    }

    /// Up to `limit` spans open longer than `max_age_ns` at `now_mono_ns`, oldest first. The walk
    /// stops at the first span that is not, so a span that started a moment out of order behind
    /// a younger one waits for a later tick.
    pub fn expired(&self, now_mono_ns: u64, max_age_ns: u64, limit: usize) -> Vec<SpanRef> {
        let mut spans = Vec::with_capacity(limit.min(self.open_count));
        let mut index = self.oldest;
        while spans.len() < limit && index != NONE {
            let Some(slot) = self.slots.get(at(index)) else {
                break;
            };
            if now_mono_ns.saturating_sub(slot.start_mono_ns) <= max_age_ns {
                break;
            }
            spans.push(SpanRef {
                slot: index,
                generation: slot.generation,
            });
            index = slot.next;
        }
        spans
    }

    /// Every open span, oldest first, for shutdown.
    pub fn open(&self) -> Vec<SpanRef> {
        let mut spans = Vec::with_capacity(self.open_count);
        let mut index = self.oldest;
        while index != NONE && spans.len() < self.open_count {
            let Some(slot) = self.slots.get(at(index)) else {
                break;
            };
            spans.push(SpanRef {
                slot: index,
                generation: slot.generation,
            });
            index = slot.next;
        }
        spans
    }

    fn link_newest(&mut self, index: u32) {
        let newest = mem::replace(&mut self.newest, index);
        if let Some(slot) = self.slots.get_mut(at(index)) {
            slot.prev = newest;
            slot.next = NONE;
        }
        if newest == NONE {
            self.oldest = index;
        } else if let Some(previous) = self.slots.get_mut(at(newest)) {
            previous.next = index;
        }
    }

    fn unlink(&mut self, index: u32) {
        let Some(slot) = self.slots.get_mut(at(index)) else {
            return;
        };
        let prev = mem::replace(&mut slot.prev, NONE);
        let next = mem::replace(&mut slot.next, NONE);
        if prev == NONE {
            self.oldest = next;
        } else if let Some(previous) = self.slots.get_mut(at(prev)) {
            previous.next = next;
        }
        if next == NONE {
            self.newest = prev;
        } else if let Some(following) = self.slots.get_mut(at(next)) {
            following.prev = prev;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_observation_codec::format2::Completion;

    const HOUR_NS: u64 = 3_600_000_000_000;

    fn contribution(plan: u32, bytes: usize) -> Contribution {
        Contribution {
            plan,
            completion: ENDED,
            fields: vec![7; bytes],
        }
    }

    fn link(span_id: u64) -> Link {
        Link {
            trace_id: 0xabc,
            span_id,
            trace_state: "k=v".to_owned(),
            flags: 1,
            attributes: vec![("a".to_owned(), AttrValue::Int(1))],
        }
    }

    fn at_time(span_id: u64, start_mono_ns: u64) -> SpanStart<'static> {
        SpanStart {
            trace_id: 0x1111,
            span_id,
            parent_span_id: Some(0x2222),
            flags: 0,
            trace_state: "vendor=1",
            start_unix_ns: 1_000,
            start_mono_ns,
        }
    }

    fn start_at(table: &mut SpanTable, span_id: u64, start_mono_ns: u64) -> SpanRef {
        let next = table.peek().unwrap();
        table
            .start(
                next,
                at_time(span_id, start_mono_ns),
                contribution(1, 10),
                vec![],
            )
            .unwrap()
    }

    fn start(table: &mut SpanTable, span_id: u64) -> SpanRef {
        start_at(table, span_id, 100)
    }

    /// The start-order list walked both ways, checked against the open slots.
    fn check_list(table: &SpanTable) -> Vec<SpanRef> {
        let forward = table.open();
        assert_eq!(forward.len(), table.open_count());
        let mut backward = Vec::new();
        let mut index = table.newest;
        while index != NONE {
            let slot = &table.slots[at(index)];
            assert!(slot.open);
            backward.push(SpanRef {
                slot: index,
                generation: slot.generation,
            });
            index = slot.prev;
        }
        backward.reverse();
        assert_eq!(forward, backward);
        let open_slots = table.slots.iter().filter(|slot| slot.open).count();
        assert_eq!(open_slots, table.open_count());
        let charged: usize = table
            .slots
            .iter()
            .filter(|slot| slot.open)
            .map(|slot| slot.record_bytes)
            .sum();
        assert_eq!(charged, table.charged_bytes());
        forward
    }

    #[test]
    fn completions_match_the_codec() {
        assert_eq!(ENDED, Completion::Ended as u8);
        assert_eq!(STOPPED, Completion::Stopped as u8);
        assert_eq!(EXPIRED, Completion::Expired as u8);
        assert_eq!(SHUTDOWN, Completion::Shutdown as u8);
    }

    #[test]
    fn refusal_names() {
        let names = [
            (Refusal::SpanLimit, "span_limit"),
            (Refusal::NoOpenSpan, "no_open_span"),
            (Refusal::RecordTooLarge, "record_too_large"),
            (Refusal::SpanStorageFull, "span_storage_full"),
            (Refusal::ContributionLimit, "contribution_limit"),
            (Refusal::LinkLimit, "link_limit"),
        ];
        for (refusal, name) in names {
            assert_eq!(refusal.as_str(), name);
        }
    }

    #[test]
    fn a_span_ends_with_its_data_moved_out() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 3);
        assert_eq!(table.table_id(), 3);
        let next = table.peek().unwrap();
        let span = table
            .start(
                next,
                SpanStart {
                    trace_id: 0x1111,
                    span_id: 0x3333,
                    parent_span_id: Some(0x2222),
                    flags: 0x100,
                    trace_state: "vendor=1",
                    start_unix_ns: 5_000,
                    start_mono_ns: 1_000,
                },
                contribution(1, 10),
                vec![link(9)],
            )
            .unwrap();
        assert_eq!(span, next);
        assert!(table.is_open(span));
        let ids = table.ids(span).unwrap();
        assert_eq!(
            ids,
            SpanIds {
                trace_id: 0x1111,
                span_id: 0x3333,
                flags: 0x101,
                trace_state: "vendor=1",
            }
        );
        table.contribute(span, contribution(2, 4)).unwrap();
        table.set_status(span, StatusCode::Error, "boom").unwrap();
        table.add_link(span, link(10)).unwrap();

        let ended = table.end(span, 4_000, STOPPED).unwrap();
        assert_eq!(ended.trace_id, 0x1111);
        assert_eq!(ended.span_id, 0x3333);
        assert_eq!(ended.parent_span_id, Some(0x2222));
        assert_eq!(ended.flags, 0x101);
        assert_eq!(ended.trace_state, "vendor=1");
        assert_eq!(ended.start_unix_ns, 5_000);
        assert_eq!(ended.duration_ns, 3_000);
        assert_eq!(ended.status_code, StatusCode::Error);
        assert_eq!(ended.status_message, "boom");
        assert_eq!(ended.completion, STOPPED);
        assert_eq!(ended.links, vec![link(9), link(10)]);
        // The creator's contribution takes the span's completion; an update keeps its own.
        assert_eq!(ended.contributions.len(), 2);
        assert_eq!(ended.contributions[0].plan, 1);
        assert_eq!(ended.contributions[0].completion, STOPPED);
        assert_eq!(ended.contributions[1].plan, 2);
        assert_eq!(ended.contributions[1].completion, ENDED);
        assert!(!table.is_open(span));
        assert_eq!(table.open_count(), 0);
        assert_eq!(table.charged_bytes(), 0);
        assert!(table.end(span, 5_000, ENDED).is_none());
    }

    #[test]
    fn a_reused_slot_moves_its_generation_and_refuses_the_stale_ref() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let first = start(&mut table, 1);
        table.end(first, 200, ENDED).unwrap();
        let second = start(&mut table, 2);
        assert_eq!(second.slot, first.slot);
        assert_eq!(second.generation, first.generation.wrapping_add(1));

        assert!(!table.is_open(first));
        assert!(table.ids(first).is_none());
        assert_eq!(
            table.contribute(first, contribution(3, 1)),
            Err(Refusal::NoOpenSpan)
        );
        assert_eq!(table.add_link(first, link(1)), Err(Refusal::NoOpenSpan));
        assert_eq!(
            table.set_status(first, StatusCode::Error, "x"),
            Err(Refusal::NoOpenSpan)
        );
        assert!(table.end(first, 300, ENDED).is_none());
        // The stale writes left the new span alone.
        assert_eq!(table.ids(second).unwrap().span_id, 2);
        let ended = table.end(second, 300, ENDED).unwrap();
        assert_eq!(ended.contributions.len(), 1);
        assert_eq!(ended.status_code, StatusCode::Unset);

        // A slot never used and a slot index past the table are not open either.
        let never = SpanRef {
            slot: 5,
            generation: 0,
        };
        assert!(!table.is_open(never));
        assert_eq!(
            table.contribute(never, contribution(1, 1)),
            Err(Refusal::NoOpenSpan)
        );
        let past = SpanRef {
            slot: 100,
            generation: 0,
        };
        assert!(table.end(past, 0, ENDED).is_none());
    }

    #[test]
    fn peek_names_the_next_start_and_a_moved_slot_is_refused() {
        let mut table = SpanTable::new(4, STORAGE_BYTES, 0);
        let peeked = table.peek().unwrap();
        assert_eq!(peeked, table.peek().unwrap(), "peek changes nothing");
        // Another start takes that slot between the peek and this start.
        let other = start(&mut table, 1);
        assert_eq!(other, peeked);
        assert_eq!(
            table.start(peeked, at_time(2, 100), contribution(1, 1), vec![]),
            Err(Refusal::SpanLimit)
        );
        assert_eq!(table.open_count(), 1);

        // A freed slot comes back at its new generation; the old one is refused.
        table.end(other, 200, ENDED).unwrap();
        let again = table.peek().unwrap();
        assert_eq!(again.slot, other.slot);
        assert_eq!(again.generation, other.generation.wrapping_add(1));
        assert_eq!(
            table.start(other, at_time(3, 100), contribution(1, 1), vec![]),
            Err(Refusal::SpanLimit)
        );
        table
            .start(again, at_time(4, 100), contribution(1, 1), vec![])
            .unwrap();
        check_list(&table);
    }

    #[test]
    fn the_capacity_limits_open_spans() {
        let mut table = SpanTable::new(3, STORAGE_BYTES, 0);
        let spans: Vec<_> = (1..=3).map(|id| start(&mut table, id)).collect();
        assert_eq!(table.open_count(), 3);
        assert!(table.peek().is_none());
        let guess = SpanRef {
            slot: 3,
            generation: 0,
        };
        assert_eq!(
            table.start(guess, at_time(9, 100), contribution(1, 1), vec![]),
            Err(Refusal::SpanLimit)
        );
        assert_eq!(table.slots.len(), 3);
        table.end(spans[1], 200, ENDED).unwrap();
        assert_eq!(table.peek().unwrap().slot, spans[1].slot);
        start(&mut table, 4);
        assert!(table.peek().is_none());
        check_list(&table);
    }

    #[test]
    fn the_default_limits() {
        let table = SpanTable::standard(0);
        assert_eq!(table.capacity, 10_000);
        assert_eq!(table.storage_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn the_storage_budget_refuses_and_returns_to_zero() {
        // Room for two small spans' records and a little more.
        let small = RECORD_FIXED_BYTES + "vendor=1".len() + CONTRIBUTION_FIXED_BYTES + 10;
        let budget = small * 2 + 100;
        let mut table = SpanTable::new(16, budget, 0);
        let a = start(&mut table, 1);
        let b = start(&mut table, 2);
        assert_eq!(table.charged_bytes(), small * 2);

        // A start the budget can't take is refused span_limit and claims nothing.
        let next = table.peek().unwrap();
        assert_eq!(
            table.start(next, at_time(3, 100), contribution(1, 10), vec![]),
            Err(Refusal::SpanLimit)
        );
        assert_eq!(table.open_count(), 2);
        assert_eq!(table.peek(), Some(next));

        // A contribution or link it can't take is refused span_storage_full; the span is kept.
        assert_eq!(
            table.contribute(a, contribution(2, 200)),
            Err(Refusal::SpanStorageFull)
        );
        let mut big = link(1);
        big.trace_state = "x".repeat(300);
        assert_eq!(table.add_link(a, big), Err(Refusal::SpanStorageFull));
        assert_eq!(
            table.set_status(a, StatusCode::Error, &"m".repeat(200)),
            Err(Refusal::SpanStorageFull)
        );
        assert!(table.is_open(a));
        assert_eq!(table.charged_bytes(), small * 2);
        // What fits still goes in.
        table.contribute(a, contribution(2, 50)).unwrap();
        table.set_status(b, StatusCode::Error, "short").unwrap();
        check_list(&table);

        table.end(a, 200, ENDED).unwrap();
        table.end(b, 200, ENDED).unwrap();
        assert_eq!(table.charged_bytes(), 0);

        // With no room for even the smallest start, peek has nothing to offer.
        let mut tiny = SpanTable::new(16, RECORD_FIXED_BYTES - 1, 0);
        assert!(tiny.peek().is_none());
        let guess = SpanRef {
            slot: 0,
            generation: 0,
        };
        assert_eq!(
            tiny.start(guess, at_time(1, 1), contribution(1, 0), vec![]),
            Err(Refusal::SpanLimit)
        );
    }

    #[test]
    fn an_oversized_start_is_refused_and_claims_nothing() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let next = table.peek().unwrap();
        assert_eq!(
            table.start(
                next,
                at_time(1, 100),
                contribution(1, MAX_RECORD_BYTES),
                vec![]
            ),
            Err(Refusal::RecordTooLarge)
        );
        // The first contribution fits alone, but not with the links.
        let mut heavy = link(1);
        heavy.attributes = vec![("big".to_owned(), AttrValue::Str("v".repeat(40_000)))];
        assert_eq!(
            table.start(next, at_time(1, 100), contribution(1, 30_000), vec![heavy]),
            Err(Refusal::RecordTooLarge)
        );
        assert_eq!(table.open_count(), 0);
        assert_eq!(table.charged_bytes(), 0);
        assert_eq!(table.peek(), Some(next));
    }

    #[test]
    fn an_oversized_update_is_refused_alone() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let span = start(&mut table, 1);
        table.contribute(span, contribution(2, 40_000)).unwrap();
        let before = table.charged_bytes();
        assert_eq!(
            table.contribute(span, contribution(3, 30_000)),
            Err(Refusal::RecordTooLarge)
        );
        let mut heavy = link(1);
        heavy.attributes = vec![("big".to_owned(), AttrValue::Str("v".repeat(30_000)))];
        assert_eq!(table.add_link(span, heavy), Err(Refusal::RecordTooLarge));
        assert_eq!(
            table.set_status(span, StatusCode::Error, &"m".repeat(30_000)),
            Err(Refusal::RecordTooLarge)
        );
        assert_eq!(table.charged_bytes(), before);
        // The span is kept and takes what fits.
        table.contribute(span, contribution(4, 100)).unwrap();
        table.add_link(span, link(2)).unwrap();
        let ended = table.end(span, 200, ENDED).unwrap();
        let plans: Vec<_> = ended.contributions.iter().map(|c| c.plan).collect();
        assert_eq!(plans, vec![1, 2, 4]);
        assert_eq!(ended.links, vec![link(2)]);
        assert_eq!(ended.status_code, StatusCode::Unset);
    }

    #[test]
    fn at_most_256_contributions() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let span = start(&mut table, 1);
        for plan in 2..=256 {
            table.contribute(span, contribution(plan, 0)).unwrap();
        }
        assert_eq!(
            table.contribute(span, contribution(257, 0)),
            Err(Refusal::ContributionLimit)
        );
        let ended = table.end(span, 200, ENDED).unwrap();
        assert_eq!(ended.contributions.len(), MAX_CONTRIBUTIONS);
    }

    #[test]
    fn at_most_4_links() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let next = table.peek().unwrap();
        assert_eq!(
            table.start(
                next,
                at_time(1, 100),
                contribution(1, 1),
                (1..=5).map(link).collect()
            ),
            Err(Refusal::LinkLimit)
        );
        let full = table
            .start(
                next,
                at_time(1, 100),
                contribution(1, 1),
                (1..=4).map(link).collect(),
            )
            .unwrap();
        assert_eq!(table.add_link(full, link(5)), Err(Refusal::LinkLimit));

        let next = table.peek().unwrap();
        let two = table
            .start(
                next,
                at_time(2, 100),
                contribution(1, 1),
                (1..=2).map(link).collect(),
            )
            .unwrap();
        table.add_link(two, link(3)).unwrap();
        table.add_link(two, link(4)).unwrap();
        assert_eq!(table.add_link(two, link(5)), Err(Refusal::LinkLimit));
        assert_eq!(table.end(two, 200, ENDED).unwrap().links.len(), 4);
    }

    #[test]
    fn a_trace_state_over_512_bytes_is_not_kept() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let long = "k=".to_owned() + &"v".repeat(MAX_TRACE_STATE_BYTES);
        let mut long_link = link(1);
        long_link.trace_state = long.clone();
        let next = table.peek().unwrap();
        let mut start = at_time(1, 100);
        start.trace_state = &long;
        let span = table
            .start(next, start, contribution(1, 1), vec![long_link.clone()])
            .unwrap();
        assert_eq!(table.ids(span).unwrap().trace_state, "");
        table.add_link(span, long_link).unwrap();
        let ended = table.end(span, 200, ENDED).unwrap();
        assert!(ended.links.iter().all(|link| link.trace_state.is_empty()));

        let exact = "v".repeat(MAX_TRACE_STATE_BYTES);
        let next = table.peek().unwrap();
        let mut start = at_time(2, 100);
        start.trace_state = &exact;
        let span = table
            .start(next, start, contribution(1, 1), vec![])
            .unwrap();
        assert_eq!(table.ids(span).unwrap().trace_state, exact);
    }

    #[test]
    fn status_follows_opentelemetry_precedence() {
        use StatusCode::{Error, Ok as Fine, Unset};
        type Case<'a> = (&'a [(StatusCode, &'a str)], StatusCode, &'a str);
        let cases: &[Case<'_>] = &[
            (&[], Unset, ""),
            (&[(Unset, "x")], Unset, ""),
            (&[(Error, "a")], Error, "a"),
            (&[(Error, "a"), (Error, "b")], Error, "b"),
            (&[(Error, "a"), (Unset, "x")], Error, "a"),
            (&[(Error, "a"), (Fine, "x")], Fine, ""),
            (&[(Fine, "x")], Fine, ""),
            (&[(Fine, ""), (Error, "b")], Fine, ""),
            (&[(Fine, ""), (Unset, "")], Fine, ""),
            (&[(Unset, ""), (Error, "b"), (Unset, "")], Error, "b"),
        ];
        for (calls, code, message) in cases {
            let mut table = SpanTable::new(2, STORAGE_BYTES, 0);
            let span = start(&mut table, 1);
            for (call, text) in *calls {
                table.set_status(span, *call, text).unwrap();
            }
            check_list(&table);
            let ended = table.end(span, 200, ENDED).unwrap();
            assert_eq!(ended.status_code, *code, "{calls:?}");
            assert_eq!(ended.status_message, *message, "{calls:?}");
            assert_eq!(table.charged_bytes(), 0, "{calls:?}");
        }
    }

    #[test]
    fn expiry_walks_oldest_first_within_its_limit() {
        let mut table = SpanTable::new(16, STORAGE_BYTES, 0);
        let spans: Vec<_> = (0..6)
            .map(|i| start_at(&mut table, i + 1, 1_000 + i * 10))
            .collect();
        // At an hour past the third start, the first three are older than an hour.
        let now = 1_020 + HOUR_NS + 1;
        assert_eq!(table.expired(now, HOUR_NS, 1024), spans[..3].to_vec());
        assert_eq!(table.expired(now, HOUR_NS, 2), spans[..2].to_vec());
        assert!(table.expired(now, HOUR_NS, 0).is_empty());
        // Exactly an hour is not longer than an hour.
        assert!(table.expired(1_000 + HOUR_NS, HOUR_NS, 1024).is_empty());

        // An ended span leaves the list at once, wherever it was.
        table.end(spans[1], now, ENDED).unwrap();
        assert_eq!(table.expired(now, HOUR_NS, 1024), vec![spans[0], spans[2]]);
        table.end(spans[0], now, ENDED).unwrap();
        assert_eq!(table.expired(now, HOUR_NS, 1024), vec![spans[2]]);
        // Expiring them as the controller does empties the old end.
        for span in table.expired(u64::MAX, HOUR_NS, 1024) {
            table.end(span, u64::MAX, EXPIRED).unwrap();
        }
        assert_eq!(table.open_count(), 0);
        assert!(table.open().is_empty());
        assert_eq!(table.oldest, NONE);
        assert_eq!(table.newest, NONE);
        assert_eq!(table.charged_bytes(), 0);
    }

    #[test]
    fn open_lists_every_span_oldest_first() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        let spans: Vec<_> = (1..=5).map(|id| start(&mut table, id)).collect();
        table.end(spans[2], 200, ENDED).unwrap();
        let reused = start(&mut table, 6);
        assert_eq!(reused.slot, spans[2].slot);
        assert_eq!(
            table.open(),
            vec![spans[0], spans[1], spans[3], spans[4], reused]
        );
        for span in table.open() {
            table.end(span, 300, SHUTDOWN).unwrap();
        }
        assert_eq!(table.open_count(), 0);
        assert_eq!(table.charged_bytes(), 0);
    }

    /// Many starts, updates and ends interleaved, against a model of the open spans in start
    /// order: after every step the list holds exactly the open spans, in order, and the charge is
    /// their records' sum.
    #[test]
    fn the_start_order_list_matches_a_model() {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut table = SpanTable::new(48, 64 << 10, 0);
        let mut model: Vec<SpanRef> = Vec::new();
        let mut stale: Vec<SpanRef> = Vec::new();
        let mut clock = 0u64;
        for step in 0..20_000u64 {
            clock += 1;
            match next() % 8 {
                0..=3 => match table.peek() {
                    Some(expected) => {
                        let size = (next() % 600) as usize;
                        match table.start(
                            expected,
                            at_time(step + 1, clock),
                            contribution(1, size),
                            vec![],
                        ) {
                            Ok(span) => model.push(span),
                            Err(refusal) => assert_eq!(refusal, Refusal::SpanLimit),
                        }
                    }
                    None => assert!(model.len() == 48 || table.charged_bytes() > 0),
                },
                4 | 5 if !model.is_empty() => {
                    let position = (next() as usize) % model.len();
                    let span = model.remove(position);
                    let ended = table.end(span, clock, ENDED).unwrap();
                    assert!(ended.duration_ns > 0);
                    if next() % 2 == 0 {
                        table.recycle(ended);
                    }
                    stale.push(span);
                }
                6 if !model.is_empty() => {
                    let span = model[(next() as usize) % model.len()];
                    let size = (next() % 300) as usize;
                    match table.contribute(span, contribution(2, size)) {
                        Ok(()) => {}
                        Err(refusal) => assert!(matches!(
                            refusal,
                            Refusal::SpanStorageFull | Refusal::ContributionLimit
                        )),
                    }
                }
                7 => {
                    // Expire the oldest few, as a controller tick would.
                    let limit = (next() % 3) as usize;
                    let expired = table.expired(clock, 200, limit);
                    assert!(expired.len() <= limit);
                    assert_eq!(expired[..], model[..expired.len()]);
                    for span in expired {
                        table.end(span, clock, EXPIRED).unwrap();
                        model.remove(0);
                        stale.push(span);
                    }
                }
                _ => {}
            }
            if let Some(&old) = stale.last() {
                assert!(!table.is_open(old));
                assert_eq!(
                    table.contribute(old, contribution(9, 1)),
                    Err(Refusal::NoOpenSpan)
                );
            }
            assert_eq!(check_list(&table), model);
            if step % 997 == 0 {
                table.provision();
            }
        }
        for span in model.drain(..) {
            table.end(span, clock, SHUTDOWN).unwrap();
        }
        assert_eq!(table.open_count(), 0);
        assert_eq!(table.charged_bytes(), 0);
        check_list(&table);
    }

    #[test]
    fn ended_buffers_return_to_the_pool() {
        let mut table = SpanTable::new(8, STORAGE_BYTES, 0);
        assert_eq!(table.spares.len(), SPARES);
        let span = start(&mut table, 1);
        assert_eq!(table.spares.len(), SPARES - 1);
        let ended = table.end(span, 200, ENDED).unwrap();
        let trace_state = ended.trace_state.as_ptr();
        table.recycle(ended);
        assert_eq!(table.spares.len(), SPARES);
        // The next start reuses the same warmed buffer, emptied.
        let again = start(&mut table, 2);
        let slot = &table.slots[at(again.slot)];
        assert_eq!(slot.buffers.trace_state.as_ptr(), trace_state);
        assert_eq!(slot.buffers.contributions.len(), 1);
        assert!(slot.buffers.links.is_empty());
        assert!(slot.buffers.status_message.is_empty());

        // A full pool drops what it can't keep; provision tops an emptied one up.
        let ended = table.end(again, 300, ENDED).unwrap();
        table.recycle(ended);
        table.recycle(EndedSpan {
            trace_id: 1,
            span_id: 1,
            parent_span_id: None,
            flags: SAMPLED,
            trace_state: String::new(),
            start_unix_ns: 0,
            duration_ns: 0,
            status_code: StatusCode::Unset,
            status_message: String::new(),
            completion: ENDED,
            links: Vec::new(),
            contributions: Vec::new(),
        });
        assert_eq!(table.spares.len(), SPARES);
        table.spares.clear();
        let unpooled = start(&mut table, 3);
        assert!(table.is_open(unpooled));
        table.provision();
        assert_eq!(table.spares.len(), SPARES);
        assert!(table.slots.capacity() > table.slots.len());
    }
}
