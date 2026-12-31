//! What SDKs pull, with a signed ingest key or an API key with `observations:read`: the descriptor
//! of a pair's newest built configuration, and the package itself.
//!
//! Every request rechecks the key's permission for the pair, then the installation's Observations
//! switch, then the approved-client policy. A client the policy refuses, and every client while
//! the switch is off, gets a `disabled` descriptor in place of configuration.
//!
//! A server in front of the router that has already decided a pair gets no configuration, before
//! any store is opened, answers the poll with [`disabled_runtime_poll`].

use axum::body::Body;
use axum::response::Response;
use http::header::{CONTENT_TYPE, ETAG};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::Value;

use crate::auth::{authorize_observation_read, Caller};
use crate::error::ApiError;
use crate::observations::request::{id_parameter, input_free_error};
use crate::observations::runtime::{
    client_runtime, parse_client_identity, parse_delivery_status, report_delivery, runtime_headers,
    Descriptor, CAPABILITIES_HEADER, CLIENT_HEADER, CLIENT_NOT_APPROVED, DELIVERY_HEADER,
    NATIVE_HEADER, OBSERVATIONS_TURNED_OFF_MESSAGE,
};
use crate::observations::ObservationError;
use crate::server::{Ctx, HandlerFuture};
use crate::store::Pair;
use crate::validation::{self as v, Issues, Path};

