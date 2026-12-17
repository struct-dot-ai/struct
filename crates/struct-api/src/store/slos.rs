//! Where SLOs live: [`SloStore`], so the SLO routes do not wait for PostgreSQL, and
//! [`MemorySloStore`], for tests and trials; and [`Slos`], what the SLO routes are served from,
//! with what an installation asks before each write an SLO makes of its alerts
//! ([`SloAlertAdmission`]).
//!
//! What a PostgreSQL implementation keeps, for one installation: one row per SLO, unique by name,
//! with what it counts and aims for, the ids of the two monitors it owns, and who changed it last
//! and when. [`SloStore::add`] counts the SLOs and inserts under one lock, so two adds at once never
//! both take the last place. [`SloStore::write_lock`] lets one change of an SLO run at a time, in
//! any process: it never waits, and a change that finds the lock held, or no room for one more, is
//! refused. A change's writes run under the lock ([`SloWriteLock::under`]), which may lend them
//! what it holds ([`lent`]): a store whose writes take locks of their own takes them there. A lock
//! can go before its change finishes (its connection ends): a write made under it then commits
//! nothing ([`SloStoreError::LockLost`]), and the change undoes nothing either
//! ([`SloWriteLock::holds`]), as another change may hold the lock by then.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::error::ApiError;

/// What the SLO routes are served from: where SLOs are kept. The monitor writes an SLO makes for
/// its two alerts are the monitor routes' own, with every check those make, and each is first
/// asked of the admission, when one was given.
#[derive(Clone)]
pub struct Slos {
    pub store: Arc<dyn SloStore>,
    /// Asked before each write an SLO makes of a monitor it owns ([`SloAlertAdmission`]). None
    /// unless given ([`Slos::with_admission`]): every such write is then made as the monitor
    /// routes make it.
    pub admission: Option<Arc<dyn SloAlertAdmission>>,
}

impl Slos {
    /// SLOs kept in `store`, with no admission.
    pub fn new(store: Arc<dyn SloStore>) -> Slos {
        Slos {
            store,
            admission: None,
        }
    }

    /// The same SLOs, each write of their alerts first asked of `admission`.
    pub fn with_admission(self, admission: Arc<dyn SloAlertAdmission>) -> Slos {
        Slos {
            admission: Some(admission),
            ..self
        }
    }
}

/// One write an SLO makes of a monitor it owns, one of its burn alerts, as the monitor route is
/// about to make it: once the route has verified it as that SLO's own, and before it looks up the
/// name it gives the monitor or runs a check before a save.
#[derive(Debug, Clone, Copy)]
pub struct SloAlertWrite<'a> {
    /// Who makes it: the actor of the request that changes the SLO.
    pub actor: &'a str,
    /// The monitor's labels: those it is made with, or those it holds as read for this write.
    pub labels: &'a Value,
    /// What it does.
    pub change: SloAlertChange,
}

/// What one of an SLO's writes of its alerts does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SloAlertChange {
    /// It makes the monitor, enabled or not.
    Create { enabled: bool },
    /// It changes the monitor, enabled or not as read for this write (`enabled`), to what
    /// `requested` says, when it says. An update that runs a check is asked before its check and
    /// again at each attempt to write it, each attempt with the monitor read again.
    Update {
        enabled: bool,
        requested: Option<bool>,
    },
    /// It deletes the monitor.
    Delete,
}

/// What an installation asks before each write an SLO makes of its alerts, those that undo or put
/// back a change included: rules of its own for monitor writes, which the monitor routes do not
/// hold. A refusal is the monitor route's answer, and so the SLO route's; an undo or a put back it
/// refuses is logged as one that failed.
#[async_trait]
pub trait SloAlertAdmission: Send + Sync + 'static {
    /// Let `write` be made, or refuse it with the answer to give.
    async fn admit(&self, write: SloAlertWrite<'_>) -> Result<(), ApiError>;
}

/// One SLO as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SloRecord {
    pub id: String,
    pub name: String,
    /// The `service.name` whose server spans it counts.
    pub service: String,
    /// What else narrows what it counts, in the condition filter language.
    pub filter: Option<String>,
    /// `availability` (a request is good when it did not fail) or `latency` (good when it took at
    /// most `latency_threshold_ms`).
    pub indicator: String,
    pub latency_threshold_ms: Option<i32>,
    /// The share of good requests it aims for, in thousandths of a percent: 99900 is 99.9%.
    pub target_thousandths: i32,
    /// The rolling window the target is held over: 7, 30 or 90 days.
    pub window_days: i32,
    pub enabled: bool,
    pub fast_monitor_id: Option<String>,
    pub slow_monitor_id: Option<String>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What a change writes: a field left `None` is kept, and `Some(None)` empties a column that may
