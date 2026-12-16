//! The retry backoff after a dependency error and the wake-up jitter.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

/// Retry delays after a dependency error: 1, 2, 4 and 8 seconds, then every 15.
pub const BACKOFF_STEPS: [f64; 5] = [1.0, 2.0, 4.0, 8.0, 15.0];

/// A number in `[0, 1)`, as Python's `random.random`.
pub trait Random: Send + Sync {
    fn next(&self) -> f64;
}

/// SplitMix64 seeded from the standard library's per-process random keys. Jitter only: two
/// replicas waking for one due time spread out; nothing depends on its quality.
#[derive(Debug)]
pub struct SystemRandom {
    state: Mutex<u64>,
}

impl SystemRandom {
    pub fn new() -> Self {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(std::process::id() as u64);
        Self {
            state: Mutex::new(hasher.finish()),
        }
    }
}

impl Default for SystemRandom {
    fn default() -> Self {
        Self::new()
    }
}

impl Random for SystemRandom {
    fn next(&self) -> f64 {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A fixed number, for tests that pin the jitter (`rng=lambda: 0.5`).
#[derive(Debug, Clone, Copy)]
pub struct FixedRandom(pub f64);

impl Random for FixedRandom {
    fn next(&self) -> f64 {
        self.0
    }
}

/// The process's shared generator.
pub fn system_random() -> Arc<dyn Random> {
    static SHARED: OnceLock<Arc<SystemRandom>> = OnceLock::new();
    SHARED.get_or_init(|| Arc::new(SystemRandom::new())).clone()
}

/// How long a loop waits after a failed round: 1, 2, 4, 8, then 15 s, each ±20%.
///
/// A loop never exits on a dependency error (Postgres, ClickHouse, the API server); it waits and
/// tries again for as long as the outage lasts.
#[derive(Clone)]
pub struct DependencyBackoff {
    failures: u32,
    rng: Arc<dyn Random>,
}

impl std::fmt::Debug for DependencyBackoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DependencyBackoff")
            .field("failures", &self.failures)
            .finish()
    }
}

impl Default for DependencyBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl DependencyBackoff {
    pub fn new() -> Self {
        Self::with_rng(system_random())
    }

    pub fn with_rng(rng: Arc<dyn Random>) -> Self {
        Self { failures: 0, rng }
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Record a failure; the delay before the next try.
    pub fn failed(&mut self) -> f64 {
        let index = (self.failures as usize).min(BACKOFF_STEPS.len() - 1);
        let step = BACKOFF_STEPS.get(index).copied().unwrap_or(15.0);
        self.failures = self.failures.saturating_add(1);
        step * (0.8 + 0.4 * self.rng.next())
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
    }
}

/// A random wait in `[0, limit_seconds)`: two replicas waking for the same due time spread out.
pub fn jitter(limit_seconds: f64, rng: &dyn Random) -> f64 {
    limit_seconds.max(0.0) * rng.next()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `test_the_dependency_backoff_is_1_2_4_8_then_every_15_seconds`
    #[test]
    fn the_dependency_backoff_is_1_2_4_8_then_every_15_seconds() {
        let mut backoff = DependencyBackoff::with_rng(Arc::new(FixedRandom(0.5)));
        let delays: Vec<f64> = (0..7).map(|_| backoff.failed()).collect();
        assert_eq!(delays, vec![1.0, 2.0, 4.0, 8.0, 15.0, 15.0, 15.0]);
        backoff.succeeded();
        assert_eq!(backoff.failed(), 1.0);
    }

    #[test]
    fn the_jitter_is_plus_or_minus_twenty_percent_and_never_negative() {
        let mut low = DependencyBackoff::with_rng(Arc::new(FixedRandom(0.0)));
        let mut high = DependencyBackoff::with_rng(Arc::new(FixedRandom(0.999_999)));
        assert!((low.failed() - 0.8).abs() < 1e-9);
        assert!((high.failed() - 1.2).abs() < 1e-5);
        assert_eq!(jitter(-1.0, &FixedRandom(0.5)), 0.0);
        assert_eq!(jitter(0.2, &FixedRandom(0.5)), 0.1);
        let random = SystemRandom::new();
        for _ in 0..1000 {
            let value = random.next();
            assert!((0.0..1.0).contains(&value));
        }
    }
}
