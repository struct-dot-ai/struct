//! Target discovery and structural selection, native end to end: what loaded code holds at each
//! offered target (`LoadedTarget`), which offered version binds (`select_versions`,
//! `crate::selection`), and the discovery state that decides what to look at again
//! (`Discovery`, `crate::discovery_state`). The SDK controller drives it through the
//! `Installer`; `Discovery` and `select_versions` are the same rules for tests and scripts.
//!
//! This runs inside customers' processes, so it raises nothing it can avoid. A pass that can't run
//! says so in every result's `state`.

use std::cell::RefCell;
use std::sync::Arc;

use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PySlice, PyString, PyTuple};

use crate::cpython::guard;
use crate::cpython::targets::{self, Lookup, Target};
use crate::cpython::watch;
use crate::cpython::{verified_layout, LayoutRefusal};
use crate::discovery_state::{self, Look, Looked, Name, OfferedObservation};
use crate::installer::Pacer;
use crate::ordered::{OrderedMap, OrderedSet};
use crate::selection::{self, Facts, Names, Offered, Proof, Prover, Report, State, Unreadable};

/// What one discovery pass found for one target. Constructible, so tests and fixtures can stand
/// one in for loaded code.
#[pyclass(frozen, module = "struct_sdk_native._native")]
#[derive(Clone)]
pub struct LoadedTarget {
    /// `function`, `module_not_loaded`, `not_defined`, `ambiguous`, `unsupported`, `deferred` or
    /// `fault`. Only `function` carries the facts below.
    #[pyo3(get)]
    state: &'static str,
    /// Why, for any state but `function` and `module_not_loaded`. Prose, not a contract.
    #[pyo3(get)]
    detail: Option<String>,
    target_detail: Option<selection::TargetDetail>,
    /// `function`, `staticmethod` or `classmethod`.
    #[pyo3(get)]
    kind: Option<&'static str>,
    #[pyo3(get)]
    qualname: Option<String>,
    /// `None` when it isn't bounded UTF-8.
    #[pyo3(get)]
    filename: Option<String>,
    #[pyo3(get)]
    first_line: Option<i32>,
    #[pyo3(get)]
    flags: Option<i32>,
    /// Its parameter and local names, shared with the facts selection reads (see the getters).
    names: Arc<Names>,
    /// The code object's address and `co_version`. Equal across passes only while the same code
    /// object is installed there. Meaningless outside this process.
    #[pyo3(get)]
    code_generation: Option<(usize, u32)>,
    /// The target is a verified standard-library context manager, described by the generator
    /// it wraps. Rebinding the name to that generator keeps `code_generation` and changes this.
    #[pyo3(get)]
    scope: bool,
    /// False for what an earlier pass found, kept because this pass didn't reach the target.
    #[pyo3(get)]
    current: bool,
}

#[pymethods]
impl LoadedTarget {
    #[new]
    #[pyo3(signature = (state, detail=None, *, parameters=Vec::new(), locals=Vec::new(),
        unreadable_parameters=false, unreadable_locals=false, kind=None, qualname=None,
        filename=None, first_line=None, flags=None, code_generation=None, scope=false))]
    #[allow(clippy::too_many_arguments)]
    fn construct(
        state: &str,
        detail: Option<String>,
        parameters: Vec<String>,
        locals: Vec<String>,
        unreadable_parameters: bool,
        unreadable_locals: bool,
        kind: Option<&str>,
        qualname: Option<String>,
        filename: Option<String>,
        first_line: Option<i32>,
        flags: Option<i32>,
        code_generation: Option<(usize, u32)>,
        scope: bool,
    ) -> PyResult<Self> {
        let state = match state {
            "function" => "function",
            "module_not_loaded" => "module_not_loaded",
            "not_defined" | "pending" => "not_defined",
            "ambiguous" => "ambiguous",
            "unsupported" => "unsupported",
            "deferred" => "deferred",
            "fault" => "fault",
            _ => return Err(PyValueError::new_err("unknown target state")),
        };
        let kind = match kind {
            None => None,
            Some("function") => Some("function"),
            Some("staticmethod") => Some("staticmethod"),
            Some("classmethod") => Some("classmethod"),
            Some(_) => return Err(PyValueError::new_err("unknown function kind")),
        };
        Ok(LoadedTarget {
            state,
            detail,
            target_detail: None,
            kind,
            qualname,
            filename,
            first_line,
            flags,
            names: Arc::new(Names::new(
                parameters,
                locals,
                unreadable_parameters,
                unreadable_locals,
            )),
            code_generation,
            scope,
            current: true,
        })
    }

    /// In declaration order, for the names it could read. With `unreadable_parameters` set, a
    /// position here isn't a slot number.
    #[getter]
    fn parameters(&self) -> Vec<String> {
        self.names.parameters.clone()
    }

    /// Sorted. Parameters are locals too.
    #[getter]
    fn locals(&self) -> Vec<String> {
        self.names.locals.clone()
    }

    /// A parameter's name is over 4 KiB or has no UTF-8 form, so `parameters` is incomplete.
    #[getter]
    fn unreadable_parameters(&self) -> bool {
        self.names.unreadable_parameters
    }

    /// The same for `locals`.
    #[getter]
    fn unreadable_locals(&self) -> bool {
        self.names.unreadable_locals
    }
}

impl LoadedTarget {
    fn refused(state: &'static str, detail: String, reason: selection::TargetDetail) -> Self {
        let mut target = Self::without_facts(
            state,
            Some(format!(
                "{detail}. {} Watch the calling Python function instead.",
                reason.1
            )),
        );
        target.target_detail = Some(reason);
        target
    }

    fn without_facts(state: &'static str, detail: Option<String>) -> Self {
        LoadedTarget {
            state,
            detail,
            target_detail: None,
            kind: None,
            qualname: None,
            filename: None,
            first_line: None,
            flags: None,
            names: selection::no_names(),
            code_generation: None,
            scope: false,
            current: true,
        }
    }