/// be empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SloChange {
    pub name: Option<String>,
    pub service: Option<String>,
    pub filter: Option<Option<String>>,
    pub indicator: Option<String>,
    pub latency_threshold_ms: Option<Option<i32>>,
    pub target_thousandths: Option<i32>,
    pub window_days: Option<i32>,
    pub enabled: Option<bool>,
    pub fast_monitor_id: Option<Option<String>>,
    pub slow_monitor_id: Option<Option<String>>,
    pub updated_by: Option<Option<String>>,
}

impl SloChange {
    /// Whether it writes nothing.
    pub fn is_empty(&self) -> bool {
        *self == SloChange::default()
    }

    /// `slo` with this change written at `now`; an empty change leaves it as it is.
    pub fn apply(&self, slo: &mut SloRecord, now: DateTime<Utc>) {
        if self.is_empty() {
            return;
        }
        if let Some(name) = &self.name {
            slo.name = name.clone();
        }
        if let Some(service) = &self.service {
            slo.service = service.clone();
        }
        if let Some(filter) = &self.filter {
            slo.filter = filter.clone();
        }
        if let Some(indicator) = &self.indicator {
            slo.indicator = indicator.clone();
        }
        if let Some(threshold) = self.latency_threshold_ms {
            slo.latency_threshold_ms = threshold;
        }
        if let Some(target) = self.target_thousandths {
            slo.target_thousandths = target;
        }
        if let Some(days) = self.window_days {
            slo.window_days = days;
        }
        if let Some(enabled) = self.enabled {
            slo.enabled = enabled;
        }
        if let Some(id) = &self.fast_monitor_id {
            slo.fast_monitor_id = id.clone();
        }
        if let Some(id) = &self.slow_monitor_id {
            slo.slow_monitor_id = id.clone();
        }
        if let Some(by) = &self.updated_by {
            slo.updated_by = by.clone();
        }
        slo.updated_at = now;
    }
}

/// Why the store refused a call, or could not answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SloStoreError {
    /// Another SLO has the name.
    NameTaken,
    /// The installation already has as many SLOs as it may.
    LimitReached,
    /// Another change of the same SLO holds its write lock, or the store can hold no more locks
    /// at once.
    Busy,
    /// The store could not be read or written. Callers answer 500 and never guess.
    Failed(String),
    /// The write lock the write was made under went before the write committed, so it wrote
    /// nothing. Callers answer 500, and write nothing more under that lock.
    LockLost,
}

impl std::fmt::Display for SloStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SloStoreError::NameTaken => write!(f, "another SLO has the name"),
            SloStoreError::LimitReached => write!(f, "the installation has as many SLOs as it may"),
            SloStoreError::Busy => write!(f, "another change of the SLO holds its write lock"),
            SloStoreError::Failed(error) => write!(f, "SLO store error: {error}"),
            SloStoreError::LockLost => write!(f, "the SLO's write lock went before the write"),
        }
    }
}

impl std::error::Error for SloStoreError {}

/// What a held write lock lends the writes made under it: see [`lent`].
pub type Lent = Arc<dyn Any + Send + Sync>;

tokio::task_local! {
    static LENT: Lent;
}

/// What the write lock the current task's writes are made under lends them
/// ([`SloWriteLock::under`]), if it lends anything. A store's writes read it to take the locks
/// they take of their own where the SLO's lock is held: a PostgreSQL store takes them on that
/// lock's connection, so a change needs no connection for them.
pub fn lent() -> Option<Lent> {
    LENT.try_with(Arc::clone).ok()
}

/// What a store keeps while an SLO's write lock is held.
#[async_trait]
pub trait HeldLock: Send + Sync {
    /// Let the lock go, and return once it has gone.
    async fn release(self: Box<Self>);

    /// What the lock lends the writes made under it ([`lent`]); nothing, unless a store says.
    fn lends(&self) -> Option<Lent> {
        None
    }

    /// Whether the lock is still held, confirmed where it is held. A lock that can't go before it
    /// is let go is held until then.
    async fn holds(&self) -> bool {
        true
    }
}

/// One SLO's write lock, held until [`SloWriteLock::release`] or until it is dropped.
pub struct SloWriteLock(Box<dyn HeldLock>);

impl SloWriteLock {
    pub fn new(held: impl HeldLock + 'static) -> SloWriteLock {
        SloWriteLock(Box::new(held))
    }

