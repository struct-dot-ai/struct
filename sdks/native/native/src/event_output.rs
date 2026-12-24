//! Independent event output from already-owned capture values.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::metrics::{HeldMetrics as _, HeldOutputs as _};

use crate::{
    cpython::guard,
    delivery::{http, Delivery},
    event_budget::{Budget, EventExportBudget},
    event_compact::{BuiltinValue, CompactPlan, CompactResource, EncodingAllowance},
    event_layout::{
        is_event_path, layout_encodings, pairs, parse_layouts, Layout, OfferedEncoding,
    },
    event_queue::{
        EventQueue, HealthLimits, HealthSource, HeldQueue as _, Limits, OffReason, Offered,
        PlanSlot, RingSource,
    },
    monitoring::BoundaryCapture,
};
use pyo3::{
    class::gc::{PyTraverseError, PyVisit},
    prelude::*,
    types::{PyBytes, PyDict},
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use struct_capture_core::ValueIssue;

type Key = (u64, String, String);
pub(crate) use struct_observation_core::output_binding_budget::BindingKey;

/// Whether a span attribute key is redacted under the SDK's patterns (lowercase `fnmatch`
/// patterns matched against a lowercase key, as an event layout's are). Rust and CPython lowercase
/// some non-ASCII letters differently (Unicode table versions), so with any pattern configured a
/// non-ASCII key counts as redacted: a captured value is sent with the `redacted` state and no
/// value, and a static or link attribute refuses its output, rather than one escaping redaction.
pub(crate) fn span_key_redacted(patterns: &[String], key: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    if !key.is_ascii() {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    patterns
        .iter()
        .any(|pattern| crate::event_layout::fnmatch(&lower, pattern))
}

/// See `ObservationEvents::open_keys`.
#[derive(Default)]
struct OpenKeys {
    by_serial: HashMap<u64, BindingKey>,
    counts: HashMap<BindingKey, usize>,
    /// Per key, the registrations whose end waits for its last open invocation.
    deferred: HashMap<BindingKey, Deferred>,
    binding_budget: crate::output_binding_budget::BindingBudget,
}

/// A key's registrations ended while one of its invocations was open: they end with its last.
#[derive(Default, Clone, Copy)]
struct Deferred {
    metrics: bool,
    spans: bool,
    /// The binding's event layouts and the compact plans their outputs hold.
    layouts: bool,
    binding_charge: bool,
}

/// A binding's span outputs and its `code.*` facts, read off the GIL.
pub(crate) type PreparedSpans = (Vec<crate::spans::plan::SpanOutput>, Vec<(String, Value)>);
/// One layout registration: its key, the layout document and the optional encoding beside it.
pub(crate) type Registration<'a> = (u64, String, String, &'a [u8], Option<&'a [u8]>);
/// One layout parsed with the GIL released, with its required compact plan.
type PreparedEncoding = (CompactPlan, usize, Arc<EventQueue>);
pub(crate) type ParsedLayout = Option<Vec<(Layout, PreparedEncoding)>>;
/// One entry of `register_many`: `(generation, observation, membership, layout, encoding)`.
type PyRegistration<'py> = (
    u64,
    String,
    String,
    Bound<'py, PyBytes>,
    Option<Bound<'py, PyBytes>>,
);

// Wait budgets come from the Python caller's platform-bounded deadline, not the HTTP cap.
fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value.max(0.0)).unwrap_or(Duration::ZERO)
}
fn schedule_delay(value: f64) -> Option<Duration> {
    (value.is_finite() && (0.0..=3600.0).contains(&value)).then(|| seconds(value))
}
/// Swaps the active metric set out and hands it to delivery. A swap is only skipped, and counted,
/// while the previous set is still in the handoff slot (no sender has taken it yet) or no spare
/// set is ready: this waits for both, with the GIL released. False once `until` passes, or when
/// compact has stopped and nothing measured before that is left.
fn swap_metrics(
    py: Python<'_>,
    compact: &EventQueue,
    metrics: &crate::metrics::owner::Metrics,
    until: Instant,
) -> bool {
    while !(compact.compact_off() && metrics.active_series(py) == 0) {
        if metrics.can_swap() && guard::contain(|| compact.tick_metrics(py, true)).unwrap_or(false)
        {
            return true;
        }
        if Instant::now() >= until {
            break;
        }
        py.detach(|| std::thread::sleep(Duration::from_millis(10)));
    }
    false
}
/// The user agent of every request Rust delivery sends for the Python SDK (the SDK's Rust
/// delivery tests tell Rust's batches from Python's by it).
const USER_AGENT: &str = "struct-sdk-python-native";
/// The health lane's bounds, chosen for the reporter's passes: 16,384 records holds a pass of 256
/// changes and 128 conditions, each with up to 32 representative IDs. 4 MiB is a chosen byte
/// bound, not that pass's worst case: a pass of long condition keys repeats each key in every
/// representative record, and the lane refuses what does not fit, counted.
const HEALTH_RECORDS: usize = 16_384;
const HEALTH_BYTES: usize = 4 * 1024 * 1024;
/// How long a health record waits for the rest of its reporter pass, which offers its records
/// together, before its batch is due. The ring's longer delay would make every report wait.
const HEALTH_DELAY: Duration = Duration::from_millis(50);
const MAX_LAYOUT_BYTES: usize = 1024 * 1024;
const MAX_LAYOUTS: usize = 20000;
pub(crate) const MAX_LAYOUT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// Encodings have their own bounds, so one never takes room a layout needs. Past either bound
/// the registration is refused: no compact plan, nothing registered, nothing captured.
const MAX_ENCODING_BYTES: usize = 2 * 64 * 1024;
/// Every compact plan alive in this owner, counted by the encoding it was prepared from: the
/// plans of registered bindings and the plans of unregistered ones that queued records still
/// hold (`EncodingAllowance`). A plan is counted once, not once per record.
const MAX_ENCODING_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// A health condition record's values: Observation ID, condition key, reason, code, process
/// sequence, overflow count.
type HealthCondition = (String, String, String, String, i64, i64);
/// A representative ID record's values: condition key, process sequence, Observation ID.
type HealthId = (String, i64, String);
type HealthDetail = (String, i64, String, String);
type HealthPlans = (PlanSlot, PlanSlot, Option<PlanSlot>);

/// What the compact queue is made from, kept until the first binding with a compact plan
/// registers, or the first health records are offered.
struct CompactSeed {
    budget: Arc<Budget>,
    limits: Limits,
    resource: CompactResource,
}

/// The owner's configuration document read into the compact queue's seed. `None` for a document
/// that is invalid, or whose resource the format cannot carry (an array mixing types, a null, a
/// number outside signed 64 bits, or past the format's bounds): then there is no owner.
fn configured_seed(budget: Arc<Budget>, document: &[u8]) -> Option<CompactSeed> {
    if document.len() > MAX_LAYOUT_BYTES {
        return None;
    }
    let v: Value = serde_json::from_slice(document).ok()?;
    let attributes = pairs(v.get("resource")?)?;
    let schema_url = v.get("schema_url")?.as_str()?;
    let resource = CompactResource::prepare(&attributes, schema_url)?;
    let bounded = |key: &str, max: usize| -> Option<usize> {
        v.get(key)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0 && *n <= max)
    };
    let limits = Limits {
        record_bytes: bounded("record_bytes", 1 << 24)?,
        batch_records: bounded("batch_records", 10000)?,
        batch_bytes: bounded("batch_bytes", 1 << 28)?,
        delay: schedule_delay(v.get("delay")?.as_f64()?)?,
    };
    Some(CompactSeed {
        budget,
        limits,
        resource,
    })
}
/// A binding's native event outputs: one layout per event output of its definition (a single
/// event, every event of a point definition with several outputs, or every event rule of a
/// paired definition), registered together or not at all, so a binding's events take one path.
struct Binding {
    outputs: Vec<OutputLayout>,
    size: usize,
}

/// A registered event output keeps its action path and compact plan.
struct OutputLayout {
    path: String,
    /// The plan this output's events travel as compact records under, and the slot the compact
    /// ring's records name it by. The plan carries its own share of the encodings' bound and
    /// returns it when the plan is freed, after its last queued record has left. A binding with
    /// an event output that has no plan is never registered, none of its outputs.
    compact: PlanSlot,
}

/// The compact queue's statistics before its ring starts: its own keys and its health lane's,
/// every count zero.
fn idle_stats(closed: bool, disabled: bool) -> BTreeMap<String, usize> {
    let mut stats: BTreeMap<String, usize> = crate::event_queue::STAT_KEYS
        .iter()
        .chain(crate::event_queue::HEALTH_STAT_KEYS.iter())
        .map(|key| ((*key).to_owned(), 0))
        .collect();
    stats.insert("closed".into(), usize::from(closed));
    stats.insert("disabled".into(), usize::from(disabled));
    stats
}

impl Binding {
    fn output(&self, path: &str) -> Option<&OutputLayout> {
        self.outputs.iter().find(|output| output.path == path)
    }
}

