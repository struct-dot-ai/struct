//! The saved-query routes, under `/api/explore/saved-queries`. Each takes a signed-in person only;
//! listing reads, saving, changing and deleting write. A malformed request's 422 never repeats what
//! was sent. Who sees, changes and deletes which query: [`super`].
//!
//! | Route | Answer |
//! |---|---|
//! | `GET ?signal=<tab>` | 200 `SavedQueryList`: one tab's queries the caller sees, by name |
//! | `POST` | 201 `SavedQuery`; 422 `invalid_saved_query`; 409 `saved_queries_full` |
//! | `PATCH /{query_id}` | 200 `SavedQuery`; 404 `saved_query_not_found`; 403 `saved_query_forbidden`; 422 `invalid_saved_query` |
//! | `DELETE /{query_id}` | 204; 404 `saved_query_not_found`; 403 `saved_query_forbidden` |

use axum::response::{IntoResponse, Response};
use http::header::CACHE_CONTROL;
use http::{HeaderValue, StatusCode};
use serde_json::Value;
use struct_ql::json::{Json, ParseFailure};
use struct_ql::scope::ReadScope;

use super::{
    document_chars, NewSavedQuery, SavedQueries, SavedQueryCaller, SavedQueryError,
    SavedQueryUpdate, MAX_DOCUMENT_CHARS, MAX_NAME_CHARS, SIGNALS, VISIBILITIES,
};
use crate::dashboards::routes::dashboard_caller;
use crate::error::{json_response, ApiError};
use crate::observations::request::input_free_error;
use crate::server::{Ctx, HandlerFuture};
use crate::store::saved_queries::PRIVATE;
use crate::validation::{self, expected_values, query_literal, query_values, Issues, Path};

/// The longest id a path may name.
const MAX_ID_CHARS: usize = 36;

fn refusal(error: SavedQueryError) -> Result<Response, ApiError> {
    let typed = |status, code: &str, message: &str| {
        Ok(ApiError::typed(status, code, message).into_response())
    };
    match error {
        SavedQueryError::NotFound => typed(
            StatusCode::NOT_FOUND,
            "saved_query_not_found",
            "Saved query not found",
        ),
        SavedQueryError::Forbidden(message) => {
            typed(StatusCode::FORBIDDEN, "saved_query_forbidden", &message)
        }
        SavedQueryError::Invalid(message) => typed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_saved_query",
            &message,
        ),
        SavedQueryError::Full(message) => {
            typed(StatusCode::CONFLICT, "saved_queries_full", &message)
        }
        SavedQueryError::NotBuilt(message) => {
            typed(StatusCode::NOT_IMPLEMENTED, "not_built_yet", &message)
        }
        SavedQueryError::CheckFailed(problem) => {
            tracing::error!(%problem, "checking or reading a saved query failed");
            Err(ApiError::internal())
        }
        SavedQueryError::Store(error) => {
            tracing::error!(%error, "a saved query store read or write failed");
            Err(ApiError::internal())
        }
    }
}

macro_rules! done {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return refusal(error),
        }
    };
}

/// 422 for request problems, written without the input.
fn problems(issues: Issues) -> Result<Response, ApiError> {
    Ok(input_free_error(ApiError::validation(issues.into_vec())))
}

/// The person calling. The route takes people only; anything else is refused as the hosted API
/// refuses a caller that is not a person.
fn person(ctx: &Ctx) -> Result<SavedQueryCaller, ApiError> {
    let caller = dashboard_caller(ctx.caller()?);
    match caller.user_id() {
        Some(user_id) => Ok(SavedQueryCaller {
            user_id: user_id.to_owned(),
            is_admin: caller.is_admin,
        }),
        None => Err(ApiError::text(
            StatusCode::FORBIDDEN,
            "Forbidden: a user session or user OAuth token is required",
        )),
    }
}

/// The read scope a document is checked in: the telemetry reader's.
fn scope(ctx: &Ctx) -> Result<ReadScope, ApiError> {
    match ctx.app.telemetry() {
        Some(telemetry) => Ok(telemetry.scope().clone()),
        None => {
            tracing::error!("telemetry is not configured: the server was built without a reader");
            Err(ApiError::internal())
        }
    }
}

