//! The capture policy, read natively at every evaluation point:
//! the state `lifecycle._capture_allowed` reads, without calling Python. Nothing is remembered
//! between evaluation points, so nothing can go stale; what is pinned is the *route* to the state,
//! never an answer. This is the layout form.
//!
//! Arm time (`arm`, Python runs): `_policy_proof.prove` walks the chain the Python policy walks and
//! returns every link. Arming (`LifecycleMonitor.arm_policy`) runs at `init()` on the thread that
//! calls it, on each controller tick and in `drain`, never in a hook. The links are pinned three ways:
//!
//! 1. Dict and type watchers (`PyDict_Watch`, `PyType_Watch`, public since 3.12) end the plan when
//!    a watched module namespace, `sys.modules` or a watched class changes. A watcher is a C
//!    callback inside the mutation, so it needs no polling. This module takes one dict-watcher and
//!    one type-watcher slot of CPython's eight, beside discovery's (`cpython/watch.rs`).
//! 2. What watchers cannot see is compared at every evaluation: each function's code, defaults
//!    and keyword defaults, each module's and pinned object's real type, each watched type's
//!    valid version tag (the flag on 3.12, a nonzero tag on 3.13), and the two attributes the
//!    runtime context instance is read through.
//!    The instance's `__dict__` is never fetched: building it makes every later attribute load
//!    on that object slower for the host (14 ns per `get_current()`, measured).
//! 3. The proof is run a second time after the watchers are in place and must name the same
//!    objects, so a change made while the first proof ran cannot be missed.
//!
//! Evaluation (`Plan::evaluate`, no Python runs): the checks in 2, then `PyContextVar_Get` on
//! OpenTelemetry's own `ContextVar`, a proof that `<context>.get` is `dict.get` bound to that
//! object, a `PyDict_Next` scan for the suppress key, and an exact-type truth test. With
//! `temporalio.workflow` loaded, the thread's running loop is read where `_asyncio` keeps it. On
//! CPython 3.12 that is the thread-state dict, scanned by a table walk that refuses a key with its
//! own `__eq__` (calling `_asyncio._get_running_loop()` there could compare one). On 3.13 it is a
//! thread-state field, read by calling the proof-pinned `_asyncio._get_running_loop` C function,
//! which runs no Python. Temporal's marker on the loop is read the way
//! `getattr(loop, name, None)` would answer, through the adapter's stored-field read: a marker
//! other than `None` is a workflow, and refuses. Under ddtrace's OpenTelemetry bridge (`Bridge`) the suppress-flag half reads nothing:
//! the proof showed the bridge's contexts never hold the flag, so only the bridge's method binding
//! is checked. Every state this cannot decide answers `Defer`; with no plan standing it answers
//! `Unarmed`. Either refuses the capture and counts `policy_unproven`: the policy
//! is a "may I capture" answer, and any doubt answers no.

use std::cell::UnsafeCell;
use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(feature = "adapter-test-surface")]
use std::time::Instant;

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};
use pyo3::wrap_pyfunction;

use crate::cpython::{
    class_lacks, dict_scan_entries, instance_value, key_class, verified_layout, Borrowed,
    InstanceValue, RunningLoop, VerifiedLayout,
};
use struct_capture_core::KeyClass;

type DictWatchCallback = unsafe extern "C" fn(
    c_int,
    *mut ffi::PyObject,
    *mut ffi::PyObject,
    *mut ffi::PyObject,
) -> c_int;
type TypeWatchCallback = unsafe extern "C" fn(*mut ffi::PyTypeObject) -> c_int;

// Public CPython 3.12 functions PyO3 does not declare.
extern "C" {
    fn PyDict_AddWatcher(callback: DictWatchCallback) -> c_int;
    fn PyType_AddWatcher(callback: TypeWatchCallback) -> c_int;
    fn PyDict_ClearWatcher(watcher_id: c_int) -> c_int;
    #[cfg(feature = "adapter-test-surface")]
    fn PyType_ClearWatcher(watcher_id: c_int) -> c_int;
    pub(crate) fn PyType_Watch(watcher_id: c_int, ty: *mut ffi::PyObject) -> c_int;
}

/// A context with more table slots than this is unproven: the capture is refused and counted.
pub(crate) const MAX_CONTEXT_ENTRIES: usize = 32;
/// How many stored attributes the layout read looks through on one instance. Temporal 1.34's
/// workflow event loop carries 65, and it is the instance the workflow marker is read on.
pub(crate) const MAX_INSTANCE_ENTRIES: usize = 256;

static NATIVE_ANSWERS: AtomicU64 = AtomicU64::new(0);
/// Captures refused because no plan stood or the plan could not prove the state (`policy_unproven`).
static UNPROVEN: AtomicU64 = AtomicU64::new(0);
static INVALIDATIONS: AtomicU64 = AtomicU64::new(0);
static ARMS: AtomicU64 = AtomicU64::new(0);
static ARM_FAILURES: AtomicU64 = AtomicU64::new(0);

/// The one live plan. Every access holds the GIL, which is what makes the cell sound.
pub(crate) struct GilCell<T>(UnsafeCell<Option<Arc<T>>>);
// SAFETY: only read or written with the GIL held (CPython 3.12 has one per interpreter and this
// module supports the main interpreter only), and no reference into it outlives a native stretch
// that cannot run Python.
unsafe impl<T: Send + Sync> Sync for GilCell<T> {}
static CURRENT: GilCell<Plan> = GilCell::new();

impl<T> GilCell<T> {
    pub(crate) const fn new() -> Self {
        Self(UnsafeCell::new(None))
    }
    /// # Safety
    /// The GIL is held and `body` runs nothing that can reach `replace`.
    pub(crate) unsafe fn with<R>(&self, body: impl FnOnce(Option<&T>) -> R) -> R {
        // SAFETY: see the function contract; no `&mut` exists while `body` runs.
        body(unsafe { (*self.0.get()).as_deref() })
    }
    /// # Safety
    /// The GIL is held and no `with` body is running.
    pub(crate) unsafe fn replace(&self, plan: Option<Arc<T>>) -> Option<Arc<T>> {
        // SAFETY: see the function contract.
        unsafe { std::mem::replace(&mut *self.0.get(), plan) }
    }
}

