//! The Observation consumer in this process: it reads the all-native Observation batches ingest
//! queues, checks each record against its definition, and writes events and spans as typed rows to
//! ClickHouse, health records and metric points as OTLP to the collector, and each refused record
//! as a dead letter in ClickHouse (`struct-observations`).
//!
//! With `STRUCT_KAFKA_BROKERS` set, ingest writes the batches to Kafka instead, and the consumer
//! reads them there as the group the copies share ([`crate::kafka::KafkaSource`]): a batch's offset
//! is committed once it is written, and its OTLP goes to ingest's topics for the collectors. At the
//! stop it finishes the batch in flight and leaves the group; Kafka keeps the rest for the other
//! copies. Its commits and its close wait for the group's coordinator off the runtime's workers, so
//! a coordinator that does not answer holds neither the API nor the stop. The bridge, the channel
//! and the drain below are the in-process queue's.
//!
//! - **The bridge.** Ingest answers a batch's sender once the batch is in its in-process queue. A
//!   bridge takes the queued records in order, sends each body to the consumer's channel, and holds
//!   the record until the consumer acknowledges the batch as written. So ingest's queue counts a
//!   batch until its rows are stored, and its bound is the consumer's backlog too: a consumer that
//!   cannot write fills it, and ingest then answers new batches with its retryable 503.
//! - **Definitions** are read from PostgreSQL, from the `observation_encodings` table that
//!   publishing an Observation writes ([`PgEncodings`]), and cached by the consumer.
//! - **Stopping.** Once ingest has stopped and let go of its queue, the bridge hands over what is
//!   left and ends, and the consumer writes and acknowledges what its channel holds, then ends. If
//!   the stop's deadline comes first, the consumer finishes the batch in flight and stops; batches
//!   still queued are lost, as requests the collector accepted and has not yet written are.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use sqlx::{PgPool, Row};
use struct_ingest::in_process::Records;
use struct_observations::channel::{channel, BatchSender};
use struct_observations::clickhouse::{CatalogCache, ClickHouse, Settings};
use struct_observations::collector::CollectorSink;
use struct_observations::combine::Combine;
use struct_observations::dead_letter_table::ClickHouseDeadLetters;
use struct_observations::definitions::{Lookup, LookupFailed};
use struct_observations::installation::{Installation, InstallationCounts};
use struct_observations::run::{self, TypedWriter};
use struct_store::Schema;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Instrument;

use crate::config::{Config, Kafka};
use crate::kafka::{self, KafkaQueue, KafkaSource};
use crate::logging::LogRole;
use crate::stores::StartError;

/// How long one insert into ClickHouse may take.
const INSERT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one definition query may run before PostgreSQL cancels it.
const LOOKUP_TIMEOUT: &str = "5s";

/// The consumer, running: one task for the bridge and the consumer's loop.
pub struct Consumer {
    pub task: Option<JoinHandle<()>>,
    /// Tells the consumer to stop after the batch in flight, rather than write all it holds.
    stop: Option<oneshot::Sender<()>>,
    /// Whether the stop first lets the consumer write what it holds: the in-process queue's
    /// batches have nowhere else to go, and Kafka keeps its own.
    drains: bool,
    /// The typed writer's client, which shares its bounds.
    writer: ClickHouse,
}

fn failed(what: &str, error: String) -> StartError {
    StartError::Other(format!("the Observation consumer's {what}: {error}"))
}

