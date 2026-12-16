//! Dead letters in a ClickHouse table, when there is no queue: one row per refused record or
//! parked batch, in the installation's database beside the typed rows, kept 14 days.
//!
//! A dead letter is acknowledged when its insert is: the writer's deduplicated asynchronous
//! insert, waited for. If the table cannot be written, the consumer stops there and retries, as it
//! does for any write: a dead letter is never dropped once admitted. Dead letters are written at
//! least once, as on the cloud's topic: an insert retried within one process is the same bytes,
//! which ClickHouse drops, but a batch sent again after the consumer died carries its new arrival
//! time and place in the channel, so its dead letters are stored again. Telling them apart needs
//! an identity for the batch that survives a resend, which the sender would supply.
//!
//! Each row keeps the whole dead letter in its `SDL3` envelope
//! ([`crate::deadletter::envelope`]), which decodes alone; the other columns are for finding rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::clickhouse::{ClickHouse, Settings};
use crate::deadletter::{self, DeadLetter};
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

/// Inserts the sink holds in flight: a batch can refuse many records at once, and each is one
/// small insert, which ClickHouse's asynchronous inserts flush together.
pub const INSERTS_IN_FLIGHT: usize = 32;
/// Dead letters handed over and not yet acknowledged; past it, a submit waits.
pub const QUEUED: usize = 256;

/// One dead letter's insert: the header, then its row.
pub fn insert_body(letter: &DeadLetter<'_>) -> Vec<u8> {
    let mut out = typed::names_and_types(&[], &COLUMNS);
    let millis = i64::try_from(letter.origin.arrival_time_unix_ms).unwrap_or(i64::MAX);
    out.extend_from_slice(&millis.to_le_bytes());
    deadletter::bytes(&mut out, letter.reason.as_bytes());
    out.push(letter.kept.kind());
    deadletter::bytes(&mut out, &deadletter::envelope(letter));
    out
}

/// A dead letter handed to the table: resolves to whether its insert was acknowledged.
pub type Inserted = Pin<Box<dyn Future<Output = bool> + Send>>;

/// The installation's dead-letter table.
pub struct ClickHouseDeadLetters {
    clickhouse: ClickHouse,
    queued: Arc<Semaphore>,
}

impl ClickHouseDeadLetters {
    /// Inserting as `settings` say, with its own [`INSERTS_IN_FLIGHT`].
    pub fn new(settings: Settings) -> Result<Self, String> {
        Ok(Self {
            clickhouse: ClickHouse::with_permits(settings, INSERTS_IN_FLIGHT)?,
            queued: Arc::new(Semaphore::new(QUEUED)),
        })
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
        let clickhouse = self.clickhouse.clone();
        let body = insert_body(letter);
        let inserted = tokio::spawn(async move {
            let _permit = permit;
            clickhouse
                .insert(TABLE, &COLUMNS, body.len(), || body)
                .await
                .is_ok()
        });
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