/// A new strong reference, or `None` for null.
///
/// # Safety
/// `pointer` is null or a live object, and the GIL is held.
pub(crate) unsafe fn held(py: Python<'_>, pointer: *mut ffi::PyObject) -> Option<Py<PyAny>> {
    // SAFETY: see the function contract.
    unsafe { Bound::from_borrowed_ptr_or_opt(py, pointer) }.map(Bound::unbind)
}

pub(crate) struct FunctionGuard {
    function: Py<PyAny>,
    // Held so that a replaced object's address cannot be reused by its replacement.
    code: Py<PyAny>,
    defaults: Option<Py<PyAny>>,
    kwdefaults: Option<Py<PyAny>>,
}
impl FunctionGuard {
    pub(crate) fn new(py: Python<'_>, function: Py<PyAny>) -> Option<Self> {
        let pointer = function.as_ptr();
        // SAFETY: a live object; the type comparison dispatches nothing, and the fields of an
        // exact function are in CPython's public struct.
        unsafe {
            if ffi::Py_TYPE(pointer) != &raw mut ffi::PyFunction_Type {
                return None;
            }
            let raw = pointer.cast::<ffi::PyFunctionObject>();
            Some(Self {
                code: held(py, (*raw).func_code)?,
                defaults: held(py, (*raw).func_defaults),
                kwdefaults: held(py, (*raw).func_kwdefaults),
                function,
            })
        }
    }
    pub(crate) fn holds(&self) -> bool {
        let raw = self.function.as_ptr().cast::<ffi::PyFunctionObject>();
        let pointer =
            |held: &Option<Py<PyAny>>| held.as_ref().map_or(std::ptr::null_mut(), Py::as_ptr);
        // SAFETY: an exact function this guard keeps alive; three field reads.
        unsafe {
            (*raw).func_code == self.code.as_ptr()
                && (*raw).func_defaults == pointer(&self.defaults)
                && (*raw).func_kwdefaults == pointer(&self.kwdefaults)
        }
    }
}

pub(crate) struct Watched {
    pub(crate) dict: Py<PyAny>,
    /// Keys whose change ends the plan; empty means any change does.
    pub(crate) names: Vec<Py<PyAny>>,
}

pub(crate) struct Otel {
    runtime: Py<PyAny>,
    variable: Py<PyAny>,
    context_type: Py<PyAny>,
    key: Py<PyAny>,
    layout: VerifiedLayout,
}

/// ddtrace's OpenTelemetry bridge as OpenTelemetry's runtime context. Its `get_current` builds a
/// new context holding only the span and baggage keys (`_policy_proof_ddtrace`), so the suppress
/// flag is never set and nothing is read from it.
pub(crate) struct Bridge {
    runtime: Py<PyAny>,
    layout: VerifiedLayout,
}

impl Bridge {
    /// `runtime.get_current` still binds the proved function: its type uses the generic lookup
    /// (checked at arm time, watched since), and the instance stores nothing under that name.
    fn holds(&self) -> bool {
        instance_holds(self.layout, self.runtime.as_ptr(), "get_current", None)
    }
}

/// Whether the instance itself stores nothing under `name`, or stores exactly `expected`.
/// Reads the instance's inline values or existing dict by hand: no lookup, no allocation.
pub(crate) fn instance_holds(
    layout: VerifiedLayout,
    object: *mut ffi::PyObject,
    name: &str,
    expected: Option<*mut ffi::PyObject>,
) -> bool {
    // SAFETY: the caller holds the GIL and a reference to `object`, and runs no Python while
    // the borrowed handle is alive.
    let Some(object) = (unsafe { Borrowed::new(object) }) else {
        return false;
    };
    match (
        instance_value(layout, object, name, MAX_INSTANCE_ENTRIES),
        expected,
    ) {
        (InstanceValue::NotStored, None) => true,
        (InstanceValue::Stored(value), Some(expected)) => value.as_ptr() == expected,
        _ => false,
    }
}

struct Temporal {
    /// Temporal 1.11 and 1.12's `maybe_current` raises `RuntimeError` on a thread with no running
    /// loop, which the Python policy refuses; later versions answer "not in a workflow".
    refuse_without_loop: bool,
    layout: VerifiedLayout,
    /// `_asyncio._get_running_loop`, as the proof pinned it. Where the version table answers by
    /// calling it (3.13), its C function runs; on 3.12 it is never called.
    get_running_loop: Py<PyAny>,
    /// The last loop types proved to define no `__temporal_workflow_runtime` along their MRO,
    /// with the CPython version tag each had then. Any change to a type or its bases gives it a
    /// new tag, so a match proves the class side still holds without walking the MRO again.
    /// Several, because a Temporal worker runs activities on one loop type and workflows on
    /// another. Written with the GIL held, round robin.
    proved_types: [AtomicUsize; PROVED_LOOP_TYPES],
    proved_tags: [AtomicU32; PROVED_LOOP_TYPES],
    proved_next: AtomicUsize,
}

/// How many loop types the Temporal read remembers as proved.
const PROVED_LOOP_TYPES: usize = 4;
/// How many class-dictionary entries proving a loop type may scan, once per type version.
const MAX_LOOP_CLASS_ENTRIES: usize = 4096;
const MARKER: &str = "__temporal_workflow_runtime";

