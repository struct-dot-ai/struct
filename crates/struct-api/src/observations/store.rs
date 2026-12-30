//! Where Observations live: a store that hands out transactions, so the API does not depend on
//! PostgreSQL. [`super::memory::MemoryObservations`] serves tests and trials; the PostgreSQL store
//! is in `struct-store`.
//!
//! Every read and write happens in a transaction ([`ObservationStore::begin`]); nothing is kept
//! unless [`ObservationTx::commit`] is called, and dropping a transaction rolls it back. A write
//! that can go stale states its condition and returns `None` or `false` when the condition no
//! longer holds, so the caller decides what that means. Writes that need the scope's lock
//! ([`ObservationTx::lock_scope`]) say so; the publication takes it before them.
//!
//! The tables are those of `struct-store`'s `0003_observations.sql`.

use std::collections::{BTreeMap, HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use super::catalog::{CatalogQuery, CatalogRow};
use super::model::{
    ArtifactRow, ConfigurationRows, DefinitionRow, DraftRow, ObservationRow, OutboxRow, OverlayRow,
    PublicationRow, ScopeRow,
};

/// How a draft is admitted ([`ObservationTx::draft_admission`]), asked before its scope and the
/// draft are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftAdmission {
    /// The authority checked when the request came in holds: a first scope commits on its own,
    /// then the draft is written in a transaction of its own.
    Ordinary,
    /// The caller's authority was checked again under a lock that must hold until the draft is
    /// written: the scope and the draft are written in this one transaction.
    Locked,
    /// The caller lost the authority to create drafts: refused 403 `publication_forbidden`, and
    /// nothing is written.
    Forbidden,
}

/// Why the store could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// A lock was not granted within the transaction's lock timeout.
    LockTimeout,
    /// A unique key was taken by a different row: the caller's write lost a race, or its id
    /// collides. `constraint` names the key.
    Conflict { constraint: String },
    /// A statement ran past the deadline its reads were given ([`reads_due_by`]), and the store
    /// ended it.
    TimedOut,
    /// Anything else: the store is unreachable, or a statement failed.
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::LockTimeout => write!(f, "Observation store: lock timeout"),
            StoreError::TimedOut => write!(f, "Observation store: a read ran past its deadline"),
            StoreError::Conflict { constraint } => {
                write!(f, "Observation store: conflict on {constraint}")
            }
            StoreError::Failed(reason) => write!(f, "Observation store: {reason}"),
        }
    }
}

impl std::error::Error for StoreError {}

pub type StoreResult<T> = Result<T, StoreError>;

tokio::task_local! {
    static READ_DEADLINE: tokio::time::Instant;
}

/// Run `work` with its store reads due by `deadline`. A store that can ends a statement still
/// running then on its own side (PostgreSQL's `statement_timeout`), as [`StoreError::TimedOut`],
/// so a read the request stopped waiting for does not keep holding a connection. Reads outside
/// it are given no such deadline.
pub async fn reads_due_by<F: std::future::Future>(
    deadline: tokio::time::Instant,
    work: F,
) -> F::Output {
    READ_DEADLINE.scope(deadline, work).await
}

/// What is left before the deadline of the reads running now, when they were given one
/// ([`reads_due_by`]).
pub fn read_time_left() -> Option<std::time::Duration> {
    READ_DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
        .ok()
}

/// One entry of an owner's ordered list; its place in the list becomes its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipEntry {
    pub token: String,
    pub definition_id: String,
    pub retirement_generation: i64,
    pub description: Option<String>,
}

/// A change to a baseline Observation, applied only if it is still the one the caller read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationUpdate {
    pub expected_incarnation: String,
    pub expected_baseline_revision: i64,
    pub baseline_revision: i64,
    pub enabled: Option<bool>,
    /// Raise the stop serial by one.
    pub count_stop: bool,
    pub description: Option<String>,
}

/// A change to an overlay, applied only at the expected revision and while the overlay is live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayAdvance {
    pub expected_revision: i64,
    /// A new deadline, which also raises the expiry generation.
    pub expires_at: Option<DateTime<Utc>>,
    /// End it now (at the store's current time).
    pub end: bool,
    /// Whether an overlay past its deadline may still be ended. A preview's deadline is its end.
    pub end_after_expiry: bool,
}

