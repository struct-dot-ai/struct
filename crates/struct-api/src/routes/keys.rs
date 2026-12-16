//! Ingest keys and API keys: create, list, revoke, and the service and environment pairs a key may
//! read Observation configuration for.
//!
//! Only the administrator key calls these routes. A key's secret is in the answer that creates it,
//! once; lists carry what identifies a key, never the key.

use axum::response::Response;
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::Serialize;
use serde_json::Value;

use crate::auth::{keys as key_text, signing, Caller, KeyKind, Scope};
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::{AddGrant, GrantRecord, KeyQuery, KeyRecord, Pair, RemoveGrant};
use crate::time::{serialize_datetime, serialize_optional_datetime};
use crate::validation::{self as v, Issues, Path};
use crate::{ApiKeyIssuance, App};

const INGEST_KEY_NOT_FOUND: &str = "Ingest key not found";
const API_KEY_NOT_FOUND: &str = "API key not found";
const GRANT_NOT_FOUND: &str = "Grant not found";
const INGEST_KEY_TAKES_NO_PAIRS: &str = "This ingest key was created without service and environment pairs, so \
    it takes none: it reads every service and environment. To limit a key to some pairs, create an ingest key \
    with them.";
const OBSERVATIONS_READ_SCOPE_REQUIRED: &str =
    "This key cannot read configured observations. Create a key with the observations:read scope.";

// ── Answers ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GrantView {
    service_name: String,
    environment: String,
    id: String,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
}

impl From<&GrantRecord> for GrantView {
    fn from(grant: &GrantRecord) -> Self {
        Self {
            service_name: grant.pair.service_name.clone(),
            environment: grant.pair.environment.clone(),
            id: grant.id.clone(),
            created_at: grant.created_at,
        }
    }
}

/// An ingest key or an API key, as lists and creation answers show it. The fields, and their
/// order, are the hosted API's.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyView {
    id: String,
    name: String,
    description: Option<String>,
    prefix: String,
    token_type: &'static str,
    #[serde(serialize_with = "serialize_optional_datetime")]
    expires_at: Option<DateTime<Utc>>,
    created_by: String,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<Vec<&'static str>>,
    observation_reads: &'static str,
    observation_grants: Vec<GrantView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

impl KeyView {
    fn new(view: KeyKind, key: &KeyRecord, grants: &[GrantRecord], token: Option<String>) -> Self {
        // The ingest endpoints keep their response shape even for new API keys. The unified
        // list exposes the actual kind so a client knows which by-id routes can manage a key.
        let ingest = view == KeyKind::Ingest;
        let kind = if ingest { KeyKind::Ingest } else { key.kind };
        Self {
            id: key.id.clone(),
            name: key.name.clone(),
            description: key.description.clone(),
            prefix: key.prefix.clone(),
            token_type: kind.token_type(),
            expires_at: key.expires_at,
            created_by: key.created_by.clone(),
            created_at: key.created_at,
            updated_at: key.updated_at,
            scopes: (!ingest).then(|| {
                key.effective_scopes()
                    .iter()
                    .map(|scope| scope.as_str())
                    .collect()
            }),
            observation_reads: observation_reads(key),
            observation_grants: grants.iter().map(GrantView::from).collect(),
            token,
        }
    }
}

/// Which Observation configuration a key reads, even after its last grant is removed.
fn observation_reads(key: &KeyRecord) -> &'static str {
    if key.reads_every_pair() {
        "every_pair"
    } else if key.reads_granted_pairs() {
        "granted_pairs"
    } else {
        "none"
    }
}

/// The hosted API's page of results. Its `pagination` fields are snake_case, unlike the rest.
#[derive(Serialize)]
struct Page<T> {
    data: Vec<T>,
    pagination: PaginationMeta,
}

#[derive(Serialize)]
struct PaginationMeta {
    page: i64,
    limit: i64,
    total_items: u64,
    total_pages: u64,
    has_next: bool,
    has_previous: bool,
}

impl PaginationMeta {
    fn new(page: i64, limit: i64, total_items: u64) -> Self {
        let total_pages = total_items.div_ceil(limit.max(1) as u64);
        Self {
            page,
            limit,
            total_items,
            total_pages,
            has_next: (page as i128) < total_pages as i128 - 1,
            has_previous: page > 0,
        }
    }
}

#[derive(Serialize)]
struct Deleted {
    deleted: bool,
}

// ── Requests ──

struct CreateKey {
    name: String,
    description: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    scopes: Vec<Scope>,
    read_all: bool,
    grants: Vec<Pair>,
}

