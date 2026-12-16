//! Physical function-boundary hooks. This is an internal read/callback primitive, not the SIL
//! dispatch-generation or paired-invocation lifecycle. Python owns registration and removal.
//! No application object survives `capture`; the consumer receives owned scalar outcomes only.

use std::collections::HashMap;
#[cfg(feature = "adapter-test-surface")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use crate::boundary_plan::{refusal, BoundaryPlan, Event, Trigger};
use crate::cpython::identity::{binding_names, prepare_locals, FrameRef, PreparedLocal};
use crate::cpython::targets::{self, Target};
use crate::cpython::{guard, verified_layout, Borrowed, TriggerAccess, VerifiedLayout};
use crate::suppression::CallbackGuard;
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use struct_capture_core::{FieldValue, Presence, SafeValue, StartSlots, TriggerInputs, Truth};
use struct_observation_core::boundary_plan::{evaluate_trigger, ActionDecision, TriggerOutcome};

type PythonField = (String, Option<Py<PyAny>>, &'static str, &'static str);

pub(crate) struct Boundary {
    pub(crate) plan: BoundaryPlan,
    pub(crate) generation: (usize, u32),
    pub(crate) code: Py<PyAny>,
    pub(crate) bindings: Vec<PreparedLocal>,
    /// The code runs as a coroutine, generator or async generator.
    pub(crate) suspending: bool,
    /// A span on this code gives its context back at each item yield: an async generator, or a
    /// generator with no `yield from`. A coroutine keeps its context from start to exit, as does
    /// a generator that delegates, whose inner generator a throw or close reaches first, and a
    /// context manager's generator, whose one yield runs the caller's `with` body.
    pub(crate) yields_context: bool,
    /// What discovery said about the target when this was prepared: the name is bound to a
    /// verified `contextlib` wrapper around this generator.
    pub(crate) manager: bool,
}
impl Boundary {
    /// `lifetime` is `None` for the standalone monitor, which tracks no invocation across a
    /// suspension and so refuses suspending code. The lifecycle passes whether discovery
    /// verified the target as a `contextlib` context manager.
    pub(crate) fn prepare(
        layout: VerifiedLayout,
        plan: BoundaryPlan,
        generation: (usize, u32),
        code: Py<PyAny>,
        lifetime: Option<bool>,
    ) -> PyResult<Self> {
        // SDK implementation functions must never become observation targets.
        if ["struct_sdk", "struct_sdk_native"]
            .iter()
            .any(|prefix| plan.module == *prefix || plan.module.starts_with(&format!("{prefix}.")))
        {
            return Err(refusal("unsupported_capability"));
        }
        // SAFETY: `code` owns this reference, and this preparation runs no Python under the GIL.
        let borrowed =
            unsafe { Borrowed::new(code.as_ptr()) }.ok_or_else(|| refusal("invalid_plan"))?;
        let facts = crate::cpython::identity::code_facts(layout, borrowed)
            .ok_or_else(|| refusal("invalid_plan"))?;
        let generator = facts.flags & (pyo3::ffi::CO_GENERATOR | pyo3::ffi::CO_ASYNC_GENERATOR);
        let suspending = generator != 0 || facts.flags & pyo3::ffi::CO_COROUTINE != 0;
        // Generator-based coroutines stay unsupported, as do interior points inside generators.
        if facts.flags & pyo3::ffi::CO_ITERABLE_COROUTINE != 0
            || (suspending && lifetime.is_none())
            || (generator != 0 && plan.interior.is_some())
        {
            return Err(refusal("unsupported_capability"));
        }
        let manager = lifetime == Some(true);
        // A span written by hand inside a context manager's generator is current in the `with`
        // body. Giving the context back at that yield would run the body without the span.
        let yields_context = generator != 0
            && !manager
            && (facts.flags & pyo3::ffi::CO_ASYNC_GENERATOR != 0
                || !crate::cpython::identity::delegates(layout, borrowed)
                    .ok_or_else(|| refusal("invalid_plan"))?);
        let names = binding_names(layout, borrowed).ok_or_else(|| refusal("invalid_plan"))?;
        for local in &plan.locals {
            if local.parameter && !names.parameters.contains(&local.name) {
                return Err(refusal("parameter_not_found"));
            }
        }
        let requested: Vec<&str> = plan
            .locals
            .iter()
            .map(|local| local.name.as_str())
            .collect();
        let bindings = prepare_locals(layout, borrowed, &requested)
            .ok_or_else(|| refusal("invalid_plan"))?
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| refusal("parameter_not_found"))?;
        Ok(Self {
            plan,
            generation,
            code,
            bindings,
            suspending,
            yields_context,
            manager,
        })
    }
}

