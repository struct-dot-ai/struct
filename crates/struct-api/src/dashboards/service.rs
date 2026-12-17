use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use chrono::{DateTime, TimeDelta, Timelike, Utc};
use serde_json::Value;
use struct_ql::json::Json;
use tokio::time::{timeout_at, Instant};

use super::check::{self, Checked};
use super::diff::diff_documents;
use super::model::{
    ActorView, Detail, Diff, Folder, FolderList, Home, Issue, List, SaveResult, Summary,
    VersionList, VersionSummary,
};
use super::preflight;
use super::probe::{self, PanelReader};
use super::text::{self, content_hash, sha256_hex, Refused};
use crate::auth::KeyKind;
use crate::observations::model::ObservationActor;
use crate::store::dashboards::{
    DashboardRecord, DashboardStore, DashboardTx, Inserted, ListQuery, ListedDashboard,
    VersionRecord, PRIVATE, TEAM,
};
use crate::store::{KeyQuery, KeyStore, StoreError};

/// The owner id of whatever the administrator key makes: one person, whichever key is current.
pub const ADMIN_USER_ID: &str = "admin";
const PERSON_KINDS: [&str; 2] = ["person", "mcp_client"];
const SLUG_ATTEMPTS: usize = 5;

/// Why a dashboard route refused.
#[derive(Debug, Clone, PartialEq)]
pub enum DashboardError {
    /// Missing, deleted and unreadable dashboards share one answer.
    NotFound,
    /// The document can't be saved: every error, and every warning.
    Invalid {
        errors: Vec<Issue>,
        warnings: Vec<Issue>,
    },
    /// A stale version, a taken slug, or an idempotency key reused for something else.
    Conflict(String),
    /// The caller can read the dashboard but not do this to it.
    Forbidden(String),
    TooLarge(String),
    InvalidCursor,
    /// A private dashboard can't be the home.
    Private(String),
    Store(StoreError),
}

impl From<StoreError> for DashboardError {
    fn from(error: StoreError) -> Self {
        DashboardError::Store(error)
    }
}

impl From<Refused> for DashboardError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::TooLarge(message) => DashboardError::TooLarge(message),
            Refused::Invalid(errors) => DashboardError::Invalid {
                errors,
                warnings: Vec::new(),
            },
        }
    }
}

fn stale(expected: i32, latest: i32) -> DashboardError {
    DashboardError::Conflict(format!(
        "Dashboard changed since version {expected}: it is at version {latest}. Get the latest version and reapply your edit."
    ))
}

/// Who is calling: the actor its credential acts as, and whether it is an administrator.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardCaller {
    pub actor: ObservationActor,
    pub is_admin: bool,
}

impl DashboardCaller {
    /// The person a dashboard can belong to: a person, or their MCP connection. Never a key.
    pub fn user_id(&self) -> Option<&str> {
        if PERSON_KINDS.contains(&self.actor.kind.as_str()) {
            self.actor.user_id.as_deref().filter(|id| !id.is_empty())
        } else {
            None
        }
    }

    pub fn is_person(&self) -> bool {
        self.actor.kind == "person"
            && self
                .actor
                .user_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
    }

    /// Who an idempotency key belongs to: two callers never replay each other's saves.
    pub fn identity(&self) -> String {
        let actor = &self.actor;
        if actor.kind == "struct_agent" {
            return format!(
                "agent:{}:{}",
                actor.agent_type.as_deref().unwrap_or(""),
                actor.agent_id.as_deref().unwrap_or("")
            );
        }
        match self.user_id() {
            Some(user_id) => format!("{}:{user_id}", actor.kind),
            None => format!(
                "{}:{}",
                actor.kind,
                actor.credential_id.as_deref().unwrap_or("")
            ),
        }
    }
}

/// The names views show: people by user id, keys by id. Someone missing is shown unnamed.
#[async_trait]
pub trait Names: Send + Sync {
    async fn people(
        &self,
        user_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError>;
    async fn keys(
        &self,
        key_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError>;
}

/// One installation's names: the administrator, and API keys by the names they were given.
pub struct InstallationNames<'a> {
    pub keys: &'a dyn KeyStore,
    pub now: DateTime<Utc>,
}

#[async_trait]
impl Names for InstallationNames<'_> {
    async fn people(
        &self,
        user_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(user_ids
            .iter()
            .filter(|id| id.as_str() == ADMIN_USER_ID)
            .map(|id| (id.clone(), "Administrator".to_owned()))
            .collect())
    }

    async fn keys(
        &self,
        key_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let mut names = BTreeMap::new();
        let mut offset = 0;
        while !key_ids.is_empty() && names.len() < key_ids.len() {
            let page = self
                .keys
                .list_keys(&KeyQuery {
                    kind: KeyKind::Api,
                    include_ingest: false,
                    active_only: false,
                    scope: None,
                    now: self.now,
                    offset,
                    limit: 100,
                })
                .await?;
            for (key, _) in &page.keys {
                if key_ids.contains(&key.id) {
                    names.insert(key.id.clone(), key.name.clone());
                }
            }
            offset += page.keys.len() as u64;
            if page.keys.is_empty() || offset >= page.total {
                break;
            }
        }
        Ok(names)
    }
}

/// Words a view or refusal uses that differ where the dashboards are served.
#[derive(Debug, Clone, PartialEq)]
pub struct Wording {
    /// A person the names don't know.
    pub unnamed_person: String,
    pub delete_forbidden: String,
    pub home_private: String,
    /// The actor kinds that are keys, shown by their key's name.
    pub key_kinds: Vec<String>,
}

