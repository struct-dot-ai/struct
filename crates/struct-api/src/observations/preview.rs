//! Observation previews: a counting copy of a draft, published as a temporary overlay.
//!
//! A preview is an ordinary overlay. Each version of the draft's changed Observations keeps its
//! target, points, captures and conditions; its outputs become one `observation_preview` counter
//! each, labelled with literal attributes only, so the copy captures the same values but sends none
//! of them. The copy is drafted into a new `preview-<draftId>-<attempt>` overlay and published
//! through the normal publication, so the caller's key, the switch, the limits, history and expiry
//! all apply. SDKs install it like any other Observation; its counts come back as metric points,
//! which [`super::preview_status`] reads.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;

use super::compiler::{CompiledDocument, CompiledObservation, CompiledVersion};
use super::configuration::Configuration;
use super::definitions::{python_float, Json};
use super::drafts::{PREVIEW_OBSERVATION_PREFIX, PREVIEW_OVERLAY_PREFIX};
use super::encoding::{metric_encodings, python_repr};
use super::error::{Failure, ObservationError};
use super::model::{
    DraftChange, ObservationActor, ObservationExpiry, ObservationPublication, OverlayRow, ScopeRow,
    Target,
};
use super::publication::{busy, store_failure, turned_off, PreviewRule, Publisher};
use super::request::{CreateDraftRequest, RequestOperation};
use super::restriction::Restriction;
use super::service::{
    draft_archive_version, load_draft, read_configuration, record_change, require_archive_version,
    ConfigurationReadError, Observations, MAX_DOCUMENT_BYTES,
};
use super::store::ObservationTx;
use crate::error::ApiError;
use crate::time::{serialize_datetime, serialize_optional_datetime, Clock};

/// The counters' metric, unit and attributes.
pub const PREVIEW_METRIC: &str = "observation_preview";
pub const PREVIEW_UNIT: &str = "{match}";
pub const PREVIEW_ID_ATTRIBUTE: &str = "observation_preview.id";
pub const OBSERVATION_ATTRIBUTE: &str = "observation_preview.observation_id";
pub const OUTPUT_ATTRIBUTE: &str = "observation_preview.output";
/// A call counter's output attribute: the one a Go preview counter must have.
pub const CALLS_OUTPUT: &str = "/emit/event";
/// What a call counter's Observation attribute starts with, before its source Observation's ID.
pub const CALLS_PREFIX: &str = "observation_preview.calls.";

/// How long a preview counts unless asked otherwise, and the shortest and longest it may.
pub const DEFAULT_SECONDS: i64 = 300;
pub const MIN_SECONDS: i64 = 60;
pub const MAX_SECONDS: i64 = 900;

/// Metric points collected up to this long after the preview expired or ended still count.
pub const LATE_DATA_GRACE: Duration = Duration::minutes(5);
/// An SDK removes an ended preview on a poll once its configuration is ready; this allows for
/// failed polls. A counter point's start is when its collection interval began, so a point
/// starting later than this after the end holds counts made after the SDK should have removed the
/// preview.
pub const STOP_PICKUP: Duration = Duration::minutes(2);
/// The SDK's per-process instrument limit; each distinct metric encoding takes one.
pub const MAX_INSTRUMENTS: usize = 1_000;
/// The SDK's built-in self-metrics, one slot each.
pub const SLOT_HEADROOM: usize = 11;
/// Changes read per page of the draft's diff.
const DIFF_PAGE: i64 = 500;
/// Stored definitions read per transaction while copying or preparing capacity.
const PREPARE_BATCH: usize = 64;
/// How often a start prepares again when a racing publication adds definitions it has not read.
const PREPARE_ATTEMPTS: usize = 3;
/// The longest Observation ID.
const MAX_OBSERVATION_ID: usize = 255;
/// A refused stop that a racing stop or the deadline explains: the preview has ended either way.
const STOP_RACES: [&str; 5] = [
    "target_revision_stale",
    "overlay_ended",
    "overlay_expired",
    "invalid_draft",
    "agent_review_stale",
];

/// A pause before each attempt to publish a preview's counting draft, given the attempt's number
/// (1 to 3): after the start prepared its copy and the scope's encodings, and outside every lock.
/// What tests use to change the scope between a start's preparation and its publication; a server
/// has none ([`Observations::with_preview_attempt_hook`]).
pub type PreviewAttemptHook =
    Arc<dyn Fn(usize) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

// ── Answers ──

/// One Observation of a started preview: its reserved copy and the source outputs it counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewObservation {
    pub preview_observation_id: String,
    pub source_observation_id: String,
    pub outputs: Vec<String>,
}

/// A started preview: a temporary overlay counting what the draft would emit, sending no values.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreview {
    pub preview_id: String,
    pub draft_id: String,
    pub scope_id: String,
    pub service_name: String,
    pub environment: String,
    pub publication: ObservationPublication,
    #[serde(serialize_with = "serialize_datetime")]
    pub expires_at: DateTime<Utc>,
    pub observations: Vec<ObservationPreviewObservation>,
}

/// One preview: who started it and whether it is still counting.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPreviewSummary {
    pub preview_id: String,
    pub draft_id: String,
    pub scope_id: String,
    pub service_name: String,
    pub environment: String,
    pub state: &'static str,
    pub started_by: Option<ObservationActor>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub published_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_datetime")]
    pub expires_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(serialize_with = "serialize_datetime")]
    pub finalizes_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationPreviewList {
    pub previews: Vec<ObservationPreviewSummary>,
    pub truncated: bool,
}

/// A preview after a stop: the `endOverlay` publication, or `null` when it had already ended or
/// expired.
#[derive(Debug, Clone, Serialize)]
pub struct StoppedObservationPreview {
    #[serde(flatten)]
    pub summary: ObservationPreviewSummary,
    pub publication: Option<ObservationPublication>,
}

// ── Identities ──

/// `preview-<draftId>-<attempt>`.
pub fn preview_id_for(draft_id: &str, attempt: usize) -> String {
    format!("{PREVIEW_OVERLAY_PREFIX}{draft_id}-{attempt}")
}

/// The draft and attempt a preview ID names; `None` for anything else.
pub fn parse_preview_id(preview_id: &str) -> Option<(String, u64)> {
    let rest = preview_id.strip_prefix(PREVIEW_OVERLAY_PREFIX)?;
    let (draft_id, attempt) = rest.rsplit_once('-')?;
    if draft_id.is_empty() || attempt.is_empty() || !attempt.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((draft_id.to_owned(), attempt.parse().ok()?))
}

/// A reserved ID, so a preview never reserves or overrides a real Observation's identity.
pub fn preview_observation_id(draft_id: &str, attempt: u64, source_id: &str) -> String {
    format!("{PREVIEW_OBSERVATION_PREFIX}{draft_id}.{attempt}.{source_id}")
}

/// The Observation attribute a call counter's points carry for a source Observation. A source
/// Observation's ID never starts with the reserved prefix, so it is never a source's own.
pub fn preview_calls_label(source_id: &str) -> String {
    format!("{CALLS_PREFIX}{source_id}")
}

/// The reserved ID of the Observation that counts calls of a source Observation's hook: a preview
/// Observation ID, as every preview Observation has, for its label in place of the source's ID.
pub fn preview_calls_id(draft_id: &str, attempt: u64, source_id: &str) -> String {
    preview_observation_id(draft_id, attempt, &preview_calls_label(source_id))
}

/// The preview Observation ID a health report names, with a call counter's ID mapped back to the
/// counting copy of its source Observation.
pub fn preview_member(observation_id: &str, prefix: &str) -> String {
    match observation_id
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(CALLS_PREFIX))
    {
        Some(source) => format!("{prefix}{source}"),
        None => observation_id.to_owned(),
    }
}

/// The definitions an overlay's first draft adds: every version of its `addObservation`
/// operations, sorted.
pub fn added_definition_ids(operations: &Value) -> Vec<String> {
    operations
        .as_array()
        .into_iter()
        .flatten()
        .filter(|operation| operation.get("kind").and_then(Value::as_str) == Some("addObservation"))
        .flat_map(|operation| {
            operation
                .get("versions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|version| version.get("definitionId").and_then(Value::as_str))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn not_found() -> ObservationError {
    ObservationError::new(404, "preview_not_found", "No preview has this ID.")
}

fn capacity_error(used: usize, slots: usize) -> ObservationError {
    ObservationError::new(
        422,
        "preview_capacity",
        format!(
            "The scope's {used} metric outputs plus this preview's {slots} counters would leave SDKs fewer than \
             {SLOT_HEADROOM} of their {MAX_INSTRUMENTS} metric slots. Preview fewer Observations."
        ),
    )
}

/// A stored definition the copy cannot be made from: a fault of the server, not the request.
fn unreadable(what: &str) -> Failure {
    tracing::error!(what, "a preview's counting copy can't be made");
    Failure::Api(ApiError::internal())
}

// ── The counting copy ──

/// A copy of `value` with every normalized read (`{"root", "steps"}`) written back as SIL source
/// text. A literal is kept as it is.
fn source_read(value: &Json) -> Result<Json, &'static str> {
    match value {
        Json::Array(items) => Ok(Json::Array(
            items.iter().map(source_read).collect::<Result<_, _>>()?,
        )),
        Json::Object(pairs) => {
            let keys: BTreeSet<&str> = pairs.iter().map(|(key, _)| key.as_str()).collect();
            if keys == BTreeSet::from(["root", "steps"]) {
                if let (Some(Json::String(root)), Some(Json::Array(steps))) =
                    (value.get("root"), value.get("steps"))
                {
                    let mut path = root.clone();
                    for step in steps {
                        let Json::Array(parts) = step else {
                            return Err("a normalized read's step is not a pair");
                        };
                        let [Json::String(kind), Json::String(name)] = parts.as_slice() else {
                            return Err("a normalized read's step is not a pair of names");
                        };
                        if kind == "stored" {
                            path.push('.');
                            path.push_str(name);
                        } else if name.contains('\'') {
                            path.push_str(&format!("[\"{name}\"]"));
                        } else {
                            path.push_str(&format!("['{name}']"));
                        }
                    }
                    return Ok(Json::String(path));
                }
            }
            if keys == BTreeSet::from(["literal"]) {
                return Ok(value.clone());
            }
            Ok(Json::Object(
                pairs
                    .iter()
                    .map(|(key, item)| Ok((key.clone(), source_read(item)?)))
                    .collect::<Result<_, &'static str>>()?,
            ))
        }
        other => Ok(other.clone()),
    }
}

fn member<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    value.get(key)
}

/// Set `key` of an object, in its place if it is there, else last.
fn set_member(value: &mut Json, key: &str, item: Json) -> Result<(), &'static str> {
    let Json::Object(pairs) = value else {
        return Err("not an object");
    };
    match pairs.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = item,
        None => pairs.push((key.to_owned(), item)),
    }
    Ok(())
}

