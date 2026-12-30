//! The Observation store in PostgreSQL: `struct-api`'s [`ObservationStore`] over the tables of
//! `0003_observations.sql`. The installation's settings (the Observations switch) and the keys a
//! publication is checked against again under its lock are read through its [`Surroundings`], in
//! the store's own transaction: by default [`InstallationTables`], `keys` (`0005_keys.sql`) and
//! `settings` (`0006_settings.sql`) in the same schema.
//!
//! Every read and write runs in an explicit transaction that first sets `search_path` to the
//! configured schema for that transaction only, and every statement is unnamed, so it works through
//! PgBouncer in transaction mode as well as directly. Writes that can go stale state their
//! condition in SQL; row locks are the transaction's.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use struct_api::observations::catalog::{CatalogQuery, CatalogRow};
use struct_api::observations::encoding::encoding_key;
use struct_api::observations::model::{
    ArtifactRow, ConfigurationRows, DefinitionRow, DraftRow, MembershipRow, ObservationRow,
    OutboxRow, OverlayRow, PublicationRow, ReservationRow, ScopeRow,
};
use struct_api::observations::preview::added_definition_ids;
use struct_api::observations::store::{
    CaptureOrigin, DraftAdmission, MembershipEntry, ObservationStore, ObservationTx,
    ObservationUpdate, OverlayAdvance, PreviewOverlay, RuntimeSnapshot, StoreError, StoreResult,
    StoredArtifact,
};

use crate::Schema;

/// Observations in one schema of a PostgreSQL database.
pub struct PgObservations {
    pool: PgPool,
    schema: Schema,
    keys_here: bool,
    surroundings: Arc<dyn Surroundings>,
}

impl PgObservations {
    /// The store in `schema`, where `migrate` has applied the migrations. Connect the pool with
    /// [`crate::connect_options`]. It reads the installation's settings and keys from the `settings`
    /// and `keys` tables of `schema` ([`InstallationTables`]).
    pub fn new(pool: PgPool, schema: Schema) -> Self {
        Self {
            pool,
            schema,
            keys_here: true,
            surroundings: Arc::new(InstallationTables),
        }
    }

    /// Whether the installation's keys live in this schema's `keys` table (they do when the key
    /// store is PostgreSQL too). When they do, a publication locks the calling key's row and
    /// rechecks it; when they live elsewhere, the key was checked when the request started.
    pub fn with_keys_here(mut self, keys_here: bool) -> Self {
        self.keys_here = keys_here;
        self
    }

    /// Read the installation's settings, and check a key again under a publication's lock, through
    /// `surroundings` instead of the `settings` and `keys` tables of the store's schema. With
    /// [`PgObservations::with_keys_here`] `false`, no key is checked again, whatever the
    /// surroundings.
    pub fn with_surroundings(mut self, surroundings: Arc<dyn Surroundings>) -> Self {
        self.surroundings = surroundings;
        self
    }
}

/// What the Observation store reads beside its own tables, in its own transaction, whose
/// `search_path` is the store's schema: the key a publication is checked against again under its
/// lock, whether a draft is admitted, and whether Observations are withheld. [`InstallationTables`]
/// reads the `keys` table of the store's schema; give another with
/// [`PgObservations::with_surroundings`]. An error is the store's error for the statement that
/// failed: a lock or statement timeout, or a failure.
#[async_trait]
pub trait Surroundings: Send + Sync + 'static {
    /// Whether a key may still publish: it exists, is of `kind` and has not expired, and an API key
    /// still has `api_key_scope` ([`ObservationTx::key_permits`]). Locks what it reads until the
    /// transaction ends, so a revocation waits for the publication or is seen by it.
    async fn key_permits(
        &self,
        tx: &mut PgConnection,
        key_id: &str,
        api_key_scope: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool>;

    /// Whether a draft is admitted ([`ObservationTx::draft_admission`]), asked first in the
    /// transaction that writes its scope. A lock taken here holds until that transaction ends,
    /// which for [`DraftAdmission::Locked`] also writes the draft. An implementation that takes one
    /// bounds its waits with timeouts of that transaction, since a draft's creation sets none. A
    /// request dropped while a statement runs keeps its connection and the lock until the statement
    /// ends. The installation's tables check nothing again: [`DraftAdmission::Ordinary`].
    async fn draft_admission(&self, _tx: &mut PgConnection) -> sqlx::Result<DraftAdmission> {
        Ok(DraftAdmission::Ordinary)
    }

    /// Whether this is still the administrator key, or the session of a person who is still an
    /// admin ([`ObservationTx::key_administers`]), locked as [`Self::key_permits`] locks. No one
    /// is, for surroundings that don't say.
    async fn key_administers(
        &self,
        _tx: &mut PgConnection,
        _key_id: &str,
        _now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        Ok(false)
    }

    /// Whether the surroundings withhold Observations here ([`ObservationTx::withheld`]): an SDK's
    /// descriptor, a preview's start and a publication then refuse (while publications that only
    /// stop or remove capture still succeed). A publication asks with `lock` in the same
    /// transaction, and the answer must then hold until the transaction ends, a no read from no row
    /// included: a change that withholds either commits first, and the publication refuses, or
    /// waits until the publication ends. A read that waits past the publication's lock timeout
    /// fails with that timeout, which the publication answers as busy. The installation's tables
    /// have no such reason: no.
    async fn withheld(&self, _tx: &mut PgConnection, _lock: bool) -> sqlx::Result<bool> {
        Ok(false)
    }
}

/// The installation's own `keys` (`0005_keys.sql`) and `account_sessions` (`0046_accounts.sql`)
/// tables, in the store's schema: the surroundings of [`PgObservations::new`].
#[derive(Clone, Copy, Debug, Default)]
pub struct InstallationTables;

#[async_trait]
impl Surroundings for InstallationTables {
    async fn key_permits(
        &self,
        tx: &mut PgConnection,
        key_id: &str,
        api_key_scope: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        let row = sqlx::query(
            "SELECT kind, scopes::text[] AS scopes, expires_at FROM keys WHERE id = $1 FOR SHARE",
        )
        .persistent(false)
        .bind(key_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            // A person signed in with a session (`0046_accounts.sql`): both roles may publish,
            // while the session lasts and its person remains.
            let session = sqlx::query(
                "SELECT s.expires_at FROM account_sessions s JOIN accounts a ON a.id = s.account_id \
                 WHERE s.id = $1 FOR SHARE",
            )
            .persistent(false)
            .bind(key_id)
            .fetch_optional(tx)
            .await?;
            return match session {
                Some(row) => Ok(row.try_get::<DateTime<Utc>, _>("expires_at")? > now),
                None => Ok(false),
            };
        };
        let kind: String = row.try_get("kind")?;
        let scopes: Vec<String> = row.try_get("scopes")?;
        let expires_at: Option<DateTime<Utc>> = row.try_get("expires_at")?;
        let live = expires_at.is_none_or(|at| at > now);
        Ok(match kind.as_str() {
            "admin" => live,
            "api" => live && scopes.iter().any(|scope| scope == api_key_scope),
            _ => false,
        })
    }

