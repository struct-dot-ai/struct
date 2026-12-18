//! Slack's interactivity requests: the clicks on an alert card's mute menu, where the evaluator
//! runs (`all`, the default, or `evaluator`), since its sender carries them out.
//!
//! `POST /webhook/slack/interactivity` is Slack's Request URL for an app's interactivity. It answers
//! 404 while no Slack destination holds its Slack app's signing secret, as if it weren't there, and
//! 503 until the evaluator has started. A request must be signed with one of those secrets, within
//! five minutes either way, or it is refused with 401. A click on the card's Mute or Unmute is
//! answered at once, and carried out after the answer, as Struct's hosted service does
//! (`struct_evaluator::delivery::clicks`).

use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use struct_evaluator::delivery::clicks::CardClicks;
use struct_notify::slack_signature::{SIGNATURE_HEADER, TIMESTAMP_HEADER};
use tracing::Instrument;

use crate::logging::LogRole;

/// Where Slack sends an app's interactivity requests.
pub const INTERACTIVITY_PATH: &str = "/webhook/slack/interactivity";

/// The evaluator's clicks, once it has started.
#[derive(Clone, Default)]
pub struct Clicks(Arc<OnceLock<CardClicks>>);

impl Clicks {
    /// Take clicks with `clicks` from now on.
    pub fn set(&self, clicks: CardClicks) {
        let _ = self.0.set(clicks);
    }
}

/// The interactivity route, taking its clicks from `clicks`.
pub fn router(clicks: Clicks) -> Router {
    Router::new()
        .route(INTERACTIVITY_PATH, post(interactivity))
        .with_state(clicks)
}

async fn interactivity(State(clicks): State<Clicks>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(clicks) = clicks.0.get().cloned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "Unavailable"})),
        )
            .into_response();
    };
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or(0.0);
    let (answer, click) = clicks
        .answer(
            header(SIGNATURE_HEADER),
            header(TIMESTAMP_HEADER),
            &body,
            now,
        )
        .await;
    if let Some(click) = click {
        tokio::spawn(
            async move {
                clicks.click(&click).await;
            }
            .instrument(LogRole::Evaluator.span()),
        );
    }
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(answer.body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_route_answers_503_until_the_evaluator_has_started() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            axum::serve(listener, router(Clicks::default()))
                .await
                .unwrap();
        });
        let answer = reqwest::Client::new()
            .post(format!("http://{address}{INTERACTIVITY_PATH}"))
            .body("payload=%7B%7D")
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 503);
        served.abort();
    }
}
