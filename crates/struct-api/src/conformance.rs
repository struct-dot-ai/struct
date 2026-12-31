use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{HeaderValue, Request};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::Value;
use struct_monitors::named_sets::NamedSetTimeline;
use tower::ServiceExt;

pub use crate::routes::condition_goldens::{condition_answer, condition_cases, condition_matches};

use crate::app::{ApiConfig, App, AppParts};
use crate::auth::keys::{self, KeyKind};
use crate::auth::signing::SigningSecret;
use crate::auth::Scope;
use crate::observations::{MemoryObservations, Observations, ObservationsConfig};
use crate::server::{router, Limits};
use crate::sign_in::InstallationKeys;
use crate::store::telemetry::encodings::StoredEncodings;
use crate::store::{GrantRecord, KeyRecord, KeyStore, MemoryStore, Pair};
use crate::time::{format_datetime, FixedClock};
use crate::MonitorCatalog;

/// The time every case runs at, unless it names another.
pub const DEFAULT_NOW: &str = "2026-12-03T00:00:00Z";
/// The administrator key cases sign in with, and its id.
pub const ADMIN_KEY: &str = "ak-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
pub const ADMIN_KEY_ID: &str = "admin";
/// The id of the API key or ingest key a case signs in with.
pub const CALLER_KEY_ID: &str = "caller";
/// The installation id cases run with.
pub const INSTALLATION: &str = "local";

#[derive(Debug, Clone, Deserialize)]
pub struct ReferenceFile {
    pub format: String,
    pub cases: Vec<Case>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub name: String,
    /// The route under test, `METHOD /api/path/{param}`.
    pub route: String,
    pub source: String,
    #[serde(default)]
    pub now: Option<String>,
    #[serde(default)]
    pub keys: Vec<KeySetup>,
    pub credential: Value,
    pub request: CaseRequest,
    pub response: CaseResponse,
    #[serde(default)]
    pub matchers: BTreeMap<String, String>,
    /// Rows stored before the request besides keys: `notificationGroups`, `monitors`, ...
    /// ([`crate::store::monitoring::Monitoring::for_cases`]), and `telemetry`
    /// ([`crate::store::telemetry::MemoryTelemetry::load`]). A case without `telemetry` runs a
    /// monitor save's checks as passing ([`crate::store::monitoring::SaveChecks::Pass`]).
    #[serde(default)]
    pub stored: Value,
    #[serde(default)]
    pub steps: Vec<CaseStep>,
}

/// What a case does before its request.
#[derive(Debug, Clone, Deserialize)]
pub struct CaseStep {
    #[serde(default)]
    pub request: Option<CaseRequest>,
    /// The step's own credential, in the case's form; the case's when absent.
    #[serde(default)]
    pub credential: Option<Value>,
    /// The status the step's answer must have.
    #[serde(default)]
    pub status: Option<u16>,
    /// Build every committed publication's configuration.
    #[serde(default)]
    pub build: bool,
    /// Move the server's clock this many seconds forward.
    #[serde(default)]
    pub advance: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeySetup {
    pub id: String,
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub prefix: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub signing_key_id: Option<String>,
    #[serde(default)]
    pub reads_granted_pairs_only: bool,
    #[serde(default)]
    pub observation_reads_all: bool,
    #[serde(default)]
    pub issued_as_ingest: bool,
    #[serde(default)]
    pub expires_at: Option<String>,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub grants: Vec<GrantSetup>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantSetup {
    pub id: String,
    pub service_name: String,
    pub environment: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaseRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub json: Option<Value>,
    /// A body sent as it is, when it is not JSON.
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaseResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub json: Option<Value>,
    #[serde(default)]
    pub body: Option<String>,
}

/// What the server answered.
#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    pub headers: http::HeaderMap,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// Every case of every reference file in `dir`, with the file it came from.
pub fn load_dir(dir: &Path) -> Result<Vec<(String, Case)>, String> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    let mut cases = Vec::new();
    for file in files {
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let reference: ReferenceFile =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        if reference.format != "struct-api-conformance/1" {
            return Err(format!(
                "{}: unknown format {}",
                file.display(),
                reference.format
            ));
        }
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        cases.extend(reference.cases.into_iter().map(|case| (name.clone(), case)));
    }
    Ok(cases)
}

fn time(text: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("{text}: {e}"))
}