    async fn key_administers(
        &self,
        tx: &mut PgConnection,
        key_id: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        for sql in [
            "SELECT 1 FROM keys WHERE id = $1 AND kind = 'admin' \
               AND (expires_at IS NULL OR expires_at > $2) FOR SHARE",
            "SELECT 1 FROM account_sessions s JOIN accounts a ON a.id = s.account_id \
             WHERE s.id = $1 AND a.role = 'admin' AND s.expires_at > $2 FOR SHARE",
        ] {
            let found = sqlx::query(sql).persistent(false).bind(key_id).bind(now);
            if found.fetch_optional(&mut *tx).await?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// PostgreSQL's message for a statement cancelled because someone asked (`pg_cancel_backend`):
/// the one `57014` that is not a timeout.
const CANCEL_REQUESTED: &str = "canceling statement due to user request";

fn failed(error: sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = &error {
        match database.code().as_deref() {
            Some("55P03") => return StoreError::LockTimeout,
            // Cancelled: by the `statement_timeout` of a read's deadline (`begin`), or at someone's
            // request, which fails the statement as any other error does. A request worded
            // otherwise (another `lc_messages`) is read as the timeout.
            Some("57014") if database.message() != CANCEL_REQUESTED => return StoreError::TimedOut,
            Some("23505") => {
                return StoreError::Conflict {
                    constraint: database.constraint().unwrap_or_default().to_owned(),
                }
            }
            _ => {}
        }
    }
    StoreError::Failed(error.to_string())
}

#[async_trait]
impl ObservationStore for PgObservations {
    async fn begin(&self) -> StoreResult<Box<dyn ObservationTx>> {
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // Reads given a deadline (`reads_due_by`) end there in PostgreSQL itself: a statement
        // still waiting or running is cancelled, and its connection comes back to the pool.
        let setup = match struct_api::observations::store::read_time_left() {
            Some(left) => sqlx::query(
                "SELECT set_config('search_path', $1, true), set_config('statement_timeout', $2, true)",
            )
            .bind(self.schema.name())
            .bind(format!("{}ms", left.as_millis().max(1))),
            None => sqlx::query("SELECT set_config('search_path', $1, true)").bind(self.schema.name()),
        };
        setup
            .persistent(false)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        Ok(Box::new(PgTx {
            tx,
            keys_here: self.keys_here,
            surroundings: self.surroundings.clone(),
        }))
    }
}

struct PgTx {
    tx: Transaction<'static, Postgres>,
    keys_here: bool,
    surroundings: Arc<dyn Surroundings>,
}

const SCOPE: &str = "id, service, environment, incarnation, head_revision, baseline_revision, \
    ready_revision, ready_artifact_id, created_at, updated_at, archived_at, archive_version";
const OBSERVATION: &str =
    "scope_id, logical_id, incarnation, baseline_revision, enabled, stop_serial, description, created_at, updated_at";
const MEMBERSHIP: &str =
    "token, scope_id, logical_id, definition_id, overlay_id, position, retirement_generation, description";
const OVERLAY: &str =
    "scope_id, overlay_id, revision, expires_at, expiry_generation, ended_at, preview_id, created_at, updated_at";
const DEFINITION: &str =
    "id, content_digest, artifact_format, language_version, normalization_version, artifact_json";
const DRAFT: &str =
    "id, scope_id, target_kind, target_overlay_id, expected_target_revision, dependencies, \
    completion, operations, validation, created_by, creator, created_at";
const PUBLICATION: &str =
    "id, scope_id, draft_id, revision, target_revision, expires_at, published_by, publisher, created_at";
const OUTBOX: &str =
    "id, scope_id, publication_id, revision, attempts, lease_expires_at, completed_at, created_at";
const ARTIFACT_HEAD: &str =
    "id, scope_id, scope_incarnation, format, kind, revision, base_artifact_id, \
    compressed_bytes, decoded_bytes, payload_sha256, blob_key, created_at";
/// A package's build finished: its publication's outbox entry is complete.
const FINISHED_BUILD: &str = "EXISTS (SELECT 1 FROM observation_publications p \
    JOIN observation_outbox o ON o.publication_id = p.id \
    WHERE p.scope_id = a.scope_id AND p.revision = a.revision \
      AND o.scope_id = p.scope_id AND o.revision = p.revision AND o.completed_at IS NOT NULL)";

fn scope_row(row: &PgRow) -> Result<ScopeRow, sqlx::Error> {
    Ok(ScopeRow {
        id: row.try_get("id")?,
        service: row.try_get("service")?,
        environment: row.try_get("environment")?,
        incarnation: row.try_get("incarnation")?,
        head_revision: row.try_get("head_revision")?,
        baseline_revision: row.try_get("baseline_revision")?,
        ready_revision: row.try_get("ready_revision")?,
        ready_artifact_id: row.try_get("ready_artifact_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        archived_at: row.try_get("archived_at")?,
        archive_version: row.try_get("archive_version")?,
    })
}

fn observation_row(row: &PgRow) -> Result<ObservationRow, sqlx::Error> {
    Ok(ObservationRow {
        scope_id: row.try_get("scope_id")?,
        logical_id: row.try_get("logical_id")?,
        incarnation: row.try_get("incarnation")?,
        baseline_revision: row.try_get("baseline_revision")?,
        enabled: row.try_get("enabled")?,
        stop_serial: row.try_get("stop_serial")?,
        description: row.try_get("description")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn membership_row(row: &PgRow) -> Result<MembershipRow, sqlx::Error> {
    Ok(MembershipRow {
        token: row.try_get("token")?,
        scope_id: row.try_get("scope_id")?,
        logical_id: row.try_get("logical_id")?,
        definition_id: row.try_get("definition_id")?,
        overlay_id: row.try_get("overlay_id")?,
        position: row.try_get("position")?,
        retirement_generation: row.try_get("retirement_generation")?,
        description: row.try_get("description")?,
    })
}

fn overlay_row(row: &PgRow) -> Result<OverlayRow, sqlx::Error> {
    Ok(OverlayRow {
        scope_id: row.try_get("scope_id")?,
        overlay_id: row.try_get("overlay_id")?,
        revision: row.try_get("revision")?,
        expires_at: row.try_get("expires_at")?,
        expiry_generation: row.try_get("expiry_generation")?,
        ended_at: row.try_get("ended_at")?,
        preview_id: row.try_get("preview_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn definition_row(row: &PgRow) -> Result<DefinitionRow, sqlx::Error> {
    Ok(DefinitionRow {
        id: row.try_get("id")?,
        content_digest: row.try_get("content_digest")?,
        artifact_format: row.try_get("artifact_format")?,
        language_version: row.try_get("language_version")?,
        normalization_version: row.try_get("normalization_version")?,
        artifact_json: row.try_get("artifact_json")?,
    })
}

fn draft_row(row: &PgRow) -> Result<DraftRow, sqlx::Error> {
    Ok(DraftRow {
        id: row.try_get("id")?,
        scope_id: row.try_get("scope_id")?,
        target_kind: row.try_get("target_kind")?,
        target_overlay_id: row.try_get("target_overlay_id")?,
        expected_target_revision: row.try_get("expected_target_revision")?,
        dependencies: row.try_get("dependencies")?,
        completion: row.try_get("completion")?,
        operations: row.try_get("operations")?,
        validation: row.try_get("validation")?,
        created_by: row.try_get("created_by")?,
        creator: row.try_get("creator")?,
        created_at: row.try_get("created_at")?,
    })
}

fn publication_row(row: &PgRow) -> Result<PublicationRow, sqlx::Error> {
    Ok(PublicationRow {
        id: row.try_get("id")?,
        scope_id: row.try_get("scope_id")?,
        draft_id: row.try_get("draft_id")?,
        revision: row.try_get("revision")?,
        target_revision: row.try_get("target_revision")?,
        expires_at: row.try_get("expires_at")?,
        published_by: row.try_get("published_by")?,
        publisher: row.try_get("publisher")?,
        created_at: row.try_get("created_at")?,
    })
}

fn outbox_row(row: &PgRow) -> Result<OutboxRow, sqlx::Error> {
    Ok(OutboxRow {
        id: row.try_get("id")?,
        scope_id: row.try_get("scope_id")?,
        publication_id: row.try_get("publication_id")?,
        revision: row.try_get("revision")?,
        attempts: row.try_get("attempts")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        completed_at: row.try_get("completed_at")?,
        created_at: row.try_get("created_at")?,
    })
}

fn artifact_row(row: &PgRow, with_payload: bool) -> Result<ArtifactRow, sqlx::Error> {
    Ok(ArtifactRow {
        id: row.try_get("id")?,
        scope_id: row.try_get("scope_id")?,
        scope_incarnation: row.try_get("scope_incarnation")?,
        format: row.try_get("format")?,
        kind: row.try_get("kind")?,
        revision: row.try_get("revision")?,
        base_artifact_id: row.try_get("base_artifact_id")?,
        compressed_bytes: row.try_get("compressed_bytes")?,
        decoded_bytes: row.try_get("decoded_bytes")?,
        payload_sha256: row.try_get("payload_sha256")?,
        blob_key: row.try_get("blob_key")?,
        payload: if with_payload {
            row.try_get("payload")?
        } else {
            None
        },
        created_at: row.try_get("created_at")?,
    })
}

macro_rules! query {
    ($sql:literal) => {
        sqlx::query($sql).persistent(false)
    };
    ($sql:expr) => {
        sqlx::query(sqlx::AssertSqlSafe::<&str>($sql)).persistent(false)
    };
}

impl PgTx {
    async fn rows(
        &mut self,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
    ) -> StoreResult<Vec<PgRow>> {
        query.fetch_all(&mut *self.tx).await.map_err(failed)
    }

    async fn row(
        &mut self,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
    ) -> StoreResult<Option<PgRow>> {
        query.fetch_optional(&mut *self.tx).await.map_err(failed)
    }

    async fn run(
        &mut self,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
    ) -> StoreResult<u64> {
        Ok(query
            .execute(&mut *self.tx)
            .await
            .map_err(failed)?
            .rows_affected())
    }

    /// The rows of a read of where capture began, given at most a second, as the hosted API gives
    /// it: the timeout is set in a savepoint that ends with the read, so it bounds nothing else.
    async fn origin_rows(
        &mut self,
        query: sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments>,
    ) -> StoreResult<Vec<PgRow>> {
        self.run(query!("SAVEPOINT capture_origins")).await?;
        self.run(query!(
            "SELECT set_config('statement_timeout', '1000ms', true)"
        ))
        .await?;
        let rows = self.rows(query).await?;
        self.run(query!("ROLLBACK TO SAVEPOINT capture_origins"))
            .await?;
        self.run(query!("RELEASE SAVEPOINT capture_origins"))
            .await?;
        Ok(rows)
    }
}

/// A row of [`PgTx::origin_rows`]: the change's Observation, and the publication and draft that
/// committed it.
fn capture_origin(row: &PgRow) -> Result<CaptureOrigin, sqlx::Error> {
    Ok(CaptureOrigin {
        observation_id: row.try_get("observation_id")?,
        publisher: row.try_get("publisher")?,
        published_by: row.try_get("published_by")?,
        operations: row.try_get("operations")?,
        target_overlay_id: row.try_get("target_overlay_id")?,
        ..CaptureOrigin::default()
    })
}

fn decode<T>(
    rows: Vec<PgRow>,
    map: impl Fn(&PgRow) -> Result<T, sqlx::Error>,
) -> StoreResult<Vec<T>> {
    rows.iter().map(|row| map(row).map_err(failed)).collect()
}

#[async_trait]
impl ObservationTx for PgTx {
    async fn now(&mut self) -> StoreResult<DateTime<Utc>> {
        let row = self.row(query!("SELECT clock_timestamp() AS now")).await?;
        row.ok_or_else(|| StoreError::Failed("no time".into()))?
            .try_get("now")
            .map_err(failed)
    }

    async fn set_lock_timeout(&mut self, milliseconds: u64) -> StoreResult<()> {
        self.run(
            query!("SELECT set_config('lock_timeout', $1, true)").bind(format!("{milliseconds}ms")),
        )
        .await
        .map(drop)
    }

    async fn commit(self: Box<Self>) -> StoreResult<()> {
        self.tx.commit().await.map_err(failed)
    }

    async fn rollback(self: Box<Self>) -> StoreResult<()> {
        self.tx.rollback().await.map_err(failed)
    }

    async fn get_or_create_scope(
        &mut self,
        service: &str,
        environment: &str,
        id: &str,
        incarnation: &str,
    ) -> StoreResult<ScopeRow> {
        self.run(
            query!(
                "INSERT INTO observation_scopes (id, service, environment, incarnation) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (service, environment) DO NOTHING"
            )
            .bind(id)
            .bind(service)
            .bind(environment)
            .bind(incarnation),
        )
        .await?;
        self.find_scope(service, environment)
            .await?
            .ok_or_else(|| StoreError::Failed("the scope is missing after its insert".into()))
    }

    async fn scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>> {
        let sql = format!("SELECT {SCOPE} FROM observation_scopes WHERE id = $1");
        let row = self.row(query!(&sql).bind(scope_id)).await?;
        row.as_ref().map(scope_row).transpose().map_err(failed)
    }

    async fn find_scope(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<ScopeRow>> {
        let sql = format!(
            "SELECT {SCOPE} FROM observation_scopes WHERE service = $1 AND environment = $2"
        );
        let row = self
            .row(query!(&sql).bind(service).bind(environment))
            .await?;
        row.as_ref().map(scope_row).transpose().map_err(failed)
    }

    async fn list_scopes(&mut self, include_archived: bool) -> StoreResult<Vec<ScopeRow>> {
        let sql = format!(
            "SELECT {SCOPE} FROM observation_scopes WHERE ($1 OR archived_at IS NULL) ORDER BY service, environment"
        );
        let rows = self.rows(query!(&sql).bind(include_archived)).await?;
        decode(rows, scope_row)
    }

    async fn lock_scope(&mut self, scope_id: &str) -> StoreResult<Option<ScopeRow>> {
        // Key-share compatible, so a draft or an artifact naming the scope doesn't wait for it.
        let sql = format!("SELECT {SCOPE} FROM observation_scopes WHERE id = $1 FOR NO KEY UPDATE");
        let row = self.row(query!(&sql).bind(scope_id)).await?;
        row.as_ref().map(scope_row).transpose().map_err(failed)
    }

    async fn allocate_revision(&mut self, scope_id: &str) -> StoreResult<i64> {
        let row = self
            .row(
                query!(
                    "UPDATE observation_scopes SET head_revision = head_revision + 1, updated_at = now() \
                     WHERE id = $1 RETURNING head_revision"
                )
                .bind(scope_id),
            )
            .await?
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        row.try_get("head_revision").map_err(failed)
    }

    async fn advance_baseline(
        &mut self,
        scope_id: &str,
        expected: i64,
    ) -> StoreResult<Option<i64>> {
        let row = self
            .row(
                query!(
                    "UPDATE observation_scopes SET baseline_revision = baseline_revision + 1, updated_at = now() \
                     WHERE id = $1 AND baseline_revision = $2 RETURNING baseline_revision"
                )
                .bind(scope_id)
                .bind(expected),
            )
            .await?;
        row.map(|row| row.try_get("baseline_revision"))
            .transpose()
            .map_err(failed)
    }

    async fn archive_scope(&mut self, scope_id: &str, at: DateTime<Utc>) -> StoreResult<ScopeRow> {
        let sql = format!(
            "UPDATE observation_scopes SET archived_at = $2, archive_version = archive_version + 1, \
             updated_at = now() WHERE id = $1 RETURNING {SCOPE}"
        );
        let row = self
            .row(query!(&sql).bind(scope_id).bind(at))
            .await?
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        scope_row(&row).map_err(failed)
    }

    async fn reopen_scope(&mut self, scope_id: &str) -> StoreResult<()> {
        let updated = self
            .run(
                query!(
                    "UPDATE observation_scopes SET archived_at = NULL, updated_at = now() WHERE id = $1"
                )
                .bind(scope_id),
            )
            .await?;
        if updated == 0 {
            return Err(StoreError::Failed("no such scope".into()));
        }
        Ok(())
    }

    async fn advance_archive_version(&mut self, scope_id: &str) -> StoreResult<ScopeRow> {
        let sql = format!(
            "UPDATE observation_scopes SET archive_version = archive_version + 1, updated_at = now() \
             WHERE id = $1 RETURNING {SCOPE}"
        );
        let row = self
            .row(query!(&sql).bind(scope_id))
            .await?
            .ok_or_else(|| StoreError::Failed("no such scope".into()))?;
        scope_row(&row).map_err(failed)
    }

    async fn definitions(&mut self, ids: &[String]) -> StoreResult<Vec<DefinitionRow>> {
        let sql = format!("SELECT {DEFINITION} FROM observation_definitions WHERE id = ANY($1)");
        let rows = self.rows(query!(&sql).bind(ids)).await?;
        decode(rows, definition_row)
    }

    async fn existing_definition_ids(&mut self, ids: &[String]) -> StoreResult<HashSet<String>> {
        let rows = self
            .rows(query!("SELECT id FROM observation_definitions WHERE id = ANY($1)").bind(ids))
            .await?;
        rows.iter()
            .map(|row| row.try_get("id").map_err(failed))
            .collect()
    }

    async fn definitions_by_digest(
        &mut self,
        normalization_version: &str,
        digests: &[String],
    ) -> StoreResult<Vec<DefinitionRow>> {
        let sql = format!(
            "SELECT {DEFINITION} FROM observation_definitions WHERE normalization_version = $1 AND content_digest = ANY($2)"
        );
        let rows = self
            .rows(query!(&sql).bind(normalization_version).bind(digests))
            .await?;
        decode(rows, definition_row)
    }

    async fn create_or_get_definition(
        &mut self,
        definition: DefinitionRow,
    ) -> StoreResult<Option<DefinitionRow>> {
        self.run(
            query!(
                "INSERT INTO observation_definitions \
                 (id, content_digest, artifact_format, language_version, normalization_version, artifact_json) \
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING"
            )
            .bind(&definition.id)
            .bind(&definition.content_digest)
            .bind(&definition.artifact_format)
            .bind(&definition.language_version)
            .bind(&definition.normalization_version)
            .bind(&definition.artifact_json),
        )
        .await?;
        let sql = format!(
            "SELECT {DEFINITION} FROM observation_definitions WHERE normalization_version = $1 AND content_digest = $2"
        );
        let stored = self
            .row(
                query!(&sql)
                    .bind(&definition.normalization_version)
                    .bind(&definition.content_digest),
            )
            .await?
            .as_ref()
            .map(definition_row)
            .transpose()
            .map_err(failed)?;
        let owner: Option<String> = self
            .row(
                query!("SELECT id FROM observation_definitions WHERE id = $1").bind(&definition.id),
            )
            .await?
            .map(|row| row.try_get("id"))
            .transpose()
            .map_err(failed)?;
        Ok(match stored {
            Some(stored) if owner.as_ref().is_none_or(|owner| *owner == stored.id) => Some(stored),
            _ => None,
        })
    }

    async fn definition_sizes(&mut self, ids: &[String]) -> StoreResult<HashMap<String, i64>> {
        let rows = self
            .rows(
                query!("SELECT id, octet_length(artifact_json)::bigint AS size FROM observation_definitions WHERE id = ANY($1)")
                    .bind(ids),
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("id").map_err(failed)?,
                    row.try_get("size").map_err(failed)?,
                ))
            })
            .collect()
    }

    async fn read_configuration(
        &mut self,
        scope_id: &str,
        overlay_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> StoreResult<ConfigurationRows> {
        let sql = format!(
            "SELECT {OVERLAY} FROM observation_overlays WHERE scope_id = $1 \
             AND (overlay_id = $2 OR (ended_at IS NULL AND expires_at > $3)) ORDER BY overlay_id"
        );
        let overlays = decode(
            self.rows(query!(&sql).bind(scope_id).bind(overlay_id).bind(at))
                .await?,
            overlay_row,
        )?;
        let overlay_ids: Vec<String> = overlays.iter().map(|o| o.overlay_id.clone()).collect();
        let rows = self
            .rows(
                query!(
                    "SELECT scope_id, logical_id, overlay_id FROM observation_overlay_reservations \
                     WHERE scope_id = $1 AND overlay_id = ANY($2)"
                )
                .bind(scope_id)
                .bind(&overlay_ids),
            )
            .await?;
        let reservations = decode(rows, |row| {
            Ok(ReservationRow {
                scope_id: row.try_get("scope_id")?,
                logical_id: row.try_get("logical_id")?,
                overlay_id: row.try_get("overlay_id")?,
            })
        })?;
        let sql = format!(
            "SELECT {OBSERVATION} FROM observations o WHERE o.scope_id = $1 AND (o.baseline_revision > 0 \
             OR EXISTS (SELECT 1 FROM observation_memberships m WHERE m.scope_id = o.scope_id \
                        AND m.logical_id = o.logical_id AND m.overlay_id IS NULL) \
             OR EXISTS (SELECT 1 FROM observation_overlay_reservations r WHERE r.scope_id = o.scope_id \
                        AND r.logical_id = o.logical_id AND r.overlay_id = ANY($2))) \
             ORDER BY o.logical_id"
        );
        let observations = decode(
            self.rows(query!(&sql).bind(scope_id).bind(&overlay_ids))
                .await?,
            observation_row,
        )?;
        let sql = format!(
            "SELECT {MEMBERSHIP} FROM observation_memberships WHERE scope_id = $1 \
             AND (overlay_id IS NULL OR overlay_id = ANY($2)) \
             ORDER BY logical_id, overlay_id IS NULL, overlay_id, position"
        );
        let memberships = decode(
            self.rows(query!(&sql).bind(scope_id).bind(&overlay_ids))
                .await?,
            membership_row,
        )?;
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
        let sql = format!(
            "SELECT {OBSERVATION} FROM observations WHERE scope_id = $1 AND logical_id = ANY($2) \
             ORDER BY logical_id FOR UPDATE"
        );
        decode(
            self.rows(query!(&sql).bind(scope_id).bind(logical_ids))
                .await?,
            observation_row,
        )
    }

    async fn add_observation(&mut self, row: ObservationRow) -> StoreResult<bool> {
        let added = self
            .row(
                query!(
                    "INSERT INTO observations (scope_id, logical_id, incarnation, baseline_revision, enabled, \
                     stop_serial, description) VALUES ($1, $2, $3, $4, $5, $6, $7) \
                     ON CONFLICT DO NOTHING RETURNING logical_id"
                )
                .bind(&row.scope_id)
                .bind(&row.logical_id)
                .bind(&row.incarnation)
                .bind(row.baseline_revision)
                .bind(row.enabled)
                .bind(row.stop_serial)
                .bind(&row.description),
            )
            .await?;
        Ok(added.is_some())
    }

    async fn update_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        update: ObservationUpdate,
    ) -> StoreResult<Option<ObservationRow>> {
        let sql = format!(
            "UPDATE observations SET baseline_revision = $5, updated_at = now(), \
             enabled = COALESCE($6, enabled), stop_serial = stop_serial + $7, description = COALESCE($8, description) \
             WHERE scope_id = $1 AND logical_id = $2 AND incarnation = $3 AND baseline_revision = $4 \
             RETURNING {OBSERVATION}"
        );
        let row = self
            .row(
                query!(&sql)
                    .bind(scope_id)
                    .bind(logical_id)
                    .bind(&update.expected_incarnation)
                    .bind(update.expected_baseline_revision)
                    .bind(update.baseline_revision)
                    .bind(update.enabled)
                    .bind(i64::from(update.count_stop))
                    .bind(&update.description),
            )
            .await?;
        row.as_ref()
            .map(observation_row)
            .transpose()
            .map_err(failed)
    }

    async fn remove_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        expected_incarnation: &str,
    ) -> StoreResult<bool> {
        // Its memberships go with it (ON DELETE CASCADE).
        let removed = self
            .row(
                query!(
                    "DELETE FROM observations WHERE scope_id = $1 AND logical_id = $2 AND incarnation = $3 \
                     RETURNING logical_id"
                )
                .bind(scope_id)
                .bind(logical_id)
                .bind(expected_incarnation),
            )
            .await?;
        Ok(removed.is_some())
    }

    async fn replace_memberships(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: Option<&str>,
        entries: &[MembershipEntry],
    ) -> StoreResult<()> {
        self.run(
            query!(
                "DELETE FROM observation_memberships WHERE scope_id = $1 AND logical_id = $2 \
                 AND overlay_id IS NOT DISTINCT FROM $3"
            )
            .bind(scope_id)
            .bind(logical_id)
            .bind(overlay_id),
        )
        .await?;
        for (position, entry) in entries.iter().enumerate() {
            self.run(
                query!(
                    "INSERT INTO observation_memberships (token, scope_id, logical_id, definition_id, owner_kind, \
                     overlay_id, position, retirement_generation, description) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
                )
                .bind(&entry.token)
                .bind(scope_id)
                .bind(logical_id)
                .bind(&entry.definition_id)
                .bind(if overlay_id.is_none() { "baseline" } else { "overlay" })
                .bind(overlay_id)
                .bind(position as i32)
                .bind(entry.retirement_generation)
                .bind(&entry.description),
            )
            .await?;
        }
        Ok(())
    }

    async fn release_observation_reservation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
    ) -> StoreResult<()> {
        self.run(
            query!("DELETE FROM observation_overlay_reservations WHERE scope_id = $1 AND logical_id = $2")
                .bind(scope_id)
                .bind(logical_id),
        )
        .await
        .map(drop)
    }

    async fn create_overlay(&mut self, row: OverlayRow) -> StoreResult<bool> {
        let created = self
            .row(
                query!(
                    "INSERT INTO observation_overlays (scope_id, overlay_id, expires_at, preview_id) \
                     VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING RETURNING overlay_id"
                )
                .bind(&row.scope_id)
                .bind(&row.overlay_id)
                .bind(row.expires_at)
                .bind(&row.preview_id),
            )
            .await?;
        Ok(created.is_some())
    }

    async fn advance_overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
        advance: OverlayAdvance,
    ) -> StoreResult<Option<OverlayRow>> {
        // clock_timestamp(), not now(): a publication that waited for the scope lock must not see
        // an overlay as live after its deadline.
        let sql = format!(
            "UPDATE observation_overlays SET revision = revision + 1, updated_at = now(), \
             expires_at = COALESCE($4, expires_at), \
             expiry_generation = expiry_generation + CASE WHEN $4::timestamptz IS NULL THEN 0 ELSE 1 END, \
             ended_at = CASE WHEN $5 THEN clock_timestamp() ELSE ended_at END \
             WHERE scope_id = $1 AND overlay_id = $2 AND revision = $3 AND ended_at IS NULL \
               AND ($6 OR expires_at > clock_timestamp()) \
             RETURNING {OVERLAY}"
        );
        let row = self
            .row(
                query!(&sql)
                    .bind(scope_id)
                    .bind(overlay_id)
                    .bind(advance.expected_revision)
                    .bind(advance.expires_at)
                    .bind(advance.end)
                    .bind(advance.end && advance.end_after_expiry),
            )
            .await?;
        row.as_ref().map(overlay_row).transpose().map_err(failed)
    }

    async fn reserve_observation(
        &mut self,
        scope_id: &str,
        logical_id: &str,
        overlay_id: &str,
    ) -> StoreResult<bool> {
        // A holder that ended or expired loses the reservation here, by the database's time.
        self.run(
            query!(
                "DELETE FROM observation_overlay_reservations r WHERE r.scope_id = $1 AND r.logical_id = $2 \
                 AND EXISTS (SELECT 1 FROM observation_overlays o WHERE o.scope_id = r.scope_id \
                             AND o.overlay_id = r.overlay_id \
                             AND (o.ended_at IS NOT NULL OR o.expires_at <= clock_timestamp()))"
            )
            .bind(scope_id)
            .bind(logical_id),
        )
        .await?;
        let held = self
            .row(
                query!(
                    "INSERT INTO observation_overlay_reservations (scope_id, logical_id, overlay_id) \
                     SELECT $1, $2, o.overlay_id FROM observation_overlays o \
                     WHERE o.scope_id = $1 AND o.overlay_id = $3 AND o.ended_at IS NULL \
                       AND o.expires_at > clock_timestamp() \
                     ON CONFLICT (scope_id, logical_id) DO UPDATE SET updated_at = now() \
                     WHERE observation_overlay_reservations.overlay_id = EXCLUDED.overlay_id \
                     RETURNING overlay_id"
                )
                .bind(scope_id)
                .bind(logical_id)
                .bind(overlay_id),
            )
            .await?;
        Ok(held.is_some())
    }

    async fn release_overlay_reservations(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<()> {
        self.run(
            query!("DELETE FROM observation_overlay_reservations WHERE scope_id = $1 AND overlay_id = $2")
                .bind(scope_id)
                .bind(overlay_id),
        )
        .await
        .map(drop)
    }

    async fn overlay_creator(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<(Option<Value>, Option<String>)>> {
        let row = self
            .row(
                query!(
                    "SELECT p.publisher, p.published_by FROM observation_publications p \
                     JOIN observation_drafts d ON p.draft_id = d.id \
                     WHERE p.scope_id = $1 AND p.target_revision = 1 AND d.scope_id = $1 \
                       AND d.target_kind = 'overlay' AND d.target_overlay_id = $2 AND d.expected_target_revision = 0"
                )
                .bind(scope_id)
                .bind(overlay_id),
            )
            .await?;
        row.map(|row| Ok((row.try_get("publisher")?, row.try_get("published_by")?)))
            .transpose()
            .map_err(failed)
    }

    async fn removed_observation_ids(
        &mut self,
        scope_id: &str,
        observation_ids: &[String],
    ) -> StoreResult<HashSet<String>> {
        let rows = self
            .rows(
                query!(
                    "SELECT DISTINCT record->>'observationId' AS observation_id FROM observation_history_records \
                     WHERE scope_id = $1 AND entry_kind = 'change' AND record->>'kind' = 'removeObservation' \
                       AND record->>'observationId' = ANY($2)"
                )
                .bind(scope_id)
                .bind(observation_ids),
            )
            .await?;
        rows.iter()
            .map(|row| row.try_get("observation_id").map_err(failed))
            .collect()
    }

    async fn lifetime_origins(
        &mut self,
        scope_id: &str,
        lifetimes: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>> {
        let ids: Vec<String> = lifetimes.keys().cloned().collect();
        let incarnations: Vec<String> = lifetimes.values().cloned().collect();
        let rows = self
            .origin_rows(
                query!(
                    "SELECT DISTINCT ON (h.record->>'incarnation') h.record->>'observationId' AS observation_id, \
                            h.record->>'incarnation' AS incarnation, p.publisher, p.published_by, d.operations, \
                            d.target_overlay_id \
                       FROM observation_history_records h \
                       LEFT JOIN observation_publications p ON p.scope_id = $1 AND p.revision = h.revision \
                       LEFT JOIN observation_drafts d ON d.scope_id = $1 AND d.id = p.draft_id \
                      WHERE h.scope_id = $1 AND h.entry_kind = 'change' AND h.record->>'kind' = 'observation' \
                        AND h.record->>'observationId' = ANY($2) AND h.record->>'incarnation' = ANY($3) \
                      ORDER BY h.record->>'incarnation', h.revision, h.sequence"
                )
                .bind(scope_id)
                .bind(&ids)
                .bind(&incarnations),
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok(CaptureOrigin {
                    incarnation: row.try_get("incarnation")?,
                    ..capture_origin(row)?
                })
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)
    }

    async fn membership_origins(
        &mut self,
        scope_id: &str,
        tokens: &BTreeMap<String, String>,
    ) -> StoreResult<Vec<CaptureOrigin>> {
        let ids: Vec<String> = tokens
            .values()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let wanted: Vec<String> = tokens.keys().cloned().collect();
        let rows = self
            .origin_rows(
                query!(
                    "SELECT DISTINCT ON (m.member->>'token') h.record->>'observationId' AS observation_id, \
                            m.member, p.publisher, p.published_by, d.operations, d.target_overlay_id \
                       FROM observation_history_records h \
                       LEFT JOIN observation_publications p ON p.scope_id = $1 AND p.revision = h.revision \
                       LEFT JOIN observation_drafts d ON d.scope_id = $1 AND d.id = p.draft_id \
                       JOIN LATERAL jsonb_array_elements(h.record->'memberships') AS m(member) ON true \
                      WHERE h.scope_id = $1 AND h.entry_kind = 'change' AND h.record->>'kind' = 'observation' \
                        AND h.record->>'observationId' = ANY($2) AND m.member->>'token' = ANY($3) \
                      ORDER BY m.member->>'token', h.revision, h.sequence"
                )
                .bind(scope_id)
                .bind(&ids)
                .bind(&wanted),
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok(CaptureOrigin {
                    membership: row.try_get("member")?,
                    ..capture_origin(row)?
                })
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)
    }

    async fn preview_attempts(
        &mut self,
        scope_id: &str,
        prefix: &str,
    ) -> StoreResult<Vec<OverlayRow>> {
        let sql = format!(
            "SELECT {OVERLAY} FROM observation_overlays \
             WHERE scope_id = $1 AND starts_with(preview_id, $2)"
        );
        let rows = self.rows(query!(&sql).bind(scope_id).bind(prefix)).await?;
        decode(rows, overlay_row)
    }

    async fn overlay(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<OverlayRow>> {
        let sql = format!(
            "SELECT {OVERLAY} FROM observation_overlays WHERE scope_id = $1 AND overlay_id = $2"
        );
        let row = self
            .row(query!(&sql).bind(scope_id).bind(overlay_id))
            .await?;
        row.as_ref().map(overlay_row).transpose().map_err(failed)
    }

    async fn overlay_published_at(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Option<DateTime<Utc>>> {
        let row = self
            .row(
                query!(
                    "SELECT min(p.created_at) AS published_at FROM observation_publications p \
                     JOIN observation_drafts d ON p.draft_id = d.id \
                     WHERE p.scope_id = $1 AND d.target_overlay_id = $2"
                )
                .bind(scope_id)
                .bind(overlay_id),
            )
            .await?;
        match row {
            Some(row) => row.try_get("published_at").map_err(failed),
            None => Ok(None),
        }
    }

    async fn preview_overlays(
        &mut self,
        as_of: DateTime<Utc>,
        ended_since: Option<DateTime<Utc>>,
        scope_id: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<PreviewOverlay>> {
        // Each overlay with its first publication: the one that created it, at target revision 1.
        let rows = self
            .rows(
                query!(
                    "SELECT o.scope_id, o.overlay_id, o.revision, o.expires_at, o.expiry_generation, \
                     o.ended_at, o.preview_id, o.created_at, o.updated_at, s.service, s.environment, \
                     f.publisher, f.published_by, f.created_at AS published_at \
                     FROM observation_overlays o \
                     JOIN observation_scopes s ON s.id = o.scope_id \
                     LEFT JOIN (SELECT d.scope_id, d.target_overlay_id, p.publisher, p.published_by, p.created_at \
                                FROM observation_drafts d JOIN observation_publications p ON p.draft_id = d.id \
                                WHERE d.target_kind = 'overlay' AND d.expected_target_revision = 0 \
                                  AND p.target_revision = 1) f \
                       ON f.scope_id = o.scope_id AND f.target_overlay_id = o.overlay_id \
                     WHERE o.preview_id IS NOT NULL \
                       AND ((o.ended_at IS NULL AND o.expires_at > $1) \
                            OR least(coalesce(o.ended_at, o.expires_at), o.expires_at) > $2) \
                       AND ($3::varchar IS NULL OR o.scope_id = $3) \
                     ORDER BY o.expires_at DESC, o.scope_id, o.overlay_id \
                     LIMIT $4"
                )
                .bind(as_of)
                .bind(ended_since)
                .bind(scope_id)
                .bind(limit),
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok(PreviewOverlay {
                    overlay: overlay_row(row)?,
                    service: row.try_get("service")?,
                    environment: row.try_get("environment")?,
                    publisher: row.try_get("publisher")?,
                    published_by: row.try_get("published_by")?,
                    published_at: row.try_get("published_at")?,
                })
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)
    }

    async fn overlay_definition_ids(
        &mut self,
        scope_id: &str,
        overlay_id: &str,
    ) -> StoreResult<Vec<String>> {
        let row = self
            .row(
                query!(
                    "SELECT d.operations FROM observation_publications p \
                     JOIN observation_drafts d ON p.draft_id = d.id \
                     WHERE p.scope_id = $1 AND p.target_revision = 1 AND d.scope_id = $1 \
                       AND d.target_kind = 'overlay' AND d.target_overlay_id = $2 \
                       AND d.expected_target_revision = 0"
                )
                .bind(scope_id)
                .bind(overlay_id),
            )
            .await?;
        let operations: Option<Value> = row
            .map(|row| row.try_get("operations"))
            .transpose()
            .map_err(failed)?;
        Ok(operations
            .map(|operations| added_definition_ids(&operations))
            .unwrap_or_default())
    }

    async fn draft_admission(&mut self) -> StoreResult<DraftAdmission> {
        self.surroundings
            .draft_admission(&mut self.tx)
            .await
            .map_err(failed)
    }

    async fn create_draft(&mut self, row: DraftRow) -> StoreResult<DraftRow> {
        let sql = format!(
            "INSERT INTO observation_drafts (id, scope_id, target_kind, target_overlay_id, expected_target_revision, \
             dependencies, completion, operations, validation, created_by, creator) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {DRAFT}"
        );
        let stored = self
            .row(
                query!(&sql)
                    .bind(&row.id)
                    .bind(&row.scope_id)
                    .bind(&row.target_kind)
                    .bind(&row.target_overlay_id)
                    .bind(row.expected_target_revision)
                    .bind(&row.dependencies)
                    .bind(&row.completion)
                    .bind(&row.operations)
                    .bind(&row.validation)
                    .bind(&row.created_by)
                    .bind(&row.creator),
            )
            .await?
            .ok_or_else(|| StoreError::Failed("the draft was not stored".into()))?;
        draft_row(&stored).map_err(failed)
    }

    async fn draft(&mut self, draft_id: &str) -> StoreResult<Option<DraftRow>> {
        let sql = format!("SELECT {DRAFT} FROM observation_drafts WHERE id = $1");
        let row = self.row(query!(&sql).bind(draft_id)).await?;
        row.as_ref().map(draft_row).transpose().map_err(failed)
    }

    async fn publication_for_draft(
        &mut self,
        draft_id: &str,
    ) -> StoreResult<Option<PublicationRow>> {
        let sql = format!("SELECT {PUBLICATION} FROM observation_publications WHERE draft_id = $1");
        let row = self.row(query!(&sql).bind(draft_id)).await?;
        row.as_ref()
            .map(publication_row)
            .transpose()
            .map_err(failed)
    }

    async fn publication(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<PublicationRow>> {
        let sql = format!("SELECT {PUBLICATION} FROM observation_publications WHERE scope_id = $1 AND revision = $2");
        let row = self.row(query!(&sql).bind(scope_id).bind(revision)).await?;
        row.as_ref()
            .map(publication_row)
            .transpose()
            .map_err(failed)
    }

    async fn record_publication(
        &mut self,
        row: PublicationRow,
    ) -> StoreResult<(PublicationRow, bool)> {
        // A concurrent publication of the same draft waits on the unique key for the winner.
        let sql = format!(
            "INSERT INTO observation_publications (id, scope_id, draft_id, revision, target_revision, expires_at, \
             published_by, publisher, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (draft_id) DO NOTHING RETURNING {PUBLICATION}"
        );
        let created = self
            .row(
                query!(&sql)
                    .bind(&row.id)
                    .bind(&row.scope_id)
                    .bind(&row.draft_id)
                    .bind(row.revision)
                    .bind(row.target_revision)
                    .bind(row.expires_at)
                    .bind(&row.published_by)
                    .bind(&row.publisher)
                    .bind(row.created_at),
            )
            .await?;
        if let Some(created) = created {
            return Ok((publication_row(&created).map_err(failed)?, true));
        }
        let original = self
            .publication_for_draft(&row.draft_id)
            .await?
            .ok_or_else(|| {
                StoreError::Failed("the publication conflicted but can't be read".into())
            })?;
        Ok((original, false))
    }

    async fn append_history(
        &mut self,
        scope_id: &str,
        entry_kind: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()> {
        let mut all = Vec::with_capacity(records.len() + 1);
        if entry_kind == "checkpoint" {
            all.push(serde_json::json!({"kind": "checkpointStart"}));
        }
        all.extend(records.iter().cloned());
        for (sequence, record) in all.iter().enumerate() {
            self.run(
                query!(
                    "INSERT INTO observation_history_records (scope_id, entry_kind, revision, sequence, record) \
                     VALUES ($1, $2, $3, $4, $5)"
                )
                .bind(scope_id)
                .bind(entry_kind)
                .bind(revision)
                .bind(sequence as i32)
                .bind(record),
            )
            .await?;
        }
        Ok(())
    }

    async fn enqueue_outbox(&mut self, publication: &PublicationRow, id: &str) -> StoreResult<()> {
        self.run(
            query!("INSERT INTO observation_outbox (id, scope_id, publication_id, revision) VALUES ($1, $2, $3, $4)")
                .bind(id)
                .bind(&publication.scope_id)
                .bind(&publication.id)
                .bind(publication.revision),
        )
        .await
        .map(drop)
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
        let keys: Vec<i64> = by_key.keys().copied().collect();
        for batch in keys.chunks(1000) {
            let rows = self
                .rows(
                    query!("SELECT encoding_key, encoding_id FROM observation_encodings WHERE encoding_key = ANY($1)")
                        .bind(batch),
                )
                .await?;
            for row in rows {
                let key: i64 = row.try_get("encoding_key").map_err(failed)?;
                let stored: String = row.try_get("encoding_id").map_err(failed)?;
                if let Some(candidate) = by_key.get(&key) {
                    if *candidate != stored {
                        found.push((candidate.clone(), stored));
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
        key_id: &str,
        api_key_scope: &str,
        now: DateTime<Utc>,
    ) -> StoreResult<bool> {
        if !self.keys_here {
            return Ok(true);
        }
        self.surroundings
            .key_permits(&mut self.tx, key_id, api_key_scope, now)
            .await
            .map_err(failed)
    }

    async fn key_administers(&mut self, key_id: &str, now: DateTime<Utc>) -> StoreResult<bool> {
        if !self.keys_here {
            return Ok(true);
        }
        self.surroundings
            .key_administers(&mut self.tx, key_id, now)
            .await
            .map_err(failed)
    }

    async fn claim_outbox(&mut self, limit: i64, lease: Duration) -> StoreResult<Vec<OutboxRow>> {
        let sql = format!(
            "WITH claimable AS (SELECT id FROM observation_outbox WHERE completed_at IS NULL \
               AND (lease_expires_at IS NULL OR lease_expires_at <= now()) \
               ORDER BY attempts, created_at, id LIMIT $1 FOR UPDATE SKIP LOCKED) \
             UPDATE observation_outbox o SET lease_expires_at = now() + make_interval(secs => $2), \
               attempts = o.attempts + 1, updated_at = now() \
             FROM claimable c WHERE o.id = c.id \
             RETURNING {}",
            OUTBOX
                .split(", ")
                .map(|c| format!("o.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut claimed = decode(
            self.rows(
                query!(&sql)
                    .bind(limit)
                    .bind(lease.num_milliseconds() as f64 / 1000.0),
            )
            .await?,
            outbox_row,
        )?;
        claimed.sort_by(|a, b| {
            (a.attempts, a.created_at, &a.id).cmp(&(b.attempts, b.created_at, &b.id))
        });
        Ok(claimed)
    }

    async fn has_claimable_outbox(&mut self) -> StoreResult<bool> {
        let row = self
            .row(query!(
                "SELECT EXISTS (SELECT 1 FROM observation_outbox WHERE completed_at IS NULL \
                 AND (lease_expires_at IS NULL OR lease_expires_at <= now())) AS waiting"
            ))
            .await?
            .ok_or_else(|| StoreError::Failed("no answer".into()))?;
        row.try_get("waiting").map_err(failed)
    }

    async fn history_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .row(
                query!(
                    "SELECT max(revision) AS checkpoint FROM observation_history_records WHERE scope_id = $1 \
                     AND entry_kind = 'checkpoint' AND sequence = 0 AND revision <= $2"
                )
                .bind(scope_id)
                .bind(revision),
            )
            .await?
            .map(|row| row.try_get("checkpoint"))
            .transpose()
            .map_err(failed)?
            .flatten())
    }

    async fn history_page(
        &mut self,
        scope_id: &str,
        checkpoint: i64,
        revision: i64,
        after: (i64, i32),
        limit: i64,
    ) -> StoreResult<Vec<(i64, i32, Value)>> {
        let rows = self
            .rows(
                query!(
                    "SELECT revision, sequence, record FROM observation_history_records WHERE scope_id = $1 \
                     AND ((entry_kind = 'checkpoint' AND revision = $2) \
                          OR (entry_kind = 'change' AND revision > $2 AND revision <= $3)) \
                     AND (revision, sequence) > ($4, $5) ORDER BY revision, sequence LIMIT $6"
                )
                .bind(scope_id)
                .bind(checkpoint)
                .bind(revision)
                .bind(after.0)
                .bind(after.1)
                .bind(limit),
            )
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("revision").map_err(failed)?,
                    row.try_get("sequence").map_err(failed)?,
                    row.try_get("record").map_err(failed)?,
                ))
            })
            .collect()
    }

    async fn create_artifact(
        &mut self,
        artifact: ArtifactRow,
        encodings: &[(String, String)],
    ) -> StoreResult<StoredArtifact> {
        let mut stored_encodings = false;
        for batch in encodings.chunks(1000) {
            let ids: Vec<&str> = batch.iter().map(|(id, _)| id.as_str()).collect();
            let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
            let inserted = self
                .rows(
                    query!(
                        "INSERT INTO observation_encodings (encoding_id, definition_json) \
                         SELECT * FROM unnest($1::varchar[], $2::text[]) \
                         ON CONFLICT (encoding_id) DO NOTHING RETURNING encoding_id"
                    )
                    .bind(&ids)
                    .bind(&texts),
                )
                .await?;
            stored_encodings |= !inserted.is_empty();
        }
        let created = self
            .row(
                query!(
                    "INSERT INTO observation_artifacts (id, scope_id, scope_incarnation, format, kind, revision, \
                     base_artifact_id, compressed_bytes, decoded_bytes, payload_sha256, payload) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT DO NOTHING RETURNING id"
                )
                .bind(&artifact.id)
                .bind(&artifact.scope_id)
                .bind(&artifact.scope_incarnation)
                .bind(&artifact.format)
                .bind(&artifact.kind)
                .bind(artifact.revision)
                .bind(&artifact.base_artifact_id)
                .bind(artifact.compressed_bytes)
                .bind(artifact.decoded_bytes)
                .bind(&artifact.payload_sha256)
                .bind(&artifact.payload),
            )
            .await?;
        if created.is_some() || stored_encodings {
            // Each package counts once, with the encodings it stored: a reader that sees the same
            // version before and after a query saw every encoding in use.
            self.run(query!(
                "INSERT INTO observation_encoding_versions (version) VALUES (1) \
                 ON CONFLICT ((true)) DO UPDATE SET version = observation_encoding_versions.version + 1, updated_at = now()"
            ))
            .await?;
        }
        let sql = format!(
            "SELECT {ARTIFACT_HEAD}, payload FROM observation_artifacts WHERE scope_id = $1 AND revision = $2 \
             AND kind = $3 AND base_artifact_id IS NOT DISTINCT FROM $4"
        );
        let stored = self
            .row(
                query!(&sql)
                    .bind(&artifact.scope_id)
                    .bind(artifact.revision)
                    .bind(&artifact.kind)
                    .bind(&artifact.base_artifact_id),
            )
            .await?
            .as_ref()
            .map(|row| artifact_row(row, true))
            .transpose()
            .map_err(failed)?;
        let owner: Option<String> = self
            .row(query!("SELECT id FROM observation_artifacts WHERE id = $1").bind(&artifact.id))
            .await?
            .map(|row| row.try_get("id"))
            .transpose()
            .map_err(failed)?;
        match stored {
            Some(stored) if owner.as_ref().is_none_or(|owner| *owner == stored.id) => {
                Ok(StoredArtifact {
                    artifact: stored,
                    created: created.is_some(),
                })
            }
            _ => Err(StoreError::Conflict {
                constraint: "observation_artifacts_pkey".into(),
            }),
        }
    }

    async fn artifact(
        &mut self,
        artifact_id: &str,
        with_payload: bool,
    ) -> StoreResult<Option<ArtifactRow>> {
        let sql = format!(
            "SELECT {ARTIFACT_HEAD}, {} AS payload FROM observation_artifacts WHERE id = $1",
            if with_payload {
                "CASE WHEN blob_key IS NULL THEN payload ELSE NULL END"
            } else {
                "NULL::bytea"
            }
        );
        let row = self.row(query!(&sql).bind(artifact_id)).await?;
        row.as_ref()
            .map(|row| artifact_row(row, with_payload))
            .transpose()
            .map_err(failed)
    }

    async fn finish_artifact_build(
        &mut self,
        entry: &OutboxRow,
        artifact_id: &str,
    ) -> StoreResult<()> {
        // Forward only: a slow build can't replace a newer ready package.
        self.run(
            query!(
                "UPDATE observation_scopes SET ready_revision = $2, ready_artifact_id = $3, updated_at = now() \
                 WHERE id = $1 AND (ready_revision IS NULL OR ready_revision < $2) \
                 AND EXISTS (SELECT 1 FROM observation_artifacts WHERE id = $3 AND kind = 'full')"
            )
            .bind(&entry.scope_id)
            .bind(entry.revision)
            .bind(artifact_id),
        )
        .await?;
        self.run(
            query!(
                "UPDATE observation_outbox SET completed_at = now(), updated_at = now() \
                 WHERE id = $1 AND scope_id = $2 AND revision = $3 AND completed_at IS NULL"
            )
            .bind(&entry.id)
            .bind(&entry.scope_id)
            .bind(entry.revision),
        )
        .await
        .map(drop)
    }

    async fn create_checkpoint(
        &mut self,
        scope_id: &str,
        revision: i64,
        records: &[Value],
    ) -> StoreResult<()> {
        let marker = self
            .row(
                query!(
                    "INSERT INTO observation_history_records (scope_id, entry_kind, revision, sequence, record) \
                     VALUES ($1, 'checkpoint', $2, 0, '{\"kind\": \"checkpointStart\"}'::jsonb) \
                     ON CONFLICT DO NOTHING RETURNING sequence"
                )
                .bind(scope_id)
                .bind(revision),
            )
            .await?;
        if marker.is_none() {
            return Ok(());
        }
        for (index, record) in records.iter().enumerate() {
            self.run(
                query!(
                    "INSERT INTO observation_history_records (scope_id, entry_kind, revision, sequence, record) \
                     VALUES ($1, 'checkpoint', $2, $3, $4)"
                )
                .bind(scope_id)
                .bind(revision)
                .bind(index as i32 + 1)
                .bind(record),
            )
            .await?;
        }
        Ok(())
    }

    async fn full_artifact_id(
        &mut self,
        scope_id: &str,
        revision: i64,
    ) -> StoreResult<Option<String>> {
        let sql = format!(
            "SELECT a.id FROM observation_artifacts a WHERE a.scope_id = $1 AND a.revision = $2 \
             AND a.kind = 'full' AND {FINISHED_BUILD}"
        );
        let row = self.row(query!(&sql).bind(scope_id).bind(revision)).await?;
        row.map(|row| row.try_get("id")).transpose().map_err(failed)
    }

    async fn runtime_snapshot(
        &mut self,
        service: &str,
        environment: &str,
    ) -> StoreResult<Option<RuntimeSnapshot>> {
        let scope_columns = SCOPE
            .split(", ")
            .map(|c| format!("s.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let artifact_columns: Vec<String> = ARTIFACT_HEAD
            .split(", ")
            .map(|c| format!("a.{c} AS a_{c}"))
            .collect();
        let sql = format!(
            "SELECT {scope_columns}, {}, clock_timestamp() AS now \
             FROM observation_scopes s LEFT JOIN observation_artifacts a ON a.id = s.ready_artifact_id \
               AND a.scope_id = s.id AND a.revision = s.ready_revision AND a.scope_incarnation = s.incarnation \
               AND a.kind = 'full' AND {FINISHED_BUILD} \
             WHERE s.service = $1 AND s.environment = $2",
            artifact_columns.join(", ")
        );
        let Some(row) = self
            .row(query!(&sql).bind(service).bind(environment))
            .await?
        else {
            return Ok(None);
        };
        let scope = scope_row(&row).map_err(failed)?;
        let artifact_id: Option<String> = row.try_get("a_id").map_err(failed)?;
        let artifact = match artifact_id {
            None => None,
            Some(id) => Some(ArtifactRow {
                id,
                scope_id: row.try_get("a_scope_id").map_err(failed)?,
                scope_incarnation: row.try_get("a_scope_incarnation").map_err(failed)?,
                format: row.try_get("a_format").map_err(failed)?,
                kind: row.try_get("a_kind").map_err(failed)?,
                revision: row.try_get("a_revision").map_err(failed)?,
                base_artifact_id: row.try_get("a_base_artifact_id").map_err(failed)?,
                compressed_bytes: row.try_get("a_compressed_bytes").map_err(failed)?,
                decoded_bytes: row.try_get("a_decoded_bytes").map_err(failed)?,
                payload_sha256: row.try_get("a_payload_sha256").map_err(failed)?,
                blob_key: row.try_get("a_blob_key").map_err(failed)?,
                payload: None,
                created_at: row.try_get("a_created_at").map_err(failed)?,
            }),
        };
        let now: DateTime<Utc> = row.try_get("now").map_err(failed)?;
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
        let columns: Vec<String> = ARTIFACT_HEAD
            .split(", ")
            .map(|c| format!("a.{c}"))
            .collect();
        let sql = format!(
            "SELECT {}, CASE WHEN a.blob_key IS NULL THEN a.payload ELSE NULL END AS payload \
             FROM observation_artifacts a JOIN observation_scopes s ON s.id = a.scope_id \
             WHERE a.id = $3 AND a.kind = 'full' AND s.service = $1 AND s.environment = $2 \
               AND a.scope_incarnation = s.incarnation AND {FINISHED_BUILD}",
            columns.join(", ")
        );
        let row = self
            .row(
                query!(&sql)
                    .bind(service)
                    .bind(environment)
                    .bind(artifact_id),
            )
            .await?;
        row.as_ref()
            .map(|row| artifact_row(row, true))
            .transpose()
            .map_err(failed)
    }

    async fn record_client_runtime(
        &mut self,
        service: &str,
        environment: &str,
        runtime: &str,
    ) -> StoreResult<()> {
        // Optional: wait at most half a second for a lock, and run at most that long.
        self.run(query!(
            "SELECT set_config('lock_timeout', '500ms', true), set_config('statement_timeout', '500ms', true)"
        ))
        .await?;
        self.run(
            query!(
                "INSERT INTO observation_client_runtimes (service, environment, runtime) VALUES ($1, $2, $3) \
                 ON CONFLICT (service, environment, runtime) DO NOTHING"
            )
            .bind(service)
            .bind(environment)
            .bind(runtime),
        )
        .await
        .map(drop)
    }

    async fn encodings(&mut self, encoding_ids: &[String]) -> StoreResult<Vec<(String, String)>> {
        let rows = self
            .rows(
                query!(
                    "SELECT encoding_id, definition_json FROM observation_encodings WHERE encoding_id = ANY($1) \
                     ORDER BY encoding_id"
                )
                .bind(encoding_ids),
            )
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("encoding_id").map_err(failed)?,
                    row.try_get("definition_json").map_err(failed)?,
                ))
            })
            .collect()
    }

    async fn encoding_version(&mut self) -> StoreResult<i64> {
        let row = self
            .row(query!("SELECT version FROM observation_encoding_versions"))
            .await?;
        Ok(row
            .map(|row| row.try_get("version"))
            .transpose()
            .map_err(failed)?
            .unwrap_or(0))
    }

    async fn all_encodings(&mut self) -> StoreResult<Vec<(String, String)>> {
        let rows = self
            .rows(query!(
                "SELECT encoding_id, definition_json FROM observation_encodings ORDER BY encoding_id"
            ))
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("encoding_id").map_err(failed)?,
                    row.try_get("definition_json").map_err(failed)?,
                ))
            })
            .collect()
    }

    async fn list_catalog(&mut self, query: &CatalogQuery) -> StoreResult<Vec<CatalogRow>> {
        crate::observation_catalog::list_catalog(&mut self.tx, query).await
    }

    async fn history_rows(
        &mut self,
        query: &struct_api::observations::history::HistoryQuery,
    ) -> StoreResult<Vec<struct_api::observations::history::HistoryRow>> {
        use struct_api::observations::history::{
            jsonb_key_order, HistoryRow, OperationSummary, MAX_LISTED_IDS,
        };
        // The hosted listing's one statement: one snapshot, operations summarized in the database.
        let sql = format!(
            "WITH merged AS ( \
               (SELECT 'publication'::text AS kind, p.id, p.created_at AS at, p.draft_id \
                  FROM observation_publications p \
                 WHERE ($1::text IS NULL OR p.scope_id = $1) \
                   AND ($2::timestamptz IS NULL OR (p.created_at, p.id) < ($2::timestamptz, $3::text)) \
                   AND ($4::text IS NULL OR EXISTS (SELECT 1 FROM observation_drafts d WHERE d.id = p.draft_id \
                        AND d.scope_id = p.scope_id \
                        AND d.operations @> jsonb_build_array(jsonb_build_object('observationId', $4::text)))) \
                 ORDER BY p.created_at DESC, p.id DESC LIMIT $5) \
               UNION ALL \
               (SELECT 'draft'::text, d.id, d.created_at, d.id FROM observation_drafts d \
                 WHERE $6 AND NOT EXISTS (SELECT 1 FROM observation_publications p WHERE p.draft_id = d.id) \
                   AND ($1::text IS NULL OR d.scope_id = $1) \
                   AND ($2::timestamptz IS NULL OR (d.created_at, d.id) < ($2::timestamptz, $3::text)) \
                   AND ($4::text IS NULL \
                        OR d.operations @> jsonb_build_array(jsonb_build_object('observationId', $4::text))) \
                 ORDER BY d.created_at DESC, d.id DESC LIMIT $5)), \
             page AS (SELECT * FROM merged ORDER BY at DESC, id DESC LIMIT $5) \
             SELECT page.kind, page.id, page.at, page.draft_id, hp.revision, hp.target_revision, hp.expires_at, \
                    hp.publisher, hp.published_by, hd.target_overlay_id, hd.expected_target_revision, hd.creator, \
                    hd.created_by, hs.id AS scope_id, hs.service, hs.environment, \
                    (SELECT coalesce(jsonb_object_agg(kind, n), jsonb_build_object()) FROM (SELECT value->>'kind' AS kind, \
                       count(*) AS n FROM jsonb_array_elements(hd.operations) GROUP BY 1) AS counted) AS operation_counts, \
                    (SELECT coalesce(jsonb_agg(oid ORDER BY first), jsonb_build_array()) FROM (SELECT \
                       value->>'observationId' AS oid, min(ordinality) AS first \
                       FROM jsonb_array_elements(hd.operations) WITH ORDINALITY \
                       WHERE jsonb_typeof(value->'observationId') = 'string' GROUP BY 1 ORDER BY 2, 1 LIMIT {MAX_LISTED_IDS}) \
                       AS listed) AS observation_ids, \
                    (SELECT count(DISTINCT value->>'observationId') FROM jsonb_array_elements(hd.operations) WITH ORDINALITY \
                       WHERE jsonb_typeof(value->'observationId') = 'string') AS observation_count \
               FROM page \
               LEFT JOIN observation_publications hp ON page.kind = 'publication' AND hp.id = page.id \
               LEFT JOIN observation_drafts hd ON hd.id = page.draft_id \
               LEFT JOIN observation_scopes hs ON hs.id = hd.scope_id \
              ORDER BY page.at DESC, page.id DESC"
        );
        let rows = self
            .rows(
                query!(&sql)
                    .bind(query.scope_id.as_deref())
                    .bind(query.before.as_ref().map(|(at, _)| *at))
                    .bind(query.before.as_ref().map(|(_, id)| id.as_str()))
                    .bind(query.observation_id.as_deref())
                    .bind(query.limit)
                    .bind(query.include_drafts),
            )
            .await?;
        rows.into_iter()
            .map(|row| {
                let counts: Value = row.try_get("operation_counts").map_err(failed)?;
                let mut counts: Vec<(String, i64)> = counts
                    .as_object()
                    .map(|object| {
                        object
                            .iter()
                            .map(|(k, v)| (k.clone(), v.as_i64().unwrap_or(0)))
                            .collect()
                    })
                    .unwrap_or_default();
                counts.sort_by(|a, b| jsonb_key_order(&a.0, &b.0));
                let listed: Value = row.try_get("observation_ids").map_err(failed)?;
                Ok(HistoryRow {
                    kind: row.try_get("kind").map_err(failed)?,
                    id: row.try_get("id").map_err(failed)?,
                    at: row.try_get("at").map_err(failed)?,
                    draft_id: row.try_get("draft_id").map_err(failed)?,
                    revision: row.try_get("revision").map_err(failed)?,
                    target_revision: row.try_get("target_revision").map_err(failed)?,
                    expires_at: row.try_get("expires_at").map_err(failed)?,
                    publisher: row.try_get("publisher").map_err(failed)?,
                    published_by: row.try_get("published_by").map_err(failed)?,
                    target_overlay_id: row.try_get("target_overlay_id").map_err(failed)?,
                    expected_target_revision: row
                        .try_get("expected_target_revision")
                        .map_err(failed)?,
                    creator: row.try_get("creator").map_err(failed)?,
                    created_by: row.try_get("created_by").map_err(failed)?,
                    scope_id: row.try_get("scope_id").map_err(failed)?,
                    service: row.try_get("service").map_err(failed)?,
                    environment: row.try_get("environment").map_err(failed)?,
                    summary: OperationSummary {
                        counts,
                        observation_ids: listed
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        observation_count: row.try_get("observation_count").map_err(failed)?,
                    },
                })
            })
            .collect()
    }

    async fn withheld(&mut self, lock: bool) -> StoreResult<bool> {
        self.surroundings
            .withheld(&mut self.tx, lock)
            .await
            .map_err(failed)
    }
}
