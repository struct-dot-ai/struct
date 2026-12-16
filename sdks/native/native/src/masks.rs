//! Setting `sys.monitoring` local-event masks from native, through the installer's journal.
//!
//! The installer (`monitoring.py:Installation`) owns the tool slot and a journal (`Journal`, native,
//! so no Python object is made per code): every code object a mask was attempted on, by address,
//! holding the object so its address can't name another while journaled. The lifecycle sets masks through these calls, one native loop over the
//! codes instead of a Python loop per code.
//!
//! The installer's ownership check runs before each code, after the last, and before a refusal
//! is returned, as the Python loop it replaces did: a mask function a host wrapped, or a weak
//! reference callback a released code runs, can run Python code that takes the slot in between.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::Mutex;

use pyo3::prelude::*;

/// A synchronization stopped short: the installer records it as its reason.
pub(crate) type Refusal = &'static str;

pub(crate) struct Masks<'py> {
    get: Bound<'py, PyAny>,
    set: Bound<'py, PyAny>,
    tool: Bound<'py, PyAny>,
    check: Bound<'py, PyAny>,
    journal: Bound<'py, Journal>,
    pub(crate) start: u32,
    pub(crate) returned: u32,
    pub(crate) suspension: u32,
}

impl<'py> Masks<'py> {
    /// `api` is the `sys.monitoring` the installer claimed its tool through, and `check` the
    /// installer's ownership check, which raises once the slot or the installation is lost.
    pub(crate) fn new(
        api: &Bound<'py, PyAny>,
        tool: u8,
        journal: &Bound<'py, Journal>,
        check: &Bound<'py, PyAny>,
    ) -> PyResult<Self> {
        let py = api.py();
        let get = api.getattr("get_local_events")?;
        let set = api.getattr("set_local_events")?;
        let events = api.getattr("events")?;
        let event = |name: &str| -> PyResult<u32> { events.getattr(name)?.extract() };
        Ok(Self {
            start: event("PY_START")?,
            returned: event("PY_RETURN")?,
            suspension: event("PY_RESUME")? | event("PY_YIELD")?,
            get,
            set,
            tool: tool.into_pyobject(py)?.into_any(),
            check: check.clone(),
            journal: journal.clone(),
        })
    }

    /// Before each code: the slot and the installation are still ours.
    pub(crate) fn each(&self) -> PyResult<()> {
        self.check.call0().map(drop)
    }

    /// After the last code: the same check. Whatever runs once the loop's codes are released,
    /// the caller checks for after the call returns.
    pub(crate) fn finish(self) -> PyResult<()> {
        self.check.call0().map(drop)
    }

    /// Stops short with a reason, after the same check: a slot lost meanwhile is reported as
    /// lost, not as the refusal it caused.
    pub(crate) fn refuse(self, reason: Refusal) -> PyResult<Option<Refusal>> {
        self.check.call0()?;
        Ok(Some(reason))
    }

    pub(crate) fn get(&self, code: &Bound<'py, PyAny>) -> PyResult<u32> {
        self.get.call1((&self.tool, code))?.extract()
    }

    /// Callers journal a code before its first mask: the journal records attempts, so a failure
    /// after CPython changed the mask still leaves the code for removal to clear.
    pub(crate) fn set(&self, code: &Bound<'py, PyAny>, mask: u32) -> PyResult<()> {
        self.set.call1((&self.tool, code, mask)).map(drop)
    }

    /// Sets the mask and reads it back. False when it reads otherwise: a slot taken meanwhile
    /// reads another tool's mask, and fails closed.
    pub(crate) fn require(
        &self,
        code: &Bound<'py, PyAny>,
        actual: u32,
        mask: u32,
    ) -> PyResult<bool> {
        if actual != mask {
            self.set(code, mask)?;
        }
        Ok(self.get(code)? == mask)
    }

    pub(crate) fn journaled(&self, identity: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        let py = self.journal.py();
        Ok(self
            .journal
            .get()
            .code(py, identity)
            .map(|code| code.into_bound(py)))
    }

    pub(crate) fn journal(&self, identity: usize, code: &Bound<'py, PyAny>) -> PyResult<()> {
        self.journal.get().insert(identity, code.clone().unbind());
        Ok(())
    }