    /// The facts selection reads, `Deferred` for a target the pass didn't reach.
    pub(crate) fn looked(&self, module: &str) -> Looked {
        let state = match self.state {
            "function" => State::Function,
            "deferred" => return Looked::Deferred(self.detail.clone()),
            "module_not_loaded" => {
                return Looked::Facts(Facts::without(
                    State::Pending,
                    Some(format!("module `{module}` isn't imported yet")),
                ))
            }
            "not_defined" => State::Pending,
            "ambiguous" => State::Ambiguous,
            "unsupported" => State::Unsupported,
            _ => State::Fault,
        };
        let mut facts = Facts::without(state, self.detail.clone());
        if state == State::Function {
            facts.names = Arc::clone(&self.names);
            facts.kind = self.kind;
            facts.qualname = self.qualname.clone();
            facts.filename = self.filename.clone();
            facts.first_line = self.first_line;
            facts.code_generation = self.code_generation;
            facts.flags = self.flags.unwrap_or(0);
            facts.scope = self.scope;
        }
        facts.target_detail = self.target_detail;
        facts.current = self.current;
        Looked::Facts(facts)
    }

    /// The selected version's target, as the controller and the output adapter read it.
    pub(crate) fn from_facts(facts: &Facts) -> Self {
        let state = match facts.state {
            State::Function => "function",
            State::Pending => "not_defined",
            State::Ambiguous => "ambiguous",
            State::Unsupported => "unsupported",
            State::Fault => "fault",
        };
        LoadedTarget {
            state,
            detail: facts.detail.clone(),
            target_detail: facts.target_detail,
            kind: facts.kind,
            qualname: facts.qualname.clone(),
            filename: facts.filename.clone(),
            first_line: facts.first_line,
            flags: Some(facts.flags),
            names: Arc::clone(&facts.names),
            code_generation: facts.code_generation,
            scope: facts.scope,
            current: facts.current,
        }
    }
}

impl From<Lookup> for LoadedTarget {
    fn from(lookup: Lookup) -> Self {
        match lookup {
            Lookup::Function(facts) => LoadedTarget {
                state: "function",
                detail: None,
                target_detail: None,
                kind: Some(facts.kind.as_str()),
                qualname: Some(facts.qualname),
                filename: facts.filename,
                first_line: Some(facts.first_line),
                flags: Some(facts.flags),
                names: Arc::new(Names::new(
                    facts.names.parameters,
                    facts.names.locals,
                    facts.names.unreadable_parameters,
                    facts.names.unreadable_locals,
                )),
                code_generation: Some(facts.code),
                scope: facts.scope,
                current: true,
            },
            Lookup::ModuleNotLoaded => Self::without_facts("module_not_loaded", None),
            Lookup::NotDefined(name) => {
                Self::without_facts("not_defined", Some(format!("`{name}` isn't defined yet")))
            }
            Lookup::Ambiguous(detail) => Self::refused(
                "ambiguous",
                detail,
                (
                    "ambiguous_declaration",
                    "The target does not identify one unambiguous Python declaration.",
                ),
            ),
            Lookup::RefusedTarget(detail, reason) => Self::refused("unsupported", detail, reason),
            Lookup::Unsupported(detail) => Self::without_facts("unsupported", Some(detail)),
            Lookup::Deferred => Self::without_facts(
                "deferred",
                Some("the discovery pass ran out of budget first".to_owned()),
            ),
        }
    }
}

/// Looks up each `(module, symbol)` among the modules already loaded, normally visiting at most
/// `budget` dictionary entries and code slots. Retrying a deferred first target can double that. Imports nothing
/// and runs no Python. Returns one result per target, in order. Put targets a short pass deferred
/// first next time, since earlier ones go first.
#[pyfunction]
#[pyo3(signature = (targets, budget, coroutines=false))]
pub fn resolve_targets(
    py: Python<'_>,
    targets: Vec<(String, String)>,
    budget: usize,
    coroutines: bool,
) -> Vec<LoadedTarget> {
    resolve(py, targets, budget, coroutines, None, None, None)
}

/// Watches what discovery reads, so a change to a target is known as it happens. One per
/// `Discovery`. See `cpython::watch`.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct TargetWatch {
    owner: u64,
    /// False for a view of a watch another owns (`Discovery.watch`): dropping it closes nothing.
    owned: bool,
}

#[pymethods]
impl TargetWatch {
    #[new]
    fn new() -> Self {
        TargetWatch {
            owner: watch::open(),
            owned: true,
        }
    }

    /// `resolve_targets`, which also watches everything each lookup read, in place of what it
    /// read last time.
    #[pyo3(signature = (targets, budget, coroutines=false))]
    fn resolve(
        &self,
        py: Python<'_>,
        targets: Vec<(String, String)>,
        budget: usize,
        coroutines: bool,
    ) -> Vec<LoadedTarget> {
        resolve(
            py,
            targets,
            budget,
            coroutines,
            Some(self.owner),
            None,
            None,
        )
    }

    /// Whether the last two `changes()` calls both said a change may have been missed although
    /// every watcher kind has a slot: watching is incomplete for another reason.
    fn degraded(&self) -> bool {
        guard::contain(|| watch::degraded(self.owner)).unwrap_or(true)
    }

    /// How many watcher callbacks CPython has made into this module, process-wide.
    #[staticmethod]
    fn notes() -> u64 {
        guard::contain(watch::notes).unwrap_or(0)
    }

    /// The targets something changed under since the last call, each once, or `None` when a
    /// change may have been missed and every target needs a look.
    fn changes(&self, py: Python<'_>) -> Option<Vec<(String, String)>> {
        guard::contain(|| watch::changes(py, self.owner)).unwrap_or(None)
    }

    /// Stops watching everything. Later looks through this watch record nothing.
    fn close(&self) {
        let _ = guard::contain(|| watch::close(self.owner));
    }

    /// Which watcher kinds this interpreter had no free slot for (`dict`, `type`, `function`,
    /// `sys.modules`), empty when everything is watched, or `None` before the first look.
    #[staticmethod]
    fn unwatched() -> Option<Vec<&'static str>> {
        guard::contain(watch::unwatched).unwrap_or(None)
    }

    /// `(targets, objects, names, key_slots, orphans_dropped)` this watch holds, or `None` once
    /// closed. `orphans_dropped` counts pending changes dropped at the orphan cap.
    fn stats(&self) -> Option<(usize, usize, usize, usize, u64)> {
        guard::contain(|| watch::stats(self.owner)).unwrap_or(None)
    }

    /// Stops watching for every target not listed.
    fn retain(&self, targets: Vec<(String, String)>) {
        // A fault leaves extra targets watched, which costs a look and misses nothing.
        let _ = guard::contain(|| watch::retain(self.owner, &targets));
    }
}

impl Drop for TargetWatch {
    fn drop(&mut self) {
        if self.owned {
            let _ = guard::contain(|| watch::close(self.owner));
        }
    }
}

