//! Synchronous SDK work only. No guard may span an await or move to another thread.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::thread::{self, ThreadId};

use pyo3::prelude::*;

thread_local! {
    // A child must not inherit suppression from the thread that called fork inside a callback.
    static DEPTH: Cell<(u64, usize)> = const { Cell::new((0, 0)) };
}

/// Whether a guard is open on this thread: a capture hook, a suspension transition or other
/// synchronous SDK work is running, and Struct's own Python may run before the host's code does.
/// What the host's signal handler raised in a read waits while it is (`host_interrupt::hand_back`).
pub(crate) fn active() -> bool {
    depth() > 0
}

fn depth() -> usize {
    DEPTH.with(|value| {
        let (generation, depth) = value.get();
        if generation == crate::fork::generation() {
            depth
        } else {
            0
        }
    })
}

pub(crate) struct CallbackGuard {
    generation: u64,
    thread: ThreadId,
}
impl CallbackGuard {
    pub(crate) fn enter() -> Option<Self> {
        (depth() == 0).then(Self::suppress)
    }
    pub(crate) fn suppress() -> Self {
        let guard = Self {
            generation: crate::fork::generation(),
            thread: thread::current().id(),
        };
        DEPTH.with(|value| value.set((guard.generation, depth().saturating_add(1))));
        guard
    }
}
impl Drop for CallbackGuard {
    fn drop(&mut self) {
        if self.generation == crate::fork::generation() && self.thread == thread::current().id() {
            DEPTH.with(|value| value.set((self.generation, depth().saturating_sub(1))));
        }
    }
}

/// Native context manager keeps Python context-manager enter/exit code out of selected hooks.
#[pyclass(module = "struct_sdk_native._native")]
pub struct CaptureSuppression {
    guard: Option<CallbackGuard>,
}
#[pymethods]
impl CaptureSuppression {
    #[new]
    fn new() -> Self {
        Self { guard: None }
    }
    fn __enter__(&mut self) {
        if self.guard.is_none() {
            self.guard = Some(CallbackGuard::suppress());
        }
    }
    fn __exit__(
        &mut self,
        _ty: &Bound<'_, PyAny>,
        _value: &Bound<'_, PyAny>,
        _tb: &Bound<'_, PyAny>,
    ) {
        self.guard = None;
    }
}
