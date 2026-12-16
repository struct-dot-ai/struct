//! The Observation preview routes: start a preview of a draft, list previews, stop one, and read
//! its counts. Every answer that is not a success is the hosted API's, as the other Observation
//! routes answer (`super::observations`).

use std::collections::HashMap;

use http::StatusCode;
use serde_json::{json, Value};

use super::observations::{answer, observations, publisher};
use crate::observations::preview::{DEFAULT_SECONDS, MAX_SECONDS, MIN_SECONDS};
use crate::observations::request::{body_object, id_parameter, input_free_error, strict_int};
use crate::observations::service::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
use crate::server::{Ctx, HandlerFuture};
use crate::validation::{self as v, Issues, Path};

/// An optional ID query parameter: `^[A-Za-z0-9_-]{1,64}$`.
fn query_id(issues: &mut Issues, name: &str, values: &HashMap<String, String>) -> Option<String> {
    let raw = values.get(name)?;
    let fits = (1..=64).contains(&raw.chars().count())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !fits {
        issues.push(
            "string_pattern_mismatch",
            &Path::query(name),
            "String should match pattern '^[A-Za-z0-9_-]{1,64}$'",
            Value::String(raw.clone()),
            Some(json!({ "pattern": "^[A-Za-z0-9_-]{1,64}$" })),
        );
        return None;
    }
    Some(raw.clone())
}

/// The body of a start: `{"durationSeconds": 60..900}`, 300 when left out. Its problems go after
/// the path's, as the hosted API lists them.
fn duration(issues: &mut Issues, body: Option<&Value>) -> Option<i64> {
    let object = match body_object(body) {
        Ok(object) => object,
        Err(error) => {
            if let crate::error::Detail::Validation(found) = error.detail {
                for issue in found {
                    issues.push(
                        &issue.kind,
                        &Path::body(),
                        issue.msg,
                        issue.input,
                        issue.ctx,
                    );
                }
            }
            return None;
        }
    };
    match v::field(object, "durationSeconds", "duration_seconds") {
        None => Some(DEFAULT_SECONDS),
        Some((key, value)) => strict_int(
            issues,
            &Path::body().key(key),
            value,
            Some(MIN_SECONDS),
            Some(MAX_SECONDS),
        ),
    }
}

/// `POST /observations/drafts/{draft_id}/preview`: publish a counting copy of the draft as a
/// temporary overlay.
pub(crate) fn start_preview(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let mut issues = Issues::new();
        id_parameter(&mut issues, "draft_id", ctx.param("draft_id"));
        let seconds = duration(&mut issues, ctx.body.as_ref());
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let now = ctx.app.clock().now();
        let result = observations(&ctx)?
            .start_preview(
                &publisher(&caller),
                ctx.param("draft_id"),
                seconds.unwrap_or(DEFAULT_SECONDS),
                now,
            )
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/previews`: running previews, latest deadline first.
pub(crate) fn list_previews(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let values = v::query_values(ctx.query.as_deref());
        let mut issues = Issues::new();
        let scope_id = query_id(&mut issues, "scopeId", &values);
        let include_ended = v::query_bool(&mut issues, "includeEnded", &values, false);
        let limit = v::query_int(
            &mut issues,
            "limit",
            &values,
            DEFAULT_PAGE_SIZE,
            Some(1),
            Some(MAX_PAGE_SIZE),
        );
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let now = ctx.app.clock().now();
        let result = observations(&ctx)?
            .list_previews(scope_id.as_deref(), include_ended, limit, now)
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `POST /observations/previews/{preview_id}/stop`: end a preview early.
pub(crate) fn stop_preview(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let mut issues = Issues::new();
        id_parameter(&mut issues, "preview_id", ctx.param("preview_id"));
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .stop_preview(
                &publisher(&caller),
                ctx.param("preview_id"),
                ctx.app.clock(),
            )
            .await;
        answer(StatusCode::OK, result)
    })
}

/// `GET /observations/previews/{preview_id}`: a preview's counts so far.
pub(crate) fn get_preview(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "preview_id", ctx.param("preview_id"));
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let result = observations(&ctx)?
            .preview_status(
                ctx.app.telemetry(),
                ctx.param("preview_id"),
                ctx.app.clock(),
            )
            .await;
        answer(StatusCode::OK, result)
    })
}
