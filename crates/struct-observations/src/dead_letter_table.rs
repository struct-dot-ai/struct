//! Dead letters in a ClickHouse table, when there is no queue: one row per refused record or
//! parked batch, in the installation's database beside the typed rows, kept 14 days.
//!
//! A dead letter is acknowledged when its insert is: the writer's deduplicated asynchronous
//! insert, waited for. Letters handed over while others wait share one insert: each insert waits
//! out its flush window, so one insert per letter would write only a few letters a second. If the
//! table cannot be written, the insert is sent again, the same bytes, until it is acknowledged, as
//! the consumer retries any write: a dead letter is never dropped once admitted. Dead letters are
//! written at least once, as on the cloud's topic: an insert retried within one process is the
//! same bytes, which ClickHouse drops, but a batch sent again after the consumer died carries its new arrival
//! time and place in the channel, so its dead letters are stored again. Telling them apart needs
//! an identity for the batch that survives a resend, which the sender would supply.
//!
//! Each row keeps the whole dead letter in its `SDL3` envelope
//! ([`crate::deadletter::envelope`]), which decodes alone; the other columns are for finding rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::AbortHandle;

use crate::clickhouse::{ClickHouse, Settings};
use crate::deadletter::{self, DeadLetter};
use crate::settings;
use crate::sink::{DeadLetterSink, Refused};
use crate::typed;

/// The table.
pub const TABLE: &str = "observation_dead_letters";

/// Its columns, as the consumer inserts them.
pub const COLUMNS: [(&str, &str); 4] = [
    ("Timestamp", "DateTime64(3)"),
    ("Reason", "LowCardinality(String)"),
    ("Kind", "Enum8('record' = 0, 'batch' = 1)"),
    ("Envelope", "String"),
];

/// The table's definition, with `{database}` for the installation's database. `Timestamp` is
/// when ingest accepted the batch; `WrittenAt`, when the row was stored. The deduplication window
/// lets one ClickHouse server drop a repeated insert, as a replicated one does by default.
pub const DDL: &str = "CREATE TABLE IF NOT EXISTS {database}.observation_dead_letters
(
    `Timestamp` DateTime64(3) CODEC(Delta(8), ZSTD(1)),
    `Reason` LowCardinality(String),
    `Kind` Enum8('record' = 0, 'batch' = 1),
    `Envelope` String CODEC(ZSTD(1)),
    `WrittenAt` DateTime64(3) DEFAULT now64(3)
)
ENGINE = MergeTree
PARTITION BY toDate(Timestamp)
ORDER BY (Reason, Timestamp)
TTL toDateTime(Timestamp) + toIntervalDay(14)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1, non_replicated_deduplication_window = 10000";

/// Inserts the sink holds in flight. Each takes every letter waiting when it starts.
pub const INSERTS_IN_FLIGHT: usize = 32;
/// Dead letters handed over and not yet acknowledged; past it, a submit waits.
pub const QUEUED: usize = 256;
/// Rows one insert takes, by their bytes, unless one row alone is more.
pub const INSERT_BYTES: usize = 16 << 20;

/// One dead letter's insert: the header, then its row.
pub fn insert_body(letter: &DeadLetter<'_>) -> Vec<u8> {
    let mut out = typed::names_and_types(&[], &COLUMNS);
    out.extend_from_slice(&row(letter));
    out
}

/// One dead letter's row, without the header.
fn row(letter: &DeadLetter<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    let millis = i64::try_from(letter.origin.arrival_time_unix_ms).unwrap_or(i64::MAX);
    out.extend_from_slice(&millis.to_le_bytes());
    deadletter::bytes(&mut out, letter.reason.as_bytes());
    out.push(letter.kept.kind());
    deadletter::bytes(&mut out, &deadletter::envelope(letter));
    out
}

/// A dead letter handed to the table: resolves to whether its insert was acknowledged.
pub type Inserted = Pin<Box<dyn Future<Output = bool> + Send>>;

/// A letter handed over: its row, who waits for its insert, and its place in [`QUEUED`].
struct Waiting {
    row: Vec<u8>,
    done: oneshot::Sender<bool>,
    _queued: OwnedSemaphorePermit,
}

/// Letters handed over and not yet taken by an insert.
#[derive(Default)]
struct Rows {
    waiting: Mutex<Vec<Waiting>>,
    ready: Notify,
}

/// The installation's dead-letter table.
pub struct ClickHouseDeadLetters {
    clickhouse: ClickHouse,
    queued: Arc<Semaphore>,
    rows: Arc<Rows>,
    writer: OnceLock<Writer>,
}

impl ClickHouseDeadLetters {
    /// Inserting as `settings` say, with its own [`INSERTS_IN_FLIGHT`].
    pub fn new(settings: Settings) -> Result<Self, String> {
        Ok(Self {
            clickhouse: ClickHouse::with_permits(settings, INSERTS_IN_FLIGHT)?,
            queued: Arc::new(Semaphore::new(QUEUED)),
            rows: Arc::default(),
            writer: OnceLock::new(),
        })
    }