/// What a scope's runtime read needs: the scope, its ready full package if that package's build
/// finished, and the store's time.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeSnapshot {
    pub scope: ScopeRow,
    pub artifact: Option<ArtifactRow>,
    pub now: DateTime<Utc>,
}

/// A preview overlay as the preview list reads it: with its scope's pair, and its first
/// publication's publisher and time when it has one.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOverlay {
    pub overlay: OverlayRow,
    pub service: String,
    pub environment: String,
    pub publisher: Option<Value>,
    pub published_by: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
}

/// Where capture began: the first `observation` change of a scope's history that wrote a lifetime
/// ([`ObservationTx::lifetime_origins`]) or listed a membership
/// ([`ObservationTx::membership_origins`]), with what committed it. The publication's fields are
/// `None` without a publication of the change's revision, and the draft's without its draft.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureOrigin {
    /// The change's Observation.
    pub observation_id: String,
    /// The lifetime the change wrote (its `incarnation`), for a lifetime's origin.
    pub incarnation: Option<String>,
    /// The membership as the change lists it (`token`, `definitionId`, `owner` and the rest), for
    /// a membership's origin.
    pub membership: Option<Value>,
    /// The publication's publisher: the stored actor, and the previous format's name.
    pub publisher: Option<Value>,
    pub published_by: Option<String>,
    /// The publication's draft: its operations as stored, and the overlay it targets.
    pub operations: Option<Value>,
    pub target_overlay_id: Option<String>,
}

/// What storing a built package did.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredArtifact {
    /// The package stored for this scope, revision and kind: this one, or one another build stored
    /// first.
    pub artifact: ArtifactRow,
    pub created: bool,
}

/// Reads the exact compressed bytes of a Blob-backed Observation artifact (`blob_key IS NOT NULL`).
///
/// Invoked outside any database transaction so remote object-storage I/O never holds a pool
/// connection. Implementations verify the blob location against the artifact's identity and return
/// the raw compressed bytes; [`super::service::Observations::runtime_artifact`] also checks the
/// length and SHA-256 digest before serving them.
#[async_trait]
pub trait ArtifactBlobReader: Send + Sync + 'static {
    async fn read_artifact(&self, artifact: &ArtifactRow) -> Result<Vec<u8>, String>;
}

#[async_trait]
pub trait ObservationStore: Send + Sync + 'static {
    /// A new transaction.
    async fn begin(&self) -> StoreResult<Box<dyn ObservationTx>>;
}

/// One transaction. Methods named `lock_*` take row locks held until it ends.
#[async_trait]
pub trait ObservationTx: Send {
    /// The store's current time, read now (PostgreSQL's `clock_timestamp()`).
    async fn now(&mut self) -> StoreResult<DateTime<Utc>>;

    /// Bound every lock wait in this transaction.
    async fn set_lock_timeout(&mut self, milliseconds: u64) -> StoreResult<()>;

    async fn commit(self: Box<Self>) -> StoreResult<()>;

    /// Release the transaction before telling a caller it can retry a contended write.
    async fn rollback(self: Box<Self>) -> StoreResult<()> {
        drop(self);
        Ok(())
    }

    // ── Scopes ──

    /// The scope of this pair, created with `id` and `incarnation` if there is none. Concurrent
    /// first drafts share one row.
    async fn get_or_create_scope(
        &mut self,
        service: &str,
        environment: &str,
        id: &str,
        incarnation: &str,
    ) -> StoreResult<ScopeRow>;

    async fn scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>>;

