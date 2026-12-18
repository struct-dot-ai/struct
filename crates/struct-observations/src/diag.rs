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
