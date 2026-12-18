//! What a replica reports every `TOTALS_INTERVAL`: a `Telemetry totals` line per
//! sender, path and encoding, warnings for requests refused at capacity, definition faults,
//! batches waiting and log lines dropped, and whatever the admission reports of its own.

use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

// Tokio's clock, so tests with a paused clock move the windows too.
use tokio::time::Instant;
use tracing::warn;
use tracing_appender::non_blocking::ErrorCounter;

use crate::admission::{Admission, Admitted};
use crate::events::Event;
use crate::state::Ingest;
use crate::LOG_TARGET;

/// How often each replica logs `Telemetry totals`, one line per sender, path and encoding that
/// had requests. The two lines each request used to log at INFO are DEBUG now.
pub const TOTALS_INTERVAL: Duration = Duration::from_secs(10);

/// Requests one sender sent to one path in one encoding since the last `Telemetry totals` line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Passed every check and went to the sink (what `Ingesting telemetry` counted, one line each).
    pub received: u64,
    /// Answered `200` (what `Queued` and `Forwarded to collector` counted).
    pub accepted: u64,
    /// Body bytes as received, compressed for a gzip body; summed over `received`.
    pub body_bytes: u64,
    /// Body bytes as sent to the sink; summed over `received`.
    pub decoded_bytes: u64,
    /// The largest body as received.
    pub max_body_bytes: u64,
}

/// Sender (what admission returned), request path and encoding: an OTLP route with `proto` or
/// `json`, or the Observation batch route with `compact` or `native`.
pub type TotalsKey<S> = (S, &'static str, &'static str);

/// The totals since the last `Telemetry totals` lines.
pub struct TotalsWindow<S> {
    since: Instant,
    by_key: HashMap<TotalsKey<S>, Totals>,
}

impl<S: Admitted> TotalsWindow<S> {
    pub fn new() -> std::sync::Mutex<Self> {
        std::sync::Mutex::new(Self {
            since: Instant::now(),
            by_key: HashMap::new(),
        })
    }
}

impl<A: Admission> Ingest<A> {
    /// Counts a request that passed every check, as it goes to the sink.
    pub fn count_received(
        &self,
        sender: &A::Admitted,
        path: &'static str,
        encoding: &'static str,
        body_bytes: u64,
        decoded_bytes: usize,
    ) {
        let mut window = self.totals.lock().unwrap();
        let totals = window
            .by_key
            .entry((sender.clone(), path, encoding))
            .or_default();
        totals.received += 1;
        totals.body_bytes += body_bytes;
        totals.decoded_bytes += decoded_bytes as u64;
        totals.max_body_bytes = totals.max_body_bytes.max(body_bytes);
    }

    /// Counts a request answered `200`.
    pub fn count_accepted(&self, sender: &A::Admitted, path: &'static str, encoding: &'static str) {
        let mut window = self.totals.lock().unwrap();
        window
            .by_key
            .entry((sender.clone(), path, encoding))
            .or_default()
            .accepted += 1;
    }

    /// The totals since the last call and how long they cover, sorted for stable output.
    #[allow(clippy::type_complexity)]
    pub fn take_totals(&self) -> (Duration, Vec<(TotalsKey<A::Admitted>, Totals)>) {
        let mut window = self.totals.lock().unwrap();
        let covered = window.since.elapsed();
        window.since = Instant::now();
        let mut totals: Vec<_> = std::mem::take(&mut window.by_key).into_iter().collect();
        totals.sort_by(|a, b| a.0.cmp(&b.0));
        (covered, totals)
    }
}

/// Every `TOTALS_INTERVAL`: the `Telemetry totals` lines and admission's lines for the same
/// window, then a warning for requests refused at capacity, one for batches refused for a full
/// queue and admission's refusals, then one for log lines dropped, each only when some were since
/// the last one.
pub async fn log_totals_every<A: Admission>(state: Arc<Ingest<A>>, dropped_lines: ErrorCounter) {
    let mut tick = tokio::time::interval_at(Instant::now() + TOTALS_INTERVAL, TOTALS_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reported = 0;
    let mut refusals_reported = 0;
    let mut queue_full_reported = 0;
    loop {
        tick.tick().await;
        log_totals(&state);
        state.admission.report_totals();
        refusals_reported = log_refusals(&state, refusals_reported);
        queue_full_reported = log_queue_full_refusals(&state, queue_full_reported);
        state.admission.report_refusals();
        let dropped = dropped_lines.dropped_lines();
        if dropped > reported {
            warn!(
                target: LOG_TARGET,
                dropped_lines = dropped - reported,
                dropped_total = dropped,
                "Log lines dropped: stdout was not keeping up"
            );
            reported = dropped;
        }
    }
}

/// WARN `Observation batches refused: the queue is full` if `admit` refused any batch request
/// for a full queue since `reported`, the total the last line gave. Returns the total now
/// reported.
pub fn log_queue_full_refusals<A: Admission>(state: &Ingest<A>, reported: u64) -> u64 {
    let refused = state.refused_queue_full.load(Ordering::Relaxed);
    if refused > reported {
        warn!(
            target: LOG_TARGET,
            refused = refused - reported,
            refused_total = refused,
            "Observation batches refused: the queue is full"
        );
    }
    refused
}

/// WARN `Requests refused at capacity` if `admit` refused any request since `reported`, the total
/// the last line gave. Returns the total now reported. Refusals name no sender: they are refused
/// before the key is read.
pub fn log_refusals<A: Admission>(state: &Ingest<A>, reported: u64) -> u64 {
    let refused = state.refused_at_capacity.load(Ordering::Relaxed);
    if refused > reported {
        warn!(
            target: LOG_TARGET,
            refused = refused - reported,
            refused_total = refused,
            max_in_flight = state.max_in_flight,
            "Requests refused at capacity"
        );
    }
    refused
}

/// One `Telemetry totals` line per sender, path and encoding with requests since the last call.
/// `window_ms` is how long they cover. Before them, one `Observation definition faults` warning if
/// any compact batch hit a definition fault in that time, and one `All-native Observation batches
/// waiting` warning if any batch was answered a retryable `503`.
pub fn log_totals<A: Admission>(state: &Ingest<A>) {
    let (window, totals) = state.take_totals();
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    let (unresolved_batches, id_mismatches, lookup_failures) = state.observations.take_faults();
    let lookups_shed = state.observations.take_shed();
    if unresolved_batches + id_mismatches + lookup_failures + lookups_shed > 0 {
        warn!(
            target: LOG_TARGET,
            unresolved_batches,
            id_mismatches,
            lookup_failures,
            lookups_shed,
            window_ms,
            "Observation definition faults"
        );
    }
    let (not_enabled, topic_unavailable, check_busy, no_queue) = state.native_waiting.take();
    if not_enabled + topic_unavailable + check_busy + no_queue > 0 {
        warn!(
            target: LOG_TARGET,
            not_enabled,
            topic_unavailable,
            check_busy,
            no_queue,
            window_ms,
            "All-native Observation batches waiting"
        );
    }
    for ((sender, path, encoding), totals) in totals {
        sender.log(Event::Totals {
            path,
            encoding,
            totals: &totals,
            window_ms,
        });
    }
}
