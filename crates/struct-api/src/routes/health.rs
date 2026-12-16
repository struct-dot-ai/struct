//! The server's own routes: the banner, liveness, readiness and the OpenAPI document.

use axum::body::Body;
use axum::response::Response;
use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};
use serde_json::json;

use crate::error::json_response;
use crate::openapi;
use crate::server::{Ctx, HandlerFuture};

/// `GET /` and `GET /api`: the text the hosted API answers there.
pub(crate) fn banner(_ctx: Ctx) -> HandlerFuture {
    Box::pin(async {
        let mut response = Response::new(Body::from("This is the Struct server!"));
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        Ok(response)
    })
}

/// `GET /healthz`: the process answers.
pub(crate) fn live(_ctx: Ctx) -> HandlerFuture {
    Box::pin(async { Ok(json_response(StatusCode::OK, &json!({ "status": "ok" }))) })
}

/// `GET /readyz`: the process answers and its store does too.
pub(crate) fn ready(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        Ok(match ctx.app.store().ping().await {
            Ok(()) => json_response(
                StatusCode::OK,
                &json!({ "status": "ready", "checks": { "store": "ok" } }),
            ),
            Err(error) => {
                tracing::warn!(%error, "not ready: the key store does not answer");
                json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &json!({ "status": "not_ready", "checks": { "store": "unavailable" } }),
                )
            }
        })
    })
}

/// `GET /api/openapi.json`: the routes this server answers, the key each takes and its shapes.
pub(crate) fn openapi(_ctx: Ctx) -> HandlerFuture {
    Box::pin(async { Ok(json_response(StatusCode::OK, openapi::document())) })
}
