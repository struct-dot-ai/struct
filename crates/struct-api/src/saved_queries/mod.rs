//! Explore's saved queries: a named query document on one Explore tab, the saver's own or shared
//! with everyone, and who sees, changes and deletes each one.
//!
//! - A saved query belongs to the person who saved it and to one tab. A private one is its owner's
//!   alone; to anyone else it does not exist (404). A team one is listed and opened by everyone. An
//!   administrator role widens nothing for a private query.
//! - Only the owner changes a saved query (its name, tab, visibility or document): anyone else gets
//!   403 for a team query and 404 for a private one. The owner deletes it; an administrator also
//!   deletes a team one.
//! - What is kept is the query document without its range: a saved query runs over the range in
//!   view when it is opened. The document must be one `POST /api/telemetry/query` could run: a
//!   query document (kind `query`) that the run's own checks pass, checked without reading
//!   telemetry.
//! - Its tab is the tab its document opens in: its first query's signal. The tab is written only
//!   together with the document it comes from, so changes at once can't part them.
//! - An installation keeps at most [`SavedQueriesConfig::limit`]; a save past that is refused (409).
//!
//! The routes are in [`routes`]; the store is [`crate::store::saved_queries`].

pub mod routes;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use struct_ql::errors::{Fail, Refusal};
use struct_ql::evaluate::check_query_document;
use struct_ql::json::Json;
use struct_ql::scope::ReadScope;
use struct_ql::validate::{validate_condition, Document};
use struct_ql::TextParser;

use crate::dashboards::Names;
use crate::store::saved_queries::{
    Added, SavedQueryChange, SavedQueryRecord, SavedQueryStore, PRIVATE, TEAM,
};
use crate::store::StoreError;
use crate::time::serialize_datetime;

/// The tabs, in the order Explore shows them.
pub const SIGNALS: [&str; 3] = ["logs", "traces", "metrics"];
pub const VISIBILITIES: [&str; 2] = [PRIVATE, TEAM];
/// The longest name, in characters, once trimmed.
pub const MAX_NAME_CHARS: usize = 120;
/// The longest document, in characters of compact JSON, as `POST /api/telemetry/query` counts it.
pub const MAX_DOCUMENT_CHARS: usize = 65_536;
/// Every saved query of an installation, of every person and tab together.
pub const MAX_SAVED_QUERIES: u64 = 1_000;

/// A document saved without a range is checked over this one; it is never stored or run.
const CHECK_RANGE: &str = "1h";

/// How saved queries are served where they are.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedQueriesConfig {
    /// The most saved queries kept, of every person and tab together.
    pub limit: u64,
    /// Who saved a query the names don't know, such as someone removed since.
    pub unknown_owner: String,
    /// What keeps the saved queries, in a refusal past the limit: "An installation".
    pub keeper: String,
}

impl Default for SavedQueriesConfig {
    fn default() -> Self {
        Self {
            limit: MAX_SAVED_QUERIES,
            unknown_owner: "A person".into(),
            keeper: "An installation".into(),
        }
    }
}

/// What the saved-query routes are served from: the store, the names they show, and the words.
#[derive(Clone)]
pub struct SavedQueries {
    store: Arc<dyn SavedQueryStore>,
    names: Option<Arc<dyn Names>>,
    config: SavedQueriesConfig,
}

/// The signed-in person, and whether they are an administrator now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedQueryCaller {
    pub user_id: String,
    pub is_admin: bool,
}

/// Why a saved-query route refused.
#[derive(Debug, Clone, PartialEq)]
pub enum SavedQueryError {
    /// None with the id, or another person's private one.
    NotFound,
    /// Another person's team query.
    Forbidden(String),
    /// A document a run would refuse, or a tab other than its document's.
    Invalid(String),
    /// The installation keeps as many saved queries as it may.
    Full(String),
    /// Checking the document needs what this server does not do yet.
    NotBuilt(String),
    /// The check stopped where it never should.
    CheckFailed(String),
    Store(StoreError),
}

impl From<StoreError> for SavedQueryError {
    fn from(error: StoreError) -> Self {
        SavedQueryError::Store(error)
    }
}

/// A saved query as the routes answer it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQueryView {
    pub id: String,
    pub name: String,
    pub signal: String,
    pub visibility: String,
    /// The query document as saved, without a range, in its writer's key order.
    pub document: Json,
    /// Who saved it: a person's name, or [`SavedQueriesConfig::unknown_owner`].
    pub owner_name: String,
    /// The caller saved it, so they may change it.
    pub mine: bool,
    /// The caller may delete it: their own, or a team query when they are an administrator.
    pub can_delete: bool,
    #[serde(serialize_with = "serialize_datetime")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    pub updated_at: DateTime<Utc>,
}

/// One tab's saved queries the caller sees, by name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SavedQueryList {
    pub queries: Vec<SavedQueryView>,
}

