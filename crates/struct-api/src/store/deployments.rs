//! Where recorded deployments live: [`DeploymentStore`], so what reads them does not wait for
//! PostgreSQL, and [`MemoryDeployments`], for tests and trials.
//!
//! What a PostgreSQL implementation keeps, for one installation: one row per deployment, never
//! changed once recorded. Two rules belong to the store:
//!
//! - A source's `external_id` names one deployment. Recording it again keeps nothing and answers the
//!   deployment first recorded, whatever the repeat says.
//! - A deployment recorded without the commit it replaced gets the commit of the last successful one
//!   before it, of its repository to its environment, whichever source recorded that one.
//!
//! A repository's owner and name are kept as given and compared by their [`name_key`], ignoring case;
//! an environment is compared exactly. An id is kept in lowercase and found in any letter case.

use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use struct_ql::contract::DeploymentRef;

use crate::store::StoreError;

/// The `source` of a deployment recorded through the API.
pub const CUSTOM: &str = "custom";
/// The `status` of a deployment that reached its environment.
pub const SUCCESS: &str = "success";

/// What a repository owner or name is compared by: each of its letters in lowercase, as Unicode maps
/// it alone. Every store uses this one, so `Équipe` and `équipe` are one name, `I` is `i` and never the
/// Turkish `ı`, and no database's locale has a say.
pub fn name_key(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

/// One deployment, as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct DeploymentRecord {
    pub id: String,
    /// How it was recorded: [`CUSTOM`] here.
    pub source: String,
    /// The caller's own key for it, unique for its source.
    pub external_id: String,
    pub repository_owner: String,
    pub repository_name: String,
    pub environment: String,
    pub sha: String,
    /// The commit it replaced; None for a first deployment.
    pub previous_sha: Option<String>,
    /// [`SUCCESS`], `failure` or `error`.
    pub status: String,
    pub deployed_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// Which deployments a list reads: those that match every field given, both times included.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeploymentQuery {
    /// The repository's owner and name.
    pub repository: Option<(String, String)>,
    pub environment: Option<String>,
    pub status: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    /// How many to read at most; a query that sets none reads none.
    pub limit: u32,
    pub offset: u64,
}

/// Where deployments live.
#[async_trait]
pub trait DeploymentStore: Send + Sync {
    /// Keep `deployment`, or find the one its source and `external_id` already name. Answers the one
    /// kept. Without a `previous_sha` it gets the `sha` of the last successful deployment of its
    /// repository to its environment before its `deployed_at`. Only a new one is checked: an unknown
    /// source or status, a field that is too long or an id already used is an error.
    async fn record(&self, deployment: DeploymentRecord) -> Result<DeploymentRecord, StoreError>;

    /// A deployment by its id, in any letter case.
    async fn get(&self, id: &str) -> Result<Option<DeploymentRecord>, StoreError>;

    /// The deployments `query` finds, newest first; those of one time by id, last first.
    async fn list(&self, query: &DeploymentQuery) -> Result<Vec<DeploymentRecord>, StoreError>;

    /// The deployment a query document's range names: the one with its `id`, in any letter case and
    /// whatever its status, or the `nth` most recent (1 when it says none) successful one of its
    /// `repository` to its `environment`.
    async fn find_for_range(
        &self,
        asked: &DeploymentRef,
    ) -> Result<Option<DeploymentRecord>, StoreError> {
        if let Some(id) = &asked.id {
            return self.get(id).await;
        }
        let repository = asked.repository.as_deref().and_then(|r| r.split_once('/'));
        let (Some((owner, name)), Some(environment)) = (repository, &asked.environment) else {
            return Ok(None);
        };
        let nth = u64::try_from(asked.nth.unwrap_or(1)).unwrap_or(1).max(1);
        let found = self
            .list(&DeploymentQuery {
                repository: Some((owner.into(), name.into())),
                environment: Some(environment.clone()),
                status: Some(SUCCESS.into()),
                limit: 1,
                offset: nth - 1,
                ..DeploymentQuery::default()
            })
            .await?;
        Ok(found.into_iter().next())
    }
}

/// Deployments in memory, for tests and trials.
#[derive(Clone, Default)]
pub struct MemoryDeployments {
    rows: Arc<Mutex<Vec<DeploymentRecord>>>,
}

impl MemoryDeployments {
    pub fn new() -> Self {
        Self::default()
    }

