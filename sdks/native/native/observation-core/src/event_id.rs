//! Random bytes for compact batches, straight from the OS: never prepared ahead, so a forked
//! child never reuses anything its parent drew.
#![forbid(unsafe_code)]

/// Sixteen bytes straight from the OS random source, for a compact batch's seed and a queue's
/// stream ID. A seed is used once, off the caller's thread, and a forked child must not derive it
/// from anything its parent held.
pub fn os_random() -> Option<[u8; 16]> {
    #[cfg(feature = "adapter-test-surface")]
    if FAIL_FILLS.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(feature = "adapter-test-surface")]
static FAIL_FILLS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Test surface only: make every draw from the OS random source fail, or work again.
#[cfg(feature = "adapter-test-surface")]
pub fn fail_fills(fail: bool) {
    FAIL_FILLS.store(fail, std::sync::atomic::Ordering::Release);
}
