//! Where a scrape's points are written.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

/// What one write returns: `Err` with words for the log when the request was not stored.
pub type WriteFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// Takes one serialized OTLP `ExportMetricsServiceRequest` at a time, in order, each in one
/// attempt.
pub trait MetricSink: Send + Sync {
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_>;

    /// Why nothing can be written, when nothing can: a scrape then reads nothing.
    fn unconfigured(&self) -> Option<&'static str> {
        None
    }
}

/// Requests kept in memory (tests): each written one, or a refusal of every write.
#[derive(Debug, Default)]
pub struct MemorySink {
    written: Mutex<Vec<Vec<u8>>>,
    refuse: Mutex<Option<String>>,
}

impl MemorySink {
    pub fn written(&self) -> Vec<Vec<u8>> {
        self.written
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn refuse(&self, reason: Option<&str>) {
        *self.refuse.lock().unwrap_or_else(|p| p.into_inner()) = reason.map(str::to_owned);
    }
}

impl MetricSink for MemorySink {
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_> {
        Box::pin(async move {
            if let Some(reason) = self
                .refuse
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
            {
                return Err(reason);
            }
            self.written
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(request);
            Ok(())
        })
    }
}