    async fn find_scope(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<ScopeRow>>;

    /// Scopes by service then environment, excluding archived scopes unless requested.
    async fn list_scopes(&mut self, include_archived: bool) -> StoreResult<Vec<ScopeRow>>;

    /// The publish lock: serializes the checks and writes of publications to one scope.
    async fn lock_scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>>;

    /// The next publication revision (the scope's head, raised by one).
    async fn allocate_revision(&mut self, scope_id: &str) -> StoreResult<i64>;

    /// Raise the baseline revision from `expected`; `None` when it moved.
    async fn advance_baseline(&mut self, scope_id: &str, expected: i64)
        -> StoreResult<Option<i64>>;

    /// Set the scope's archive time and raise its archive version by one; the scope as written.
    async fn archive_scope(&mut self, scope_id: &str, at: DateTime<Utc>) -> StoreResult<ScopeRow>;

    /// Clear the scope's archive time: a publication into an archived scope reopens it.
    async fn reopen_scope(&mut self, scope_id: &str) -> StoreResult<()>;

    /// Raise the scope's archive version by one, as a reopen does; the scope as written.
    async fn advance_archive_version(&mut self, scope_id: &str) -> StoreResult<ScopeRow>;

    // ── Definitions ──

    async fn definitions(&mut self, ids: &[String]) -> StoreResult<Vec<DefinitionRow>>;

    /// Which of these IDs exist, reading IDs only.
    async fn existing_definition_ids(&mut self, ids: &[String]) -> StoreResult<HashSet<String>>;

    /// Candidates for reuse by digest; the caller compares their content exactly.
    async fn definitions_by_digest(
        &mut self,
        normalization_version: &str,
        digests: &[String],
    ) -> StoreResult<Vec<DefinitionRow>>;

    /// Store a definition, or return the one with the same content. `None` when the definition's
    /// ID already names other content.
    async fn create_or_get_definition(
        &mut self,
        definition: DefinitionRow,
    ) -> StoreResult<Option<DefinitionRow>>;

    /// The UTF-8 size of each definition's text, without reading it.
    async fn definition_sizes(&mut self, ids: &[String]) -> StoreResult<HashMap<String, i64>>;

    // ── The configuration ──

    /// A scope's Observations, memberships, overlays and reservations at one moment: every
    /// overlay still live at that moment and the one named (even ended or expired), the
    /// reservations of those overlays, the Observations that are in the baseline or reserved by
    /// one of them, and the memberships of the baseline and of those overlays. Memberships are
    /// ordered by Observation, then baseline after overlays, then overlay ID, then position.
    async fn read_configuration(
        &mut self,
        scope_id: &str,
        overlay_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> StoreResult<ConfigurationRows>;

    // ── Writes under the scope lock ──

    /// Lock these Observations in ID order.
    async fn lock_observations(
        &mut self,
        scope_id: &str,
        logical_ids: &[String],
    ) -> StoreResult<Vec<ObservationRow>>;

    /// `false` when the ID already exists in the scope.
    async fn add_observation(&mut self, row: ObservationRow) -> StoreResult<bool>;

    /// `None` when the Observation changed meanwhile.
    async fn update_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        update: ObservationUpdate,
    ) -> StoreResult<Option<ObservationRow>>;

    /// Delete this lifetime of an Observation and its memberships.
    async fn remove_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        expected_incarnation: &str,
    ) -> StoreResult<bool>;

    /// Replace one owner's list (the baseline's when `overlay_id` is `None`).
    async fn replace_memberships(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: Option<&str>,
        entries: &[MembershipEntry],
    ) -> StoreResult<()>;