/// A new saved query, its fields checked.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSavedQuery {
    pub name: String,
    pub signal: String,
    pub visibility: String,
    /// The document as it was sent, in its writer's key order.
    pub document: Json,
}

/// What to change of a saved query, its fields checked; at least one is given.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SavedQueryUpdate {
    pub name: Option<String>,
    pub signal: Option<String>,
    pub visibility: Option<String>,
    pub document: Option<Json>,
}

/// The document as stored and the tab it opens in, or why it can't be saved. It is checked as a run
/// checks it, over a nominal range when it has none, and kept as sent, without its range.
pub fn checked_document(
    document: &Json,
    scope: &ReadScope,
) -> Result<(String, String), SavedQueryError> {
    let cannot = |why: String| SavedQueryError::Invalid(format!("The query can't run: {why}"));
    if document.get("kind") != Some(&Json::Str("query".into())) {
        return Err(cannot(
            "kind: save a query document (kind \"query\").".into(),
        ));
    }
    let Json::Object(items) = document else {
        return Err(cannot(
            "kind: save a query document (kind \"query\").".into(),
        ));
    };
    let mut ranged = items.clone();
    if !ranged.iter().any(|(key, _)| key == "range") {
        ranged.push((
            "range".into(),
            Json::Object(vec![("last".into(), Json::Str(CHECK_RANGE.into()))]),
        ));
    }
    let parser = TextParser::shared();
    let validation = validate_condition(&Json::Object(ranged), None, &*parser).map_err(unbuilt)?;
    let parsed = match validation.document {
        Some(Document::Query(parsed)) if validation.ok => parsed,
        _ => {
            let reasons: Vec<&str> = validation
                .errors
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            return Err(cannot(reasons.join("; ")));
        }
    };
    match check_query_document(&parsed, &*parser, scope) {
        Ok(()) => {}
        Err(Fail::Condition(error)) => return Err(cannot(error.to_string())),
        Err(Fail::QueryFailed(text)) => return Err(cannot(text)),
        Err(other) => return Err(unbuilt(other)),
    }
    let tab = parsed
        .queries
        .first()
        .map(|query| query.signal.as_str().to_owned())
        .ok_or_else(|| cannot("queries: save a query with at least one query.".into()))?;
    let kept = Json::Object(
        items
            .iter()
            .filter(|(key, _)| key != "range")
            .cloned()
            .collect(),
    );
    let text = kept
        .python_dumps(false, false, true)
        .ok_or_else(|| SavedQueryError::CheckFailed("the document could not be written".into()))?;
    Ok((text, tab))
}

fn unbuilt(fail: Fail) -> SavedQueryError {
    match fail {
        Fail::Refused(Refusal::Unsupported { feature }) => {
            SavedQueryError::NotBuilt(format!("This server does not do this yet: {feature}."))
        }
        Fail::Refused(Refusal::NoTree { what, text }) => SavedQueryError::NotBuilt(format!(
            "This server does not do this yet: reading this {what} as the hosted API does: {text}"
        )),
        other => SavedQueryError::CheckFailed(format!("{other:?}")),
    }
}

/// The compact JSON length `POST /api/telemetry/query` measures a document by.
pub fn document_chars(document: &Json) -> usize {
    document
        .python_dumps(false, false, true)
        .map_or(usize::MAX, |text| text.chars().count())
}

fn other_tab(signal: &str, tab: &str) -> SavedQueryError {
    SavedQueryError::Invalid(format!(
        "This query opens on Explore's {tab} tab, so its signal is \"{tab}\", not \"{signal}\"."
    ))
}

fn may_delete(row: &SavedQueryRecord, caller: &SavedQueryCaller) -> bool {
    row.owner_user_id == caller.user_id || (row.visibility == TEAM && caller.is_admin)
}

fn readable(
    row: Option<SavedQueryRecord>,
    caller: &SavedQueryCaller,
) -> Result<SavedQueryRecord, SavedQueryError> {
    match row {
        Some(row) if row.visibility == TEAM || row.owner_user_id == caller.user_id => Ok(row),
        _ => Err(SavedQueryError::NotFound),
    }
}