/// The signing secret every case runs with.
pub fn case_signing_secret() -> SigningSecret {
    SigningSecret {
        key_id: "k1".into(),
        secret: [7; 32],
    }
}

fn record(setup: &KeySetup) -> Result<(KeyRecord, Vec<GrantRecord>), String> {
    let kind = KeyKind::from_token_type(&setup.kind)
        .ok_or_else(|| format!("unknown kind {}", setup.kind))?;
    let scopes = setup
        .scopes
        .iter()
        .map(|s| Scope::parse(s).ok_or_else(|| format!("unknown scope {s}")))
        .collect::<Result<Vec<_>, _>>()?;
    let key = KeyRecord {
        id: setup.id.clone(),
        kind,
        name: setup.name.clone(),
        description: setup.description.clone(),
        prefix: setup.prefix.clone(),
        key_hash: keys::key_hash(&format!("stored key {}", setup.id)),
        scopes,
        signing_key_id: setup.signing_key_id.clone(),
        reads_granted_pairs_only: setup.reads_granted_pairs_only,
        observation_reads_all: setup.observation_reads_all,
        issued_as_ingest: setup.issued_as_ingest,
        expires_at: setup.expires_at.as_deref().map(time).transpose()?,
        created_by: setup.created_by.clone(),
        created_at: time(&setup.created_at)?,
        updated_at: time(&setup.updated_at)?,
    };
    let grants = setup
        .grants
        .iter()
        .map(|g| {
            Ok(GrantRecord {
                id: g.id.clone(),
                key_id: setup.id.clone(),
                pair: Pair {
                    service_name: g.service_name.clone(),
                    environment: g.environment.clone(),
                },
                created_by: setup.created_by.clone(),
                created_at: time(&g.created_at)?,
                updated_at: time(&g.created_at)?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((key, grants))
}

fn caller_record(kind: KeyKind, key: &str, id: &str, now: DateTime<Utc>) -> KeyRecord {
    KeyRecord {
        id: id.into(),
        kind,
        name: "conformance caller".into(),
        description: None,
        prefix: keys::display_prefix(key),
        key_hash: keys::key_hash(key),
        scopes: Vec::new(),
        signing_key_id: None,
        reads_granted_pairs_only: false,
        observation_reads_all: false,
        issued_as_ingest: false,
        expires_at: None,
        created_by: "token:admin".into(),
        created_at: now,
        updated_at: now,
    }
}

/// The `Authorization` header a case's credential sends, after storing the key it names.
async fn credential(
    case: &Case,
    store: &MemoryStore,
    now: DateTime<Utc>,
) -> Result<Option<String>, String> {
    credential_header(&case.credential, store, now).await
}

/// The `Authorization` header a credential sends, after storing the key it names unless stored.
async fn credential_header(
    credential: &Value,
    store: &MemoryStore,
    now: DateTime<Utc>,
) -> Result<Option<String>, String> {
    let insert = |record: KeyRecord| async {
        if store.keys().iter().any(|stored| stored.id == record.id) {
            return Ok(());
        }
        store
            .insert_key(record, Vec::new())
            .await
            .map_err(|e| e.to_string())
    };
    match credential {
        Value::String(name) if name == "none" => Ok(None),
        Value::String(name) if name == "admin" => {
            store
                .insert_admin_key_if_none(caller_record(
                    KeyKind::Admin,
                    ADMIN_KEY,
                    ADMIN_KEY_ID,
                    now,
                ))
                .await
                .map_err(|e| e.to_string())?;
            Ok(Some(format!("Bearer {ADMIN_KEY}")))
        }
        Value::Object(object) if object.contains_key("api_key") => {
            let scopes = object["api_key"]
                .as_array()
                .ok_or("api_key takes a list of scopes")?
                .iter()
                .map(|s| {
                    s.as_str()
                        .and_then(Scope::parse)
                        .ok_or(format!("unknown scope {s}"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let key = "sk-cccccccccccccccccccccccccccccccccccccccccccc";
            insert(KeyRecord {
                scopes,
                ..caller_record(KeyKind::Api, key, CALLER_KEY_ID, now)
            })
            .await?;
            Ok(Some(format!("Bearer {key}")))
        }
        Value::Object(object) if object.contains_key("ingest_key") => {
            let secret = case_signing_secret();
            let key = secret
                .mint(INSTALLATION, Some([9; 32]))
                .map_err(|e| e.to_string())?;
            let granted_pairs = object["ingest_key"].as_str() == Some("granted_pairs");
            insert(KeyRecord {
                signing_key_id: Some(secret.key_id.clone()),
                reads_granted_pairs_only: granted_pairs,
                ..caller_record(KeyKind::Ingest, &key, CALLER_KEY_ID, now)
            })
            .await?;
            Ok(Some(format!("Bearer {key}")))
        }
        Value::Object(object) if object.contains_key("authorization") => {
            Ok(object["authorization"].as_str().map(str::to_owned))
        }
        other => Err(format!("unknown credential {other}")),
    }
}

/// What a case runs with besides the rows it stores.
#[derive(Default)]
pub struct Extras {
    /// The latest outcomes, read from a store holding the case's rows, in place of the in-memory
    /// store.
    pub evaluations: Option<crate::routes::monitor_evaluations::Evaluations>,
    /// What notification group tests are sent with. Without it, the test route answers 500.
    pub group_tests: Option<crate::group_tests::GroupTests>,
    /// The telemetry read from a real ClickHouse holding the case's records, in place of the
    /// case's stored reads; a monitor save's checks then run.
    pub reading: Option<crate::store::telemetry::Telemetry>,
    /// The Observation services, with a store holding the case's rows, in place of memory.
    pub observations: Option<Observations>,
    /// Where alerts may go, in place of this server's receivers.
    pub receivers: Option<Arc<dyn crate::receivers::Receivers>>,
    /// Monitors, groups and firings read from a store holding the case's rows, in place of
    /// memory.
    pub monitoring: Option<crate::store::monitoring::Monitoring>,
    /// The named sets' timelines the server holds, in place of none: its reads, the stored reads'
    /// named-set parameters and its checks read their members.
    pub named_sets: Vec<Arc<NamedSetTimeline>>,
    /// The monitor templates and presets the server offers, in place of Struct's own.
    pub monitor_catalog: Option<MonitorCatalog>,
}

/// Send a case's steps and request to a fresh server, after storing what it names.
pub async fn answer(case: &Case) -> Result<Answer, String> {
    answer_in(case, Extras::default()).await
}

/// [`answer`], with the latest outcomes read from `evaluations` (a store holding the case's rows)
/// in place of the in-memory store.
pub async fn answer_with(
    case: &Case,
    evaluations: Option<crate::routes::monitor_evaluations::Evaluations>,
) -> Result<Answer, String> {
    answer_in(
        case,
        Extras {
            evaluations,
            ..Extras::default()
        },
    )
    .await
}

/// [`answer`], with the telemetry read from `telemetry` (a real ClickHouse holding the case's
/// records) in place of the case's stored reads, and a monitor save's checks run.
pub async fn answer_reading(
    case: &Case,
    telemetry: crate::store::telemetry::Telemetry,
) -> Result<Answer, String> {
    answer_in(
        case,
        Extras {
            reading: Some(telemetry),
            ..Extras::default()
        },
    )
    .await
}

/// [`answer`], with `extras`.
pub async fn answer_in(case: &Case, extras: Extras) -> Result<Answer, String> {
    let now = time(case.now.as_deref().unwrap_or(DEFAULT_NOW))?;
    let store = Arc::new(MemoryStore::new());
    for setup in &case.keys {
        let (key, grants) = record(setup)?;
        store
            .insert_key(key, grants)
            .await
            .map_err(|e| e.to_string())?;
    }
    let authorization = credential(case, &store, now).await?;
    let clock = Arc::new(FixedClock::new(now));
    // `stored.telemetry` is telemetry's and the latest outcomes the evaluation store's alone; every
    // other key names monitoring's tables.
    let mut monitoring_rows = case.stored.clone();
    let mut telemetry = None;
    if let Some(tables) = monitoring_rows.as_object_mut() {
        tables.remove("monitorEvaluationOutcomes");
        telemetry = tables.remove("telemetry");
    }
    let encodings = match telemetry.as_mut().and_then(Value::as_object_mut) {
        Some(stored) => stored
            .remove("encodings")
            .map(|encodings| StoredEncodings::from_case(&encodings))
            .transpose()?,
        None => None,
    };
    let mut monitoring = match extras.monitoring {
        Some(monitoring) => monitoring,
        None => crate::store::monitoring::Monitoring::for_cases(&monitoring_rows)?,
    };
    if telemetry.is_none() && extras.reading.is_none() {
        monitoring.save_checks = crate::store::monitoring::SaveChecks::Pass;
    }
    let telemetry = match extras.reading {
        Some(telemetry) if extras.named_sets.is_empty() => telemetry,
        Some(telemetry) => telemetry.with_named_sets(extras.named_sets),
        None => crate::store::telemetry::Telemetry::for_cases_with(
            telemetry.as_ref(),
            extras.named_sets,
        )?,
    };
    let telemetry = match encodings {
        Some(encodings) => telemetry.with_encodings(Arc::new(encodings)),
        None => telemetry,
    };
    let evaluations = match extras.evaluations {
        Some(evaluations) => evaluations,
        None => crate::routes::monitor_evaluations::Evaluations::new(Arc::new(
            crate::store::evaluations::MemoryEvaluationStore::for_cases(&case.stored)?,
        )),
    };
    let app = App::new(AppParts {
        store: store.clone(),
        clock: clock.clone(),
        signing_secret: case_signing_secret(),
        verify_only: Vec::new(),
        config: ApiConfig {
            installation_id: INSTALLATION.into(),
            ..ApiConfig::default()
        },
    })
    .with_monitoring(monitoring)
    .with_evaluations(evaluations)
    .with_telemetry(telemetry)
    // Configurations are built when a step says so, never in the background.
    .with_observations(extras.observations.unwrap_or_else(|| {
        Observations::new(
            Arc::new(MemoryObservations::new(Arc::new(TickingClock::new(
                clock.clone(),
            )))),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        )
    }));
    let app = match extras.group_tests {
        Some(group_tests) => app.with_group_tests(group_tests),
        None => app,
    };
    let app = match extras.receivers {
        Some(receivers) => app.with_receivers(receivers),
        None => app,
    };
    let app = match extras.monitor_catalog {
        Some(catalog) => app.with_monitor_catalog(catalog),
        None => app,
    };
    let router = router(InstallationKeys::new(app.clone()), Limits::default());
    let mut answers: Vec<Option<Value>> = Vec::new();
    for (index, step) in case.steps.iter().enumerate() {
        if step.build {
            app.observations()
                .ok_or("the case's Observations are not configured")?
                .builder()
                .drain()
                .await;
        }
        if let Some(seconds) = step.advance {
            clock.advance(chrono::Duration::seconds(seconds));
        }
        let Some(request) = &step.request else {
            answers.push(None);
            continue;
        };
        let authorization = match &step.credential {
            Some(credential) => credential_header(credential, &store, now).await?,
            None => authorization.clone(),
        };
        let answer = send(&router, &fill_request(request, &answers)?, authorization).await?;
        if let Some(status) = step.status {
            if answer.status != status {
                return Err(format!(
                    "step {index}: expected status {status}, got {} {}",
                    answer.status,
                    String::from_utf8_lossy(&answer.body)
                ));
            }
        }
        answers.push(answer.json());
    }
    send(
        &router,
        &fill_request(&case.request, &answers)?,
        authorization,
    )
    .await
}

/// `{N:/pointer}` in text: step N's answer at that pointer.
fn fill_text(text: &str, answers: &[Option<Value>]) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(length) = rest[start..].find('}') else {
            break;
        };
        let inner = &rest[start + 1..start + length];
        let Some((index, pointer)) = inner.split_once(':').filter(|(index, pointer)| {
            !index.is_empty()
                && index.bytes().all(|b| b.is_ascii_digit())
                && pointer.starts_with('/')
        }) else {
            out.push_str(&rest[..start + 1]);
            rest = &rest[start + 1..];
            continue;
        };
        let index: usize = index.parse().map_err(|_| format!("{inner}: not a step"))?;
        let value = answers
            .get(index)
            .and_then(Option::as_ref)
            .and_then(|answer| answer.pointer(pointer))
            .ok_or_else(|| format!("{{{inner}}}: step {index} has no value there"))?;
        out.push_str(&rest[..start]);
        match value {
            Value::String(text) => out.push_str(text),
            other => out.push_str(&other.to_string()),
        }
        rest = &rest[start + length + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn fill_json(value: &Value, answers: &[Option<Value>]) -> Result<Value, String> {
    Ok(match value {
        Value::String(text) => Value::String(fill_text(text, answers)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| fill_json(item, answers))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| Ok((key.clone(), fill_json(value, answers)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

fn fill_request(request: &CaseRequest, answers: &[Option<Value>]) -> Result<CaseRequest, String> {
    Ok(CaseRequest {
        method: request.method.clone(),
        path: fill_text(&request.path, answers)?,
        query: request
            .query
            .as_deref()
            .map(|query| fill_text(query, answers))
            .transpose()?,
        headers: request
            .headers
            .iter()
            .map(|(name, value)| Ok((name.clone(), fill_text(value, answers)?)))
            .collect::<Result<_, String>>()?,
        json: request
            .json
            .as_ref()
            .map(|json| fill_json(json, answers))
            .transpose()?,
        body: request.body.clone(),
    })
}

/// Send one request to the server, with its headers, as the holder of `authorization` would.
pub async fn send(
    router: &Router,
    request: &CaseRequest,
    authorization: Option<String>,
) -> Result<Answer, String> {
    let uri = match &request.query {
        Some(query) => format!("{}?{query}", request.path),
        None => request.path.clone(),
    };
    let mut builder = Request::builder()
        .method(request.method.as_str())
        .uri(uri)
        .header("host", "testserver");
    if let Some(authorization) = authorization {
        builder = builder.header("authorization", authorization);
    }
    let mut has_content_type = false;
    for (name, value) in &request.headers {
        has_content_type |= name.eq_ignore_ascii_case("content-type");
        builder = builder.header(name.as_str(), value.as_str());
    }
    let body = match (&request.json, &request.body) {
        (Some(json), _) => {
            if !has_content_type {
                builder = builder.header("content-type", "application/json");
            }
            Body::from(serde_json::to_vec(json).map_err(|e| e.to_string())?)
        }
        (None, Some(text)) => Body::from(text.clone()),
        (None, None) => Body::empty(),
    };
    let request = builder.body(body).map_err(|e| e.to_string())?;
    let response = router
        .clone()
        .oneshot(request)
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes()
        .to_vec();
    Ok(Answer {
        status,
        headers,
        body,
    })
}

/// `GET` `path`, with its query if it has one, as the holder of `authorization` would.
pub async fn get(router: &Router, path: &str, authorization: &str) -> Result<Answer, String> {
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (path.to_owned(), None),
    };
    let request = CaseRequest {
        method: "GET".into(),
        path,
        query,
        headers: BTreeMap::new(),
        json: None,
        body: None,
    };
    send(router, &request, Some(authorization.to_owned())).await
}

/// `method` `path` with `json` as its body, as the holder of `authorization` would send it.
pub async fn send_json(
    router: &Router,
    method: &str,
    path: &str,
    json: Value,
    authorization: &str,
) -> Result<Answer, String> {
    let request = CaseRequest {
        method: method.into(),
        path: path.into(),
        query: None,
        headers: BTreeMap::new(),
        json: Some(json),
        body: None,
    };
    send(router, &request, Some(authorization.to_owned())).await
}

/// Whether a value has a matcher's form.
fn has_form(form: &str, value: &Value) -> bool {
    if form == "integer" {
        return value.is_i64() || value.is_u64();
    }
    let Some(text) = value.as_str() else {
        return false;
    };
    match form {
        "uuid" => uuid::Uuid::parse_str(text).is_ok_and(|id| id.hyphenated().to_string() == text),
        "datetime" => {
            crate::time::parse_datetime_text(text).is_ok_and(|at| format_datetime(&at) == text)
        }
        "isoformat" => crate::time::parse_datetime_text(text)
            .is_ok_and(|at| crate::store::monitoring::python_isoformat(at) == text),
        "string" => true,
        _ => match form.split_once(':') {
            Some(("secret", "sk-")) => text.starts_with("sk-") && text.len() == 46,
            Some(("secret", "sk-v1.")) => crate::auth::signing::parse_api(text).is_some(),
            Some(("secret", "pk-v2.")) => crate::auth::signing::parse(text).is_some(),
            Some(("prefix", start)) => {
                text.starts_with(start)
                    && text.chars().count()
                        == if matches!(start, "pk-v2." | "sk-v1.") {
                            10
                        } else {
                            8
                        }
            }
            _ => false,
        },
    }
}

/// The parts of a matcher's pointer. JSON pointer escapes: `~1` is `/` and `~0` is `~`, decoded in
/// that order. `*` is every item.
fn pointer_parts(pointer: &str) -> Vec<String> {
    pointer
        .split('/')
        .skip(1)
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// Replace the values at `pointer` (with `*` for every item of a list) with `<form>`, after
/// checking each has the form. Returns what did not.
fn apply_matcher(value: &mut Value, pointer: &str, form: &str) -> Vec<String> {
    fn walk(value: &mut Value, parts: &[&str], at: String, form: &str, problems: &mut Vec<String>) {
        let Some((first, rest)) = parts.split_first() else {
            if has_form(form, value) {
                *value = Value::String(format!("<{form}>"));
            } else {
                problems.push(format!("{at}: {value} is not a {form}"));
            }
            return;
        };
        match (first, value) {
            (&"*", Value::Array(items)) => {
                for (index, item) in items.iter_mut().enumerate() {
                    walk(item, rest, format!("{at}/{index}"), form, problems);
                }
            }
            (key, Value::Object(object)) => match object.get_mut(*key) {
                Some(child) => walk(child, rest, format!("{at}/{key}"), form, problems),
                None => problems.push(format!("{at}/{key}: is missing")),
            },
            (key, Value::Array(items)) => {
                match key.parse::<usize>().ok().and_then(|i| items.get_mut(i)) {
                    Some(child) => walk(child, rest, format!("{at}/{key}"), form, problems),
                    None => problems.push(format!("{at}/{key}: is missing")),
                }
            }
            (key, _) => problems.push(format!("{at}/{key}: is missing")),
        }
    }
    let parts = pointer_parts(pointer);
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let mut problems = Vec::new();
    walk(value, &parts, String::new(), form, &mut problems);
    problems
}

/// Put back what `recorded` holds at a matcher's place, where masking changed it in `masked`.
fn keep_placeholder(masked: &mut Value, recorded: &Value, parts: &[String]) {
    let Some((first, rest)) = parts.split_first() else {
        *masked = recorded.clone();
        return;
    };
    match (masked, recorded) {
        (Value::Array(items), Value::Array(from)) => {
            for (index, (item, from)) in items.iter_mut().zip(from).enumerate() {
                if first == "*" || first.parse() == Ok(index) {
                    keep_placeholder(item, from, rest);
                }
            }
        }
        (Value::Object(object), Value::Object(from)) => {
            if let (Some(item), Some(from)) = (object.get_mut(first), from.get(first)) {
                keep_placeholder(item, from, rest);
            }
        }
        _ => {}
    }
}

/// Where two JSON values first differ.
fn first_difference(expected: &Value, actual: &Value, at: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for key in e.keys().chain(a.keys()) {
                let here = format!("{at}/{key}");
                match (e.get(key), a.get(key)) {
                    (Some(ev), Some(av)) => {
                        if let Some(found) = first_difference(ev, av, &here) {
                            return Some(found);
                        }
                    }
                    (Some(ev), None) => return Some(format!("{here}: expected {ev}, missing")),
                    (None, Some(av)) => return Some(format!("{here}: not expected, got {av}")),
                    (None, None) => {}
                }
            }
            None
        }
        (Value::Array(e), Value::Array(a)) if e.len() == a.len() => e
            .iter()
            .zip(a)
            .enumerate()
            .find_map(|(index, (ev, av))| first_difference(ev, av, &format!("{at}/{index}"))),
        _ if expected == actual => None,
        _ => Some(format!(
            "{}: expected {expected}, got {actual}",
            if at.is_empty() { "/" } else { at }
        )),
    }
}

/// A place where this server knowingly answers otherwise than the recording of a case: the text the
/// recording holds in strings of the answer's body, and the text this server gives there instead.
#[derive(Debug, Clone, Copy)]
pub struct KnownDifference {
    /// The case's route and name.
    pub route: &'static str,
    pub case: &'static str,
    /// JSON pointers to the strings of the recorded body that hold `recorded`.
    pub at: &'static [&'static str],
    pub recorded: &'static str,
    pub here: &'static str,
}

/// Every known difference: none today.
pub const KNOWN_DIFFERENCES: &[KnownDifference] = &[];

/// What a recorded case expects once the differences this server makes on purpose are applied,
/// and the known differences its recording no longer holds. A recorded 422 is compared after
/// [`crate::validation::mask_secrets_in_body`]: this server never repeats a secret, where the
/// recording may. A place with a matcher keeps its placeholder, since the matcher has already
/// checked and hidden the answer's value there. A case named in `known` is compared with this
/// server's text in place of the recorded one, and exactly as recorded everywhere else. A written
/// case is compared as written.
fn intended(case: &Case, expected: &Value, known: &[KnownDifference]) -> (Value, Vec<String>) {
    let mut expected = expected.clone();
    let mut problems = Vec::new();
    if case.source != "recorded" {
        return (expected, problems);
    }
    if case.response.status == 422 {
        let recorded = expected.clone();
        crate::validation::mask_secrets_in_body(&mut expected);
        for pointer in case.matchers.keys() {
            keep_placeholder(&mut expected, &recorded, &pointer_parts(pointer));
        }
    }
    let known = known
        .iter()
        .filter(|known| known.route == case.route && known.case == case.name);
    for known in known {
        for pointer in known.at {
            match expected.pointer_mut(pointer) {
                Some(Value::String(text)) if text.contains(known.recorded) => {
                    *text = text.replacen(known.recorded, known.here, 1);
                }
                other => problems.push(format!(
                    "known difference at {pointer}: the recording holds {}, without {:?}",
                    other.map_or_else(|| "nothing".to_string(), |value| value.to_string()),
                    known.recorded
                )),
            }
        }
    }
    (expected, problems)
}

/// Every way `answer` departs from what the case expects. Empty when it conforms.
pub fn compare(case: &Case, answer: &Answer) -> Vec<String> {
    let mut problems = Vec::new();
    if answer.status != case.response.status {
        problems.push(format!(
            "status: expected {}, got {}",
            case.response.status, answer.status
        ));
    }
    for (name, expected) in &case.response.headers {
        let actual = answer.headers.get(name.as_str()).map(HeaderValue::to_str);
        match actual {
            Some(Ok(actual)) if actual == expected => {}
            other => problems.push(format!(
                "header {name}: expected {expected:?}, got {other:?}"
            )),
        }
    }
    match (&case.response.json, &case.response.body) {
        (Some(expected), _) => match answer.json() {
            Some(mut actual) => {
                for (pointer, form) in &case.matchers {
                    problems.extend(apply_matcher(&mut actual, pointer, form));
                }
                let (expected, unapplied) = intended(case, expected, KNOWN_DIFFERENCES);
                problems.extend(unapplied);
                if let Some(difference) = first_difference(&expected, &actual, "") {
                    problems.push(format!("body {difference}"));
                }
            }
            None => problems.push(format!(
                "body: expected JSON, got {:?}",
                String::from_utf8_lossy(&answer.body)
            )),
        },
        (None, Some(expected)) => {
            if answer.body != expected.as_bytes() {
                problems.push(format!(
                    "body: expected {expected:?}, got {:?}",
                    String::from_utf8_lossy(&answer.body)
                ));
            }
        }
        (None, None) => {}
    }
    problems
}

/// Run one case: `Ok` when the server answers as the reference says.
pub async fn run_case(case: &Case) -> Result<(), String> {
    run_case_in(case, Extras::default()).await
}

/// [`run_case`], with `extras`.
pub async fn run_case_in(case: &Case, extras: Extras) -> Result<(), String> {
    let answer = answer_in(case, extras)
        .await
        .map_err(|problem| format!("{} ({}): {problem}", case.name, case.route))?;
    let problems = compare(case, &answer);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} ({}):\n  {}\n  answer: {} {}",
            case.name,
            case.route,
            problems.join("\n  "),
            answer.status,
            String::from_utf8_lossy(&answer.body)
        ))
    }
}

/// A clock that reads the case's clock and is a microsecond further each time it is read.
struct TickingClock {
    case: Arc<FixedClock>,
    reads: std::sync::atomic::AtomicI64,
}

impl TickingClock {
    fn new(case: Arc<FixedClock>) -> Self {
        Self {
            case,
            reads: std::sync::atomic::AtomicI64::new(0),
        }
    }
}

impl crate::time::Clock for TickingClock {
    fn now(&self) -> DateTime<Utc> {
        let reads = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        crate::time::Clock::now(self.case.as_ref()) + chrono::Duration::microseconds(reads)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matchers_check_the_form_then_hide_the_value() {
        let mut value = json!({"id": "6f1c2a3e-1b2c-4d5e-8f90-0123456789ab", "grants": [{"at": "2026-12-03T00:00:00Z"}]});
        assert!(apply_matcher(&mut value, "/id", "uuid").is_empty());
        assert!(apply_matcher(&mut value, "/grants/*/at", "datetime").is_empty());
        assert_eq!(
            value,
            json!({"id": "<uuid>", "grants": [{"at": "<datetime>"}]})
        );
        assert_eq!(
            apply_matcher(&mut json!({"id": "x"}), "/id", "uuid").len(),
            1
        );
        assert_eq!(apply_matcher(&mut json!({}), "/id", "uuid").len(), 1);
        let mut named = json!({"a/b": {"c~d": "2026-12-03T00:00:00Z"}});
        assert!(apply_matcher(&mut named, "/a~1b/c~0d", "datetime").is_empty());
        assert_eq!(named, json!({"a/b": {"c~d": "<datetime>"}}));
        // Python's isoformat() and this server's own format are different forms.
        let mut stamped = json!({"at": "2026-12-03T00:00:00.120000+00:00"});
        assert!(apply_matcher(&mut stamped, "/at", "isoformat").is_empty());
        assert_eq!(stamped, json!({"at": "<isoformat>"}));
        assert_eq!(
            apply_matcher(
                &mut json!({"at": "2026-12-03T00:00:00Z"}),
                "/at",
                "isoformat"
            )
            .len(),
            1
        );
        assert_eq!(
            apply_matcher(
                &mut json!({"at": "2026-12-03T00:00:00+00:00"}),
                "/at",
                "datetime"
            )
            .len(),
            1
        );
    }

    #[test]
    fn a_known_difference_replaces_its_recorded_text_and_must_still_be_recorded() {
        let case: Case = serde_json::from_value(json!({"name": "refuses", "route": "GET /api/x",
            "source": "recorded", "credential": "none", "request": {"method": "GET", "path": "/api/x"},
            "response": {"status": 409, "json": {"detail": {"message": "Old words, kept."}}}}))
        .unwrap();
        let expected = case.response.json.clone().unwrap();
        let known = |recorded| KnownDifference {
            route: "GET /api/x",
            case: "refuses",
            at: &["/detail/message"],
            recorded,
            here: "New words",
        };
        let (applied, problems) = intended(&case, &expected, &[known("Old words")]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(applied, json!({"detail": {"message": "New words, kept."}}));
        let (unchanged, problems) = intended(&case, &expected, &[known("Gone words")]);
        assert_eq!(unchanged, expected);
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    #[test]
    fn the_first_difference_names_where_it_is() {
        let difference = first_difference(
            &json!({"a": [1, {"b": 2}]}),
            &json!({"a": [1, {"b": 3}]}),
            "",
        );
        assert_eq!(difference.as_deref(), Some("/a/1/b: expected 2, got 3"));
        assert!(first_difference(&json!({"a": 1, "b": 2}), &json!({"b": 2, "a": 1}), "").is_none());
    }
}
