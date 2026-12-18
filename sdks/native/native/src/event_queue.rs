//! The event queue lives in `struct-delivery-core` (`struct_delivery_core::event_queue`), which
//! this module re-exports under its old path. What only CPython has stays here: the interpreter
//! lock as the queue's one-writer proof (`HeldQueue`), the process's own refusal totals every
//! batch trailer carries (`host_reasons`), and the test surface's Python class for a batch.

#[cfg(feature = "adapter-test-surface")]
use pyo3::{prelude::*, types::PyBytes};

use crate::cpython::InterpreterLock;
use crate::event_compact::{CompactPlan, CompactRecord};
pub(crate) use struct_delivery_core::event_queue::*;

/// The queue's producer and controller calls, for CPython callers holding the interpreter lock.
/// Each makes the interpreter-lock proof the queue's `*_as` method takes; nothing else makes one.
pub(crate) trait HeldQueue {
    /// [`EventQueue::offer_compact_as`]. Called with the interpreter lock held.
    fn offer_compact(&self, record: &CompactRecord, slot: u32, plan: &CompactPlan) -> Offered;
    /// [`EventQueue::offer_span_as`]. Called with the interpreter lock held.
    fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool);
    /// [`EventQueue::retire_as`]: the controller's tick, with the interpreter lock held.
    fn retire(&self);
    /// [`EventQueue::tick_metrics_as`]: the token proves the interpreter lock is held.
    fn tick_metrics(&self, py: pyo3::Python<'_>, force: bool) -> bool;
}

impl HeldQueue for EventQueue {
    #[inline]
    fn offer_compact(&self, record: &CompactRecord, slot: u32, plan: &CompactPlan) -> Offered {
        self.offer_compact_as(InterpreterLock::held_by_caller(), record, slot, plan)
    }

    #[inline]
    fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool) {
        self.offer_span_as(InterpreterLock::held_by_caller(), bytes, refusal_plan)
    }

    fn retire(&self) {
        self.retire_as(InterpreterLock::held_by_caller());
    }

    fn tick_metrics(&self, _py: pyo3::Python<'_>, force: bool) -> bool {
        self.tick_metrics_as(InterpreterLock::held_by_caller(), force)
    }
}

/// This process's own refusals made before any queue sees a record, which every batch trailer
/// carries in its reason totals: captures whose policy read could not be proved, and those
/// refused after a fork. Reads atomics only, on a sender thread.
pub(crate) fn host_reasons(reasons: &mut Vec<(&'static str, u64)>) {
    reasons.push(("policy_unproven", crate::policy_native::unproven_checks()));
    reasons.extend(crate::fork::counts());
}

/// One compact batch as the test surface hands it to Python, where native tests read batches
/// through `ObservationEvents.take`.
#[cfg(feature = "adapter-test-surface")]
#[pyclass(
    name = "NativeEventBatch",
    frozen,
    module = "struct_sdk_native._native"
)]
pub(crate) struct PyEventBatch(pub(crate) NativeEventBatch);

#[cfg(feature = "adapter-test-surface")]
#[pymethods]
impl PyEventBatch {
    #[getter]
    fn body<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        crate::cpython::guard::contain(|| PyBytes::new(py, self.0.body()))
            .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("event batch unavailable"))
    }
    #[getter]
    fn count(&self) -> usize {
        self.0.count()
    }
    #[getter]
    fn charge(&self) -> usize {
        self.0.charge()
    }
    #[getter]
    fn first_seq(&self) -> usize {
        usize::try_from(self.0.first_seq()).unwrap_or(usize::MAX)
    }
    fn claim(&self) -> bool {
        self.0.claim()
    }
    fn finish(&self) {
        self.0.finish();
    }
}

/// One health batch as the test surface hands it to Python (`ObservationEvents.take_health`).
#[cfg(feature = "adapter-test-surface")]
#[pyclass(
    name = "NativeHealthBatch",
    frozen,
    module = "struct_sdk_native._native"
)]
pub(crate) struct PyHealthBatch(pub(crate) HealthBatch);

#[cfg(feature = "adapter-test-surface")]
#[pymethods]
impl PyHealthBatch {
    #[getter]
    fn body<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        crate::cpython::guard::contain(|| PyBytes::new(py, self.0.body()))
            .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("health batch unavailable"))
    }
    #[getter]
    fn count(&self) -> usize {
        self.0.count()
    }
    fn finish(&self) {
        EventQueue::finish_health(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_trailer_carries_the_policy_and_fork_refusals() {
        let mut reasons = Vec::new();
        host_reasons(&mut reasons);
        let names: Vec<&str> = reasons.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "policy_unproven",
                "fork_unarmed",
                "fork_unrepaired",
                "fork_rearming",
                "fork_rearm_failed"
            ]
        );
    }
}