pub(crate) fn resolve(
    py: Python<'_>,
    targets: Vec<(String, String)>,
    budget: usize,
    coroutines: bool,
    owner: Option<u64>,
    deadline: Option<std::time::Instant>,
    record_by: Option<std::time::Instant>,
) -> Vec<LoadedTarget> {
    let every = |state: &'static str, detail: &str| -> Vec<LoadedTarget> {
        targets
            .iter()
            .map(|_| LoadedTarget::without_facts(state, Some(detail.to_owned())))
            .collect()
    };
    let layout = match verified_layout(py) {
        Ok(layout) => layout,
        Err(LayoutRefusal::Interrupted) => {
            return every("deferred", "the adapter's layout check couldn't finish yet")
        }
        Err(LayoutRefusal::UnsupportedVersion | LayoutRefusal::ProbeFailed) => {
            return every(
                "unsupported",
                "this interpreter didn't pass the adapter's layout check",
            )
        }
    };
    let queries: Vec<Target<'_>> = targets
        .iter()
        .map(|(module, symbol)| Target { module, symbol })
        .collect();
    match guard::contain(|| {
        #[cfg(feature = "adapter-test-surface")]
        let began = std::time::Instant::now();
        let (lookups, read) = targets::resolve_recording(
            layout,
            py,
            &queries,
            budget,
            coroutines,
            owner.is_some(),
            deadline,
        );
        #[cfg(feature = "adapter-test-surface")]
        let looked = std::time::Instant::now();
        // No Python has run since the lookups, so every address they read is still live.
        // Recording stops at `record_by`: a target it didn't reach is deferred, since a lookup
        // nothing watches can't stand.
        let recorded = match owner {
            Some(owner) => watch::record(py, layout, owner, &targets, &read, record_by),
            None => lookups.len(),
        };
        #[cfg(feature = "adapter-test-surface")]
        {
            use std::sync::atomic::Ordering;
            let nanos = |d: std::time::Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
            LOOKUP_LONGEST_NS.fetch_max(nanos(looked - began), Ordering::Relaxed);
            RECORD_LONGEST_NS.fetch_max(nanos(looked.elapsed()), Ordering::Relaxed);
        }
        (lookups, recorded)
    }) {
        Ok((lookups, recorded)) => lookups
            .into_iter()
            .enumerate()
            .map(|(position, lookup)| {
                if position < recorded {
                    LoadedTarget::from(lookup)
                } else {
                    LoadedTarget::without_facts(
                        "deferred",
                        Some("the look ran out of time".to_owned()),
                    )
                }
            })
            .collect(),
        Err(_) => every("fault", "target discovery failed"),
    }
}

/// The longest lookup, and the longest recording of what it read, in one discovery look: for
/// measurements.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LOOKUP_LONGEST_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "adapter-test-surface")]
pub(crate) static RECORD_LONGEST_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Owned exact function only after another bounded native declaration/generation check.
#[pyfunction]
pub fn selected_function(
    py: Python<'_>,
    module: String,
    symbol: String,
    expected: (usize, u32),
) -> PyResult<Py<PyAny>> {
    guard::contain(|| {
        let layout = verified_layout(py)
            .map_err(|_| crate::boundary_plan::refusal("unsupported_capability"))?;
        let results = targets::resolve_with_coroutines(
            layout,
            py,
            &[Target {
                module: &module,
                symbol: &symbol,
            }],
            100_000,
            true,
        );
        if let Some(Lookup::Function(facts)) = results.first() {
            if facts.code == expected {
                // SAFETY: the pass obtained a live exact function under this GIL hold. No
                // Python ran between resolving it and incrementing its reference count.
                return Ok(unsafe {
                    Bound::from_borrowed_ptr(py, facts.function as *mut pyo3::ffi::PyObject)
                }
                .unbind());
            }
        }
        Err(crate::boundary_plan::refusal("code_changed"))
    })
    .unwrap_or_else(|_| Err(crate::boundary_plan::refusal("install_failed")))
}

/// A candidate version in a selection report.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct CandidateReport {
    index: usize,
    /// `selected`, `pending`, `incompatible` or `not_considered`.
    state: &'static str,
    code: Option<&'static str>,
    /// Prose for a person, never a contract.
    detail: Option<String>,
}

/// Which offered version of one Observation binds, and why the others don't.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct Selection {
    observation_id: String,
    /// `selected`, `pending`, `unavailable`, `stopped` or `no_offered_version`.
    outcome: &'static str,
    selected_index: Option<usize>,
    /// For `pending` and `unavailable`: `pending_import`, or the highest-priority version's
    /// reason: `parameter_not_found`, `source_required`, `source_code_mismatch`,
    /// `operation_ambiguous`, `unsupported_capability` or `install_failed`.
    code: Option<&'static str>,
    candidates: Vec<Py<CandidateReport>>,
    /// The selected version's target.
    target: Option<Py<LoadedTarget>>,
}

pub(crate) fn report_to_python(
    py: Python<'_>,
    observation_id: &str,
    report: &Report,
) -> PyResult<Selection> {
    let candidates = report
        .candidates
        .iter()
        .map(|candidate| {
            Py::new(
                py,
                CandidateReport {
                    index: candidate.index,
                    state: candidate.state.as_str(),
                    code: candidate.code,
                    detail: candidate.detail.clone(),
                },
            )
        })
        .collect::<PyResult<_>>()?;
    let target = match &report.target {
        Some(facts) => Some(Py::new(py, LoadedTarget::from_facts(facts))?),
        None => None,
    };
    Ok(Selection {
        observation_id: observation_id.to_owned(),
        outcome: report.outcome,
        selected_index: report.selected_index,
        code: report.code,
        candidates,
        target,
    })
}

/// What a copy of a definition given as Python objects may still take: values, and bytes of
/// strings (keys included). A normalized definition is at most `sil_core::MAX_DEFINITION_BYTES`
/// as compact JSON, where every value takes at least two bytes with its separator and every
/// string at least its own bytes: a copy that runs out of either can't be one.
pub(crate) struct Budget {
    values: usize,
    bytes: usize,
}

impl Budget {
    pub(crate) fn definition() -> Self {
        Self {
            values: sil_core::MAX_DEFINITION_BYTES / 2,
            bytes: sil_core::MAX_DEFINITION_BYTES,
        }
    }

    /// Takes `count` values, or `None` when fewer are left.
    fn take(&mut self, count: usize) -> Option<()> {
        self.values = self.values.checked_sub(count)?;
        Some(())
    }
}

