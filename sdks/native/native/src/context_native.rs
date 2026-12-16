//! The current trace context (trace ID, span ID, trace flags) read on every event: natively, with
//! no Python call, when the current span's class is proved, and
//! through the Python reference, one call, when it is not. It is the sister of `policy_native` and
//! uses the same method, sharing its watchers: nothing is remembered between reads, what is
//! pinned is the *route* to the state. The test surface also reads the remote flag and the trace
//! state, for the differential tests.
//!
//! What it reproduces is `native_events.current_trace`:
//!
//! ```python
//! span = trace.get_current_span().get_span_context()
//! return span.trace_id, span.span_id, int(span.trace_flags)
//! ```
//!
//! Arm time (`arm`, Python runs, on the controller thread or once at `init()`): `_context_proof.prove`
//! walks that chain and returns every link: the functions whose bytecode must stay the reference
//! bytecode, the namespaces whose names it loads, the classes it dispatches on, and the span
//! classes whose `get_span_context` is proven to be a plain read of the instance's `_context`.
//! Links are pinned exactly as in `policy_native`: dict and type watchers, per-read field compares
//! for what no watcher reports, and a second proof under watch.
//!
//! Read (`Plan::read`, no Python runs): the per-read compares, `PyContextVar_Get`, the scan of the
//! context for OpenTelemetry's span key, an exact-class match of the span against the proven
//! classes, a by-hand read of the instance's own storage for `_context` (and a check that the
//! instance stores no `get_span_context` of its own), then exact-type reads of the `SpanContext`
//! tuple's items. A state of the context itself this cannot decide (a changed route, a runtime
//! context that is not OpenTelemetry's) is unproven: the event is sent without trace context and
//! counted `context_unproven`, with no Python call. A span this cannot decide (a class no proof
//! covers, or an instance unlike its proved class) is read through the Python reference, which
//! runs the span's own `get_span_context()` once; only a failed call is unproven. A `Span`
//! subclass not seen before is listed for the controller's next proof, and read through Python
//! until it is proved.

use std::ffi::{c_char, c_int};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
#[cfg(feature = "adapter-test-surface")]
use std::time::Instant;

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use pyo3::wrap_pyfunction;

use crate::cpython::{instance_value, verified_layout, Borrowed, InstanceValue, VerifiedLayout};
use crate::policy_native::{
    exact, generic_getattr, held, instance_holds, plain_keys, version_valid, watcher_ids,
    FunctionGuard, GilCell, Otel, PyType_Watch, RawOtel, Watched, MAX_INSTANCE_ENTRIES,
};

// Public CPython 3.12 names PyO3 does not declare.
extern "C" {
    static mut PyMethod_Type: ffi::PyTypeObject;
    fn PyMethod_Function(method: *mut ffi::PyObject) -> *mut ffi::PyObject;
}

/// How many span classes are ever offered to the prover in one process.
const MAX_CLASSES: usize = 8;
/// A trace state with more entries than this is not rendered natively. Events carry no trace
/// state; an Observation span carries its OpenTelemetry parent's (W3C allows 32 entries).
const MAX_STATE_ENTRIES: usize = 64;

static NATIVE_ANSWERS: AtomicU64 = AtomicU64::new(0);
/// Reads that could not be proved: no plan standing, a state of the context the read cannot
/// decide, or a Python read of a span that failed. Each event is sent without trace context
/// (`context_unproven`).
static UNPROVEN: AtomicU64 = AtomicU64::new(0);
static UNKNOWN_CLASS: AtomicU64 = AtomicU64::new(0);
/// Events whose span the native read could not decide (a class not proved, or an instance unlike
/// its proved class), read through the Python reference (one call each).
static PYTHON_READS: AtomicU64 = AtomicU64::new(0);
/// Why the last read the plan could not decide was unproven, for local diagnostics.
static LAST_REASON: Mutex<&'static str> = Mutex::new("");
/// Set when a span class not seen before is recorded, so the controller's next arm proves again.
static PENDING: AtomicBool = AtomicBool::new(false);
/// Set when an event met a class already listed but not proved. A class dropped while it was
/// briefly broken is proved again this way once it is whole, since no watcher reports a restored
/// `__code__`; one that stays refused costs a proof at a backed-off pace.
static UNPROVED_SEEN: AtomicBool = AtomicBool::new(false);
static INVALIDATIONS: AtomicU64 = AtomicU64::new(0);
static ARMS: AtomicU64 = AtomicU64::new(0);
static ARM_FAILURES: AtomicU64 = AtomicU64::new(0);

/// The one live plan. Every access holds the GIL.
static CURRENT: GilCell<Plan> = GilCell::new();
/// Span classes seen under the span key, proven or not. Only ever grows, to `MAX_CLASSES`, so a
/// class address cannot be reused and a refused class is offered to the prover once.
static CANDIDATES: Mutex<Vec<Py<PyAny>>> = Mutex::new(Vec::new());

/// What one read yields. `state` is borrowed from the span context and valid only inside the
/// native stretch that produced it.
#[derive(Clone, Copy)]
pub(crate) struct Fields {
    pub(crate) trace: u128,
    pub(crate) span: u64,
    pub(crate) flags: u32,
    remote: bool,
    state: *mut ffi::PyObject,
}

