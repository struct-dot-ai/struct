//! Where scrape endpoints are kept: [`ScrapeStore`], and [`MemoryScrapeStore`] for tests and a
//! server without a database.
//!
//! What an implementation keeps, for one installation: one row per endpoint, unique by name, with
//! its URL, preset, sign-in kind and sealed sign-in, whether it is scraped, and how its last
//! scrape went. [`ScrapeStore::add`] counts the endpoints and inserts under one lock, so two adds
//! at once never both take the last place. [`ScrapeStore::claim`] lets one scrape of an endpoint
//! run each minute, in any process. [`ScrapeStore::record`] writes a scrape's result only when no
//! later scrape is recorded, so an older result never replaces a newer one.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};

/// One endpoint as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRecord {
    pub id: String,
    /// Becomes `service.name` on every series of the endpoint, so it is unique.
    pub name: String,
    pub url: String,
    pub preset: String,
    /// `none`, `basic` or `bearer`.
    pub auth_type: String,
    /// The sign-in, sealed; `None` for `none`. Never returned by a route.
    pub credentials: Option<String>,
    pub enabled: bool,
    pub created_by: Option<String>,
    /// When the last scrape was started.
    pub last_scrape_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    /// Why the last scrape failed, in words that never hold a URL or a secret.
    pub last_error: Option<String>,
    /// How many samples the last good scrape read.
    pub last_samples: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Why the store refused a call, or could not answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Another endpoint has the name.
    NameTaken,
    /// The installation already has as many endpoints as it may.
    LimitReached,
    /// The store could not be read or written. Callers answer 500 and never guess.
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::NameTaken => f.write_str("another endpoint has the name"),
            StoreError::LimitReached => f.write_str("no room for another endpoint"),
            StoreError::Failed(reason) => write!(f, "the store failed: {reason}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Where an installation's scrape endpoints are kept.
#[async_trait]
pub trait ScrapeStore: Send + Sync + 'static {
    /// The endpoints, by name; only the enabled ones with `enabled_only`.
    async fn endpoints(&self, enabled_only: bool) -> Result<Vec<EndpointRecord>, StoreError>;

    /// Store `endpoint` unless the installation already has `limit` endpoints
    /// ([`StoreError::LimitReached`]) or one has its name ([`StoreError::NameTaken`]).
    async fn add(
        &self,
        endpoint: EndpointRecord,
        limit: usize,
    ) -> Result<EndpointRecord, StoreError>;

    /// Turn an endpoint on or off; `None` when there is no such endpoint.
    async fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<EndpointRecord>, StoreError>;

    /// Remove an endpoint and its sealed sign-in; `false` when there was none.
    async fn remove(&self, id: &str) -> Result<bool, StoreError>;

    /// Take the endpoint's scrape for the minute starting `at`: set `last_scrape_at` to `at` when
    /// it is enabled and its last scrape started at least `gap` before `at` (or never). `false`
    /// when another scrape has it.
    async fn claim(&self, id: &str, at: DateTime<Utc>, gap: TimeDelta) -> Result<bool, StoreError>;

    /// Record how the scrape started at `at` went, unless a later one is already recorded.
    async fn record(
        &self,
        id: &str,
        at: DateTime<Utc>,
        error: Option<&str>,
        samples: Option<i32>,
    ) -> Result<(), StoreError>;
}

/// Endpoints kept in memory. Nothing they hold outlives the process.
#[derive(Debug, Default)]
pub struct MemoryScrapeStore {
    endpoints: Mutex<BTreeMap<String, EndpointRecord>>,
}

impl MemoryScrapeStore {
    pub fn new() -> MemoryScrapeStore {
        MemoryScrapeStore::default()
    }

    fn rows(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, EndpointRecord>> {
        self.endpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl ScrapeStore for MemoryScrapeStore {
    async fn endpoints(&self, enabled_only: bool) -> Result<Vec<EndpointRecord>, StoreError> {
        let mut found: Vec<EndpointRecord> = self
            .rows()
            .values()
            .filter(|endpoint| endpoint.enabled || !enabled_only)
            .cloned()
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    async fn add(
        &self,
        endpoint: EndpointRecord,
        limit: usize,
    ) -> Result<EndpointRecord, StoreError> {
        let mut rows = self.rows();
        if rows.len() >= limit {
            return Err(StoreError::LimitReached);
        }
        if rows.values().any(|row| row.name == endpoint.name) {
            return Err(StoreError::NameTaken);
        }
        rows.insert(endpoint.id.clone(), endpoint.clone());
        Ok(endpoint)
    }

    async fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<EndpointRecord>, StoreError> {
        Ok(self.rows().get_mut(id).map(|row| {
            row.enabled = enabled;
            row.updated_at = at;
            row.clone()
        }))
    }

    async fn remove(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self.rows().remove(id).is_some())
    }

    async fn claim(&self, id: &str, at: DateTime<Utc>, gap: TimeDelta) -> Result<bool, StoreError> {
        let mut rows = self.rows();
        let Some(row) = rows.get_mut(id) else {
            return Ok(false);
        };
        let free = row.last_scrape_at.is_none_or(|last| last <= at - gap);
        if !row.enabled || !free {
            return Ok(false);
        }
        row.last_scrape_at = Some(at);
        Ok(true)
    }

    async fn record(
        &self,
        id: &str,
        at: DateTime<Utc>,
        error: Option<&str>,
        samples: Option<i32>,
    ) -> Result<(), StoreError> {
        if let Some(row) = self.rows().get_mut(id) {
            if row.last_scrape_at.is_none_or(|last| last <= at) {
                row.last_scrape_at = Some(at);
                row.last_error = error.map(str::to_owned);
                row.last_samples = samples;
                if error.is_none() {
                    row.last_success_at = Some(at);
                }
            }
        }
        Ok(())
    }
}
