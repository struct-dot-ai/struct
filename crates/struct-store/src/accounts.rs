//! Accounts in PostgreSQL: `struct-api`'s [`AccountStore`] over the `accounts`, `account_sessions`,
//! `account_links` and `account_audit` tables (`0046_accounts.sql`) and `account_device_codes`
//! (`0047_device_login.sql`) in the installation's schema.
//!
//! - **PgBouncer.** Every statement is unnamed and runs inside an explicit transaction, one per
//!   method, as in the key store.
//! - **The first account and the last admin.** A change that must see every person (the first
//!   insert, a demotion, a removal) first takes a transaction-level advisory lock, one per schema,
//!   so two such changes never both pass their check: two setups make one admin, and two admins
//!   demoting each other at once leave one.
//! - **Order.** Lists sort text by its bytes (`COLLATE "C"`), as the in-memory store does.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use struct_api::accounts::{
    AccountStore, AuditEvent, DeviceCodeRecord, DeviceStatus, Guarded, LinkKind, LinkRecord,
    Polled, Redeemed, Role, SessionKind, SessionRecord, UserRecord,
};
use struct_api::store::StoreError;

use crate::Schema;

const ACCOUNT_COLUMNS: &str = "a.id, a.email, a.name, a.role, a.password_hash, a.failed_attempts, \
     a.locked_until, a.created_by, a.created_at, a.updated_at";
const SESSION_COLUMNS: &str =
    "s.id AS s_id, s.kind AS s_kind, s.account_id, s.token_hash, s.csrf_hash, \
     s.created_at AS s_created_at, s.last_seen_at, s.expires_at";
const DEVICE_COLUMNS: &str =
    "id, device_code_hash, user_code_hash, client_id, device_name, status, account_id, \
     interval_seconds, last_polled_at, created_at, expires_at, decided_at";
const LINK_COLUMNS: &str =
    "id, kind, email, role, account_id, token_hash, created_by, created_at, \
     expires_at, used_at, revoked_at";

/// `struct-api`'s account store, on one pool and one schema.
#[derive(Clone)]
pub struct PgAccountStore {
    pool: PgPool,
    schema: Schema,
}

impl PgAccountStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgAccountStore {
        PgAccountStore { pool, schema }
    }

    fn table(&self, name: &str) -> String {
        format!("{}.{name}", self.schema.quoted())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        self.pool.begin().await.map_err(failed)
    }

    /// The people guard: held until the transaction ends.
    async fn guard(&self, tx: &mut Transaction<'static, Postgres>) -> Result<(), StoreError> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .persistent(false)
            .bind(format!("struct-store accounts {}", self.schema.name()))
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn admins(&self, tx: &mut Transaction<'static, Postgres>) -> Result<i64, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) AS n FROM {} WHERE role = 'admin'",
            self.table("accounts")
        )))
        .persistent(false)
        .fetch_one(&mut **tx)
        .await
        .map_err(failed)?;
        row.try_get("n").map_err(failed)
    }

    async fn account_where(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        column: &str,
        value: &str,
        lock: bool,
    ) -> Result<Option<UserRecord>, StoreError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM {} a WHERE a.{column} = $1{}",
            self.table("accounts"),
            if lock { " FOR UPDATE" } else { "" }
        )))
        .persistent(false)
        .bind(value)
        .fetch_optional(&mut **tx)
        .await
        .map_err(failed)?;
        row.map(|row| account_from_row(&row)).transpose()
    }

    async fn insert_account(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        user: &UserRecord,
    ) -> Result<(), StoreError> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} (id, email, name, role, password_hash, failed_attempts, locked_until, \
             created_by, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            self.table("accounts")
        )))
        .persistent(false)
        .bind(&user.id)
        .bind(&user.email)
        .bind(&user.name)
        .bind(user.role.as_str())
        .bind(&user.password_hash)
        .bind(user.failed_attempts)
        .bind(user.locked_until)
        .bind(&user.created_by)
        .bind(user.created_at)
        .bind(user.updated_at)
        .execute(&mut **tx)
        .await
        .map_err(failed)?;
        Ok(())
    }

    async fn session_where(
        &self,
        column: &str,
        value: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {SESSION_COLUMNS}, {ACCOUNT_COLUMNS} FROM {} s JOIN {} a ON a.id = s.account_id \
             WHERE s.{column} = $1",
            self.table("account_sessions"),
            self.table("accounts")
        )))
        .persistent(false)
        .bind(value)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.map(|row| Ok((session_from_row(&row)?, account_from_row(&row)?)))
            .transpose()
    }

    async fn execute_one(&self, sql: String, binds: &[&str]) -> Result<u64, StoreError> {
        let mut tx = self.begin().await?;
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false);
        for bind in binds {
            query = query.bind(*bind);
        }
        let done = query.execute(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(done.rows_affected())
    }
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

