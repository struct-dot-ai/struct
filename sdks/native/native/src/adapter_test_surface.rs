//! Lets the Python tests drive real reads through the real core against real objects. Only built
//! with the `adapter-test-surface` feature, so no published wheel contains it.

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyString, PyTuple};
use pyo3::wrap_pyfunction;
use struct_capture_core::{
    Evaluator, ExceptionField, FieldId, FieldPlan, FieldValue, ObjectAccess, ObjectRoot, Presence,
    ReadExpr, ReadId, ReadLimits, ReadPath, Root, RootLookup, SafeValue, ScalarType, Step,
    TriggerInputs, TriggerPlan, TriggerScratch,
};

use crate::cpython::identity::{self, FrameRef, PreparedLocal, WeakHandle};
use crate::cpython::layout::{storage_kind, StorageKind};
use crate::cpython::text::encoded_bytes_after_read;
use crate::cpython::{guard, verified_layout, Borrowed, TriggerAccess};

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(_adapter_read, module)?)?;
    module.add_function(wrap_pyfunction!(_watch_inject_loss, module)?)?;
    module.add_function(wrap_pyfunction!(_watch_set_orphan_cap, module)?)?;
    module.add_function(wrap_pyfunction!(_watch_name_lookups, module)?)?;
    module.add_function(wrap_pyfunction!(_watch_free_list_growths, module)?)?;
    module.add_function(wrap_pyfunction!(_installer_slices, module)?)?;
    module.add_function(wrap_pyfunction!(_installer_counts, module)?)?;
    module.add_function(wrap_pyfunction!(_lifecycle_lookups, module)?)?;
    module.add_function(wrap_pyfunction!(_installer_fail_discovery, module)?)?;
    module.add_function(wrap_pyfunction!(_installer_layout_batch, module)?)?;
    module.add_function(wrap_pyfunction!(_installer_binding_limits, module)?)?;
    module.add_function(wrap_pyfunction!(_discovery_look_stats, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_instance_storage, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_frame_identity, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_frame_owner, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_code_facts, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_contain_panic, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_uncontained_panic, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_pending_error_survives, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_weak_refused, module)?)?;
    module.add_function(wrap_pyfunction!(
        _adapter_layout_check_keeps_pending_error,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(_adapter_encode_probe, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_event_id_fail_fills, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_events_panic, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_fork_generation, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_fork_repaired, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_set_fork_guarded, module)?)?;
    module.add_function(wrap_pyfunction!(_adapter_decode_observation_batch, module)?)?;
    module.add_class::<WeakProbe>()?;
    module.add_class::<crate::event_queue::PyEventBatch>()?;
    module.add_class::<crate::event_queue::PyHealthBatch>()?;
    Ok(())
}

fn scalar_type(name: &str) -> PyResult<ScalarType> {
    match name {
        "bool" => Ok(ScalarType::Bool),
        "int" => Ok(ScalarType::Int),
        "float" => Ok(ScalarType::Float),
        "str" => Ok(ScalarType::String),
        other => Err(PyValueError::new_err(format!("unknown type {other}"))),
    }
}

fn exception_field(name: &str) -> Option<ExceptionField> {
    match name {
        "exception.type" => Some(ExceptionField::Type),
        "exception.is_cancellation" => Some(ExceptionField::IsCancellation),
        "exception.message" => Some(ExceptionField::Message),
        "exception.stacktrace" => Some(ExceptionField::Stacktrace),
        _ => None,
    }
}

fn steps(raw: Vec<(String, String)>) -> PyResult<Box<[Step]>> {
    raw.into_iter()
        .map(|(kind, name)| match kind.as_str() {
            "key" => Ok(Step::Key(name.into_boxed_str())),
            "field" => Ok(Step::Stored(name.into_boxed_str())),
            other => Err(PyValueError::new_err(format!("unknown step {other}"))),
        })
        .collect()
}

fn presence_name(presence: Presence) -> &'static str {
    match presence {
        Presence::Present => "present",
        Presence::Absent => "absent",
        Presence::Unknown => "unknown",
    }
}

fn to_python(py: Python<'_>, value: &SafeValue) -> PyResult<Py<PyAny>> {
    Ok(match value {
        SafeValue::Bool(value) => value.into_pyobject(py)?.to_owned().into_any().unbind(),
        SafeValue::Int(value) => value.into_pyobject(py)?.into_any().unbind(),
        SafeValue::Float(value) => value.get().into_pyobject(py)?.into_any().unbind(),
        SafeValue::Str(value) => value.as_ref().into_pyobject(py)?.into_any().unbind(),
    })
}

