//! `GET /observations`: every Observation of the installation, a page at a time, with what the
//! last 24 hours say of its delivery (`ObservationListService.list_observations`).
//!
//! The catalog ([`super::catalog`]) is read in its order, service, environment, Observation ID and
//! scope; each page's delivery evidence is one statement ([`super::delivery`]). Without a status
//! filter a page is read once. With one, pages of 200 are read and filtered until the page is full,
//! all within the evidence's 10 seconds; a status that needs evidence (`delivering`, `unhealthy`)
//! answers 503 when the first page's evidence can't be read, and ends the page early on a later
//! one. With `previews=only` it lists the Observations previews added instead, with each preview's
//! match count so far.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use base64::alphabet::URL_SAFE;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::Serialize;
use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, RowValue};
use tokio::time::Instant;

use super::catalog::{CatalogKey, CatalogQuery, CatalogRow, Lifetime, LATE_DATA_GRACE};
use super::delivery::{
    bind_tuples, delivery_status, read_attributed_delivery, AttributedDelivery, Target,
    DELIVERY_BUDGET,
};
use super::drafts::PREVIEW_OBSERVATION_PREFIX;
use super::error::{Failure, ObservationError};
use super::preview::{
    OBSERVATION_ATTRIBUTE, OUTPUT_ATTRIBUTE, PREVIEW_ID_ATTRIBUTE, PREVIEW_METRIC,
};
use super::preview_status::python_millis;
use super::service::Observations;
use crate::store::telemetry::{bind_text, Read, Telemetry};
use crate::time::serialize_optional_datetime;

/// The most rows a page holds (`MAX_OBSERVATION_LIST_PAGE_SIZE`).
pub const MAX_LIST_PAGE_SIZE: i64 = 200;
pub const DEFAULT_LIST_PAGE_SIZE: i64 = 50;
/// The statuses a row can have, which `status` filters by.
pub const STATUSES: [&str; 5] = [
    "delivering",
    "unhealthy",
    "no_data_yet",
    "artifact_pending",
    "stopped",
];
/// How long the previews' match counts may take (`STATUS_SECONDS`), and each statement
/// (`_QUERY_SECONDS`).
const MATCHES_BUDGET: Duration = Duration::from_secs(30);
const MATCHES_STATEMENT_SECONDS: &str = "20";

/// What the list is asked for.
#[derive(Debug, Clone)]
pub struct ListQuery {
    pub q: Option<String>,
    pub service: Vec<String>,
    pub environment: Vec<String>,
    /// Each one of [`STATUSES`].
    pub status: Vec<String>,
    pub lifetime: Lifetime,
    /// List the Observations previews added, instead of the others.
    pub previews_only: bool,
    pub cursor: Option<String>,
    pub limit: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListVolume {
    pub events: i64,
    pub spans: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPreview {
    pub preview_id: String,
    pub state: String,
    /// Every output's matches, of every process, so far.
    pub matches: i64,
}

/// `ObservationListRow`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRow {
    pub scope_id: String,
    pub service_name: String,
    pub environment: String,
    pub observation_id: String,
    pub description: String,
    pub enabled: bool,
    pub overlay_id: Option<String>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub expires_at: Option<DateTime<Utc>>,
    pub preview: Option<ListPreview>,
    pub status: Option<&'static str>,
    #[serde(rename = "volume24h")]
    pub volume_24h: Option<ListVolume>,
    /// `false` with captured events or spans; otherwise unknown.
    pub metric_only: Option<bool>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub last_event_at: Option<DateTime<Utc>>,
    pub health_reason: Option<String>,
}

/// `ObservationListPage`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPage {
    pub rows: Vec<ListRow>,
    pub next_cursor: Option<String>,
}

// ── The cursor ──

