//! The installation's Observation catalog: every Observation of every scope, one row each, as the
//! installation-wide list reads it a page at a time (`ObservationRepository.list_catalog`).
//!
//! Two listings: every live Observation that is not a preview's (the baseline's, and those an
//! overlay still running added), or the Observations previews added, while their counts can still
//! arrive. Both are ordered by service, environment, Observation ID and scope ID, byte by byte, and
//! read after a key in that order. The PostgreSQL store runs the same reads in SQL.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::model::{
    DraftRow, MembershipRow, ObservationRow, OverlayRow, PublicationRow, ReservationRow, ScopeRow,
};

/// How long after a preview ends its counts may still arrive: the previews' own grace, which the
/// list's match totals and a preview's status both count up to.
pub use super::preview::LATE_DATA_GRACE;

/// Where a row sits in the catalog's order: service, environment, Observation ID, scope ID.
pub type CatalogKey = (String, String, String, String);

/// Which Observations a listing keeps by how long they live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    All,
    /// The baseline's.
    Permanent,
    /// Those only a running overlay holds.
    Expiring,
}

impl Lifetime {
    pub fn as_str(self) -> &'static str {
        match self {
            Lifetime::All => "all",
            Lifetime::Permanent => "permanent",
            Lifetime::Expiring => "expiring",
        }
    }
}

/// One page of the catalog to read.
#[derive(Debug, Clone)]
pub struct CatalogQuery {
    /// Rows whose Observation ID, description or service contain this, in any case.
    pub q: Option<String>,
    /// Rows of these services; none: every service.
    pub services: Vec<String>,
    /// Rows of these environments; none: every environment.
    pub environments: Vec<String>,
    pub lifetime: Lifetime,
    /// The moment overlays are live at.
    pub as_of: DateTime<Utc>,
    /// List the previews' Observations, of previews that ended after this; `None` lists the rest.
    pub preview_since: Option<DateTime<Utc>>,
    /// Rows after this key.
    pub after: Option<CatalogKey>,
    pub limit: i64,
}

/// One row of the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    pub scope_id: String,
    pub service_name: String,
    pub environment: String,
    pub observation_id: String,
    pub description: String,
    pub enabled: bool,
    /// The scope's newest publication is built (or it has none).
    pub artifact_ready: bool,
    /// The overlay that holds an Observation outside the baseline, and its deadline; a preview's
    /// overlay and the time it ended or ends.
    pub overlay_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub preview_id: Option<String>,
    /// `active`, `ended` or `expired`, for a preview's row.
    pub preview_state: Option<String>,
    /// When a preview's publication committed.
    pub published_at: Option<DateTime<Utc>>,
}

impl CatalogRow {
    pub fn key(&self) -> CatalogKey {
        (
            self.service_name.clone(),
            self.environment.clone(),
            self.observation_id.clone(),
            self.scope_id.clone(),
        )
    }
}

/// Whether a scope's newest publication is built: it has none, or its ready revision reached it.
pub fn artifact_ready(scope: &ScopeRow) -> bool {
    scope.head_revision == 0
        || scope
            .ready_revision
            .is_some_and(|ready| ready >= scope.head_revision)
}

/// The tables the catalog reads, for a store that keeps them in memory.
pub struct CatalogTables<'a> {
    pub scopes: &'a [ScopeRow],
    pub observations: &'a [ObservationRow],
    pub memberships: &'a [MembershipRow],
    pub overlays: &'a [OverlayRow],
    pub reservations: &'a [ReservationRow],
    pub drafts: &'a [DraftRow],
    pub publications: &'a [PublicationRow],
}

/// Whether `text` contains `q`, in any case (`icontains`).
fn contains(text: &str, q: &str) -> bool {
    text.to_lowercase().contains(&q.to_lowercase())
}

/// Whether a row passes the query's service, environment and text filters.
fn kept(query: &CatalogQuery, scope: &ScopeRow, observation_id: &str, description: &str) -> bool {
    (query.services.is_empty() || query.services.contains(&scope.service))
        && (query.environments.is_empty() || query.environments.contains(&scope.environment))
        && match query.q.as_deref().filter(|q| !q.is_empty()) {
            None => true,
            Some(q) => {
                contains(observation_id, q)
                    || contains(description, q)
                    || contains(&scope.service, q)
            }
        }
}

/// The page `query` names, read from tables kept in memory.
pub fn catalog_in_memory(tables: &CatalogTables, query: &CatalogQuery) -> Vec<CatalogRow> {
    let mut rows = match query.preview_since {
        None => live_rows(tables, query),
        Some(since) => preview_rows(tables, query, since),
    };
    rows.sort_by_key(CatalogRow::key);
    rows.into_iter()
        .filter(|row| query.after.as_ref().is_none_or(|after| row.key() > *after))
        .take(usize::try_from(query.limit).unwrap_or(0))
        .collect()
}

