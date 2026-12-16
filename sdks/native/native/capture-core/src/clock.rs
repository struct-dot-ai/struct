//! Clocks and expiry. A temporary overlay's deadline must survive a suspended process and a
//! changed wall clock, so it uses an elapsed clock that keeps counting through system suspend.
//! Where no such clock exists, temporary capture is unavailable rather than quietly unbounded.

use std::time::Instant;

/// Nanoseconds on some fixed, non-decreasing timeline.
pub trait ElapsedClock {
    fn now_ns(&self) -> u64;
}

/// No clock that includes system suspend is available on this platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockUnavailable;

/// Elapsed time including system suspend: `CLOCK_BOOTTIME` on Linux and `CLOCK_MONOTONIC_RAW`
/// on macOS, which Apple documents as continuing while asleep. `CLOCK_UPTIME_RAW` and Rust's
/// `Instant` stop during sleep on macOS, and Linux's `CLOCK_MONOTONIC` also stops.
#[derive(Clone, Copy, Debug)]
pub struct SuspendAwareClock {
    _probed: (),
}

impl SuspendAwareClock {
    /// Probes the clock once, so an unusable one is reported before any overlay relies on it.
    pub fn new() -> Result<Self, ClockUnavailable> {
        sys::read_ns()
            .map(|_| Self { _probed: () })
            .ok_or(ClockUnavailable)
    }
}

impl ElapsedClock for SuspendAwareClock {
    /// A read that fails after a successful probe reports the end of time, which expires every
    /// deadline. Failing closed stops capture rather than letting it outlive its overlay.
    fn now_ns(&self) -> u64 {
        fail_closed(sys::read_ns())
    }
}

fn fail_closed(reading: Option<u64>) -> u64 {
    reading.unwrap_or(FAILED_READ)
}

/// The end of time, which is what a failed read reports.
const FAILED_READ: u64 = u64::MAX;

/// Elapsed time for `duration_*` reads. It needs no platform support, so durations keep
/// working where temporary capture isn't available.
#[derive(Clone, Copy, Debug)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ElapsedClock for MonotonicClock {
    fn now_ns(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

/// A contributor's expiry mapped onto the local suspend-aware clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpiryDeadline {
    generation: u64,
    deadline_ns: u64,
}

impl ExpiryDeadline {
    /// `request-start elapsed + max(0, expiresAt − serverNow)`. Measuring from the request's
    /// start means network transit can only make expiry early, never late.
    pub fn from_server_times(
        generation: u64,
        request_started_ns: u64,
        expires_at_unix_ns: i64,
        server_now_unix_ns: i64,
    ) -> Self {
        let remaining = expires_at_unix_ns.saturating_sub(server_now_unix_ns);
        let remaining = u64::try_from(remaining).unwrap_or(0);
        // A request timed by a failed clock read has no real start, and adding to it would give
        // a deadline nothing can pass once the clock recovers. It expires instead.
        let deadline_ns = if request_started_ns == FAILED_READ {
            0
        } else {
            request_started_ns.saturating_add(remaining)
        };
        Self {
            generation,
            deadline_ns,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn deadline_ns(&self) -> u64 {
        self.deadline_ns
    }

    /// Merges a newer response. Polling the same generation can only move the deadline
    /// earlier. Only a new generation, meaning an explicit extension, can move it later. A
    /// response from an older generation is ignored.
    pub fn reconcile(self, update: Self) -> Self {
        if update.generation > self.generation {
            return update;
        }
        if update.generation < self.generation {
            return self;
        }
        Self {
            generation: self.generation,
            deadline_ns: self.deadline_ns.min(update.deadline_ns),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpiryStatus {
    Open,
    /// At or past the deadline, including a process resuming from suspend after it passed.
    Expired,
    /// No reliable clock, so temporary capture must not run.
    ClockUnavailable,
}

/// Checks before admission and before selected capture, as well as in background cleanup.
pub fn check_expiry<C: ElapsedClock>(clock: Option<&C>, deadline: &ExpiryDeadline) -> ExpiryStatus {
    match clock {
        None => ExpiryStatus::ClockUnavailable,
        Some(clock) if clock.now_ns() >= deadline.deadline_ns => ExpiryStatus::Expired,
        Some(_) => ExpiryStatus::Open,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;

    pub(super) fn read_ns() -> Option<u64> {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid, exclusive `timespec` for the duration of the call, and
        // `clock_gettime` only writes to it. An unsupported clock returns nonzero.
        let status = unsafe { libc::clock_gettime(CLOCK, &mut now) };
        if status != 0 {
            return None;
        }
        let seconds = u64::try_from(now.tv_sec).ok()?;
        let nanos = u64::try_from(now.tv_nsec).ok()?;
        seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod sys {
    pub(super) fn read_ns() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_clock_read_expires_every_deadline() {
        let deadline = ExpiryDeadline::from_server_times(1, 0, i64::MAX, 0);
        assert!(fail_closed(None) >= deadline.deadline_ns());
        assert_eq!(fail_closed(Some(7)), 7);
    }

    #[test]
    fn a_request_timed_by_a_failed_read_is_already_expired() {
        let deadline = ExpiryDeadline::from_server_times(1, FAILED_READ, 60, 0);
        assert_eq!(deadline.deadline_ns(), 0);
    }
}
