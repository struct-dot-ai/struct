//! Observations in memory: for tests, and for trying the server without PostgreSQL. Everything is
//! lost when the process stops.
//!
//! One transaction runs at a time: [`MemoryObservations::begin`] waits for the one before to end,
//! and works on the state directly, putting back what it found when it is dropped without
//! committing. Row locks therefore never wait, and the store's time is the clock's.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::catalog::{catalog_in_memory, CatalogQuery, CatalogRow, CatalogTables};
use super::encoding::encoding_key;
use super::model::{
    ArtifactRow, ConfigurationRows, DefinitionRow, DraftRow, MembershipRow, ObservationRow,
    OutboxRow, OverlayRow, PublicationRow, ReservationRow, ScopeRow,
};
use super::store::{
    CaptureOrigin, MembershipEntry, ObservationStore, ObservationTx, ObservationUpdate,
    OverlayAdvance, PreviewOverlay, RuntimeSnapshot, StoreError, StoreResult, StoredArtifact,
};
use crate::time::Clock;

#[derive(Debug, Clone, Default)]
struct HistoryRow {
    scope_id: String,
    entry_kind: String,
    revision: i64,
    sequence: i32,
    record: Value,
}

#[derive(Debug, Clone, Default)]
struct State {
    scopes: Vec<ScopeRow>,
    observations: Vec<ObservationRow>,
    memberships: Vec<MembershipRow>,
    overlays: Vec<OverlayRow>,
    reservations: Vec<ReservationRow>,
    definitions: BTreeMap<String, DefinitionRow>,
    drafts: Vec<DraftRow>,
    publications: Vec<PublicationRow>,
    history: Vec<HistoryRow>,
    outbox: Vec<OutboxRow>,
    artifacts: Vec<ArtifactRow>,
    encodings: BTreeMap<String, String>,
    encoding_version: i64,
    client_runtimes: HashSet<(String, String, String)>,
}

/// The Observation store in memory.
pub struct MemoryObservations {
    state: Arc<Mutex<State>>,
    clock: Arc<dyn Clock>,
    unavailable: AtomicBool,
    withheld: AtomicBool,
}

impl MemoryObservations {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            clock,
            unavailable: AtomicBool::new(false),
            withheld: AtomicBool::new(false),
        }
    }

    /// Make every transaction fail to start until set back, as a store that cannot be reached does.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    /// Withhold Observations (for example while Observability is turned off for the installation).
    pub fn set_withheld(&self, withheld: bool) {
        self.withheld.store(withheld, Ordering::SeqCst);
    }
}

#[async_trait]
impl ObservationStore for MemoryObservations {
    async fn begin(&self) -> StoreResult<Box<dyn ObservationTx>> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(StoreError::Failed("the store is unavailable".into()));
        }
        let guard = self.state.clone().lock_owned().await;
        let original = guard.clone();
        Ok(Box::new(MemoryTx {
            guard,
            original: Some(original),
            clock: self.clock.clone(),
            withheld: self.withheld.load(Ordering::SeqCst),
        }))
    }
}

struct MemoryTx {
    guard: OwnedMutexGuard<State>,
    /// What to put back if the transaction ends without committing.
    original: Option<State>,
    clock: Arc<dyn Clock>,
    withheld: bool,
}

impl Drop for MemoryTx {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            *self.guard = original;
        }
    }
}

impl MemoryTx {
    fn now_value(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    fn live_overlay(&self, scope_id: &str, overlay_id: &str, now: DateTime<Utc>) -> bool {
        self.guard.overlays.iter().any(|row| {
            row.scope_id == scope_id
                && row.overlay_id == overlay_id
                && row.ended_at.is_none()
                && row.expires_at > now
        })
    }

    fn finished_build(&self, scope_id: &str, revision: i64) -> bool {
        let state = &*self.guard;
        state
            .publications
            .iter()
            .filter(|p| p.scope_id == scope_id && p.revision == revision)
            .any(|p| {
                state.outbox.iter().any(|o| {
                    o.publication_id == p.id
                        && o.scope_id == scope_id
                        && o.revision == revision
                        && o.completed_at.is_some()
                })
            })
    }
}

impl MemoryTx {
    /// A scope's `observation` changes, by revision then sequence.
    fn observation_changes(&self, scope_id: &str) -> Vec<&HistoryRow> {
        let mut changes: Vec<&HistoryRow> = self
            .guard
            .history
            .iter()
            .filter(|h| {
                h.scope_id == scope_id
                    && h.entry_kind == "change"
                    && h.record.get("kind").and_then(Value::as_str) == Some("observation")
            })
            .collect();
        changes.sort_by_key(|h| (h.revision, h.sequence));
        changes
    }

    /// What committed a change of `revision`: its publication's publisher, and that publication's
    /// draft.
    fn origin(&self, scope_id: &str, revision: i64, observation_id: &str) -> CaptureOrigin {
        let state = &*self.guard;
        let publication = state
            .publications
            .iter()
            .find(|p| p.scope_id == scope_id && p.revision == revision);
        let draft = publication.and_then(|p| {
            state
                .drafts
                .iter()
                .find(|d| d.scope_id == scope_id && d.id == p.draft_id)
        });
        CaptureOrigin {
            observation_id: observation_id.to_owned(),
            publisher: publication.and_then(|p| p.publisher.clone()),
            published_by: publication.and_then(|p| p.published_by.clone()),
            operations: draft.map(|d| d.operations.clone()),
            target_overlay_id: draft.and_then(|d| d.target_overlay_id.clone()),
            ..CaptureOrigin::default()
        }
    }
}

fn sorted_memberships(mut rows: Vec<MembershipRow>) -> Vec<MembershipRow> {
    rows.sort_by(|a, b| {
        a.logical_id
            .cmp(&b.logical_id)
            .then(a.overlay_id.is_none().cmp(&b.overlay_id.is_none()))
            .then(a.overlay_id.cmp(&b.overlay_id))
            .then(a.position.cmp(&b.position))
    });
    rows
}

#[async_trait]
impl ObservationTx for MemoryTx {
    async fn now(&mut self) -> StoreResult<DateTime<Utc>> {
        Ok(self.now_value())
    }