/// The rule index a prefix (`/on/2`) names.
fn rule_index(prefix: &str) -> Result<usize, &'static str> {
    prefix
        .rsplit_once('/')
        .and_then(|(_, index)| index.parse().ok())
        .ok_or("an output's rule is not a number")
}

/// The `emit` an output's prefix names: the definition's own (`""`) or a rule's (`/on/K`).
fn emit_at<'a>(definition: &'a Json, prefix: &str) -> Result<Option<&'a Json>, &'static str> {
    if prefix.is_empty() {
        return Ok(member(definition, "emit"));
    }
    let index = rule_index(prefix)?;
    match member(definition, "on") {
        Some(Json::Array(rules)) => match rules.get(index) {
            Some(rule @ Json::Object(_)) => Ok(member(rule, "emit")),
            _ => Err("an output names a rule the definition doesn't have"),
        },
        _ => Err("an output names a rule the definition doesn't have"),
    }
}

fn set_emit(definition: &mut Json, prefix: &str, emit: Json) -> Result<(), &'static str> {
    if prefix.is_empty() {
        return set_member(definition, "emit", emit);
    }
    let index = rule_index(prefix)?;
    let Json::Object(pairs) = definition else {
        return Err("the definition is not an object");
    };
    match pairs.iter_mut().find(|(key, _)| key == "on") {
        Some((_, Json::Array(rules))) => match rules.get_mut(index) {
            Some(rule) => set_member(rule, "emit", emit),
            None => Err("an output names a rule the definition doesn't have"),
        },
        _ => Err("an output names a rule the definition doesn't have"),
    }
}

/// An output's own `when`, kept by its counter.
fn output_when(emit: &Json, rest: &str) -> Result<Option<Json>, &'static str> {
    let (kind, index) = rest.split_once('/').unwrap_or((rest, ""));
    let mut node = member(emit, kind);
    if !index.is_empty() {
        if let Some(Json::Array(items)) = node {
            let index: usize = index
                .parse()
                .map_err(|_| "an output's index is not a number")?;
            node = Some(
                items
                    .get(index)
                    .ok_or("an output names an item the definition doesn't have")?,
            );
        }
    }
    Ok(match node {
        Some(node @ Json::Object(_)) => member(node, "when")
            .filter(|when| !matches!(when, Json::Null))
            .cloned(),
        _ => None,
    })
}

fn text(value: &str) -> Json {
    Json::String(value.to_owned())
}

/// The SIL source of one version's counting copy: every output at `action_paths` becomes an
/// `observation_preview` counter that keeps the output's own `when`.
pub fn counter_definition(
    definition: &Json,
    action_paths: &[String],
    preview_id: &str,
    observation_id: &str,
) -> Result<Json, &'static str> {
    let mut copy = source_read(definition)?;
    let mut counters: Vec<(String, Vec<Json>)> = Vec::new();
    for path in action_paths {
        let (prefix, rest) = path.split_once("/emit/").unwrap_or((path.as_str(), ""));
        let mut counter = vec![
            ("type".to_owned(), text("counter")),
            ("name".to_owned(), text(PREVIEW_METRIC)),
            ("value".to_owned(), Json::Int(1)),
            ("unit".to_owned(), text(PREVIEW_UNIT)),
            (
                "attributes".to_owned(),
                Json::Object(vec![
                    (PREVIEW_ID_ATTRIBUTE.to_owned(), text(preview_id)),
                    (OBSERVATION_ATTRIBUTE.to_owned(), text(observation_id)),
                    (OUTPUT_ATTRIBUTE.to_owned(), text(path)),
                ]),
            ),
        ];
        let when = match emit_at(&copy, prefix)? {
            Some(emit @ Json::Object(_)) => output_when(emit, rest)?,
            _ => None,
        };
        if let Some(when) = when {
            counter.push(("when".to_owned(), when));
        }
        match counters.iter_mut().find(|(known, _)| known == prefix) {
            Some((_, metrics)) => metrics.push(Json::Object(counter)),
            None => counters.push((prefix.to_owned(), vec![Json::Object(counter)])),
        }
    }
    for (prefix, metrics) in counters {
        set_emit(
            &mut copy,
            &prefix,
            Json::Object(vec![("metrics".to_owned(), Json::Array(metrics))]),
        )?;
    }
    // Normalizing writes a paired definition's absent emit as `{}`.
    if member(&copy, "emit") == Some(&Json::Object(Vec::new())) {
        if let Json::Object(pairs) = &mut copy {
            pairs.retain(|(key, _)| key != "emit");
        }
    }
    Ok(copy)
}

/// The SIL source of one version's call counter: the version's target, point and captures, so it
/// binds as the counting copy does, without its conditions or rules, emitting one counter in the
/// counting copy's own format whose Observation attribute is `label`. A paired definition counts
/// each operation it starts.
pub fn calls_definition(
    definition: &Json,
    preview_id: &str,
    label: &str,
) -> Result<Json, &'static str> {
    let mut copy = source_read(definition)?;
    let Json::Object(pairs) = &mut copy else {
        return Err("the definition is not an object");
    };
    pairs.retain(|(key, _)| key != "when" && key != "on");
    if let Some((_, Json::Object(start))) = pairs.iter_mut().find(|(key, _)| key == "start") {
        start.retain(|(key, _)| key != "when");
    }
    let counter = Json::Object(vec![
        ("type".to_owned(), text("counter")),
        ("name".to_owned(), text(PREVIEW_METRIC)),
        ("value".to_owned(), Json::Int(1)),
        ("unit".to_owned(), text(PREVIEW_UNIT)),
        (
            "attributes".to_owned(),
            Json::Object(vec![
                (PREVIEW_ID_ATTRIBUTE.to_owned(), text(preview_id)),
                (OBSERVATION_ATTRIBUTE.to_owned(), text(label)),
                (OUTPUT_ATTRIBUTE.to_owned(), text(CALLS_OUTPUT)),
            ]),
        ),
    ]);
    set_member(
        &mut copy,
        "emit",
        Json::Object(vec![("metrics".to_owned(), Json::Array(vec![counter]))]),
    )?;
    Ok(copy)
}

/// The `args` and `locals` names `value`'s normalized reads start with, as an SDK binds them.
fn bindings<'a>(value: &'a Json, names: &mut BTreeSet<(&'a str, &'a str)>) {
    match value {
        Json::Array(items) => items.iter().for_each(|item| bindings(item, names)),
        Json::Object(pairs) => {
            if let (Some(Json::String(root)), Some(Json::Array(steps))) =
                (member(value, "root"), member(value, "steps"))
            {
                if root == "args" || root == "locals" {
                    if let Some(Json::Array(first)) = steps.first() {
                        if let [_, Json::String(name)] = first.as_slice() {
                            names.insert((root.as_str(), name.as_str()));
                        }
                    }
                }
            } else {
                pairs.iter().for_each(|(_, item)| bindings(item, names));
            }
        }
        _ => {}
    }
}

/// Whether a version's call counter needs the same arguments and locals as its counting copy. An
/// SDK installs a version only on a function that has every argument and local the version reads,
/// conditions included, and otherwise falls back to the next version. A call counter drops the
/// conditions, so it selects the same function only if its captures read every name its conditions
/// read.
pub fn calls_bind_alike(definition: &Json, action_paths: &[String]) -> bool {
    let start = member(definition, "start").filter(|start| matches!(start, Json::Object(_)));
    let mut conditions: Vec<Json> = Vec::new();
    conditions.extend(member(definition, "when").cloned());
    conditions.extend(start.and_then(|start| member(start, "when")).cloned());
    for path in action_paths {
        let (prefix, rest) = path.split_once("/emit/").unwrap_or((path.as_str(), ""));
        if let Ok(Some(emit @ Json::Object(_))) = emit_at(definition, prefix) {
            if let Ok(Some(when)) = output_when(emit, rest) {
                conditions.push(when);
            }
        }
    }
    let mut read = BTreeSet::new();
    conditions.iter().for_each(|when| bindings(when, &mut read));
    let mut captured = BTreeSet::new();
    for phase in [Some(definition), start].into_iter().flatten() {
        if let Some(capture) = member(phase, "capture") {
            bindings(capture, &mut captured);
        }
    }
    read.is_subset(&captured)
}

/// One Observation item of a counting copy's document.
fn copy_item(id: &str, description: String, versions: Vec<Json>) -> Json {
    Json::Object(vec![
        ("id".to_owned(), text(id)),
        ("description".to_owned(), text(&description)),
        ("versions".to_owned(), Json::Array(versions)),
    ])
}

/// Whether the compiler accepts these call counter versions, each in its runtime's document.
fn calls_compile(calls_id: &str, description: &str, versions: &[(String, Vec<Json>)]) -> bool {
    versions.iter().all(|(runtime, listed)| {
        let document = Json::Object(vec![
            ("version".to_owned(), text("0.1.0")),
            ("runtime".to_owned(), text(runtime)),
            (
                "observations".to_owned(),
                Json::Array(vec![copy_item(
                    calls_id,
                    description.to_owned(),
                    listed.clone(),
                )]),
            ),
        ]);
        super::compiler::validate(python_dumps(&document).as_bytes()).is_ok()
    })
}

/// JSON text as Python's `json.dumps` writes it by default: `", "` and `": "` between items,
/// everything outside printable ASCII escaped. The copy's size is counted in it, as the hosted
/// service counts it.
pub fn python_dumps(value: &Json) -> String {
    let mut out = String::new();
    write_python(value, &mut out);
    out
}

fn write_python(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Json::Int(number) => out.push_str(&number.to_string()),
        Json::Float(number) => out.push_str(&python_float(*number)),
        Json::String(text) => write_ascii(text, out),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_python(item, out);
            }
            out.push(']');
        }
        Json::Object(pairs) => {
            out.push('{');
            for (index, (key, item)) in pairs.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_ascii(key, out);
                out.push_str(": ");
                write_python(item, out);
            }
            out.push('}');
        }
    }
}