    /// Start the task that writes waiting letters, once, on the runtime of the first submit.
    fn start_writer(&self) {
        self.writer.get_or_init(|| {
            Writer(
                tokio::spawn(write_waiting(self.clickhouse.clone(), self.rows.clone()))
                    .abort_handle(),
            )
        });
    }

    /// This table's client, its TLS trusting `roots` as well as the public certificate authorities
    /// ([`ClickHouse::trusting`]).
    pub fn trusting(mut self, roots: &[reqwest::Certificate]) -> Result<Self, String> {
        self.clickhouse = self.clickhouse.trusting(roots)?;
        Ok(self)
    }
}

impl<C: ?Sized + Sync> DeadLetterSink<C> for ClickHouseDeadLetters {
    type Delivery = Inserted;

    fn submit(&self, _: &C, letter: &DeadLetter<'_>) -> Result<Inserted, Refused> {
        let permit = self
            .queued
            .clone()
            .try_acquire_owned()
            .map_err(|_| Refused::Full)?;
        self.start_writer();
        let (done, inserted) = oneshot::channel();
        self.rows
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Waiting {
                row: row(letter),
                done,
                _queued: permit,
            });
        self.rows.ready.notify_one();
        Ok(Box::pin(async move { inserted.await.unwrap_or(false) }))
    }

    async fn write_once(&self, _: &C, letter: &DeadLetter<'_>) -> Result<(), String> {
        let body = insert_body(letter);
        self.clickhouse
            .insert(TABLE, &COLUMNS, body.len(), || body)
            .await
    }

    fn name(&self) -> &'static str {
        TABLE
    }
}

/// The writer task, stopped with the table that started it.
struct Writer(AbortHandle);

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Write waiting letters, at most [`INSERTS_IN_FLIGHT`] inserts at once, each taking every letter
/// waiting when its permit is free, up to [`INSERT_BYTES`].
async fn write_waiting(clickhouse: ClickHouse, rows: Arc<Rows>) {
    let inserts = Arc::new(Semaphore::new(INSERTS_IN_FLIGHT));
    loop {
        // The semaphore is never closed.
        let Ok(permit) = inserts.clone().acquire_owned().await else {
            return;
        };
        let group = loop {
            let ready = rows.ready.notified();
            let group = take(&rows);
            if !group.is_empty() {
                break group;
            }
            ready.await;
        };
        tokio::spawn(write_group(clickhouse.clone(), group, permit));
    }
}

/// The letters waiting first, up to [`INSERT_BYTES`] of rows (at least one).
fn take(rows: &Rows) -> Vec<Waiting> {
    let mut waiting = rows.waiting.lock().unwrap_or_else(PoisonError::into_inner);
    let mut bytes = 0;
    let count = waiting
        .iter()
        .take_while(|letter| {
            bytes += letter.row.len();
            bytes <= INSERT_BYTES
        })
        .count()
        .max(1)
        .min(waiting.len());
    let rest = waiting.split_off(count);
    std::mem::replace(&mut *waiting, rest)
}

/// Insert `group`'s rows as one insert, sent again (the same bytes) until it is acknowledged, then
/// acknowledge each letter.
async fn write_group(clickhouse: ClickHouse, group: Vec<Waiting>, _permit: OwnedSemaphorePermit) {
    let mut body = typed::names_and_types(&[], &COLUMNS);
    for letter in &group {
        body.extend_from_slice(&letter.row);
    }
    let mut wait = settings::BACKOFF_FIRST;
    while let Err(error) = clickhouse
        .insert(TABLE, &COLUMNS, body.len(), || body.clone())
        .await
    {
        tracing::warn!(
            %error,
            letters = group.len(),
            "Observation consumer retrying: write to {TABLE}"
        );
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(settings::BACKOFF_CAP);
    }
    for letter in group {
        let _ = letter.done.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deadletter::Kept;
    use crate::process::Origin;

    #[test]
    fn a_dead_letters_row_holds_its_envelope() {
        let letter = DeadLetter {
            reason: "unreadable_batch",
            origin: Origin {
                partition: 0,
                offset: 9,
                arrival_time_unix_ms: 1_800_000_000_123,
            },
            kept: Kept::Batch(b"not a batch"),
        };
        let body = insert_body(&letter);
        let header = typed::names_and_types(&[], &COLUMNS);
        let mut row = deadletter::Reader(&body[header.len()..]);
        let millis = i64::from_le_bytes(row.take(8).unwrap().try_into().unwrap());
        assert_eq!(millis, 1_800_000_000_123);
        assert_eq!(row.text().unwrap(), "unreadable_batch");
        assert_eq!(row.u8().unwrap(), 1, "a parked batch");
        let envelope = row.bytes().unwrap();
        assert!(row.is_empty());
        assert_eq!(deadletter::decode(envelope).unwrap(), letter);
    }
}