fn thousands(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

impl SavedQueries {
    pub fn new(store: Arc<dyn SavedQueryStore>, config: SavedQueriesConfig) -> Self {
        Self {
            store,
            names: None,
            config,
        }
    }

    /// Show people by these names instead of none.
    pub fn with_names(self, names: Arc<dyn Names>) -> Self {
        Self {
            names: Some(names),
            ..self
        }
    }

    pub fn store(&self) -> &dyn SavedQueryStore {
        self.store.as_ref()
    }

    pub fn config(&self) -> &SavedQueriesConfig {
        &self.config
    }

    async fn owner_names(
        &self,
        user_ids: BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, SavedQueryError> {
        match &self.names {
            Some(names) if !user_ids.is_empty() => Ok(names.people(&user_ids).await?),
            _ => Ok(BTreeMap::new()),
        }
    }

    fn view(
        &self,
        row: SavedQueryRecord,
        caller: &SavedQueryCaller,
        names: &BTreeMap<String, String>,
    ) -> Result<SavedQueryView, SavedQueryError> {
        let document = Json::parse(&row.document_text).map_err(|error| {
            SavedQueryError::CheckFailed(format!("a stored saved query does not read: {error:?}"))
        })?;
        let owner_name = names
            .get(&row.owner_user_id)
            .filter(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| self.config.unknown_owner.clone());
        Ok(SavedQueryView {
            can_delete: may_delete(&row, caller),
            mine: row.owner_user_id == caller.user_id,
            id: row.id,
            name: row.name,
            signal: row.signal,
            visibility: row.visibility,
            document,
            owner_name,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }

    async fn one(
        &self,
        row: SavedQueryRecord,
        caller: &SavedQueryCaller,
    ) -> Result<SavedQueryView, SavedQueryError> {
        let names = self
            .owner_names(BTreeSet::from([row.owner_user_id.clone()]))
            .await?;
        self.view(row, caller, &names)
    }

    /// One tab's queries the caller sees, by name: their own, and every team query.
    pub async fn list(
        &self,
        caller: &SavedQueryCaller,
        signal: &str,
    ) -> Result<SavedQueryList, SavedQueryError> {
        let rows = self.store.visible(&caller.user_id, signal).await?;
        let names = self
            .owner_names(rows.iter().map(|row| row.owner_user_id.clone()).collect())
            .await?;
        let queries = rows
            .into_iter()
            .map(|row| self.view(row, caller, &names))
            .collect::<Result<_, _>>()?;
        Ok(SavedQueryList { queries })
    }

    /// Save a query as the caller's.
    pub async fn create(
        &self,
        caller: &SavedQueryCaller,
        request: NewSavedQuery,
        scope: &ReadScope,
        now: DateTime<Utc>,
    ) -> Result<SavedQueryView, SavedQueryError> {
        let (text, tab) = checked_document(&request.document, scope)?;
        if request.signal != tab {
            return Err(other_tab(&request.signal, &tab));
        }
        let row = SavedQueryRecord {
            id: uuid::Uuid::new_v4().to_string(),
            owner_user_id: caller.user_id.clone(),
            signal: tab,
            name: request.name,
            visibility: request.visibility,
            document_text: text,
            created_at: now,
            updated_at: now,
        };
        match self.store.add(row, self.config.limit).await? {
            Added::Stored(stored) => {
                tracing::info!(signal = %stored.signal, visibility = %stored.visibility, "explore_saved_query_created");
                self.one(stored, caller).await
            }
            Added::Full => Err(SavedQueryError::Full(format!(
                "{} can keep {} saved queries. Delete one first.",
                self.config.keeper,
                thousands(self.config.limit)
            ))),
        }
    }

    /// Change one of the caller's own queries.
    pub async fn update(
        &self,
        caller: &SavedQueryCaller,
        id: &str,
        request: SavedQueryUpdate,
        scope: &ReadScope,
        now: DateTime<Utc>,
    ) -> Result<SavedQueryView, SavedQueryError> {
        let row = readable(self.store.get(id).await?, caller)?;
        if row.owner_user_id != caller.user_id {
            return Err(SavedQueryError::Forbidden(
                "Only the person who saved this query can change it. Save it as a new one.".into(),
            ));
        }
        let mut change = SavedQueryChange {
            name: request.name,
            visibility: request.visibility,
            document: None,
        };
        let signal = request.signal.unwrap_or_else(|| row.signal.clone());
        match &request.document {
            Some(document) => {
                let (text, tab) = checked_document(document, scope)?;
                if tab != signal {
                    return Err(other_tab(&signal, &tab));
                }
                change.document = Some((text, tab));
            }
            None if signal != row.signal => return Err(other_tab(&signal, &row.signal)),
            None => {}
        }
        if change.is_empty() {
            // Only the tab it is already on: nothing to write.
            return self.one(row, caller).await;
        }
        let changed = self
            .store
            .change(id, &caller.user_id, &change, now)
            .await?
            .ok_or(SavedQueryError::NotFound)?;
        self.one(changed, caller).await
    }

    /// Delete the caller's own query, or, for an administrator, a team one.
    pub async fn delete(&self, caller: &SavedQueryCaller, id: &str) -> Result<(), SavedQueryError> {
        let row = readable(self.store.get(id).await?, caller)?;
        if !may_delete(&row, caller) {
            return Err(SavedQueryError::Forbidden(
                "Only the person who saved this query, or an admin for a team query, can delete it."
                    .into(),
            ));
        }
        if !self
            .store
            .remove(id, &caller.user_id, caller.is_admin)
            .await?
        {
            // Deleted meanwhile, or made private by its owner meanwhile: gone to anyone else too.
            return Err(SavedQueryError::NotFound);
        }
        tracing::info!(
            by_owner = row.owner_user_id == caller.user_id,
            "explore_saved_query_deleted"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;
