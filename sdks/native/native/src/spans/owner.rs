//! One SDK instance's native Observation spans: the span table, each binding's span outputs, each
//! open invocation's
//! context tokens, and the plan slots an open span's contributions name, kept until its record
//! is written.
//!
//! Every method runs with the GIL held, and every lock here is held only by GIL holders, so none
//! is ever contended. No Python code runs while one is held: a Python object taken out of a map
//! (a token, a saved value) is dropped only after the lock is released, because dropping the last
//! reference to a Context can free customer values and run their finalizers.
//!
//! The capture order: a start reads everything (the lookup, the customer's current span, captured
//! values, link contexts, new IDs) and builds every object it will set (the handle and, when
//! Struct is the only tracer, OpenTelemetry's Context) in the read phase; then claims its slot in
//! the write phase, where no Python code runs; then sets the context variables.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pyo3::prelude::*;
use serde_json::Value as Json;

use super::plan::{OutputKind, Parent, SpanOutput, StatusCode, Target};
use super::table::{
    Contribution, EndedSpan, Link, SpanIds, SpanRef, SpanStart, SpanTable, ENDED, EXPIRED,
    SHUTDOWN, STOPPED,
};
use crate::event_compact::{CompactPlan, EncodingAllowance};
use crate::event_queue::{EventQueue, HeldQueue as _, PlanSlot};
use crate::monitoring::BoundaryCapture;
use crate::span_context::{self, HandleIds};

/// A binding, as the lifecycle names it: generation, Observation and membership token.
pub(crate) type Key = (u64, String, String);

/// Spans open longer than this end as `expired` (decided 2026-11-14).
const MAX_AGE_NS: u64 = 3_600_000_000_000;
/// Spans the controller ends for expiry on one tick, so its lock hold is bounded.
const EXPIRY_PER_TICK: usize = 1024;
/// OTLP span flags: the parent's remote bit is known, and the parent is remote.
use struct_observation_core::spans::capture::{
    bounded, carried_trace_state, contribution, new_span_id, new_trace_id, operand_value, ran,
    read_context, read_links, remote_bits, unix_now, HAS_IS_REMOTE, IS_REMOTE,
};

#[cfg(test)]
use struct_observation_core::spans::capture::valid_trace_state;

/// The capture's fields and action outcomes, as the shared span helpers read them.
impl struct_observation_core::boundary_plan::CaptureView for BoundaryCapture {
    fn fields(&self) -> &[(String, struct_capture_core::FieldValue)] {
        &self.fields
    }

    fn actions(&self) -> &[struct_observation_core::boundary_plan::ActionDecision] {
        &self.actions
    }
}

/// One span output of a binding and the plan slot its records name.
struct OutputSlot {
    output: SpanOutput,
    plan: Arc<PlanSlot>,
}

/// A binding's span outputs.
struct BindingSpans {
    outputs: Vec<OutputSlot>,
}

impl BindingSpans {
    fn creator(&self) -> Option<&OutputSlot> {
        self.outputs
            .iter()
            .find(|item| matches!(item.output.kind, OutputKind::Create { .. }))
    }
}

/// The span an open invocation created, and the tokens its context variables were set with on
/// the invocation's own thread.
struct InvocationSpan {
    span: SpanRef,
    trace_id: u128,
    span_id: u64,
    /// The OS thread its context is set on: the start's, then a generator's last resume's.
    thread: std::ffi::c_ulong,
    /// The binding the span started under: its end rules' updates still find their outputs
    /// after a republish unbinds the key.
    binding: Arc<BindingSpans>,
    token: Option<Py<PyAny>>,
    otel_token: Option<Py<PyAny>>,
    /// What was current inside a generator at its last item yield, set again at its resume.
    saved: Option<Py<PyAny>>,
    saved_otel: Option<Py<PyAny>>,
}

/// OpenTelemetry's context, set too when Struct is the only tracer: its proved variable and the
/// Python function that builds the Context holding our `NonRecordingSpan`.
pub(crate) struct OtelCurrent {
    pub(crate) variable: Py<PyAny>,
    /// `(trace_id: int, span_id: int, trace_state: str) -> Context`, OpenTelemetry's public
    /// constructors.
    pub(crate) build: Py<PyAny>,
    /// `(previous: Context | MISSING, trace_id: int, span_id: int) -> Context | None`: in a forked
    /// child, the current Context with our span put back to what it replaced, or `None` when
    /// another span (any other trace or span ID) is current.
    pub(crate) restore: Option<Py<PyAny>>,
}

/// What the open-span lookup found: the open span's IDs, and an ended span's handle IDs (for
/// recognising our own ended span through OpenTelemetry's context).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Lookup {
    pub(crate) open: Option<(u128, u64, u32)>,
    pub(crate) ended: Option<(u128, u64)>,
}

/// What a lifecycle start or update hands the owner.
#[derive(Clone, Copy)]
pub(crate) struct Capture<'a> {
    pub(crate) key: &'a Key,
    pub(crate) revision: u64,
    pub(crate) overlay: Option<&'a str>,
    pub(crate) capture: &'a BoundaryCapture,
    pub(crate) mono_now: u64,
    /// The compact queue, for refusal counts per definition (they reach the batch trailer).
    pub(crate) queue: Option<&'a EventQueue>,
    /// The invocation's stop flag, re-checked in the start's write phase.
    pub(crate) stopped: Option<&'a std::sync::atomic::AtomicBool>,
}

const REASONS: [&str; 10] = [
    "span_limit",
    "no_open_span",
    "record_too_large",
    "span_storage_full",
    "contribution_limit",
    "link_limit",
    "invalid_parent",
    "invalid_link",
    "encode_failed",
    "span_ids_unavailable",
];