fn outcome(
    py: Python<'_>,
    field: &FieldValue,
    faults: u32,
) -> PyResult<(Option<Py<PyAny>>, &'static str, &'static str, u32)> {
    let value = field
        .value()
        .map(|value| to_python(py, value))
        .transpose()?;
    let state = field.issue().map_or("valid", |issue| issue.as_str());
    Ok((value, state, presence_name(field.presence()), faults))
}

/// Reads one path as a real observation would, from the Python frame that called this function.
/// `root` is `local:<name>`, `result` or `exception.<field>`. `options` may hold `result`,
/// `exception`, `max_entries` and `max_string_bytes`. A `result` entry means a result exists, even
/// when it is `None`. Returns `(value, state, presence, faults)`.
#[pyfunction]
fn _adapter_read(
    py: Python<'_>,
    root: &str,
    path: Vec<(String, String)>,
    declared: &str,
    options: &Bound<'_, PyDict>,
) -> PyResult<(Option<Py<PyAny>>, &'static str, &'static str, u32)> {
    let layout = verified_layout(py).map_err(|refusal| {
        PyRuntimeError::new_err(format!("adapter refused this interpreter: {refusal:?}"))
    })?;
    let result = options.get_item("result")?;
    let exception = options.get_item("exception")?;
    let max_entries = options.get_item("max_entries")?;
    let max_string_bytes = options.get_item("max_string_bytes")?;
    let ty = scalar_type(declared)?;
    let mut limits = ReadLimits::default();
    if let Some(max_entries) = max_entries {
        limits.max_dict_entries = max_entries.extract()?;
    }
    if let Some(max_string_bytes) = max_string_bytes {
        limits.max_string_bytes = max_string_bytes.extract()?;
    }

    let frame = FrameRef::current(py);
    let binding_code = options.get_item("binding_code")?;
    let mut prepared: Vec<PreparedLocal> = Vec::new();
    let read_root = if let Some(name) = root.strip_prefix("local:") {
        let code = match &binding_code {
            // SAFETY: `binding_code` holds a strong reference across this call.
            Some(code) => unsafe { Borrowed::new(code.as_ptr()) },
            None => frame.and_then(FrameRef::code),
        }
        .ok_or_else(|| PyRuntimeError::new_err("no running frame"))?;
        let local = identity::prepare_locals(layout, code, &[name])
            .ok_or_else(|| PyValueError::new_err("not a function's code"))?
            .pop()
            .flatten()
            .ok_or_else(|| PyValueError::new_err(format!("no local named {name}")))?;
        prepared.push(local);
        Root::Binding(0)
    } else if root == "result" {
        Root::Result
    } else if let Some(field) = exception_field(root) {
        Root::Exception(field)
    } else {
        return Err(PyValueError::new_err(format!("unknown root {root}")));
    };

    let plan = TriggerPlan::new(
        vec![ReadPath {
            root: read_root,
            steps: steps(path)?,
        }],
        vec![FieldPlan {
            read: ReadExpr::Path(ReadId(0)),
            ty,
        }],
        None,
        vec![],
        &limits,
    )
    .map_err(|error| PyValueError::new_err(format!("{error:?}")))?;

    // SAFETY: `result` and `exception` are strong references held across the read. The
    // GIL is held and nothing between here and the end of this block runs Python.
    let (field, faults) = unsafe {
        let result = result
            .as_ref()
            .and_then(|result| Borrowed::new(result.as_ptr()));
        let raised = exception
            .as_ref()
            .and_then(|raised| Borrowed::new(raised.as_ptr()));
        let mut access = TriggerAccess::new(py, layout, frame, &prepared, result, raised);
        let mut scratch = TriggerScratch::default();
        let mut evaluator = Evaluator::new(
            &plan,
            &mut access,
            TriggerInputs::default(),
            &limits,
            &mut scratch,
        );
        let field = evaluator.field(FieldId(0)).clone();
        (field, evaluator.faults())
    };
    outcome(py, &field, faults)
}

