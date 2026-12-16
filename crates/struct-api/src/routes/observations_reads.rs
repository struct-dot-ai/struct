//! The Observation routes that read telemetry: a scope's live delivery check, and every Observation
//! of the installation with its delivery evidence.
//!
//! Observability is enabled for the installation. These routes impose no per-account query
//! rate limit. Validation errors (422) omit the submitted input.

use std::collections::HashMap;
use std::time::Duration;

use http::StatusCode;
use serde_json::Value;
use tokio::time::Instant;

use super::monitors_fields::literal;
use super::observations::{answer, observations};
use crate::error::ApiError;
use crate::observations::catalog::Lifetime;
use crate::observations::listing::{
    list_observations, ListQuery, DEFAULT_LIST_PAGE_SIZE, MAX_LIST_PAGE_SIZE, STATUSES,
};
use crate::observations::request::{id_parameter, input_free_error};
use crate::observations::store::reads_due_by;
use crate::observations::verify::{verify_scope, TIMED_OUT, VERIFY_BUDGET};
use crate::server::{Ctx, HandlerFuture};
use crate::validation::{self as v, Issues, Path};

const DEFAULT_SINCE_SECONDS: i64 = 3600;
/// The telemetry tables keep 30 days.
const MAX_SINCE_SECONDS: i64 = 30 * 24 * 3600;
/// Text with no NUL in it, as the list's filters take.
const NO_NUL: &str = "String should match pattern '^[^\\x00]*$'";

/// Every value of a query parameter, in order.
fn query_list(query: Option<&str>, name: &str) -> Vec<String> {
    form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// How long a check may take: 90 seconds, and a second less than the server lets a request run,
/// so its own 504 answers before the server's limit.
fn verify_budget(request_timeout: Duration) -> Duration {
    VERIFY_BUDGET.min(request_timeout.saturating_sub(Duration::from_secs(1)))
}

/// How much longer than its budget the route waits for a check before answering 504. A read
/// running at the budget's end is stopped by its document's own budget first, which the check
/// answers 502, as the hosted check does; what no document bounds (the Observation store's reads,
/// the rollup catalog's) runs into the route's limit, a 504, and so does a document whose wait for
/// admission moved its own budget's end past the check's, as the hosted check's timeout ends it.
const VERIFY_GRACE: Duration = Duration::from_millis(250);

/// `GET /observations/scopes/{scope_id}/verify`: a scope's live delivery check.
pub(crate) fn verify_observation_scope(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let mut issues = Issues::new();
        id_parameter(&mut issues, "scope_id", ctx.param("scope_id"));
        let values = v::query_values(ctx.query.as_deref());
        let since_seconds = v::query_int(
            &mut issues,
            "since_seconds",
            &values,
            DEFAULT_SINCE_SECONDS,
            Some(60),
            Some(MAX_SINCE_SECONDS),
        );
        let observation_id = values.get("observation_id").and_then(|raw| {
            v::string(
                &mut issues,
                &Path::query("observation_id"),
                &Value::String(raw.clone()),
                None,
                Some(255),
            )
        });
        if let Err(error) = issues.finish() {
            return Ok(input_free_error(error));
        }
        let Some(telemetry) = ctx.app.telemetry().cloned() else {
            tracing::error!("telemetry is not configured: the server was built without a reader");
            return Err(ApiError::internal());
        };
        let deadline = Instant::now() + verify_budget(ctx.request_timeout);
        // Its store reads end at the deadline in the store itself, so a read waiting there (on a
        // lock) gives its connection back when the check gives up on it.
        let checked = tokio::time::timeout_at(
            deadline + VERIFY_GRACE,
            reads_due_by(
                deadline,
                verify_scope(
                    observations(&ctx)?,
                    &telemetry,
                    &ctx.app.config().installation_id,
                    ctx.param("scope_id"),
                    since_seconds,
                    observation_id.as_deref(),
                    ctx.app.clock().now(),
                    deadline,
                ),
            ),
        )
        .await
        .map_err(|_| ApiError::text(StatusCode::GATEWAY_TIMEOUT, TIMED_OUT))?;
        answer(StatusCode::OK, checked)
    })
}

