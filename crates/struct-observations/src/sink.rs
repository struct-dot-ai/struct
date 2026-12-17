//! Where the consumer writes everything that is not a typed row: its OTLP ([`OtlpSink`]: health
//! records as logs, metric points and the header's refusal counts and ages as metrics) and its
//! dead letters ([`DeadLetterSink`]).
//!
//! Each record is handed over with `submit`, which does not wait for its acknowledgement, so a
//! batch's records are in flight together; one that fails is written again with `write_once`,
//! retried until it is acknowledged. A batch is acknowledged only after all of them are. Each
//! method is given the batch's context (see [`crate::source::Batch::context`]).

use std::future::Future;

use crate::deadletter::DeadLetter;

/// An OTLP request's signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// An `ExportLogsServiceRequest`: records under the built-in event definitions (health and
    /// preview receipts).
    Logs,
    /// An `ExportMetricsServiceRequest`: metric points, or the header's counts and ages.
    Metrics,
}

/// Why a sink did not take a record now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Its queue is full: the consumer takes the deliveries that have completed, waits a moment
    /// and submits it again.
    Full,
    /// Anything else: the consumer writes it later with `write_once`, retried until acknowledged.
    Failed,
}

/// Where the consumer's OTLP requests go.
pub trait OtlpSink<C: ?Sized>: Sync {
    /// What `submit` returns: resolves to whether the request was acknowledged.
    type Delivery: Future<Output = bool> + Send + 'static;

    /// Hand one request over without waiting for its acknowledgement; the sink copies it.
    fn submit(
        &self,
        context: &C,
        signal: Signal,
        request: &[u8],
    ) -> Result<Self::Delivery, Refused>;

    /// One attempt to write one request and have it acknowledged.
    fn write_once(
        &self,
        context: &C,
        signal: Signal,
        request: &[u8],
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Where requests of `signal` go, as log lines name it (`write to <name>`).
    fn name(&self, signal: Signal) -> &'static str;
}

/// Where the consumer's dead letters go: one refused record, or one parked batch. The sink
/// chooses the envelope.
pub trait DeadLetterSink<C: ?Sized>: Sync {
    /// What `submit` returns: resolves to whether the dead letter was acknowledged.
    type Delivery: Future<Output = bool> + Send + 'static;

    /// Hand one dead letter over without waiting for its acknowledgement; the sink copies it.
    fn submit(&self, context: &C, letter: &DeadLetter<'_>) -> Result<Self::Delivery, Refused>;

    /// One attempt to write one dead letter and have it acknowledged.
    fn write_once(
        &self,
        context: &C,
        letter: &DeadLetter<'_>,
    ) -> impl Future<Output = Result<(), String>> + Send;

    /// Where dead letters go, as log lines name it (`write to <name>`).
    fn name(&self) -> &'static str;
}