pub(crate) struct Plan {
    valid: AtomicBool,
    /// Set once the second proof, run under watch, names the same objects. Until then the plan
    /// is installed (so its watchers see changes) but read as no plan at all.
    confirmed: AtomicBool,
    /// `vars(sys)` and the `sys.modules` dict the proof read. The read never looks anything up in
    /// `sys.modules`: it holds the modules the proof found, and the watcher on this dict ends the
    /// plan when one of their entries is deleted or rebound. So a stand-in that is not a dict, such
    /// as the thread-local proxy Temporal's sandbox puts there around every workflow activation,
    /// leaves the plan standing; another real dict there ends it.
    modules_slot: Option<(usize, usize)>,
    /// Set while `sys.modules` is a stand-in. A stand-in that copies the dict takes a first
    /// import in itself only, which no watcher sees: while one is there, a plan missing its
    /// OpenTelemetry or Temporal half refuses rather than miss a module the policy would find.
    stand_in: AtomicBool,
    /// Under ddtrace's bridge, the builtins dict the bridge's imports go through. As with
    /// `sys.modules`, the read never imports: `__import__` set to a stand-in (Temporal's sandbox
    /// sets a thread-local one around every workflow activation) leaves the plan standing;
    /// deleted, it ends the plan.
    import_slot: Option<usize>,
    policy: Py<PyAny>,
    functions: Vec<FunctionGuard>,
    modules: Vec<Py<PyAny>>,
    pinned: Vec<(Py<PyAny>, Py<PyAny>)>,
    dicts: Vec<Watched>,
    types: Vec<Py<PyAny>>,
    otel: Option<Otel>,
    temporal: Option<Temporal>,
    bridge: Option<Bridge>,
    identity: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Allowed,
    Refused,
    /// The plan stands, but cannot prove this state: the capture is refused, counted
    /// `policy_unproven`.
    Defer,
    /// No plan stands for this policy.
    Unarmed,
}

pub(crate) type RawOtel = (
    Py<PyAny>,
    Py<PyAny>,
    Py<PyAny>,
    Py<PyAny>,
    Py<PyAny>,
    Py<PyAny>,
);
type RawPlan = (
    Py<PyAny>,
    Vec<Py<PyAny>>,
    Vec<Py<PyAny>>,
    Vec<(Py<PyAny>, Py<PyAny>)>,
    Vec<(Py<PyAny>, Vec<Py<PyAny>>)>,
    Vec<Py<PyAny>>,
    Option<RawOtel>,
    // `_asyncio._get_running_loop`, `RuntimeError`, and whether Temporal's `maybe_current`
    // guards a thread with no running loop (1.13 and later) or raises there (1.11 and 1.12).
    Option<(Py<PyAny>, Py<PyAny>, bool)>,
    // ddtrace's OpenTelemetry bridge, when it is the runtime context: its instance, OpenTelemetry's
    // `Context` class, and the builtins dict its imports go through.
    Option<(Py<PyAny>, Py<PyAny>, Py<PyAny>)>,
);

/// Every object the proof named, in order, so two proofs can be compared by identity.
fn identity(raw: &RawPlan) -> Vec<usize> {
    let (policy, functions, modules, pinned, dicts, types, otel, temporal, bridge) = raw;
    let mut out = vec![policy.as_ptr() as usize, functions.len(), modules.len()];
    let address = |object: &Py<PyAny>| object.as_ptr() as usize;
    out.extend(functions.iter().map(address));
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
    match otel {
        // The last entry is a fresh probe object, different each time.
        Some((runtime, method, variable, context_type, key, _)) => out.extend([
            1,
            address(runtime),
            address(method),
            address(variable),
            address(context_type),
            address(key),
        ]),
        None => out.push(0),
    }
    match temporal {
        Some((reader, error, guarded)) => {
            out.extend([1, address(reader), address(error), usize::from(*guarded)]);
        }
        None => out.push(0),
    }
    match bridge {
        Some((runtime, context_type, builtins)) => {
            out.extend([
                1,
                address(runtime),
                address(context_type),
                address(builtins),
            ]);
        }
        None => out.push(0),
    }
    out
}

static IDS: OnceLock<(c_int, c_int)> = OnceLock::new();

/// The policy plan's dict watcher ID once it is registered, without registering it: what the
/// discovery dict watcher's callback may ask, since it runs inside a host's change.
pub(crate) fn registered_dict_watcher() -> Option<c_int> {
    IDS.get().map(|(dict, _)| *dict)
}

/// The policy plan's dict and type watcher IDs, registered the first time they are needed. Only a
/// registration that succeeded is kept: when another tool holds all eight slots of a kind, this
/// proof fails, and a later one tries again once a slot is free.
pub(crate) fn watcher_ids() -> Option<(c_int, c_int)> {
    if let Some(ids) = IDS.get() {
        return Some(*ids);
    }
    // SAFETY: the GIL is held by every caller, so registrations never race; both register a C
    // callback for the life of the interpreter and report failure (eight watchers of each kind
    // exist) with -1 and an error set.
    let ids = unsafe {
        let dict = PyDict_AddWatcher(dict_changed);
        if dict < 0 {
            ffi::PyErr_Clear();
            return None;
        }
        let ty = PyType_AddWatcher(type_changed);
        if ty < 0 {
            // Give the dict slot back rather than hold one of CPython's eight for nothing.
            ffi::PyErr_Clear();
            PyDict_ClearWatcher(dict);
            ffi::PyErr_Clear();
            return None;
        }
        (dict, ty)
    };
    Some(*IDS.get_or_init(|| ids))
}

