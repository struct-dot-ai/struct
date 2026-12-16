//! One evaluator process shares these caches across checks. Metric types last an hour, rollup
//! catalogs last 60 seconds per owner, and Observation encodings are keyed by version. The
//! process also remembers when the logs' `IngestedAt` column is ready. Cache lifetimes affect how
//! many reads each check makes.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::compile::runner::LookedUpType;

/// `METRIC_TYPE_TTL_SECONDS`.
pub const METRIC_TYPE_TTL_SECONDS: f64 = 3600.0;
/// `_METRIC_TYPE_CACHE_ENTRIES`.
pub const METRIC_TYPE_CACHE_ENTRIES: usize = 10_000;
/// The catalog lifetime in `rollup_catalog` (struct-ql's `CATALOG_TTL_SECONDS`).
pub const ROLLUP_CATALOG_TTL_SECONDS: f64 = struct_ql::rollups::CATALOG_TTL_SECONDS;
/// `observation.CATALOG_CACHE_ENTRIES`.
pub const CATALOG_CACHE_ENTRIES: usize = 1_024;

/// An owner's rollup catalog as `rollup_catalog`'s read returns it: struct-ql's specs, empty when
/// no rollup has a refresh or the read failed (every query then reads raw rows).
pub type RollupCatalog = Arc<Vec<struct_ql::rollups::RollupSpec>>;

/// `_INGESTED_AT_READY` and `_INGESTED_AT_WHY`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IngestedAt {
    /// Ready for good, once a read found it so.
    pub ready: bool,
    /// When a read last found it not ready (wall-clock seconds), and the hold's text it gave.
    pub checked_at: Option<f64>,
    pub why: String,
}

/// A cached metric type: (owner, metric) and (when read, its type).
type MetricTypeEntry = ((String, String), (f64, LookedUpType));

/// The process's caches. Every method locks briefly and never across an await.
#[derive(Debug, Default)]
pub struct Caches {
    /// ((owner, metric), (read at, type)), in read order.
    metric_types: Mutex<Vec<MetricTypeEntry>>,
    /// owner -> (read at, catalog).
    catalogs: Mutex<Vec<(String, (f64, RollupCatalog))>>,
    /// owner -> its catalog, least recently used first.
    encodings: Mutex<Vec<(String, Arc<ObservationCatalog>)>>,
    pub ingested_at: Mutex<IngestedAt>,
    /// `_INGESTED_AT_LOCKS`: one readiness read at a time; a check that arrives while one is in
    /// flight waits for its answer.
    pub ingested_at_gate: Gate,
}

/// An async mutual exclusion without a runtime: the guard's drop wakes every waiter, which race again.
#[derive(Debug, Default)]
pub struct Gate {
    state: Mutex<(bool, Vec<Waker>)>,
}

impl Gate {
    pub fn acquire(&self) -> Acquire<'_> {
        Acquire { gate: self }
    }
}

/// [`Gate::acquire`]'s future.
pub struct Acquire<'a> {
    gate: &'a Gate,
}

impl<'a> Future for Acquire<'a> {
    type Output = GateGuard<'a>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<GateGuard<'a>> {
        let gate = self.gate;
        match gate.state.lock() {
            // A poisoned gate no longer excludes: the read goes ahead, as it would without the lock.
            Err(_) => Poll::Ready(GateGuard { gate: None }),
            Ok(mut state) => {
                if state.0 {
                    state.1.push(cx.waker().clone());
                    Poll::Pending
                } else {
                    state.0 = true;
                    Poll::Ready(GateGuard { gate: Some(gate) })
                }
            }
        }
    }
}

/// Held while a readiness read runs.
pub struct GateGuard<'a> {
    gate: Option<&'a Gate>,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        if let Some(gate) = self.gate {
            if let Ok(mut state) = gate.state.lock() {
                state.0 = false;
                for waker in state.1.drain(..) {
                    waker.wake();
                }
            }
        }
    }
}

impl Caches {
    pub fn new() -> Caches {
        Caches::default()
    }