#[pyclass(module = "struct_sdk_native._native")]
pub(crate) struct ObservationEvents {
    armed: u64,
    context: Option<Py<PyAny>>,
    bindings: Mutex<HashMap<Key, Arc<Binding>>>,
    /// The sum of the registered layouts' sizes, kept under `bindings`' lock.
    layout_bytes: AtomicUsize,
    /// The compact queue and its ring, started by the first binding given a compact plan or the
    /// first health records.
    compact: std::sync::OnceLock<Arc<EventQueue>>,
    compact_seed: Mutex<Option<CompactSeed>>,
    /// How many registrations were given a compact plan. Diagnostic only.
    compact_plans: AtomicUsize,
    /// The room this owner's compact plans share, live and retired alike.
    encodings: Arc<EncodingAllowance>,
    /// Why compact was turned off before its ring started, so none will start: an
    /// `OffReason`'s code, 0 while it is on.
    off_early: std::sync::atomic::AtomicU8,
    /// The codec's built-in health plans (condition, representative ID, optional detail), prepared before the
    /// compact ring is published, whatever starts it, and kept for the owner's life. Startup
    /// takes this mutex with the GIL released; after publication, health callers take it with
    /// the GIL held. Kept only when both required plans were prepared.
    health: Mutex<Option<Arc<HealthPlans>>>,
    /// Set by `close`: no compact ring stays open after it. A ring a registration raced into
    /// starting is closed at once by that registration.
    closed: AtomicBool,
    /// Rust delivery of the compact ring: where its batches go, once Python configured it.
    delivery_route: Mutex<Option<(http::Route, crate::delivery::retry::Policy)>>,
    /// The latest routing set Python resolved, for senders that start later.
    routing: Mutex<Option<(u64, Arc<http::Client>)>>,
    /// The senders, started with the compact ring.
    delivery: std::sync::OnceLock<Delivery>,
    /// The controller's last tick (`retire`), on `monotonic_nanos`; 0 before the first. Its age
    /// is reported on the configuration request and in every compact batch's trailer (the
    /// compact queue shares it), so a starved controller is visible.
    last_tick: Arc<std::sync::atomic::AtomicU64>,
    /// The trace source. `Some`: the OpenTelemetry API, read natively when the current span's
    /// class is proved, and through `context` (the span's own `get_span_context()`, one Python
    /// call) when the native read cannot decide the span. `None`: `context` is called on every
    /// event. Only the ddtrace source uses that path.
    native_context: Option<crate::context_native::NativeContext>,
    /// Event attempts whose live trace context could not be read or proved; each keeps its own
    /// outcome, including a refusal before delivery.
    context_unproven: AtomicUsize,
    /// Event attempts whose context came from the Python source without trace IDs, and with:
    /// ddtrace's, or, with an SDK that predates the native read, the OpenTelemetry callable. Each
    /// attempt keeps its own outcome, as `context_unproven` does.
    context_empty: AtomicUsize,
    context_traced: AtomicUsize,
    /// Admitted events with a string cut to Struct's limit: the branch's `truncated` note.
    truncated: AtomicUsize,
    /// This SDK instance's metric tables, made with the compact ring by the first metric binding
    /// or self-metric report: metric points travel in its batches.
    metrics: std::sync::OnceLock<Arc<crate::metrics::owner::Metrics>>,
    /// Each binding's metric outputs and the instrument registry.
    metric_outputs: crate::metrics::binding::MetricOutputs,
    /// Metric outputs not captured because no metric tables could run (the compact ring is off).
    metrics_unavailable: AtomicUsize,
    /// The process's native Observation spans: the span table, each binding's span outputs and
    /// each open invocation's context tokens (`spans/owner.rs`).
    spans: crate::spans::owner::SpanOwner,
    /// Open paired invocations by their binding's key, and the unregistrations deferred while
    /// one is open: a key's metric, span and event-layout registrations stay until its own last
    /// invocation ends, since that invocation's later captures add, contribute or emit under them. Kept natively
    /// so a pair whose outputs are all native needs no Python consumer at all.
    open_keys: Mutex<OpenKeys>,
}
impl ObservationEvents {
    /// Whether a binding's events are native: it registered a layout for each of its event
    /// outputs. Holders of the bindings mutex all hold the GIL, as the caller does.
    pub(crate) fn has_event_layouts(&self, key: &BindingKey) -> bool {
        match self.bindings.try_lock() {
            Ok(bindings) => bindings.contains_key(key),
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().contains_key(key),
            Err(TryLockError::WouldBlock) => false,
        }
    }
    /// A paired invocation under `key` started (its `started` record).
    pub(crate) fn invocation_opened(&self, serial: u64, key: BindingKey) {
        let mut open = self
            .open_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if open.by_serial.contains_key(&serial) {
            return;
        }
        let count = open.counts.entry(key.clone()).or_default();
        *count = count.saturating_add(1);
        open.by_serial.insert(serial, key);
    }
    /// A paired invocation ended (completed, stopped or cleaned up; once counts). When it was
    /// its key's last, the registrations deferred under that key end now.
    pub(crate) fn invocation_closed(&self, py: Python<'_>, serial: u64) {
        let due = {
            let mut open = self
                .open_keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(key) = open.by_serial.remove(&serial) else {
                return;
            };
            let left = open
                .counts
                .get(&key)
                .map_or(0, |count| count.saturating_sub(1));
            if left > 0 {
                open.counts.insert(key, left);
                return;
            }
            open.counts.remove(&key);
            open.deferred.remove(&key).map(|deferred| (key, deferred))
        };
        if let Some((key, deferred)) = due {
            if deferred.metrics {
                self.end_metrics(py, &key);
            }
            if deferred.spans {
                self.end_spans_of(&key);
            }
            if deferred.layouts {
                self.end_layouts_of(&key);
            }
            if deferred.binding_charge {
                self.end_binding_charge(&key);
            }
        }
    }
    /// Defers ending `key`'s registrations named in `ending` while an invocation is open under
    /// it. True when deferred.
    fn defer_while_open(&self, key: &BindingKey, ending: Deferred) -> bool {
        let mut open = self
            .open_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !open.counts.contains_key(key) {
            return false;
        }
        let entry = open.deferred.entry(key.clone()).or_default();
        entry.metrics |= ending.metrics;
        entry.spans |= ending.spans;
        entry.layouts |= ending.layouts;
        entry.binding_charge |= ending.binding_charge;
        true
    }

    pub(crate) fn reserve_binding(
        &self,
        key: BindingKey,
        reuse: Option<&BindingKey>,
        bytes: usize,
        limits: (usize, usize),
    ) -> bool {
        self.armed == crate::fork::generation()
            && self
                .open_keys
                .lock()
                .is_ok_and(|mut open| open.binding_budget.reserve(key, reuse, bytes, limits))
    }

    #[cfg(feature = "adapter-test-surface")]
    pub(crate) fn set_binding_test_limits(&self, limits: (usize, usize)) {
        if self.armed == crate::fork::generation() {
            if let Ok(mut open) = self.open_keys.lock() {
                open.binding_budget.set_test_limits(limits);
            }
        }
    }