/// A service and environment pair, checked as the hosted API checks one.
fn pair(issues: &mut Issues, at: &Path, value: &Value) -> Option<Pair> {
    v::object(issues, at, value)?;
    let mut text = |alias: &str, name: &str| {
        let (here, field) = v::required(issues, at, value, alias, name)?;
        let text = v::string(issues, &here, field, Some(1), Some(255))?;
        if v::exact_printable(&text) {
            Some(text)
        } else {
            issues.value_error(
                &here,
                "must have no surrounding spaces or control characters",
                field.clone(),
            );
            None
        }
    };
    let service_name = text("serviceName", "service_name");
    let environment = text("environment", "environment");
    Some(Pair {
        service_name: service_name?,
        environment: environment?,
    })
}

/// The body of `POST /ingest-keys/` or `POST /api-keys/`, with the hosted API's checks in its order.
fn create_key(
    body: Option<&Value>,
    kind: KeyKind,
    now: DateTime<Utc>,
) -> Result<CreateKey, ApiError> {
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(body) = body else {
        issues.missing(&root, Value::Null);
        return Err(ApiError::validation(issues.into_vec()));
    };
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(ApiError::validation(issues.into_vec()));
    };
    let name = v::required(&mut issues, &root, body, "name", "name")
        .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), Some(255)));
    let description = match v::field(object, "description", "description") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            v::string(&mut issues, &root.key(key), value, None, Some(1000)).map(Some)
        }
    };
    let expires_at = match v::field(object, "expiresAt", "expires_at") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            let here = root.key(key);
            v::datetime(&mut issues, &here, value).and_then(|at| {
                if at <= now {
                    issues.value_error(&here, "expiresAt must be in the future", value.clone());
                    None
                } else {
                    Some(Some(at))
                }
            })
        }
    };
    let scopes = if kind == KeyKind::Api {
        match v::field(object, "scopes", "scopes") {
            None => Some(vec![Scope::DeploymentsWrite]),
            Some((key, value)) => {
                let here = root.key(key);
                v::list(&mut issues, &here, value, None).and_then(|items| {
                    let names = super::scope_names();
                    let before = issues.len();
                    let mut scopes = Vec::new();
                    for (index, item) in items.iter().enumerate() {
                        if issues.is_full() {
                            break;
                        }
                        if let Some(name) = v::one_of(&mut issues, &here.index(index), item, &names)
                        {
                            scopes.extend(Scope::parse(&name));
                        }
                    }
                    (issues.len() == before
                        && v::list_min_length(&mut issues, &here, value, scopes.len(), 1))
                    .then_some(scopes)
                })
            }
        }
    } else {
        Some(Vec::new())
    };
    let mode = match v::field(object, "observationReads", "observation_reads") {
        Some((key, value)) if kind == KeyKind::Api && !value.is_null() => v::one_of(
            &mut issues,
            &root.key(key),
            value,
            &["every_pair", "granted_pairs", "none"],
        ),
        _ => None,
    };
    let grants = match v::field(object, "observationGrants", "observation_grants") {
        None => Some(Vec::new()),
        Some((key, value)) => {
            let here = root.key(key);
            v::list(&mut issues, &here, value, Some(100)).and_then(|items| {
                let before = issues.len();
                let mut pairs = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    if issues.is_full() {
                        break;
                    }
                    pairs.extend(pair(&mut issues, &here.index(index), item));
                }
                (issues.len() == before).then_some(pairs)
            })
        }
    };
    issues.finish()?;
    let (Some(name), Some(description), Some(expires_at), Some(scopes), Some(grants)) =
        (name, description, expires_at, scopes, grants)
    else {
        return Err(ApiError::internal());
    };
    // The checks of the whole body, once every field is valid, in the hosted API's order.
    let mut issues = Issues::new();
    let distinct_scopes = scopes
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        == scopes.len();
    let distinct_pairs = grants
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        == grants.len();
    let reads = scopes.contains(&Scope::ObservationsRead);
    let mode_matches = match mode.as_deref() {
        Some("every_pair") => reads && grants.is_empty(),
        Some("granted_pairs") => reads && !grants.is_empty(),
        Some("none") => !reads && grants.is_empty(),
        _ => true,
    };
    if kind == KeyKind::Api && !distinct_scopes {
        issues.value_error(&root, "scopes must not repeat", body.clone());
    } else if !distinct_pairs {
        issues.value_error(
            &root,
            "observationGrants must not repeat a pair",
            body.clone(),
        );
    } else if !mode_matches {
        issues.value_error(
            &root,
            "observationReads must match the observations:read scope and observationGrants",
            body.clone(),
        );
    } else if kind == KeyKind::Api && mode.is_none() && reads == grants.is_empty() {
        issues.value_error(
            &root,
            "observations:read needs at least one observation grant, and grants need that scope",
            body.clone(),
        );
    } else if kind == KeyKind::Api
        && scopes.iter().any(|scope| Scope::RUNTIME.contains(scope))
        && scopes
            .iter()
            .any(|scope| Scope::OPENING_ROUTES.contains(scope))
    {
        issues.value_error(
            &root,
            "runtime SDK scopes (telemetry:write, observations:read) cannot be combined with automation scopes; create separate keys instead",
            body.clone(),
        );
    }
    issues.finish()?;
    Ok(CreateKey {
        name,
        description,
        expires_at,
        scopes,
        read_all: mode.as_deref() == Some("every_pair"),
        grants,
    })
}

