//! Dead letters in a ClickHouse table, when there is no queue: one row per refused record or
//! parked batch, in the installation's database beside the typed rows, kept 14 days.
//!
//! A dead letter is acknowledged when its insert is: the writer's deduplicated asynchronous
//! insert, waited for. Letters handed over while others wait share one insert: each insert waits
//! out its flush window, so one insert per letter would write only a few letters a second. If the
//! table cannot be written, the insert is sent again, the same bytes, until it is acknowledged,
//! with the consumer's backoff: the wait doubles from one second to thirty, each sleep a random
//! half to all of it, and each failure is logged at WARN, or at ERROR once its oldest letter has
//! waited [`settings::ALERT_AFTER`]. A dead letter is never dropped once admitted, and a retry
//! consumes no additional allowance: it writes rows already counted, and ClickHouse drops the same
//! bytes sent again. Dead letters are written at least once, as on the cloud's topic: a
//! batch sent again after the consumer died carries its new arrival time and place in the channel,
//! so its dead letters are stored again. Telling them apart needs an identity for the batch that
//! survives a resend, which the sender would supply.
//!
//! Each row keeps the whole dead letter in its `SDL3` envelope
//! ([`crate::deadletter::envelope`]), which decodes alone; the other columns are for finding rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::{AbortHandle, JoinSet};

use crate::clickhouse::{ClickHouse, Settings};
use crate::deadletter::{self, DeadLetter};
use crate::run;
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

/// A letter handed over: its row, when, who waits for its insert, and its place in [`QUEUED`].
struct Waiting {
    row: Vec<u8>,
    submitted: Instant,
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
    /// The client, shared with the writer so that a later [`ClickHouseDeadLetters::trusting`]
    /// reaches the inserts it runs, retries included.
    clickhouse: Arc<RwLock<ClickHouse>>,
    queued: Arc<Semaphore>,
    rows: Arc<Rows>,
    writer: OnceLock<Writer>,
    /// How long a letter waits for its insert before a failure is logged at ERROR.
    alert_after: Duration,
}

impl ClickHouseDeadLetters {
    /// Inserting as `settings` say, with its own [`INSERTS_IN_FLIGHT`].
    pub fn new(settings: Settings) -> Result<Self, String> {
        Ok(Self {
            clickhouse: Arc::new(RwLock::new(ClickHouse::with_permits(
                settings,
                INSERTS_IN_FLIGHT,
            )?)),
            queued: Arc::new(Semaphore::new(QUEUED)),
            rows: Arc::default(),
            writer: OnceLock::new(),
            alert_after: settings::ALERT_AFTER,
        })
    }

    /// Start the task that writes waiting letters, once, on the runtime of the first submit.
    fn start_writer(&self) {
        self.writer.get_or_init(|| {
            Writer(
                tokio::spawn(write_waiting(
                    self.clickhouse.clone(),
                    self.rows.clone(),
                    self.alert_after,
                ))
                .abort_handle(),
            )
        });
    }

    /// This table's client, its TLS trusting `roots` as well as the public certificate authorities
    /// ([`ClickHouse::trusting`]).
    /// Letters already waiting or being retried are written with it from their next attempt.
    pub fn trusting(self, roots: &[reqwest::Certificate]) -> Result<Self, String> {
        let trusting = current(&self.clickhouse).trusting(roots)?;
        *self
            .clickhouse
            .write()
            .unwrap_or_else(PoisonError::into_inner) = trusting;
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
                submitted: Instant::now(),
                done,
                _queued: permit,
            });
        self.rows.ready.notify_one();
        Ok(Box::pin(async move { inserted.await.unwrap_or(false) }))
    }

    async fn write_once(&self, _: &C, letter: &DeadLetter<'_>) -> Result<(), String> {
        let body = insert_body(letter);
        current(&self.clickhouse)
            .insert(TABLE, &COLUMNS, body.len(), || body)
            .await
    }

    fn name(&self) -> &'static str {
        TABLE
    }
}

