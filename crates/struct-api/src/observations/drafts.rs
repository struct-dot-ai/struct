//! What a draft means, without storage: its structure, its operations and its effect on the
//! published state.
//!
//! A *structural* problem makes a request meaningless whatever is published (an operation names a
//! document Observation that isn't there), so no draft is stored. A *finding* depends on the
//! published state (the Observation already exists, the baseline moved on); findings are advisory,
//! and publication repeats the checks.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::compiler::CompiledObservation;
use super::model::{
    DraftChange, DraftFinding, DraftOperation, DraftVersion, ObservationState, Target,
};
use super::request::{CreateDraftRequest, RequestOperation};

/// At most this many Observations in a scope.
pub const MAX_OBSERVATIONS: usize = 10_000;
/// At most this many versions offered for one Observation.
pub const MAX_VERSIONS: usize = 4;
/// A description is at most this many bytes of UTF-8.
pub const MAX_DESCRIPTION_BYTES: usize = 1024;
const LOGICAL_ID_MAX: usize = 255;

/// Overlay IDs a preview writes start with this.
pub const PREVIEW_OVERLAY_PREFIX: &str = "preview-";
/// Observation IDs a preview writes start with this.
pub const PREVIEW_OBSERVATION_PREFIX: &str = "observation_preview.";

fn problem(code: &str, message: impl Into<String>, observation_id: Option<&str>) -> DraftFinding {
    DraftFinding::new(code, message, observation_id)
}

fn description_problem(text: Option<&str>, observation_id: &str) -> Option<DraftFinding> {
    let text = text?;
    if text.contains('\0') {
        return Some(problem(
            "invalid_description",
            "A description can't contain U+0000.",
            Some(observation_id),
        ));
    }
    if text.len() > MAX_DESCRIPTION_BYTES {
        return Some(problem(
            "description_too_long",
            format!("A description is at most {MAX_DESCRIPTION_BYTES} bytes of UTF-8."),
            Some(observation_id),
        ));
    }
    None
}

/// Counts in ID order, as the hosted API lists repeats.
fn counted<'a>(ids: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for id in ids {
        *counts.entry(id).or_insert(0) += 1;
    }
    counts
}