enum Answer {
    Value(Fields),
    /// The plan stands, but this state is unproven: the event goes without trace context.
    Defer(&'static str),
    /// The current span's class is not among the proven ones: its own `get_span_context()` is
    /// called once, through the Python reference. Its class, when derived from `Span`, is offered
    /// to the prover; `None` for anything else (a proxy, a mock, a stray value).
    UnknownClass(Option<Py<PyAny>>),
    /// No plan stands for this callable.
    Unarmed,
}

pub(crate) struct Plan {
    valid: AtomicBool,
    /// Set once the second proof, run under watch, names the same objects. Until then the plan
    /// is installed (so its watchers see changes) but read as no plan: another thread's event
    /// must never get IDs through a route the second proof has not confirmed.
    confirmed: AtomicBool,
    callable: Py<PyAny>,
    /// The function behind `callable`: itself, or what a bound method binds.
    function: Py<PyAny>,
    bound: bool,
    functions: Vec<FunctionGuard>,
    modules: Vec<Py<PyAny>>,
    pinned: Vec<(Py<PyAny>, Py<PyAny>)>,
    dicts: Vec<Watched>,
    types: Vec<Py<PyAny>>,
    otel: Otel,
    invalid_span: Py<PyAny>,
    /// OpenTelemetry's `Span`: a class not derived from it is never offered to the prover.
    span_base: Py<PyAny>,
    span_context: Py<PyAny>,
    flags: Py<PyAny>,
    /// The `TraceState` class: an Observation span's parent trace state is rendered from it.
    state: Py<PyAny>,
    classes: Vec<Py<PyAny>>,
    layout: VerifiedLayout,
    identity: Vec<usize>,
}
// SAFETY: every `Py` is used with the GIL held; the only interior mutability is an atomic.
unsafe impl Send for Plan {}
// SAFETY: as above.
unsafe impl Sync for Plan {}

type RawPlan = (
    Py<PyAny>,
    Py<PyAny>,
    Vec<Py<PyAny>>,
    Vec<Py<PyAny>>,
    Vec<(Py<PyAny>, Py<PyAny>)>,
    Vec<(Py<PyAny>, Vec<Py<PyAny>>)>,
    Vec<Py<PyAny>>,
    RawOtel,
    // `INVALID_SPAN`, the `SpanContext` and `TraceFlags` classes, `TraceState`, and `Span`.
    (Py<PyAny>, Py<PyAny>, Py<PyAny>, Py<PyAny>, Py<PyAny>),
    Vec<Py<PyAny>>,
    Py<PyAny>,
);

/// Every object the proof named, in order, so two proofs can be compared by identity.
fn identity(raw: &RawPlan) -> Vec<usize> {
    let (callable, function, functions, modules, pinned, dicts, types, otel, span, classes, token) =
        raw;
    let address = |object: &Py<PyAny>| object.as_ptr() as usize;
    let mut out = vec![address(callable), address(function), functions.len()];
    out.extend(functions.iter().map(address));
    out.push(modules.len());
    out.extend(modules.iter().map(address));
    for (object, ty) in pinned {
        out.extend([address(object), address(ty)]);
    }
    for (dict, names) in dicts {
        out.push(address(dict));
        out.push(names.len());
        out.extend(names.iter().map(address));
    }
    out.push(types.len());
    out.extend(types.iter().map(address));
    // The last entry of `otel` is a fresh probe object, different each time.
    let (runtime, method, variable, context_type, key, _) = otel;
    out.extend([runtime, method, variable, context_type, key].map(address));
    let (invalid, span_context, flags, state, span_base) = span;
    out.extend([invalid, span_context, flags, state, span_base].map(address));
    out.push(classes.len());
    out.extend(classes.iter().map(address));
    out.push(address(token));
    out
}

impl Plan {
    /// Checks what Python cannot check for itself and puts the watchers in place.
    fn build(py: Python<'_>, raw: RawPlan) -> Option<Self> {
        let identity = identity(&raw);
        let (
            callable,
            function,
            functions,
            modules,
            pinned,
            dicts,
            types,
            otel,
            span,
            classes,
            token,
        ) = raw;
        if !exact(&token, &raw mut ffi::PyCFunction_Type) {
            return None;
        }
        let (dict_watcher, type_watcher) = watcher_ids()?;
        // SAFETY: live objects; type comparisons and one accessor on an exact bound method.
        let bound = unsafe {
            if callable.as_ptr() == function.as_ptr() {
                false
            } else if ffi::Py_TYPE(callable.as_ptr()) == &raw mut PyMethod_Type
                && PyMethod_Function(callable.as_ptr()) == function.as_ptr()
            {
                true
            } else {
                return None;
            }
        };
        let functions = functions
            .into_iter()
            .map(|function| FunctionGuard::new(py, function))
            .collect::<Option<Vec<_>>>()?;
        if !modules
            .iter()
            .all(|module| exact(module, &raw mut ffi::PyModule_Type))
            || !pinned
                .iter()
                .all(|(object, ty)| exact(object, ty.as_ptr().cast()))
        {
            return None;
        }
        let mut watched = Vec::with_capacity(dicts.len());
        for (dict, names) in dicts {
            let strings = names
                .iter()
                .all(|name| exact(name, &raw mut ffi::PyUnicode_Type));
            if !exact(&dict, &raw mut ffi::PyDict_Type) || !strings || !plain_keys(&dict) {
                return None;
            }
            // SAFETY: an exact dict and a watcher id this process registered.
            if unsafe { ffi::PyDict_Watch(dict_watcher, dict.as_ptr()) } < 0 {
                // SAFETY: clears the error the failed call set.
                unsafe { ffi::PyErr_Clear() };
                return None;
            }
            watched.push(Watched { dict, names });
        }
        let (invalid_span, span_context, flags, state, span_base) = span;
        // Every class the read dispatches on is a watched type, and every class whose instances
        // are read through their own storage uses the generic attribute lookup.
        let listed = |ty: &Py<PyAny>| types.iter().any(|t| t.as_ptr() == ty.as_ptr());
        let by_storage = |ty: &Py<PyAny>| listed(ty) && generic_getattr(ty);
        if !classes.iter().all(by_storage)
            || !by_storage(&state)
            || !listed(&span_context)
            || !listed(&flags)
            || !listed(&span_base)
        {
            return None;
        }
        for ty in &types {
            // SAFETY: `PyType_Watch` refuses anything that is not a type, and assigns the
            // version tag without which CPython reports no later modification.
            let refused = unsafe {
                ffi::PyType_Check(ty.as_ptr()) == 0 || PyType_Watch(type_watcher, ty.as_ptr()) < 0
            };
            if refused || !version_valid(ty) {
                // SAFETY: clears the error a failed call may have set.
                unsafe { ffi::PyErr_Clear() };
                return None;
            }
        }
        let otel = Otel::build(py, otel, &pinned)?;
        let plan = Self {
            valid: AtomicBool::new(true),
            confirmed: AtomicBool::new(false),
            callable,
            function,
            bound,
            functions,
            modules,
            pinned,
            dicts: watched,
            types,
            otel,
            invalid_span,
            span_base,
            span_context,
            flags,
            state,
            classes,
            layout: verified_layout(py).ok()?,
            identity,
        };
        (plan.route_holds() && plan.otel.runtime_holds()).then_some(plan)
    }

