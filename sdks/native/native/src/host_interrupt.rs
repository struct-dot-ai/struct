//! The host's own exceptions raised inside Struct's Python calls, given back to the host.
//!
//! Struct catches its own instrumentation failures (an `Exception`)
//! and lets the host's control exceptions through (a `BaseException` that is not an `Exception`:
//! `KeyboardInterrupt`, `SystemExit`, `asyncio.CancelledError`, gevent's `Timeout`, a job runner's
//! time limit). Struct also gives back an `Exception` the host's own Python signal handler raised
//! (Celery's `SoftTimeLimitExceeded`), recognised by the handler's frame in its traceback.
//!
//! Struct's Python calls run inside a CPython monitoring hook (a per-event read, the Python
//! consumer), so letting an exception through means raising it from the hook's callback once the
//! hook's own work is done: CPython then raises it at the observed instruction, in the observed
//! function's own frame, as if it had been raised there. What a failed call raised is kept on its
//! thread (`keep_if_hosts`) while the hook runs, and every monitoring callback returns
//! `hand_back` once its work is done. A proof (at `init()` and `start()`) keeps it for the SDK
//! code that called the proof (`keep_for_caller`), which raises it once setup is done
//! (`take_host_interrupt`).

use std::ffi::{c_int, c_void};

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::wrap_pyfunction;

use crate::cpython::targets::Registered;

// `types.MethodType`, which PyO3 doesn't declare.
extern "C" {
    static mut PyMethod_Type: ffi::PyTypeObject;
}

/// Innermost frames of each traceback compared with the handlers.
const MAX_TRACEBACK_FRAMES: usize = 64;
/// Traceback entries walked to reach the innermost ones.
const MAX_TRACEBACK_WALK: usize = 4096;
/// Exceptions looked at along a failure's `__cause__` and `__context__` links, itself included.
const MAX_CHAIN: usize = 8;
/// Bound methods, `functools.partial`s or callable instances unwrapped around one handler.
const MAX_HANDLER_WRAPPERS: usize = 4;

/// Whose a failed call's exception is, and where it may be given back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// The call's own failure: Struct's, contained and counted by the caller.
    Ours,
    /// A `BaseException` that is not an `Exception`: the host's, on the thread it was raised on.
    AnyThread,
    /// An `Exception` with an installed signal handler's frame: the host's, on the main thread,
    /// the only one that runs signal handlers.
    MainThread,
}

/// Whose `exception` is, and which exception goes back: the first along its `__cause__` and
/// `__context__` links (`MAX_CHAIN`, itself first) that is the host's. A `BaseException` that is
/// not an `Exception` is the host's on any thread; an exception with an installed signal handler's
/// frame in its own traceback, on the main thread. The walk stops at the exception this thread is
/// handling, which the host had before Struct's call began: a failure of ours raised while the
/// host handles its own `KeyboardInterrupt` is ours, and that interrupt is not raised again.
fn owner<'py>(
    py: Python<'py>,
    exception: &Bound<'py, PyAny>,
) -> (Owner, Option<Bound<'py, PyAny>>) {
    // SAFETY: the GIL is held. A new reference, or null; reads the thread state only.
    let raw = unsafe { ffi::PyErr_GetHandledException() };
    // SAFETY: a new reference when not null, owned from here.
    let handled = (!raw.is_null()).then(|| unsafe { Bound::<PyAny>::from_owned_ptr(py, raw) });
    let before =
        |link: &Bound<'py, PyAny>| handled.as_ref().is_some_and(|handled| handled.is(link));
    let mut handlers: Option<Vec<Py<PyAny>>> = None;
    let mut chain = vec![exception.clone()];
    let mut seen = 0usize;
    while let Some(link) = chain.pop() {
        if seen == MAX_CHAIN
            || before(&link)
            || !link.is_instance_of::<pyo3::exceptions::PyBaseException>()
        {
            continue;
        }
        seen = seen.saturating_add(1);
        if !link.is_instance_of::<pyo3::exceptions::PyException>() {
            return (Owner::AnyThread, Some(link));
        }
        let codes = innermost_codes(py, &link);
        if !codes.is_empty() {
            // Read at the first failure that needs them, never remembered: a handler installed or
            // removed since counts as it is now.
            let handlers = handlers.get_or_insert_with(|| read_handlers(py));
            if codes
                .iter()
                .any(|code| handlers.iter().any(|handler| handler.is(code)))
            {
                return (Owner::MainThread, Some(link));
            }
        }
        chain.extend(slot(py, &link, ffi::PyException_GetContext));
        chain.extend(slot(py, &link, ffi::PyException_GetCause));
    }
    (Owner::Ours, None)
}

