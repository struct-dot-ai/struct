//! Publication: one atomic commit of a draft, after fresh checks under the scope's lock.
//!
//! Stored definitions are prepared with the compiler in bounded batches outside every lock. The
//! final transaction locks the scope, rechecks the calling key, rereads the whole configuration,
//! and checks the combined configuration and the encodings' 64-bit IDs. It writes the new state,
//! the history that rebuilds it, and the build work for its configuration; a retry of the same
//! draft returns the original receipt.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::compiler::{self, ConfigurationCheck, PreparedPublicationDefinition};
use super::configuration::{self, Configuration, Projection};
use super::drafts;
use super::encoding::{encoding_ids, MetricNotEncodable, NotEncodable, TooManyFields, MAX_FIELDS};
use super::error::{draft_not_found, scope_not_found, Failure, ObservationError};
use super::model::{
    DraftOperation, DraftRow, MembershipRow, ObservationActor, ObservationPublication,
    ObservationPublicationStatus, ObservationRow, ObservationState, OverlayRow, PublicationRow,
    ScopeRow,
};
use super::restriction::{self, Restriction};
use super::service::{
    check_api_key_draft_operations, draft_archive_version, read_configuration, record_change,
    require_archive_version, ConfigurationReadError, Observations,
};
use super::store::{MembershipEntry, ObservationTx, ObservationUpdate, OverlayAdvance, StoreError};

const PREPARE_BATCH: usize = 64;
/// What publication still accepts while Observations are withheld: what only removes capture.
pub const ALLOWED_WHILE_OFF: [&str; 3] = ["stopObservation", "removeObservation", "endOverlay"];

/// Who publishes.
#[derive(Debug, Clone)]
pub struct Publisher {
    /// The key that called, as the receipt names it.
    pub actor: ObservationActor,
    pub key_id: String,
    /// The rules for API keys apply, as opposed to the administrator key's: it publishes only its
    /// own add-only drafts and changes only overlays it published, found by its actor
    /// ([`ObservationActor::same_actor`]).
    pub api_key: bool,
    /// A limit a caller embedding this crate puts on a publisher it vouches for
    /// ([`Restriction`]); the routes never set one.
    pub restriction: Option<Restriction>,
}

pub(super) fn busy() -> ObservationError {
    ObservationError::new(
        503,
        "publication_busy",
        "Publication is busy. Retry the same draft.",
    )
}

pub(super) fn forbidden() -> ObservationError {
    ObservationError::new(
        403,
        "publication_forbidden",
        "Publishing needs a current key that may publish Observations.",
    )
}

/// Where a draft's validation holds the review it was created for: `{"scopeIncarnation",
/// "validUntil", ...}`, the scope's incarnation it was reviewed in and the review's deadline, if it
/// has one. A draft created for a [`restriction::DraftReview`] keeps one, and so may a draft another
/// writer of the store made; a publication honours either.
pub(super) const REVIEW_PIN: &str = "agentReview";

pub(super) fn pinned(draft: &DraftRow) -> bool {
    draft.validation.get(REVIEW_PIN).is_some()
}

/// Who publishes a draft pinned to a review: a person, or an MCP client acting for one, which a
/// dashboard also takes for its person.
const REVIEW_PUBLISHERS: [&str; 2] = ["person", "mcp_client"];

/// Only a person, or an MCP client acting for one, publishes a draft pinned to a review: any other
/// caller is refused as one that may not publish it, before a receipt of it is looked up.
fn require_person_for_review(
    publisher: &Publisher,
    draft: Option<&DraftRow>,
) -> Result<(), ObservationError> {
    if !REVIEW_PUBLISHERS.contains(&publisher.actor.kind.as_str()) && draft.is_some_and(pinned) {
        return Err(forbidden());
    }
    Ok(())
}

/// What a publisher may publish, checked under every lock after the caller and before the receipt
/// lookup: a publisher restricted to its reviews only its own reviewed drafts
/// ([`Restriction::Reviewed`]), and any other a pinned draft only as a person or an MCP client
/// acting for one.
fn require_publishable(
    publisher: &Publisher,
    draft: Option<&DraftRow>,
    previewing: bool,
) -> Result<(), Failure> {
    match &publisher.restriction {
        Some(Restriction::Reviewed(_)) => {
            restriction::require_own_review(draft, &publisher.actor, previewing)
        }
        _ => Ok(require_person_for_review(publisher, draft)?),
    }
}

/// A draft pinned to a review publishes only while the review still describes the scope: the
/// scope is the incarnation it was reviewed in, its head is the revision the draft was validated
/// against, and the review's deadline, if it has one, is later than `now`.
pub(super) fn require_current_review(
    draft: &DraftRow,
    scope: &ScopeRow,
    head_revision: i64,
    now: DateTime<Utc>,
) -> Result<(), ObservationError> {
    let Some(pin) = draft.validation.get(REVIEW_PIN) else {
        return Ok(());
    };
    let before_deadline = match pin.get("validUntil") {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => DateTime::parse_from_rfc3339(text)
            .is_ok_and(|deadline| deadline.with_timezone(&Utc) > now),
        Some(_) => false,
    };
    if pin.get("scopeIncarnation").and_then(Value::as_str) == Some(scope.incarnation.as_str())
        && draft
            .validation
            .get("validatedAgainstRevision")
            .and_then(Value::as_i64)
            == Some(head_revision)
        && before_deadline
    {
        return Ok(());
    }
    Err(ObservationError::new(
        409,
        "agent_review_stale",
        "The reviewed configuration changed. Create and review a new draft.",
    ))
}

/// What a preview's start checks under the scope's lock, in its publication's final transaction.
/// Only a preview brings one, and only with one does a draft that writes a preview's reserved IDs
/// publish.
#[async_trait::async_trait]
pub trait PreviewRule: Send + Sync {
    /// Runs after the switch is read. `Ok(false)` when the scope now offers definitions the
    /// preview has not prepared: the publication stops without writing anything, for the preview
    /// to prepare them outside every lock and try again.
    async fn check(&self, tx: &mut dyn ObservationTx) -> Result<bool, Failure>;
}

pub(crate) fn turned_off() -> ObservationError {
    ObservationError::new(
        409,
        "observations_turned_off",
        "Observations are turned off. Only stopping or removing an observation, or ending an overlay, can be \
         published until an administrator turns them on.",
    )
}

fn encoding_collision() -> ObservationError {
    ObservationError::new(
        409,
        "encoding_id_collision",
        "A definition in this draft has an encoding whose 64-bit ID another stored encoding already has. \
         Change the definition, for example its event name, and create a new draft.",
    )
}

/// Why publication stops early: an answer for the caller, or the original receipt of a draft that
/// was already published.
enum Stop {
    Failure(Failure),
    AlreadyPublished(Box<ObservationPublication>),
    /// A preview's rule found definitions it has not prepared.
    Unprepared,
}

impl From<Failure> for Stop {
    fn from(failure: Failure) -> Self {
        Stop::Failure(failure)
    }
}

impl From<ObservationError> for Stop {
    fn from(error: ObservationError) -> Self {
        Stop::Failure(error.into())
    }
}

impl From<ConfigurationReadError> for Stop {
    fn from(error: ConfigurationReadError) -> Self {
        Stop::Failure(match error {
            ConfigurationReadError::Store(error) => store_failure(error),
            other => other.into(),
        })
    }
}

/// What a publication's final transaction committed.
struct Committed {
    publication: ObservationPublication,
    /// The scope as its lock read it.
    scope: ScopeRow,
    /// The scope as written, when the publication reopened it.
    reopened: Option<ScopeRow>,
}

