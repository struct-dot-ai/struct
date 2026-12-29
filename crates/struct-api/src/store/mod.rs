//! Where keys live: a trait, so the API does not wait for its PostgreSQL store, and an in-memory
//! implementation for tests and trials.
//!
//! What a PostgreSQL implementation keeps, for one installation:
//!
//! - one row per key: id, kind (`admin_key`, `api_key`, `ingest_key`), name, description, display
//!   prefix, the SHA-256 of the key (unique), scopes, the signing key id of a signed key,
//!   Observation read mode, issuance route, expiry, creator and timestamps. At
//!   most one row has kind `admin_key`.
//! - one row per grant: id, key id (deleted with its key), service, environment, creator and
//!   timestamps, unique per key, service and environment.
//! - the ingest key signing secret, made once at first start.
//!
//! Every method that changes more than one row does so in one transaction.

pub mod dashboards;
pub mod deployments;
pub mod evaluations;
mod memory;
pub mod monitoring;
pub mod saved_queries;
pub mod slos;
pub mod telemetry;

pub use memory::MemoryStore;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::auth::{signing::SigningSecret, KeyKind, Scope};

/// The store could not be read or written. Callers answer 503 and never guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "key store error: {}", self.0)
    }
}

impl std::error::Error for StoreError {}

/// A stored key. The key itself is never stored, only its hash.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRecord {
    pub id: String,
    pub kind: KeyKind,
    pub name: String,
    pub description: Option<String>,
    /// What key lists show of it.
    pub prefix: String,
    /// The lowercase hex SHA-256 of the key.
    pub key_hash: String,
    /// An API key's scopes; empty for the other kinds.
    pub scopes: Vec<Scope>,
    /// The key id of the secret that signed a signed API or ingest key.
    pub signing_key_id: Option<String>,
    /// For an ingest key: true when it was created with service and environment pairs, so it reads
    /// Observation configuration for the pairs granted to it only. Fixed when the key is created.
    pub reads_granted_pairs_only: bool,
    /// Explicit all-pairs mode for an API key with `observations:read`. An empty grant list
    /// never switches a key into this mode.
    pub observation_reads_all: bool,
    /// An API key made through the ingest route. This identifies a management view, not access.
    pub issued_as_ingest: bool,
    pub expires_at: Option<DateTime<Utc>>,
    /// Who made it: `token:<id>` of the key that called.
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl KeyRecord {
    /// Whether it still works at `now`.
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }

    /// The scopes to show and filter on. Legacy ingest keys never take API permissions from
    /// stored scopes; their behavior follows whether they are signed.
    pub fn effective_scopes(&self) -> &[Scope] {
        match self.kind {
            KeyKind::Api => &self.scopes,
            KeyKind::Ingest if self.signing_key_id.is_some() => &Scope::RUNTIME,
            KeyKind::Ingest => &[Scope::TelemetryWrite],
            KeyKind::Admin => &[],
        }
    }

    /// Which management routes may address this key by id. Only the ingest route also
    /// manages keys of a different kind, and only those it issued.
    pub fn manageable_as(&self, kind: KeyKind) -> bool {
        self.kind == kind
            || (kind == KeyKind::Ingest && self.kind == KeyKind::Api && self.issued_as_ingest)
    }

    /// Check under the same lock as the grant insertion, so revocation cannot race the check.
    pub fn add_grant_refusal(&self, kind: KeyKind, now: DateTime<Utc>) -> Option<AddGrant> {
        if !self.manageable_as(kind) || !self.is_live(now) || kind == KeyKind::Admin {
            return Some(AddGrant::KeyNotFound);
        }
        if self.reads_granted_pairs() {
            return None;
        }
        if kind == KeyKind::Api && !self.scopes.contains(&Scope::ObservationsRead) {
            return Some(AddGrant::LacksObservationsRead);
        }
        Some(AddGrant::TakesNoPairs)
    }

    /// Whether this key reads exactly the pairs granted to it.
    pub fn reads_granted_pairs(&self) -> bool {
        match self.kind {
            KeyKind::Api => {
                !self.observation_reads_all && self.scopes.contains(&Scope::ObservationsRead)
            }
            KeyKind::Ingest => self.signing_key_id.is_some() && self.reads_granted_pairs_only,
            KeyKind::Admin => false,
        }
    }

    /// Whether this key reads every pair, independent of the number of grants.
    pub fn reads_every_pair(&self) -> bool {
        match self.kind {
            KeyKind::Api => {
                self.signing_key_id.is_some()
                    && self.observation_reads_all
                    && self.scopes.contains(&Scope::ObservationsRead)
            }
            KeyKind::Ingest => self.signing_key_id.is_some() && !self.reads_granted_pairs_only,
            KeyKind::Admin => false,
        }
    }
}