/// The code object a signal handler runs: a function's, or the function's under a bound method,
/// a `functools.partial` or a callable instance's `__call__` (exact types only for the wrappers).
/// `None` for anything else, such as `signal.default_int_handler`, `SIG_DFL` or `SIG_IGN`, which
/// have no Python frame.
fn handler_code<'py>(
    py: Python<'py>,
    mut handler: Bound<'py, PyAny>,
    partial: Option<&Bound<'py, PyAny>>,
) -> Option<Bound<'py, PyAny>> {
    for _ in 0..MAX_HANDLER_WRAPPERS {
        let kind = handler.get_type();
        // The type objects are static, compared by address only: nothing is read through them.
        let function = kind.as_ptr() == std::ptr::addr_of_mut!(ffi::PyFunction_Type).cast();
        let method = kind.as_ptr() == std::ptr::addr_of_mut!(PyMethod_Type).cast();
        if function {
            // SAFETY: an exact function. Its code is a borrowed reference, never null for a
            // function, taken as a new one here.
            let code = unsafe { ffi::PyFunction_GetCode(handler.as_ptr()) };
            if code.is_null() {
                return None;
            }
            // SAFETY: a live code object, borrowed from the function held above.
            return Some(unsafe { Bound::from_borrowed_ptr(py, code) });
        }
        // SAFETY: `kind` is a live type; reads its flags.
        let heap =
            unsafe { ffi::PyType_HasFeature(kind.as_ptr().cast(), ffi::Py_TPFLAGS_HEAPTYPE) != 0 };
        handler = if method {
            handler.getattr("__func__").ok()?
        } else if partial.is_some_and(|partial| kind.is(partial)) {
            handler.getattr("func").ok()?
        } else if heap
            && kind.get_type().as_ptr() == std::ptr::addr_of_mut!(ffi::PyType_Type).cast()
        {
            // An instance of a Python class installed as the handler: CPython calls its
            // `__call__`, found on the class. Only for a class whose metaclass is `type`, whose
            // lookup is CPython's own; a function found there is returned unbound, in C.
            kind.getattr("__call__").ok()?
        } else {
            return None;
        };
    }
    None
}

/// A module already in the interpreter's own module table, with no import and no Python run
/// (`targets::registered_module`): nothing reads its `__spec__` or waits on an import lock.
/// `Unreadable` when this interpreter's layout isn't verified, as without it no hook runs.
fn loaded<'py>(py: Python<'py>, name: &str) -> Registered<'py> {
    match crate::cpython::verified_layout(py) {
        Ok(layout) => crate::cpython::targets::registered_module(py, layout, name),
        Err(_) => Registered::Unreadable,
    }
}

/// CPython's main thread, the one that runs signal handlers and pending calls, as a pending call
/// recorded it (`record_main`): its OS thread ident, with the fork generation it was recorded in.
/// `requested` is the generation a recording was last queued for, so one is queued per generation.
struct MainThread {
    recorded: Option<(u64, std::ffi::c_ulong)>,
    requested: Option<u64>,
}
static MAIN_THREAD: std::sync::Mutex<MainThread> = std::sync::Mutex::new(MainThread {
    recorded: None,
    requested: None,
});

