//! The wall clock a compact record is stamped with.
//!
//! A native build reads the system clock, as it always has. A WebAssembly build has no system
//! clock: its host hands one in once with [`set_host_wall_clock`], before any capture, and until it
//! does every read fails, so no record is stamped with a made-up time.
#![forbid(unsafe_code)]

/// Nanoseconds since the Unix epoch, or `None` when the clock can't be read (before the epoch,
/// past `u64`, or no host clock yet).
#[cfg(not(target_family = "wasm"))]
pub fn unix_now_ns() -> Option<u64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
    .ok()
}

#[cfg(target_family = "wasm")]
static HOST: std::sync::OnceLock<fn() -> Option<u64>> = std::sync::OnceLock::new();

/// Nanoseconds since the Unix epoch from the host's clock, or `None` before it is set.
#[cfg(target_family = "wasm")]
pub fn unix_now_ns() -> Option<u64> {
    HOST.get().and_then(|read| read())
}

/// Sets the host's wall clock. Only the first call takes effect.
#[cfg(target_family = "wasm")]
pub fn set_host_wall_clock(read: fn() -> Option<u64>) {
    let _ = HOST.set(read);
}