/// The filters a cursor is bound to: a cursor of other filters is refused.
fn cursor_context(query: &ListQuery) -> String {
    let sorted = |values: &[String]| -> Vec<String> {
        values
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let filters = serde_json::json!([
        query.q.clone().unwrap_or_default(),
        sorted(&query.service),
        sorted(&query.environment),
        sorted(&query.status),
        query.lifetime.as_str(),
        if query.previews_only {
            "only"
        } else {
            "exclude"
        },
    ]);
    let digest = ring::digest::digest(&ring::digest::SHA256, filters.to_string().as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// URL-safe base64 read as the hosted API reads its cursors: padding optional, stray bits allowed.
const CURSOR_BASE64: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

fn invalid_cursor() -> ObservationError {
    ObservationError::new(
        400,
        "invalid_cursor",
        "Use the cursor returned for these filters.",
    )
}

/// The key a page ends at, as a cursor bound to `context`.
fn encode_cursor(context: &str, key: &CatalogKey) -> String {
    let text = [context, &key.0, &key.1, &key.2, &key.3].join("\0");
    CURSOR_BASE64.encode(text.as_bytes())
}

/// `_read_cursor`: the key a cursor continues after, for these filters.
fn read_cursor(
    cursor: Option<&str>,
    context: &str,
) -> Result<Option<CatalogKey>, ObservationError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let bytes = CURSOR_BASE64
        .decode(cursor.as_bytes())
        .map_err(|_| invalid_cursor())?;
    let text = String::from_utf8(bytes).map_err(|_| invalid_cursor())?;
    let parts: Vec<&str> = text.split('\0').collect();
    let [binding, service, environment, observation, scope] = parts[..] else {
        return Err(invalid_cursor());
    };
    let readable = |item: &str| {
        item.is_empty()
            || (item.chars().count() <= 255 && item.chars().all(crate::validation::printable))
    };
    if binding != context
        || ![service, environment, observation, scope]
            .into_iter()
            .all(readable)
    {
        return Err(invalid_cursor());
    }
    Ok(Some((
        service.to_owned(),
        environment.to_owned(),
        observation.to_owned(),
        scope.to_owned(),
    )))
}

// ── Rows ──

/// `_row`: a catalog row with what its evidence says.
fn row(catalog: &CatalogRow, delivery: Option<&AttributedDelivery>) -> ListRow {
    let status = delivery_status(catalog.enabled, catalog.artifact_ready, delivery);
    ListRow {
        scope_id: catalog.scope_id.clone(),
        service_name: catalog.service_name.clone(),
        environment: catalog.environment.clone(),
        observation_id: catalog.observation_id.clone(),
        description: catalog.description.clone(),
        enabled: catalog.enabled,
        overlay_id: catalog.overlay_id.clone(),
        expires_at: catalog.expires_at,
        preview: None,
        status,
        volume_24h: delivery.map(|found| ListVolume {
            events: found.events,
            spans: found.spans,
        }),
        metric_only: delivery.filter(|found| found.captured()).map(|_| false),
        last_event_at: delivery.and_then(|found| found.last_seen_at),
        health_reason: delivery
            .filter(|_| status == Some("unhealthy"))
            .and_then(|found| found.health_reason.clone()),
    }
}

fn target(row: &CatalogRow) -> Target {
    (
        row.service_name.clone(),
        row.environment.clone(),
        row.observation_id.clone(),
    )
}

/// `list_observation_entries`: one page of the list at `now`.
pub async fn list_observations(
    observations: &Observations,
    telemetry: Option<&Telemetry>,
    query: &ListQuery,
    now: DateTime<Utc>,
) -> Result<ListPage, Failure> {
    let context = cursor_context(query);
    let start = read_cursor(query.cursor.as_deref(), &context)?;
    let mut after = start.clone();
    let deadline = Instant::now() + DELIVERY_BUDGET;
    let statuses: BTreeSet<&str> = query.status.iter().map(String::as_str).collect();
    let needs_delivery = statuses.contains("delivering") || statuses.contains("unhealthy");
    let batch = if statuses.is_empty() {
        query.limit + 1
    } else {
        MAX_LIST_PAGE_SIZE
    };
    let limit = usize::try_from(query.limit).unwrap_or(0);
    let mut selected: Vec<(CatalogRow, ListRow)> = Vec::new();
    let mut next_key: Option<CatalogKey> = None;
    loop {
        let read = CatalogQuery {
            q: query.q.clone(),
            services: query.service.clone(),
            environments: query.environment.clone(),
            lifetime: query.lifetime,
            as_of: now,
            preview_since: query.previews_only.then(|| now - LATE_DATA_GRACE),
            after: after.clone(),
            limit: batch,
        };
        let mut catalog = {
            let mut tx = observations.store().begin().await?;
            let rows = tx.list_catalog(&read).await?;
            tx.commit().await?;
            rows
        };
        if catalog.is_empty() {
            break;
        }
        if statuses.is_empty() && catalog.len() > limit {
            catalog.truncate(limit);
            next_key = catalog.last().map(CatalogRow::key);
        }
        let targets: Vec<Target> = catalog.iter().map(target).collect();
        let evidence =
            read_attributed_delivery(telemetry, observations.encodings(), &targets, now, deadline)
                .await;
        if needs_delivery
            && evidence.is_none()
            && catalog
                .iter()
                .any(|item| item.enabled && item.artifact_ready)
        {
            if start == after {
                return Err(ObservationError::new(
                    503,
                    "telemetry_unavailable",
                    "Observation delivery could not be checked. Try again.",
                )
                .into());
            }
            next_key = after.clone();
            break;
        }
        for item in &catalog {
            let found = evidence.as_ref().and_then(|found| found.get(&target(item)));
            let listed = row(item, found);
            if statuses.is_empty() || listed.status.is_some_and(|s| statuses.contains(s)) {
                selected.push((item.clone(), listed));
            }
        }
        if selected.len() > limit {
            next_key = selected
                .get(limit.saturating_sub(1))
                .map(|(item, _)| item.key());
            break;
        }
        if statuses.is_empty() || (catalog.len() as i64) < batch {
            break;
        }
        after = catalog.last().map(CatalogRow::key);
    }
    selected.truncate(limit);
    if query.previews_only {
        let entries: Vec<&CatalogRow> = selected.iter().map(|(item, _)| item).collect();
        let matches = match_totals(telemetry, &entries).await?;
        for (item, listed) in &mut selected {
            if let (Some(preview_id), Some(state)) = (&item.preview_id, &item.preview_state) {
                listed.preview = Some(ListPreview {
                    preview_id: preview_id.clone(),
                    state: state.clone(),
                    matches: matches.get(preview_id).copied().unwrap_or(0),
                });
            }
        }
    }
    Ok(ListPage {
        rows: selected.into_iter().map(|(_, listed)| listed).collect(),
        next_cursor: next_key.map(|key| encode_cursor(&context, &key)),
    })
}

// ── The previews' match counts ──

/// `_MATCH_TOTALS_SQL`, its table in `scope`'s database.
pub fn match_totals_sql(scope: &ReadScope) -> String {
    let table = scope.table("metrics_sum");
    format!(
        "
SELECT preview_id, sum(toInt128(matches)) AS matches
FROM (
    SELECT window.1 AS preview_id, sum(Value) AS matches
    FROM {table}
    INNER JOIN (SELECT arrayJoin({{windows:Array(Tuple(String,String,Int64,Int64))}}) AS window) AS w
      ON Attributes['{PREVIEW_ID_ATTRIBUTE}'] = w.window.1 AND ServiceName = w.window.2
    WHERE MetricName = '{PREVIEW_METRIC}'
      AND NOT startsWith(Attributes['{OBSERVATION_ATTRIBUTE}'], '{PREVIEW_OBSERVATION_PREFIX}')
      AND ServiceName IN {{services:Array(String)}}
      AND TimeUnix >= fromUnixTimestamp64Milli({{start_ms:Int64}})
      AND TimeUnix <= fromUnixTimestamp64Milli({{cutoff_ms:Int64}})
      AND TimeUnix >= fromUnixTimestamp64Milli(w.window.3)
      AND TimeUnix <= fromUnixTimestamp64Milli(w.window.4)
    GROUP BY preview_id, ResourceAttributes['service.instance.id'],
        Attributes['{OBSERVATION_ATTRIBUTE}'], Attributes['{OUTPUT_ATTRIBUTE}']
)
GROUP BY preview_id
"
    )
}

/// The match totals' statement for these previews' rows, in `scope`, or none when no row names a
/// preview.
pub fn match_totals_read(scope: &ReadScope, rows: &[&CatalogRow]) -> Option<Read> {
    let windows: BTreeSet<(String, String, i64, i64)> = rows
        .iter()
        .filter_map(|row| {
            Some((
                row.preview_id.clone()?,
                row.service_name.clone(),
                python_millis(row.published_at?),
                python_millis(row.expires_at? + LATE_DATA_GRACE),
            ))
        })
        .collect();
    let services: BTreeSet<&str> = windows.iter().map(|w| w.1.as_str()).collect();
    let start = windows.iter().map(|w| w.2).min()?;
    let cutoff = windows.iter().map(|w| w.3).max()?;
    let tuples: Vec<Vec<ParamValue>> = windows
        .iter()
        .map(|(id, service, from, to)| {
            vec![
                ParamValue::Str(id.clone()),
                ParamValue::Str(service.clone()),
                ParamValue::Int(i128::from(*from)),
                ParamValue::Int(i128::from(*to)),
            ]
        })
        .collect();
    Some(Read {
        sql: match_totals_sql(scope),
        parameters: vec![
            ("windows".into(), bind_tuples(&tuples)),
            (
                "services".into(),
                bind_text(&ParamValue::strs(&services.into_iter().collect::<Vec<_>>())),
            ),
            ("start_ms".into(), start.to_string()),
            ("cutoff_ms".into(), cutoff.to_string()),
        ],
        settings: vec![(
            "max_execution_time".into(),
            MATCHES_STATEMENT_SECONDS.into(),
        )],
    })
}

fn counts_unavailable() -> Failure {
    ObservationError::new(
        503,
        "telemetry_unavailable",
        "Preview counts can't be read right now. Try again.",
    )
    .into()
}

/// `ObservationPreviewService.match_totals`: each preview's matches so far, every output of every
/// process, read once for the page.
async fn match_totals(
    telemetry: Option<&Telemetry>,
    rows: &[&CatalogRow],
) -> Result<HashMap<String, i64>, Failure> {
    let Some(telemetry) = telemetry else {
        if rows.iter().any(|row| row.preview_id.is_some()) {
            tracing::warn!("Observation preview match totals: this server reads no telemetry");
            return Err(counts_unavailable());
        }
        return Ok(HashMap::new());
    };
    let Some(read) = match_totals_read(telemetry.scope(), rows) else {
        return Ok(HashMap::new());
    };
    let totals =
        match tokio::time::timeout(MATCHES_BUDGET, telemetry.reader.query_bound(&read)).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(failure)) => {
                tracing::warn!(error = %failure.logged, "Observation preview match totals failed");
                return Err(counts_unavailable());
            }
            Err(_) => {
                tracing::warn!("Observation preview match totals timed out");
                return Err(counts_unavailable());
            }
        };
    Ok(totals
        .iter()
        .filter_map(|row| {
            let id = match row.get("preview_id") {
                Some(RowValue::Str(id)) => id.clone(),
                _ => return None,
            };
            let matches = match row.get("matches") {
                Some(RowValue::Int(n)) => i64::try_from(*n).unwrap_or(i64::MAX),
                _ => 0,
            };
            Some((id, matches))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query() -> ListQuery {
        ListQuery {
            q: None,
            service: vec!["b".into(), "a".into(), "b".into()],
            environment: Vec::new(),
            status: Vec::new(),
            lifetime: Lifetime::All,
            previews_only: false,
            cursor: None,
            limit: 50,
        }
    }

    #[test]
    fn a_cursor_reads_back_only_under_its_own_filters() {
        let context = cursor_context(&query());
        let key = (
            "checkout".to_owned(),
            "production".to_owned(),
            "job.done".to_owned(),
            "scope-1".to_owned(),
        );
        let cursor = encode_cursor(&context, &key);
        assert!(!cursor.contains('='));
        assert_eq!(read_cursor(Some(&cursor), &context).unwrap(), Some(key));
        // The same services in another order and repeated bind the same cursor.
        let same = ListQuery {
            service: vec!["a".into(), "b".into()],
            ..query()
        };
        assert_eq!(cursor_context(&same), context);
        let other = ListQuery {
            lifetime: Lifetime::Expiring,
            ..query()
        };
        assert_eq!(
            read_cursor(Some(&cursor), &cursor_context(&other))
                .unwrap_err()
                .code,
            "invalid_cursor"
        );
        for bad in ["not base64!", "bm90IGEga2V5", ""] {
            assert!(read_cursor(Some(bad), &context).is_err(), "{bad}");
        }
        let unprintable = encode_cursor(
            &context,
            &("a\u{7}".into(), String::new(), String::new(), String::new()),
        );
        assert!(read_cursor(Some(&unprintable), &context).is_err());
    }

    #[test]
    fn the_match_totals_read_the_hosted_statement_in_the_installations_database() {
        let at = |text: &str| {
            Some(
                DateTime::parse_from_rfc3339(text)
                    .unwrap()
                    .with_timezone(&Utc),
            )
        };
        let preview = |id: &str, service: &str| CatalogRow {
            scope_id: "s".into(),
            service_name: service.into(),
            environment: "production".into(),
            observation_id: "observation_preview.x".into(),
            description: String::new(),
            enabled: true,
            artifact_ready: true,
            overlay_id: Some(id.into()),
            expires_at: at("2026-12-03T14:10:00Z"),
            preview_id: Some(id.into()),
            preview_state: Some("active".into()),
            published_at: at("2026-12-03T13:50:00Z"),
        };
        let (one, two) = (preview("preview-b", "web"), preview("preview-a", "api"));
        let scope = ReadScope::single("telemetry");
        let read = match_totals_read(&scope, &[&one, &two, &one]).unwrap();
        assert!(read.sql.contains("    FROM telemetry.metrics_sum\n"));
        assert_eq!(
            read.parameters,
            vec![
                (
                    "windows".to_owned(),
                    "[('preview-a', 'api', 1796305800000, 1796307300000), \
                     ('preview-b', 'web', 1796305800000, 1796307300000)]"
                        .to_owned()
                ),
                ("services".to_owned(), "['api', 'web']".to_owned()),
                ("start_ms".to_owned(), "1796305800000".to_owned()),
                ("cutoff_ms".to_owned(), "1796307300000".to_owned()),
            ]
        );
        let baseline = CatalogRow {
            preview_id: None,
            ..one
        };
        assert!(match_totals_read(&scope, &[&baseline]).is_none());
    }
}