/// The consumer's writers into ClickHouse: typed rows and dead letters. With `bounded`, the typed
/// writer holds at most the shared crate's inserts and bytes in flight; without, at most
/// `STRUCT_CLICKHOUSE_INSERTS_IN_FLIGHT` inserts and `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`
/// bytes of their bodies;
/// its event rows go through one combined writer, exactly once per batch seed ([`Combine`]).
fn writers(
    config: &Config,
    bounded: bool,
) -> Result<(TypedWriter, ClickHouseDeadLetters), StartError> {
    let settings = Settings {
        endpoint: config.clickhouse.url.clone(),
        username: config.clickhouse.user.clone(),
        password: config.clickhouse.password.expose().to_string(),
        database: config.clickhouse.database.clone(),
        timeout: INSERT_TIMEOUT,
    };
    // Both trust STRUCT_CLICKHOUSE_CA_FILE's certificate authorities as well as the public ones.
    let roots = config.clickhouse.authorities.certificates();
    let typed = TypedWriter {
        clickhouse: if bounded {
            ClickHouse::new(settings.clone())
        } else {
            ClickHouse::with_bounds(
                settings.clone(),
                config.clickhouse.inserts_in_flight,
                config.clickhouse.insert_bytes_in_flight,
            )
            .map(|clickhouse| {
                clickhouse.combining(
                    Combine::OPEN_SOURCE.within(config.clickhouse.insert_bytes_in_flight),
                )
            })
        }
        .and_then(|clickhouse| clickhouse.trusting(roots))
        .map(|clickhouse| clickhouse.flushing(config.clickhouse.flush))
        .map_err(|error| failed("ClickHouse client", error))?,
        catalogs: CatalogCache::default(),
    };
    let dead_letters = ClickHouseDeadLetters::new(settings)
        .and_then(|table| table.trusting(roots))
        .map_err(|error| failed("dead letter writer", error))?;
    Ok((typed, dead_letters))
}