/// Whether the yield at this byte offset of this code hands an item to the consumer.
pub(crate) fn item_yield(code: &Bound<'_, PyAny>, offset: usize) -> Option<bool> {
    // SAFETY: the caller's bound reference keeps the object alive, and this runs no Python.
    let borrowed = unsafe { Borrowed::new(code.as_ptr()) }?;
    crate::cpython::identity::item_yield(borrowed, offset)
}

/// Owned outcome passed synchronously to the internal SDK consumer, after all borrowed reads end.
/// This is not an OTLP record, an export queue or an observation's paired lifecycle.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct BoundaryCapture {
    #[pyo3(get)]
    event: &'static str,
    #[pyo3(get)]
    request_index: usize,
    #[pyo3(get)]
    pub(crate) gate: &'static str,
    #[pyo3(get)]
    gate_issue: Option<&'static str>,
    #[pyo3(get)]
    pub(crate) actions: Vec<ActionDecision>,
    #[pyo3(get)]
    module: String,
    #[pyo3(get)]
    symbol: String,
    #[pyo3(get)]
    faults: u32,
    pub(crate) fields: Vec<(String, FieldValue)>,
}

#[pymethods]
impl BoundaryCapture {
    #[getter]
    fn fields(&self, py: Python<'_>) -> PyResult<Vec<PythonField>> {
        self.fields
            .iter()
            .map(|(name, field)| {
                let value = match field.value() {
                    Some(SafeValue::Bool(v)) => {
                        Some(v.into_pyobject(py)?.to_owned().into_any().unbind())
                    }
                    Some(SafeValue::Int(v)) => Some(v.into_pyobject(py)?.into_any().unbind()),
                    Some(SafeValue::Float(v)) => {
                        Some(v.get().into_pyobject(py)?.into_any().unbind())
                    }
                    Some(SafeValue::Str(v)) => {
                        Some(v.as_ref().into_pyobject(py)?.into_any().unbind())
                    }
                    None => None,
                };
                let presence = match field.presence() {
                    Presence::Present => "present",
                    Presence::Absent => "absent",
                    Presence::Unknown => "unknown",
                };
                Ok((
                    name.clone(),
                    value,
                    field.issue().map_or("valid", |issue| issue.as_str()),
                    presence,
                ))
            })
            .collect()
    }
}

/// Counter shared across reinstalls. Retaining it retains no code or consumer references.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct BoundaryFaults {
    count: Arc<AtomicU64>,
}

#[pymethods]
impl BoundaryFaults {
    #[new]
    fn new() -> Self {
        Self {
            count: Arc::new(AtomicU64::new(0)),
        }
    }

