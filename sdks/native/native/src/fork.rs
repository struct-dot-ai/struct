//! Fork guard, the CPython half. The fork generation, its `pthread_atfork` handlers and the
//! delivery socket registry live in `struct-delivery-core` (`struct_delivery_core::fork`), which
//! this module re-exports; module initialization registers those handlers with [`register`],
//! which also resets this process's refusal counts in every child.
//!
//! A second marker tells the two kinds of child apart. CPython repairs its own interpreter lock,
//! thread states and runtime locks in a child only from `PyOS_AfterFork_Child`, which also runs
//! the `os.register_at_fork` after-in-child hooks. The module registers one such hook whose only
//! work is one atomic store, "repaired generation = fork generation". A child is **repaired**
//! exactly when the two are equal. An unrepaired child (forked by C code that skips CPython's
//! repair, as uWSGI's default pre-fork does) refuses every capture and counts `fork_unrepaired`
//! instead of `fork_unarmed`; it calls nothing in CPython's scheduling or threading.

use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

#[cfg(feature = "adapter-test-surface")]
pub(crate) use struct_delivery_core::fork::set_guarded;
pub(crate) use struct_delivery_core::fork::{generation, guarded};
/// The process's fork generation, kept in the shared crate so its owners (the event ring, the
/// budgets) can compare against it without this module.
use struct_observation_core::generation::GENERATION;
/// The fork generation CPython last repaired: stored by the after-in-child hook, which CPython runs
/// only from `PyOS_AfterFork_Child`. Equal to `GENERATION` in a process CPython repaired (or that
/// has not forked since it loaded this module).
static REPAIRED: AtomicU64 = AtomicU64::new(1);
/// This process's refusal counts. The child handler zeroes them, so a child reports only its own.
static COUNTS: Counts = Counts::new();

/// The re-arm state of one fork generation, packed as `generation << 2 | state` so one atomic
/// load reads both; 0 is "no re-arm started". A state names a generation, so a grandchild never
/// reads its parent's as its own.
static REARM: AtomicU64 = AtomicU64::new(0);
const REARMING: u64 = 1;
const REARM_FAILED: u64 = 2;
const REARMED: u64 = 3;
/// Set while the SDK's Observation runtime is live in this process: from its start until its
/// shutdown begins. A child inherits it, which is how the after-in-child hook knows the parent
/// was initialised and had not started shutting down. The SDK's own fork hooks clear its Python
/// state before this module's hook runs, so the flag is its own atomic.
static LIVE: AtomicBool = AtomicBool::new(false);
/// What the re-arm hook starts a bootstrap thread with: `_thread.start_new_thread`, and the
/// callable it runs with the generation. Strong references, never released: the hook reads them
/// in a child, where nothing may free an object a parent thread might have been using.
static START: AtomicPtr<pyo3::ffi::PyObject> = AtomicPtr::new(std::ptr::null_mut());
static BOOTSTRAP: AtomicPtr<pyo3::ffi::PyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Set once the re-arm hook is registered with `os.register_at_fork`. Hooks survive fork, so a
/// child never registers it again.
static REARM_HOOK: AtomicBool = AtomicBool::new(false);

struct Counts {
    /// Captures refused because their owner belongs to an ancestor process, in a repaired child
    /// that started no re-arm for this generation, or that finished one (an inherited hook still
    /// installed while context cleanup finishes).
    unarmed: AtomicU64,
    /// Captures refused in a child CPython did not repair. It never delivers, so this is never
    /// reported; the uWSGI startup check is how that case is seen.
    unrepaired: AtomicU64,
    /// Captures refused while this generation's re-arm is still running.
    rearming: AtomicU64,
    /// Captures refused because this generation's re-arm failed: its thread could not start, or
    /// it rebuilt no live runtime of the child's own.
    rearm_failed: AtomicU64,
}

