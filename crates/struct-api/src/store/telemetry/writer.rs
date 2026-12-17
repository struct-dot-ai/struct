//! Where the server's own metric points go: [`MetricWriter`], and [`MemoryMetricWriter`] for tests.
//!
//! The server writes metric points of its own, such as a synthetic monitor's runs or a metric
//! scrape's samples, as OTLP, to where ingest hands telemetry on: the collector, or the operator's
//! Kafka. A writer takes one serialized `ExportMetricsServiceRequest` at a time and makes one
//! attempt to have it acknowledged. It neither retries nor batches: a caller that needs an order or
//! a retry makes it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// What [`MetricWriter::write_metrics`] returns.
pub type WriteFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Where the server's own metric points go.
pub trait MetricWriter: Send + Sync {
    /// Write one serialized `ExportMetricsServiceRequest`, in one attempt: `Ok` once it was
    /// acknowledged. An `Err` means it may or may not have been stored; the text names no address
    /// or credential.
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_>;

    /// Why nothing can be written, when this writer has nowhere to write; `None` when it can.
    fn unconfigured(&self) -> Option<&'static str> {
        None
    }
}

/// A writer that keeps every request it is given, in order, or refuses them while told to.
#[derive(Clone, Default)]
pub struct MemoryMetricWriter {
    written: Arc<Mutex<Vec<Vec<u8>>>>,
    refusing: Arc<Mutex<Option<String>>>,
}

impl MemoryMetricWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The requests written so far, in order.
    pub fn written(&self) -> Vec<Vec<u8>> {
        self.written.lock().unwrap().clone()
    }

    /// Refuse every later write with `error`, or take them again with `None`.
    pub fn refuse(&self, error: Option<&str>) {
        *self.refusing.lock().unwrap() = error.map(str::to_owned);
    }
}

impl MetricWriter for MemoryMetricWriter {
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_> {
        Box::pin(async move {
            if let Some(error) = self.refusing.lock().unwrap().clone() {
                return Err(error);
            }
            self.written.lock().unwrap().push(request);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_writer_keeps_requests_in_order_and_refuses_when_told() {
        let writer = MemoryMetricWriter::new();
        writer.write_metrics(vec![1]).await.unwrap();
        writer.refuse(Some("down"));
        assert_eq!(writer.write_metrics(vec![2]).await.unwrap_err(), "down");
        writer.refuse(None);
        writer.write_metrics(vec![3]).await.unwrap();
        assert_eq!(writer.written(), vec![vec![1], vec![3]]);
        assert_eq!(writer.unconfigured(), None);
    }
}