/// Python's `str.isspace`: Unicode white space, and the four separators below U+0020.
fn python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// A name: a string of 1 to [`MAX_NAME_CHARS`] characters once trimmed, without control characters.
fn name(issues: &mut Issues, at: &Path, value: &Value) -> Option<String> {
    let text = validation::string(issues, at, value, None, None)?;
    let name = text.trim_matches(python_space);
    let problem = if name.is_empty() {
        Some("Name the query.".to_owned())
    } else if name.chars().count() > MAX_NAME_CHARS {
        Some(format!("A name has at most {MAX_NAME_CHARS} characters."))
    } else if name.chars().any(char::is_control) {
        Some("A name can't contain control characters.".to_owned())
    } else {
        None
    };
    match problem {
        Some(problem) => {
            issues.value_error(at, &problem, value.clone());
            None
        }
        None => Some(name.to_owned()),
    }
}

fn literal(issues: &mut Issues, at: &Path, value: &Value, allowed: &[&str]) -> Option<String> {
    match value {
        Value::String(text) if allowed.contains(&text.as_str()) => Some(text.clone()),
        other => {
            let expected = expected_values(allowed);
            issues.push(
                "literal_error",
                at,
                format!("Input should be {expected}"),
                other.clone(),
                Some(serde_json::json!({ "expected": expected })),
            );
            None
        }
    }
}

/// The document as it was sent, in its writer's key order, read again from the body's text.
fn document_as_sent(ctx: &Ctx) -> Result<Json, ApiError> {
    let text = std::str::from_utf8(&ctx.raw_body).map_err(|_| {
        tracing::error!("a checked saved query body is not UTF-8 when read again");
        ApiError::internal()
    })?;
    match Json::parse_typed(text) {
        Ok(body) => body.get("document").cloned().ok_or_else(|| {
            tracing::error!("a checked saved query body has no document when read again");
            ApiError::internal()
        }),
        Err(ParseFailure::Port(why)) => {
            tracing::info!(%why, "a saved query body this server cannot read exactly");
            Err(ApiError::typed(
                StatusCode::NOT_IMPLEMENTED,
                "not_built_yet",
                "Reading a request exactly when it holds an integer past 128 bits (or JSON Python \
                 reads as NaN, an infinity or a lone surrogate) is not built yet.",
            ))
        }
        Err(ParseFailure::Python(problem)) => {
            tracing::error!(%problem, "a checked saved query body could not be read again");
            Err(ApiError::internal())
        }
    }
}

/// The document field's own checks: an object, at most [`MAX_DOCUMENT_CHARS`] as compact JSON.
fn document(issues: &mut Issues, at: &Path, value: &Value) -> bool {
    match value {
        Value::Object(_) => {
            let chars =
                Json::parse(&value.to_string()).map_or(usize::MAX, |json| document_chars(&json));
            if chars > MAX_DOCUMENT_CHARS {
                issues.value_error(
                    at,
                    "the query document is over 65,536 characters",
                    value.clone(),
                );
                return false;
            }
            true
        }
        other => {
            issues.push(
                "dict_type",
                at,
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            false
        }
    }
}

/// The request body's object, or why there is none.
fn body<'a>(issues: &mut Issues, ctx: &'a Ctx) -> Option<&'a serde_json::Map<String, Value>> {
    match &ctx.body {
        None => {
            issues.missing(&Path::body(), Value::Null);
            None
        }
        Some(value) => validation::object(issues, &Path::body(), value),
    }
}

/// A path's query id: 1 to [`MAX_ID_CHARS`] characters.
fn query_id(issues: &mut Issues, ctx: &Ctx) -> Option<String> {
    validation::string(
        issues,
        &Path::path_parameter("query_id"),
        &Value::String(ctx.param("query_id").to_owned()),
        Some(1),
        Some(MAX_ID_CHARS),
    )
}

fn served(ctx: &Ctx) -> Result<SavedQueries, ApiError> {
    ctx.app.saved_queries().cloned().ok_or_else(|| {
        tracing::error!(
            "saved queries are not configured: the server was built without their store"
        );
        ApiError::internal()
    })
}

/// `GET /explore/saved-queries?signal=<tab>`: one tab's saved queries the caller sees, by name.
pub async fn list(ctx: Ctx, saved: SavedQueries) -> Result<Response, ApiError> {
    let caller = person(&ctx)?;
    let values = query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let signal = query_literal(&mut issues, "signal", &values, &SIGNALS, None);
    let Some(signal) = signal.filter(|_| issues.is_empty()) else {
        return problems(issues);
    };
    let list = done!(saved.list(&caller, &signal).await);
    let mut response = json_response(StatusCode::OK, &list);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok(response)
}

