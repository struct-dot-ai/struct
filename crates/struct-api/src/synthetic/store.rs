//! Where synthetic monitors are kept ([`SyntheticStore`]), and [`MemorySyntheticStore`] for tests
//! and stores without PostgreSQL.
//!
//! A run is taken and recorded in single statements, so any number of copies of the server can
//! run the schedule at once:
//!
//! 1. **Claim** ([`SyntheticStore::claim`]): one statement moves `next_run_at` to the end of the
//!    time the run has, if the synthetic monitor is on and due. Whoever gets that statement
//!    through makes the run; anyone else finds it not due.
//! 2. **Record** ([`SyntheticStore::record_run`]): one statement stores the result, when the next
//!    run is due, and the failed runs in a row, worked out there from the row: 0 for a pass, one
//!    more than is stored for a fail. A run older than the one recorded changes nothing.
//!
//! A run that was claimed and never recorded leaves the synthetic monitor due again once its time
//! is up, so it runs late; the runs missed meanwhile are a gap.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

/// One stored synthetic monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    /// `GET` or `HEAD`.
    pub method: String,
    /// The request's headers, sealed; none when there are none.
    pub headers: Option<String>,
    pub interval_seconds: i64,
    pub timeout_seconds: i64,
    /// `{"statuses", "max_duration_ms", "body_contains"}`.
    pub assertions: Value,
    pub locations: Vec<String>,
    pub enabled: bool,
    pub alert_monitor_id: Option<String>,
    pub created_by: Option<String>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub consecutive_failures: i64,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_status_code: Option<i64>,
    pub last_duration_ms: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The columns a change writes; `None` leaves one as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyntheticChange {
    pub name: Option<String>,
    pub url: Option<String>,
    pub method: Option<String>,
    pub headers: Option<Option<String>>,
    pub interval_seconds: Option<i64>,
    pub timeout_seconds: Option<i64>,
    pub assertions: Option<Value>,
    pub enabled: Option<bool>,
    pub alert_monitor_id: Option<Option<String>>,
    pub next_run_at: Option<Option<DateTime<Utc>>>,
}

impl SyntheticChange {
    pub fn is_empty(&self) -> bool {
        *self == SyntheticChange::default()
    }
}

/// The definition a change was checked against, which must still be stored for it to be written.
#[derive(Debug, Clone, PartialEq)]
pub struct Expected {
    pub url: String,
    pub method: String,
    pub headers: Option<String>,
    pub assertions: Value,
}

impl Expected {
    pub fn of(record: &SyntheticRecord) -> Expected {
        Expected {
            url: record.url.clone(),
            method: record.method.clone(),
            headers: record.headers.clone(),
            assertions: record.assertions.clone(),
        }
    }

    fn holds(&self, record: &SyntheticRecord) -> bool {
        *self == Expected::of(record)
    }
}

/// How a run went, as it is recorded.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    /// When the run started.
    pub at: DateTime<Utc>,
    pub next_run_at: DateTime<Utc>,
    pub passed: bool,
    pub error: Option<String>,
    pub status_code: Option<i64>,
    pub duration_ms: Option<i64>,
}

/// Why the store did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntheticStoreError {
    /// Another synthetic monitor has this name.
    NameTaken,
    /// The installation already has as many as it may.
    LimitReached,
    /// The store failed; the text is for the log.
    Failed(String),
}

impl std::fmt::Display for SyntheticStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyntheticStoreError::NameTaken => f.write_str("the name is taken"),
            SyntheticStoreError::LimitReached => f.write_str("the limit is reached"),
            SyntheticStoreError::Failed(error) => f.write_str(error),
        }
    }
}

type Result<T> = std::result::Result<T, SyntheticStoreError>;

/// Where synthetic monitors are kept.
#[async_trait]
pub trait SyntheticStore: Send + Sync {
    /// Every synthetic monitor (or every one that is on), by name.
    async fn list(&self, enabled_only: bool) -> Result<Vec<SyntheticRecord>>;

    async fn get(&self, id: &str) -> Result<Option<SyntheticRecord>>;

    /// Store `record` unless there are `limit` already. The count and the insert are one
    /// transaction, so two adds at once can't both take the last place.
    async fn add(&self, record: SyntheticRecord, limit: usize) -> Result<SyntheticRecord>;

    /// Write `change` to `id`, and `updated_at`; none when there is no such synthetic monitor, or
    /// when `expecting` is given and no longer stored (nothing is written then).
    async fn change(
        &self,
        id: &str,
        change: &SyntheticChange,
        expecting: Option<&Expected>,
    ) -> Result<Option<SyntheticRecord>>;

    /// Delete it; false when there was none.
    async fn remove(&self, id: &str) -> Result<bool>;

    /// The ones that are on and due at `at`, longest overdue first. One that never ran is due.
    async fn due(&self, at: DateTime<Utc>) -> Result<Vec<SyntheticRecord>>;