/// The audit record of a scope a publication reopened, once the publication has committed.
fn record_reopen(scope: &ScopeRow, actor: &ObservationActor) {
    tracing::info!(
        target: "struct_api::audit",
        action = "reopened",
        scope_id = %scope.id,
        service_name = %scope.service,
        environment = %scope.environment,
        head_revision = scope.head_revision,
        archive_version = scope.archive_version,
        actor = %actor.stored(),
        "observation scope archive"
    );
}

pub(crate) fn store_failure(error: StoreError) -> Failure {
    match error {
        StoreError::LockTimeout => busy().into(),
        other => {
            tracing::error!(error = %other, "Observation publication storage failed");
            ObservationError::new(
                503,
                "configuration_store_unavailable",
                "Struct could not commit this publication. Retry the same draft.",
            )
            .into()
        }
    }
}

pub(super) fn operations_of(draft: &DraftRow) -> Result<Vec<DraftOperation>, Failure> {
    draft.operations().ok_or_else(|| {
        tracing::error!(draft_id = %draft.id, "a stored draft's operations can't be read");
        Failure::Observation(ObservationError::new(
            500,
            "draft_unreadable",
            "A stored draft can't be read back.",
        ))
    })
}

/// The definitions a draft offers: the only ones whose encodings a publication can add.
fn listed_definitions(operations: &[DraftOperation]) -> BTreeSet<String> {
    operations
        .iter()
        .flat_map(|op| op.versions().iter().map(|v| v.definition_id.clone()))
        .collect()
}

fn activating_definitions<'a>(
    operations: &[DraftOperation],
    projected: &Projection,
    prepared: &'a HashMap<String, PreparedPublicationDefinition>,
) -> impl Iterator<Item = &'a PreparedPublicationDefinition> {
    let mut activating = listed_definitions(operations);
    for operation in operations {
        if let DraftOperation::RestoreObservation { observation_id } = operation {
            if let Some(restored) = projected.effective.get(observation_id) {
                activating.extend(restored.versions.iter().map(|v| v.definition_id.clone()));
            }
        }
    }
    if let (Some(before), Some(after)) = (&projected.overlay_before, &projected.overlay_after) {
        if after.ended_at.is_none() && after.expires_at > before.expires_at {
            activating.extend(
                projected
                    .owned
                    .values()
                    .flat_map(|item| item.versions.iter().map(|v| v.definition_id.clone())),
            );
        }
    }
    activating.into_iter().filter_map(|id| prepared.get(&id))
}

fn project(
    draft: &DraftRow,
    operations: &[DraftOperation],
    state: &Configuration,
) -> Result<Projection, ObservationError> {
    let projected = configuration::project(
        state,
        operations,
        draft.target_overlay_id.as_deref(),
        draft.expected_target_revision,
        draft.completion().as_ref(),
        &draft.dependencies(),
    );
    if projected.findings.is_empty() {
        return Ok(projected);
    }
    const CONFLICTS: [&str; 5] = [
        "target_revision_stale",
        "baseline_dependency_stale",
        "overlay_ended",
        "overlay_expired",
        "overlay_reserved",
    ];
    let conflict = projected
        .findings
        .iter()
        .find(|f| CONFLICTS.contains(&f.code.as_str()));
    Err(ObservationError::new(
        if conflict.is_some() { 409 } else { 422 },
        conflict.map_or("publication_invalid", |f| f.code.as_str()),
        "Review the current diff and create a new draft.",
    )
    .with_problems(projected.findings))
}

impl Observations {
    /// Commit a draft once. A retry rechecks the caller and returns the original receipt.
    pub async fn publish(
        &self,
        publisher: &Publisher,
        draft_id: &str,
    ) -> Result<ObservationPublication, Failure> {
        self.publish_checked(publisher, draft_id, None)
            .await?
            .ok_or_else(|| busy().into())
    }

