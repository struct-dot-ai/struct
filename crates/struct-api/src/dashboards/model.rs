use serde::Serialize;
use serde_json::Value;

use crate::observations::model::ObservationActor;
use crate::time::{serialize_datetime, serialize_optional_datetime};
use chrono::{DateTime, Utc};

/// One problem in a document: a JSON Pointer and what to change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    #[serde(rename = "where")]
    pub at: String,
    pub problem: String,
}

impl Issue {
    pub fn new(at: impl Into<String>, problem: impl Into<String>) -> Self {
        Self {
            at: at.into(),
            problem: problem.into(),
        }
    }
}

/// Who owns a dashboard or saved a version: the document's `{type, name, via}` and the stored actor.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActorView {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    pub via: Option<String>,
    pub actor: ObservationActor,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub folder: Option<String>,
    pub visibility: String,
    pub owner: Option<ActorView>,
    pub latest_version: i32,
    pub panel_count: i32,
    #[serde(serialize_with = "serialize_datetime")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    pub updated_at: DateTime<Utc>,
    pub updated_by: ActorView,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub deleted_at: Option<DateTime<Utc>>,
    pub link: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSummary {
    pub version: i32,
    #[serde(serialize_with = "serialize_datetime")]
    pub saved_at: DateTime<Utc>,
    pub author: ActorView,
    pub based_on_version: Option<i32>,
    pub restored_from_version: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub dashboard: Summary,
    pub version: VersionSummary,
    pub document_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct List {
    pub dashboards: Vec<Summary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionList {
    pub versions: Vec<VersionSummary>,
    pub next_before: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelRead {
    pub query: String,
    pub source: Option<String>,
    pub reason: Option<String>,
    pub read_rows: Option<i64>,
    pub seconds: Option<f64>,
    pub stopped: Option<String>,
    pub step_widened: Option<Value>,
}

/// What a panel showed during the save check.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelResult {
    pub panel_id: String,
    pub status: String,
    pub queries: Vec<String>,
    pub message: Option<String>,
    pub reads: Vec<PanelRead>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub path: String,
    pub kind: &'static str,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ChangeCounts {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diff {
    pub from_version: Option<i32>,
    pub to_version: Option<i32>,
    pub changes: Vec<Change>,
    pub summary: ChangeCounts,
}

/// A save's outcome. A dry run saves nothing: `dashboard` is the current version, if any.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult {
    pub dry_run: bool,
    pub changed: bool,
    pub dashboard: Option<Detail>,
    pub panels: Vec<PanelResult>,
    pub warnings: Vec<Issue>,
    pub changes: Option<Diff>,
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Home {
    pub dashboard: Option<Summary>,
    pub source: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub name: String,
    pub dashboard_count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderList {
    pub folders: Vec<Folder>,
    pub no_folder_count: i64,
}
