//! The operator's Kafka or Redpanda, when `STRUCT_KAFKA_BROKERS` is set: its topics, the producer
//! ingest and the Observation consumer write through, the consumer's source, and the settings
//! every client of it shares.
//!
//! - **Topics** ([`topics`]). One per OTLP signal and encoding, named as ingest names them
//!   (`otlp-traces-proto`, `otlp-logs-json`, ...), and `observation-batches`, each after
//!   `STRUCT_KAFKA_TOPIC_PREFIX`. Every start where ingest runs, and `struct-server migrate`, makes
//!   the missing ones ([`ensure_topics`]): [`PARTITIONS`] partitions, the brokers' default
//!   replication, and room for the largest record ingest writes. A topic that exists is used as it
//!   is.
//! - **The producer** ([`KafkaQueue`]). A record counts as written once every in-sync replica has
//!   it (`acks=all`, idempotent), and only then does ingest answer its sender, or the consumer
//!   acknowledge the batch the record came from. An Observation batch's record is keyed by its
//!   batch seed, so a batch sent again goes to the same partition; other records have no key, and
//!   spread over the partitions.
//! - **The Observation consumer's source** ([`KafkaSource`]). The batch topic, read as one consumer
//!   group the copies share: a batch's offset is committed once everything it produced is
//!   acknowledged. Its health records and metric points go to ingest's protobuf topics for logs and
//!   metrics, where the collectors read them as they read ingest's own.
//! - **Readiness.** The brokers answer a request for a topic's metadata within the check's second.
//! - **What the client reports** ([`Reports`]): a refused login or a certificate that does not
//!   verify comes from librdkafka apart from any request's error. It is logged, and the start's
//!   message names the last one.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rdkafka::admin::{AdminClient, AdminOptions, NewTopic, TopicReplication};
use rdkafka::client::{ClientContext, DefaultClientContext};
use rdkafka::config::ClientConfig;
use rdkafka::consumer::{
    BaseConsumer, CommitMode, Consumer, ConsumerContext, Rebalance, StreamConsumer,
};
use rdkafka::error::{KafkaError, RDKafkaErrorCode};
use rdkafka::message::{BorrowedMessage, Header, Message, OwnedHeaders};
use rdkafka::producer::{FutureProducer, FutureRecord, Producer};
use rdkafka::topic_partition_list::TopicPartitionList;
use rdkafka::util::Timeout;
use struct_ingest::native_batches;
use struct_ingest::otlp_check::{Encoding, Signal};
use struct_ingest::queue::{self, QueueError, RecordQueue, SendFuture, TopicFuture};
use struct_observations::clickhouse::ClickHouse;
use struct_observations::fence::{Fence, Lease};
use struct_observations::process::Origin;
use struct_observations::sink::{self, OtlpSink, Refused};
use struct_observations::source::{Batch, BatchSource};
use tokio::time::Instant;

use crate::config::{self, Kafka};
use crate::stores::{StartError, Stopping};

/// Partitions in each topic Struct makes: up to this many copies of Struct read a topic at once.
pub const PARTITIONS: i32 = 12;

/// The largest record ingest writes, with room to spare: a body is at most 16 MiB once
/// decompressed. Each topic Struct makes takes records this large (`max.message.bytes`).
pub const MAX_RECORD_BYTES: usize = 20 * 1024 * 1024;

/// How long a record may wait for the brokers' acknowledgement before its send fails, and ingest
/// answers its sender with a retryable 503: librdkafka's `message.timeout.ms`.
///
/// librdkafka fails a record that has waited this long only when it next looks at the record's
/// broker. While that broker is down, it looks when it next tries to reach it, and it waits up to
/// 10 s between tries (`reconnect.backoff.max.ms`): its failure can come that much later. So a
/// send also stops waiting by itself, [`SEND_TIMEOUT`] after it began.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a send waits for room in the producer's buffer before it fails the same way.
const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);

/// The longest a send waits: for room in the buffer, then for the acknowledgement. Ingest's 503
/// comes by then, even when librdkafka's failure would come later.
const SEND_TIMEOUT: Duration = ENQUEUE_TIMEOUT.saturating_add(DELIVERY_TIMEOUT);

/// What the producer may hold of records not yet acknowledged.
const BUFFER_KBYTES: u32 = 64 * 1024;

/// How long one request for the topics' metadata waits for the brokers at the start.
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the brokers get to make the missing topics.
const CREATE_TIMEOUT: Duration = Duration::from_secs(30);

/// The topics ingest writes OTLP to, as ingest names them: one per signal and encoding.
pub fn otlp_topics() -> Vec<String> {
    [Signal::Traces, Signal::Metrics, Signal::Logs]
        .into_iter()
        .flat_map(|signal| {
            [Encoding::Protobuf, Encoding::Json].map(|encoding| queue::topic(signal, encoding))
        })
        .collect()
}

/// Every topic Struct writes to: ingest's OTLP topics, and the all-native Observation batches.
pub fn topics() -> Vec<String> {
    let mut topics = otlp_topics();
    topics.push(native_batches::TOPIC.to_string());
    topics
}

/// The consumer group of the copies' Observation consumers, after the prefix.
pub const OBSERVATIONS_GROUP: &str = "observations";

/// The topics the Observation consumer's OTLP requests go to: ingest's protobuf topics for logs
/// (health records) and metrics (metric points and the batches' own counts).
const LOGS_PROTO: &str = "otlp-logs-proto";
const METRICS_PROTO: &str = "otlp-metrics-proto";

