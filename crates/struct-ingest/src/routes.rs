//! The routes: the three OTLP signals and the Observation batch route, each behind `admit`, and
//! `/health` outside it.

use std::sync::Arc;

use axum::{
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Router,
};

use crate::admission::{admit, Admission};
use crate::handler::ingest_handler;
use crate::observations;
use crate::state::Ingest;

/// The routes for an ingest with admission `A`.
pub fn router<A: Admission>(state: Arc<Ingest<A>>) -> Router {
    // Every OTLP POST goes through `admit`; `route_layer` keeps it off the 405 for another method.
    // `/health` has no such layer, so the probes are answered however full the replica is.
    let admission = axum::middleware::from_fn_with_state(state.clone(), admit::<A>);
    Router::new()
        .route(
            "/v1/traces",
            post(ingest_handler::<A>).route_layer(admission.clone()),
        )
        .route(
            "/v1/metrics",
            post(ingest_handler::<A>).route_layer(admission.clone()),
        )
        .route(
            "/v1/logs",
            post(ingest_handler::<A>).route_layer(admission.clone()),
        )
        // An Observation batch is admitted like an OTLP request.
        .route(
            observations::BATCHES_PATH,
            post(ingest_handler::<A>).route_layer(admission),
        )
        .route("/health", get(health_handler))
        .with_state(state)
}

/// Health check endpoint.
pub async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}
