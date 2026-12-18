//! Scratch sampling counters, read by the server's sampler.
use std::sync::atomic::{AtomicI64, AtomicU64};

pub static UNPACKED_FREE_KIB: AtomicU64 = AtomicU64::new(0);
pub static UNPACKED_TOTAL_KIB: AtomicU64 = AtomicU64::new(0);
pub static UNPACKED_WAITERS: AtomicI64 = AtomicI64::new(0);
pub static BATCHES_IN_FLIGHT: AtomicI64 = AtomicI64::new(0);
pub static BATCH_MAX_MS: AtomicU64 = AtomicU64::new(0);
pub static INSERTS_OPEN: AtomicI64 = AtomicI64::new(0);
pub static INSERT_MAX_MS: AtomicU64 = AtomicU64::new(0);
pub static INSERTS_DONE: AtomicU64 = AtomicU64::new(0);
pub static INSERT_ROWS: AtomicU64 = AtomicU64::new(0);
pub static OBJ_WAIT_MAX_US: AtomicU64 = AtomicU64::new(0);
pub static OBJ_FREE_KIB: AtomicU64 = AtomicU64::new(0);
pub static BRIDGE_WAIT_MAX_US: AtomicU64 = AtomicU64::new(0);
pub static CHANNEL_FREE: AtomicU64 = AtomicU64::new(0);
pub static BRIDGE_SENT: AtomicU64 = AtomicU64::new(0);
pub static LOOP_TAKEN: AtomicU64 = AtomicU64::new(0);
pub static LOOP_POLL_US: AtomicU64 = AtomicU64::new(0);

/// Counts the time spent polling the wrapped future into `LOOP_POLL_US`.
pub struct Timed<F>(pub std::pin::Pin<Box<F>>);

impl<F: std::future::Future> std::future::Future for Timed<F> {
    type Output = F::Output;
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<F::Output> {
        let began = std::time::Instant::now();
        let out = self.0.as_mut().poll(cx);
        LOOP_POLL_US.fetch_add(began.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
        out
    }
}