    /// Run `work`, writes of the change that holds the lock, in this task, with what the lock lends
    /// them ([`lent`]).
    pub async fn under<F: Future>(&self, work: F) -> F::Output {
        match self.0.lends() {
            Some(lent) => LENT.scope(lent, work).await,
            None => work.await,
        }
    }

    /// Whether the lock is still held, as its store confirms it. A change whose lock went writes
    /// nothing more under it, not even its undo.
    pub async fn holds(&self) -> bool {
        self.0.holds().await
    }

    /// Let the lock go, and return once it has gone. Dropping the lock lets it go too, without
    /// waiting.
    pub async fn release(self) {
        self.0.release().await
    }
}

#[async_trait]
pub trait SloStore: Send + Sync + 'static {
    /// Every SLO by name, compared by its bytes; with `service`, that service's only.
    async fn slos(&self, service: Option<&str>) -> Result<Vec<SloRecord>, SloStoreError>;

    /// The SLO with this id.
    async fn slo(&self, id: &str) -> Result<Option<SloRecord>, SloStoreError>;

    /// Store `slo` as given, unless `limit` SLOs are stored already (`LimitReached`) or another
    /// has its name (`NameTaken`). The count and the insert are one step: two adds at once never
    /// both take the last place.
    async fn add(&self, slo: SloRecord, limit: usize) -> Result<SloRecord, SloStoreError>;

    /// Write `change` to the SLO with this id, and `now` as its `updated_at`; the SLO as it is
    /// then, or `None` when there is none with the id. An empty change writes nothing. Refused with
    /// `NameTaken` when another SLO has the new name.
    async fn change(
        &self,
        id: &str,
        change: &SloChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SloRecord>, SloStoreError>;

    /// Delete the SLO with this id; false when there is none.
    async fn remove(&self, id: &str) -> Result<bool, SloStoreError>;

    /// Take the SLO's write lock, which a change of it holds from its first read to its last write,
    /// in any process. Never waits: `Busy` when another change holds it, or when one more lock
    /// held would leave the change's own writes no connection. A write made under it (an add, a
    /// change, a removal) commits only while it is held: `LockLost` once it went, with nothing
    /// written.
    async fn write_lock(&self, id: &str) -> Result<SloWriteLock, SloStoreError>;
}

#[derive(Default)]
struct State {
    rows: BTreeMap<String, SloRecord>,
    locked: BTreeSet<String>,
}

/// SLOs in memory, for tests and trials. Nothing outlives the process.
#[derive(Clone, Default)]
pub struct MemorySloStore {
    state: Arc<Mutex<State>>,
}

impl MemorySloStore {
    pub fn new() -> MemorySloStore {
        MemorySloStore::default()
    }