impl Consumer {
    /// Start the consumer on ingest's queue, reading definitions through `lookup`.
    pub fn start<L: Lookup + 'static>(
        records: Records,
        config: &Config,
        lookup: L,
    ) -> Result<Consumer, StartError> {
        let (typed, dead_letters) = writers(config, false)?;
        let writer = typed.clickhouse.clone();
        let collector = CollectorSink::new(&config.collector_url)
            .map_err(|error| failed("collector client", error))?;
        let installation = Installation::new(lookup);
        let (sender, source) = channel(config.ingest.queue_bytes);
        let unpacked_bytes = config.ingest.unpacked_bytes;
        let queue_bytes = config.ingest.queue_bytes;
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(
            async move {
                let extra: usize = std::env::var("STRUCT_SCRATCH_CONSUMERS").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1) - 1;
                if extra == 0 {
                let consume = async {
                        let mut counts = InstallationCounts::default();
                        let stopped = async {
                            let _ = stopped.await;
                        };
                        run::run_window(
                            &source,
                            &installation,
                            &collector,
                            &dead_letters,
                            &mut counts,
                            &typed,
                            run::Window::UNBOUNDED,
                            unpacked_bytes,
                            stopped,
                        )
                        .await;
                    };
                    tokio::join!(bridge(records, sender), struct_observations::diag::Timed(Box::pin(consume)));
                } else {
                    drop((sender, source));
                    let mut senders = Vec::new();
                    let mut sources = Vec::new();
                    for _ in 0..=extra {
                        let (tx, rx) = channel(queue_bytes);
                        senders.push(tx);
                        sources.push(rx);
                    }
                    let shared = std::sync::Arc::new((installation, collector, dead_letters, typed));
                    let (stop_all, stopping) = tokio::sync::watch::channel(false);
                    let mut loops = Vec::new();
                    for source in sources {
                        let shared = shared.clone();
                        let mut stopping = stopping.clone();
                        loops.push(tokio::spawn(struct_observations::diag::Timed(Box::pin(async move {
                            let (installation, collector, dead_letters, typed) = &*shared;
                            let mut counts = InstallationCounts::default();
                            run::run_window(
                                &source,
                                installation,
                                collector,
                                dead_letters,
                                &mut counts,
                                typed,
                                run::Window::UNBOUNDED,
                                unpacked_bytes,
                                async move {
                                    let _ = stopping.wait_for(|stop| *stop).await;
                                },
                            )
                            .await;
                        })).in_current_span()));
                    }
                    let relay = async move {
                        let _ = stopped.await;
                        let _ = stop_all.send(true);
                    };
                    tokio::join!(bridge_many(records, senders), relay, async move {
                        for l in loops {
                            let _ = l.await;
                        }
                    });
                }
                tracing::info!("the Observation consumer wrote what was queued and stopped");
            }
            .instrument(LogRole::Observations.span()),
        );
        tracing::info!(
            channel_bytes = config.ingest.queue_bytes,
            unpacked_bytes,
            "the Observation consumer reads ingest's queue"
        );
        Ok(Consumer {
            task: Some(task),
            stop: Some(stop),
            drains: true,
            writer,
        })
    }

    /// Start the consumer on the batch topic in the operator's Kafka, as the group the copies
    /// share, reading definitions through `lookup`. Its OTLP requests go to ingest's topics
    /// through `outputs`, the producer ingest writes through.
    pub fn start_on_kafka<L: Lookup + 'static>(
        kafka: &Kafka,
        outputs: Arc<KafkaQueue>,
        config: &Config,
        lookup: L,
    ) -> Result<Consumer, StartError> {
        let (typed, dead_letters) = writers(config, true)?;
        let writer = typed.clickhouse.clone();
        let source =
            KafkaSource::subscribe(kafka).map_err(|error| failed("Kafka consumer", error))?;
        tracing::info!(
            topic = source.topic(),
            group = kafka::group(kafka),
            "the Observation consumer reads the batch topic in Kafka"
        );
        let installation = Installation::new(lookup);
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(
            async move {
                let mut counts = InstallationCounts::default();
                let stopped = async {
                    let _ = stopped.await;
                };
                run::run(
                    &source,
                    &installation,
                    outputs.as_ref(),
                    &dead_letters,
                    &mut counts,
                    &typed,
                    stopped,
                )
                .await;
                // Leaving the group waits for its coordinator: on a thread of its own, and for no
                // longer than the stop's deadline, past which the close goes on without the task.
                source.close().await;
                tracing::info!(
                    "the Observation consumer stopped; Kafka keeps the batches it had not taken"
                );
            }
            .instrument(LogRole::Observations.span()),
        );
        Ok(Consumer {
            task: Some(task),
            stop: Some(stop),
            drains: false,
            writer,
        })
    }

    /// The typed writer's ClickHouse client. A clone shares its bounds, so what it has free
    /// stays readable after a stop, while inserts it started finish.
    pub fn writer(&self) -> ClickHouse {
        self.writer.clone()
    }

    /// After ingest has let go of its queue: wait until `deadline` for the consumer to write what
    /// it holds. Past it, tell it to stop after the batch in flight and give it 500 ms more, then
    /// abort it: an insert may take far longer, and the stop has a budget. Unwritten records of
    /// that batch, and batches still queued, are lost. On Kafka, tell it to stop after the batch
    /// in flight at once, and abort it at `deadline`: what it has not committed is read again.
    pub async fn stop(mut self, deadline: Instant) {
        let Some(mut task) = self.task.take() else {
            return;
        };
        if !self.drains {
            // On Kafka: finish the batch in flight, commit it and leave the group.
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                tracing::error!(
                    "the Observation consumer had not finished its batch in flight by the stop \
                     deadline; Kafka hands the batch out again"
                );
                task.abort();
            }
            return;
        }
        if tokio::time::timeout_at(deadline, &mut task).await.is_ok() {
            return;
        }
        tracing::error!(
            "the Observation consumer had not written everything queued by the stop deadline; \
             it stops after the batch in flight, and what is still queued is lost"
        );
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if tokio::time::timeout(Duration::from_millis(500), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

/// Hand each queued record to the consumer, in order, and keep it until the consumer has written
/// its batch. Ends once ingest's queue is closed and empty; dropping the sender then lets the
/// consumer end once it has written what it holds.
async fn bridge_many(mut records: Records, senders: Vec<BatchSender>) {
    let mut next = 0usize;
    while let Some(record) = records.recv().await {
        let sender = &senders[next % senders.len()];
        next += 1;
        let sent = sender.send(record.body().to_vec(), 0).await;
        struct_observations::diag::BRIDGE_SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(acknowledgement) = sent {
            tokio::spawn(
                async move {
                    let _ = acknowledgement.await;
                    drop(record);
                }
                .in_current_span(),
            );
        }
    }
}

async fn bridge(mut records: Records, sender: BatchSender) {
    while let Some(record) = records.recv().await {
        let arrival_ms = record
            .queued_at()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        let sequence = record.sequence();
        let sent = sender.send(record.body().to_vec(), arrival_ms).await;
        struct_observations::diag::BRIDGE_SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match sent {
            Ok(acknowledgement) => {
                tokio::spawn(
                    async move {
                        if acknowledgement.await.is_err() {
                            tracing::warn!(
                                sequence,
                                "an Observation batch was dropped before it was written"
                            );
                        }
                        drop(record);
                    }
                    .in_current_span(),
                );
            }
            Err(error) => {
                tracing::error!(
                    sequence,
                    %error,
                    "an Observation batch could not be handed to the consumer and is lost"
                );
            }
        }
    }
}

/// The encodings this installation has published, in PostgreSQL: the consumer's [`Lookup`].
/// One query per lookup, in a transaction of its own with a statement timeout, so it works through
/// PgBouncer in transaction mode and a stalled query cannot hold the consumer.
pub struct PgEncodings {
    pool: PgPool,
    table: String,
}

impl PgEncodings {
    pub fn new(pool: PgPool, schema: &Schema) -> PgEncodings {
        PgEncodings {
            pool,
            table: format!("{}.observation_encodings", schema.quoted()),
        }
    }

    async fn read(&self, ids: &[[u8; 32]]) -> Result<Vec<([u8; 32], String)>, sqlx::Error> {
        let hex: Vec<String> = ids.iter().map(to_hex).collect();
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .persistent(false)
            .bind(LOOKUP_TIMEOUT)
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT encoding_id, definition_json FROM {} WHERE encoding_id = ANY($1)",
            self.table
        )))
        .persistent(false)
        .bind(&hex)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut found = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get(0)?;
            // The table holds lowercase hex only; anything else is not an ID that was asked for.
            if let Some(id) = from_hex(&id) {
                found.push((id, row.try_get(1)?));
            }
        }
        Ok(found)
    }
}