    fn end_binding_charge(&self, key: &BindingKey) {
        if let Ok(mut open) = self.open_keys.lock() {
            open.binding_budget.release(key);
        }
    }
    /// Removes a binding's event layouts. Records already queued keep the compact plans they name.
    fn end_layouts_of(&self, key: &BindingKey) {
        let _ = guard::contain(|| {
            if let Ok(mut b) = self.bindings.lock() {
                let removed = b.remove(key);
                if let Some(binding) = &removed {
                    let total = self.layout_bytes.load(Ordering::Relaxed);
                    self.layout_bytes
                        .store(total.saturating_sub(binding.size), Ordering::Relaxed);
                }
                drop(b);
                drop(removed);
            }
        });
    }
    fn end_metrics(&self, py: Python<'_>, key: &BindingKey) {
        if let (Some(metrics), Some(queue)) = (self.metrics.get(), self.compact.get()) {
            let _ = guard::contain(|| self.metric_outputs.unregister_held(py, metrics, queue, key));
        }
    }
    fn end_spans_of(&self, key: &BindingKey) {
        let _ = guard::contain(|| self.spans.unregister(key));
    }
    /// Registers all of a slice's prepared metrics, including partial successes. The caller
    /// withdraws the slice's keys if any instruments are refused.
    pub(crate) fn register_prepared_metrics(
        &self,
        py: Python<'_>,
        entries: Vec<(BindingKey, Vec<crate::metrics::binding::PreparedMetric>)>,
    ) -> Vec<(usize, usize, usize)> {
        if self.armed != crate::fork::generation() {
            return vec![(0, 0, 0); entries.len()];
        }
        if entries.iter().all(|(_, prepared)| prepared.is_empty()) {
            return vec![(0, 0, 0); entries.len()];
        }
        // The owner first: making it starts the compact ring this checks.
        let metrics = self.metrics_owner(py);
        let queue = self.compact.get().filter(|queue| !queue.compact_off());
        let (Some(metrics), Some(queue)) = (metrics, queue) else {
            // No metric tables can run here (the compact ring is off): its metrics are not
            // captured, and counted; the binding's other outputs are unaffected.
            let unavailable = entries
                .iter()
                .map(|(_, prepared)| prepared.len())
                .sum::<usize>();
            self.metrics_unavailable
                .fetch_add(unavailable, Ordering::Relaxed);
            return entries
                .iter()
                .map(|(_, outputs)| (0, 0, outputs.len()))
                .collect();
        };
        entries
            .into_iter()
            .map(|(key, prepared)| {
                if prepared.is_empty() {
                    return (0, 0, 0);
                }
                let outcome = guard::contain(|| {
                    self.metric_outputs
                        .register_held(py, &metrics, queue, key, prepared)
                })
                .unwrap_or_default();
                (
                    outcome.metrics,
                    outcome.conflicts.saturating_add(outcome.unprovisioned),
                    0,
                )
            })
            .collect()
    }
    /// Registers the span outputs prepared with the SDK's redaction policy and selected code.
    pub(crate) fn register_prepared_spans(
        &self,
        py: Python<'_>,
        entries: Vec<(BindingKey, PreparedSpans)>,
        redacted: &dyn Fn(&str) -> bool,
    ) -> Vec<usize> {
        if self.armed != crate::fork::generation() {
            return vec![0; entries.len()];
        }
        if entries.iter().all(|(_, (outputs, _))| outputs.is_empty()) {
            return vec![0; entries.len()];
        }
        let queue = match self.compact.get() {
            Some(queue) => Some(Arc::clone(queue)),
            None => py
                .detach(|| guard::contain(|| self.start_compact(|_| true)))
                .ok()
                .flatten(),
        }
        .filter(|queue| !queue.compact_off());
        let Some(queue) = queue else {
            return vec![0; entries.len()];
        };
        entries
            .into_iter()
            .map(|(key, (outputs, code))| {
                let observation = key.1.clone();
                guard::contain(|| {
                    self.spans.register(
                        &queue,
                        &self.encodings,
                        key,
                        outputs,
                        &crate::spans::owner::BindingSource {
                            observation: &observation,
                            code: &code,
                            redacted,
                        },
                    )
                })
                .unwrap_or(0)
            })
            .collect()
    }
    /// The open Observation span and an ended span's handle, for an event.
    pub(crate) fn span_lookup(&self, py: Python<'_>) -> crate::spans::owner::Lookup {
        self.spans.lookup(py)
    }
    /// Read the customer's current span when an Observation span needs a parent.
    /// Use the native reader when available, otherwise call the configured
    /// Python context source at most once per span.
    fn read_context_at_start(&self, py: Python<'_>) -> Option<crate::spans::owner::CustomerParent> {
        let context = self.context.as_ref()?;
        match &self.native_context {
            Some(native) => native.read_at_span_start(py, context),
            // ddtrace, or no native read: IDs only, so no trace state.
            None => context
                .call0(py)
                .map_err(|error| crate::host_interrupt::keep_if_hosts(py, &error))
                .ok()
                .and_then(|answer| crate::context_native::exact_ids(answer.bind(py)))
                .map(|(trace, span, flags)| (trace, span, flags, String::new(), None)),
        }
    }
    /// A paired invocation's start: its span, if its start ran the `span` output.
    pub(crate) fn span_start(
        &self,
        py: Python<'_>,
        at: &crate::spans::owner::Capture<'_>,
        serial: u64,
    ) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let queue = self.compact.get().map(AsRef::as_ref);
        let at = crate::spans::owner::Capture { queue, ..*at };
        self.spans
            .start(py, &at, serial, || self.read_context_at_start(py));
    }
    /// The `span_update` outputs a capture ran.
    pub(crate) fn span_update(
        &self,
        py: Python<'_>,
        at: &crate::spans::owner::Capture<'_>,
        serial: Option<u64>,
    ) {
        if self.armed == crate::fork::generation() {
            let queue = self.compact.get().map(AsRef::as_ref);
            let at = crate::spans::owner::Capture { queue, ..*at };
            self.spans.update(py, &at, serial);
        }
    }
    /// The invocation's terminal on its own thread: end its span (if still open) and reset its
    /// context.
    pub(crate) fn span_end(&self, py: Python<'_>, serial: u64, completion: u8, mono_now: u64) {
        if self.armed == crate::fork::generation() {
            let queue = self.compact.get().map(AsRef::as_ref);
            self.spans.end(py, serial, completion, mono_now, queue);
        }
    }
    /// Stop, expiry or shutdown from any thread: end the span; its context stays until the frame
    /// exits.
    pub(crate) fn span_close(&self, serial: u64, completion: u8, mono_now: u64) {
        if self.armed == crate::fork::generation() {
            let queue = self.compact.get().map(AsRef::as_ref);
            self.spans.close(serial, completion, mono_now, queue);
        }
    }
    /// A frame freed with no exit event.
    pub(crate) fn span_forget(&self, serial: u64, mono_now: u64) {
        if self.armed == crate::fork::generation() {
            let queue = self.compact.get().map(AsRef::as_ref);
            self.spans.forget(serial, mono_now, queue);
        }
    }
    /// A generator's item yield (`resumed` false) or resume.
    pub(crate) fn span_switch(&self, py: Python<'_>, serial: u64, resumed: bool) {
        if self.armed != crate::fork::generation() {
            return;
        }
        if resumed {
            self.spans.switch_in(py, serial);
        } else {
            self.spans.switch_out(py, serial);
        }
    }
    /// The metric tables, made now (and the compact ring started, with Rust delivery) if they
    /// were not. `None` when the compact ring cannot run: then no metric is captured.
    fn metrics_owner(&self, py: Python<'_>) -> Option<Arc<crate::metrics::owner::Metrics>> {
        if let Some(metrics) = self.metrics.get() {
            return Some(Arc::clone(metrics));
        }
        let queue = match self.compact.get() {
            Some(queue) => Arc::clone(queue),
            // Waits only while a registration starts the ring, so with the GIL released.
            None => py
                .detach(|| guard::contain(|| self.start_compact(|_| true)))
                .ok()
                .flatten()?,
        };
        if queue.compact_off() || self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let metrics = self.metrics.get_or_init(|| {
            Arc::new(crate::metrics::owner::Metrics::new(
                self.armed,
                crate::metrics::table::unix_now(),
                crate::event_queue::monotonic_nanos(),
            ))
        });
        queue.attach_metrics(Arc::clone(metrics));
        let _ = guard::contain(|| self.metric_outputs.install_builtins(py, metrics, &queue));
        Some(Arc::clone(metrics))
    }

    /// What a collection outside the regular interval needs, and when `timeout` seconds are over.
    /// `None` without metrics, and in a forked child.
    fn metric_swap(
        &self,
        timeout: f64,
    ) -> Option<(&EventQueue, &crate::metrics::owner::Metrics, Instant)> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let until = Instant::now().checked_add(seconds(timeout))?;
        Some((self.compact.get()?, self.metrics.get()?, until))
    }

    /// Adds a capture's metric outputs natively, with the GIL held on the caller's thread.
    /// Returns how many of its actions were metric outputs it handled.
    pub(crate) fn consume_metrics(
        &self,
        py: Python<'_>,
        generation: u64,
        observation: &str,
        membership: &str,
        capture: &BoundaryCapture,
    ) -> usize {
        if self.armed != crate::fork::generation() {
            return 0;
        }
        let Some(metrics) = self.metrics.get() else {
            return 0;
        };
        // Once compact has stopped (a route that can never take its batches, say), nothing more
        // is added: each metric output is counted `metrics_unavailable` instead.
        let adding = self.compact.get().is_some_and(|queue| !queue.compact_off());
        let handled = self.metric_outputs.add_held(
            py,
            metrics,
            (generation, observation, membership),
            capture,
            adding,
            crate::metrics::table::unix_now,
        );
        if !adding {
            self.metrics_unavailable
                .fetch_add(handled, Ordering::Relaxed);
        }
        handled
    }
    /// Which entries the layout caps can take, in order, counting what each replaces. Taken with
    /// the GIL held, as every holder of the bindings mutex is.
    fn admissible(&self, entries: &[Registration<'_>]) -> Option<Vec<bool>> {
        guard::contain(|| {
            let bindings = self.bindings.lock().ok()?;
            let mut total = self.layout_bytes.load(Ordering::Relaxed);
            let mut count = bindings.len();
            // The size each key will hold once the entries admitted so far are inserted.
            let mut staged: HashMap<Key, usize> = HashMap::new();
            Some(
                entries
                    .iter()
                    .map(|(generation, observation, membership, document, _)| {
                        let key = (*generation, observation.clone(), membership.clone());
                        let prior = staged
                            .get(&key)
                            .copied()
                            .or_else(|| bindings.get(&key).map(|b| b.size));
                        let after = total
                            .saturating_sub(prior.unwrap_or(0))
                            .saturating_add(document.len());
                        let fits = document.len() <= MAX_LAYOUT_BYTES
                            && (prior.is_some() || count < MAX_LAYOUTS)
                            && after <= MAX_LAYOUT_TOTAL_BYTES;
                        if fits {
                            total = after;
                            if prior.is_none() {
                                count = count.saturating_add(1);
                            }
                            staged.insert(key, document.len());
                        }
                        fits
                    })
                    .collect(),
            )
        })
        .ok()
        .flatten()
    }

    /// A compact plan for `layout` from the server's `encoding` document, prepared against the
    /// compact ring's resource and not yet admitted, with the encoding's size; starts that ring
    /// for the first one. `None` refuses the registration. Off a caller's thread.
    fn compact_plan(
        &self,
        observation: &str,
        layout: &Layout,
        encoding: Option<&[u8]>,
    ) -> Option<(CompactPlan, usize, Arc<EventQueue>)> {
        // After `close` no binding gets a compact plan, whether or not the ring started.
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let encoding = encoding.filter(|text| text.len() <= MAX_ENCODING_BYTES)?;
        let offered: Value = serde_json::from_slice(encoding).ok()?;
        let offered = OfferedEncoding::parse(&offered)?;
        // Prepared against the seed first: a plan this resource can't carry starts no ring.
        let queue = self.start_compact(|resource| {
            layout
                .compact_plan(observation, &offered, resource)
                .is_some()
        })?;
        // Compact turned off after the ring started: no new binding.
        if queue.compact_off() {
            return None;
        }
        let plan = layout.compact_plan(observation, &offered, queue.compact_resource())?;
        // Charged the encoding's own canonical text, not the document it travelled in.
        Some((plan, offered.definition.len(), queue))
    }

    /// The compact ring, started now if it has not been and `admits` the resource it would carry.
    /// `None` after `close`, when compact was turned off before the ring started, or when the
    /// ring cannot start. Waits on the seed's lock, so never with the GIL held.
    fn start_compact(
        &self,
        admits: impl FnOnce(&CompactResource) -> bool,
    ) -> Option<Arc<EventQueue>> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        if let Some(queue) = self.compact.get() {
            return Some(Arc::clone(queue));
        }
        let mut seed = self.compact_seed.lock().ok()?;
        // Another caller may have started the ring while this one waited.
        if let Some(queue) = self.compact.get() {
            return Some(Arc::clone(queue));
        }
        if !admits(&seed.as_ref()?.resource) {
            return None;
        }
        let CompactSeed {
            budget,
            limits,
            resource,
        } = seed.take()?;
        let Some(queue) = EventQueue::new_compact(
            budget,
            limits,
            resource,
            Arc::clone(&self.last_tick),
            crate::event_queue::host_reasons,
        ) else {
            // No ring (no address space, no thread, no randomness): reported as compact off, and
            // no binding registers.
            self.turn_off_early(OffReason::RingUnavailable);
            return None;
        };
        // Health records wait in a lane of their own, never in the ring, and their own sender
        // takes them: a report never waits behind captured events or a full ring.
        queue.attach_health(HealthLimits {
            records: HEALTH_RECORDS,
            bytes: HEALTH_BYTES,
            delay: limits.delay.min(HEALTH_DELAY),
        });
        // The built-in health plans take their slots before the ring is published: the plan
        // table is empty, so health never finds it full later; and nothing can yet reach the
        // health lock held here, so no caller holding the GIL (a shutdown's last health
        // records) ever waits on it.
        let _ = guard::contain(|| self.health_plans(&queue));
        let queue = Arc::clone(self.compact.get_or_init(|| queue));
        // A `close` that ran while this ring started may not have seen it: it is closed here
        // then. Pairs with the fence in `close`.
        fence(Ordering::SeqCst);
        if self.closed.load(Ordering::SeqCst) {
            let _ = guard::contain(|| queue.close());
            return None;
        }
        self.start_delivery(&queue);
        Some(queue)
    }

    /// The built-in health plans, registered in the compact ring once, for the owner's life,
    /// as soon as the ring starts (`start_compact`). `None` only if the ring cannot carry them.
    fn health_plans(&self, queue: &Arc<EventQueue>) -> Option<Arc<HealthPlans>> {
        use struct_observation_codec::format2::health;
        let mut held = self.health.lock().ok()?;
        if let Some(plans) = held.as_ref() {
            return Some(Arc::clone(plans));
        }
        if queue.plan_slots_full() {
            // As a registration does: plans whose records have all left the ring free their
            // slots first.
            queue.collect_retired_plans(false);
        }
        let resource = queue.compact_resource();
        let plan = |definition| {
            CompactPlan::builtin(definition, resource)
                .and_then(|plan| queue.register_plan(Arc::new(plan)))
        };
        let plans = Arc::new((
            plan(health::condition())?,
            plan(health::representative_id())?,
            plan(health::detail()),
        ));
        *held = Some(Arc::clone(&plans));
        Some(plans)
    }

    /// The compact queue for health records, started now if no binding has started it. `None`
    /// when this owner sends no compact batches: in a forked child it isn't armed in, when the
    /// ring can't start, compact is off or after `close`.
    fn health_queue(&self, py: Python<'_>) -> Option<Arc<EventQueue>> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let queue = match self.compact.get() {
            Some(queue) => Arc::clone(queue),
            // Waits only while a registration starts the ring, so with the GIL released.
            None => py
                .detach(|| guard::contain(|| self.start_compact(|_| true)))
                .ok()
                .flatten()?,
        };
        if queue.compact_off() || self.closed.load(Ordering::SeqCst) {
            return None;
        }
        Some(queue)
    }

    /// Builds each health record under its built-in plan and hands it to `offer`, which says
    /// whether it was admitted. Returns `(admitted, refused)`; a fault part way through leaves
    /// what was queued queued, and the rest counts refused, never sent another way.
    fn offer_health_with(
        &self,
        queue: &Arc<EventQueue>,
        conditions: Vec<HealthCondition>,
        ids: Vec<HealthId>,
        details: Vec<HealthDetail>,
        offer: impl Fn(&PlanSlot, &crate::event_compact::CompactRecord) -> bool,
    ) -> (usize, usize) {
        let total = conditions
            .len()
            .saturating_add(ids.len())
            .saturating_add(details.len());
        let Some(plans) = guard::contain(|| self.health_plans(queue)).ok().flatten() else {
            return (0, total);
        };
        let (condition, representative, detail) = &*plans;
        let admitted = std::cell::Cell::new(0usize);
        let refused = std::cell::Cell::new(0usize);
        let offered = guard::contain(|| {
            let one = |slot: &PlanSlot, values: &[BuiltinValue<'_>]| {
                let handled = slot
                    .plan()
                    .builtin_record(values)
                    .is_some_and(|record| offer(slot, &record));
                let tally = if handled { &admitted } else { &refused };
                tally.set(tally.get().saturating_add(1));
            };
            for (observation, key, reason, code, sequence, overflow) in &conditions {
                one(
                    condition,
                    &[
                        BuiltinValue::Str(observation),
                        BuiltinValue::Str(key),
                        BuiltinValue::Str(reason),
                        BuiltinValue::Str(code),
                        BuiltinValue::Int(*sequence),
                        BuiltinValue::Int(*overflow),
                    ],
                );
            }
            for (key, sequence, observation) in &ids {
                one(
                    representative,
                    &[
                        BuiltinValue::Str(key),
                        BuiltinValue::Int(*sequence),
                        BuiltinValue::Str(observation),
                    ],
                );
            }
            if let Some(slot) = detail {
                for (key, sequence, code, message) in &details {
                    one(
                        slot,
                        &[
                            BuiltinValue::Str(key),
                            BuiltinValue::Int(*sequence),
                            BuiltinValue::Str(code),
                            BuiltinValue::Str(message),
                        ],
                    );
                }
            } else {
                refused.set(refused.get().saturating_add(details.len()));
            }
        });
        let admitted = admitted.get();
        match offered {
            Ok(()) => (admitted, refused.get()),
            Err(_) => (admitted, total.saturating_sub(admitted)),
        }
    }

    /// Registers each entry whose layout fits the caps and whose encoding gives it a compact
    /// plan. False for any other: no or an unusable encoding, compact off, after `close`, or a
    /// forked child, which leave what the key held; or no room left for its plan once what the
    /// key held gave its own back, which leaves nothing at the key.
    pub(crate) fn register_all(&self, py: Python<'_>, entries: Vec<Registration<'_>>) -> Vec<bool> {
        if self.armed != crate::fork::generation() {
            return vec![false; entries.len()];
        }
        // With unique batch keys, as the controller sends, parsed layouts fit the registry caps. The
        // insert checks again: another registration may land while this one parses.
        let Some(admissible) = self.admissible(&entries) else {
            return vec![false; entries.len()];
        };
        // Parse with the GIL released, then insert holding it: every holder of the bindings mutex
        // holds the GIL, so a capture (which holds it too) never finds the mutex taken.
        let parsed: Vec<ParsedLayout> = py.detach(|| {
            entries
                .iter()
                .zip(&admissible)
                .map(|((_, observation, _, document, encoding), admissible)| {
                    admissible
                        .then(|| self.parse_layout(observation, document, *encoding))
                        .flatten()
                })
                .collect()
        });
        self.insert_layouts(
            entries
                .into_iter()
                .zip(parsed)
                .map(
                    |((generation, observation, membership, document, _), parsed)| {
                        (generation, observation, membership, document.len(), parsed)
                    },
                )
                .collect(),
        )
    }

    /// A binding's parsed layouts and their compact plans, prepared with the GIL released.
    /// `None` when any layout fails to parse or this owner no longer owns the process.
    pub(crate) fn parse_layout(
        &self,
        observation: &str,
        document: &[u8],
        encoding: Option<&[u8]>,
    ) -> ParsedLayout {
        guard::contain(|| {
            let layouts = parse_layouts(document)?;
            let encodings = layout_encodings(encoding, &layouts);
            // Parsing is detached: recheck ownership before any existing mutex access.
            if self.armed != crate::fork::generation() {
                return None;
            }
            // A binding's event layouts all require a plan.
            layouts
                .into_iter()
                .zip(encodings)
                .map(|(layout, encoding)| {
                    let prepared = self.compact_plan(observation, &layout, encoding.as_deref())?;
                    Some((layout, prepared))
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok()
        .flatten()
    }

    /// Insert parsed layouts, each `(generation, observation, membership, document size,
    /// parsed)`, with the GIL held: whether each registered. The registry caps are checked here.
    pub(crate) fn insert_layouts(
        &self,
        entries: Vec<(u64, String, String, usize, ParsedLayout)>,
    ) -> Vec<bool> {
        // Parsing was detached: recheck ownership before any existing mutex access.
        if self.armed != crate::fork::generation() {
            return vec![false; entries.len()];
        }
        entries
            .into_iter()
            .map(|(generation, observation, membership, size, parsed)| {
                let Some(layouts) = parsed else {
                    return false;
                };
                guard::contain(|| {
                    let Ok(mut bindings) = self.bindings.lock() else {
                        return false;
                    };
                    // As `admissible` counts it: a replacement frees what it replaces.
                    let total = self.layout_bytes.load(Ordering::Relaxed);
                    let prior = bindings
                        .get(&(generation, observation.clone(), membership.clone()))
                        .map(|b| b.size);
                    if (prior.is_none() && bindings.len() >= MAX_LAYOUTS)
                        || total
                            .saturating_sub(prior.unwrap_or(0))
                            .saturating_add(size)
                            > MAX_LAYOUT_TOTAL_BYTES
                    {
                        return false;
                    }
                    let key = (generation, observation, membership);
                    // A layout registered again under a key whose end was deferred stays.
                    if let Some(deferred) = self
                        .open_keys
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .deferred
                        .get_mut(&key)
                    {
                        deferred.layouts = false;
                    }
                    // Releasing the previous registration returns its room unless the queue
                    // still holds its plans. If one new plan cannot be admitted, drop them all.
                    let replaced = bindings.remove(&key);
                    let total = total.saturating_sub(replaced.as_ref().map_or(0, |b| b.size));
                    drop(replaced);
                    let outputs = layouts
                        .into_iter()
                        .map(|(layout, (plan, bytes, queue))| {
                            if !self.encodings.has_room(bytes) || queue.plan_slots_full() {
                                queue.collect_retired_plans(true);
                            }
                            if queue.compact_off() {
                                return None;
                            }
                            let compact = self
                                .encodings
                                .admit(plan, bytes)
                                .and_then(|plan| queue.register_plan(plan))?;
                            Some(OutputLayout {
                                path: layout.path,
                                compact,
                            })
                        })
                        .collect::<Option<Vec<_>>>();
                    let Some(outputs) = outputs else {
                        self.layout_bytes.store(total, Ordering::Relaxed);
                        return false;
                    };
                    self.compact_plans
                        .fetch_add(outputs.len(), Ordering::Relaxed);
                    bindings.insert(key, Arc::new(Binding { outputs, size }));
                    self.layout_bytes
                        .store(total.saturating_add(size), Ordering::Relaxed);
                    drop(bindings);
                    true
                })
                .unwrap_or(false)
            })
            .collect()
    }

    /// Starts Rust delivery of the compact ring, if Python configured it. Off a caller's thread.
    fn start_delivery(&self, queue: &Arc<EventQueue>) {
        let Some((route, policy)) = self.delivery_route.lock().ok().and_then(|mut r| r.take())
        else {
            return;
        };
        queue.connect_reader();
        // One data sender and the health lane's one: at most two connections, and health never
        // waits behind captured events or their retries. Health batches retry as data's do.
        let delivery = self.delivery.get_or_init(|| {
            Delivery::with_health(
                Arc::new(RingSource(Arc::clone(queue))),
                route,
                policy,
                1,
                Arc::new(HealthSource(Arc::clone(queue))),
                policy,
            )
        });
        if let Some((version, client)) = self.routing.lock().ok().and_then(|r| r.clone()) {
            delivery.set_routing(version, client);
        }
        delivery.start();
    }
}

#[pymethods]
impl ObservationEvents {
    #[new]
    #[pyo3(signature = (budget, context, document, native_context=false))]
    fn new(
        py: Python<'_>,
        budget: &EventExportBudget,
        context: Py<PyAny>,
        document: &[u8],
        native_context: bool,
    ) -> PyResult<Self> {
        // A forked child could not tell this queue from its parent's.
        if !crate::fork::guarded() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid event configuration",
            ));
        }
        let budget = budget.inner.clone();
        let seed = py
            .detach(|| guard::contain(|| configured_seed(budget, document)))
            .ok()
            .flatten()
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err("invalid event configuration")
            })?;
        Ok(Self {
            armed: crate::fork::generation(),
            context: Some(context),
            bindings: Mutex::new(HashMap::new()),
            layout_bytes: AtomicUsize::new(0),
            compact: std::sync::OnceLock::new(),
            compact_seed: Mutex::new(Some(seed)),
            compact_plans: AtomicUsize::new(0),
            encodings: EncodingAllowance::new(MAX_ENCODING_TOTAL_BYTES),
            off_early: std::sync::atomic::AtomicU8::new(0),
            health: Mutex::new(None),
            closed: AtomicBool::new(false),
            delivery_route: Mutex::new(None),
            routing: Mutex::new(None),
            delivery: std::sync::OnceLock::new(),
            last_tick: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            native_context: native_context.then(crate::context_native::NativeContext::default),
            context_unproven: AtomicUsize::new(0),
            context_empty: AtomicUsize::new(0),
            truncated: AtomicUsize::new(0),
            context_traced: AtomicUsize::new(0),
            metrics: std::sync::OnceLock::new(),
            spans: crate::spans::owner::SpanOwner::new(),
            open_keys: Mutex::new(OpenKeys::default()),
            metric_outputs: crate::metrics::binding::MetricOutputs::default(),
            metrics_unavailable: AtomicUsize::new(0),
        })
    }
    /// The SDK's own cumulative counters, reported by the controller on its tick: each built-in
    /// self-metric's series grows by what its counter grew since the last report. Starts the
    /// metric tables (and the compact ring) if they were not. Entries: name, attributes, value.
    fn report_self_metrics(
        &self,
        py: Python<'_>,
        entries: Vec<crate::metrics::binding::SelfMetricEntry>,
    ) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let Some(metrics) = self.metrics_owner(py) else {
            return;
        };
        if self.compact.get().is_some_and(|queue| queue.compact_off()) {
            return;
        }
        let _ = guard::contain(|| self.metric_outputs.report(py, &metrics, &entries));
    }
    /// Explicit shutdown's final metric collection, after capture stopped, waiting up to
    /// `timeout` seconds (`swap_metrics`). True once handed over; false without metrics or when
    /// the time ran out (the interval is abandoned then).
    fn collect_metrics(&self, py: Python<'_>, timeout: f64) -> bool {
        let Some((compact, metrics, until)) = self.metric_swap(timeout) else {
            return false;
        };
        let handed = swap_metrics(py, compact, metrics, until);
        if !handed {
            // The last interval is abandoned: counted, as the exit rule asks.
            let lost = metrics.active_series(py);
            let _ = guard::contain(|| compact.refuse_points("shutdown_abandoned", lost));
        }
        handed
    }
    /// Sends the metrics counted so far and counts on: collects them as the next interval would
    /// (`swap_metrics`), then waits, with the GIL released, until each of their batches was sent
    /// or given up. True without metrics; false when `timeout` seconds ran out first, and what
    /// was not collected stays for the next interval.
    fn flush_metrics(&self, py: Python<'_>, timeout: f64) -> bool {
        let Some((compact, metrics, until)) = self.metric_swap(timeout) else {
            return true;
        };
        swap_metrics(py, compact, metrics, until);
        py.detach(|| guard::contain(|| compact.wait_metrics(until)).unwrap_or(false))
    }
    /// Registers bindings' metric outputs from their definition records: each metric with an
    /// encoding is added natively from then on, under its instrument. Reading the records runs
    /// with the GIL released. Returns, per entry, the metrics registered, those refused (a name
    /// already another kind or unit here, or no table to be had) and those that cannot run in
    /// this process (no compact ring; counted `metrics_unavailable`, the binding kept).
    fn register_metrics(
        &self,
        py: Python<'_>,
        entries: Vec<(u64, String, String, Vec<u8>)>,
    ) -> Vec<(usize, usize, usize)> {
        if self.armed != crate::fork::generation() {
            return vec![(0, 0, 0); entries.len()];
        }
        let prepared: Vec<_> = py.detach(|| {
            entries
                .iter()
                .map(|(_, _, _, document)| {
                    guard::contain(|| {
                        let encodings =
                            crate::installer::encoding_blocks(document).unwrap_or_default();
                        crate::metrics::binding::prepare(document, &encodings, &|_| false)
                    })
                    .unwrap_or_default()
                })
                .collect()
        });
        self.register_prepared_metrics(
            py,
            entries
                .into_iter()
                .zip(prepared)
                .map(|((generation, observation, membership, _), prepared)| {
                    ((generation, observation, membership), prepared)
                })
                .collect(),
        )
    }
    #[pyo3(signature = (generation, observation, membership, document, encoding=None))]
    fn register(
        &self,
        py: Python<'_>,
        generation: u64,
        observation: String,
        membership: String,
        document: &[u8],
        encoding: Option<&[u8]>,
    ) -> bool {
        self.register_all(
            py,
            vec![(generation, observation, membership, document, encoding)],
        )
        .first()
        .copied()
        .unwrap_or(false)
    }
    /// `register` for a batch, with the GIL released once for all of it: giving it up per
    /// layout, beside a thread that holds it, costs up to a switch interval each time to get it
    /// back.
    fn register_many(&self, py: Python<'_>, entries: Vec<PyRegistration<'_>>) -> Vec<bool> {
        let entries: Vec<_> = entries
            .iter()
            .map(
                |(generation, observation, membership, document, encoding)| {
                    (
                        *generation,
                        observation.clone(),
                        membership.clone(),
                        document.as_bytes(),
                        encoding.as_ref().map(|encoding| encoding.as_bytes()),
                    )
                },
            )
            .collect();
        self.register_all(py, entries)
    }
    /// How many bindings have registered event layouts.
    fn layouts(&self) -> usize {
        if self.armed != crate::fork::generation() {
            return 0;
        }
        guard::contain(|| self.bindings.lock().map_or(0, |bindings| bindings.len())).unwrap_or(0)
    }

    /// Releases install admission after a key retires and its last paired invocation ends.
    fn release_binding(&self, generation: u64, observation: String, membership: String) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let key = (generation, observation, membership);
        let ending = Deferred {
            binding_charge: true,
            ..Deferred::default()
        };
        if !self.defer_while_open(&key, ending) {
            self.end_binding_charge(&key);
        }
    }

    /// Ends a binding's metric registration: an instrument no binding uses leaves the tables.
    fn unregister_metrics(
        &self,
        py: Python<'_>,
        generation: u64,
        observation: String,
        membership: String,
    ) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let key = (generation, observation, membership);
        let ending = Deferred {
            metrics: true,
            ..Deferred::default()
        };
        if !self.defer_while_open(&key, ending) {
            self.end_metrics(py, &key);
        }
    }
    /// Ends a binding's native layout and, unless `metrics` is false, its metric registration.
    /// The SDK keeps the metrics of a binding whose paired invocations are still open, since
    /// their terminal captures add under this key, and ends them with `unregister_metrics`. The
    /// layout of a key with a native invocation still open stays until that invocation ends, so
    /// its later events are written natively under it.
    #[pyo3(signature = (generation, observation, membership, metrics=true))]
    pub(crate) fn unregister(
        &self,
        py: Python<'_>,
        generation: u64,
        observation: String,
        membership: String,
        metrics: bool,
    ) {
        if self.armed == crate::fork::generation() {
            if metrics {
                self.unregister_metrics(py, generation, observation.clone(), membership.clone());
            }
            let key = (generation, observation, membership);
            let ending = Deferred {
                layouts: true,
                ..Deferred::default()
            };
            if !self.defer_while_open(&key, ending) {
                self.end_layouts_of(&key);
            }
        }
    }
    /// Test surface only: a due batch from the compact ring, so native tests can read what was
    /// queued. `None` once Rust delivery is configured, which owns the ring from then on.
    #[cfg(feature = "adapter-test-surface")]
    fn take(&self, py: Python<'_>, timeout: f64) -> Option<crate::event_queue::PyEventBatch> {
        // A forked child touches no inherited mutex.
        if self.armed != crate::fork::generation() {
            return None;
        }
        let compact = self.compact.get()?;
        let delivering = self.delivery.get().is_some()
            || self
                .delivery_route
                .lock()
                .ok()
                .is_none_or(|route| route.is_some());
        if delivering {
            return None;
        }
        py.detach(|| {
            guard::contain(|| compact.take(seconds(timeout)))
                .ok()
                .flatten()
                .map(crate::event_queue::PyEventBatch)
        })
    }
    /// Test surface only: health records written into the event ring itself, as a capture writes
    /// its record, so native tests can exercise the ring (a fork, a full ring) with records that
    /// need no binding. Returns `(admitted, refused)`, or `None` as `offer_health`.
    #[cfg(feature = "adapter-test-surface")]
    fn _ring_health(
        &self,
        py: Python<'_>,
        conditions: Vec<HealthCondition>,
        ids: Vec<HealthId>,
    ) -> Option<(usize, usize)> {
        let queue = self.health_queue(py)?;
        Some(
            self.offer_health_with(&queue, conditions, ids, Vec::new(), |slot, record| {
                // Offered with the GIL held, as captures are, so the admitted count read before and
                // after says whether this record was admitted.
                let before = queue.admitted_count();
                matches!(
                    queue.offer_compact(record, slot.slot(), slot.plan()),
                    Offered::Handled
                ) && queue.admitted_count() > before
            }),
        )
    }
    /// Test surface only: a due health batch from the health lane. `None` once Rust delivery is
    /// configured, which owns the lane from then on.
    #[cfg(feature = "adapter-test-surface")]
    fn take_health(
        &self,
        py: Python<'_>,
        timeout: f64,
    ) -> Option<crate::event_queue::PyHealthBatch> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        let compact = self.compact.get()?;
        let delivering = self.delivery.get().is_some()
            || self
                .delivery_route
                .lock()
                .ok()
                .is_none_or(|route| route.is_some());
        if delivering {
            return None;
        }
        py.detach(|| {
            guard::contain(|| compact.take_health(seconds(timeout)))
                .ok()
                .flatten()
                .map(crate::event_queue::PyHealthBatch)
        })
    }
    /// Marks the compact ring for a flush: `wait` waits for what is queued now. 0 before the
    /// ring starts, when nothing can be queued.
    fn mark(&self) -> usize {
        let Some(compact) = self.compact.get() else {
            return 0;
        };
        guard::contain(|| compact.mark())
            .ok()
            .flatten()
            .unwrap_or(usize::MAX)
    }
    fn wait(&self, py: Python<'_>, target: usize, timeout: f64) -> bool {
        let Some(compact) = self.compact.get() else {
            return true;
        };
        py.detach(|| guard::contain(|| compact.wait(target, seconds(timeout))).unwrap_or(false))
    }
    fn close(&self) {
        // A compact ring a registration starts from now on is closed by that registration.
        self.closed.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if let Some(queue) = self.compact.get() {
            let _ = guard::contain(|| queue.close());
        }
    }
    /// Registers bindings' span outputs from their definition records: `(generation, observation,
    /// membership, record, code)`, `code` the binding's `code.*` facts as a JSON object. Reading
    /// the records runs with the GIL released. `patterns` are the SDK's redaction patterns
    /// (lowercase `fnmatch`). Returns, per entry, the outputs registered.
    fn register_spans(
        &self,
        py: Python<'_>,
        entries: Vec<(u64, String, String, Vec<u8>, String)>,
        patterns: Vec<String>,
    ) -> Vec<usize> {
        if self.armed != crate::fork::generation() {
            return vec![0; entries.len()];
        }
        // The SDK's redaction patterns, lowercase `fnmatch` patterns matched against a lowercase
        // key, as an event layout's are. A `[...]` set is not matched natively: with one, no span
        // output registers (and the SDK reports it) rather than one escaping its redaction.
        if patterns.iter().any(|pattern| pattern.contains('[')) {
            return vec![0; entries.len()];
        }
        let redacted = |key: &str| span_key_redacted(&patterns, key);
        let prepared: Vec<PreparedSpans> = py.detach(|| {
            entries
                .iter()
                .map(|(_, _, _, document, code)| {
                    guard::contain(|| {
                        let encodings =
                            crate::installer::encoding_blocks(document).unwrap_or_default();
                        let code: Vec<(String, Value)> =
                            serde_json::from_str::<serde_json::Map<String, Value>>(code)
                                .map(|map| map.into_iter().collect())
                                .unwrap_or_default();
                        (
                            crate::spans::plan::prepare(document, &encodings, &redacted),
                            code,
                        )
                    })
                    .unwrap_or_default()
                })
                .collect()
        });
        self.register_prepared_spans(
            py,
            entries
                .into_iter()
                .zip(prepared)
                .map(|((generation, observation, membership, _, _), prepared)| {
                    ((generation, observation, membership), prepared)
                })
                .collect(),
            &redacted,
        )
    }

    /// Ends a binding's span outputs. Open spans keep the plans they name until they end.
    fn unregister_spans(&self, generation: u64, observation: String, membership: String) {
        if self.armed == crate::fork::generation() {
            let key = (generation, observation, membership);
            let ending = Deferred {
                spans: true,
                ..Deferred::default()
            };
            if !self.defer_while_open(&key, ending) {
                self.end_spans_of(&key);
            }
        }
    }
    /// When Struct is the only tracer: sets our span in OpenTelemetry's context too, through its
    /// proved `ContextVar` (`variable`, exact) and `build(trace_id, span_id, trace_state) ->
    /// Context`, which calls OpenTelemetry's public constructors; `restore(previous, trace_id, span_id)`
    /// rebuilds the Context a forked child puts back. False, and nothing set, for a variable that
    /// is not an exact `ContextVar`.
    #[pyo3(signature = (variable, build, restore=None))]
    fn set_span_current(
        &self,
        variable: &Bound<'_, PyAny>,
        build: Py<PyAny>,
        restore: Option<Py<PyAny>>,
    ) -> bool {
        let exact = variable
            .py()
            .import("contextvars")
            .and_then(|module| module.getattr("ContextVar"))
            .is_ok_and(|kind| variable.get_type().is(&kind));
        if self.armed != crate::fork::generation() || !exact {
            return false;
        }
        self.spans.set_otel(Some(crate::spans::owner::OtelCurrent {
            variable: variable.clone().unbind(),
            build,
            restore,
        }));
        true
    }
    /// In a forked child: resets the context the parent's open Observation spans set, where it is
    /// still current on this thread, since this inherited owner never ends them; those set on
    /// a thread other than `surviving_thread` (the forking thread) are dropped. Returns how many
    /// are left for a later call on the forking thread.
    fn reset_spans_after_fork(&self, py: Python<'_>, surviving_thread: std::ffi::c_ulong) -> usize {
        if self.armed == crate::fork::generation() {
            return 0;
        }
        guard::contain(|| self.spans.reset_after_fork(py, surviving_thread)).unwrap_or(0)
    }
    /// Explicit shutdown's first step: every open span ends `shutdown`, its record written now.
    fn end_spans(&self) -> usize {
        if self.armed != crate::fork::generation() {
            return 0;
        }
        let queue = self.compact.get().map(AsRef::as_ref);
        guard::contain(|| {
            self.spans
                .shutdown(crate::event_queue::monotonic_nanos(), queue)
        })
        .unwrap_or(0)
    }
    /// Proves the native trace-context read when no proof stands, its route changed, or a span
    /// class was recorded since the last proof. The controller thread calls this on every tick;
    /// Python (the proof) runs here, never on an event. True when a proof stands, or when the
    /// source is not read natively.
    fn arm_context(&self, py: Python<'_>, prover: Py<PyAny>) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        let (Some(native), Some(context)) = (&self.native_context, &self.context) else {
            return true;
        };
        guard::contain(|| native.arm(py, prover, context)).unwrap_or(false)
    }
    /// The controller's tick, with the interpreter lock held: return spare ring memory the
    /// recent write rate no longer needs, and tick the metric tables (install grown storage, ask
    /// for more, and swap sets each collection interval).
    fn retire(&self, py: Python<'_>) {
        self.last_tick.store(
            crate::event_queue::monotonic_nanos().max(1),
            Ordering::Relaxed,
        );
        if let Some(queue) = self.compact.get() {
            let _ = guard::contain(|| queue.retire());
            let _ = guard::contain(|| queue.tick_metrics(py, false));
        }
        let queue = self.compact.get().map(AsRef::as_ref);
        let _ = guard::contain(|| {
            self.spans
                .tick(crate::event_queue::monotonic_nanos(), queue)
        });
    }
    fn abandon(&self) {
        if let Some(queue) = self.compact.get() {
            let _ = guard::contain(|| queue.abandon());
        }
    }
    /// The compact queue's counts under their own names (every loss cause, the leases, the ring),
    /// all zero before its ring starts, and the owner's own: its notes, `compact_plans` and
    /// `compact_encoding_bytes`.
    fn stats(&self) -> BTreeMap<String, usize> {
        if self.armed != crate::fork::generation() {
            // A forked child's view of its parent's owner: nothing else is read.
            return BTreeMap::from([("inherited".to_owned(), 1)]);
        }
        guard::contain(|| {
            let mut stats = match self.compact.get() {
                Some(compact) => compact.stats(),
                None => idle_stats(
                    self.closed.load(Ordering::SeqCst),
                    self.off_early.load(Ordering::Acquire) != 0,
                ),
            };
            stats.insert(
                "context_unproven".into(),
                self.context_unproven.load(Ordering::Relaxed),
            );
            stats.extend(self.spans.stats());
            // Keys with a paired invocation still open, and of those, how many hold back an
            // unregistration until it ends.
            if let Ok(open) = self.open_keys.lock() {
                stats.insert("open_invocation_keys".into(), open.counts.len());
                stats.insert("deferred_unregistrations".into(), open.deferred.len());
                let (bindings, bytes, aliases) = open.binding_budget.usage();
                stats.insert("output_bindings".into(), bindings);
                stats.insert("output_binding_bytes".into(), bytes);
                stats.insert("output_binding_aliases".into(), aliases);
            }
            stats.insert("truncated".into(), self.truncated.load(Ordering::Relaxed));
            stats.insert(
                "metrics_unavailable".into(),
                self.metrics_unavailable.load(Ordering::Relaxed),
            );
            if self.native_context.is_none() && self.context.is_some() {
                stats.insert(
                    "context_empty".into(),
                    self.context_empty.load(Ordering::Relaxed),
                );
                stats.insert(
                    "context_traced".into(),
                    self.context_traced.load(Ordering::Relaxed),
                );
            }
            stats.insert(
                "compact_plans".into(),
                self.compact_plans.load(Ordering::Relaxed),
            );
            stats.insert("compact_encoding_bytes".into(), self.encodings.held());
            stats
        })
        .unwrap_or_default()
    }
    /// Rust delivers the compact ring from now on, to `url` with `headers` (Struct's key among
    /// them). One `struct-obs-dlv` thread for captured events and one `struct-obs-hlth` thread for
    /// health records start with the ring, each retrying under this policy. False, and nothing
    /// changes, when the URL or a header can never be sent. The retry budget, first backoff and
    /// attempt timeout are Struct's (60 s, 1 s, 10 s plus 1 s per 64 KiB); the SDK passes them
    /// from its internal limits, which tests shorten.
    #[pyo3(signature = (url, headers, retry_budget=60.0, initial_backoff=1.0, attempt_timeout=10.0))]
    fn configure_delivery(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        retry_budget: f64,
        initial_backoff: f64,
        attempt_timeout: f64,
    ) -> bool {
        if self.armed != crate::fork::generation() || self.delivery.get().is_some() {
            return false;
        }
        guard::contain(|| {
            let Some(route) = http::Route::new(url, &headers, http::COMPACT) else {
                return false;
            };
            let duration = |value: f64, low: f64, high: f64| {
                Duration::from_secs_f64(if value.is_finite() {
                    value.clamp(low, high)
                } else {
                    high
                })
            };
            let policy = crate::delivery::retry::Policy {
                budget: duration(retry_budget, 0.0, 3600.0),
                initial_backoff: duration(initial_backoff, 0.001, 30.0),
                attempt_base: duration(attempt_timeout, 0.01, 300.0),
            };
            let Ok(mut slot) = self.delivery_route.lock() else {
                return false;
            };
            *slot = Some((route, policy));
            drop(slot);
            if let Some(queue) = self.compact.get() {
                self.start_delivery(queue);
            }
            true
        })
        .unwrap_or(false)
    }

    /// One routing set as Python resolved it: the proxy for Struct's URL (`NO_PROXY` applied,
    /// credentials in it) and the trusted roots (the CA file or directory `requests` would use,
    /// and the system store's). Each attempt that starts after this uses it. The roots are read
    /// with the GIL released; the client is built holding it (see `delivery::http`).
    #[pyo3(signature = (version, proxy, ca_files, ca_dirs, https))]
    fn set_routing(
        &self,
        py: Python<'_>,
        version: u64,
        proxy: Option<String>,
        ca_files: Vec<String>,
        ca_dirs: Vec<String>,
        https: bool,
    ) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        let routing = http::Routing {
            proxy,
            ca_files,
            ca_dirs,
        };
        let roots = py.detach(|| guard::contain(|| routing.roots()).unwrap_or_default());
        guard::contain(|| {
            let client = Arc::new(routing.client(roots, https, USER_AGENT));
            let usable = client.usable();
            if let Ok(mut latest) = self.routing.lock() {
                if latest.as_ref().is_none_or(|(held, _)| version > *held) {
                    *latest = Some((version, Arc::clone(&client)));
                }
            }
            if let Some(delivery) = self.delivery.get() {
                delivery.set_routing(version, client);
            }
            // False when the client cannot be built (no roots for HTTPS, or an invalid proxy):
            // Python then hands over a set again at its next poll instead of treating it as sent.
            usable
        })
        .unwrap_or(false)
    }

    /// Called on every configuration poll: starts any sender that could not start before (a
    /// thread limit, say). Python never takes the compact ring instead.
    fn keep_delivery(&self) {
        if self.armed != crate::fork::generation() {
            return;
        }
        if let Some(delivery) = self.delivery.get() {
            let _ = guard::contain(|| delivery.start());
        }
    }

    /// Shutdown's first half: Rust delivery sends what is queued until `timeout` from now.
    fn close_delivery(&self, timeout: f64) {
        if self.armed != crate::fork::generation() {
            return;
        }
        if let Some(delivery) = self.delivery.get() {
            let _ = guard::contain(|| delivery.close(seconds(timeout)));
        }
    }

    /// Shutdown's second half: waits, with the GIL released, until the senders end or the
    /// deadline `close_delivery` set, then gives up on what they still hold. True if they ended.
    /// In a forked child it touches nothing: the parent may have held either routing lock at the
    /// fork, and its senders are not this process's to wait for.
    fn finish_delivery(&self, py: Python<'_>) -> bool {
        if self.armed != crate::fork::generation() {
            return true;
        }
        let Some(delivery) = self.delivery.get() else {
            return true;
        };
        let ended = py.detach(|| guard::contain(|| delivery.finish()).unwrap_or(false));
        // Delivery is over: release both holders of the routing set's client, so its connection
        // pool closes (a sender still blocked in an attempt drops its own hold when that ends).
        let _ = guard::contain(|| delivery.release_routing());
        if let Ok(mut latest) = self.routing.lock() {
            *latest = None;
        }
        ended
    }

    /// What Rust delivery has done: records per (outcome, error type), the notes, the last
    /// success (wall-clock milliseconds, 0 for never) and failure, and its counters.
    fn delivery_stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let stats = PyDict::new(py);
        let Some(delivery) = self.delivery.get() else {
            return Ok(stats);
        };
        let Ok(read) = guard::contain(|| delivery.stats()) else {
            return Ok(stats);
        };
        let outcomes = PyDict::new(py);
        for (outcome, cause, count) in &read.outcomes {
            outcomes.set_item((*outcome, cause.as_str()), *count)?;
        }
        stats.set_item("outcomes", outcomes)?;
        // Metric points, apart: the branch's log and span counts never include them.
        let points = PyDict::new(py);
        for (outcome, cause, count) in &read.points {
            points.set_item((*outcome, cause.as_str()), *count)?;
        }
        stats.set_item("point_outcomes", points)?;
        stats.set_item("acceptance_unknown", read.acceptance_unknown)?;
        stats.set_item("rejection_unknown", read.rejection_unknown)?;
        stats.set_item("last_success_ms", read.last_success_ms)?;
        stats.set_item("last_failure", read.last_failure.map(http::Reason::code))?;
        for (name, value) in read.counters {
            stats.set_item(name, value)?;
        }
        // The health lane's sender, apart: its records are never in the counts above.
        if let Some(health) = &read.health {
            let lane = PyDict::new(py);
            let outcomes = PyDict::new(py);
            for (outcome, cause, count) in &health.outcomes {
                outcomes.set_item((*outcome, cause.as_str()), *count)?;
            }
            lane.set_item("outcomes", outcomes)?;
            lane.set_item("acceptance_unknown", health.acceptance_unknown)?;
            lane.set_item("last_success_ms", health.last_success_ms)?;
            lane.set_item("success_age", health.success_age)?;
            lane.set_item("failure_age", health.failure_age)?;
            lane.set_item("last_failure", health.last_failure.map(http::Reason::code))?;
            for (name, value) in health.counters {
                lane.set_item(name, value)?;
            }
            stats.set_item("health", lane)?;
        }
        Ok(stats)
    }

    /// What the configuration request reports about delivery, as
    /// `struct_delivery_core::delivery::status` reads it: seconds since the
    /// last accepted batch and since the last failure, the failure's reason, the start probe's
    /// answer, the controller's tick age and metric swap age, and the records refused at
    /// admission, by reason. Read from atomics and short locks; no lock a capture takes.
    fn delivery_status<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let status = PyDict::new(py);
        if self.armed != crate::fork::generation() {
            return Ok(status);
        }
        let read = crate::delivery::status::status(
            &self.last_tick,
            self.metrics.get().map(|metrics| &**metrics),
            self.delivery.get(),
            self.compact.get().map(|queue| &**queue),
        );
        if let Some(age) = read.tick_age {
            status.set_item("tick_age", age)?;
        }
        if let Some(age) = read.swap_age {
            status.set_item("swap_age", age)?;
        }
        if let Some(senders) = read.senders {
            status.set_item("ok_age", senders.ok_age)?;
            status.set_item("failure", senders.failure)?;
            status.set_item("failure_age", senders.failure_age)?;
            status.set_item("probe", senders.probe)?;
        }
        let refused = PyDict::new(py);
        for (cause, count) in read.refused {
            refused.set_item(cause, count)?;
        }
        status.set_item("refused", refused)?;
        Ok(status)
    }

    /// Health records into the compact queue's health lane, under the codec's two built-in
    /// definitions: each condition as `(observation_id, condition_key, reason, code,
    /// process_sequence, overflow_count)` and each representative ID as `(condition_key,
    /// process_sequence, observation_id)`. They wait apart from the event ring, in order, within
    /// the lane's own bounds, and the lane's own sender takes them. Starts the ring if no binding
    /// has. Returns `(admitted, refused)`: a refusal is counted against its built-in definition,
    /// as any record's is, or, for a value a field can't hold, only here. `None` when this owner
    /// sends no compact batches (the ring can't start, compact is off, after `close`, or in a
    /// forked child it isn't armed in): then nothing was queued.
    #[pyo3(signature = (conditions, ids, details=Vec::new()))]
    fn offer_health(
        &self,
        py: Python<'_>,
        conditions: Vec<HealthCondition>,
        ids: Vec<HealthId>,
        details: Vec<HealthDetail>,
    ) -> Option<(usize, usize)> {
        let queue = self.health_queue(py)?;
        Some(
            self.offer_health_with(&queue, conditions, ids, details, |slot, record| {
                queue.offer_health(slot, record)
            }),
        )
    }

    /// Stop producing compact records in this process: later events are refused and counted
    /// `compact_off`, and no binding registers. Nothing turns it back on but a new owner.
    fn disable_compact(&self, py: Python<'_>) {
        if self.armed != crate::fork::generation() {
            return;
        }
        let _ = guard::contain(|| {
            if let Some(compact) = self.compact.get() {
                compact.stop_compact(OffReason::Disabled);
                return;
            }
            // Waits only while a registration starts the ring, so with the GIL released.
            py.detach(|| {
                let Ok(mut seed) = self.compact_seed.lock() else {
                    return;
                };
                match self.compact.get() {
                    Some(compact) => compact.stop_compact(OffReason::Disabled),
                    None => {
                        // No ring yet: none will be started.
                        seed.take();
                        self.turn_off_early(OffReason::Disabled);
                    }
                }
            });
        });
    }
    /// Why compact records stopped in this process: `None` while they are produced, and once
    /// they are not, the first reason: `disabled` (`disable_compact`), `no_seed` (no random
    /// bytes for a batch), `route_missing` (the receiver has no compact route) or
    /// `ring_unavailable` (the compact ring could not start). Read from atomics only.
    fn compact_off_reason(&self) -> Option<&'static str> {
        if self.armed != crate::fork::generation() {
            return None;
        }
        guard::contain(|| match self.compact.get() {
            Some(compact) => compact.compact_off_reason(),
            None => OffReason::name(self.off_early.load(Ordering::Acquire)),
        })
        .ok()
        .flatten()
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(context) = &self.context {
            visit.call(context)?;
        }
        Ok(())
    }
    fn __clear__(&mut self) {
        self.context = None;
        if let Some(queue) = self.compact.get() {
            queue.close();
        }
    }
}
impl ObservationEvents {
    /// Compact turned off before its ring started: the first reason is kept.
    fn turn_off_early(&self, reason: OffReason) {
        let _ =
            self.off_early
                .compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Writes the events a capture ran: a single event, every event of a point definition with
    /// several outputs, or a paired definition's event rules at its start, an `on` point or its
    /// end. Its spans, span updates and metrics are captured before this. True when this binding's
    /// events are native: each was written or refused and counted. False only when they are not
    /// this owner's (no native binding, an event output the binding has no layout for, or a forked
    /// child), and the original consumer has them. Never a fallback after a native attempt.
    /// `stopped` is a paired invocation's stop fence: a stop that wins while the context is read
    /// (a Python call that can release the GIL) fences these events, as one before the record does.
    #[allow(clippy::too_many_arguments)] // Borrowed lifecycle provenance, never Python objects.
    pub(crate) fn consume_events(
        &self,
        py: Python<'_>,
        generation: u64,
        observation: &str,
        membership: &str,
        definition: &str,
        overlay: Option<&str>,
        revision: u64,
        capture: &BoundaryCapture,
        stopped: Option<&AtomicBool>,
    ) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        // Every binding holds a plan in the compact ring: with no ring, none is this owner's.
        let Some(queue) = self.compact.get() else {
            return false;
        };
        // Never contended: every holder of this mutex holds the GIL, as the capture does. A panic
        // contained while it was held leaves a map that is still whole, so a poisoned lock is
        // used as is; a contended one, which the invariant rules out, refuses and counts rather
        // than send the event another way.
        let bindings = match self.bindings.try_lock() {
            Ok(bindings) => bindings,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.refuse_fault();
                return true;
            }
        };
        let binding = bindings
            .get(&(generation, observation.into(), membership.into()))
            .cloned();
        drop(bindings);
        let Some(binding) = binding else {
            return false;
        };
        #[cfg(feature = "adapter-test-surface")]
        if crate::adapter_test_surface::events_panic() {
            panic!("injected native event fault");
        }
        // Every event the capture names needs its output's layout here, checked before any is
        // written, so a missing one never follows a partial native write with the consumer's.
        let mut running = 0usize;
        for action in capture
            .actions
            .iter()
            .filter(|action| is_event_path(&action.0))
        {
            if binding.output(&action.0).is_none() {
                return false;
            }
            running = running.saturating_add(usize::from(action.1 == "run"));
        }
        if running == 0 {
            return true;
        }
        // Compact is off: each running event refused and counted against its definition before
        // any read, never sent another way.
        if queue.compact_off() {
            for output in capture
                .actions
                .iter()
                .filter(|action| is_event_path(&action.0) && action.1 == "run")
                .filter_map(|action| binding.output(&action.0))
            {
                queue.refuse_for(output.compact.plan(), "compact_off");
            }
            return true;
        }
        // The live trace context: read natively, through the span's own `get_span_context()` when
        // the native read cannot decide the span, or from the ddtrace source's Python call. An
        // unproven or failed read sends the event without it, counted; it never sends the event
        // another way.
        let trace = self
            .context
            .as_ref()
            .and_then(|context| match &self.native_context {
                Some(native) => native.read(py, context),
                None => context
                    .call0(py)
                    .map_err(|error| crate::host_interrupt::keep_if_hosts(py, &error))
                    .ok()
                    .and_then(|answer| crate::context_native::exact_ids(answer.bind(py))),
            });
        // The callback may have forked. Never touch an inherited native mutex.
        if self.armed != crate::fork::generation() {
            return false;
        }
        // The read may have let another thread stop this invocation. A terminal that committed
        // first is never fenced: a stop finds only invocations still open.
        if stopped.is_some_and(|stopped| stopped.load(Ordering::Acquire)) {
            return true;
        }
        // A read from the Python source that succeeded: with IDs, or none (no span current). A
        // failed read is counted `context_unproven` below, not here.
        if let (None, Some(_), Some((read_trace, read_span, _))) =
            (&self.native_context, &self.context, trace)
        {
            let read = if read_trace == 0 || read_span == 0 {
                &self.context_empty
            } else {
                &self.context_traced
            };
            // One read per capture, shared by all its running events, counted per event.
            read.fetch_add(running, Ordering::Relaxed);
        }
        let (trace, span, flags) = trace.unwrap_or_else(|| {
            self.context_unproven.fetch_add(running, Ordering::Relaxed);
            (0, 0, 0)
        });
        // The open Observation span: the event's enclosing span,
        // and its parent when the source gave nothing. Our own ended
        // span, still current in OpenTelemetry's context in a child task, is not a parent.
        let lookup = self.span_lookup(py);
        let (trace, span, flags) = match lookup.ended {
            Some(ended) if ended == (trace, span) => (0, 0, 0),
            _ => (trace, span, flags),
        };
        let (trace, span, flags) = match lookup.open {
            Some((open_trace, open_span, open_flags)) if trace == 0 || span == 0 => {
                (open_trace, open_span, open_flags & 0xff)
            }
            _ => (trace, span, flags),
        };
        let enclosing = lookup.open.map(|(_, open_span, _)| open_span.to_be_bytes());
        let mut handled = true;
        for output in capture
            .actions
            .iter()
            .filter(|action| is_event_path(&action.0) && action.1 == "run")
            .filter_map(|action| binding.output(&action.0))
        {
            handled &= self.emit_event(
                queue,
                output,
                capture,
                definition,
                overlay,
                revision,
                (trace, span, flags, enclosing),
            );
        }
        handled
    }

    /// Writes one event as a compact record under its output's plan. True when it was written or
    /// refused and counted; false only in a forked child, which leaves the event to the child's
    /// original consumer.
    #[allow(clippy::too_many_arguments)] // Borrowed lifecycle provenance, never Python objects.
    fn emit_event(
        &self,
        queue: &EventQueue,
        output: &OutputLayout,
        capture: &BoundaryCapture,
        definition: &str,
        overlay: Option<&str>,
        revision: u64,
        (trace, span, flags, enclosing): (u128, u64, u32, Option<[u8; 8]>),
    ) -> bool {
        let slot = &output.compact;
        // The trace-context callback can release the GIL while routing turns compact off.
        if queue.compact_off() {
            queue.refuse_for(slot.plan(), "compact_off");
            return true;
        }
        let field = |name: &str| capture.fields.iter().find(|(key, _)| key == name);
        // A string past the read limit is sent as its kept start with the `truncated` state.
        let captured = slot.plan().capture_cut(
            definition,
            overlay,
            revision,
            (trace, span, flags, enclosing),
            |name| {
                let (_, field) = field(name)?;
                Some(
                    field
                        .value()
                        .ok_or_else(|| field.issue().unwrap_or(ValueIssue::Missing)),
                )
            },
            |name| field(name).and_then(|(_, field)| field.long_text()),
        );
        // An event the format cannot hold is not captured: refused and counted against its
        // definition, never sent another way.
        let Some(record) = captured else {
            queue.refuse_for(slot.plan(), "snapshot_failed");
            return true;
        };
        let before = queue.admitted_count();
        let offered = queue.offer_compact(&record, slot.slot(), slot.plan());
        // Counted for admitted events only.
        if record.truncated() && queue.admitted_count() > before {
            self.truncated.fetch_add(1, Ordering::Relaxed);
        }
        // `Fallback` means a forked child, which owns nothing here: like the generation check
        // above, it leaves the event to the child's original consumer.
        matches!(offered, Offered::Handled)
    }
    /// A native attempt that faulted (a contained panic): refused and counted, never retried
    /// through the original consumer.
    pub(crate) fn refuse_fault(&self) {
        if let Some(queue) = self.compact.get() {
            queue.refuse("snapshot_failed", 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_ascii_span_key_counts_as_redacted_whenever_patterns_are_set() {
        let patterns = vec!["*secret*".to_string()];
        // CPython keeps U+1C89 as is; Rust lowercases it to U+1C8A, so it is never matched here.
        assert!(super::span_key_redacted(&patterns, "\u{1c89}secret"));
        assert!(super::span_key_redacted(&patterns, "caf\u{e9}"));
        assert!(super::span_key_redacted(&patterns, "My_SECRET"));
        assert!(!super::span_key_redacted(&patterns, "region"));
        assert!(!super::span_key_redacted(&[], "\u{1c89}secret"));
    }

    #[test]
    fn waits_preserve_budgets_longer_than_an_http_attempt() {
        assert_eq!(schedule_delay(600.0), Some(Duration::from_secs(600)));
        assert!(schedule_delay(3601.0).is_none());
        assert_eq!(seconds(600.0), Duration::from_secs(600));
        assert_eq!(seconds(3600.0), Duration::from_secs(3600));
        assert_eq!(seconds(-1.0), Duration::ZERO);
        assert_eq!(seconds(f64::NAN), Duration::ZERO);
    }
}
