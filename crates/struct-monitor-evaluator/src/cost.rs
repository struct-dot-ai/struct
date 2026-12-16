//! The `monitor.evaluation` span: what one evaluation of a
//! check read from ClickHouse, by ClickHouse's own count (each read's `X-ClickHouse-Summary`), on a span
//! of its own, as the Python evaluator records it. Struct's own monitors count these spans ("Monitor
//! checks stopped", "Fewer monitor checks than usual").
//!
//! `struct_monitors`' `run_monitor_check` opens one scope per evaluation
//! ([`struct_monitors::Reader::evaluation_cost`]), each try of a query held for capacity its own, and
//! ends it when the evaluation ends. The span then carries:
//!
//! | Attribute | Value |
//! |---|---|
//! | `struct.monitor.id` | the monitor's id, set when the span starts |
//! | `struct.monitor.eval.read_rows`, `.read_bytes` | rows and bytes read, summed over the evaluation's reads |
//! | `struct.monitor.eval.elapsed_ms` | ClickHouse's own time for those reads, in milliseconds to the microsecond |
//! | `struct.monitor.eval.queries` | reads counted in the totals |
//! | `struct.monitor.eval.unreported_queries` | reads that aren't in the totals: failed (an admission refusal and a spent budget included), cancelled, or answered without a readable summary |
//!
//! A root span of kind `INTERNAL` from the tracer `struct.monitor.cost`. Its status stays unset unless the
//! evaluation failed the check (Python's exception), when it is `ERROR` with the exception's text; a
//! cancelled evaluation records no error, as Python's records none for `CancelledError`. The tracer keeps
//! every span (`ALWAYS_ON`, as Python's cost tracer). Ending a span only hands it to the batch processor's
//! queue: an export that fails or hangs drops spans, and never fails or
//! slows a check.
//!
//! The process supplies an [`EvaluationSpans`] implementation to open spans.
//! With [`CostSpans::none`], evaluations open no spans and reads do not contribute
//! to span totals.

use std::sync::{Arc, Mutex, MutexGuard};

use struct_monitors::reader::EvaluationCost;

use crate::clickhouse::ReadSummary;

pub const SPAN_NAME: &str = "monitor.evaluation";
pub const TRACER_NAME: &str = "struct.monitor.cost";
pub const MONITOR_ID: &str = "struct.monitor.id";
pub const READ_ROWS: &str = "struct.monitor.eval.read_rows";
pub const READ_BYTES: &str = "struct.monitor.eval.read_bytes";
pub const ELAPSED_MS: &str = "struct.monitor.eval.elapsed_ms";
pub const QUERIES: &str = "struct.monitor.eval.queries";
pub const UNREPORTED_QUERIES: &str = "struct.monitor.eval.unreported_queries";

/// What one evaluation's reads read (`ReadSummary`'s totals the span carries).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub queries: i64,
    pub read_rows: i64,
    pub read_bytes: i64,
    pub elapsed_ns: i64,
    pub unreported: i64,
}

fn count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Reads {
    /// One read's end (`_record_read_summary`): counted with its summary, or unreported without one.
    pub fn answered(&mut self, summary: Option<&ReadSummary>) {
        match summary {
            Some(summary) => {
                self.queries = self.queries.saturating_add(1);
                self.read_rows = self.read_rows.saturating_add(count(summary.read_rows));
                self.read_bytes = self.read_bytes.saturating_add(count(summary.read_bytes));
                self.elapsed_ns = self.elapsed_ns.saturating_add(count(summary.elapsed_ns));
            }
            None => self.unreported = self.unreported.saturating_add(1),
        }
    }
}

/// What ends one evaluation's span, given what the evaluation read and, when it raised, the exception's
/// text. Called once, as the evaluation ends.
pub type EndSpan = Box<dyn FnOnce(Reads, Option<&str>) + Send>;

/// Opens a `monitor.evaluation` span for each evaluation.
pub trait EvaluationSpans: Send + Sync {
    /// The span of an evaluation of `monitor_id`, started now, with the monitor's id.
    fn start(&self, monitor_id: &str) -> EndSpan;
}

/// The process's `monitor.evaluation` spans: the exporter's, when spans are exported; none records nothing.
#[derive(Clone, Default)]
pub struct CostSpans {
    spans: Option<Arc<dyn EvaluationSpans>>,
}

impl CostSpans {
    /// Each evaluation's span opened by `spans`.
    pub fn new(spans: impl EvaluationSpans + 'static) -> CostSpans {
        CostSpans {
            spans: Some(Arc::new(spans)),
        }
    }

    /// Spans that are not recorded.
    pub fn none() -> CostSpans {
        CostSpans::default()
    }

    /// One check's evaluations.
    pub fn check(&self) -> CheckCost {
        CheckCost {
            spans: self.spans.clone(),
            open: Arc::default(),
        }
    }
}

/// The open evaluation's reads, while one is open.
type Open = Arc<Mutex<Option<Reads>>>;

fn lock(open: &Open) -> MutexGuard<'_, Option<Reads>> {
    match open.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// One check's evaluations: the one open now, which the check's reads add to.
#[derive(Default)]
pub struct CheckCost {
    spans: Option<Arc<dyn EvaluationSpans>>,
    open: Open,
}

impl CheckCost {
    /// `monitor_eval_cost(monitor_id)`: the evaluation's span starts now and ends with the scope; without
    /// spans, a scope that records nothing.
    pub fn evaluation(&self, monitor_id: &str) -> EvaluationCost {
        let Some(spans) = &self.spans else {
            return EvaluationCost::none();
        };
        let end = spans.start(monitor_id);
        *lock(&self.open) = Some(Reads::default());
        let open = Arc::clone(&self.open);
        EvaluationCost::ending(move |raised| {
            let reads = lock(&open).take().unwrap_or_default();
            end(reads, raised);
        })
    }

    /// A read of this check begins: it counts in the evaluation open when it ends.
    pub fn read(&self) -> InFlight {
        InFlight {
            open: Arc::clone(&self.open),
            ended: false,
        }
    }
}

/// One read: counted unreported unless [`InFlight::answered`] (a read that failed or whose future was
/// dropped, as Python counts a query that raised or was cancelled).
pub struct InFlight {
    open: Open,
    ended: bool,
}

impl InFlight {
    /// The read came back with rows, and with its summary if ClickHouse sent a readable one.
    pub fn answered(mut self, summary: Option<&ReadSummary>) {
        self.ended = true;
        if let Some(reads) = lock(&self.open).as_mut() {
            reads.answered(summary);
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if !self.ended {
            if let Some(reads) = lock(&self.open).as_mut() {
                reads.answered(None);
            }
        }
    }
}

#[cfg(test)]
mod tests;
