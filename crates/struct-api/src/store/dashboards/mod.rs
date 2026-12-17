mod memory;

pub use memory::MemoryDashboards;

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::store::StoreError;

/// The one document format a version holds.
pub const FORMAT_V1: &str = "struct.dashboard/v1";
/// Every caller with the scope reads and saves a team dashboard.
pub const TEAM: &str = "team";
/// A private dashboard is its owner's alone.
pub const PRIVATE: &str = "private";

/// A dashboard: who owns it, who may read it, and what its latest version says of it.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardRecord {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub folder: Option<String>,
    pub panel_count: i32,
    /// [`TEAM`] or [`PRIVATE`].
    pub visibility: String,
    /// The person it belongs to; none for a dashboard an API key created.
    pub owner_user_id: Option<String>,
    pub owner_agent_id: Option<String>,
    /// The actor that created it, as stored.
    pub creator: Value,
    /// Who sent the create that made it, and its idempotency key.
    pub creation_identity: String,
    pub creation_key: String,
    /// What that create made: the SHA-256 of its content hash and visibility.
    pub creation_hash: String,
    pub latest_version: i32,
    pub deleted_at: Option<DateTime<Utc>>,
    pub deleted_by: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A saved version. Never changed once written.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionRecord {
    pub dashboard_id: String,
    pub version: i32,
    /// The writer's text, exactly as sent.
    pub document_text: String,
    pub content_hash: String,
    pub author: Value,
    pub based_on_version: Option<i32>,
    pub restored_from_version: Option<i32>,
    /// Who sent the save that wrote it, and its idempotency key.
    pub write_identity: String,
    pub write_key: String,
    pub created_at: DateTime<Utc>,
}

/// Which dashboards a list shows, newest change first.
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    /// The person reading; none for an API key. A person reads team dashboards and their own
    /// private ones; an API key reads team dashboards.
    pub reader_user_id: Option<String>,
    /// With `deleted`: also every deleted team dashboard, not only the reader's own.
    pub reader_is_admin: bool,
    /// Words in the title or folder, as PostgreSQL's `websearch_to_tsquery('simple', ...)` reads them.
    pub search: Option<String>,
    pub folder: Option<String>,
    pub no_folder: bool,
    pub visibility: Option<String>,
    /// The deleted dashboards the reader may restore, instead of the live ones.
    pub deleted: bool,
    /// With `deleted`: only those deleted at this time or later.
    pub deleted_since: Option<DateTime<Utc>>,
    /// The `(updated_at, id)` of the last dashboard of the previous page.
    pub after: Option<(DateTime<Utc>, String)>,
    pub limit: i64,
}

/// A dashboard with its latest version's author.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedDashboard {
    pub dashboard: DashboardRecord,
    pub updated_by: Value,
}

/// What inserting a dashboard did.
#[derive(Debug, Clone, PartialEq)]
pub enum Inserted {
    New,
    /// The same caller's create with the same idempotency key made this dashboard first.
    CreationKeyTaken(Box<DashboardRecord>),
    /// Another dashboard, deleted or not, has the slug.
    SlugTaken,
}

/// What setting the home did: the id chosen before, and whether the choice changed.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeWrite {
    pub before: Option<String>,
    pub changed: bool,
}

/// Where dashboards live.
#[async_trait]
pub trait DashboardStore: Send + Sync {
    /// Start a transaction.
    async fn begin(&self) -> Result<Box<dyn DashboardTx>, StoreError>;

    /// The ids of the SLOs a dashboard's SLO panel can name, or None where there are no SLOs to
    /// check a panel against.
    async fn slo_ids(&self) -> Result<Option<BTreeSet<String>>, StoreError> {
        Ok(None)
    }
}

/// One transaction over the dashboards. Dropped before [`DashboardTx::commit`], it changes
/// nothing.
#[async_trait]
pub trait DashboardTx: Send {
    /// A dashboard by its id, deleted or not; with `lock`, held until the transaction ends.
    async fn dashboard(
        &mut self,
        id: &str,
        lock: bool,
    ) -> Result<Option<DashboardRecord>, StoreError>;
    /// A dashboard by its slug, deleted or not.
    async fn dashboard_by_slug(
        &mut self,
        slug: &str,
    ) -> Result<Option<DashboardRecord>, StoreError>;
    /// The dashboard this caller's create with this idempotency key made.
    async fn created_by(
        &mut self,
        identity: &str,
        key: &str,
    ) -> Result<Option<DashboardRecord>, StoreError>;
    /// Slugs equal to `base` or starting `<base>-`, deleted dashboards included.
    async fn slugs_like(&mut self, base: &str) -> Result<BTreeSet<String>, StoreError>;
    /// Insert a dashboard unless its creation key or its slug is taken, the creation key deciding
    /// first. Either answer leaves the transaction usable for another attempt; any other conflict,
    /// its id's included, is an error.
    async fn insert_dashboard(&mut self, row: &DashboardRecord) -> Result<Inserted, StoreError>;
    /// Write a dashboard's changed fields: everything but its id, slug and creation.
    async fn update_dashboard(&mut self, row: &DashboardRecord) -> Result<(), StoreError>;
    async fn version(
        &mut self,
        dashboard_id: &str,
        version: i32,
    ) -> Result<Option<VersionRecord>, StoreError>;
    /// The version this caller's save with this idempotency key wrote.
    async fn written(
        &mut self,
        dashboard_id: &str,
        identity: &str,
        key: &str,
    ) -> Result<Option<VersionRecord>, StoreError>;
    /// Versions newest first, below `before` when given.
    async fn versions(
        &mut self,
        dashboard_id: &str,
        before: Option<i32>,
        limit: i64,
    ) -> Result<Vec<VersionRecord>, StoreError>;
    async fn insert_version(&mut self, version: &VersionRecord) -> Result<(), StoreError>;
    async fn list(&mut self, query: &ListQuery) -> Result<Vec<ListedDashboard>, StoreError>;
    /// A live team dashboard: `id`'s, or with none the earliest created (the automatic home).
    async fn team_dashboard(
        &mut self,
        id: Option<&str>,
    ) -> Result<Option<ListedDashboard>, StoreError>;
    /// How many live dashboards the reader can read are in each folder; `None` counts those
    /// without one.
    async fn folder_counts(
        &mut self,
        reader_user_id: Option<&str>,
    ) -> Result<Vec<(Option<String>, i64)>, StoreError>;
    /// The chosen home's id, kept whatever has become of that dashboard.
    async fn home(&mut self) -> Result<Option<String>, StoreError>;
    async fn set_home(
        &mut self,
        dashboard_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<HomeWrite, StoreError>;
    async fn commit(self: Box<Self>) -> Result<(), StoreError>;
}

/// Whether `record` matches `search` as this server reads PostgreSQL's
/// `websearch_to_tsquery('simple', search)` against its title and folder, for the stores that do
/// not run it: every word of the search is a word of the title or folder, and none written after a
/// `-` is. Case does not matter. A search without words matches nothing.
pub fn matches_search(record: &DashboardRecord, search: &str) -> bool {
    let mut have: BTreeSet<String> = words(&record.title).into_iter().collect();
    have.extend(words(record.folder.as_deref().unwrap_or("")));
    let mut any = false;
    for token in search.split_whitespace() {
        let (negated, token) = match token.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, token),
        };
        for word in words(token) {
            any = true;
            if have.contains(&word) == negated {
                return false;
            }
        }
    }
    any
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}
