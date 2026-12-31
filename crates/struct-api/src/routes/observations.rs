//! The Observation routes: drafts, publication, scopes, Observations and definitions.
//!
//! Every answer that is not a success is the hosted API's: an Observation refusal
//! (`{"detail": {"code", "message", "diagnostics", "problems"}}`), a key refusal, or an input-free
//! 422 (each problem's `type`, `loc` and `msg` only).

use std::collections::HashMap;

use axum::response::Response;
use http::StatusCode;
use serde::Serialize;
use serde_json::Value;

use crate::auth::Caller;
use crate::error::{json_response, ApiError};
use crate::observations::model::ObservationActor;
use crate::observations::publication::Publisher;
use crate::observations::request::{self, id_parameter, input_free_error};
use crate::observations::service::{
    check_api_key_draft_operations, DEFAULT_PAGE_SIZE, MAX_DEFINITION_READS, MAX_PAGE_SIZE,
};
use crate::observations::{Failure, Observations};
use crate::server::{Ctx, HandlerFuture};
use crate::validation::{self as v, Issues, Path};

/// What a handler answers: a success with its status, or a failure written as the hosted API
/// writes it.
pub(crate) fn answer<T: Serialize>(
    status: StatusCode,
    result: Result<T, Failure>,
) -> Result<Response, ApiError> {
    Ok(match result {
        Ok(body) => json_response(status, &body),
        Err(Failure::Observation(error)) => error.into_response(),
        Err(Failure::Api(error)) => input_free_error(error),
    })
}

/// The Observation services, or a 500 when the server was put together without them.
pub(crate) fn observations(ctx: &Ctx) -> Result<&Observations, ApiError> {
    ctx.app.observations().ok_or_else(|| {
        tracing::error!(
            "Observations are not configured: the server was built without their store"
        );
        ApiError::internal()
    })
}

/// Who called, as Observations name an actor.
fn actor(caller: &Caller) -> ObservationActor {
    caller.observation_actor()
}

pub(crate) fn publisher(caller: &Caller) -> Publisher {
    Publisher {
        actor: actor(caller),
        key_id: caller.key_id().to_owned(),
        api_key: caller.key_rules(),
        restriction: None,
    }
}

/// Every value of a query parameter, in order: a list parameter takes them all.
fn query_list(query: Option<&str>, name: &str) -> Vec<String> {
    form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// An optional text query parameter with an upper length.
fn query_text(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    max: usize,
) -> Option<String> {
    let raw = values.get(name)?;
    v::string(
        issues,
        &Path::query(name),
        &Value::String(raw.clone()),
        None,
        Some(max),
    )
}

fn limit(issues: &mut Issues, values: &HashMap<String, String>) -> i64 {
    v::query_int(
        issues,
        "limit",
        values,
        DEFAULT_PAGE_SIZE,
        Some(1),
        Some(MAX_PAGE_SIZE),
    )
}

// ── Handlers ──

/// `POST /observations/validate`: check a SIL document, store nothing.
pub(crate) fn validate_document(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let document = match request::validate_document(ctx.body.as_ref()) {
            Ok(document) => document,
            Err(error) => return Ok(input_free_error(error)),
        };
        let result = observations(&ctx)?.validate(&document).await;
        answer(StatusCode::OK, result)
    })
}

/// `POST /observations/drafts`: validate a draft's SIL and store it.
pub(crate) fn create_draft(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let body = match request::create_draft(ctx.body.as_ref()) {
            Ok(body) => body,
            Err(error) => return Ok(input_free_error(error)),
        };
        if caller.key_rules() {
            let kinds: Vec<&str> = body.operations.iter().map(|op| op.kind()).collect();
            if let Err(error) =
                check_api_key_draft_operations(&kinds, body.target.overlay_id().is_some())
            {
                return Ok(error.into_response());
            }
        }
        let result = observations(&ctx)?
            .create_draft(&actor(&caller), &body)
            .await;
        answer(StatusCode::CREATED, result)
    })
}