/// The body of a grant request: one pair.
fn grant_body(body: Option<&Value>) -> Result<Pair, ApiError> {
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(body) = body else {
        issues.missing(&root, Value::Null);
        return Err(ApiError::validation(issues.into_vec()));
    };
    let pair = pair(&mut issues, &root, body);
    issues.finish()?;
    pair.ok_or_else(ApiError::internal)
}

struct ListQuery {
    active_only: bool,
    include_ingest: bool,
    scope: Option<Scope>,
    page: i64,
    limit: i64,
}

/// The list routes' query, in the order the hosted API declares it.
fn list_query(query: Option<&str>, kind: KeyKind) -> Result<ListQuery, ApiError> {
    let values = v::query_values(query);
    let mut issues = Issues::new();
    let active_only = v::query_bool(&mut issues, "active_only", &values, true);
    let scope = if kind == KeyKind::Api {
        v::query_one_of(&mut issues, "scope", &values, &super::scope_names())
            .and_then(|name| Scope::parse(&name))
    } else {
        None
    };
    let include_ingest =
        kind == KeyKind::Api && v::query_bool(&mut issues, "include_ingest", &values, false);
    let page = v::query_int(&mut issues, "page", &values, 0, Some(0), None);
    let limit = v::query_int(&mut issues, "limit", &values, 20, Some(1), Some(100));
    issues.finish()?;
    Ok(ListQuery {
        active_only,
        include_ingest,
        scope,
        page,
        limit,
    })
}

fn store_failed(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "a key store write or read failed");
    ApiError::internal()
}

fn ok<T: Serialize>(body: &T) -> Result<Response, ApiError> {
    Ok(json_response(StatusCode::OK, body))
}

// ── Handlers ──

fn issuance_unavailable() -> ApiError {
    ApiError::typed(
        StatusCode::SERVICE_UNAVAILABLE,
        "api_key_issuance_unavailable",
        "Struct cannot create API keys right now. Existing keys keep working.",
    )
}

/// The storage kind, one-time secret and signing id. Both routes use the same issuer.
fn issue(
    app: &App,
    view: KeyKind,
    read_all: bool,
) -> Result<(KeyKind, String, Option<String>), ApiError> {
    match app.config().api_key_issuance {
        ApiKeyIssuance::Paused => Err(issuance_unavailable()),
        ApiKeyIssuance::Signed => {
            let signer = app.signing_secret();
            if !signing::is_key_id(&signer.key_id) {
                return Err(issuance_unavailable());
            }
            let key = signer
                .mint_api(&app.config().installation_id, None)
                .map_err(|_| {
                    ApiError::text(
                        StatusCode::BAD_REQUEST,
                        "This installation id cannot be written into an API key",
                    )
                })?;
            Ok((KeyKind::Api, key, Some(signer.key_id.clone())))
        }
        ApiKeyIssuance::Legacy if view == KeyKind::Ingest => {
            let signer = app.signing_secret();
            let key = signer.mint(&app.config().installation_id, None).map_err(|error| {
                tracing::error!(%error, "could not sign an ingest key");
                ApiError::typed(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "ingest_key_signing_not_configured",
                    "Struct cannot create ingest keys right now: its installation id cannot be written into a key. \
                     Existing keys keep working.",
                )
            })?;
            Ok((KeyKind::Ingest, key, Some(signer.key_id.clone())))
        }
        ApiKeyIssuance::Legacy if read_all => Err(issuance_unavailable()),
        ApiKeyIssuance::Legacy => Ok((KeyKind::Api, key_text::new_api_key(), None)),
    }
}

