//! `GET /api/telemetry/describe` and `POST /api/telemetry/metric-labels`: the telemetry catalog, as
//! the hosted routes answer (`telemetry_routes.describe_telemetry` with the `describe_telemetry`
//! tool, and `telemetry_routes.read_metric_labels`), over [`crate::store::telemetry::catalog`].
//!
//! Left out, as everywhere: the per-account telemetry query limits (their 429 and `X-RateLimit-*`
//! headers) and the observability switch. The describe call runs under the tool's 35-second budget
//! (a 504 past it); a traces or logs answer is then marked from the rollup catalog read in what is
//! left of it ([`marked`]). A read ClickHouse refuses for capacity answers
//! `503 telemetry_query_busy`; any other failed read is the describe answer's `error`, and a 500 for
//! the labels, as hosted.

use std::collections::HashMap;
use std::time::Duration;

use http::StatusCode;
use serde_json::{json, Map, Value};
use struct_ql::compile::decode::hidden;
use struct_ql::contract::Signal;
use struct_ql::fields::{resolve, FieldKind};
use struct_ql::pyfmt::str_repr;
use struct_ql::scope::ReadScope;

use super::telemetry::read_failed;
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::telemetry::catalog::{
    describe, marked, metric_labels, CatalogError, Describe, Lookback, MetricLabels, Typed,
};
use crate::store::telemetry::known::is_hidden;
use crate::store::telemetry::{room, ReadError, Telemetry};
use crate::validation::{
    datetime, field, object, query_int, query_literal, query_values, required, string, Issues, Path,
};

/// The describe tool's budget (`CLICKHOUSE_MCP_TOOL_TIMEOUT_SECONDS`), past which the hosted route
/// answers 504.
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(35);
const SIGNALS: [&str; 3] = ["traces", "logs", "metrics"];
const LOOKBACKS: [&str; 3] = ["1h", "24h", "7d"];

fn telemetry(ctx: &Ctx) -> Result<Telemetry, ApiError> {
    ctx.app.telemetry().cloned().ok_or_else(|| {
        tracing::error!("telemetry is not configured: the server was built without a reader");
        ApiError::internal()
    })
}

fn not_built(what: &str) -> ApiError {
    ApiError::typed(
        StatusCode::NOT_IMPLEMENTED,
        "not_built_yet",
        format!("This server does not do this yet: {what}."),
    )
}

/// An optional text query parameter of at most `max` characters.
fn text_parameter(
    issues: &mut Issues,
    name: &str,
    values: &HashMap<String, String>,
    max: usize,
) -> Option<String> {
    let raw = values.get(name)?;
    string(
        issues,
        &Path::query(name),
        &Value::String(raw.clone()),
        None,
        Some(max),
    )
}

/// `_sanitize_clickhouse_error`: a failure's text without the client's URL and the server's
/// version at its end.
fn sanitized(message: &str) -> String {
    let mut text = message.trim_end();
    if text.ends_with(')') {
        if let Some(start) = text.rfind("(for url ") {
            if !text[start..].trim_end_matches(')').contains(')') {
                text = text[..start].trim_end();
            }
        }
    }
    if text.ends_with("))") {
        if let Some(start) = text.rfind("(version ") {
            let inner = &text[start + "(version ".len()..text.len() - 2];
            if inner.matches('(').count() == 1 && !inner.contains(')') {
                text = text[..start].trim_end();
            }
        }
    }
    text.trim().to_string()
}

