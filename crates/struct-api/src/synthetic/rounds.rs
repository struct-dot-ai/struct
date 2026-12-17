//! The schedule: once a minute, the synthetic monitors that are due, and one run of each.
//!
//! A round is given its tick, the time it started. What is due is judged at the tick, and the next
//! due time is counted from it ([`next_due`]), so neither depends on how long a run waited to
//! start. Each run is its own task, so one slow endpoint holds up no other. One run, in order:
//!
//! 1. **Claim it** ([`SyntheticStore::claim`]) until the end of the time the run has
//!    ([`RUN_BUDGET`]).
//! 2. **Make the request**: an attempt, and once more when it fails.
//! 3. **Record it** ([`SyntheticStore::record_run`]), which returns the failed runs in a row.
//! 4. **Write its points** with that count, through the server's [`MetricWriter`], once more
//!    when the first write fails.
//!
//! The row is the truth and the points follow it. A run recorded and then not written (the write
//! failed or the process died in between) is missing from the series; it is never written with a
//! count the row does not have.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::otlp::{run_request_bytes, Identity};
use super::store::{RunRecord, SyntheticRecord};
use super::{Assertions, Request, Runner, DEFAULT_TIMEOUT_SECONDS};

/// How often the schedule looks for due synthetic monitors.
pub const TICK: Duration = Duration::from_secs(60);
/// How much before a whole interval after its tick a synthetic monitor is due again, so the tick
/// an interval later always finds it due.
pub const TICK_SLACK: Duration = Duration::from_secs(5);
/// The time a run has for everything, from the round's start.
pub const RUN_BUDGET: Duration = Duration::from_secs(55);
/// The part of a run's time kept for recording it and writing its points.
pub const PERSIST: Duration = Duration::from_secs(8);
/// The least each of those two writes is given, however little of the run's time is left.
pub const MIN_WRITE: Duration = Duration::from_millis(500);
/// How many times a run's points are written before the run is said unstored.
pub const WRITES: usize = 2;
/// How many runs one round makes at once.
pub const RUNS_AT_ONCE: usize = 16;
/// Where the rounds log.
pub const LOG_TARGET: &str = "struct_api::synthetic";

/// When the run after the one of the tick `tick` is due: an interval later, less [`TICK_SLACK`].
pub fn next_due(tick: DateTime<Utc>, interval_seconds: i64) -> DateTime<Utc> {
    tick + chrono::Duration::seconds(interval_seconds)
        - chrono::Duration::from_std(TICK_SLACK).unwrap_or_default()
}

/// The most a run can take: two attempts, the pause between them, and recording and writing.
pub fn run_time_needed(timeout_seconds: i64, retry_pause: Duration) -> Duration {
    Duration::from_secs(2 * timeout_seconds.max(0) as u64) + retry_pause + PERSIST
}

/// How one run went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Made, recorded and written.
    Passed,
    Failed,
    /// Made and recorded, but its points were not acknowledged.
    Unstored,
    /// Removed or turned off.
    Gone,
    /// The server has nowhere to write points: nothing was run.
    Unwritable,
    /// Too little time was left to make it; it is still due.
    Late,
    /// Another run has it, or it already ran.
    NotDue,
    /// Its stored headers can't be opened; due again once this run's time is up.
    Unreadable,
    /// The request did not end in the run's time; due again once that time is up.
    Busy,
    /// A later run was recorded first.
    Superseded,
    /// The store did not take the result in the run's time; due again once that time is up.
    Unrecorded,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Unstored => "unstored",
            Outcome::Gone => "gone",
            Outcome::Unwritable => "unwritable",
            Outcome::Late => "late",
            Outcome::NotDue => "not_due",
            Outcome::Unreadable => "unreadable",
            Outcome::Busy => "busy",
            Outcome::Superseded => "superseded",
            Outcome::Unrecorded => "unrecorded",
        }
    }
}

impl Runner {
    /// The request a stored synthetic monitor sends, its headers opened.
    pub fn request(&self, record: &SyntheticRecord) -> Result<Request, String> {
        let headers = self
            .synthetics
            .open(&record.id, record.headers.as_deref())?;
        Ok(request_of(record, headers))
    }

    /// One round at `tick`: every synthetic monitor that is due, run at once, up to
    /// [`RUNS_AT_ONCE`] at a time. Ends when every run has ended, within [`RUN_BUDGET`].
    pub async fn round(&self, tick: DateTime<Utc>) -> Result<Vec<(String, Outcome)>, String> {
        if let Some(reason) = self.writer.unconfigured() {
            tracing::warn!(target: LOG_TARGET, reason, "synthetic_monitor.writer_unconfigured: nothing run");
            return Ok(Vec::new());
        }
        let due = self
            .synthetics
            .store
            .due(tick)
            .await
            .map_err(|error| error.to_string())?;
        let ends = Instant::now() + RUN_BUDGET;
        let room = Arc::new(Semaphore::new(RUNS_AT_ONCE));
        let mut runs = JoinSet::new();
        for record in due {
            let runner = self.clone();
            let room = room.clone();
            runs.spawn(async move {
                let _place = room.acquire_owned().await;
                let left = ends.saturating_duration_since(Instant::now());
                let outcome = runner.run_monitor(&record.id, tick, left).await;
                (record.id, outcome)
            });
        }
        let mut outcomes = Vec::new();
        while let Some(done) = runs.join_next().await {
            if let Ok(done) = done {
                outcomes.push(done);
            }
        }
        Ok(outcomes)
    }