    async fn set_lock_timeout(&mut self, _milliseconds: u64) -> StoreResult<()> {
        Ok(())
    }

    async fn commit(mut self: Box<Self>) -> StoreResult<()> {
        self.original = None;
        Ok(())
    }

    async fn get_or_create_scope(
        &mut self,
        service: &str,
        environment: &str,
        id: &str,
        incarnation: &str,
    ) -> StoreResult<ScopeRow> {
        if let Some(scope) = self
            .guard
            .scopes
            .iter()
            .find(|s| s.service == service && s.environment == environment)
        {
            return Ok(scope.clone());
        }
        let now = self.now_value();
        let scope = ScopeRow {
            id: id.to_owned(),
            service: service.to_owned(),
            environment: environment.to_owned(),
            incarnation: incarnation.to_owned(),
            head_revision: 0,
            baseline_revision: 0,
            ready_revision: None,
            ready_artifact_id: None,
            created_at: now,
            updated_at: now,
            archived_at: None,
            archive_version: 0,
        };
        self.guard.scopes.push(scope.clone());
        Ok(scope)
    }

    async fn scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>> {
        Ok(self.guard.scopes.iter().find(|s| s.id == scope_id).cloned())
    }

    async fn find_scope(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<ScopeRow>> {
        Ok(self
            .guard
            .scopes
            .iter()
            .find(|s| s.service == service && s.environment == environment)
            .cloned())
    }

    async fn list_scopes(&mut self, include_archived: bool) -> StoreResult<Vec<ScopeRow>> {
        let mut scopes = self
            .guard
            .scopes
            .iter()
            .filter(|scope| include_archived || scope.archived_at.is_none())
            .cloned()
            .collect::<Vec<_>>();
        scopes.sort_by(|a, b| (&a.service, &a.environment).cmp(&(&b.service, &b.environment)));
        Ok(scopes)
    }

    async fn lock_scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>> {
        self.scope(scope_id).await
    }

    async fn allocate_revision(&mut self, scope_id: &str) -> StoreResult<i64> {
        let now = self.now_value();
        let scope = self
            .guard
            .scopes
            .iter_mut()
            .find(|s| s.id == scope_id)
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        scope.head_revision += 1;
        scope.updated_at = now;
        Ok(scope.head_revision)
    }

    async fn advance_baseline(
        &mut self,
        scope_id: &str,
        expected: i64,
    ) -> StoreResult<Option<i64>> {
        let now = self.now_value();
        Ok(self
            .guard
            .scopes
            .iter_mut()
            .find(|s| s.id == scope_id && s.baseline_revision == expected)
            .map(|scope| {
                scope.baseline_revision += 1;
                scope.updated_at = now;
                scope.baseline_revision
            }))
    }

    async fn archive_scope(&mut self, scope_id: &str, at: DateTime<Utc>) -> StoreResult<ScopeRow> {
        let scopes = &mut self.guard.scopes;
        if let Some(scope) = scopes.iter_mut().find(|s| s.id == scope_id) {
            scope.archived_at = Some(at);
        }
        self.advance_archive_version(scope_id).await
    }

    async fn reopen_scope(&mut self, scope_id: &str) -> StoreResult<()> {
        let now = self.now_value();
        let scope = self
            .guard
            .scopes
            .iter_mut()
            .find(|s| s.id == scope_id)
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        scope.archived_at = None;
        scope.updated_at = now;
        Ok(())
    }

    async fn advance_archive_version(&mut self, scope_id: &str) -> StoreResult<ScopeRow> {
        let now = self.now_value();
        let scope = self
            .guard
            .scopes
            .iter_mut()
            .find(|s| s.id == scope_id)
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        scope.archive_version += 1;
        scope.updated_at = now;
        Ok(scope.clone())
    }

    async fn definitions(&mut self, ids: &[String]) -> StoreResult<Vec<DefinitionRow>> {
        Ok(ids
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|id| self.guard.definitions.get(id).cloned())
            .collect())
    }

    async fn existing_definition_ids(&mut self, ids: &[String]) -> StoreResult<HashSet<String>> {
        Ok(ids
            .iter()
            .filter(|id| self.guard.definitions.contains_key(*id))
            .cloned()
            .collect())
    }

    async fn definitions_by_digest(
        &mut self,
        normalization_version: &str,
        digests: &[String],
    ) -> StoreResult<Vec<DefinitionRow>> {
        Ok(self
            .guard
            .definitions
            .values()
            .filter(|d| {
                d.normalization_version == normalization_version
                    && digests.contains(&d.content_digest)
            })
            .cloned()
            .collect())
    }