    #[getter]
    fn value(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

const PREPARED: u8 = 0;
const ACTIVE: u8 = 1;
const CANCELLED: u8 = 2;

/// One physical installation. Registered bound methods are native callables: a Python wrapper
/// would make `PyEval_GetFrame` see the wrapper instead of the application frame.
#[pyclass(module = "struct_sdk_native._native")]
pub struct BoundaryMonitor {
    lease: crate::rewrites::BoundaryLease,
    armed: u64,
    boundaries: Vec<Boundary>,
    index: HashMap<usize, Vec<usize>>,
    sink: Option<Py<PyAny>>,
    layout: VerifiedLayout,
    state: AtomicU8,
    faults: Arc<AtomicU64>,
    #[cfg(feature = "adapter-test-surface")]
    fail_next: AtomicBool,
}

#[pymethods]
impl BoundaryMonitor {
    #[new]
    fn new(
        py: Python<'_>,
        requests: Vec<(Py<BoundaryPlan>, (usize, u32))>,
        sink: Py<PyAny>,
        faults: &BoundaryFaults,
    ) -> PyResult<Self> {
        guard::contain(|| {
            let layout = verified_layout(py).map_err(|_| refusal("unsupported_capability"))?;
            // A forked child could not tell this monitor's state from its parent's.
            if !crate::fork::guarded() {
                return Err(refusal("unsupported_capability"));
            }
            let plans: Vec<(BoundaryPlan, (usize, u32))> = requests
                .iter()
                .map(|(plan, generation)| (plan.borrow(py).clone(), *generation))
                .collect();
            if plans
                .iter()
                .any(|(plan, _)| plan.start.is_some() || plan.interior.is_some())
            {
                return Err(refusal("unsupported_capability"));
            }
            let targets: Vec<Target<'_>> = plans
                .iter()
                .map(|(p, _)| Target {
                    module: &p.module,
                    symbol: &p.symbol,
                })
                .collect();
            let expected: Vec<(usize, u32)> =
                plans.iter().map(|(_, generation)| *generation).collect();
            let codes = targets::selected_codes(py, layout, &targets, &expected)
                .ok_or_else(|| refusal("code_changed"))?;
            let mut boundaries = Vec::new();
            let mut index: HashMap<usize, Vec<usize>> = HashMap::new();
            for ((plan, generation), code) in plans.into_iter().zip(codes) {
                let boundary = Boundary::prepare(layout, plan, generation, code, None)?;
                index
                    .entry(generation.0)
                    .or_default()
                    .push(boundaries.len());
                boundaries.push(boundary);
            }
            let lease = crate::rewrites::BoundaryLease::new(
                py,
                boundaries.iter().map(|b| b.generation.0).collect(),
            )?;
            Ok(Self {
                lease,
                armed: crate::fork::generation(),
                boundaries,
                index,
                sink: Some(sink),
                layout,
                state: AtomicU8::new(PREPARED),
                faults: Arc::clone(&faults.count),
                #[cfg(feature = "adapter-test-surface")]
                fail_next: AtomicBool::new(false),
            })
        })
        .unwrap_or_else(|_| Err(refusal("install_failed")))
    }

    /// Python registers these local masks while every callback is inert.
    #[getter]
    fn local_events(&self, py: Python<'_>) -> Vec<(Py<PyAny>, bool, bool)> {
        let mut events: Vec<(Py<PyAny>, bool, bool)> = Vec::new();
        let mut slots: HashMap<usize, usize> = HashMap::new();
        for boundary in &self.boundaries {
            let enter = boundary
                .plan
                .triggers
                .iter()
                .any(|t| t.event == Event::Enter);
            let returned = boundary
                .plan
                .triggers
                .iter()
                .any(|t| t.event == Event::Return);
            let key = boundary.code.as_ptr() as usize;
            if let Some(existing) = slots.get(&key).and_then(|i| events.get_mut(*i)) {
                existing.1 |= enter;
                existing.2 |= returned;
            } else {
                slots.insert(key, events.len());
                events.push((boundary.code.clone_ref(py), enter, returned));
            }
        }
        events
    }

    #[getter]
    fn has_unwind(&self) -> bool {
        self.boundaries
            .iter()
            .any(|b| b.plan.triggers.iter().any(|t| t.event == Event::Unwind))
    }

    #[getter]
    fn faults(&self) -> u64 {
        self.faults.load(Ordering::Relaxed)
    }

    fn activate(&self, py: Python<'_>) -> bool {
        if self.armed != crate::fork::generation() {
            return false;
        }
        guard::contain(|| {
            // No Python calls, including an audit hook, between these checks and activation.
            let targets: Vec<Target<'_>> = self
                .boundaries
                .iter()
                .map(|b| Target {
                    module: &b.plan.module,
                    symbol: &b.plan.symbol,
                })
                .collect();
            let expected: Vec<(usize, u32)> =
                self.boundaries.iter().map(|b| b.generation).collect();
            if targets::selected_codes(py, self.layout, &targets, &expected).is_none() {
                return false;
            }
            // Removal is terminal even if it happened after Python's final owner check.
            self.state
                .compare_exchange(PREPARED, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        })
        .unwrap_or(false)
    }

    #[cfg(feature = "adapter-test-surface")]
    fn _test_fail_next_callback(&self) {
        self.fail_next.store(true, Ordering::Relaxed);
    }

    fn deactivate(&self) {
        self.state.store(CANCELLED, Ordering::Release);
        self.lease.release();
    }

    // PyRef owns a reference throughout dispatch. The consumer may unregister every bound
    // callback and remove the Installation's reference while this callback is still running.
    fn on_enter(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Enter, None);
        crate::host_interrupt::hand_back(py, None)
    }

    fn on_return(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Return, Some(value));
        crate::host_interrupt::hand_back(py, None)
    }

    fn on_unwind(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        exception: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Unwind, Some(exception));
        crate::host_interrupt::hand_back(py, Some(exception))
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(sink) = &self.sink {
            visit.call(sink)?;
        }
        for boundary in &self.boundaries {
            visit.call(&boundary.code)?;
        }
        Ok(())
    }

    fn __clear__(&mut self) {
        self.deactivate();
        self.sink = None;
        self.boundaries.clear();
        self.index.clear();
    }
}