    async fn release_observation_reservation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
    ) -> StoreResult<()>;

    /// `false` when the overlay ID was ever used in this scope.
    async fn create_overlay(&mut self, row: OverlayRow) -> StoreResult<bool>;

    /// `None` when the overlay is stale, ended or expired.
    async fn advance_overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
        advance: OverlayAdvance,
    ) -> StoreResult<Option<OverlayRow>>;

    /// Claim an Observation for a live overlay; `false` when another live overlay holds it.
    async fn reserve_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: &str,
    ) -> StoreResult<bool>;

    async fn release_overlay_reservations(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<()>;

    /// The publisher (stored actor, legacy name) of an overlay's first publication.
    async fn overlay_creator(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<(Option<Value>, Option<String>)>>;

    /// Which of `observation_ids` this scope's history removed: a `removeObservation` change names
    /// them, from the baseline or at an overlay's end. History is never deleted, so an ID once
    /// removed stays removed.
    async fn removed_observation_ids(
        &mut self,
        scope_id: &str,
        observation_ids: &[String],
    ) -> StoreResult<HashSet<String>>;

    /// Where lifetimes began: among the `observation` changes of this scope's history whose
    /// Observation is a key of `lifetimes` and whose incarnation is one of its values, the first
    /// of each incarnation (by revision, then sequence). A store may bound the read to a second, as
    /// PostgreSQL's does; a longer one fails as a statement past its deadline does.
    async fn lifetime_origins(
        &mut self,
        scope_id: &str,
        lifetimes: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>>;

    /// Where memberships began: among the memberships the `observation` changes of this scope's
    /// history list, of an Observation that is a value of `tokens` and with a token that is one of
    /// its keys, the first of each token (by revision, then sequence). Bounded as
    /// [`Self::lifetime_origins`].
    async fn membership_origins(
        &mut self,
        scope_id: &str,
        tokens: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>>;

    // ── Previews ──

    /// The overlays of a scope whose preview ID starts with `prefix`, ended and expired ones too:
    /// a draft's preview attempts.
    async fn preview_attempts(
        &mut self,
        scope_id: &str,
        prefix: &str,
    ) -> StoreResult<Vec<OverlayRow>>;

    /// One overlay, live or not.
    async fn overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<OverlayRow>>;

    /// When an overlay's first publication committed: the earliest publication of a draft that
    /// targets it.
    async fn overlay_published_at(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<DateTime<Utc>>>;

    /// Preview overlays, latest deadline first, then by scope and overlay ID: those live at
    /// `as_of`, and with `ended_since` also those that ended or expired after it; only the scope
    /// `scope_id` when given; at most `limit`.
    async fn preview_overlays(
        &mut self,
        as_of: DateTime<Utc>,
        ended_since: Option<DateTime<Utc>>,
        scope_id: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<PreviewOverlay>>;

    /// The definitions an overlay's first publication added, sorted
    /// ([`super::preview::added_definition_ids`] of its draft's operations).
    async fn overlay_definition_ids(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Vec<String>>;

    // ── Drafts, publications and history ──

    /// Whether the caller may still create a draft, asked first in the transaction that creates
    /// its scope. A store whose callers' authority cannot change while a request runs keeps the
    /// authority checked when the request came in: [`DraftAdmission::Ordinary`].
    async fn draft_admission(&mut self) -> StoreResult<DraftAdmission> {
        Ok(DraftAdmission::Ordinary)
    }

    async fn create_draft(&mut self, row: DraftRow) -> StoreResult<DraftRow>;

    async fn draft(&mut self, draft_id: &str) -> StoreResult<Option<DraftRow>>;

    async fn publication_for_draft(
        &mut self,
        draft_id: &str,
    ) -> StoreResult<Option<PublicationRow>>;

    async fn publication(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<PublicationRow>>;

    /// Publish once: `(row, true)` the first time, then `(original row, false)`.
    async fn record_publication(
        &mut self,
        row: PublicationRow,
    ) -> StoreResult<(PublicationRow, bool)>;

    /// Append one revision's history records. A checkpoint starts with its marker row.
    async fn append_history(
        &mut self,
        scope_id: &str,
        entry_kind: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()>;

    /// The build work of a publication, written in its transaction.
    async fn enqueue_outbox(&mut self, publication: &PublicationRow, id: &str) -> StoreResult<()>;

    /// Pairs of different encoding IDs that share a 64-bit key, among `encoding_ids` or against
    /// stored ones: (candidate, other), sorted.
    async fn encoding_key_collisions(
        &mut self,
        encoding_ids: &[String],
    ) -> StoreResult<Vec<(String, String)>>;

    /// Whether a key may still publish: it exists, is of `kind` and has not expired, and an API
    /// key still has `scope`. Locks the key's row until the transaction ends, so a revocation
    /// waits for the publication or is seen by it.
    async fn key_permits(
        &mut self,
        key_id: &str,
        api_key_scope: &str,
        now: DateTime<Utc>,
    ) -> StoreResult<bool>;

    /// Whether this is still the administrator key, or the session of a person who is still an
    /// admin. Locks what it reads until the transaction ends, as [`Self::key_permits`] does.
    async fn key_administers(&mut self, key_id: &str, now: DateTime<Utc>) -> StoreResult<bool>;

    // ── The artifact build ──

    /// Lease up to `limit` unfinished entries, least-attempted then oldest first, skipping ones
    /// another builder holds.
    async fn claim_outbox(&mut self, limit: i64, lease: Duration) -> StoreResult<Vec<OutboxRow>>;

    /// Whether any unfinished entry is free to claim.
    async fn has_claimable_outbox(&mut self) -> StoreResult<bool>;

    /// The newest checkpoint at or before `revision`: where a build of it starts its replay.
    async fn history_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<i64>>;

    /// A page of the history that rebuilds `revision` from `checkpoint`: the checkpoint's records
    /// (marker first), then every later change up to `revision`, as (revision, sequence, record),
    /// in order, after `after`, at most `limit`. A build folds each page before it reads the next.
    async fn history_page(
        &mut self,
        scope_id: &str,
        checkpoint: i64,
        revision: i64,
        after: (i64, i32),
        limit: i64,
    ) -> StoreResult<Vec<(i64, i32, Value)>>;

    /// Store a built package and the encodings its definitions have (equal IDs are equal
    /// content), counting the encoding version up once, or return the package already stored for
    /// this result. `Err(Conflict)` when an encoding's 64-bit key or the package's ID is taken.
    async fn create_artifact(
        &mut self,
        artifact: ArtifactRow,
        encodings: &[(String, String)],
    ) -> StoreResult<StoredArtifact>;

    async fn artifact(
        &mut self,
        artifact_id: &str,
        with_payload: bool,
    ) -> StoreResult<Option<ArtifactRow>>;

    /// Move the ready pointer forward to this full package and finish the entry.
    async fn finish_artifact_build(
        &mut self,
        entry: &OutboxRow,
        artifact_id: &str,
    ) -> StoreResult<()>;

    /// Store a checkpoint unless one exists for this revision.
    async fn create_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()>;

    /// The full package of this revision, if its build finished.
    async fn full_artifact_id(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<String>>;

    // ── What SDKs and the consumer read ──

    /// The scope of this pair with its ready package, if built, and the store's time.
    async fn runtime_snapshot(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<RuntimeSnapshot>>;

    /// A finished full package of this pair's scope, with its payload.
    async fn runtime_artifact(
        &mut self,
        service: &str,
        environment: &str,
        artifact_id: &str,
    ) -> StoreResult<Option<ArtifactRow>>;

    /// Note that an approved SDK of `runtime` polls this pair. A repeat changes nothing.
    async fn record_client_runtime(
        &mut self,
        service: &str,
        environment: &str,
        runtime: &str,
    ) -> StoreResult<()>;

    /// The stored encoding definitions among these IDs (lowercase hex): (ID, canonical text).
    async fn encodings(&mut self, encoding_ids: &[String]) -> StoreResult<Vec<(String, String)>>;

    /// The encoding version: 0 until the first package, then one more per package.
    async fn encoding_version(&mut self) -> StoreResult<i64>;

    /// Every stored encoding definition: (ID, canonical text), by ID.
    async fn all_encodings(&mut self) -> StoreResult<Vec<(String, String)>>;

    /// A page of the installation's Observation catalog ([`super::catalog`]).
    async fn list_catalog(&mut self, query: &CatalogQuery) -> StoreResult<Vec<CatalogRow>>;

    /// Whether the store withholds Observations for a reason of its own. An SDK's descriptor and a
    /// preview's start ask without `lock`, and a publication asks with `lock` so its answer holds
    /// until the transaction ends. One installation withholds nothing: no.
    async fn withheld(&mut self, _lock: bool) -> StoreResult<bool> {
        Ok(false)
    }

    /// Up to `query.limit` history entries older than `query.before`, newest first by time then
    /// ID: publications and unpublished drafts when asked. Read in one snapshot.
    async fn history_rows(
        &mut self,
        query: &super::history::HistoryQuery,
    ) -> StoreResult<Vec<super::history::HistoryRow>>;
}

/// Run `work` in a transaction of its own and commit it.
pub async fn transaction<T, F>(store: &dyn ObservationStore, work: F) -> StoreResult<T>
where
    F: for<'t> FnOnce(
        &'t mut dyn ObservationTx,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<T>> + Send + 't>,
    >,
{
    let mut tx = store.begin().await?;
    let value = work(tx.as_mut()).await?;
    tx.commit().await?;
    Ok(value)
}
