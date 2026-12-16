//! Keys in PostgreSQL: `struct-api`'s [`KeyStore`] over the keys and grants tables in the
//! installation's schema. Only a key's SHA-256 is stored; the key itself never reaches the store.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, one per
//!   method, so the store works through PgBouncer in transaction mode as well as directly (connect
//!   with [`crate::connect_options`]): outside a transaction, PgBouncer may hand a statement's
//!   round trips to different server connections.
//! - **First start, several copies.** The administrator key and the signing secret are written
//!   under the keys guard: a transaction-level advisory lock, one per schema. Copies of the server
//!   starting together store one administrator key and one signing secret between them, and a
//!   replacement never races a first insert.
//! - **Order.** Lists sort text by its bytes (`COLLATE "C"`), as the in-memory store does,
//!   whatever the database's collation.
//! - **Times.** PostgreSQL keeps microseconds, so a time read back is the time written, truncated
//!   to the microsecond.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Postgres, Row, Transaction};
use struct_api::auth::signing::SigningSecret;
use struct_api::auth::{KeyKind, Scope};
use struct_api::store::{
    AddGrant, GrantRecord, KeyPage, KeyQuery, KeyRecord, KeyStore, Pair, RemoveGrant, StoreError,
};

use crate::Schema;

/// How long a write waits for the keys guard before it fails.
const GUARD_WAIT: &str = "10s";

/// A key's columns as [`key_from_row`] reads them.
const KEY_COLUMNS: &str =
    "id, kind, name, description, prefix, key_hash, scopes::text[] AS scopes, \
     signing_key_id, observation_reads_restricted, observation_reads_all, issued_as_ingest, \
     expires_at, created_by, created_at, updated_at";

/// A grant's columns as [`grant_from_row`] reads them.
const GRANT_COLUMNS: &str =
    "id, key_id, service_name, environment, created_by, created_at, updated_at";

/// `struct-api`'s key store, on one pool and one schema.
#[derive(Clone)]
pub struct PgKeyStore {
    pool: PgPool,
    schema: Schema,
}

impl PgKeyStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgKeyStore {
        PgKeyStore { pool, schema }
    }

    fn table(&self, name: &str) -> String {
        format!("{}.{name}", self.schema.quoted())
    }

    /// The keys guard's key: one per installation's schema.
    fn guard_key(&self) -> String {
        format!("struct-store keys {}", self.schema.name())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        self.pool.begin().await.map_err(failed)
    }

    /// One statement's row, if any, in a transaction of its own.
    async fn one_row(
        &self,
        query: Query<'_, Postgres, PgArguments>,
    ) -> Result<Option<PgRow>, StoreError> {
        let mut tx = self.begin().await?;
        let row = query.fetch_optional(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(row)
    }

    /// One statement in a transaction of its own; how many rows it changed.
    async fn one_change(&self, query: Query<'_, Postgres, PgArguments>) -> Result<u64, StoreError> {
        let mut tx = self.begin().await?;
        let done = query.execute(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected())
    }

    /// Take the keys guard for the rest of the transaction.
    async fn hold_guard(&self, tx: &mut Transaction<'static, Postgres>) -> Result<(), StoreError> {
        q("SELECT set_config('lock_timeout', $1, true)")
            .bind(GUARD_WAIT)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        q("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(self.guard_key())
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    /// Insert one key. With `unless_conflict`, a key that conflicts with a stored one (the one
    /// administrator key, an id or a hash) is not inserted; the answer says whether it was.
    async fn insert_key_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        key: &KeyRecord,
        unless_conflict: bool,
    ) -> Result<bool, StoreError> {
        let scopes: Vec<String> = key.scopes.iter().map(|s| s.as_str().to_string()).collect();
        let sql = format!(
            "INSERT INTO {} (id, kind, name, description, prefix, key_hash, scopes, signing_key_id, \
             observation_reads_restricted, observation_reads_all, issued_as_ingest, \
             expires_at, created_by, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7::varchar[], $8, $9, $10, $11, $12, $13, $14, $15){}",
            self.table("keys"),
            if unless_conflict {
                " ON CONFLICT DO NOTHING"
            } else {
                ""
            }
        );
        let done = q(&sql)
            .bind(&key.id)
            .bind(kind_text(key.kind))
            .bind(&key.name)
            .bind(&key.description)
            .bind(&key.prefix)
            .bind(&key.key_hash)
            .bind(scopes)
            .bind(&key.signing_key_id)
            .bind(key.reads_granted_pairs_only)
            .bind(key.observation_reads_all)
            .bind(key.issued_as_ingest)
            .bind(key.expires_at)
            .bind(&key.created_by)
            .bind(key.created_at)
            .bind(key.updated_at)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(done.rows_affected() == 1)
    }

    /// Both grant mutations lock the key before deciding its read mode, so neither races a
    /// revocation or a second mutation of the same pair.
    async fn lock_key(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        key_id: &str,
    ) -> Result<Option<KeyRecord>, StoreError> {
        let sql = format!(
            "SELECT {KEY_COLUMNS} FROM {} WHERE id = $1 FOR UPDATE",
            self.table("keys")
        );
        let row = q(&sql)
            .bind(key_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(key_from_row).transpose()
    }

    async fn insert_grant_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        grant: &GrantRecord,
    ) -> Result<(), StoreError> {
        let sql = format!(
            "INSERT INTO {} ({GRANT_COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            self.table("observation_read_grants")
        );
        bind_grant(q(&sql), grant)
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }
}

/// A statement that is never prepared by name: PgBouncer may run the next one elsewhere.
fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn bind_grant<'q>(
    query: Query<'q, Postgres, PgArguments>,
    grant: &'q GrantRecord,
) -> Query<'q, Postgres, PgArguments> {
    query
        .bind(&grant.id)
        .bind(&grant.key_id)
        .bind(&grant.pair.service_name)
        .bind(&grant.pair.environment)
        .bind(&grant.created_by)
        .bind(grant.created_at)
        .bind(grant.updated_at)
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

