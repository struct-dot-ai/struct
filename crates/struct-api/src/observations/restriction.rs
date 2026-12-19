//! Limits a caller that embeds this crate may put on a publisher it vouches for, besides its key's
//! ([`Restriction`]), and the review such a caller may create a draft for ([`DraftReview`]). No
//! route sets either.
//!
//! - [`Restriction::OwnAdditions`]: the publisher publishes only drafts it created whose every
//!   operation adds a new Observation to the baseline, and none that adds back an Observation the
//!   scope's history removed.
//! - [`Restriction::Reviewed`]: the publisher publishes only its own drafts created for review, and
//!   changes only capture that an actor of its own kind published first ([`require_first_publishers`]).
//!   The drafts a preview's start and stop create for it are created for its review.
//!
//! The refusals keep the hosted API's codes and words, but one: a change to capture another kind of
//! actor published first is refused `observation_approval_required` in this crate's words.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Value};

use super::configuration::{self, Configuration, Projection};
use super::drafts::PREVIEW_OVERLAY_PREFIX;
use super::encoding::python_repr;
use super::error::{draft_not_found, Failure, ObservationError};
use super::model::{DraftOperation, DraftRow, DraftVersion, MembershipRow, ObservationActor};
use super::publication::{operations_of, pinned, store_failure};
use super::store::{CaptureOrigin, ObservationTx};

/// The review a draft is created for. Its validation keeps the review's pin, which a publication
/// honours ([`super::publication`]): `agentReview`, holding the scope's incarnation and the
/// configuration's next deadline, both read in the draft's own transaction, and who asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftReview {
    /// Who asked for the review (`requesterUserId`), if anyone.
    pub requester: Option<String>,
}

impl DraftReview {
    /// The pin a draft created for this review keeps: the scope's `incarnation` and the
    /// configuration's next deadline (`valid_until`), as the draft's transaction read them.
    pub(super) fn pin(&self, incarnation: &str, valid_until: Option<String>) -> Value {
        json!({
            "scopeIncarnation": incarnation,
            "validUntil": valid_until,
            "requesterUserId": self.requester,
        })
    }
}

/// A limit on a publisher, besides its key's, that a caller embedding this crate puts on a
/// publisher it vouches for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restriction {
    /// It publishes only drafts it created that add new Observations to the baseline: no overlay,
    /// no dependencies or deadline, and at least one operation, each `addObservation`. That is
    /// checked once before any lock or receipt lookup, a draft being immutable. Under the scope's
    /// lock, after the receipt lookup, none of the IDs it adds may have been removed from the scope.
    OwnAdditions,
    /// It publishes only its own drafts created for review, and a draft on a preview's overlay only
    /// through a preview. That is checked after the caller is checked again, under every lock and
    /// before the receipt lookup. Under the scope's lock, after the review's pin, every lifetime,
    /// membership and overlay its draft changes must have been published first by an actor of its
    /// kind ([`require_first_publishers`]), and it adds back nothing the scope's history removed.
    /// The caller is checked again just before the revision is taken. The drafts a preview's start
    /// and stop create for it are created for this review.
    Reviewed(DraftReview),
}

impl Restriction {
    /// The review the drafts it creates are created for.
    pub fn review(&self) -> Option<&DraftReview> {
        match self {
            Restriction::Reviewed(review) => Some(review),
            Restriction::OwnAdditions => None,
        }
    }
}

/// Python's truth value of a JSON value: `null`, `false`, zero, `""`, `[]` and `{}` are false.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// [`Restriction::OwnAdditions`], before any lock: the draft is `publisher`'s own, and only adds
/// new Observations to the baseline.
pub(super) fn require_own_additions(
    draft: &DraftRow,
    publisher: &ObservationActor,
) -> Result<(), Failure> {
    let reason = if !ObservationActor::same_actor(draft.creator().as_ref(), publisher) {
        "the draft was not created by this agent"
    } else if draft.target_kind != "baseline" || draft.target_overlay_id.is_some() {
        "the draft targets an overlay"
    } else if truthy(&draft.dependencies) || draft.completion.as_ref().is_some_and(truthy) {
        "the draft carries overlay dependencies or an expiry"
    } else {
        let operations = operations_of(draft)?;
        if !operations.is_empty()
            && operations
                .iter()
                .all(|op| matches!(op, DraftOperation::AddObservation { .. }))
        {
            return Ok(());
        }
        "the draft does something other than add new observations"
    };
    Err(ObservationError::new(
        403,
        "agent_additions_only",
        format!("Struct's agents can only add new baseline observations: {reason}."),
    )
    .into())
}

