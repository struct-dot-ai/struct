//! A message's retry timing.

/// The wait after each failed attempt; every later wait repeats the last one.
pub const DISPATCH_RETRY_SCHEDULE: [f64; 7] = [5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 900.0];
/// How long a message is retried before it is marked `exhausted`.
pub const DISPATCH_RETRY_WINDOW_SECONDS: f64 = 24.0 * 3600.0;
/// A message still undelivered this long after it was queued alerts Struct's on-call.
pub const DISPATCH_DELAYED_AFTER_SECONDS: f64 = 15.0 * 60.0;
/// One send attempt's limit (the dispatch activity's `start_to_close`).
pub const DISPATCH_ATTEMPT_TIMEOUT_SECONDS: f64 = 60.0;

/// The wait after attempt `failed_attempt` (1, 2, …) failed: 5 s, 10 s, 30 s, 1, 2, 5, 15 min, then 15 min.
pub fn dispatch_retry_delay(failed_attempt: i32) -> f64 {
    let index = (failed_attempt.max(1) as usize).min(DISPATCH_RETRY_SCHEDULE.len()) - 1;
    DISPATCH_RETRY_SCHEDULE.get(index).copied().unwrap_or(900.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedule_is_stre7146s() {
        let delays: Vec<f64> = (0..10).map(dispatch_retry_delay).collect();
        assert_eq!(
            delays,
            vec![5.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 900.0, 900.0, 900.0]
        );
    }
}