async fn create(ctx: Ctx, kind: KeyKind) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let app = ctx.app.clone();
    let now = app.clock().now();
    let input = create_key(ctx.body.as_ref(), kind, now)?;
    let (stored_kind, secret, signing_key_id) = issue(&app, kind, input.read_all)?;
    let issued_as_ingest = kind == KeyKind::Ingest && stored_kind == KeyKind::Api;
    let actor = caller.actor();
    let record = KeyRecord {
        id: uuid::Uuid::new_v4().to_string(),
        kind: stored_kind,
        name: input.name,
        description: input.description,
        prefix: key_text::display_prefix(&secret),
        key_hash: key_text::key_hash(&secret),
        scopes: if issued_as_ingest {
            Scope::RUNTIME.to_vec()
        } else {
            input.scopes
        },
        signing_key_id,
        reads_granted_pairs_only: stored_kind == KeyKind::Ingest && !input.grants.is_empty(),
        observation_reads_all: input.read_all || (issued_as_ingest && input.grants.is_empty()),
        issued_as_ingest,
        expires_at: input.expires_at,
        created_by: actor.clone(),
        created_at: now,
        updated_at: now,
    };
    let grants: Vec<GrantRecord> = input
        .grants
        .into_iter()
        .map(|pair| GrantRecord {
            id: uuid::Uuid::new_v4().to_string(),
            key_id: record.id.clone(),
            pair,
            created_by: actor.clone(),
            created_at: now,
            updated_at: now,
        })
        .collect();
    app.store()
        .insert_key(record.clone(), grants.clone())
        .await
        .map_err(store_failed)?;
    record_change(&caller, "create", kind, &record.id, None);
    ok(&KeyView::new(kind, &record, &grants, Some(secret)))
}

async fn list(ctx: Ctx, kind: KeyKind) -> Result<Response, ApiError> {
    let query = list_query(ctx.query.as_deref(), kind)?;
    let app = &ctx.app;
    let page = app
        .store()
        .list_keys(&KeyQuery {
            kind,
            include_ingest: query.include_ingest,
            active_only: query.active_only,
            scope: query.scope,
            now: app.clock().now(),
            offset: (query.page as u64).saturating_mul(query.limit as u64),
            limit: query.limit as u64,
        })
        .await
        .map_err(store_failed)?;
    let data: Vec<KeyView> = page
        .keys
        .iter()
        .map(|(key, grants)| KeyView::new(kind, key, grants, None))
        .collect();
    ok(&Page {
        data,
        pagination: PaginationMeta::new(query.page, query.limit, page.total),
    })
}

async fn revoke(ctx: Ctx, kind: KeyKind) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let key_id = ctx.param("key_id");
    let deleted = ctx
        .app
        .store()
        .delete_key(kind, key_id)
        .await
        .map_err(store_failed)?;
    if !deleted {
        return Err(ApiError::text(StatusCode::NOT_FOUND, not_found(kind)));
    }
    record_change(&caller, "revoke", kind, key_id, None);
    ok(&Deleted { deleted: true })
}

async fn add_grant(ctx: Ctx, kind: KeyKind) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let pair = grant_body(ctx.body.as_ref())?;
    let key_id = ctx.param("key_id").to_owned();
    let now = ctx.app.clock().now();
    let candidate = GrantRecord {
        id: uuid::Uuid::new_v4().to_string(),
        key_id: key_id.clone(),
        pair: pair.clone(),
        created_by: caller.actor(),
        created_at: now,
        updated_at: now,
    };
    match ctx
        .app
        .store()
        .add_grant(kind, &key_id, candidate, now)
        .await
        .map_err(store_failed)?
    {
        AddGrant::Granted(grant) => {
            record_change(&caller, "add_observation_grant", kind, &key_id, Some(&pair));
            ok(&GrantView::from(&grant))
        }
        AddGrant::KeyNotFound => Err(ApiError::text(StatusCode::NOT_FOUND, not_found(kind))),
        AddGrant::TakesNoPairs => Err(takes_no_pairs(kind)),
        AddGrant::LacksObservationsRead => Err(ApiError::typed(
            StatusCode::CONFLICT,
            "observations_read_scope_required",
            OBSERVATIONS_READ_SCOPE_REQUIRED,
        )),
    }
}

async fn remove_grant(ctx: Ctx, kind: KeyKind) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let key_id = ctx.param("key_id");
    let grant_id = ctx.param("grant_id");
    match ctx
        .app
        .store()
        .remove_grant(kind, key_id, grant_id)
        .await
        .map_err(store_failed)?
    {
        RemoveGrant::Removed(pair) => {
            record_change(
                &caller,
                "remove_observation_grant",
                kind,
                key_id,
                Some(&pair),
            );
            ok(&Deleted { deleted: true })
        }
        RemoveGrant::NotFound => Err(ApiError::text(StatusCode::NOT_FOUND, GRANT_NOT_FOUND)),
        RemoveGrant::TakesNoPairs => Err(takes_no_pairs(kind)),
    }
}