/// `POST /explore/saved-queries`: save a query as the caller's, private unless `visibility` is
/// team. Its range is not kept.
pub async fn create(ctx: Ctx, saved: SavedQueries) -> Result<Response, ApiError> {
    let caller = person(&ctx)?;
    let mut issues = Issues::new();
    let Some(fields) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let at = |key: &str| Path::body().key(key);
    let required = |issues: &mut Issues, key: &str| {
        let found = fields.get(key);
        if found.is_none() {
            issues.missing(&at(key), Value::Object(fields.clone()));
        }
        found
    };
    let name =
        required(&mut issues, "name").and_then(|value| name(&mut issues, &at("name"), value));
    let signal = required(&mut issues, "signal")
        .and_then(|value| literal(&mut issues, &at("signal"), value, &SIGNALS));
    let visibility = match fields.get("visibility") {
        Some(value) => literal(&mut issues, &at("visibility"), value, &VISIBILITIES),
        None => Some(PRIVATE.to_owned()),
    };
    let document_ok = required(&mut issues, "document")
        .is_some_and(|value| document(&mut issues, &at("document"), value));
    let (Some(name), Some(signal), Some(visibility), true, true) =
        (name, signal, visibility, document_ok, issues.is_empty())
    else {
        return problems(issues);
    };
    let request = NewSavedQuery {
        name,
        signal,
        visibility,
        document: document_as_sent(&ctx)?,
    };
    let view = done!(
        saved
            .create(&caller, request, &scope(&ctx)?, ctx.app.clock().now())
            .await
    );
    Ok(json_response(StatusCode::CREATED, &view))
}

/// `PATCH /explore/saved-queries/{query_id}`: change the caller's own saved query.
pub async fn update(ctx: Ctx, saved: SavedQueries) -> Result<Response, ApiError> {
    let caller = person(&ctx)?;
    let mut issues = Issues::new();
    let id = query_id(&mut issues, &ctx);
    let path_issues = issues.len();
    let Some(fields) = body(&mut issues, &ctx) else {
        return problems(issues);
    };
    let at = |key: &str| Path::body().key(key);
    let given = |key: &str| fields.get(key).filter(|value| !value.is_null());
    let name = given("name").and_then(|value| name(&mut issues, &at("name"), value));
    let signal =
        given("signal").and_then(|value| literal(&mut issues, &at("signal"), value, &SIGNALS));
    let visibility = given("visibility")
        .and_then(|value| literal(&mut issues, &at("visibility"), value, &VISIBILITIES));
    let document_given = match given("document") {
        Some(value) => {
            document(&mut issues, &at("document"), value);
            true
        }
        None => false,
    };
    if issues.len() == path_issues
        && name.is_none()
        && signal.is_none()
        && visibility.is_none()
        && !document_given
    {
        issues.value_error(
            &Path::body(),
            "Change the name, signal, visibility or document.",
            Value::Object(fields.clone()),
        );
    }
    let Some(id) = id.filter(|_| issues.is_empty()) else {
        return problems(issues);
    };
    let request = SavedQueryUpdate {
        name,
        signal,
        visibility,
        document: if document_given {
            Some(document_as_sent(&ctx)?)
        } else {
            None
        },
    };
    let view = done!(
        saved
            .update(&caller, &id, request, &scope(&ctx)?, ctx.app.clock().now())
            .await
    );
    Ok(json_response(StatusCode::OK, &view))
}

/// `DELETE /explore/saved-queries/{query_id}`: the caller's own, or, as an administrator, a team
/// one.
pub async fn delete(ctx: Ctx, saved: SavedQueries) -> Result<Response, ApiError> {
    let caller = person(&ctx)?;
    let mut issues = Issues::new();
    let Some(id) = query_id(&mut issues, &ctx) else {
        return problems(issues);
    };
    done!(saved.delete(&caller, &id).await);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The handlers the router registers: each route above, over the request's saved queries.
pub(crate) mod handlers {
    use super::*;

    macro_rules! handler {
        ($($name:ident),* $(,)?) => {
            $(
                pub(crate) fn $name(ctx: Ctx) -> HandlerFuture {
                    Box::pin(async move {
                        let saved = served(&ctx)?;
                        super::$name(ctx, saved).await
                    })
                }
            )*
        };
    }

    handler!(list, create, update, delete);
}