/// `GET /api/telemetry/describe`.
pub(crate) fn describe_telemetry(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let values = query_values(ctx.query.as_deref());
        let mut issues = Issues::new();
        let signal = query_literal(&mut issues, "signal", &values, &SIGNALS, None);
        let search = text_parameter(&mut issues, "search", &values, 512);
        let service = text_parameter(&mut issues, "service", &values, 512);
        let field = text_parameter(&mut issues, "field", &values, 512);
        let page = query_int(&mut issues, "page", &values, 1, Some(1), None);
        let page_size = query_int(&mut issues, "pageSize", &values, 25, Some(5), Some(100));
        let lookback = query_literal(&mut issues, "lookback", &values, &LOOKBACKS, Some("24h"));
        issues.finish()?;
        let signal = match signal.as_deref() {
            Some("logs") => Signal::Logs,
            Some("metrics") => Signal::Metrics,
            _ => Signal::Traces,
        };
        let request = Describe {
            signal,
            search,
            service,
            field,
            page,
            page_size,
            lookback: lookback
                .as_deref()
                .and_then(Lookback::parse)
                .unwrap_or(Lookback::Day),
        };
        let telemetry = telemetry(&ctx)?;
        let deadline = tokio::time::Instant::now() + DESCRIBE_TIMEOUT;
        // Traces and logs read the typed Observation records of the installation's encodings
        // beside today's rows.
        let typed = Typed {
            encodings: telemetry.encodings(),
            deadline: Some(deadline),
        };
        // Its reads wait for room at the login's query cap only while the deadline still leaves a
        // whole query to run: 5 seconds of its 35.
        let described = room::answer_by(deadline, describe(&telemetry, typed, &request));
        let answer = tokio::time::timeout_at(deadline, described)
            .await
            .map_err(|_| {
                ApiError::text(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Tool 'describe_telemetry' timed out after 35s",
                )
            })?;
        // The rollup catalog is read in what is left of the budget, less the answer's seconds: it
        // never runs past the budget.
        let answer = match answer {
            Ok(out) => marked(&telemetry, signal, out, deadline).await,
            failed => failed,
        };
        let mut body = Map::new();
        body.insert("error".into(), Value::Null);
        match answer {
            Ok(out) => body.extend(out),
            Err(CatalogError::Read(failure)) if failure.busy => {
                return Err(read_failed(
                    "describe_telemetry",
                    ReadError::Busy(failure.logged),
                ))
            }
            Err(CatalogError::Read(failure)) => {
                // The answer carries ClickHouse's words, as the hosted API's does; the log line
                // only the refusal's code and name.
                tracing::info!(error = %failure.logged, "describe_telemetry rejected by ClickHouse");
                body.insert("error".into(), json!(sanitized(&failure.error.message)));
            }
            Err(CatalogError::Condition(error)) => {
                body.insert("error".into(), json!(error.to_string()));
            }
            Err(CatalogError::Encodings(text)) => {
                body.insert("error".into(), json!(text));
            }
            Err(CatalogError::NotBuilt(what)) => return Err(not_built(&what)),
        }
        Ok(json_response(StatusCode::OK, &Value::Object(body)))
    })
}

/// Whether a datetime given in a body names its offset: a number is Unix time (UTC), text needs a
/// `Z` or an offset after its date; a bare date or a time without one is naive.
fn has_offset(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            // Number text is Unix time, as `time::parse_datetime_text` reads it.
            let unsigned = text.strip_prefix('-').unwrap_or(text);
            let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
            let number = !whole.is_empty()
                && !fraction.is_empty()
                && whole.bytes().all(|b| b.is_ascii_digit())
                && fraction.bytes().all(|b| b.is_ascii_digit());
            number
                || text
                    .get(10..)
                    .is_some_and(|rest| rest.contains(['Z', 'z', '+', '-']))
        }
        _ => true,
    }
}

