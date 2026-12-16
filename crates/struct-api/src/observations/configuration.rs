//! One consistent view of a scope's baseline and overlays, and what a draft's operations would make
//! of it. No writes and no compiler work: draft review and publication share these rules.
//!
//! An Observation with baseline revision zero has never belonged to the baseline; its reservation
//! keeps its overlay owner even when that owner's list of versions is empty.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use super::drafts::{self, MAX_OBSERVATIONS, MAX_VERSIONS};
use super::model::{
    BaselineDependency, ConfigurationRows, DraftChange, DraftFinding, DraftOperation, DraftVersion,
    MembershipRow, ObservationExpiry, ObservationOverlay, ObservationRow, ObservationState,
};

/// A scope's configuration at one moment: its revisions, and the rows the store read.
#[derive(Debug, Clone)]
pub struct Configuration {
    pub head_revision: i64,
    pub baseline_revision: i64,
    /// The scope's archive version, read with the rest: it changes each time the scope is
    /// archived or reopened.
    pub archive_version: i64,
    pub rows: ConfigurationRows,
    pub now: DateTime<Utc>,
}

/// Each Observation's state, its versions in the memberships' order.
pub fn baseline_states<'a>(
    observations: impl IntoIterator<Item = &'a ObservationRow>,
    memberships: impl IntoIterator<Item = &'a MembershipRow>,
) -> BTreeMap<String, ObservationState> {
    let mut versions: HashMap<&str, Vec<DraftVersion>> = HashMap::new();
    for member in memberships {
        versions
            .entry(member.logical_id.as_str())
            .or_default()
            .push(DraftVersion {
                definition_id: member.definition_id.clone(),
                description: member.description.clone(),
            });
    }
    observations
        .into_iter()
        .map(|row| {
            (
                row.logical_id.clone(),
                ObservationState {
                    enabled: row.enabled,
                    description: row.description.clone(),
                    versions: versions.remove(row.logical_id.as_str()).unwrap_or_default(),
                },
            )
        })
        .collect()
}

impl Configuration {
    /// The overlays still live: not ended, and before their deadline.
    pub fn active_ids(&self) -> HashSet<&str> {
        self.rows
            .overlays
            .iter()
            .filter(|row| row.ended_at.is_none() && row.expires_at > self.now)
            .map(|row| row.overlay_id.as_str())
            .collect()
    }

    /// The earliest deadline of a live overlay.
    pub fn next_expiry(&self) -> Option<DateTime<Utc>> {
        self.rows
            .overlays
            .iter()
            .filter(|row| row.ended_at.is_none() && row.expires_at > self.now)
            .map(|row| row.expires_at)
            .min()
    }

    /// The memberships offered now: the baseline's, and those of live overlays.
    pub fn offered(&self) -> Vec<&MembershipRow> {
        let active = self.active_ids();
        self.rows
            .memberships
            .iter()
            .filter(|row| {
                row.overlay_id
                    .as_deref()
                    .is_none_or(|id| active.contains(id))
            })
            .collect()
    }

    fn baseline_ids(&self) -> HashSet<&str> {
        self.rows
            .memberships
            .iter()
            .filter(|row| row.overlay_id.is_none())
            .map(|row| row.logical_id.as_str())
            .collect()
    }

    /// The Observations a reader sees: in the baseline, or reserved by a live overlay.
    pub fn visible_observations(&self) -> Vec<&ObservationRow> {
        let active = self.active_ids();
        let mut visible: HashSet<&str> = self
            .rows
            .reservations
            .iter()
            .filter(|row| active.contains(row.overlay_id.as_str()))
            .map(|row| row.logical_id.as_str())
            .collect();
        visible.extend(self.baseline_ids());
        self.rows
            .observations
            .iter()
            .filter(|row| row.baseline_revision > 0 || visible.contains(row.logical_id.as_str()))
            .collect()
    }