/// A pending call: CPython runs pending calls only on its main thread, the same thread it runs
/// signal handlers on, so the thread running this one is it. Records its OS thread ident.
extern "C" fn record_main(_: *mut c_void) -> c_int {
    // SAFETY: a plain C call with no arguments; CPython runs this with the GIL held.
    let ident = unsafe { ffi::PyThread_get_thread_ident() };
    let generation = crate::fork::generation();
    MAIN_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .recorded = Some((generation, ident));
    0
}

/// Queues `record_main` once for this fork generation: at module initialization, and again in a
/// forked child, where the thread that forked becomes the main thread. The GIL is held.
fn note_main_thread() {
    let generation = crate::fork::generation();
    {
        let mut main = MAIN_THREAD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if main.requested == Some(generation) {
            return;
        }
        main.requested = Some(generation);
    }
    // SAFETY: the GIL is held; the call takes no argument. A full queue fails it, and the next
    // generation check queues it again.
    if unsafe { ffi::Py_AddPendingCall(Some(record_main), std::ptr::null_mut()) } != 0 {
        MAIN_THREAD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requested = None;
    }
}

/// Whether this is the main thread, where Python runs signal handlers, read with no Python
/// bytecode run (so no signal handler can run inside it). The OS thread, never a greenlet: gevent
/// rewrites `threading`'s record of the main thread to its main greenlet's id, so CPython's own
/// definition is used, the thread `record_main` ran on. Until that has run in this fork
/// generation (the next check after module initialization, or after the first give-back in a
/// forked child, which queues it), a record from an ancestor that names this thread is taken: a
/// child's main thread is the one that forked, which keeps its ident, and servers fork from their
/// main thread. Otherwise `threading`'s record is used; with `threading` not loaded, no other
/// thread was started through it, so this one is taken as the main thread. A registry entry it
/// can't read without running Python (`Registered::Unreadable`) answers no, as a failed read of
/// `threading`'s record does.
fn on_main_thread(py: Python<'_>) -> bool {
    // SAFETY: a plain C call with no arguments.
    let here = unsafe { ffi::PyThread_get_thread_ident() };
    let generation = crate::fork::generation();
    let recorded = MAIN_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .recorded;
    match recorded {
        Some((at, main)) if at == generation => return main == here,
        Some((_, main)) => {
            note_main_thread();
            if main == here {
                return true;
            }
        }
        None => note_main_thread(),
    }
    let threading = match loaded(py, "threading") {
        Registered::Module(threading) => threading,
        Registered::Absent => return true,
        Registered::Unreadable => return false,
    };
    threading
        .getattr("_main_thread")
        .and_then(|main| main.getattr("_ident"))
        .and_then(|main| main.extract::<std::ffi::c_ulong>())
        .is_ok_and(|main| main == here)
}

/// The code objects of the installed Python signal handlers, read through `_signal`, a builtin
/// module: with it not loaded, no Python handler can have been installed. With an entry the
/// registry scan can't read, none are found.
fn read_handlers(py: Python<'_>) -> Vec<Py<PyAny>> {
    let module = |name: &str| match loaded(py, name) {
        Registered::Module(module) => Some(module),
        Registered::Absent | Registered::Unreadable => None,
    };
    let Some(signal) = module("_signal") else {
        return Vec::new();
    };
    let partial = module("_functools").and_then(|module| module.getattr("partial").ok());
    let Ok(numbers) = signal
        .call_method0("valid_signals")
        .and_then(|set| set.try_iter())
    else {
        return Vec::new();
    };
    numbers
        .flatten()
        .filter_map(|number| signal.call_method1("getsignal", (number,)).ok())
        .filter_map(|handler| handler_code(py, handler, partial.as_ref()))
        .map(Bound::unbind)
        .collect()
}

/// An exception's `__traceback__`, `__cause__` or `__context__`, read from its own slots: a new
/// reference, or `None`. No Python runs.
fn slot<'py>(
    py: Python<'py>,
    exception: &Bound<'py, PyAny>,
    read: unsafe extern "C" fn(*mut ffi::PyObject) -> *mut ffi::PyObject,
) -> Option<Bound<'py, PyAny>> {
    // SAFETY: the GIL is held and `exception` is an exception. A new reference, or null.
    let raw = unsafe { read(exception.as_ptr()) };
    // SAFETY: a new reference when not null, owned from here.
    (!raw.is_null()).then(|| unsafe { Bound::from_owned_ptr(py, raw) })
}

