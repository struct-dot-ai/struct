//! Finished spans in the Struct SDK's upload queue. A span waits there as Python objects, which the
//! garbage collector visits, until the request it belongs to ends. Then it becomes its OTLP bytes,
//! which the collector never sees, and the upload joins them (`encode_otlp_spans`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::ThreadId;

use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::ffi;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyInt, PyTuple};

use crate::cpython::guard;
use crate::otlp_encode::{
    encode_ended, Encoded, EncodedSpan, Encoder, READABLE_SPAN, SPAN_CONTEXT,
};

/// The most spans one ending request encodes: as many as one upload carries. The upload worker is
/// already awake when more are waiting, and takes the rest as they are.
const MOST_ENCODED: usize = 100;
/// The most spans `WaitingSpans` looks through. Older ones go out as they are.
const MOST_WATCHED: usize = 1_000;
/// The most resources and scopes kept as checked. An app has a few; one that makes a tracer for
/// each request makes a scope with it.
const MOST_CHECKED: usize = 64;

pub(crate) enum Waiting {
    Span(Py<PyAny>),
    Encoded(EncodedSpan),
}

impl Waiting {
    fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Waiting::Span(span) => Waiting::Span(span.clone_ref(py)),
            Waiting::Encoded(encoded) => Waiting::Encoded(EncodedSpan {
                resource: encoded.resource.clone_ref(py),
                scope: encoded.scope.clone_ref(py),
                span: encoded.span.clone(),
                redaction: encoded.redaction.clone(),
            }),
        }
    }
}

/// Nothing here runs Python code or drops a Python object while it holds a lock, so no thread
/// waits for one, and a fork finds each of them free.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One entry of the upload queue, in place of the span it holds. The queue is its only owner: the
/// span goes when the entry does, uploaded, dropped by a full queue or cleared after a fork.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub(crate) struct WaitingSpan(Arc<Mutex<Waiting>>);

impl WaitingSpan {
    pub(crate) fn contents(&self, py: Python<'_>) -> Waiting {
        locked(&self.0).clone_ref(py)
    }
}

#[pymethods]
impl WaitingSpan {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        match &*locked(&self.0) {
            Waiting::Span(span) => visit.call(span),
            Waiting::Encoded(encoded) => {
                visit.call(&encoded.resource)?;
                visit.call(&encoded.scope)
            }
        }
    }

    fn __clear__(&self, py: Python<'_>) {
        let old = std::mem::replace(&mut *locked(&self.0), Waiting::Span(py.None()));
        drop(old);
    }

    /// The span, or None once it is encoded.
    #[getter]
    fn span(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        match self.contents(py) {
            Waiting::Span(span) => Some(span),
            Waiting::Encoded(_) => None,
        }
    }

    /// The grouping keys and wire message for OpenTelemetry's fallback encoder.
    #[getter]
    fn encoded<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        match self.contents(py) {
            Waiting::Span(_) => Ok(None),
            Waiting::Encoded(encoded) => Ok(Some(PyTuple::new(
                py,
                [
                    encoded.resource.into_bound(py),
                    encoded.scope.into_bound(py),
                    PyBytes::new(py, &encoded.span).into_any(),
                ],
            )?)),
        }
    }
}

struct Watched {
    /// The thread that ended the span.
    thread: ThreadId,
    span: Weak<Mutex<Waiting>>,
}

/// Encodes the spans waiting in one upload queue as requests end.
#[pyclass(frozen, module = "struct_sdk_native._native")]
#[derive(Default)]
pub(crate) struct WaitingSpans {
    /// The spans still to encode, oldest first.
    watched: Mutex<VecDeque<Watched>>,
    /// Resources and scopes an upload can encode, kept alive so that no other object takes the
    /// address of one.
    checked: Mutex<VecDeque<Py<PyAny>>>,
}

#[pymethods]
impl WaitingSpans {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for holder in locked(&self.checked).iter() {
            visit.call(holder)?;
        }
        Ok(())
    }

    fn __clear__(&self) {
        let checked = std::mem::take(&mut *locked(&self.checked));
        drop(checked);
    }

    /// The queue entry for `span`, which has just ended. If it ends a request (it has no parent in
    /// this process), this also encodes earlier spans on this thread that only the queue holds.
    /// `span` itself waits for this thread's next request, because a span
    /// processor that runs after Struct's can still change it.
    ///
    /// `redact` is `encode_otlp_spans`'s. A span the encoder refuses stays as it is.
    #[pyo3(signature = (span, *, redact=None))]
    fn add(
        &self,
        py: Python<'_>,
        span: Bound<'_, PyAny>,
        redact: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Py<WaitingSpan>> {
        let waiting = Arc::new(Mutex::new(Waiting::Span(span.clone().unbind())));
        // Only the queue entry matters to the caller: after a fault its span goes out as it is.
        let _ = guard::contain(|| -> PyResult<()> {
            let Some(ends_request) = ended(&span)? else {
                return Ok(());
            };
            let thread = std::thread::current().id();
            if ends_request {
                let finished = self.take_finished(thread);
                self.encode(py, finished, redact)?;
            }
            self.watch(Watched {
                thread,
                span: Arc::downgrade(&waiting),
            });
            Ok(())
        });
        Py::new(py, WaitingSpan(waiting))
    }
}