/// The settings every client of the operator's Kafka shares: the brokers, how they are reached,
/// and the login.
pub fn client_config(kafka: &Kafka) -> ClientConfig {
    let mut client = ClientConfig::new();
    client
        .set("bootstrap.servers", kafka.brokers.join(","))
        .set("client.id", "struct-server")
        .set("security.protocol", kafka.protocol());
    if let Some(sasl) = &kafka.sasl {
        client
            .set("sasl.mechanism", sasl.mechanism)
            .set("sasl.username", &sasl.username)
            .set("sasl.password", sasl.password.expose());
    }
    match kafka.tls.as_ref().map(|tls| tls.ca_file.as_ref()) {
        Some(Some(file)) => {
            client.set("ssl.ca.location", file.display().to_string());
        }
        // The system's authorities. The client's OpenSSL is built into the binary and looks only
        // where it was built to look; probe has it find the system's bundle in the usual places,
        // such as /etc/ssl/certs/ca-certificates.crt.
        Some(None) => {
            client.set("ssl.ca.location", "probe");
        }
        None => {}
    }
    client
}

/// What librdkafka reports about reaching the brokers, apart from any request's own error: a
/// refused login, a certificate that does not verify, a broker that cannot be reached. Each report
/// is logged, and the last is kept for the start's message. A clone shares what it keeps, so the
/// one the client was made with can be read after.
#[derive(Clone, Default)]
pub struct Reports {
    last: Arc<Mutex<Option<String>>>,
    /// A consumer's: partitions were assigned to it since [`KafkaSource::handed_over`] last asked.
    assigned: Arc<AtomicBool>,
    /// A consumer's: the partitions it owns, and the events inserts it has sent for their batches.
    fence: Option<Arc<Fence>>,
}

impl Reports {
    /// The last report, if there was one.
    pub fn last(&self) -> Option<String> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The partitions a rebalance names.
fn partitions(list: &TopicPartitionList) -> Vec<u64> {
    list.elements()
        .iter()
        .filter_map(|element| u64::try_from(element.partition()).ok())
        .collect()
}

impl ConsumerContext for Reports {
    /// Before partitions are taken from this consumer, no events insert for their batches starts,
    /// and every one already sent settles: only then does the group move them, so the consumer they
    /// move to finds what this one stored. Meanwhile this holds the consumer's read, and the group
    /// waits for it to rejoin, up to `max.poll.interval.ms` (24 hours). A consumer the group removes
    /// first, past that limit or after its session to the brokers ends, still holds its sent
    /// inserts: its partitions move without waiting for them, and one of them can then store a
    /// batch the next owner writes as well.
    fn pre_rebalance(&self, _: &BaseConsumer<Self>, rebalance: &Rebalance<'_>) {
        if let (Rebalance::Revoke(list), Some(fence)) = (rebalance, &self.fence) {
            let partitions = partitions(list);
            off_the_runtime(|| fence.revoke(&partitions));
        }
    }

    fn post_rebalance(&self, _: &BaseConsumer<Self>, rebalance: &Rebalance<'_>) {
        if let Rebalance::Assign(list) = rebalance {
            if let Some(fence) = &self.fence {
                fence.assign(partitions(list));
            }
            self.assigned.store(true, Ordering::Release);
        }
    }
}

impl ClientContext for Reports {
    fn error(&self, error: KafkaError, reason: &str) {
        tracing::warn!(%error, reason, "the Kafka client reports a problem");
        // "All brokers are down" follows each broker's own failure, and says less than it.
        if error.rdkafka_error_code() != Some(RDKafkaErrorCode::AllBrokersDown) {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason.to_string());
        }
    }
}

/// A client could not be made from the settings: most often a certificate file it cannot read.
fn unusable(kafka: &Kafka, error: KafkaError) -> String {
    let file = kafka
        .tls
        .as_ref()
        .and_then(|tls| tls.ca_file.as_ref())
        .map(|file| format!(" ({} is {})", config::KAFKA_CA_FILE, file.display()))
        .unwrap_or_default();
    format!("no Kafka client could be made from the settings{file}: {error}")
}