    /// A store that holds these SLOs.
    pub fn with(slos: impl IntoIterator<Item = SloRecord>) -> MemorySloStore {
        let store = MemorySloStore::default();
        store.state().rows = slos.into_iter().map(|slo| (slo.id.clone(), slo)).collect();
        store
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl SloStore for MemorySloStore {
    async fn slos(&self, service: Option<&str>) -> Result<Vec<SloRecord>, SloStoreError> {
        let mut slos: Vec<SloRecord> = self
            .state()
            .rows
            .values()
            .filter(|slo| service.is_none_or(|service| slo.service == service))
            .cloned()
            .collect();
        slos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(slos)
    }

    async fn slo(&self, id: &str) -> Result<Option<SloRecord>, SloStoreError> {
        Ok(self.state().rows.get(id).cloned())
    }

    async fn add(&self, slo: SloRecord, limit: usize) -> Result<SloRecord, SloStoreError> {
        let mut state = self.state();
        if state.rows.len() >= limit {
            return Err(SloStoreError::LimitReached);
        }
        if state.rows.values().any(|stored| stored.name == slo.name) {
            return Err(SloStoreError::NameTaken);
        }
        if state.rows.contains_key(&slo.id) {
            return Err(SloStoreError::Failed(format!(
                "an SLO with id {} is stored",
                slo.id
            )));
        }
        state.rows.insert(slo.id.clone(), slo.clone());
        Ok(slo)
    }

    async fn change(
        &self,
        id: &str,
        change: &SloChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SloRecord>, SloStoreError> {
        let mut state = self.state();
        if !state.rows.contains_key(id) {
            return Ok(None);
        }
        if let Some(name) = &change.name {
            if state
                .rows
                .values()
                .any(|slo| slo.name == *name && slo.id != id)
            {
                return Err(SloStoreError::NameTaken);
            }
        }
        let Some(slo) = state.rows.get_mut(id) else {
            return Ok(None);
        };
        change.apply(slo, now);
        Ok(Some(slo.clone()))
    }

    async fn remove(&self, id: &str) -> Result<bool, SloStoreError> {
        Ok(self.state().rows.remove(id).is_some())
    }

    async fn write_lock(&self, id: &str) -> Result<SloWriteLock, SloStoreError> {
        if !self.state().locked.insert(id.to_owned()) {
            return Err(SloStoreError::Busy);
        }
        Ok(SloWriteLock::new(MemoryLock {
            state: self.state.clone(),
            id: id.to_owned(),
        }))
    }
}

/// A write lock of [`MemorySloStore`]: let go when dropped.
struct MemoryLock {
    state: Arc<Mutex<State>>,
    id: String,
}

impl Drop for MemoryLock {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked
            .remove(&self.id);
    }
}

#[async_trait]
impl HeldLock for MemoryLock {
    async fn release(self: Box<Self>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn slo(id: &str, name: &str, service: &str) -> SloRecord {
        SloRecord {
            id: id.into(),
            name: name.into(),
            service: service.into(),
            filter: None,
            indicator: "availability".into(),
            latency_threshold_ms: None,
            target_thousandths: 99_900,
            window_days: 30,
            enabled: true,
            fast_monitor_id: None,
            slow_monitor_id: None,
            created_by: None,
            updated_by: None,
            created_at: at("2026-12-08T12:00:00Z"),
            updated_at: at("2026-12-08T12:00:00Z"),
        }
    }

    #[tokio::test]
    async fn the_memory_store_keeps_names_unique_and_the_last_place_once() {
        let store = MemorySloStore::new();
        store
            .add(slo("a", "Checkout", "checkout"), 2)
            .await
            .unwrap();
        assert_eq!(
            store.add(slo("b", "Checkout", "ledger"), 2).await,
            Err(SloStoreError::NameTaken)
        );
        store.add(slo("b", "Books", "ledger"), 2).await.unwrap();
        assert_eq!(
            store.add(slo("c", "Cart", "cart"), 2).await,
            Err(SloStoreError::LimitReached)
        );
        let names: Vec<String> = store
            .slos(None)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["Books", "Checkout"]);
        let only: Vec<String> = store
            .slos(Some("ledger"))
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(only, ["b"]);
        let renamed = SloChange {
            name: Some("Checkout".into()),
            ..SloChange::default()
        };
        let later = at("2026-12-08T13:00:00Z");
        assert_eq!(
            store.change("b", &renamed, later).await,
            Err(SloStoreError::NameTaken)
        );
        let cleared = SloChange {
            filter: Some(None),
            fast_monitor_id: Some(Some("m1".into())),
            ..SloChange::default()
        };
        let changed = store.change("b", &cleared, later).await.unwrap().unwrap();
        assert_eq!(
            (changed.fast_monitor_id.as_deref(), changed.updated_at),
            (Some("m1"), later)
        );
        let unchanged = store
            .change("b", &SloChange::default(), at("2026-12-09T00:00:00Z"))
            .await;
        assert_eq!(unchanged.unwrap().unwrap().updated_at, later);
        assert_eq!(store.change("gone", &cleared, later).await, Ok(None));
        assert!(store.remove("b").await.unwrap());
        assert!(!store.remove("b").await.unwrap());
    }

    #[tokio::test]
    async fn a_write_lock_never_waits_and_goes_when_released_or_dropped() {
        let store = MemorySloStore::new();
        let held = store.write_lock("a").await.unwrap();
        assert!(matches!(
            store.write_lock("a").await,
            Err(SloStoreError::Busy)
        ));
        let other = store.write_lock("b").await.unwrap();
        held.release().await;
        let again = store.write_lock("a").await.unwrap();
        drop(again);
        drop(other);
        assert!(store.write_lock("a").await.is_ok());
    }

    /// A lock that lends a text.
    struct Lending(Lent);

    #[async_trait]
    impl HeldLock for Lending {
        async fn release(self: Box<Self>) {}

        fn lends(&self) -> Option<Lent> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn writes_under_a_lock_see_what_it_lends_and_no_others_do() {
        let lock = SloWriteLock::new(Lending(Arc::new("its connection".to_owned())));
        let seen = lock
            .under(async {
                lent()
                    .and_then(|lent| lent.downcast::<String>().ok())
                    .map(|text| (*text).clone())
            })
            .await;
        assert_eq!(seen.as_deref(), Some("its connection"));
        assert!(lent().is_none());
        let memory = MemorySloStore::new().write_lock("a").await.unwrap();
        assert!(memory.under(async { lent() }).await.is_none());
    }
}
