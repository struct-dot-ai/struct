//! Who changed Observations and when: publications and unpublished drafts on request,
//! newest first by time then ID.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Datelike, Utc};
use ring::digest;
use serde::Serialize;
use serde_json::{json, Value};

use super::encoding::hex;
use super::error::{invalid_cursor, Failure, ObservationError};
use super::model::{ObservationActor, Target};
use super::service::{isoformat, Observations};
use crate::time::{serialize_datetime, serialize_optional_datetime};

/// How many Observation IDs an entry lists; the rest are counted.
pub const MAX_LISTED_IDS: i64 = 20;

/// What a history read asks the store for.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryQuery {
    pub scope_id: Option<String>,
    pub include_drafts: bool,
    /// Only entries older than this (time, ID).
    pub before: Option<(DateTime<Utc>, String)>,
    pub limit: i64,
    pub observation_id: Option<String>,
}

/// One row of the merged listing, its operations already summarized.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    /// `publication` or `draft`.
    pub kind: String,
    pub id: String,
    pub at: DateTime<Utc>,
    pub draft_id: Option<String>,
    pub revision: Option<i64>,
    pub target_revision: Option<i64>,
    pub expires_at: Option<DateTime<Utc>>,
    pub publisher: Option<Value>,
    pub published_by: Option<String>,
    pub target_overlay_id: Option<String>,
    pub expected_target_revision: Option<i64>,
    pub creator: Option<Value>,
    pub created_by: Option<String>,
    pub scope_id: Option<String>,
    pub service: Option<String>,
    pub environment: Option<String>,
    pub summary: OperationSummary,
}

/// A draft's operations, summarized as the hosted listing's SQL does.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OperationSummary {
    /// Operations per kind, in a JSONB object's key order: shorter keys first, then by bytes.
    pub counts: Vec<(String, i64)>,
    /// The first [`MAX_LISTED_IDS`] distinct Observation IDs, by where they first appear.
    pub observation_ids: Vec<String>,
    /// How many distinct Observation IDs the operations name.
    pub observation_count: i64,
}

/// JSONB's key order: by length, then bytewise.
pub fn jsonb_key_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

impl OperationSummary {
    /// The summary of a stored operations array.
    pub fn of(operations: &Value) -> Self {
        let items = operations.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut counts: Vec<(String, i64)> = Vec::new();
        let mut named: Vec<String> = Vec::new();
        for item in items {
            if let Some(kind) = item.get("kind").and_then(Value::as_str) {
                match counts.iter_mut().find(|(k, _)| k == kind) {
                    Some((_, n)) => *n += 1,
                    None => counts.push((kind.to_owned(), 1)),
                }
            }
            if let Some(id) = item.get("observationId").and_then(Value::as_str) {
                if !named.iter().any(|n| n == id) {
                    named.push(id.to_owned());
                }
            }
        }
        counts.sort_by(|a, b| jsonb_key_order(&a.0, &b.0));
        let observation_count = named.len() as i64;
        named.truncate(MAX_LISTED_IDS as usize);
        Self {
            counts,
            observation_ids: named,
            observation_count,
        }
    }
}

/// Whether stored operations name this Observation, as `operations @> [{"observationId": id}]`.
pub fn operations_name(operations: &Value, observation_id: &str) -> bool {
    operations.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("observationId").and_then(Value::as_str) == Some(observation_id))
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryOperations {
    pub counts: OrderedCounts,
    pub observation_ids: Vec<String>,
    pub observation_ids_omitted: i64,
}

/// Counts written in the order the store gave them.
#[derive(Debug, Clone)]
pub struct OrderedCounts(pub Vec<(String, i64)>);

impl Serialize for OrderedCounts {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub kind: String,
    pub id: String,
    #[serde(serialize_with = "serialize_datetime")]
    pub at: DateTime<Utc>,
    pub actor: Option<ObservationActor>,
    pub scope_id: Option<String>,
    pub service_name: Option<String>,
    pub environment: Option<String>,
    pub target: Option<Target>,
    pub revision: Option<i64>,
    pub target_revision: Option<i64>,
    pub expected_target_revision: Option<i64>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub expires_at: Option<DateTime<Utc>>,
    pub draft_id: Option<String>,
    pub operations: Option<HistoryOperations>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub next_cursor: Option<String>,
}