/// Make the topics in `topics` that are missing, with the prefix, waiting up to `wait` while the
/// brokers do not answer. Another copy making one at the same moment is no failure.
pub async fn ensure_topics(
    kafka: &Kafka,
    topics: &[String],
    wait: Duration,
    stopping: &Stopping,
) -> Result<(), StartError> {
    // A producer asks for the metadata: its thread serves what the client reports (a refused login,
    // a certificate that does not verify), and the admin client's thread does not.
    let reports = Reports::default();
    let probe: FutureProducer<Reports> = client_config(kafka)
        .create_with_context(reports.clone())
        .map_err(|error| StartError::Other(unusable(kafka, error)))?;
    let wanted: Vec<String> = topics
        .iter()
        .map(|topic| format!("{}{topic}", kafka.topic_prefix))
        .collect();
    let started = Instant::now();
    let mut attempts = 0u32;
    let existing = loop {
        attempts += 1;
        let asking = probe.clone();
        let answer = tokio::select! {
            biased;
            () = stopping.wait() => return Err(StartError::Stopped),
            answer = tokio::task::spawn_blocking(move || {
                asking.client().fetch_metadata(None, Timeout::After(METADATA_TIMEOUT))
            }) => answer,
        };
        let error = match answer {
            Ok(Ok(metadata)) => {
                break metadata
                    .topics()
                    .iter()
                    .filter(|topic| topic.error().is_none())
                    .map(|topic| topic.name().to_string())
                    .collect::<HashSet<String>>();
            }
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        // A refused login or an unverified certificate reaches the request only as a transport
        // failure: the client's own report says which.
        let error = match reports.last() {
            Some(reported) => format!("{error}; the client last reported: {reported}"),
            None => error,
        };
        let waited = started.elapsed();
        if waited >= wait {
            return Err(StartError::Other(format!(
                "Kafka gave no answer Struct could use: tried {} ({}) {attempts} times over {}s; \
                 the last attempt said: {error}",
                kafka.brokers.join(","),
                config::KAFKA_BROKERS,
                waited.as_secs()
            )));
        }
        let next = (Duration::from_millis(500) * 2u32.saturating_pow(attempts.saturating_sub(1)))
            .min(Duration::from_secs(5))
            .min(wait - waited);
        tracing::warn!(
            brokers = %kafka.brokers.join(","),
            attempt = attempts,
            %error,
            retry_in_ms = next.as_millis() as u64,
            "Kafka does not answer yet"
        );
        tokio::select! {
            biased;
            () = stopping.wait() => return Err(StartError::Stopped),
            () = tokio::time::sleep(next) => {}
        }
    };
    let missing: Vec<&String> = wanted
        .iter()
        .filter(|topic| !existing.contains(*topic))
        .collect();
    if missing.is_empty() {
        tracing::info!(topics = ?wanted, "the Kafka topics exist");
        return Ok(());
    }
    let max_bytes = MAX_RECORD_BYTES.to_string();
    let new: Vec<NewTopic<'_>> = missing
        .iter()
        .map(|topic| {
            // -1: the brokers' default replication factor.
            NewTopic::new(topic, PARTITIONS, TopicReplication::Fixed(-1))
                .set("max.message.bytes", &max_bytes)
        })
        .collect();
    let admin: AdminClient<DefaultClientContext> = client_config(kafka)
        .create()
        .map_err(|error| StartError::Other(unusable(kafka, error)))?;
    let options = AdminOptions::new().operation_timeout(Some(CREATE_TIMEOUT));
    let results = tokio::select! {
        biased;
        () = stopping.wait() => return Err(StartError::Stopped),
        results = admin.create_topics(&new, &options) => results,
    };
    if let Some(message) = not_made(results, &missing) {
        return Err(StartError::Other(message));
    }
    tracing::info!(
        topics = ?missing,
        partitions = PARTITIONS,
        "made the missing Kafka topics, with the brokers' default replication"
    );
    Ok(())
}

/// The start's message when the brokers did not make every missing topic, or `None` when they did
/// (a topic another copy made first counts as made): what they answered for each, what to do, and
/// the topics still to make. A topic refused for its replication factor needs another default
/// factor on the brokers, or more brokers up, not another right for Struct's login.
fn not_made(
    results: Result<Vec<rdkafka::admin::TopicResult>, KafkaError>,
    missing: &[&String],
) -> Option<String> {
    let mut refused = Vec::new();
    let mut unmade = Vec::new();
    let (mut replication, mut other) = (false, false);
    match results {
        Ok(results) => {
            for result in results {
                match result {
                    Ok(_) | Err((_, RDKafkaErrorCode::TopicAlreadyExists)) => {}
                    Err((topic, code)) => {
                        if code == RDKafkaErrorCode::InvalidReplicationFactor {
                            replication = true;
                        } else {
                            other = true;
                        }
                        refused.push(format!("{topic}: {code}"));
                        unmade.push(topic);
                    }
                }
            }
        }
        Err(error) => {
            other = true;
            refused.push(error.to_string());
            unmade.extend(missing.iter().map(|topic| topic.to_string()));
        }
    }
    if refused.is_empty() {
        return None;
    }
    let mut advice = Vec::new();
    if replication {
        // Kafka refuses a factor above the brokers that are up. Redpanda also refuses one below its
        // minimum_topic_replications, and takes only odd factors.
        advice.push(format!(
            "The brokers refused the replication factor Struct makes each topic with, which is \
             their own default: either it asks for more brokers than are up, or, on Redpanda, it \
             is below minimum_topic_replications. Set that default (default.replication.factor on \
             Kafka, default_topic_replications on Redpanda) to a factor the brokers accept: no \
             more than the brokers that are up, at least that minimum, and odd on Redpanda. Or \
             make the topics yourself, with such a factor and at least \
             max.message.bytes={MAX_RECORD_BYTES}"
        ));
    }
    if other {
        advice.push(format!(
            "Make them, with at least max.message.bytes={MAX_RECORD_BYTES}, or let Struct's login \
             create topics"
        ));
    }
    Some(format!(
        "the Kafka topics could not all be made ({}). {}: {}",
        refused.join("; "),
        advice.join(". "),
        unmade.join(", ")
    ))
}

/// Ingest's records into the operator's Kafka. A send resolves once every in-sync replica has the
/// record.
pub struct KafkaQueue {
    producer: FutureProducer<Reports>,
    prefix: String,
    /// A topic of Struct's, which readiness asks the brokers about.
    probe: String,
    /// Whether a readiness probe of the brokers is queued or running, and what the last one found.
    probing: Arc<AtomicBool>,
    answered: Arc<AtomicBool>,
}

/// A readiness probe in progress: dropped when the probe ends, or with it when the blocking pool
/// never runs it, so the next check may start another.
struct Probing(Arc<AtomicBool>);

impl Drop for Probing {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl KafkaQueue {
    pub fn new(kafka: &Kafka) -> Result<KafkaQueue, String> {
        let producer = client_config(kafka)
            // Every in-sync replica has the record before the send resolves, and a retry after a
            // lost acknowledgement never writes it twice.
            .set("acks", "all")
            .set("enable.idempotence", "true")
            .set("compression.type", "zstd")
            .set("linger.ms", "5")
            // Records without a key: without this, each burst would go to one partition, which the
            // collector reads one record at a time.
            .set("sticky.partitioning.linger.ms", "0")
            .set("message.max.bytes", MAX_RECORD_BYTES.to_string())
            .set(
                "message.timeout.ms",
                DELIVERY_TIMEOUT.as_millis().to_string(),
            )
            .set("queue.buffering.max.kbytes", BUFFER_KBYTES.to_string())
            .create_with_context(Reports::default())
            .map_err(|error| unusable(kafka, error))?;
        Ok(KafkaQueue {
            producer,
            probe: format!("{}{}", kafka.topic_prefix, otlp_topics()[0]),
            prefix: kafka.topic_prefix.clone(),
            probing: Arc::new(AtomicBool::new(false)),
            answered: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the brokers answer with the metadata of one of Struct's topics within `timeout`.
    ///
    /// The request blocks a thread of the runtime's blocking pool, so only one runs at a time: a
    /// check that comes while one is queued or running takes the last answer instead, and a flood
    /// of `/readyz` never piles up blocking work. The probe lets go when it finishes, not when the
    /// check that started it gives up.
    pub async fn answers(&self, timeout: Duration) -> bool {
        if self.probing.swap(true, Ordering::AcqRel) {
            return self.answered.load(Ordering::Acquire);
        }
        let producer = self.producer.clone();
        let topic = self.probe.clone();
        let probing = Probing(self.probing.clone());
        let answered = self.answered.clone();
        let probe = tokio::task::spawn_blocking(move || {
            let _probing = probing;
            let found = producer
                .client()
                .fetch_metadata(Some(&topic), Timeout::After(timeout))
                .is_ok_and(|metadata| {
                    metadata
                        .topics()
                        .iter()
                        .any(|found| found.name() == topic && found.error().is_none())
                });
            answered.store(found, Ordering::Release);
            found
        });
        matches!(probe.await, Ok(true))
    }
}

impl KafkaQueue {
    /// One record on `topic` under the prefix, with `key` when given: the partitioner then puts
    /// every record with that key on one partition.
    fn produce<'a>(
        &'a self,
        topic: &'a str,
        key: Option<&'a [u8]>,
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a> {
        Box::pin(async move {
            let topic = format!("{}{topic}", self.prefix);
            let headers = headers.iter().fold(
                OwnedHeaders::new_with_capacity(headers.len()),
                |headers, (key, value)| {
                    headers.insert(Header {
                        key,
                        value: Some(value.as_str()),
                    })
                },
            );
            let mut record: FutureRecord<'_, [u8], [u8]> =
                FutureRecord::to(&topic).payload(body).headers(headers);
            if let Some(key) = key {
                record = record.key(key);
            }
            let sent = tokio::time::timeout(
                SEND_TIMEOUT,
                self.producer.send(record, Timeout::After(ENQUEUE_TIMEOUT)),
            )
            .await;
            match sent {
                Ok(Ok(_)) => Ok(()),
                Ok(Err((
                    KafkaError::MessageProduction(RDKafkaErrorCode::MessageSizeTooLarge),
                    _,
                ))) => Err(QueueError::TooLarge),
                Ok(Err((error, _))) => Err(QueueError::Unavailable(error.to_string())),
                // librdkafka still holds the record, and fails it when it next looks: see
                // DELIVERY_TIMEOUT.
                Err(_) => Err(QueueError::Unavailable(format!(
                    "the brokers had not acknowledged the record {} s after the send began",
                    SEND_TIMEOUT.as_secs()
                ))),
            }
        })
    }
}

impl RecordQueue for KafkaQueue {
    fn send<'a>(
        &'a self,
        topic: &'a str,
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a> {
        self.produce(topic, None, headers, body)
    }

    fn send_keyed<'a>(
        &'a self,
        topic: &'a str,
        key: &'a [u8],
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a> {
        self.produce(topic, Some(key), headers, body)
    }

    /// Wait up to `timeout` for the records still in flight. It blocks.
    fn flush(&self, timeout: Duration) {
        if self.producer.flush(Timeout::After(timeout)).is_err() {
            tracing::warn!(
                in_flight = self.producer.in_flight_count(),
                "records were still in flight to Kafka at the stop"
            );
        }
    }

    fn topic_visible<'a>(&'a self, topic: &'a str) -> TopicFuture<'a> {
        let producer = self.producer.clone();
        let topic = format!("{}{topic}", self.prefix);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let metadata = producer
                    .client()
                    .fetch_metadata(Some(&topic), Timeout::After(METADATA_TIMEOUT))
                    .map_err(|error| error.to_string())?;
                Ok(metadata.topics().iter().any(|found| {
                    found.name() == topic
                        && found.error().is_none()
                        && !found.partitions().is_empty()
                }))
            })
            .await
            .map_err(|error| error.to_string())?
        })
    }
}

/// The topic of the consumer's OTLP requests of `signal`, without the prefix.
fn output_topic(signal: sink::Signal) -> &'static str {
    match signal {
        sink::Signal::Logs => LOGS_PROTO,
        sink::Signal::Metrics => METRICS_PROTO,
    }
}