fn role_of(text: &str) -> Result<Role, StoreError> {
    Role::parse(text).ok_or_else(|| StoreError(format!("unknown account role {text}")))
}

fn account_from_row(row: &PgRow) -> Result<UserRecord, StoreError> {
    let role: String = row.try_get("role").map_err(failed)?;
    Ok(UserRecord {
        id: row.try_get("id").map_err(failed)?,
        email: row.try_get("email").map_err(failed)?,
        name: row.try_get("name").map_err(failed)?,
        role: role_of(&role)?,
        password_hash: row.try_get("password_hash").map_err(failed)?,
        failed_attempts: row.try_get("failed_attempts").map_err(failed)?,
        locked_until: row.try_get("locked_until").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        updated_at: row.try_get("updated_at").map_err(failed)?,
    })
}

fn session_from_row(row: &PgRow) -> Result<SessionRecord, StoreError> {
    let kind: String = row.try_get("s_kind").map_err(failed)?;
    Ok(SessionRecord {
        id: row.try_get("s_id").map_err(failed)?,
        kind: SessionKind::parse(&kind)
            .ok_or_else(|| StoreError(format!("unknown session kind {kind}")))?,
        user_id: row.try_get("account_id").map_err(failed)?,
        token_hash: row.try_get("token_hash").map_err(failed)?,
        csrf_hash: row.try_get("csrf_hash").map_err(failed)?,
        created_at: row.try_get("s_created_at").map_err(failed)?,
        last_seen_at: row.try_get("last_seen_at").map_err(failed)?,
        expires_at: row.try_get("expires_at").map_err(failed)?,
    })
}

fn device_from_row(row: &PgRow) -> Result<DeviceCodeRecord, StoreError> {
    let status: String = row.try_get("status").map_err(failed)?;
    Ok(DeviceCodeRecord {
        id: row.try_get("id").map_err(failed)?,
        device_code_hash: row.try_get("device_code_hash").map_err(failed)?,
        user_code_hash: row.try_get("user_code_hash").map_err(failed)?,
        client_id: row.try_get("client_id").map_err(failed)?,
        device_name: row.try_get("device_name").map_err(failed)?,
        status: DeviceStatus::parse(&status)
            .ok_or_else(|| StoreError(format!("unknown device code status {status}")))?,
        user_id: row.try_get("account_id").map_err(failed)?,
        interval_seconds: row.try_get("interval_seconds").map_err(failed)?,
        last_polled_at: row.try_get("last_polled_at").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        expires_at: row.try_get("expires_at").map_err(failed)?,
        decided_at: row.try_get("decided_at").map_err(failed)?,
    })
}

fn link_from_row(row: &PgRow) -> Result<LinkRecord, StoreError> {
    let kind: String = row.try_get("kind").map_err(failed)?;
    let role: String = row.try_get("role").map_err(failed)?;
    Ok(LinkRecord {
        id: row.try_get("id").map_err(failed)?,
        kind: LinkKind::parse(&kind)
            .ok_or_else(|| StoreError(format!("unknown link kind {kind}")))?,
        email: row.try_get("email").map_err(failed)?,
        role: role_of(&role)?,
        user_id: row.try_get("account_id").map_err(failed)?,
        token_hash: row.try_get("token_hash").map_err(failed)?,
        created_by: row.try_get("created_by").map_err(failed)?,
        created_at: row.try_get("created_at").map_err(failed)?,
        expires_at: row.try_get("expires_at").map_err(failed)?,
        used_at: row.try_get("used_at").map_err(failed)?,
        revoked_at: row.try_get("revoked_at").map_err(failed)?,
    })
}

