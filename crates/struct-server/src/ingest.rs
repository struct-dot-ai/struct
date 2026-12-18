//! The ingest role: one installation's admission, OTLP forwarded to the collector, and all-native
//! Observation batches handed to the in-process queue, which the Observation consumer reads beside
//! it ([`crate::observations`]). With `STRUCT_KAFKA_BROKERS` set, both go to the operator's Kafka
//! instead ([`crate::kafka`]), and the consumer reads the batches there.
//!
//! It is ingest's library put together as its one-installation example does: the shared pipeline
//! with [`Installation`] for admission, whose keys are [`IngestKeys`] over the key store the API
//! manages, and a sink that forwards OTLP to the collector and queues all-native batches in
//! process, or writes both to Kafka. The limits that protect the process (body sizes, gzip,
//! requests in flight) are the pipeline's own; nothing is refused for its volume.
//!
//! Compact Observation batches decode against the encoding definitions publishing stored in
//! PostgreSQL ([`crate::definitions`]), kept in memory once read.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use struct_api::auth::signing::Verifier;
use struct_api::store::KeyStore;
use struct_api::time::SystemClock;
use struct_ingest::in_process::{self, InProcessQueue};
use struct_ingest::installation::Installation;
use struct_ingest::observations::{DefinitionStore, Definitions};
use struct_ingest::queue::RecordQueue;
use struct_ingest::sink::Sink;
use struct_ingest::state::Ingest;
use struct_ingest::{native_batches, routes, telemetry};
use struct_observations::definitions::Lookup;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;
use tracing_appender::non_blocking::ErrorCounter;

use crate::config::Config;
use crate::kafka::KafkaQueue;
use crate::keys::IngestKeys;
use crate::logging::LogRole;
use crate::observations::Consumer;
use crate::server::in_role;
use crate::stores::StartError;

/// How long a send waits for room in the in-process queue before its sender gets a retryable
/// 503, as the Kafka producer waits for room in its buffer.
pub const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long one forward to the collector may take.
pub const COLLECTOR_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the stop waits for records still in flight to Kafka: those of requests that were
/// still open at the drain deadline, whose senders got no answer.
const KAFKA_FLUSH: Duration = Duration::from_secs(1);

/// The running role.
pub struct IngestRole {
    state: Arc<Ingest<Installation>>,
    /// The in-process queue of all-native batches, without Kafka.
    queue: Option<Arc<InProcessQueue>>,
    /// The producer ingest writes through, when it writes to Kafka.
    kafka: Option<Arc<KafkaQueue>>,
    /// Ingest's own tasks: the totals line, and the watch on the batch queue.
    background: Vec<JoinHandle<()>>,
    /// The Observation consumer, which reads the batches.
    pub consumer: Consumer,
}