/// The code objects of the innermost `MAX_TRACEBACK_FRAMES` frames of `exception`'s own
/// traceback (of at most `MAX_TRACEBACK_WALK` entries): a handler's frame is innermost. Read from
/// the traceback and frame structs, as `cpython/exception.rs` reads them, never by attribute:
/// `tb_frame` is an audited member and the `f_code` getter calls `PySys_Audit`, so a lookup would
/// run the host's audit hooks.
fn innermost_codes<'py>(py: Python<'py>, exception: &Bound<'py, PyAny>) -> Vec<Bound<'py, PyAny>> {
    let mut codes = std::collections::VecDeque::with_capacity(MAX_TRACEBACK_FRAMES);
    // Held for the whole walk: it owns every later entry and their frames, and no Python runs
    // until the walk ends, so none can change or go.
    let Some(head) = slot(py, exception, ffi::PyException_GetTraceback) else {
        return Vec::new();
    };
    let traceback_type = std::ptr::addr_of_mut!(ffi::PyTraceBack_Type);
    let frame_type = std::ptr::addr_of_mut!(ffi::PyFrame_Type);
    let mut node = head.as_ptr();
    let mut walked = 0usize;
    while !node.is_null() {
        // SAFETY: `node` is a live object the chain owns. Its type is compared by address before
        // any field of it is read.
        if unsafe { ffi::Py_TYPE(node) } != traceback_type || walked == MAX_TRACEBACK_WALK {
            break;
        }
        walked = walked.saturating_add(1);
        let entry = node.cast::<ffi::PyTracebackObject>();
        // SAFETY: an exact traceback, whose struct is in the public header. It owns its frame.
        let frame = unsafe { (*entry).tb_frame };
        // SAFETY: a frame pointer the traceback owns, compared by its type's address.
        if !frame.is_null() && unsafe { ffi::Py_TYPE(frame.cast()) } == frame_type {
            // SAFETY: an exact frame. A new reference to its code; nothing is looked up or run.
            let code = unsafe { ffi::PyFrame_GetCode(frame) };
            if !code.is_null() {
                if codes.len() == MAX_TRACEBACK_FRAMES {
                    // The frame still owns the code, so this release frees nothing.
                    codes.pop_front();
                }
                // SAFETY: a new reference, owned from here.
                codes.push_back(unsafe { Bound::from_owned_ptr(py, code.cast()) });
            }
        }
        // SAFETY: an exact traceback; `tb_next` is null or the next entry, which it owns.
        node = unsafe { (*entry).tb_next }.cast();
    }
    drop(head);
    codes.into()
}

/// For a failed Python call made inside a hook (a per-event read, the Python consumer): true when
/// what it raised is the host's (`owner`), now kept on this thread until the hook's work is done
/// (`hand_back`); false when it is the call's own failure, for the caller to contain and count.
/// Inside a hook more of Struct's own Python may still run (a span's terminal, another consumer),
/// so the host's exception waits; the hook callback then raises it, so CPython raises it in the
/// observed function's own frame.
pub(crate) fn keep_if_hosts(py: Python<'_>, error: &PyErr) -> bool {
    let (owner, hosts) = owner(py, error.value(py).as_any());
    let Some(hosts) = hosts else {
        return false;
    };
    keep(&DEFERRED, hosts.unbind(), owner);
    true
}

/// For a proof (at `init()` and `start()`, on the thread that called them; or a controller tick):
/// what `keep_if_hosts` decides, kept for the SDK code that called the proof, which raises it once
/// its setup is done (`take_host_interrupt`). One a controller tick's proof keeps is let go after
/// the tick (the SDK's `_drop_host_interrupt`): that thread is Struct's own.
pub(crate) fn keep_for_caller(py: Python<'_>, error: &PyErr) -> bool {
    let (owner, hosts) = owner(py, error.value(py).as_any());
    let Some(hosts) = hosts else {
        return false;
    };
    keep(&FOR_CALLER, hosts.unbind(), owner);
    true
}