    async fn create_or_get_definition(
        &mut self,
        definition: DefinitionRow,
    ) -> StoreResult<Option<DefinitionRow>> {
        let by_content = self
            .guard
            .definitions
            .values()
            .find(|d| {
                d.normalization_version == definition.normalization_version
                    && d.content_digest == definition.content_digest
            })
            .cloned();
        let id_taken = self.guard.definitions.contains_key(&definition.id);
        let stored = match by_content {
            Some(stored) => stored,
            None if id_taken => return Ok(None),
            None => {
                self.guard
                    .definitions
                    .insert(definition.id.clone(), definition.clone());
                definition.clone()
            }
        };
        if id_taken && stored.id != definition.id {
            return Ok(None);
        }
        Ok(Some(stored))
    }

    async fn definition_sizes(&mut self, ids: &[String]) -> StoreResult<HashMap<String, i64>> {
        Ok(ids
            .iter()
            .filter_map(|id| {
                self.guard
                    .definitions
                    .get(id)
                    .map(|d| (id.clone(), d.artifact_json.len() as i64))
            })
            .collect())
    }

    async fn read_configuration(
        &mut self,
        scope_id: &str,
        overlay_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> StoreResult<ConfigurationRows> {
        let state = &*self.guard;
        let mut overlays: Vec<OverlayRow> = state
            .overlays
            .iter()
            .filter(|row| row.scope_id == scope_id)
            .filter(|row| {
                Some(row.overlay_id.as_str()) == overlay_id
                    || (row.ended_at.is_none() && row.expires_at > at)
            })
            .cloned()
            .collect();
        overlays.sort_by(|a, b| a.overlay_id.cmp(&b.overlay_id));
        let overlay_ids: HashSet<&str> = overlays.iter().map(|o| o.overlay_id.as_str()).collect();
        let reservations: Vec<ReservationRow> = state
            .reservations
            .iter()
            .filter(|row| row.scope_id == scope_id && overlay_ids.contains(row.overlay_id.as_str()))
            .cloned()
            .collect();
        let baseline_members: HashSet<&str> = state
            .memberships
            .iter()
            .filter(|row| row.scope_id == scope_id && row.overlay_id.is_none())
            .map(|row| row.logical_id.as_str())
            .collect();
        let reserved: HashSet<&str> = reservations.iter().map(|r| r.logical_id.as_str()).collect();
        let mut observations: Vec<ObservationRow> = state
            .observations
            .iter()
            .filter(|row| row.scope_id == scope_id)
            .filter(|row| {
                row.baseline_revision > 0
                    || baseline_members.contains(row.logical_id.as_str())
                    || reserved.contains(row.logical_id.as_str())
            })
            .cloned()
            .collect();
        observations.sort_by(|a, b| a.logical_id.cmp(&b.logical_id));
        let memberships = sorted_memberships(
            state
                .memberships
                .iter()
                .filter(|row| row.scope_id == scope_id)
                .filter(|row| {
                    row.overlay_id
                        .as_deref()
                        .is_none_or(|id| overlay_ids.contains(id))
                })
                .cloned()
                .collect(),
        );
        Ok(ConfigurationRows {
            observations,
            memberships,
            overlays,
            reservations,
        })
    }

    async fn lock_observations(
        &mut self,
        scope_id: &str,
        logical_ids: &[String],
    ) -> StoreResult<Vec<ObservationRow>> {
        let mut rows: Vec<ObservationRow> = self
            .guard
            .observations
            .iter()
            .filter(|row| row.scope_id == scope_id && logical_ids.contains(&row.logical_id))
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.logical_id.cmp(&b.logical_id));
        Ok(rows)
    }

    async fn add_observation(&mut self, mut row: ObservationRow) -> StoreResult<bool> {
        if self
            .guard
            .observations
            .iter()
            .any(|o| o.scope_id == row.scope_id && o.logical_id == row.logical_id)
        {
            return Ok(false);
        }
        let now = self.now_value();
        row.created_at = now;
        row.updated_at = now;
        self.guard.observations.push(row);
        Ok(true)
    }

    async fn update_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        update: ObservationUpdate,
    ) -> StoreResult<Option<ObservationRow>> {
        let now = self.now_value();
        let Some(row) = self.guard.observations.iter_mut().find(|row| {
            row.scope_id == scope_id
                && row.logical_id == logical_id
                && row.incarnation == update.expected_incarnation
                && row.baseline_revision == update.expected_baseline_revision
        }) else {
            return Ok(None);
        };
        row.baseline_revision = update.baseline_revision;
        row.updated_at = now;
        if let Some(enabled) = update.enabled {
            row.enabled = enabled;
        }
        if update.count_stop {
            row.stop_serial += 1;
        }
        if let Some(description) = update.description {
            row.description = description;
        }
        Ok(Some(row.clone()))
    }