impl IngestRole {
    /// Start ingest, and the Observation consumer on its batches, reading the consumer's
    /// definitions through `encodings`. With `kafka`, ingest writes OTLP and batches there, and the
    /// consumer reads the batches there.
    #[allow(clippy::too_many_arguments)]
    pub fn start<L: Lookup + 'static>(
        config: &Config,
        keys: Arc<dyn KeyStore>,
        verifier: Verifier,
        definitions: Arc<dyn DefinitionStore<()>>,
        encodings: L,
        dropped_lines: ErrorCounter,
        kafka: Option<Arc<KafkaQueue>>,
    ) -> Result<IngestRole, StartError> {
        let (sink, queue, records) = match &kafka {
            Some(kafka) => (Sink::Queue(kafka.clone()), None, None),
            None => {
                let (queue, records) =
                    in_process::channel(config.ingest.queue_bytes, ENQUEUE_TIMEOUT);
                let queue = Arc::new(queue);
                let sink = Sink::CollectorAndBatches {
                    http_client: reqwest::Client::builder()
                        .timeout(COLLECTOR_TIMEOUT)
                        .build()
                        .map_err(|error| {
                            StartError::Other(format!("ingest's client for the collector: {error}"))
                        })?,
                    collector_url: config.collector_url.clone(),
                    batches: queue.clone(),
                };
                (sink, Some(queue), Some(records))
            }
        };
        let admission = Installation::new(Arc::new(IngestKeys::new(
            keys,
            verifier,
            config.installation_id.clone(),
            Arc::new(SystemClock),
        )));
        let state = Ingest::new(
            admission,
            sink,
            Definitions::new(definitions, None),
            config.ingest.max_in_flight,
            config.ingest.native_batches,
        )
        .with_gzip_bodies(config.ingest.gzip_bodies);
        let state = Arc::new(match &queue {
            Some(queue) => state.refuse_batches_while_queue_full(queue.clone()),
            None => state,
        });
        let mut background = vec![tokio::spawn(
            telemetry::log_totals_every(state.clone(), dropped_lines)
                .instrument(LogRole::Ingest.span()),
        )];
        background.extend(native_batches::watch(&state));
        if let Some(ms) = std::env::var("STRUCT_SCRATCH_SAMPLE_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            let (state, queue) = (state.clone(), queue.clone());
            background.push(tokio::spawn(async move {
                use std::sync::atomic::Ordering::Relaxed;
                use struct_observations::diag as d;
                let tick = 100.0 / 1000.0;
                let _ = tick;
                let mut every = tokio::time::interval(Duration::from_millis(ms));
                let start = std::time::Instant::now();
                loop {
                    every.tick().await;
                    let cpu = std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| {
                        let rest = &s[s.rfind(')')? + 2..];
                        let f: Vec<&str> = rest.split(' ').collect();
                        Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
                    }).unwrap_or(0);
                    tracing::info!(
                        target: "diag",
                        t_ms = start.elapsed().as_millis() as u64,
                        q = queue.as_ref().map_or(0, |q| q.queued_bytes()),
                        req_free = state.request_permits.available_permits(),
                        gzip_free = state.gzip_permits.available_permits(),
                        check_free = state.native_check_permits.available_permits(),
                        rqf = state.refused_queue_full.load(Relaxed),
                        rcap = state.refused_at_capacity.load(Relaxed),
                        unp_free = d::UNPACKED_FREE_KIB.load(Relaxed),
                        unp_wait = d::UNPACKED_WAITERS.load(Relaxed),
                        inflight = d::BATCHES_IN_FLIGHT.load(Relaxed),
                        batch_max = d::BATCH_MAX_MS.swap(0, Relaxed),
                        ins_open = d::INSERTS_OPEN.load(Relaxed),
                        ins_max = d::INSERT_MAX_MS.swap(0, Relaxed),
                        ins_done = d::INSERTS_DONE.load(Relaxed),
                        ins_rows = d::INSERT_ROWS.load(Relaxed),
                        obj_wait_us = d::OBJ_WAIT_MAX_US.swap(0, Relaxed),
                        obj_free = d::OBJ_FREE_KIB.load(Relaxed),
                        cpu_ticks = cpu,
                        loop_us = d::LOOP_POLL_US.load(Relaxed),
                        bridge_wait_us = d::BRIDGE_WAIT_MAX_US.swap(0, Relaxed),
                        chan_free = d::CHANNEL_FREE.load(Relaxed),
                        bridge_sent = d::BRIDGE_SENT.load(Relaxed),
                        loop_taken = d::LOOP_TAKEN.load(Relaxed),
                        "diag sample"
                    );
                }
            }));
        }
        let consumer = {
            let _role = LogRole::Observations.span().entered();
            match (records, &kafka, &config.kafka) {
                (Some(records), _, _) => Consumer::start(records, config, encodings)?,
                (None, Some(producer), Some(settings)) => {
                    Consumer::start_on_kafka(settings, producer.clone(), config, encodings)?
                }
                (None, _, _) => {
                    return Err(StartError::Other(
                        "ingest writes to Kafka without its settings".into(),
                    ))
                }
            }
        };
        let _role = LogRole::Ingest.span().entered();
        let writes_to = match (&kafka, &config.kafka) {
            (Some(_), Some(settings)) => format!(
                "Kafka at {}, topics {}*",
                settings.brokers.join(","),
                settings.topic_prefix
            ),
            _ => format!(
                "the collector at {}, and batches to the in-process queue",
                config.collector_url
            ),
        };
        tracing::info!(
            writes_to,
            max_in_flight = config.ingest.max_in_flight,
            queue_bytes = queue.as_ref().map(|_| config.ingest.queue_bytes),
            gzip_bodies = config.ingest.gzip_bodies,
            cores = config.ingest.machine.cores,
            memory_bytes = config.ingest.machine.memory_bytes,
            native_batches = config.ingest.native_batches,
            "ingest is ready to serve"
        );
        Ok(IngestRole {
            state,
            queue,
            kafka,
            background,
            consumer,
        })
    }

    /// Ingest's routes, each request in ingest's log span.
    pub fn router(&self) -> Router {
        in_role(routes::router(self.state.clone()), LogRole::Ingest)
    }

    /// After the listeners have drained: stop ingest's own tasks and let go of its state, so the
    /// queue's sending half closes, then give the consumer until `deadline` to write what is
    /// queued. A connection still open past the drain keeps the state, and with it the queue,
    /// until the process ends. With Kafka, give the records in flight up to a second to reach the
    /// brokers, then stop the consumer after its batch in flight.
    pub async fn stop(mut self, deadline: Instant) {
        for task in self.background.drain(..) {
            task.abort();
            let _ = task.await;
        }
        match &self.queue {
            Some(queue) => tracing::info!(
                queued_bytes = queue.queued_bytes(),
                "ingest stopped; the Observation consumer writes what is queued"
            ),
            None => tracing::info!(
                "ingest stopped; the Observation consumer finishes its batch in flight"
            ),
        }
        drop(self.state);
        drop(self.queue);
        if let Some(kafka) = self.kafka.take() {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(KAFKA_FLUSH);
            // The flush waits its turn in the blocking pool; the stop does not wait past its
            // deadline for it.
            let flush = tokio::task::spawn_blocking(move || kafka.flush(wait));
            let _ = tokio::time::timeout_at(deadline, flush).await;
        }
        self.consumer
            .stop(deadline)
            .instrument(LogRole::Observations.span())
            .await;
    }
}