/// The table's client as it is now.
fn current(clickhouse: &RwLock<ClickHouse>) -> ClickHouse {
    clickhouse
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The writer task, stopped with the table that started it.
struct Writer(AbortHandle);

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Write waiting letters, at most [`INSERTS_IN_FLIGHT`] inserts at once, each taking every letter
/// waiting when its permit is free, up to [`INSERT_BYTES`]. The inserts are this task's own: when
/// it is stopped, they stop too, and their letters resolve as not acknowledged.
async fn write_waiting(
    clickhouse: Arc<RwLock<ClickHouse>>,
    rows: Arc<Rows>,
    alert_after: Duration,
) {
    let inserts = Arc::new(Semaphore::new(INSERTS_IN_FLIGHT));
    let mut groups = JoinSet::new();
    loop {
        while groups.try_join_next().is_some() {}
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
        groups.spawn(write_group(clickhouse.clone(), group, permit, alert_after));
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
/// acknowledge each letter. Each attempt uses the table's client as it is then. A failure is logged
/// at ERROR once the group's oldest letter has waited `alert_after`.
async fn write_group(
    clickhouse: Arc<RwLock<ClickHouse>>,
    group: Vec<Waiting>,
    _permit: OwnedSemaphorePermit,
    alert_after: Duration,
) {
    let mut body = typed::names_and_types(&[], &COLUMNS);
    for letter in &group {
        body.extend_from_slice(&letter.row);
    }
    let oldest = group.iter().map(|letter| letter.submitted).min();
    let mut wait = settings::BACKOFF_FIRST;
    while let Err(error) = current(&clickhouse)
        .insert(TABLE, &COLUMNS, body.len(), || body.clone())
        .await
    {
        let waited = oldest.map_or(Duration::ZERO, |oldest| oldest.elapsed());
        if waited >= alert_after {
            tracing::error!(
                waited_s = waited.as_secs(),
                %error,
                letters = group.len(),
                "Observation consumer stalled: write to {TABLE}"
            );
        } else {
            tracing::warn!(
                %error,
                letters = group.len(),
                "Observation consumer retrying: write to {TABLE}"
            );
        }
        tokio::time::sleep(wait.mul_f64(run::jitter())).await;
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

    /// Log lines written while a test runs, as text.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Lines {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// This thread's log lines while the guard lives. tracing keeps for the whole process whether
    /// a line is wanted, and may ask only the first thread to reach it. So every test here whose
    /// inserts fail listens; otherwise another test's lines could go missing.
    fn listen() -> (Lines, tracing::subscriber::DefaultGuard) {
        let lines = Lines::default();
        let writer = lines.clone();
        let logging = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );
        (lines, logging)
    }

    fn closed_endpoint() -> Settings {
        // Nothing listens at the endpoint, so every insert fails at once.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        Settings {
            endpoint,
            username: "default".to_string(),
            password: String::new(),
            database: "default".to_string(),
            timeout: Duration::from_secs(5),
        }
    }

    fn unreadable(offset: u64) -> DeadLetter<'static> {
        DeadLetter {
            reason: "unreadable_batch",
            origin: Origin {
                partition: 0,
                offset,
                arrival_time_unix_ms: 1_800_000_000_123,
            },
            kept: Kept::Batch(b"not a batch"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropping_the_table_stops_its_failing_inserts_and_their_letters_resolve_unwritten() {
        let _logging = listen();
        let table = ClickHouseDeadLetters::new(closed_endpoint()).unwrap();
        let first = DeadLetterSink::<()>::submit(&table, &(), &unreadable(1)).unwrap();
        let second = DeadLetterSink::<()>::submit(&table, &(), &unreadable(2)).unwrap();
        // Let the inserts fail and start backing off.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rows = table.rows.clone();
        drop(table);
        let answers =
            tokio::time::timeout(Duration::from_secs(1), futures::future::join(first, second))
                .await
                .expect("a dropped table's letters resolve at once");
        assert_eq!(answers, (false, false));
        // Nothing of the table's writer still holds the rows' queue.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(Arc::strong_count(&rows), 1);
    }

    fn waiting(len: usize) -> Waiting {
        let (done, _) = oneshot::channel();
        Waiting {
            row: vec![0; len],
            submitted: Instant::now(),
            done,
            _queued: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        }
    }

    fn taken(lens: &[usize]) -> (Vec<usize>, usize) {
        let rows = Rows::default();
        rows.waiting
            .lock()
            .unwrap()
            .extend(lens.iter().map(|&len| waiting(len)));
        let group = take(&rows).iter().map(|letter| letter.row.len()).collect();
        let left = rows.waiting.lock().unwrap().len();
        (group, left)
    }

    #[test]
    fn an_insert_takes_rows_up_to_its_bytes_and_an_oversized_row_alone() {
        let half = INSERT_BYTES / 2;
        // Just below, exactly at and just above the bound.
        assert_eq!(taken(&[half, half - 1, 1]), (vec![half, half - 1, 1], 0));
        assert_eq!(taken(&[half, half, 1]), (vec![half, half], 1));
        assert_eq!(taken(&[half, half + 1]), (vec![half], 1));
        // A row larger than the bound goes alone, and the row after it waits for the next insert.
        assert_eq!(taken(&[INSERT_BYTES + 1, 10]), (vec![INSERT_BYTES + 1], 1));
        assert_eq!(taken(&[10, INSERT_BYTES + 1]), (vec![10], 1));
        assert_eq!(taken(&[]), (vec![], 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_insert_that_keeps_failing_is_sent_again_and_alerts_once_its_letter_has_waited() {
        let (lines, _logging) = listen();
        let mut table = ClickHouseDeadLetters::new(closed_endpoint()).unwrap();
        table.alert_after = Duration::from_secs(2);
        let mut inserted = DeadLetterSink::<()>::submit(&table, &(), &unreadable(9)).unwrap();
        // The retries back off from one second (each sleep half to all of it), so the third
        // attempt starts after at least 1.5 s and the fourth after at least 2.5 s.
        assert!(
            tokio::time::timeout(Duration::from_secs(6), &mut inserted)
                .await
                .is_err(),
            "acknowledged while every insert fails"
        );
        let text = lines.text();
        let retrying = text
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("retrying: write to"))
            .count();
        let stalled: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("ERROR") && line.contains("stalled: write to"))
            .collect();
        assert!(retrying >= 1, "{text}");
        assert!(!stalled.is_empty(), "{text}");
        assert!(
            stalled.iter().all(|line| line.contains("letters=1")),
            "{text}"
        );
    }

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