    /// What SDKs are offered now, per Observation: live overlays' versions before the baseline's.
    pub fn effective(&self) -> BTreeMap<String, ObservationState> {
        baseline_states(self.visible_observations(), self.offered())
    }

    /// What one owner holds: the baseline's Observations (`None`), or an overlay's.
    pub fn owned(&self, overlay_id: Option<&str>) -> BTreeMap<String, ObservationState> {
        let rows: Vec<&ObservationRow> = match overlay_id {
            None => {
                let baseline_ids = self.baseline_ids();
                self.rows
                    .observations
                    .iter()
                    .filter(|row| {
                        row.baseline_revision > 0 || baseline_ids.contains(row.logical_id.as_str())
                    })
                    .collect()
            }
            Some(overlay) => {
                let ids: HashSet<&str> = self
                    .rows
                    .reservations
                    .iter()
                    .filter(|row| row.overlay_id == overlay)
                    .map(|row| row.logical_id.as_str())
                    .collect();
                self.rows
                    .observations
                    .iter()
                    .filter(|row| ids.contains(row.logical_id.as_str()))
                    .collect()
            }
        };
        baseline_states(
            rows,
            self.rows
                .memberships
                .iter()
                .filter(|row| row.overlay_id.as_deref() == overlay_id),
        )
    }
}

/// What a draft's operations make of a configuration.
#[derive(Debug, Clone)]
pub struct Projection {
    /// What the draft's owner holds after it.
    pub owned: BTreeMap<String, ObservationState>,
    /// What SDKs would be offered after it.
    pub effective: BTreeMap<String, ObservationState>,
    pub changes: Vec<DraftChange>,
    pub findings: Vec<DraftFinding>,
    pub overlay_before: Option<ObservationOverlay>,
    pub overlay_after: Option<ObservationOverlay>,
}

/// The Observation operations of a draft, without the overlay lifecycle ones.
pub fn observation_operations(operations: &[DraftOperation]) -> Vec<DraftOperation> {
    operations
        .iter()
        .filter(|op| !op.is_lifecycle())
        .cloned()
        .collect()
}

fn optional_number(value: Option<i64>) -> String {
    value.map_or_else(|| "None".to_owned(), |n| n.to_string())
}

