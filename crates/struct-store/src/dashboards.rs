//! A transaction of the API's rules is one PostgreSQL transaction, in the database's default
//! isolation (read committed). A save locks its dashboard's row (`FOR UPDATE`) from its version
//! check to its commit, so concurrent saves are ordered and the later one sees the version the
//! earlier one wrote. A create inserts its row under a savepoint, answering for two unique
//! constraints by name: `uq_dashboards_creation_key`, the arbiter of its `ON CONFLICT`, whose
//! dashboard is the create's retry, and `uq_dashboards_slug`, after which the savepoint is rolled
//! back and the same transaction can try another slug. Any other failure is the transaction's
//! error. Every statement is unnamed, so the store works through PgBouncer in transaction mode.

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::error::ErrorKind;
use sqlx::postgres::{PgArguments, PgPool, PgRow};
use sqlx::query::Query;
use sqlx::{Executor, Postgres, Row, Transaction};
use struct_api::store::dashboards::{
    DashboardRecord, DashboardStore, DashboardTx, HomeWrite, Inserted, ListQuery, ListedDashboard,
    VersionRecord, FORMAT_V1,
};
use struct_api::store::StoreError;

use crate::Schema;

const DASHBOARD_COLUMNS: &str = "d.id, d.slug, d.title, d.folder, d.panel_count, d.visibility, d.owner_user_id, d.owner_agent_id, d.creator, d.creation_identity, d.creation_key, d.creation_hash, d.latest_version, d.deleted_at, d.deleted_by, d.created_at, d.updated_at";
const VERSION_COLUMNS: &str = "v.dashboard_id, v.version, v.document_text, v.content_hash, v.author, v.based_on_version, v.restored_from_version, v.write_identity, v.write_key, v.created_at";
/// The unique constraints an insert answers for, by name, whatever columns each spans: the
/// creation key, which decides a retry, and the slug.
const CREATION_KEY_CONSTRAINT: &str = "uq_dashboards_creation_key";
const SLUG_CONSTRAINT: &str = "uq_dashboards_slug";
/// The savepoint an insert runs under, so a slug another dashboard holds leaves the transaction
/// usable for the next attempt.
const INSERT_SAVEPOINT: &str = "dashboard_insert";

/// The dashboard store on one pool and one schema.
#[derive(Clone)]
pub struct PgDashboardStore {
    pool: PgPool,
    schema: Schema,
}

impl PgDashboardStore {
    pub fn new(pool: PgPool, schema: Schema) -> PgDashboardStore {
        PgDashboardStore { pool, schema }
    }
}

#[async_trait]
impl DashboardStore for PgDashboardStore {
    async fn begin(&self) -> Result<Box<dyn DashboardTx>, StoreError> {
        let tx = self.pool.begin().await.map_err(failed)?;
        let schema = self.schema.quoted();
        Ok(Box::new(PgTx {
            tx,
            dashboards: format!("{schema}.dashboards"),
            versions: format!("{schema}.dashboard_versions"),
            home: format!("{schema}.dashboard_home"),
        }))
    }

    async fn slo_ids(&self) -> Result<Option<BTreeSet<String>>, StoreError> {
        let sql = format!("SELECT id FROM {}.slos", self.schema.quoted());
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let rows = q(&sql).fetch_all(&mut *tx).await.map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        rows.iter()
            .map(|row| row.try_get::<String, _>("id").map_err(failed))
            .collect::<Result<BTreeSet<String>, StoreError>>()
            .map(Some)
    }
}

struct PgTx {
    tx: Transaction<'static, Postgres>,
    dashboards: String,
    versions: String,
    home: String,
}

fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn failed(error: sqlx::Error) -> StoreError {
    StoreError(error.to_string())
}

/// Whether `error` is a unique violation of `constraint`.
fn violates(error: &sqlx::Error, constraint: &str) -> bool {
    matches!(
        error,
        sqlx::Error::Database(e)
            if e.kind() == ErrorKind::UniqueViolation && e.constraint() == Some(constraint)
    )
}