/// Every live Observation that is not a preview's.
fn live_rows(tables: &CatalogTables, query: &CatalogQuery) -> Vec<CatalogRow> {
    let mut rows = Vec::new();
    for scope in tables.scopes {
        for observation in tables
            .observations
            .iter()
            .filter(|o| o.scope_id == scope.id)
        {
            let baseline = observation.baseline_revision > 0
                || tables.memberships.iter().any(|m| {
                    m.scope_id == observation.scope_id
                        && m.logical_id == observation.logical_id
                        && m.overlay_id.is_none()
                });
            let overlay = tables
                .reservations
                .iter()
                .find(|r| r.scope_id == scope.id && r.logical_id == observation.logical_id)
                .and_then(|reservation| {
                    tables.overlays.iter().find(|v| {
                        v.scope_id == scope.id
                            && v.overlay_id == reservation.overlay_id
                            && v.ended_at.is_none()
                            && v.expires_at > query.as_of
                    })
                });
            if !(baseline || overlay.is_some())
                || overlay.is_some_and(|v| v.preview_id.is_some())
                || (query.lifetime == Lifetime::Permanent && !baseline)
                || (query.lifetime == Lifetime::Expiring && baseline)
                || !kept(
                    query,
                    scope,
                    &observation.logical_id,
                    &observation.description,
                )
            {
                continue;
            }
            let held = overlay.filter(|_| !baseline);
            rows.push(CatalogRow {
                scope_id: scope.id.clone(),
                service_name: scope.service.clone(),
                environment: scope.environment.clone(),
                observation_id: observation.logical_id.clone(),
                description: observation.description.clone(),
                enabled: observation.enabled,
                artifact_ready: artifact_ready(scope),
                overlay_id: held.map(|v| v.overlay_id.clone()),
                expires_at: held.map(|v| v.expires_at),
                preview_id: None,
                preview_state: None,
                published_at: None,
            });
        }
    }
    rows
}

/// A JSON value as PostgreSQL's `->>` reads it: text as it is, anything else as JSON text, and
/// none for a missing key or `null`.
fn json_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// The Observations previews added, of previews that ended after `since`.
fn preview_rows(
    tables: &CatalogTables,
    query: &CatalogQuery,
    since: DateTime<Utc>,
) -> Vec<CatalogRow> {
    if query.lifetime == Lifetime::Permanent {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for overlay in tables.overlays.iter().filter(|v| v.preview_id.is_some()) {
        let Some(scope) = tables.scopes.iter().find(|s| s.id == overlay.scope_id) else {
            continue;
        };
        let end = overlay
            .ended_at
            .unwrap_or(overlay.expires_at)
            .min(overlay.expires_at);
        if end <= since {
            continue;
        }
        let active = overlay.ended_at.is_none() && overlay.expires_at > query.as_of;
        let state = if overlay
            .ended_at
            .is_some_and(|ended| ended < overlay.expires_at)
        {
            "ended"
        } else if active {
            "active"
        } else {
            "expired"
        };
        let drafts = tables.drafts.iter().filter(|d| {
            d.scope_id == scope.id
                && d.target_kind == "overlay"
                && d.target_overlay_id.as_deref() == Some(overlay.overlay_id.as_str())
                && d.expected_target_revision == 0
        });
        for draft in drafts {
            let publications = tables.publications.iter().filter(|p| {
                p.scope_id == scope.id && p.draft_id == draft.id && p.target_revision == 1
            });
            for publication in publications {
                for operation in draft.operations.as_array().into_iter().flatten() {
                    if json_text(operation.get("kind")).as_deref() != Some("addObservation") {
                        continue;
                    }
                    let (Some(observation_id), Some(description)) = (
                        json_text(operation.get("observationId")),
                        json_text(operation.get("description")),
                    ) else {
                        continue;
                    };
                    if !kept(query, scope, &observation_id, &description) {
                        continue;
                    }
                    let enabled = json_text(operation.get("enabled")).as_deref() == Some("true");
                    rows.push(CatalogRow {
                        scope_id: scope.id.clone(),
                        service_name: scope.service.clone(),
                        environment: scope.environment.clone(),
                        observation_id,
                        description,
                        enabled: active && enabled,
                        artifact_ready: artifact_ready(scope),
                        overlay_id: Some(overlay.overlay_id.clone()),
                        expires_at: Some(end),
                        preview_id: overlay.preview_id.clone(),
                        preview_state: Some(state.to_owned()),
                        published_at: Some(publication.created_at),
                    });
                }
            }
        }
    }
    rows
}