impl Counts {
    const fn new() -> Self {
        Self {
            unarmed: AtomicU64::new(0),
            unrepaired: AtomicU64::new(0),
            rearming: AtomicU64::new(0),
            rearm_failed: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        for count in [
            &self.unarmed,
            &self.unrepaired,
            &self.rearming,
            &self.rearm_failed,
        ] {
            count.store(0, Ordering::Relaxed);
        }
    }
}

/// Registers the fork handlers once per process (`struct_delivery_core::fork::register`), with
/// this module's refusal counts reset in every child. Handlers survive fork, so a child never
/// registers again. Called from module initialization, under the GIL.
pub(crate) fn register() {
    struct_delivery_core::fork::register(reset_counts);
}

/// Run by the child handler: atomic stores only, so async-signal-safe.
fn reset_counts() {
    COUNTS.reset();
}

/// The after-in-child hook, a raw C function (`METH_NOARGS`) rather than a PyO3 function: PyO3's
/// call wrapper can take its reference-pool mutex, which a parent thread may have held at fork.
/// Its whole work is one atomic store. CPython calls it only from `PyOS_AfterFork_Child`, so it
/// marks this child repaired and does nothing else.
unsafe extern "C" fn forked_and_repaired(
    _module: *mut pyo3::ffi::PyObject,
    _args: *mut pyo3::ffi::PyObject,
) -> *mut pyo3::ffi::PyObject {
    repair(&REPAIRED, &GENERATION);
    // SAFETY: CPython calls the hook attached to the interpreter; `None` is a valid object.
    unsafe { pyo3::ffi::Py_NewRef(pyo3::ffi::Py_None()) }
}

/// Registers the after-in-child hook with `os.register_at_fork`, once per module import.
/// `threading` is imported first: CPython runs after-in-child hooks in registration order, so its
/// own repair always runs before this one. Hooks registered before this module was first imported
/// (the SDK's own, an application's) run before it, so a capture inside one of those still reads
/// the child as unrepaired. A legacy sub-interpreter's fork runs only its own hooks, so such a
/// child also reads as unrepaired.
pub(crate) fn register_repair_hook(py: pyo3::Python<'_>) -> pyo3::PyResult<()> {
    use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods};
    py.import("threading")?;
    let hook = raw_hook(py, c"_forked_and_repaired", forked_and_repaired)?;
    let keywords = PyDict::new(py);
    keywords.set_item("after_in_child", hook)?;
    py.import("os")?
        .call_method("register_at_fork", (), Some(&keywords))?;
    Ok(())
}

