//! Archiving: hide an empty scope from the default list, for its next publication to reopen.
//!
//! An archive changes the scope's row and nothing else: the scope keeps its ID, history and built
//! configuration, so SDKs go on reading what they read before. It takes a publication's slot and
//! the scope's lock, so of an archive and a publication that meet, the second sees the first.

use tracing::Instrument;

use super::error::{scope_not_found, Failure, ObservationError};
use super::model::{ObservationActor, ObservationScope, ScopeRow};
use super::publication::Publisher;
use super::request::ArchiveScopeRequest;
use super::service::{read_configuration, ConfigurationReadError, Observations};
use super::store::StoreError;

fn conflict(code: &str, message: &str) -> Failure {
    ObservationError::new(409, code, message).into()
}

fn busy() -> ObservationError {
    ObservationError::new(
        503,
        "scope_archive_busy",
        "This scope is busy. Retry the same archive request.",
    )
}

fn store_failure(error: StoreError) -> Failure {
    if error == StoreError::LockTimeout {
        return busy().into();
    }
    tracing::error!(%error, "Observation archive storage failed");
    ObservationError::new(
        503,
        "configuration_store_unavailable",
        "Struct could not archive this scope. Retry the same archive request.",
    )
    .into()
}

/// The audit record of a scope an archive hid or a publication reopened, once it has committed.
pub(super) fn record_scope_archive(scope: &ScopeRow, actor: &ObservationActor) {
    tracing::info!(
        target: "struct_api::audit",
        action = if scope.archived_at.is_some() { "archived" } else { "reopened" },
        scope_id = %scope.id,
        service_name = %scope.service,
        environment = %scope.environment,
        head_revision = scope.head_revision,
        archive_version = scope.archive_version,
        actor = %actor.stored(),
        "observation scope archive"
    );
}

impl Observations {
    /// Archive a scope that offers nothing, at the head and archive version the caller saw. A
    /// retry of an archive that committed answers with the scope and writes nothing.
    pub async fn archive_scope(
        &self,
        caller: &Publisher,
        scope_id: &str,
        request: &ArchiveScopeRequest,
    ) -> Result<ObservationScope, Failure> {
        let slot = self.publications.clone().acquire_owned();
        let Ok(Ok(slot)) = tokio::time::timeout(self.config.publication_wait, slot).await else {
            return Err(busy().into());
        };
        let mut tx = self.store.begin().await.map_err(store_failure)?;
        tx.set_lock_timeout(self.config.lock_timeout_ms)
            .await
            .map_err(store_failure)?;
        let scope = tx.lock_scope(scope_id).await.map_err(store_failure)?;
        let now = tx.now().await.map_err(store_failure)?;
        if caller.api_key
            || caller.restriction.is_some()
            || !tx
                .key_administers(&caller.key_id, now)
                .await
                .map_err(store_failure)?
        {
            return Err(ObservationError::new(
                403,
                "scope_archive_forbidden",
                "Archiving needs the administrator key or a person who is an admin now.",
            )
            .into());
        }
        let scope = scope.ok_or_else(scope_not_found)?;
        let same_head = scope.head_revision == request.expected_head_revision;
        let moved = scope.archive_version - request.expected_archive_version;
        if same_head && scope.archived_at.is_some() && matches!(moved, 0 | 1) {
            return Ok(ObservationScope::view(&scope));
        }
        if !same_head || moved != 0 {
            return Err(conflict(
                "scope_archive_conflict",
                "This scope changed. Read it again before trying to archive it.",
            ));
        }
        let state = read_configuration(tx.as_mut(), &scope.id, None)
            .await
            .map_err(|error| match error {
                ConfigurationReadError::Store(error) => store_failure(error),
                other => other.into(),
            })?;
        if !state.owned(None).is_empty() {
            return Err(conflict(
                "scope_not_empty",
                "Remove all baseline Observations, including paused ones, before archiving.",
            ));
        }
        if !state.active_ids().is_empty() {
            return Err(conflict(
                "scope_has_live_overlays",
                "End active overlays and previews or wait for them to expire.",
            ));
        }
        if scope.head_revision > 0 {
            let built = tx
                .runtime_snapshot(&scope.service, &scope.environment)
                .await
                .map_err(store_failure)?
                .and_then(|snapshot| snapshot.artifact);
            if built.is_none_or(|artifact| artifact.revision != scope.head_revision) {
                return Err(conflict(
                    "scope_empty_config_not_ready",
                    "The empty configuration is not ready for SDKs yet. Wait for the build, then retry.",
                ));
            }
        }
        let archived = tx
            .archive_scope(&scope.id, state.now)
            .await
            .map_err(store_failure)?;
        // A caller who leaves now can't stop the commit, so nor can they stop its audit record.
        let actor = caller.actor.clone();
        let commit = async move {
            let _slot = slot;
            tx.commit().await.map_err(store_failure)?;
            record_scope_archive(&archived, &actor);
            Ok(ObservationScope::view(&archived))
        };
        tokio::spawn(commit.in_current_span())
            .await
            .unwrap_or_else(|error| Err(store_failure(StoreError::Failed(error.to_string()))))
    }
}
