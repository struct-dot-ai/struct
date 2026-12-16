//! The Python functions over the shared SIL lowering (`struct_observation_core::plan_lowering`).
//! No CPython reads or Python dispatch: each runs detached from the GIL.
//!
//! The shared lowering serves every runtime; this Python process refuses a definition written for
//! another one here, before lowering, as `unsupported_capability`.
#![forbid(unsafe_code)]

use crate::boundary_plan::{refusal, BoundaryPlan};
use crate::cpython::guard;
use pyo3::prelude::*;
use struct_observation_core::boundary_plan::BoundaryPlan as SharedPlan;
use struct_observation_core::plan_lowering as shared;

type Lowered = Result<SharedPlan, &'static str>;

/// The shared lowering, for a Python definition only.
pub(crate) fn lower(compiled: &sil_core::CompiledDefinition) -> Lowered {
    lower_with_redaction(compiled, &|_| false)
}

/// Like [`lower`], omitting redacted metric attribute names from each metric action's `requires`.
pub(crate) fn lower_with_redaction(
    compiled: &sil_core::CompiledDefinition,
    redacted: &dyn Fn(&str) -> bool,
) -> Lowered {
    // A definition written for another runtime never runs in this Python process.
    if compiled.runtime != sil_core::Runtime::Python {
        return Err("unsupported_capability");
    }
    shared::lower_with_redaction(compiled, redacted)
}

/// A configuration artifact the strict SIL reader already parsed.
pub(crate) fn lower_parsed_with_redaction(
    artifact: &sil_core::Value,
    redacted: &dyn Fn(&str) -> bool,
) -> Lowered {
    let compiled = sil_core::compile_parsed_artifact(artifact).map_err(|_| "invalid_plan")?;
    lower_with_redaction(&compiled, redacted)
}

/// One configuration definition record, read as the shared `lower_record` reads it, for a Python
/// definition only.
pub(crate) fn lower_record_with_redaction(
    document: &[u8],
    redacted: &dyn Fn(&str) -> bool,
) -> Lowered {
    #[derive(serde::Deserialize)]
    struct Record<'a> {
        #[serde(borrow)]
        artifact: &'a serde_json::value::RawValue,
    }
    guard::contain(|| {
        let record: Record<'_> = serde_json::from_slice(document).map_err(|_| "invalid_plan")?;
        let compiled = sil_core::compile_artifact(record.artifact.get().as_bytes())
            .map_err(|_| "invalid_plan")?;
        lower_with_redaction(&compiled, redacted)
    })
    .unwrap_or(Err("plan_failed"))
}

#[pyfunction]
pub fn lower_boundary_plan(
    py: Python<'_>,
    compiled: &crate::sil::CompiledDefinition,
) -> PyResult<BoundaryPlan> {
    let compiled = &compiled.0;
    py.detach(|| guard::contain(|| lower(compiled)))
        .map_err(|_| refusal("plan_failed"))?
        .map(BoundaryPlan::from)
        .map_err(refusal)
}

/// The SDK consumes authenticated immutable artifacts, never the server-only Python facade.
#[pyfunction]
pub fn load_artifact_plan(py: Python<'_>, artifact: &[u8]) -> PyResult<BoundaryPlan> {
    py.detach(|| {
        guard::contain(|| {
            let compiled = sil_core::compile_artifact(artifact).map_err(|_| "invalid_plan")?;
            lower(&compiled)
        })
    })
    .map_err(|_| refusal("plan_failed"))?
    .map(BoundaryPlan::from)
    .map_err(refusal)
}
