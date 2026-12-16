//! Where an accepted request goes: forwarded to the OTel Collector, or written to a record queue
//! (Redpanda, or the in-process queue).

use std::sync::Arc;

use axum::{
    body::Body,
    http::{header::CONTENT_TYPE, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use tracing::{error, warn};

use crate::admission::Admitted;
use crate::events::Event;
use crate::otlp_response;
use crate::queue::RecordQueue;
use crate::LOG_TARGET;

/// Where accepted requests go.
pub enum Sink {
    /// Forward OTLP to the OTel Collector over OTLP/HTTP. All-native Observation batches have
    /// no queue to go to and wait (the cloud's rollback path, `INGEST_SINK=collector`).
    Collector {
        http_client: reqwest::Client,
        /// OTel Collector endpoint (e.g., http://struct-collector:4318).
        collector_url: String,
    },
    /// Write every accepted request to a record queue (Redpanda or Kafka).
    Queue(Arc<dyn RecordQueue>),
    /// Forward OTLP to the collector and queue all-native Observation batches: one installation
    /// without Kafka, whose batches go to the in-process queue ([`crate::in_process`]).
    CollectorAndBatches {
        http_client: reqwest::Client,
        collector_url: String,
        batches: Arc<dyn RecordQueue>,
    },
}

impl Sink {
    /// The queue OTLP requests are written to, when they are not forwarded.
    pub fn otlp_queue(&self) -> Option<&Arc<dyn RecordQueue>> {
        match self {
            Self::Queue(queue) => Some(queue),
            Self::Collector { .. } | Self::CollectorAndBatches { .. } => None,
        }
    }

    /// The collector's client and URL, for a sink that forwards OTLP.
    pub fn collector(&self) -> Option<(&reqwest::Client, &str)> {
        match self {
            Self::Collector {
                http_client,
                collector_url,
            }
            | Self::CollectorAndBatches {
                http_client,
                collector_url,
                ..
            } => Some((http_client, collector_url)),
            Self::Queue(_) => None,
        }
    }

    /// Whether the collector's `400` is the sender's answer. One installation forwards OTLP to the
    /// collector inside the image without a check of its own, so the collector's decoder is the
    /// only judge of a body, and its refusal of one it cannot decode is final: sending the same
    /// body again does not help. Answered `502`, the answer for a collector that fails, it would
    /// be sent again. [`Sink::Collector`], the cloud's rollback path, answers every refusal `502`.
    pub fn passes_on_refusals(&self) -> bool {
        matches!(self, Self::CollectorAndBatches { .. })
    }

    /// The queue all-native Observation batches are written to, if any.
    pub fn batch_queue(&self) -> Option<&Arc<dyn RecordQueue>> {
        match self {
            Self::Queue(queue) | Self::CollectorAndBatches { batches: queue, .. } => Some(queue),
            Self::Collector { .. } => None,
        }
    }
}

/// Forward to the OTel Collector, with the headers admission adds for `sender`
/// ([`Admitted::forward_headers`]) beside the content type. With `pass_on_refusals`
/// ([`Sink::passes_on_refusals`]), the collector's `400` is passed on as it came; every other
/// failure is `502`.
pub async fn forward_to_collector<S: Admitted>(
    http_client: &reqwest::Client,
    collector_url: &str,
    path: &str,
    content_type: &HeaderValue,
    sender: &S,
    body: Bytes,
    pass_on_refusals: bool,
) -> Response {
    let forward_url = format!("{collector_url}{path}");

    let mut forward_headers = HeaderMap::new();
    forward_headers.insert("content-type", content_type.clone());
    sender.forward_headers(&mut forward_headers);

    match http_client
        .post(&forward_url)
        .headers(forward_headers)
        .body(reqwest::Body::from(body))
        .send()
        .await
    {
        Ok(mut resp) if resp.status().is_success() => {
            // Preserve the collector's Export*ServiceResponse, including any
            // partial-success counts or warnings. Empty legacy replies become a
            // generated full-success message. Do not read unbounded upstream data.
            let mut body = Vec::new();
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) if body.len() + chunk.len() <= 4 * 1024 * 1024 => {
                        body.extend_from_slice(&chunk);
                    }
                    Ok(Some(_)) => {
                        error!(target: LOG_TARGET, "Collector response exceeds 4 MiB");
                        return (StatusCode::BAD_GATEWAY, "Collector returned an error")
                            .into_response();
                    }
                    Ok(None) => break,
                    Err(e) => {
                        error!(target: LOG_TARGET, error = %e, "Failed to read collector response");
                        return (StatusCode::BAD_GATEWAY, "Failed to reach collector")
                            .into_response();
                    }
                }
            }
            sender.log(Event::Forwarded);
            let mut response = otlp_response::full_success(path, content_type);
            if !body.is_empty() {
                *response.body_mut() = Body::from(body);
            }
            response
        }
        Ok(resp) if pass_on_refusals && resp.status() == StatusCode::BAD_REQUEST => {
            passed_on_refusal(path, resp).await
        }
        Ok(resp) => {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            error!(
                target: LOG_TARGET,
                collector_status = %status,
                response = %body_text,
                "Collector returned error"
            );
            (StatusCode::BAD_GATEWAY, "Collector returned an error").into_response()
        }
        Err(e) => {
            error!(target: LOG_TARGET, error = %e, "Failed to forward to collector");
            (StatusCode::BAD_GATEWAY, "Failed to reach collector").into_response()
        }
    }
}

/// The most of a collector's refusal that is passed on. Its body is an OTLP `Status`: one message.
const MAX_REFUSAL_BYTES: usize = 64 * 1024;

/// The collector's `400` as it came, with its content type and its body, an OTLP `Status` that says
/// why ([`Sink::passes_on_refusals`]). A refusal whose body cannot be read whole is still `400`.
async fn passed_on_refusal(path: &str, mut resp: reqwest::Response) -> Response {
    let content_type = resp.headers().get(CONTENT_TYPE).cloned();
    let mut body = Vec::new();
    let whole = loop {
        match resp.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_REFUSAL_BYTES => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break true,
            Ok(Some(_)) | Err(_) => break false,
        }
    };
    warn!(target: LOG_TARGET, path = %path, "The collector refused the body; answered 400");
    if !whole {
        return (StatusCode::BAD_REQUEST, "The collector refused the body").into_response();
    }
    let mut response = (StatusCode::BAD_REQUEST, body).into_response();
    if let Some(content_type) = content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    response
}