/// Characters of a long `str` encoded at a time: at most 64 KiB of UTF-8.
const STR_CHUNK: usize = 16_384;

/// An exact `str` within `bytes` UTF-8 bytes, copied. Refused by its length in characters (each
/// at least one byte) before any of it is encoded; a long one is then encoded a chunk at a time,
/// offering the GIL between chunks, and refused as soon as its bytes pass the limit, so no more
/// than one chunk past it is ever encoded. A `str` subclass is refused: sizing it could run Python.
fn bounded_str(value: &Bound<'_, PyAny>, bytes: &mut usize, pacer: &mut Pacer) -> Option<String> {
    if !value.is_exact_instance_of::<PyString>() {
        return None;
    }
    let text = value.cast::<PyString>().ok()?;
    let length = text.len().ok()?;
    if length > *bytes {
        return None;
    }
    if length <= STR_CHUNK {
        let text = text.to_str().ok()?;
        *bytes = bytes.checked_sub(text.len())?;
        return Some(text.to_owned());
    }
    let py = value.py();
    let slice = py.get_type::<PySlice>();
    // At least a byte a character.
    let mut out = String::with_capacity(length);
    let mut start = 0;
    while start < length {
        pacer.pace_now(py);
        let end = start.saturating_add(STR_CHUNK).min(length);
        // The `slice` type called and an exact `str` sliced, both in C: no Python runs. (Not
        // `PySlice::new`, which leaks its bounds: `PySlice_New` doesn't take their references.)
        let part = value.get_item(slice.call1((start, end)).ok()?).ok()?;
        let part = part.cast::<PyString>().ok()?.to_str().ok()?;
        *bytes = bytes.checked_sub(part.len())?;
        out.push_str(part);
        start = end;
    }
    Some(out)
}

/// A definition passed as Python objects (`dict`, `list`, `tuple`, `str`, `int`, `float`,
/// `bool`, `None`), as JSON, within the limits the SIL parser sets on JSON text: containers nested
/// at most `sil_core::MAX_DEPTH` (64) deep and integers within signed 64 bits; and within `budget`.
/// Whoever reaches a value has already taken it from the budget: the root its caller, and each
/// container its items, all at once, before it collects them, so the items held across the copy's
/// nested containers never pass the budget. A dict's table, deleted entries included, is also
/// checked against the budget first, since collecting it scans them all; a dict subclass is
/// refused, as is any dict on an interpreter whose layout isn't verified. Each container is paced before its length is checked,
/// then checked and collected in one stretch, as another thread could resize it in a pause. Reads
/// them with the C API only, so no Python code runs. Any other type, a key that isn't an exact
/// `str`, a non-finite float or a `str` that is a subclass or has no UTF-8 form is malformed.
fn as_json(
    value: &Bound<'_, PyAny>,
    depth: usize,
    pacer: &mut Pacer,
    budget: &mut Budget,
) -> Option<serde_json::Value> {
    use serde_json::Value;
    let py = value.py();
    pacer.step(py);
    if value.is_none() {
        return Some(Value::Null);
    }
    if let Ok(flag) = value.cast::<PyBool>() {
        return Some(Value::Bool(flag.is_true()));
    }
    if let Ok(number) = value.cast::<PyInt>() {
        return number.extract::<i64>().ok().map(Value::from);
    }
    if let Ok(number) = value.cast::<PyFloat>() {
        return serde_json::Number::from_f64(number.value()).map(Value::Number);
    }
    if value.is_instance_of::<PyString>() {
        return bounded_str(value, &mut budget.bytes, pacer).map(Value::String);
    }
    if depth >= sil_core::MAX_DEPTH {
        return None;
    }
    pacer.pace_now(py);
    if let Ok(map) = value.cast::<PyDict>() {
        // Its table, deleted entries included, is what collecting it scans: a dict emptied of
        // millions of keys has a length of one. Refused if that is over the budget, or can't be
        // read (a dict subclass, or a layout not verified).
        let layout = verified_layout(py).ok()?;
        if crate::cpython::dict_scan_length(layout, map)? > budget.values {
            return None;
        }
        budget.take(map.len())?;
        let entries: Vec<(Bound<'_, PyAny>, Bound<'_, PyAny>)> = map.iter().collect();
        let mut out = serde_json::Map::new();
        for (key, item) in entries {
            let key = bounded_str(&key, &mut budget.bytes, pacer)?;
            out.insert(key, as_json(&item, depth.saturating_add(1), pacer, budget)?);
        }
        return Some(Value::Object(out));
    }
    let items: Vec<Bound<'_, PyAny>> = if let Ok(list) = value.cast::<PyList>() {
        budget.take(list.len())?;
        list.iter().collect()
    } else if let Ok(tuple) = value.cast::<PyTuple>() {
        budget.take(tuple.len())?;
        tuple.iter().collect()
    } else {
        return None;
    };
    items
        .iter()
        .map(|item| as_json(item, depth.saturating_add(1), pacer, budget))
        .collect::<Option<Vec<_>>>()
        .map(Value::Array)
}

/// One offered version as copied under the GIL, to read with it released.
pub(crate) enum Input {
    /// JSON text (`bytes` or `str`).
    Text(Vec<u8>),
    /// Python objects, already copied as JSON.
    Tree(serde_json::Value),
    Malformed,
}

/// Copies one offered version (a normalized definition as JSON `bytes` or `str`, or as the
/// Python objects JSON parses to) so it can be read with the GIL released.
pub(crate) fn snapshot(value: &Bound<'_, PyAny>, pacer: &mut Pacer) -> Input {
    // A batch of copies is paced, however small each is.
    pacer.pace_now(value.py());
    // Text over what the SIL parser reads is refused before it is copied.
    if let Ok(bytes) = value.cast::<PyBytes>() {
        let bytes = bytes.as_bytes();
        if bytes.len() > sil_core::MAX_PARSE_BYTES {
            return Input::Malformed;
        }
        return Input::Text(bytes.to_vec());
    }
    if value.is_instance_of::<PyString>() {
        let mut bytes = sil_core::MAX_PARSE_BYTES;
        return match bounded_str(value, &mut bytes, pacer) {
            Some(text) => Input::Text(text.into_bytes()),
            None => Input::Malformed,
        };
    }
    let mut budget = Budget::definition();
    match budget
        .take(1)
        .and_then(|()| as_json(value, 0, pacer, &mut budget))
    {
        Some(tree) => Input::Tree(tree),
        None => Input::Malformed,
    }
}

