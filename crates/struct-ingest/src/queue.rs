//! The record queue: where an accepted request is written when it is not forwarded
//! ([`RecordQueue`]).
//!
//! Each accepted request becomes one record. OTLP records go to `otlp-<signal>-<encoding>`
//! without a key. Native Observation batches go to `observation-batches` keyed by their checked
//! 16-byte seed. Queues without partitions ignore the key. Admission adds headers from what the
//! pipeline measured ([`Measures`], `Admitted::record_headers`). The handler reports success
//! only after the queue has stored the record.

use std::{future::Future, pin::Pin, time::Duration};

use crate::otlp_check::{Encoding, Signal};

pub fn topic(signal: Signal, encoding: Encoding) -> String {
    format!("otlp-{}-{}", signal.as_str(), encoding.as_str())
}

/// Why a record was not stored.
#[derive(Debug)]
pub enum QueueError {
    /// The broker or the producer's buffer could not take it in time;
    /// retrying later may succeed.
    Unavailable(String),
    /// The record is larger than the broker accepts.
    TooLarge,
}

pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<(), QueueError>> + Send + 'a>>;
pub type TopicFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;

/// What the pipeline measured of a request whose record it queues. Admission turns it into the
/// record's headers (`Admitted::record_headers`); one installation adds none. Every value comes
/// from the body ingest authenticated, never from a header its sender set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measures {
    /// What the sender sent, uncompressed: the body with gzip undone, before a compact
    /// Observation batch is rebuilt into OTLP. For a body sent without compression it equals
    /// `wire_bytes`.
    pub plain_bytes: u64,
    /// The body as received, which for a gzip sender is the compressed size.
    pub wire_bytes: u64,
    /// The spans, log records or metric data points in the body, or an Observation batch's
    /// records. `None` when ingest did not count them (a JSON body is only checked at its top
    /// level); no header is sent then.
    pub record_count: Option<u64>,
    /// What the sender sent: an OTLP signal, or `observations` for an Observation batch (a
    /// compact one is queued as OTLP logs, an all-native one as it is).
    pub signal: &'static str,
    /// How the sender encoded it: `proto`, `json`, `compact` for a compact batch, or `native`
    /// for an all-native one.
    pub encoding: &'static str,
}

/// Where accepted requests are written: Redpanda, the in-process queue
/// ([`crate::in_process`]), or a fake in tests.
pub trait RecordQueue: Send + Sync {
    /// Store `body` on `topic` with `headers`, in their order. `Ok` once the record is stored.
    fn send<'a>(
        &'a self,
        topic: &'a str,
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a>;
    /// Store `body` on `topic` as [`RecordQueue::send`] does, under `key`. A queue with partitions
    /// puts every record with one key on one partition, so its consumer reads them in order; one
    /// without (the in-process queue, tests) ignores the key.
    fn send_keyed<'a>(
        &'a self,
        topic: &'a str,
        _key: &'a [u8],
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a> {
        self.send(topic, headers, body)
    }
    /// Wait for records still in flight, for shutdown.
    fn flush(&self, timeout: Duration);
    /// Whether `topic` exists and this producer's user may see it (describe); `Err` when the
    /// broker could not say. Seeing is not writing: write permission is found by the send. A queue with no broker behind it (tests, the benchmark's null queue) says yes.
    fn topic_visible<'a>(&'a self, _topic: &'a str) -> TopicFuture<'a> {
        Box::pin(async { Ok(true) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_are_named_by_signal_and_encoding() {
        assert_eq!(
            topic(Signal::Traces, Encoding::Protobuf),
            "otlp-traces-proto"
        );
        assert_eq!(topic(Signal::Metrics, Encoding::Json), "otlp-metrics-json");
        assert_eq!(topic(Signal::Logs, Encoding::Protobuf), "otlp-logs-proto");
    }
}
