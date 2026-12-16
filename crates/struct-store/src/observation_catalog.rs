//! The installation's Observation catalog in PostgreSQL: `struct_api::observations::catalog`'s
//! two reads in SQL, run in the caller's transaction.
//!
//! Rows are ordered byte by byte (`COLLATE "C"`) by service, environment, Observation ID and scope
//! ID, and read after a key in that order. A text filter matches the Observation ID, the
//! description or the service in any case, its `%`, `_` and `/` taken as written.

use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{Postgres, Row, Transaction};
use struct_api::observations::catalog::{CatalogQuery, CatalogRow, Lifetime};
use struct_api::observations::store::{StoreError, StoreResult};

/// A value bound to a statement, in the order its `$n` placeholders were written.
enum Bind {
    Time(DateTime<Utc>),
    Text(String),
    Texts(Vec<String>),
    Int(i64),
}

/// A statement written a clause at a time, with its parameters.
struct Statement {
    sql: String,
    binds: Vec<Bind>,
}

impl Statement {
    /// The placeholder of a new parameter.
    fn bind(&mut self, value: Bind) -> String {
        self.binds.push(value);
        format!("${}", self.binds.len())
    }
}

/// `%text%` for `LIKE ... ESCAPE '/'`, its own `/`, `%` and `_` escaped.
fn contains_pattern(text: &str) -> String {
    let mut out = String::from("%");
    for c in text.chars() {
        if matches!(c, '/' | '%' | '_') {
            out.push('/');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// The filters both reads share: services, environments, the text, and the key to read after.
/// `id` and `description` are the row's Observation ID and description expressions.
fn filters(statement: &mut Statement, query: &CatalogQuery, id: &str, description: &str) {
    if !query.services.is_empty() {
        let at = statement.bind(Bind::Texts(query.services.clone()));
        statement
            .sql
            .push_str(&format!(" AND s.service = ANY({at})"));
    }
    if !query.environments.is_empty() {
        let at = statement.bind(Bind::Texts(query.environments.clone()));
        statement
            .sql
            .push_str(&format!(" AND s.environment = ANY({at})"));
    }
    if let Some(q) = query.q.as_deref().filter(|q| !q.is_empty()) {
        let at = statement.bind(Bind::Text(contains_pattern(q)));
        statement.sql.push_str(&format!(
            " AND (lower({id}) LIKE lower({at}) ESCAPE '/' OR lower({description}) LIKE lower({at}) \
             ESCAPE '/' OR lower(s.service) LIKE lower({at}) ESCAPE '/')"
        ));
    }
    let order = format!(
        "s.service COLLATE \"C\", s.environment COLLATE \"C\", ({id}) COLLATE \"C\", s.id COLLATE \"C\""
    );
    if let Some((service, environment, observation, scope)) = &query.after {
        let a = statement.bind(Bind::Text(service.clone()));
        let b = statement.bind(Bind::Text(environment.clone()));
        let c = statement.bind(Bind::Text(observation.clone()));
        let d = statement.bind(Bind::Text(scope.clone()));
        statement
            .sql
            .push_str(&format!(" AND ({order}) > ({a}, {b}, {c}, {d})"));
    }
    let limit = statement.bind(Bind::Int(query.limit.max(0)));
    statement
        .sql
        .push_str(&format!(" ORDER BY {order} LIMIT {limit}"));
}

const READY: &str = "(s.head_revision = 0 OR coalesce(s.ready_revision >= s.head_revision, false))";

/// Every live Observation that is not a preview's.
fn live(query: &CatalogQuery) -> Statement {
    let mut statement = Statement {
        sql: String::new(),
        binds: Vec::new(),
    };
    let as_of = statement.bind(Bind::Time(query.as_of));
    statement.sql = format!(
        "SELECT s.id AS scope_id, s.service AS service_name, s.environment AS environment, \
         o.logical_id AS observation_id, o.description AS description, o.enabled AS enabled, \
         {READY} AS artifact_ready, \
         CASE WHEN NOT b.baseline THEN v.overlay_id END AS overlay_id, \
         CASE WHEN NOT b.baseline THEN v.expires_at END AS expires_at, \
         NULL::text AS preview_id, NULL::text AS preview_state, NULL::timestamptz AS published_at \
         FROM observation_scopes s \
         JOIN observations o ON o.scope_id = s.id \
         CROSS JOIN LATERAL (SELECT (o.baseline_revision > 0 OR EXISTS (SELECT 1 FROM \
             observation_memberships m WHERE m.scope_id = o.scope_id AND m.logical_id = o.logical_id \
             AND m.overlay_id IS NULL)) AS baseline) b \
         LEFT JOIN observation_overlay_reservations r ON r.scope_id = s.id AND r.logical_id = o.logical_id \
         LEFT JOIN observation_overlays v ON v.scope_id = s.id AND v.overlay_id = r.overlay_id \
             AND v.ended_at IS NULL AND v.expires_at > {as_of} \
         WHERE (b.baseline OR v.overlay_id IS NOT NULL) AND v.preview_id IS NULL"
    );
    match query.lifetime {
        Lifetime::All => {}
        Lifetime::Permanent => statement.sql.push_str(" AND b.baseline"),
        Lifetime::Expiring => statement.sql.push_str(" AND NOT b.baseline"),
    }
    filters(&mut statement, query, "o.logical_id", "o.description");
    statement
}

/// The Observations previews added, of previews that ended after `since`.
fn previews(query: &CatalogQuery, since: DateTime<Utc>) -> Statement {
    let mut statement = Statement {
        sql: String::new(),
        binds: Vec::new(),
    };
    let as_of = statement.bind(Bind::Time(query.as_of));
    let since = statement.bind(Bind::Time(since));
    let active = format!("(v.ended_at IS NULL AND v.expires_at > {as_of})");
    let end = "least(coalesce(v.ended_at, v.expires_at), v.expires_at)";
    let id = "e.operation ->> 'observationId'";
    let description = "e.operation ->> 'description'";
    statement.sql = format!(
        "SELECT s.id AS scope_id, s.service AS service_name, s.environment AS environment, \
         {id} AS observation_id, {description} AS description, \
         coalesce({active} AND CAST(e.operation ->> 'enabled' AS boolean), false) AS enabled, \
         {READY} AS artifact_ready, v.overlay_id AS overlay_id, {end} AS expires_at, \
         v.preview_id AS preview_id, \
         CASE WHEN v.ended_at < v.expires_at THEN 'ended' WHEN {active} THEN 'active' \
             ELSE 'expired' END AS preview_state, \
         p.created_at AS published_at \
         FROM observation_scopes s \
         JOIN observation_overlays v ON v.scope_id = s.id \
         JOIN observation_drafts d ON d.scope_id = s.id AND d.target_kind = 'overlay' \
             AND d.target_overlay_id = v.overlay_id AND d.expected_target_revision = 0 \
         JOIN observation_publications p ON p.scope_id = s.id AND p.draft_id = d.id \
             AND p.target_revision = 1 \
         CROSS JOIN LATERAL jsonb_array_elements(d.operations) AS e(operation) \
         WHERE v.preview_id IS NOT NULL AND {end} > {since} \
             AND e.operation ->> 'kind' = 'addObservation' \
             AND {id} IS NOT NULL AND {description} IS NOT NULL"
    );
    filters(&mut statement, query, id, description);
    statement
}

fn catalog_row(row: &PgRow) -> Result<CatalogRow, sqlx::Error> {
    Ok(CatalogRow {
        scope_id: row.try_get("scope_id")?,
        service_name: row.try_get("service_name")?,
        environment: row.try_get("environment")?,
        observation_id: row.try_get("observation_id")?,
        description: row.try_get("description")?,
        enabled: row.try_get("enabled")?,
        artifact_ready: row.try_get("artifact_ready")?,
        overlay_id: row.try_get("overlay_id")?,
        expires_at: row.try_get("expires_at")?,
        preview_id: row.try_get("preview_id")?,
        preview_state: row.try_get("preview_state")?,
        published_at: row.try_get("published_at")?,
    })
}

/// A page of the catalog, in `tx`.
pub(crate) async fn list_catalog(
    tx: &mut Transaction<'static, Postgres>,
    query: &CatalogQuery,
) -> StoreResult<Vec<CatalogRow>> {
    let statement = match query.preview_since {
        None => live(query),
        Some(_) if query.lifetime == Lifetime::Permanent => return Ok(Vec::new()),
        Some(since) => previews(query, since),
    };
    let mut sql = sqlx::query(sqlx::AssertSqlSafe(statement.sql)).persistent(false);
    for bind in statement.binds {
        sql = match bind {
            Bind::Time(at) => sql.bind(at),
            Bind::Text(text) => sql.bind(text),
            Bind::Texts(texts) => sql.bind(texts),
            Bind::Int(number) => sql.bind(number),
        };
    }
    let rows = sql
        .fetch_all(&mut **tx)
        .await
        .map_err(|error| StoreError::Failed(error.to_string()))?;
    rows.iter()
        .map(|row| catalog_row(row).map_err(|error| StoreError::Failed(error.to_string())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_filter_takes_its_wildcards_as_written() {
        assert_eq!(contains_pattern("a_b%c/d"), "%a/_b/%c//d%");
    }
}