/// What the producer's delivery comes to: whether the brokers acknowledged the record.
pub type Delivered = Pin<Box<dyn Future<Output = bool> + Send>>;

/// The Observation consumer's OTLP requests, written to ingest's protobuf topics for the collectors.
impl OtlpSink<()> for KafkaQueue {
    type Delivery = Delivered;

    fn submit(&self, _: &(), signal: sink::Signal, request: &[u8]) -> Result<Delivered, Refused> {
        let topic = format!("{}{}", self.prefix, output_topic(signal));
        let record: FutureRecord<'_, (), [u8]> = FutureRecord::to(&topic).payload(request);
        match self.producer.send_result(record) {
            Ok(delivery) => Ok(Box::pin(async move { matches!(delivery.await, Ok(Ok(_))) })),
            Err((KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull), _)) => {
                Err(Refused::Full)
            }
            Err(_) => Err(Refused::Failed),
        }
    }

    async fn write_once(&self, _: &(), signal: sink::Signal, request: &[u8]) -> Result<(), String> {
        let topic = format!("{}{}", self.prefix, output_topic(signal));
        let record: FutureRecord<'_, (), [u8]> = FutureRecord::to(&topic).payload(request);
        self.producer
            .send(record, Timeout::After(ENQUEUE_TIMEOUT))
            .await
            .map(|_| ())
            .map_err(|(error, _)| error.to_string())
    }

    fn name(&self, signal: sink::Signal) -> &'static str {
        output_topic(signal)
    }
}