impl Lookup for PgEncodings {
    async fn lookup(&self, ids: &[[u8; 32]]) -> Result<Vec<([u8; 32], String)>, LookupFailed> {
        self.read(ids)
            .await
            .map_err(|error| LookupFailed(format!("PostgreSQL: {error}")))
    }
}

fn to_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, pair) in text.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(pair).ok()?;
        out[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_go_to_hex_and_back() {
        let id = [0xab; 32];
        let hex = to_hex(&id);
        assert_eq!(hex, "ab".repeat(32));
        assert_eq!(from_hex(&hex), Some(id));
        assert_eq!(from_hex("ab"), None);
        assert_eq!(from_hex(&"zz".repeat(32)), None);
    }

    /// One statement's text, without its comments, its spacing or its closing semicolon.
    fn bare(sql: &str) -> String {
        sql.lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(';')
            .to_string()
    }

    /// The dead letters' table the telemetry migrations make is the one the consumer writes: its
    /// definition, with the deduplication window the runner sets on a plain engine in place of the
    /// consumer's own setting. A change to either fails here.
    #[test]
    fn the_migrations_make_the_consumers_dead_letters_table() {
        use struct_observations::dead_letter_table::{DDL, TABLE};
        use struct_telemetry::dedup;

        let migration = struct_telemetry::migrations::all()
            .into_iter()
            .find(|migration| migration.sql.contains(&format!("{{database}}.{TABLE}")))
            .expect("a telemetry migration makes the dead letters' table");
        let statements = migration.statements("db");
        assert_eq!(statements.len(), 1, "{migration}: one statement");
        assert!(
            dedup::TABLES.contains(&TABLE),
            "the runner sets the deduplication window on {TABLE}"
        );
        let window = format!(", non_replicated_deduplication_window = {}", dedup::WINDOW);
        assert!(
            DDL.contains(&window),
            "the consumer's definition keeps the runner's window: {DDL}"
        );
        assert!(
            dedup::statement("db", TABLE).ends_with(&window[2..]),
            "the runner sets that window"
        );
        assert_eq!(
            bare(&statements[0]),
            bare(&DDL.replace("{database}", "db").replace(&window, ""))
        );
    }
}