/// `TelemetryMetricLabelsRequest`'s checks, in its fields' order, then its window's.
fn labels_request(
    body: Option<&Value>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<MetricLabels, ApiError> {
    let mut issues = Issues::new();
    let Some(body) = body.filter(|body| !body.is_null()) else {
        issues.missing(&Path::body(), Value::Null);
        return Err(issues.finish().unwrap_err());
    };
    let Some(fields) = object(&mut issues, &Path::body(), body) else {
        return Err(issues.finish().unwrap_err());
    };
    let at = Path::body();
    let metric = required(&mut issues, &at, body, "metric", "metric")
        .and_then(|(path, value)| string(&mut issues, &path, value, Some(1), Some(512)));
    let filter = match field(fields, "filter", "filter") {
        Some((_, Value::Null)) | None => None,
        Some((name, value)) => string(&mut issues, &at.key(name), value, None, Some(10_000)),
    };
    let mut times = Vec::new();
    for name in ["start", "end"] {
        times.push(
            required(&mut issues, &at, body, name, name).and_then(|(path, value)| {
                datetime(&mut issues, &path, value).map(|time| (time, has_offset(value)))
            }),
        );
    }
    let values_of = match field(fields, "valuesOf", "values_of") {
        Some((_, Value::Null)) | None => None,
        Some((name, value)) => string(&mut issues, &at.key(name), value, Some(1), Some(512)),
    };
    issues.finish()?;
    let (Some(metric), Some((start, start_aware)), Some((end, end_aware))) =
        (metric, times[0], times[1])
    else {
        return Err(ApiError::internal());
    };
    let mut issues = Issues::new();
    if !start_aware || !end_aware {
        issues.value_error(
            &at,
            "start and end need a time zone, such as Z",
            body.clone(),
        );
    } else if end <= start {
        issues.value_error(&at, "end must be after start", body.clone());
    }
    issues.finish()?;
    Ok(MetricLabels {
        metric,
        filter,
        start,
        end,
        values_of,
        now,
    })
}

/// `_label_problem`: why a name is no label whose values the label read can list, as a query names
/// a metric field. A label the reader's scope holds back is no label either, as results hold it
/// back ([`hidden`]).
fn label_problem(name: &str, scope: &ReadScope) -> Option<String> {
    match resolve(Signal::Metrics, name) {
        Err(error) => Some(error.to_string()),
        Ok(field)
            if (field.kind == FieldKind::Attribute
                && !name.starts_with("resource.")
                && is_hidden(name.strip_prefix("attributes.").unwrap_or(name)))
                || hidden(name, scope) =>
        {
            Some(format!("no label named {}", str_repr(name)))
        }
        Ok(_) => None,
    }
}

/// A 422 the hosted route raises itself: `type`, `loc` and `msg` only.
fn refused(at: &str, message: String) -> axum::response::Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": "value_error", "loc": ["body", at], "msg": message}]}),
    )
}

/// `POST /api/telemetry/metric-labels`.
pub(crate) fn read_metric_labels(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let request = labels_request(ctx.body.as_ref(), ctx.app.clock().now())?;
        let telemetry = telemetry(&ctx)?;
        if let Some(problem) = request
            .values_of
            .as_deref()
            .and_then(|name| label_problem(name, telemetry.scope()))
        {
            return Ok(refused("valuesOf", problem));
        }
        match metric_labels(&telemetry, &request).await {
            Ok(answer) => Ok(json_response(StatusCode::OK, &answer)),
            Err(CatalogError::Condition(error)) => Ok(refused("filter", error.to_string())),
            Err(CatalogError::Read(failure)) => Err(read_failed(
                "read_metric_labels",
                if failure.busy {
                    ReadError::Busy(failure.logged)
                } else {
                    ReadError::Failed(failure.logged)
                },
            )),
            Err(CatalogError::NotBuilt(what)) => Err(not_built(&what)),
            Err(CatalogError::Encodings(text)) => {
                tracing::error!(%text, "the label read read Observation encodings");
                Err(ApiError::internal())
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offset_is_told_from_a_naive_time() {
        assert!(has_offset(&json!("2026-12-03T00:00:00Z")));
        assert!(has_offset(&json!("2026-12-03T00:00:00+01:00")));
        assert!(has_offset(&json!("2026-12-03 00:00-0130")));
        assert!(has_offset(&json!(1_796_256_000)));
        assert!(has_offset(&json!("1796256000")));
        assert!(has_offset(&json!("1796256000.5")));
        assert!(!has_offset(&json!("2026-12-03T00:00:00")));
        assert!(!has_offset(&json!("2026-12-03")));
    }

    #[test]
    fn a_failure_loses_the_client_url_and_the_server_version() {
        assert_eq!(
            sanitized("Received ClickHouse exception, code: 60, server response: Code: 60. DB::Exception: no table. (UNKNOWN_TABLE) (version 26.6.8.7 (official build))"),
            "Received ClickHouse exception, code: 60, server response: Code: 60. DB::Exception: no table. (UNKNOWN_TABLE)"
        );
    }
}