/// Reads offered versions with the GIL released: JSON text with the SIL parser (as the
/// compiler reads it), then what each needs. Anything that isn't a normalized definition is
/// malformed.
pub(crate) fn read_versions(py: Python<'_>, inputs: Vec<Input>) -> Vec<Offered> {
    py.detach(move || {
        inputs
            .into_iter()
            .map(|input| {
                guard::contain(|| {
                    let tree = match input {
                        Input::Text(text) => selection::from_sil(&sil_core::parse(&text).ok()?),
                        Input::Tree(tree) => tree,
                        Input::Malformed => return None,
                    };
                    selection::requirements(&tree).ok()
                })
                .ok()
                .flatten()
                .map(Arc::new)
                .ok_or(Unreadable)
            })
            .collect()
    })
}

/// One offered version, read as `read_versions` reads it.
pub(crate) fn offered_version(value: &Bound<'_, PyAny>) -> Offered {
    let input = snapshot(value, &mut Pacer::new());
    read_versions(value.py(), vec![input])
        .pop()
        .unwrap_or(Err(Unreadable))
}

/// A prover that asks `struct_sdk_native.source_proof.prove_target` (or a stand-in): `None`
/// is proved, a string is a refusal, and an `Exception` is transient. Anything else raised,
/// such as `KeyboardInterrupt` or `SystemExit`, belongs to the host: the proof counts as
/// transient, and `raise` hands it back once selection is done.
pub(crate) struct PyProver {
    prove: Option<Py<PyAny>>,
    host: Option<PyErr>,
}

impl PyProver {
    pub(crate) fn new(prove: Option<Bound<'_, PyAny>>) -> Self {
        Self {
            prove: prove.map(Bound::unbind),
            host: None,
        }
    }

    /// Raises what the host raised during a proof, if anything.
    pub(crate) fn raise(&mut self) -> PyResult<()> {
        match self.host.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn transient(&mut self, py: Python<'_>, error: PyErr) -> Proof {
        if !error.is_instance_of::<PyException>(py) && self.host.is_none() {
            self.host = Some(error);
        }
        Proof::Transient
    }
}

impl Prover for PyProver {
    fn prove(&mut self, module: &str, symbol: &str, code: (usize, u32), at: &str) -> Proof {
        Python::attach(|py| {
            let prove = match &self.prove {
                Some(prove) => prove.bind(py).clone(),
                None => match py
                    .import("struct_sdk_native.source_proof")
                    .and_then(|module| module.getattr("prove_target"))
                {
                    Ok(prove) => prove,
                    Err(error) => return self.transient(py, error),
                },
            };
            match prove.call1((module, symbol, code, at)) {
                Ok(answer) if answer.is_none() => Proof::Proved,
                Ok(answer) => match answer.extract::<String>() {
                    Ok(reason) => Proof::Refused(reason),
                    Err(_) => Proof::Transient,
                },
                Err(error) => self.transient(py, error),
            }
        })
    }
}

/// How long after a live look starts its recording stops, leaving room in the 1 ms hold budget
/// (`installer.rs:BUDGET`) for the target recording when it passes and the look's own setup.
const RECORD_BY: std::time::Duration = std::time::Duration::from_micros(900);

/// Looks at loaded code through `resolve`, watching what it read with `owner`, if any.
pub(crate) struct LiveLook<'py> {
    pub(crate) py: Python<'py>,
    pub(crate) owner: Option<u64>,
    pacer: Pacer,
}

impl Look for LiveLook<'_> {
    fn resolve(&mut self, targets: &[Name], budget: usize) -> Vec<Looked> {
        // A look stops before the next module once it has held the GIL for `LOOK_TIME`, so one
        // whose targets cost more than the last look's did can't run long, and recording what it
        // read stops before the hold budget runs out; what either didn't reach is looked at again
        // in this pass.
        let started = std::time::Instant::now();
        let deadline = started
            .checked_add(crate::discovery_state::LOOK_TIME)
            .unwrap_or(started);
        let record_by = started.checked_add(RECORD_BY).unwrap_or(started);
        resolve(
            self.py,
            targets.to_vec(),
            budget,
            true,
            self.owner,
            Some(deadline),
            Some(record_by),
        )
        .iter()
        .zip(targets)
        .map(|(loaded, (module, _))| loaded.looked(module))
        .collect()
    }

    fn changes(&mut self) -> Option<Vec<Name>> {
        match self.owner {
            Some(owner) => guard::contain(|| watch::changes(self.py, owner)).unwrap_or(None),
            None => Some(Vec::new()),
        }
    }

    fn forget(&mut self, gone: &[Name]) {
        if let Some(owner) = self.owner {
            // A fault leaves extra targets watched, which costs a look and misses nothing.
            let (py, pacer) = (self.py, &mut self.pacer);
            let _ = guard::contain(|| watch::forget_paced(owner, gone, &mut || pacer.pace_now(py)));
        }
    }

    fn pause(&mut self) {
        // Another look follows: the GIL is taken back first unless a whole look still fits.
        self.pacer.make_room(self.py, RECORD_BY);
    }

    fn pace(&mut self) {
        self.pacer.step(self.py);
    }

    fn offer_if_due(&mut self) {
        // The first look starts with the GIL just taken back unless a whole look still fits.
        self.pacer.make_room(self.py, RECORD_BY);
    }

    fn expect(&mut self, targets: usize) {
        if let Some(owner) = self.owner {
            let _ = guard::contain(|| watch::reserve(owner, targets));
        }
    }
}

/// Discovery's state with the watch it is told about changes through: one per controller (in the
/// `Installer`), or one per `Discovery` for tests and scripts.
pub(crate) struct Watching {
    pub(crate) state: discovery_state::Discovery,
    owner: u64,
}

impl Default for Watching {
    fn default() -> Self {
        Self::new(discovery_state::Discovery::default())
    }
}

impl Watching {
    pub(crate) fn new(state: discovery_state::Discovery) -> Self {
        Self {
            state,
            owner: watch::open(),
        }
    }

    /// Each target's selected code, if it is still exactly `expected`, from the functions the
    /// watch holds for it (`watch::selected_codes`), with no name looked up; `None` where not.
    pub(crate) fn selected_codes(
        &self,
        py: Python<'_>,
        targets: &[(&watch::Name, (usize, u32))],
    ) -> Vec<Option<Py<PyAny>>> {
        guard::contain(|| watch::selected_codes(py, self.owner, targets))
            .unwrap_or_else(|_| targets.iter().map(|_| None).collect())
    }