fn with_runtime_headers(mut response: Response) -> Response {
    for (name, value) in runtime_headers() {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

/// A header's value, checked for its length, at `["header", <name>]`.
fn header(issues: &mut Issues, headers: &HeaderMap, name: &str, max: usize) -> Option<String> {
    let value = headers.get(name)?;
    let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
    v::string(
        issues,
        &Path::default().key("header").key(name),
        &Value::String(text),
        None,
        Some(max),
    )
}

/// The service and environment asked for, and the headers, checked as the hosted API checks them.
struct RuntimeRequest {
    pair: Pair,
    if_none_match: Option<String>,
    base_artifact: Option<String>,
    client: Option<String>,
    native: Option<String>,
    capabilities: Option<String>,
    delivery: Option<String>,
}

fn runtime_request(
    query: Option<&str>,
    headers: &HeaderMap,
    path_issues: Issues,
    conditional: bool,
) -> Result<RuntimeRequest, ApiError> {
    let mut issues = path_issues;
    let values = v::query_values(query);
    let text = |issues: &mut Issues, name: &str| match values.get(name) {
        Some(raw) => v::string(
            issues,
            &Path::query(name),
            &Value::String(raw.clone()),
            Some(1),
            Some(255),
        ),
        None => {
            issues.missing(&Path::query(name), Value::Null);
            None
        }
    };
    let service = text(&mut issues, "service");
    let environment = text(&mut issues, "environment");
    let (if_none_match, base_artifact) = if conditional {
        (
            header(&mut issues, headers, "if-none-match", 1024),
            header(&mut issues, headers, "x-struct-base-artifact", 64),
        )
    } else {
        (None, None)
    };
    let client = header(&mut issues, headers, CLIENT_HEADER, 128);
    let native = header(&mut issues, headers, NATIVE_HEADER, 128);
    let capabilities = header(&mut issues, headers, CAPABILITIES_HEADER, 1024);
    let delivery = if conditional {
        header(&mut issues, headers, DELIVERY_HEADER, 512)
    } else {
        None
    };
    issues.finish()?;
    match (service, environment) {
        (Some(service_name), Some(environment)) => Ok(RuntimeRequest {
            pair: Pair {
                service_name,
                environment,
            },
            if_none_match,
            base_artifact,
            client,
            native,
            capabilities,
            delivery,
        }),
        _ => Err(ApiError::internal()),
    }
}

/// A configuration poll's answer when the caller has already decided that the pair gets no
/// configuration: the poll's query and headers are checked as the route checks them (422), then a
/// `disabled` descriptor for `scope_id`, with the `client_not_approved` reason and `message`, is
/// answered without opening a store. No `ETag` is set: the caller sets one if it compares it.
pub fn disabled_runtime_poll(
    scope_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    message: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Response {
    let request = match runtime_request(query, headers, Issues::new(), true) {
        Ok(request) => request,
        Err(error) => return input_free_error(error),
    };
    let descriptor = Descriptor::disabled(
        scope_id,
        &request.pair.service_name,
        &request.pair.environment,
        CLIENT_NOT_APPROVED,
        message,
        now,
    );
    let mut response = Response::new(Body::from(descriptor.body()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    with_runtime_headers(response)
}

/// Recheck the key's permission for the pair, on every request.
async fn permitted(ctx: &Ctx, caller: &Caller, pair: &Pair) -> Result<(), ApiError> {
    authorize_observation_read(ctx.app.store(), caller, pair, ctx.app.clock().now()).await
}

/// `GET /observations/runtime/config?service=...&environment=...`.
pub(crate) fn runtime_config(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let request = match runtime_request(ctx.query.as_deref(), &ctx.headers, Issues::new(), true)
        {
            Ok(request) => request,
            Err(error) => return Ok(input_free_error(error)),
        };
        permitted(&ctx, &caller, &request.pair).await?;
        let (service, environment) = (
            request.pair.service_name.as_str(),
            request.pair.environment.as_str(),
        );
        if let Some(status) = parse_delivery_status(request.delivery.as_deref()) {
            report_delivery(service, environment, &status);
        }
        let observations = super::observations::observations(&ctx)?;
        let refusal = match observations.switch_refusal().await {
            Ok(refusal) => refusal,
            Err(error) => return Ok(error.into_response()),
        };
        let identity = parse_client_identity(
            request.client.as_deref(),
            request.native.as_deref(),
            request.capabilities.as_deref(),
        );
        let decision = observations.evaluate_client(&identity, service, environment);
        let scope_id = ctx.app.config().installation_id.as_str();
        if scope_id.is_empty() {
            tracing::error!("ApiConfig::installation_id is empty; cannot emit descriptor scopeId");
            return Err(ApiError::internal());
        }
        let now = ctx.app.clock().now();
        let descriptor = if let Some(code) = refusal {
            Descriptor::disabled(
                scope_id,
                service,
                environment,
                code,
                OBSERVATIONS_TURNED_OFF_MESSAGE,
                now,
            )
        } else if decision.allowed {
            let descriptor = match observations
                .runtime_config(scope_id, service, environment, now)
                .await
            {
                Ok(descriptor) => descriptor,
                Err(error) => return Ok(error.into_response()),
            };
            // The scope keeps the runtimes its SDKs named.
            if let Some(runtime) = client_runtime(identity.client.as_deref()) {
                observations
                    .record_client_runtime(service, environment, runtime)
                    .await;
            }
            descriptor
        } else {
            Descriptor::disabled(
                scope_id,
                service,
                environment,
                CLIENT_NOT_APPROVED,
                &decision.message,
                now,
            )
        };
        let etag = descriptor.etag();
        let unchanged = crate::observations::runtime::is_unchanged(
            &etag,
            request.if_none_match.as_deref(),
            request.base_artifact.as_deref(),
            descriptor.artifact_id(),
        );
        tracing::info!(
            target: "struct_api::observations",
            response_status = if unchanged { 304 } else { 200 },
            base_verified = descriptor.artifact_id().is_some() && request.base_artifact.as_deref() == descriptor.artifact_id(),
            client_approved = decision.allowed,
            observations_on = refusal.is_none(),
            "observation runtime config decision"
        );
        let mut response = if unchanged {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            response
        } else {
            let mut response = Response::new(Body::from(descriptor.body()));
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        };
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(ETAG, value);
        }
        response
            .headers_mut()
            .insert("x-struct-health-detail", HeaderValue::from_static("1"));
        Ok(with_runtime_headers(response))
    })
}

/// `GET /observations/runtime/artifacts/{artifact_id}?service=...&environment=...`: the exact
/// stored gzip bytes, `Content-Type: application/gzip` and no `Content-Encoding`, so nothing in
/// between decompresses them.
pub(crate) fn runtime_artifact(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?.clone();
        let mut issues = Issues::new();
        let artifact_id = ctx.param("artifact_id").to_owned();
        id_parameter(&mut issues, "artifact_id", &artifact_id);
        let request = match runtime_request(ctx.query.as_deref(), &ctx.headers, issues, false) {
            Ok(request) => request,
            Err(error) => return Ok(input_free_error(error)),
        };
        permitted(&ctx, &caller, &request.pair).await?;
        let observations = super::observations::observations(&ctx)?;
        match observations.switch_refusal().await {
            Ok(Some(code)) => {
                return Ok(
                    ObservationError::new(403, code, OBSERVATIONS_TURNED_OFF_MESSAGE)
                        .into_response(),
                )
            }
            Ok(None) => {}
            Err(error) => return Ok(error.into_response()),
        }
        let identity = parse_client_identity(
            request.client.as_deref(),
            request.native.as_deref(),
            request.capabilities.as_deref(),
        );
        let decision = observations.evaluate_client(
            &identity,
            &request.pair.service_name,
            &request.pair.environment,
        );
        if !decision.allowed {
            return Ok(
                ObservationError::new(403, CLIENT_NOT_APPROVED, decision.message).into_response(),
            );
        }
        let now = ctx.app.clock().now();
        let artifact = match observations
            .runtime_artifact(
                &request.pair.service_name,
                &request.pair.environment,
                &artifact_id,
                now,
            )
            .await
        {
            Ok(artifact) => artifact,
            Err(error) => return Ok(error.into_response()),
        };
        let Some(payload) = artifact.payload else {
            tracing::warn!(
                artifact_id = %artifact.id,
                "Observation runtime artifact has no payload bytes"
            );
            return Ok(ObservationError::new(
                503,
                "configuration_unavailable",
                "Configuration storage is temporarily unavailable.",
            )
            .into_response());
        };
        let mut response = Response::new(Body::from(payload));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
        Ok(with_runtime_headers(response))
    })
}