#[async_trait]
impl AccountStore for PgAccountStore {
    async fn count_users(&self) -> Result<u64, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) AS n FROM {}",
            self.table("accounts")
        )))
        .persistent(false)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        let n: i64 = row.try_get("n").map_err(failed)?;
        Ok(n as u64)
    }

    async fn insert_first_user(&self, user: UserRecord) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        self.guard(&mut tx).await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM {}) AS any",
            self.table("accounts")
        )))
        .persistent(false)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        let any: bool = row.try_get("any").map_err(failed)?;
        if any {
            return Ok(false);
        }
        self.insert_account(&mut tx, &user).await?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    async fn user_by_id(&self, id: &str) -> Result<Option<UserRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let user = self.account_where(&mut tx, "id", id, false).await?;
        tx.commit().await.map_err(failed)?;
        Ok(user)
    }

    async fn user_by_email(&self, email: &str) -> Result<Option<UserRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let user = self.account_where(&mut tx, "email", email, false).await?;
        tx.commit().await.map_err(failed)?;
        Ok(user)
    }

    async fn list_users(&self) -> Result<Vec<UserRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ACCOUNT_COLUMNS} FROM {} a ORDER BY (a.role <> 'admin'), a.email COLLATE \"C\"",
            self.table("accounts")
        )))
        .persistent(false)
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(account_from_row).collect()
    }

    async fn record_failed_password(
        &self,
        user_id: &str,
        max: i32,
        lock_until: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET \
               locked_until = CASE WHEN failed_attempts + 1 >= $2 THEN $3 ELSE locked_until END, \
               failed_attempts = CASE WHEN failed_attempts + 1 >= $2 THEN 0 ELSE failed_attempts + 1 END \
             WHERE id = $1",
            self.table("accounts")
        )))
        .persistent(false)
        .bind(user_id)
        .bind(max)
        .bind(lock_until)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    async fn clear_failed_passwords(&self, user_id: &str) -> Result<(), StoreError> {
        self.execute_one(
            format!(
                "UPDATE {} SET failed_attempts = 0 WHERE id = $1",
                self.table("accounts")
            ),
            &[user_id],
        )
        .await?;
        Ok(())
    }

    async fn set_password(
        &self,
        user_id: &str,
        password_hash: &str,
        keep: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        let done = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET password_hash = $2, failed_attempts = 0, locked_until = NULL, \
             updated_at = $3 WHERE id = $1",
            self.table("accounts")
        )))
        .persistent(false)
        .bind(user_id)
        .bind(password_hash)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE account_id = $1 AND id IS DISTINCT FROM $2",
            self.table("account_sessions")
        )))
        .persistent(false)
        .bind(user_id)
        .bind(keep)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    async fn insert_session(&self, session: SessionRecord) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} (id, kind, account_id, token_hash, csrf_hash, created_at, \
             last_seen_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            self.table("account_sessions")
        )))
        .persistent(false)
        .bind(&session.id)
        .bind(session.kind.as_str())
        .bind(&session.user_id)
        .bind(&session.token_hash)
        .bind(&session.csrf_hash)
        .bind(session.created_at)
        .bind(session.last_seen_at)
        .bind(session.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    async fn session_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError> {
        self.session_where("token_hash", token_hash).await
    }

    async fn session_by_id(
        &self,
        id: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError> {
        self.session_where("id", id).await
    }

    async fn touch_session(&self, id: &str, now: DateTime<Utc>) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET last_seen_at = greatest(last_seen_at, $2) WHERE id = $1",
            self.table("account_sessions")
        )))
        .persistent(false)
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    async fn delete_session(&self, id: &str) -> Result<(), StoreError> {
        self.execute_one(
            format!(
                "DELETE FROM {} WHERE id = $1",
                self.table("account_sessions")
            ),
            &[id],
        )
        .await?;
        Ok(())
    }

    async fn insert_link(&self, link: LinkRecord) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} ({LINK_COLUMNS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            self.table("account_links")
        )))
        .persistent(false)
        .bind(&link.id)
        .bind(link.kind.as_str())
        .bind(&link.email)
        .bind(link.role.as_str())
        .bind(&link.user_id)
        .bind(&link.token_hash)
        .bind(&link.created_by)
        .bind(link.created_at)
        .bind(link.expires_at)
        .bind(link.used_at)
        .bind(link.revoked_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    async fn pending_links(
        &self,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Vec<LinkRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {LINK_COLUMNS} FROM {} WHERE kind = $1 AND used_at IS NULL AND revoked_at IS NULL \
             AND expires_at > $2 ORDER BY created_at DESC, id COLLATE \"C\" DESC",
            self.table("account_links")
        )))
        .persistent(false)
        .bind(kind.as_str())
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter().map(link_from_row).collect()
    }

    async fn revoke_link(
        &self,
        id: &str,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Option<LinkRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET revoked_at = $3 WHERE id = $1 AND kind = $2 AND used_at IS NULL \
             AND revoked_at IS NULL AND expires_at > $3 RETURNING {LINK_COLUMNS}",
            self.table("account_links")
        )))
        .persistent(false)
        .bind(id)
        .bind(kind.as_str())
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.map(|row| link_from_row(&row)).transpose()
    }

    async fn redeem_link(
        &self,
        token_hash: &str,
        new_user: UserRecord,
        now: DateTime<Utc>,
    ) -> Result<Redeemed, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {LINK_COLUMNS} FROM {} WHERE token_hash = $1 AND used_at IS NULL \
             AND revoked_at IS NULL AND expires_at > $2 FOR UPDATE",
            self.table("account_links")
        )))
        .persistent(false)
        .bind(token_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let Some(link) = row.map(|row| link_from_row(&row)).transpose()? else {
            return Ok(Redeemed::Invalid);
        };
        let user = match link.kind {
            LinkKind::Invite => {
                if self
                    .account_where(&mut tx, "email", &link.email, true)
                    .await?
                    .is_some()
                {
                    return Ok(Redeemed::EmailTaken);
                }
                let user = UserRecord {
                    email: link.email.clone(),
                    role: link.role,
                    ..new_user
                };
                self.insert_account(&mut tx, &user).await?;
                user
            }
            LinkKind::Reset => {
                let target = link.user_id.clone().unwrap_or_default();
                let Some(mut user) = self.account_where(&mut tx, "id", &target, true).await? else {
                    return Ok(Redeemed::Invalid);
                };
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {} SET password_hash = $2, failed_attempts = 0, locked_until = NULL, \
                     updated_at = $3 WHERE id = $1",
                    self.table("accounts")
                )))
                .persistent(false)
                .bind(&target)
                .bind(&new_user.password_hash)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {} WHERE account_id = $1",
                    self.table("account_sessions")
                )))
                .persistent(false)
                .bind(&target)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
                user.password_hash = new_user.password_hash;
                user.failed_attempts = 0;
                user.locked_until = None;
                user.updated_at = now;
                user
            }
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET used_at = $2 WHERE id = $1",
            self.table("account_links")
        )))
        .persistent(false)
        .bind(&link.id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(Redeemed::Done(user))
    }

    async fn set_role(
        &self,
        user_id: &str,
        role: Role,
        now: DateTime<Utc>,
    ) -> Result<Guarded<UserRecord>, StoreError> {
        let mut tx = self.begin().await?;
        self.guard(&mut tx).await?;
        let Some(mut user) = self.account_where(&mut tx, "id", user_id, true).await? else {
            return Ok(Guarded::NotFound);
        };
        if user.role == Role::Admin && role != Role::Admin && self.admins(&mut tx).await? <= 1 {
            return Ok(Guarded::LastAdmin);
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET role = $2, updated_at = $3 WHERE id = $1",
            self.table("accounts")
        )))
        .persistent(false)
        .bind(user_id)
        .bind(role.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        user.role = role;
        user.updated_at = now;
        Ok(Guarded::Done(user))
    }

    async fn remove_user(&self, user_id: &str) -> Result<Guarded<UserRecord>, StoreError> {
        let mut tx = self.begin().await?;
        self.guard(&mut tx).await?;
        let Some(user) = self.account_where(&mut tx, "id", user_id, true).await? else {
            return Ok(Guarded::NotFound);
        };
        if user.role == Role::Admin && self.admins(&mut tx).await? <= 1 {
            return Ok(Guarded::LastAdmin);
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE id = $1",
            self.table("accounts")
        )))
        .persistent(false)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(Guarded::Done(user))
    }

    async fn record_audit(&self, event: AuditEvent) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} (at, actor, action, target, outcome) VALUES ($1, $2, $3, $4, $5)",
            self.table("account_audit")
        )))
        .persistent(false)
        .bind(event.at)
        .bind(&event.actor)
        .bind(&event.action)
        .bind(&event.target)
        .bind(&event.outcome)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(())
    }

    async fn insert_device_code(
        &self,
        code: DeviceCodeRecord,
        max_pending: u64,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .persistent(false)
            .bind(format!("struct-store device codes {}", self.schema.name()))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE expires_at <= $1 - interval '1 day'",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) AS n FROM {} WHERE status = 'pending' AND expires_at > $1",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?;
        let pending: i64 = row.try_get("n").map_err(failed)?;
        if pending as u64 >= max_pending {
            return Ok(false);
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {} ({DEVICE_COLUMNS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(&code.id)
        .bind(&code.device_code_hash)
        .bind(&code.user_code_hash)
        .bind(&code.client_id)
        .bind(&code.device_name)
        .bind(code.status.as_str())
        .bind(&code.user_id)
        .bind(code.interval_seconds)
        .bind(code.last_polled_at)
        .bind(code.created_at)
        .bind(code.expires_at)
        .bind(code.decided_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(true)
    }

    async fn pending_device_code(
        &self,
        user_code_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DEVICE_COLUMNS} FROM {} WHERE user_code_hash = $1 AND status = 'pending' \
             AND expires_at > $2 ORDER BY created_at DESC LIMIT 1",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(user_code_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.map(|row| device_from_row(&row)).transpose()
    }

    async fn decide_device_code(
        &self,
        user_code_hash: &str,
        user_id: &str,
        approved: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET status = $3, account_id = $4, decided_at = $2 \
             WHERE id = (SELECT id FROM {table} WHERE user_code_hash = $1 \
             AND status = 'pending' AND expires_at > $2 ORDER BY created_at DESC LIMIT 1 \
             FOR UPDATE) RETURNING {DEVICE_COLUMNS}",
            table = self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(user_code_hash)
        .bind(now)
        .bind(if approved { "approved" } else { "denied" })
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        row.map(|row| device_from_row(&row)).transpose()
    }

    async fn poll_device_code(
        &self,
        device_code_hash: &str,
        session: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<Polled, StoreError> {
        let mut tx = self.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {DEVICE_COLUMNS} FROM {} WHERE device_code_hash = $1 FOR UPDATE",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(device_code_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let Some(device) = row.map(|row| device_from_row(&row)).transpose()? else {
            return Ok(Polled::Unknown);
        };
        if device.status == DeviceStatus::Redeemed {
            return Ok(Polled::Unknown);
        }
        if device.expires_at <= now {
            return Ok(Polled::Expired);
        }
        let early = device.last_polled_at.is_some_and(|at| {
            now < at + chrono::Duration::seconds(i64::from(device.interval_seconds))
        });
        let interval = device.interval_seconds + if early { 5 } else { 0 };
        let redeem = !early && device.status == DeviceStatus::Approved;
        let user = match (redeem, &device.user_id) {
            (true, Some(user_id)) => self.account_where(&mut tx, "id", user_id, true).await?,
            _ => None,
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {} SET last_polled_at = $2, interval_seconds = $3, status = $4 WHERE id = $1",
            self.table("account_device_codes")
        )))
        .persistent(false)
        .bind(&device.id)
        .bind(now)
        .bind(interval)
        .bind(if user.is_some() {
            "redeemed"
        } else {
            device.status.as_str()
        })
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        let polled = match (early, device.status, user) {
            (true, _, _) => Polled::SlowDown,
            (false, DeviceStatus::Pending, _) => Polled::Pending,
            (false, DeviceStatus::Denied, _) => Polled::Denied,
            (false, DeviceStatus::Approved, Some(user)) => {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {} (id, kind, account_id, token_hash, csrf_hash, created_at, \
                     last_seen_at, expires_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                    self.table("account_sessions")
                )))
                .persistent(false)
                .bind(&session.id)
                .bind(session.kind.as_str())
                .bind(&user.id)
                .bind(&session.token_hash)
                .bind(&session.csrf_hash)
                .bind(session.created_at)
                .bind(session.last_seen_at)
                .bind(session.expires_at)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
                Polled::Redeemed(user)
            }
            _ => Polled::Unknown,
        };
        tx.commit().await.map_err(failed)?;
        Ok(polled)
    }
}