    /// The watch's owner, for `close_watch`.
    pub(crate) fn owner(&self) -> u64 {
        self.owner
    }

    /// A watch closed from elsewhere (`close_watch` at shutdown) closes discovery too, as
    /// `close` would: nothing more is watched or swept.
    pub(crate) fn follow_close(&mut self) {
        if !self.state.closed() && !guard::contain(|| watch::is_open(self.owner)).unwrap_or(true) {
            self.state.close();
        }
    }

    pub(crate) fn look<'py>(&self, py: Python<'py>) -> LiveLook<'py> {
        self.look_paced(py, Pacer::new())
    }

    /// A look that goes on pacing from `pacer`: the GIL held since its last offer counts.
    fn look_paced<'py>(&self, py: Python<'py>, pacer: Pacer) -> LiveLook<'py> {
        LiveLook {
            py,
            owner: (!self.state.closed()).then_some(self.owner),
            pacer,
        }
    }

    /// Whether a pass could now find something its last didn't. True after a fault.
    pub(crate) fn changed(&mut self, py: Python<'_>) -> bool {
        self.follow_close();
        let mut look = self.look(py);
        let state = &mut self.state;
        guard::contain(|| state.changed(&mut look)).unwrap_or(true)
    }

    /// `Discovery.refresh`; `None` when the pass failed. Paces on from `pacer`, and hands back
    /// where it left off.
    pub(crate) fn refresh<V>(
        &mut self,
        py: Python<'_>,
        keep: &OrderedMap<Name, V>,
        new: Option<&[Name]>,
        pacer: &mut Pacer,
    ) -> Option<Vec<Name>> {
        self.follow_close();
        let mut look = self.look_paced(py, *pacer);
        let state = &mut self.state;
        let changed = match guard::contain(|| state.refresh(&mut look, keep, new)) {
            Ok(changed) => Some(changed),
            Err(_) => {
                let _ = guard::contain(|| self.state.failed(&mut look, keep));
                None
            }
        };
        *pacer = look.pacer;
        changed
    }

    /// The watcher kinds CPython had no free slot for, empty when everything is watched, or
    /// `None` before the first look. `["incomplete"]` when every kind has a slot but the last two
    /// looks for changes both said one may have been missed.
    pub(crate) fn unwatched(&self) -> Option<Vec<&'static str>> {
        if self.state.closed() {
            return None;
        }
        let kinds = guard::contain(watch::unwatched).unwrap_or(None)?;
        if kinds.is_empty() && guard::contain(|| watch::degraded(self.owner)).unwrap_or(false) {
            return Some(vec!["incomplete"]);
        }
        Some(kinds)
    }

    /// Stops watching and keeps nothing loaded alive.
    pub(crate) fn close(&mut self) {
        self.state.close();
        let _ = guard::contain(|| watch::close(self.owner));
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = guard::contain(|| watch::close(self.owner));
    }
}

/// Offered Observations from Python: `(id, enabled, versions)` each, versions as normalized
/// definition JSON.
fn offered_from(offered: &Bound<'_, PyAny>) -> PyResult<Vec<(String, bool, Vec<Offered>)>> {
    let mut pacer = Pacer::new();
    let mut observations = Vec::new();
    let mut inputs = Vec::new();
    for item in offered.try_iter()? {
        let item = item?;
        let tuple = item.cast::<PyTuple>()?;
        let identifier: String = tuple.get_item(0)?.extract()?;
        let enabled: bool = tuple.get_item(1)?.extract()?;
        let mut count = 0_usize;
        for version in tuple.get_item(2)?.try_iter()? {
            inputs.push(snapshot(&version?, &mut pacer));
            count = count.saturating_add(1);
        }
        observations.push((identifier, enabled, count));
    }
    // Every version read in one stretch with the GIL released.
    let mut read = read_versions(offered.py(), inputs).into_iter();
    Ok(observations
        .into_iter()
        .map(|(identifier, enabled, count)| {
            (identifier, enabled, read.by_ref().take(count).collect())
        })
        .collect())
}

fn names_from(targets: &Bound<'_, PyAny>) -> PyResult<OrderedSet<Name>> {
    let mut set = OrderedSet::default();
    for target in targets.try_iter()? {
        set.add(target?.extract::<Name>()?);
    }
    Ok(set)
}

/// Finds offered targets among loaded modules, a budgeted pass at a time, and selects: the same
/// state the SDK controller's `Installer` keeps, for tests and scripts. Call `run` once, or
/// `refresh` then `select_all` each pass, and ask `changed` whether a pass could find something
/// new. Nothing raises but a malformed argument.
#[pyclass(module = "struct_sdk_native._native")]
pub struct Discovery {
    inner: Watching,
    /// With `record_looks`, every target each native look was asked about, until `looks()`.
    looks: Option<Vec<Vec<Name>>>,
}

/// A look that also records what it was asked about.
struct Recording<'a, 'py> {
    inner: LiveLook<'py>,
    log: Option<&'a mut Vec<Vec<Name>>>,
}

impl Look for Recording<'_, '_> {
    fn resolve(&mut self, targets: &[Name], budget: usize) -> Vec<Looked> {
        if let Some(log) = self.log.as_deref_mut() {
            log.push(targets.to_vec());
        }
        self.inner.resolve(targets, budget)
    }
    fn changes(&mut self) -> Option<Vec<Name>> {
        self.inner.changes()
    }
    fn forget(&mut self, gone: &[Name]) {
        self.inner.forget(gone);
    }
    fn pause(&mut self) {
        self.inner.pause();
    }
    fn pace(&mut self) {
        self.inner.pace();
    }
    fn offer_if_due(&mut self) {
        self.inner.offer_if_due();
    }
}