impl Default for Wording {
    fn default() -> Self {
        Self {
            unnamed_person: "A person".into(),
            delete_forbidden:
                "Only the dashboard's owner or an administrator can delete or restore it.".into(),
            home_private:
                "A private dashboard can't be the home dashboard. Share it with the team first."
                    .into(),
            key_kinds: vec![crate::observations::model::ACTOR_KEY.into()],
        }
    }
}

/// How this installation serves dashboards.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardsConfig {
    /// The web app's address: a dashboard's `link` is `<web_url>/dashboards/<id>`, and without
    /// one the path `/dashboards/<id>`.
    pub web_url: Option<String>,
    /// How long a deleted dashboard can be restored.
    pub restore_window: TimeDelta,
    pub wording: Wording,
}

impl Default for DashboardsConfig {
    fn default() -> Self {
        Self {
            web_url: None,
            restore_window: TimeDelta::days(30),
            wording: Wording::default(),
        }
    }
}

/// What a list asks for.
#[derive(Debug, Clone, Default)]
pub struct ListRequest {
    pub search: Option<String>,
    pub folder: Option<String>,
    pub visibility: Option<String>,
    pub deleted: bool,
    pub cursor: Option<String>,
    pub limit: i64,
    pub no_folder: bool,
}

/// A save of a whole document.
#[derive(Debug, Clone, Default)]
pub struct SaveRequest {
    pub document: String,
    pub visibility: Option<String>,
    pub expected_version: i32,
    pub idempotency_key: Option<String>,
    pub dry_run: bool,
}

/// The dashboard rules over one store.
#[derive(Clone)]
pub struct Dashboards(Arc<Inner>);

struct Inner {
    store: Arc<dyn DashboardStore>,
    config: DashboardsConfig,
    probe: Arc<dyn PanelReader>,
    names: Option<Arc<dyn Names>>,
}

/// Names read for one answer.
#[derive(Default)]
struct Views {
    people: BTreeMap<String, String>,
    keys: BTreeMap<String, String>,
    /// The keys' names couldn't be read: a key missing from `keys` may still exist.
    keys_unread: bool,
}

fn actor_of(stored: &Value) -> ObservationActor {
    serde_json::from_value(stored.clone()).unwrap_or_default()
}

/// Times as the store keeps them: to the microsecond.
fn micros(at: DateTime<Utc>) -> DateTime<Utc> {
    at.with_nanosecond(at.nanosecond() / 1000 * 1000)
        .unwrap_or(at)
}

/// After `at` by at least a microsecond, so every change moves `updatedAt`.
fn after(now: DateTime<Utc>, at: DateTime<Utc>) -> DateTime<Utc> {
    micros(now).max(at + TimeDelta::microseconds(1))
}

fn isoformat(at: DateTime<Utc>) -> String {
    let micros = at.timestamp_subsec_micros();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{}{fraction}+00:00", at.format("%Y-%m-%dT%H:%M:%S"))
}

fn encode_cursor(updated_at: DateTime<Utc>, id: &str) -> String {
    let raw = serde_json::to_string(&(isoformat(updated_at), id)).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(raw)
}

fn decode_cursor(cursor: &str) -> Result<(DateTime<Utc>, String), DashboardError> {
    let engine = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let raw = engine
        .decode(cursor)
        .map_err(|_| DashboardError::InvalidCursor)?;
    let (moment, id): (String, String) =
        serde_json::from_slice(&raw).map_err(|_| DashboardError::InvalidCursor)?;
    let moment =
        DateTime::parse_from_rfc3339(&moment).map_err(|_| DashboardError::InvalidCursor)?;
    let uuid_like = id.len() == 36
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-');
    if !uuid_like {
        return Err(DashboardError::InvalidCursor);
    }
    Ok((moment.with_timezone(&Utc), id))
}