/// What a hook callback returns once its work is done: the exception `keep_if_hosts` kept on
/// this thread, raised from the callback so CPython raises it at the observed instruction, in the
/// host's own frame (an asyncio task then fails with it, as with the original raise). Nothing
/// while a guard is still open: a hook that fires inside Struct's own work leaves it for the hook
/// that is running. One kept in another fork generation, or a handler's kept off the main thread,
/// is dropped.
pub(crate) fn hand_back(py: Python<'_>, in_flight: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
    if crate::suppression::active() {
        return Ok(());
    }
    let Some(exception) = take(py, &DEFERRED) else {
        return Ok(());
    };
    // At an unwind (or a throw) it replaces the exception in flight, as CPython does when an
    // exception is raised while another unwinds: that one stays its context, so the host's error
    // keeps it. Anywhere else CPython's own raise already set the exception a caller is handling
    // as its context.
    if let Some(in_flight) = in_flight {
        if chainable(py, &exception, in_flight) {
            // SAFETY: both are exceptions (`chainable`); `SetContext` steals the new reference
            // given it, and only stores it: the old context is none, so no Python runs.
            unsafe {
                ffi::PyException_SetContext(exception.as_ptr(), in_flight.clone().into_ptr())
            };
        }
    }
    Err(PyErr::from_value(exception))
}

/// What a proof kept for the SDK code that called it (`keep_for_caller`), or `None`: `struct.init()`
/// and `start()` raise it once their setup is done, so the host gets its own interrupt and the
/// SDK stays set up.
#[pyfunction]
fn take_host_interrupt(py: Python<'_>) -> Option<Py<PyAny>> {
    take(py, &FOR_CALLER).map(Bound::unbind)
}

/// Raises what `keep_if_hosts` kept on this thread, once no capture guard is open: for the SDK's
/// own calls from Python that are no hook (`_sdk_work`: a stop, an expiry, a shutdown), so the
/// host's exception goes to their caller and is never left for a later hook to raise in an
/// unrelated frame. Nothing while a guard is still open (a nested call, or one inside a hook).
#[pyfunction]
fn hand_back_kept(py: Python<'_>) -> PyResult<()> {
    hand_back(py, None)
}

/// Lets go of what `keep_if_hosts` kept on this thread: on a thread of Struct's own (the
/// shutdown executor, the controller), where no exception is the host's, and after a call that
/// already raised.
#[pyfunction]
fn drop_kept() {
    let kept = DEFERRED.with(|slot| slot.borrow_mut().take());
    // Released after the slot: the last reference going can run Python.
    drop(kept);
}

/// Whether `exception` is the host's (`owner`): a `BaseException` that is not an `Exception`, or
/// one an installed signal handler raised. The SDK's Python consumer asks before containing a
/// failure, so the host's goes on to the hook that hands it back.
#[pyfunction]
fn is_host_exception(py: Python<'_>, exception: &Bound<'_, PyAny>) -> bool {
    exception.is_instance_of::<pyo3::exceptions::PyBaseException>()
        && owner(py, exception).0 != Owner::Ours
}

/// Takes what `slot` kept, if it is still the host's to have here: kept in this fork generation,
/// and a handler's only on the main thread.
fn take<'py>(
    py: Python<'py>,
    slot: &'static std::thread::LocalKey<Kept>,
) -> Option<Bound<'py, PyAny>> {
    let (generation, exception, owner) = slot.with(|slot| slot.borrow_mut().take())?;
    if generation != crate::fork::generation()
        || (owner == Owner::MainThread && !on_main_thread(py))
    {
        return None;
    }
    Some(exception.into_bound(py))
}

/// The context CPython stores on `exception`, an exception: a new reference, or `None`.
fn context_of<'py>(py: Python<'py>, exception: &Bound<'py, PyAny>) -> Option<Bound<'py, PyAny>> {
    slot(py, exception, ffi::PyException_GetContext)
}