/// Every value of a list query parameter, each checked to hold no NUL.
fn texts(issues: &mut Issues, query: Option<&str>, name: &str) -> Vec<String> {
    let values = query_list(query, name);
    for (index, value) in values.iter().enumerate() {
        if value.contains('\0') {
            issues.push(
                "string_pattern_mismatch",
                &Path::query(name).index(index),
                NO_NUL,
                Value::String(value.clone()),
                None,
            );
        }
    }
    values
}

/// The list's query, as `ObservationListQuery` reads it.
fn list_query(query: Option<&str>) -> Result<ListQuery, ApiError> {
    let values: HashMap<String, String> = v::query_values(query);
    let mut issues = Issues::new();
    let q = values.get("q").and_then(|raw| {
        let text = v::string(
            &mut issues,
            &Path::query("q"),
            &Value::String(raw.clone()),
            None,
            Some(1024),
        )?;
        if text.contains('\0') {
            issues.push(
                "string_pattern_mismatch",
                &Path::query("q"),
                NO_NUL,
                Value::String(text),
                None,
            );
            return None;
        }
        Some(text)
    });
    let service = texts(&mut issues, query, "service");
    let environment = texts(&mut issues, query, "environment");
    let status: Vec<String> = query_list(query, "status")
        .iter()
        .enumerate()
        .filter_map(|(index, raw)| {
            literal(
                &mut issues,
                &Path::query("status").index(index),
                &Value::String(raw.clone()),
                &STATUSES,
            )
        })
        .collect();
    let lifetime = match values.get("lifetime") {
        None => Some(Lifetime::All),
        Some(raw) => literal(
            &mut issues,
            &Path::query("lifetime"),
            &Value::String(raw.clone()),
            &["all", "permanent", "expiring"],
        )
        .map(|value| match value.as_str() {
            "permanent" => Lifetime::Permanent,
            "expiring" => Lifetime::Expiring,
            _ => Lifetime::All,
        }),
    };
    let previews = match values.get("previews") {
        None => Some(false),
        Some(raw) => literal(
            &mut issues,
            &Path::query("previews"),
            &Value::String(raw.clone()),
            &["exclude", "only"],
        )
        .map(|value| value == "only"),
    };
    let cursor = values.get("cursor").and_then(|raw| {
        v::string(
            &mut issues,
            &Path::query("cursor"),
            &Value::String(raw.clone()),
            Some(1),
            Some(8192),
        )
    });
    let limit = v::query_int(
        &mut issues,
        "limit",
        &values,
        DEFAULT_LIST_PAGE_SIZE,
        Some(1),
        Some(MAX_LIST_PAGE_SIZE),
    );
    issues.finish()?;
    Ok(ListQuery {
        q,
        service,
        environment,
        status,
        lifetime: lifetime.unwrap_or(Lifetime::All),
        previews_only: previews.unwrap_or(false),
        cursor,
        limit,
    })
}

/// `GET /observations`: every Observation of the installation, with its delivery evidence.
pub(crate) fn list_all_observations(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let query = match list_query(ctx.query.as_deref()) {
            Ok(query) => query,
            Err(error) => return Ok(input_free_error(error)),
        };
        let page = list_observations(
            observations(&ctx)?,
            ctx.app.telemetry(),
            &query,
            ctx.app.clock().now(),
        )
        .await;
        answer(StatusCode::OK, page)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_answers_before_the_server_stops_the_request() {
        assert_eq!(
            verify_budget(Duration::from_secs(60)),
            Duration::from_secs(59)
        );
        assert_eq!(verify_budget(Duration::from_secs(600)), VERIFY_BUDGET);
    }

    #[test]
    fn the_list_query_reads_every_value_of_a_list_and_the_last_of_the_rest() {
        let query = list_query(Some(
            "service=a&service=b&status=stopped&lifetime=expiring&previews=only&limit=5&limit=7",
        ))
        .unwrap();
        assert_eq!(query.service, vec!["a", "b"]);
        assert_eq!(query.status, vec!["stopped"]);
        assert_eq!(query.lifetime, Lifetime::Expiring);
        assert!(query.previews_only);
        assert_eq!(query.limit, 7);
        let refused = list_query(Some("status=nope&limit=0&cursor=")).unwrap_err();
        let crate::error::Detail::Validation(issues) = refused.detail else {
            panic!("not a validation error");
        };
        let kinds: Vec<&str> = issues.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["literal_error", "string_too_short", "greater_than_equal"]
        );
    }
}
