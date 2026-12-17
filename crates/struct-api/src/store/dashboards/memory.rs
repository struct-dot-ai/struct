//! Dashboards in memory: for tests, and for trying the server without PostgreSQL. One lock covers
//! everything, so a transaction runs alone, and one dropped before its commit puts back what it
//! changed. Everything is lost when the process stops.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{
    matches_search, DashboardRecord, DashboardStore, DashboardTx, HomeWrite, Inserted, ListQuery,
    ListedDashboard, VersionRecord, TEAM,
};
use crate::store::StoreError;

#[derive(Debug, Clone, Default)]
struct Tables {
    dashboards: BTreeMap<String, DashboardRecord>,
    versions: BTreeMap<(String, i32), VersionRecord>,
    home: Option<String>,
}

/// The dashboard store in memory.
#[derive(Debug, Clone, Default)]
pub struct MemoryDashboards {
    tables: Arc<Mutex<Tables>>,
    slo_ids: Option<BTreeSet<String>>,
}

impl MemoryDashboards {
    pub fn new() -> Self {
        Self::default()
    }

    /// The store, with the ids of the SLOs a dashboard's SLO panel can name.
    pub fn with_slo_ids(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.slo_ids = Some(ids.into_iter().collect());
        self
    }
}

#[async_trait]
impl DashboardStore for MemoryDashboards {
    async fn begin(&self) -> Result<Box<dyn DashboardTx>, StoreError> {
        Ok(Box::new(MemoryTx {
            tables: self.tables.clone().lock_owned().await,
            undo: None,
            committed: false,
        }))
    }

    async fn slo_ids(&self) -> Result<Option<BTreeSet<String>>, StoreError> {
        Ok(self.slo_ids.clone())
    }
}

struct MemoryTx {
    tables: OwnedMutexGuard<Tables>,
    /// The tables as they were before this transaction's first change.
    undo: Option<Tables>,
    committed: bool,
}

impl MemoryTx {
    fn change(&mut self) -> &mut Tables {
        if self.undo.is_none() {
            self.undo = Some(self.tables.clone());
        }
        &mut self.tables
    }

    fn listed(&self, dashboard: &DashboardRecord) -> ListedDashboard {
        let updated_by = self
            .tables
            .versions
            .get(&(dashboard.id.clone(), dashboard.latest_version))
            .map_or(Value::Null, |version| version.author.clone());
        ListedDashboard {
            dashboard: dashboard.clone(),
            updated_by,
        }
    }
}

impl Drop for MemoryTx {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(undo) = self.undo.take() {
                *self.tables = undo;
            }
        }
    }
}

fn live_for(dashboard: &DashboardRecord, reader: Option<&str>) -> bool {
    dashboard.deleted_at.is_none()
        && (dashboard.visibility == TEAM
            || reader.is_some_and(|reader| dashboard.owner_user_id.as_deref() == Some(reader)))
}

#[async_trait]
impl DashboardTx for MemoryTx {
    async fn dashboard(
        &mut self,
        id: &str,
        _lock: bool,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        Ok(self.tables.dashboards.get(id).cloned())
    }

    async fn dashboard_by_slug(
        &mut self,
        slug: &str,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        Ok(self
            .tables
            .dashboards
            .values()
            .find(|dashboard| dashboard.slug == slug)
            .cloned())
    }

    async fn created_by(
        &mut self,
        identity: &str,
        key: &str,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        Ok(self
            .tables
            .dashboards
            .values()
            .find(|d| d.creation_identity == identity && d.creation_key == key)
            .cloned())
    }

    async fn slugs_like(&mut self, base: &str) -> Result<BTreeSet<String>, StoreError> {
        let prefix = format!("{base}-");
        Ok(self
            .tables
            .dashboards
            .values()
            .filter(|d| d.slug == base || d.slug.starts_with(&prefix))
            .map(|d| d.slug.clone())
            .collect())
    }

    async fn insert_dashboard(&mut self, row: &DashboardRecord) -> Result<Inserted, StoreError> {
        let tables = &self.tables;
        if let Some(existing) = tables.dashboards.values().find(|d| {
            d.creation_identity == row.creation_identity && d.creation_key == row.creation_key
        }) {
            return Ok(Inserted::CreationKeyTaken(Box::new(existing.clone())));
        }
        if tables.dashboards.values().any(|d| d.slug == row.slug) {
            return Ok(Inserted::SlugTaken);
        }
        if tables.dashboards.contains_key(&row.id) {
            return Err(StoreError(format!(
                "a dashboard already has the id {}",
                row.id
            )));
        }
        self.change().dashboards.insert(row.id.clone(), row.clone());
        Ok(Inserted::New)
    }

    async fn update_dashboard(&mut self, row: &DashboardRecord) -> Result<(), StoreError> {
        let tables = self.change();
        match tables.dashboards.get_mut(&row.id) {
            Some(existing) => {
                existing.title = row.title.clone();
                existing.folder = row.folder.clone();
                existing.panel_count = row.panel_count;
                existing.visibility = row.visibility.clone();
                existing.owner_user_id = row.owner_user_id.clone();
                existing.owner_agent_id = row.owner_agent_id.clone();
                existing.latest_version = row.latest_version;
                existing.deleted_at = row.deleted_at;
                existing.deleted_by = row.deleted_by.clone();
                existing.updated_at = row.updated_at;
                Ok(())
            }
            None => Err(StoreError(format!("no dashboard {}", row.id))),
        }
    }