    /// Take the run due at `due_at`, moving `next_run_at` to `until`, and return the synthetic
    /// monitor as it is then; none when it is off, gone or not due.
    async fn claim(
        &self,
        id: &str,
        due_at: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Option<SyntheticRecord>>;

    /// Record a run and return the failed runs in a row it makes; none, with nothing written,
    /// when a later run is already recorded or the synthetic monitor is gone.
    async fn record_run(&self, id: &str, run: &RunRecord) -> Result<Option<i64>>;
}

/// Synthetic monitors in memory.
#[derive(Default)]
pub struct MemorySyntheticStore {
    monitors: Mutex<BTreeMap<String, SyntheticRecord>>,
}

impl MemorySyntheticStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn is_due(record: &SyntheticRecord, at: DateTime<Utc>) -> bool {
    record.enabled && record.next_run_at.is_none_or(|next| next <= at)
}

#[async_trait]
impl SyntheticStore for MemorySyntheticStore {
    async fn list(&self, enabled_only: bool) -> Result<Vec<SyntheticRecord>> {
        let mut all: Vec<SyntheticRecord> = self
            .monitors
            .lock()
            .unwrap()
            .values()
            .filter(|record| !enabled_only || record.enabled)
            .cloned()
            .collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
    }

    async fn get(&self, id: &str) -> Result<Option<SyntheticRecord>> {
        Ok(self.monitors.lock().unwrap().get(id).cloned())
    }

    async fn add(&self, mut record: SyntheticRecord, limit: usize) -> Result<SyntheticRecord> {
        let mut monitors = self.monitors.lock().unwrap();
        if monitors.len() >= limit {
            return Err(SyntheticStoreError::LimitReached);
        }
        if monitors.values().any(|other| other.name == record.name) {
            return Err(SyntheticStoreError::NameTaken);
        }
        let now = Utc::now();
        record.created_at = now;
        record.updated_at = now;
        monitors.insert(record.id.clone(), record.clone());
        Ok(record)
    }

    async fn change(
        &self,
        id: &str,
        change: &SyntheticChange,
        expecting: Option<&Expected>,
    ) -> Result<Option<SyntheticRecord>> {
        let mut monitors = self.monitors.lock().unwrap();
        if let Some(name) = &change.name {
            if monitors
                .values()
                .any(|other| other.id != id && other.name == *name)
            {
                return Err(SyntheticStoreError::NameTaken);
            }
        }
        let Some(record) = monitors.get_mut(id) else {
            return Ok(None);
        };
        if expecting.is_some_and(|expected| !expected.holds(record)) {
            return Ok(None);
        }
        if change.is_empty() {
            return Ok(Some(record.clone()));
        }
        let c = change.clone();
        if let Some(v) = c.name {
            record.name = v;
        }
        if let Some(v) = c.url {
            record.url = v;
        }
        if let Some(v) = c.method {
            record.method = v;
        }
        if let Some(v) = c.headers {
            record.headers = v;
        }
        if let Some(v) = c.interval_seconds {
            record.interval_seconds = v;
        }
        if let Some(v) = c.timeout_seconds {
            record.timeout_seconds = v;
        }
        if let Some(v) = c.assertions {
            record.assertions = v;
        }
        if let Some(v) = c.enabled {
            record.enabled = v;
        }
        if let Some(v) = c.alert_monitor_id {
            record.alert_monitor_id = v;
        }
        if let Some(v) = c.next_run_at {
            record.next_run_at = v;
        }
        record.updated_at = Utc::now();
        Ok(Some(record.clone()))
    }

    async fn remove(&self, id: &str) -> Result<bool> {
        Ok(self.monitors.lock().unwrap().remove(id).is_some())
    }

    async fn due(&self, at: DateTime<Utc>) -> Result<Vec<SyntheticRecord>> {
        let mut due: Vec<SyntheticRecord> = self
            .monitors
            .lock()
            .unwrap()
            .values()
            .filter(|record| is_due(record, at))
            .cloned()
            .collect();
        due.sort_by(|a, b| (a.next_run_at, &a.id).cmp(&(b.next_run_at, &b.id)));
        Ok(due)
    }

    async fn claim(
        &self,
        id: &str,
        due_at: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Option<SyntheticRecord>> {
        let mut monitors = self.monitors.lock().unwrap();
        match monitors.get_mut(id) {
            Some(record) if is_due(record, due_at) => {
                record.next_run_at = Some(until);
                Ok(Some(record.clone()))
            }
            _ => Ok(None),
        }
    }

    async fn record_run(&self, id: &str, run: &RunRecord) -> Result<Option<i64>> {
        let mut monitors = self.monitors.lock().unwrap();
        let Some(record) = monitors.get_mut(id) else {
            return Ok(None);
        };
        if record.last_run_at.is_some_and(|last| last > run.at) {
            return Ok(None);
        }
        record.last_run_at = Some(run.at);
        record.last_error = run.error.clone();
        record.last_status_code = run.status_code;
        record.last_duration_ms = run.duration_ms;
        record.next_run_at = Some(run.next_run_at);
        record.consecutive_failures = if run.passed {
            0
        } else {
            record.consecutive_failures + 1
        };
        if run.passed {
            record.last_success_at = Some(run.at);
        }
        Ok(Some(record.consecutive_failures))
    }
}