/// The all-native Observation batches in Kafka, read as the consumer group the copies share: one
/// batch at a time, its offset committed once everything it produced is acknowledged. A batch not
/// committed when its copy stops or dies is read again by the copy its partition moves to.
///
/// A commit, and the close that leaves the group, wait for the group's coordinator for as long as
/// it takes to answer. Neither holds a thread the runtime's other tasks need: a coordinator that
/// does not answer holds up this consumer alone, not the API, ingest or the stop.
pub struct KafkaSource {
    /// Taken only to be closed, on a thread of its own.
    consumer: Option<StreamConsumer<Reports>>,
    reports: Reports,
    topic: String,
}

impl KafkaSource {
    /// Join the group and subscribe to the batch topic, for batches `writer` writes: the combining
    /// writer the fence is made for ([`Fence::for_writer`]).
    pub fn subscribe(kafka: &Kafka, writer: &ClickHouse) -> Result<KafkaSource, String> {
        let reports = Reports {
            fence: Some(Fence::for_writer(writer)?),
            ..Reports::default()
        };
        let consumer: StreamConsumer<Reports> = source_config(kafka)
            .create_with_context(reports.clone())
            .map_err(|error| unusable(kafka, error))?;
        let topic = format!("{}{}", kafka.topic_prefix, native_batches::TOPIC);
        consumer
            .subscribe(&[&topic])
            .map_err(|error| format!("subscribing to {topic}: {error}"))?;
        Ok(KafkaSource {
            consumer: Some(consumer),
            reports,
            topic,
        })
    }

    /// The topic it reads, with the prefix.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Close the consumer, which leaves the group, and resolve once it has. A source dropped
    /// without this closes the same way, with nothing waiting for it.
    pub async fn close(mut self) {
        if let Some(closed) = self.close_elsewhere() {
            let _ = closed.await;
        }
    }

    fn consumer(&self) -> &StreamConsumer<Reports> {
        self.consumer
            .as_ref()
            .expect("the consumer is taken only when the source closes")
    }

    /// Hand the consumer to a thread that closes it: dropping it waits until the group has let it
    /// go.
    fn close_elsewhere(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let consumer = self.consumer.take()?;
        let (done, closed) = tokio::sync::oneshot::channel();
        let closing = std::thread::Builder::new()
            .name("struct-kafka-close".into())
            .spawn(move || {
                drop(consumer);
                let _ = done.send(());
            });
        match closing {
            Ok(_) => Some(closed),
            Err(error) => {
                // The consumer went with the thread that could not start, and closed here.
                tracing::warn!(%error, "no thread to close the Kafka consumer on");
                None
            }
        }
    }
}

impl Drop for KafkaSource {
    fn drop(&mut self) {
        let _ = self.close_elsewhere();
    }
}

/// Run `wait`, which blocks until librdkafka answers, without holding up the runtime: on the
/// server's multi-threaded runtime this thread first hands its other tasks to another, so even one
/// worker keeps serving. Anywhere else `wait` runs as it is.
fn off_the_runtime<T>(wait: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(wait),
        _ => wait(),
    }
}

/// The batch topic's consumer: offsets committed by hand, each once its batch is acknowledged.
fn source_config(kafka: &Kafka) -> ClientConfig {
    let mut consumer = client_config(kafka);
    consumer
        .set("group.id", group(kafka))
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("auto.offset.reset", "earliest")
        // A copy that dies holds its partitions until 10 seconds pass without its heartbeat, as
        // the collector's groups do: the batches it took then move as soon as its telemetry.
        .set("session.timeout.ms", "10000")
        // A batch waiting out a ClickHouse or PostgreSQL outage keeps its partitions here
        // (librdkafka's longest interval, 24 hours) rather than hand them to a copy that would
        // wait the same way. Past it, the commit fails and the batch is read again.
        .set("max.poll.interval.ms", "86400000");
    consumer
}