    /// Make the run of one synthetic monitor due at the tick `tick`, within `budget` from now for
    /// all of it.
    pub async fn run_monitor(&self, id: &str, tick: DateTime<Utc>, budget: Duration) -> Outcome {
        let outcome = self.run_inner(id, tick, budget).await;
        let level_warn = !matches!(
            outcome,
            Outcome::Passed | Outcome::Failed | Outcome::NotDue | Outcome::Gone
        );
        if level_warn {
            tracing::warn!(target: LOG_TARGET, monitor_id = id, outcome = outcome.as_str(), "synthetic_monitor.run");
        } else {
            tracing::info!(target: LOG_TARGET, monitor_id = id, outcome = outcome.as_str(), "synthetic_monitor.run");
        }
        outcome
    }

    async fn run_inner(&self, id: &str, tick: DateTime<Utc>, budget: Duration) -> Outcome {
        let started = Utc::now();
        let ends = Instant::now() + budget;
        if self.writer.unconfigured().is_some() {
            return Outcome::Unwritable;
        }
        let store = &self.synthetics.store;
        let record = match store.get(id).await {
            Ok(Some(record)) if record.enabled => record,
            Ok(_) => return Outcome::Gone,
            Err(_) => return Outcome::Busy,
        };
        let needed = run_time_needed(record.timeout_seconds, self.synthetics.retry_pause);
        if budget < needed {
            return Outcome::Late;
        }
        let until = started + chrono::Duration::from_std(budget).unwrap_or_default();
        let claimed = match store.claim(id, tick, until).await {
            Ok(Some(claimed)) => claimed,
            Ok(None) => return Outcome::NotDue,
            Err(_) => return Outcome::Busy,
        };
        let Ok(request) = self.request(&claimed) else {
            return Outcome::Unreadable;
        };
        let made = ends
            .saturating_duration_since(Instant::now())
            .saturating_sub(PERSIST);
        let Ok(result) = tokio::time::timeout(made, self.synthetics.run(&request)).await else {
            return Outcome::Busy;
        };
        let attempt = &result.attempt;
        let left = || {
            ends.saturating_duration_since(Instant::now())
                .max(MIN_WRITE)
        };
        let record = RunRecord {
            at: started,
            next_run_at: next_due(tick, claimed.interval_seconds),
            passed: attempt.passed,
            error: (!attempt.passed).then(|| {
                format!(
                    "{}: {}",
                    attempt.error_type.unwrap_or("connect"),
                    attempt.error.as_deref().unwrap_or_default()
                )
            }),
            status_code: attempt.status_code.map(i64::from),
            duration_ms: Some((attempt.duration_seconds * 1000.0).round() as i64),
        };
        let failures = match tokio::time::timeout(left(), store.record_run(id, &record)).await {
            Ok(Ok(Some(failures))) => failures,
            Ok(Ok(None)) => return Outcome::Superseded,
            Ok(Err(_)) | Err(_) => return Outcome::Unrecorded,
        };
        let identity = Identity {
            monitor_id: claimed.id.clone(),
            name: claimed.name.clone(),
            url: claimed.url.clone(),
            location: claimed
                .locations
                .first()
                .cloned()
                .unwrap_or_else(|| self.synthetics.location.clone()),
        };
        let bytes = run_request_bytes(&identity, &result, started, failures);
        // A write is made once more when the first fails: a connection the collector closed while
        // it was idle fails the first. Points written twice are the same points, at the same time.
        let mut written = Err(String::new());
        for _ in 0..WRITES {
            written = match tokio::time::timeout(left(), self.writer.write_metrics(bytes.clone()))
                .await
            {
                Ok(written) => written,
                Err(_) => Err("the write did not end in time".to_owned()),
            };
            if written.is_ok() {
                break;
            }
        }
        match written {
            Ok(()) if attempt.passed => Outcome::Passed,
            Ok(()) => Outcome::Failed,
            Err(error) => {
                tracing::warn!(target: LOG_TARGET, monitor_id = id, %error, "synthetic_monitor.not_stored");
                Outcome::Unstored
            }
        }
    }
}

/// The request `record` sends with `headers`.
pub fn request_of(record: &SyntheticRecord, headers: Vec<(String, String)>) -> Request {
    let timeout = if record.timeout_seconds > 0 {
        record.timeout_seconds
    } else {
        DEFAULT_TIMEOUT_SECONDS
    };
    Request {
        url: record.url.clone(),
        method: if record.method == "HEAD" {
            http::Method::HEAD
        } else {
            http::Method::GET
        },
        headers,
        timeout: Duration::from_secs(timeout as u64),
        assertions: Assertions::from_stored(&record.assertions),
    }
}

/// Run rounds every [`TICK`], each starting a tick after the one before (and at least five
/// seconds after it ended), until `stop` resolves; a round under way when it does finishes first.
pub async fn run_rounds(runner: Runner, stop: impl std::future::Future<Output = ()>) {
    tokio::pin!(stop);
    loop {
        let started = Instant::now();
        let tick = Utc::now();
        match runner.round(tick).await {
            Ok(outcomes) if !outcomes.is_empty() => {
                tracing::info!(target: LOG_TARGET, runs = outcomes.len(), "synthetic_monitor.round")
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: LOG_TARGET, %error, "synthetic_monitor.round_failed: listed again next minute")
            }
        }
        let wait = TICK
            .saturating_sub(started.elapsed())
            .max(Duration::from_secs(5));
        tokio::select! {
            _ = &mut stop => return,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}