    fn end(&self) {
        if self.valid.swap(false, Ordering::Relaxed) {
            INVALIDATIONS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether `callable` is the proved callable, or another bound method of the proved function
    /// (the SDK makes one per `init`; what is reproduced does not read `self`).
    /// Whether this plan is still the one to use for `callable`: no watched change ended it and
    /// every route check holds. False means the controller proves again.
    fn stands(&self, callable: *mut ffi::PyObject) -> bool {
        self.valid.load(Ordering::Relaxed)
            && self.confirmed.load(Ordering::Relaxed)
            && self.answers(callable)
            && self.route_holds()
            && self.otel.runtime_holds()
    }

    fn answers(&self, callable: *mut ffi::PyObject) -> bool {
        callable == self.callable.as_ptr()
            || (self.bound
                // SAFETY: a live object; a type comparison, then an accessor on an exact method.
                && unsafe {
                    ffi::Py_TYPE(callable) == &raw mut PyMethod_Type
                        && PyMethod_Function(callable) == self.function.as_ptr()
                })
    }

    /// The per-read checks for everything no watcher reports. Field reads only.
    fn route_holds(&self) -> bool {
        self.functions.iter().all(FunctionGuard::holds)
            && self
                .modules
                .iter()
                .all(|module| exact(module, &raw mut ffi::PyModule_Type))
            && self
                .pinned
                .iter()
                .all(|(object, ty)| exact(object, ty.as_ptr().cast()))
            && self.types.iter().all(version_valid)
    }

    /// No Python runs in here. `full` also reads the remote flag and the trace state.
    fn read(&self, py: Python<'_>, callable: *mut ffi::PyObject, full: bool) -> Answer {
        if !self.valid.load(Ordering::Relaxed)
            || !self.confirmed.load(Ordering::Relaxed)
            || !self.answers(callable)
        {
            return Answer::Unarmed;
        }
        if !self.route_holds() {
            return Answer::Defer("route");
        }
        if !self.otel.runtime_holds() {
            return Answer::Defer("runtime-context");
        }
        let Some(context) = self.otel.current() else {
            return Answer::Defer("context-variable");
        };
        let answer = match self.otel.find(context) {
            None => Answer::Defer("context"),
            // SAFETY: the value is borrowed from `context`, which this function holds; nothing
            // below runs Python, so neither can change.
            Some(found) => unsafe { self.span(py, found, full) },
        };
        // SAFETY: the context variable (or its default) still holds the value, so this is never
        // the last reference and no finalizer runs.
        unsafe { ffi::Py_DECREF(context) };
        answer
    }

    /// `get_current_span()`'s choice, then `get_span_context()` and the three properties.
    ///
    /// # Safety
    /// `found` is null or a live object that stays alive for the call, and the GIL is held.
    unsafe fn span(&self, py: Python<'_>, found: *mut ffi::PyObject, full: bool) -> Answer {
        // SAFETY: see the function contract. Each call is explained where it is made.
        unsafe {
            // `span is None or not isinstance(span, Span)` picks `INVALID_SPAN`. A stored object
            // of a proven class is an instance of `Span` (proved per class, watched since); an
            // object of any other class is read through the Python reference instead.
            let span = if found.is_null() || found == ffi::Py_None() {
                self.invalid_span.as_ptr()
            } else {
                found
            };
            let class = ffi::Py_TYPE(span);
            if !self
                .classes
                .iter()
                .any(|proven| proven.as_ptr().cast() == class)
            {
                // An object whose class is not derived from `Span` (for example, a proxy
                // forwarding `__class__` or a mock) is not offered to the
                // prover, so it never takes one of the `MAX_CLASSES` places. `PyType_IsSubtype`
                // walks the class's MRO tuple and calls nothing.
                if ffi::PyType_IsSubtype(class, self.span_base.as_ptr().cast()) == 0 {
                    return Answer::UnknownClass(None);
                }
                return match held(py, class.cast()) {
                    Some(class) => Answer::UnknownClass(Some(class)),
                    None => Answer::Defer("span-class"),
                };
            }
            // `span.get_span_context` is the class's proven function unless the instance stores
            // an attribute of that name (a plain function is not a data descriptor).
            if !instance_holds(self.layout, span, "get_span_context", None) {
                return Answer::Defer("span-method");
            }
            // `self._context`: the class and its bases define no `_context` (proved, watched),
            // so the generic lookup answers from the instance's own storage, read here by hand.
            let Some(instance) = Borrowed::new(span) else {
                return Answer::Defer("span");
            };
            let InstanceValue::Stored(stored) =
                instance_value(self.layout, instance, "_context", MAX_INSTANCE_ENTRIES)
            else {
                return Answer::Defer("span-context-missing");
            };
            let context = stored.as_ptr();
            // The properties are `self[0]`, `self[1]`, `self[3]` (`self[2]`, `self[4]`) through
            // `tuple.__getitem__` on an exact `SpanContext` (proved, watched): item reads.
            if ffi::Py_TYPE(context) != self.span_context.as_ptr().cast() {
                return Answer::Defer("span-context-type");
            }
            if ffi::PyTuple_GET_SIZE(context) < 5 {
                return Answer::Defer("span-context-size");
            }
            let item = |index| ffi::PyTuple_GET_ITEM(context, index);
            // The three values are what `exact_ids` takes from the callable's tuple: exact ints
            // in range. Anything else is read through the Python reference instead.
            let (trace, span_id, flags) = (item(0), item(1), item(3));
            let int = &raw mut ffi::PyLong_Type;
            if ffi::Py_TYPE(trace) != int || ffi::Py_TYPE(span_id) != int {
                return Answer::Defer("id-type");
            }
            // Copies an exact int's digits, through the compiled CPython version's table; a
            // negative or wider value leaves no exception set.
            let Some(bytes) = crate::cpython::unsigned_128(trace) else {
                return Answer::Defer("trace-id-range");
            };
            // Reads an exact int's digits; an out-of-range value sets `OverflowError`.
            let span_id = ffi::PyLong_AsUnsignedLongLong(span_id);
            if span_id == u64::MAX && !ffi::PyErr_Occurred().is_null() {
                ffi::PyErr_Clear();
                return Answer::Defer("span-id-range");
            }
            // `int(flags)`: an exact `int` is returned as it is, and an exact `TraceFlags` goes
            // through `int.__int__` (proved, watched), which copies the value.
            let flags_type = ffi::Py_TYPE(flags);
            if flags_type != int && flags_type != self.flags.as_ptr().cast() {
                return Answer::Defer("flags-type");
            }
            // Reads the digits of an `int` or of a subclass instance without calling `__index__`.
            let flags = ffi::PyLong_AsUnsignedLong(flags);
            if !ffi::PyErr_Occurred().is_null() {
                ffi::PyErr_Clear();
                return Answer::Defer("flags-range");
            }
            let Ok(flags) = u32::try_from(flags) else {
                return Answer::Defer("flags-range");
            };
            let mut fields = Fields {
                trace: u128::from_le_bytes(bytes),
                span: span_id,
                flags,
                remote: false,
                state: std::ptr::null_mut(),
            };
            if full {
                let remote = item(2);
                if remote != ffi::Py_True() && remote != ffi::Py_False() {
                    return Answer::Defer("remote-type");
                }
                fields.remote = remote == ffi::Py_True();
                fields.state = item(4);
            }
            Answer::Value(fields)
        }
    }

    /// `key=value,key=value` for an exact `TraceState` whose own `_dict` is an exact dict of
    /// exact strings: what `to_header()` joins. `None` for anything else, and for a rendering over
    /// `max_bytes`, which is found without converting a string longer than that.
    ///
    /// # Safety
    /// `state` is a live object that stays alive for the call, and the GIL is held.
    unsafe fn header(&self, state: *mut ffi::PyObject, max_bytes: usize) -> Option<String> {
        // SAFETY: see the function contract. Each call is explained where it is made.
        unsafe {
            if ffi::Py_TYPE(state) != self.state.as_ptr().cast() {
                return None;
            }
            let InstanceValue::Stored(entries) = instance_value(
                self.layout,
                Borrowed::new(state)?,
                "_dict",
                MAX_INSTANCE_ENTRIES,
            ) else {
                return None;
            };
            let entries = entries.as_ptr();
            if ffi::Py_TYPE(entries) != &raw mut ffi::PyDict_Type {
                return None;
            }
            let mut out = String::new();
            let (mut position, mut seen) = (0, 0_usize);
            let (mut key, mut value) = (std::ptr::null_mut(), std::ptr::null_mut());
            // `PyDict_Next` walks the entries in insertion order; it never hashes or compares.
            while ffi::PyDict_Next(entries, &raw mut position, &raw mut key, &raw mut value) != 0 {
                seen = seen.saturating_add(1);
                if seen > MAX_STATE_ENTRIES {
                    return None;
                }
                // A key or value with more characters than the bound has at least that many
                // UTF-8 bytes: refused before it is converted, so no long string is ever copied.
                for part in [key, value] {
                    if ffi::Py_TYPE(part) != &raw mut ffi::PyUnicode_Type
                        || usize::try_from(ffi::PyUnicode_GetLength(part))
                            .map_or(true, |chars| chars > max_bytes)
                    {
                        return None;
                    }
                }
                if seen > 1 {
                    out.push(',');
                }
                out.push_str(text(key)?);
                out.push('=');
                out.push_str(text(value)?);
                if out.len() > max_bytes {
                    return None;
                }
            }
            Some(out)
        }
    }

    /// Ends the plan when a watched dictionary changes a name the proof used.
    fn dict_event(&self, event: c_int, dict: *mut ffi::PyObject, key: *mut ffi::PyObject) {
        // PyDict_EVENT_ADDED, _MODIFIED and _DELETED carry the key; the rest change everything.
        let keyed = (0..=2).contains(&event) && !key.is_null();
        for watched in self.dicts.iter().filter(|w| w.dict.as_ptr() == dict) {
            // SAFETY: as in `policy_native::Plan::dict_event`: a key that is not an exact `str`
            // ends the plan uncompared; two exact strings compare by their buffers.
            let touches = !keyed
                || watched.names.is_empty()
                || unsafe {
                    ffi::Py_TYPE(key) != &raw mut ffi::PyUnicode_Type
                        || watched.names.iter().any(|name| {
                            name.as_ptr() == key || ffi::PyUnicode_Compare(name.as_ptr(), key) == 0
                        })
                };
            if touches {
                self.end();
            }
        }
    }

    fn type_event(&self, ty: *mut ffi::PyTypeObject) {
        if self
            .types
            .iter()
            .any(|watched| watched.as_ptr().cast() == ty)
        {
            self.end();
        }
    }
}

/// The UTF-8 of an exact `str`. The buffer is cached on the string, which the caller keeps alive.
///
/// # Safety
/// `object` is a live object that outlives the returned slice, and the GIL is held.
unsafe fn text<'a>(object: *mut ffi::PyObject) -> Option<&'a str> {
    // SAFETY: see the function contract. `PyUnicode_AsUTF8AndSize` encodes an exact `str` in C;
    // a lone surrogate sets `UnicodeEncodeError`, cleared here.
    unsafe {
        if ffi::Py_TYPE(object) != &raw mut ffi::PyUnicode_Type {
            return None;
        }
        let mut size = 0;
        let data: *const c_char = ffi::PyUnicode_AsUTF8AndSize(object, &raw mut size);
        if data.is_null() {
            ffi::PyErr_Clear();
            return None;
        }
        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), usize::try_from(size).ok()?);
        std::str::from_utf8(bytes).ok()
    }
}

/// Called by `policy_native`'s dict watcher, inside the mutation, with the GIL held.
pub(crate) fn dict_event(event: c_int, dict: *mut ffi::PyObject, key: *mut ffi::PyObject) {
    // SAFETY: the GIL is held; the body flips an atomic and compares strings.
    unsafe {
        CURRENT.with(|plan| {
            if let Some(plan) = plan {
                plan.dict_event(event, dict, key);
            }
        });
    }
}

/// Called by `policy_native`'s type watcher, with the GIL held.
pub(crate) fn type_event(ty: *mut ffi::PyTypeObject) {
    // SAFETY: as `dict_event`.
    unsafe {
        CURRENT.with(|plan| {
            if let Some(plan) = plan {
                plan.type_event(ty);
            }
        });
    }
}

fn current(py: Python<'_>, callable: *mut ffi::PyObject, full: bool) -> Answer {
    // SAFETY: every caller holds the GIL, and `read` runs no Python.
    unsafe {
        CURRENT.with(|plan| plan.map_or(Answer::Unarmed, |plan| plan.read(py, callable, full)))
    }
}

fn candidates(py: Python<'_>) -> Vec<Py<PyAny>> {
    CANDIDATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|class| class.clone_ref(py))
        .collect()
}