    async fn version(
        &mut self,
        dashboard_id: &str,
        version: i32,
    ) -> Result<Option<VersionRecord>, StoreError> {
        Ok(self
            .tables
            .versions
            .get(&(dashboard_id.to_owned(), version))
            .cloned())
    }

    async fn written(
        &mut self,
        dashboard_id: &str,
        identity: &str,
        key: &str,
    ) -> Result<Option<VersionRecord>, StoreError> {
        Ok(self
            .tables
            .versions
            .values()
            .find(|v| {
                v.dashboard_id == dashboard_id && v.write_identity == identity && v.write_key == key
            })
            .cloned())
    }

    async fn versions(
        &mut self,
        dashboard_id: &str,
        before: Option<i32>,
        limit: i64,
    ) -> Result<Vec<VersionRecord>, StoreError> {
        let mut found: Vec<VersionRecord> = self
            .tables
            .versions
            .values()
            .filter(|v| v.dashboard_id == dashboard_id && before.is_none_or(|b| v.version < b))
            .cloned()
            .collect();
        found.sort_by_key(|v| std::cmp::Reverse(v.version));
        found.truncate(usize::try_from(limit).unwrap_or(0));
        Ok(found)
    }

    async fn insert_version(&mut self, version: &VersionRecord) -> Result<(), StoreError> {
        let key = (version.dashboard_id.clone(), version.version);
        let tables = &self.tables;
        if !tables.dashboards.contains_key(&version.dashboard_id) {
            return Err(StoreError(format!("no dashboard {}", version.dashboard_id)));
        }
        let taken = tables.versions.contains_key(&key)
            || tables.versions.values().any(|v| {
                v.dashboard_id == version.dashboard_id
                    && v.write_identity == version.write_identity
                    && v.write_key == version.write_key
            });
        if taken {
            return Err(StoreError(format!(
                "version {} of dashboard {} or its write key is taken",
                version.version, version.dashboard_id
            )));
        }
        self.change().versions.insert(key, version.clone());
        Ok(())
    }

    async fn list(&mut self, query: &ListQuery) -> Result<Vec<ListedDashboard>, StoreError> {
        let reader = query.reader_user_id.as_deref();
        let mut found: Vec<&DashboardRecord> = self
            .tables
            .dashboards
            .values()
            .filter(|d| {
                if query.deleted {
                    let own = reader.is_some_and(|r| d.owner_user_id.as_deref() == Some(r));
                    let restorable = own || (query.reader_is_admin && d.visibility == TEAM);
                    d.deleted_at.is_some()
                        && restorable
                        && query
                            .deleted_since
                            .is_none_or(|since| d.deleted_at.is_some_and(|at| at >= since))
                } else {
                    live_for(d, reader)
                }
            })
            .filter(|d| query.search.as_deref().is_none_or(|s| matches_search(d, s)))
            .filter(|d| query.folder.is_none() || d.folder == query.folder)
            .filter(|d| !query.no_folder || d.folder.is_none())
            .filter(|d| {
                query
                    .visibility
                    .as_deref()
                    .is_none_or(|visibility| d.visibility == visibility)
            })
            .filter(|d| {
                query.after.as_ref().is_none_or(|(updated_at, id)| {
                    (d.updated_at, d.id.as_str()) < (*updated_at, id.as_str())
                })
            })
            .collect();
        found.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
        found.truncate(usize::try_from(query.limit).unwrap_or(0));
        Ok(found.into_iter().map(|d| self.listed(d)).collect())
    }

    async fn team_dashboard(
        &mut self,
        id: Option<&str>,
    ) -> Result<Option<ListedDashboard>, StoreError> {
        let found = self
            .tables
            .dashboards
            .values()
            .filter(|d| d.deleted_at.is_none() && d.visibility == TEAM)
            .filter(|d| id.is_none_or(|id| d.id == id))
            .min_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(found.map(|d| self.listed(d)))
    }

    async fn folder_counts(
        &mut self,
        reader_user_id: Option<&str>,
    ) -> Result<Vec<(Option<String>, i64)>, StoreError> {
        let mut counts: BTreeMap<Option<String>, i64> = BTreeMap::new();
        for dashboard in self.tables.dashboards.values() {
            if live_for(dashboard, reader_user_id) {
                *counts.entry(dashboard.folder.clone()).or_default() += 1;
            }
        }
        Ok(counts.into_iter().collect())
    }

    async fn home(&mut self) -> Result<Option<String>, StoreError> {
        Ok(self.tables.home.clone())
    }

    async fn set_home(
        &mut self,
        dashboard_id: Option<&str>,
        _now: DateTime<Utc>,
    ) -> Result<HomeWrite, StoreError> {
        let before = self.tables.home.clone();
        let changed = before.as_deref() != dashboard_id;
        if changed {
            self.change().home = dashboard_id.map(str::to_owned);
        }
        Ok(HomeWrite { before, changed })
    }

    async fn commit(mut self: Box<Self>) -> Result<(), StoreError> {
        self.committed = true;
        Ok(())
    }
}