/// Problems that make the request meaningless whatever is published. Empty when well formed.
pub fn structural_problems(
    request: &CreateDraftRequest,
    document: &[CompiledObservation],
) -> Vec<DraftFinding> {
    let mut problems = Vec::new();
    let overlay = matches!(request.target, Target::Overlay(_));
    if !request.dependencies.is_empty() && !overlay {
        problems.push(problem(
            "overlay_required",
            "Baseline dependencies belong to an overlay draft.",
            None,
        ));
    }
    for (id, count) in counted(
        request
            .dependencies
            .iter()
            .map(|d| d.observation_id.as_str()),
    ) {
        if count > 1 {
            problems.push(problem(
                "duplicate_dependency",
                "Name each baseline dependency once.",
                Some(id),
            ));
        }
    }
    let observation_ops: Vec<&RequestOperation> = request
        .operations
        .iter()
        .filter(|op| !op.is_lifecycle())
        .collect();
    let lifecycle: Vec<&RequestOperation> = request
        .operations
        .iter()
        .filter(|op| op.is_lifecycle())
        .collect();
    let ending = lifecycle
        .iter()
        .any(|op| matches!(op, RequestOperation::EndOverlay));
    if lifecycle.len() > 1 || (ending && request.operations.len() != 1) {
        problems.push(problem(
            "invalid_overlay_operations",
            "Use one expiry edit, or endOverlay alone.",
            None,
        ));
    }
    if !overlay && (request.completion.is_some() || !lifecycle.is_empty()) {
        problems.push(problem(
            "overlay_required",
            "Completion and overlay lifecycle operations need an overlay target.",
            None,
        ));
    }
    if overlay {
        if request.expected_target_revision == 0 && request.completion.is_none() {
            problems.push(problem(
                "expiry_required",
                "A new overlay needs completion.",
                None,
            ));
        }
        if request.expected_target_revision != 0 && request.completion.is_some() {
            problems.push(problem(
                "use_expiry_operation",
                "Change an existing deadline with setOverlayExpiry.",
                None,
            ));
        }
        if request.completion.is_some() && !lifecycle.is_empty() {
            problems.push(problem(
                "invalid_overlay_operations",
                "A new overlay cannot also edit or end its lifetime.",
                None,
            ));
        }
    }
    for (id, count) in counted(observation_ops.iter().filter_map(|op| op.observation_id())) {
        if count > 1 {
            problems.push(problem(
                "duplicate_operation",
                "A draft has at most one operation per observation.",
                Some(id),
            ));
        }
    }

    let mut by_id: HashMap<&str, &CompiledObservation> = HashMap::new();
    for observation in document {
        by_id.insert(observation.id.as_str(), observation);
    }
    if by_id.len() != document.len() {
        problems.push(problem(
            "duplicate_document_observation",
            "The document repeats an observation ID.",
            None,
        ));
    }
    let mut used: HashSet<&str> = HashSet::new();
    for operation in &observation_ops {
        let Some(id) = operation.observation_id() else {
            continue;
        };
        let takes_versions = matches!(
            operation,
            RequestOperation::AddObservation { .. }
                | RequestOperation::SetVersions { .. }
                | RequestOperation::PrependVersions { .. }
        );
        if takes_versions {
            let source = by_id.get(id);
            let add = matches!(operation, RequestOperation::AddObservation { .. });
            let listed = if add {
                None
            } else {
                operation.definition_ids()
            };
            if source.is_some() {
                used.insert(id);
            }
            match (source, listed) {
                (None, None) => problems.push(problem(
                    "missing_versions",
                    if add {
                        "The document has no observation with this ID."
                    } else {
                        "The document has no observation with this ID, and no definitionIds were given."
                    },
                    Some(id),
                )),
                (Some(_), Some(_)) => problems.push(problem(
                    "ambiguous_versions",
                    "Give the versions in the document or as definitionIds, not both.",
                    Some(id),
                )),
                (None, Some(listed)) => {
                    if listed.iter().collect::<HashSet<_>>().len() != listed.len() {
                        problems.push(problem(
                            "duplicate_version",
                            "A version list names a definition twice.",
                            Some(id),
                        ));
                    }
                }
                (Some(_), None) => {}
            }
        }
        if let RequestOperation::SetDescription { description, .. } = operation {
            problems.extend(description_problem(Some(description), id));
        }
    }

    let kinds: HashMap<&str, &'static str> = observation_ops
        .iter()
        .filter_map(|op| Some((op.observation_id()?, op.kind())))
        .collect();
    for observation in document {
        let id = observation.id.as_str();
        if !used.contains(id) {
            problems.push(problem(
                "unused_document_observation",
                "No addObservation, setVersions or prependVersions operation takes this observation.",
                Some(id),
            ));
            continue;
        }
        if id.chars().count() > LOGICAL_ID_MAX || id.contains('\0') {
            problems.push(problem(
                "invalid_observation_id",
                "An observation ID is at most 255 characters.",
                Some(id),
            ));
        }
        if kinds.get(id) != Some(&"addObservation") && !observation.enabled {
            problems.push(problem(
                "use_stop_operation",
                "setVersions and prependVersions take only versions; stop an observation with stopObservation.",
                Some(id),
            ));
        }
        problems.extend(description_problem(Some(&observation.description), id));
        for version in &observation.versions {
            problems.extend(description_problem(version.description.as_deref(), id));
        }
        if observation.versions.iter().any(|v| v.retire_at.is_some()) {
            problems.push(problem(
                "retirement_unavailable",
                "Scheduled retirement (retire_at) isn't available yet.",
                Some(id),
            ));
        }
        let digests: HashSet<&str> = observation
            .versions
            .iter()
            .map(|v| v.content_digest.as_str())
            .collect();
        if digests.len() != observation.versions.len() {
            problems.push(problem(
                "duplicate_version",
                "A version list holds the same definition twice.",
                Some(id),
            ));
        }
    }
    problems
}