/// Proves, watches, then proves again under watch. Python runs here.
fn arm(py: Python<'_>, prover: &Bound<'_, PyAny>, callable: &Py<PyAny>, force: bool) -> bool {
    if !force && !matches!(current(py, callable.as_ptr(), false), Answer::Unarmed) {
        return true;
    }
    let prove = || -> Option<RawPlan> {
        let offered = PyList::new(py, candidates(py)).ok()?;
        let plan = prover
            .call1((callable.clone_ref(py), offered))
            .map_err(|error| crate::host_interrupt::keep_for_caller(py, &error))
            .ok()?;
        if plan.is_none() {
            return None;
        }
        plan.extract().ok()
    };
    let armed = (|| {
        let plan = Arc::new(Plan::build(py, prove()?)?);
        // SAFETY: the GIL is held and no `with` body is running. The old plan is dropped after
        // the cell is consistent again, so a finalizer it triggers sees the new one.
        let old = unsafe { CURRENT.replace(Some(Arc::clone(&plan))) };
        if let Some(old) = &old {
            old.end();
        }
        drop(old);
        // Anything that changed while the first proof ran either shows as a different proof
        // now, or changed after the watchers were set and ended the plan.
        // The second proof runs Python, which may let another thread run an event: until it
        // confirms, the installed plan answers as no plan.
        let again = prove().map(|raw| identity(&raw));
        if again.as_ref() == Some(&plan.identity) {
            plan.confirmed.store(true, Ordering::Relaxed);
        } else {
            plan.end();
        }
        plan.valid.load(Ordering::Relaxed).then_some(())
    })()
    .is_some();
    let counter = if armed { &ARMS } else { &ARM_FAILURES };
    counter.fetch_add(1, Ordering::Relaxed);
    if !armed {
        // A failed proof may have raised; nothing is left pending.
        // SAFETY: the GIL is held.
        unsafe { ffi::PyErr_Clear() };
    }
    armed
}

