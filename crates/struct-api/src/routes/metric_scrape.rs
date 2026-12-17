//! Metric scrape endpoints: the installation's Prometheus and OpenMetrics endpoints, each scraped
//! once a minute where the evaluator runs, and stored as metrics with the scrape's own `up`.
//!
//! Six operations under `/api/metric-scrape-endpoints` ([`routes`], part of [`super::built`]),
//! each with the administrator key: the list, the presets, a test scrape, add, turn on or off,
//! and remove. They answer as the hosted API does:
//!
//! - `400 invalid_endpoint`: a missing or malformed value, a sign-in that can't be sealed
//!   (no `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`), or one endpoint more than an installation may
//!   have ([`struct_scrape::scrape::MAX_ENDPOINTS`]);
//! - `400 unsafe_provider_url`: a URL that is not an `http://` or `https://` address, or holds a
//!   user name, password or fragment;
//! - `409 endpoint_name_taken`;
//! - `404 Scrape endpoint not found`.
//!
//! A sign-in is never returned, and a 422 never repeats a password or token.

use axum::response::{IntoResponse, Response};
use http::{Method, StatusCode};
use serde_json::{json, Value};
use struct_scrape::presets::{EndpointRequest, Invalid, PRESETS, UNSAFE_URL};
use struct_scrape::scrape::{Refused, TestResult, INTERVAL, MAX_ENDPOINTS};
use struct_scrape::store::EndpointRecord;
use struct_scrape::Scrapes;

use super::monitors_fields::{lax_bool, literal, optional};
use super::{Built, Declares};
use crate::contract::Credential;
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::time::format_datetime;
use crate::validation::{self as v, Issues, Path};

const NOT_FOUND: &str = "Scrape endpoint not found";
/// The body fields whose values a 422 never repeats.
const SECRETS: [&str; 2] = ["password", "token"];
const AUTH_TYPES: [&str; 3] = ["none", "basic", "bearer"];

fn scrapes(ctx: &Ctx) -> Result<&Scrapes, ApiError> {
    ctx.app.scrapes().ok_or_else(ApiError::internal)
}

fn invalid(refusal: Invalid) -> ApiError {
    match refusal {
        Invalid::Endpoint(message) => {
            ApiError::typed(StatusCode::BAD_REQUEST, "invalid_endpoint", message)
        }
        Invalid::UnsafeUrl => {
            ApiError::typed(StatusCode::BAD_REQUEST, "unsafe_provider_url", UNSAFE_URL)
        }
    }
}

fn refused(refusal: Refused) -> ApiError {
    match refusal {
        Refused::Invalid(refusal) => invalid(refusal),
        Refused::NameTaken(name) => ApiError::typed(
            StatusCode::CONFLICT,
            "endpoint_name_taken",
            format!("An endpoint named {name} already exists"),
        ),
        Refused::NotFound => ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND),
        Refused::Store(error) => {
            tracing::error!(error = %error, "metric scrape endpoints could not be read or written");
            ApiError::internal()
        }
    }
}

/// An endpoint as the routes show it: never its sign-in.
fn view(endpoint: &EndpointRecord) -> Value {
    let time = |at: &Option<chrono::DateTime<chrono::Utc>>| match at {
        Some(at) => Value::String(format_datetime(at)),
        None => Value::Null,
    };
    json!({
        "id": endpoint.id,
        "name": endpoint.name,
        "url": endpoint.url,
        "preset": endpoint.preset,
        "authType": endpoint.auth_type,
        "enabled": endpoint.enabled,
        "lastScrapeAt": time(&endpoint.last_scrape_at),
        "lastSuccessAt": time(&endpoint.last_success_at),
        "lastError": endpoint.last_error,
        "lastSamples": endpoint.last_samples,
    })
}

fn test_view(result: &TestResult) -> Value {
    json!({
        "ok": result.ok,
        "error": result.error,
        "name": result.name,
        "url": result.url,
        "durationSeconds": result.duration_seconds,
        "samples": result.samples,
        "metricCount": result.metric_count,
        "metrics": result.metrics.iter().map(|metric| json!({
            "name": metric.name,
            "type": metric.kind,
            "samples": metric.samples,
        })).collect::<Vec<_>>(),
        "notAlertable": result.not_alertable,
    })
}