    /// `MetricTypeCache.get`: the owner's types read within the TTL.
    pub fn metric_types(&self, owner_str: &str, now: f64) -> Vec<(String, LookedUpType)> {
        self.metric_types
            .lock()
            .map(|types| {
                types
                    .iter()
                    .filter(|((t, _), (read_at, _))| {
                        t == owner_str && now - read_at < METRIC_TYPE_TTL_SECONDS
                    })
                    .map(|((_, name), (_, mtype))| (name.clone(), *mtype))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `MetricTypeCache.put`: keep `types` as read now; past the bound, expired entries go, then the oldest.
    pub fn put_metric_types(&self, owner_str: &str, types: &[(String, LookedUpType)], now: f64) {
        let Ok(mut cache) = self.metric_types.lock() else {
            return;
        };
        for (name, mtype) in types {
            let key = (owner_str.to_string(), name.clone());
            cache.retain(|(k, _)| *k != key);
            cache.push((key, (now, *mtype)));
        }
        if cache.len() > METRIC_TYPE_CACHE_ENTRIES {
            cache.retain(|(_, (read_at, _))| now - read_at < METRIC_TYPE_TTL_SECONDS);
            let excess = cache.len().saturating_sub(METRIC_TYPE_CACHE_ENTRIES);
            cache.drain(..excess);
        }
    }

    /// The owner's rollup catalog when read within the TTL.
    pub fn rollup_catalog(&self, owner_str: &str, now: f64) -> Option<RollupCatalog> {
        self.catalogs.lock().ok().and_then(|catalogs| {
            catalogs
                .iter()
                .find(|(t, (read_at, _))| {
                    t == owner_str && now - read_at < ROLLUP_CATALOG_TTL_SECONDS
                })
                .map(|(_, (_, catalog))| Arc::clone(catalog))
        })
    }

    /// Start the next replay step with only the rollup catalogs carried over.
    pub fn with_rollup_catalogs_of(previous: &Caches) -> Caches {
        let caches = Caches::new();
        if let (Ok(from), Ok(mut to)) = (previous.catalogs.lock(), caches.catalogs.lock()) {
            to.clone_from(&from);
        }
        caches
    }

    /// Keep a catalog read (or a failed read's empty one) now, forgetting every read past the TTL.
    pub fn put_rollup_catalog(&self, owner_str: &str, catalog: RollupCatalog, now: f64) {
        if let Ok(mut catalogs) = self.catalogs.lock() {
            catalogs.retain(|(t, (read_at, _))| {
                t != owner_str && now - read_at < ROLLUP_CATALOG_TTL_SECONDS
            });
            catalogs.push((owner_str.to_string(), (now, catalog)));
        }
    }

    /// `ObservationCatalogs.load`'s cache: the owner's catalog when it is at `version`.
    pub fn encodings(&self, owner_str: &str, version: i64) -> Option<Arc<ObservationCatalog>> {
        let mut cache = self.encodings.lock().ok()?;
        if version == 0 {
            cache.retain(|(t, _)| t != owner_str);
            return None;
        }
        let position = cache
            .iter()
            .position(|(t, c)| t == owner_str && c.version == version)?;
        let entry = cache.remove(position);
        let catalog = Arc::clone(&entry.1);
        cache.push(entry);
        Some(catalog)
    }

    pub fn put_encodings(&self, owner_str: &str, catalog: Arc<ObservationCatalog>) {
        if let Ok(mut cache) = self.encodings.lock() {
            cache.retain(|(t, _)| t != owner_str);
            cache.push((owner_str.to_string(), catalog));
            let excess = cache.len().saturating_sub(CATALOG_CACHE_ENTRIES);
            cache.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_types_last_an_hour_per_owner_and_the_oldest_go_first() {
        let caches = Caches::new();
        caches.put_metric_types("t1", &[("m".into(), LookedUpType::Gauge)], 0.0);
        assert_eq!(
            caches.metric_types("t1", 3599.0),
            vec![("m".to_string(), LookedUpType::Gauge)]
        );
        assert!(caches.metric_types("t1", 3600.0).is_empty());
        assert!(caches.metric_types("t2", 10.0).is_empty());
    }

    #[test]
    fn a_catalog_lasts_a_minute() {
        let caches = Caches::new();
        caches.put_rollup_catalog("t1", Arc::new(Vec::new()), 100.0);
        assert_eq!(
            caches.rollup_catalog("t1", 159.9),
            Some(Arc::new(Vec::new()))
        );
        assert_eq!(caches.rollup_catalog("t1", 160.0), None);
        let next = Caches::with_rollup_catalogs_of(&caches);
        assert!(next.rollup_catalog("t1", 120.0).is_some());
    }

    #[test]
    fn encodings_are_kept_by_version_and_version_zero_forgets_them() {
        let caches = Caches::new();
        let catalog = Arc::new(ObservationCatalog {
            version: 3,
            encodings: Arc::new(Vec::new()),
            stamp: None,
        });
        caches.put_encodings("t1", Arc::clone(&catalog));
        assert!(caches.encodings("t1", 3).is_some());
        assert!(caches.encodings("t1", 4).is_none());
        assert!(caches.encodings("t1", 0).is_none());
        assert!(caches.encodings("t1", 3).is_none());
    }
}