/// `GET /observations/drafts/{draft_id}`.
pub(crate) fn get_draft(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "draft_id", ctx.param("draft_id"));
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?.get_draft(ctx.param("draft_id")).await;
        answer(StatusCode::OK, result)
    })
}

/// `POST /observations/drafts/{draft_id}/publish`: commit a draft once.
pub(crate) fn publish_draft(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let mut issues = Issues::new();
        id_parameter(&mut issues, "draft_id", ctx.param("draft_id"));
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .publish(&publisher(&caller), ctx.param("draft_id"))
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/scopes`.
pub(crate) fn list_scopes(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        let values = v::query_values(ctx.query.as_deref());
        let include_archived = v::query_bool(&mut issues, "includeArchived", &values, false);
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?.list_scopes(include_archived).await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/scopes/{scope_id}`.
pub(crate) fn get_scope(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?.get_scope(ctx.param("scope_id")).await;
        answer(StatusCode::OK, result)
    })
}

/// `PUT /observations/scopes/{scope_id}/archive`: hide an empty scope from the default list.
pub(crate) fn archive_scope(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        let request = request::archive_scope(&mut issues, ctx.body.as_ref());
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .archive_scope(&publisher(&caller), ctx.param("scope_id"), &request)
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/scopes/{scope_id}/observations`: a page of the scope's Observations.
pub(crate) fn list_observations(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        let values = v::query_values(ctx.query.as_deref());
        let cursor = query_text(&mut issues, "cursor", &values, 2048);
        let limit = limit(&mut issues, &values);
        let include_definitions = v::query_bool(&mut issues, "includeDefinitions", &values, false);
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .list_observations(
                ctx.param("scope_id"),
                cursor.as_deref(),
                limit,
                include_definitions,
            )
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/scopes/{scope_id}/observations/{observation_id}`: the Observation ID is the
/// rest of the path, slashes included.
pub(crate) fn get_observation(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        let observation_id = ctx.param("observation_id").to_owned();
        v::string(
            &mut issues,
            &Path::path_parameter("observation_id"),
            &Value::String(observation_id.clone()),
            Some(1),
            Some(255),
        );
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .get_observation(ctx.param("scope_id"), &observation_id)
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/definitions?id=...&id=...`: stored definitions by ID.
pub(crate) fn get_definitions(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let ids = query_list(ctx.query.as_deref(), "id");
        let mut issues = Issues::new();
        let at = Path::query("id");
        if ids.is_empty() {
            issues.missing(&at, Value::Null);
        } else if ids.len() > MAX_DEFINITION_READS {
            issues.push(
                "too_long",
                &at,
                format!(
                    "List should have at most {MAX_DEFINITION_READS} items after validation, not {}",
                    ids.len()
                ),
                Value::Null,
                None,
            );
        } else {
            for (index, id) in ids.iter().enumerate() {
                if !request::is_definition_id(id) {
                    issues.push(
                        "string_pattern_mismatch",
                        &at.index(index),
                        "String should match pattern '^[A-Za-z0-9_.:-]{1,64}$'",
                        Value::String(id.clone()),
                        None,
                    );
                }
            }
        }
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?.get_definitions(&ids).await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/scopes/{scope_id}/publications/{revision}`: a receipt and whether its
/// configuration is built.
pub(crate) fn get_publication(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        let raw = ctx.param("revision").to_owned();
        let mut values = HashMap::new();
        values.insert("revision".to_owned(), raw);
        // A path parameter is checked as a query parameter is, at its own place.
        let mut found = Issues::new();
        let revision = v::query_int(&mut found, "revision", &values, 0, Some(1), Some(i64::MAX));
        for issue in found.into_vec() {
            let mut loc = issue.loc.clone();
            if let Some(first) = loc.first_mut() {
                *first = crate::validation::Loc::Key("path".into());
            }
            issues.push(
                &issue.kind,
                &path_at(loc),
                issue.msg,
                issue.input,
                issue.ctx,
            );
        }
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .get_publication(ctx.param("scope_id"), revision)
            .await;
        answer(StatusCode::OK, result)
    })
}

