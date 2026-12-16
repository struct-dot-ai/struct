//! The evaluator's clock. Tests pass a [`ManualClock`]; nothing patches the
//! process clock.
//!
//! Monotonic time is seconds as `f64`, wall time a UTC [`Wall`], as in the Python process. Only
//! the loops' own sleeps and waits go through the clock; the deadlines the Python process takes
//! from asyncio's real clock (a check's 140 s cap, the drain's wait, the watermark's read timeout)
//! use tokio's timer here too.

use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;

use crate::event::Event;

/// A wall-clock time, always UTC.
pub type Wall = DateTime<Utc>;

/// Seconds as a `Duration`; negative, NaN and infinite seconds are clamped.
pub fn seconds(value: f64) -> Duration {
    if value.is_nan() || value <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX)
    }
}

/// `wall + seconds` (fractional, either sign); saturates instead of overflowing.
pub fn add_seconds(wall: Wall, value: f64) -> Wall {
    let micros = (value * 1_000_000.0).round();
    if !micros.is_finite() {
        return wall;
    }
    let delta =
        chrono::TimeDelta::microseconds(micros.clamp(i64::MIN as f64, i64::MAX as f64) as i64);
    wall.checked_add_signed(delta).unwrap_or(wall)
}

/// `(later - earlier)` in seconds, as Python's `timedelta.total_seconds()`.
pub fn seconds_between(earlier: Wall, later: Wall) -> f64 {
    let delta = later - earlier;
    match delta.num_microseconds() {
        Some(micros) => micros as f64 / 1_000_000.0,
        None => delta.num_milliseconds() as f64 / 1_000.0,
    }
}

pub trait Clock: Send + Sync + 'static {
    /// Seconds on a clock that never goes back.
    fn monotonic(&self) -> f64;
    fn now(&self) -> Wall;
    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()>;
    /// Wait for `event` at most `seconds`; true if it was set.
    fn wait<'a>(&'a self, event: &'a Event, seconds: f64) -> BoxFuture<'a, bool>;
}

/// The process clock: tokio's monotonic clock (so tests with paused time see it move) and the
/// system's wall clock.
#[derive(Debug)]
pub struct SystemClock {
    origin: tokio::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: tokio::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn monotonic(&self) -> f64 {
        // Offset by a day, so "never" (0.0) in the loops' maps is always in the past.
        86_400.0 + self.origin.elapsed().as_secs_f64()
    }

    fn now(&self) -> Wall {
        Utc::now()
    }

    fn sleep(&self, value: f64) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(seconds(value)))
    }

    fn wait<'a>(&'a self, event: &'a Event, value: f64) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if event.is_set() {
                return true;
            }
            tokio::time::timeout(seconds(value), event.wait())
                .await
                .is_ok()
        })
    }
}

/// The Python tests' `FakeClock`: moved by the test; `sleep` records how long it was asked for and
/// yields once; `wait` yields once and says whether the event is set.
#[derive(Debug)]
pub struct ManualClock {
    inner: Mutex<ManualTime>,
}

#[derive(Debug)]
struct ManualTime {
    wall: Wall,
    mono: f64,
    slept: Vec<f64>,
}

impl ManualClock {
    pub fn new(wall: Wall) -> Self {
        Self {
            inner: Mutex::new(ManualTime {
                wall,
                mono: 1000.0,
                slept: Vec::new(),
            }),
        }
    }

    fn with<T>(&self, read: impl FnOnce(&mut ManualTime) -> T) -> T {
        let mut guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        read(&mut guard)
    }

    /// Move both clocks on.
    pub fn advance(&self, by: f64) {
        self.with(|time| {
            time.mono += by;
            time.wall = add_seconds(time.wall, by);
        });
    }

    /// Set both clocks (the wall clock to `wall`, monotonic by the same step).
    pub fn set(&self, wall: Wall, mono: f64) {
        self.with(|time| {
            time.wall = wall;
            time.mono = mono;
        });
    }

    /// Every sleep asked for so far.
    pub fn slept(&self) -> Vec<f64> {
        self.with(|time| time.slept.clone())
    }
}

impl Clock for ManualClock {
    fn monotonic(&self) -> f64 {
        self.with(|time| time.mono)
    }

    fn now(&self) -> Wall {
        self.with(|time| time.wall)
    }

    fn sleep(&self, value: f64) -> BoxFuture<'static, ()> {
        self.with(|time| time.slept.push(value));
        Box::pin(tokio::task::yield_now())
    }

    fn wait<'a>(&'a self, event: &'a Event, _seconds: f64) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            event.is_set()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn seconds_are_clamped_and_walls_move_by_fractions() {
        assert_eq!(seconds(-1.0), Duration::ZERO);
        assert_eq!(seconds(f64::NAN), Duration::ZERO);
        assert_eq!(seconds(1.5), Duration::from_millis(1500));
        let t0 = Utc
            .with_ymd_and_hms(2026, 11, 10, 22, 0, 0)
            .single()
            .unwrap_or_default();
        assert_eq!(seconds_between(t0, add_seconds(t0, 150.25)), 150.25);
        assert_eq!(seconds_between(add_seconds(t0, 5.0), t0), -5.0);
    }
}
