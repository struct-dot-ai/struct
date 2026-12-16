//! The CPython face of the shared boundary plan: a Python class wrapping the plan
//! `struct_observation_core::boundary_plan` builds, and the refusal error every hook raises.
#![forbid(unsafe_code)]

use std::ops::Deref;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

pub(crate) use struct_observation_core::boundary_plan::{Event, RawTrigger, Trigger};

/// Immutable validated read/condition/action plans, with local names still unbound, as Python
/// holds them. The plan itself is the shared crate's; this wrapper only gives it a Python class.
#[pyclass(frozen, module = "struct_sdk_native._native")]
#[derive(Clone)]
pub struct BoundaryPlan(pub(crate) struct_observation_core::boundary_plan::BoundaryPlan);

impl Deref for BoundaryPlan {
    type Target = struct_observation_core::boundary_plan::BoundaryPlan;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<struct_observation_core::boundary_plan::BoundaryPlan> for BoundaryPlan {
    fn from(plan: struct_observation_core::boundary_plan::BoundaryPlan) -> Self {
        Self(plan)
    }
}

pub(crate) fn refusal(reason: &str) -> PyErr {
    PyValueError::new_err(reason.to_owned())
}

#[pymethods]
impl BoundaryPlan {
    /// Internal prepared-read seam, not an authored SIL parser. Every requested field is used by
    /// a single capture action. Full SIL lowering supplies conditions and action paths separately.
    #[new]
    fn new(module: String, symbol: String, reads: Vec<RawTrigger>) -> PyResult<Self> {
        crate::cpython::guard::contain(|| {
            struct_observation_core::boundary_plan::BoundaryPlan::from_reads(module, symbol, reads)
                .map(Self)
                .map_err(refusal)
        })
        .unwrap_or_else(|_| Err(refusal("install_failed")))
    }

    #[getter]
    fn module(&self) -> &str {
        &self.0.module
    }

    #[getter]
    fn symbol(&self) -> &str {
        &self.0.symbol
    }

    #[getter]
    fn interior(&self) -> Option<&str> {
        self.0.interior.as_deref()
    }
}