fn dashboard_of(row: &PgRow) -> Result<DashboardRecord, sqlx::Error> {
    Ok(DashboardRecord {
        id: row.try_get("id")?,
        slug: row.try_get("slug")?,
        title: row.try_get("title")?,
        folder: row.try_get("folder")?,
        panel_count: row.try_get("panel_count")?,
        visibility: row.try_get("visibility")?,
        owner_user_id: row.try_get("owner_user_id")?,
        owner_agent_id: row.try_get("owner_agent_id")?,
        creator: row.try_get("creator")?,
        creation_identity: row.try_get("creation_identity")?,
        creation_key: row.try_get("creation_key")?,
        creation_hash: row.try_get("creation_hash")?,
        latest_version: row.try_get("latest_version")?,
        deleted_at: row.try_get("deleted_at")?,
        deleted_by: row.try_get("deleted_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn version_of(row: &PgRow) -> Result<VersionRecord, sqlx::Error> {
    Ok(VersionRecord {
        dashboard_id: row.try_get("dashboard_id")?,
        version: row.try_get("version")?,
        document_text: row.try_get("document_text")?,
        content_hash: row.try_get("content_hash")?,
        author: row.try_get("author")?,
        based_on_version: row.try_get("based_on_version")?,
        restored_from_version: row.try_get("restored_from_version")?,
        write_identity: row.try_get("write_identity")?,
        write_key: row.try_get("write_key")?,
        created_at: row.try_get("created_at")?,
    })
}

fn listed_of(row: &PgRow) -> Result<ListedDashboard, sqlx::Error> {
    Ok(ListedDashboard {
        dashboard: dashboard_of(row)?,
        updated_by: row.try_get::<Value, _>("updated_by")?,
    })
}

impl PgTx {
    /// A statement without parameters, sent as it is.
    async fn plain(&mut self, sql: String) -> Result<(), StoreError> {
        (&mut *self.tx)
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)))
            .await
            .map(|_| ())
            .map_err(failed)
    }

    /// The dashboard the creation key of `row` made, after an insert found the key taken.
    async fn creation_of(&mut self, row: &DashboardRecord) -> Result<Inserted, StoreError> {
        match self
            .created_by(&row.creation_identity, &row.creation_key)
            .await?
        {
            Some(existing) => Ok(Inserted::CreationKeyTaken(Box::new(existing))),
            None => Err(StoreError(format!(
                "{CREATION_KEY_CONSTRAINT} refused the dashboard insert, but no dashboard has its creation key"
            ))),
        }
    }

    async fn one_dashboard(
        &mut self,
        sql: &str,
        binds: &[&str],
    ) -> Result<Option<DashboardRecord>, StoreError> {
        let mut query = q(sql);
        for bind in binds {
            query = query.bind(bind.to_string());
        }
        let row = query.fetch_optional(&mut *self.tx).await.map_err(failed)?;
        row.as_ref().map(dashboard_of).transpose().map_err(failed)
    }
}

#[async_trait]
impl DashboardTx for PgTx {
    async fn dashboard(
        &mut self,
        id: &str,
        lock: bool,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        let sql = format!(
            "SELECT {DASHBOARD_COLUMNS} FROM {} d WHERE d.id = $1{}",
            self.dashboards,
            if lock { " FOR UPDATE" } else { "" }
        );
        self.one_dashboard(&sql, &[id]).await
    }

    async fn dashboard_by_slug(
        &mut self,
        slug: &str,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        let sql = format!(
            "SELECT {DASHBOARD_COLUMNS} FROM {} d WHERE d.slug = $1",
            self.dashboards
        );
        self.one_dashboard(&sql, &[slug]).await
    }