#[derive(Default)]
struct Counts {
    refused: [AtomicUsize; 10],
    started: AtomicUsize,
    written: AtomicUsize,
    reset_failed: AtomicUsize,
    set_failed: AtomicUsize,
}

impl Counts {
    fn refuse(&self, reason: &str) {
        if let Some(index) = REASONS.iter().position(|r| *r == reason) {
            if let Some(count) = self.refused.get(index) {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub(crate) struct SpanOwner {
    armed: u64,
    table_id: u64,
    table: Arc<Mutex<SpanTable>>,
    bindings: Mutex<HashMap<Key, Arc<BindingSpans>>>,
    open: Mutex<HashMap<u64, InvocationSpan>>,
    /// The plan slots each open span's contributions name, with each contribution's revision and
    /// overlay, by table slot: kept alive until its record is written, so its plans are retired
    /// after the record, never before; and what one batch must carry for it.
    keep: Mutex<HashMap<u32, Vec<Kept>>>,
    otel: Mutex<Option<Arc<OtelCurrent>>>,
    counts: Counts,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a binding's span plans are made from besides its outputs: its Observation, its `code.*`
/// facts, and whether an attribute key matches the SDK's redaction patterns.
#[derive(Clone, Copy)]
pub(crate) struct BindingSource<'a> {
    pub(crate) observation: &'a str,
    pub(crate) code: &'a [(String, Json)],
    pub(crate) redacted: &'a dyn Fn(&str) -> bool,
}

/// The customer's current span as a span start reads it: trace ID, span ID, W3C flags, trace
/// state, and whether it is remote (`None` when the read could not tell: through Python, or
/// ddtrace).
pub(crate) type CustomerParent = (u128, u64, u32, String, Option<bool>);

/// One contribution's share of a batch: its encoding (ID, canonical bytes) and its entry (by
/// plan, revision and overlay, with the bytes the entry is written in).
struct Named {
    definition: ([u8; 32], usize),
    entry: (usize, u64, Option<String>),
    entry_bytes: usize,
}

/// Room beside the measured header for the batch's count prefixes and the span's trace entry.
const BATCH_SLACK_BYTES: usize = 64;

/// The most a span record can take in a batch. The table holds a record to 64 KiB of its own
/// estimate, and per value the wire is never larger than that estimate except for an integer
/// (a zig-zag varint up to 10 bytes and its state byte, 11, against 9): so 11/9 of the table's
/// bound, plus the record's frame, bounds the encoded record.
const WIRE_RECORD_BYTES: usize = super::table::MAX_RECORD_BYTES / 9 * 11 + 64;

/// Whether one span's contributions fit one batch: the distinct encodings within the bytes of
/// definitions a batch may name, and the distinct entries with the largest encoded span record
/// (`WIRE_RECORD_BYTES`), the destination queue's measured header (`header_bytes`) and the
/// trailer within a batch's bytes.
fn batch_fit(header_bytes: usize, named: impl Iterator<Item = Named>) -> bool {
    let mut encodings: Vec<[u8; 32]> = Vec::new();
    let mut entries: Vec<(usize, u64, Option<String>)> = Vec::new();
    let (mut definition_bytes, mut entry_bytes) = (0usize, 0usize);
    for each in named {
        if !encodings.contains(&each.definition.0) {
            encodings.push(each.definition.0);
            definition_bytes = definition_bytes.saturating_add(each.definition.1);
        }
        if !entries.contains(&each.entry) {
            entries.push(each.entry);
            entry_bytes = entry_bytes.saturating_add(each.entry_bytes);
        }
    }
    let batch = entry_bytes
        .saturating_add(WIRE_RECORD_BYTES)
        .saturating_add(struct_observation_codec::format2::MAX_TRAILER_BYTES)
        .saturating_add(header_bytes)
        .saturating_add(BATCH_SLACK_BYTES);
    definition_bytes <= crate::event_compact::MAX_BATCH_DEFINITION_BYTES
        && batch <= struct_observation_codec::MAX_BATCH_BYTES
}

/// A plan an open span's contribution names, with the contribution's revision and overlay.
struct Kept {
    plan: Arc<PlanSlot>,
    revision: u64,
    overlay: Option<Box<str>>,
}

/// Whether a span may start under `queue`: open, and with its compact tier still on.
fn admits(queue: &EventQueue) -> bool {
    !queue.is_closed() && !queue.compact_off()
}

/// The next span table's identity. A forked child continues from the parent's next value, so its
/// own owners' tables never take an inherited table's identity.
static TABLE_IDS: AtomicU64 = AtomicU64::new(1);

/// Every SDK instance's span table, by identity, so one instance's events and spans find the
/// innermost open Observation span another instance started. Only ever `try_lock`ed: a parent
/// thread may have held it at a fork, and a missed look only loses that cross-instance answer.
/// Each entry keeps the fork generation its owner belongs to: a forked child never reads its
/// parent's tables (their spans are the parent's), only those of owners made in the child.
static TABLES: Mutex<Vec<RegisteredTable>> = Mutex::new(Vec::new());

/// A table's identity, its owner's fork generation, and the table.
type RegisteredTable = (u64, u64, Weak<Mutex<SpanTable>>);

fn table_by_id(id: u64) -> Option<Arc<Mutex<SpanTable>>> {
    let generation = crate::fork::generation();
    let tables = TABLES.try_lock().ok()?;
    tables
        .iter()
        .find(|(table, armed, _)| *table == id && *armed == generation)
        .and_then(|(_, _, table)| table.upgrade())
}

/// The span a handle names in `table`, when its IDs are still the slot's: a handle from an
/// earlier owner of the table's slot (a reused slot and generation) names nothing.
fn named<'a>(table: &'a SpanTable, handle: &HandleIds) -> Option<(SpanRef, SpanIds<'a>)> {
    let span = SpanRef {
        slot: handle.slot,
        generation: handle.generation,
    };
    (handle.table == table.table_id())
        .then(|| table.ids(span))
        .flatten()
        .filter(|ids| (ids.trace_id, ids.span_id) == (handle.trace_id, handle.span_id))
        .map(|ids| (span, ids))
}

impl SpanOwner {
    pub(crate) fn new() -> Self {
        let armed = crate::fork::generation();
        let table_id = TABLE_IDS.fetch_add(1, Ordering::Relaxed);
        let table = Arc::new(Mutex::new(SpanTable::standard(table_id)));
        if let Ok(mut tables) = TABLES.try_lock() {
            tables.retain(|(_, made, table)| *made == armed && table.strong_count() > 0);
            tables.push((table_id, armed, Arc::downgrade(&table)));
        }
        Self {
            armed,
            table_id,
            table,
            bindings: Mutex::new(HashMap::new()),
            open: Mutex::new(HashMap::new()),
            keep: Mutex::new(HashMap::new()),
            otel: Mutex::new(None),
            counts: Counts::default(),
        }
    }

    fn owns_process(&self) -> bool {
        self.armed == crate::fork::generation()
    }

    /// When Struct is the only tracer and the startup check of OpenTelemetry's private names
    /// held: our span is also set in OpenTelemetry's context from now on.
    pub(crate) fn set_otel(&self, otel: Option<OtelCurrent>) {
        let previous = std::mem::replace(&mut *lock(&self.otel), otel.map(Arc::new));
        drop(previous);
    }

    /// Registers a binding's span outputs, each with a plan slot in the compact ring's plan
    /// table. Off a caller's thread. Returns how many registered.
    ///
    /// Each plan shares its output's encoding and is charged its canonical bytes against the
    /// SDK's shared encoding allowance, as an event plan is; with no room left (counting retired
    /// plans queued records still name) the output does not register. A code key `redacted`
    /// matches refuses the output: the format has no state to carry it.
    pub(crate) fn register(
        &self,
        queue: &Arc<EventQueue>,
        allowance: &Arc<EncodingAllowance>,
        key: Key,
        outputs: Vec<SpanOutput>,
        binding: &BindingSource<'_>,
    ) -> usize {
        let BindingSource {
            observation,
            code,
            redacted,
        } = *binding;
        if !self.owns_process() || outputs.is_empty() {
            return 0;
        }
        let mut slots = Vec::with_capacity(outputs.len());
        for output in outputs {
            let Some(plan) =
                CompactPlan::span(Arc::clone(&output.encoding), observation, code, redacted)
            else {
                continue;
            };
            let bytes = output.encoding.canonical_bytes().len();
            if !allowance.has_room(bytes) || queue.plan_slots_full() {
                queue.collect_retired_plans(true);
            }
            let Some(slot) = allowance
                .admit(plan, bytes)
                .and_then(|plan| queue.register_plan(plan))
            else {
                continue;
            };
            slots.push(OutputSlot {
                output,
                plan: Arc::new(slot),
            });
        }
        let registered = slots.len();
        let previous = lock(&self.bindings).insert(key, Arc::new(BindingSpans { outputs: slots }));
        drop(previous);
        registered
    }

    /// Forgets a binding's span outputs. Open spans keep the plan slots they name.
    pub(crate) fn unregister(&self, key: &Key) {
        let previous = lock(&self.bindings).remove(key);
        drop(previous);
    }

    fn binding(&self, key: &Key) -> Option<Arc<BindingSpans>> {
        lock(&self.bindings).get(key).cloned()
    }

    /// The open Observation span on this thread, and an ended span's handle. One public
    /// `PyContextVar_Get` and a slot check; no Python code runs. A span
    /// another SDK instance started is found through that instance's table.
    pub(crate) fn lookup(&self, py: Python<'_>) -> Lookup {
        if !self.owns_process() {
            return Lookup::default();
        }
        let Some(handle) = span_context::current(py) else {
            return Lookup::default();
        };
        let open = self.with_named(&handle, |_, ids| (ids.trace_id, ids.span_id, ids.flags));
        Lookup {
            open,
            ended: open.is_none().then_some((handle.trace_id, handle.span_id)),
        }
    }

    /// `read` on the span `handle` names, in this owner's table or, for another instance's
    /// handle, in that instance's table (never waited on). The `SpanRef` is only ever this
    /// owner's to write: another table is read, never changed.
    fn with_named<T>(
        &self,
        handle: &HandleIds,
        read: impl FnOnce(Option<SpanRef>, SpanIds<'_>) -> T,
    ) -> Option<T> {
        if handle.table == self.table_id {
            let table = lock(&self.table);
            let (span, ids) = named(&table, handle)?;
            return Some(read(Some(span), ids));
        }
        let other = table_by_id(handle.table)?;
        let result = {
            let table = other.try_lock().ok()?;
            let (_, ids) = named(&table, handle)?;
            Some(read(None, ids))
        };
        drop(other);
        result
    }

    /// The open Observation span as a parent: its IDs, flags and trace state, in this owner's
    /// table or another instance's.
    fn open_parent(&self, py: Python<'_>) -> Option<(u128, u64, u32, String)> {
        let handle = span_context::current(py)?;
        self.with_named(&handle, |_, ids| {
            (
                ids.trace_id,
                ids.span_id,
                ids.flags,
                ids.trace_state.to_owned(),
            )
        })
    }

    /// The open Observation span's reference in this owner's table, for an update. A span
    /// another SDK instance started is refused here (`no_open_span`): its record names that
    /// instance's plans, in that instance's queue, so another instance's contribution can't be
    /// written into it.
    fn open_ref(&self, py: Python<'_>) -> Option<SpanRef> {
        let handle = span_context::current(py)?;
        if handle.table != self.table_id {
            return None;
        }
        self.with_named(&handle, |span, _| span).flatten()
    }

    /// Counts a refusal, and against the output's definition in the batch trailer when the
    /// queue and the output are known.
    fn refuse(&self, reason: &str, queue: Option<&EventQueue>, plan: Option<&PlanSlot>) {
        self.counts.refuse(reason);
        if let (Some(queue), Some(plan)) = (queue, plan) {
            queue.refuse_span(plan.plan(), reason);
        }
    }

    /// Starts the binding's span, if its start ran the `span` output. `customer` reads the
    /// customer's current span (the trace source, at most once). Refusals are counted; the
    /// invocation's other outputs run either way.
    pub(crate) fn start(
        &self,
        py: Python<'_>,
        at: &Capture<'_>,
        serial: u64,
        customer: impl FnOnce() -> Option<CustomerParent>,
    ) {
        if !self.owns_process() {
            return;
        }
        let Some(binding) = self.binding(at.key) else {
            return;
        };
        let Some(creator) = binding.creator() else {
            return;
        };
        if !ran(at.capture, &creator.output.path) {
            return;
        }
        let OutputKind::Create { parent, links, .. } = &creator.output.kind else {
            return;
        };
        // No span starts without a compact queue that still takes records: shutdown closed it,
        // or the receiver has no compact route (its records would only be refused).
        if !at.queue.is_some_and(admits) {
            return;
        }
        // Read phase: the lookup, the parent, links, values, IDs, and every object to set.
        let lookup = self.lookup(py);
        let open_parent = lookup.open.and_then(|_| self.open_parent(py));
        // Our own ended span, still current in OpenTelemetry's context, is not a parent.
        let mut customer = Some(customer);
        let mut read_customer = || {
            customer
                .take()
                .and_then(|read| read())
                .filter(|(trace, span, _, _, _)| {
                    *trace != 0
                        && *span != 0
                        && lookup.ended.is_none_or(|(t, s)| (t, s) != (*trace, *span))
                })
        };
        let (mut authored_links, invalid_links) = read_links(at.capture, links);
        for _ in 0..invalid_links {
            self.refuse("invalid_link", at.queue, Some(&creator.plan));
        }
        let (trace_id, parent_span_id, flags, trace_state) = match parent {
            Parent::Root => (new_trace_id(), None, HAS_IS_REMOTE, String::new()),
            Parent::Explicit(plan) => match read_context(at.capture, plan) {
                Some(context) => (
                    Some(context.trace_id),
                    Some(context.span_id),
                    HAS_IS_REMOTE | if context.remote { IS_REMOTE } else { 0 },
                    context.trace_state,
                ),
                None => {
                    self.refuse("invalid_parent", at.queue, Some(&creator.plan));
                    return;
                }
            },
            Parent::Current => match open_parent {
                Some((trace, span, _, state)) => {
                    // A child Observation span stays in its parent's trace; the customer's
                    // current span in another trace is linked in an unused link slot.
                    if let Some((
                        customer_trace,
                        customer_span,
                        customer_flags,
                        customer_state,
                        customer_remote,
                    )) = read_customer()
                    {
                        if customer_trace != trace && authored_links.len() < 4 {
                            authored_links.push(Link {
                                trace_id: customer_trace,
                                span_id: customer_span,
                                trace_state: carried_trace_state(customer_state),
                                flags: (customer_flags & 0xff) | remote_bits(customer_remote),
                                attributes: Vec::new(),
                            });
                        }
                    }
                    (Some(trace), Some(span), HAS_IS_REMOTE, state)
                }
                // The customer's span: its trace state too,
                // read natively under the context proof; empty when read through Python, or
                // from ddtrace (IDs only).
                // Its remote flag as the native read proved it; unknown when read through Python.
                None => match read_customer() {
                    Some((trace, span, _, state, remote)) => (
                        Some(trace),
                        Some(span),
                        remote_bits(remote),
                        carried_trace_state(state),
                    ),
                    None => (new_trace_id(), None, HAS_IS_REMOTE, String::new()),
                },
            },
        };
        let (Some(trace_id), Some(span_id)) = (trace_id, new_span_id()) else {
            self.refuse("span_ids_unavailable", at.queue, Some(&creator.plan));
            return;
        };
        let Some(fields) = contribution(at.capture, &creator.output, at.revision, at.overlay)
        else {
            self.refuse("encode_failed", at.queue, Some(&creator.plan));
            return;
        };
        // OpenTelemetry's Context (Struct the only tracer), built through its public
        // constructors: Python code, so before the slot is peeked.
        let otel = lock(&self.otel).clone();
        let otel_context = otel.as_ref().and_then(|otel| {
            let _suppression = crate::suppression::CallbackGuard::suppress();
            let built = otel
                .build
                .call1(
                    py,
                    (
                        trace_id,
                        span_id,
                        // What the span itself keeps: one over the bound is kept empty.
                        if trace_state.len() <= super::table::MAX_TRACE_STATE_BYTES {
                            trace_state.as_str()
                        } else {
                            ""
                        },
                    ),
                )
                .map_err(|error| crate::host_interrupt::keep_if_hosts(py, &error))
                .ok();
            if built.is_none() {
                self.counts.set_failed.fetch_add(1, Ordering::Relaxed);
            }
            built
        });
        let Some(expected) = lock(&self.table).peek() else {
            self.refuse("span_limit", at.queue, Some(&creator.plan));
            return;
        };
        let table_id = self.table_id;
        let Ok(handle) = span_context::handle(
            py,
            HandleIds {
                slot: expected.slot,
                generation: expected.generation,
                table: table_id,
                trace_id,
                span_id,
            },
        ) else {
            self.refuse("span_limit", at.queue, Some(&creator.plan));
            return;
        };
        // Write phase: nothing below runs Python until the slot is claimed. Re-checked first,
        // since the reads above can run Python that lets another thread stop the Observation,
        // fork, or start shutdown.
        if !self.owns_process()
            || at
                .stopped
                .is_some_and(|stopped| stopped.load(Ordering::Acquire))
            || !at.queue.is_some_and(admits)
        {
            return;
        }
        let started = lock(&self.table).start(
            expected,
            SpanStart {
                trace_id,
                span_id,
                parent_span_id,
                flags,
                trace_state: &trace_state,
                // The wall clock at the same instant as `at.mono_now` (taken before the parent
                // read and the Context build), so the exported end, start plus the monotonic
                // duration, is never shifted by the time those reads took.
                start_unix_ns: unix_now().saturating_sub(
                    crate::event_queue::monotonic_nanos().saturating_sub(at.mono_now),
                ),
                start_mono_ns: at.mono_now,
            },
            Contribution {
                plan: creator.plan.slot(),
                completion: ENDED,
                fields,
            },
            authored_links,
        );
        let span = match started {
            Ok(span) => span,
            Err(refusal) => {
                self.refuse(refusal.as_str(), at.queue, Some(&creator.plan));
                return;
            }
        };
        self.counts.started.fetch_add(1, Ordering::Relaxed);
        lock(&self.keep).insert(
            span.slot,
            vec![Kept {
                plan: Arc::clone(&creator.plan),
                revision: at.revision,
                overlay: at.overlay.map(Box::from),
            }],
        );
        // Make it current: one or two sets with the objects built above.
        let token = span_context::set(py, handle.as_any());
        let otel_token = match (&otel, &otel_context) {
            (Some(otel), Some(context)) => {
                span_context::set_variable(py, otel.variable.as_ptr(), context.bind(py))
            }
            _ => None,
        };
        if token.is_none() || (otel_context.is_some() && otel_token.is_none()) {
            self.counts.set_failed.fetch_add(1, Ordering::Relaxed);
        }
        let previous = lock(&self.open).insert(
            serial,
            InvocationSpan {
                span,
                trace_id,
                span_id,
                thread: span_context::thread_ident(),
                binding: Arc::clone(&binding),
                token,
                otel_token,
                saved: None,
                saved_otel: None,
            },
        );
        drop(previous);
    }

    /// Writes every `span_update` output this capture ran: each a contribution to the
    /// definition's own span (by its invocation) or to the innermost open Observation span.
    pub(crate) fn update(&self, py: Python<'_>, at: &Capture<'_>, serial: Option<u64>) {
        if !self.owns_process() {
            return;
        }
        // The invocation's own binding first: its end rules still run after a republish.
        let started = serial.and_then(|serial| {
            lock(&self.open)
                .get(&serial)
                .map(|open| Arc::clone(&open.binding))
        });
        let Some(binding) = started.or_else(|| self.binding(at.key)) else {
            return;
        };
        for item in &binding.outputs {
            let OutputKind::Update {
                target,
                status,
                links,
            } = &item.output.kind
            else {
                continue;
            };
            if !ran(at.capture, &item.output.path) {
                continue;
            }
            let span = match target {
                Target::Observation => {
                    serial.and_then(|serial| lock(&self.open).get(&serial).map(|open| open.span))
                }
                Target::Current => self.open_ref(py),
            };
            let Some(span) = span else {
                self.refuse("no_open_span", at.queue, Some(&item.plan));
                continue;
            };
            let Some(fields) = contribution(at.capture, &item.output, at.revision, at.overlay)
            else {
                self.refuse("encode_failed", at.queue, Some(&item.plan));
                continue;
            };
            // A span's record goes into one batch with every encoding its contributions name: an
            // update that would take those past a batch's bound is refused alone, so the span
            // and its earlier contributions are still sent.
            // A span that ended since (expiry frees its slot while the invocation is still
            // tracked) is no open span, whatever now holds its slot.
            if lock(&self.table).ids(span).is_none() {
                self.refuse("no_open_span", at.queue, Some(&item.plan));
                continue;
            }
            let header_bytes = at.queue.map(EventQueue::compact_resource).map_or(
                usize::MAX,
                crate::event_compact::CompactResource::header_bytes,
            );
            if !self.definitions_fit(span, &item.plan, at.revision, at.overlay, header_bytes) {
                self.refuse("record_too_large", at.queue, Some(&item.plan));
                continue;
            }
            let (read_links, invalid_links) = read_links(at.capture, links);
            for _ in 0..invalid_links {
                self.refuse("invalid_link", at.queue, Some(&item.plan));
            }
            let message = status
                .as_ref()
                .and_then(|status| status.description.as_ref())
                .and_then(|operand| operand_value(at.capture, operand))
                .and_then(|value| value.text().map(bounded))
                .unwrap_or_default();
            let mut table = lock(&self.table);
            match table.contribute(
                span,
                Contribution {
                    plan: item.plan.slot(),
                    completion: ENDED,
                    fields,
                },
            ) {
                Ok(()) => {}
                Err(refusal) => {
                    drop(table);
                    self.refuse(refusal.as_str(), at.queue, Some(&item.plan));
                    continue;
                }
            }
            let mut refusals = Vec::new();
            if let Some(status) = status {
                let code = match status.code {
                    StatusCode::Unset => super::table::StatusCode::Unset,
                    StatusCode::Ok => super::table::StatusCode::Ok,
                    StatusCode::Error => super::table::StatusCode::Error,
                };
                if let Err(refusal) = table.set_status(span, code, &message) {
                    refusals.push(refusal);
                }
            }
            for link in read_links {
                if let Err(refusal) = table.add_link(span, link) {
                    refusals.push(refusal);
                }
            }
            drop(table);
            // Counted against this output once the table is let go, so they reach the trailer.
            for refusal in refusals {
                self.refuse(refusal.as_str(), at.queue, Some(&item.plan));
            }
            lock(&self.keep).entry(span.slot).or_default().push(Kept {
                plan: Arc::clone(&item.plan),
                revision: at.revision,
                overlay: at.overlay.map(Box::from),
            });
        }
    }

    /// Whether `span`'s record, with this contribution added, still fits one batch: its distinct
    /// encodings within the bytes of definitions a batch may name, and its distinct entries (one
    /// per plan, revision and overlay) with the largest record, the header and the trailer within
    /// a batch's bytes.
    fn definitions_fit(
        &self,
        span: SpanRef,
        plan: &PlanSlot,
        revision: u64,
        overlay: Option<&str>,
        header_bytes: usize,
    ) -> bool {
        let keep = lock(&self.keep);
        let kept = keep.get(&span.slot).map(Vec::as_slice).unwrap_or_default();
        let named = kept
            .iter()
            .map(|kept| {
                (
                    kept.plan.plan().as_ref(),
                    kept.revision,
                    kept.overlay.as_deref(),
                )
            })
            .chain(std::iter::once((plan.plan().as_ref(), revision, overlay)));
        batch_fit(
            header_bytes,
            named.map(|(plan, revision, overlay)| Named {
                definition: plan.definition_size(),
                entry: (
                    std::ptr::from_ref(plan) as usize,
                    revision,
                    overlay.map(str::to_owned),
                ),
                entry_bytes: plan.entry_bytes(overlay),
            }),
        )
    }

    /// Ends `span` if it is still open and writes its record. The thread holding the GIL is the
    /// ring's one producer, whoever it is.
    fn end_span(&self, span: SpanRef, completion: u8, mono_now: u64, queue: Option<&EventQueue>) {
        let ended = lock(&self.table).end(span, mono_now, completion);
        let Some(ended) = ended else {
            return;
        };
        let plans = lock(&self.keep).remove(&span.slot).unwrap_or_default();
        if let (Some(queue), Some(creator)) = (queue, plans.first()) {
            if self.write(&ended, queue, &creator.plan) {
                self.counts.written.fetch_add(1, Ordering::Relaxed);
            }
        }
        lock(&self.table).recycle(ended);
        // The plans are released after the record is in the ring: they retire past it.
        drop(plans);
    }

    fn write(&self, ended: &EndedSpan, queue: &EventQueue, creator: &PlanSlot) -> bool {
        let Some(bytes) = ended.record_bytes() else {
            self.counts.refuse("record_too_large");
            return false;
        };
        // Only a record the ring took is written; a refused one is counted by its cause.
        queue.offer_span(&bytes, creator.plan()).1
    }

    /// The invocation's terminal, on its own thread, after its other end outputs: ends its span
    /// (if stop or expiry did not already) and resets its context.
    pub(crate) fn end(
        &self,
        py: Python<'_>,
        serial: u64,
        completion: u8,
        mono_now: u64,
        queue: Option<&EventQueue>,
    ) {
        let entry = lock(&self.open).remove(&serial);
        let Some(entry) = entry else {
            return;
        };
        self.end_span(entry.span, completion, mono_now, queue);
        self.reset(py, entry);
    }

    /// Stop, expiry or shutdown from another thread: ends the span and writes its record; its
    /// context stays until the frame exits (`end` or `forget` then).
    pub(crate) fn close(
        &self,
        serial: u64,
        completion: u8,
        mono_now: u64,
        queue: Option<&EventQueue>,
    ) {
        let span = lock(&self.open).get(&serial).map(|entry| entry.span);
        if let Some(span) = span {
            self.end_span(span, completion, mono_now, queue);
        }
    }

    /// A frame CPython freed with no exit event: ends the span `stopped` and drops its tokens
    /// without a reset (the frame's Context is gone or unknown).
    pub(crate) fn forget(&self, serial: u64, mono_now: u64, queue: Option<&EventQueue>) {
        let entry = lock(&self.open).remove(&serial);
        if let Some(entry) = entry {
            self.end_span(entry.span, STOPPED, mono_now, queue);
            drop(entry);
        }
    }

    fn reset(&self, py: Python<'_>, mut entry: InvocationSpan) {
        // OpenTelemetry's first: it was set last.
        if let Some(token) = entry.otel_token.take() {
            let otel = lock(&self.otel).clone();
            let reset = otel.is_some_and(|otel| {
                span_context::reset_variable(py, otel.variable.as_ptr(), &token)
            });
            if !reset {
                self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
            }
            drop(token);
        }
        if let Some(token) = entry.token.take() {
            if !span_context::reset(py, &token) {
                self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
            }
            drop(token);
        }
        drop(entry);
    }

    /// In a forked child: this inherited owner no longer ends its spans (the parent writes them),
    /// so what they set is put back here instead, on whichever thread calls, newest first, as
    /// the SDK's Python path did. One set on a thread other than the forking thread (the child's
    /// only surviving one) is dropped: that thread is gone. An entry is handled only while its
    /// span is the current Observation span on this thread; otherwise (set on another thread, such as the forking
    /// thread when the re-arm thread calls, or under a newer host span) it is kept for a later
    /// call, which the inherited hooks make at each return or unwind on the forking thread until
    /// none is left. OpenTelemetry's Context gets back the span ours replaced, keeping anything
    /// added since (baggage); our own variable is reset, or set back where a copied Context
    /// can't reset it. No lock a parent thread could have held at the fork is waited on.
    /// Returns how many entries are left.
    pub(crate) fn reset_after_fork(
        &self,
        py: Python<'_>,
        surviving_thread: std::ffi::c_ulong,
    ) -> usize {
        let Ok(mut open) = self.open.try_lock() else {
            return usize::MAX;
        };
        let mut entries: Vec<(u64, InvocationSpan)> = open.drain().collect();
        drop(open);
        let otel = self
            .otel
            .try_lock()
            .ok()
            .and_then(|otel| otel.as_ref().map(Arc::clone));
        entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
        let previous = |token: &Py<PyAny>| token.bind(py).getattr("old_value").ok();
        let mut kept = Vec::new();
        for (serial, mut entry) in entries {
            // Set on a thread the child doesn't have: it can never be current here again, so
            // its tokens go with no reset.
            if entry.thread != surviving_thread {
                drop(entry);
                continue;
            }
            // Ours on this thread: our variable holds this span's handle.
            let ours = entry.token.is_none()
                || span_context::current(py).is_some_and(|handle| {
                    handle.table == self.table_id
                        && (handle.slot, handle.generation)
                            == (entry.span.slot, entry.span.generation)
                });
            if !ours {
                kept.push((serial, entry));
                continue;
            }
            // OpenTelemetry's first: it was set last.
            if let (Some(token), Some(otel)) = (entry.otel_token.as_ref(), &otel) {
                let restored = otel.restore.as_ref().and_then(|restore| {
                    let _suppression = crate::suppression::CallbackGuard::suppress();
                    let earlier = previous(token)?;
                    restore
                        .call1(py, (earlier, entry.trace_id, entry.span_id))
                        .map_err(|error| crate::host_interrupt::keep_if_hosts(py, &error))
                        .ok()
                        .filter(|context| !context.is_none(py))
                });
                let Some(context) = restored else {
                    // Another span is current in OpenTelemetry's context: left as the host has it.
                    kept.push((serial, entry));
                    continue;
                };
                let set = span_context::set_variable(py, otel.variable.as_ptr(), context.bind(py));
                if set.is_none() {
                    self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
                }
                drop((set, context, entry.otel_token.take()));
            }
            if let Some(token) = entry.token.take() {
                if !span_context::reset(py, &token) {
                    // A copied Context: it can't reset a token set in another, so it is set back.
                    let back = previous(&token).and_then(|earlier| span_context::set(py, &earlier));
                    if back.is_none() {
                        self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
                    }
                    drop(back);
                }
                drop(token);
            }
            drop(entry);
        }
        let left = kept.len();
        if let Ok(mut open) = self.open.try_lock() {
            open.extend(kept);
        }
        left
    }

    /// A generator's item yield: save what is current in our variables, then give the consumer
    /// its own back.
    pub(crate) fn switch_out(&self, py: Python<'_>, serial: u64) {
        let taken = {
            let mut open = lock(&self.open);
            open.get_mut(&serial)
                .map(|entry| (entry.token.take(), entry.otel_token.take()))
        };
        let Some((token, otel_token)) = taken else {
            return;
        };
        let otel = lock(&self.otel).clone();
        let saved = span_context::current_value(py);
        let saved_otel = otel
            .as_ref()
            .and_then(|otel| span_context::variable_value(py, otel.variable.as_ptr()));
        if let (Some(token), Some(otel)) = (otel_token, &otel) {
            if !span_context::reset_variable(py, otel.variable.as_ptr(), &token) {
                self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
            }
            drop(token);
        }
        if let Some(token) = token {
            if !span_context::reset(py, &token) {
                self.counts.reset_failed.fetch_add(1, Ordering::Relaxed);
            }
            drop(token);
        }
        let previous = {
            let mut open = lock(&self.open);
            open.get_mut(&serial).map(|entry| {
                (
                    std::mem::replace(&mut entry.saved, saved),
                    std::mem::replace(&mut entry.saved_otel, saved_otel),
                )
            })
        };
        drop(previous);
    }

    /// A generator's resume or throw: set what was current at its last item yield again.
    pub(crate) fn switch_in(&self, py: Python<'_>, serial: u64) {
        let taken = {
            let mut open = lock(&self.open);
            open.get_mut(&serial)
                .map(|entry| (entry.saved.take(), entry.saved_otel.take()))
        };
        let Some((saved, saved_otel)) = taken else {
            return;
        };
        let token = saved
            .as_ref()
            .and_then(|value| span_context::set(py, value.bind(py)));
        let otel = lock(&self.otel).clone();
        let otel_token = match (&otel, &saved_otel) {
            (Some(otel), Some(value)) => {
                span_context::set_variable(py, otel.variable.as_ptr(), value.bind(py))
            }
            _ => None,
        };
        let thread = span_context::thread_ident();
        let previous = {
            let mut open = lock(&self.open);
            open.get_mut(&serial).map(|entry| {
                entry.thread = thread;
                (
                    std::mem::replace(&mut entry.token, token),
                    std::mem::replace(&mut entry.otel_token, otel_token),
                )
            })
        };
        drop(previous);
        drop((saved, saved_otel));
    }

    /// The controller's tick: ends spans open longer than an hour, at most 1,024, and tops the
    /// table's pool up off the caller.
    pub(crate) fn tick(&self, mono_now: u64, queue: Option<&EventQueue>) -> usize {
        if !self.owns_process() {
            return 0;
        }
        let expired = lock(&self.table).expired(mono_now, MAX_AGE_NS, EXPIRY_PER_TICK);
        for span in &expired {
            self.end_span(*span, EXPIRED, mono_now, queue);
        }
        lock(&self.table).provision();
        expired.len()
    }

    /// Explicit shutdown's first step: every open span ends `shutdown`, written under the lock.
    pub(crate) fn shutdown(&self, mono_now: u64, queue: Option<&EventQueue>) -> usize {
        if !self.owns_process() {
            return 0;
        }
        let open = lock(&self.table).open();
        for span in &open {
            self.end_span(*span, SHUTDOWN, mono_now, queue);
        }
        open.len()
    }

    /// Counters for the SDK's stats.
    pub(crate) fn stats(&self) -> Vec<(String, usize)> {
        let mut stats: Vec<(String, usize)> = REASONS
            .iter()
            .zip(&self.counts.refused)
            .map(|(reason, count)| {
                (
                    format!("span_refused_{reason}"),
                    count.load(Ordering::Relaxed),
                )
            })
            .collect();
        stats.push((
            "spans_started".into(),
            self.counts.started.load(Ordering::Relaxed),
        ));
        stats.push((
            "spans_written".into(),
            self.counts.written.load(Ordering::Relaxed),
        ));
        stats.push((
            "span_context_set_failed".into(),
            self.counts.set_failed.load(Ordering::Relaxed),
        ));
        stats.push((
            "span_context_reset_failed".into(),
            self.counts.reset_failed.load(Ordering::Relaxed),
        ));
        stats.push(("spans_open".into(), lock(&self.table).open_count()));
        // 1 while the open span is also made current in OpenTelemetry's context (Struct is the
        // only tracer and the startup check held).
        stats.push((
            "span_otel_current".into(),
            usize::from(lock(&self.otel).is_some()),
        ));
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_past_a_batchs_definition_bound_is_refused_alone() {
        let named = |id: u8, definition: usize, plan: usize, revision: u64, entry: usize| Named {
            definition: ([id; 32], definition),
            entry: (plan, revision, None),
            entry_bytes: entry,
        };
        let big = crate::event_compact::MAX_BATCH_DEFINITION_BYTES / 4;
        // The same encoding and entry named again costs nothing more.
        let head = 200;
        assert!(batch_fit(head, (0..5).map(|_| named(1, big, 1, 1, 100))));
        // Four distinct encodings fill the definitions' bound exactly; a fifth would cross it.
        assert!(batch_fit(
            head,
            (1..=4u8).map(|n| named(n, big, usize::from(n), 1, 100))
        ));
        let five =
            (1..=5u8).map(|n| named(n, if n == 5 { 1 } else { big }, usize::from(n), 1, 100));
        assert!(!batch_fit(head, five));
        // One small encoding under many entries (another revision each, 8 KiB of code location):
        // the entries cross a batch's bytes, so the update that would add the last is refused.
        let room = struct_observation_codec::MAX_BATCH_BYTES
            - WIRE_RECORD_BYTES
            - struct_observation_codec::format2::MAX_TRAILER_BYTES
            - head
            - BATCH_SLACK_BYTES;
        let fits = (room / 8192) as u64;
        assert!(batch_fit(
            head,
            (0..fits).map(|r| named(1, 100, 1, r, 8192))
        ));
        assert!(!batch_fit(
            head,
            (0..=fits).map(|r| named(1, 100, 1, r, 8192))
        ));
        // A larger resource header leaves room for fewer entries.
        let large = 123_538;
        assert!(!batch_fit(
            large,
            (0..fits).map(|r| named(1, 100, 1, r, 8192))
        ));
    }

    #[test]
    fn trace_state_is_checked_as_opentelemetry_parses_it() {
        assert!(valid_trace_state(""));
        assert!(valid_trace_state("a=b,c=d"));
        assert!(!valid_trace_state("a=b,a=c"));
        assert!(!valid_trace_state("A=b"));
        assert!(!valid_trace_state("a"));
        // OpenTelemetry's key rules: a leading letter, at most one `@`, a lettered system.
        for bad in [
            "_key=v", "1key=v", "a@b@c=v", "a@1b=v", "a@=v", "@b=v", "a=", "a=b,,c=d", "a=b=c",
        ] {
            assert!(!valid_trace_state(bad), "{bad}");
        }
        for good in [
            "a=b",
            "1tenant@vendor=v",
            "a-b*c/d_e=x y",
            "a=b , c=d",
            "a=b\t,c=d",
        ] {
            assert!(valid_trace_state(good), "{good}");
        }
        assert_eq!(carried_trace_state("A=b".into()), "");
        // A long value or description is cut at a character to the codec's bound.
        let long = "é".repeat(struct_observation_codec::MAX_STRING_CHARS + 3);
        assert_eq!(
            bounded(&long).chars().count(),
            struct_observation_codec::MAX_STRING_CHARS
        );
        assert_eq!(bounded("short"), "short");
        assert_eq!(carried_trace_state("vendor=value".into()), "vendor=value");
        let long: Vec<String> = (0..33).map(|i| format!("k{i}=v")).collect();
        assert!(!valid_trace_state(&long.join(",")));
    }
}