/// Whether a draft writes a preview's reserved IDs. Ending a preview overlay early is not a write.
pub fn is_reserved(
    target_overlay_id: Option<&str>,
    observation_ids: &[&str],
    kinds: &[&str],
) -> bool {
    if target_overlay_id
        .unwrap_or("")
        .starts_with(PREVIEW_OVERLAY_PREFIX)
    {
        return kinds.is_empty()
            || kinds.iter().any(|kind| *kind != "endOverlay")
            || !observation_ids.is_empty();
    }
    observation_ids
        .iter()
        .any(|id| id.starts_with(PREVIEW_OBSERVATION_PREFIX))
}

/// The draft's operations as it stores them: versions by definition ID, sorted by Observation ID
/// (the lifecycle operations first).
///
/// `definition_ids` maps each document version's content digest to the ID stored for it. A version
/// given by `definitionIds` keeps its owner's description, falling back to the reviewed baseline
/// only when the owner does not yet offer that definition.
pub fn stored_operations(
    request: &CreateDraftRequest,
    document: &[CompiledObservation],
    definition_ids: &HashMap<String, String>,
    published: &BTreeMap<String, ObservationState>,
    baseline: Option<&BTreeMap<String, ObservationState>>,
) -> Vec<DraftOperation> {
    let by_id: HashMap<&str, &CompiledObservation> =
        document.iter().map(|o| (o.id.as_str(), o)).collect();
    let from_document = |id: &str| -> Vec<DraftVersion> {
        by_id.get(id).map_or_else(Vec::new, |observation| {
            observation
                .versions
                .iter()
                .map(|version| DraftVersion {
                    definition_id: definition_ids
                        .get(&version.content_digest)
                        .cloned()
                        .unwrap_or_default(),
                    description: version.description.clone(),
                })
                .collect()
        })
    };
    let from_ids = |id: &str, listed: &[String]| -> Vec<DraftVersion> {
        let mut described: HashMap<String, Option<String>> = HashMap::new();
        if let Some(fallback) = baseline.and_then(|b| b.get(id)) {
            for version in &fallback.versions {
                described.insert(version.definition_id.clone(), version.description.clone());
            }
        }
        if let Some(current) = published.get(id) {
            for version in &current.versions {
                described.insert(version.definition_id.clone(), version.description.clone());
            }
        }
        listed
            .iter()
            .map(|did| DraftVersion {
                definition_id: did.clone(),
                description: described.get(did).cloned().flatten(),
            })
            .collect()
    };
    let mut operations: Vec<&RequestOperation> = request.operations.iter().collect();
    operations.sort_by(|a, b| {
        a.observation_id()
            .unwrap_or("")
            .cmp(b.observation_id().unwrap_or(""))
    });
    operations
        .into_iter()
        .map(|operation| match operation {
            RequestOperation::SetOverlayExpiry { completion } => DraftOperation::SetOverlayExpiry {
                completion: completion.clone(),
            },
            RequestOperation::EndOverlay => DraftOperation::EndOverlay,
            RequestOperation::AddObservation { observation_id } => {
                let source = by_id.get(observation_id.as_str());
                DraftOperation::AddObservation {
                    observation_id: observation_id.clone(),
                    description: source.map(|s| s.description.clone()).unwrap_or_default(),
                    enabled: source.is_none_or(|s| s.enabled),
                    versions: from_document(observation_id),
                }
            }
            RequestOperation::SetVersions {
                observation_id,
                definition_ids: listed,
            }
            | RequestOperation::PrependVersions {
                observation_id,
                definition_ids: listed,
            } => {
                let versions = match listed {
                    None => from_document(observation_id),
                    Some(listed) => from_ids(observation_id, listed),
                };
                if matches!(operation, RequestOperation::SetVersions { .. }) {
                    DraftOperation::SetVersions {
                        observation_id: observation_id.clone(),
                        versions,
                    }
                } else {
                    DraftOperation::PrependVersions {
                        observation_id: observation_id.clone(),
                        versions,
                    }
                }
            }
            RequestOperation::SetDescription {
                observation_id,
                description,
            } => DraftOperation::SetDescription {
                observation_id: observation_id.clone(),
                description: description.clone(),
            },
            RequestOperation::RemoveObservation { observation_id } => {
                DraftOperation::RemoveObservation {
                    observation_id: observation_id.clone(),
                }
            }
            RequestOperation::StopObservation { observation_id } => {
                DraftOperation::StopObservation {
                    observation_id: observation_id.clone(),
                }
            }
            RequestOperation::RestoreObservation { observation_id } => {
                DraftOperation::RestoreObservation {
                    observation_id: observation_id.clone(),
                }
            }
        })
        .collect()
}