    async fn created_by(
        &mut self,
        identity: &str,
        key: &str,
    ) -> Result<Option<DashboardRecord>, StoreError> {
        let sql = format!(
            "SELECT {DASHBOARD_COLUMNS} FROM {} d WHERE d.creation_identity = $1 AND d.creation_key = $2",
            self.dashboards
        );
        self.one_dashboard(&sql, &[identity, key]).await
    }

    async fn slugs_like(&mut self, base: &str) -> Result<BTreeSet<String>, StoreError> {
        let sql = format!(
            "SELECT slug FROM {} WHERE slug = $1 OR starts_with(slug, $2)",
            self.dashboards
        );
        let rows = q(&sql)
            .bind(base)
            .bind(format!("{base}-"))
            .fetch_all(&mut *self.tx)
            .await
            .map_err(failed)?;
        rows.iter()
            .map(|row| row.try_get::<String, _>(0))
            .collect::<Result<_, _>>()
            .map_err(failed)
    }

    async fn insert_dashboard(&mut self, row: &DashboardRecord) -> Result<Inserted, StoreError> {
        let sql = format!(
            "INSERT INTO {} (id, slug, title, folder, panel_count, visibility, owner_user_id, owner_agent_id, creator, creation_identity, creation_key, creation_hash, latest_version, deleted_at, deleted_by, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) \
             ON CONFLICT ON CONSTRAINT {CREATION_KEY_CONSTRAINT} DO NOTHING RETURNING id",
            self.dashboards
        );
        self.plain(format!("SAVEPOINT {INSERT_SAVEPOINT}")).await?;
        let inserted = q(&sql)
            .bind(&row.id)
            .bind(&row.slug)
            .bind(&row.title)
            .bind(&row.folder)
            .bind(row.panel_count)
            .bind(&row.visibility)
            .bind(&row.owner_user_id)
            .bind(&row.owner_agent_id)
            .bind(&row.creator)
            .bind(&row.creation_identity)
            .bind(&row.creation_key)
            .bind(&row.creation_hash)
            .bind(row.latest_version)
            .bind(row.deleted_at)
            .bind(&row.deleted_by)
            .bind(row.created_at)
            .bind(row.updated_at)
            .fetch_optional(&mut *self.tx)
            .await;
        match inserted {
            Ok(id) => {
                self.plain(format!("RELEASE SAVEPOINT {INSERT_SAVEPOINT}"))
                    .await?;
                match id {
                    Some(_) => Ok(Inserted::New),
                    None => self.creation_of(row).await,
                }
            }
            Err(error) if violates(&error, SLUG_CONSTRAINT) => {
                self.plain(format!("ROLLBACK TO SAVEPOINT {INSERT_SAVEPOINT}"))
                    .await?;
                // A create with the same creation key that committed meanwhile can trip the slug
                // first: its creation key still decides.
                match self
                    .created_by(&row.creation_identity, &row.creation_key)
                    .await?
                {
                    Some(existing) => Ok(Inserted::CreationKeyTaken(Box::new(existing))),
                    None => Ok(Inserted::SlugTaken),
                }
            }
            Err(error) => Err(failed(error)),
        }
    }

    async fn update_dashboard(&mut self, row: &DashboardRecord) -> Result<(), StoreError> {
        let sql = format!(
            "UPDATE {} SET title = $2, folder = $3, panel_count = $4, visibility = $5, owner_user_id = $6, owner_agent_id = $7, latest_version = $8, deleted_at = $9, deleted_by = $10, updated_at = $11 WHERE id = $1",
            self.dashboards
        );
        let done = q(&sql)
            .bind(&row.id)
            .bind(&row.title)
            .bind(&row.folder)
            .bind(row.panel_count)
            .bind(&row.visibility)
            .bind(&row.owner_user_id)
            .bind(&row.owner_agent_id)
            .bind(row.latest_version)
            .bind(row.deleted_at)
            .bind(&row.deleted_by)
            .bind(row.updated_at)
            .execute(&mut *self.tx)
            .await
            .map_err(failed)?;
        if done.rows_affected() != 1 {
            return Err(StoreError(format!("no dashboard {}", row.id)));
        }
        Ok(())
    }