fn kind_text(kind: KeyKind) -> &'static str {
    match kind {
        KeyKind::Admin => "admin",
        KeyKind::Api => "api",
        KeyKind::Ingest => "ingest",
    }
}

fn kind_of(text: &str) -> Result<KeyKind, StoreError> {
    match text {
        "admin" => Ok(KeyKind::Admin),
        "api" => Ok(KeyKind::Api),
        "ingest" => Ok(KeyKind::Ingest),
        other => Err(StoreError(format!(
            "a stored key has the unknown kind {other:?}"
        ))),
    }
}

fn key_from_row(row: &PgRow) -> Result<KeyRecord, StoreError> {
    let kind: String = row.try_get("kind").map_err(failed)?;
    let scopes: Vec<String> = row.try_get("scopes").map_err(failed)?;
    let created_by: Option<String> = row.try_get("created_by").map_err(failed)?;
    Ok(KeyRecord {
        id: row.try_get("id").map_err(failed)?,
        kind: kind_of(&kind)?,
        name: row.try_get("name").map_err(failed)?,
        description: row.try_get("description").map_err(failed)?,
        prefix: row.try_get("prefix").map_err(failed)?,
        key_hash: row.try_get("key_hash").map_err(failed)?,
        // A scope this build does not know grants nothing here: a key can do only what its
        // scopes name, so leaving one out never lets it do more.
        scopes: scopes
            .iter()
            .filter_map(|text| Scope::parse(text))
            .collect(),
        signing_key_id: row.try_get("signing_key_id").map_err(failed)?,
        reads_granted_pairs_only: row
            .try_get("observation_reads_restricted")
            .map_err(failed)?,
        observation_reads_all: row.try_get("observation_reads_all").map_err(failed)?,
        issued_as_ingest: row.try_get("issued_as_ingest").map_err(failed)?,
        expires_at: row.try_get("expires_at").map_err(failed)?,
        created_by: created_by.unwrap_or_default(),
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

fn grant_from_row(row: &PgRow) -> Result<GrantRecord, StoreError> {
    Ok(GrantRecord {
        id: row.try_get("id").map_err(failed)?,
        key_id: row.try_get("key_id").map_err(failed)?,
        pair: Pair {
            service_name: row.try_get("service_name").map_err(failed)?,
            environment: row.try_get("environment").map_err(failed)?,
        },
        created_by: row.try_get("created_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

/// A count or position as PostgreSQL takes it.
fn as_bigint(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[async_trait]
impl KeyStore for PgKeyStore {
    async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError> {
        let sql = format!(
            "SELECT {KEY_COLUMNS} FROM {} WHERE key_hash = $1",
            self.table("keys")
        );
        let row = self.one_row(q(&sql).bind(key_hash)).await?;
        row.as_ref().map(key_from_row).transpose()
    }

    async fn insert_key(&self, key: KeyRecord, grants: Vec<GrantRecord>) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        self.insert_key_in(&mut tx, &key, false).await?;
        for grant in &grants {
            self.insert_grant_in(&mut tx, grant).await?;
        }
        tx.commit().await.map_err(failed)
    }

    async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
        let sql = format!(
            "SELECT {KEY_COLUMNS} FROM {} WHERE kind = 'admin'",
            self.table("keys")
        );
        let row = self.one_row(q(&sql)).await?;
        row.as_ref().map(key_from_row).transpose()
    }

    async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        // uq_keys_one_admin keeps a second administrator key out, whoever inserts it.
        let stored = self.insert_key_in(&mut tx, &key, true).await?;
        tx.commit().await.map_err(failed)?;
        Ok(stored)
    }

    async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        let sql = format!("DELETE FROM {} WHERE kind = 'admin'", self.table("keys"));
        q(&sql).execute(&mut *tx).await.map_err(failed)?;
        self.insert_key_in(&mut tx, &key, false).await?;
        tx.commit().await.map_err(failed)
    }

    async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError> {
        let keys = self.table("keys");
        // Filter the management view and the effective scopes before counting and paging.
        let view = match query.kind {
            KeyKind::Api if query.include_ingest => "kind IN ('api', 'ingest')",
            KeyKind::Api => "kind = 'api' AND NOT issued_as_ingest",
            KeyKind::Ingest => "(kind = 'ingest' OR (kind = 'api' AND issued_as_ingest))",
            KeyKind::Admin => "kind = 'admin'",
        };
        let filter = format!(
            "{view} AND (NOT $1 OR expires_at IS NULL OR expires_at > $2) \
             AND ($3::text IS NULL OR CASE WHEN kind = 'ingest' THEN \
                  $3 = 'telemetry:write' OR ($3 = 'observations:read' AND signing_key_id IS NOT NULL) \
                  ELSE $3 = ANY(scopes::text[]) END)"
        );
        let scope = query.scope.map(|scope| scope.as_str().to_string());
        let mut tx = self.begin().await?;
        // The total and the page from one snapshot.
        q("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let count = format!("SELECT count(*) FROM {keys} WHERE {filter}");
        let total: i64 = q(&count)
            .bind(query.active_only)
            .bind(query.now)
            .bind(&scope)
            .fetch_one(&mut *tx)
            .await
            .and_then(|row| row.try_get(0))
            .map_err(failed)?;
        let page = format!(
            "SELECT {KEY_COLUMNS} FROM {keys} WHERE {filter} \
             ORDER BY created_at DESC, id COLLATE \"C\" OFFSET $4 LIMIT $5"
        );
        let rows = q(&page)
            .bind(query.active_only)
            .bind(query.now)
            .bind(&scope)
            .bind(as_bigint(query.offset))
            .bind(as_bigint(query.limit))
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        let records = rows
            .iter()
            .map(key_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let ids: Vec<String> = records.iter().map(|key| key.id.clone()).collect();
        let grants_sql = format!(
            "SELECT {GRANT_COLUMNS} FROM {} WHERE key_id = ANY($1) \
             ORDER BY service_name COLLATE \"C\", environment COLLATE \"C\", id COLLATE \"C\"",
            self.table("observation_read_grants")
        );
        let grant_rows = q(&grants_sql)
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        let grants = grant_rows
            .iter()
            .map(grant_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(KeyPage {
            keys: records
                .into_iter()
                .map(|key| {
                    let mine = grants
                        .iter()
                        .filter(|grant| grant.key_id == key.id)
                        .cloned()
                        .collect();
                    (key, mine)
                })
                .collect(),
            total: u64::try_from(total).unwrap_or(0),
        })
    }

    async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError> {
        // The key's grants go with it (fk_observation_read_grants_key_id).
        let sql = format!(
            "DELETE FROM {} WHERE id = $1 AND \
             (kind = $2 OR ($2 = 'ingest' AND kind = 'api' AND issued_as_ingest))",
            self.table("keys")
        );
        let deleted = self
            .one_change(q(&sql).bind(key_id).bind(kind_text(kind)))
            .await?;
        Ok(deleted > 0)
    }

    async fn add_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant: GrantRecord,
        now: DateTime<Utc>,
    ) -> Result<AddGrant, StoreError> {
        let mut tx = self.begin().await?;
        let Some(key) = self.lock_key(&mut tx, key_id).await? else {
            return Ok(AddGrant::KeyNotFound);
        };
        if let Some(refusal) = key.add_grant_refusal(kind, now) {
            return Ok(refusal);
        }
        let grants = self.table("observation_read_grants");
        let grant = GrantRecord {
            key_id: key_id.to_string(),
            ..grant
        };
        let insert = format!(
            "INSERT INTO {grants} ({GRANT_COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (key_id, service_name, environment) DO NOTHING RETURNING {GRANT_COLUMNS}"
        );
        let inserted = bind_grant(q(&insert), &grant)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        let stored = match inserted {
            Some(row) => grant_from_row(&row)?,
            None => {
                // The key has this pair already: its grant is the answer.
                let existing = format!(
                    "SELECT {GRANT_COLUMNS} FROM {grants} \
                     WHERE key_id = $1 AND service_name = $2 AND environment = $3"
                );
                let row = q(&existing)
                    .bind(key_id)
                    .bind(&grant.pair.service_name)
                    .bind(&grant.pair.environment)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(failed)?;
                grant_from_row(&row)?
            }
        };
        tx.commit().await.map_err(failed)?;
        Ok(AddGrant::Granted(stored))
    }

    async fn remove_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant_id: &str,
    ) -> Result<RemoveGrant, StoreError> {
        let mut tx = self.begin().await?;
        let key = self.lock_key(&mut tx, key_id).await?;
        let Some(key) = key.filter(|key| key.manageable_as(kind)) else {
            return Ok(RemoveGrant::NotFound);
        };
        if key.reads_every_pair() {
            return Ok(RemoveGrant::TakesNoPairs);
        }
        let sql = format!(
            "DELETE FROM {} WHERE id = $1 AND key_id = $2 RETURNING service_name, environment",
            self.table("observation_read_grants")
        );
        let row = q(&sql)
            .bind(grant_id)
            .bind(key_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(match row {
            Some(row) => RemoveGrant::Removed(Pair {
                service_name: row.try_get("service_name").map_err(failed)?,
                environment: row.try_get("environment").map_err(failed)?,
            }),
            None => RemoveGrant::NotFound,
        })
    }

    async fn read_permitted(
        &self,
        key_id: &str,
        pair: &Pair,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT {KEY_COLUMNS}, EXISTS (SELECT 1 FROM {} g WHERE g.key_id = keys.id \
             AND g.service_name = $2 AND g.environment = $3) AS granted \
             FROM {} WHERE id = $1",
            self.table("observation_read_grants"),
            self.table("keys")
        );
        let row = self
            .one_row(
                q(&sql)
                    .bind(key_id)
                    .bind(&pair.service_name)
                    .bind(&pair.environment),
            )
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let key = key_from_row(&row)?;
        let granted: bool = row.try_get("granted").map_err(failed)?;
        if !key.is_live(now) {
            return Ok(false);
        }
        Ok(key.reads_every_pair() || (key.reads_granted_pairs() && granted))
    }

    async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError> {
        let sql = format!(
            "SELECT key_id, secret FROM {} ORDER BY created_at, key_id COLLATE \"C\" LIMIT 1",
            self.table("ingest_key_signing_secrets")
        );
        let row = self.one_row(q(&sql)).await?;
        row.map(|row| {
            let key_id: String = row.try_get("key_id").map_err(failed)?;
            let secret: String = row.try_get("secret").map_err(failed)?;
            SigningSecret::from_text(&key_id, &secret).map_err(StoreError)
        })
        .transpose()
    }

    async fn insert_signing_secret_if_none(
        &self,
        secret: SigningSecret,
    ) -> Result<bool, StoreError> {
        let table = self.table("ingest_key_signing_secrets");
        let mut tx = self.begin().await?;
        self.hold_guard(&mut tx).await?;
        let any = format!("SELECT EXISTS (SELECT 1 FROM {table})");
        let stored: bool = q(&any)
            .fetch_one(&mut *tx)
            .await
            .and_then(|row| row.try_get(0))
            .map_err(failed)?;
        if stored {
            tx.commit().await.map_err(failed)?;
            return Ok(false);
        }
        let insert = format!("INSERT INTO {table} (key_id, secret) VALUES ($1, $2)");
        q(&insert)
            .bind(&secret.key_id)
            .bind(secret.to_text())
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    async fn ping(&self) -> Result<(), StoreError> {
        self.one_change(q("SELECT 1")).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_stored_as_the_migration_names_them() {
        for kind in [KeyKind::Admin, KeyKind::Api, KeyKind::Ingest] {
            assert_eq!(kind_of(kind_text(kind)).unwrap(), kind);
        }
        assert!(kind_of("owner").is_err());
    }

    #[tokio::test]
    async fn the_guard_belongs_to_the_schema() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u@localhost/db")
            .unwrap();
        let store = PgKeyStore::new(pool, Schema::new("obs").unwrap());
        assert_eq!(store.guard_key(), "struct-store keys obs");
        assert_eq!(store.table("keys"), "\"obs\".keys");
    }

    /// A server runs the store's methods on spawned tasks. Compiling this is the test.
    #[allow(dead_code)]
    fn methods_can_run_on_a_spawned_task(store: PgKeyStore) {
        fn send<T: Send>(_: T) {}
        send(async move { store.ping().await });
    }
}
