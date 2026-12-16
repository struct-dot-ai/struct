//! The audited boundary between the capture core and live CPython objects.
//!
//! [`TriggerAccess`] implements the core's `ObjectAccess`. Every read here has to answer without
//! running customer code, so the rules are:
//!
//! 1. **No dispatch.** Nothing here calls a Python-level getter, `__eq__`, `__hash__`, `__str__`
//!    or `__repr__`, and nothing here hashes a customer object.
//!    Document why each new CPython call cannot run customer code.
//! 2. **Borrow only during native capture.** The caller holds the GIL and runs no Python while
//!    [`TriggerAccess`] or any [`Borrowed`] handle remains alive. Nothing an object owns can then
//!    be freed or replaced while a handle exists. Native capture drops these handles and evaluator
//!    scratch before calling the Python consumer with owned scalar outcomes. A reference this
//!    adapter takes is given back at once to an owner that still holds one, so a decrement can't
//!    run a destructor.
//! 3. **Private layouts live in [`layout`] and the version table.** Everything else uses CPython's
//!    public headers. A private read needs a [`VerifiedLayout`], which only exists after the version
//!    check and the probe passed in this process.
//! 4. **Nothing that checks signals.** `PyObject_Repr`, `PyObject_Str` and anything that formats with
//!    `%R` or `%S` start with `PyErr_CheckSignals`, which runs a scheduled collection and Python
//!    signal handlers. So does a callee of theirs. A call that can reach one has no place here.
//! 5. **Refuse, never fall back.** An unsafe step, such as entering a custom mapping or reading a
//!    field that can't be proved stored, gets a blocked answer. A step past a scalar or a stored-field
//!    step on a dict gets `type_mismatch`. There is no slower path that calls Python.
//! 6. **One CPython version per build.** The table of private shapes and numbers that differ
//!    between versions (`v312.rs`, `v313.rs`, `v314.rs`) is chosen at compile time from PyO3's version flags, and a build
//!    for any other interpreter doesn't compile. There is no runtime fallback between versions.
//!
//! [`targets`] finds the function a SIL target names among loaded modules, under the same rules.
//! Installing hooks is not here. The native callbacks in `crate::monitoring` build a
//! [`TriggerAccess`] for prepared independent boundary reads.

mod access;
mod dict;
// When a dictionary change no key covers has landed: by the version tag through 3.13, and by the
// order of the dict watchers on 3.14, which removed the tag.
#[cfg(not(Py_3_14))]
#[path = "tagged_dict_changes.rs"]
mod dict_changes;
#[cfg(Py_3_14)]
#[path = "v314_dict_changes.rs"]
mod dict_changes;
mod exception;
mod fields;
pub use struct_observation_core::guard;
pub mod identity;
pub mod layout;
mod object;
pub mod targets;
#[cfg(feature = "adapter-test-surface")]
pub mod text;
#[cfg(not(feature = "adapter-test-surface"))]
mod text;
mod types;
#[cfg(all(Py_3_12, not(Py_3_13)))]
#[path = "v312.rs"]
mod version;
#[cfg(all(Py_3_13, not(Py_3_14)))]
#[path = "v313.rs"]
mod version;
#[cfg(all(Py_3_14, not(Py_3_15)))]
#[path = "v314.rs"]
mod version;
pub mod watch;

// Free-threaded and stable-ABI builds change the layouts and the locking these reads rely on.
#[cfg(not(all(Py_3_12, not(Py_3_15), not(Py_GIL_DISABLED), not(Py_LIMITED_API))))]
compile_error!(
    "struct-sdk-native reads CPython 3.12, 3.13 and 3.14 only, built for each one's own (non-abi3, GIL) ABI"
);

pub use access::TriggerAccess;
pub use dict::key_class;
pub use fields::{class_lacks, dict_value, instance_value, InstanceValue};
pub use layout::{dict_scan_entries, verified_layout, LayoutRefusal, VerifiedLayout};
pub use object::Borrowed;
pub(crate) use version::{running_loop, unsigned_128, version_tag_valid};

/// The thread's running asyncio loop, as `_asyncio._get_running_loop()` would answer it.
pub(crate) enum RunningLoop<'a> {
    Running(Borrowed<'a>),
    NotRunning,
    /// The read couldn't prove an answer.
    Unknown,
}

/// The table entries a scan of `dict` visits, deleted ones included (`dict::scan_length`): what
/// copying it costs, which its length doesn't bound. `None` for a dict subclass, or when this
/// interpreter's layout isn't verified. `_layout` is the proof it is.
pub fn dict_scan_length(
    _layout: VerifiedLayout,
    dict: &pyo3::Bound<'_, pyo3::types::PyDict>,
) -> Option<usize> {
    // SAFETY: the caller holds the GIL and a reference to `dict` for the whole call, so it stays
    // alive; nothing here runs Python.
    let borrowed = unsafe { Borrowed::new(pyo3::Bound::as_ptr(dict)) }?;
    borrowed
        .is_exact_dict()
        .then(|| dict::scan_length(borrowed))
}

/// CPython's proof for the shared event ring's one-writer rule (`OneWriter`): the interpreter
/// lock. Every capture holds it from its room check to its publish, and the controller holds it
/// when it retires ring headroom, so the ring has one producer at a time with no lock of its own.
#[derive(Clone, Copy)]
pub(crate) struct InterpreterLock(());

impl InterpreterLock {
    /// The proof, made only by the event queue's producer and controller calls (`HeldQueue` in
    /// `event_queue.rs`: `offer_compact`, `offer_span`, `retire`, `tick_metrics`), each documented
    /// as called with the interpreter lock held. Nothing else makes one.
    pub(crate) fn held_by_caller() -> Self {
        Self(())
    }
}

// SAFETY: a proof is made only inside the event queue methods whose callers hold the interpreter
// lock throughout (see `held_by_caller`), so no other producer or controller tick can run while it
// exists: CPython runs one thread's bytecode or native callback at a time on this GIL build.
unsafe impl struct_observation_core::event_ring::OneWriter for InterpreterLock {}