impl BoundaryMonitor {
    fn dispatch(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        event: Event,
        value: Option<&Bound<'_, PyAny>>,
    ) {
        if self.armed != crate::fork::generation() {
            // Entry and return hooks are set only on bound code; PY_UNWIND is global.
            if event != Event::Unwind {
                crate::fork::refuse_unarmed();
            }
            return;
        }
        // PY_UNWIND is global in 3.12. Reject unrelated code before even materializing a frame.
        if self.state.load(Ordering::Acquire) != ACTIVE {
            return;
        }
        let Some(indices) = self.index.get(&(code.as_ptr() as usize)) else {
            return;
        };
        let Some(_reentrancy) = CallbackGuard::enter() else {
            return;
        };
        for &index in indices {
            if self.armed != crate::fork::generation()
                || self.state.load(Ordering::Acquire) != ACTIVE
            {
                break;
            }
            let Some(boundary) = self.boundaries.get(index) else {
                continue;
            };
            let Some(trigger) = boundary.plan.triggers.iter().find(|t| t.event == event) else {
                continue;
            };
            let outcome = guard::contain(|| -> PyResult<()> {
                #[cfg(feature = "adapter-test-surface")]
                if self.fail_next.swap(false, Ordering::Relaxed) {
                    panic!("injected callback failure");
                }
                let capture = self.capture(py, boundary, trigger, index, value)?;
                // All borrowed handles and evaluator scratch are gone before invoking Python.
                if self.state.load(Ordering::Acquire) == ACTIVE {
                    if let Some(sink) = &self.sink {
                        sink.call1(py, (Py::new(py, capture)?,))?;
                    }
                }
                Ok(())
            });
            // The host's exception the sink raised is kept and raised by the hook once its work is
            // done (`host_interrupt`); only the sink's own failure is a fault.
            let consumed = match outcome {
                Ok(Ok(())) => true,
                Ok(Err(error)) => crate::host_interrupt::keep_if_hosts(py, &error),
                Err(_) => false,
            };
            if !consumed {
                // Every callback holds the GIL, so this saturating update cannot race another.
                self.faults.store(
                    self.faults.load(Ordering::Relaxed).saturating_add(1),
                    Ordering::Relaxed,
                );
            }
        }
    }

    fn capture(
        &self,
        py: Python<'_>,
        boundary: &Boundary,
        trigger: &Trigger,
        request_index: usize,
        value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<BoundaryCapture> {
        evaluate(
            self.layout,
            py,
            boundary,
            trigger,
            request_index,
            value,
            TriggerInputs::default(),
        )
        .map(|(capture, _)| capture)
    }
}

pub(crate) fn evaluate(
    layout: VerifiedLayout,
    py: Python<'_>,
    boundary: &Boundary,
    trigger: &Trigger,
    request_index: usize,
    value: Option<&Bound<'_, PyAny>>,
    inputs: TriggerInputs<'_>,
) -> PyResult<(BoundaryCapture, Option<StartSlots>)> {
    let frame = FrameRef::current(py).ok_or_else(|| refusal("capture_failed"))?;
    if frame.identity().is_none_or(|identity| {
        crate::rewrites::identity(py, identity.code) != boundary.generation.0
    }) {
        return Err(refusal("capture_failed"));
    }
    // SAFETY: callback arguments and the running frame keep every object alive. The GIL
    // stays held; no Python runs until this method has returned only owned scalar values.
    let (fields, faults, gate, actions, saved) = unsafe {
        let value = value.and_then(|v| Borrowed::new(v.as_ptr()));
        let result = if trigger.event == Event::Return {
            value
        } else {
            None
        };
        let raised = if matches!(trigger.event, Event::Unwind | Event::Except) {
            value
        } else {
            None
        };
        let mut access =
            TriggerAccess::new(py, layout, Some(frame), &boundary.bindings, result, raised);
        let TriggerOutcome {
            gate,
            actions,
            fields,
            faults,
            saved,
        } = evaluate_trigger(&boundary.plan, trigger, &mut access, inputs);
        (fields, faults, gate, actions, saved)
    };
    Ok((
        BoundaryCapture {
            event: trigger.event.name(),
            module: boundary.plan.module.clone(),
            symbol: boundary.plan.symbol.clone(),
            request_index,
            gate: match gate {
                Truth::True => "passed",
                Truth::False => "filtered",
                Truth::Unavailable(_) => "condition_unavailable",
            },
            gate_issue: match gate {
                Truth::Unavailable(issue) => Some(issue.as_str()),
                _ => None,
            },
            actions,
            fields,
            faults,
        },
        saved,
    ))
}