/// A slug from a title: lowercase letters and digits, the rest as dashes.
fn slug_base(title: &str) -> String {
    let mut slug = String::new();
    for c in title.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let trimmed: String = slug.trim_matches('-').chars().take(48).collect();
    let trimmed = trimmed.trim_matches('-');
    if trimmed.is_empty() {
        "dashboard".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl Dashboards {
    /// The rules over `store`, running each save's panels with `probe`.
    pub fn new(
        store: Arc<dyn DashboardStore>,
        config: DashboardsConfig,
        probe: Arc<dyn PanelReader>,
    ) -> Self {
        Self(Arc::new(Inner {
            store,
            config,
            probe,
            names: None,
        }))
    }

    /// Show people and keys by these names, in place of the installation's own
    /// ([`InstallationNames`]).
    pub fn with_names(self, names: Arc<dyn Names>) -> Self {
        Self(Arc::new(Inner {
            store: Arc::clone(&self.0.store),
            config: self.0.config.clone(),
            probe: Arc::clone(&self.0.probe),
            names: Some(names),
        }))
    }

    /// The names given with [`Dashboards::with_names`], if any.
    pub fn names(&self) -> Option<&Arc<dyn Names>> {
        self.0.names.as_ref()
    }

    pub fn store(&self) -> &Arc<dyn DashboardStore> {
        &self.0.store
    }

    pub fn config(&self) -> &DashboardsConfig {
        &self.0.config
    }

    pub fn link(&self, id: &str) -> String {
        match &self.0.config.web_url {
            Some(url) => format!("{}/dashboards/{id}", url.trim_end_matches('/')),
            None => format!("/dashboards/{id}"),
        }
    }

    // ── access ──

    fn readable(
        dashboard: Option<DashboardRecord>,
        caller: &DashboardCaller,
        deleted: bool,
    ) -> Result<DashboardRecord, DashboardError> {
        let dashboard = dashboard.ok_or(DashboardError::NotFound)?;
        if dashboard.deleted_at.is_some() != deleted {
            return Err(DashboardError::NotFound);
        }
        if dashboard.visibility == PRIVATE
            && (caller.user_id().is_none()
                || dashboard.owner_user_id.as_deref() != caller.user_id())
        {
            return Err(DashboardError::NotFound);
        }
        Ok(dashboard)
    }

    fn require_delete(
        &self,
        dashboard: &DashboardRecord,
        caller: &DashboardCaller,
    ) -> Result<(), DashboardError> {
        let Some(user_id) = caller.user_id() else {
            return Err(DashboardError::Forbidden(
                "Only a person can delete or restore a dashboard.".into(),
            ));
        };
        let owner = dashboard.owner_user_id.as_deref() == Some(user_id);
        if owner || (dashboard.visibility == TEAM && caller.is_admin) {
            return Ok(());
        }
        Err(DashboardError::Forbidden(
            self.0.config.wording.delete_forbidden.clone(),
        ))
    }

    async fn get_readable(
        tx: &mut Box<dyn DashboardTx>,
        caller: &DashboardCaller,
        id_or_slug: &str,
    ) -> Result<DashboardRecord, DashboardError> {
        let mut dashboard = tx.dashboard(id_or_slug, false).await?;
        if dashboard.is_none() {
            dashboard = tx.dashboard_by_slug(id_or_slug).await?;
        }
        Self::readable(dashboard, caller, false)
    }

    async fn latest(
        tx: &mut Box<dyn DashboardTx>,
        dashboard: &DashboardRecord,
    ) -> Result<VersionRecord, DashboardError> {
        tx.version(&dashboard.id, dashboard.latest_version)
            .await?
            .ok_or_else(|| {
                DashboardError::Store(StoreError(format!(
                    "dashboard {} has no latest version",
                    dashboard.id
                )))
            })
    }

    // ── views ──

    /// The names an answer shows, read after its transaction ended. A lookup that fails is logged
    /// and leaves those names out.
    async fn views(&self, names: &dyn Names, actors: &[&Value], owners: &[Option<&str>]) -> Views {
        let parsed: Vec<ObservationActor> = actors.iter().map(|a| actor_of(a)).collect();
        let mut user_ids: BTreeSet<String> =
            parsed.iter().filter_map(|a| a.user_id.clone()).collect();
        user_ids.extend(owners.iter().flatten().map(|o| (*o).to_owned()));
        let key_ids: BTreeSet<String> = parsed
            .iter()
            .filter(|a| self.0.config.wording.key_kinds.contains(&a.kind))
            .filter_map(|a| a.credential_id.clone())
            .collect();
        let mut views = Views::default();
        if !user_ids.is_empty() {
            match names.people(&user_ids).await {
                Ok(people) => views.people = people,
                Err(error) => tracing::warn!(%error, "a dashboard answer shows people unnamed"),
            }
        }
        if !key_ids.is_empty() {
            match names.keys(&key_ids).await {
                Ok(keys) => views.keys = keys,
                Err(error) => {
                    tracing::warn!(%error, "a dashboard answer shows API keys unnamed");
                    views.keys_unread = true;
                }
            }
        }
        views
    }

    fn view(&self, actor: ObservationActor, views: &Views) -> ActorView {
        let wording = &self.0.config.wording;
        let person = actor
            .user_id
            .as_ref()
            .and_then(|id| views.people.get(id))
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| wording.unnamed_person.clone());
        let agent = |name: String, via: Option<String>, actor: ObservationActor| ActorView {
            kind: "agent",
            name,
            via,
            actor,
        };
        match actor.kind.as_str() {
            "person" => ActorView {
                kind: "person",
                name: person,
                via: None,
                actor,
            },
            "mcp_client" => {
                let name = actor
                    .client_name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "MCP client".into());
                agent(name, Some(format!("{person}'s MCP connection")), actor)
            }
            kind if wording.key_kinds.iter().any(|k| k == kind) => {
                let name = actor
                    .credential_id
                    .as_ref()
                    .and_then(|id| views.keys.get(id))
                    .cloned()
                    .unwrap_or_else(|| {
                        if views.keys_unread {
                            "An API key".into()
                        } else {
                            "A deleted API key".into()
                        }
                    });
                agent(name.clone(), Some(format!("API key {name}")), actor)
            }
            "struct_agent" => {
                let name = format!(
                    "Struct {}",
                    actor
                        .agent_type
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .unwrap_or("agent")
                );
                agent(name, None, actor)
            }
            "struct_staff" => agent(
                "Struct staff".into(),
                Some("a Struct staff token".into()),
                actor,
            ),
            _ => agent("A credential".into(), None, actor),
        }
    }

    fn summary(&self, dashboard: &DashboardRecord, updated_by: &Value, views: &Views) -> Summary {
        Summary {
            id: dashboard.id.clone(),
            slug: dashboard.slug.clone(),
            title: dashboard.title.clone(),
            folder: dashboard.folder.clone(),
            visibility: dashboard.visibility.clone(),
            owner: dashboard.owner_user_id.as_ref().map(|owner| {
                self.view(
                    ObservationActor {
                        kind: "person".into(),
                        channel: "unknown".into(),
                        user_id: Some(owner.clone()),
                        ..ObservationActor::default()
                    },
                    views,
                )
            }),
            latest_version: dashboard.latest_version,
            panel_count: dashboard.panel_count,
            created_at: dashboard.created_at,
            updated_at: dashboard.updated_at,
            updated_by: self.view(actor_of(updated_by), views),
            deleted_at: dashboard.deleted_at,
            link: self.link(&dashboard.id),
        }
    }

    fn version_summary(&self, version: &VersionRecord, views: &Views) -> VersionSummary {
        VersionSummary {
            version: version.version,
            saved_at: version.created_at,
            author: self.view(actor_of(&version.author), views),
            based_on_version: version.based_on_version,
            restored_from_version: version.restored_from_version,
        }
    }

    async fn summaries(&self, names: &dyn Names, rows: &[ListedDashboard]) -> Vec<Summary> {
        let actors: Vec<&Value> = rows.iter().map(|r| &r.updated_by).collect();
        let owners: Vec<Option<&str>> = rows
            .iter()
            .map(|r| r.dashboard.owner_user_id.as_deref())
            .collect();
        let views = self.views(names, &actors, &owners).await;
        rows.iter()
            .map(|r| self.summary(&r.dashboard, &r.updated_by, &views))
            .collect()
    }

    async fn detail(
        &self,
        names: &dyn Names,
        dashboard: &DashboardRecord,
        version: &VersionRecord,
        latest: &VersionRecord,
    ) -> Detail {
        let views = self
            .views(
                names,
                &[&version.author, &latest.author],
                &[dashboard.owner_user_id.as_deref()],
            )
            .await;
        Detail {
            dashboard: self.summary(dashboard, &latest.author, &views),
            version: self.version_summary(version, &views),
            document_text: version.document_text.clone(),
        }
    }

    // ── reads ──

    pub async fn list(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        request: ListRequest,
        now: DateTime<Utc>,
    ) -> Result<List, DashboardError> {
        let after = request.cursor.as_deref().map(decode_cursor).transpose()?;
        let query = ListQuery {
            reader_user_id: caller.user_id().map(str::to_owned),
            reader_is_admin: caller.is_admin && caller.user_id().is_some(),
            search: request.search,
            folder: request.folder,
            no_folder: request.no_folder,
            visibility: request.visibility,
            deleted: request.deleted,
            deleted_since: request.deleted.then(|| now - self.0.config.restore_window),
            after,
            limit: request.limit + 1,
        };
        let mut tx = self.0.store.begin().await?;
        let mut rows = tx.list(&query).await?;
        tx.commit().await?;
        let more = rows.len() as i64 > request.limit;
        rows.truncate(usize::try_from(request.limit).unwrap_or(0));
        let next_cursor = match rows.last() {
            Some(last) if more => {
                Some(encode_cursor(last.dashboard.updated_at, &last.dashboard.id))
            }
            _ => None,
        };
        Ok(List {
            dashboards: self.summaries(names, &rows).await,
            next_cursor,
        })
    }

    pub async fn get(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        version: Option<i32>,
    ) -> Result<Detail, DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let dashboard = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        let row = tx
            .version(&dashboard.id, version.unwrap_or(dashboard.latest_version))
            .await?
            .ok_or(DashboardError::NotFound)?;
        let latest = if row.version == dashboard.latest_version {
            row.clone()
        } else {
            Self::latest(&mut tx, &dashboard).await?
        };
        tx.commit().await?;
        Ok(self.detail(names, &dashboard, &row, &latest).await)
    }

    pub async fn versions(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        before: Option<i32>,
        limit: i64,
    ) -> Result<VersionList, DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let dashboard = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        let mut rows = tx.versions(&dashboard.id, before, limit + 1).await?;
        tx.commit().await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(usize::try_from(limit).unwrap_or(0));
        let authors: Vec<&Value> = rows.iter().map(|r| &r.author).collect();
        let views = self.views(names, &authors, &[]).await;
        Ok(VersionList {
            versions: rows
                .iter()
                .map(|r| self.version_summary(r, &views))
                .collect(),
            next_before: if more {
                rows.last().map(|r| r.version)
            } else {
                None
            },
        })
    }

    pub async fn diff(
        &self,
        caller: &DashboardCaller,
        id_or_slug: &str,
        from_version: i32,
        to_version: Option<i32>,
    ) -> Result<Diff, DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let dashboard = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        let target = to_version.unwrap_or(dashboard.latest_version);
        let before = tx.version(&dashboard.id, from_version).await?;
        let after = tx.version(&dashboard.id, target).await?;
        tx.commit().await?;
        let (Some(before), Some(after)) = (before, after) else {
            return Err(DashboardError::NotFound);
        };
        Ok(diff_documents(
            &stored_json(&before)?,
            &stored_json(&after)?,
            Some(from_version),
            Some(target),
        ))
    }

    // ── saves ──

    /// The save check (`DashboardProbe.check`): what the storage needs, the names the dashboard
    /// reads, the SLOs its panels name, then each panel's run, then the header warnings, all
    /// within [`probe::CHECK_DEADLINE`] of its start.
    async fn check(
        &self,
        surface: &Json,
        now: DateTime<Utc>,
    ) -> Result<(Checked, SaveChecks), DashboardError> {
        let deadline = Instant::now() + probe::CHECK_DEADLINE;
        let reader = self.0.probe.as_ref();
        let validated = check::check_with_warnings(surface, reader.scope())
            .map_err(|(errors, warnings)| DashboardError::Invalid { errors, warnings })?;
        let name_warnings = preflight::check(reader, surface, &validated).await?;
        let checked = validated.checked;
        let slo_warnings = self
            .check_slos(&checked, &reader.scope().words.place, deadline)
            .await?;
        let ran = probe::run(reader, surface, &checked, now, deadline).await;
        let mut warnings = checked.warnings.clone();
        if !ran.grouped {
            warnings.extend(name_warnings);
        }
        let mut ran_warnings = ran.warnings;
        let after_raw = ran_warnings.split_off(ran.raw.min(ran_warnings.len()));
        warnings.extend(ran_warnings);
        if !ran.refusals.is_empty() {
            return Err(DashboardError::Invalid {
                errors: ran.refusals,
                warnings,
            });
        }
        warnings.extend(slo_warnings);
        warnings.extend(after_raw);
        warnings.extend(check::stored_elsewhere(surface));
        Ok((
            checked,
            SaveChecks {
                panels: ran.panels,
                warnings,
            },
        ))
    }

    /// Refuse an SLO panel naming an SLO the store hasn't. A lookup that fails, or isn't done by
    /// `deadline`, warns and saves.
    async fn check_slos(
        &self,
        checked: &Checked,
        place: &str,
        deadline: Instant,
    ) -> Result<Vec<Issue>, DashboardError> {
        let named: Vec<(&str, &str)> = checked
            .panels
            .iter()
            .filter(|(_, panel)| panel.get("type").and_then(Json::as_str) == Some("slo"))
            .filter_map(|(id, panel)| Some((id.as_str(), panel.get("slo")?.as_str()?)))
            .filter(|(_, slo)| !slo.is_empty())
            .collect();
        if named.is_empty() {
            return Ok(Vec::new());
        }
        let known = match timeout_at(deadline, self.0.store.slo_ids()).await {
            Ok(Ok(None)) => return Ok(Vec::new()),
            Ok(Ok(Some(known))) => known,
            failed => {
                if let Ok(Err(error)) = failed {
                    tracing::warn!(%error, "a dashboard save could not look its SLOs up");
                } else {
                    tracing::warn!("a dashboard save's SLO lookup ran out of time");
                }
                return Ok(named
                    .iter()
                    .map(|(id, _)| {
                        Issue::new(
                            format!("/panels/{id}/slo"),
                            format!("Panel '{id}': Struct couldn't check that its SLO exists."),
                        )
                    })
                    .collect());
            }
        };
        let missing: Vec<Issue> = named
            .iter()
            .filter(|(_, slo)| !known.contains(*slo))
            .map(|(id, slo)| {
                Issue::new(
                    format!("/panels/{id}/slo"),
                    format!(
                        "Panel '{id}' names SLO '{slo}', which this {place} doesn't have. Use the \
                         id of one of its SLOs, or name a service to show every SLO of that service."
                    ),
                )
            })
            .collect();
        if missing.is_empty() {
            Ok(Vec::new())
        } else {
            Err(DashboardError::Invalid {
                errors: missing,
                warnings: checked.warnings.clone(),
            })
        }
    }

    fn result(
        &self,
        checks: &SaveChecks,
        dry_run: bool,
        changed: bool,
        detail: Option<Detail>,
        changes: Option<Diff>,
    ) -> SaveResult {
        let link = detail.as_ref().map(|d| d.dashboard.link.clone());
        SaveResult {
            dry_run,
            changed,
            dashboard: detail,
            panels: checks.panels.clone(),
            warnings: checks.warnings.clone(),
            changes,
            link,
        }
    }

    /// Create a dashboard as version 1. 201 when saved; a dry run or a replay is `changed: false`
    /// or `dryRun: true`, answered 200.
    pub async fn create(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        request: SaveRequest,
        now: DateTime<Utc>,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        let surface = text::parse(&request.document)?;
        let visibility = request.visibility.clone().unwrap_or_else(|| {
            if caller.user_id().is_some() {
                PRIVATE.into()
            } else {
                TEAM.into()
            }
        });
        if visibility == PRIVATE && caller.user_id().is_none() {
            return Err(DashboardError::Forbidden(
                "Only a person can own a private dashboard. Create it with visibility team.".into(),
            ));
        }
        let (checked, checks) = self.check(&surface, now).await?;
        let digest = content_hash(&surface);
        let key = request
            .idempotency_key
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let creation_hash = sha256_hex(&format!("{digest}:{visibility}"));
        let identity = caller.identity();

        let mut tx = self.0.store.begin().await?;
        if let Some(replay) = tx.created_by(&identity, &key).await? {
            return self
                .replay_create(
                    names,
                    tx,
                    caller,
                    replay,
                    &creation_hash,
                    &checks,
                    request.dry_run,
                )
                .await;
        }
        if let Some(slug) = &checked.id {
            if let Some(taken) = tx.dashboard_by_slug(slug).await? {
                if taken.creation_identity == identity && taken.creation_key == key {
                    return self
                        .replay_create(
                            names,
                            tx,
                            caller,
                            taken,
                            &creation_hash,
                            &checks,
                            request.dry_run,
                        )
                        .await;
                }
                return Err(DashboardError::Conflict(if taken.deleted_at.is_some() {
                    format!("A deleted dashboard has the id '{slug}'. Restore it, or choose another id.")
                } else {
                    format!("Another dashboard already has the id '{slug}'. Update it, or choose another id.")
                }));
            }
        }
        if request.dry_run {
            return Ok((self.result(&checks, true, true, None, None), None));
        }
        let mut inserted = None;
        for _ in 0..SLUG_ATTEMPTS {
            let slug = match &checked.id {
                Some(slug) => slug.clone(),
                None => {
                    let base = slug_base(&checked.title);
                    let taken = tx.slugs_like(&base).await?;
                    if taken.contains(&base) {
                        (2..)
                            .map(|n| format!("{base}-{n}"))
                            .find(|s| !taken.contains(s))
                            .unwrap_or(base)
                    } else {
                        base
                    }
                }
            };
            let at = micros(now);
            let row = DashboardRecord {
                id: uuid::Uuid::new_v4().to_string(),
                slug: slug.clone(),
                title: checked.title.clone(),
                folder: checked.folder.clone(),
                panel_count: checked.panels.len() as i32,
                visibility: visibility.clone(),
                owner_user_id: caller.user_id().map(str::to_owned),
                owner_agent_id: None,
                creator: caller.actor.stored(),
                creation_identity: identity.clone(),
                creation_key: key.clone(),
                creation_hash: creation_hash.clone(),
                latest_version: 1,
                deleted_at: None,
                deleted_by: None,
                created_at: at,
                updated_at: at,
            };
            match tx.insert_dashboard(&row).await? {
                Inserted::New => {
                    inserted = Some(row);
                    break;
                }
                Inserted::CreationKeyTaken(winner) => {
                    return self
                        .replay_create(names, tx, caller, *winner, &creation_hash, &checks, false)
                        .await;
                }
                Inserted::SlugTaken if checked.id.is_some() => {
                    return Err(DashboardError::Conflict(format!(
                        "Another dashboard already has the id '{slug}'. Choose another id."
                    )));
                }
                Inserted::SlugTaken => {}
            }
        }
        let Some(row) = inserted else {
            return Err(DashboardError::Conflict(
                "Struct couldn't pick a free id for this dashboard. Set an id and try again."
                    .into(),
            ));
        };
        let version = VersionRecord {
            dashboard_id: row.id.clone(),
            version: 1,
            document_text: request.document.clone(),
            content_hash: digest,
            author: caller.actor.stored(),
            based_on_version: None,
            restored_from_version: None,
            write_identity: identity,
            write_key: key,
            created_at: row.created_at,
        };
        tx.insert_version(&version).await?;
        tx.commit().await?;
        let detail = self.detail(names, &row, &version, &version).await;
        Ok((
            self.result(&checks, false, true, Some(detail), None),
            Some(row),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn replay_create(
        &self,
        names: &dyn Names,
        mut tx: Box<dyn DashboardTx>,
        caller: &DashboardCaller,
        row: DashboardRecord,
        creation_hash: &str,
        checks: &SaveChecks,
        dry_run: bool,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        if row.creation_hash != creation_hash {
            return Err(DashboardError::Conflict(
                "This idempotency key already created a different dashboard. Use a new key.".into(),
            ));
        }
        let dashboard = Self::readable(Some(row), caller, false)?;
        let first = tx.version(&dashboard.id, 1).await?.ok_or_else(|| {
            DashboardError::Store(StoreError(format!(
                "dashboard {} has no version 1",
                dashboard.id
            )))
        })?;
        let latest = if dashboard.latest_version == 1 {
            first.clone()
        } else {
            Self::latest(&mut tx, &dashboard).await?
        };
        tx.commit().await?;
        let detail = self.detail(names, &dashboard, &first, &latest).await;
        Ok((
            self.result(checks, dry_run, false, Some(detail), None),
            None,
        ))
    }

    /// Replace the whole document as a new version over `expected_version`.
    pub async fn update(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        request: SaveRequest,
        now: DateTime<Utc>,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        self.save(
            names,
            caller,
            id_or_slug,
            &request.document,
            request.expected_version,
            request.idempotency_key,
            request.dry_run,
            None,
            now,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_panel(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        panel_id: &str,
        panel: Json,
        expected_version: i32,
        idempotency_key: Option<String>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let dashboard = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        let base = tx.version(&dashboard.id, expected_version).await?;
        tx.commit().await?;
        let Some(base) = base else {
            return Err(stale(expected_version, dashboard.latest_version));
        };
        let mut surface = stored_json(&base)?;
        let replaced = match &mut surface {
            Json::Object(items) => match items.iter_mut().find(|(key, _)| key == "panels") {
                Some((_, Json::Object(panels))) => {
                    match panels.iter_mut().find(|(key, _)| key == panel_id) {
                        Some(entry) => {
                            entry.1 = panel;
                            true
                        }
                        None => false,
                    }
                }
                _ => false,
            },
            _ => false,
        };
        if !replaced {
            if dashboard.latest_version != expected_version {
                return Err(stale(expected_version, dashboard.latest_version));
            }
            return Err(DashboardError::Invalid {
                errors: vec![Issue::new(
                    format!("/panels/{panel_id}"),
                    format!(
                        "Version {} has no panel '{panel_id}'. Add panels with a full update.",
                        base.version
                    ),
                )],
                warnings: Vec::new(),
            });
        }
        let text = text::dumps_indented(&surface);
        self.save(
            names,
            caller,
            &dashboard.id,
            &text,
            expected_version,
            idempotency_key,
            dry_run,
            None,
            now,
        )
        .await
    }

    /// Save an older version's exact text as a new version.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_version(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        version: i32,
        expected_version: i32,
        idempotency_key: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let dashboard = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        let old = tx
            .version(&dashboard.id, version)
            .await?
            .ok_or(DashboardError::NotFound)?;
        tx.commit().await?;
        self.save(
            names,
            caller,
            &dashboard.id,
            &old.document_text,
            expected_version,
            idempotency_key,
            false,
            Some(version),
            now,
        )
        .await
    }

    /// Check the text, then save it as a new version over `expected_version`. The check runs
    /// before the row is locked; the lock then orders writers, and the version check refuses a
    /// save over a version that moved meanwhile. A repeated idempotency key is answered first.
    #[allow(clippy::too_many_arguments)]
    async fn save(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        id_or_slug: &str,
        text: &str,
        expected_version: i32,
        key: Option<String>,
        dry_run: bool,
        restored_from: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<(SaveResult, Option<DashboardRecord>), DashboardError> {
        let surface = text::parse(text)?;
        let mut tx = self.0.store.begin().await?;
        let current = Self::get_readable(&mut tx, caller, id_or_slug).await?;
        tx.commit().await?;
        if let Some(doc_id) = surface.get("id") {
            if !matches!(doc_id, Json::Null) && doc_id.as_str() != Some(current.slug.as_str()) {
                let slug = &current.slug;
                return Err(DashboardError::Invalid {
                    errors: vec![Issue::new(
                        "/id",
                        format!(
                            "The document's id is '{}', but this dashboard's id is '{slug}'. A dashboard's id can't change: set id to '{slug}' or remove it.",
                            doc_id.py_str()
                        ),
                    )],
                    warnings: Vec::new(),
                });
            }
        }
        let (checked, checks) = self.check(&surface, now).await?;
        let digest = content_hash(&surface);
        let identity = caller.identity();
        let write_key = key
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let mut tx = self.0.store.begin().await?;
        let mut dashboard =
            Self::readable(tx.dashboard(&current.id, !dry_run).await?, caller, false)?;
        if key.is_some() {
            if let Some(replay) = tx.written(&dashboard.id, &identity, &write_key).await? {
                if replay.content_hash != digest {
                    return Err(DashboardError::Conflict(
                        "This idempotency key already saved a different document. Use a new key."
                            .into(),
                    ));
                }
                let latest = Self::latest(&mut tx, &dashboard).await?;
                tx.commit().await?;
                let detail = self.detail(names, &dashboard, &replay, &latest).await;
                return Ok((
                    self.result(&checks, dry_run, false, Some(detail), None),
                    None,
                ));
            }
        }
        if dashboard.latest_version != expected_version {
            return Err(stale(expected_version, dashboard.latest_version));
        }
        let latest = Self::latest(&mut tx, &dashboard).await?;
        let mut changes =
            diff_documents(&stored_json(&latest)?, &surface, Some(latest.version), None);
        if latest.content_hash == digest || dry_run {
            tx.commit().await?;
            let changed = latest.content_hash != digest;
            let detail = self.detail(names, &dashboard, &latest, &latest).await;
            return Ok((
                self.result(&checks, dry_run, changed, Some(detail), Some(changes)),
                None,
            ));
        }
        let at = after(now, dashboard.updated_at);
        let version = VersionRecord {
            dashboard_id: dashboard.id.clone(),
            version: dashboard.latest_version + 1,
            document_text: text.to_owned(),
            content_hash: digest,
            author: caller.actor.stored(),
            based_on_version: Some(dashboard.latest_version),
            restored_from_version: restored_from,
            write_identity: identity,
            write_key,
            created_at: at,
        };
        tx.insert_version(&version).await?;
        dashboard.latest_version = version.version;
        dashboard.title = checked.title.clone();
        dashboard.folder = checked.folder.clone();
        dashboard.panel_count = checked.panels.len() as i32;
        dashboard.updated_at = at;
        tx.update_dashboard(&dashboard).await?;
        tx.commit().await?;
        changes.to_version = Some(version.version);
        let detail = self.detail(names, &dashboard, &version, &version).await;
        Ok((
            self.result(&checks, false, true, Some(detail), Some(changes)),
            Some(dashboard),
        ))
    }

    // ── visibility and deletion ──

    /// Owner only, compared on `updatedAt`: a delayed share can't publish a dashboard made private
    /// since. Answers whether the visibility changed.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_visibility(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        dashboard_id: &str,
        visibility: &str,
        expected_version: i32,
        expected_updated_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(Detail, Option<DashboardRecord>), DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let mut dashboard = Self::readable(tx.dashboard(dashboard_id, true).await?, caller, false)?;
        if !caller.is_person() || dashboard.owner_user_id.as_deref() != caller.user_id() {
            return Err(DashboardError::Forbidden(
                "Only the dashboard's owner can change its visibility.".into(),
            ));
        }
        if dashboard.latest_version != expected_version
            || dashboard.updated_at != micros(expected_updated_at)
        {
            return Err(DashboardError::Conflict(
                "This dashboard changed. Reload it before changing its visibility.".into(),
            ));
        }
        let changed = dashboard.visibility != visibility;
        if changed {
            dashboard.visibility = visibility.to_owned();
            dashboard.updated_at = after(now, dashboard.updated_at);
            tx.update_dashboard(&dashboard).await?;
        }
        let latest = Self::latest(&mut tx, &dashboard).await?;
        tx.commit().await?;
        let detail = self.detail(names, &dashboard, &latest, &latest).await;
        Ok((detail, changed.then_some(dashboard)))
    }

    pub async fn delete(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        dashboard_id: &str,
        expected_version: i32,
        now: DateTime<Utc>,
    ) -> Result<(Summary, DashboardRecord), DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let mut dashboard = Self::readable(tx.dashboard(dashboard_id, true).await?, caller, false)?;
        self.require_delete(&dashboard, caller)?;
        if dashboard.latest_version != expected_version {
            return Err(stale(expected_version, dashboard.latest_version));
        }
        let at = after(now, dashboard.updated_at);
        dashboard.deleted_at = Some(at);
        dashboard.deleted_by = Some(caller.actor.stored());
        dashboard.updated_at = at;
        tx.update_dashboard(&dashboard).await?;
        let latest = Self::latest(&mut tx, &dashboard).await?;
        tx.commit().await?;
        let summary = self.summary_of(names, &dashboard, &latest).await;
        Ok((summary, dashboard))
    }

    /// Undelete a dashboard deleted within the restore window, with every version.
    pub async fn restore(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        dashboard_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(Summary, DashboardRecord), DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let mut dashboard = Self::readable(tx.dashboard(dashboard_id, true).await?, caller, true)?;
        if dashboard
            .deleted_at
            .is_some_and(|at| at < now - self.0.config.restore_window)
        {
            return Err(DashboardError::NotFound);
        }
        self.require_delete(&dashboard, caller)?;
        dashboard.deleted_at = None;
        dashboard.deleted_by = None;
        dashboard.updated_at = after(now, dashboard.updated_at);
        tx.update_dashboard(&dashboard).await?;
        let latest = Self::latest(&mut tx, &dashboard).await?;
        tx.commit().await?;
        let summary = self.summary_of(names, &dashboard, &latest).await;
        Ok((summary, dashboard))
    }

    async fn summary_of(
        &self,
        names: &dyn Names,
        dashboard: &DashboardRecord,
        latest: &VersionRecord,
    ) -> Summary {
        let views = self
            .views(
                names,
                &[&latest.author],
                &[dashboard.owner_user_id.as_deref()],
            )
            .await;
        self.summary(dashboard, &latest.author, &views)
    }

    // ── home and folders ──

    /// The home's dashboard, read in the transaction: the chosen one while it is a live team
    /// dashboard, else the earliest created; and which of the two it is.
    async fn home_row(
        tx: &mut Box<dyn DashboardTx>,
        chosen: Option<&str>,
    ) -> Result<(Option<ListedDashboard>, &'static str), DashboardError> {
        let mut row = match chosen {
            Some(id) => tx.team_dashboard(Some(id)).await?,
            None => None,
        };
        let source = if row.is_some() { "chosen" } else { "automatic" };
        if row.is_none() {
            row = tx.team_dashboard(None).await?;
        }
        Ok((row, source))
    }

    /// The home's answer, written after the transaction that read it ended.
    async fn home_view(
        &self,
        names: &dyn Names,
        row: Option<ListedDashboard>,
        source: &'static str,
    ) -> Home {
        let dashboard = match row {
            Some(row) => self.summaries(names, &[row]).await.into_iter().next(),
            None => None,
        };
        Home { dashboard, source }
    }

    /// The dashboard the app opens on, and whether it was chosen.
    pub async fn home(&self, names: &dyn Names) -> Result<Home, DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let chosen = tx.home().await?;
        let (row, source) = Self::home_row(&mut tx, chosen.as_deref()).await?;
        tx.commit().await?;
        Ok(self.home_view(names, row, source).await)
    }

    /// Choose a team dashboard (by id or slug) as the home, or clear the choice. Answers the home,
    /// and the ids chosen before and after when the choice changed.
    pub async fn set_home(
        &self,
        names: &dyn Names,
        caller: &DashboardCaller,
        reference: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(Home, Option<(Option<String>, Option<String>)>), DashboardError> {
        if !caller.is_admin || !caller.is_person() {
            return Err(DashboardError::Forbidden(
                "Only an administrator can choose the home dashboard.".into(),
            ));
        }
        let mut tx = self.0.store.begin().await?;
        let chosen = match reference {
            None => None,
            Some(reference) => {
                let mut dashboard = tx.dashboard(reference, false).await?;
                if dashboard.is_none() {
                    dashboard = tx.dashboard_by_slug(reference).await?;
                }
                let dashboard = dashboard
                    .filter(|d| d.deleted_at.is_none())
                    .ok_or(DashboardError::NotFound)?;
                if dashboard.visibility != TEAM {
                    if caller.user_id().is_none()
                        || dashboard.owner_user_id.as_deref() != caller.user_id()
                    {
                        return Err(DashboardError::NotFound);
                    }
                    return Err(DashboardError::Private(
                        self.0.config.wording.home_private.clone(),
                    ));
                }
                Some(dashboard.id)
            }
        };
        let write = tx.set_home(chosen.as_deref(), micros(now)).await?;
        let (row, source) = Self::home_row(&mut tx, chosen.as_deref()).await?;
        tx.commit().await?;
        let home = self.home_view(names, row, source).await;
        Ok((home, write.changed.then_some((write.before, chosen))))
    }

    /// The folders of the dashboards the caller can read, for the list's folder filter.
    pub async fn folders(&self, caller: &DashboardCaller) -> Result<FolderList, DashboardError> {
        let mut tx = self.0.store.begin().await?;
        let counts = tx.folder_counts(caller.user_id()).await?;
        tx.commit().await?;
        let mut named: Vec<(String, i64)> = counts
            .iter()
            .filter_map(|(name, n)| name.clone().map(|name| (name, *n)))
            .collect();
        named.sort_by_cached_key(|(name, _)| (crate::casefold::casefold(name), name.clone()));
        Ok(FolderList {
            folders: named
                .into_iter()
                .map(|(name, dashboard_count)| Folder {
                    name,
                    dashboard_count,
                })
                .collect(),
            no_folder_count: counts
                .iter()
                .find(|(name, _)| name.is_none())
                .map_or(0, |(_, n)| *n),
        })
    }
}

/// What a save's check found: each panel's result, and every warning.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SaveChecks {
    pub panels: Vec<super::model::PanelResult>,
    pub warnings: Vec<Issue>,
}

/// A stored version's document. Every stored text passed the gate, so it parses.
fn stored_json(version: &VersionRecord) -> Result<Json, DashboardError> {
    Json::parse(&version.document_text).map_err(|error| {
        DashboardError::Store(StoreError(format!(
            "version {} of dashboard {} does not parse: {error}",
            version.version, version.dashboard_id
        )))
    })
}