fn version_findings(after: &ObservationState, observation_id: &str) -> Vec<DraftFinding> {
    let ids: Vec<&str> = after
        .versions
        .iter()
        .map(|v| v.definition_id.as_str())
        .collect();
    let mut found = Vec::new();
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        found.push(problem(
            "duplicate_version",
            "The version list would offer the same definition twice.",
            Some(observation_id),
        ));
    }
    if ids.len() > MAX_VERSIONS {
        found.push(problem(
            "too_many_versions",
            format!("An observation offers at most {MAX_VERSIONS} versions."),
            Some(observation_id),
        ));
    }
    found
}

/// One operation's effect on the published Observation, and what stops it applying. An operation
/// that can't apply leaves the Observation as it was, with a finding saying why.
pub fn apply_operation(
    operation: &DraftOperation,
    before: Option<&ObservationState>,
) -> (Option<ObservationState>, Vec<DraftFinding>) {
    let id = operation.observation_id().unwrap_or("");
    if let DraftOperation::AddObservation {
        description,
        enabled,
        versions,
        ..
    } = operation
    {
        if let Some(before) = before {
            return (
                Some(before.clone()),
                vec![problem(
                    "observation_exists",
                    "The observation is already published.",
                    Some(id),
                )],
            );
        }
        let after = ObservationState {
            enabled: *enabled,
            description: description.clone(),
            versions: versions.clone(),
        };
        let found = version_findings(&after, id);
        return (Some(after), found);
    }
    let Some(before) = before else {
        return (
            None,
            vec![problem(
                "observation_not_found",
                "No published observation has this ID.",
                Some(id),
            )],
        );
    };
    match operation {
        DraftOperation::SetVersions { versions, .. } => {
            let after = ObservationState {
                versions: versions.clone(),
                ..before.clone()
            };
            let found = version_findings(&after, id);
            (Some(after), found)
        }
        DraftOperation::PrependVersions { versions, .. } => {
            let mut all = versions.clone();
            all.extend(before.versions.iter().cloned());
            let after = ObservationState {
                versions: all,
                ..before.clone()
            };
            let found = version_findings(&after, id);
            (Some(after), found)
        }
        DraftOperation::SetDescription { description, .. } => (
            Some(ObservationState {
                description: description.clone(),
                ..before.clone()
            }),
            Vec::new(),
        ),
        DraftOperation::RemoveObservation { .. } => (None, Vec::new()),
        DraftOperation::StopObservation { .. } => {
            let found = if before.enabled {
                Vec::new()
            } else {
                vec![problem(
                    "already_stopped",
                    "The observation is already stopped.",
                    Some(id),
                )]
            };
            (
                Some(ObservationState {
                    enabled: false,
                    ..before.clone()
                }),
                found,
            )
        }
        _ => {
            let found = if before.enabled {
                vec![problem(
                    "not_stopped",
                    "The observation isn't stopped.",
                    Some(id),
                )]
            } else {
                Vec::new()
            };
            (
                Some(ObservationState {
                    enabled: true,
                    ..before.clone()
                }),
                found,
            )
        }
    }
}

/// Before and after for each Observation operation, against the published Observations.
pub fn changes(
    operations: &[DraftOperation],
    published: &BTreeMap<String, ObservationState>,
) -> Vec<DraftChange> {
    operations
        .iter()
        .filter(|op| !op.is_lifecycle())
        .map(|operation| {
            let id = operation.observation_id().unwrap_or("").to_owned();
            let before = published.get(&id).cloned();
            let (after, findings) = apply_operation(operation, before.as_ref());
            DraftChange {
                observation_id: id,
                operation: operation.kind().to_owned(),
                before,
                after,
                findings,
            }
        })
        .collect()
}