/// One output handle's view of the process-wide plan. Proofs run only from `arm`, which the
/// controller thread calls; an event never proves.
#[derive(Default)]
pub(crate) struct NativeContext {
    prover: OnceLock<Py<PyAny>>,
    /// As `policy_native::NativePolicy`: after `n` failed proofs in a row the next waits `2^n`
    /// controller calls, at most 64.
    since_failure: AtomicU64,
    failures: AtomicU8,
    /// Controller calls since the last proof made for a listed class, and the backoff exponent
    /// for those proofs: they run after `2^n` calls (at most 64) while none proves a new class.
    since_unproved: AtomicU64,
    unproved_backoff: AtomicU8,
}

/// A defer the current span itself causes, not the context's route: the Python reference reads
/// that span as it reads a class no proof covers.
/// Named one by one, so a new reason makes no Python call until it is added here.
fn span_level(reason: &str) -> bool {
    matches!(
        reason,
        "span-class"
            | "span-method"
            | "span"
            | "span-context-missing"
            | "span-context-type"
            | "span-context-size"
            | "id-type"
            | "trace-id-range"
            | "span-id-range"
            | "flags-type"
            | "flags-range"
            | "remote-type"
    )
}

/// The Python reference read, once: the span's own `get_span_context()` runs, as OpenTelemetry's
/// log correlation and propagators call it. The caller holds capture suppression, so nothing it
/// runs is captured. A failure sends the event without trace context, counted; what the host's
/// own signal handler raised goes back to the host.
fn python_read(py: Python<'_>, callable: &Py<PyAny>) -> Option<(u128, u64, u32)> {
    PYTHON_READS.fetch_add(1, Ordering::Relaxed);
    let read = callable
        .call0(py)
        .map_err(|error| crate::host_interrupt::keep_if_hosts(py, &error))
        .ok()
        .and_then(|answer| exact_ids(answer.bind(py)));
    if read.is_none() {
        UNPROVEN.fetch_add(1, Ordering::Relaxed);
    }
    read
}