    /// [`Self::publish`], with a preview's `rule` checked under the scope's lock. `Ok(None)` when
    /// the rule found definitions it has not prepared, and nothing was written.
    pub(crate) async fn publish_checked(
        &self,
        publisher: &Publisher,
        draft_id: &str,
        rule: Option<&dyn PreviewRule>,
    ) -> Result<Option<ObservationPublication>, Failure> {
        let permit = match self.publications.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => tokio::time::timeout(
                self.config.publication_wait,
                self.publications.clone().acquire_owned(),
            )
            .await
            .map_err(|_| busy())?
            .map_err(|_| busy())?,
        };
        if publisher.api_key || publisher.restriction == Some(Restriction::OwnAdditions) {
            self.check_draft_rule(publisher, draft_id).await?;
        }
        let result = self.attempt_publish(publisher, draft_id, rule).await;
        drop(permit);
        let Some(result) = result? else {
            return Ok(None);
        };
        // Only committed publications (including retries) get here. A failed wake cannot undo
        // the receipt; the sweep builds what was missed.
        if self.config.build_in_background {
            self.wake_builder();
        }
        Ok(Some(result))
    }

    /// Refuse a draft an API key, or a publisher restricted to its own additions, may never
    /// publish, before any lock or receipt lookup: the receipt of someone else's publication of it
    /// must not be handed over.
    async fn check_draft_rule(&self, publisher: &Publisher, draft_id: &str) -> Result<(), Failure> {
        let unavailable = |error: StoreError| {
            tracing::error!(%error, "Observation draft read failed before publication");
            Failure::Observation(ObservationError::new(
                503,
                "configuration_store_unavailable",
                "Struct could not read this draft. Retry the same draft.",
            ))
        };
        let mut tx = self.store.begin().await.map_err(unavailable)?;
        let draft = tx.draft(draft_id).await.map_err(unavailable)?;
        drop(tx);
        let draft = draft.ok_or_else(draft_not_found)?;
        if publisher.restriction == Some(Restriction::OwnAdditions) {
            restriction::require_own_additions(&draft, &publisher.actor)?;
        }
        if !publisher.api_key {
            return Ok(());
        }
        if !ObservationActor::same_actor(draft.creator().as_ref(), &publisher.actor) {
            return Err(ObservationError::new(
                403,
                "api_key_observation_draft_not_permitted",
                "An API key can only publish drafts it created.",
            )
            .into());
        }
        let operations = operations_of(&draft)?;
        let kinds: Vec<&str> = operations.iter().map(DraftOperation::kind).collect();
        check_api_key_draft_operations(&kinds, draft.target_kind == "overlay")?;
        Ok(())
    }

    async fn attempt_publish(
        &self,
        publisher: &Publisher,
        draft_id: &str,
        rule: Option<&dyn PreviewRule>,
    ) -> Result<Option<ObservationPublication>, Failure> {
        match self.publish_once(publisher, draft_id, rule).await {
            Ok(result) => Ok(Some(result)),
            Err(Stop::AlreadyPublished(result)) => Ok(Some(*result)),
            Err(Stop::Unprepared) => Ok(None),
            Err(Stop::Failure(Failure::Observation(error))) => {
                // Another caller may have published this very draft while this one prepared
                // outside the locks: its receipt answers, after the caller is checked again.
                match self
                    .original_receipt(publisher, draft_id, rule.is_some())
                    .await
                {
                    Ok(Some(original)) => Ok(Some(original)),
                    Ok(None) => Err(error.into()),
                    Err(failure) => Err(failure),
                }
            }
            Err(Stop::Failure(other)) => Err(other),
        }
    }

    async fn original_receipt(
        &self,
        publisher: &Publisher,
        draft_id: &str,
        previewing: bool,
    ) -> Result<Option<ObservationPublication>, Failure> {
        let mut tx = self.store.begin().await.map_err(store_failure)?;
        tx.set_lock_timeout(self.config.lock_timeout_ms)
            .await
            .map_err(store_failure)?;
        self.authorize(tx.as_mut(), publisher).await?;
        let draft = tx.draft(draft_id).await.map_err(store_failure)?;
        require_publishable(publisher, draft.as_ref(), previewing)?;
        let original = tx
            .publication_for_draft(draft_id)
            .await
            .map_err(store_failure)?;
        tx.commit().await.map_err(store_failure)?;
        Ok(original.as_ref().map(ObservationPublication::view))
    }

    /// The calling key still exists and may publish, read under the transaction's lock.
    async fn authorize(
        &self,
        tx: &mut dyn ObservationTx,
        publisher: &Publisher,
    ) -> Result<(), Failure> {
        let now = tx.now().await.map_err(store_failure)?;
        if tx
            .key_permits(&publisher.key_id, "observations:publish", now)
            .await
            .map_err(store_failure)?
        {
            Ok(())
        } else {
            Err(forbidden().into())
        }
    }

    async fn publish_once(
        &self,
        publisher: &Publisher,
        draft_id: &str,
        rule: Option<&dyn PreviewRule>,
    ) -> Result<ObservationPublication, Stop> {
        let lock_timeout = self.config.lock_timeout_ms;
        let draft = {
            let mut tx = self.store.begin().await.map_err(store_failure)?;
            tx.set_lock_timeout(lock_timeout)
                .await
                .map_err(store_failure)?;
            self.authorize(tx.as_mut(), publisher).await?;
            let draft = tx.draft(draft_id).await.map_err(store_failure)?;
            require_publishable(publisher, draft.as_ref(), rule.is_some())?;
            if let Some(original) = tx
                .publication_for_draft(draft_id)
                .await
                .map_err(store_failure)?
            {
                return Err(Stop::AlreadyPublished(Box::new(
                    ObservationPublication::view(&original),
                )));
            }
            let draft = draft.ok_or_else(draft_not_found)?;
            tx.commit().await.map_err(store_failure)?;
            draft
        };
        let operations = operations_of(&draft)?;
        let named: Vec<&str> = operations
            .iter()
            .filter_map(DraftOperation::observation_id)
            .collect();
        let kinds: Vec<&str> = operations.iter().map(DraftOperation::kind).collect();
        // A preview's counting draft is stored before its publication's checks: one left by a
        // refused start publishes only through a preview, which brings its rule.
        if rule.is_none() && drafts::is_reserved(draft.target_overlay_id.as_deref(), &named, &kinds)
        {
            return Err(ObservationError::new(
                422,
                "reserved_id",
                "This draft writes a preview's reserved IDs, so only the preview that created it can publish it. \
                 Start a new preview instead.",
            )
            .into());
        }
        let archive_version = draft_archive_version(&draft.validation);
        let listed = listed_definitions(&operations);
        let mut prepared: HashMap<String, PreparedPublicationDefinition> = HashMap::new();
        // The encodings of each definition this draft offers, checked for a 64-bit ID collision
        // under the lock.
        let mut encodings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // Other overlays may commit while definitions are prepared: reuse what is prepared, and
        // prepare newly offered definitions outside every lock.
        for _ in 0..3 {
            let state = {
                let mut tx = self.store.begin().await.map_err(store_failure)?;
                tx.set_lock_timeout(lock_timeout)
                    .await
                    .map_err(store_failure)?;
                let state = read_configuration(
                    tx.as_mut(),
                    &draft.scope_id,
                    draft.target_overlay_id.as_deref(),
                )
                .await?;
                tx.commit().await.map_err(store_failure)?;
                state
            };
            require_archive_version(archive_version, state.archive_version)?;
            let projected = project(&draft, &operations, &state)?;
            let ids: Vec<String> = projected
                .effective
                .values()
                .flat_map(|item| item.versions.iter().map(|v| v.definition_id.clone()))
                .filter(|id| !prepared.contains_key(id))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for batch in ids.chunks(PREPARE_BATCH) {
                let rows = {
                    let mut tx = self.store.begin().await.map_err(store_failure)?;
                    let rows = tx.definitions(batch).await.map_err(store_failure)?;
                    tx.commit().await.map_err(store_failure)?;
                    rows
                };
                if rows.len() != batch.len() {
                    return Err(ObservationError::new(
                        422,
                        "definition_not_found",
                        "A referenced definition is unavailable.",
                    )
                    .into());
                }
                let texts: Vec<(String, String)> = rows
                    .iter()
                    .map(|row| (row.id.clone(), row.artifact_json.clone()))
                    .collect();
                let to_prepare = texts.clone();
                let outcome = self
                    .bounded(move || {
                        to_prepare
                            .into_iter()
                            .map(|(id, text)| compiler::prepare(&text).map(|p| (id, p)))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .await?;
                match outcome {
                    Ok(found) => prepared.extend(found),
                    Err(diagnostics) => {
                        return Err(ObservationError::new(
                            422,
                            "definition_validation_failed",
                            "A stored definition does not pass the current compiler policy.",
                        )
                        .with_diagnostics(diagnostics)
                        .into())
                    }
                }
                let offered: Vec<(String, String)> = texts
                    .into_iter()
                    .filter(|(id, _)| listed.contains(id))
                    .collect();
                if !offered.is_empty() {
                    match self.bounded(move || encoding_ids(&offered)).await? {
                        Ok(found) => encodings.extend(found),
                        Err(NotEncodable::Metric(MetricNotEncodable {
                            definition_id,
                            output_id,
                            reason,
                        })) => {
                            return Err(ObservationError::new(
                                422,
                                "metric_not_encodable",
                                format!(
                                    "Definition {definition_id}: metric output {output_id} cannot be sent: {reason}."
                                ),
                            )
                            .into())
                        }
                        Err(NotEncodable::TooManyFields(TooManyFields {
                            definition_id,
                            output_id,
                            fields,
                        })) => {
                            return Err(ObservationError::new(
                                422,
                                "too_many_fields",
                                format!(
                                    "Definition {definition_id}: output {output_id} has {fields} fields; \
                                     Struct stores at most {MAX_FIELDS} fields in one event or span. \
                                     Emit fewer captured attributes."
                                ),
                            )
                            .into())
                        }
                    }
                }
            }
            match self
                .commit(publisher, &draft, &operations, &prepared, &encodings, rule)
                .await
            {
                Ok(Some(Committed {
                    publication: result,
                    scope,
                    reopened,
                })) => {
                    record_change(
                        if !operations.is_empty()
                            && operations
                                .iter()
                                .all(|op| ALLOWED_WHILE_OFF.contains(&op.kind()))
                        {
                            "stopped"
                        } else {
                            "published"
                        },
                        &draft,
                        &scope,
                        &publisher.actor,
                        Some(result.publication_revision),
                    );
                    if let Some(reopened) = &reopened {
                        record_reopen(reopened, &publisher.actor);
                    }
                    tracing::info!(
                        target: "struct_api::observations",
                        scope_id = %result.scope_id,
                        publication_id = %result.id,
                        revision = result.publication_revision,
                        "observation publication committed"
                    );
                    return Ok(result);
                }
                // A definition offered now was not prepared yet: prepare it outside the lock.
                Ok(None) => continue,
                Err(stop) => return Err(stop),
            }
        }
        Err(busy().into())
    }

    fn require_ruby_preview(
        &self,
        publisher: &Publisher,
        scope: &ScopeRow,
        operations: &[DraftOperation],
        state: &Configuration,
        projected: &Projection,
        prepared: &HashMap<String, PreparedPublicationDefinition>,
    ) -> Result<(), ObservationError> {
        if !prepared
            .values()
            .any(|entry| entry.ruby_gem_sha256.is_some())
        {
            return Ok(());
        }
        let after = projected.overlay_after.as_ref();
        let target = after.map(|overlay| overlay.overlay_id.as_str());
        let extending =
            projected
                .overlay_before
                .as_ref()
                .zip(after)
                .is_some_and(|(before, after)| {
                    after.ended_at.is_none() && after.expires_at > before.expires_at
                });
        let restoring: BTreeSet<&str> = operations
            .iter()
            .filter_map(|operation| match operation {
                DraftOperation::RestoreObservation { observation_id }
                    if projected.effective.contains_key(observation_id) =>
                {
                    Some(observation_id.as_str())
                }
                _ => None,
            })
            .collect();
        let listed = operations.iter().flat_map(|operation| operation.versions());
        let owned = projected
            .owned
            .iter()
            .filter(|(id, _)| extending || restoring.contains(id.as_str()))
            .flat_map(|(_, observation)| &observation.versions);
        let other_owners = (!restoring.is_empty())
            .then(|| state.offered())
            .into_iter()
            .flatten()
            .filter(|row| {
                row.overlay_id.as_deref() != target && restoring.contains(row.logical_id.as_str())
            })
            .map(|row| (row.overlay_id.as_deref(), &row.definition_id));
        let offers: Vec<_> = listed
            .chain(owned)
            .map(|version| (target, &version.definition_id))
            .chain(other_owners)
            .filter_map(|(owner, id)| {
                prepared[id]
                    .ruby_gem_sha256
                    .as_deref()
                    .map(|digest| (owner, digest))
            })
            .collect();
        if offers.is_empty() {
            return Ok(());
        }
        let Some(rule) = self
            .config
            .ruby_preview_for(&scope.service, &scope.environment)
        else {
            return Err(ObservationError::new(
                403,
                "ruby_preview_not_enrolled",
                "Ruby Observations are not enabled for this scope.",
            ));
        };
        if publisher.actor.kind != "person" {
            return Err(ObservationError::new(
                403,
                "ruby_preview_person_required",
                "A person must publish Ruby Observations.",
            ));
        }
        let mut expiring = state.active_ids();
        if let Some(after) = after {
            expiring.remove(after.overlay_id.as_str());
            if after.ended_at.is_none() && after.expires_at > state.now {
                expiring.insert(after.overlay_id.as_str());
            }
        }
        if offers
            .iter()
            .any(|(owner, _)| owner.is_none_or(|id| !expiring.contains(id)))
        {
            return Err(ObservationError::new(
                422,
                "ruby_preview_expiry_required",
                "Publish Ruby Observations in an expiring overlay.",
            ));
        }
        if offers.iter().any(|(_, digest)| *digest != rule.gem_sha256) {
            return Err(ObservationError::new(
                422,
                "ruby_preview_gem_mismatch",
                "The Ruby definition does not prove the approved gem.",
            ));
        }
        Ok(())
    }

    fn require_prepared_runtimes(
        &self,
        publisher: &Publisher,
        scope: &ScopeRow,
        operations: &[DraftOperation],
        projected: &Projection,
        prepared: &HashMap<String, PreparedPublicationDefinition>,
        server_preview: bool,
    ) -> Result<(), ObservationError> {
        let mut go = Vec::new();
        for entry in activating_definitions(operations, projected, prepared) {
            if entry.is_rust {
                return Err(ObservationError::new(
                    403,
                    "rust_not_enrolled",
                    "Rust Observations are not enabled for this scope.",
                ));
            }
            if let Some(definition) = &entry.go {
                go.push(definition);
            }
        }
        if go.is_empty() {
            return Ok(());
        }
        let Some(rule) = self
            .config
            .go_prepared
            .as_ref()
            .filter(|rule| rule.allows_scope(scope))
        else {
            return Err(ObservationError::new(
                403,
                "go_not_enrolled",
                "Go Observations are not enabled for this scope.",
            ));
        };
        if publisher.actor.kind != "person" {
            return Err(ObservationError::new(
                403,
                "go_person_required",
                "A current member must publish Go Observations using their own write login.",
            ));
        }
        let mut counting = false;
        for entry in go {
            if !rule.allows_entry(entry) {
                return Err(ObservationError::new(
                    422,
                    "go_prepared_entry_mismatch",
                    "The Go definition must match the enrolled build's prepared entry.",
                ));
            }
            counting |= entry.counting;
        }
        if counting
            && !(server_preview
                && projected.overlay_before.is_none()
                && projected.overlay_after.as_ref().is_some_and(|overlay| {
                    overlay.ended_at.is_none()
                        && overlay
                            .overlay_id
                            .starts_with(drafts::PREVIEW_OVERLAY_PREFIX)
                }))
        {
            return Err(ObservationError::new(
                422,
                "go_preview_required",
                "Only a server-created expiring preview can publish a Go counter.",
            ));
        }
        Ok(())
    }

    /// The final transaction. `Ok(None)` when the configuration now offers a definition that was
    /// not prepared.
    async fn commit(
        &self,
        publisher: &Publisher,
        draft: &DraftRow,
        operations: &[DraftOperation],
        prepared: &HashMap<String, PreparedPublicationDefinition>,
        encodings: &BTreeMap<String, Vec<String>>,
        rule: Option<&dyn PreviewRule>,
    ) -> Result<Option<Committed>, Stop> {
        let mut tx = self.store.begin().await.map_err(store_failure)?;
        tx.set_lock_timeout(self.config.lock_timeout_ms)
            .await
            .map_err(store_failure)?;
        let scope = tx
            .lock_scope(&draft.scope_id)
            .await
            .map_err(store_failure)?;
        self.authorize(tx.as_mut(), publisher).await?;
        require_publishable(publisher, Some(draft), rule.is_some())?;
        if let Some(original) = tx
            .publication_for_draft(&draft.id)
            .await
            .map_err(store_failure)?
        {
            return Err(Stop::AlreadyPublished(Box::new(
                ObservationPublication::view(&original),
            )));
        }
        let scope = scope.ok_or_else(scope_not_found)?;
        require_archive_version(
            draft_archive_version(&draft.validation),
            scope.archive_version,
        )?;
        // Read under the publication's lock, so a change that withholds Observations either
        // committed first and refuses this, or waits for it.
        let off = tx.withheld(true).await.map_err(store_failure)?;
        if off {
            let allowed = !operations.is_empty()
                && operations
                    .iter()
                    .all(|op| ALLOWED_WHILE_OFF.contains(&op.kind()));
            tracing::info!(
                target: "struct_api::observations",
                scope_id = %draft.scope_id,
                allowed,
                "publication while Observations are turned off"
            );
            if !allowed {
                return Err(turned_off().into());
            }
        }
        if publisher.api_key {
            // An API key changes or ends only an overlay it published.
            if let (Some(overlay_id), true) = (
                &draft.target_overlay_id,
                draft.expected_target_revision != 0,
            ) {
                let creator = tx
                    .overlay_creator(&draft.scope_id, overlay_id)
                    .await
                    .map_err(store_failure)?;
                let creator = creator.and_then(|(stored, legacy)| {
                    ObservationActor::loaded(stored.as_ref(), legacy.as_deref())
                });
                if !ObservationActor::same_actor(creator.as_ref(), &publisher.actor) {
                    return Err(ObservationError::new(
                        403,
                        "api_key_observation_overlay_not_permitted",
                        "An API key can only change or end an overlay it published.",
                    )
                    .into());
                }
            }
        }
        if publisher.restriction == Some(Restriction::OwnAdditions) {
            restriction::require_not_removed(tx.as_mut(), draft, operations).await?;
        }
        if let Some(rule) = rule {
            if !rule.check(tx.as_mut()).await? {
                return Err(Stop::Unprepared);
            }
        }
        let state = read_configuration(
            tx.as_mut(),
            &draft.scope_id,
            draft.target_overlay_id.as_deref(),
        )
        .await?;
        require_current_review(draft, &scope, state.head_revision, state.now)?;
        let projected = project(draft, operations, &state)?;
        let reviewed = matches!(publisher.restriction, Some(Restriction::Reviewed(_)));
        if reviewed && rule.is_none() {
            restriction::require_first_publishers(
                tx.as_mut(),
                draft,
                operations,
                &state,
                &projected,
                &publisher.actor,
            )
            .await?;
        }
        if projected.effective.values().any(|item| {
            item.versions
                .iter()
                .any(|v| !prepared.contains_key(&v.definition_id))
        }) {
            return Ok(None);
        }
        self.require_ruby_preview(publisher, &scope, operations, &state, &projected, prepared)?;
        self.require_prepared_runtimes(
            publisher,
            &scope,
            operations,
            &projected,
            prepared,
            rule.is_some(),
        )?;
        let mut check = ConfigurationCheck::default();
        for (id, observation) in &projected.effective {
            // Identical definitions under two owners are two offers; the check needs each once.
            let mut seen = BTreeSet::new();
            let definitions: Vec<&sil_core::PreparedDefinition> = observation
                .versions
                .iter()
                .filter(|v| seen.insert(v.definition_id.clone()))
                .filter_map(|v| prepared.get(&v.definition_id).map(|entry| &entry.signature))
                .collect();
            if let Err(diagnostics) = check.check(id, observation.enabled, &definitions) {
                return Err(ObservationError::new(
                    422,
                    "configuration_conflict",
                    "The combined configuration is invalid.",
                )
                .with_diagnostics(diagnostics)
                .into());
            }
        }
        // The typed Observation tables name an encoding by its ID's first 8 bytes.
        let offered: Vec<String> = projected
            .effective
            .values()
            .flat_map(|item| item.versions.iter())
            .flat_map(|v| {
                encodings
                    .get(&v.definition_id)
                    .into_iter()
                    .flatten()
                    .cloned()
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !offered.is_empty()
            && !tx
                .encoding_key_collisions(&offered)
                .await
                .map_err(store_failure)?
                .is_empty()
        {
            return Err(encoding_collision().into());
        }
        if pinned(draft) {
            let now = tx.now().await.map_err(store_failure)?;
            require_current_review(draft, &scope, state.head_revision, now)?;
        }
        if reviewed {
            self.authorize(tx.as_mut(), publisher).await?;
            require_publishable(publisher, Some(draft), rule.is_some())?;
        }
        let revision = tx
            .allocate_revision(&scope.id)
            .await
            .map_err(store_failure)?;
        let overlay = projected.overlay_after.clone();
        let target_revision = match &overlay {
            None => tx
                .advance_baseline(&scope.id, draft.expected_target_revision)
                .await
                .map_err(store_failure)?
                .ok_or_else(|| {
                    ObservationError::new(409, "target_revision_stale", "The baseline changed.")
                })?,
            Some(overlay) => {
                self.write_overlay(tx.as_mut(), draft, &projected, rule.is_some())
                    .await?;
                overlay.revision
            }
        };
        let mut obs_ops = configuration::observation_operations(operations);
        if overlay.as_ref().is_some_and(|o| o.ended_at.is_some()) {
            obs_ops = state
                .owned(draft.target_overlay_id.as_deref())
                .keys()
                .map(|id| DraftOperation::RemoveObservation {
                    observation_id: id.clone(),
                })
                .collect();
        }
        let offered_rows: Vec<MembershipRow> = state.offered().into_iter().cloned().collect();
        let mut records = write_changes(
            tx.as_mut(),
            draft,
            &obs_ops,
            &state.rows.observations,
            &offered_rows,
            &projected.owned,
            target_revision,
            draft.target_overlay_id.as_deref(),
        )
        .await?;
        if let Some(overlay) = &overlay {
            let record = if overlay.ended_at.is_some() {
                json!({"kind": "removeOverlay", "overlayId": overlay.overlay_id})
            } else {
                let mut record = json!({
                    "kind": "overlay",
                    "overlayId": overlay.overlay_id,
                    "revision": overlay.revision,
                    "expiresAt": crate::time::format_datetime(&overlay.expires_at),
                    "expiryGeneration": overlay.expiry_generation,
                });
                if let Some(ended) = overlay.ended_at {
                    record["endedAt"] = Value::String(crate::time::format_datetime(&ended));
                }
                record
            };
            records.insert(0, record);
        }
        // A publication into an archived scope reopens it, in this transaction: the archive time
        // is cleared before the publication's row and the archive version moves on after it, so a
        // database that refuses a publication into an archived scope, or from a draft of another
        // archive version, accepts this one. Other drafts made while it was archived go stale.
        let reopening = scope.archived_at.is_some();
        if reopening {
            tx.reopen_scope(&scope.id).await.map_err(store_failure)?;
        }
        let (publication, created) = tx
            .record_publication(PublicationRow {
                id: uuid::Uuid::new_v4().to_string(),
                scope_id: scope.id.clone(),
                draft_id: draft.id.clone(),
                revision,
                target_revision,
                expires_at: overlay.as_ref().map(|o| o.expires_at),
                published_by: publisher.actor.legacy_name(),
                publisher: Some(publisher.actor.stored()),
                created_at: state.now,
            })
            .await
            .map_err(store_failure)?;
        if !created {
            return Err(Stop::AlreadyPublished(Box::new(
                ObservationPublication::view(&publication),
            )));
        }
        if revision == 1 {
            tx.append_history(&scope.id, "checkpoint", 0, &[])
                .await
                .map_err(store_failure)?;
        }
        tx.append_history(&scope.id, "change", revision, &records)
            .await
            .map_err(store_failure)?;
        tx.enqueue_outbox(&publication, &uuid::Uuid::new_v4().to_string())
            .await
            .map_err(store_failure)?;
        let reopened = if reopening {
            Some(
                tx.advance_archive_version(&scope.id)
                    .await
                    .map_err(store_failure)?,
            )
        } else {
            None
        };
        tx.commit().await.map_err(store_failure)?;
        Ok(Some(Committed {
            publication: ObservationPublication::view(&publication),
            scope,
            reopened,
        }))
    }

    /// `preview`: the overlay is a preview's, created with its preview ID.
    async fn write_overlay(
        &self,
        tx: &mut dyn ObservationTx,
        draft: &DraftRow,
        projected: &Projection,
        preview: bool,
    ) -> Result<(), Stop> {
        let Some(overlay) = &projected.overlay_after else {
            return Ok(());
        };
        let now = tx.now().await.map_err(store_failure)?;
        if overlay.ended_at.is_none() && overlay.expires_at <= now {
            return Err(ObservationError::new(
                409,
                "overlay_expired",
                "The deadline passed before publication.",
            )
            .into());
        }
        match &projected.overlay_before {
            None => {
                let created = tx
                    .create_overlay(OverlayRow {
                        scope_id: draft.scope_id.clone(),
                        overlay_id: overlay.overlay_id.clone(),
                        revision: 1,
                        expires_at: overlay.expires_at,
                        expiry_generation: 1,
                        ended_at: None,
                        preview_id: preview.then(|| overlay.overlay_id.clone()),
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(store_failure)?;
                if !created {
                    return Err(ObservationError::new(
                        409,
                        "target_revision_stale",
                        "The overlay ID has already been used.",
                    )
                    .into());
                }
            }
            Some(before) => {
                let changed = overlay.expiry_generation != before.expiry_generation;
                let updated = tx
                    .advance_overlay(
                        &draft.scope_id,
                        &overlay.overlay_id,
                        OverlayAdvance {
                            expected_revision: draft.expected_target_revision,
                            expires_at: changed.then_some(overlay.expires_at),
                            end: overlay.ended_at.is_some(),
                            end_after_expiry: before.preview_id.is_none(),
                        },
                    )
                    .await
                    .map_err(store_failure)?;
                if updated.is_none() {
                    return Err(ObservationError::new(
                        409,
                        "overlay_expired",
                        "The overlay ended or expired before publication.",
                    )
                    .into());
                }
            }
        }
        if overlay.ended_at.is_some() {
            tx.release_overlay_reservations(&draft.scope_id, &overlay.overlay_id)
                .await
                .map_err(store_failure)?;
        } else {
            let reserved: BTreeSet<&str> = projected
                .changes
                .iter()
                .filter(|c| c.operation == "addObservation" || c.operation == "prependVersions")
                .map(|c| c.observation_id.as_str())
                .collect();
            for id in reserved {
                if !tx
                    .reserve_observation(&draft.scope_id, id, &overlay.overlay_id)
                    .await
                    .map_err(store_failure)?
                {
                    return Err(ObservationError::new(
                        409,
                        "overlay_reserved",
                        "Another active overlay owns the observation.",
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// A publication's receipt and whether its configuration is built.
    pub async fn get_publication(
        &self,
        scope_id: &str,
        revision: i64,
    ) -> Result<ObservationPublicationStatus, Failure> {
        let mut tx = self.store.begin().await?;
        let row = tx.publication(scope_id, revision).await?;
        let Some(row) = row else {
            return Err(ObservationError::new(
                404,
                "publication_not_found",
                "No publication has this revision in this scope.",
            )
            .into());
        };
        let artifact_id = tx.full_artifact_id(scope_id, revision).await?;
        tx.commit().await?;
        Ok(ObservationPublicationStatus {
            publication: ObservationPublication::view(&row),
            delivery_status: if artifact_id.is_some() {
                "ready"
            } else {
                "preparing"
            },
            artifact_id,
        })
    }
}

fn locked_changed(what: &str) -> Stop {
    // These writes run under the scope lock; a miss means the lock did not hold.
    Stop::Failure(store_failure(StoreError::Failed(format!(
        "locked observation {what}"
    ))))
}

/// Apply one publication's Observation operations, returning the history records that rebuild them.
#[allow(clippy::too_many_arguments)]
async fn write_changes(
    tx: &mut dyn ObservationTx,
    draft: &DraftRow,
    operations: &[DraftOperation],
    observations: &[ObservationRow],
    memberships: &[MembershipRow],
    candidate: &BTreeMap<String, ObservationState>,
    baseline: i64,
    overlay_id: Option<&str>,
) -> Result<Vec<Value>, Stop> {
    let scope_id = draft.scope_id.as_str();
    let old: HashMap<&str, &ObservationRow> = observations
        .iter()
        .map(|row| (row.logical_id.as_str(), row))
        .collect();
    let offered: HashMap<(&str, &str), &MembershipRow> = memberships
        .iter()
        .filter(|row| row.overlay_id.as_deref() == overlay_id)
        .map(|row| ((row.logical_id.as_str(), row.definition_id.as_str()), row))
        .collect();
    let mut other_members: HashMap<&str, Vec<&MembershipRow>> = HashMap::new();
    for row in memberships {
        if row.overlay_id.as_deref() != overlay_id {
            other_members
                .entry(row.logical_id.as_str())
                .or_default()
                .push(row);
        }
    }
    let mut records = Vec::new();
    for operation in operations {
        let id = operation.observation_id().unwrap_or("");
        let mut before: Option<ObservationRow> = old.get(id).map(|row| (*row).clone());
        let mut after: Option<ObservationState> = candidate.get(id).cloned();
        let overriding =
            overlay_id.is_some() && before.as_ref().is_some_and(|b| b.baseline_revision > 0);
        if operation.kind() == "addObservation" {
            // An expired additive row may remain; a new lifetime gets a fresh identity.
            let physical = tx
                .lock_observations(scope_id, &[id.to_owned()])
                .await
                .map_err(store_failure)?;
            if let Some(previous) = physical.first() {
                if previous.baseline_revision != 0 {
                    return Err(locked_changed("already in the baseline"));
                }
                tx.remove_observation(scope_id, id, &previous.incarnation)
                    .await
                    .map_err(store_failure)?;
            }
            before = None;
        }
        if after.is_none() {
            let Some(row) = &before else {
                return Err(locked_changed("disappeared"));
            };
            if overriding {
                // Ending or removing an override removes this owner's contribution only.
                tx.replace_memberships(scope_id, id, overlay_id, &[])
                    .await
                    .map_err(store_failure)?;
                tx.release_observation_reservation(scope_id, id)
                    .await
                    .map_err(store_failure)?;
                after = Some(ObservationState {
                    enabled: row.enabled,
                    description: row.description.clone(),
                    versions: Vec::new(),
                });
            } else {
                if !tx
                    .remove_observation(scope_id, id, &row.incarnation)
                    .await
                    .map_err(store_failure)?
                {
                    return Err(locked_changed("disappeared"));
                }
                tx.release_observation_reservation(scope_id, id)
                    .await
                    .map_err(store_failure)?;
                records.push(json!({"kind": "removeObservation", "observationId": id}));
                continue;
            }
        }
        let after = after.unwrap_or(ObservationState {
            enabled: true,
            description: String::new(),
            versions: Vec::new(),
        });
        let observation_revision = match overlay_id {
            None => baseline,
            Some(_) => before.as_ref().map_or(0, |b| b.baseline_revision),
        };
        let incarnation = before.as_ref().map_or_else(
            || format!("obs_inc_{}", uuid::Uuid::new_v4().simple()),
            |b| b.incarnation.clone(),
        );
        let stop_serial = before.as_ref().map_or(0, |b| b.stop_serial)
            + i64::from(operation.kind() == "stopObservation");
        match &before {
            None => {
                let added = tx
                    .add_observation(ObservationRow {
                        scope_id: scope_id.to_owned(),
                        logical_id: id.to_owned(),
                        incarnation: incarnation.clone(),
                        baseline_revision: observation_revision,
                        enabled: after.enabled,
                        stop_serial,
                        description: after.description.clone(),
                        created_at: draft.created_at,
                        updated_at: draft.created_at,
                    })
                    .await
                    .map_err(store_failure)?;
                if !added {
                    return Err(locked_changed("appeared"));
                }
            }
            Some(row) if !overriding => {
                let updated = tx
                    .update_observation(
                        scope_id,
                        id,
                        ObservationUpdate {
                            expected_incarnation: incarnation.clone(),
                            expected_baseline_revision: row.baseline_revision,
                            baseline_revision: observation_revision,
                            enabled: Some(after.enabled),
                            count_stop: operation.kind() == "stopObservation",
                            description: Some(after.description.clone()),
                        },
                    )
                    .await
                    .map_err(store_failure)?;
                if updated.is_none() {
                    return Err(locked_changed("changed"));
                }
            }
            Some(_) => {}
        }
        let entries: Vec<MembershipEntry> = after
            .versions
            .iter()
            .map(
                |version| match offered.get(&(id, version.definition_id.as_str())) {
                    Some(existing) => MembershipEntry {
                        token: existing.token.clone(),
                        definition_id: version.definition_id.clone(),
                        retirement_generation: existing.retirement_generation,
                        description: version.description.clone(),
                    },
                    None => MembershipEntry {
                        token: format!("mem_{}", uuid::Uuid::new_v4().simple()),
                        definition_id: version.definition_id.clone(),
                        retirement_generation: 0,
                        description: version.description.clone(),
                    },
                },
            )
            .collect();
        if matches!(
            operation.kind(),
            "addObservation" | "setVersions" | "prependVersions"
        ) {
            tx.replace_memberships(scope_id, id, overlay_id, &entries)
                .await
                .map_err(store_failure)?;
        }
        let own: Vec<Value> = entries
            .iter()
            .map(|entry| {
                membership_record(
                    &entry.token,
                    &entry.definition_id,
                    overlay_id,
                    entry.retirement_generation,
                    entry.description.as_deref(),
                )
            })
            .collect();
        let other: Vec<Value> = other_members
            .get(id)
            .into_iter()
            .flatten()
            .map(|m| {
                membership_record(
                    &m.token,
                    &m.definition_id,
                    m.overlay_id.as_deref(),
                    m.retirement_generation,
                    m.description.as_deref(),
                )
            })
            .collect();
        let combined: Vec<Value> = if overlay_id.is_none() {
            other.into_iter().chain(own).collect()
        } else {
            own.into_iter().chain(other).collect()
        };
        records.push(json!({
            "kind": "observation",
            "observationId": id,
            "incarnation": incarnation,
            "baselineRevision": observation_revision,
            "enabled": after.enabled,
            "stopSerial": stop_serial,
            "description": after.description,
            "memberships": combined,
        }));
    }
    Ok(records)
}

fn membership_record(
    token: &str,
    definition_id: &str,
    owner: Option<&str>,
    retirement_generation: i64,
    description: Option<&str>,
) -> Value {
    json!({
        "token": token,
        "definitionId": definition_id,
        "owner": match owner {
            None => json!({"kind": "baseline"}),
            Some(id) => json!({"kind": "overlay", "overlayId": id}),
        },
        "retirementGeneration": retirement_generation,
        "description": description,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::observations::go_publication::GoDefinition;
    use crate::observations::model::{DraftVersion, ObservationOverlay};
    use crate::observations::{request, MemoryObservations, ObservationsConfig};
    use crate::time::SystemClock;

    const DOCUMENT: &str = r#"{"version":"0.1.0","runtime":"python","observations":[{
        "id":"work","description":"An offered definition","enabled":false,"versions":[{
            "definition":{"target":{"module":"acme.jobs","symbol":"run"},
                "at":{"event":"enter"},"emit":{"event":{"name":"work.checked"}}}
        }]
    }]}"#;

    fn marked_go(artifact: &str) -> PreparedPublicationDefinition {
        let mut entry = compiler::prepare(artifact).unwrap();
        entry.go = Some(GoDefinition {
            package: "example.test/checkout".into(),
            function: "check".into(),
            captures: vec![],
            counting: false,
        });
        entry
    }

    #[tokio::test]
    async fn the_locked_commit_refuses_an_offered_go_definition_before_writing() {
        assert_locked_refusal(marked_go, "go_not_enrolled").await;
    }

    fn marked_rust(artifact: &str) -> PreparedPublicationDefinition {
        let mut entry = compiler::prepare(artifact).unwrap();
        entry.is_rust = true;
        entry
    }

    #[tokio::test]
    async fn the_locked_commit_refuses_an_offered_rust_definition_before_writing() {
        assert_locked_refusal(marked_rust, "rust_not_enrolled").await;
    }

    #[tokio::test]
    async fn the_locked_commit_refuses_an_offered_ruby_definition_before_writing() {
        assert_locked_refusal(
            |artifact| {
                let mut entry = compiler::prepare(artifact).unwrap();
                entry.ruby_gem_sha256 = Some("ab".repeat(32));
                entry
            },
            "ruby_preview_not_enrolled",
        )
        .await;
    }

    async fn assert_locked_refusal(mark: fn(&str) -> PreparedPublicationDefinition, code: &str) {
        let service = Observations::new(
            Arc::new(MemoryObservations::new(Arc::new(SystemClock))),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        );
        let actor = ObservationActor::key("admin");
        let publisher = Publisher {
            actor: actor.clone(),
            key_id: "admin".into(),
            api_key: false,
            restriction: None,
        };
        let request = request::create_draft(Some(&json!({
            "serviceName": "checkout", "environment": "test", "target": { "kind": "baseline" },
            "expectedTargetRevision": 0, "operations": [{ "kind": "addObservation", "observationId": "work" }],
            "document": DOCUMENT,
        })))
        .unwrap();
        let view = service.create_draft(&actor, &request).await.unwrap();
        let mut tx = service.store.begin().await.unwrap();
        let draft = tx.draft(&view.id).await.unwrap().unwrap();
        let ids = [view.definitions[0].definition_id.clone()];
        let definitions = tx.definitions(&ids).await.unwrap();
        tx.commit().await.unwrap();
        let entry = mark(&definitions[0].artifact_json);
        let refused = service
            .commit(
                &publisher,
                &draft,
                &operations_of(&draft).unwrap(),
                &HashMap::from([(ids[0].clone(), entry)]),
                &BTreeMap::new(),
                None,
            )
            .await;
        let Err(Stop::Failure(Failure::Observation(error))) = refused else {
            panic!("publication must refuse the prepared offer with {code}");
        };
        assert_eq!(error.status.as_u16(), 403);
        assert_eq!(error.code, code);
        let mut tx = service.store.begin().await.unwrap();
        assert_eq!(
            tx.lock_scope(&view.scope_id)
                .await
                .unwrap()
                .unwrap()
                .head_revision,
            0
        );
        assert!(tx.publication_for_draft(&view.id).await.unwrap().is_none());
        tx.commit().await.unwrap();
        assert!(!service.builder().build_next().await);
    }

    /// A clock that moves on by a second each time it is read.
    struct Ticking(std::sync::Mutex<DateTime<Utc>>);

    impl crate::time::Clock for Ticking {
        fn now(&self) -> DateTime<Utc> {
            let mut now = self.0.lock().unwrap();
            let read = *now;
            *now += chrono::Duration::seconds(1);
            read
        }
    }

    /// Ada, acting as `kind`.
    fn ada(kind: &str) -> ObservationActor {
        ObservationActor {
            kind: kind.into(),
            channel: "web".into(),
            user_id: Some("ada".into()),
            ..ObservationActor::default()
        }
    }

    /// `by`'s publication of a person's draft pinned to a review whose deadline is `deadline`, on a
    /// clock that moves on at every read: the answer, the service and the scope's ID.
    async fn publish_reviewed(
        by: ObservationActor,
        deadline: Option<DateTime<Utc>>,
    ) -> (
        Result<ObservationPublication, Failure>,
        Observations,
        String,
    ) {
        let start = "2026-12-03T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let service = Observations::new(
            Arc::new(MemoryObservations::new(Arc::new(Ticking(
                std::sync::Mutex::new(start),
            )))),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        );
        let request = request::create_draft(Some(&json!({
            "serviceName": "checkout", "environment": "test", "target": { "kind": "baseline" },
            "expectedTargetRevision": 0, "operations": [{ "kind": "addObservation", "observationId": "work" }],
            "document": DOCUMENT,
        })))
        .unwrap();
        let view = service
            .create_draft(&ada("person"), &request)
            .await
            .unwrap();
        let mut tx = service.store.begin().await.unwrap();
        let mut draft = tx.draft(&view.id).await.unwrap().unwrap();
        let scope = tx.scope(&view.scope_id).await.unwrap().unwrap();
        draft.validation[REVIEW_PIN] = json!({
            "scopeIncarnation": scope.incarnation,
            "validUntil": deadline.map(|at| at.to_rfc3339()),
        });
        let pinned = DraftRow {
            id: "pinned".into(),
            ..draft
        };
        tx.create_draft(pinned).await.unwrap();
        tx.commit().await.unwrap();
        let publisher = Publisher {
            actor: by,
            key_id: "session-ada".into(),
            api_key: false,
            restriction: None,
        };
        (
            service.publish(&publisher, "pinned").await,
            service,
            view.scope_id,
        )
    }

    /// Under the lock, a stale review answers before the configuration's checks, here a Rust offer
    /// they refuse (`rust_not_enrolled`).
    #[tokio::test]
    async fn the_locked_commit_refuses_a_stale_review_before_checking_the_configuration() {
        let service = Observations::new(
            Arc::new(MemoryObservations::new(Arc::new(SystemClock))),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        );
        let person = ObservationActor {
            kind: "person".into(),
            channel: "web".into(),
            user_id: Some("ada".into()),
            ..ObservationActor::default()
        };
        let request = request::create_draft(Some(&json!({
            "serviceName": "checkout", "environment": "test", "target": { "kind": "baseline" },
            "expectedTargetRevision": 0, "operations": [{ "kind": "addObservation", "observationId": "work" }],
            "document": DOCUMENT,
        })))
        .unwrap();
        let view = service.create_draft(&person, &request).await.unwrap();
        let mut tx = service.store.begin().await.unwrap();
        let mut draft = tx.draft(&view.id).await.unwrap().unwrap();
        draft.validation[REVIEW_PIN] = json!({"scopeIncarnation": "scope_inc_replaced"});
        let ids = [view.definitions[0].definition_id.clone()];
        let definitions = tx.definitions(&ids).await.unwrap();
        tx.commit().await.unwrap();
        let refused = service
            .commit(
                &Publisher {
                    actor: person,
                    key_id: "session-ada".into(),
                    api_key: false,
                    restriction: None,
                },
                &draft,
                &operations_of(&draft).unwrap(),
                &HashMap::from([(ids[0].clone(), marked_rust(&definitions[0].artifact_json))]),
                &BTreeMap::new(),
                None,
            )
            .await;
        let Err(Stop::Failure(Failure::Observation(error))) = refused else {
            panic!("publication must refuse the stale review");
        };
        assert_eq!(
            (error.status.as_u16(), error.code.as_str()),
            (409, "agent_review_stale")
        );
    }

    /// A draft pinned to a review publishes for a person and for an MCP client acting for one; any
    /// other caller, here an administrator key, is refused 403 `publication_forbidden`.
    #[tokio::test]
    async fn an_mcp_client_publishes_a_pinned_draft_as_a_person_does_and_a_key_does_not() {
        for kind in ["person", "mcp_client"] {
            let (published, _, _) = publish_reviewed(ada(kind), None).await;
            assert!(published.is_ok(), "{kind}: {:?}", published.err());
        }
        let (refused, _, _) = publish_reviewed(ObservationActor::key("admin"), None).await;
        let Err(Failure::Observation(error)) = refused else {
            panic!("an administrator key must not publish a pinned draft");
        };
        assert_eq!(error.status.as_u16(), 403);
        assert_eq!(error.code, "publication_forbidden");
    }

    /// Two runs read the clock alike up to the configuration's read under the lock, the time the
    /// first run's receipt records; a deadline half a second after it passes that read and not the
    /// one just before the revision is taken.
    #[tokio::test]
    async fn a_review_s_deadline_is_read_again_just_before_the_revision_is_taken() {
        let (published, _, _) = publish_reviewed(ada("person"), None).await;
        let read_at = published.unwrap().published_at;
        let (refused, service, scope_id) = publish_reviewed(
            ada("person"),
            Some(read_at + chrono::Duration::milliseconds(500)),
        )
        .await;
        let Err(Failure::Observation(error)) = refused else {
            panic!("a deadline passed after the configuration's read must refuse the publication");
        };
        assert_eq!(
            error.body(),
            json!({"detail": {"code": "agent_review_stale",
                              "message": "The reviewed configuration changed. Create and review a new draft.",
                              "diagnostics": [], "problems": []}})
        );
        assert_eq!(error.status.as_u16(), 409);
        let mut tx = service.store.begin().await.unwrap();
        assert_eq!(
            tx.lock_scope(&scope_id)
                .await
                .unwrap()
                .unwrap()
                .head_revision,
            0
        );
        assert!(tx.publication_for_draft("pinned").await.unwrap().is_none());
        tx.commit().await.unwrap();
    }

    #[test]
    fn go_reuse_restore_and_extension_select_only_the_affected_offers() {
        assert_affected_offers(marked_go, |entry| entry.go.is_some());
    }

    #[test]
    fn rust_reuse_restore_and_extension_select_only_the_affected_offers() {
        assert_affected_offers(marked_rust, |entry| entry.is_rust);
    }

    fn assert_affected_offers(
        mark: fn(&str) -> PreparedPublicationDefinition,
        matches: fn(&PreparedPublicationDefinition) -> bool,
    ) {
        let compiled = compiler::compile(DOCUMENT.as_bytes()).unwrap();
        let entry = mark(&compiled.observations[0].versions[0].artifact_json);
        let prepared = HashMap::from([("def_retained".to_owned(), entry)]);
        let versions = vec![DraftVersion {
            definition_id: "def_retained".into(),
            description: None,
        }];
        let retained = BTreeMap::from([(
            "work".to_owned(),
            ObservationState {
                enabled: false,
                description: "A retained offer".into(),
                versions: versions.clone(),
            },
        )]);
        let mut projected = Projection {
            owned: BTreeMap::new(),
            effective: retained.clone(),
            changes: vec![],
            findings: vec![],
            overlay_before: None,
            overlay_after: None,
        };
        let work = "work".to_owned();
        for (operation, activates) in [
            (
                DraftOperation::SetVersions {
                    observation_id: work.clone(),
                    versions: versions.clone(),
                },
                true,
            ),
            (
                DraftOperation::PrependVersions {
                    observation_id: work.clone(),
                    versions,
                },
                true,
            ),
            (
                DraftOperation::RestoreObservation {
                    observation_id: work.clone(),
                },
                true,
            ),
            (
                DraftOperation::StopObservation {
                    observation_id: work.clone(),
                },
                false,
            ),
            (
                DraftOperation::RemoveObservation {
                    observation_id: work,
                },
                false,
            ),
        ] {
            assert_eq!(
                activating_definitions(&[operation], &projected, &prepared).any(matches),
                activates
            );
        }

        let deadline = "2026-12-12T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let overlay = ObservationOverlay {
            overlay_id: "temporary".into(),
            revision: 1,
            expires_at: deadline,
            expires_at_text: None,
            expiry_generation: 1,
            ended_at: None,
            preview_id: None,
        };
        projected.overlay_before = Some(overlay.clone());
        for (owned, seconds, ended, activates) in [
            (retained.clone(), 10, None, true),
            (retained.clone(), -10, None, false),
            (retained, 10, Some(deadline), false),
            (BTreeMap::new(), 10, None, false),
        ] {
            projected.owned = owned;
            projected.overlay_after = Some(ObservationOverlay {
                expires_at: deadline + chrono::Duration::seconds(seconds),
                ended_at: ended,
                ..overlay.clone()
            });
            assert_eq!(
                activating_definitions(&[], &projected, &prepared).any(matches),
                activates
            );
        }
    }
}
