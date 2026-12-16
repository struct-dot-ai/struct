//! Original-code identity for verified Struct rewrites. Weak physical-code references permit
//! running frames to outlive retirement without pinning those frames or rewritten code.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use pyo3::prelude::*;
use pyo3::types::{PyCode, PyWeakrefMethods, PyWeakrefReference};

use crate::boundary_plan::refusal;
use crate::cpython::guard;

struct Mapping {
    physical: Py<PyWeakrefReference>,
    original: Py<PyAny>,
    bytes: usize,
}

static MAPPINGS: LazyLock<Mutex<HashMap<usize, Mapping>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Standalone BoundaryMonitor cannot resynchronize masks when another engine rewrites code.
// Lease its original generations so either installation refuses mixed ownership before mutation.
static BOUNDARIES: LazyLock<Mutex<HashMap<usize, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
pub(crate) struct BoundaryLease {
    codes: Vec<usize>,
    live: AtomicBool,
}
impl BoundaryLease {
    pub(crate) fn new(py: Python<'_>, codes: Vec<usize>) -> PyResult<Self> {
        prune_inner(py);
        let mappings = MAPPINGS.lock().unwrap_or_else(PoisonError::into_inner);
        if mappings
            .values()
            .any(|entry| codes.contains(&(entry.original.as_ptr() as usize)))
        {
            return Err(refusal("unsupported_capability"));
        }
        drop(mappings);
        let mut owners = BOUNDARIES.lock().unwrap_or_else(PoisonError::into_inner);
        for code in &codes {
            let count = owners.entry(*code).or_default();
            *count = count.saturating_add(1);
        }
        Ok(Self {
            codes,
            live: AtomicBool::new(true),
        })
    }
    pub(crate) fn release(&self) {
        if !self.live.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut owners = BOUNDARIES.lock().unwrap_or_else(PoisonError::into_inner);
        for code in &self.codes {
            if let Some(count) = owners.get_mut(code) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    owners.remove(code);
                }
            }
        }
    }
}
impl Drop for BoundaryLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// No user callback or destructor runs under this lock. GIL ownership is required throughout;
/// weakref upgrade and exact-code reference increments cannot dispatch Python.
pub(crate) fn original(py: Python<'_>, address: usize) -> Option<Py<PyAny>> {
    let mappings = MAPPINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = mappings.get(&address)?;
    let physical = entry.physical.bind(py).upgrade()?;
    if physical.as_ptr() as usize != address {
        return None;
    }
    Some(entry.original.clone_ref(py))
}

/// The original codes with a live registered rewrite. Any other target runs its original code,
/// so only these need a look to find the physical code that runs.
pub(crate) fn rewritten_originals(py: Python<'_>) -> HashSet<usize> {
    let mappings = MAPPINGS.lock().unwrap_or_else(PoisonError::into_inner);
    mappings
        .values()
        .filter(|entry| entry.physical.bind(py).upgrade().is_some())
        .map(|entry| entry.original.as_ptr() as usize)
        .collect()
}

pub(crate) fn identity(py: Python<'_>, address: usize) -> usize {
    original(py, address).map_or(address, |code| code.as_ptr() as usize)
}

#[pyfunction]
pub fn prune_rewrites(py: Python<'_>) -> usize {
    guard::contain(|| prune_inner(py)).unwrap_or(0)
}
fn prune_inner(py: Python<'_>) -> usize {
    let retired = {
        let mut mappings = MAPPINGS.lock().unwrap_or_else(PoisonError::into_inner);
        let dead: Vec<_> = mappings
            .iter()
            .filter_map(|(id, entry)| entry.physical.bind(py).upgrade().is_none().then_some(*id))
            .collect();
        dead.into_iter()
            .filter_map(|id| mappings.remove(&id))
            .collect::<Vec<_>>()
    };
    let count = retired.len();
    drop(retired);
    count
}

#[pyfunction]
pub fn register_rewrite(
    py: Python<'_>,
    original_code: &Bound<'_, PyCode>,
    physical: &Bound<'_, PyCode>,
    bytes: usize,
    budget: usize,
) -> PyResult<()> {
    guard::contain(|| register_inner(py, original_code, physical, bytes, budget))
        .unwrap_or_else(|_| Err(refusal("install_failed")))
}
fn register_inner(
    py: Python<'_>,
    original_code: &Bound<'_, PyCode>,
    physical: &Bound<'_, PyCode>,
    bytes: usize,
    budget: usize,
) -> PyResult<()> {
    let layout =
        crate::cpython::verified_layout(py).map_err(|_| refusal("unsupported_capability"))?;
    if !crate::cpython::identity::same_slots(layout, original_code, physical) {
        return Err(refusal("source_unverifiable"));
    }
    prune_inner(py);
    let canonical = original(py, original_code.as_ptr() as usize)
        .unwrap_or_else(|| original_code.clone().into_any().unbind());
    if BOUNDARIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&(canonical.as_ptr() as usize))
    {
        return Err(refusal("unsupported_capability"));
    }
    let entry = Mapping {
        physical: PyWeakrefReference::new(physical)?.unbind(),
        original: canonical,
        bytes,
    };
    let old = {
        let mut mappings = MAPPINGS.lock().unwrap_or_else(PoisonError::into_inner);
        let total = mappings
            .values()
            .fold(0usize, |total, item| total.saturating_add(item.bytes));
        if bytes == 0 || total.saturating_add(bytes) > budget {
            return Err(refusal("capacity_rejected"));
        }
        mappings.insert(physical.as_ptr() as usize, entry)
    };
    drop(old);
    Ok(())
}

#[pyfunction]
pub fn original_code(py: Python<'_>, code: &Bound<'_, PyCode>) -> PyResult<Py<PyAny>> {
    guard::contain(|| {
        original(py, code.as_ptr() as usize).unwrap_or_else(|| code.clone().into_any().unbind())
    })
    .map_err(|_| refusal("install_failed"))
}
