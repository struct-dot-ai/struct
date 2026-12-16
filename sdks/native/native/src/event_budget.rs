//! The CPython face of the shared admission budget (`struct_observation_core::event_budget`):
//! the export budget Python snapshots and native events share, and a Python-held reservation.
#![forbid(unsafe_code)]

use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::cpython::guard;
pub(crate) use struct_observation_core::event_budget::{Budget, Reservation};

#[pyclass(frozen, module = "struct_sdk_native._native")]
pub(crate) struct EventExportBudget {
    pub(crate) inner: Arc<Budget>,
}

#[pymethods]
impl EventExportBudget {
    #[new]
    pub(crate) fn new(max_records: usize, max_bytes: usize) -> PyResult<Self> {
        if !(1..=10_000_000).contains(&max_records) || !(1..=1_usize << 40).contains(&max_bytes) {
            return Err(PyValueError::new_err(
                "export budget is outside supported bounds",
            ));
        }
        guard::contain(|| Self {
            inner: Arc::new(Budget::new(max_records, max_bytes)),
        })
        .map_err(|_| PyValueError::new_err("export budget unavailable"))
    }

    fn reserve(&self, records: usize, bytes: usize) -> Option<EventExportReservation> {
        guard::contain(|| {
            self.inner
                .reserve(records, bytes)
                .ok()
                .map(EventExportReservation)
        })
        .ok()
        .flatten()
    }

    fn claim(
        &self,
        records: usize,
        bytes: usize,
    ) -> (Option<EventExportReservation>, Option<&'static str>) {
        guard::contain(|| match self.inner.reserve(records, bytes) {
            Ok(reservation) => (Some(EventExportReservation(reservation)), None),
            Err(reason) => (None, Some(reason)),
        })
        .unwrap_or((None, Some("snapshot_failed")))
    }

    fn refusal(&self, records: usize, bytes: usize) -> Option<&'static str> {
        guard::contain(|| self.inner.refusal(records, bytes)).unwrap_or(Some("snapshot_failed"))
    }

    fn outstanding(&self) -> (usize, usize) {
        guard::contain(|| self.inner.outstanding()).unwrap_or((0, 0))
    }
}

#[pyclass(frozen, module = "struct_sdk_native._native")]
pub(crate) struct EventExportReservation(Reservation);

#[pymethods]
impl EventExportReservation {
    fn release(&self) {
        let _ = guard::contain(|| self.0.release());
    }
}