fn path_at(loc: Vec<crate::validation::Loc>) -> Path {
    let mut path = Path::path_parameter("revision");
    if loc.len() == 2 {
        return path;
    }
    for part in loc.into_iter().skip(2) {
        path = match part {
            crate::validation::Loc::Key(key) => path.key(&key),
            crate::validation::Loc::Index(index) => path.index(index),
        };
    }
    path
}

/// `GET /observations/drafts/{draft_id}/diff`: the draft against the published state, a page at a
/// time.
pub(crate) fn get_draft_diff(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "draft_id", ctx.param("draft_id"));
        let values = v::query_values(ctx.query.as_deref());
        let cursor = query_text(&mut issues, "cursor", &values, 2048);
        let limit = limit(&mut issues, &values);
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .diff(ctx.param("draft_id"), cursor.as_deref(), limit)
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/drafts/{draft_id}/diff/observations?observationId=...`: field-level changes.
pub(crate) fn get_draft_diff_detail(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "draft_id", ctx.param("draft_id"));
        let ids = query_list(ctx.query.as_deref(), "observationId");
        let at = Path::query("observationId");
        if ids.is_empty() {
            issues.missing(&at, Value::Null);
        } else {
            for (index, id) in ids.iter().enumerate() {
                v::string(
                    &mut issues,
                    &at.index(index),
                    &Value::String(id.clone()),
                    Some(1),
                    Some(request::MAX_OBSERVATION_ID_LENGTH),
                );
            }
        }
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .diff_detail(ctx.param("draft_id"), &ids)
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/history`: publications and, on request, unpublished drafts, newest first.
pub(crate) fn list_history(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        let values = v::query_values(ctx.query.as_deref());
        let scope_id = values.get("scopeId").cloned();
        if let Some(scope_id) = &scope_id {
            let fits = (1..=64).contains(&scope_id.chars().count())
                && scope_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !fits {
                issues.push(
                    "string_pattern_mismatch",
                    &Path::query("scopeId"),
                    "String should match pattern '^[A-Za-z0-9_-]{1,64}$'",
                    Value::String(scope_id.clone()),
                    None,
                );
            }
        }
        let observation_id = values.get("observationId").and_then(|raw| {
            let at = Path::query("observationId");
            let id = v::string(
                &mut issues,
                &at,
                &Value::String(raw.clone()),
                Some(1),
                Some(request::MAX_OBSERVATION_ID_LENGTH),
            )?;
            if id.contains('\0') {
                issues.push(
                    "string_pattern_mismatch",
                    &at,
                    "String should match pattern '^[^\\x00]+$'",
                    Value::String(id),
                    None,
                );
                return None;
            }
            Some(id)
        });
        let include_drafts = v::query_bool(&mut issues, "includeDrafts", &values, false);
        let cursor = query_text(&mut issues, "cursor", &values, 2048);
        let limit = limit(&mut issues, &values);
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .history(
                scope_id.as_deref(),
                include_drafts,
                observation_id.as_deref(),
                cursor.as_deref(),
                limit,
            )
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/guide`: the SIL authoring guide, or one worked example when `topic` is given.
pub(crate) fn get_guide(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        let values = v::query_values(ctx.query.as_deref());
        let topic = query_text(&mut issues, "topic", &values, 128);
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        Ok(json_response(
            StatusCode::OK,
            &crate::observations::guide::guide(topic.as_deref()),
        ))
    })
}

/// Whether a route's 422s are written input-free: every Observation route's are.
pub(crate) fn input_free_validation(path: &str) -> bool {
    path == "/observations" || path.starts_with("/observations/")
}
