//! What every request shares: the admission, the sink, the permits that bound the replica, the
//! totals and the Observation batch paths.

use std::sync::{
    atomic::{AtomicBool, AtomicU64},
    Arc,
};

use tokio::sync::Semaphore;

use crate::admission::Admission;
use crate::in_process::InProcessQueue;
#[cfg_attr(feature = "bench", allow(unused_imports))]
use crate::limits::MAX_CONCURRENT_GZIP_BODIES;
use crate::sink::Sink;
use crate::telemetry::TotalsWindow;
use crate::{native_batches, observations};

/// Shared application state, for an admission `A`.
pub struct Ingest<A: Admission> {
    /// Who may send, and what their requests carry.
    pub admission: A,
    pub sink: Sink,
    /// Admission for gzip bodies, held from decoding until the forward ends.
    pub gzip_permits: Arc<Semaphore>,
    /// Admission for OTLP requests (`admit`): one permit per request, from before its body is
    /// read until its answer is ready.
    pub request_permits: Semaphore,
    /// How many permits `request_permits` has (`MAX_IN_FLIGHT` or `INGEST_MAX_IN_FLIGHT`).
    pub max_in_flight: usize,
    /// Requests `admit` refused since the process started; reported every `TOTALS_INTERVAL`.
    pub refused_at_capacity: AtomicU64,
    /// The in-process queue whose fill `admit` checks before it admits an Observation batch
    /// request ([`Self::refuse_batches_while_queue_full`]); `None` admits batches whatever it holds.
    pub batch_queue_gate: Option<Arc<InProcessQueue>>,
    /// Batch requests `admit` refused because that queue was full since the process started;
    /// reported every `TOTALS_INTERVAL`.
    pub refused_queue_full: AtomicU64,
    /// What the next `Telemetry totals` lines report.
    pub totals: std::sync::Mutex<TotalsWindow<A::Admitted>>,
    /// Encoding definitions for compact Observation batches.
    pub observations: observations::Definitions<A::Admitted>,
    /// Whether all-native Observation batches are accepted (`native_batches::ENABLE_SETTING`).
    pub native_batches: bool,
    /// Whether the last check found `observation-batches` visible (existence and describe only).
    /// [`native_batches::watch_topic`] runs only while the path is on and the sink has a queue
    /// for these batches.
    pub native_topic_ready: Arc<AtomicBool>,
    /// All-native batches answered a retryable `503` since the last `Telemetry totals` tick, by
    /// reason: reported once per tick, at WARN.
    pub native_waiting: native_batches::Waiting,
    /// Batches framed on the blocking pool at once: the count given to
    /// [`Self::with_blocking_checks`], or `native_batches::BLOCKING_CHECKS` without one.
    pub native_check_permits: Arc<Semaphore>,
    /// Tests only: holds blocking checks until opened, to observe them running. `None` when
    /// deployed.
    pub native_check_gate: Option<Arc<native_batches::CheckGate>>,
}

impl<A: Admission> Ingest<A> {
    /// The state for `admission` and `sink`, with `max_in_flight` request permits, the
    /// replica's gzip permits, and the all-native batch path on when `native_batches`. The
    /// topic is not known to be ready until a check finds it (`native_batches::watch_topic`).
    pub fn new(
        admission: A,
        sink: Sink,
        observations: observations::Definitions<A::Admitted>,
        max_in_flight: usize,
        native_batches: bool,
    ) -> Self {
        Self {
            admission,
            sink,
            gzip_permits: Arc::new(Semaphore::new(limit!(
                MAX_CONCURRENT_GZIP_BODIES,
                max_concurrent_gzip_bodies
            ))),
            request_permits: Semaphore::new(max_in_flight),
            max_in_flight,
            refused_at_capacity: AtomicU64::new(0),
            batch_queue_gate: None,
            refused_queue_full: AtomicU64::new(0),
            totals: TotalsWindow::new(),
            observations,
            native_batches,
            native_topic_ready: Arc::new(AtomicBool::new(false)),
            native_waiting: native_batches::Waiting::default(),
            native_check_permits: Arc::new(Semaphore::new(native_batches::BLOCKING_CHECKS)),
            native_check_gate: None,
        }
    }

    /// The same state with `bodies` gzip permits in place of the replica's fixed
    /// [`MAX_CONCURRENT_GZIP_BODIES`]. The open-source server sizes it from its machine.
    pub fn with_gzip_bodies(mut self, bodies: usize) -> Self {
        self.gzip_permits = Arc::new(Semaphore::new(bodies));
        self
    }

    /// The same state with `checks` all-native batches framed on the blocking pool at once in
    /// place of [`native_batches::BLOCKING_CHECKS`]. The open-source server sizes it from its
    /// machine.
    pub fn with_blocking_checks(mut self, checks: usize) -> Self {
        self.native_check_permits = Arc::new(Semaphore::new(checks));
        self
    }

    /// The same state, refusing an Observation batch request with 503 before its body is read
    /// while `queue` holds at least [`crate::limits::QUEUE_ADMISSION_PERCENT`] of its bytes.
    /// OTLP requests are admitted as before.
    pub fn refuse_batches_while_queue_full(mut self, queue: Arc<InProcessQueue>) -> Self {
        self.batch_queue_gate = Some(queue);
        self
    }
}