/// `values`, `dict`, `nothing` or `unverified`: where the instance keeps attributes right now, so
/// a test can prove a read didn't build a dict.
#[pyfunction]
fn _adapter_instance_storage(py: Python<'_>, object: &Bound<'_, PyAny>) -> PyResult<&'static str> {
    let layout =
        verified_layout(py).map_err(|refusal| PyRuntimeError::new_err(format!("{refusal:?}")))?;
    // SAFETY: the argument outlives this call, the GIL is held and no Python runs.
    let kind = unsafe { Borrowed::new(object.as_ptr()) }.map(|view| storage_kind(layout, view));
    Ok(match kind {
        Some(StorageKind::Values) => "values",
        Some(StorageKind::Dict) => "dict",
        Some(StorageKind::Nothing) => "nothing",
        Some(StorageKind::Unverified) | None => "unverified",
    })
}

/// How far encoding a string got before it stopped.
#[pyfunction]
fn _adapter_encode_probe(
    text: &Bound<'_, PyString>,
    max_bytes: usize,
) -> PyResult<(&'static str, usize)> {
    if !text.is_exact_instance_of::<PyString>() {
        return Err(PyValueError::new_err("expected an exact str"));
    }
    // SAFETY: the argument outlives this call, the GIL is held and no Python runs.
    unsafe { Borrowed::new(text.as_ptr()) }
        .map(|view| encoded_bytes_after_read(view, max_bytes))
        .ok_or_else(|| PyRuntimeError::new_err("null object"))
}

/// Make every draw from the OS random source fail (or work again): no compact stream ID or batch
/// seed.
#[pyfunction]
fn _adapter_event_id_fail_fills(fail: bool) {
    crate::event_id::fail_fills(fail);
}

/// Rebuild OTLP from a compact Observation batch with the shared codec, as the consumer does. Takes
/// the batch's bytes (after gzip) and the encoding definitions the receiver knows, as JSON.
/// Returns the encoded `ExportLogsServiceRequest`, the record count, the stream ID and the
/// sequence. An unknown definition, like any other refusal, raises `ValueError`.
#[pyfunction]
fn _adapter_decode_observation_batch<'py>(
    py: Python<'py>,
    batch: &[u8],
    definitions: Vec<Vec<u8>>,
) -> PyResult<(Bound<'py, PyBytes>, usize, Bound<'py, PyBytes>, u64)> {
    crate::event_decode::decode_observation_batch(py, batch, definitions)
}

/// Act as if the `pthread_atfork` registration had failed (`false`) or succeeded (`true`).
#[pyfunction]
fn _adapter_set_fork_guarded(guarded: bool) {
    crate::fork::set_guarded(guarded);
}

/// This process's fork generation (`crate::fork`), for the fork-guard regressions.
#[pyfunction]
fn _adapter_fork_generation() -> u64 {
    crate::fork::generation()
}

/// Whether CPython repaired this process after its last fork (`crate::fork`).
#[pyfunction]
fn _adapter_fork_repaired() -> bool {
    crate::fork::repaired()
}

/// The identity of the Python frame that called this function, and its line.
#[pyfunction]
fn _adapter_frame_identity(py: Python<'_>) -> Option<(usize, usize, i32)> {
    let frame = FrameRef::current(py)?;
    let identity = frame.identity()?;
    Some((identity.frame, identity.code, frame.line()))
}

/// The weak reference `FrameRef::owner` keeps to the generator, coroutine or async generator that
/// owns the calling frame, or `None` for an ordinary function's frame.
#[pyfunction]
fn _adapter_frame_owner(py: Python<'_>) -> Option<Py<PyAny>> {
    FrameRef::current(py)?.owner(py)
}

#[pyfunction]
fn _adapter_code_facts<'py>(
    py: Python<'py>,
    code: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyDict>>> {
    let layout =
        verified_layout(py).map_err(|refusal| PyRuntimeError::new_err(format!("{refusal:?}")))?;
    // SAFETY: the argument outlives this call, the GIL is held and no Python runs.
    let view = unsafe { Borrowed::new(code.as_ptr()) };
    let Some(facts) = view.and_then(|view| identity::code_facts(layout, view)) else {
        return Ok(None);
    };
    let out = PyDict::new(py);
    out.set_item("name", facts.name)?;
    out.set_item("qualname", facts.qualname)?;
    out.set_item("filename", facts.filename)?;
    out.set_item("first_line", facts.first_line)?;
    out.set_item("flags", facts.flags)?;
    out.set_item("positional_count", facts.positional_count)?;
    out.set_item("positional_only_count", facts.positional_only_count)?;
    out.set_item("keyword_only_count", facts.keyword_only_count)?;
    out.set_item("variable_names", PyTuple::new(py, facts.variable_names)?)?;
    out.set_item("cell_names", PyTuple::new(py, facts.cell_names)?)?;
    out.set_item("free_names", PyTuple::new(py, facts.free_names)?)?;
    Ok(Some(out))
}