fn missing_body() -> ApiError {
    let mut issues = Issues::new();
    issues.missing(&Path::body(), Value::Null);
    ApiError::validation(issues.into_vec())
}

fn finish(issues: Issues) -> Result<(), ApiError> {
    if issues.is_empty() {
        return Ok(());
    }
    let mut found = issues.into_vec();
    let secrets: Vec<String> = SECRETS.iter().map(|name| (*name).to_owned()).collect();
    v::mask_secrets_with(&mut found, &secrets);
    Err(ApiError::validation(found))
}

fn text(issues: &mut Issues, at: &Path, value: &Value, max: usize) -> Option<String> {
    v::string(issues, at, value, None, Some(max))
}

/// `ScrapeEndpointRequest`, read as the hosted API reads it.
fn endpoint_request(body: Option<&Value>) -> Result<EndpointRequest, ApiError> {
    let body = body.ok_or_else(missing_body)?;
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(object) = v::object(&mut issues, &root, body) else {
        finish(issues)?;
        return Err(ApiError::internal());
    };
    let preset = match v::field(object, "preset", "preset") {
        None => Some("generic".to_owned()),
        Some((key, value)) => text(&mut issues, &root.key(key), value, 40),
    };
    let name = optional(object, &root, "name", "name", |at, value| {
        text(&mut issues, at, value, 100)
    });
    let url = optional(object, &root, "url", "url", |at, value| {
        text(&mut issues, at, value, 2000)
    });
    let mut parameters = Vec::new();
    if let Some((key, value)) = v::field(object, "parameters", "parameters") {
        let at = root.key(key);
        if let Some(map) = v::object(&mut issues, &at, value) {
            for (name, value) in map {
                if let Some(value) = text(&mut issues, &at.key(name), value, usize::MAX) {
                    parameters.push((name.clone(), value));
                }
            }
        }
    }
    let (mut auth_type, mut username, mut password, mut token) = (None, None, None, None);
    if let Some((key, value)) = v::field(object, "auth", "auth") {
        let at = root.key(key);
        if let Some(auth) = v::object(&mut issues, &at, value) {
            auth_type = optional(auth, &at, "type", "type", |at, value| {
                literal(&mut issues, at, value, &AUTH_TYPES)
            })
            .flatten();
            username = optional(auth, &at, "username", "username", |at, value| {
                text(&mut issues, at, value, 255)
            })
            .flatten();
            password = optional(auth, &at, "password", "password", |at, value| {
                text(&mut issues, at, value, 8192)
            })
            .flatten();
            token = optional(auth, &at, "token", "token", |at, value| {
                text(&mut issues, at, value, 8192)
            })
            .flatten();
        }
    }
    let enabled = match v::field(object, "enabled", "enabled") {
        None => Some(true),
        Some((key, value)) => lax_bool(&mut issues, &root.key(key), value),
    };
    finish(issues)?;
    Ok(EndpointRequest {
        preset: preset.unwrap_or_default(),
        name: name.flatten(),
        url: url.flatten(),
        parameters,
        auth_type,
        username,
        password,
        token,
        enabled: enabled.unwrap_or(true),
    })
}

fn run(
    future: impl std::future::Future<Output = Result<Response, ApiError>> + Send + 'static,
) -> HandlerFuture {
    Box::pin(future)
}

fn list(ctx: Ctx) -> HandlerFuture {
    run(async move {
        let listing = scrapes(&ctx)?
            .list()
            .await
            .map_err(|error| refused(Refused::Store(error)))?;
        Ok(json_response(
            StatusCode::OK,
            &json!({
                "observabilityEnabled": true,
                "scraping": listing.scraping,
                "scrapeIntervalSeconds": INTERVAL.as_secs(),
                "maxEndpoints": MAX_ENDPOINTS,
                "endpoints": listing.endpoints.iter().map(view).collect::<Vec<_>>(),
            }),
        ))
    })
}