/// The consumer group of the copies' Observation consumers.
pub fn group(kafka: &Kafka) -> String {
    format!("{}{OBSERVATIONS_GROUP}", kafka.topic_prefix)
}

/// One record of the batch topic. One installation's batches carry nothing for the deployment.
pub struct KafkaBatch<'a> {
    message: BorrowedMessage<'a>,
    arrival_time_unix_ms: u64,
    lease: Option<Lease>,
}

impl Batch for KafkaBatch<'_> {
    type Context = ();

    fn payload(&self) -> &[u8] {
        self.message.payload().unwrap_or_default()
    }

    fn origin(&self) -> Origin {
        Origin {
            partition: u64::try_from(self.message.partition()).unwrap_or_default(),
            offset: u64::try_from(self.message.offset()).unwrap_or_default(),
            arrival_time_unix_ms: self.arrival_time_unix_ms,
        }
    }

    fn context(&self) -> &() {
        &()
    }

    fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }
}

impl BatchSource for KafkaSource {
    type Context = ();
    type Batch<'a> = KafkaBatch<'a>;

    async fn next(&self) -> Result<Option<KafkaBatch<'_>>, String> {
        let message = self
            .consumer()
            .recv()
            .await
            .map_err(|error| error.to_string())?;
        // The record's time is when ingest wrote it, just before it answered the batch's sender.
        let arrival_time_unix_ms = message
            .timestamp()
            .to_millis()
            .and_then(|ms| u64::try_from(ms).ok())
            .unwrap_or_default();
        // Read after the rebalance that assigned its partition: librdkafka hands out no record of
        // a partition before its assignment, nor one fetched under an earlier assignment after.
        let lease = self
            .reports
            .fence
            .as_ref()
            .map(|fence| fence.lease(u64::try_from(message.partition()).unwrap_or_default()));
        Ok(Some(KafkaBatch {
            message,
            arrival_time_unix_ms,
            lease,
        }))
    }

    fn acknowledge(&self, batch: &KafkaBatch<'_>) {
        let committed = off_the_runtime(|| {
            self.consumer()
                .commit_message(&batch.message, CommitMode::Sync)
        });
        if let Err(error) = committed {
            // A later batch's commit on the same partition covers this one too.
            tracing::warn!(
                %error,
                partition = batch.message.partition(),
                offset = batch.message.offset(),
                "an Observation batch was written but its offset was not committed: it may be read again"
            );
        }
    }

    /// A rebalance assigns partitions within a read, before their first record is handed out.
    fn handed_over(&self) -> bool {
        self.reports.assigned.swap(false, Ordering::AcqRel)
    }

    fn stop(&self) {
        // Leaving the group now hands its partitions to another copy at once.
        off_the_runtime(|| self.consumer().unsubscribe());
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config::{KafkaSasl, KafkaTls, Secret};

    fn kafka() -> Kafka {
        Kafka {
            brokers: vec!["kafka-1:9092".into(), "kafka-2:9092".into()],
            topic_prefix: "struct-".into(),
            tls: None,
            sasl: None,
        }
    }

    #[tokio::test]
    async fn a_readiness_check_takes_the_last_answer_while_a_probe_runs() {
        let mut settings = kafka();
        // Nothing listens on the discard port: a probe finds no broker.
        settings.brokers = vec!["127.0.0.1:9".into()];
        let queue = KafkaQueue::new(&settings).expect("a producer is made");
        // A probe is queued or running: the check answers at once, with the last answer.
        queue.probing.store(true, Ordering::Release);
        queue.answered.store(true, Ordering::Release);
        let started = Instant::now();
        assert!(queue.answers(Duration::from_secs(30)).await);
        assert!(started.elapsed() < Duration::from_secs(1));
        // None is: the check probes, finds no broker, keeps that answer and lets go.
        queue.probing.store(false, Ordering::Release);
        assert!(!queue.answers(Duration::from_millis(200)).await);
        assert!(!queue.answered.load(Ordering::Acquire));
        assert!(!queue.probing.load(Ordering::Acquire));
    }

    /// A send the brokers do not acknowledge fails by `SEND_TIMEOUT` by itself, so ingest's 503
    /// comes by then: librdkafka's own failure may come up to one of its reconnect waits later.
    #[tokio::test(start_paused = true)]
    async fn a_send_the_brokers_do_not_acknowledge_fails_by_its_own_bound() {
        let mut settings = kafka();
        // Nothing listens on the discard port: no broker acknowledges the record.
        settings.brokers = vec!["127.0.0.1:9".into()];
        let queue = KafkaQueue::new(&settings).expect("a producer is made");
        let started = Instant::now();
        // The test's clock is paused and jumps to the next timer whenever every task waits, so
        // the send's bound, or this test's a moment after it, comes at once: librdkafka's own
        // failure would take 10 real seconds.
        let sent = tokio::time::timeout(
            SEND_TIMEOUT + Duration::from_millis(1),
            queue.send("otlp-logs-json", &[], b"{}"),
        )
        .await;
        assert!(
            matches!(&sent, Ok(Err(QueueError::Unavailable(why))) if why.contains("11 s")),
            "{sent:?}"
        );
        assert!(started.elapsed() >= SEND_TIMEOUT);
    }

    #[test]
    fn the_consumers_outputs_are_ingests_protobuf_topics() {
        assert_eq!(
            output_topic(sink::Signal::Logs),
            queue::topic(Signal::Logs, Encoding::Protobuf)
        );
        assert_eq!(
            output_topic(sink::Signal::Metrics),
            queue::topic(Signal::Metrics, Encoding::Protobuf)
        );
        assert_eq!(topics().len(), 7);
        assert_eq!(topics()[6], "observation-batches");
        assert_eq!(group(&kafka()), "struct-observations");
    }

    /// The consumer is made on a runtime: it starts a task of its own.
    #[tokio::test]
    async fn the_batch_topic_is_read_as_one_group_committed_by_hand() {
        let mut prefixed = kafka();
        prefixed.topic_prefix = "obs.".into();
        let consumer = source_config(&prefixed);
        assert_eq!(consumer.get("group.id"), Some("obs.observations"));
        assert_eq!(consumer.get("enable.auto.commit"), Some("false"));
        assert_eq!(consumer.get("enable.auto.offset.store"), Some("false"));
        assert_eq!(consumer.get("auto.offset.reset"), Some("earliest"));
        assert_eq!(consumer.get("session.timeout.ms"), Some("10000"));
        assert_eq!(consumer.get("max.poll.interval.ms"), Some("86400000"));
        assert_eq!(
            consumer.get("bootstrap.servers"),
            Some("kafka-1:9092,kafka-2:9092")
        );
        // Joining and subscribing need no broker yet.
        let writer = ClickHouse::with_inserts(
            struct_observations::clickhouse::Settings {
                endpoint: "http://127.0.0.1:1".into(),
                username: "default".into(),
                password: String::new(),
                database: "default".into(),
                timeout: Duration::from_secs(30),
            },
            1,
        )
        .expect("a client is made")
        .combining(struct_observations::combine::Combine::OPEN_SOURCE);
        let source = KafkaSource::subscribe(&prefixed, &writer).expect("a consumer is made");
        assert!(
            KafkaSource::subscribe(&prefixed, &writer.clone()).is_err(),
            "a second source on the same writer is refused"
        );
        assert_eq!(source.topic(), "obs.observation-batches");
    }

    /// A commit waiting for a coordinator that does not answer holds its task alone: on a runtime
    /// of one worker, as on a container with one CPU, another task still runs meanwhile.
    #[test]
    fn a_wait_for_the_brokers_leaves_the_one_worker_to_the_other_tasks() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime is made");
        let (entered, waiting) = std::sync::mpsc::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        runtime.spawn(async move {
            off_the_runtime(move || {
                let _ = entered.send(());
                let _ = released.recv();
            });
        });
        waiting
            .recv_timeout(Duration::from_secs(10))
            .expect("the wait began");
        let (ran, answered) = std::sync::mpsc::channel::<()>();
        runtime.spawn(async move {
            let _ = ran.send(());
        });
        let other_task_ran = answered.recv_timeout(Duration::from_secs(10)).is_ok();
        let _ = release.send(());
        runtime.shutdown_timeout(Duration::from_secs(5));
        assert!(
            other_task_ran,
            "another task ran while the wait held its worker"
        );
        // Outside the multi-threaded runtime the wait runs as it is.
        assert_eq!(off_the_runtime(|| 7), 7);
    }

    #[test]
    fn topics_refused_for_their_replication_get_the_brokers_advice_not_the_logins() {
        // One broker, whose default replication factor is 3: what the brokers answer for each.
        let traces = "struct-otlp-traces-proto".to_string();
        let batches = "struct-observation-batches".to_string();
        let message = not_made(
            Ok(vec![
                Err((traces.clone(), RDKafkaErrorCode::InvalidReplicationFactor)),
                Err((batches.clone(), RDKafkaErrorCode::InvalidReplicationFactor)),
            ]),
            &[&traces, &batches],
        )
        .expect("the topics were refused");
        assert!(
            message.starts_with(
                "the Kafka topics could not all be made (struct-otlp-traces-proto: \
                 InvalidReplicationFactor (Broker: Invalid replication factor); \
                 struct-observation-batches: InvalidReplicationFactor"
            ),
            "{message}"
        );
        for expected in [
            "either it asks for more brokers than are up, or, on Redpanda, it is below \
             minimum_topic_replications",
            "(default.replication.factor on Kafka, default_topic_replications on Redpanda)",
            "no more than the brokers that are up, at least that minimum, and odd on Redpanda",
            "max.message.bytes=20971520: struct-otlp-traces-proto, struct-observation-batches",
        ] {
            assert!(
                message.contains(expected),
                "{expected:?} is not in {message}"
            );
        }
        assert!(!message.contains("login"), "{message}");
    }

    #[test]
    fn topics_refused_otherwise_keep_the_advice_to_make_them_or_let_the_login_create_them() {
        let traces = "struct-otlp-traces-proto".to_string();
        let message = not_made(
            Ok(vec![Err((
                traces.clone(),
                RDKafkaErrorCode::TopicAuthorizationFailed,
            ))]),
            &[&traces],
        )
        .expect("the topic was refused");
        assert!(
            message.ends_with(
                "Make them, with at least max.message.bytes=20971520, or let Struct's login \
                 create topics: struct-otlp-traces-proto"
            ),
            "{message}"
        );
        assert!(!message.contains("replication"), "{message}");
        // A topic made, or made by another copy at the same moment, is no refusal.
        let made = not_made(
            Ok(vec![
                Ok(traces.clone()),
                Err((traces.clone(), RDKafkaErrorCode::TopicAlreadyExists)),
            ]),
            &[&traces],
        );
        assert_eq!(made, None);
    }

    #[test]
    fn refusals_of_both_kinds_get_both_advices_once_and_name_only_the_topics_not_made() {
        let traces = "struct-otlp-traces-proto".to_string();
        let logs = "struct-otlp-logs-json".to_string();
        let metrics = "struct-otlp-metrics-proto".to_string();
        let batches = "struct-observation-batches".to_string();
        // One topic refused for its replication, one for the login's rights, one made, and one
        // another copy made first.
        let message = not_made(
            Ok(vec![
                Err((traces.clone(), RDKafkaErrorCode::InvalidReplicationFactor)),
                Err((logs.clone(), RDKafkaErrorCode::TopicAuthorizationFailed)),
                Ok(metrics.clone()),
                Err((batches.clone(), RDKafkaErrorCode::TopicAlreadyExists)),
            ]),
            &[&traces, &logs, &metrics, &batches],
        )
        .expect("two topics were refused");
        assert!(
            message.starts_with(
                "the Kafka topics could not all be made (struct-otlp-traces-proto: \
                 InvalidReplicationFactor (Broker: Invalid replication factor); \
                 struct-otlp-logs-json: TopicAuthorizationFailed (Broker: Topic authorization \
                 failed)). "
            ),
            "{message}"
        );
        for advice in [
            "The brokers refused the replication factor Struct makes each topic with",
            "or let Struct's login create topics",
        ] {
            assert_eq!(
                message.matches(advice).count(),
                1,
                "{advice:?} in {message}"
            );
        }
        assert!(
            message.ends_with("create topics: struct-otlp-traces-proto, struct-otlp-logs-json"),
            "{message}"
        );
        assert!(!message.contains(metrics.as_str()), "{message}");
        assert!(!message.contains(batches.as_str()), "{message}");
    }

    #[test]
    fn the_topics_are_ingests_names() {
        assert_eq!(
            otlp_topics(),
            [
                "otlp-traces-proto",
                "otlp-traces-json",
                "otlp-metrics-proto",
                "otlp-metrics-json",
                "otlp-logs-proto",
                "otlp-logs-json",
            ]
        );
    }

    #[test]
    fn the_client_takes_the_brokers_the_protocol_and_the_login() {
        let plain = client_config(&kafka());
        assert_eq!(
            plain.get("bootstrap.servers"),
            Some("kafka-1:9092,kafka-2:9092")
        );
        assert_eq!(plain.get("security.protocol"), Some("PLAINTEXT"));
        assert_eq!(plain.get("sasl.mechanism"), None);
        assert_eq!(plain.get("ssl.ca.location"), None);

        let mut secured = kafka();
        secured.tls = Some(KafkaTls {
            ca_file: Some(PathBuf::from("/run/secrets/ca.pem")),
        });
        secured.sasl = Some(KafkaSasl {
            mechanism: "SCRAM-SHA-256",
            username: "struct".into(),
            password: Secret::new("pw"),
        });
        let secured = client_config(&secured);
        assert_eq!(secured.get("security.protocol"), Some("SASL_SSL"));
        assert_eq!(secured.get("sasl.mechanism"), Some("SCRAM-SHA-256"));
        assert_eq!(secured.get("sasl.username"), Some("struct"));
        assert_eq!(secured.get("sasl.password"), Some("pw"));
        assert_eq!(secured.get("ssl.ca.location"), Some("/run/secrets/ca.pem"));

        // TLS without a file of its own: the system's bundle, found where the system keeps it.
        let mut system = kafka();
        system.tls = Some(KafkaTls { ca_file: None });
        let system = client_config(&system);
        assert_eq!(system.get("security.protocol"), Some("SSL"));
        assert_eq!(system.get("ssl.ca.location"), Some("probe"));
    }

    #[test]
    fn the_last_report_is_kept() {
        let reports = Reports::default();
        let kept = reports.clone();
        assert_eq!(reports.last(), None);
        reports.error(
            KafkaError::Global(RDKafkaErrorCode::BrokerTransportFailure),
            "kafka:9093/bootstrap: Connect to ipv4#10.0.0.1:9093 failed: Connection refused",
        );
        reports.error(
            KafkaError::Global(RDKafkaErrorCode::Authentication),
            "SASL authentication error: Authentication failed",
        );
        reports.error(
            KafkaError::Global(RDKafkaErrorCode::AllBrokersDown),
            "1/1 brokers are down",
        );
        assert_eq!(
            kept.last().as_deref(),
            Some("SASL authentication error: Authentication failed")
        );
    }

    #[test]
    fn a_ca_file_that_cannot_be_read_is_named() {
        let mut secured = kafka();
        secured.tls = Some(KafkaTls {
            ca_file: Some(PathBuf::from("/nonexistent/ca.pem")),
        });
        let error = KafkaQueue::new(&secured)
            .err()
            .expect("the file is missing");
        assert!(
            error.starts_with(
                "no Kafka client could be made from the settings (STRUCT_KAFKA_CA_FILE is \
                 /nonexistent/ca.pem)"
            ),
            "{error}"
        );
    }
}
