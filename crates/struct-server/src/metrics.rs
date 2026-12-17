//! Where the server writes metric points of its own ([`MetricWriter`]): where ingest hands
//! telemetry on. Without Kafka, the collector's OTLP/HTTP receiver at `STRUCT_COLLECTOR_URL`
//! (`/v1/metrics`, as protobuf); with `STRUCT_KAFKA_BROKERS`, ingest's `otlp-metrics-proto` topic,
//! which the collector reads into ClickHouse. Each write is one attempt, as the Observation
//! consumer's single writes are: acknowledged by a 2xx from the collector, or by the brokers.

use std::sync::Arc;

use struct_api::store::telemetry::{MetricWriter, WriteFuture};
use struct_observations::collector::CollectorSink;
use struct_observations::sink::{OtlpSink, Signal};

use crate::config::Config;
use crate::kafka::KafkaQueue;

/// Where the points go.
enum Destination {
    Collector(CollectorSink),
    Kafka(Arc<KafkaQueue>),
}

/// The server's [`MetricWriter`], over the collector or the operator's Kafka.
pub struct OtlpMetricWriter {
    destination: Destination,
}

impl OtlpMetricWriter {
    /// The writer `config` names: Kafka's metrics topic when brokers are set, through `producer`
    /// when this process already has one (ingest's) and a producer of its own otherwise; else the
    /// collector.
    pub fn for_server(
        config: &Config,
        producer: Option<Arc<KafkaQueue>>,
    ) -> Result<OtlpMetricWriter, String> {
        let destination = match &config.kafka {
            Some(settings) => Destination::Kafka(match producer {
                Some(producer) => producer,
                None => Arc::new(KafkaQueue::new(settings)?),
            }),
            None => Destination::Collector(CollectorSink::new(&config.collector_url)?),
        };
        Ok(OtlpMetricWriter { destination })
    }

    /// Where the points go, as log lines name it.
    pub fn name(&self) -> &'static str {
        match &self.destination {
            Destination::Collector(sink) => OtlpSink::<()>::name(sink, Signal::Metrics),
            Destination::Kafka(queue) => queue.name(Signal::Metrics),
        }
    }
}

impl MetricWriter for OtlpMetricWriter {
    fn write_metrics(&self, request: Vec<u8>) -> WriteFuture<'_> {
        Box::pin(async move {
            match &self.destination {
                Destination::Collector(sink) => {
                    sink.write_once(&(), Signal::Metrics, &request).await
                }
                Destination::Kafka(queue) => queue.write_once(&(), Signal::Metrics, &request).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::Router;

    use super::*;

    fn config(collector: &str) -> Config {
        let collector = collector.to_owned();
        Config::from_vars(move |name| match name {
            crate::config::POSTGRES_URL => Some("postgresql://struct@db/struct".into()),
            crate::config::COLLECTOR_URL => Some(collector.clone()),
            _ => None,
        })
        .unwrap()
    }

    /// A collector's `/v1/metrics` that answers `status` and keeps what it was sent.
    async fn collector(status: StatusCode) -> (String, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        let app = Router::new().route(
            "/v1/metrics",
            post(move |headers: HeaderMap, body: Bytes| {
                let kept = kept.clone();
                async move {
                    let kind = headers
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    kept.lock().unwrap().push((kind, body.to_vec()));
                    status
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), seen)
    }

    #[tokio::test]
    async fn without_kafka_points_go_to_the_collectors_metrics_receiver_as_protobuf() {
        let (url, seen) = collector(StatusCode::OK).await;
        let writer = OtlpMetricWriter::for_server(&config(&url), None).unwrap();
        assert_eq!(writer.name(), "the collector's /v1/metrics");
        assert_eq!(writer.unconfigured(), None);
        writer.write_metrics(vec![10, 0]).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [("application/x-protobuf".to_owned(), vec![10, 0])]
        );
    }

    #[tokio::test]
    async fn a_collector_that_does_not_acknowledge_fails_the_write_once() {
        let (url, seen) = collector(StatusCode::SERVICE_UNAVAILABLE).await;
        let writer = OtlpMetricWriter::for_server(&config(&url), None).unwrap();
        let error = writer.write_metrics(vec![1]).await.unwrap_err();
        assert!(error.contains("503"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1, "one attempt, no retry");
    }
}
