//! Context at item yields for span-producing pairs on generators.
//!
//! A span on a coroutine keeps its context from first execution to exit, as a hand-written
//! `start_as_current_span` around the body would: each task has its own Context. A generator has
//! none, so a held context would stay current in the consumer between items. For an async
//! generator, and for a generator with no `yield from`, each item yield ends an execution segment
//! and the next resume or throw begins one. At each, the span owner saves what is current in the
//! Observation span's context variable (and OpenTelemetry's, when Struct is the only tracer) and
//! gives the consumer its own back; at the resume it sets the saved values again, so a span the
//! application opened inside the generator is kept (`spans/owner.rs`).
//!
//! A generator that delegates with `yield from` is left holding its context. CPython delivers a
//! throw or close to the inner generator before any hook on this frame runs, so giving the
//! context back at its yields would run the inner generator's cleanup without it.
//!
//! The generator of a verified `contextlib` context manager holds its context too. Its one yield
//! runs the caller's `with` body, which a span written inside the generator would cover.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use pyo3::prelude::*;
use struct_capture_core::InvocationId;

use super::{Invocation, LifecycleMonitor};
use crate::cpython::guard;
use crate::cpython::identity::FrameRef;

impl LifecycleMonitor {
    fn segment_begin(&self, py: Python<'_>, id: InvocationId, meta: &Arc<Invocation>) {
        if !meta.span_context
            || meta.finished.load(Ordering::Acquire)
            || meta.active.swap(true, Ordering::AcqRel)
        {
            return;
        }
        if let Some(events) = &self.native_events {
            events.borrow(py).span_switch(py, id.serial(), true);
        }
    }

    fn segment_end(&self, py: Python<'_>, id: InvocationId, meta: &Arc<Invocation>) {
        if !meta.span_context
            || meta.finished.load(Ordering::Acquire)
            || !meta.active.swap(false, Ordering::AcqRel)
        {
            return;
        }
        if let Some(events) = &self.native_events {
            events.borrow(py).span_switch(py, id.serial(), false);
        }
    }

    /// The span invocation tracked for the frame running now, if its code is `code`.
    fn span_invocation(
        &self,
        py: Python<'_>,
        code: usize,
    ) -> Option<(InvocationId, Arc<Invocation>)> {
        // A hook names its code, so unrelated code returns before a frame object is made.
        let code_id = crate::rewrites::identity(py, code);
        if !self.lock().tracked_codes.contains_key(&code_id) {
            return None;
        }
        let frame = FrameRef::current(py).and_then(FrameRef::identity)?;
        if code != frame.code {
            return None;
        }
        self.lock()
            .invocations
            .get(&frame)?
            .iter()
            .find(|(_, meta)| meta.span_context)
            .cloned()
    }

    /// A resume or throw (`yielded` is `None`), or a yield at this byte offset. Stop, expiry,
    /// shutdown and suppression don't end this: a customer span opened inside the invocation
    /// lives in the saved context, and dropping it would change the customer's own tracing.
    pub(super) fn context(&self, py: Python<'_>, code: &Bound<'_, PyAny>, yielded: Option<usize>) {
        if !self.owns_process() {
            return;
        }
        let handled = guard::contain(|| {
            let Some((id, meta)) = self.span_invocation(py, code.as_ptr() as usize) else {
                return;
            };
            let Some(offset) = yielded else {
                self.segment_begin(py, id, &meta);
                return;
            };
            // An async generator also yields inside each await, where its task is suspended
            // with it and nothing else runs in that Context.
            if crate::monitoring::item_yield(code, offset) == Some(true) {
                self.segment_end(py, id, &meta);
            }
        });
        if handled.is_err() {
            self.faults.fetch_add(1, Ordering::Relaxed);
        }
    }
}