/// A service and environment, exactly as the service reports them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Pair {
    pub service_name: String,
    pub environment: String,
}

/// A pair a key may read Observation configuration for.
#[derive(Debug, Clone, PartialEq)]
pub struct GrantRecord {
    pub id: String,
    pub key_id: String,
    pub pair: Pair,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Which keys a list shows.
#[derive(Debug, Clone)]
pub struct KeyQuery {
    pub kind: KeyKind,
    /// For the API list only: include old ingest keys and API keys issued through ingest.
    pub include_ingest: bool,
    /// Only keys that have not expired at `now`.
    pub active_only: bool,
    /// Only keys with this scope.
    pub scope: Option<Scope>,
    pub now: DateTime<Utc>,
    pub offset: u64,
    pub limit: u64,
}

impl KeyQuery {
    fn matches(&self, key: &KeyRecord) -> bool {
        let listed = match self.kind {
            KeyKind::Api if self.include_ingest => {
                matches!(key.kind, KeyKind::Api | KeyKind::Ingest)
            }
            KeyKind::Api => key.kind == KeyKind::Api && !key.issued_as_ingest,
            kind => key.manageable_as(kind),
        };
        listed
            && (!self.active_only || key.is_live(self.now))
            && self
                .scope
                .is_none_or(|scope| key.effective_scopes().contains(&scope))
    }
}

/// One page of keys, newest first, each with its grants (by service, then environment), and how
/// many keys the query finds in all.
#[derive(Debug, Clone, Default)]
pub struct KeyPage {
    pub keys: Vec<(KeyRecord, Vec<GrantRecord>)>,
    pub total: u64,
}

/// What adding a grant did.
#[derive(Debug, Clone, PartialEq)]
pub enum AddGrant {
    /// The grant, new or the one the key already had for the pair.
    Granted(GrantRecord),
    /// No live key of that kind has the id.
    KeyNotFound,
    /// An API key without `observations:read`.
    LacksObservationsRead,
    /// A key that reads every pair or an unsigned ingest key: a pair would change nothing.
    TakesNoPairs,
}

/// What removing a grant did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveGrant {
    Removed(Pair),
    NotFound,
    TakesNoPairs,
}

#[async_trait]
pub trait KeyStore: Send + Sync + 'static {
    /// The key whose hash this is, live or not.
    async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError>;

    /// Store a key and its grants together.
    async fn insert_key(&self, key: KeyRecord, grants: Vec<GrantRecord>) -> Result<(), StoreError>;

    /// The administrator key's record, if one is stored.
    async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError>;

    /// Store the administrator key unless one is stored; true when this one was. Two copies of the
    /// server starting at once store one key between them.
    async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError>;

    /// Replace the administrator key; the old one stops working at once.
    async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError>;

    /// A page of keys in the requested management view.
    async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError>;

    /// Delete a key of this kind and its grants; false when there is none with the id.
    async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError>;

    /// Let a live key read one more pair. Adding a pair the key has returns its grant.
    async fn add_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant: GrantRecord,
        now: DateTime<Utc>,
    ) -> Result<AddGrant, StoreError>;

    /// Remove one grant of a key in this view. Keys reading every pair reject grant changes.
    async fn remove_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant_id: &str,
    ) -> Result<RemoveGrant, StoreError>;

    /// Whether this key may read this pair's Observation configuration at `now`. Read fresh on
    /// every request, so a revoked key or a removed grant stops reading at once.
    async fn read_permitted(
        &self,
        key_id: &str,
        pair: &Pair,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;

    /// The ingest key signing secret, if one is stored.
    async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError>;

    /// Store the signing secret unless one is stored; true when this one was.
    async fn insert_signing_secret_if_none(
        &self,
        secret: SigningSecret,
    ) -> Result<bool, StoreError>;

    /// Whether the store answers; the readiness check.
    async fn ping(&self) -> Result<(), StoreError>;
}