/// Whether `context` can become `exception`'s context: both exceptions, `exception` has none yet,
/// and no cycle (`context`'s own contexts, a bounded walk, never reach `exception`).
fn chainable(py: Python<'_>, exception: &Bound<'_, PyAny>, context: &Bound<'_, PyAny>) -> bool {
    let is_exception =
        |value: &Bound<'_, PyAny>| value.is_instance_of::<pyo3::exceptions::PyBaseException>();
    if exception.is(context) || !is_exception(exception) || !is_exception(context) {
        return false;
    }
    if context_of(py, exception).is_some() {
        return false;
    }
    let mut link = context.clone();
    for _ in 0..MAX_TRACEBACK_FRAMES {
        let Some(next) = context_of(py, &link) else {
            return true;
        };
        if next.is(exception) {
            return false;
        }
        link = next;
    }
    false
}

/// How much an exception kept for the host outranks another: a `SystemExit` (a shutdown) over a
/// `KeyboardInterrupt`, either over another `BaseException` that is not an `Exception`, any of
/// them over a signal handler's `Exception`.
fn rank(exception: &Py<PyAny>) -> u8 {
    // SAFETY: the GIL is held by every caller (`keep`).
    let py = unsafe { Python::assume_attached() };
    let exception = exception.bind(py);
    if exception.is_instance_of::<pyo3::exceptions::PySystemExit>() {
        3
    } else if exception.is_instance_of::<pyo3::exceptions::PyKeyboardInterrupt>() {
        2
    } else {
        u8::from(!exception.is_instance_of::<pyo3::exceptions::PyException>())
    }
}

/// One exception kept for the host, with the fork generation it was kept in and whose it is.
type Kept = std::cell::RefCell<Option<(u64, Py<PyAny>, Owner)>>;

/// Keeps `exception` in `slot` on this thread: the higher-ranked of it and one already kept, the
/// first of two of the same rank; one kept in another fork generation is replaced.
fn keep(slot: &'static std::thread::LocalKey<Kept>, exception: Py<PyAny>, owner: Owner) {
    let generation = crate::fork::generation();
    let replaced = slot.with(|slot| {
        let mut slot = slot.borrow_mut();
        let keeps_old = slot
            .as_ref()
            .is_some_and(|(at, old, _)| *at == generation && rank(old) >= rank(&exception));
        if keeps_old {
            Some(exception)
        } else {
            slot.replace((generation, exception, owner))
                .map(|(_, old, _)| old)
        }
    });
    // Released after the slot: the last reference going can run Python.
    drop(replaced);
}

thread_local! {
    /// What `keep_if_hosts` keeps while the hook's work on this thread is still running, until
    /// `hand_back` raises it.
    static DEFERRED: Kept = const { std::cell::RefCell::new(None) };
    /// What `keep_for_caller` keeps for the SDK code that called a proof on this thread.
    static FOR_CALLER: Kept = const { std::cell::RefCell::new(None) };
}

/// For tests: with `forget`, drops the main thread's recorded ident and queues no new recording
/// in this fork generation, so `on_main_thread` answers from `threading`'s record (or its
/// absence) alone; without, lets the next check queue a recording again.
#[cfg(feature = "adapter-test-surface")]
#[pyfunction]
fn _host_interrupt_forget_main_thread(forget: bool) {
    let mut main = MAIN_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if forget {
        main.recorded = None;
        main.requested = Some(crate::fork::generation());
    } else {
        main.requested = None;
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    note_main_thread();
    module.add_function(wrap_pyfunction!(take_host_interrupt, module)?)?;
    module.add_function(wrap_pyfunction!(hand_back_kept, module)?)?;
    module.add_function(wrap_pyfunction!(drop_kept, module)?)?;
    module.add_function(wrap_pyfunction!(is_host_exception, module)?)?;
    #[cfg(feature = "adapter-test-surface")]
    module.add_function(wrap_pyfunction!(
        _host_interrupt_forget_main_thread,
        module
    )?)?;
    Ok(())
}
