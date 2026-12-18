//! Where Explore's saved queries live: [`SavedQueryStore`], so the routes do not wait for
//! PostgreSQL, and [`MemorySavedQueries`], for tests and trials.
//!
//! What a PostgreSQL implementation keeps, for one installation: one row per saved query, with its
//! name, the Explore tab it is listed on (`signal`), the person who saved it, whether only they see
//! it (`private`) or everyone does (`team`), and the query document without its time range, as the
//! compact JSON text its writer sent, in their key order. [`SavedQueryStore::add`] counts the rows
//! and inserts under one lock, so two saves at once never both take the last place. A change and a
//! delete name who may make them in the statement itself, so a query made private meanwhile is not
//! deleted by an administrator.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::store::StoreError;

/// Only its owner lists and opens it.
pub const PRIVATE: &str = "private";
/// Everyone lists and opens it.
pub const TEAM: &str = "team";

/// One saved query, as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedQueryRecord {
    pub id: String,
    /// The person who saved it; only they change it.
    pub owner_user_id: String,
    /// The Explore tab it is listed on: `logs`, `traces` or `metrics`.
    pub signal: String,
    pub name: String,
    /// [`PRIVATE`] or [`TEAM`].
    pub visibility: String,
    /// The query document without `range`, as compact JSON in its writer's key order.
    pub document_text: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What a change writes. The tab is written only together with the document it comes from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SavedQueryChange {
    pub name: Option<String>,
    pub visibility: Option<String>,
    /// The document's text and the tab it opens in.
    pub document: Option<(String, String)>,
}

impl SavedQueryChange {
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.visibility.is_none() && self.document.is_none()
    }
}

/// What a save did.
#[derive(Debug, Clone, PartialEq)]
pub enum Added {
    Stored(SavedQueryRecord),
    /// The installation already keeps as many saved queries as it may; nothing was stored.
    Full,
}

/// Where saved queries live.
#[async_trait]
pub trait SavedQueryStore: Send + Sync {
    /// One tab's queries that `user_id` sees, by name, then id: their own, and every team query.
    async fn visible(
        &self,
        user_id: &str,
        signal: &str,
    ) -> Result<Vec<SavedQueryRecord>, StoreError>;

    /// A saved query by its id, whoever's it is.
    async fn get(&self, id: &str) -> Result<Option<SavedQueryRecord>, StoreError>;

    /// Store `query` unless `limit` are kept already. The count and the insert are one step, so two
    /// saves at once never both take the last place.
    async fn add(&self, query: SavedQueryRecord, limit: u64) -> Result<Added, StoreError>;

    /// Write `change` to one of `owner_user_id`'s queries, `updated_at` set to `now`; None when it
    /// is gone or not theirs.
    async fn change(
        &self,
        id: &str,
        owner_user_id: &str,
        change: &SavedQueryChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SavedQueryRecord>, StoreError>;

    /// Delete one query when `user_id` owns it, or, with `admin`, when it is a team query. False
    /// when nothing was deleted.
    async fn remove(&self, id: &str, user_id: &str, admin: bool) -> Result<bool, StoreError>;
}

/// Saved queries in memory, for tests and trials. Lists sort names by their bytes; PostgreSQL sorts
/// them by the database's collation.
#[derive(Clone, Default)]
pub struct MemorySavedQueries {
    rows: Arc<Mutex<BTreeMap<String, SavedQueryRecord>>>,
}

impl MemorySavedQueries {
    pub fn new() -> Self {
        Self::default()
    }

    fn rows(&self) -> MutexGuard<'_, BTreeMap<String, SavedQueryRecord>> {
        self.rows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every stored query, by id.
    pub fn all(&self) -> Vec<SavedQueryRecord> {
        self.rows().values().cloned().collect()
    }
}

#[async_trait]
impl SavedQueryStore for MemorySavedQueries {
    async fn visible(
        &self,
        user_id: &str,
        signal: &str,
    ) -> Result<Vec<SavedQueryRecord>, StoreError> {
        let mut rows: Vec<SavedQueryRecord> = self
            .rows()
            .values()
            .filter(|row| {
                row.signal == signal && (row.visibility == TEAM || row.owner_user_id == user_id)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(rows)
    }

    async fn get(&self, id: &str) -> Result<Option<SavedQueryRecord>, StoreError> {
        Ok(self.rows().get(id).cloned())
    }

    async fn add(&self, query: SavedQueryRecord, limit: u64) -> Result<Added, StoreError> {
        let mut rows = self.rows();
        if rows.len() as u64 >= limit {
            return Ok(Added::Full);
        }
        rows.insert(query.id.clone(), query.clone());
        Ok(Added::Stored(query))
    }

    async fn change(
        &self,
        id: &str,
        owner_user_id: &str,
        change: &SavedQueryChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SavedQueryRecord>, StoreError> {
        let mut rows = self.rows();
        let Some(row) = rows
            .get_mut(id)
            .filter(|row| row.owner_user_id == owner_user_id)
        else {
            return Ok(None);
        };
        if let Some(name) = &change.name {
            row.name.clone_from(name);
        }
        if let Some(visibility) = &change.visibility {
            row.visibility.clone_from(visibility);
        }
        if let Some((text, signal)) = &change.document {
            row.document_text.clone_from(text);
            row.signal.clone_from(signal);
        }
        row.updated_at = now;
        Ok(Some(row.clone()))
    }

    async fn remove(&self, id: &str, user_id: &str, admin: bool) -> Result<bool, StoreError> {
        let mut rows = self.rows();
        let allowed = rows
            .get(id)
            .is_some_and(|row| row.owner_user_id == user_id || (admin && row.visibility == TEAM));
        Ok(allowed && rows.remove(id).is_some())
    }
}
