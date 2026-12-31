//! The telemetry watermark: the time up to which telemetry is known to have landed
//! after accounting for consumer lag and a safety margin.
//!
//! ```text
//! watermark = now - max(consumer lag, assumed lag) - WATERMARK_MARGIN_SECONDS (30 s)
//! ```
//!
//! The assumed lag (`MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS`, 120 s) is a floor and the
//! fallback: a reading can only make checks wait longer. When the lag can't be read, after a good
//! reading the watermark assumes no progress since it (its lag plus the time since, never less
//! than the floor) for up to [`LAST_READING_HOLD_SECONDS`], then the floor. One reading is reused
//! for [`CACHE_SECONDS`], shared by concurrent callers, and a failed one is cached too.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use crate::clock::{add_seconds, seconds, seconds_between, Clock, Wall};
use crate::logline::{iso, py_fixed, truncate};
use crate::signals::{Metric, Signals};

/// Seconds kept behind the measured lag.
pub const WATERMARK_MARGIN_SECONDS: f64 = 30.0;
/// The least lag a reading uses, and the lag it assumes when the source can't say.
pub const ASSUMED_LAG_SECONDS: f64 = 120.0;
/// How long one lag reading is reused.
pub const CACHE_SECONDS: f64 = 5.0;
/// How long one read of the lag source may take before the reading assumes the lag.
pub const LAG_READ_TIMEOUT_SECONDS: f64 = 2.0;
/// After a good reading, how long failed reads assume the collector has made no progress since it.
pub const LAST_READING_HOLD_SECONDS: f64 = 600.0;

const _: () = assert!(
    CACHE_SECONDS < WATERMARK_MARGIN_SECONDS,
    "a cached lag must stay inside the margin"
);