    fn rows(&self) -> MutexGuard<'_, Vec<DeploymentRecord>> {
        self.rows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn is_of(row: &DeploymentRecord, owner: &str, name: &str) -> bool {
    name_key(&row.repository_owner) == name_key(owner)
        && name_key(&row.repository_name) == name_key(name)
}

/// Whether the `deployments` table takes a new row: its checks and its columns' lengths.
fn is_storable(row: &DeploymentRecord) -> bool {
    let lengths = [
        (&row.id, 36),
        (&row.external_id, 255),
        (&row.repository_owner, 255),
        (&row.repository_name, 255),
        (&row.environment, 255),
        (&row.sha, 64),
        (row.previous_sha.as_ref().unwrap_or(&row.sha), 64),
    ];
    ["github", CUSTOM].contains(&row.source.as_str())
        && [SUCCESS, "failure", "error"].contains(&row.status.as_str())
        && lengths
            .iter()
            .all(|(text, most)| text.chars().count() <= *most)
}

#[async_trait]
impl DeploymentStore for MemoryDeployments {
    async fn record(
        &self,
        mut deployment: DeploymentRecord,
    ) -> Result<DeploymentRecord, StoreError> {
        let mut rows = self.rows();
        if let Some(kept) = rows.iter().find(|row| {
            row.source == deployment.source && row.external_id == deployment.external_id
        }) {
            return Ok(kept.clone());
        }
        deployment.id.make_ascii_lowercase();
        if !is_storable(&deployment) || rows.iter().any(|row| row.id == deployment.id) {
            return Err(StoreError("this deployment can't be stored".into()));
        }
        if deployment.previous_sha.is_none() {
            let (owner, name) = (&deployment.repository_owner, &deployment.repository_name);
            deployment.previous_sha = rows
                .iter()
                .filter(|row| {
                    is_of(row, owner, name)
                        && row.environment == deployment.environment
                        && row.status == SUCCESS
                        && row.deployed_at < deployment.deployed_at
                })
                .max_by_key(|row| (row.deployed_at, row.created_at, row.id.clone()))
                .map(|row| row.sha.clone());
        }
        rows.push(deployment.clone());
        Ok(deployment)
    }

    async fn get(&self, id: &str) -> Result<Option<DeploymentRecord>, StoreError> {
        let id = id.to_ascii_lowercase();
        Ok(self.rows().iter().find(|row| row.id == id).cloned())
    }

    async fn list(&self, query: &DeploymentQuery) -> Result<Vec<DeploymentRecord>, StoreError> {
        let wanted =
            |asked: &Option<String>, value: &str| asked.as_ref().is_none_or(|a| a == value);
        let repository = query.repository.as_ref();
        let mut found: Vec<DeploymentRecord> = self
            .rows()
            .iter()
            .filter(|row| {
                repository.is_none_or(|(owner, name)| is_of(row, owner, name))
                    && wanted(&query.environment, &row.environment)
                    && wanted(&query.status, &row.status)
                    && query.since.is_none_or(|since| row.deployed_at >= since)
                    && query.until.is_none_or(|until| row.deployed_at <= until)
            })
            .cloned()
            .collect();
        found.sort_by(|a, b| (b.deployed_at, &b.id).cmp(&(a.deployed_at, &a.id)));
        let offset = usize::try_from(query.offset).unwrap_or(usize::MAX);
        Ok(found
            .into_iter()
            .skip(offset)
            .take(query.limit as usize)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn deployment(id: &str, sha: &str, status: &str, minute: i64) -> DeploymentRecord {
        let at = Utc
            .timestamp_opt(1_800_000_000 + minute * 60, 0)
            .single()
            .expect("a time");
        DeploymentRecord {
            id: id.into(),
            source: CUSTOM.into(),
            external_id: format!("key-{id}"),
            repository_owner: "Acme".into(),
            repository_name: "Checkout".into(),
            environment: "production".into(),
            sha: sha.into(),
            previous_sha: None,
            status: status.into(),
            deployed_at: at,
            created_at: at,
        }
    }

    #[test]
    fn a_name_is_compared_letter_by_letter_in_lowercase_in_no_language() {
        for (name, key) in [
            ("Équipe-I", "équipe-i"),
            ("équipe-i", "équipe-i"),
            ("ı", "ı"),
            ("İ", "i\u{307}"),
            ("ΟΔΟΣ", "οδοσ"),
        ] {
            assert_eq!(name_key(name), key);
        }
    }

    #[tokio::test]
    async fn a_range_finds_a_deployment_by_id_or_the_nth_most_recent_successful_one() {
        let store = MemoryDeployments::new();
        for (id, sha, status, minute) in [
            ("a1", "aaaaaaa", SUCCESS, 0),
            ("b2", "bbbbbbb", SUCCESS, 10),
            ("C3", "ccccccc", "failure", 20),
        ] {
            store
                .record(deployment(id, sha, status, minute))
                .await
                .unwrap();
        }
        let by_id = |id: &str| DeploymentRef {
            id: Some(id.into()),
            repository: None,
            environment: None,
            nth: None,
        };
        let latest = |repository: &str, environment: &str, nth| DeploymentRef {
            id: None,
            repository: Some(repository.into()),
            environment: Some(environment.into()),
            nth,
        };
        for (asked, expected) in [
            (by_id("C3"), Some("c3")),
            (by_id("c3"), Some("c3")),
            (by_id("d4"), None),
            (latest("acme/checkout", "production", None), Some("b2")),
            (latest("ACME/checkout", "production", Some(2)), Some("a1")),
            (latest("acme/checkout", "production", Some(3)), None),
            (latest("acme/checkout", "Production", None), None),
            (latest("acme/other", "production", None), None),
        ] {
            let found = store.find_for_range(&asked).await.unwrap();
            assert_eq!(found.as_ref().map(|d| d.id.as_str()), expected, "{asked:?}");
        }
    }
}