    async fn version(
        &mut self,
        dashboard_id: &str,
        version: i32,
    ) -> Result<Option<VersionRecord>, StoreError> {
        let sql = format!(
            "SELECT {VERSION_COLUMNS} FROM {} v WHERE v.dashboard_id = $1 AND v.version = $2",
            self.versions
        );
        let row = q(&sql)
            .bind(dashboard_id)
            .bind(version)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(version_of).transpose().map_err(failed)
    }

    async fn written(
        &mut self,
        dashboard_id: &str,
        identity: &str,
        key: &str,
    ) -> Result<Option<VersionRecord>, StoreError> {
        let sql = format!(
            "SELECT {VERSION_COLUMNS} FROM {} v WHERE v.dashboard_id = $1 AND v.write_identity = $2 AND v.write_key = $3",
            self.versions
        );
        let row = q(&sql)
            .bind(dashboard_id)
            .bind(identity)
            .bind(key)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(version_of).transpose().map_err(failed)
    }

    async fn versions(
        &mut self,
        dashboard_id: &str,
        before: Option<i32>,
        limit: i64,
    ) -> Result<Vec<VersionRecord>, StoreError> {
        let sql = format!(
            "SELECT {VERSION_COLUMNS} FROM {} v WHERE v.dashboard_id = $1 AND ($2::integer IS NULL OR v.version < $2) ORDER BY v.version DESC LIMIT $3",
            self.versions
        );
        let rows = q(&sql)
            .bind(dashboard_id)
            .bind(before)
            .bind(limit)
            .fetch_all(&mut *self.tx)
            .await
            .map_err(failed)?;
        rows.iter()
            .map(version_of)
            .collect::<Result<_, _>>()
            .map_err(failed)
    }