/// [`Restriction::OwnAdditions`], under the scope's lock: no Observation the draft adds was removed
/// from the scope before. The first in the draft's order that was is named.
pub(super) async fn require_not_removed(
    tx: &mut dyn ObservationTx,
    draft: &DraftRow,
    operations: &[DraftOperation],
) -> Result<(), Failure> {
    let added = additions(operations);
    if added.is_empty() {
        return Ok(());
    }
    let removed = tx
        .removed_observation_ids(&draft.scope_id, &added)
        .await
        .map_err(store_failure)?;
    match added.iter().find(|id| removed.contains(*id)) {
        Some(id) => Err(ObservationError::new(
            409,
            "observation_removed",
            format!(
                "A publication removed observation {} from this scope. An agent can't add it back.",
                python_repr(id)
            ),
        )
        .into()),
        None => Ok(()),
    }
}

fn additions(operations: &[DraftOperation]) -> Vec<String> {
    operations
        .iter()
        .filter_map(|op| match op {
            DraftOperation::AddObservation { observation_id, .. } => Some(observation_id.clone()),
            _ => None,
        })
        .collect()
}

/// [`Restriction::Reviewed`], under every lock after the caller is checked again: the draft is
/// `publisher`'s own and was created for review, and it targets a preview's overlay only when a
/// preview publishes it (`previewing`).
pub(super) fn require_own_review(
    draft: Option<&DraftRow>,
    publisher: &ObservationActor,
    previewing: bool,
) -> Result<(), Failure> {
    let draft = draft.ok_or_else(draft_not_found)?;
    if !pinned(draft) || !ObservationActor::same_actor(draft.creator().as_ref(), publisher) {
        return Err(ObservationError::new(
            403,
            "observation_agent_forbidden",
            "An agent can publish only its own scoped draft.",
        )
        .into());
    }
    if !previewing
        && draft
            .target_overlay_id
            .as_deref()
            .unwrap_or_default()
            .starts_with(PREVIEW_OVERLAY_PREFIX)
    {
        return Err(ObservationError::new(
            422,
            "reserved_id",
            "Use the preview tools to change a preview.",
        )
        .into());
    }
    Ok(())
}

/// Whether `origin`, an actor that published something first, is of `publisher`'s kind: the same
/// kind, every field that names the publisher set (an agent's type and ID), and with `channel` on
/// the publisher's channel. Which actor of the kind it was does not matter.
fn of_kind(origin: &ObservationActor, publisher: &ObservationActor, channel: bool) -> bool {
    fn named(field: &Option<String>) -> bool {
        field.as_deref().is_some_and(|text| !text.is_empty())
    }
    origin.kind == publisher.kind
        && (!channel || origin.channel == publisher.channel)
        && [
            (&origin.user_id, &publisher.user_id),
            (&origin.client_id, &publisher.client_id),
            (&origin.credential_id, &publisher.credential_id),
            (&origin.agent_type, &publisher.agent_type),
            (&origin.agent_id, &publisher.agent_id),
        ]
        .iter()
        .all(|(origin, publisher)| !named(publisher) || named(origin))
}

