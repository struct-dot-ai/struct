//! The consumer's OTLP, when there is no queue: posted to an OpenTelemetry collector's OTLP/HTTP
//! receiver as protobuf, health records to `/v1/logs`, metric points and the header's refusal
//! counts and ages to `/v1/metrics`. One installation runs the collector beside the consumer, and
//! ingest posts OTLP to the same receiver.
//!
//! A request is acknowledged when the collector answers 2xx. The collector batches what it has
//! accepted and inserts it into ClickHouse, retrying for a while; what it has accepted but not yet
//! inserted is lost if it dies, as with what ingest posts to it. Anything but a 2xx is a failed
//! write, retried until it is acknowledged.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::sink::{OtlpSink, Refused, Signal};

/// Requests one consumer holds in flight to the collector; past it, a submit waits.
pub const REQUESTS_IN_FLIGHT: usize = 16;
/// One request, before it is given up and retried.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A request handed to the collector: resolves to whether it was acknowledged.
pub type Posted = Pin<Box<dyn Future<Output = bool> + Send>>;

/// An OpenTelemetry collector's OTLP/HTTP receiver.
pub struct CollectorSink {
    client: reqwest::Client,
    logs: String,
    metrics: String,
    in_flight: Arc<Semaphore>,
}

impl CollectorSink {
    /// The receiver at `endpoint`, such as `http://127.0.0.1:4318`.
    pub fn new(endpoint: &str) -> Result<Self, String> {
        let endpoint = endpoint.trim_end_matches('/');
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| format!("collector client: {error}"))?;
        Ok(Self {
            client,
            logs: format!("{endpoint}/v1/logs"),
            metrics: format!("{endpoint}/v1/metrics"),
            in_flight: Arc::new(Semaphore::new(REQUESTS_IN_FLIGHT)),
        })
    }

    fn url(&self, signal: Signal) -> &str {
        match signal {
            Signal::Logs => &self.logs,
            Signal::Metrics => &self.metrics,
        }
    }
}

/// One attempt to post a request and have it acknowledged.
async fn post(client: &reqwest::Client, url: &str, request: Vec<u8>) -> Result<(), String> {
    let response = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf")
        .body(request)
        .send()
        .await
        .map_err(|error| format!("post to {url}: {error}"))?;
    let status = response.status();
    // Read the answer to its end, so the connection goes back to the pool.
    let answer = response
        .bytes()
        .await
        .map_err(|error| format!("post to {url}: {error}"))?;
    if status.is_success() {
        return Ok(());
    }
    let text: String = String::from_utf8_lossy(&answer).chars().take(500).collect();
    Err(format!("the collector answered {status}: {}", text.trim()))
}

impl<C: ?Sized + Sync> OtlpSink<C> for CollectorSink {
    type Delivery = Posted;

    fn submit(&self, _: &C, signal: Signal, request: &[u8]) -> Result<Posted, Refused> {
        let permit = self
            .in_flight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Refused::Full)?;
        let client = self.client.clone();
        let url = self.url(signal).to_string();
        let request = request.to_vec();
        let posted = tokio::spawn(async move {
            let _permit = permit;
            post(&client, &url, request).await.is_ok()
        });
        Ok(Box::pin(async move { posted.await.unwrap_or(false) }))
    }

    async fn write_once(&self, _: &C, signal: Signal, request: &[u8]) -> Result<(), String> {
        // A retry counts against the same bound as a submit, released before its backoff.
        let _permit = self
            .in_flight
            .acquire()
            .await
            .map_err(|_| "collector requests closed".to_string())?;
        post(&self.client, self.url(signal), request.to_vec()).await
    }

    fn name(&self, signal: Signal) -> &'static str {
        match signal {
            Signal::Logs => "the collector's /v1/logs",
            Signal::Metrics => "the collector's /v1/metrics",
        }
    }
}