/// True when a panic inside the containment came back as a fault.
#[pyfunction]
fn _adapter_contain_panic() -> bool {
    guard::contain(|| std::panic::panic_any("contained test panic")).is_err()
}

/// A panic outside the containment, which PyO3 turns into `PanicException`.
#[pyfunction]
fn _adapter_uncontained_panic() {
    std::panic::panic_any("uncontained test panic");
}

/// Whether a weak reference to this object is refused, with no error of its own to allocate.
#[pyfunction]
fn _adapter_weak_refused(object: &Bound<'_, PyAny>) -> bool {
    WeakHandle::new(object).is_none()
}

/// Sets an error, runs the layout check in whatever state it is in, and says whether the error is
/// still the one it set. Python can't call the check with an error pending.
#[pyfunction]
fn _adapter_layout_check_keeps_pending_error(py: Python<'_>) -> bool {
    PyValueError::new_err("pending").restore(py);
    let _ = verified_layout(py);
    PyErr::take(py).is_some_and(|error| error.is_instance_of::<PyValueError>(py))
}

/// Sets an error, reads the caller's unassigned local `never_set`, and checks the error is still
/// the one it set.
#[pyfunction]
fn _adapter_pending_error_survives(py: Python<'_>) -> PyResult<bool> {
    let layout =
        verified_layout(py).map_err(|refusal| PyRuntimeError::new_err(format!("{refusal:?}")))?;
    let frame = FrameRef::current(py).ok_or_else(|| PyRuntimeError::new_err("no frame"))?;
    let code = frame
        .code()
        .ok_or_else(|| PyRuntimeError::new_err("no code"))?;
    let local = identity::prepare_locals(layout, code, &["never_set"])
        .ok_or_else(|| PyValueError::new_err("not a function's code"))?
        .pop()
        .flatten()
        .ok_or_else(|| PyValueError::new_err("no local named never_set"))?;
    let prepared = [local];

    PyValueError::new_err("pending").restore(py);
    // SAFETY: no `result` or `exception` handle, the GIL is held and no Python runs in this block.
    let lookup = unsafe {
        let mut access = TriggerAccess::new(py, layout, Some(frame), &prepared, None, None);
        access.root(ObjectRoot::Binding(0))
    };
    let unbound = matches!(lookup, Ok(RootLookup::Unbound));
    let pending = PyErr::take(py);
    let survived = pending.is_some_and(|error| {
        error.is_instance_of::<PyValueError>(py) && error.to_string().contains("pending")
    });
    Ok(unbound && survived)
}

#[pyclass]
struct WeakProbe(WeakHandle);

#[pymethods]
impl WeakProbe {
    #[new]
    fn new(object: &Bound<'_, PyAny>) -> PyResult<Self> {
        WeakHandle::new(object)
            .map(Self)
            .ok_or_else(|| PyValueError::new_err("unsupported"))
    }

    fn is_alive(&self, py: Python<'_>) -> bool {
        self.0.is_alive(py)
    }

    fn refers_to(&self, py: Python<'_>, candidate: &Bound<'_, PyAny>) -> bool {
        self.0.refers_to(py, candidate.as_ptr())
    }
}

/// Counts one watcher-callback loss, as a callback that couldn't take the watch table's lock would.
#[pyfunction]
fn _watch_inject_loss() {
    crate::cpython::watch::inject_loss();
}

/// How many written keys the dict callback has looked up in a name map, hashing them.
#[pyfunction]
fn _watch_name_lookups() -> u64 {
    crate::cpython::watch::name_lookups()
}

/// A change as `Installer.pending_changes` shows it, with each plan as a Python object.
type InspectedChange = (
    String,
    bool,
    Vec<(
        (
            Py<crate::boundary_plan::BoundaryPlan>,
            (usize, u32),
            crate::lifecycle::RawOwner,
        ),
        Option<String>,
        crate::installer::Membership,
        bool,
        crate::installer::CodeTarget,
    )>,
);