fn entry(row: &HistoryRow) -> HistoryEntry {
    let mut entry = HistoryEntry {
        kind: row.kind.clone(),
        id: row.id.clone(),
        at: row.at,
        actor: None,
        scope_id: None,
        service_name: None,
        environment: None,
        target: None,
        revision: None,
        target_revision: None,
        expected_target_revision: None,
        expires_at: None,
        draft_id: None,
        operations: None,
    };
    entry.scope_id = row.scope_id.clone();
    entry.service_name = row.service.clone();
    entry.environment = row.environment.clone();
    entry.draft_id = row.draft_id.clone();
    entry.target = Some(match &row.target_overlay_id {
        None => Target::Baseline,
        Some(id) => Target::Overlay(id.clone()),
    });
    let listed = row.summary.observation_ids.clone();
    entry.operations = Some(HistoryOperations {
        counts: OrderedCounts(row.summary.counts.clone()),
        observation_ids_omitted: (row.summary.observation_count - listed.len() as i64).max(0),
        observation_ids: listed,
    });
    if row.kind == "draft" {
        entry.actor = ObservationActor::loaded(row.creator.as_ref(), row.created_by.as_deref());
        entry.expected_target_revision = row.expected_target_revision;
    } else {
        entry.actor = ObservationActor::loaded(row.publisher.as_ref(), row.published_by.as_deref());
        entry.revision = row.revision;
        entry.target_revision = row.target_revision;
        entry.expires_at = row.expires_at;
    }
    entry
}

fn observation_key(observation_id: Option<&str>) -> Option<String> {
    observation_id.map(|id| hex(digest::digest(&digest::SHA256, id.as_bytes()).as_ref()))
}

/// The hosted cursor: compact JSON, base64url without padding.
pub fn encode_cursor(
    scope_id: Option<&str>,
    include_drafts: bool,
    at: &DateTime<Utc>,
    entry_id: &str,
    observation_id: Option<&str>,
) -> String {
    let mut text = format!(
        "{{\"v\":{},\"s\":{},\"d\":{},\"at\":{},\"id\":{}",
        if observation_id.is_some() { 2 } else { 1 },
        scope_id.map_or("null".to_owned(), ascii_json),
        include_drafts,
        ascii_json(&isoformat(at)),
        ascii_json(entry_id),
    );
    if let Some(key) = observation_key(observation_id) {
        text.push_str(&format!(",\"o\":\"{key}\""));
    }
    text.push('}');
    URL_SAFE_NO_PAD.encode(text)
}

fn ascii_json(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The last entry's time and ID, or a refusal for a cursor of another listing or with bad fields.
pub fn decode_cursor(
    cursor: Option<&str>,
    scope_id: Option<&str>,
    include_drafts: bool,
    observation_id: Option<&str>,
) -> Result<Option<(DateTime<Utc>, String)>, ObservationError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let decoded = URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('='))
        .map_err(|_| invalid_cursor())?;
    let value: Value = serde_json::from_slice(&decoded).map_err(|_| invalid_cursor())?;
    let expected_version = if observation_id.is_some() { 2 } else { 1 };
    let at = value
        .get("at")
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .ok_or_else(invalid_cursor)?;
    let entry_id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid_cursor)?;
    let same = value.get("v").and_then(Value::as_i64) == Some(expected_version)
        && value.get("s") == Some(&scope_id.map_or(Value::Null, |s| json!(s)))
        && value.get("d") == Some(&Value::Bool(include_drafts))
        && value.get("o").unwrap_or(&Value::Null)
            == &observation_key(observation_id).map_or(Value::Null, Value::String);
    // Python's datetimes hold years 1 to 9999, before and after the move to UTC.
    let in_range = |year: i32| (1..=9999).contains(&year);
    let fits = (1..=64).contains(&entry_id.chars().count())
        && entry_id.chars().all(crate::validation::printable)
        && in_range(at.year())
        && in_range(at.with_timezone(&Utc).year());
    if !same || !fits {
        return Err(invalid_cursor());
    }
    Ok(Some((at.with_timezone(&Utc), entry_id.to_owned())))
}

impl Observations {
    /// `GET /observations/history`.
    pub async fn history(
        &self,
        scope_id: Option<&str>,
        include_drafts: bool,
        observation_id: Option<&str>,
        cursor: Option<&str>,
        limit: i64,
    ) -> Result<HistoryPage, Failure> {
        let before = decode_cursor(cursor, scope_id, include_drafts, observation_id)?;
        if let Some(scope_id) = scope_id {
            self.require_scope(scope_id).await?;
        }
        let mut tx = self.store.begin().await?;
        let rows = tx
            .history_rows(&HistoryQuery {
                scope_id: scope_id.map(str::to_owned),
                include_drafts,
                before,
                limit: limit + 1,
                observation_id: observation_id.map(str::to_owned),
            })
            .await?;
        tx.commit().await?;
        let shown = &rows[..rows.len().min(limit.max(0) as usize)];
        let next_cursor = (rows.len() > shown.len())
            .then(|| shown.last())
            .flatten()
            .map(|last| {
                encode_cursor(scope_id, include_drafts, &last.at, &last.id, observation_id)
            });
        Ok(HistoryPage {
            entries: shown.iter().map(entry).collect(),
            next_cursor,
        })
    }
}