/// A Python read's `(trace_id, span_id, flags)`, taken only from an exact tuple of exact ints, so
/// no `__index__` (host code) runs and nothing else is coerced into an ID. `None` otherwise.
pub(crate) fn exact_ids(answer: &Bound<'_, PyAny>) -> Option<(u128, u64, u32)> {
    let items = answer.cast_exact::<pyo3::types::PyTuple>().ok()?;
    if items.len() != 3
        || !items
            .iter()
            .all(|item| item.is_exact_instance_of::<pyo3::types::PyInt>())
    {
        return None;
    }
    items.extract().ok()
}

impl NativeContext {
    /// The trace context at one output point: read natively with no Python call when the current
    /// span's class is proved; for a class that is not, or an instance unlike its proved class,
    /// through the Python reference (`callable`), one call. `None` when the context cannot be
    /// proved or the call fails: the event is then sent without trace context, counted
    /// `context_unproven`. A `Span` subclass seen for the first time is recorded for the
    /// controller to prove; once proved, its events are read natively.
    pub(crate) fn read(&self, py: Python<'_>, callable: &Py<PyAny>) -> Option<(u128, u64, u32)> {
        match current(py, callable.as_ptr(), false) {
            Answer::Value(fields) => {
                NATIVE_ANSWERS.fetch_add(1, Ordering::Relaxed);
                Some((fields.trace, fields.span, fields.flags))
            }
            Answer::UnknownClass(class) => {
                UNKNOWN_CLASS.fetch_add(1, Ordering::Relaxed);
                if let Some(class) = class {
                    if note(class) == Noted::Listed {
                        UNPROVED_SEEN.store(true, Ordering::Relaxed);
                    }
                }
                // Use the Python reader for unproved span classes, including wrappers.
                python_read(py, callable)
            }
            // A proved class's instance that differs from its class (a method stored on the
            // instance, a span context of another class, IDs that are not plain ints): the span
            // is not the class the proof covered, so it is read the same way.
            Answer::Defer(reason) if span_level(reason) => python_read(py, callable),
            Answer::Defer(reason) => {
                UNPROVEN.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut last) = LAST_REASON.try_lock() {
                    *last = reason;
                }
                None
            }
            Answer::Unarmed => {
                UNPROVEN.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Look up the current parent when starting an Observation span. If the native
    /// read is unavailable or inconclusive, fall back to one Python call per span.
    /// Wrapped spans use their own `get_span_context()` method.
    pub(crate) fn read_at_span_start(
        &self,
        py: Python<'_>,
        callable: &Py<PyAny>,
    ) -> Option<crate::spans::owner::CustomerParent> {
        let pointer = callable.as_ptr();
        // SAFETY: the GIL is held and nothing here runs Python: the read, then the rendering of
        // the trace state it found while the Context that owns it is still current.
        let native = unsafe {
            CURRENT.with(|plan| {
                let plan = plan?;
                match plan.read(py, pointer, true) {
                    Answer::Value(fields) => Some((
                        fields.trace,
                        fields.span,
                        fields.flags,
                        // A trace state this can't render (not an exact `TraceState` of exact
                        // strings, or too many entries) is left empty.
                        // Over the span's 512-byte bound it is left empty, never rendered whole.
                        plan.header(fields.state, crate::spans::table::MAX_TRACE_STATE_BYTES)
                            .unwrap_or_default(),
                        // `is_remote`, proved and read with the rest.
                        Some(fields.remote),
                    )),
                    _ => None,
                }
            })
        };
        // Anything the native read cannot decide is read through Python, IDs only: the trace
        // state is then empty.
        native.or_else(|| {
            python_read(py, callable)
                .map(|(trace, span, flags)| (trace, span, flags, String::new(), None))
        })
    }

    /// Arms the plan when none stands for `callable`, the standing one no longer holds its route,
    /// or a span class was recorded since the last proof. True when a plan stands afterwards.
    /// Python (the proof) runs here; only the controller thread calls it.
    pub(crate) fn arm(&self, py: Python<'_>, prover: Py<PyAny>, callable: &Py<PyAny>) -> bool {
        let pending = PENDING.load(Ordering::Relaxed);
        // SAFETY: the GIL is held, and `stands` reads fields only.
        let stands =
            unsafe { CURRENT.with(|plan| plan.is_some_and(|plan| plan.stands(callable.as_ptr()))) };
        let unproved = stands && !pending && self.unproved_due();
        if stands && !pending && !unproved {
            return true;
        }
        let failures = self.failures.load(Ordering::Relaxed).min(6);
        let waited = self.since_failure.fetch_add(1, Ordering::Relaxed);
        if failures > 0 && waited.saturating_add(1) < 1_u64 << failures {
            return stands;
        }
        PENDING.store(false, Ordering::Relaxed);
        let before = proved_classes();
        let prover = self.prover.get_or_init(|| prover);
        let armed = arm(py, prover.bind(py), callable, true);
        if unproved {
            let backoff = self.unproved_backoff.load(Ordering::Relaxed);
            let next = if proved_classes() > before {
                0
            } else {
                backoff.saturating_add(1).min(6)
            };
            self.unproved_backoff.store(next, Ordering::Relaxed);
        }
        self.since_failure.store(0, Ordering::Relaxed);
        if armed {
            self.failures.store(0, Ordering::Relaxed);
        } else {
            self.failures
                .store(failures.saturating_add(1), Ordering::Relaxed);
        }
        armed
    }
}

impl NativeContext {
    /// Whether an event met a listed, unproved class since the last such proof and the backoff
    /// has passed. Clears the flag when it answers yes.
    fn unproved_due(&self) -> bool {
        if !UNPROVED_SEEN.load(Ordering::Relaxed) {
            return false;
        }
        let waited = self.since_unproved.fetch_add(1, Ordering::Relaxed);
        let backoff = self.unproved_backoff.load(Ordering::Relaxed).min(6);
        if waited.saturating_add(1) < 1_u64 << backoff {
            return false;
        }
        self.since_unproved.store(0, Ordering::Relaxed);
        UNPROVED_SEEN.store(false, Ordering::Relaxed);
        true
    }
}

/// How many span classes the standing plan proves.
fn proved_classes() -> usize {
    // SAFETY: the GIL is held by every caller (the controller's arm).
    unsafe { CURRENT.with(|plan| plan.map_or(0, |plan| plan.classes.len())) }
}

#[derive(PartialEq, Eq)]
enum Noted {
    /// Seen for the first time and listed: the next tick proves it.
    Added,
    /// Listed already: a later proof may accept it once it is whole.
    Listed,
    /// The list is full: no proof will ever be offered it.
    Full,
}

/// Records a span class seen under the span key, once, up to `MAX_CLASSES` per process. The
/// list only grows, so a class address cannot be reused while listed. Every holder of its lock
/// holds the GIL, as an event does, so the lock is never contended.
fn note(class: Py<PyAny>) -> Noted {
    let noted = {
        let Ok(mut seen) = CANDIDATES.try_lock() else {
            return Noted::Full;
        };
        if seen.iter().any(|c| c.as_ptr() == class.as_ptr()) {
            Noted::Listed
        } else if seen.len() >= MAX_CLASSES {
            Noted::Full
        } else {
            seen.push(class);
            Noted::Added
        }
    };
    if noted == Noted::Added {
        PENDING.store(true, Ordering::Relaxed);
    }
    noted
}

/// Counts for health and self-metrics: native answers, unproven reads, reads that met a span
/// class no proof covers, reads made through Python, plans ended by a watched change, proofs that
/// armed and failed.
#[pyfunction]
fn context_counts(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let stats = PyDict::new(py);
    for (name, counter) in [
        ("native_answers", &NATIVE_ANSWERS),
        ("context_unproven", &UNPROVEN),
        ("unknown_class", &UNKNOWN_CLASS),
        ("python_reads", &PYTHON_READS),
        ("invalidations", &INVALIDATIONS),
        ("arms", &ARMS),
        ("arm_failures", &ARM_FAILURES),
    ] {
        stats.set_item(name, counter.load(Ordering::Relaxed))?;
    }
    Ok(stats)
}

/// Why the last read the plan could not decide was unproven (`""` before any): for example
/// `context` (the current context is not OpenTelemetry's) or `route`.
#[pyfunction]
fn context_unproven_reason() -> &'static str {
    LAST_REASON.try_lock().map_or("", |reason| *reason)
}

/// Arms the process-wide plan for `callable` outside any output handle. For tests and timing.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_arm(py: Python<'_>, prover: &Bound<'_, PyAny>, callable: Py<PyAny>) -> bool {
    arm(py, prover, &callable, true)
}