/// Project a draft's operations onto a configuration.
pub fn project(
    state: &Configuration,
    operations: &[DraftOperation],
    overlay_id: Option<&str>,
    expected_revision: i64,
    completion: Option<&ObservationExpiry>,
    dependencies: &[BaselineDependency],
) -> Projection {
    let mut found: Vec<DraftFinding> = Vec::new();
    let problem = |found: &mut Vec<DraftFinding>, code: &str, message: String, id: Option<&str>| {
        found.push(DraftFinding::new(code, message, id));
    };

    let before = overlay_id.and_then(|id| {
        state
            .rows
            .overlays
            .iter()
            .find(|row| row.overlay_id == id)
            .map(ObservationOverlay::view)
    });
    let target_revision = match overlay_id {
        None => state.baseline_revision,
        Some(_) => before.as_ref().map_or(0, |b| b.revision),
    };
    if expected_revision != target_revision {
        problem(
            &mut found,
            "target_revision_stale",
            format!(
                "Expected target revision {expected_revision}; current revision is {target_revision}."
            ),
            None,
        );
    }
    let ending = operations
        .iter()
        .any(|op| matches!(op, DraftOperation::EndOverlay));
    let expiry = operations
        .iter()
        .find_map(|op| match op {
            DraftOperation::SetOverlayExpiry { completion } => Some(completion),
            _ => None,
        })
        .or(completion);
    let mut after = before.clone();
    if let Some(overlay_id) = overlay_id {
        if let Some(before) = &before {
            if before.ended_at.is_some() {
                problem(
                    &mut found,
                    "overlay_ended",
                    "An ended overlay cannot be edited or reused.".into(),
                    None,
                );
            } else if before.expires_at <= state.now && !ending {
                problem(
                    &mut found,
                    "overlay_expired",
                    "An expired overlay can only be ended; use a new overlay for new work.".into(),
                    None,
                );
            }
        }
        if before.is_none() && (ending || expiry.is_none()) {
            problem(
                &mut found,
                "overlay_not_found",
                "A new overlay needs completion and observation additions.".into(),
                None,
            );
        }
        let mut deadline = before.as_ref().map_or(state.now, |b| b.expires_at);
        let mut deadline_text = None;
        if let Some(expiry) = expiry {
            deadline = match &expiry.expires_at {
                Some((at, text)) => {
                    deadline_text = Some(text.clone());
                    *at
                }
                None => state.now + Duration::seconds(expiry.expires_after_seconds.unwrap_or(0)),
            };
            if deadline <= state.now {
                problem(
                    &mut found,
                    "expiry_not_future",
                    "The deadline must still be in the future at publication.".into(),
                    None,
                );
            }
        }
        after = Some(ObservationOverlay {
            overlay_id: overlay_id.to_owned(),
            revision: target_revision + 1,
            expires_at: deadline,
            expires_at_text: deadline_text,
            expiry_generation: before
                .as_ref()
                .map_or(1, |b| b.expiry_generation + i64::from(expiry.is_some())),
            ended_at: ending.then_some(state.now),
            preview_id: before.as_ref().and_then(|b| b.preview_id.clone()),
        });
    }

    let baseline = state.owned(None);
    let baseline_revisions: HashMap<&str, i64> = state
        .rows
        .observations
        .iter()
        .filter(|row| baseline.contains_key(&row.logical_id))
        .map(|row| (row.logical_id.as_str(), row.baseline_revision))
        .collect();
    for dependency in dependencies {
        let actual = baseline_revisions
            .get(dependency.observation_id.as_str())
            .copied();
        if actual != Some(dependency.baseline_revision) {
            problem(
                &mut found,
                "baseline_dependency_stale",
                format!(
                    "Expected baseline observation revision {}; current revision is {}.",
                    dependency.baseline_revision,
                    optional_number(actual)
                ),
                Some(&dependency.observation_id),
            );
        }
    }
    let dependency_ids: HashSet<&str> = dependencies
        .iter()
        .map(|d| d.observation_id.as_str())
        .collect();
    let owned_before = state.owned(overlay_id);
    let mut inputs = owned_before.clone();
    let obs_ops = observation_operations(operations);
    let active = state.active_ids();
    let reservations: HashMap<&str, &str> = state
        .rows
        .reservations
        .iter()
        .filter(|row| active.contains(row.overlay_id.as_str()))
        .map(|row| (row.logical_id.as_str(), row.overlay_id.as_str()))
        .collect();
    for op in &obs_ops {
        let id = op.observation_id().unwrap_or("");
        let Some(overlay) = overlay_id else {
            continue;
        };
        if !baseline.contains_key(id) {
            continue;
        }
        match op {
            DraftOperation::PrependVersions { .. } | DraftOperation::SetVersions { .. } => {
                if !dependency_ids.contains(id) {
                    problem(
                        &mut found,
                        "baseline_dependency_required",
                        "Name the baseline observation revision reviewed for this override.".into(),
                        Some(id),
                    );
                }
                if reservations.get(id).copied().unwrap_or(overlay) != overlay {
                    problem(
                        &mut found,
                        "overlay_reserved",
                        "Another active overlay already overrides this observation.".into(),
                        Some(id),
                    );
                }
                if matches!(op, DraftOperation::PrependVersions { .. }) && !inputs.contains_key(id)
                {
                    // Explicit override intent starts an owner list; it never copies baseline versions.
                    let mut start = baseline[id].clone();
                    start.versions.clear();
                    inputs.insert(id.to_owned(), start);
                }
            }
            DraftOperation::StopObservation { .. }
            | DraftOperation::RestoreObservation { .. }
            | DraftOperation::SetDescription { .. } => problem(
                &mut found,
                "baseline_operation_required",
                "Change baseline observation state through a baseline draft.".into(),
                Some(id),
            ),
            _ => {}
        }
    }
    let mut changes = drafts::changes(&obs_ops, &inputs);
    let effective_before = state.effective();
    let mut effective = effective_before.clone();
    let mut other_versions: HashMap<&str, Vec<DraftVersion>> = HashMap::new();
    for row in state.offered() {
        if row.overlay_id.as_deref() != overlay_id {
            other_versions
                .entry(row.logical_id.as_str())
                .or_default()
                .push(DraftVersion {
                    definition_id: row.definition_id.clone(),
                    description: row.description.clone(),
                });
        }
    }
    let mut owned = owned_before.clone();
    for change in &mut changes {
        let id = change.observation_id.clone();
        if change.operation == "addObservation"
            && effective.contains_key(&id)
            && !owned_before.contains_key(&id)
        {
            change.findings.push(DraftFinding::new(
                if overlay_id.is_some() {
                    "overlay_reserved"
                } else {
                    "observation_exists"
                },
                "Another owner already holds this observation.",
                Some(&id),
            ));
        }
        found.extend(change.findings.iter().cloned());
        if change.findings.iter().any(|f| {
            matches!(
                f.code.as_str(),
                "observation_not_found" | "observation_exists" | "overlay_reserved"
            )
        }) {
            continue;
        }
        match &change.after {
            None => {
                owned.remove(&id);
                if overlay_id.is_some() && baseline.contains_key(&id) {
                    effective.insert(id.clone(), baseline[&id].clone());
                } else {
                    effective.remove(&id);
                }
            }
            Some(after) => {
                owned.insert(id.clone(), after.clone());
                // Baseline updates keep any other owner's current versions in the combined check.
                let other = other_versions.get(id.as_str()).cloned().unwrap_or_default();
                let versions = if overlay_id.is_none() {
                    other
                        .into_iter()
                        .chain(after.versions.iter().cloned())
                        .collect()
                } else {
                    after.versions.iter().cloned().chain(other).collect()
                };
                effective.insert(
                    id.clone(),
                    ObservationState {
                        versions,
                        ..after.clone()
                    },
                );
            }
        }
    }
    if ending {
        for id in owned_before.keys() {
            match baseline.get(id) {
                Some(state) => {
                    effective.insert(id.clone(), state.clone());
                }
                None => {
                    effective.remove(id);
                }
            }
            changes.push(DraftChange {
                observation_id: id.clone(),
                operation: "endOverlay".into(),
                before: effective_before.get(id).cloned(),
                after: effective.get(id).cloned(),
                findings: Vec::new(),
            });
        }
        owned = BTreeMap::new();
    } else if overlay_id.is_some() && !owned.values().any(|item| !item.versions.is_empty()) {
        problem(
            &mut found,
            "empty_overlay",
            "An active overlay must contribute at least one version; end it explicitly.".into(),
            None,
        );
    }
    if effective.len() > MAX_OBSERVATIONS {
        problem(
            &mut found,
            "capacity_rejected",
            format!("A scope holds at most {MAX_OBSERVATIONS} observations."),
            None,
        );
    }
    let over_limit: BTreeSet<Option<String>> = found
        .iter()
        .filter(|f| f.code == "too_many_versions")
        .map(|f| f.observation_id.clone())
        .collect();
    for (id, item) in &effective {
        if item.versions.len() > MAX_VERSIONS && !over_limit.contains(&Some(id.clone())) {
            problem(
                &mut found,
                "too_many_versions",
                format!("An observation offers at most {MAX_VERSIONS} versions across all owners."),
                Some(id),
            );
        }
    }
    // Review shows the complete resulting ordered list, including the latest baseline fallback.
    for change in &mut changes {
        change.before = effective_before.get(&change.observation_id).cloned();
        change.after = effective.get(&change.observation_id).cloned();
    }
    Projection {
        owned,
        effective,
        changes,
        findings: found,
        overlay_before: before,
        overlay_after: after,
    }
}
