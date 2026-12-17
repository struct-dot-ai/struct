//! Metric scrapes in the server: the endpoints' routes' state ([`scrapes`]) and the loop that
//! scrapes every enabled endpoint once a minute where the evaluator runs ([`start`]).
//!
//! The endpoints are in PostgreSQL, and every scrape claims its endpoint's minute there first, so
//! two evaluators never scrape one endpoint in the same minute. A sign-in is sealed with
//! `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`'s key, bound to its endpoint. Requests go out through
//! the outbound guard with `STRUCT_SCRAPE_ALLOWED_NETWORKS` and `STRUCT_SCRAPE_CA_FILE`, and the
//! points are written where ingest hands metrics on ([`crate::metrics::OtlpMetricWriter`]).

use std::sync::Arc;

use sqlx::PgPool;
use struct_api::store::telemetry::MetricWriter;
use struct_notify::SystemResolver;
use struct_scrape::fetch::Fetcher;
use struct_scrape::scrape::INTERVAL;
use struct_scrape::store::{MemoryScrapeStore, ScrapeStore};
use struct_scrape::writer::{MetricSink, WriteFuture};
use struct_scrape::Scrapes;
use struct_store::PgScrapeStore;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::Instrument;

use crate::config::Config;
use crate::logging::LogRole;

/// The endpoints, their sign-ins' key and the scrape's requests: in `pool`'s PostgreSQL, or in
/// memory for stores without one.
pub fn scrapes(config: &Config, pool: Option<&PgPool>) -> Scrapes {
    let store: Arc<dyn ScrapeStore> = match pool {
        Some(pool) => Arc::new(PgScrapeStore::new(
            pool.clone(),
            config.postgres.schema.clone(),
        )),
        None => Arc::new(MemoryScrapeStore::new()),
    };
    Scrapes::new(
        store,
        Arc::new(config.credentials.clone()),
        Fetcher::new(config.scrape_http.clone(), Arc::new(SystemResolver)),
    )
}

/// The server's metric writer, as a scrape writes.
struct Points(Arc<dyn MetricWriter>);

impl MetricSink for Points {
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_> {
        self.0.write_metrics(request)
    }

    fn unconfigured(&self) -> Option<&'static str> {
        self.0.unconfigured()
    }
}

/// The running loop.
pub struct ScrapeLoop {
    task: JoinHandle<()>,
    stop: watch::Sender<bool>,
}

/// Scrape every enabled endpoint once a minute, starting now, until stopped. A cycle that runs
/// late skips the minutes it missed: a scrape is the endpoint's values at that moment.
pub fn start(scrapes: Scrapes, writer: Arc<dyn MetricWriter>) -> ScrapeLoop {
    let (stop, mut stopped) = watch::channel(false);
    let sink: Arc<dyn MetricSink> = Arc::new(Points(writer));
    let task = tokio::spawn(
        async move {
            let mut ticks = tokio::time::interval(INTERVAL);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stopped.wait_for(|stop| *stop) => break,
                    _ = ticks.tick() => {}
                }
                let cycle = tokio::select! {
                    _ = stopped.wait_for(|stop| *stop) => break,
                    cycle = scrapes.scrape_all(sink.clone()) => cycle,
                };
                match cycle {
                    Ok(cycle) if cycle.active => tracing::info!(
                        endpoints = cycle.endpoints,
                        failed = cycle.failed,
                        points = cycle.points,
                        skipped = cycle.skipped,
                        unwritable = cycle.unwritable,
                        "metric scrape cycle"
                    ),
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(error = %error, "the metric scrape endpoints could not be read")
                    }
                }
            }
        }
        .instrument(LogRole::Evaluator.span()),
    );
    ScrapeLoop { task, stop }
}

impl ScrapeLoop {
    /// Stop scraping: a cycle in flight is cut short. Its claims lapse within the minute, and the
    /// next start scrapes those endpoints again.
    pub async fn stop(self, deadline: Instant) {
        let _ = self.stop.send(true);
        let abort = self.task.abort_handle();
        if tokio::time::timeout_at(deadline, self.task).await.is_err() {
            abort.abort();
            tracing::warn!("the metric scrape loop had not stopped by the stop deadline");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use struct_api::store::telemetry::MemoryMetricWriter;
    use struct_scrape::presets::EndpointRequest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// An endpoint on this machine, answering every request with `text`.
    async fn endpoint(text: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        format!("http://{address}/metrics")
    }

    #[tokio::test]
    async fn the_loop_scrapes_an_enabled_endpoint_at_once_and_stops_when_asked() {
        let url = endpoint("# TYPE jobs_queued gauge\njobs_queued 7\n").await;
        let config = Config::from_vars(|name| match name {
            crate::config::POSTGRES_URL => Some("postgresql://struct@db/struct".into()),
            crate::config::SCRAPE_ALLOWED_NETWORKS => Some("127.0.0.1".into()),
            _ => None,
        })
        .unwrap();
        let scrapes = scrapes(&config, None);
        let added = scrapes
            .add(
                &EndpointRequest {
                    preset: "generic".into(),
                    name: Some("queue".into()),
                    url: Some(url),
                    enabled: true,
                    ..EndpointRequest::default()
                },
                Some("token:k1"),
            )
            .await
            .unwrap();
        let writer = Arc::new(MemoryMetricWriter::default());
        let running = start(scrapes.clone(), writer.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while writer.written().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!writer.written().is_empty(), "the first cycle runs at once");
        running.stop(Instant::now() + Duration::from_secs(5)).await;
        let listed = scrapes.list().await.unwrap();
        let stored = listed.endpoints.iter().find(|e| e.id == added.id).unwrap();
        assert_eq!(stored.last_error, None);
        assert_eq!(stored.last_samples, Some(1));
        assert!(listed.scraping);
    }
}