fn presets(ctx: Ctx) -> HandlerFuture {
    run(async move {
        scrapes(&ctx)?;
        let presets: Vec<Value> = PRESETS
            .iter()
            .map(|preset| {
                json!({
                    "key": preset.key,
                    "label": preset.label,
                    "auth": preset.auth,
                    "url": preset.url,
                    "parameters": preset.parameters,
                    "username": preset.username,
                    "secret": preset.secret,
                    "docs": preset.docs,
                })
            })
            .collect();
        Ok(json_response(
            StatusCode::OK,
            &json!({ "presets": presets }),
        ))
    })
}

fn test(ctx: Ctx) -> HandlerFuture {
    run(async move {
        let request = endpoint_request(ctx.body.as_ref())?;
        let result = scrapes(&ctx)?.test(&request).await.map_err(invalid)?;
        Ok(json_response(StatusCode::OK, &test_view(&result)))
    })
}

fn add(ctx: Ctx) -> HandlerFuture {
    run(async move {
        let request = endpoint_request(ctx.body.as_ref())?;
        let actor = ctx.caller.as_ref().map(|caller| caller.actor());
        let stored = scrapes(&ctx)?
            .add(&request, actor.as_deref())
            .await
            .map_err(refused)?;
        tracing::info!(endpoint = %stored.id, preset = %stored.preset, enabled = stored.enabled, "metric scrape endpoint added");
        Ok(json_response(StatusCode::CREATED, &view(&stored)))
    })
}

fn update(ctx: Ctx) -> HandlerFuture {
    run(async move {
        let body = ctx.body.as_ref().ok_or_else(missing_body)?;
        let mut issues = Issues::new();
        let root = Path::body();
        let enabled = v::object(&mut issues, &root, body).and_then(|_| {
            v::required(&mut issues, &root, body, "enabled", "enabled")
                .and_then(|(at, value)| lax_bool(&mut issues, &at, value))
        });
        finish(issues)?;
        let enabled = enabled.ok_or_else(ApiError::internal)?;
        let endpoint = scrapes(&ctx)?
            .set_enabled(ctx.param("endpoint_id"), enabled)
            .await
            .map_err(refused)?;
        tracing::info!(endpoint = %endpoint.id, enabled, "metric scrape endpoint changed");
        Ok(json_response(StatusCode::OK, &view(&endpoint)))
    })
}

fn remove(ctx: Ctx) -> HandlerFuture {
    run(async move {
        let id = ctx.param("endpoint_id").to_owned();
        scrapes(&ctx)?.remove(&id).await.map_err(refused)?;
        tracing::info!(endpoint = %id, "metric scrape endpoint removed");
        Ok(StatusCode::NO_CONTENT.into_response())
    })
}

/// The six scrape routes, part of [`super::built`]. Literal paths precede the one with an ID.
pub(crate) fn routes() -> Vec<Built> {
    let admin = |body, responses| Declares {
        credential: Credential::Admin,
        body,
        responses,
    };
    vec![
        Built {
            method: Method::GET,
            path: "/metric-scrape-endpoints",
            handler: list,
            declares: admin(None, &[(200, "ScrapeEndpointList")]),
        },
        Built {
            method: Method::GET,
            path: "/metric-scrape-endpoints/presets",
            handler: presets,
            declares: admin(None, &[(200, "ScrapePresetList")]),
        },
        Built {
            method: Method::POST,
            path: "/metric-scrape-endpoints/test",
            handler: test,
            declares: admin(Some("ScrapeEndpointRequest"), &[(200, "ScrapeTestResult")]),
        },
        Built {
            method: Method::POST,
            path: "/metric-scrape-endpoints",
            handler: add,
            declares: admin(Some("ScrapeEndpointRequest"), &[(201, "ScrapeEndpoint")]),
        },
        Built {
            method: Method::PATCH,
            path: "/metric-scrape-endpoints/{endpoint_id}",
            handler: update,
            declares: admin(Some("ScrapeEndpointUpdate"), &[(200, "ScrapeEndpoint")]),
        },
        Built {
            method: Method::DELETE,
            path: "/metric-scrape-endpoints/{endpoint_id}",
            handler: remove,
            declares: admin(None, &[]),
        },
    ]
}