/// [`Restriction::Reviewed`], under the scope's lock, in the configuration `state` the projection
/// `projected` was made from: what the draft changes was published first by an actor of
/// `publisher`'s kind.
///
/// An overlay it changes must have been created by one. The lifetimes and memberships it affects
/// are those it stops, restores, removes or describes, those whose ordered prefix of versions its
/// version changes alter (and the baseline's under an overlay that gains versions), and those of an
/// overlay it ends or whose deadline it moves (the baseline's too when the deadline moves later).
/// The first change of each lifetime must be the addition of a publication by such an actor, and the
/// first change that lists each membership a publication of such an actor's draft offering that
/// definition to the same owner. Otherwise it is refused 403 `observation_approval_required`: a
/// person must publish the same draft. Then none of the Observations it adds may have been removed
/// from the scope before (409 `observation_removed`, naming the least such ID).
pub(super) async fn require_first_publishers(
    tx: &mut dyn ObservationTx,
    draft: &DraftRow,
    operations: &[DraftOperation],
    state: &Configuration,
    projected: &Projection,
    publisher: &ObservationActor,
) -> Result<(), Failure> {
    let approval_required = || -> Failure {
        ObservationError::new(
            403,
            "observation_approval_required",
            format!(
                "Review draft {} and publish that exact draft with a current key that may publish Observations.",
                draft.id
            ),
        )
        .into()
    };
    let scope_id = draft.scope_id.as_str();
    let overlay_id = draft.target_overlay_id.as_deref();
    let previous = projected.overlay_before.as_ref();
    if let Some(previous) = previous {
        let origin = tx
            .overlay_creator(scope_id, &previous.overlay_id)
            .await
            .map_err(store_failure)?
            .and_then(|(stored, legacy)| {
                ObservationActor::loaded(stored.as_ref(), legacy.as_deref())
            });
        if !origin.is_some_and(|origin| of_kind(&origin, publisher, false)) {
            return Err(approval_required());
        }
    }

    let baseline = match overlay_id {
        Some(_) => state.owned(None),
        None => BTreeMap::new(),
    };
    let before = state.owned(overlay_id);
    let incarnations: HashMap<&str, &str> = state
        .rows
        .observations
        .iter()
        .map(|row| (row.logical_id.as_str(), row.incarnation.as_str()))
        .collect();
    let mut offered: HashMap<&str, Vec<&MembershipRow>> = HashMap::new();
    for row in state.offered() {
        offered
            .entry(row.logical_id.as_str())
            .or_default()
            .push(row);
    }
    let mut affected = Affected::default();
    let lifetime = |affected: &mut Affected, id: &str| {
        if let Some(incarnation) = incarnations.get(id) {
            affected
                .lifetimes
                .insert(id.to_owned(), (*incarnation).to_owned());
        }
    };
    let protect_baseline = |affected: &mut Affected, id: &str| {
        if baseline.contains_key(id) {
            lifetime(affected, id);
            for row in offered.get(id).into_iter().flatten() {
                if row.overlay_id.is_none() {
                    affected.tokens.insert(row.token.clone(), id.to_owned());
                }
            }
        }
    };

    if let (Some(previous), Some(overlay)) = (previous, projected.overlay_after.as_ref()) {
        if overlay.ended_at.is_some() || overlay.expiry_generation != previous.expiry_generation {
            for id in before.keys() {
                if !baseline.contains_key(id) {
                    lifetime(&mut affected, id);
                }
            }
            for row in &state.rows.memberships {
                if row.overlay_id.as_deref() == overlay_id {
                    affected
                        .tokens
                        .insert(row.token.clone(), row.logical_id.clone());
                }
            }
            if overlay.ended_at.is_none() && overlay.expires_at > previous.expires_at {
                for (id, item) in &before {
                    if !item.versions.is_empty() {
                        protect_baseline(&mut affected, id);
                    }
                }
            }
        }
    }

    let mut added = BTreeSet::new();
    for operation in configuration::observation_operations(operations) {
        let Some(id) = operation.observation_id() else {
            continue;
        };
        match &operation {
            DraftOperation::AddObservation { .. } => {
                added.insert(id.to_owned());
                continue;
            }
            _ if overlay_id.is_none() || !baseline.contains_key(id) => lifetime(&mut affected, id),
            _ => {}
        }
        match &operation {
            DraftOperation::StopObservation { .. }
            | DraftOperation::RestoreObservation { .. }
            | DraftOperation::RemoveObservation { .. } => {
                for row in offered.get(id).into_iter().flatten() {
                    if overlay_id.is_none() || row.overlay_id.as_deref() == overlay_id {
                        affected.tokens.insert(row.token.clone(), id.to_owned());
                    }
                }
            }
            DraftOperation::SetVersions { .. } | DraftOperation::PrependVersions { .. } => {
                let old = before
                    .get(id)
                    .map_or(&[][..], |item| item.versions.as_slice());
                let new = projected
                    .owned
                    .get(id)
                    .map_or(&[][..], |item| item.versions.as_slice());
                if old == new {
                    continue;
                }
                if overlay_id.is_some() && !new.is_empty() {
                    protect_baseline(&mut affected, id);
                }
                for row in offered.get(id).into_iter().flatten() {
                    if row.overlay_id.as_deref() == overlay_id
                        && changed_version(&row.definition_id, old, new)
                    {
                        affected.tokens.insert(row.token.clone(), id.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    if !first_published_by_kind(tx, scope_id, &affected, publisher).await? {
        return Err(approval_required());
    }
    if added.is_empty() {
        return Ok(());
    }
    let added: Vec<String> = added.into_iter().collect();
    let removed = tx
        .removed_observation_ids(scope_id, &added)
        .await
        .map_err(store_failure)?;
    match removed.iter().min() {
        Some(id) => Err(ObservationError::new(
            409,
            "observation_removed",
            format!(
                "An agent cannot add back previously removed Observation {}.",
                python_repr(id)
            ),
        )
        .into()),
        None => Ok(()),
    }
}

/// What a draft affects: lifetimes (Observation ID to incarnation) and memberships (token to its
/// Observation's ID).
#[derive(Default)]
struct Affected {
    lifetimes: BTreeMap<String, String>,
    tokens: BTreeMap<String, String>,
}

/// Whether changing the versions from `before` to `after` changes which version can take precedence
/// over `definition_id`'s: the ordered prefix up to it changed, or it is in only one of them.
fn changed_version(definition_id: &str, before: &[DraftVersion], after: &[DraftVersion]) -> bool {
    let at = |versions: &[DraftVersion]| {
        versions
            .iter()
            .position(|version| version.definition_id == definition_id)
    };
    match (at(before), at(after)) {
        (Some(old), Some(new)) => before[..=old] != after[..=new],
        _ => true,
    }
}

/// A field of a JSON object as Python's `dict.get` reads it: missing and null are both `None`.
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|found| !found.is_null())
}

/// Whether every affected lifetime and membership was first published by an actor of
/// `publisher`'s kind: the lifetime's first change is in such a publication, whose draft adds the
/// Observation; the membership's first change is in such a publication, whose draft offers the
/// membership's definition for the Observation to the owner the membership names.
async fn first_published_by_kind(
    tx: &mut dyn ObservationTx,
    scope_id: &str,
    affected: &Affected,
    publisher: &ObservationActor,
) -> Result<bool, Failure> {
    let by_kind = |origin: &CaptureOrigin| {
        ObservationActor::loaded(origin.publisher.as_ref(), origin.published_by.as_deref())
            .is_some_and(|actor| of_kind(&actor, publisher, true))
    };
    let drafted = |origin: &CaptureOrigin, kinds: &[&str], definition: Option<Option<&Value>>| {
        origin
            .operations
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|op| {
                op.get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kinds.contains(&kind))
                    && op.get("observationId").and_then(Value::as_str)
                        == Some(origin.observation_id.as_str())
                    && definition.is_none_or(|definition| {
                        op.get("versions")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .any(|version| field(version, "definitionId") == definition)
                    })
            })
    };
    if !affected.lifetimes.is_empty() {
        let origins = tx
            .lifetime_origins(scope_id, &affected.lifetimes)
            .await
            .map_err(store_failure)?;
        let found: BTreeMap<String, String> = origins
            .iter()
            .map(|origin| {
                (
                    origin.observation_id.clone(),
                    origin.incarnation.clone().unwrap_or_default(),
                )
            })
            .collect();
        if found != affected.lifetimes
            || origins
                .iter()
                .any(|origin| !by_kind(origin) || !drafted(origin, &["addObservation"], None))
        {
            return Ok(false);
        }
    }
    if !affected.tokens.is_empty() {
        let origins = tx
            .membership_origins(scope_id, &affected.tokens)
            .await
            .map_err(store_failure)?;
        let mut found = BTreeMap::new();
        for origin in &origins {
            let Some(token) = origin
                .membership
                .as_ref()
                .and_then(|member| member.get("token"))
                .and_then(Value::as_str)
            else {
                return Ok(false);
            };
            found.insert(token.to_owned(), origin.observation_id.clone());
        }
        if found != affected.tokens {
            return Ok(false);
        }
        for origin in &origins {
            let member = origin.membership.as_ref().unwrap_or(&Value::Null);
            let owner = match &origin.target_overlay_id {
                None => json!({"kind": "baseline"}),
                Some(id) => json!({"kind": "overlay", "overlayId": id}),
            };
            if !by_kind(origin)
                || field(member, "owner") != Some(&owner)
                || !drafted(
                    origin,
                    &["addObservation", "prependVersions", "setVersions"],
                    Some(field(member, "definitionId")),
                )
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