fn repair(repaired: &AtomicU64, generation: &AtomicU64) {
    repaired.store(generation.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Whether CPython repaired this process after its last fork.
fn is_repaired(repaired: &AtomicU64, generation: &AtomicU64) -> bool {
    repaired.load(Ordering::Relaxed) == generation.load(Ordering::Relaxed)
}

/// Test surface only: whether CPython repaired this process after its last fork (always, in one
/// that has not forked since it loaded this module).
#[cfg(feature = "adapter-test-surface")]
pub(crate) fn repaired() -> bool {
    is_repaired(&REPAIRED, &GENERATION)
}

/// Counts one capture refused because its owner was armed in an ancestor process: as
/// `fork_unrepaired` if CPython did not repair this child; else by this generation's re-arm, as
/// `fork_rearming` while it runs, `fork_rearm_failed` if its thread could not start, and
/// `fork_unarmed` when none was started (the SDK was not live at fork) or it finished.
pub(crate) fn refuse_unarmed() {
    refuse(&REPAIRED, &GENERATION, &REARM, &COUNTS);
}

fn refuse(repaired: &AtomicU64, generation: &AtomicU64, rearm: &AtomicU64, counts: &Counts) {
    let count = if !is_repaired(repaired, generation) {
        &counts.unrepaired
    } else {
        match state(rearm, generation) {
            Some(REARMING) => &counts.rearming,
            Some(REARM_FAILED) => &counts.rearm_failed,
            _ => &counts.unarmed,
        }
    };
    count.fetch_add(1, Ordering::Relaxed);
}

/// This generation's re-arm state, or `None` if no re-arm started in it.
fn state(rearm: &AtomicU64, generation: &AtomicU64) -> Option<u64> {
    let packed = rearm.load(Ordering::Acquire);
    (packed != 0 && packed >> 2 == generation.load(Ordering::Relaxed)).then_some(packed & 3)
}

fn pack(generation: u64, state: u64) -> u64 {
    (generation << 2) | state
}

/// This process's refusal counts, by name.
pub(crate) fn counts() -> [(&'static str, u64); 4] {
    [
        ("fork_unarmed", COUNTS.unarmed.load(Ordering::Relaxed)),
        ("fork_unrepaired", COUNTS.unrepaired.load(Ordering::Relaxed)),
        ("fork_rearming", COUNTS.rearming.load(Ordering::Relaxed)),
        (
            "fork_rearm_failed",
            COUNTS.rearm_failed.load(Ordering::Relaxed),
        ),
    ]
}

/// Marks the SDK's Observation runtime live (started) or not (shutdown begun) in this process.
pub(crate) fn set_live(live: bool) {
    LIVE.store(live, Ordering::Release);
}

/// This generation's re-arm state, by name: `"rearming"`, `"failed"`, `"armed"`, or `None` when
/// no re-arm started in this generation.
pub(crate) fn rearm_state() -> Option<&'static str> {
    match state(&REARM, &GENERATION) {
        Some(REARMING) => Some("rearming"),
        Some(REARM_FAILED) => Some("failed"),
        Some(REARMED) => Some("armed"),
        _ => None,
    }
}

/// Marks the re-arm started for `generation` finished, if this process is still in it and its
/// re-arm is running. False if another fork happened since (that child has its own re-arm, and
/// this one's result is moot there) or none is running.
pub(crate) fn finish_rearm(generation: u64) -> bool {
    finish(&REARM, &GENERATION, generation)
}

fn finish(rearm: &AtomicU64, current: &AtomicU64, generation: u64) -> bool {
    current.load(Ordering::Relaxed) == generation
        && rearm
            .compare_exchange(
                pack(generation, REARMING),
                pack(generation, REARMED),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
}

/// Registers the re-arm hook with `os.register_at_fork(after_in_child=...)`, once per process,
/// and keeps `bootstrap` as what it starts in a child. Registered when the SDK's Observation
/// runtime finishes configuring, after the hooks of every object the SDK made before it (its
/// providers, readers and export branch), so each of those has repaired itself before the
/// bootstrap thread can run. `start` replaces `_thread.start_new_thread` in tests.
pub(crate) fn register_rearm(
    py: pyo3::Python<'_>,
    bootstrap: &pyo3::Bound<'_, pyo3::PyAny>,
    start: Option<&pyo3::Bound<'_, pyo3::PyAny>>,
) -> pyo3::PyResult<()> {
    use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods};
    // `threading`'s own after-in-child repair, registered when it was first imported, then runs
    // before this hook, so the bootstrap thread never sees its pre-fork locks.
    py.import("threading")?;
    let start = match start {
        Some(start) => start.clone(),
        None => py.import("_thread")?.getattr("start_new_thread")?,
    };
    // Replaced references are leaked, never released: see `START`.
    START.store(start.into_ptr(), Ordering::Release);
    BOOTSTRAP.store(bootstrap.clone().into_ptr(), Ordering::Release);
    if REARM_HOOK
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    let registered = (|| {
        let hook = raw_hook(py, c"_forked_rearm", forked_rearm)?;
        let keywords = PyDict::new(py);
        keywords.set_item("after_in_child", hook)?;
        py.import("os")?
            .call_method("register_at_fork", (), Some(&keywords))?;
        Ok(())
    })();
    if registered.is_err() {
        REARM_HOOK.store(false, Ordering::Release);
    }
    registered
}

/// The re-arm hook, a raw C function like `forked_and_repaired`. In a repaired child of a
/// process whose runtime was live, it records the re-arm as running and starts one bootstrap
/// thread with `_thread.start_new_thread`, which takes none of `threading`'s module locks, and
/// does nothing else. A thread that cannot start leaves no Python error: the hook clears it
/// (CPython would otherwise print it through `PyErr_WriteUnraisable`) and records the re-arm as
/// failed.
unsafe extern "C" fn forked_rearm(
    _module: *mut pyo3::ffi::PyObject,
    _args: *mut pyo3::ffi::PyObject,
) -> *mut pyo3::ffi::PyObject {
    // SAFETY: CPython calls this hook attached to the interpreter, from its after-fork repair.
    unsafe {
        begin_rearm();
        pyo3::ffi::Py_NewRef(pyo3::ffi::Py_None())
    }
}

/// # Safety
/// Attached to the interpreter.
unsafe fn begin_rearm() {
    let generation = generation();
    let (start, bootstrap) = (
        START.load(Ordering::Acquire),
        BOOTSTRAP.load(Ordering::Acquire),
    );
    if !LIVE.load(Ordering::Acquire)
        || !is_repaired(&REPAIRED, &GENERATION)
        || start.is_null()
        || bootstrap.is_null()
    {
        return;
    }
    REARM.store(pack(generation, REARMING), Ordering::Release);
    // SAFETY: attached; both are live objects this module holds a reference to.
    if !unsafe { start_bootstrap(start, bootstrap, generation) } {
        // Only while still running: a start that raised after its thread began may already have
        // let that thread finish.
        fail(&REARM, generation);
    }
}

/// Marks the re-arm started for `generation` failed, if it is still running: the child's runtime
/// could not be built. Its captures then count `fork_rearm_failed`, and `init()` there declines.
pub(crate) fn fail_rearm(generation: u64) -> bool {
    fail(&REARM, generation)
}

fn fail(rearm: &AtomicU64, generation: u64) -> bool {
    rearm
        .compare_exchange(
            pack(generation, REARMING),
            pack(generation, REARM_FAILED),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Calls `start(bootstrap, (generation,))`. Any Python error is cleared, never left set.
///
/// # Safety
/// Attached to the interpreter; `start` and `bootstrap` are live objects.
unsafe fn start_bootstrap(
    start: *mut pyo3::ffi::PyObject,
    bootstrap: *mut pyo3::ffi::PyObject,
    generation: u64,
) -> bool {
    use pyo3::ffi;
    // SAFETY: attached; each call returns a new reference or null with an exception set, and
    // every reference made here is released here.
    unsafe {
        let number = ffi::PyLong_FromUnsignedLongLong(generation);
        let inner = if number.is_null() {
            std::ptr::null_mut()
        } else {
            let inner = ffi::PyTuple_Pack(1, number);
            ffi::Py_DecRef(number);
            inner
        };
        let outer = if inner.is_null() {
            std::ptr::null_mut()
        } else {
            let outer = ffi::PyTuple_Pack(2, bootstrap, inner);
            ffi::Py_DecRef(inner);
            outer
        };
        let result = if outer.is_null() {
            std::ptr::null_mut()
        } else {
            let result = ffi::PyObject_Call(start, outer, std::ptr::null_mut());
            ffi::Py_DecRef(outer);
            result
        };
        if result.is_null() {
            ffi::PyErr_Clear();
            return false;
        }
        ffi::Py_DecRef(result);
        true
    }
}

/// Makes a raw `METH_NOARGS` function for `os.register_at_fork`. CPython keeps a pointer to the
/// definition for the function's lifetime; a hook lives as long as the process, so the
/// definition is leaked.
fn raw_hook<'py>(
    py: pyo3::Python<'py>,
    name: &'static std::ffi::CStr,
    function: unsafe extern "C" fn(
        *mut pyo3::ffi::PyObject,
        *mut pyo3::ffi::PyObject,
    ) -> *mut pyo3::ffi::PyObject,
) -> pyo3::PyResult<pyo3::Bound<'py, pyo3::PyAny>> {
    let definition = Box::leak(Box::new(pyo3::ffi::PyMethodDef {
        ml_name: name.as_ptr(),
        ml_meth: pyo3::ffi::PyMethodDefPointer {
            PyCFunction: function,
        },
        ml_flags: pyo3::ffi::METH_NOARGS,
        ml_doc: std::ptr::null(),
    }));
    // SAFETY: attached to the interpreter (`py`); the definition is valid for the process and
    // `PyCFunction_NewEx` returns a new reference or null with an exception set.
    unsafe {
        pyo3::Bound::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyCFunction_NewEx(definition, std::ptr::null_mut(), std::ptr::null_mut()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the child handler does to the generation (`struct_delivery_core::fork`).
    fn advance(generation: &AtomicU64) {
        generation.fetch_add(1, Ordering::Relaxed);
    }

    fn counted(counts: &Counts) -> [u64; 4] {
        [
            counts.unrepaired.load(Ordering::Relaxed),
            counts.unarmed.load(Ordering::Relaxed),
            counts.rearming.load(Ordering::Relaxed),
            counts.rearm_failed.load(Ordering::Relaxed),
        ]
    }

    #[test]
    fn a_child_is_repaired_only_once_the_hook_stores_its_generation() {
        let (generation, repaired, rearm) =
            (AtomicU64::new(1), AtomicU64::new(1), AtomicU64::new(0));
        let counts = Counts::new();
        assert!(is_repaired(&repaired, &generation));
        // A fork from C: the child handler moved the generation, CPython's hook never ran.
        advance(&generation);
        assert!(!is_repaired(&repaired, &generation));
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [1, 0, 0, 0]);
        // A grandchild through `os.fork`: CPython repaired it and ran the hook.
        advance(&generation);
        repair(&repaired, &generation);
        assert!(is_repaired(&repaired, &generation));
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [1, 1, 0, 0]);
    }

    #[test]
    fn a_refusal_counts_by_this_generations_rearm() {
        let (generation, repaired) = (AtomicU64::new(5), AtomicU64::new(5));
        let counts = Counts::new();
        // A re-arm running in this generation.
        let rearm = AtomicU64::new(pack(5, REARMING));
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [0, 0, 1, 0]);
        // Its thread could not start.
        rearm.store(pack(5, REARM_FAILED), Ordering::Relaxed);
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [0, 0, 1, 1]);
        // Finished: an inherited hook still installed refuses as unarmed.
        rearm.store(pack(5, REARMED), Ordering::Relaxed);
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [0, 1, 1, 1]);
        // The state names the parent's generation: a grandchild that started none is unarmed.
        rearm.store(pack(5, REARMING), Ordering::Relaxed);
        advance(&generation);
        repair(&repaired, &generation);
        refuse(&repaired, &generation, &rearm, &counts);
        assert_eq!(counted(&counts), [0, 2, 1, 1]);
        counts.reset();
        assert_eq!(counted(&counts), [0, 0, 0, 0]);
    }

    #[test]
    fn a_rearm_finishes_only_in_its_own_generation_and_only_while_running() {
        let (generation, rearm) = (AtomicU64::new(3), AtomicU64::new(pack(3, REARMING)));
        // Another fork happened since this re-arm started: moot here.
        assert!(!finish(&rearm, &generation, 2));
        assert!(finish(&rearm, &generation, 3));
        assert_eq!(state(&rearm, &generation), Some(REARMED));
        // Once.
        assert!(!finish(&rearm, &generation, 3));
        // A failed re-arm never becomes armed.
        rearm.store(pack(3, REARM_FAILED), Ordering::Relaxed);
        assert!(!finish(&rearm, &generation, 3));
        // A fork after the re-arm started: the child reads no state as its own.
        rearm.store(pack(3, REARMING), Ordering::Relaxed);
        advance(&generation);
        assert_eq!(state(&rearm, &generation), None);
        assert!(!finish(&rearm, &generation, 3));
    }

    #[test]
    fn registration_guards_this_process_and_refusals_count() {
        register();
        register();
        assert!(guarded());
        let total = || counts().iter().map(|(_, count)| count).sum::<u64>();
        let refused = total();
        refuse_unarmed();
        assert!(total() > refused);
    }

    #[test]
    fn a_failed_start_never_overwrites_a_finished_rearm() {
        let rearm = AtomicU64::new(pack(4, REARMING));
        assert!(fail(&rearm, 4));
        assert_eq!(rearm.load(Ordering::Relaxed), pack(4, REARM_FAILED));
        let rearm = AtomicU64::new(pack(4, REARMED));
        assert!(!fail(&rearm, 4));
        assert_eq!(rearm.load(Ordering::Relaxed), pack(4, REARMED));
    }
}