    async fn insert_version(&mut self, version: &VersionRecord) -> Result<(), StoreError> {
        let sql = format!(
            "INSERT INTO {} (dashboard_id, version, format, document_text, content_hash, author, based_on_version, restored_from_version, write_identity, write_key, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
            self.versions
        );
        q(&sql)
            .bind(&version.dashboard_id)
            .bind(version.version)
            .bind(FORMAT_V1)
            .bind(&version.document_text)
            .bind(&version.content_hash)
            .bind(&version.author)
            .bind(version.based_on_version)
            .bind(version.restored_from_version)
            .bind(&version.write_identity)
            .bind(&version.write_key)
            .bind(version.created_at)
            .execute(&mut *self.tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn list(&mut self, query: &ListQuery) -> Result<Vec<ListedDashboard>, StoreError> {
        let sql = format!(
            "SELECT {DASHBOARD_COLUMNS}, v.author AS updated_by FROM {} d JOIN {} v ON v.dashboard_id = d.id AND v.version = d.latest_version \
             WHERE (CASE WHEN $1 THEN d.deleted_at IS NOT NULL AND (d.owner_user_id = $2 OR ($3 AND d.visibility = 'team')) AND ($4::timestamptz IS NULL OR d.deleted_at >= $4) \
                         ELSE d.deleted_at IS NULL AND (d.visibility = 'team' OR d.owner_user_id = $2) END) \
               AND ($5::text IS NULL OR d.search_vector @@ websearch_to_tsquery('simple'::regconfig, $5)) \
               AND ($6::text IS NULL OR d.folder = $6) \
               AND (NOT $7 OR d.folder IS NULL) \
               AND ($8::text IS NULL OR d.visibility = $8) \
               AND ($9::timestamptz IS NULL OR (d.updated_at, d.id) < ($9, $10::text)) \
             ORDER BY d.updated_at DESC, d.id DESC LIMIT $11",
            self.dashboards, self.versions
        );
        let (after_at, after_id) = match &query.after {
            Some((at, id)) => (Some(*at), Some(id.clone())),
            None => (None, None),
        };
        let rows = q(&sql)
            .bind(query.deleted)
            .bind(&query.reader_user_id)
            .bind(query.reader_is_admin)
            .bind(query.deleted_since)
            .bind(&query.search)
            .bind(&query.folder)
            .bind(query.no_folder)
            .bind(&query.visibility)
            .bind(after_at)
            .bind(after_id)
            .bind(query.limit)
            .fetch_all(&mut *self.tx)
            .await
            .map_err(failed)?;
        rows.iter()
            .map(listed_of)
            .collect::<Result<_, _>>()
            .map_err(failed)
    }

    async fn team_dashboard(
        &mut self,
        id: Option<&str>,
    ) -> Result<Option<ListedDashboard>, StoreError> {
        let sql = format!(
            "SELECT {DASHBOARD_COLUMNS}, v.author AS updated_by FROM {} d JOIN {} v ON v.dashboard_id = d.id AND v.version = d.latest_version \
             WHERE d.deleted_at IS NULL AND d.visibility = 'team' AND ($1::text IS NULL OR d.id = $1) ORDER BY d.created_at, d.id LIMIT 1",
            self.dashboards, self.versions
        );
        let row = q(&sql)
            .bind(id)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(failed)?;
        row.as_ref().map(listed_of).transpose().map_err(failed)
    }

    async fn folder_counts(
        &mut self,
        reader_user_id: Option<&str>,
    ) -> Result<Vec<(Option<String>, i64)>, StoreError> {
        let sql = format!(
            "SELECT folder, count(*) FROM {} WHERE deleted_at IS NULL AND (visibility = 'team' OR owner_user_id = $1) GROUP BY folder",
            self.dashboards
        );
        let rows = q(&sql)
            .bind(reader_user_id)
            .fetch_all(&mut *self.tx)
            .await
            .map_err(failed)?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get::<Option<String>, _>(0)?,
                    row.try_get::<i64, _>(1)?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)
    }

    async fn home(&mut self) -> Result<Option<String>, StoreError> {
        let sql = format!("SELECT dashboard_id FROM {} WHERE singleton", self.home);
        let row = q(&sql)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(failed)?;
        Ok(row
            .map(|row| row.try_get::<Option<String>, _>(0))
            .transpose()
            .map_err(failed)?
            .flatten())
    }

    async fn set_home(
        &mut self,
        dashboard_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<HomeWrite, StoreError> {
        // The row first, so the lock below always has a row to hold: two first choices made at once
        // are then ordered, and the later one reads the earlier as what came before it.
        let sql = format!(
            "INSERT INTO {} (singleton, dashboard_id, created_at, updated_at) VALUES (true, NULL, $1, $1) \
             ON CONFLICT (singleton) DO NOTHING",
            self.home
        );
        q(&sql)
            .bind(now)
            .execute(&mut *self.tx)
            .await
            .map_err(failed)?;
        let sql = format!(
            "SELECT dashboard_id FROM {} WHERE singleton FOR UPDATE",
            self.home
        );
        let before: Option<String> = q(&sql)
            .fetch_one(&mut *self.tx)
            .await
            .and_then(|row| row.try_get(0))
            .map_err(failed)?;
        let changed = before.as_deref() != dashboard_id;
        if changed {
            let sql = format!(
                "UPDATE {} SET dashboard_id = $1, updated_at = $2 WHERE singleton",
                self.home
            );
            q(&sql)
                .bind(dashboard_id)
                .bind(now)
                .execute(&mut *self.tx)
                .await
                .map_err(failed)?;
        }
        Ok(HomeWrite { before, changed })
    }

    async fn commit(self: Box<Self>) -> Result<(), StoreError> {
        self.tx.commit().await.map_err(failed)
    }
}