impl WaitingSpans {
    fn watch(&self, span: Watched) {
        let mut watched = locked(&self.watched);
        if watched.len() >= MOST_WATCHED {
            watched.pop_front();
        }
        watched.push_back(span);
    }

    /// A processor on another thread can still be changing a span, even in this trace.
    fn take_finished(&self, thread: ThreadId) -> Vec<Arc<Mutex<Waiting>>> {
        let mut finished = Vec::new();
        locked(&self.watched).retain(|watched| {
            if watched.thread != thread || finished.len() >= MOST_ENCODED {
                return true;
            }
            finished.extend(watched.span.upgrade());
            false
        });
        finished
    }

    fn encode(
        &self,
        py: Python<'_>,
        finished: Vec<Arc<Mutex<Waiting>>>,
        redact: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        if finished.is_empty() {
            return Ok(());
        }
        let redact = redact.map(|patterns| patterns.extract()).transpose()?;
        let Ok(encoder) = Encoder::new(py, redact, false, Vec::new()) else {
            return Ok(());
        };
        for waiting in finished {
            let span = {
                let entry = locked(&waiting);
                let Waiting::Span(span) = &*entry else {
                    continue;
                };
                // A processor can finish another request before it edits this span. Its caller
                // still owns the readable span, even when the nested call is on the same thread.
                // SAFETY: the entry owns a live reference and the GIL is held. This is a
                // conservative eligibility check, not a grant of exclusive mutable access.
                if unsafe { ffi::Py_REFCNT(span.as_ptr()) } != 1 {
                    continue;
                }
                span.clone_ref(py)
            };
            let encoded = encode_ended(&encoder, span.bind(py), |resource, scope| {
                self.check(&encoder, resource, scope)
            });
            if let Ok(encoded) = encoded {
                // The span's own objects go here, after the lock.
                let _span = std::mem::replace(&mut *locked(&waiting), Waiting::Encoded(encoded));
            }
        }
        Ok(())
    }

    /// Refuses a resource or scope an upload can't encode: with the span gone, OpenTelemetry's
    /// encoder can't take over there.
    fn check<'py>(
        &self,
        encoder: &Encoder<'py>,
        resource: &Bound<'py, PyAny>,
        scope: &Bound<'py, PyAny>,
    ) -> Encoded<()> {
        let (known_resource, known_scope) = (self.is_checked(resource), self.is_checked(scope));
        if known_resource && known_scope {
            return Ok(());
        }
        encoder.plain_holders(resource, scope)?;
        if !known_resource {
            encoder.resource(resource, None)?;
            self.keep_checked(resource);
        }
        if !known_scope {
            encoder.scope((!scope.is_none()).then_some(scope))?;
            self.keep_checked(scope);
        }
        Ok(())
    }

    fn is_checked(&self, holder: &Bound<'_, PyAny>) -> bool {
        locked(&self.checked).iter().any(|kept| kept.is(holder))
    }

    fn keep_checked(&self, holder: &Bound<'_, PyAny>) {
        let mut checked = locked(&self.checked);
        let oldest = (checked.len() >= MOST_CHECKED)
            .then(|| checked.pop_front())
            .flatten();
        checked.push_back(holder.clone().unbind());
        drop(checked);
        drop(oldest);
    }
}

/// Whether a finished span ends a request: it has no parent, or
/// one in another process. None for a span another class or value of the app's could answer for:
/// the upload decides about it, before any code of the app's runs.
fn ended(span: &Bound<'_, PyAny>) -> PyResult<Option<bool>> {
    let py = span.py();
    let readable_span = READABLE_SPAN.import(py, "opentelemetry.sdk.trace", "ReadableSpan")?;
    let span_context = SPAN_CONTEXT.import(py, "opentelemetry.trace", "SpanContext")?;
    if !span.get_type().is(readable_span) {
        return Ok(None);
    }
    let end = span.getattr(intern!(py, "_end_time"))?;
    if !end.is_exact_instance_of::<PyInt>() || end.extract::<u64>()? == 0 {
        return Ok(None);
    }
    let parent = span.getattr(intern!(py, "_parent"))?;
    let ends_request = parent.is_none()
        || (parent.get_type().is(span_context)
            && parent
                .cast::<PyTuple>()?
                .get_item(2)?
                .cast::<PyBool>()
                .is_ok_and(|r| r.is_true()));
    Ok(Some(ends_request))
}