    async fn remove_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        expected_incarnation: &str,
    ) -> StoreResult<bool> {
        let before = self.guard.observations.len();
        self.guard.observations.retain(|row| {
            !(row.scope_id == scope_id
                && row.logical_id == logical_id
                && row.incarnation == expected_incarnation)
        });
        let removed = self.guard.observations.len() != before;
        if removed {
            // The memberships go with their Observation.
            self.guard
                .memberships
                .retain(|row| !(row.scope_id == scope_id && row.logical_id == logical_id));
        }
        Ok(removed)
    }

    async fn replace_memberships(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: Option<&str>,
        entries: &[MembershipEntry],
    ) -> StoreResult<()> {
        self.guard.memberships.retain(|row| {
            !(row.scope_id == scope_id
                && row.logical_id == logical_id
                && row.overlay_id.as_deref() == overlay_id)
        });
        for (position, entry) in entries.iter().enumerate() {
            if self
                .guard
                .memberships
                .iter()
                .any(|row| row.token == entry.token)
            {
                return Err(StoreError::Conflict {
                    constraint: "observation_memberships_pkey".into(),
                });
            }
            self.guard.memberships.push(MembershipRow {
                token: entry.token.clone(),
                scope_id: scope_id.to_owned(),
                logical_id: logical_id.to_owned(),
                definition_id: entry.definition_id.clone(),
                overlay_id: overlay_id.map(str::to_owned),
                position: position as i32,
                retirement_generation: entry.retirement_generation,
                description: entry.description.clone(),
            });
        }
        Ok(())
    }

    async fn release_observation_reservation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
    ) -> StoreResult<()> {
        self.guard
            .reservations
            .retain(|row| !(row.scope_id == scope_id && row.logical_id == logical_id));
        Ok(())
    }

    async fn create_overlay(&mut self, mut row: OverlayRow) -> StoreResult<bool> {
        if self
            .guard
            .overlays
            .iter()
            .any(|o| o.scope_id == row.scope_id && o.overlay_id == row.overlay_id)
        {
            return Ok(false);
        }
        let now = self.now_value();
        row.created_at = now;
        row.updated_at = now;
        self.guard.overlays.push(row);
        Ok(true)
    }

    async fn advance_overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
        advance: OverlayAdvance,
    ) -> StoreResult<Option<OverlayRow>> {
        let now = self.now_value();
        let Some(row) = self.guard.overlays.iter_mut().find(|row| {
            row.scope_id == scope_id
                && row.overlay_id == overlay_id
                && row.revision == advance.expected_revision
                && row.ended_at.is_none()
                && ((advance.end && advance.end_after_expiry) || row.expires_at > now)
        }) else {
            return Ok(None);
        };
        row.revision += 1;
        row.updated_at = now;
        if let Some(expires_at) = advance.expires_at {
            row.expires_at = expires_at;
            row.expiry_generation += 1;
        }
        if advance.end {
            row.ended_at = Some(now);
        }
        Ok(Some(row.clone()))
    }

    async fn reserve_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: &str,
    ) -> StoreResult<bool> {
        let now = self.now_value();
        // A holder that ended or expired loses the reservation here.
        let stale: Vec<String> = self
            .guard
            .reservations
            .iter()
            .filter(|r| r.scope_id == scope_id && r.logical_id == logical_id)
            .filter(|r| !self.live_overlay(scope_id, &r.overlay_id, now))
            .map(|r| r.overlay_id.clone())
            .collect();
        self.guard.reservations.retain(|r| {
            !(r.scope_id == scope_id && r.logical_id == logical_id && stale.contains(&r.overlay_id))
        });
        if !self.live_overlay(scope_id, overlay_id, now) {
            return Ok(false);
        }
        match self
            .guard
            .reservations
            .iter()
            .find(|r| r.scope_id == scope_id && r.logical_id == logical_id)
        {
            Some(existing) => Ok(existing.overlay_id == overlay_id),
            None => {
                self.guard.reservations.push(ReservationRow {
                    scope_id: scope_id.to_owned(),
                    logical_id: logical_id.to_owned(),
                    overlay_id: overlay_id.to_owned(),
                });
                Ok(true)
            }
        }
    }

    async fn release_overlay_reservations(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<()> {
        self.guard
            .reservations
            .retain(|row| !(row.scope_id == scope_id && row.overlay_id == overlay_id));
        Ok(())
    }

    async fn overlay_creator(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<(Option<Value>, Option<String>)>> {
        let state = &*self.guard;
        Ok(state
            .publications
            .iter()
            .filter(|p| p.scope_id == scope_id && p.target_revision == 1)
            .find(|p| {
                state.drafts.iter().any(|d| {
                    d.id == p.draft_id
                        && d.scope_id == scope_id
                        && d.target_kind == "overlay"
                        && d.target_overlay_id.as_deref() == Some(overlay_id)
                        && d.expected_target_revision == 0
                })
            })
            .map(|p| (p.publisher.clone(), p.published_by.clone())))
    }

    async fn removed_observation_ids(
        &mut self,
        scope_id: &str,
        observation_ids: &[String],
    ) -> StoreResult<HashSet<String>> {
        Ok(self
            .guard
            .history
            .iter()
            .filter(|h| {
                h.scope_id == scope_id
                    && h.entry_kind == "change"
                    && h.record.get("kind").and_then(Value::as_str) == Some("removeObservation")
            })
            .filter_map(|h| h.record.get("observationId").and_then(Value::as_str))
            .filter(|id| observation_ids.iter().any(|wanted| wanted == id))
            .map(str::to_owned)
            .collect())
    }

    async fn lifetime_origins(
        &mut self,
        scope_id: &str,
        lifetimes: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>> {
        let incarnations: HashSet<&str> = lifetimes.values().map(String::as_str).collect();
        let mut first: BTreeMap<String, CaptureOrigin> = BTreeMap::new();
        for change in self.observation_changes(scope_id) {
            let text = |key: &str| change.record.get(key).and_then(Value::as_str);
            let (Some(id), Some(incarnation)) = (text("observationId"), text("incarnation")) else {
                continue;
            };
            if !lifetimes.contains_key(id)
                || !incarnations.contains(incarnation)
                || first.contains_key(incarnation)
            {
                continue;
            }
            let mut origin = self.origin(scope_id, change.revision, id);
            origin.incarnation = Some(incarnation.to_owned());
            first.insert(incarnation.to_owned(), origin);
        }
        Ok(first.into_values().collect())
    }

    async fn membership_origins(
        &mut self,
        scope_id: &str,
        tokens: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>> {
        let ids: HashSet<&str> = tokens.values().map(String::as_str).collect();
        let mut first: BTreeMap<String, CaptureOrigin> = BTreeMap::new();
        for change in self.observation_changes(scope_id) {
            let Some(id) = change.record.get("observationId").and_then(Value::as_str) else {
                continue;
            };
            if !ids.contains(id) {
                continue;
            }
            let members = change.record.get("memberships").and_then(Value::as_array);
            for member in members.into_iter().flatten() {
                let Some(token) = member.get("token").and_then(Value::as_str) else {
                    continue;
                };
                if !tokens.contains_key(token) || first.contains_key(token) {
                    continue;
                }
                let mut origin = self.origin(scope_id, change.revision, id);
                origin.membership = Some(member.clone());
                first.insert(token.to_owned(), origin);
            }
        }
        Ok(first.into_values().collect())
    }

    async fn preview_attempts(
        &mut self,
        scope_id: &str,
        prefix: &str,
    ) -> StoreResult<Vec<OverlayRow>> {
        Ok(self
            .guard
            .overlays
            .iter()
            .filter(|row| {
                row.scope_id == scope_id
                    && row
                        .preview_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with(prefix))
            })
            .cloned()
            .collect())
    }

    async fn overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<OverlayRow>> {
        Ok(self
            .guard
            .overlays
            .iter()
            .find(|row| row.scope_id == scope_id && row.overlay_id == overlay_id)
            .cloned())
    }

    async fn overlay_published_at(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<DateTime<Utc>>> {
        let state = &*self.guard;
        Ok(state
            .publications
            .iter()
            .filter(|p| p.scope_id == scope_id)
            .filter(|p| {
                state.drafts.iter().any(|d| {
                    d.id == p.draft_id && d.target_overlay_id.as_deref() == Some(overlay_id)
                })
            })
            .map(|p| p.created_at)
            .min())
    }

    async fn preview_overlays(
        &mut self,
        as_of: DateTime<Utc>,
        ended_since: Option<DateTime<Utc>>,
        scope_id: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<PreviewOverlay>> {
        let state = &*self.guard;
        let mut found: Vec<PreviewOverlay> = state
            .overlays
            .iter()
            .filter(|row| row.preview_id.is_some())
            .filter(|row| scope_id.is_none_or(|id| row.scope_id == id))
            .filter(|row| {
                let live = row.ended_at.is_none() && row.expires_at > as_of;
                let end = row.ended_at.unwrap_or(row.expires_at).min(row.expires_at);
                live || ended_since.is_some_and(|since| end > since)
            })
            .filter_map(|row| {
                let scope = state.scopes.iter().find(|s| s.id == row.scope_id)?;
                let first = state
                    .publications
                    .iter()
                    .filter(|p| p.scope_id == row.scope_id && p.target_revision == 1)
                    .find(|p| {
                        state.drafts.iter().any(|d| {
                            d.id == p.draft_id
                                && d.target_kind == "overlay"
                                && d.expected_target_revision == 0
                                && d.target_overlay_id.as_deref() == Some(row.overlay_id.as_str())
                        })
                    });
                Some(PreviewOverlay {
                    overlay: row.clone(),
                    service: scope.service.clone(),
                    environment: scope.environment.clone(),
                    publisher: first.and_then(|p| p.publisher.clone()),
                    published_by: first.and_then(|p| p.published_by.clone()),
                    published_at: first.map(|p| p.created_at),
                })
            })
            .collect();
        found.sort_by(|a, b| {
            b.overlay
                .expires_at
                .cmp(&a.overlay.expires_at)
                .then_with(|| a.overlay.scope_id.cmp(&b.overlay.scope_id))
                .then_with(|| a.overlay.overlay_id.cmp(&b.overlay.overlay_id))
        });
        found.truncate(usize::try_from(limit).unwrap_or(0));
        Ok(found)
    }

    async fn overlay_definition_ids(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Vec<String>> {
        let state = &*self.guard;
        let draft = state
            .publications
            .iter()
            .filter(|p| p.scope_id == scope_id && p.target_revision == 1)
            .find_map(|p| {
                state.drafts.iter().find(|d| {
                    d.id == p.draft_id
                        && d.scope_id == scope_id
                        && d.target_kind == "overlay"
                        && d.target_overlay_id.as_deref() == Some(overlay_id)
                        && d.expected_target_revision == 0
                })
            });
        Ok(draft
            .map(|d| super::preview::added_definition_ids(&d.operations))
            .unwrap_or_default())
    }

    async fn create_draft(&mut self, mut row: DraftRow) -> StoreResult<DraftRow> {
        row.created_at = self.now_value();
        self.guard.drafts.push(row.clone());
        Ok(row)
    }

    async fn draft(&mut self, draft_id: &str) -> StoreResult<Option<DraftRow>> {
        Ok(self.guard.drafts.iter().find(|d| d.id == draft_id).cloned())
    }

    async fn publication_for_draft(
        &mut self,
        draft_id: &str,
    ) -> StoreResult<Option<PublicationRow>> {
        Ok(self
            .guard
            .publications
            .iter()
            .find(|p| p.draft_id == draft_id)
            .cloned())
    }

    async fn publication(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<PublicationRow>> {
        Ok(self
            .guard
            .publications
            .iter()
            .find(|p| p.scope_id == scope_id && p.revision == revision)
            .cloned())
    }

    async fn record_publication(
        &mut self,
        row: PublicationRow,
    ) -> StoreResult<(PublicationRow, bool)> {
        if let Some(original) = self
            .guard
            .publications
            .iter()
            .find(|p| p.draft_id == row.draft_id)
        {
            return Ok((original.clone(), false));
        }
        if self
            .guard
            .publications
            .iter()
            .any(|p| p.scope_id == row.scope_id && p.revision == row.revision)
        {
            return Err(StoreError::Conflict {
                constraint: "uq_observation_publications_scope_revision".into(),
            });
        }
        self.guard.publications.push(row.clone());
        Ok((row, true))
    }

    async fn append_history(
        &mut self,
        scope_id: &str,
        entry_kind: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()> {
        let mut all = Vec::new();
        if entry_kind == "checkpoint" {
            all.push(serde_json::json!({"kind": "checkpointStart"}));
        }
        all.extend(records.iter().cloned());
        for (sequence, record) in all.into_iter().enumerate() {
            if self.guard.history.iter().any(|h| {
                h.scope_id == scope_id
                    && h.entry_kind == entry_kind
                    && h.revision == revision
                    && h.sequence == sequence as i32
            }) {
                return Err(StoreError::Conflict {
                    constraint: "observation_history_records_pkey".into(),
                });
            }
            self.guard.history.push(HistoryRow {
                scope_id: scope_id.to_owned(),
                entry_kind: entry_kind.to_owned(),
                revision,
                sequence: sequence as i32,
                record,
            });
        }
        Ok(())
    }

    async fn enqueue_outbox(&mut self, publication: &PublicationRow, id: &str) -> StoreResult<()> {
        let now = self.now_value();
        self.guard.outbox.push(OutboxRow {
            id: id.to_owned(),
            scope_id: publication.scope_id.clone(),
            publication_id: publication.id.clone(),
            revision: publication.revision,
            attempts: 0,
            lease_expires_at: None,
            completed_at: None,
            created_at: now,
        });
        Ok(())
    }

    async fn encoding_key_collisions(
        &mut self,
        encoding_ids: &[String],
    ) -> StoreResult<Vec<(String, String)>> {
        let mut by_key: BTreeMap<i64, String> = BTreeMap::new();
        let mut found: Vec<(String, String)> = Vec::new();
        let mut ids: Vec<&String> = encoding_ids
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        ids.sort();
        for id in ids {
            let Some(key) = encoding_key(id) else {
                continue;
            };
            match by_key.get(&key) {
                Some(other) => found.push((id.clone(), other.clone())),
                None => {
                    by_key.insert(key, id.clone());
                }
            }
        }
        for stored in self.guard.encodings.keys() {
            if let Some(key) = encoding_key(stored) {
                if let Some(candidate) = by_key.get(&key) {
                    if candidate != stored {
                        found.push((candidate.clone(), stored.clone()));
                    }
                }
            }
        }
        found.sort();
        found.dedup();
        Ok(found)
    }

    async fn key_permits(
        &mut self,
        _key_id: &str,
        _scope: &str,
        _now: DateTime<Utc>,
    ) -> StoreResult<bool> {
        // In memory the key store is another store: the key was checked when the request started.
        Ok(true)
    }

    async fn key_administers(&mut self, _key_id: &str, _now: DateTime<Utc>) -> StoreResult<bool> {
        Ok(true)
    }

    async fn claim_outbox(&mut self, limit: i64, lease: Duration) -> StoreResult<Vec<OutboxRow>> {
        let now = self.now_value();
        let mut claimable: Vec<&mut OutboxRow> = self
            .guard
            .outbox
            .iter_mut()
            .filter(|o| o.completed_at.is_none() && o.lease_expires_at.is_none_or(|at| at <= now))
            .collect();
        claimable.sort_by(|a, b| {
            (a.attempts, a.created_at, &a.id).cmp(&(b.attempts, b.created_at, &b.id))
        });
        Ok(claimable
            .into_iter()
            .take(limit.max(0) as usize)
            .map(|entry| {
                entry.lease_expires_at = Some(now + lease);
                entry.attempts += 1;
                entry.clone()
            })
            .collect())
    }

    async fn has_claimable_outbox(&mut self) -> StoreResult<bool> {
        let now = self.now_value();
        Ok(self
            .guard
            .outbox
            .iter()
            .any(|o| o.completed_at.is_none() && o.lease_expires_at.is_none_or(|at| at <= now)))
    }

    async fn history_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .guard
            .history
            .iter()
            .filter(|h| {
                h.scope_id == scope_id
                    && h.entry_kind == "checkpoint"
                    && h.sequence == 0
                    && h.revision <= revision
            })
            .map(|h| h.revision)
            .max())
    }

    async fn history_page(
        &mut self,
        scope_id: &str,
        checkpoint: i64,
        revision: i64,
        after: (i64, i32),
        limit: i64,
    ) -> StoreResult<Vec<(i64, i32, Value)>> {
        let mut rows: Vec<&HistoryRow> = self
            .guard
            .history
            .iter()
            .filter(|h| h.scope_id == scope_id)
            .filter(|h| {
                (h.entry_kind == "checkpoint" && h.revision == checkpoint)
                    || (h.entry_kind == "change"
                        && h.revision > checkpoint
                        && h.revision <= revision)
            })
            .filter(|h| (h.revision, h.sequence) > after)
            .collect();
        rows.sort_by_key(|a| (a.revision, a.sequence));
        Ok(rows
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(0))
            .map(|h| (h.revision, h.sequence, h.record.clone()))
            .collect())
    }

    async fn create_artifact(
        &mut self,
        artifact: ArtifactRow,
        encodings: &[(String, String)],
    ) -> StoreResult<StoredArtifact> {
        let mut stored_any = false;
        for (id, text) in encodings {
            if self.guard.encodings.contains_key(id) {
                continue;
            }
            let key = encoding_key(id);
            if self
                .guard
                .encodings
                .keys()
                .any(|other| encoding_key(other) == key)
            {
                return Err(StoreError::Conflict {
                    constraint: "uq_observation_encodings_encoding_key".into(),
                });
            }
            self.guard.encodings.insert(id.clone(), text.clone());
            stored_any = true;
        }
        let same = |a: &ArtifactRow| {
            a.scope_id == artifact.scope_id
                && a.revision == artifact.revision
                && a.kind == artifact.kind
                && a.base_artifact_id == artifact.base_artifact_id
        };
        let existing = self.guard.artifacts.iter().find(|a| same(a)).cloned();
        let created = existing.is_none();
        if created {
            if self.guard.artifacts.iter().any(|a| a.id == artifact.id) {
                return Err(StoreError::Conflict {
                    constraint: "observation_artifacts_pkey".into(),
                });
            }
            let mut row = artifact.clone();
            row.created_at = self.now_value();
            self.guard.artifacts.push(row);
        }
        if created || stored_any {
            self.guard.encoding_version += 1;
        }
        let stored = existing.unwrap_or(artifact);
        Ok(StoredArtifact {
            artifact: stored,
            created,
        })
    }

    async fn artifact(
        &mut self,
        artifact_id: &str,
        with_payload: bool,
    ) -> StoreResult<Option<ArtifactRow>> {
        Ok(self
            .guard
            .artifacts
            .iter()
            .find(|a| a.id == artifact_id)
            .map(|a| {
                let mut row = a.clone();
                if !with_payload || row.blob_key.is_some() {
                    row.payload = None;
                }
                row
            }))
    }

    async fn finish_artifact_build(
        &mut self,
        entry: &OutboxRow,
        artifact_id: &str,
    ) -> StoreResult<()> {
        let now = self.now_value();
        let is_full = self
            .guard
            .artifacts
            .iter()
            .any(|a| a.id == artifact_id && a.kind == "full");
        if let Some(scope) = self
            .guard
            .scopes
            .iter_mut()
            .find(|s| s.id == entry.scope_id)
        {
            if is_full
                && scope
                    .ready_revision
                    .is_none_or(|ready| ready < entry.revision)
            {
                scope.ready_revision = Some(entry.revision);
                scope.ready_artifact_id = Some(artifact_id.to_owned());
                scope.updated_at = now;
            }
        }
        if let Some(row) = self.guard.outbox.iter_mut().find(|o| {
            o.id == entry.id
                && o.scope_id == entry.scope_id
                && o.revision == entry.revision
                && o.completed_at.is_none()
        }) {
            row.completed_at = Some(now);
        }
        Ok(())
    }

    async fn create_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()> {
        if self.guard.history.iter().any(|h| {
            h.scope_id == scope_id
                && h.entry_kind == "checkpoint"
                && h.revision == revision
                && h.sequence == 0
        }) {
            return Ok(());
        }
        self.append_history(scope_id, "checkpoint", revision, records)
            .await
    }

    async fn full_artifact_id(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<String>> {
        Ok(self
            .guard
            .artifacts
            .iter()
            .find(|a| a.scope_id == scope_id && a.revision == revision && a.kind == "full")
            .filter(|_| self.finished_build(scope_id, revision))
            .map(|a| a.id.clone()))
    }

    async fn runtime_snapshot(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<RuntimeSnapshot>> {
        let now = self.now_value();
        let Some(scope) = self
            .guard
            .scopes
            .iter()
            .find(|s| s.service == service && s.environment == environment)
            .cloned()
        else {
            return Ok(None);
        };
        let artifact = match (&scope.ready_artifact_id, scope.ready_revision) {
            (Some(id), Some(revision)) if self.finished_build(&scope.id, revision) => self
                .guard
                .artifacts
                .iter()
                .find(|a| {
                    &a.id == id
                        && a.scope_id == scope.id
                        && a.revision == revision
                        && a.scope_incarnation == scope.incarnation
                        && a.kind == "full"
                })
                .map(|a| ArtifactRow {
                    payload: None,
                    ..a.clone()
                }),
            _ => None,
        };
        Ok(Some(RuntimeSnapshot {
            scope,
            artifact,
            now,
        }))
    }

    async fn runtime_artifact(
        &mut self,
        service: &str,
        environment: &str,
        artifact_id: &str,
    ) -> StoreResult<Option<ArtifactRow>> {
        let Some(scope) = self
            .guard
            .scopes
            .iter()
            .find(|s| s.service == service && s.environment == environment)
            .cloned()
        else {
            return Ok(None);
        };
        Ok(self
            .guard
            .artifacts
            .iter()
            .find(|a| {
                a.id == artifact_id
                    && a.kind == "full"
                    && a.scope_id == scope.id
                    && a.scope_incarnation == scope.incarnation
            })
            .filter(|a| self.finished_build(&scope.id, a.revision))
            .map(|a| {
                let mut row = a.clone();
                if row.blob_key.is_some() {
                    // Match PostgreSQL's conditional payload projection: copied rows load Blob, not Postgres bytes.
                    row.payload = None;
                }
                row
            }))
    }

    async fn record_client_runtime(
        &mut self,
        service: &str,
        environment: &str,
        runtime: &str,
    ) -> StoreResult<()> {
        self.guard.client_runtimes.insert((
            service.to_owned(),
            environment.to_owned(),
            runtime.to_owned(),
        ));
        Ok(())
    }

    async fn encodings(&mut self, encoding_ids: &[String]) -> StoreResult<Vec<(String, String)>> {
        let mut ids: Vec<&String> = encoding_ids
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        ids.sort();
        Ok(ids
            .into_iter()
            .filter_map(|id| {
                self.guard
                    .encodings
                    .get(id)
                    .map(|text| (id.clone(), text.clone()))
            })
            .collect())
    }

    async fn encoding_version(&mut self) -> StoreResult<i64> {
        Ok(self.guard.encoding_version)
    }

    async fn all_encodings(&mut self) -> StoreResult<Vec<(String, String)>> {
        Ok(self
            .guard
            .encodings
            .iter()
            .map(|(id, text)| (id.clone(), text.clone()))
            .collect())
    }

    async fn list_catalog(&mut self, query: &CatalogQuery) -> StoreResult<Vec<CatalogRow>> {
        let state = &*self.guard;
        let tables = CatalogTables {
            scopes: &state.scopes,
            observations: &state.observations,
            memberships: &state.memberships,
            overlays: &state.overlays,
            reservations: &state.reservations,
            drafts: &state.drafts,
            publications: &state.publications,
        };
        Ok(catalog_in_memory(&tables, query))
    }

    async fn history_rows(
        &mut self,
        query: &super::history::HistoryQuery,
    ) -> StoreResult<Vec<super::history::HistoryRow>> {
        use super::history::{operations_name, HistoryRow, OperationSummary};
        let state = &*self.guard;
        let older = |at: DateTime<Utc>, id: &str| {
            query
                .before
                .as_ref()
                .is_none_or(|(before_at, before_id)| (at, id) < (*before_at, before_id.as_str()))
        };
        let in_scope = |scope_id: &str| query.scope_id.as_deref().is_none_or(|s| s == scope_id);
        let named = |operations: &Value| {
            query
                .observation_id
                .as_deref()
                .is_none_or(|id| operations_name(operations, id))
        };
        // Looked up once, so no row searches the others; only the page's rows are summarized.
        let drafts: HashMap<&str, &DraftRow> =
            state.drafts.iter().map(|d| (d.id.as_str(), d)).collect();
        let published: HashSet<&str> = state
            .publications
            .iter()
            .map(|p| p.draft_id.as_str())
            .collect();
        let draft_of = |id: &str| drafts.get(id).copied();
        let scope_of = |id: &str| state.scopes.iter().find(|s| s.id == id);
        let base = |kind: &str, id: &str, at: DateTime<Utc>, draft: Option<&DraftRow>| {
            let scope = draft.and_then(|d| scope_of(&d.scope_id));
            HistoryRow {
                kind: kind.to_owned(),
                id: id.to_owned(),
                at,
                draft_id: draft.map(|d| d.id.clone()),
                revision: None,
                target_revision: None,
                expires_at: None,
                publisher: None,
                published_by: None,
                target_overlay_id: draft.and_then(|d| d.target_overlay_id.clone()),
                expected_target_revision: draft.map(|d| d.expected_target_revision),
                creator: draft.and_then(|d| d.creator.clone()),
                created_by: draft.and_then(|d| d.created_by.clone()),
                scope_id: scope.map(|s| s.id.clone()),
                service: scope.map(|s| s.service.clone()),
                environment: scope.map(|s| s.environment.clone()),
                summary: draft
                    .map(|d| OperationSummary::of(&d.operations))
                    .unwrap_or_default(),
            }
        };
        enum Entry<'a> {
            Publication(&'a PublicationRow, Option<&'a DraftRow>),
            Draft(&'a DraftRow),
        }
        let mut entries: Vec<(DateTime<Utc>, &str, Entry)> = Vec::new();
        for publication in &state.publications {
            let draft = draft_of(&publication.draft_id);
            if !in_scope(&publication.scope_id)
                || !older(publication.created_at, &publication.id)
                || (query.observation_id.is_some()
                    && !draft.is_some_and(|d| {
                        d.scope_id == publication.scope_id && named(&d.operations)
                    }))
            {
                continue;
            }
            let entry = Entry::Publication(publication, draft);
            entries.push((publication.created_at, &publication.id, entry));
        }
        if query.include_drafts {
            for draft in &state.drafts {
                if published.contains(draft.id.as_str())
                    || !in_scope(&draft.scope_id)
                    || !older(draft.created_at, &draft.id)
                    || !named(&draft.operations)
                {
                    continue;
                }
                entries.push((draft.created_at, &draft.id, Entry::Draft(draft)));
            }
        }
        entries.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
        entries.truncate(usize::try_from(query.limit).unwrap_or(0));
        let rows = entries
            .into_iter()
            .map(|(at, id, entry)| match entry {
                Entry::Publication(publication, draft) => {
                    let mut row = base("publication", id, at, draft);
                    row.revision = Some(publication.revision);
                    row.target_revision = Some(publication.target_revision);
                    row.expires_at = publication.expires_at;
                    row.publisher = publication.publisher.clone();
                    row.published_by = publication.published_by.clone();
                    row
                }
                Entry::Draft(draft) => base("draft", id, at, Some(draft)),
            })
            .collect();
        Ok(rows)
    }

    async fn withheld(&mut self, _lock: bool) -> StoreResult<bool> {
        Ok(self.withheld)
    }
}