/// The native read alone, with the remote flag and the trace state:
/// `("value", (trace, span, flags, remote, state, header))`, `("defer", reason)`,
/// `("class", cls)` or `("unarmed", None)`.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_read(
    py: Python<'_>,
    callable: &Bound<'_, PyAny>,
) -> PyResult<(&'static str, Py<PyAny>)> {
    let pointer = callable.as_ptr();
    // SAFETY: the GIL is held and nothing in the body runs Python: the read, then a new
    // reference to the state and its rendering while the context that owns it is still current.
    let read = unsafe {
        CURRENT.with(|plan| {
            let Some(plan) = plan else {
                return Err(Answer::Unarmed);
            };
            match plan.read(py, pointer, true) {
                Answer::Value(fields) => Ok((
                    fields,
                    held(py, fields.state),
                    plan.header(fields.state, usize::MAX),
                )),
                other => Err(other),
            }
        })
    };
    Ok(match read {
        Ok((fields, state, header)) => (
            "value",
            (
                fields.trace,
                fields.span,
                fields.flags,
                fields.remote,
                state,
                header,
            )
                .into_pyobject(py)?
                .into_any()
                .unbind(),
        ),
        Err(Answer::Defer(reason)) => ("defer", reason.into_pyobject(py)?.into_any().unbind()),
        Err(Answer::UnknownClass(class)) => ("class", class.unwrap_or_else(|| py.None())),
        Err(Answer::Unarmed | Answer::Value(_)) => ("unarmed", py.None()),
    })
}