fn write_ascii(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(character),
            other => {
                let mut units = [0u16; 2];
                for unit in other.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// A preview's Observations, one SIL document per runtime, since a document names one runtime.
/// `runtimes` lists each Observation's versions in order by the runtime whose document holds them,
/// so a copy of Python and Node fallbacks keeps the source's order.
#[derive(Debug, Clone, PartialEq)]
pub struct CountingCopy {
    pub documents: Vec<(String, String)>,
    pub runtimes: Vec<(String, Vec<String>)>,
}

/// Why a copy can't be made: a refusal for the caller, or a stored definition it can't read.
#[derive(Debug)]
enum CopyError {
    Refused(ObservationError),
    Unreadable(String),
}

impl From<CopyError> for Failure {
    fn from(error: CopyError) -> Self {
        match error {
            CopyError::Refused(error) => error.into(),
            CopyError::Unreadable(what) => unreadable(&what),
        }
    }
}

/// A preview's counting copy, assembled a batch of source artifacts at a time. Each version keeps
/// its own runtime: a draft may list stored Python and Node definitions.
#[derive(Debug, Default)]
struct CopyBuilder {
    preview_id: String,
    draft_id: String,
    attempt: u64,
    documents: Vec<(String, Vec<Json>)>,
    runtimes: Vec<(String, Vec<String>)>,
    summary: Vec<ObservationPreviewObservation>,
    slots: usize,
    size: usize,
}

impl CopyBuilder {
    /// Copy `changes`; `artifacts` holds the text of every definition they name.
    fn add(
        &mut self,
        changes: &[DraftChange],
        artifacts: &HashMap<String, String>,
    ) -> Result<(), CopyError> {
        for change in changes {
            let Some(after) = &change.after else {
                return Err(CopyError::Unreadable(
                    "a change without a state after it".into(),
                ));
            };
            let source = change.observation_id.as_str();
            let derived = preview_observation_id(&self.draft_id, self.attempt, source);
            if derived.chars().count() > MAX_OBSERVATION_ID {
                return Err(CopyError::Refused(ObservationError::new(
                    422,
                    "invalid_preview",
                    format!(
                        "The Observation ID {} is too long to preview.",
                        python_repr(source)
                    ),
                )));
            }
            let calls_id = preview_calls_id(&self.draft_id, self.attempt, source);
            let calls_label = preview_calls_label(source);
            let mut versions: Vec<(String, Vec<Json>)> = Vec::new();
            let mut order: Vec<String> = Vec::new();
            let mut calls: Vec<(String, Vec<Json>)> = Vec::new();
            let mut calls_order: Vec<String> = Vec::new();
            let mut calls_seen: HashSet<String> = HashSet::new();
            let mut outputs: Vec<String> = Vec::new();
            let mut counted: Vec<usize> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            let mut ruled = false;
            let mut alike = true;
            for version in &after.versions {
                let id = &version.definition_id;
                let raw = artifacts
                    .get(id)
                    .ok_or_else(|| CopyError::Unreadable(format!("definition {id} is missing")))?;
                let bad = |what: &str| CopyError::Unreadable(format!("definition {id}: {what}"));
                let artifact = Json::parse(raw).ok_or_else(|| bad("not JSON"))?;
                let paths = match member(&artifact, "outputs") {
                    None => Vec::new(),
                    Some(Json::Array(items)) => items
                        .iter()
                        .map(|item| match member(item, "action_path") {
                            Some(Json::String(path)) => Ok(path.clone()),
                            _ => Err(bad("an output has no action path")),
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    Some(_) => return Err(bad("its outputs are not a list")),
                };
                counted.push(paths.len());
                let runtime = match member(&artifact, "requirements") {
                    None => "python".to_owned(),
                    Some(requirements @ Json::Object(_)) => match member(requirements, "runtime") {
                        None => "python".to_owned(),
                        Some(Json::String(runtime)) => runtime.clone(),
                        Some(_) => return Err(bad("its runtime is not a name")),
                    },
                    Some(_) => return Err(bad("its requirements are not an object")),
                };
                if runtime == "ruby" {
                    return Err(CopyError::Refused(ObservationError::new(
                        422,
                        "ruby_counting_unsupported",
                        "Ruby Observations do not support counting previews.",
                    )));
                }
                let definition =
                    member(&artifact, "definition").ok_or_else(|| bad("no definition"))?;
                ruled |= matches!(member(definition, "on"), Some(Json::Array(rules)) if !rules.is_empty());
                alike &= calls_bind_alike(definition, &paths);
                let call =
                    calls_definition(definition, &self.preview_id, &calls_label).map_err(bad)?;
                let key = python_dumps(&Json::Array(vec![text(&runtime), call.clone()]).sorted());
                if calls_seen.insert(key) {
                    let item = Json::Object(vec![("definition".to_owned(), call)]);
                    match calls.iter_mut().find(|(known, _)| *known == runtime) {
                        Some((_, listed)) => listed.push(item),
                        None => calls.push((runtime.clone(), vec![item])),
                    }
                    calls_order.push(runtime.clone());
                }
                let definition = counter_definition(definition, &paths, &self.preview_id, source)
                    .map_err(bad)?;
                // Versions that differ only in what they emit count the same matches: keep the first.
                let key =
                    python_dumps(&Json::Array(vec![text(&runtime), definition.clone()]).sorted());
                if seen.insert(key) {
                    let item = Json::Object(vec![("definition".to_owned(), definition)]);
                    match versions.iter_mut().find(|(known, _)| *known == runtime) {
                        Some((_, listed)) => listed.push(item),
                        None => versions.push((runtime.clone(), vec![item])),
                    }
                    order.push(runtime);
                }
                for path in paths {
                    if !outputs.contains(&path) {
                        outputs.push(path);
                    }
                }
            }
            // An SDK installs one version per Observation, and each counter takes one metric slot.
            self.slots += counted.iter().copied().max().unwrap_or(0);
            for (runtime, listed) in versions {
                let item = Json::Object(vec![
                    ("id".to_owned(), text(&derived)),
                    (
                        "description".to_owned(),
                        text(&format!("Preview of {source}")),
                    ),
                    ("versions".to_owned(), Json::Array(listed)),
                ]);
                self.size += python_dumps(&item).len();
                match self
                    .documents
                    .iter_mut()
                    .find(|(known, _)| *known == runtime)
                {
                    Some((_, items)) => items.push(item),
                    None => self.documents.push((runtime, vec![item])),
                }
            }
            self.runtimes.push((derived.clone(), order));
            // The call counter, an Observation of its own beside the counting copy, so a Go preview
            // can carry it too. Left out, the copy counts as before: its processes' calls stay
            // zero, so positive matches still show counted and zero matches unknown. A version's `on` rules can read arguments that decide which version
            // an SDK selects; without them the call counter could select another version's hook
            // than the copy, so an Observation with rules gets none, and neither does one whose
            // conditions read an argument or local its captures don't.
            let description = format!("Calls of {source}");
            if !ruled
                && alike
                && counted.iter().any(|outputs| *outputs > 0)
                && calls_id.chars().count() <= MAX_OBSERVATION_ID
                && calls_compile(&calls_id, &description, &calls)
            {
                self.slots += 1;
                for (runtime, listed) in calls {
                    let item = copy_item(&calls_id, description.clone(), listed);
                    self.size += python_dumps(&item).len();
                    match self
                        .documents
                        .iter_mut()
                        .find(|(known, _)| *known == runtime)
                    {
                        Some((_, items)) => items.push(item),
                        None => self.documents.push((runtime, vec![item])),
                    }
                }
                self.runtimes.push((calls_id, calls_order));
            }
            // Checked per Observation: many changes can share one stored definition, and so one
            // batch.
            if self.slots > MAX_INSTRUMENTS - SLOT_HEADROOM {
                return Err(CopyError::Refused(capacity_error(0, self.slots)));
            }
            if self.size > MAX_DOCUMENT_BYTES {
                return Err(CopyError::Refused(ObservationError::new(
                    413,
                    "document_too_large",
                    format!(
                        "This preview's counting copy would pass {MAX_DOCUMENT_BYTES} bytes. Preview fewer Observations."
                    ),
                )));
            }
            self.summary.push(ObservationPreviewObservation {
                preview_observation_id: derived,
                source_observation_id: source.to_owned(),
                outputs,
            });
        }
        Ok(())
    }

    fn finish(self) -> (CountingCopy, Vec<ObservationPreviewObservation>, usize) {
        let documents = self
            .documents
            .into_iter()
            .map(|(runtime, items)| {
                let document = Json::Object(vec![
                    ("version".to_owned(), text("0.1.0")),
                    ("runtime".to_owned(), text(&runtime)),
                    ("observations".to_owned(), Json::Array(items)),
                ]);
                (runtime, python_dumps(&document))
            })
            .collect();
        (
            CountingCopy {
                documents,
                runtimes: self.runtimes,
            },
            self.summary,
            self.slots,
        )
    }
}

/// Consecutive changes naming at most [`PREPARE_BATCH`] definitions together; a wider change is
/// its own batch.
fn batches(changes: Vec<DraftChange>) -> Vec<Vec<DraftChange>> {
    let mut batches: Vec<Vec<DraftChange>> = Vec::new();
    let mut named: BTreeSet<String> = BTreeSet::new();
    for change in changes {
        let ids: BTreeSet<String> = change
            .after
            .as_ref()
            .map(|after| {
                after
                    .versions
                    .iter()
                    .map(|v| v.definition_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        match batches.last_mut() {
            Some(last) if named.union(&ids).count() <= PREPARE_BATCH => {
                last.push(change);
                named.extend(ids);
            }
            _ => {
                batches.push(vec![change]);
                named = ids;
            }
        }
    }
    batches
}

// ── Capacity ──

/// Each prepared definition's metric encodings.
type Encodings = BTreeMap<String, BTreeSet<String>>;

/// The definitions of every enabled Observation the scope offers now.
async fn enabled_definitions(
    tx: &mut dyn ObservationTx,
    scope_id: &str,
) -> Result<BTreeSet<String>, ConfigurationReadError> {
    let state: Configuration = read_configuration(tx, scope_id, None).await?;
    Ok(state
        .effective()
        .values()
        .filter(|item| item.enabled)
        .flat_map(|item| item.versions.iter().map(|v| v.definition_id.clone()))
        .collect())
}

/// The metric encodings `ids` take together.
fn used_slots(ids: &BTreeSet<String>, encodings: &Encodings) -> usize {
    ids.iter()
        .filter_map(|id| encodings.get(id))
        .flatten()
        .collect::<BTreeSet<_>>()
        .len()
}

/// Refuse a preview that would leave SDKs too few metric slots for the scope's own metrics.
fn refuse_capacity(
    ids: &BTreeSet<String>,
    encodings: &Encodings,
    slots: usize,
) -> Result<(), ObservationError> {
    let used = used_slots(ids, encodings);
    if used + slots > MAX_INSTRUMENTS - SLOT_HEADROOM {
        return Err(capacity_error(used, slots));
    }
    Ok(())
}

fn active(overlay: &OverlayRow, now: DateTime<Utc>) -> bool {
    overlay.ended_at.is_none() && overlay.expires_at > now
}

fn refuse_active(overlays: &[OverlayRow], now: DateTime<Utc>) -> Result<(), ObservationError> {
    if overlays.iter().any(|row| active(row, now)) {
        return Err(ObservationError::new(
            409,
            "preview_active",
            "This draft already has an active preview. Read it, or stop it.",
        ));
    }
    Ok(())
}

/// What a start checks under the scope's lock, in its publication's final transaction: no other
/// attempt of the draft started meanwhile, every definition the scope offers is prepared, and the
/// scope's metrics with the preview's counters still fit the SDK's slots.
struct StillFits<'a> {
    scope_id: &'a str,
    prefix: &'a str,
    encodings: &'a Encodings,
    slots: usize,
}

#[async_trait::async_trait]
impl PreviewRule for StillFits<'_> {
    async fn check(&self, tx: &mut dyn ObservationTx) -> Result<bool, Failure> {
        let moment = tx.now().await.map_err(store_failure)?;
        let attempts = tx
            .preview_attempts(self.scope_id, self.prefix)
            .await
            .map_err(store_failure)?;
        refuse_active(&attempts, moment)?;
        let ids = enabled_definitions(tx, self.scope_id)
            .await
            .map_err(|error| match error {
                ConfigurationReadError::Store(error) => store_failure(error),
                other => other.into(),
            })?;
        // No build is awaited under the lock: definitions published since preparation are
        // prepared outside it, and the publication tried again.
        if ids.iter().any(|id| !self.encodings.contains_key(id)) {
            return Ok(false);
        }
        refuse_capacity(&ids, self.encodings, self.slots)?;
        Ok(true)
    }
}

/// What a stop by a publisher restricted to its reviews checks under the scope's lock: the overlay
/// it ends is still the preview it was asked to stop.
struct GenuinePreview<'a> {
    scope_id: &'a str,
    preview_id: &'a str,
}

#[async_trait::async_trait]
impl PreviewRule for GenuinePreview<'_> {
    async fn check(&self, tx: &mut dyn ObservationTx) -> Result<bool, Failure> {
        let overlay = tx
            .overlay(self.scope_id, self.preview_id)
            .await
            .map_err(store_failure)?;
        if overlay.is_none_or(|overlay| overlay.preview_id.as_deref() != Some(self.preview_id)) {
            return Err(not_found().into());
        }
        Ok(true)
    }
}

/// A preview's place in the list: its state now and when its counts can be final.
#[allow(clippy::too_many_arguments)]
fn summary(
    overlay: &OverlayRow,
    scope_id: &str,
    service_name: &str,
    environment: &str,
    started_by: Option<ObservationActor>,
    published_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<ObservationPreviewSummary, ObservationError> {
    let preview_id = overlay.preview_id.as_deref().unwrap_or_default();
    let (draft_id, _) = parse_preview_id(preview_id).ok_or_else(not_found)?;
    let end = overlay
        .ended_at
        .unwrap_or(overlay.expires_at)
        .min(overlay.expires_at);
    let ended = overlay.ended_at.is_some_and(|at| at < overlay.expires_at);
    Ok(ObservationPreviewSummary {
        preview_id: preview_id.to_owned(),
        draft_id,
        scope_id: scope_id.to_owned(),
        service_name: service_name.to_owned(),
        environment: environment.to_owned(),
        state: if ended {
            "ended"
        } else if active(overlay, now) {
            "active"
        } else {
            "expired"
        },
        started_by,
        published_at,
        expires_at: overlay.expires_at,
        ended_at: overlay.ended_at,
        finalizes_at: end + LATE_DATA_GRACE,
    })
}

impl Observations {
    /// Pause before each attempt to publish a preview, for tests ([`PreviewAttemptHook`]).
    #[doc(hidden)]
    pub fn with_preview_attempt_hook(mut self, hook: PreviewAttemptHook) -> Self {
        self.preview_attempt_hook = Some(hook);
        self
    }

    /// Publish a counting copy of the draft as a new overlay, with the caller's publishing
    /// authority. `now` is the server's time.
    pub async fn start_preview(
        &self,
        publisher: &Publisher,
        draft_id: &str,
        duration_seconds: i64,
        now: DateTime<Utc>,
    ) -> Result<ObservationPreview, Failure> {
        let (source, scope) = {
            let mut tx = self.store.begin().await?;
            let found = load_draft(tx.as_mut(), draft_id).await?;
            tx.commit().await?;
            found
        };
        if publisher.api_key
            && !ObservationActor::same_actor(source.creator().as_ref(), &publisher.actor)
        {
            return Err(ObservationError::new(
                403,
                "api_key_observation_draft_not_permitted",
                "An API key can only preview drafts it created.",
            )
            .into());
        }
        if source
            .target_overlay_id
            .as_deref()
            .unwrap_or_default()
            .starts_with(PREVIEW_OVERLAY_PREFIX)
        {
            return Err(ObservationError::new(
                422,
                "invalid_preview",
                "A preview's own draft can't be previewed.",
            )
            .into());
        }
        let source_archive_version = draft_archive_version(&source.validation);
        require_archive_version(source_archive_version, scope.archive_version)?;
        let prefix = format!("{PREVIEW_OVERLAY_PREFIX}{}-", source.id);
        let attempts = {
            let mut tx = self.store.begin().await?;
            let attempts = tx.preview_attempts(&scope.id, &prefix).await?;
            tx.commit().await?;
            attempts
        };
        refuse_active(&attempts, now)?;
        let changes = self.preview_changes(&source.id).await?;
        if changes.is_empty() {
            return Err(ObservationError::new(
                422,
                "nothing_to_preview",
                "The draft adds or changes no enabled Observation with versions.",
            )
            .into());
        }
        // Refuse before writing a draft that could never publish; publication checks again under
        // the lock.
        let off = {
            let mut tx = self.store.begin().await?;
            let off = tx.withheld(false).await?;
            tx.commit().await?;
            off
        };
        if off {
            return Err(turned_off().into());
        }
        let attempt = attempts.len() + 1;
        let preview_id = preview_id_for(&source.id, attempt);
        let (copy, observations, slots) = self
            .build_copy(&preview_id, &source.id, attempt as u64, changes)
            .await?;
        // Each definition's metric encodings, read in batches outside every lock. Refuse early,
        // before writing a draft that could never publish, then again under the publication's
        // scope lock, which every publication to the scope takes.
        let mut encodings = Encodings::new();
        let ids = self
            .prepare_encodings(&scope.id, &mut encodings, slots)
            .await?;
        refuse_capacity(&ids, &encodings, slots)?;
        let compiled = self.compile_copy(&copy).await?;
        let request = CreateDraftRequest {
            service_name: scope.service.clone(),
            environment: scope.environment.clone(),
            target: Target::Overlay(preview_id.clone()),
            completion: Some(ObservationExpiry {
                expires_at: None,
                expires_after_seconds: Some(duration_seconds),
            }),
            dependencies: Vec::new(),
            expected_target_revision: 0,
            document: None,
            operations: copy
                .runtimes
                .iter()
                .map(|(id, _)| RequestOperation::AddObservation {
                    observation_id: id.clone(),
                })
                .collect(),
        };
        let draft = self
            .create_compiled_draft(
                &publisher.actor,
                &request,
                compiled,
                true,
                Some(source_archive_version),
                publisher.restriction.as_ref().and_then(Restriction::review),
            )
            .await?;
        let mut publication = None;
        for publication_try in 1..=PREPARE_ATTEMPTS {
            if let Some(hook) = &self.preview_attempt_hook {
                hook(publication_try).await;
            }
            let rule = StillFits {
                scope_id: &scope.id,
                prefix: &prefix,
                encodings: &encodings,
                slots,
            };
            match self
                .publish_checked(publisher, &draft.id, Some(&rule))
                .await
            {
                Ok(Some(found)) => {
                    publication = Some(found);
                    break;
                }
                Ok(None) => {
                    self.prepare_encodings(&scope.id, &mut encodings, slots)
                        .await?;
                }
                // A new overlay publishes only at target revision 0, under the scope's lock: a
                // racing start of the same attempt has taken this overlay ID.
                Err(Failure::Observation(error)) if error.code == "target_revision_stale" => {
                    return Err(ObservationError::new(
                        409,
                        "preview_active",
                        "This draft's preview just started elsewhere. Read it, or stop it.",
                    )
                    .into());
                }
                Err(other) => return Err(other),
            }
        }
        let Some(publication) = publication else {
            return Err(ObservationError::new(
                409,
                "preview_scope_busy",
                "Publications kept changing this scope while the preview started. Start it again.",
            )
            .into());
        };
        {
            let mut tx = self.store.begin().await?;
            let row = tx.draft(&publication.draft_id).await?;
            tx.commit().await?;
            if let Some(row) = row {
                record_change(
                    "preview_started",
                    &row,
                    &scope,
                    publication
                        .published_by
                        .as_ref()
                        .unwrap_or(&publisher.actor),
                    Some(publication.publication_revision),
                );
            }
        }
        Ok(ObservationPreview {
            preview_id,
            draft_id: source.id,
            scope_id: scope.id,
            service_name: scope.service,
            environment: scope.environment,
            expires_at: publication
                .expires_at
                .unwrap_or(now + Duration::seconds(duration_seconds)),
            publication,
            observations,
        })
    }

    /// The draft's changes a preview counts: each that leaves an enabled Observation with
    /// versions, and different from before. Read a page of the diff at a time.
    async fn preview_changes(&self, draft_id: &str) -> Result<Vec<DraftChange>, Failure> {
        let mut found = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self.diff(draft_id, cursor.as_deref(), DIFF_PAGE).await?;
            found.extend(page.changes.into_iter().filter(|change| {
                change.after.as_ref().is_some_and(|after| {
                    after.enabled
                        && !after.versions.is_empty()
                        && change.before.as_ref() != Some(after)
                })
            }));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(found),
            }
        }
    }

    /// The counting copy, reading and transforming at most [`PREPARE_BATCH`] stored definitions
    /// at a time in the compile slots, and refusing as soon as its counters or document outgrow
    /// what could publish.
    async fn build_copy(
        &self,
        preview_id: &str,
        draft_id: &str,
        attempt: u64,
        changes: Vec<DraftChange>,
    ) -> Result<(CountingCopy, Vec<ObservationPreviewObservation>, usize), Failure> {
        let mut builder = CopyBuilder {
            preview_id: preview_id.to_owned(),
            draft_id: draft_id.to_owned(),
            attempt,
            ..CopyBuilder::default()
        };
        for batch in batches(changes) {
            let ids: Vec<String> = batch
                .iter()
                .filter_map(|change| change.after.as_ref())
                .flat_map(|after| after.versions.iter().map(|v| v.definition_id.clone()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let artifacts: HashMap<String, String> = {
                let mut tx = self.store.begin().await?;
                let rows = tx.definitions(&ids).await?;
                tx.commit().await?;
                rows.into_iter()
                    .map(|row| (row.id, row.artifact_json))
                    .collect()
            };
            let (returned, outcome) = self
                .bounded(move || {
                    let outcome = builder.add(&batch, &artifacts);
                    (builder, outcome)
                })
                .await?;
            outcome?;
            builder = returned;
        }
        Ok(builder.finish())
    }

    /// The scope's enabled definitions, adding each one not yet in `encodings` a batch per
    /// transaction, and refusing as soon as the encodings read so far leave no room for `slots`
    /// counters.
    async fn prepare_encodings(
        &self,
        scope_id: &str,
        encodings: &mut Encodings,
        slots: usize,
    ) -> Result<BTreeSet<String>, Failure> {
        let ids = {
            let mut tx = self.store.begin().await?;
            let ids = enabled_definitions(tx.as_mut(), scope_id).await?;
            tx.commit().await?;
            ids
        };
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !encodings.contains_key(*id))
            .cloned()
            .collect();
        let mut used: BTreeSet<String> = ids
            .iter()
            .filter_map(|id| encodings.get(id))
            .flatten()
            .cloned()
            .collect();
        for batch in missing.chunks(PREPARE_BATCH) {
            if used.len() + slots > MAX_INSTRUMENTS - SLOT_HEADROOM {
                return Err(capacity_error(used.len(), slots).into());
            }
            let rows: Vec<(String, String)> = {
                let mut tx = self.store.begin().await?;
                let rows = tx.definitions(batch).await?;
                tx.commit().await?;
                rows.into_iter()
                    .map(|row| (row.id, row.artifact_json))
                    .collect()
            };
            // Parsed and hashed after the transaction closes, in a compile slot; only the compact
            // IDs are kept.
            let prepared = self
                .bounded(move || {
                    rows.into_iter()
                        .map(|(id, text)| (id, metric_encodings(&text)))
                        .collect::<Vec<_>>()
                })
                .await?;
            for (id, found) in prepared {
                used.extend(found.iter().cloned());
                encodings.insert(id, found);
            }
        }
        Ok(ids)
    }

    /// One compiled document whose Observations take their versions from each runtime's
    /// document, in order.
    async fn compile_copy(&self, copy: &CountingCopy) -> Result<CompiledDocument, Failure> {
        let mut compiled: Vec<(String, CompiledDocument)> = Vec::new();
        for (runtime, document) in &copy.documents {
            compiled.push((runtime.clone(), self.compile(Some(document)).await?));
        }
        let found: HashMap<&str, HashMap<&str, &CompiledObservation>> = compiled
            .iter()
            .map(|(runtime, document)| {
                (
                    runtime.as_str(),
                    document
                        .observations
                        .iter()
                        .map(|o| (o.id.as_str(), o))
                        .collect(),
                )
            })
            .collect();
        let missing = || unreadable("a compiled copy lacks one of its Observations");
        let mut observations = Vec::new();
        for (id, runtimes) in &copy.runtimes {
            let mut taken: HashMap<&str, std::slice::Iter<'_, CompiledVersion>> = HashMap::new();
            for runtime in runtimes {
                let observation = found
                    .get(runtime.as_str())
                    .and_then(|by_id| by_id.get(id.as_str()))
                    .ok_or_else(missing)?;
                taken
                    .entry(runtime.as_str())
                    .or_insert_with(|| observation.versions.iter());
            }
            let first = runtimes
                .first()
                .and_then(|runtime| found.get(runtime.as_str()))
                .and_then(|by_id| by_id.get(id.as_str()))
                .ok_or_else(missing)?;
            let mut versions = Vec::new();
            for runtime in runtimes {
                let version = taken
                    .get_mut(runtime.as_str())
                    .and_then(Iterator::next)
                    .ok_or_else(missing)?;
                versions.push(version.clone());
            }
            observations.push(CompiledObservation {
                id: id.clone(),
                description: first.description.clone(),
                enabled: first.enabled,
                versions,
            });
        }
        let identity = compiled
            .first()
            .map(|(_, document)| document.identity.clone())
            .ok_or_else(missing)?;
        Ok(CompiledDocument {
            identity,
            observations,
        })
    }

    /// A preview's scope and overlay; `preview_not_found` when the ID names none.
    pub(crate) async fn find_preview(
        &self,
        preview_id: &str,
    ) -> Result<(ScopeRow, OverlayRow), Failure> {
        let (draft_id, _) = parse_preview_id(preview_id).ok_or_else(not_found)?;
        let mut tx = self.store.begin().await?;
        let scope = match load_draft(tx.as_mut(), &draft_id).await {
            Ok((_, scope)) => scope,
            Err(Failure::Observation(_)) => return Err(not_found().into()),
            Err(other) => return Err(other),
        };
        let overlay = tx.overlay(&scope.id, preview_id).await?;
        tx.commit().await?;
        match overlay {
            Some(overlay) if overlay.preview_id.as_deref() == Some(preview_id) => {
                Ok((scope, overlay))
            }
            _ => Err(not_found().into()),
        }
    }

    async fn current_overlay(
        &self,
        scope_id: &str,
        overlay_id: &str,
    ) -> Result<Option<OverlayRow>, Failure> {
        let mut tx = self.store.begin().await?;
        let overlay = tx.overlay(scope_id, overlay_id).await?;
        tx.commit().await?;
        Ok(overlay)
    }

    /// End a preview early by publishing `endOverlay` with the caller's publishing authority. One
    /// that already ended or expired is returned with no publication: stopping is idempotent.
    pub async fn stop_preview(
        &self,
        publisher: &Publisher,
        preview_id: &str,
        clock: &dyn Clock,
    ) -> Result<StoppedObservationPreview, Failure> {
        let (scope, overlay) = self.find_preview(preview_id).await?;
        if publisher.api_key {
            let creator = {
                let mut tx = self.store.begin().await?;
                let creator = tx.overlay_creator(&scope.id, preview_id).await?;
                tx.commit().await?;
                creator.and_then(|(stored, legacy)| {
                    ObservationActor::loaded(stored.as_ref(), legacy.as_deref())
                })
            };
            if !ObservationActor::same_actor(creator.as_ref(), &publisher.actor) {
                return Err(ObservationError::new(
                    403,
                    "api_key_observation_overlay_not_permitted",
                    "An API key can only stop previews it started.",
                )
                .into());
            }
        }
        if !active(&overlay, clock.now()) {
            return self.stopped(&scope, &overlay, None, clock).await;
        }
        let request = CreateDraftRequest {
            service_name: scope.service.clone(),
            environment: scope.environment.clone(),
            target: Target::Overlay(overlay.overlay_id.clone()),
            completion: None,
            dependencies: Vec::new(),
            expected_target_revision: overlay.revision,
            document: None,
            operations: vec![RequestOperation::EndOverlay],
        };
        let outcome = match publisher.restriction.as_ref().and_then(Restriction::review) {
            None => match self.create_draft(&publisher.actor, &request).await {
                Ok(draft) => self.publish(publisher, &draft.id).await,
                Err(failure) => Err(failure),
            },
            Some(review) => {
                match self
                    .create_reviewed_draft(&publisher.actor, &request, review)
                    .await
                {
                    Ok(draft) => {
                        let rule = GenuinePreview {
                            scope_id: &scope.id,
                            preview_id,
                        };
                        self.publish_checked(publisher, &draft.id, Some(&rule))
                            .await
                            .and_then(|found| found.ok_or_else(|| busy().into()))
                    }
                    Err(failure) => Err(failure),
                }
            }
        };
        match outcome {
            Ok(publication) => {
                let current = self.current_overlay(&scope.id, preview_id).await?;
                self.stopped(
                    &scope,
                    current.as_ref().unwrap_or(&overlay),
                    Some(publication),
                    clock,
                )
                .await
            }
            // A racing stop or the deadline won: the preview has ended either way.
            Err(Failure::Observation(error)) if STOP_RACES.contains(&error.code.as_str()) => {
                match self.current_overlay(&scope.id, preview_id).await? {
                    Some(current) if !active(&current, clock.now()) => {
                        self.stopped(&scope, &current, None, clock).await
                    }
                    _ => Err(error.into()),
                }
            }
            Err(other) => Err(other),
        }
    }

    async fn stopped(
        &self,
        scope: &ScopeRow,
        overlay: &OverlayRow,
        publication: Option<ObservationPublication>,
        clock: &dyn Clock,
    ) -> Result<StoppedObservationPreview, Failure> {
        let (creator, published_at) = {
            let mut tx = self.store.begin().await?;
            let creator = tx.overlay_creator(&scope.id, &overlay.overlay_id).await?;
            let published_at = tx
                .overlay_published_at(&scope.id, &overlay.overlay_id)
                .await?;
            tx.commit().await?;
            (creator, published_at)
        };
        let started_by = creator.and_then(|(stored, legacy)| {
            ObservationActor::loaded(stored.as_ref(), legacy.as_deref())
        });
        Ok(StoppedObservationPreview {
            summary: summary(
                overlay,
                &scope.id,
                &scope.service,
                &scope.environment,
                started_by,
                published_at,
                clock.now(),
            )?,
            publication,
        })
    }

    /// The installation's live previews, plus with `include_ended` those that ended or expired in
    /// the last 5 minutes, latest deadline first.
    pub async fn list_previews(
        &self,
        scope_id: Option<&str>,
        include_ended: bool,
        limit: i64,
        now: DateTime<Utc>,
    ) -> Result<ObservationPreviewList, Failure> {
        let rows = {
            let mut tx = self.store.begin().await?;
            let rows = tx
                .preview_overlays(
                    now,
                    include_ended.then(|| now - LATE_DATA_GRACE),
                    scope_id,
                    limit + 1,
                )
                .await?;
            tx.commit().await?;
            rows
        };
        let shown = usize::try_from(limit).unwrap_or(0);
        let previews = rows
            .iter()
            .take(shown)
            .map(|row| {
                let started_by = row.published_at.and_then(|_| {
                    ObservationActor::loaded(row.publisher.as_ref(), row.published_by.as_deref())
                });
                summary(
                    &row.overlay,
                    &row.overlay.scope_id,
                    &row.service,
                    &row.environment,
                    started_by,
                    row.published_at,
                    now,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ObservationPreviewList {
            previews,
            truncated: rows.len() > shown,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Json {
        Json::parse(text).expect("JSON")
    }

    #[test]
    fn preview_ids_name_their_draft_and_attempt() {
        assert_eq!(preview_id_for("d-1", 3), "preview-d-1-3");
        assert_eq!(
            parse_preview_id("preview-d-1-3"),
            Some(("d-1".to_owned(), 3))
        );
        for bad in [
            "preview-",
            "preview--3",
            "preview-d-",
            "preview-d-x",
            "d-1-3",
            "preview-d",
        ] {
            assert_eq!(parse_preview_id(bad), None, "{bad}");
        }
        assert_eq!(
            preview_observation_id("d", 2, "job.done"),
            "observation_preview.d.2.job.done"
        );
    }

    #[test]
    fn reads_are_written_back_as_source_and_literals_are_kept() {
        let normalized = parse(
            r#"{"capture": {"a": {"read": {"root": "args", "steps": [["stored", "user"], ["key", "it's"], ["key", "id"]]}}},
                "when": {"literal": {"root": "x", "steps": []}}}"#,
        );
        let source = source_read(&normalized).unwrap();
        assert_eq!(
            source.text(),
            r#"{"capture":{"a":{"read":"args.user[\"it's\"]['id']"}},"when":{"literal":{"root":"x","steps":[]}}}"#
        );
    }

    #[test]
    fn every_output_becomes_a_counter_that_keeps_its_condition() {
        let definition = parse(
            r#"{"target": {"module": "m", "symbol": "f"}, "at": {"event": "return"},
                "capture": {"s": {"read": {"root": "result", "steps": []}, "type": "int"}},
                "emit": {"event": {"name": "e", "requires": [], "attributes": {}},
                         "metrics": [{"type": "counter", "name": "c", "value": 1, "when": {"op": "eq", "args": [{"field": "s"}, 1]}}]}}"#,
        );
        let copy = counter_definition(
            &definition,
            &["/emit/event".to_owned(), "/emit/metrics/0".to_owned()],
            "preview-d-1",
            "job.done",
        )
        .unwrap();
        // Objects compare by their members, whatever their order.
        assert_eq!(
            copy.sorted(),
            parse(
                r#"{"target": {"module": "m", "symbol": "f"}, "at": {"event": "return"},
                    "capture": {"s": {"read": "result", "type": "int"}},
                    "emit": {"metrics": [
                      {"type": "counter", "name": "observation_preview", "value": 1, "unit": "{match}",
                       "attributes": {"observation_preview.id": "preview-d-1",
                                      "observation_preview.observation_id": "job.done",
                                      "observation_preview.output": "/emit/event"}},
                      {"type": "counter", "name": "observation_preview", "value": 1, "unit": "{match}",
                       "attributes": {"observation_preview.id": "preview-d-1",
                                      "observation_preview.observation_id": "job.done",
                                      "observation_preview.output": "/emit/metrics/0"},
                       "when": {"op": "eq", "args": [{"field": "s"}, 1]}}]}}"#
            )
        );
    }

    #[test]
    fn a_rule_s_outputs_count_in_that_rule_and_an_empty_paired_emit_goes() {
        let definition = parse(
            r#"{"target": {"module": "m", "symbol": "f"}, "start": {"at": {"event": "call"}}, "emit": {},
                "on": [{"at": {"event": "return"}, "emit": {"event": {"name": "done"}}}]}"#,
        );
        let copy =
            counter_definition(&definition, &["/on/0/emit/event".to_owned()], "p", "o").unwrap();
        assert!(copy.get("emit").is_none());
        let rule = match copy.get("on") {
            Some(Json::Array(rules)) => rules[0].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            rule.get("emit").unwrap().text(),
            "{\"metrics\":[{\"type\":\"counter\",\"name\":\"observation_preview\",\"value\":1,\"unit\":\"{match}\",\
             \"attributes\":{\"observation_preview.id\":\"p\",\"observation_preview.observation_id\":\"o\",\
             \"observation_preview.output\":\"/on/0/emit/event\"}}]}"
        );
        assert!(
            counter_definition(&definition, &["/on/1/emit/event".to_owned()], "p", "o").is_err()
        );
    }

    fn one_change(id: &str, definitions: &[&str]) -> DraftChange {
        DraftChange {
            observation_id: id.to_owned(),
            operation: "addObservation".to_owned(),
            before: None,
            after: Some(super::super::model::ObservationState {
                enabled: true,
                description: String::new(),
                versions: definitions
                    .iter()
                    .map(|id| super::super::model::DraftVersion {
                        definition_id: (*id).to_owned(),
                        description: None,
                    })
                    .collect(),
            }),
            findings: Vec::new(),
        }
    }

    fn built(
        changes: &[DraftChange],
        artifacts: &HashMap<String, String>,
    ) -> (CountingCopy, Vec<ObservationPreviewObservation>, usize) {
        let mut builder = CopyBuilder {
            preview_id: "preview-d-1".to_owned(),
            draft_id: "d".to_owned(),
            attempt: 1,
            ..CopyBuilder::default()
        };
        builder
            .add(changes, artifacts)
            .unwrap_or_else(|_| panic!("a copy"));
        builder.finish()
    }

    fn check_go_preview(definition: &str, outputs: &[&str], calls: bool) {
        use super::super::compiler::{compile, prepare};

        let source = format!(
            r#"{{"version":"0.1.0","runtime":"go","observations":[{{
                "id":"sample","description":"Sample","versions":[{{"definition":{definition}}}]
            }}]}}"#
        );
        let document = compile(source.as_bytes()).unwrap();
        let version = &document.observations[0].versions[0];
        assert_eq!(version.output_paths, outputs);
        let go = prepare(&version.artifact_json).unwrap().go.unwrap();
        assert!(!go.counting);
        assert!(go.entry.is_none());
        let artifacts =
            HashMap::from([(version.definition_id.clone(), version.artifact_json.clone())]);
        let (copy, _, slots) = built(
            &[one_change("sample", &[&version.definition_id])],
            &artifacts,
        );
        assert_eq!(slots, outputs.len() + usize::from(calls));
        let [(runtime, body)] = copy.documents.as_slice() else {
            panic!("one Go document");
        };
        assert_eq!(runtime, "go");
        let preview = compile(body.as_bytes()).unwrap();
        assert_eq!(preview.observations.len(), 1 + usize::from(calls));
        for observation in &preview.observations {
            let artifact = &observation.versions[0].artifact_json;
            assert!(prepare(artifact).unwrap().go.unwrap().counting);
            assert!(!artifact.contains("observation.go.completion"));
        }
        let source: serde_json::Value = serde_json::from_str(definition).unwrap();
        let copy: serde_json::Value = serde_json::from_str(body).unwrap();
        let matched = &copy["observations"][0]["versions"][0]["definition"];
        assert_eq!(matched["at"], source["at"]);
        assert_eq!(matched["when"], source["when"]);
        assert_eq!(matched["start"], source["start"]);
        assert_eq!(matched["end"], source["end"]);
        assert_eq!(matched["on"][0]["when"], source["on"][0]["when"]);
        for (index, output) in outputs.iter().enumerate() {
            let point = if index == 0 {
                matched
            } else {
                &matched["on"][0]
            };
            assert_eq!(
                point["emit"]["metrics"][0]["attributes"][OUTPUT_ATTRIBUTE],
                *output
            );
        }
        if calls {
            let call = &copy["observations"][1]["versions"][0]["definition"];
            assert_eq!(call["at"], source["at"]);
            assert!(call.get("when").is_none());
        }
    }

    #[test]
    fn go_previews_keep_the_point_and_distinguish_calls_from_matches() {
        for (event, kind, read, condition) in [
            (
                "enter",
                "string",
                "args['kind']",
                r#"{"ne":[{"field":"v"},"test"]}"#,
            ),
            ("enter", "int", "args['n']", r#"{"gt":[{"field":"v"},0]}"#),
            ("return", "float", "result", r#"{"ge":[{"field":"v"},0.0]}"#),
            (
                "unwind",
                "bool",
                "result['0']",
                r#"{"eq":[{"field":"v"},false]}"#,
            ),
        ] {
            let definition = format!(
                r#"{{"target":{{"module":"example.org/sensors","symbol":"Sample"}},
                "at":{{"event":"{event}"}},"capture":{{"v":{{"type":"{kind}","read":"{read}"}}}},
                "when":{condition},"emit":{{"event":{{"name":"reading","attributes":{{"reading":{{"field":"v"}}}}}}}}}}"#
            );
            check_go_preview(&definition, &["/emit/event"], true);
        }
    }

    #[test]
    fn go_result_metrics_are_not_their_reserved_counting_copies() {
        for instrument in ["counter", "up_down_counter", "gauge", "histogram"] {
            let definition = format!(
                r#"{{"target":{{"module":"example.org/sensors","symbol":"Sample"}},
                "at":{{"event":"return"}},"capture":{{"v":{{"type":"int","read":"result"}}}},
                "when":{{"gt":[{{"field":"v"}},0]}},
                "emit":{{"metrics":[{{"type":"{instrument}","name":"sensor.readings",
                "unit":"1","value":{{"field":"v"}},"attributes":{{"sensor.mode":"test"}}}}]}}}}"#
            );
            check_go_preview(&definition, &["/emit/metrics/0"], true);
        }
    }

    #[test]
    fn go_paired_previews_count_starts_and_same_call_updates_without_an_event_counter() {
        let span = r#"{
            "target":{"module":"example.org/sensors","symbol":"Sample"},
            "start":{"at":{"event":"enter"},"capture":{"kind":{"type":"string","read":"args['kind']"}},
                     "when":{"ne":[{"field":"kind"},"test"]}},
            "end":{"events":["return","unwind"]},
            "emit":{"span":{"name":"sample","kind":"internal","parent":"root",
                            "attributes":{"sample.kind":{"field":"kind"}}}}
        }"#;
        check_go_preview(span, &["/emit/span"], false);
        let mut paired: serde_json::Value = serde_json::from_str(span).unwrap();
        for point in ["return", "unwind"] {
            paired["on"] = serde_json::json!([{
                "at":{"event":point},
                "capture":{"v":{"type":"int","read":"result['0']"}},
                "when":{"gt":[{"field":"v"},0]},
                "emit":{"span_update":{"target":"observation","attributes":{"reading":{"field":"v"}}}}
            }]);
            check_go_preview(
                &paired.to_string(),
                &["/emit/span", "/on/0/emit/span_update"],
                false,
            );
        }
    }

    #[test]
    fn a_call_counter_keeps_the_hook_and_its_captures_without_conditions_or_rules() {
        let point = parse(
            r#"{"target": {"module": "m", "symbol": "f"}, "at": {"event": "return"},
                "capture": {"s": {"read": {"root": "result", "steps": []}, "type": "int"}},
                "when": {"gt": [{"field": "s"}, 0]},
                "emit": {"event": {"name": "e"}}}"#,
        );
        let copy =
            calls_definition(&point, "preview-d-1", &preview_calls_label("job.done")).unwrap();
        // Keys sorted.
        assert_eq!(
            copy.sorted().text(),
            "{\"at\":{\"event\":\"return\"},\"capture\":{\"s\":{\"read\":\"result\",\"type\":\"int\"}},\
             \"emit\":{\"metrics\":[{\"attributes\":{\"observation_preview.id\":\"preview-d-1\",\
             \"observation_preview.observation_id\":\"observation_preview.calls.job.done\",\
             \"observation_preview.output\":\"/emit/event\"},\"name\":\"observation_preview\",\
             \"type\":\"counter\",\"unit\":\"{match}\",\"value\":1}]},\
             \"target\":{\"module\":\"m\",\"symbol\":\"f\"}}"
        );
        let paired = parse(
            r#"{"target": {"module": "m", "symbol": "f"},
                "start": {"at": {"event": "enter"}, "capture": {"n": {"read": "args['n']", "type": "int"}},
                          "when": {"gt": [{"field": "n"}, 0]}},
                "end": {"events": ["return", "unwind"]}, "emit": {"span": {"name": "s"}},
                "on": [{"at": {"event": "return"}, "emit": {"event": {"name": "done"}}}]}"#,
        );
        let copy = calls_definition(&paired, "p", &preview_calls_label("o")).unwrap();
        assert!(copy.get("on").is_none());
        assert!(copy.get("start").unwrap().get("when").is_none());
        assert!(copy.get("start").unwrap().get("capture").is_some());
        assert!(copy.get("end").is_some());
    }

    #[test]
    fn each_observation_gets_a_call_counter_of_its_own_in_its_runtime_s_document() {
        let point = r#"{"artifact_format": "sil-definition/1", "requirements": {"runtime": "RUNTIME"},
            "outputs": [{"action_path": "/emit/event"}],
            "definition": {"target": TARGET, "at": {"event": "enter"},
                "capture": {"n": {"read": "args['n']", "type": "int"}},
                "when": {"eq": [{"field": "n"}, 1]}, "emit": {"event": {"name": "e"}}}}"#;
        let artifact = |runtime: &str, target: &str| {
            point.replace("RUNTIME", runtime).replace("TARGET", target)
        };
        let artifacts: HashMap<String, String> = [
            (
                "def_go".to_owned(),
                artifact("go", r#"{"module": "example.com/app", "symbol": "run"}"#),
            ),
            (
                "def_py".to_owned(),
                artifact("python", r#"{"module": "m", "symbol": "f"}"#),
            ),
        ]
        .into();
        let (copy, summary, slots) = built(
            &[
                one_change("job.go", &["def_go"]),
                one_change("job.py", &["def_py"]),
            ],
            &artifacts,
        );
        assert_eq!(slots, 4, "a counter and a call counter each");
        assert_eq!(
            copy.runtimes,
            [
                ("observation_preview.d.1.job.go", "go"),
                (
                    "observation_preview.d.1.observation_preview.calls.job.go",
                    "go"
                ),
                ("observation_preview.d.1.job.py", "python"),
                (
                    "observation_preview.d.1.observation_preview.calls.job.py",
                    "python"
                ),
            ]
            .map(|(id, runtime)| (id.to_owned(), vec![runtime.to_owned()]))
        );
        assert_eq!(
            summary
                .iter()
                .map(|item| item.preview_observation_id.as_str())
                .collect::<Vec<_>>(),
            [
                "observation_preview.d.1.job.go",
                "observation_preview.d.1.job.py"
            ]
        );
        let (_, go) = &copy.documents[0];
        // The Go document the server publishes: its counting copy, then its call counter.
        assert_eq!(
            go,
            r#"{"version": "0.1.0", "runtime": "go", "observations": [{"id": "observation_preview.d.1.job.go", "description": "Preview of job.go", "versions": [{"definition": {"at": {"event": "enter"}, "capture": {"n": {"read": "args['n']", "type": "int"}}, "emit": {"metrics": [{"type": "counter", "name": "observation_preview", "value": 1, "unit": "{match}", "attributes": {"observation_preview.id": "preview-d-1", "observation_preview.observation_id": "job.go", "observation_preview.output": "/emit/event"}}]}, "target": {"module": "example.com/app", "symbol": "run"}, "when": {"eq": [{"field": "n"}, 1]}}}]}, {"id": "observation_preview.d.1.observation_preview.calls.job.go", "description": "Calls of job.go", "versions": [{"definition": {"at": {"event": "enter"}, "capture": {"n": {"read": "args['n']", "type": "int"}}, "emit": {"metrics": [{"type": "counter", "name": "observation_preview", "value": 1, "unit": "{match}", "attributes": {"observation_preview.id": "preview-d-1", "observation_preview.observation_id": "observation_preview.calls.job.go", "observation_preview.output": "/emit/event"}}]}, "target": {"module": "example.com/app", "symbol": "run"}}}]}]}"#
        );
        for (_, document) in &copy.documents {
            assert!(super::super::compiler::validate(document.as_bytes()).is_ok());
        }
    }

    #[test]
    fn an_observation_with_rules_gets_no_call_counter_so_no_counter_can_select_another_hook() {
        // Version 1 reads `old` only in a rule: where `f` has no `old`, an SDK selects version 2,
        // on `g`. A call counter without the rule would select version 1, on `f`.
        let artifacts: HashMap<String, String> = [
            (
                "def_f".to_owned(),
                r#"{"artifact_format": "sil-definition/1", "requirements": {"runtime": "python"},
                    "outputs": [{"action_path": "/on/0/emit/event"}],
                    "definition": {"target": {"module": "m", "symbol": "f"},
                        "start": {"at": {"event": "enter"}}, "end": {"events": ["return", "unwind"]}, "emit": {},
                        "on": [{"at": {"event": "return"},
                                "capture": {"old": {"read": "args['old']", "type": "int"}},
                                "emit": {"event": {"name": "done"}}}]}}"#
                    .to_owned(),
            ),
            (
                "def_g".to_owned(),
                r#"{"artifact_format": "sil-definition/1", "requirements": {"runtime": "python"},
                    "outputs": [{"action_path": "/emit/event"}],
                    "definition": {"target": {"module": "m", "symbol": "g"},
                        "at": {"event": "enter"}, "emit": {"event": {"name": "e"}}}}"#
                    .to_owned(),
            ),
        ]
        .into();
        let (copy, _, slots) = built(
            &[
                one_change("ruled", &["def_f", "def_g"]),
                one_change("plain", &["def_g"]),
            ],
            &artifacts,
        );
        assert_eq!(
            copy.runtimes
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            [
                "observation_preview.d.1.ruled",
                "observation_preview.d.1.plain",
                "observation_preview.d.1.observation_preview.calls.plain"
            ]
        );
        assert_eq!(slots, 3, "two counters and one call counter");
    }

    const OLD: &str = r#"{"root": "args", "steps": [["key", "old"]]}"#;

    /// Version 1, on `f`, reading `old` only in a condition at `place`.
    fn reads_old(place: &str) -> String {
        let present = format!(r#"{{"present": {{"path": {OLD}}}}}"#);
        let body = match place {
            "when" => format!(
                r#""outputs": [{{"action_path": "/emit/event"}}],
                "definition": {{"target": {{"module": "m", "symbol": "f"}}, "at": {{"event": "enter"}},
                    "when": {present}, "emit": {{"event": {{"name": "e"}}}}}}"#
            ),
            "start.when" => format!(
                r#""outputs": [{{"action_path": "/emit/span"}}],
                "definition": {{"target": {{"module": "m", "symbol": "f"}},
                    "start": {{"at": {{"event": "enter"}}, "when": {present}}},
                    "end": {{"events": ["return", "unwind"]}}, "emit": {{"span": {{"name": "s"}}}}}}"#
            ),
            _ => format!(
                r#""outputs": [{{"action_path": "/emit/metrics/0"}}],
                "definition": {{"target": {{"module": "m", "symbol": "f"}}, "at": {{"event": "enter"}},
                    "emit": {{"metrics": [{{"type": "counter", "name": "c", "value": 1, "when": {present}}}]}}}}"#
            ),
        };
        format!(
            r#"{{"artifact_format": "sil-definition/1", "requirements": {{"runtime": "python"}}, {body}}}"#
        )
    }

    #[test]
    fn a_condition_reading_an_argument_no_capture_reads_leaves_the_call_counter_out() {
        // Where `f` has no `old`, an SDK skips version 1 and selects version 2, on `g`; a call
        // counter without the condition would bind `f` and count calls the copy never sees.
        for place in ["when", "start.when", "metric when"] {
            let artifacts: HashMap<String, String> = [
                ("def_f".to_owned(), reads_old(place)),
                (
                    "def_g".to_owned(),
                    r#"{"artifact_format": "sil-definition/1", "requirements": {"runtime": "python"},
                        "outputs": [{"action_path": "/emit/event"}],
                        "definition": {"target": {"module": "m", "symbol": "g"},
                            "at": {"event": "enter"}, "emit": {"event": {"name": "e"}}}}"#
                        .to_owned(),
                ),
            ]
            .into();
            let (copy, _, slots) = built(
                &[
                    one_change("reads", &["def_f", "def_g"]),
                    one_change("plain", &["def_g"]),
                ],
                &artifacts,
            );
            assert_eq!(
                copy.runtimes
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .collect::<Vec<_>>(),
                [
                    "observation_preview.d.1.reads",
                    "observation_preview.d.1.plain",
                    "observation_preview.d.1.observation_preview.calls.plain"
                ],
                "{place}"
            );
            assert_eq!(slots, 3, "{place}: two counters and one call counter");
        }
    }

    #[test]
    fn a_condition_reading_an_argument_a_capture_also_reads_keeps_the_call_counter() {
        let captured = reads_old("when").replacen(
            r#""at": {"event": "enter"},"#,
            &format!(r#""at": {{"event": "enter"}}, "capture": {{"old": {{"read": {OLD}, "type": "int"}}}},"#),
            1,
        );
        let artifact = Json::parse(&captured).unwrap();
        let definition = member(&artifact, "definition").unwrap();
        assert!(calls_bind_alike(definition, &["/emit/event".to_owned()]));
        let artifacts: HashMap<String, String> = [("def_f".to_owned(), captured.clone())].into();
        let (copy, _, slots) = built(&[one_change("reads", &["def_f"])], &artifacts);
        assert_eq!(
            copy.runtimes
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            [
                "observation_preview.d.1.reads",
                "observation_preview.d.1.observation_preview.calls.reads"
            ]
        );
        assert_eq!(slots, 2);
        // A local read only in a condition is a requirement too.
        let local = Json::parse(&captured.replacen(
            r#""when": {"present": {"path": {"root": "args""#,
            r#""when": {"present": {"path": {"root": "locals""#,
            1,
        ))
        .unwrap();
        assert!(!calls_bind_alike(
            member(&local, "definition").unwrap(),
            &["/emit/event".to_owned()]
        ));
    }

    #[test]
    fn a_call_counter_past_the_id_limit_is_left_out_and_the_copy_still_counts() {
        let artifacts: HashMap<String, String> = [(
            "def_g".to_owned(),
            r#"{"artifact_format": "sil-definition/1", "requirements": {"runtime": "python"},
                "outputs": [{"action_path": "/emit/event"}],
                "definition": {"target": {"module": "m", "symbol": "g"},
                    "at": {"event": "enter"}, "emit": {"event": {"name": "e"}}}}"#
                .to_owned(),
        )]
        .into();
        // The call counter's ID is 50 characters longer than the source's for draft `d`, attempt 1.
        for (length, counted) in [(205, true), (206, false)] {
            let source = "a".repeat(length);
            let (copy, summary, slots) = built(&[one_change(&source, &["def_g"])], &artifacts);
            let calls = preview_calls_id("d", 1, &source);
            assert_eq!(calls.chars().count(), 50 + length);
            assert_eq!(
                copy.runtimes.iter().any(|(id, _)| *id == calls),
                counted,
                "{length}"
            );
            assert_eq!(slots, if counted { 2 } else { 1 }, "{length}");
            assert_eq!(
                summary[0].preview_observation_id,
                preview_observation_id("d", 1, &source)
            );
        }
    }

    fn padded(padding: usize) -> String {
        format!(
            r#"{{"artifact_format": "sil-definition/1", "requirements": {{"runtime": "python"}},
                "outputs": [{{"action_path": "/emit/event"}}],
                "definition": {{"target": {{"module": "m", "symbol": "g"}}, "at": {{"event": "enter"}},
                    "capture": {{"pad": {{"read": {{"literal": "{}"}}, "type": "string"}}}},
                    "emit": {{"event": {{"name": "e"}}}}}}}}"#,
            "x".repeat(padding)
        )
    }

    #[test]
    fn a_call_counter_the_compiler_refuses_is_left_out_and_the_copy_still_counts() {
        // The compiler refuses a definition over 32 KiB of compact JSON. The call counter is its
        // copy's definition with the 26-character `observation_preview.calls.` label, so a copy of
        // exactly 32 KiB fits and its call counter doesn't.
        let definition = |padding: usize| {
            member(&Json::parse(&padded(padding)).unwrap(), "definition")
                .cloned()
                .unwrap()
        };
        let compact = |value: &Json| serde_json::to_string(&value.to_value()).unwrap().len();
        let copy_size = |padding: usize| {
            compact(
                &counter_definition(
                    &definition(padding),
                    &["/emit/event".to_owned()],
                    "preview-d-1",
                    "big",
                )
                .unwrap(),
            )
        };
        let padding = 32 * 1024 - copy_size(0);
        let call = calls_definition(
            &definition(padding),
            "preview-d-1",
            &preview_calls_label("big"),
        )
        .unwrap();
        assert_eq!(
            (copy_size(padding), compact(&call)),
            (32 * 1024, 32 * 1024 + 26)
        );
        let document = Json::Object(vec![
            ("version".to_owned(), text("0.1.0")),
            ("runtime".to_owned(), text("python")),
            (
                "observations".to_owned(),
                Json::Array(vec![copy_item(
                    &preview_calls_id("d", 1, "big"),
                    "Calls of big".to_owned(),
                    vec![Json::Object(vec![("definition".to_owned(), call)])],
                )]),
            ),
        ]);
        let refused =
            super::super::compiler::validate(python_dumps(&document).as_bytes()).unwrap_err();
        assert_eq!(
            refused
                .iter()
                .map(|problem| problem.code.as_str())
                .collect::<Vec<_>>(),
            ["definition_too_large"]
        );
        let artifacts: HashMap<String, String> = [
            ("def_big".to_owned(), padded(padding)),
            ("def_g".to_owned(), padded(0)),
        ]
        .into();
        let (copy, summary, slots) = built(
            &[
                one_change("big", &["def_big"]),
                one_change("plain", &["def_g"]),
            ],
            &artifacts,
        );
        assert_eq!(
            copy.runtimes
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            [
                "observation_preview.d.1.big",
                "observation_preview.d.1.plain",
                "observation_preview.d.1.observation_preview.calls.plain"
            ]
        );
        assert_eq!(
            slots, 3,
            "two counters and the plain Observation's call counter"
        );
        assert_eq!(
            summary
                .iter()
                .map(|item| item.preview_observation_id.as_str())
                .collect::<Vec<_>>(),
            [
                "observation_preview.d.1.big",
                "observation_preview.d.1.plain"
            ]
        );
        for (_, document) in &copy.documents {
            assert!(super::super::compiler::validate(document.as_bytes()).is_ok());
        }
    }

    #[test]
    fn call_counters_count_toward_the_document_limit() {
        // One stored definition with a 30 KB capture, shared by many Observations: the copy and its
        // call counter each keep it.
        let compiled = super::super::compiler::compile(
            format!(
                r#"{{"version": "0.1.0", "runtime": "python", "observations": [{{"id": "big",
                    "description": "Big", "versions": [{{"definition": {{
                    "target": {{"module": "m", "symbol": "f"}}, "at": {{"event": "enter"}},
                    "capture": {{"weight": {{"read": {{"literal": "{}"}}, "type": "string"}}}},
                    "emit": {{"event": {{"name": "e"}}}}}}}}]}}]}}"#,
                "x".repeat(30_000)
            )
            .as_bytes(),
        )
        .unwrap_or_else(|_| panic!("the definition compiles"));
        let version = &compiled.observations[0].versions[0];
        let artifacts: HashMap<String, String> =
            [(version.definition_id.clone(), version.artifact_json.clone())].into();
        let changes = |count: usize| -> Vec<DraftChange> {
            (0..count)
                .map(|index| one_change(&format!("job{index:03}"), &[&version.definition_id]))
                .collect()
        };
        // 100 fit with their call counters, at about 6 MB.
        let mut admitted = CopyBuilder {
            preview_id: "preview-d-1".to_owned(),
            draft_id: "d".to_owned(),
            attempt: 1,
            ..CopyBuilder::default()
        };
        assert!(admitted.add(&changes(100), &artifacts).is_ok());
        assert!(admitted.size > 100 * 60_000 && admitted.size < MAX_DOCUMENT_BYTES);
        // 200 copies alone would take about 6 MB, under the limit; with their call counters the
        // copy passes 8 MiB at about the 140th Observation.
        let mut refused = CopyBuilder {
            preview_id: "preview-d-1".to_owned(),
            draft_id: "d".to_owned(),
            attempt: 1,
            ..CopyBuilder::default()
        };
        match refused.add(&changes(200), &artifacts) {
            Err(CopyError::Refused(error)) => {
                assert_eq!(
                    (error.status.as_u16(), error.code.as_str()),
                    (413, "document_too_large")
                )
            }
            other => panic!("{:?}", other.is_ok()),
        }
        let made = refused.summary.len();
        assert!((125..MAX_DOCUMENT_BYTES / 60_000).contains(&made), "{made}");
    }

    #[test]
    fn every_valid_example_gets_a_call_counter_and_its_copy_compiles() {
        let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/sil/examples/valid");
        let mut paths: Vec<_> = std::fs::read_dir(&examples)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        assert!(!paths.is_empty());
        for path in paths {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let compiled = super::super::compiler::compile(&std::fs::read(&path).unwrap())
                .unwrap_or_else(|_| panic!("{name} compiles"));
            let mut artifacts = HashMap::new();
            let mut changes = Vec::new();
            let mut left_out = 0;
            // A draft previews only Observations that offer versions.
            for observation in compiled
                .observations
                .iter()
                .filter(|o| !o.versions.is_empty())
            {
                let ids: Vec<&str> = observation
                    .versions
                    .iter()
                    .map(|version| version.definition_id.as_str())
                    .collect();
                for version in &observation.versions {
                    artifacts.insert(version.definition_id.clone(), version.artifact_json.clone());
                }
                if observation.versions.iter().any(|version| {
                    let artifact = Json::parse(&version.artifact_json).unwrap();
                    let definition = member(&artifact, "definition").unwrap();
                    let paths: Vec<String> = match member(&artifact, "outputs") {
                        Some(Json::Array(items)) => items
                            .iter()
                            .filter_map(|item| match member(item, "action_path") {
                                Some(Json::String(path)) => Some(path.clone()),
                                _ => None,
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    matches!(member(definition, "on"), Some(Json::Array(rules)) if !rules.is_empty())
                        || !calls_bind_alike(definition, &paths)
                }) {
                    left_out += 1;
                }
                changes.push(one_change(&observation.id, &ids));
            }
            let (copy, _, _) = built(&changes, &artifacts);
            let calls = copy
                .runtimes
                .iter()
                .filter(|(id, _)| id.starts_with(&preview_calls_id("d", 1, "")))
                .count();
            // Observations with rules get none, nor do ones whose conditions read an argument or
            // local no capture reads.
            assert_eq!(calls, changes.len() - left_out, "{name}");
            for (_, document) in &copy.documents {
                assert!(
                    super::super::compiler::validate(document.as_bytes()).is_ok(),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn python_dumps_writes_as_json_dumps_does() {
        let value = Json::Object(vec![
            ("a".to_owned(), parse("[1, 2.0, 1e-07, true, null]")),
            ("b".to_owned(), text("\u{e9}\u{7f}\n\"x\"")),
            ("c".to_owned(), text("\u{1f600}")),
        ]);
        let escaped = |code: &str| format!("{}u{code}", '\\');
        assert_eq!(
            python_dumps(&value),
            format!(
                "{{\"a\": [1, 2.0, 1e-07, true, null], \"b\": \"{}{}\\n\\\"x\\\"\", \"c\": \"{}{}\"}}",
                escaped("00e9"),
                escaped("007f"),
                escaped("d83d"),
                escaped("de00"),
            )
        );
    }

    #[test]
    fn added_definitions_come_from_add_operations_only() {
        let operations = serde_json::json!([
            {"kind": "addObservation", "versions": [{"definitionId": "b"}, {"definitionId": "a"}]},
            {"kind": "setVersions", "versions": [{"definitionId": "c"}]},
            {"kind": "addObservation", "versions": [{"definitionId": "a"}]}
        ]);
        assert_eq!(added_definition_ids(&operations), vec!["a", "b"]);
    }

    #[test]
    fn capacity_counts_the_scope_s_distinct_metric_encodings_with_the_counters() {
        let mut encodings = Encodings::new();
        encodings.insert("def_a".into(), (0..500).map(|n| format!("e{n}")).collect());
        // Shared encodings take one slot.
        encodings.insert(
            "def_b".into(),
            (250..489).map(|n| format!("e{n}")).collect(),
        );
        let ids: BTreeSet<String> = ["def_a", "def_b", "def_unprepared"]
            .map(String::from)
            .into();
        assert_eq!(used_slots(&ids, &encodings), 500);
        assert!(refuse_capacity(&ids, &encodings, 489).is_ok());
        let refused = refuse_capacity(&ids, &encodings, 490).unwrap_err();
        assert_eq!(refused.code, "preview_capacity");
        assert_eq!(
            refused.message,
            "The scope's 500 metric outputs plus this preview's 490 counters would leave SDKs fewer than 11 \
             of their 1000 metric slots. Preview fewer Observations."
        );
    }

    #[test]
    fn changes_batch_by_the_definitions_they_name() {
        let change = |id: &str, definitions: std::ops::Range<usize>| DraftChange {
            observation_id: id.to_owned(),
            operation: "addObservation".to_owned(),
            before: None,
            after: Some(super::super::model::ObservationState {
                enabled: true,
                description: String::new(),
                versions: definitions
                    .map(|n| super::super::model::DraftVersion {
                        definition_id: format!("def_{n}"),
                        description: None,
                    })
                    .collect(),
            }),
            findings: Vec::new(),
        };
        let found = batches(vec![
            change("a", 0..40),
            change("b", 30..64),
            change("c", 64..70),
        ]);
        assert_eq!(
            found.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![2, 1],
            "a and b name 64 definitions together, c one more"
        );
    }
}