/// Whether every key of the exact dict `dict` is one the adapter's `key_class` reads as an exact
/// `str` or as unable to equal one. A key that compares by its own `__eq__` (with a `str`'s hash)
/// could later answer a lookup differently with no write the watcher sees, so a proof refuses a
/// route through such a dict; one inserted later is a write, which ends the plan. Arm time only;
/// reads key types, runs nothing.
pub(crate) fn plain_keys(dict: &Py<PyAny>) -> bool {
    let (mut position, mut key, mut value) = (0, std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: an exact dict (checked by every caller) with the GIL held; `PyDict_Next` walks
    // slots and borrows each key, which the dict holds while nothing runs.
    unsafe {
        while ffi::PyDict_Next(
            dict.as_ptr(),
            &raw mut position,
            &raw mut key,
            &raw mut value,
        ) != 0
        {
            if matches!(
                Borrowed::new(key).map(key_class),
                Some(KeyClass::Custom) | None
            ) {
                return false;
            }
        }
    }
    true
}

pub(crate) fn exact(object: &Py<PyAny>, ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: a live object; reading its type dispatches nothing.
    unsafe { ffi::Py_TYPE(object.as_ptr()) == ty }
}

pub(crate) fn generic_getattr(ty: &Py<PyAny>) -> bool {
    // SAFETY: a live type object (checked by the caller); `PyType_GetSlot` reads one slot.
    let slot = unsafe { ffi::PyType_GetSlot(ty.as_ptr().cast(), ffi::Py_tp_getattro) };
    let generic: ffi::getattrofunc = ffi::PyObject_GenericGetAttr;
    slot as usize == generic as usize
}

pub(crate) fn version_valid(ty: &Py<PyAny>) -> bool {
    // SAFETY: a live type object; one field read.
    unsafe { crate::cpython::version_tag_valid(ty.as_ptr().cast()) }
}

impl Plan {
    /// Checks what Python cannot check for itself and puts the watchers in place.
    fn build(py: Python<'_>, raw: RawPlan) -> Option<Self> {
        let identity = identity(&raw);
        let (policy, functions, modules, pinned, dicts, types, otel, temporal, bridge) = raw;
        let (dict_watcher, type_watcher) = watcher_ids()?;
        let functions = functions
            .into_iter()
            .map(|function| FunctionGuard::new(py, function))
            .collect::<Option<Vec<_>>>()?;
        if !modules
            .iter()
            .all(|module| exact(module, &raw mut ffi::PyModule_Type))
        {
            return None;
        }
        if !pinned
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
        let otel = match otel {
            None => None,
            Some(raw) => Some(Otel::build(py, raw, &pinned)?),
        };
        let temporal = match temporal {
            None => None,
            Some((running_loop, runtime_error, guarded)) => {
                // SAFETY: reading a static exported by libpython.
                let genuine = unsafe { ffi::PyExc_RuntimeError };
                if runtime_error.as_ptr() != genuine
                    || !exact(&running_loop, &raw mut ffi::PyCFunction_Type)
                {
                    return None;
                }
                // Temporal asks `asyncio.get_running_loop`, which the proof pins to `_asyncio`'s
                // builtin. The version table answers as it would: 3.12 walks to the thread-state
                // entry it reads; 3.13 calls this `_get_running_loop`'s C function, which only
                // returns the thread state's loop.
                Some(Temporal {
                    refuse_without_loop: !guarded,
                    layout: verified_layout(py).ok()?,
                    get_running_loop: running_loop,
                    proved_types: std::array::from_fn(|_| AtomicUsize::new(0)),
                    proved_tags: std::array::from_fn(|_| AtomicU32::new(0)),
                    proved_next: AtomicUsize::new(0),
                })
            }
        };
        let (bridge, import_slot) = match bridge {
            None => (None, None),
            Some((runtime, context_type, builtins)) => {
                let runtime_type = pinned
                    .iter()
                    .find(|(object, _)| object.as_ptr() == runtime.as_ptr())
                    .map(|(_, ty)| ty)?;
                // `context.copy()` and `context.get(key)` are looked up on the bridge's contexts.
                let lookups = generic_getattr(runtime_type)
                    && types.iter().any(|t| t.as_ptr() == context_type.as_ptr())
                    && generic_getattr(&context_type);
                if otel.is_some() || !lookups || !exact(&builtins, &raw mut ffi::PyDict_Type) {
                    return None;
                }
                let slot = builtins.as_ptr() as usize;
                let bridge = Bridge {
                    runtime,
                    layout: verified_layout(py).ok()?,
                };
                (Some(bridge), Some(slot))
            }
        };
        // The proof lists `(vars(sys), ["modules"])` and then `(sys.modules, [...])`.
        let modules_slot = match watched.as_slice() {
            [_, slot, held, ..]
                if slot.names.len() == 1
                    && slot.names.first().is_some_and(|name| {
                        name.bind(py)
                            .cast::<PyString>()
                            .is_ok_and(|name| name.to_str().is_ok_and(|n| n == "modules"))
                    }) =>
            {
                Some((slot.dict.as_ptr() as usize, held.dict.as_ptr() as usize))
            }
            _ => None,
        };
        let plan = Self {
            valid: AtomicBool::new(true),
            confirmed: AtomicBool::new(false),
            modules_slot,
            stand_in: AtomicBool::new(false),
            import_slot,
            policy,
            functions,
            modules,
            pinned,
            dicts: watched,
            types,
            otel,
            temporal,
            bridge,
            identity,
        };
        (plan.route_holds()
            && plan.otel.as_ref().is_none_or(Otel::runtime_holds)
            && plan.bridge.as_ref().is_none_or(Bridge::holds))
        .then_some(plan)
    }

    /// Ends the plan for a watched change, counted under `invalidations`.
    fn end(&self) {
        if self.valid.swap(false, Ordering::Relaxed) {
            INVALIDATIONS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ends the plan because a proof replaced it or did not confirm it: not a watched change, so
    /// not counted.
    fn retire(&self) {
        self.valid.store(false, Ordering::Relaxed);
    }

    /// The per-evaluation checks for everything no watcher reports. Field reads only.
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

    /// Whether this plan is still the one to use for `policy`: no watched change ended it and
    /// every route check holds. False means the controller proves again.
    fn stands(&self, policy: *mut ffi::PyObject) -> bool {
        self.valid.load(Ordering::Relaxed)
            && self.confirmed.load(Ordering::Relaxed)
            && self.policy.as_ptr() == policy
            && self.route_holds()
            && self.otel.as_ref().is_none_or(Otel::runtime_holds)
            && self.bridge.as_ref().is_none_or(Bridge::holds)
    }

    /// No Python runs in here. See the module docs for each call.
    fn evaluate(&self, policy: *mut ffi::PyObject) -> Answer {
        if !self.valid.load(Ordering::Relaxed)
            || !self.confirmed.load(Ordering::Relaxed)
            || self.policy.as_ptr() != policy
        {
            return Answer::Unarmed;
        }
        if !self.route_holds() {
            return Answer::Defer;
        }
        if self.stand_in.load(Ordering::Relaxed)
            && (self.temporal.is_none() || (self.otel.is_none() && self.bridge.is_none()))
        {
            return Answer::Defer;
        }
        // Both halves are reads, so their order cannot change the answer. A Temporal workflow
        // refuses whatever the context holds.
        if let Some(temporal) = &self.temporal {
            match temporal.in_workflow() {
                Some(true) => return Answer::Refused,
                Some(false) => {}
                None => return Answer::Defer,
            }
        }
        if !self.otel.as_ref().is_none_or(Otel::runtime_holds)
            || !self.bridge.as_ref().is_none_or(Bridge::holds)
        {
            return Answer::Defer;
        }
        // Under ddtrace's bridge the proof showed the current context never holds the flag.
        match self.otel.as_ref().map(Otel::suppressed) {
            None | Some(Some(false)) => Answer::Allowed,
            Some(Some(true)) => Answer::Refused,
            Some(None) => Answer::Defer,
        }
    }

    fn dict_event(
        &self,
        event: c_int,
        dict: *mut ffi::PyObject,
        key: *mut ffi::PyObject,
        new_value: *mut ffi::PyObject,
    ) {
        // PyDict_EVENT_ADDED, _MODIFIED and _DELETED carry the key; the rest change everything.
        let keyed = (0..=2).contains(&event) && !key.is_null();
        // `sys.modules` set to a stand-in that is not a dict, or back to the proved dict
        // (PyDict_EVENT_MODIFIED), leaves the plan standing. See `modules_slot`.
        if let Some((slot, held)) = self.modules_slot {
            // SAFETY: as below; `key` is live for a keyed event, and both strings are exact.
            let modules_key = keyed
                && dict as usize == slot
                && unsafe {
                    ffi::Py_TYPE(key) == &raw mut ffi::PyUnicode_Type
                        && self.dicts.iter().any(|w| {
                            w.dict.as_ptr() as usize == slot
                                && w.names
                                    .iter()
                                    .any(|name| ffi::PyUnicode_Compare(name.as_ptr(), key) == 0)
                        })
                };
            // Another real dict there ends the plan, so the controller proves it.
            if modules_key && event == 1 && !new_value.is_null() {
                if new_value as usize == held {
                    self.stand_in.store(false, Ordering::Relaxed);
                    return;
                }
                // SAFETY: `new_value` is a live object CPython passed for a MODIFIED event.
                if unsafe { ffi::Py_TYPE(new_value) != &raw mut ffi::PyDict_Type } {
                    self.stand_in.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
        // SAFETY: `key` is live for a keyed event; an exact `str` compared by its buffer.
        let import_key = self.import_slot.is_some_and(|slot| dict as usize == slot)
            && keyed
            && event == 1
            && !new_value.is_null()
            && unsafe {
                ffi::Py_TYPE(key) == &raw mut ffi::PyUnicode_Type
                    && ffi::PyUnicode_CompareWithASCIIString(key, c"__import__".as_ptr()) == 0
            };
        if import_key {
            return;
        }
        for watched in self.dicts.iter().filter(|w| w.dict.as_ptr() == dict) {
            // SAFETY: `key` is a live object CPython passed for a keyed event. A key that is not
            // an exact `str` could equal a watched name through its own `__eq__`, which this
            // must not call, so it ends the plan. `PyUnicode_Compare` on two exact strings
            // compares their buffers.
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

impl Otel {
    /// Checks what Python cannot check for itself about the route to the current context.
    pub(crate) fn build(
        py: Python<'_>,
        raw: RawOtel,
        pinned: &[(Py<PyAny>, Py<PyAny>)],
    ) -> Option<Self> {
        let (runtime, runtime_method, variable, context_type, key, probe) = raw;
        let get_name = PyString::intern(py, "get").unbind();
        // The C function a bound `get` of `object` runs, when it is a builtin bound to `object`.
        let bound_get = |object: &Bound<'_, PyAny>| {
            let object = object.as_ptr();
            // SAFETY: `object` is live and the GIL is held. Arm time may run Python, so a plain
            // attribute lookup is fine here; the result is only inspected, then released.
            unsafe {
                let bound = ffi::PyObject_GetAttr(object, get_name.as_ptr());
                if bound.is_null() {
                    ffi::PyErr_Clear();
                    return None;
                }
                let function = if ffi::Py_TYPE(bound) == &raw mut ffi::PyCFunction_Type
                    && ffi::PyCFunction_GetSelf(bound) == object
                {
                    ffi::PyCFunction_GetFunction(bound).map(|function| function as usize)
                } else {
                    None
                };
                ffi::Py_DECREF(bound);
                function
            }
        };
        // SAFETY: live objects; type checks only.
        if unsafe {
            ffi::PyContextVar_CheckExact(variable.as_ptr()) == 0
                || !exact(&key, &raw mut ffi::PyUnicode_Type)
                || !exact(&probe, context_type.as_ptr().cast())
                || !exact(&runtime_method, &raw mut ffi::PyFunction_Type)
                || !generic_getattr(&context_type)
        } {
            return None;
        }
        // The context's `get` runs `dict.get`'s own C function, as an exact dict's does.
        let plain = PyDict::new(py);
        if bound_get(probe.bind(py))? != bound_get(plain.as_any())? {
            return None;
        }
        let runtime_type = pinned
            .iter()
            .find(|(object, _)| object.as_ptr() == runtime.as_ptr())
            .map(|(_, ty)| ty)?;
        if !generic_getattr(runtime_type) {
            return None;
        }
        Some(Otel {
            runtime,
            variable,
            context_type,
            key,
            layout: verified_layout(py).ok()?,
        })
    }

    /// `runtime._current_context` is still the proved variable and `runtime.get_current` still
    /// binds the proved function. The runtime context's type uses the generic lookup (checked at
    /// arm time, watched since) and has no class attribute named `_current_context`, so the
    /// first read returns what the instance stores; the second builds a bound method unless the
    /// instance shadows it. Neither calls anything.
    pub(crate) fn runtime_holds(&self) -> bool {
        let runtime = self.runtime.as_ptr();
        instance_holds(
            self.layout,
            runtime,
            "_current_context",
            Some(self.variable.as_ptr()),
        ) && instance_holds(self.layout, runtime, "get_current", None)
    }

    /// `Some(suppressed)`, or `None` for any state only the Python policy can decide.
    fn suppressed(&self) -> Option<bool> {
        let context = self.current()?;
        // SAFETY: `context` is live until the decrement below; `truth` reads exact builtins.
        let answer = self.find(context).and_then(|found| unsafe { truth(found) });
        // SAFETY: the context variable (or its default) still holds the value, so this is never
        // the last reference and no finalizer runs.
        unsafe { ffi::Py_DECREF(context) };
        answer
    }

    /// A new reference to what OpenTelemetry's context variable holds on this thread, or `None`
    /// where `ContextVar.get()` would raise. The caller releases it; the variable still holds it.
    pub(crate) fn current(&self) -> Option<*mut ffi::PyObject> {
        let mut value = std::ptr::null_mut();
        // SAFETY: an exact `ContextVar`. This walks the thread's current context (a hash trie
        // keyed by `ContextVar` objects, compared by identity) and returns a new reference to
        // the value or the variable's default. It calls nothing.
        let status = unsafe {
            ffi::PyContextVar_Get(self.variable.as_ptr(), std::ptr::null_mut(), &raw mut value)
        };
        if status < 0 || value.is_null() {
            // An error, or no value and no default: `ContextVar.get()` raises `LookupError`.
            // SAFETY: clears the error a failed call set.
            unsafe { ffi::PyErr_Clear() };
            return None;
        }
        Some(value)
    }

    /// With the layout read, nothing stored on the instance under `get` is the whole proof: the
    /// class attribute is the proved `dict.get` for as long as the type watcher is quiet.
    unsafe fn get_is_dict_get(&self, context: *mut ffi::PyObject) -> bool {
        instance_holds(self.layout, context, "get", None)
    }

    /// What `<context>.get(key)` returns for the proved key: `Some(null)` when the key is absent,
    /// a borrowed value otherwise, `None` for any state only Python can decide.
    pub(crate) fn find(&self, context: *mut ffi::PyObject) -> Option<*mut ffi::PyObject> {
        // SAFETY: `context` is live for this call (the caller holds a reference). Each call is
        // explained where it is made.
        unsafe {
            if ffi::Py_TYPE(context) != self.context_type.as_ptr().cast() {
                return None;
            }
            // `<context>.get` must be `dict.get` bound to this object: an instance attribute
            // named `get` would shadow it. The type's lookup is the generic one (checked at arm
            // time, watched since), `get` on the class is a method descriptor, so this reads
            // the instance's own storage and otherwise builds a builtin bound method.
            if !self.get_is_dict_get(context) {
                return None;
            }
            // `dict.get(key)` for an exact `str` key, by scanning: `PyDict_Next` never hashes
            // or compares, so a custom key's `__eq__` cannot run. The whole table is scanned, not
            // just up to the flag: `dict.get` follows probe order, so a colliding custom key
            // anywhere (one that took a freed slot ahead of the flag's, say) could be the one it
            // returns. Any such key leaves the read unproven. The bound counts the table's slots,
            // deleted ones included, before the first call walks them.
            let entries = Borrowed::new(context).and_then(|c| dict_scan_entries(self.layout, c));
            if entries.is_none_or(|n| n > MAX_CONTEXT_ENTRIES) {
                return None;
            }
            let key = self.key.as_ptr();
            let (mut position, mut seen) = (0, 0_usize);
            let (mut stored, mut value) = (std::ptr::null_mut(), std::ptr::null_mut());
            let mut found = std::ptr::null_mut();
            while ffi::PyDict_Next(context, &raw mut position, &raw mut stored, &raw mut value) != 0
            {
                seen = seen.saturating_add(1);
                if seen > MAX_CONTEXT_ENTRIES {
                    return None;
                }
                // The adapter's own rule for which keys cannot equal a `str` (`dict.rs`).
                match Borrowed::new(stored).map(key_class) {
                    Some(KeyClass::ExactStr) => {
                        if stored == key || ffi::PyUnicode_Compare(stored, key) == 0 {
                            found = value;
                        }
                    }
                    Some(KeyClass::CannotEqualStr) => {}
                    Some(KeyClass::Custom) | None => return None,
                }
            }
            Some(found)
        }
    }
}

/// `bool(value)` for the objects whose truth is decided without calling anything.
///
/// # Safety
/// `value` is null or a live object, and the GIL is held.
unsafe fn truth(value: *mut ffi::PyObject) -> Option<bool> {
    // SAFETY: see the function contract; `PyObject_IsTrue` on these exact builtin types reads
    // a size or a number.
    unsafe {
        if value.is_null() || value == ffi::Py_None() || value == ffi::Py_False() {
            return Some(false);
        }
        if value == ffi::Py_True() {
            return Some(true);
        }
        let ty = ffi::Py_TYPE(value);
        let plain = [
            &raw mut ffi::PyLong_Type,
            &raw mut ffi::PyUnicode_Type,
            &raw mut ffi::PyFloat_Type,
            &raw mut ffi::PyBytes_Type,
            &raw mut ffi::PyTuple_Type,
            &raw mut ffi::PyList_Type,
            &raw mut ffi::PyDict_Type,
        ];
        if !plain.contains(&ty) {
            return None;
        }
        match ffi::PyObject_IsTrue(value) {
            0 => Some(false),
            1 => Some(true),
            _ => {
                ffi::PyErr_Clear();
                None
            }
        }
    }
}

impl Temporal {
    /// Whether `getattr(loop, MARKER, None)` on a loop of type `ty` reads only the instance: a
    /// generic lookup and no class attribute named `MARKER`. Proved once per type version.
    ///
    /// # Safety
    /// `ty` is the live type of a live object, and the GIL is held.
    unsafe fn class_lacks_marker(&self, ty: *mut ffi::PyTypeObject) -> bool {
        // SAFETY: see the contract. Flags and the version tag are fields of the public struct.
        let (valid, tag) = unsafe { (crate::cpython::version_tag_valid(ty), (*ty).tp_version_tag) };
        if valid
            && self
                .proved_types
                .iter()
                .zip(&self.proved_tags)
                .any(|(t, g)| {
                    t.load(Ordering::Relaxed) == ty as usize && g.load(Ordering::Relaxed) == tag
                })
        {
            return true;
        }
        let lacks = class_lacks(self.layout, ty, MARKER, MAX_LOOP_CLASS_ENTRIES) == Some(true);
        if lacks && valid {
            let slot = self.proved_next.fetch_add(1, Ordering::Relaxed) % PROVED_LOOP_TYPES;
            if let (Some(t), Some(g)) = (self.proved_types.get(slot), self.proved_tags.get(slot)) {
                t.store(ty as usize, Ordering::Relaxed);
                g.store(tag, Ordering::Relaxed);
            }
        }
        lacks
    }

    /// Whether the Python policy's Temporal check refuses on this thread: the thread's running
    /// event loop carries Temporal's runtime under `__temporal_workflow_runtime` exactly inside a
    /// workflow (`_Runtime.maybe_current()` is `getattr(loop, that_name, None)`), and with no
    /// running loop Temporal 1.11 and 1.12 raise, which the policy refuses too. `None` for a state
    /// the read cannot prove, which the caller refuses.
    fn in_workflow(&self) -> Option<bool> {
        // SAFETY: the GIL is held, and the reads below run no Python, so nothing can remove the
        // loop the thread state holds while they look at it.
        unsafe {
            let running =
                match crate::cpython::running_loop(self.layout, self.get_running_loop.as_ptr()) {
                    RunningLoop::Running(running) => running,
                    RunningLoop::NotRunning => return Some(self.refuse_without_loop),
                    RunningLoop::Unknown => return None,
                };
            if !self.class_lacks_marker(ffi::Py_TYPE(running.as_ptr())) {
                return None;
            }
            match instance_value(self.layout, running, MARKER, MAX_INSTANCE_ENTRIES) {
                InstanceValue::Stored(runtime) => Some(runtime.as_ptr() != ffi::Py_None()),
                InstanceValue::NotStored => Some(false),
                InstanceValue::Unknown => None,
            }
        }
    }
}

unsafe extern "C" fn dict_changed(
    event: c_int,
    dict: *mut ffi::PyObject,
    key: *mut ffi::PyObject,
    new_value: *mut ffi::PyObject,
) -> c_int {
    // SAFETY: CPython calls a dict watcher with the GIL held, before applying the change. The
    // body flips an atomic and compares strings and addresses; it runs no Python and replaces
    // no plan.
    unsafe {
        CURRENT.with(|plan| {
            if let Some(plan) = plan {
                plan.dict_event(event, dict, key, new_value);
            }
        });
    }
    // The trace-context read shares these watchers; its handler flips atomics and compares
    // strings, as this one does.
    crate::context_native::dict_event(event, dict, key);
    0
}

unsafe extern "C" fn type_changed(ty: *mut ffi::PyTypeObject) -> c_int {
    // SAFETY: as `dict_changed`.
    unsafe {
        CURRENT.with(|plan| {
            if let Some(plan) = plan {
                plan.type_event(ty);
            }
        });
    }
    crate::context_native::type_event(ty);
    0
}

fn current(policy: *mut ffi::PyObject) -> Answer {
    // SAFETY: every caller holds the GIL, and `evaluate` runs no Python.
    unsafe { CURRENT.with(|plan| plan.map_or(Answer::Unarmed, |plan| plan.evaluate(policy))) }
}

/// Proves, watches, then proves again under watch. Python runs here.
fn arm(py: Python<'_>, prover: &Bound<'_, PyAny>, policy: &Py<PyAny>) -> bool {
    // A plan that stands needs no proof. One a watched change ended, or whose route broke in a
    // way no watcher reports (a replaced `__code__`, a swapped `__class__`), is proved again.
    // SAFETY: the GIL is held, and `stands` reads fields only.
    if unsafe { CURRENT.with(|plan| plan.is_some_and(|plan| plan.stands(policy.as_ptr()))) } {
        return true;
    }
    let prove = || -> Option<RawPlan> {
        let plan = prover
            .call1((policy.clone_ref(py),))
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
            old.retire();
        }
        drop(old);
        // Anything that changed while the first proof ran either shows as a different proof
        // now, or changed after the watchers were set and ended the plan.
        // The second proof runs Python, which may let another thread run a capture: until it
        // confirms, the installed plan answers as no plan.
        let again = prove().map(|raw| identity(&raw));
        if again.as_ref() == Some(&plan.identity) {
            plan.confirmed.store(true, Ordering::Relaxed);
        } else {
            plan.retire();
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

/// The capture policy's answer at one evaluation point, read natively. No Python runs: a state
/// the read cannot prove (no plan standing, a route that changed, a context it cannot read)
/// refuses the capture and counts it `policy_unproven`. The policy is a "may I capture" answer,
/// and its rule is that any doubt answers no.
pub(crate) fn permitted(policy: &Py<PyAny>) -> bool {
    #[cfg(feature = "adapter-test-surface")]
    if let Some(answer) = overridden() {
        return answer;
    }
    match current(policy.as_ptr()) {
        Answer::Allowed => {
            NATIVE_ANSWERS.fetch_add(1, Ordering::Relaxed);
            true
        }
        Answer::Refused => {
            NATIVE_ANSWERS.fetch_add(1, Ordering::Relaxed);
            false
        }
        Answer::Defer | Answer::Unarmed => {
            count_unproven();
            false
        }
    }
}

/// One monitor's handle on the process-wide plan. Proofs run only from `arm`, which `arm_policy`
/// calls at `init()`, on controller ticks and in `drain`; a hook never proves.
#[derive(Default)]
pub(crate) struct NativePolicy {
    prover: OnceLock<Py<PyAny>>,
    /// Controller calls since the last failed proof, and how many proofs have failed in a row:
    /// after `n` failures the next proof waits `2^n` calls (at most 64), so a library the proof
    /// cannot accept is not proved on every call. `arm_policy` and `drain` both call it, so a tick
    /// may count more than once.
    since_failure: AtomicU64,
    failures: AtomicU8,
}

impl NativePolicy {
    /// Arms the plan when none stands for `policy`, or the one standing no longer holds its route.
    /// True when a plan stands afterwards. Python (the proof) runs here.
    pub(crate) fn arm(&self, py: Python<'_>, prover: Py<PyAny>, policy: &Py<PyAny>) -> bool {
        // SAFETY: the GIL is held, and `stands` reads fields only.
        if unsafe { CURRENT.with(|plan| plan.is_some_and(|plan| plan.stands(policy.as_ptr()))) } {
            return true;
        }
        let failures = self.failures.load(Ordering::Relaxed).min(6);
        let waited = self.since_failure.fetch_add(1, Ordering::Relaxed);
        if failures > 0 && waited.saturating_add(1) < 1_u64 << failures {
            return false;
        }
        let prover = self.prover.get_or_init(|| prover);
        let armed = arm(py, prover.bind(py), policy);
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

/// The fork generation `UNPROVEN` counts for: a forked child inherits the parent's counter, and
/// its first unproven check starts it again from zero.
static UNPROVEN_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Counts one unproven check for this process. Only on the refusing path.
fn count_unproven() {
    let generation = crate::fork::generation();
    if UNPROVEN_GENERATION.load(Ordering::Relaxed) != generation {
        UNPROVEN.store(0, Ordering::Relaxed);
        UNPROVEN_GENERATION.store(generation, Ordering::Relaxed);
    }
    UNPROVEN.fetch_add(1, Ordering::Relaxed);
}

/// Native policy checks this process could not prove, each refused; one or more run per
/// capture. Every caller holds the GIL, as every writer does.
pub(crate) fn unproven_checks() -> u64 {
    if UNPROVEN_GENERATION.load(Ordering::Relaxed) == crate::fork::generation() {
        UNPROVEN.load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Counts for health and self-metrics: native answers, `policy_unproven` refusals, plans ended
/// by a watched change, proofs that armed and proofs that failed.
#[pyfunction]
fn policy_counts(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let stats = PyDict::new(py);
    for (name, counter) in [
        ("native_answers", &NATIVE_ANSWERS),
        ("invalidations", &INVALIDATIONS),
        ("arms", &ARMS),
        ("arm_failures", &ARM_FAILURES),
    ] {
        stats.set_item(name, counter.load(Ordering::Relaxed))?;
    }
    stats.set_item("policy_unproven", unproven_checks())?;
    Ok(stats)
}

/// Test surface only: a Python callable whose truth answers in place of the native read, so the
/// lifecycle's own tests can drive the policy's answer. A raise answers no. Never in a published
/// wheel, which has no Python call on this path.
#[cfg(feature = "adapter-test-surface")]
static OVERRIDE: std::sync::Mutex<Option<Py<PyAny>>> = std::sync::Mutex::new(None);

#[cfg(feature = "adapter-test-surface")]
fn overridden() -> Option<bool> {
    Python::attach(|py| {
        // Cloned out first: the callable runs Python, which must not hold this lock.
        let callable = OVERRIDE.lock().ok()?.as_ref().map(|c| c.clone_ref(py))?;
        Some(
            callable
                .call0(py)
                .and_then(|value| value.is_truthy(py))
                .unwrap_or(false),
        )
    })
}

#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
#[pyo3(signature = (answer=None))]
fn _policy_native_override(answer: Option<Py<PyAny>>) {
    // Swapped under the lock, dropped after it: a finalizer the old callable runs can reach a hook.
    let old = OVERRIDE
        .lock()
        .ok()
        .map(|mut slot| std::mem::replace(&mut *slot, answer));
    drop(old);
}

/// Arms the process-wide plan for `policy` outside any monitor. For tests and timing.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_arm(py: Python<'_>, prover: &Bound<'_, PyAny>, policy: Py<PyAny>) -> bool {
    arm(py, prover, &policy)
}

/// The native read alone: `("allowed" | "refused" | "defer" | "unarmed")`.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_evaluate(policy: &Bound<'_, PyAny>) -> &'static str {
    match current(policy.as_ptr()) {
        Answer::Allowed => "allowed",
        Answer::Refused => "refused",
        Answer::Defer => "defer",
        Answer::Unarmed => "unarmed",
    }
}

/// What a capture's check does (`permitted`, counting an unproven answer), and this process's
/// `unproven_checks` after it: `(allowed, unproven_checks)`.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_permitted(policy: Py<PyAny>) -> (bool, u64) {
    (permitted(&policy), unproven_checks())
}

/// A dict watcher callback that does nothing, for `_policy_native_occupy_watchers`.
#[cfg(feature = "adapter-test-surface")]
unsafe extern "C" fn ignore_dict(
    _: c_int,
    _: *mut ffi::PyObject,
    _: *mut ffi::PyObject,
    _: *mut ffi::PyObject,
) -> c_int {
    0
}

/// A type watcher callback that does nothing, for `_policy_native_occupy_watchers`.
#[cfg(feature = "adapter-test-surface")]
unsafe extern "C" fn ignore_type(_: *mut ffi::PyTypeObject) -> c_int {
    0
}

/// Takes every free watcher slot of one kind (`"dict"` or `"type"`), as another tool could, and
/// returns their IDs.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_occupy_watchers(kind: &str) -> Vec<c_int> {
    let mut taken = Vec::new();
    loop {
        // SAFETY: the GIL is held; registers a callback that does nothing.
        let id = unsafe {
            if kind == "dict" {
                PyDict_AddWatcher(ignore_dict)
            } else {
                PyType_AddWatcher(ignore_type)
            }
        };
        if id < 0 {
            // SAFETY: clears the error the failed registration set.
            unsafe { ffi::PyErr_Clear() };
            return taken;
        }
        taken.push(id);
    }
}

/// Gives back watcher slots `_policy_native_occupy_watchers` took.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_release_watchers(kind: &str, ids: Vec<c_int>) {
    for id in ids {
        // SAFETY: the GIL is held; `id` is a slot this surface registered.
        unsafe {
            if kind == "dict" {
                PyDict_ClearWatcher(id);
            } else {
                PyType_ClearWatcher(id);
            }
            ffi::PyErr_Clear();
        }
    }
}

/// Nanoseconds per evaluation, best of seven runs: `(native read, Python call)`.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _policy_native_bench(py: Python<'_>, policy: &Bound<'_, PyAny>, iterations: u32) -> (f64, f64) {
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
    let pointer = policy.as_ptr();
    let native = best(&mut || {
        std::hint::black_box(current(std::hint::black_box(pointer)));
    });
    let python = best(&mut || {
        let allowed = policy
            .call0()
            .and_then(|value| value.is_truthy())
            .unwrap_or(false);
        std::hint::black_box(allowed);
    });
    let _ = py;
    (native, python)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(policy_counts, module)?)?;
    #[cfg(feature = "adapter-test-surface")]
    {
        module.add_function(wrap_pyfunction!(_policy_native_arm, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_override, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_evaluate, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_bench, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_permitted, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_occupy_watchers, module)?)?;
        module.add_function(wrap_pyfunction!(_policy_native_release_watchers, module)?)?;
    }
    Ok(())
}