/// What an output point does (the native read, or `None` when unproven), then what the
/// controller does (prove again when a new class was recorded). For tests.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_ask(
    py: Python<'_>,
    prover: Py<PyAny>,
    callable: Py<PyAny>,
) -> PyResult<Option<(u128, u64, u32)>> {
    let handle = TEST_HANDLE.get_or_init(NativeContext::default);
    let answer = handle.read(py, &callable);
    // What a hook callback does once its work is done: the host's exception the read kept is
    // raised here, as the callback would raise it into the observed frame.
    crate::host_interrupt::hand_back(py, None)?;
    handle.arm(py, prover, &callable);
    Ok(answer)
}

/// The counters, the classes the standing plan proved and every class met so far. For tests.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_stats(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let stats = context_counts(py)?;
    // SAFETY: the GIL is held; cloning references runs no Python.
    let classes: Vec<Py<PyAny>> = unsafe {
        CURRENT.with(|plan| {
            plan.map(|plan| plan.classes.iter().map(|c| c.clone_ref(py)).collect())
                .unwrap_or_default()
        })
    };
    stats.set_item("classes", PyList::new(py, classes)?)?;
    stats.set_item("candidates", PyList::new(py, candidates(py))?)?;
    Ok(stats)
}

/// The handle `_context_native_ask` asks through.
#[cfg(feature = "adapter-test-surface")]
static TEST_HANDLE: OnceLock<NativeContext> = OnceLock::new();

/// Ends the plan and forgets every span class met so far, so each test starts from nothing.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_forget() {
    // SAFETY: the GIL is held and no `with` body is running.
    let old = unsafe { CURRENT.replace(None) };
    let seen = std::mem::take(&mut *CANDIDATES.lock().unwrap_or_else(PoisonError::into_inner));
    PENDING.store(false, Ordering::Relaxed);
    UNPROVED_SEEN.store(false, Ordering::Relaxed);
    if let Some(handle) = TEST_HANDLE.get() {
        handle.failures.store(0, Ordering::Relaxed);
        handle.since_failure.store(0, Ordering::Relaxed);
        handle.since_unproved.store(0, Ordering::Relaxed);
        handle.unproved_backoff.store(0, Ordering::Relaxed);
    }
    // Dropped last: releasing a class can run Python.
    drop((old, seen));
}

/// Nanoseconds per read, best of seven runs: `(native read, Python call and extraction)`.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _context_native_bench(py: Python<'_>, callable: Py<PyAny>, iterations: u32) -> (f64, f64) {
    let best = |body: &mut dyn FnMut()| {
        let mut best = f64::MAX;
        for _ in 0..7 {
            let started = Instant::now();
            for _ in 0..iterations {
                body();
            }
            let each = started.elapsed().as_secs_f64() * 1e9 / f64::from(iterations.max(1));
            best = best.min(each);
        }
        best
    };
    let pointer = callable.as_ptr();
    let native = best(&mut || {
        let value = match current(py, std::hint::black_box(pointer), false) {
            Answer::Value(fields) => Some((fields.trace, fields.span, fields.flags)),
            _ => None,
        };
        std::hint::black_box(value);
    });
    let python = best(&mut || {
        let answer = callable
            .call0(py)
            .ok()
            .and_then(|value| exact_ids(value.bind(py)));
        std::hint::black_box(answer);
    });
    (native, python)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(context_counts, module)?)?;
    module.add_function(wrap_pyfunction!(context_unproven_reason, module)?)?;
    #[cfg(feature = "adapter-test-surface")]
    {
        module.add_function(wrap_pyfunction!(_context_native_arm, module)?)?;
        module.add_function(wrap_pyfunction!(_context_native_stats, module)?)?;
        module.add_function(wrap_pyfunction!(_context_native_read, module)?)?;
        module.add_function(wrap_pyfunction!(_context_native_ask, module)?)?;
        module.add_function(wrap_pyfunction!(_context_native_forget, module)?)?;
        module.add_function(wrap_pyfunction!(_context_native_bench, module)?)?;
    }
    Ok(())
}
