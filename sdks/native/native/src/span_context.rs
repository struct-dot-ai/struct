//! The open Observation span, carried the way OpenTelemetry carries its current span: in a
//! context variable (`contextvars`), so it is visible exactly where an OpenTelemetry current span
//! would be. A new asyncio task gets a copy at creation, a new thread starts empty, and
//! `asyncio.to_thread` and `copy_context().run` carry it.
//!
//! One process-wide private variable, `struct_observation_span`, made when the module registers
//! and never exported. Its value is a [`SpanHandle`]: a small native object holding only integers
//! (the span table slot and its generation, the table's unique identity, and the span's trace and
//! span IDs). Python cannot make or subclass one, so a value of that exact type is always ours.
//!
//! Every call here is one of CPython's public context-variable functions on a variable we made
//! or on OpenTelemetry's own variable proved by `context_native` (see
//! `engineering/architecture/native-cpython-adapter.md`). Context keys compare by
//! identity. A reset can run customer finalizers (the value it replaces may be the last
//! reference), and a failed reset can run signal handlers while its error is formatted. A `set`
//! allocates (CPython 3.12 runs garbage collection only from the interpreter loop's periodic
//! check). Dropping a token can free a Context that only it kept alive, so the caller drops a used
//! token right after its reset, never inside a write phase or under a lock.

use std::sync::atomic::{AtomicPtr, Ordering};

use pyo3::ffi;
use pyo3::prelude::*;

/// The private variable, made once at registration and held for the life of the process.
static VARIABLE: AtomicPtr<ffi::PyObject> = AtomicPtr::new(std::ptr::null_mut());

/// The open Observation span, as a context variable's value. Only integers: it keeps nothing
/// alive and the garbage collector never tracks it.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub(crate) struct SpanHandle {
    pub(crate) slot: u32,
    pub(crate) generation: u32,
    /// The unique identity of the span table, allocated separately from the fork generation. A
    /// handle resolves only through the table it names.
    pub(crate) table: u64,
    pub(crate) trace_id: u128,
    pub(crate) span_id: u64,
}

/// What a lookup copies out of a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HandleIds {
    pub(crate) slot: u32,
    pub(crate) generation: u32,
    pub(crate) table: u64,
    pub(crate) trace_id: u128,
    pub(crate) span_id: u64,
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<SpanHandle>()?;
    if VARIABLE.load(Ordering::Acquire).is_null() {
        // SAFETY: the GIL is held; the name is a static C string. Returns a new reference or
        // null with an error set.
        let variable = unsafe {
            ffi::PyContextVar_New(c"struct_observation_span".as_ptr(), std::ptr::null_mut())
        };
        if variable.is_null() {
            return Err(PyErr::fetch(module.py()));
        }
        // The one reference is kept for the life of the process.
        VARIABLE.store(variable, Ordering::Release);
    }
    Ok(())
}

fn variable() -> Option<*mut ffi::PyObject> {
    let variable = VARIABLE.load(Ordering::Acquire);
    (!variable.is_null()).then_some(variable)
}

/// A new reference to what `variable` holds on this thread, or `None` for no value (or an error,
/// cleared). Runs no Python code.
fn get(variable: *mut ffi::PyObject) -> Option<*mut ffi::PyObject> {
    let mut value = std::ptr::null_mut();
    // SAFETY: an exact `ContextVar` we made or proved. Walks the thread's current context map,
    // keyed by the variable, compared by identity, and returns a new reference or null.
    let status = unsafe { ffi::PyContextVar_Get(variable, std::ptr::null_mut(), &raw mut value) };
    if status < 0 || value.is_null() {
        // SAFETY: clears the error a failed call set (none for a missing value).
        unsafe { ffi::PyErr_Clear() };
        return None;
    }
    Some(value)
}

/// The open Observation span's handle on this thread, copied out as integers. One public call
/// and an exact type check; no Python code runs.
pub(crate) fn current(py: Python<'_>) -> Option<HandleIds> {
    let value = get(variable()?)?;
    // SAFETY: `get` returned a new reference, which this owns.
    let value = unsafe { Bound::from_owned_ptr(py, value) };
    let handle = value.cast_exact::<SpanHandle>().ok()?.get();
    Some(HandleIds {
        slot: handle.slot,
        generation: handle.generation,
        table: handle.table,
        trace_id: handle.trace_id,
        span_id: handle.span_id,
    })
}