    pub(crate) fn unjournal(&self, identity: usize) -> PyResult<()> {
        // Dropped here, with the journal's lock released.
        drop(self.journal.get().remove(identity));
        Ok(())
    }

    /// Starts journaling a code a binding needs. Refused when another tool's mask is on it
    /// under our ID: a code first seen with a mask was not left by us.
    pub(crate) fn adopt(
        &self,
        identity: usize,
        code: &Bound<'py, PyAny>,
        actual: u32,
    ) -> PyResult<Option<Refusal>> {
        if self.journaled(identity)?.is_some() {
            return Ok(None);
        }
        if actual != 0 {
            return Ok(Some("tool_not_clean"));
        }
        self.journal(identity, code)?;
        Ok(None)
    }

    /// Clears the mask of every journaled code not in `wanted` and forgets it.
    pub(crate) fn prune(&self, wanted: &std::collections::HashSet<usize>) -> PyResult<()> {
        let py = self.journal.py();
        let stale: Vec<(usize, Bound<'py, PyAny>)> = self
            .journal
            .get()
            .entries(py)
            .into_iter()
            .map(|(identity, code)| (identity, code.into_bound(py)))
            .collect();
        for (identity, code) in stale {
            if wanted.contains(&identity) {
                continue;
            }
            self.each()?;
            self.set(&code, 0)?;
            self.unjournal(identity)?;
        }
        Ok(())
    }
}

/// The installer's journal: every code a mask was attempted on, by address, holding the code so its
/// address can't name another while journaled. Native, so journaling a code makes no Python object
/// (no int key, no dict entry); `monitoring.py:Installation` reads it like a dict at teardown.
///
/// A code reference is always dropped with the lock released: dropping a code's last reference
/// can run a weak reference callback, which may call back in.
#[pyclass(frozen, module = "struct_sdk_native._native")]
#[derive(Default)]
pub struct Journal {
    codes: Mutex<HashMap<usize, Py<PyAny>>>,
}

impl Journal {
    fn code(&self, py: Python<'_>, identity: usize) -> Option<Py<PyAny>> {
        let codes = self.codes.lock().ok()?;
        codes.get(&identity).map(|code| code.clone_ref(py))
    }

    fn insert(&self, identity: usize, code: Py<PyAny>) {
        let replaced = self
            .codes
            .lock()
            .ok()
            .and_then(|mut codes| codes.insert(identity, code));
        drop(replaced);
    }

    fn remove(&self, identity: usize) -> Option<Py<PyAny>> {
        let removed = self.codes.lock().ok()?.remove(&identity);
        removed
    }

    /// Every journaled code, by address, in no particular order.
    fn entries(&self, py: Python<'_>) -> Vec<(usize, Py<PyAny>)> {
        self.codes.lock().map_or_else(
            |_| Vec::new(),
            |codes| {
                codes
                    .iter()
                    .map(|(identity, code)| (*identity, code.clone_ref(py)))
                    .collect()
            },
        )
    }
}

#[pymethods]
impl Journal {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn __len__(&self) -> usize {
        self.codes.lock().map_or(0, |codes| codes.len())
    }

    fn __contains__(&self, identity: usize) -> bool {
        self.codes
            .lock()
            .is_ok_and(|codes| codes.contains_key(&identity))
    }

    fn __setitem__(&self, identity: usize, code: Py<PyAny>) {
        self.insert(identity, code);
    }

    /// Forgets the code at `identity` and returns it, or `default`.
    #[pyo3(signature = (identity, default=None))]
    fn pop(&self, identity: usize, default: Option<Py<PyAny>>) -> Option<Py<PyAny>> {
        self.remove(identity).or(default)
    }

    fn items(&self, py: Python<'_>) -> Vec<(usize, Py<PyAny>)> {
        self.entries(py)
    }

    fn values(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
        self.entries(py).into_iter().map(|(_, code)| code).collect()
    }

    /// Forgets every code; their references are dropped with the lock released.
    fn clear(&self) {
        let codes = self
            .codes
            .lock()
            .map(|mut codes| std::mem::take(&mut *codes))
            .unwrap_or_default();
        drop(codes);
    }
}