/// Where telemetry's consumer lag is read from (`ConsumerLagSource`).
pub trait ConsumerLagSource: Send + Sync {
    /// How far behind the consumers are, in seconds of record age: `Ok(None)` when the source never
    /// knows (the open-source build's fixed lag), `Err(why)` when this read failed.
    fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>>;
    /// Close the source's connections, if it has any.
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// `MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE=none`: it never knows the lag, so every reading assumes it.
#[derive(Debug, Default)]
pub struct UnreadableConsumerLag;

impl ConsumerLagSource for UnreadableConsumerLag {
    fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// One reading: telemetry up to `at` has landed.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryWatermark {
    pub at: Wall,
    /// The lag the hold uses: the reading or the floor, whichever is larger; or what was assumed.
    pub lag_seconds: f64,
    /// False when the lag couldn't be read just now and was assumed.
    pub lag_read: bool,
    /// The lag the source read, when it read one (it may be below the floor).
    pub measured_lag_seconds: Option<f64>,
}

impl TelemetryWatermark {
    /// Whether the telemetry for a check of `due_at` has landed.
    pub fn covers(&self, due_at: Wall) -> bool {
        due_at <= self.at
    }
}

/// What the loops read the watermark through (the service, or a test's fake).
pub trait Watermark: Send + Sync {
    fn current(&self) -> BoxFuture<'_, TelemetryWatermark>;
}

#[derive(Default)]
struct WatermarkState {
    /// (read at, lag or None)
    cached: Option<(f64, Option<f64>)>,
    /// (read at, lag) of the last good read.
    last_read: Option<(f64, f64)>,
    failing: bool,
}

/// Reads the watermark, reusing one lag reading for [`CACHE_SECONDS`]
/// (`TelemetryWatermarkService`).
pub struct TelemetryWatermarkService {
    source: Arc<dyn ConsumerLagSource>,
    clock: Arc<dyn Clock>,
    pub assumed_lag_seconds: f64,
    hold_seconds: f64,
    read_lock: tokio::sync::Mutex<()>,
    state: Mutex<WatermarkState>,
}

impl TelemetryWatermarkService {
    /// `assumed_lag_seconds`: the floor of every reading and the lag assumed when the source can't
    /// say. Refuses a value that isn't a non-negative number of seconds.
    pub fn new(
        source: Arc<dyn ConsumerLagSource>,
        clock: Arc<dyn Clock>,
        assumed_lag_seconds: f64,
    ) -> Result<Self, String> {
        if !assumed_lag_seconds.is_finite() || assumed_lag_seconds < 0.0 {
            return Err(format!(
                "The assumed consumer lag must be a non-negative number of seconds, not {assumed_lag_seconds}"
            ));
        }
        Ok(Self {
            source,
            clock,
            assumed_lag_seconds,
            hold_seconds: LAST_READING_HOLD_SECONDS,
            read_lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(WatermarkState::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, WatermarkState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The watermark now: now minus the lag (never less than the assumed lag) minus the margin.
    pub async fn current_watermark(&self) -> TelemetryWatermark {
        let lag = self.lag().await;
        let applied = match lag {
            Some(lag) => lag.max(self.assumed_lag_seconds),
            None => {
                let mut applied = self.assumed_lag_seconds;
                if let Some((read_at, last_lag)) = self.state().last_read {
                    let since = self.clock.monotonic() - read_at;
                    if since <= self.hold_seconds {
                        // No progress since the last good reading: its lag has grown by the time since.
                        applied = applied.max(last_lag + since);
                    }
                }
                applied
            }
        };
        TelemetryWatermark {
            at: add_seconds(self.clock.now(), -(applied + WATERMARK_MARGIN_SECONDS)),
            lag_seconds: applied,
            lag_read: lag.is_some(),
            measured_lag_seconds: lag,
        }
    }

    /// Close the source's connections.
    pub async fn close(&self) {
        self.source.close().await;
    }

    fn fresh(&self) -> Option<Option<f64>> {
        let now = self.clock.monotonic();
        self.state()
            .cached
            .filter(|(read_at, _)| now - read_at < CACHE_SECONDS)
            .map(|(_, lag)| lag)
    }

    async fn lag(&self) -> Option<f64> {
        if let Some(cached) = self.fresh() {
            return cached;
        }
        let _reading = self.read_lock.lock().await;
        if let Some(cached) = self.fresh() {
            return cached; // another caller read it while this one waited
        }
        let lag = self.read().await;
        self.state().cached = Some((self.clock.monotonic(), lag));
        lag
    }

    async fn read(&self) -> Option<f64> {
        let answer = tokio::time::timeout(
            seconds(LAG_READ_TIMEOUT_SECONDS),
            self.source.read_lag_seconds(),
        )
        .await;
        let lag = match answer {
            Err(_) => {
                self.note(Some("TimeoutError: ".to_string()));
                return None;
            }
            Ok(Err(error)) => {
                self.note(Some(error));
                return None;
            }
            Ok(Ok(None)) => return None,
            Ok(Ok(Some(lag))) => lag,
        };
        if !lag.is_finite() || lag < 0.0 {
            self.note(Some(format!("not a lag in seconds: {lag}")));
            return None;
        }
        self.note(None);
        let now = self.clock.monotonic();
        self.state().last_read = Some((now, lag));
        Some(lag)
    }

    /// Log when reads start failing and when they recover, not on every read.
    fn note(&self, failed: Option<String>) {
        let mut state = self.state();
        match (&failed, state.failing) {
            (Some(error), false) => {
                let (last, hold) = match state.last_read {
                    None => ("none".to_string(), 0.0),
                    Some((_, lag)) => (py_fixed(lag, 0), self.hold_seconds),
                };
                tracing::warn!(
                    "telemetry_watermark.lag_unreadable assumed_lag_seconds={} last_read_lag_seconds={} \
                     hold_seconds={} error={}",
                    py_fixed(self.assumed_lag_seconds, 0),
                    last,
                    py_fixed(hold, 0),
                    truncate(error, 200)
                );
            }
            (None, true) => tracing::info!("telemetry_watermark.lag_readable"),
            _ => {}
        }
        state.failing = failed.is_some();
    }
}

impl Watermark for TelemetryWatermarkService {
    fn current(&self) -> BoxFuture<'_, TelemetryWatermark> {
        Box::pin(self.current_watermark())
    }
}

/// The "data delayed" signal (`report_data_delayed`): a monitor's due point waits until the
/// watermark passes it. Counts `monitor_evaluator_data_delayed_total{evaluation_context, lag}` (`read`,
/// `assumed`, or `poll` for a point waiting for the hosted cloud metric poll) and logs
/// `monitor.check_data_delayed`. Never raises.
pub fn report_data_delayed(
    signals: &Signals,
    context_key: &str,
    monitor_id: &str,
    due_at: Wall,
    watermark: &TelemetryWatermark,
    waits_for_poll: bool,
    poll_read_through: Option<Wall>,
) {
    let lag = if waits_for_poll {
        "poll"
    } else if watermark.lag_read {
        "read"
    } else {
        "assumed"
    };
    let measured = watermark
        .measured_lag_seconds
        .map(|value| py_fixed(value, 0))
        .unwrap_or_else(|| "none".to_string());
    // The line every other held point writes is unchanged; a point waiting for the poll adds a field.
    let poll = if waits_for_poll {
        format!(
            " poll_read_through={}",
            poll_read_through
                .map(iso)
                .unwrap_or_else(|| "none".to_string())
        )
    } else {
        String::new()
    };
    tracing::info!(
        "monitor.check_data_delayed{} monitor_id={} due_at={} watermark={} lag_seconds={} lag={} \
         measured_lag_seconds={}{}",
        signals.words().field(&context_key),
        monitor_id,
        iso(due_at),
        iso(watermark.at),
        py_fixed(watermark.lag_seconds, 0),
        lag,
        measured,
        poll
    );
    signals.count(
        Metric::DataDelayedTotal,
        vec![
            ("evaluation_context", context_key.to_string()),
            ("lag", lag.to_string()),
        ],
        1.0,
    );
}

/// How long `due_at` still waits for the watermark `watermark`, in seconds (0 when it has passed).
pub fn wait_for(watermark: &TelemetryWatermark, due_at: Wall) -> f64 {
    seconds_between(watermark.at, due_at).max(0.0)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::clock::ManualClock;
    use crate::fakes::logs::Capture;
    use crate::signals::RecordingMetrics;

    fn now() -> Wall {
        Utc.with_ymd_and_hms(2026, 11, 4, 14, 0, 0)
            .single()
            .unwrap()
    }

    /// A lag source answering in turn (the last answer repeats) and counting its reads (`_Lag`).
    struct Answers {
        answers: Mutex<VecDeque<Result<Option<f64>, String>>>,
        reads: AtomicUsize,
    }

    impl Answers {
        fn new(answers: Vec<Result<Option<f64>, String>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                reads: AtomicUsize::new(0),
            })
        }
    }

    impl ConsumerLagSource for Answers {
        fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let mut answers = self.answers.lock().unwrap();
            let answer = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers[0].clone()
            };
            Box::pin(async move { answer })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn service(
        source: Arc<dyn ConsumerLagSource>,
        clock: &Arc<ManualClock>,
        assumed: f64,
    ) -> TelemetryWatermarkService {
        TelemetryWatermarkService::new(source, clock.clone(), assumed).unwrap()
    }

    fn clock() -> Arc<ManualClock> {
        let clock = Arc::new(ManualClock::new(now()));
        clock.set(now(), 100.0);
        clock
    }

    #[tokio::test]
    async fn with_no_readable_lag_the_watermark_assumes_two_minutes() {
        let watermark = service(
            Arc::new(UnreadableConsumerLag),
            &clock(),
            ASSUMED_LAG_SECONDS,
        )
        .current_watermark()
        .await;
        assert_eq!(
            watermark,
            TelemetryWatermark {
                at: add_seconds(now(), -150.0),
                lag_seconds: 120.0,
                lag_read: false,
                measured_lag_seconds: None
            }
        );
        assert!(watermark.covers(add_seconds(now(), -150.0)));
        assert!(!watermark.covers(add_seconds(now(), -149.0)));
    }

    #[tokio::test]
    async fn a_lag_read_below_the_floor_still_holds_checks_150_seconds() {
        let watermark = service(
            Answers::new(vec![Ok(Some(12.5))]),
            &clock(),
            ASSUMED_LAG_SECONDS,
        )
        .current_watermark()
        .await;
        assert_eq!(
            watermark,
            TelemetryWatermark {
                at: add_seconds(now(), -150.0),
                lag_seconds: 120.0,
                lag_read: true,
                measured_lag_seconds: Some(12.5)
            }
        );
    }

    #[tokio::test]
    async fn a_lag_read_above_the_floor_holds_the_watermark_back_by_the_lag_and_the_margin() {
        let watermark = service(
            Answers::new(vec![Ok(Some(570.0))]),
            &clock(),
            ASSUMED_LAG_SECONDS,
        )
        .current_watermark()
        .await;
        assert_eq!(
            watermark,
            TelemetryWatermark {
                at: add_seconds(now(), -600.0),
                lag_seconds: 570.0,
                lag_read: true,
                measured_lag_seconds: Some(570.0)
            }
        );
    }

    #[tokio::test]
    async fn lowering_the_setting_lowers_the_floor_and_the_fallback_together() {
        let read = service(Answers::new(vec![Ok(Some(12.5))]), &clock(), 0.0)
            .current_watermark()
            .await;
        let unread = service(Arc::new(UnreadableConsumerLag), &clock(), 0.0)
            .current_watermark()
            .await;
        assert_eq!(
            (read.at, read.lag_seconds),
            (add_seconds(now(), -42.5), 12.5)
        );
        assert_eq!(
            (unread.at, unread.lag_read),
            (add_seconds(now(), -30.0), false)
        );
        assert!(
            TelemetryWatermarkService::new(Arc::new(UnreadableConsumerLag), clock(), -1.0).is_err()
        );
    }

    #[tokio::test]
    async fn after_a_good_reading_failed_reads_assume_no_progress_for_ten_minutes_then_the_floor() {
        for last_lag in [5.0, 300.0] {
            let clock = clock();
            let source = Answers::new(vec![
                Ok(Some(last_lag)),
                Err("RuntimeError: broker restarting".to_string()),
            ]);
            let service = service(source, &clock, ASSUMED_LAG_SECONDS);
            let good = service.current_watermark().await;
            assert!(good.lag_read && good.measured_lag_seconds == Some(last_lag));
            let mut readings = Vec::new();
            for since in [
                CACHE_SECONDS,
                200.0,
                LAST_READING_HOLD_SECONDS,
                LAST_READING_HOLD_SECONDS + 1.0,
            ] {
                clock.set(add_seconds(now(), since), 100.0 + since);
                readings.push((since, service.current_watermark().await));
            }
            for (since, reading) in &readings {
                assert!(!reading.lag_read && reading.measured_lag_seconds.is_none());
                let expected = if *since <= LAST_READING_HOLD_SECONDS {
                    ASSUMED_LAG_SECONDS.max(last_lag + since)
                } else {
                    ASSUMED_LAG_SECONDS
                };
                assert!((reading.lag_seconds - expected).abs() < 1e-9, "{since}");
                assert_eq!(
                    reading.at,
                    add_seconds(add_seconds(now(), *since), -(expected + 30.0))
                );
            }
            let hold_end = readings[2].1.at;
            if last_lag > ASSUMED_LAG_SECONDS {
                // A backlog: the watermark doesn't move while reads fail.
                assert!(
                    readings[0].1.at == good.at
                        && readings[1].1.at == good.at
                        && hold_end == good.at
                );
            } else {
                // Below the floor: it advances until the lag plus the time since reaches the floor.
                assert!(
                    good.at < readings[0].1.at
                        && readings[0].1.at < readings[1].1.at
                        && readings[1].1.at == hold_end
                );
            }
        }
    }

    #[tokio::test]
    async fn one_reading_is_reused_for_five_seconds_while_the_watermark_follows_the_clock() {
        let clock = clock();
        let source = Answers::new(vec![Ok(Some(10.0)), Ok(Some(600.0))]);
        let service = service(source.clone(), &clock, ASSUMED_LAG_SECONDS);
        let first = service.current_watermark().await;
        clock.advance(CACHE_SECONDS - 0.5);
        let reused = service.current_watermark().await;
        clock.advance(0.5);
        let reread = service.current_watermark().await;
        assert_eq!(source.reads.load(Ordering::SeqCst), 2);
        assert_eq!(reused.measured_lag_seconds, Some(10.0));
        assert_eq!(reused.at, add_seconds(first.at, CACHE_SECONDS - 0.5));
        assert_eq!(reread.lag_seconds, 600.0);
        assert_eq!(reread.at, add_seconds(clock.now(), -630.0));
    }

    #[tokio::test]
    async fn a_failing_or_nonsense_reading_assumes_two_minutes_and_is_cached_too() {
        for answer in [
            Err("RuntimeError: broker unreachable".to_string()),
            Ok(Some(-1.0)),
            Ok(Some(f64::NAN)),
            Ok(Some(f64::INFINITY)),
        ] {
            let clock = clock();
            let source = Answers::new(vec![answer]);
            let service = service(source.clone(), &clock, ASSUMED_LAG_SECONDS);
            let first = service.current_watermark().await;
            let second = service.current_watermark().await;
            assert_eq!(
                (first.lag_read, first.lag_seconds),
                (false, ASSUMED_LAG_SECONDS)
            );
            assert_eq!(second, first);
            assert_eq!(source.reads.load(Ordering::SeqCst), 1); // a broken source is asked at most once per cache period
        }
    }

    struct Hung;

    impl ConsumerLagSource for Hung {
        fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>> {
            Box::pin(futures::future::pending())
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_never_answers_times_out_and_assumes_two_minutes() {
        let started = tokio::time::Instant::now();
        let watermark = service(Arc::new(Hung), &clock(), ASSUMED_LAG_SECONDS)
            .current_watermark()
            .await;
        assert_eq!(
            (watermark.lag_read, watermark.lag_seconds),
            (false, ASSUMED_LAG_SECONDS)
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(2));
    }

    /// A source whose first read waits for `release`; it counts its reads.
    struct Slow {
        release: tokio::sync::Notify,
        reads: AtomicUsize,
    }

    impl ConsumerLagSource for Slow {
        fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>> {
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if read == 0 {
                    self.release.notified().await;
                }
                Ok(Some(5.0 + read as f64))
            })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_read() {
        let source = Arc::new(Slow {
            release: tokio::sync::Notify::new(),
            reads: AtomicUsize::new(0),
        });
        let service = Arc::new(service(source.clone(), &clock(), ASSUMED_LAG_SECONDS));
        let first = tokio::spawn({
            let service = service.clone();
            async move { service.current_watermark().await }
        });
        tokio::task::yield_now().await;
        let second = tokio::spawn({
            let service = service.clone();
            async move { service.current_watermark().await }
        });
        tokio::task::yield_now().await;
        source.release.notify_one();
        let readings = [first.await.unwrap(), second.await.unwrap()];
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
        assert!(readings
            .iter()
            .all(|reading| reading.measured_lag_seconds == Some(5.0)));
    }

    #[tokio::test]
    async fn a_caller_cancelled_mid_read_cancels_its_read_and_the_next_caller_reads_again() {
        let source = Arc::new(Slow {
            release: tokio::sync::Notify::new(),
            reads: AtomicUsize::new(0),
        });
        let service = Arc::new(service(source.clone(), &clock(), ASSUMED_LAG_SECONDS));
        let owner = tokio::spawn({
            let service = service.clone();
            async move { service.current_watermark().await }
        });
        tokio::task::yield_now().await;
        let waiter = tokio::spawn({
            let service = service.clone();
            async move { service.current_watermark().await }
        });
        tokio::task::yield_now().await;
        owner.abort();
        assert!(owner.await.is_err());
        let reading = waiter.await.unwrap(); // the owner's cancellation released the read to it
        let again = service.current_watermark().await; // and its reading is cached
        assert_eq!(source.reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            (reading.measured_lag_seconds, reading.lag_read),
            (Some(6.0), true)
        );
        assert_eq!(again.measured_lag_seconds, reading.measured_lag_seconds);
    }

    #[test]
    fn a_held_back_due_point_reports_data_delayed_with_whether_the_lag_was_read() {
        let _logging = Capture::install();
        let sink = Arc::new(RecordingMetrics::default());
        let signals = Signals::new(Some(sink.clone()), "eval-a");
        let watermark = TelemetryWatermark {
            at: add_seconds(now(), -150.0),
            lag_seconds: 120.0,
            lag_read: false,
            measured_lag_seconds: None,
        };
        report_data_delayed(
            &signals,
            "t_demo123",
            "m_demo1",
            add_seconds(now(), -60.0),
            &watermark,
            false,
            None,
        );
        assert_eq!(
            sink.total(
                "monitor_evaluator_data_delayed_total",
                &[
                    ("evaluation_context", "t_demo123"),
                    ("lag", "assumed"),
                    ("engine", "rust")
                ]
            ),
            1.0
        );
        let read = TelemetryWatermark {
            lag_read: true,
            ..watermark.clone()
        };
        report_data_delayed(&signals, "t_demo123", "m_demo1", now(), &read, true, None);
        assert_eq!(
            sink.total("monitor_evaluator_data_delayed_total", &[("lag", "poll")]),
            1.0
        );
        assert_eq!(wait_for(&watermark, now()), 150.0);
    }
}