/// What the private variable holds on this thread, as it is: saved at a generator's item yield
/// and set again at its resume.
pub(crate) fn current_value(py: Python<'_>) -> Option<Py<PyAny>> {
    variable_value(py, variable()?)
}

/// What `variable` holds on this thread (OpenTelemetry's, for the same save and restore).
pub(crate) fn variable_value(py: Python<'_>, variable: *mut ffi::PyObject) -> Option<Py<PyAny>> {
    let value = get(variable)?;
    // SAFETY: a new reference from `get`, now owned.
    Some(unsafe { Bound::from_owned_ptr(py, value) }.unbind())
}

/// Makes `handle` the open Observation span in the current context. Returns the reset token, or
/// `None` (the error cleared) if CPython could not set it.
pub(crate) fn set(py: Python<'_>, value: &Bound<'_, PyAny>) -> Option<Py<PyAny>> {
    set_variable(py, variable()?, value)
}

/// Sets `variable` to `value` in the current context and returns the reset token.
pub(crate) fn set_variable(
    py: Python<'_>,
    variable: *mut ffi::PyObject,
    value: &Bound<'_, PyAny>,
) -> Option<Py<PyAny>> {
    // SAFETY: an exact `ContextVar` and a live value. Copies the context's map with the value
    // added (an allocation) and returns a new token reference, or null with an error set.
    let token = unsafe { ffi::PyContextVar_Set(variable, value.as_ptr()) };
    if token.is_null() {
        // SAFETY: clears the error the failed call set.
        unsafe { ffi::PyErr_Clear() };
        return None;
    }
    // SAFETY: a new reference, now owned.
    Some(unsafe { Bound::from_owned_ptr(py, token) }.unbind())
}

/// Resets the private variable with `token`. False when CPython refuses (a token from another
/// Context, `ValueError`; one used twice, `RuntimeError`): the caller counts it and drops the
/// token right after.
pub(crate) fn reset(py: Python<'_>, token: &Py<PyAny>) -> bool {
    variable().is_some_and(|variable| reset_variable(py, variable, token))
}

/// [`reset`] for any variable. A refusal's error message formats the token with `%R`, and
/// CPython 3.12 checks for signals while it does: a `KeyboardInterrupt` or a signal handler's
/// exception raised there is the host's, so it is kept for the hook to raise in the host's frame
/// (`host_interrupt::keep_if_hosts`); only the refusal itself is cleared.
pub(crate) fn reset_variable(
    py: Python<'_>,
    variable: *mut ffi::PyObject,
    token: &Py<PyAny>,
) -> bool {
    // SAFETY: an exact `ContextVar` and a token it returned. Restores the variable's previous value
    // (other variables keep theirs), or fails with an error set.
    if unsafe { ffi::PyContextVar_Reset(variable, token.as_ptr()) } < 0 {
        if let Some(error) = PyErr::take(py) {
            let _kept = crate::host_interrupt::keep_if_hosts(py, &error);
        }
        return false;
    }
    true
}

/// The calling OS thread's identity, as `threading.get_ident()` gives it: where a span's context
/// was set, so a forked child can tell the forking thread's spans from those of threads it no
/// longer has.
pub(crate) fn thread_ident() -> std::ffi::c_ulong {
    // SAFETY: a plain C call with no arguments; it runs no Python and cannot fail.
    unsafe { ffi::PyThread_get_thread_ident() }
}

/// A new handle object for a span. Allocates; call it in the read phase.
pub(crate) fn handle(py: Python<'_>, ids: HandleIds) -> PyResult<Bound<'_, SpanHandle>> {
    Bound::new(
        py,
        SpanHandle {
            slot: ids.slot,
            generation: ids.generation,
            table: ids.table,
            trace_id: ids.trace_id,
            span_id: ids.span_id,
        },
    )
}
