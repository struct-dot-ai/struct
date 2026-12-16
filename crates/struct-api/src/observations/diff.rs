//! A draft against the current published state: what each Observation would become, a page at a
//! time, and field by field for chosen ones.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Serialize;

use super::configuration::{self, Configuration, Projection};
use super::definitions::{
    content_change_ids, content_changes, definition_content, normalized_definition, Json,
};
use super::error::{definition_unreadable, stale_cursor, Failure, ObservationError};
use super::model::{
    DraftChange, DraftFinding, DraftRow, ObservationOverlay, ScopeRow, VersionContentChange,
};
use super::publication::{operations_of, require_current_review};
use super::service::{
    decode_cursor, encode_cursor, load_draft, read_configuration, Observations,
    MAX_DEFINITION_READS,
};

/// Counts across the whole draft, whatever the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DraftDiffSummary {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationDraftDiff {
    pub draft_id: String,
    pub scope_id: String,
    pub compared_to_revision: i64,
    pub baseline_revision: i64,
    pub expected_target_revision: i64,
    pub overlay_before: Option<ObservationOverlay>,
    pub overlay_after: Option<ObservationOverlay>,
    pub findings: Vec<DraftFinding>,
    pub summary: DraftDiffSummary,
    pub changes: Vec<DraftChange>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftChangeDetail {
    #[serde(flatten)]
    pub change: DraftChange,
    pub content_changes: Vec<VersionContentChange>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationDraftDiffDetail {
    pub draft_id: String,
    pub scope_id: String,
    pub compared_to_revision: i64,
    pub changes: Vec<DraftChangeDetail>,
    pub missing: Vec<String>,
}

/// Each Observation counts once: created, left without state, or with different state.
fn summary(changes: &[DraftChange]) -> DraftDiffSummary {
    DraftDiffSummary {
        added: changes
            .iter()
            .filter(|c| c.before.is_none() && c.after.is_some())
            .count(),
        changed: changes
            .iter()
            .filter(
                |c| matches!((&c.before, &c.after), (Some(before), Some(after)) if before != after),
            )
            .count(),
        removed: changes
            .iter()
            .filter(|c| c.before.is_some() && c.after.is_none())
            .count(),
    }
}

fn versions(state: &Option<super::model::ObservationState>) -> Vec<String> {
    state
        .as_ref()
        .map(|s| s.versions.iter().map(|v| v.definition_id.clone()).collect())
        .unwrap_or_default()
}

impl Observations {
    /// A draft's projection onto the current configuration of its target. A draft pinned to a
    /// review is refused once the review no longer holds, read at the configuration's time, as its
    /// publication refuses it.
    async fn project_draft(
        &self,
        draft_id: &str,
    ) -> Result<(DraftRow, ScopeRow, Configuration, Projection), Failure> {
        let mut tx = self.store.begin().await?;
        let (row, scope) = load_draft(tx.as_mut(), draft_id).await?;
        let operations = operations_of(&row)?;
        let state =
            read_configuration(tx.as_mut(), &scope.id, row.target_overlay_id.as_deref()).await?;
        require_current_review(&row, &scope, state.head_revision, state.now)?;
        tx.commit().await?;
        let projected = configuration::project(
            &state,
            &operations,
            row.target_overlay_id.as_deref(),
            row.expected_target_revision,
            row.completion().as_ref(),
            &row.dependencies(),
        );
        Ok((row, scope, state, projected))
    }

    /// The draft against the published state, a page of Observations at a time. `summary`
    /// counts the whole draft; the first page also carries the draft's own findings. The cursor
    /// pins the scope's head: a later page is refused once a publication moves it.
    pub async fn diff(
        &self,
        draft_id: &str,
        cursor: Option<&str>,
        limit: i64,
    ) -> Result<ObservationDraftDiff, Failure> {
        let pinned = decode_cursor(cursor, draft_id)?;
        let (row, scope, state, projected) = self.project_draft(draft_id).await?;
        if let Some(pinned) = &pinned {
            if pinned.revision != state.head_revision
                || pinned.valid_until.is_some_and(|until| until <= state.now)
            {
                return Err(stale_cursor().into());
            }
        }
        let per_change: BTreeSet<(String, String, Option<String>)> = projected
            .changes
            .iter()
            .flat_map(|c| c.findings.iter())
            .map(|f| (f.code.clone(), f.message.clone(), f.observation_id.clone()))
            .collect();
        let remaining: Vec<&DraftChange> = projected
            .changes
            .iter()
            .filter(|c| pinned.as_ref().is_none_or(|p| c.observation_id > p.after))
            .collect();
        let page: Vec<DraftChange> = remaining
            .iter()
            .take(limit.max(0) as usize)
            .map(|c| (*c).clone())
            .collect();
        let next_cursor = (remaining.len() > page.len())
            .then(|| page.last())
            .flatten()
            .map(|last| {
                encode_cursor(
                    &row.id,
                    state.head_revision,
                    &last.observation_id,
                    state.next_expiry(),
                )
            });
        Ok(ObservationDraftDiff {
            draft_id: row.id.clone(),
            scope_id: scope.id.clone(),
            compared_to_revision: state.head_revision,
            baseline_revision: state.baseline_revision,
            expected_target_revision: row.expected_target_revision,
            overlay_before: projected.overlay_before.clone(),
            overlay_after: projected.overlay_after.clone(),
            findings: if pinned.is_none() {
                projected
                    .findings
                    .iter()
                    .filter(|f| {
                        !per_change.contains(&(
                            f.code.clone(),
                            f.message.clone(),
                            f.observation_id.clone(),
                        ))
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
            summary: summary(&projected.changes),
            changes: page,
            next_cursor,
        })
    }

    /// Field-level changes of up to [`MAX_DEFINITION_READS`] Observations. Repeated IDs are read
    /// once; IDs the draft does not touch are listed in `missing`.
    pub async fn diff_detail(
        &self,
        draft_id: &str,
        observation_ids: &[String],
    ) -> Result<ObservationDraftDiffDetail, Failure> {
        // Distinct IDs in request order; the request is refused at the first one over the limit.
        let mut wanted: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for id in observation_ids {
            if seen.insert(id.as_str()) {
                if wanted.len() == MAX_DEFINITION_READS {
                    return Err(ObservationError::new(
                        400,
                        "too_many_observations",
                        format!("Ask for at most {MAX_DEFINITION_READS} observations at a time."),
                    )
                    .into());
                }
                wanted.push(id.clone());
            }
        }
        let (row, scope, state, projected) = self.project_draft(draft_id).await?;
        let mut by_id: HashMap<&str, &DraftChange> = HashMap::new();
        for change in &projected.changes {
            by_id.insert(change.observation_id.as_str(), change);
        }
        let chosen: Vec<&DraftChange> = wanted
            .iter()
            .filter_map(|id| by_id.get(id.as_str()).copied())
            .collect();
        let ids: Vec<String> = chosen
            .iter()
            .flat_map(|change| {
                content_change_ids(&versions(&change.before), &versions(&change.after))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut definitions: HashMap<String, Json> = HashMap::new();
        if !ids.is_empty() {
            let mut tx = self.store.begin().await?;
            let rows = tx.definitions(&ids).await?;
            tx.commit().await?;
            for row in rows {
                // The same reading as a definition's view, so a stored definition that can't be
                // shown is refused here too; then its normal form, kept in order, to compare.
                let normalized = definition_content(&row.artifact_json)
                    .and_then(|_| normalized_definition(&row.artifact_json))
                    .map_err(|reason| definition_unreadable(&row.id, reason.0))?;
                definitions.insert(row.id, normalized);
            }
            if let Some(missing) = ids.iter().find(|id| !definitions.contains_key(*id)) {
                return Err(
                    definition_unreadable(missing, "missing, named by a draft diff").into(),
                );
            }
        }
        Ok(ObservationDraftDiffDetail {
            draft_id: row.id,
            scope_id: scope.id,
            compared_to_revision: state.head_revision,
            changes: chosen
                .iter()
                .map(|change| DraftChangeDetail {
                    change: (*change).clone(),
                    content_changes: content_changes(
                        &versions(&change.before),
                        &versions(&change.after),
                        &definitions,
                    ),
                })
                .collect(),
            missing: wanted
                .iter()
                .filter(|id| !by_id.contains_key(id.as_str()))
                .cloned()
                .collect(),
        })
    }
}