#[pymethods]
impl Discovery {
    #[new]
    #[pyo3(signature = (budget=discovery_state::DEFAULT_BUDGET, chunk=discovery_state::DEFAULT_CHUNK,
        slice_size=discovery_state::DEFAULT_SLICE, record_looks=false))]
    fn new(budget: usize, chunk: usize, slice_size: usize, record_looks: bool) -> Self {
        Self {
            inner: Watching::new(discovery_state::Discovery::new(budget, chunk, slice_size)),
            looks: record_looks.then(Vec::new),
        }
    }

    /// With `record_looks`, the targets each native look was asked about since the last call,
    /// oldest first; empty otherwise.
    fn looks(&mut self) -> Vec<Vec<Name>> {
        self.looks.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// What the last looks found at `module`.`symbol`, or `None` if nothing is known there.
    fn facts(&self, module: &str, symbol: &str) -> Option<LoadedTarget> {
        self.inner
            .state
            .known(module, symbol)
            .map(LoadedTarget::from_facts)
    }

    /// The watch this discovery is told about changes through, as a `TargetWatch` that closes
    /// nothing when dropped; `None` once closed.
    #[getter]
    fn watch(&self) -> Option<TargetWatch> {
        let open = guard::contain(|| watch::is_open(self.inner.owner())).unwrap_or(false);
        (open && !self.inner.state.closed()).then(|| TargetWatch {
            owner: self.inner.owner(),
            owned: false,
        })
    }

    /// Select a version for each `(id, enabled, versions)`, in order, looking first at the
    /// targets they offer. `prove(module, symbol, code_generation, at_json)` proves interior
    /// points (`source_proof.prove_target` by default).
    #[pyo3(signature = (offered, prove=None))]
    fn run(
        &mut self,
        py: Python<'_>,
        offered: &Bound<'_, PyAny>,
        prove: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Vec<Selection>> {
        let offered = offered_from(offered)?;
        let observations: Vec<OfferedObservation<'_>> = offered
            .iter()
            .map(|(_, enabled, versions)| OfferedObservation {
                enabled: *enabled,
                versions,
            })
            .collect();
        let mut prover = PyProver::new(prove);
        self.inner.follow_close();
        let mut look = Recording {
            inner: self.inner.look(py),
            log: self.looks.as_mut(),
        };
        let state = &mut self.inner.state;
        let reports = guard::contain(|| state.run(&mut look, &observations, &mut prover))
            .unwrap_or_else(|_| observations.iter().map(|_| selection::failed()).collect());
        prover.raise()?;
        offered
            .iter()
            .zip(&reports)
            .map(|((identifier, _, _), report)| report_to_python(py, identifier, report))
            .collect()
    }

    /// Whether `run` could now find something its last pass didn't, cheaply.
    fn changed(&mut self, py: Python<'_>) -> bool {
        self.inner.follow_close();
        let mut look = Recording {
            inner: self.inner.look(py),
            log: self.looks.as_mut(),
        };
        let state = &mut self.inner.state;
        guard::contain(|| state.changed(&mut look)).unwrap_or(true)
    }

    /// Bring what is known about `keep`, every target still offered, up to date; the targets
    /// whose facts changed, or `None` if the pass failed.
    #[pyo3(signature = (keep, new=None))]
    fn refresh(
        &mut self,
        py: Python<'_>,
        keep: &Bound<'_, PyAny>,
        new: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Option<Vec<Name>>> {
        let keep = names_from(keep)?;
        let new: Option<Vec<Name>> = match new {
            Some(new) => Some(names_from(new)?.keys().cloned().collect()),
            None => None,
        };
        self.inner.follow_close();
        let mut look = Recording {
            inner: self.inner.look(py),
            log: self.looks.as_mut(),
        };
        let state = &mut self.inner.state;
        match guard::contain(|| state.refresh(&mut look, &keep, new.as_deref())) {
            Ok(changed) => Ok(Some(changed)),
            Err(_) => {
                let _ = guard::contain(|| self.inner.state.failed(&mut look, &keep));
                Ok(None)
            }
        }
    }

    /// Select from what the last looks found, looking at nothing: the reports, and the
    /// positions whose selection learned nothing lasting.
    #[pyo3(signature = (offered, prove=None))]
    fn select_all(
        &mut self,
        py: Python<'_>,
        offered: &Bound<'_, PyAny>,
        prove: Option<Bound<'_, PyAny>>,
    ) -> PyResult<(Vec<Selection>, Vec<usize>)> {
        let offered = offered_from(offered)?;
        let mut prover = PyProver::new(prove);
        let mut selections = Vec::with_capacity(offered.len());
        let mut transient = Vec::new();
        for (position, (identifier, enabled, versions)) in offered.iter().enumerate() {
            let observation = OfferedObservation {
                enabled: *enabled,
                versions,
            };
            let state = &self.inner.state;
            let (report, moved) = guard::contain(|| state.select(&observation, &mut prover))
                .unwrap_or_else(|_| (selection::failed(), true));
            if moved {
                transient.push(position);
            }
            match report_to_python(py, identifier, &report) {
                Ok(selection) => selections.push(selection),
                // What the host raised in a proof comes first.
                Err(error) => {
                    prover.raise()?;
                    return Err(error);
                }
            }
        }
        prover.raise()?;
        Ok((selections, transient))
    }

    /// Count one pass's selections toward the retry schedule, once per pass.
    fn record_pass(&mut self, transient: bool) {
        self.inner.state.record_pass(transient);
    }

    /// What discovery found at these targets proved stale: the next pass looks again.
    fn invalidate(&mut self, targets: &Bound<'_, PyAny>) -> PyResult<()> {
        let targets = names_from(targets)?;
        self.inner.state.invalidate(targets.keys().cloned());
        Ok(())
    }

    /// Stops watching; later passes record nothing.
    fn close(&mut self) {
        self.inner.close();
    }

    #[getter]
    fn retrying_slowly(&self) -> bool {
        self.inner.state.retrying_slowly()
    }

    #[getter]
    fn slow_retries(&self) -> u64 {
        self.inner.state.slow_retries
    }

    /// Targets looked at in loaded code since this discovery began.
    #[getter]
    fn targets_looked(&self) -> u64 {
        self.inner.state.looked
    }

    #[getter]
    fn unwatched<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        self.inner
            .unwatched()
            .map(|kinds| PyTuple::new(py, kinds))
            .transpose()
    }
}

/// Choose the first of `definitions` (normalized definition JSON, highest priority first) that
/// binds. `facts(module, symbol)` returns a `LoadedTarget` standing in for loaded code; without
/// it, the loaded modules are looked at now, watching nothing. `prove` as for `Discovery.run`.
#[pyfunction]
#[pyo3(signature = (definitions, *, enabled=true, facts=None, prove=None, observation_id=""))]
pub fn select_versions(
    py: Python<'_>,
    definitions: &Bound<'_, PyAny>,
    enabled: bool,
    facts: Option<Bound<'_, PyAny>>,
    prove: Option<Bound<'_, PyAny>>,
    observation_id: &str,
) -> PyResult<Selection> {
    let mut pacer = Pacer::new();
    let mut inputs = Vec::new();
    for definition in definitions.try_iter()? {
        inputs.push(snapshot(&definition?, &mut pacer));
    }
    let versions = read_versions(py, inputs);
    // What the host raised in `facts` that isn't an `Exception` (`KeyboardInterrupt`,
    // `SystemExit`): the target counts as a fault, and the error is raised once selection is done.
    let host: RefCell<Option<PyErr>> = RefCell::new(None);
    let lookup = |module: &str, symbol: &str| -> Facts {
        let loaded = match &facts {
            Some(facts) => match facts.call1((module, symbol)).and_then(|found| {
                found
                    .cast_into::<LoadedTarget>()
                    .map(|found| found.get().clone())
                    .map_err(PyErr::from)
            }) {
                Ok(loaded) => loaded,
                Err(error) => {
                    if !error.is_instance_of::<PyException>(py) {
                        host.borrow_mut().get_or_insert(error);
                    }
                    LoadedTarget::without_facts(
                        "fault",
                        Some("the facts couldn't be read".to_owned()),
                    )
                }
            },
            None => resolve(
                py,
                vec![(module.to_owned(), symbol.to_owned())],
                discovery_state::DEFAULT_BUDGET,
                true,
                None,
                None,
                None,
            )
            .into_iter()
            .next()
            .unwrap_or_else(|| LoadedTarget::without_facts("fault", None)),
        };
        match loaded.looked(module) {
            Looked::Facts(facts) => facts,
            Looked::Deferred(detail) => Facts::without(State::Pending, detail),
        }
    };
    let mut prover = PyProver::new(prove);
    let mut moved = Vec::new();
    let report =
        guard::contain(|| selection::select(enabled, &versions, lookup, &mut prover, &mut moved))
            .unwrap_or_else(|_| selection::failed());
    if let Some(error) = host.into_inner() {
        return Err(error);
    }
    prover.raise()?;
    report_to_python(py, observation_id, &report)
}

/// What a normalized definition (JSON) needs from loaded code: `(module, symbol, points,
/// arguments, locals)`, the last three sorted. `ValueError` if it isn't one.
#[pyfunction]
#[allow(clippy::type_complexity)]
pub fn definition_requirements(
    definition: &Bound<'_, PyAny>,
) -> PyResult<(String, String, Vec<String>, Vec<String>, Vec<String>)> {
    match offered_version(definition) {
        Ok(version) => {
            let needs = &version.needs;
            Ok((
                needs.module.clone(),
                needs.symbol.clone(),
                needs.points.iter().cloned().collect(),
                needs.arguments.iter().cloned().collect(),
                needs.locals.iter().cloned().collect(),
            ))
        }
        Err(_) => Err(PyValueError::new_err("malformed_definition")),
    }
}

/// Stops the watch `owner` names (an `Installer`'s `watch_owner`) watching anything and keeps
/// nothing loaded alive. Callable from any thread at any time, as shutdown needs while the
/// controller may still be in a pass: a closed watch records nothing.
#[pyfunction]
pub fn close_watch(owner: u64) {
    let _ = guard::contain(|| watch::close(owner));
}

/// `(targets, objects, names, key_slots, orphans_dropped)` the watch `owner` names holds, or
/// `None` once it is closed (see `TargetWatch.stats`).
#[pyfunction]
pub fn watch_stats(owner: u64) -> Option<(usize, usize, usize, usize, u64)> {
    guard::contain(|| watch::stats(owner)).unwrap_or(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(value: &Bound<'_, PyAny>, budget: &mut Budget) -> Option<serde_json::Value> {
        budget.take(1)?;
        as_json(value, 0, &mut Pacer::new(), budget)
    }

    /// A container takes its items from the budget before it collects them: a list that holds
    /// itself is refused the second time round, by the budget, long before the depth limit.
    #[test]
    fn a_container_takes_its_items_before_collecting_them() {
        Python::initialize();
        Python::attach(|py| {
            let itself = py
                .eval(
                    c"(lambda l: (l.__setitem__(0, l), l)[1])([0] * 16000)",
                    None,
                    None,
                )
                .expect("a list that holds itself");
            let mut budget = Budget::definition();
            assert!(copy(&itself, &mut budget).is_none());
            // The root, then its 16,000 items; the second take of 16,000 found too few.
            assert_eq!(
                budget.values,
                sil_core::MAX_DEFINITION_BYTES / 2 - 1 - 16_000
            );
            // Items cost their container's take and nothing more.
            let nested = py
                .eval(c"[[0] * 9000, [0] * 7000]", None, None)
                .expect("lists");
            let mut budget = Budget::definition();
            assert!(copy(&nested, &mut budget).is_some());
            assert_eq!(
                budget.values,
                sil_core::MAX_DEFINITION_BYTES / 2 - 1 - 2 - 16_000
            );
        });
    }

    /// A long `str` is copied exactly across its chunks' edges; one with no UTF-8 form, or over
    /// its limit, is refused, and encoding stops within a chunk of the limit.
    #[test]
    fn a_long_str_is_copied_a_chunk_at_a_time() {
        Python::initialize();
        Python::attach(|py| {
            let text: String = (0..50_000_u32)
                .map(|i| ['a', '\u{e9}', '\u{20ac}', '\u{1f600}'][(i % 4) as usize])
                .collect();
            let value = PyString::new(py, &text).into_any();
            let mut bytes = usize::MAX;
            let copied = bounded_str(&value, &mut bytes, &mut Pacer::new());
            assert_eq!(copied.as_deref(), Some(text.as_str()));
            assert_eq!(bytes, usize::MAX - text.len());

            let lone = py
                .eval(c"'x' * 20000 + chr(0xd800)", None, None)
                .expect("a lone surrogate");
            let mut bytes = usize::MAX;
            assert!(bounded_str(&lone, &mut bytes, &mut Pacer::new()).is_none());

            // 300,000 four-byte characters against 1 MiB: refused once the chunks pass it.
            let wide = py.eval(c"chr(0x1f600) * 300000", None, None).expect("wide");
            let mut bytes = 1024 * 1024;
            assert!(bounded_str(&wide, &mut bytes, &mut Pacer::new()).is_none());
            // The chunks before the one that passed it were taken; that one never was.
            assert!(bytes < STR_CHUNK * 4);
        });
    }
}