/// The Observation IDs of each slice native publication cuts `changes` into (as
/// `Installer.pending_changes` shows them), at most `count` a slice and `names` names.
#[pyfunction]
fn _installer_slices(
    py: Python<'_>,
    changes: Vec<InspectedChange>,
    count: usize,
    names: usize,
) -> Vec<Vec<String>> {
    // Each plan as native keeps it: shared, in Rust.
    let changes: Vec<crate::installer::Change> = changes
        .into_iter()
        .map(|(identifier, selected, items)| {
            let items = items
                .into_iter()
                .map(
                    |((plan, code, owner), by, member, python_binding, target)| {
                        let plan = std::sync::Arc::new(plan.get().clone());
                        ((plan, code, owner), by, member, python_binding, target)
                    },
                )
                .collect();
            (identifier, selected, items)
        })
        .collect();
    let mut pacer = crate::installer::Pacer::new();
    crate::installer::publication::cut(py, changes, &mut pacer, count, names)
        .into_iter()
        .map(|part| {
            part.into_iter()
                .map(|(identifier, _, _)| identifier)
                .collect()
        })
        .collect()
}

/// The longest single discovery look in ns, and how many looks took over 1 ms, since the module
/// loaded.
#[pyfunction]
fn _discovery_look_stats() -> (u64, u64, u64, u64) {
    use std::sync::atomic::Ordering;
    (
        crate::discovery_state::LOOK_LONGEST_NS.load(Ordering::Relaxed),
        crate::discovery_state::LOOKS_OVER_1MS.load(Ordering::Relaxed),
        crate::discovery::LOOKUP_LONGEST_NS.load(Ordering::Relaxed),
        crate::discovery::RECORD_LONGEST_NS.load(Ordering::Relaxed),
    )
}

/// Makes every installer's discovery fail (`refresh` looks at nothing and says so) until called
/// with `False`.
#[pyfunction]
fn _installer_fail_discovery(fail: bool) {
    crate::installer::DISCOVERY_FAILS.store(fail, std::sync::atomic::Ordering::Relaxed);
}

/// Sets the most layout bytes publication prepares ahead of registering them (0 restores the
/// registry's limit), and resets the recorded peak.
#[pyfunction]
fn _installer_layout_batch(bytes: usize) {
    use std::sync::atomic::Ordering;
    crate::installer::publication::LAYOUT_BATCH_OVERRIDE.store(bytes, Ordering::Relaxed);
    crate::installer::publication::LAYOUT_PEAK.store(0, Ordering::Relaxed);
}

/// Lower the shared allowance for this test owner without changing other SDK instances.
#[pyfunction]
fn _installer_binding_limits(
    owner: &crate::event_output::ObservationEvents,
    bindings: usize,
    bytes: usize,
) {
    owner.set_binding_test_limits((bindings, bytes));
}

/// How many lifecycle preparations looked their targets up again since the module loaded.
#[pyfunction]
fn _lifecycle_lookups() -> u64 {
    crate::lifecycle::PREPARE_LOOKUPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many times the installer offered the GIL, how many batches of native layouts publication
/// registered, and the most layout bytes it held prepared and not yet registered, since the
/// module loaded.
#[pyfunction]
fn _installer_counts() -> (u64, u64, usize) {
    use std::sync::atomic::Ordering;
    (
        crate::installer::OFFERS.load(Ordering::Relaxed),
        crate::installer::publication::LAYOUT_REGISTRATIONS.load(Ordering::Relaxed),
        crate::installer::publication::LAYOUT_PEAK.load(Ordering::Relaxed),
    )
}

/// How many times freeing a watched key slot grew the free list.
#[pyfunction]
fn _watch_free_list_growths() -> u64 {
    crate::cpython::watch::free_list_growths()
}

/// Sets how many orphaned pending changes an owner may hold; `None` restores the default.
#[pyfunction]
#[pyo3(signature = (cap=None))]
fn _watch_set_orphan_cap(cap: Option<usize>) {
    crate::cpython::watch::set_orphan_cap(cap);
}

static EVENTS_PANIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether native event writes panic after their binding is found (test surface only).
pub(crate) fn events_panic() -> bool {
    EVENTS_PANIC.load(std::sync::atomic::Ordering::Relaxed)
}

#[pyfunction]
fn _adapter_events_panic(panic: bool) {
    EVENTS_PANIC.store(panic, std::sync::atomic::Ordering::Relaxed);
}