fn takes_no_pairs(kind: KeyKind) -> ApiError {
    if kind == KeyKind::Ingest {
        ApiError::typed(
            StatusCode::CONFLICT,
            "ingest_key_takes_no_pairs",
            INGEST_KEY_TAKES_NO_PAIRS,
        )
    } else {
        ApiError::typed(
            StatusCode::CONFLICT,
            "api_key_reads_every_pair",
            "This key reads every service and environment. Create a key with selected pairs to limit its access.",
        )
    }
}

fn not_found(kind: KeyKind) -> &'static str {
    if kind == KeyKind::Ingest {
        INGEST_KEY_NOT_FOUND
    } else {
        API_KEY_NOT_FOUND
    }
}

/// One log event per change to what lets something into Struct, as the hosted API records one.
fn record_change(caller: &Caller, action: &str, kind: KeyKind, key_id: &str, pair: Option<&Pair>) {
    tracing::info!(
        target: "struct_api::audit",
        action,
        key_type = kind.token_type(),
        key_id,
        actor = %caller.actor(),
        service_name = pair.map(|p| p.service_name.as_str()),
        environment = pair.map(|p| p.environment.as_str()),
        "key change"
    );
}

pub(crate) fn create_ingest_key(ctx: Ctx) -> HandlerFuture {
    Box::pin(create(ctx, KeyKind::Ingest))
}

pub(crate) fn list_ingest_keys(ctx: Ctx) -> HandlerFuture {
    Box::pin(list(ctx, KeyKind::Ingest))
}

pub(crate) fn revoke_ingest_key(ctx: Ctx) -> HandlerFuture {
    Box::pin(revoke(ctx, KeyKind::Ingest))
}

pub(crate) fn add_ingest_key_grant(ctx: Ctx) -> HandlerFuture {
    Box::pin(add_grant(ctx, KeyKind::Ingest))
}

pub(crate) fn remove_ingest_key_grant(ctx: Ctx) -> HandlerFuture {
    Box::pin(remove_grant(ctx, KeyKind::Ingest))
}

pub(crate) fn create_api_key(ctx: Ctx) -> HandlerFuture {
    Box::pin(create(ctx, KeyKind::Api))
}

pub(crate) fn list_api_keys(ctx: Ctx) -> HandlerFuture {
    Box::pin(list(ctx, KeyKind::Api))
}

pub(crate) fn revoke_api_key(ctx: Ctx) -> HandlerFuture {
    Box::pin(revoke(ctx, KeyKind::Api))
}

pub(crate) fn add_api_key_grant(ctx: Ctx) -> HandlerFuture {
    Box::pin(add_grant(ctx, KeyKind::Api))
}

pub(crate) fn remove_api_key_grant(ctx: Ctx) -> HandlerFuture {
    Box::pin(remove_grant(ctx, KeyKind::Api))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_explicit_read_mode_must_agree_with_scope_and_pairs() {
        for mode in ["none", "granted_pairs", "every_pair"] {
            for reads in [false, true] {
                for granted in [false, true] {
                    let scope = if reads {
                        "observations:read"
                    } else {
                        "telemetry:write"
                    };
                    let mut body =
                        json!({"name":"sample", "scopes":[scope], "observationReads":mode});
                    if granted {
                        body["observationGrants"] =
                            json!([{"serviceName":"checkout", "environment":"prod"}]);
                    }
                    let result = create_key(Some(&body), KeyKind::Api, DateTime::UNIX_EPOCH);
                    let valid = matches!(
                        (mode, reads, granted),
                        ("none", false, false)
                            | ("every_pair", true, false)
                            | ("granted_pairs", true, true)
                    );
                    assert_eq!(result.is_ok(), valid, "{body}");
                    if let Ok(input) = result {
                        assert_eq!(input.read_all, mode == "every_pair");
                    }
                }
            }
        }
    }

    #[test]
    fn pagination_reads_as_the_hosted_api_writes_it() {
        let meta = |page, limit, total| {
            serde_json::to_value(PaginationMeta::new(page, limit, total)).unwrap()
        };
        assert_eq!(
            meta(0, 20, 0),
            json!({"page": 0, "limit": 20, "total_items": 0, "total_pages": 0, "has_next": false, "has_previous": false})
        );
        assert_eq!(meta(0, 2, 3)["has_next"], json!(true));
        assert_eq!(meta(1, 2, 3)["has_next"], json!(false));
        assert_eq!(meta(1, 2, 3)["has_previous"], json!(true));
    }
}
