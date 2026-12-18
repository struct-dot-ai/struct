//! One installation's consumer end to end, in one process: batches sent through the channel, the
//! real loop, and a stand-in for ClickHouse and the collector that records every request and can
//! refuse or hold the requests for one table or path.

use std::collections::HashMap;
use std::future::Future;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use struct_observation_codec::format2::{
    parse, AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{Binding, Definition, EncodingDefinition, FieldValue, Value};
use struct_observations::channel::{channel, ChannelSource, NotAcknowledged, SendError};
use struct_observations::clickhouse::{
    CatalogCache, ClickHouse, Flush, Settings, INSERTS_IN_FLIGHT, INSERT_BYTES_IN_FLIGHT,
};
use struct_observations::collector::CollectorSink;
use struct_observations::combine::Combine;
use struct_observations::dead_letter_table::{self, ClickHouseDeadLetters};
use struct_observations::deadletter::{self, Kept, Reader};
use struct_observations::installation::{Installation, InstallationCounts};
use struct_observations::process::{self, Origin, Processed};
use struct_observations::run::{self, TypedWriter};
use struct_observations::store::MemoryEncodings;
use struct_observations::typed::Prefix;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinHandle;

#[path = "in_process/typed_bytes.rs"]
mod typed_bytes;

// Fixed SHA-256 vectors cover the complete RowBinaryWithNamesAndTypes body.
// See typed_bytes for the independent construction of the expected bytes.
fn assert_body(body: &[u8], expected: &str) {
    use sha2::{Digest, Sha256};

    assert_eq!(hex::encode(Sha256::digest(body)), expected);
}

// write_missing sends these separately, even when a combined request failed.
// The stand records only successful requests. Grouped bodies can use another format.
fn assert_repair(request: &Request, expected: &str) {
    assert!(request.target.contains("FORMAT RowBinaryWithNamesAndTypes"));
    assert_body(&request.body, expected);
}

const DAY_100_BODY: &str = "0ba39ba95bdbd47d07a95c175a6dcc963d5a8ed0b4ce049d24d9713d135a2dc0";
const LATER_BODY: &str = "1ed9c229377806105018f10cddd79694ee0ce284d53a449638fd151bc0ec11d7";
const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const UNPUBLISHED: &str = r#"{"version":1,"kind":"event","definition_id":"def_later","output_id":"out_later","event_name":"later","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const BASE: u64 = 1_800_000_000_000_000_000;

/// One request the stand-in received: its path and decoded query, and its body.
#[derive(Clone, Debug)]
struct Request {
    target: String,
    body: Vec<u8>,
}

impl Request {
    /// The table an insert names, if it is one.
    fn table(&self) -> Option<&str> {
        let start = self.target.find("INSERT INTO `")? + "INSERT INTO `".len();
        let rest = &self.target[start..];
        let rest = &rest[rest.find("`.`")? + 3..];
        Some(&rest[..rest.find('`')?])
    }

    /// What the stand-in refuses or holds requests by: the table an insert names, or the path.
    fn key(&self) -> String {
        if self.body.starts_with(b"SELECT DISTINCT Position") {
            return "positions".into();
        }
        self.table()
            .map_or_else(|| self.target.clone(), str::to_string)
    }
}

/// The stand-in. It answers every request 200 and records it, except that it holds the requests
/// for one table or path until [`Stand::release`], and answers the next requests set by
/// [`Stand::fail_next`] with an error (500 for an insert, 503 for the collector), unrecorded.
#[derive(Clone)]
struct Stand {
    received: Arc<Mutex<Vec<Request>>>,
    refused: Arc<Mutex<Vec<Request>>>,
    fail: Arc<Mutex<HashMap<String, usize>>>,
    held: Arc<Mutex<Option<String>>>,
    /// Never given a permit: closing it lets every held request go at once.
    gate: Arc<Semaphore>,
    holding: Arc<AtomicUsize>,
    most_held: Arc<AtomicUsize>,
    /// Recent seeds, and additional older seeds visible only to the all-ages read.
    stored_seeds: Arc<Mutex<Vec<String>>>,
    older_seeds: Arc<Mutex<Vec<String>>>,
    /// What a refused insert's answer says, and the rows each count of stored seeds finds, in
    /// turn (the last one again once they run out).
    refusal: Arc<Mutex<String>>,
    stored_rows: Arc<Mutex<Vec<String>>>,
    counts: Arc<AtomicUsize>,
    /// Whole answers to the seed read and to the start-up check, in turn, before the defaults.
    seed_reads: Arc<Mutex<Vec<String>>>,
    busy: Arc<Mutex<Vec<String>>>,
    /// Answers to the stored-positions read, in turn; the last repeats.
    positions: Arc<Mutex<Vec<String>>>,
}

impl Stand {
    fn new() -> Self {
        Self {
            received: Arc::default(),
            refused: Arc::default(),
            fail: Arc::default(),
            held: Arc::default(),
            gate: Arc::new(Semaphore::new(0)),
            holding: Arc::default(),
            most_held: Arc::default(),
            stored_seeds: Arc::default(),
            older_seeds: Arc::default(),
            refusal: Arc::default(),
            stored_rows: Arc::new(Mutex::new(vec!["0".into()])),
            counts: Arc::default(),
            seed_reads: Arc::default(),
            busy: Arc::default(),
            positions: Arc::default(),
        }
    }

    fn received(&self) -> Vec<Request> {
        self.received.lock().unwrap().clone()
    }

    fn inserts_into(&self, table: &str) -> Vec<Request> {
        self.received()
            .into_iter()
            .filter(|request| request.table() == Some(table))
            .collect()
    }

    fn queries(&self, prefix: &[u8]) -> Vec<String> {
        self.received()
            .into_iter()
            .filter(|request| request.body.starts_with(prefix))
            .map(|request| String::from_utf8(request.body).unwrap())
            .collect()
    }

    fn posts_to(&self, path: &str) -> usize {
        self.received()
            .iter()
            .filter(|request| request.target == path)
            .count()
    }

    /// Answer the next `count` requests for `key` with an error.
    fn fail_next(&self, key: &str, count: usize) {
        self.fail.lock().unwrap().insert(key.to_string(), count);
    }

    fn failures_left(&self, key: &str) -> usize {
        self.fail.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    /// Whether to fail a request for `key`, counting it.
    fn fails(&self, key: &str) -> bool {
        let mut fail = self.fail.lock().unwrap();
        match fail.get_mut(key) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }

    /// Hold every request for `key` until [`Stand::release`].
    fn hold(&self, key: &str) {
        *self.held.lock().unwrap() = Some(key.to_string());
    }

    fn holds(&self, key: &str) -> bool {
        self.held.lock().unwrap().as_deref() == Some(key)
    }

    fn release(&self) {
        self.gate.close();
    }

    /// Requests held now.
    fn holding(&self) -> usize {
        self.holding.load(Ordering::SeqCst)
    }

    /// The most requests held at once.
    fn most_held(&self) -> usize {
        self.most_held.load(Ordering::SeqCst)
    }
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 3 <= bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

async fn serve(listener: TcpListener, stand: Stand) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let stand = stand.clone();
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let target = percent_decoded(line.split(' ').nth(1).unwrap_or_default());
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    stream.read_line(&mut header).await.unwrap();
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let request = Request { target, body };
                let key = request.key();
                let repair = key == "observation_events"
                    && request.target.contains("FORMAT RowBinaryWithNamesAndTypes")
                    && stand.holds("repair");
                if repair || stand.holds(&key) {
                    let now = stand.holding.fetch_add(1, Ordering::SeqCst) + 1;
                    stand.most_held.fetch_max(now, Ordering::SeqCst);
                    // The gate has no permits: the wait ends when it is closed.
                    let _ = stand.gate.acquire().await;
                    stand.holding.fetch_sub(1, Ordering::SeqCst);
                }
                // The combined writer's start-up reads: nothing in flight, and the stored seeds.
                let text = if request.body.starts_with(b"SELECT (SELECT count()") {
                    let mut busy = stand.busy.lock().unwrap();
                    if busy.is_empty() {
                        "0\n".to_string()
                    } else {
                        busy.remove(0)
                    }
                } else if request.body.starts_with(b"SELECT hex(BatchSeed)") {
                    let sql = std::str::from_utf8(&request.body).unwrap();
                    let mut reads = stand.seed_reads.lock().unwrap();
                    if !reads.is_empty() {
                        reads.remove(0)
                    } else if sql.contains(" WHERE ") {
                        stand.stored_seeds.lock().unwrap().join("\n")
                    } else {
                        let mut seeds = stand.stored_seeds.lock().unwrap().clone();
                        seeds.extend_from_slice(&stand.older_seeds.lock().unwrap());
                        seeds.join("\n")
                    }
                } else if request.body.starts_with(b"SELECT DISTINCT hex(BatchSeed)") {
                    stand.older_seeds.lock().unwrap().join("\n")
                } else if request.body.starts_with(b"SELECT DISTINCT Position") {
                    let mut positions = stand.positions.lock().unwrap();
                    if positions.len() > 1 {
                        positions.remove(0)
                    } else {
                        positions.first().cloned().unwrap_or_default()
                    }
                } else if request.body.starts_with(b"SELECT count() FROM") {
                    stand.counts.fetch_add(1, Ordering::SeqCst);
                    let mut rows = stand.stored_rows.lock().unwrap();
                    if rows.len() > 1 {
                        rows.remove(0)
                    } else {
                        rows[0].clone()
                    }
                } else {
                    String::new()
                };
                let (status, text) = if !stand.fails(&key) {
                    stand.received.lock().unwrap().push(request);
                    ("200 OK", text)
                } else if request.table().is_some() {
                    stand.refused.lock().unwrap().push(request);
                    (
                        "500 Internal Server Error",
                        stand.refusal.lock().unwrap().clone(),
                    )
                } else {
                    ("503 Service Unavailable", String::new())
                };
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n{text}",
                    text.len()
                );
                if stream.get_mut().write_all(answer.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
    }
}

/// A stand-in listening, and its endpoint.
async fn stand() -> (Stand, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let stand = Stand::new();
    tokio::spawn(serve(listener, stand.clone()));
    (stand, endpoint)
}

/// The real loop over `source`, writing to the stand-in at `endpoint`, until `stop` resolves or
/// every sender is gone. The store holds `ONE_INT`, not `UNPUBLISHED`.
fn consume(
    endpoint: &str,
    source: ChannelSource,
    stop: impl Future<Output = ()> + Send + 'static,
) -> JoinHandle<()> {
    consume_window(endpoint, source, run::Window::default(), stop)
}

/// [`consume`], keeping up to `window` batches in flight.
fn consume_window(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    stop: impl Future<Output = ()> + Send + 'static,
) -> JoinHandle<()> {
    consume_bounded(endpoint, source, window, INSERT_BYTES_IN_FLIGHT, stop)
}

/// The stand's ClickHouse, as the writer.
fn settings(endpoint: &str) -> Settings {
    Settings {
        endpoint: endpoint.to_string(),
        username: "writer".into(),
        password: "secret".into(),
        database: "observations".into(),
        timeout: Duration::from_secs(10),
    }
}

/// [`consume_window`], holding at most `insert_bytes` of insert bodies at once.
fn consume_bounded(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    insert_bytes: usize,
    stop: impl Future<Output = ()> + Send + 'static,
) -> JoinHandle<()> {
    let settings = settings(endpoint);
    let typed = TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings, INSERTS_IN_FLIGHT, insert_bytes).unwrap(),
        catalogs: CatalogCache::default(),
    };
    consume_typed(endpoint, source, window, Arc::new(typed), stop)
}

/// [`consume_window`] through `typed`, which the test can look into while the consumer runs.
fn consume_typed(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    typed: Arc<TypedWriter>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> JoinHandle<()> {
    consume_knowing(endpoint, source, window, typed, stop, &[ONE_INT])
}

/// [`consume_typed`], holding the unpacked copies of batches within `unpacked_bytes`.
fn consume_unpacked(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    unpacked_bytes: usize,
    typed: Arc<TypedWriter>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> JoinHandle<()> {
    consume_with(
        endpoint,
        source,
        window,
        unpacked_bytes,
        typed,
        stop,
        &[ONE_INT],
    )
}

/// [`consume_typed`], its store holding `known`.
fn consume_knowing(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    typed: Arc<TypedWriter>,
    stop: impl Future<Output = ()> + Send + 'static,
    known: &[&str],
) -> JoinHandle<()> {
    consume_with(endpoint, source, window, usize::MAX, typed, stop, known)
}

/// [`consume_unpacked`], its store holding `known`.
fn consume_with(
    endpoint: &str,
    source: ChannelSource,
    window: run::Window,
    unpacked_bytes: usize,
    typed: Arc<TypedWriter>,
    stop: impl Future<Output = ()> + Send + 'static,
    known: &[&str],
) -> JoinHandle<()> {
    let settings = settings(endpoint);
    let store = MemoryEncodings::new();
    for text in known {
        store.insert(text).unwrap();
    }
    let installation = Installation::new(store);
    let collector = CollectorSink::new(endpoint).unwrap();
    let dead_letters = ClickHouseDeadLetters::new(settings).unwrap();
    tokio::spawn(async move {
        let mut counts = InstallationCounts::default();
        run::run_window(
            &source,
            &installation,
            &collector,
            &dead_letters,
            &mut counts,
            &typed,
            window,
            unpacked_bytes,
            stop,
        )
        .await;
    })
}

/// `future`'s output; the test fails if it takes longer than 30 seconds.
async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("timed out")
}

/// Wait up to 10 seconds for `condition`.
async fn until(condition: impl Fn() -> bool) {
    for _ in 0..1_000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition never held");
}

/// The column names a `RowBinaryWithNamesAndTypes` body's header gives.
fn column_names(body: &[u8]) -> Vec<String> {
    let mut reader = Reader(body);
    let count = reader.varint().unwrap();
    (0..count)
        .map(|_| reader.text().unwrap().to_string())
        .collect()
}

/// The stored rows of `observation_dead_letters`, every row of every insert: reason, kind and
/// envelope.
fn dead_letter_rows(stand: &Stand) -> Vec<(String, u8, Vec<u8>)> {
    let header_len =
        struct_observations::typed::names_and_types(&[], &dead_letter_table::COLUMNS).len();
    stand
        .inserts_into(dead_letter_table::TABLE)
        .iter()
        .flat_map(|request| {
            let mut rows = Reader(&request.body[header_len..]);
            let mut out = Vec::new();
            while !rows.is_empty() {
                rows.take(8).unwrap();
                let reason = rows.text().unwrap().to_string();
                let kind = rows.u8().unwrap();
                out.push((reason, kind, rows.bytes().unwrap().to_vec()));
            }
            out
        })
        .collect()
}

fn header() -> BatchHeader<'static> {
    BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed: [6; 16],
        base_time_ns: BASE,
        resource: &[(
            "service.name",
            AttributeValue::Scalar(Value::Str("acme-api")),
        )],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    }
}

fn binding(observation_id: &str) -> Binding<'_> {
    Binding {
        observation_id,
        overlay_id: None,
        publication_revision: 1,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    }
}

/// A batch of `statuses` under `definition`, with a liveness age in its trailer, so it also
/// writes the header's metrics.
fn batch(definition: &str, statuses: &[i64]) -> Vec<u8> {
    batch_at(definition, statuses, BASE)
}

/// [`batch`], its events at `time_unix_nano`.
fn batch_at(definition: &str, statuses: &[i64], time_unix_nano: u64) -> Vec<u8> {
    batch_with(&header(), definition, statuses, time_unix_nano)
}

/// [`batch`] under its own `seed`, as each batch an SDK sends has.
fn seeded(seed: u8, statuses: &[i64]) -> Vec<u8> {
    let header = BatchHeader {
        seed: [seed; 16],
        ..header()
    };
    batch_with(&header, ONE_INT, statuses, BASE)
}

fn batch_with(
    header: &BatchHeader<'_>,
    definition: &str,
    statuses: &[i64],
    time_unix_nano: u64,
) -> Vec<u8> {
    let definition = EncodingDefinition::from_json(definition.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(header).unwrap();
    let slot = encoder
        .add_event_definition(&definition, &binding("obs_one"))
        .unwrap();
    for status in statuses {
        let fields = [FieldValue::Value(Value::Int(*status))];
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .unwrap();
    }
    encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_batches_reach_clickhouse_with_no_queue() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume(&endpoint, source, std::future::pending());

    // A good batch: acknowledged once its rows and its metrics are written, and not before. Its
    // first event insert is refused, and so is its first post to the collector.
    stand.fail_next("observation_events", 1);
    stand.fail_next("/v1/metrics", 1);
    let good = sender
        .send(batch(ONE_INT, &[200, 201]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(good).await, Ok(()));
    assert_eq!(
        stand.failures_left("observation_events"),
        0,
        "the refused insert was retried before the batch was acknowledged"
    );
    assert_eq!(
        stand.failures_left("/v1/metrics"),
        0,
        "the refused metrics were posted again before the batch was acknowledged"
    );
    // Every catalog row is stored before the event rows that name it.
    let order: Vec<String> = stand
        .received()
        .iter()
        .filter_map(|request| request.table().map(str::to_string))
        .collect();
    let events_at = order
        .iter()
        .position(|table| table == "observation_events")
        .unwrap();
    for catalog in [
        "observation_encodings",
        "observation_bindings",
        "observation_resources",
    ] {
        let at = order.iter().position(|table| table == catalog).unwrap();
        assert!(
            at < events_at,
            "{catalog} before observation_events: {order:?}"
        );
    }
    let events = stand.inserts_into("observation_events");
    assert_eq!(events.len(), 1);
    let columns = column_names(&events[0].body);
    assert_eq!(columns.first().map(String::as_str), Some("ServiceName"));
    assert_eq!(
        columns.len(),
        37,
        "the table's own columns and nothing before them"
    );
    assert!(events[0]
        .target
        .contains("INSERT INTO `observations`.`observation_events` (`ServiceName`, "));
    for catalog in [
        "observation_encodings",
        "observation_bindings",
        "observation_resources",
    ] {
        let inserts = stand.inserts_into(catalog);
        assert_eq!(inserts.len(), 1, "{catalog}");
        let own: Vec<String> = struct_observations::typed::catalog_columns(catalog)
            .iter()
            .map(|(name, _)| name.to_string())
            .collect();
        assert_eq!(
            column_names(&inserts[0].body),
            own,
            "{catalog}: the table's own columns and nothing before them"
        );
    }
    // The header's liveness age went to the collector as OTLP metrics, stored once.
    assert_eq!(stand.posts_to("/v1/metrics"), 1);

    // A batch under a definition the store does not hold: each record is dead-lettered alone. The
    // first dead letter's insert is refused, and written again before the batch is acknowledged.
    stand.fail_next(dead_letter_table::TABLE, 1);
    let refused = sender
        .send(batch(UNPUBLISHED, &[1, 2]), 1_800_000_000_500)
        .await
        .unwrap();
    assert_eq!(within(refused).await, Ok(()));
    assert_eq!(stand.failures_left(dead_letter_table::TABLE), 0);
    // A batch that does not frame is parked whole.
    let garbage = sender
        .send(b"not a batch".to_vec(), 1_800_000_000_900)
        .await
        .unwrap();
    assert_eq!(within(garbage).await, Ok(()));
    let letters = dead_letter_rows(&stand);
    let mut seen: Vec<(String, u8)> = letters
        .iter()
        .map(|(reason, kind, _)| (reason.clone(), *kind))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("unknown_definition".to_string(), 0),
            ("unknown_definition".to_string(), 0),
            ("unreadable_batch".to_string(), 1)
        ]
    );
    for (_, _, envelope) in &letters {
        let letter = deadletter::decode(envelope).unwrap();
        match letter.kept {
            Kept::Record(record) => assert!(record.standalone().is_ok()),
            Kept::Batch(batch) => assert_eq!(batch, b"not a batch"),
        }
    }
    // No event rows for the refused batch.
    assert_eq!(stand.inserts_into("observation_events").len(), 1);

    // Every sender gone: the consumer stops on its own.
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_letters_wait_their_turn_and_the_batch_waits_for_them() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume(&endpoint, source, std::future::pending());
    stand.hold(dead_letter_table::TABLE);

    // 300 records under a definition the store does not hold, within the rate allowance: more
    // dead letters than the table's queue takes, while none of their inserts is answered.
    let statuses: Vec<i64> = (0..300).collect();
    let mut acknowledgement = sender
        .send(batch(UNPUBLISHED, &statuses), 1_800_000_000_000)
        .await
        .unwrap();
    until(|| stand.holding() > 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        stand.most_held() <= dead_letter_table::INSERTS_IN_FLIGHT,
        "no more dead-letter inserts in flight than the table allows"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut acknowledgement)
            .await
            .is_err(),
        "not acknowledged while its dead letters are unwritten"
    );

    // The held inserts are answered, the first two with an error, and written again. Letters
    // waiting together share an insert, so one insert may fail both times and wait out two
    // backoffs before it is written.
    stand.fail_next(dead_letter_table::TABLE, 2);
    stand.release();
    assert_eq!(within(acknowledgement).await, Ok(()));
    assert_eq!(stand.failures_left(dead_letter_table::TABLE), 0);
    let letters = dead_letter_rows(&stand);
    assert_eq!(letters.len(), 300, "every dead letter stored, each once");
    assert!(
        stand.inserts_into(dead_letter_table::TABLE).len() < 300,
        "letters waiting together share an insert"
    );
    for (reason, kind, envelope) in &letters {
        assert_eq!((reason.as_str(), *kind), ("unknown_definition", 0));
        let Kept::Record(record) = deadletter::decode(envelope).unwrap().kept else {
            panic!("a record's dead letter keeps the record");
        };
        assert!(record.standalone().is_ok());
    }
    let mut envelopes: Vec<&Vec<u8>> = letters.iter().map(|(_, _, envelope)| envelope).collect();
    envelopes.sort();
    envelopes.dedup();
    assert_eq!(envelopes.len(), 300, "300 different records");

    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_finishes_the_batches_in_flight_and_hands_back_the_rest() {
    let (stand, endpoint) = stand().await;
    let first = batch(ONE_INT, &[200]);
    let second = batch(ONE_INT, &[201]);
    let third = batch(ONE_INT, &[202]);
    // Room for the first three batches, not the fourth; two in flight at once.
    let (sender, source) = channel(first.len() + second.len() + third.len());
    let (stop, stopped) = oneshot::channel::<()>();
    let window = run::Window {
        per_partition: 2,
        bytes_per_partition: 1 << 20,
    };
    let consumer = consume_window(&endpoint, source, window, async {
        let _ = stopped.await;
    });
    stand.hold("observation_events");

    let first = sender.send(first, 1_800_000_000_000).await.unwrap();
    let second = sender.send(second, 1_800_000_000_100).await.unwrap();
    // Their event inserts are held: both batches are in flight.
    until(|| stand.holding() == 2).await;
    // Taken, and waiting for room in the window.
    let third = sender.send(third, 1_800_000_000_200).await.unwrap();
    let fourth = tokio::spawn({
        let sender = sender.clone();
        async move {
            sender
                .send(batch(ONE_INT, &[203]), 1_800_000_000_300)
                .await
                .err()
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!fourth.is_finished(), "the fourth send waits for room");
    assert_eq!(stand.holding(), 2, "the window holds two batches");

    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !consumer.is_finished(),
        "a stop waits for the batches in flight"
    );
    stand.release();

    assert_eq!(within(first).await, Ok(()), "a batch in flight is finished");
    assert_eq!(
        within(second).await,
        Ok(()),
        "a batch in flight is finished"
    );
    assert_eq!(
        within(third).await,
        Err(NotAcknowledged),
        "the batch that was not started goes back"
    );
    assert_eq!(
        within(fourth).await.unwrap(),
        Some(SendError::Closed),
        "the waiting send fails"
    );
    within(consumer).await.unwrap();
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        2,
        "only the batches in flight were written"
    );
    assert_eq!(
        sender.try_send(b"x".to_vec(), 0).err(),
        Some(SendError::Closed)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_in_flight_share_one_query_and_the_fixed_window() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume(&endpoint, source, std::future::pending());
    stand.hold("observation_events");
    let mut sent = Vec::new();
    for statuses in [&[300][..], &[301, 302], &[303, 304, 305]] {
        sent.push(
            sender
                .send(batch(ONE_INT, statuses), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    // All three batches' event inserts wait in ClickHouse's window at once.
    until(|| stand.holding() == 3).await;
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 3, "one event insert per batch");
    let targets: std::collections::BTreeSet<&str> = inserts
        .iter()
        .map(|request| request.target.as_str())
        .collect();
    assert_eq!(targets.len(), 1, "one query and settings: {targets:?}");
    let target = targets.first().unwrap();
    assert!(
        target.contains("async_insert_busy_timeout_max_ms=3000"),
        "{target}"
    );
    assert!(
        target.contains("async_insert_use_adaptive_busy_timeout=0"),
        "{target}"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_adaptive_flush_replaces_the_fixed_window_in_every_insert() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_permits(settings(&endpoint), INSERTS_IN_FLIGHT)
            .unwrap()
            .flushing(Flush::Adaptive {
                max_ms: 1_000,
                max_bytes: 64 << 20,
            }),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_typed(
        &endpoint,
        source,
        run::Window::default(),
        typed,
        std::future::pending(),
    );
    let written = sender
        .send(batch(ONE_INT, &[300]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    let target = &inserts[0].target;
    for setting in [
        "async_insert=1",
        "wait_for_async_insert=1",
        "async_insert_deduplicate=1",
        "async_insert_busy_timeout_max_ms=1000",
        "async_insert_use_adaptive_busy_timeout=1",
        "async_insert_max_data_size=67108864",
    ] {
        assert!(target.contains(setting), "{setting} in {target}");
    }
    assert!(!target.contains("=3000"), "{target}");
    assert!(
        !target.contains("async_insert_use_adaptive_busy_timeout=0"),
        "{target}"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_window_and_a_raised_insert_cap_every_queued_batch_waits_in_clickhouse_at_once() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_typed(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed,
        std::future::pending(),
    );
    stand.hold("observation_events");
    // More than the default window's 16 batches and the writer's 64 inserts.
    let batches = 80;
    let mut sent = Vec::new();
    for status in 0..batches {
        sent.push(
            sender
                .send(batch(ONE_INT, &[300 + status]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == batches as usize).await;
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        batches as usize
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_window_the_insert_cap_bounds_the_inserts_in_clickhouse() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 20).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_typed(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed,
        std::future::pending(),
    );
    stand.hold("observation_events");
    let batches = 30;
    let mut sent = Vec::new();
    for status in 0..batches {
        sent.push(
            sender
                .send(batch(ONE_INT, &[300 + status]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 20).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 20, "no more inserts than the cap");
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        batches as usize
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// Room in the unpacked bound for `batches` batches of `payload`'s size, as each reserves it.
fn unpacked_room(payload: &[u8], batches: usize) -> usize {
    process::unpacked_charge(payload).div_ceil(1024) * 1024 * batches
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_window_the_unpacked_bound_holds_a_burst_to_the_batches_it_has_room_for() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        unpacked_room(&batch(ONE_INT, &[300]), 5),
        typed,
        std::future::pending(),
    );
    stand.hold("observation_events");
    // Every batch is queued at once, and the writer would take them all.
    let batches = 30;
    let mut sent = Vec::new();
    for status in 0..batches {
        sent.push(
            sender
                .send(batch(ONE_INT, &[300 + status]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        stand.most_held(),
        5,
        "no more batches unpacked than the bound holds"
    );
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        batches as usize
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_gives_its_unpacked_room_back_once_written_refused_or_retried() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    // Room for one batch at a time: a batch that kept its room would stop every later one.
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        unpacked_room(&batch(UNPUBLISHED, &[1, 2]), 1),
        typed,
        std::future::pending(),
    );
    // The first insert of each events table fails and is written again.
    stand.fail_next("observation_events", 1);
    let mut sent = Vec::new();
    for payload in [
        batch(ONE_INT, &[300]),
        // Refused whole: each record is dead-lettered.
        batch(UNPUBLISHED, &[1, 2]),
        // Does not frame: parked whole.
        b"not a batch".to_vec(),
        batch(ONE_INT, &[301]),
        batch(ONE_INT, &[302]),
    ] {
        sent.push(sender.send(payload, 1_800_000_000_000).await.unwrap());
    }
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(stand.failures_left("observation_events"), 0);
    assert_eq!(stand.inserts_into("observation_events").len(), 3);
    assert_eq!(dead_letter_rows(&stand).len(), 3);
    drop(sender);
    within(consumer).await.unwrap();
}

/// `payload` with every record's body empty: each frame two bytes, its kind and a zero length.
fn emptied(payload: &[u8]) -> Vec<u8> {
    let batch = parse(payload).unwrap();
    let mut out = Vec::with_capacity(payload.len());
    let mut done = 0;
    for frame in &batch.records {
        let start = frame.body.as_ptr() as usize - payload.as_ptr() as usize;
        // Every body here is under 128 bytes: its length takes one byte.
        out.extend_from_slice(&payload[done..start - 1]);
        out.push(0);
        done = start + frame.body.len();
    }
    out.extend_from_slice(&payload[done..]);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn framed_empty_records_are_refused_one_by_one_and_give_their_room_back() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let empty = emptied(&batch(
        ONE_INT,
        &[300; struct_observation_codec::MAX_RECORDS],
    ));
    let trailing = [empty.as_slice(), &[0]].concat();
    // Room for one batch of empty records: each must give it back before the next is read.
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        unpacked_room(&empty, 1),
        typed,
        std::future::pending(),
    );
    stand.hold("observation_events");
    let mut sent = Vec::new();
    for payload in [
        empty.clone(),
        batch(ONE_INT, &[300]),
        // Does not frame: parked whole.
        trailing,
        empty.clone(),
        batch(ONE_INT, &[301]),
    ] {
        sent.push(sender.send(payload, 1_800_000_000_000).await.unwrap());
    }
    // The first valid batch waits on storage, holding its room; the malformed batch after it is
    // still parked, and the first batch's records are refused one by one, as many dead-lettered
    // as a minute allows.
    let letters = struct_observations::settings::DEAD_LETTERS_PER_MINUTE as usize + 1;
    until(|| dead_letter_rows(&stand).len() == letters).await;
    assert_eq!(stand.holding(), 1);
    stand.release();
    // Once it is written, the second batch of empty records has room and is refused in turn.
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    assert_eq!(dead_letter_rows(&stand).len(), letters);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_waiting_only_on_its_dead_letters_leaves_room_for_the_next() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let empty = emptied(&batch(
        ONE_INT,
        &[300; struct_observation_codec::MAX_RECORDS],
    ));
    // Room for the batch of empty records while it is processed, and nothing more.
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        unpacked_room(&empty, 1),
        typed,
        std::future::pending(),
    );
    stand.hold(dead_letter_table::TABLE);
    let refused = sender.send(empty, 1_800_000_000_000).await.unwrap();
    until(|| stand.holding() > 0).await;
    // Its dead letters wait on storage; once processed it keeps only what they are built from,
    // so the valid batches behind it are inserted meanwhile.
    let mut written = Vec::new();
    for status in [301, 302, 303] {
        written.push(
            sender
                .send(batch(ONE_INT, &[status]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.inserts_into("observation_events").len() == 3).await;
    assert!(stand.holding() > 0, "the dead letters are still held");
    // Acknowledged in queue order, once the dead letters before them are written.
    stand.release();
    assert_eq!(within(refused).await, Ok(()));
    for written in written {
        assert_eq!(within(written).await, Ok(()));
    }
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_room_for_less_than_one_batch_the_combining_writer_writes_one_batch_at_a_time() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    // Without the bound, batches queued together share one combined insert.
    let typed = combining(&endpoint, waiting(Duration::from_millis(200)));
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        4 * 1024,
        typed,
        std::future::pending(),
    );
    assert!(process::unpacked_charge(&seeded(1, &[301])) > 4 * 1024);
    stand.hold("observation_events");
    let mut sent = Vec::new();
    for seed in 1..=3u8 {
        sent.push(
            sender
                .send(seeded(seed, &[300 + i64::from(seed)]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(stand.most_held(), 1, "one batch at a time");
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        3,
        "each batch alone in its insert"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_room_for_less_than_one_batch_a_combined_retry_keeps_the_room_until_it_is_written() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = combining(&endpoint, waiting(Duration::from_millis(200)));
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        4 * 1024,
        typed,
        std::future::pending(),
    );
    // The first events insert fails and is written again before the next batch starts.
    stand.fail_next("observation_events", 1);
    stand.hold("observation_events");
    let mut sent = Vec::new();
    for seed in 1..=3u8 {
        sent.push(
            sender
                .send(seeded(seed, &[400 + i64::from(seed)]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(
        stand.most_held(),
        1,
        "one batch at a time, its retry included"
    );
    assert_eq!(stand.failures_left("observation_events"), 0);
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        3,
        "the retried batch and each later one stored in its own insert"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_drains_batches_waiting_for_unpacked_room_one_at_a_time() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let (stop, stopped) = oneshot::channel::<()>();
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 1_024).unwrap(),
        catalogs: CatalogCache::default(),
    });
    // Room for one batch: the others wait for its reservation.
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        unpacked_room(&batch(ONE_INT, &[500]), 1),
        typed,
        async {
            let _ = stopped.await;
        },
    );
    stand.hold("observation_events");
    let first = sender
        .send(batch(ONE_INT, &[500]), 1_800_000_000_000)
        .await
        .unwrap();
    until(|| stand.holding() == 1).await;
    let second = sender
        .send(batch(ONE_INT, &[501]), 1_800_000_000_100)
        .await
        .unwrap();
    let third = sender
        .send(batch(ONE_INT, &[502]), 1_800_000_000_200)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stand.most_held(), 1, "the others wait for its room");

    // Batches waiting for room have started: a stop finishes them, still one at a time.
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !consumer.is_finished(),
        "a stop waits for the batches started"
    );
    stand.release();
    for written in [first, second, third] {
        assert_eq!(within(written).await, Ok(()));
    }
    within(consumer).await.unwrap();
    assert_eq!(stand.most_held(), 1, "never more than the room allows");
    assert_eq!(stand.inserts_into("observation_events").len(), 3);
    assert_eq!(
        sender.try_send(b"x".to_vec(), 0).err(),
        Some(SendError::Closed),
        "nothing is taken after the stop"
    );
}

/// A writer combining event rows by `combine`, with no window: one installation's server.
fn combining(stand_endpoint: &str, combine: Combine) -> Arc<TypedWriter> {
    Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(stand_endpoint), 1_024)
            .unwrap()
            .combining(combine),
        catalogs: CatalogCache::default(),
    })
}

/// The open-source combining, waiting `wait` for a group.
fn waiting(wait: Duration) -> Combine {
    Combine {
        wait,
        ..Combine::OPEN_SOURCE
    }
}

/// The consumer on `typed`, with no window.
fn consume_combined(
    endpoint: &str,
    source: ChannelSource,
    typed: Arc<TypedWriter>,
) -> JoinHandle<()> {
    consume_typed(
        endpoint,
        source,
        run::Window::UNBOUNDED,
        typed,
        std::future::pending(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn combined_batches_share_one_events_insert_and_a_resent_seed_is_stored_once() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(500))),
    );
    let mut sent = Vec::new();
    for seed in 1..=3 {
        let body = seeded(seed, &[200 + i64::from(seed)]);
        sent.push(sender.send(body, 1_800_000_000_000).await.unwrap());
    }
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1, "three batches, one events insert");
    let target = &inserts[0].target;
    for setting in [
        "`BatchSeed`",
        "FORMAT Native&",
        "async_insert=0",
        "insert_deduplicate=1",
    ] {
        assert!(target.contains(setting), "{target}");
    }
    assert!(!target.contains("wait_for_async_insert"), "{target}");
    // The same batch again, as an SDK resends it: acknowledged, never inserted again.
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let again = sender
        .send(seeded(2, &[202]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(again).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_singleton_does_not_wait_or_allocate_a_native_block() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let combine = Combine {
        wait: Duration::from_secs(600),
        max_bytes: 1,
        ..Combine::OPEN_SOURCE
    };
    let consumer = consume_combined(&endpoint, source, combining(&endpoint, combine));
    let sent = sender
        .send(seeded(60, &[260]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(sent).await, Ok(()));
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    assert!(inserts[0]
        .target
        .contains("FORMAT RowBinaryWithNamesAndTypes"));
    drop(sender);
    within(consumer).await.unwrap();
}

/// `count` events under their own `seed`.
fn seeded_many(seed: u8, count: usize) -> Vec<u8> {
    let statuses: Vec<i64> = (0..count as i64).collect();
    seeded(seed, &statuses)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_closes_on_its_bytes_and_never_on_a_row_count() {
    // A batch's most records, and enough such batches for more rows than one batch's insert holds.
    const ROWS: usize = struct_observation_codec::MAX_RECORDS;
    const BATCHES: u8 = 20;
    let (stand, endpoint) = stand().await;
    // One batch alone, as RowBinary, gives the header's and one row's bytes.
    let (sender, source) = channel(64 << 20);
    let measure = consume_combined(
        &endpoint,
        source,
        combining(
            &endpoint,
            Combine {
                native: false,
                ..waiting(Duration::from_millis(20))
            },
        ),
    );
    let alone = sender
        .send(seeded_many(60, ROWS), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(alone).await, Ok(()));
    drop(sender);
    within(measure).await.unwrap();
    let body = stand.inserts_into("observation_events")[0].body.clone();
    let header_bytes = header_len(&body);
    let row_bytes = (body.len() - header_bytes) / ROWS;
    assert_eq!((body.len() - header_bytes) % ROWS, 0);
    // 20 batches of 4,096 rows: 81,920 rows, more than one batch's insert may hold. The group's
    // wait is far off, so only its bytes can close it.
    let (sender, source) = channel(64 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(
            &endpoint,
            Combine {
                wait: Duration::from_secs(600),
                max_bytes: header_bytes + usize::from(BATCHES) * ROWS * row_bytes,
                native: false,
                ..Combine::OPEN_SOURCE
            },
        ),
    );
    let mut written = Vec::new();
    for seed in 1..=BATCHES {
        written.push(tokio::spawn(
            sender
                .send(seeded_many(seed, ROWS), 1_800_000_000_000)
                .await
                .unwrap(),
        ));
    }
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(
        inserts.len(),
        2,
        "the batch alone, then 20 batches in one group"
    );
    let rows = (inserts[1].body.len() - header_bytes) / row_bytes;
    assert_eq!(rows, usize::from(BATCHES) * ROWS);
    assert!(
        rows > struct_observations::typed::MAX_INSERT_ROWS,
        "{rows} rows in one group"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_closes_after_the_open_source_wait() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, Combine::OPEN_SOURCE),
    );
    let warm = sender
        .send(seeded(70, &[270]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(warm).await, Ok(()));
    let start = tokio::time::Instant::now();
    let sent = sender
        .send(seeded(71, &[271]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(sent).await, Ok(()));
    let waited = start.elapsed();
    assert!(
        waited >= struct_observations::combine::GROUP_WAIT,
        "{waited:?}"
    );
    assert!(
        waited < struct_observations::combine::GROUP_WAIT * 5,
        "{waited:?}"
    );
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 2, "each lone batch closes its own group");
    assert!(inserts[1].target.contains("FORMAT Native&"));
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_unpacked_room_for_one_batch_each_group_closes_on_its_wait() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    // Room for less than one batch: each runs alone, holding the whole bound, so a group never
    // gets a second batch and must close on its wait rather than wait for room.
    let consumer = consume_unpacked(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        1,
        combining(&endpoint, waiting(Duration::from_millis(200))),
        std::future::pending(),
    );
    let mut written = Vec::new();
    for seed in 80..=82 {
        written.push(tokio::spawn(
            sender
                .send(seeded(seed, &[i64::from(seed)]), 1_800_000_000_000)
                .await
                .unwrap(),
        ));
    }
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 3);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn combined_rows_are_built_only_within_the_writers_byte_bound() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    // A bound of one KiB, the least a body takes: one batch's rows at a time.
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 1_024, 1)
            .unwrap()
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_combined(&endpoint, source, typed);
    let warm = sender
        .send(seeded(60, &[260]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(warm).await, Ok(()));
    stand.hold("observation_events");
    let mut written = Vec::new();
    for seed in 61..=63 {
        let batch = seeded(seed, &[i64::from(seed) + 200]);
        written.push(tokio::spawn(
            sender.send(batch, 1_800_000_000_000).await.unwrap(),
        ));
    }
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 1, "the other batches wait for bytes");
    assert!(written.iter().all(|written| !written.is_finished()));
    stand.release();
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 4, "one batch per insert, warm-up included");
    assert!(
        inserts
            .iter()
            .all(|insert| insert.target.contains("FORMAT RowBinaryWithNamesAndTypes")),
        "no room to build a Native block: RowBinary rows"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_sent_again_while_its_group_is_inserted_waits_for_that_insert() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(200))),
    );
    // Catalog rows first, so only the events insert is held below.
    let warm = sender
        .send(seeded(20, &[220]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(warm).await, Ok(()));
    stand.hold("observation_events");
    let first = sender
        .send(seeded(21, &[221]), 1_800_000_000_000)
        .await
        .unwrap();
    // The copy and another batch arrive only once the original's insert is in ClickHouse.
    until(|| stand.holding() == 1).await;
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let copy = sender
        .send(seeded(21, &[221]), 1_800_000_000_000)
        .await
        .unwrap();
    let other = sender
        .send(seeded(22, &[222]), 1_800_000_000_000)
        .await
        .unwrap();
    until(|| stand.holding() == 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 2, "the copy makes no insert of its own");
    let (first, copy, other) = (tokio::spawn(first), tokio::spawn(copy), tokio::spawn(other));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !first.is_finished() && !copy.is_finished(),
        "both wait for the insert"
    );
    stand.release();
    for written in [first, copy, other] {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 3);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seed_past_its_retention_is_written_again() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let combine = Combine {
        wait: Duration::from_millis(20),
        retain: Duration::from_millis(300),
        keep: 0,
        ..Combine::OPEN_SOURCE
    };
    let consumer = consume_combined(&endpoint, source, combining(&endpoint, combine));
    let first = sender
        .send(seeded(30, &[230]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(first).await, Ok(()));
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let within_retention = sender
        .send(seeded(30, &[230]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(within_retention).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = sender
        .send(seeded(30, &[230]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(after).await, Ok(()));
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        2,
        "the deduplication is bounded by the retention"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_older_than_the_recent_count_is_confirmed_by_position() {
    let (stand, endpoint) = stand().await;
    *stand.refusal.lock().unwrap() = "Code: 49. Invalid partition key size: 0".into();
    *stand.positions.lock().unwrap() = vec!["0\n1\n".into()];
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(11, &[211, 212]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.counts.load(Ordering::SeqCst), 1);
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 1);
    assert!(stand.inserts_into("observation_events").is_empty());
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_acknowledgement_checks_committed_positions_before_retrying() {
    let (stand, endpoint) = stand().await;
    // Startup is quiet. The timed-out group is still committing a later partition.
    *stand.busy.lock().unwrap() = vec!["0".into(), "1".into(), "0".into()];
    *stand.refusal.lock().unwrap() = "gateway timeout".into();
    *stand.positions.lock().unwrap() = vec!["0\n1\n".into()];
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(11, &[211, 212]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.counts.load(Ordering::SeqCst), 1);
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 1);
    assert!(stand.inserts_into("observation_events").is_empty());
    assert_eq!(stand.queries(b"SELECT (SELECT count()").len(), 3);
    // Re-submit before any eviction. The original group had no receipt.
    *stand.older_seeds.lock().unwrap() = vec![hex::encode_upper([11u8; 16])];
    let resent = sender
        .send(seeded(11, &[211, 212]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(resent).await, Ok(()));
    assert!(stand.inserts_into("observation_events").is_empty());
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_commit_hands_back_the_claim_and_repairs_only_missing_positions() {
    let (stand, endpoint) = stand().await;
    *stand.refusal.lock().unwrap() = "gateway timeout".into();
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(11, &[211, 212]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.counts.load(Ordering::SeqCst), 1);
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 2);
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    assert_repair(
        &inserts[0],
        "1a0c8f2e780a6b99b2bd3b18466ead9952b3dc623b9d142edf21df48eeeba78f",
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_combined_retry_clickhouse_answers_with_its_empty_flush_error_is_stored_once_its_rows_are(
) {
    let (stand, endpoint) = stand().await;
    *stand.refusal.lock().unwrap() = "Code: 49. DB::Exception: Invalid partition key size: 0: \
        While executing WaitForAsyncInsert. (LOGICAL_ERROR)"
        .into();
    // The first count finds none of the rows, so the insert is sent again; the second finds both.
    *stand.stored_rows.lock().unwrap() = vec!["0".into(), "2".into()];
    stand.fail_next("observation_events", 2);
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(11, &[211, 212]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(
        stand.failures_left("observation_events"),
        0,
        "refused twice"
    );
    assert_eq!(stand.counts.load(Ordering::SeqCst), 2);
    assert!(
        stand.inserts_into("observation_events").is_empty(),
        "no third insert"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_too_many_seeds_for_one_query_is_counted_in_bounded_queries() {
    let (stand, endpoint) = stand().await;
    let one_event = |index: u16| {
        let mut seed = [0u8; 16];
        seed[..2].copy_from_slice(&index.to_be_bytes());
        seed[15] = 1;
        let header = BatchHeader { seed, ..header() };
        batch_with(&header, ONE_INT, &[i64::from(index)], BASE)
    };
    // One batch alone gives the header's and one row's bytes, so the group below closes exactly
    // when its 6,100th batch arrives, however long they take to arrive.
    let (sender, source) = channel(1 << 20);
    // RowBinary groups, whose bytes are the header's and the rows'.
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(
            &endpoint,
            Combine {
                native: false,
                ..waiting(Duration::from_millis(20))
            },
        ),
    );
    let alone = sender
        .send(one_event(6_100), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(alone).await, Ok(()));
    drop(sender);
    within(consumer).await.unwrap();
    let body = stand.inserts_into("observation_events")[0].body.clone();
    let header_bytes = header_len(&body);
    let row_bytes = body.len() - header_bytes;
    *stand.refusal.lock().unwrap() = "Code: 49. DB::Exception: Invalid partition key size: 0: \
        While executing WaitForAsyncInsert. (LOGICAL_ERROR)"
        .into();
    let mut counts = vec!["1000".to_string(); 6];
    counts.push("100".into());
    *stand.stored_rows.lock().unwrap() = counts;
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(256 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(
            &endpoint,
            Combine {
                wait: Duration::from_secs(600),
                max_bytes: header_bytes + 6_100 * row_bytes,
                native: false,
                ..Combine::OPEN_SOURCE
            },
        ),
    );
    let mut written = Vec::new();
    for index in 0..6_100u16 {
        written.push(tokio::spawn(
            sender
                .send(one_event(index), 1_800_000_000_000)
                .await
                .unwrap(),
        ));
    }
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    let queries: Vec<usize> = stand
        .received()
        .iter()
        .filter(|request| request.body.starts_with(b"SELECT count() FROM"))
        .map(|request| request.body.len())
        .collect();
    assert_eq!(queries.len(), 7, "6,100 seeds in queries of at most 1,000");
    assert!(
        queries.iter().all(|&bytes| bytes < 64 * 1024),
        "{queries:?}"
    );
    assert_eq!(
        stand.failures_left("observation_events"),
        0,
        "one refused group"
    );
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        1,
        "only the batch alone: the group is not sent again"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// The bytes of a `RowBinaryWithNamesAndTypes` body's header: the column count, names and types.
fn header_len(body: &[u8]) -> usize {
    let mut reader = Reader(body);
    let count = reader.varint().unwrap();
    for _ in 0..2 * count {
        reader.text().unwrap();
    }
    body.len() - reader.0.len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_recognises_a_seed_among_the_newest_even_after_eight_days() {
    let (stand, endpoint) = stand().await;
    let seed = hex::encode_upper([9u8; 16]);
    stand
        .older_seeds
        .lock()
        .unwrap()
        .push(format!("{seed}\t1\t691200000"));
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let stored = sender
        .send(seeded(9, &[209]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(stored).await, Ok(()));
    assert!(stand.inserts_into("observation_events").is_empty());
    let reads = stand.queries(b"SELECT hex(BatchSeed)");
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert!(reads[0].contains("WHERE IngestedAt >= now64(9) - INTERVAL 300 SECOND"));
    let order = "GROUP BY BatchSeed ORDER BY max(IngestedAt) DESC, BatchSeed";
    assert!(reads[0].contains(&format!(
        "{order} LIMIT 50001 SETTINGS max_rows_to_group_by"
    )));
    assert!(!reads[1].contains("WHERE"), "the floor covers every age");
    assert!(reads[1].contains(&format!(
        "{order} LIMIT 10000 SETTINGS max_rows_to_group_by"
    )));
    let positions = stand.queries(b"SELECT DISTINCT Position");
    assert_eq!(positions.len(), 1);
    assert!(positions[0].contains(&seed));
    if let Some((_, interval)) = positions[0].split_once("INTERVAL ") {
        let seconds = interval.split_whitespace().next().unwrap();
        assert!(seconds.parse::<u64>().unwrap() >= 691_200);
    }
    *stand.positions.lock().unwrap() = vec![String::new()];
    let new = sender
        .send(seeded(10, &[210]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(new).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_recent_read_checks_unlisted_seeds_on_demand() {
    let (stand, endpoint) = stand().await;
    // The extra row signals overflow. Neither batch below appears even in that extra row.
    *stand.stored_seeds.lock().unwrap() = (0..50_001)
        .map(|index| format!("{index:032X}\t1\t0"))
        .collect();
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let resent = sender
        .send(seeded(42, &[242]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(resent).await, Ok(()));
    let reads = stand.queries(b"SELECT hex(BatchSeed)");
    assert_eq!(reads.len(), 1, "the recent read already covers the floor");
    assert!(reads[0].contains("LIMIT 50001 SETTINGS max_rows_to_group_by"));
    assert!(stand.inserts_into("observation_events").is_empty());

    // A genuinely new seed also misses the cache. Its empty lookup must allow the insert.
    *stand.positions.lock().unwrap() = vec![String::new()];
    let new = sender
        .send(seeded(43, &[243]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(new).await, Ok(()));
    let positions = stand.queries(b"SELECT DISTINCT Position");
    assert_eq!(positions.len(), 2);
    for (query, seed) in positions.iter().zip([42u8, 43]) {
        assert!(query
            .to_ascii_lowercase()
            .contains(&hex::encode([seed; 16])));
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seed_read_cut_short_by_a_late_exception_is_read_again_before_any_event_insert() {
    let (stand, endpoint) = stand().await;
    let (stored, other) = (hex::encode_upper([40u8; 16]), hex::encode_upper([41u8; 16]));
    *stand.seed_reads.lock().unwrap() = vec![
        format!("{other}\t1\t0\nCode: 241. DB::Exception: memory limit exceeded"),
        format!("{other}\t1\t0\n{stored}\t1\t0\n"),
    ];
    *stand.stored_seeds.lock().unwrap() = vec![format!("{stored}\t1\t0")];
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    // Missing from the first, cut-short read: written again had that read been used.
    let resent = sender
        .send(seeded(40, &[240]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(resent).await, Ok(()));
    let reads = stand.queries(b"SELECT hex(BatchSeed)");
    assert!(reads.len() >= 2 && reads[0] == reads[1], "{reads:?}");
    assert!(stand.inserts_into("observation_events").is_empty());
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_inserts_wait_until_clickhouse_holds_no_insert_into_the_table() {
    let (stand, endpoint) = stand().await;
    *stand.busy.lock().unwrap() = vec!["2\n".into(), "1\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(50, &[250]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    let received = stand.received();
    let checks: Vec<usize> = received
        .iter()
        .enumerate()
        .filter(|(_, request)| request.body.starts_with(b"SELECT (SELECT count()"))
        .map(|(index, _)| index)
        .collect();
    let insert = received
        .iter()
        .position(|request| request.table() == Some("observation_events"))
        .unwrap();
    assert_eq!(checks.len(), 3, "checked until nothing was pending");
    assert!(insert > checks[2], "the event insert came after");
    drop(sender);
    within(consumer).await.unwrap();
}

/// The same wire batch can yield different accepted positions as definitions arrive.
fn two_definitions() -> Vec<u8> {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    for (text, id, status) in [(ONE_INT, "obs_one", 201), (UNPUBLISHED, "obs_later", 202)] {
        let definition = EncodingDefinition::from_json(text.as_bytes()).unwrap();
        let slot = encoder
            .add_event_definition(&definition, &binding(id))
            .unwrap();
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(status))],
            })
            .unwrap();
    }
    encoder.finish(&Trailer::default()).unwrap()
}

fn checked_with<'a>(batch: &'a [u8], known: &[&str]) -> Processed<'a> {
    let definitions = known
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    process::process(
        batch,
        Origin::default(),
        Prefix::none(),
        &definitions,
        struct_observation_codec::MAX_OTLP_BYTES,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resent_batch_writes_the_event_whose_definition_arrived_later() {
    let (stand, endpoint) = stand().await;
    let typed = combining(
        &endpoint,
        Combine {
            native: false,
            ..waiting(Duration::from_millis(20))
        },
    );
    let batch = two_definitions();
    let first = checked_with(&batch, &[ONE_INT]);
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    let later = checked_with(&batch, &[UNPUBLISHED]);
    assert_eq!(first.accepted(), 1);
    assert_eq!(both.accepted(), 2);
    assert_eq!(later.accepted(), 1);
    within(run::write_typed(&typed, &first, Instant::now())).await;
    *stand.positions.lock().unwrap() = vec!["0\n".into(), "0\n1\n".into()];
    within(run::write_typed(&typed, &both, Instant::now())).await;
    within(run::write_typed(&typed, &both, Instant::now())).await;
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 2, "the last resend adds nothing");
    // The first request can be combined. Pin only the standalone serializer here.
    assert!(!inserts[0].body.is_empty());
    assert_body(
        &first.event_insert(0),
        "fc6217435641d1ccc4ac2284869b6e8fa2125438d0adabc46c0990fec2b0437a",
    );
    assert_repair(&inserts[1], LATER_BODY);
}

/// The last definition adds a 101st partition and forces a second event insert.
fn hundred_and_one_days() -> Vec<u8> {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let one = EncodingDefinition::from_json(ONE_INT.as_bytes()).unwrap();
    let later = EncodingDefinition::from_json(UNPUBLISHED.as_bytes()).unwrap();
    let first = encoder
        .add_event_definition(&one, &binding("obs_one"))
        .unwrap();
    let last = encoder
        .add_event_definition(&later, &binding("obs_later"))
        .unwrap();
    for day in 0..=100 {
        encoder
            .add_event(&Event {
                slot: if day == 100 { last } else { first },
                time_unix_nano: BASE + day * 86_400_000_000_000,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(201))],
            })
            .unwrap();
    }
    encoder.finish(&Trailer::default()).unwrap()
}

fn stored_positions(count: usize) -> String {
    (0..count)
        .map(|position| position.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resend_that_adds_a_101st_day_writes_only_the_new_day() {
    let (stand, endpoint) = stand().await;
    let typed = TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 1, 1_024)
            .unwrap()
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    };
    let batch = hundred_and_one_days();
    let first = checked_with(&batch, &[ONE_INT]);
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    let last = checked_with(&batch, &[UNPUBLISHED]);
    assert_eq!(first.event_insert_count(), 1);
    assert_eq!(both.event_insert_count(), 2);
    assert_eq!(first.accepted(), 100);
    assert_eq!(both.accepted(), 101);
    within(run::write_typed(&typed, &first, Instant::now())).await;

    *stand.positions.lock().unwrap() = vec![stored_positions(100), stored_positions(101)];
    stand.hold("positions");
    let resend = within(run::write_typed(&typed, &both, Instant::now()));
    let contend = async {
        until(|| stand.holding() == 1).await;
        // Queue ahead of any attempt to reserve again. The owner must finish under
        // its original reservation even when the first insert is entirely stored.
        let mut contender = std::pin::pin!(typed.clickhouse.reserve(1_024));
        assert!(futures::poll!(&mut contender).is_pending());
        stand.release();
        within(contender).await.unwrap()
    };
    let ((), permit) = tokio::join!(resend, contend);
    drop(permit);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 1);
    // A smaller plan must also see the completed multi-insert claim.
    within(run::write_typed(&typed, &last, Instant::now())).await;
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 2);
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 2);
    // The first request can be combined. Pin only the standalone serializer here.
    assert!(!inserts[0].body.is_empty());
    assert_body(
        &first.event_insert(0),
        "7085fe93c6d2ce16c3ce3d7949d2118e7da7f81d4ee915043f2ad374e5330909",
    );
    assert_repair(&inserts[1], DAY_100_BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_repair_rebuilds_the_next_insert_without_committed_positions() {
    let (stand, endpoint) = stand().await;
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let batch = hundred_and_one_days();
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    *stand.positions.lock().unwrap() = vec![stored_positions(1), stored_positions(99)];
    stand.fail_next("observation_events", 1);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 2);
    // Only position 99 remains in the first insert. Position 100 stays separate.
    assert_repair(
        &inserts[0],
        "8fb491fa01f79a064a1c2039e958857f4c52d2b0d5f2f416c3e5479c938d9309",
    );
    assert_repair(&inserts[1], DAY_100_BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_flush_can_confirm_the_first_insert_before_the_second_is_stored() {
    let (stand, endpoint) = stand().await;
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let batch = hundred_and_one_days();
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    // A new seed has no rows. The first insert reports an empty flush, but all
    // of its positions are now visible. Only the second insert remains to send.
    *stand.positions.lock().unwrap() = vec![String::new(), stored_positions(100)];
    *stand.refusal.lock().unwrap() = "Code: 49. DB::Exception: Invalid partition key size: 0: \
        While executing WaitForAsyncInsert. (LOGICAL_ERROR)"
        .into();
    stand.fail_next("observation_events", 1);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 2);
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    assert_repair(&inserts[0], DAY_100_BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_row_counts_after_restart_can_hide_different_positions() {
    let (stand, endpoint) = stand().await;
    let seed = hex::encode_upper(header().seed);
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{seed}\t1\t0"));
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let batch = two_definitions();
    // Only position 1 is accepted now. The stored count of one belongs to position 0.
    let later = checked_with(&batch, &[UNPUBLISHED]);
    assert_eq!(later.accepted(), 1);
    within(run::write_typed(&typed, &later, Instant::now())).await;
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 1);
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    assert_repair(&inserts[0], LATER_BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_clickhouse_stored_only_in_part_has_only_its_missing_rows_written() {
    let (stand, endpoint) = stand().await;
    // Position 0 of the batch's two rows is stored: an earlier insert stored only part of it.
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([12u8; 16])));
    *stand.positions.lock().unwrap() = vec!["0\n".into(), "0\n1\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let partial = sender
        .send(seeded(12, &[212, 213]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(partial).await, Ok(()));
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1, "one insert of the missing row");
    assert_repair(
        &inserts[0],
        "ec9ec2118be3c84704be231726c1bcfb7c47e335970c099acfa99c27e65a8a3e",
    );
    let again = sender
        .send(seeded(12, &[212, 213]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(again).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_keeps_its_bytes_while_reading_positions_under_saturation() {
    let (stand, endpoint) = stand().await;
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([16u8; 16])));
    *stand.positions.lock().unwrap() = vec!["0\n".into(), "0\n1\n".into()];
    stand.hold("positions");
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 1, 1_024)
            .unwrap()
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_combined(&endpoint, source, typed.clone());
    let batch = seeded(16, &[216, 217]);
    let first = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    until(|| stand.holding() == 1).await;

    // Queue a contender for the only KiB ahead of a duplicate. If recovery gives its
    // reservation back, the contender takes it and the missing row cannot be written.
    let mut contender = std::pin::pin!(typed.clickhouse.reserve(1_024));
    assert!(futures::poll!(&mut contender).is_pending());
    let copy = sender.send(batch, 1_800_000_000_000).await.unwrap();
    stand.release();
    assert_eq!(within(first).await, Ok(()));
    drop(within(contender).await.unwrap());
    assert_eq!(within(copy).await, Ok(()));
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    let body = &inserts[0].body;
    let has = |value: i64| body.windows(8).any(|bytes| bytes == value.to_le_bytes());
    assert!(has(217) && !has(216), "only the missing row was stored");
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_of_a_batch_stored_in_part_wait_for_the_one_writing_its_missing_rows() {
    let (stand, endpoint) = stand().await;
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([13u8; 16])));
    *stand.positions.lock().unwrap() = vec!["0\n".into(), "0\n1\n".into()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let warm = sender
        .send(seeded(14, &[214]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(warm).await, Ok(()));
    stand.hold("observation_events");
    let first = tokio::spawn(
        sender
            .send(seeded(13, &[213, 214]), 1_800_000_000_000)
            .await
            .unwrap(),
    );
    until(|| stand.holding() == 1).await;
    let copy = tokio::spawn(
        sender
            .send(seeded(13, &[213, 214]), 1_800_000_000_000)
            .await
            .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 1, "the copy makes no insert of its own");
    assert!(!first.is_finished() && !copy.is_finished());
    stand.release();
    assert_eq!(within(first).await.unwrap(), Ok(()));
    assert_eq!(within(copy).await.unwrap(), Ok(()));
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        2,
        "the warm-up and the missing row"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_rows_clickhouse_answers_with_its_empty_flush_error_are_written_once_all_are_there()
{
    let (stand, endpoint) = stand().await;
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([15u8; 16])));
    // Position 1 is missing when first read; after the refused insert, both are there.
    *stand.positions.lock().unwrap() = vec!["0\n".into(), "0\n1\n".into()];
    *stand.refusal.lock().unwrap() = "Code: 49. DB::Exception: Invalid partition key size: 0: \
        While executing WaitForAsyncInsert. (LOGICAL_ERROR)"
        .into();
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(20))),
    );
    let written = sender
        .send(seeded(15, &[215, 216]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.failures_left("observation_events"), 0, "refused once");
    assert!(
        stand.inserts_into("observation_events").is_empty(),
        "not sent again"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_in_flight_insert_a_catalog_row_once() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume(&endpoint, source, std::future::pending());
    stand.hold("observation_encodings");
    let mut sent = Vec::new();
    for statuses in [&[300][..], &[301, 302], &[303, 304, 305]] {
        sent.push(
            sender
                .send(batch(ONE_INT, statuses), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    // The first batch inserts the encoding row; the others wait for it instead of repeating it.
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 1, "one catalog insert at a time");
    assert!(stand.inserts_into("observation_events").is_empty());
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_encodings").len(), 1);
    assert_eq!(stand.inserts_into("observation_events").len(), 3);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_of_a_past_day_share_a_catalog_insert_too() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_permits(settings(&endpoint), INSERTS_IN_FLIGHT).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_typed(
        &endpoint,
        source,
        run::Window::default(),
        typed.clone(),
        std::future::pending(),
    );
    stand.hold("observation_encodings");
    // Two days ago: the catalog cache lets these rows' entries go as soon as they are written.
    let two_days_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        - 2 * 86_400 * 1_000_000_000;
    let mut sent = Vec::new();
    for status in 300..316 {
        sent.push(
            sender
                .send(
                    batch_at(ONE_INT, &[status], two_days_ago),
                    1_800_000_000_000,
                )
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    // Every other batch waits for the owner's encoding, binding and resource rows before any is
    // acknowledged.
    until(|| typed.catalogs.waiting() == 15 * 3).await;
    stand.release();
    // The other batches go on once the one insert is acknowledged, without inserting again.
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    for table in [
        "observation_encodings",
        "observation_bindings",
        "observation_resources",
    ] {
        assert_eq!(stand.inserts_into(table).len(), 1, "{table}");
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 16);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_bodies_wait_for_room_in_their_byte_bound_too() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    // Room for one body at a time.
    let consumer = consume_bounded(
        &endpoint,
        source,
        run::Window::default(),
        1,
        std::future::pending(),
    );
    stand.hold("observation_encodings");
    // Records a day apart: each batch owns its own encoding row.
    let mut sent = Vec::new();
    for (status, time) in [(300, BASE), (301, BASE + 86_400 * 1_000_000_000)] {
        sent.push(
            sender
                .send(batch_at(ONE_INT, &[status], time), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        stand.holding(),
        1,
        "the second encoding body waits for the first"
    );
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_encodings").len(), 2);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insert_bodies_wait_for_room_in_their_byte_bound() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    // Room for one body at a time.
    let consumer = consume_bounded(
        &endpoint,
        source,
        run::Window::default(),
        1,
        std::future::pending(),
    );
    stand.hold("observation_events");
    let mut sent = Vec::new();
    for statuses in [&[300][..], &[301, 302]] {
        sent.push(
            sender
                .send(batch(ONE_INT, statuses), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 1, "a second body waits for the first");
    stand.release();
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    drop(sender);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_while_waiting_for_a_batch_ends_the_consumer() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let (stop, stopped) = oneshot::channel::<()>();
    let consumer = consume(&endpoint, source, async {
        let _ = stopped.await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    stop.send(()).unwrap();
    within(consumer).await.unwrap();
    assert_eq!(
        sender.send(b"x".to_vec(), 0).await.err(),
        Some(SendError::Closed)
    );
    assert!(sender.is_closed());
    assert!(stand.received().is_empty());
}

#[tokio::test]
async fn a_send_after_the_consumer_is_gone_fails() {
    let (sender, source) = channel(1 << 10);
    drop(source);
    assert_eq!(
        sender.send(b"x".to_vec(), 0).await.err(),
        Some(SendError::Closed)
    );
    assert!(sender.is_closed());
}

/// How many rows a combined events insert holds: a Native block's row count.
fn native_rows(request: &Request) -> usize {
    assert!(
        request.target.contains("FORMAT Native&"),
        "{}",
        request.target
    );
    let mut reader = Reader(&request.body);
    reader.varint().unwrap();
    reader.varint().unwrap() as usize
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_resent_while_many_groups_are_combined_and_after_are_each_stored_once() {
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(64 << 20);
    let consumer = consume_combined(
        &endpoint,
        source,
        combining(&endpoint, waiting(Duration::from_millis(5))),
    );
    let batch = |index: u16| {
        let mut seed = [0u8; 16];
        seed[..2].copy_from_slice(&index.to_be_bytes());
        seed[15] = 9;
        let header = BatchHeader { seed, ..header() };
        batch_with(&header, ONE_INT, &[i64::from(index), 1], BASE)
    };
    let warm = sender
        .send(batch(u16::MAX), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(warm).await, Ok(()));
    *stand.positions.lock().unwrap() = vec!["0\n1\n".into()];
    stand.hold("observation_events");
    const BATCHES: u16 = 600;
    let mut written = Vec::new();
    // Every batch, then a copy of each while their groups are formed and held in ClickHouse.
    for round in 0..2 {
        for index in 0..BATCHES {
            written.push(tokio::spawn(
                sender.send(batch(index), 1_800_000_000_000).await.unwrap(),
            ));
            if round == 0 && index % 50 == 49 {
                tokio::time::sleep(Duration::from_millis(7)).await;
            }
        }
        until(|| stand.holding() > 0).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    stand.release();
    // And a copy of each again once they are stored.
    for index in 0..BATCHES {
        written.push(tokio::spawn(
            sender.send(batch(index), 1_800_000_000_000).await.unwrap(),
        ));
    }
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    let inserts = stand.inserts_into("observation_events");
    assert!(inserts.len() > 2, "the batches went in several groups");
    let rows: usize = inserts.iter().map(native_rows).sum();
    assert_eq!(
        rows,
        2 + 2 * usize::from(BATCHES),
        "each batch's two rows once"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// The store suite supplies a fresh loopback ClickHouse with a random password.
fn store_settings(prefix: &str) -> Settings {
    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    Settings {
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("{prefix}_{}", std::process::id()),
        ..settings(&endpoint)
    }
}

#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn combined_writer_round_trips_real_rows_and_reloads_their_positions() {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let settings = store_settings("combined");
    let connect = || {
        ClickHouse::with_inserts(settings.clone(), 8)
            .unwrap()
            .combining(waiting(Duration::from_millis(100)))
    };
    let writer = connect();
    let db = &settings.database;
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = EVENT_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let table = format!("{db}.observation_events");
    writer
        .select(&format!(
            "CREATE TABLE {table} ({columns}, IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             ORDER BY (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
    async fn send(writer: &ClickHouse, seed: u8) -> Written {
        let batch = seeded(seed, &[201, 202]);
        let events = checked_with(&batch, &[ONE_INT]);
        let held = writer.reserve(events.event_insert_bytes(0)).await.unwrap();
        let mut rows = events.event_rows().unwrap();
        assert_eq!(rows.rows.capacity(), events.event_insert_bytes(0));
        rows.held = Some(held);
        let combiner = writer.combiner().unwrap();
        within(combiner.write(&EVENT_COLUMNS, rows)).await
    }
    let (first, second) = tokio::join!(send(&writer, 19), send(&writer, 20));
    assert!(matches!(first, Written::Stored));
    assert!(matches!(second, Written::Stored));
    assert!(matches!(send(&writer, 19).await, Written::Stored));
    drop(writer);

    let writer = connect();
    let Written::Separately(recovery) = send(&writer, 20).await else {
        panic!("a reloaded seed must be checked against stored positions");
    };
    let saved = writer
        .combiner()
        .unwrap()
        .stored_positions(&writer, recovery.seed())
        .await
        .unwrap();
    assert_eq!(saved, [0, 1].into_iter().collect());
    recovery.stored(false);
    assert!(matches!(send(&writer, 20).await, Written::Stored));
    // Check the combined transport by its stored rows, independent of its wire format.
    let rows = writer
        .select(&format!(
            "SELECT hex(BatchSeed), Position, Int1, EncodingId, BindingId \
             FROM {table} ORDER BY BatchSeed, Position FORMAT TSV"
        ))
        .await
        .unwrap();
    let mut expected = Vec::new();
    for seed in [19_u8, 20] {
        let seed = hex::encode_upper([seed; 16]);
        for (position, status) in [(0, 201), (1, 202)] {
            expected.push(format!(
                "{seed}\t{position}\t{status}\t7664887712731057430\t14411456972716535878\n"
            ));
        }
    }
    assert_eq!(rows, expected.concat());
    let actual = writer
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {table} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(actual.trim(), "4\t4");
    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let native = writer
        .select(&format!(
            "SELECT count() FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, '`{db}`.`observation_events`') > 0 \
             AND position(query, 'FORMAT Native') > 0 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(native.trim(), "1", "one combined Native insert");
    writeln!(
        std::io::stdout().lock(),
        "resend/restart count/unique={} Native={}",
        actual.trim(),
        native.trim()
    )
    .unwrap();
    // Rebuild with one cache slot. The other seed can still be in the
    // table's deduplication window. Never mix it with a fresh batch.
    drop(writer);
    let writer = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .combining(Combine {
            retain: Duration::ZERO,
            keep: 1,
            ..waiting(Duration::from_millis(100))
        });
    let (older, fresh) = tokio::join!(send(&writer, 19), send(&writer, 22));
    let Written::Separately(recovered) = older else {
        panic!("expected a stored seed to be checked separately");
    };
    recovered.stored(false);
    assert!(matches!(fresh, Written::Stored));
    let Written::Separately(recovered) = send(&writer, 20).await else {
        panic!("expected an evicted seed to be checked separately");
    };
    recovered.stored(false);
    let actual = writer
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {table} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(actual.trim(), "6\t6");
    let counts = actual.trim();
    writeln!(std::io::stdout().lock(), "eviction={counts}").unwrap();
    // A dense recent interval overflows the bounded startup aggregate. An
    // absent seed must still progress via an indexed position lookup.
    writer
        .select(&format!(
            "INSERT INTO {table} (BatchSeed, Timestamp) \
             SELECT MD5(toString(number)), now64(9) FROM numbers(100001)"
        ))
        .await
        .unwrap();
    drop(writer);
    let writer = connect();
    let Written::Separately(recovery) = send(&writer, 21).await else {
        panic!("overflow must verify an uncached seed before writing it");
    };
    let combiner = writer.combiner().unwrap();
    let saved = within(combiner.stored_positions(&writer, recovery.seed()))
        .await
        .unwrap();
    assert!(saved.is_empty());
    let batch = seeded(21, &[201, 202]);
    let events = checked_with(&batch, &[ONE_INT]);
    let body = events.missing_event_rows(&saved).unwrap();
    within(writer.insert_held("observation_events", &EVENT_COLUMNS, body.into()))
        .await
        .unwrap();
    recovery.stored(true);
    assert!(matches!(send(&writer, 21).await, Written::Stored));
    let saved = combiner.stored_positions(&writer, [21; 16]).await.unwrap();
    assert_eq!(saved, [0, 1].into_iter().collect());
    let actual = writer
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position), \
             arraySort(groupArrayIf(Position, BatchSeed = unhex(repeat('15', 16)))) \
             FROM {table} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(actual.trim(), "100009\t100009\t[0,1]");
    writeln!(
        std::io::stdout().lock(),
        "overflow count/unique/positions={}",
        actual.trim()
    )
    .unwrap();
    writer
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Use ClickHouse's own RowBinary decoder as the reference for every column.
/// Service cardinalities straddle both dictionary index width changes. The
/// default empty entry also takes a slot in the Native dictionary.
fn mixed_events(seed: u8, count: usize, wide: usize) -> struct_observations::combine::Rows {
    use struct_observations::typed::{names_and_types, rowbinary_string, EVENT_COLUMNS};

    let seed = [seed; 16];
    let mut rows = Vec::new();
    let positions: Vec<u16> = (0..count).map(|i| u16::try_from(i).unwrap()).collect();
    for &position in &positions {
        let i = u64::from(position);
        let service = if count == 512 {
            ["", "a", "b", "a"][(i % 4) as usize].to_string()
        } else {
            format!("service-{i}")
        };
        rows.extend(rowbinary_string(&service));
        for value in [i % 7, i + 1, i + 2, BASE + (i * 17 % 61) * 1_000_000_000] {
            rows.extend(value.to_le_bytes());
        }
        rows.extend(u128::from(i + 3).to_le_bytes());
        rows.extend((i + 4).to_le_bytes());
        rows.push(1);
        rows.extend((i + 5).to_le_bytes());
        rows.extend(seed);
        rows.extend(position.to_le_bytes());
        rows.extend(u32::from(position).to_le_bytes());
        for slot in 0..8 {
            rows.extend((slot - i64::from(position)).to_le_bytes());
        }
        for slot in 0..8 {
            rows.extend((f64::from(slot) - f64::from(position) * 0.25).to_le_bytes());
        }
        rows.push(position as u8);
        for slot in 0..8 {
            if slot == 0 && position == 0 && wide > 0 {
                rows.extend(rowbinary_string(&"w".repeat(wide)));
            } else {
                rows.extend(rowbinary_string(&format!("value-{i}-{slot}")));
            }
        }
    }
    struct_observations::combine::Rows {
        seed,
        count,
        positions,
        days: [BASE / 86_400_000_000_000].into_iter().collect(),
        header: names_and_types(&[], &EVENT_COLUMNS),
        rows,
        held: None,
    }
}

#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn native_dictionary_boundaries_match_rowbinary_in_clickhouse() {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let settings = Settings {
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("dictionaries_{}", std::process::id()),
        ..settings(&endpoint)
    };
    let db = &settings.database;
    let writer = ClickHouse::with_bounds(settings.clone(), 8, 512 << 20)
        .unwrap()
        .combining(Combine::OPEN_SOURCE.within(512 << 20));
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = EVENT_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    for table in ["observation_events", "reference_events"] {
        writer
            .select(&format!(
                "CREATE TABLE {db}.{table} ({columns}, IngestedAt DateTime64(9) DEFAULT now64(9), \
                 INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
                 ENGINE = MergeTree ORDER BY (ServiceName, \
                 toStartOfInterval(Timestamp, INTERVAL 10 SECOND), EncodingId, Timestamp) \
                 SETTINGS non_replicated_deduplication_window = 10000"
            ))
            .await
            .unwrap();
    }
    // Capture the incoming keys before MergeTree sorts them. Read the Memory
    // blocks on one thread so parallel reads cannot permute them.
    writer
        .select(&format!(
            "CREATE MATERIALIZED VIEW {db}.incoming ENGINE = Memory AS SELECT BatchSeed, \
             tuple(toString(ServiceName), toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) AS sort_key FROM {db}.observation_events"
        ))
        .await
        .unwrap();
    let counts = [255, 256, 65_535, 65_536, 512];
    for (index, count) in counts.into_iter().enumerate() {
        let mut input = mixed_events(index as u8 + 1, count, 0);
        let reference = [input.header.as_slice(), &input.rows].concat();
        writer
            .insert_direct("reference_events", &EVENT_COLUMNS, false, reference.into())
            .await
            .unwrap();
        let bytes = input.rows.capacity() + input.header.capacity();
        input.held = Some(writer.reserve(bytes).await.unwrap());
        let started = Instant::now();
        let write = writer.combiner().unwrap().write(&EVENT_COLUMNS, input);
        assert!(matches!(within(write).await, Written::Stored));
        if index == 0 {
            assert!(started.elapsed() >= Duration::from_millis(950));
        }
    }
    let ordered = writer
        .select(&format!(
            "SELECT count(), sum(length(keys)), countIf(keys != arraySort(keys)) FROM \
             (SELECT groupArray(sort_key) AS keys FROM {db}.incoming GROUP BY BatchSeed) \
             SETTINGS max_threads = 1 FORMAT TSV"
        ))
        .await
        .unwrap();
    let actual = format!("{db}.observation_events");
    let expected = format!("{db}.reference_events");
    let total: usize = counts.iter().sum();
    let count = writer
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {actual} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(count.trim(), format!("{total}\t{total}"));
    let difference = writer
        .select(&format!(
            "SELECT count() FROM (SELECT * EXCEPT IngestedAt FROM {expected} \
             EXCEPT ALL SELECT * EXCEPT IngestedAt FROM {actual}) FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(difference.trim(), "0");
    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = writer
        .select(&format!(
            "SELECT count() FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, '`{db}`.`observation_events`') > 0 \
             AND position(query, 'FORMAT Native') > 0 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(inserts.trim(), "5");
    assert_eq!(ordered.trim(), format!("5\t{total}\t0"));
    writeln!(
        std::io::stdout().lock(),
        "services={counts:?} (last mixed) columns={} count/unique={} \
         EXCEPT ALL={} Native={} incoming groups/rows/unsorted={}",
        EVENT_COLUMNS.len(),
        count.trim(),
        difference.trim(),
        inserts.trim(),
        ordered.trim()
    )
    .unwrap();

    // A 16 MiB writer admits 4 MiB groups. A larger batch must go
    // through as one direct RowBinary insert without waiting for workspace.
    let limited = ClickHouse::with_bounds(settings.clone(), 2, 16 << 20)
        .unwrap()
        .combining(Combine::OPEN_SOURCE.within(16 << 20));
    let mut wide = mixed_events(10, 2, 4 << 20);
    assert!(wide.rows.len() > 4 << 20);
    let bytes = wide.rows.capacity() + wide.header.capacity();
    wide.held = Some(limited.reserve(bytes).await.unwrap());
    let combiner = limited.combiner().unwrap();
    let result = within(combiner.write(&EVENT_COLUMNS, wide)).await;
    assert!(matches!(result, Written::Stored));
    drop(within(limited.reserve(16 << 20)).await.unwrap());
    let saved = combiner.stored_positions(&limited, [10; 16]).await.unwrap();
    assert_eq!(saved, [0, 1].into_iter().collect());
    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let direct = writer
        .select(&format!(
            "SELECT count() FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, '`{db}`.`observation_events`') > 0 \
             AND position(query, 'FORMAT RowBinaryWithNamesAndTypes') > 0 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(direct.trim(), "1");
    writer
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_partial_commit_repairs_only_the_gap_and_returns_the_budget() {
    let (stand, endpoint) = stand().await;
    *stand.refusal.lock().unwrap() = "gateway timeout".into();
    *stand.positions.lock().unwrap() = vec!["0\n2\n".into()];
    stand.fail_next("observation_events", 1);
    let (sender, source) = channel(1 << 20);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 2, 16 << 20)
            .unwrap()
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_combined(&endpoint, source, typed.clone());
    stand.hold("repair");
    let batch = seeded(31, &[231, 232, 233]);
    let written = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    until(|| stand.holding() == 1).await;
    let pending = free_kib(&typed.clickhouse, 16 << 10);
    let capacity = stand.refused.lock().unwrap()[0].body.len();
    stand.release();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.counts.load(Ordering::SeqCst), 1);
    assert_eq!(stand.queries(b"SELECT DISTINCT Position").len(), 2);
    assert_eq!(native_rows(&stand.refused.lock().unwrap()[0]), 3);
    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1);
    assert!(inserts[0]
        .target
        .contains("FORMAT RowBinaryWithNamesAndTypes"));
    let events = checked_with(&batch, &[ONE_INT]);
    let input = events.event_insert_bytes(0);
    let retained = input.max(capacity).div_ceil(1024);
    assert_eq!(pending + retained, 16 << 10);
    let saved = [0, 2].into_iter().collect();
    let expected = events.missing_event_rows(&saved).unwrap();
    assert_eq!(inserts[0].body, expected);
    drop(within(typed.clickhouse.reserve(16 << 20)).await.unwrap());
    let free = free_kib(&typed.clickhouse, 16 << 10);
    writeln!(
        std::io::stdout().lock(),
        "repair position=1 input={input} Native={capacity} retained_KiB={retained} \
         pending_free_KiB={pending} recovered_KiB={free}"
    )
    .unwrap();
    drop(sender);
    within(consumer).await.unwrap();
}

// Probe the real semaphore without adding a production metrics API. The caller
// holds the converter or HTTP response still while taking a snapshot.
fn free_kib(writer: &ClickHouse, total: usize) -> usize {
    let mut low = 0;
    let mut high = total + 1;
    while high - low > 1 {
        let mid = (low + high) / 2;
        if writer.try_reserve(mid * 1024).is_some() {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

#[test]
fn native_holds_bytes_past_cancellation_and_releases_them_after_retry() {
    // Occupy the only blocking thread until the converter owns both reservations.
    // A fast machine cannot finish conversion before we cancel the producer.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        for wide in [0, 128 << 10, 0, 512 << 10] {
            within(cancel_during_native_build(wide, false)).await;
        }
        within(cancel_during_native_build(0, true)).await;
    });
}

async fn cancel_during_native_build(wide: usize, saturate: bool) {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    const BUDGET: usize = 16 << 20;
    const KIB: usize = BUDGET / 1024;
    let options = Combine::OPEN_SOURCE.within(BUDGET);
    assert_eq!(options.max_bytes, 4 << 20);
    assert_eq!(Combine::OPEN_SOURCE.within(1 << 30).max_bytes, 64 << 20);
    let (stand, endpoint) = stand().await;
    let writer = ClickHouse::with_bounds(settings(&endpoint), 5, BUDGET)
        .unwrap()
        .combining(options);
    let (release, blocked) = oneshot::channel::<()>();
    let blocker = tokio::task::spawn_blocking(move || blocked.blocking_recv());
    // Alternate holding the first attempt and the position check before replay.
    stand.hold(if wide == 0 {
        "observation_events"
    } else {
        "positions"
    });
    if !saturate {
        stand.fail_next("observation_events", 1);
    }
    // Distinct names need two-byte indexes. Match event_rows' allocation
    // so excess Vec capacity cannot hide a larger output charge.
    let rows = if wide == 0 { 4096 } else { 512 };
    let mut input = mixed_events(61, rows, wide);
    input.rows.shrink_to_fit();
    input.rows.reserve_exact(input.header.len());
    let bytes = input.rows.capacity();
    input.held = Some(writer.reserve(bytes).await.unwrap());
    let input_kib = bytes.div_ceil(1024);
    let worker = writer.clone();
    let producer = tokio::spawn(async move {
        worker
            .combiner()
            .unwrap()
            .write(&EVENT_COLUMNS, input)
            .await
    });
    until(|| writer.try_reserve(BUDGET - input_kib * 1024).is_none()).await;
    let building = free_kib(&writer, KIB);
    assert!(building + input_kib < KIB);
    let mut queued = Vec::new();
    let combiner = writer.combiner().unwrap();
    if saturate {
        // Four wide batches occupy every remaining permit. Each exceeds
        // the workspace returned when the first Native build finishes.
        // Measure with a four-byte length prefix, as in each queued string.
        let sample = mixed_events(62, 512, 3 << 20);
        let overhead = sample.rows.len() + sample.header.len() - (3 << 20);
        drop(sample);
        let mut remaining = building;
        for seed in 62u8..66 {
            let kib = remaining / usize::from(66 - seed);
            let mut batch = mixed_events(seed, 512, kib * 1024 - overhead);
            batch.rows.shrink_to_fit();
            batch.rows.reserve_exact(batch.header.len());
            assert_eq!(batch.rows.capacity(), kib * 1024);
            batch.held = Some(writer.reserve(kib * 1024).await.unwrap());
            let mut write = Box::pin(combiner.write(&EVENT_COLUMNS, batch));
            assert!(futures::poll!(&mut write).is_pending());
            queued.push(write);
            remaining -= kib;
        }
    }
    let queued_kib = if saturate { building } else { 0 };
    producer.abort();
    assert!(matches!(producer.await, Err(error) if error.is_cancelled()));
    assert_eq!(free_kib(&writer, KIB), building - queued_kib);
    release.send(()).unwrap();
    blocker.await.unwrap().unwrap();

    until(|| stand.holding() == 1 + queued.len()).await;
    let pending = free_kib(&writer, KIB);
    stand.release();
    for write in queued {
        assert!(matches!(write.await, Written::Stored));
    }
    drop(within(writer.reserve(BUDGET)).await.unwrap());
    let attempts = stand.inserts_into("observation_events");
    assert_eq!(stand.failures_left("observation_events"), 0);
    let native = attempts
        .iter()
        .find(|r| r.target.contains("FORMAT Native"))
        .unwrap();
    assert_eq!(native_rows(native), rows);
    if saturate {
        let fallback = attempts
            .iter()
            .filter(|r| r.target.contains("FORMAT RowBinaryWithNamesAndTypes"))
            .count();
        assert_eq!((attempts.len(), fallback), (5, 4));
    } else {
        assert_eq!(attempts.len(), 1);
        let refused = stand.refused.lock().unwrap();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].body, native.body);
    }
    let body = native.body.len();
    if wide == 0 {
        assert!(body.div_ceil(1024) > input_kib);
    }
    let retained = input_kib.max(body.div_ceil(1024));
    assert_eq!(pending + retained + queued_kib, KIB);
    let free = free_kib(&writer, KIB);
    assert_eq!(free, KIB);
    writeln!(
        std::io::stdout().lock(),
        "Native wide={wide} input_KiB={input_kib} build_free_KiB={building} \
         queued_KiB={queued_kib} pending_free_KiB={pending} retained_KiB={retained} \
         body_capacity={body} recovered_KiB={free}"
    )
    .unwrap();
}

/// An event definition of `width` fields `f1`, `f2`, ..., their types repeating int, float, bool,
/// string.
fn wide_definition(width: usize) -> String {
    let fields: Vec<String> = (0..width)
        .map(|i| {
            let kind = ["int", "float", "bool", "string"][i % 4];
            format!(r#"{{"name":"f{}","type":"{kind}"}}"#, i + 1)
        })
        .collect();
    format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_w{width}","output_id":"out_w{width}","event_name":"wide{width}","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    )
}

/// Field `i`'s value in [`wide_events`]: none for the 30th field, which is `null`.
fn wide_value(i: usize, text: &str) -> FieldValue<'_> {
    match i % 4 {
        _ if i == 29 => FieldValue::Unusable(struct_observation_codec::FieldState::Null),
        0 => FieldValue::Value(Value::Int(7 * i as i64 - 3)),
        1 => FieldValue::Value(Value::Float(i as f64 + 0.25)),
        2 => FieldValue::Value(Value::Bool(i % 8 == 2)),
        _ => FieldValue::Value(Value::Str(text)),
    }
}

/// A batch of one event under each of `widths`' [`wide_definition`]s, at positions 0, 1, ...
fn wide_events(seed: u8, widths: &[usize]) -> (Vec<u8>, Vec<String>) {
    let header = BatchHeader {
        seed: [seed; 16],
        ..header()
    };
    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let definitions: Vec<String> = widths.iter().map(|width| wide_definition(*width)).collect();
    let mut encoder = BatchEncoder::new(&header).unwrap();
    for (text, width) in definitions.iter().zip(widths) {
        let definition = EncodingDefinition::from_json(text.as_bytes()).unwrap();
        let slot = encoder
            .add_event_definition(&definition, &binding("obs_wide"))
            .unwrap();
        let fields: Vec<FieldValue<'_>> = (0..*width).map(|i| wide_value(i, &texts[i])).collect();
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .unwrap();
    }
    (encoder.finish(&Trailer::default()).unwrap(), definitions)
}

/// What ClickHouse returns for an event of `width` [`wide_value`]s: its `StatePack`, first
/// slots and tail columns, as TSV. The `null` field keeps its element, as its type's zero value.
fn wide_row(width: usize) -> String {
    let null = |i: usize| i == 29;
    let pack: u32 = (0..width.min(8))
        .map(|i| (u32::from(null(i)) * 2) << (4 * i))
        .sum();
    let tail = 8..width.max(8);
    let list = |kind: usize, value: &dyn Fn(usize) -> String| {
        let items: Vec<String> = tail.clone().filter(|i| i % 4 == kind).map(value).collect();
        format!("[{}]", items.join(","))
    };
    let states: Vec<String> = tail
        .clone()
        .map(|i| (u8::from(null(i)) * 2).to_string())
        .collect();
    let ints = list(0, &|i| (7 * i as i64 - 3).to_string());
    let floats = list(1, &|i| {
        if null(i) { 0.0 } else { i as f64 + 0.25 }.to_string()
    });
    let bools = list(2, &|i| (i % 8 == 2).to_string());
    let strs = list(3, &|i| format!("'v{i}'"));
    let states = format!("[{}]", states.join(","));
    format!("{pack}\t-3\t1.25\t1\tv3\t{states}\t{ints}\t{floats}\t{bools}\t{strs}")
}

/// Events of up to 121 fields are stored, their first eight fields in the head columns and the
/// rest in the tail columns, in the same insert and at the same positions as other events. A
/// definition of 122 is refused. A batch of only narrow events keeps the `Native` insert and the
/// head columns alone.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn events_of_up_to_121_fields_are_stored_with_a_tail_and_122_are_refused() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let settings = Settings {
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("wide_{}", std::process::id()),
        ..settings(&endpoint)
    };
    let writer = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .combining(waiting(Duration::from_millis(100)));
    let db = &settings.database;
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = EVENT_TAIL_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let table = format!("{db}.observation_events");
    writer
        .select(&format!(
            "CREATE TABLE {table} ({columns}, IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             ORDER BY (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp)"
        ))
        .await
        .unwrap();

    let widths = [8, 9, 25, 64, 121, 122];
    let (wide, definitions) = wide_events(31, &widths);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let processed = checked_with(&wide, &known);
    let refused: Vec<_> = processed.refused.iter().map(|r| r.reason).collect();
    assert_eq!(refused, ["signature_mismatch"], "only the 122-field event");
    assert_eq!(processed.event_columns(), EVENT_TAIL_COLUMNS);
    let (narrow, definitions) = wide_events(32, &[1, 8]);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let narrow = checked_with(&narrow, &known);
    assert!(narrow.refused.is_empty());
    assert_eq!(narrow.event_columns(), EVENT_COLUMNS);

    let combiner = writer.combiner().unwrap();
    for processed in [&processed, &narrow] {
        let held = writer
            .reserve(processed.event_insert_bytes(0))
            .await
            .unwrap();
        let mut rows = processed.event_rows().unwrap();
        rows.held = Some(held);
        let written = within(combiner.write(processed.event_columns(), rows)).await;
        assert!(matches!(written, Written::Stored));
    }

    let actual = writer
        .select(&format!(
            "SELECT StatePack, Int1, Float1, Bools, Str1, TailStates, TailInts, TailFloats, TailBools, \
             TailStrs FROM {table} WHERE BatchSeed = unhex(repeat('1F', 16)) \
             ORDER BY Position FORMAT TSV"
        ))
        .await
        .unwrap();
    let expected: Vec<String> = widths[..5].iter().map(|width| wide_row(*width)).collect();
    assert_eq!(actual.lines().collect::<Vec<_>>(), expected);
    let narrow = writer
        .select(&format!(
            "SELECT count(), sum(length(TailStates)) FROM {table} \
             WHERE BatchSeed = unhex(repeat('20', 16)) FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(narrow.trim(), "2\t0");

    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let formats = writer
        .select(&format!(
            "SELECT position(query, 'FORMAT Native') > 0, written_rows \
             FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
             AND position(query, '`{db}`.`observation_events`') > 0 \
             ORDER BY event_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        formats.trim(),
        "0\t5\n1\t2",
        "RowBinary with the tail, then Native without"
    );
    writer.select(&format!("DROP DATABASE {db}")).await.unwrap();
}

/// A span definition of `fields` (name, type), a creator with a literal name or, when `update`, an
/// update whose name comes from its `struct.span.name` field.
fn wide_span_definition(id: &str, fields: &[(String, &str)], update: bool) -> String {
    let fields: Vec<String> = fields
        .iter()
        .map(|(name, kind)| format!(r#"{{"name":"{name}","type":"{kind}"}}"#))
        .collect();
    let (kind, name) = if update {
        ("null", r#"{"field":"struct.span.name"}"#)
    } else {
        (r#""internal""#, r#"{"literal":"wide.op"}"#)
    };
    format!(
        r#"{{"version":1,"kind":"span","definition_id":"def_{id}","output_id":"out_{id}","span_kind":{kind},"span_name":{name},"fields":[{}],"static":[]}}"#,
        fields.join(",")
    )
}

/// `width` fields `<prefix>i`, their types repeating int, float, bool, string; an update carries its
/// name in a string at position 10, in the tail.
fn wide_span_fields(prefix: &str, width: usize, update: bool) -> Vec<(String, &'static str)> {
    (0..width)
        .map(|i| {
            if update && i == 10 {
                return ("struct.span.name".to_string(), "string");
            }
            let kind = ["int", "float", "bool", "string"][i % 4];
            (format!("{prefix}{i}"), kind)
        })
        .collect()
}

/// Field `i`'s value in a wide span: `null` at 29 (a float), cut at 31 (a string) and `missing` at
/// 40 (an int), each followed by captured fields of its type.
fn wide_span_value<'a>(i: usize, kind: &str, text: &'a str) -> FieldValue<'a> {
    match (i, kind) {
        (29, _) => FieldValue::Unusable(struct_observation_codec::FieldState::Null),
        (31, _) => FieldValue::Truncated(&text[..2]),
        (40, _) => FieldValue::Unusable(struct_observation_codec::FieldState::Missing),
        (_, "int") => FieldValue::Value(Value::Int(7 * i as i64 - 3)),
        (_, "float") => FieldValue::Value(Value::Float(i as f64 + 0.25)),
        (_, "bool") => FieldValue::Value(Value::Bool(i % 8 == 2)),
        _ => FieldValue::Value(Value::Str(text)),
    }
}

/// What ClickHouse returns for a wide span row of `fields`: `StatePack` and the tail columns, as
/// TSV. An unusable field keeps its element as its type's zero value.
fn wide_span_row(fields: &[(String, &str)], texts: &[String]) -> String {
    let state = |i: usize| match i {
        29 => 2u32,
        31 => 8,
        40 => 1,
        _ => 0,
    };
    let pack: u32 = (0..fields.len().min(8)).map(|i| state(i) << (4 * i)).sum();
    let tail = 8..fields.len().max(8);
    let list = |kind: &str, value: &dyn Fn(usize) -> String| {
        let items: Vec<String> = tail
            .clone()
            .filter(|i| fields[*i].1 == kind)
            .map(value)
            .collect();
        format!("[{}]", items.join(","))
    };
    let states: Vec<String> = tail.clone().map(|i| state(i).to_string()).collect();
    let ints = list("int", &|i| {
        if i == 40 { 0 } else { 7 * i as i64 - 3 }.to_string()
    });
    let floats = list("float", &|i| {
        if i == 29 { 0.0 } else { i as f64 + 0.25 }.to_string()
    });
    let bools = list("bool", &|i| (i % 8 == 2).to_string());
    let strs = list("string", &|i| {
        let text = match (i, fields[i].0.as_str()) {
            (_, "struct.span.name") => "wide.renamed",
            (31, _) => &texts[i][..2],
            _ => &texts[i],
        };
        format!("'{text}'")
    });
    format!(
        "{pack}\t[{}]\t{ints}\t{floats}\t{bools}\t{strs}",
        states.join(",")
    )
}

/// Field shapes of [`wide_spans`]' contributions: id, fields, and whether it is an update.
type SpanShape = (&'static str, Vec<(String, &'static str)>, bool);

/// One batch of four spans: span 1 has a 9-field creator, a 121-field update renaming it and a
/// link; span 2 a 2-field creator; span 3 a 121-field creator; span 4 a 122-field creator. Also
/// the contributions' shapes and definitions.
fn wide_spans() -> (Vec<u8>, Vec<SpanShape>, Vec<String>) {
    use struct_observation_codec::format2::{Completion, Contribution, Link, Span, StatusCode};

    // (id, fields, update): a 9-field creator, a 121-field update, a narrow creator, a 121-field
    // creator and a 122-field creator.
    let shapes = vec![
        ("c9", wide_span_fields("a", 9, false), false),
        ("u121", wide_span_fields("b", 121, true), true),
        ("n2", wide_span_fields("c", 2, false), false),
        ("c121", wide_span_fields("d", 121, false), false),
        ("c122", wide_span_fields("e", 122, false), false),
    ];
    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let definitions: Vec<String> = shapes
        .iter()
        .map(|(id, fields, update)| wide_span_definition(id, fields, *update))
        .collect();
    let values: Vec<Vec<FieldValue<'_>>> = shapes
        .iter()
        .map(|(_, fields, _)| {
            fields
                .iter()
                .enumerate()
                .map(|(i, (name, kind))| {
                    if name == "struct.span.name" {
                        FieldValue::Value(Value::Str("wide.renamed"))
                    } else {
                        wide_span_value(i, kind, &texts[i])
                    }
                })
                .collect()
        })
        .collect();
    let mut encoder = BatchEncoder::new(&BatchHeader {
        seed: [41; 16],
        ..header()
    })
    .unwrap();
    let slots: Vec<u64> = definitions
        .iter()
        .map(|text| {
            let definition =
                struct_observation_codec::SpanDefinition::from_json(text.as_bytes()).unwrap();
            encoder
                .add_span_definition(&definition, &binding("obs_wide"))
                .unwrap()
        })
        .collect();
    let contribution = |index: usize| Contribution {
        slot: slots[index],
        completion: Completion::Ended,
        fields: &values[index],
    };
    let link = [Link {
        trace_id: [9; 16],
        span_id: [8; 8],
        trace_state: "",
        flags: 0,
        attributes: &[],
    }];
    // (span ID, contributions, links)
    let spans: [(u8, Vec<usize>, &[Link<'_>]); 4] = [
        (1, vec![0, 1], &link),
        (2, vec![2], &[]),
        (3, vec![3], &[]),
        (4, vec![4], &[]),
    ];
    for (id, contributions, links) in &spans {
        let contributions: Vec<Contribution<'_>> =
            contributions.iter().map(|i| contribution(*i)).collect();
        encoder
            .add_span(&Span {
                trace_id: [7; 16],
                span_id: [*id; 8],
                parent_span_id: None,
                flags: 1,
                trace_state: "",
                start_unix_nano: BASE,
                duration_ns: 1_000,
                status_code: StatusCode::Unset,
                status_message: "",
                completion: Completion::Ended,
                links,
                contributions: &contributions,
            })
            .unwrap();
    }
    (
        encoder.finish(&Trailer::default()).unwrap(),
        shapes,
        definitions,
    )
}

/// Spans whose creators and updates have up to 121 fields go through the writer with their fields
/// after the eighth in the tail columns, beside narrow contributions in the same insert; links stay
/// on contribution 0, and a 122-field contribution is refused alone. The planned insert length is
/// the length sent, and the encoding catalog names the tail slots.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn spans_of_up_to_121_fields_are_stored_with_a_tail_and_122_are_refused() {
    use struct_observations::typed::SPAN_TAIL_COLUMNS;

    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let settings = Settings {
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("wide_spans_{}", std::process::id()),
        ..settings(&endpoint)
    };
    let writer = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = &settings.database;
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = SPAN_TAIL_COLUMNS
        .iter()
        .map(|(name, ty)| format!("`{name}` {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let table = format!("{db}.observation_spans");
    writer
        .select(&format!(
            "CREATE TABLE {table} ({columns}) ENGINE = MergeTree ORDER BY (SpanId, Contribution)"
        ))
        .await
        .unwrap();

    let (batch, shapes, definitions) = wide_spans();
    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let processed = checked_with(&batch, &known);
    let refused: Vec<_> = processed.refused.iter().map(|r| r.reason).collect();
    assert_eq!(refused, ["signature_mismatch"], "only the 122-field span");
    assert_eq!(processed.span_columns(), SPAN_TAIL_COLUMNS);
    assert_eq!(processed.span_insert_count(), 1);
    let body = processed.span_insert(0);
    assert_eq!(
        body.len(),
        processed.span_insert_bytes(0),
        "planned is sent"
    );
    assert!(processed
        .catalog_rows()
        .iter()
        .any(|row| row.table == "observation_encodings"
            && row.row.windows(11).any(|w| w == b"TailStrs.28")));
    writer
        .insert_held("observation_spans", processed.span_columns(), body.into())
        .await
        .unwrap();

    let actual = writer
        .select(&format!(
            "SELECT hex(SpanId), Contribution, length(`Links.TraceId`), StatePack, TailStates, \
             TailInts, TailFloats, TailBools, TailStrs FROM {table} \
             ORDER BY SpanId, Contribution FORMAT TSV"
        ))
        .await
        .unwrap();
    let expected: Vec<String> = [(1, 0, 1, 0), (1, 1, 0, 1), (2, 0, 0, 2), (3, 0, 0, 3)]
        .iter()
        .map(|(id, contribution, links, shape)| {
            format!(
                "{}\t{contribution}\t{links}\t{}",
                format!("{id:02X}").repeat(8),
                wide_span_row(&shapes[*shape].1, &texts)
            )
        })
        .collect();
    assert_eq!(actual.lines().collect::<Vec<_>>(), expected);
    writer.select(&format!("DROP DATABASE {db}")).await.unwrap();
}

/// A wide batch that ClickHouse stored only in part is repaired with its own header: the rows still
/// missing are written with all five tail columns even when they are narrow, at their original
/// positions, and the table ends with each position once and every value and state exact.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_wide_batch_stored_in_part_is_repaired_with_its_tail_columns() {
    use struct_observations::typed::EVENT_TAIL_COLUMNS;

    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let settings = Settings {
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("wide_repair_{}", std::process::id()),
        ..settings(&endpoint)
    };
    let writer = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = &settings.database;
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = EVENT_TAIL_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let table = format!("{db}.observation_events");
    writer
        .select(&format!(
            "CREATE TABLE {table} ({columns}) ENGINE = MergeTree ORDER BY (BatchSeed, Position)"
        ))
        .await
        .unwrap();

    // Positions 0 and 3 are narrow, 1 and 2 wide.
    let widths = [8, 25, 121, 1];
    let (batch, definitions) = wide_events(51, &widths);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let processed = checked_with(&batch, &known);
    assert!(processed.refused.is_empty());
    let columns = processed.event_columns();
    // The first attempt stored the wide rows only.
    let wide = processed
        .missing_event_rows(&[0, 3].into_iter().collect())
        .unwrap();
    writer
        .insert_held("observation_events", columns, wide.into())
        .await
        .unwrap();
    // The repair writes the narrow rows still missing, under the batch's tail header.
    let repair = processed
        .missing_event_rows(&[1, 2].into_iter().collect())
        .unwrap();
    let named = column_names(&repair);
    assert_eq!(named.len(), EVENT_TAIL_COLUMNS.len());
    assert!(named.iter().any(|name| name == "TailStates"), "{named:?}");
    writer
        .insert_held("observation_events", columns, repair.into())
        .await
        .unwrap();
    assert!(processed
        .missing_event_rows(&[0, 1, 2, 3].into_iter().collect())
        .is_none());

    let counts = writer
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {table} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(counts.trim(), "4\t4");
    let actual = writer
        .select(&format!(
            "SELECT Position, StatePack, Int1, Float1, Bools, Str1, TailStates, TailInts, \
             TailFloats, TailBools, TailStrs FROM {table} WHERE Position != 3 \
             ORDER BY Position FORMAT TSV"
        ))
        .await
        .unwrap();
    let expected: Vec<String> = widths[..3]
        .iter()
        .enumerate()
        .map(|(position, width)| format!("{position}\t{}", wide_row(*width)))
        .collect();
    assert_eq!(actual.lines().collect::<Vec<_>>(), expected);
    let narrow = writer
        .select(&format!(
            "SELECT Int1, length(TailStates), length(TailStrs) FROM {table} WHERE Position = 3 \
             FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(narrow.trim(), "-3\t0\t0");
    writer.select(&format!("DROP DATABASE {db}")).await.unwrap();
}

/// The real consumer writes a wide batch whose insert failed after ClickHouse stored part of it:
/// the repair sends exactly the rows still missing, narrow ones included, under the batch's tail
/// header; when every position turns out stored, nothing is sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_wide_insert_is_repaired_with_its_tail_header_or_not_resent() {
    use struct_observations::typed::EVENT_TAIL_COLUMNS;

    for (stored, repaired) in [("0\n", true), ("0\n1\n", false)] {
        let (stand, endpoint) = stand().await;
        *stand.refusal.lock().unwrap() = "gateway timeout".into();
        *stand.positions.lock().unwrap() = vec![stored.into()];
        stand.fail_next("observation_events", 1);
        // Position 0 is wide, 1 narrow.
        let (batch, definitions) = wide_events(61, &[121, 1]);
        let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
        let (sender, source) = channel(1 << 20);
        let consumer = consume_knowing(
            &endpoint,
            source,
            run::Window::UNBOUNDED,
            combining(&endpoint, waiting(Duration::from_millis(20))),
            std::future::pending(),
            &known,
        );
        let written = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
        assert_eq!(within(written).await, Ok(()));
        let inserts = stand.inserts_into("observation_events");
        if repaired {
            assert_eq!(inserts.len(), 1, "one repair");
            let processed = checked_with(&batch, &known);
            let expected = processed
                .missing_event_rows(&[0].into_iter().collect())
                .unwrap();
            assert_eq!(inserts[0].body, expected, "position 1 alone, exactly");
            let named = column_names(&inserts[0].body);
            assert_eq!(named.len(), EVENT_TAIL_COLUMNS.len());
            assert!(named.iter().any(|name| name == "TailStates"), "{named:?}");
            assert!(
                inserts[0].target.contains("RowBinaryWithNamesAndTypes"),
                "{}",
                inserts[0].target
            );
        } else {
            assert!(inserts.is_empty(), "every position was stored");
        }
        drop(sender);
        within(consumer).await.unwrap();
    }
}

/// The real consumer writes a batch of wide spans whose span insert is refused: it sends the same
/// bytes again, which deduplicated inserts store once, and acknowledges the batch only after that
/// insert succeeds. The body names the tail columns and holds the three storable spans' rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_wide_span_insert_is_sent_again_unchanged_before_the_batch_is_acknowledged() {
    use struct_observations::typed::SPAN_TAIL_COLUMNS;

    let (stand, endpoint) = stand().await;
    stand.fail_next("observation_spans", 1);
    let (batch, _, definitions) = wide_spans();
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let (sender, source) = channel(1 << 20);
    let consumer = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        combining(&endpoint, waiting(Duration::from_millis(20))),
        std::future::pending(),
        &known,
    );
    let written = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(written).await, Ok(()));
    assert_eq!(stand.failures_left("observation_spans"), 0, "refused once");
    let processed = checked_with(&batch, &known);
    let expected = processed.span_insert(0);
    let refused: Vec<Request> = stand
        .refused
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.table() == Some("observation_spans"))
        .cloned()
        .collect();
    let stored = stand.inserts_into("observation_spans");
    assert_eq!((refused.len(), stored.len()), (1, 1));
    assert_eq!(refused[0].body, expected);
    assert_eq!(stored[0].body, expected, "the same bytes again");
    assert_eq!(column_names(&stored[0].body).len(), SPAN_TAIL_COLUMNS.len());
    assert!(
        stored[0].target.contains("insert_deduplicate=1"),
        "{}",
        stored[0].target
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// A span refused whole, here for its 122-field update beside a 9-field creator, writes no row and
/// leaves its batch's layout alone: a narrow span beside it is written in exactly the bytes it has
/// in a batch of its own, under the head columns.
#[test]
fn a_refused_wide_span_leaves_a_narrow_spans_bytes_alone() {
    use struct_observation_codec::format2::{Completion, Contribution, Span, StatusCode};
    use struct_observations::typed::SPAN_COLUMNS;

    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let shapes = [
        ("r9", wide_span_fields("a", 9, false), false),
        ("r122", wide_span_fields("b", 122, true), true),
        ("n2", wide_span_fields("c", 2, false), false),
    ];
    let definitions: Vec<String> = shapes
        .iter()
        .map(|(id, fields, update)| wide_span_definition(id, fields, *update))
        .collect();
    let values: Vec<Vec<FieldValue<'_>>> = shapes
        .iter()
        .map(|(_, fields, _)| {
            fields
                .iter()
                .enumerate()
                .map(|(i, (name, kind))| {
                    if name == "struct.span.name" {
                        FieldValue::Value(Value::Str("wide.renamed"))
                    } else {
                        wide_span_value(i, kind, &texts[i])
                    }
                })
                .collect()
        })
        .collect();
    let encode = |with_refused: bool| {
        let mut encoder = BatchEncoder::new(&BatchHeader {
            seed: [43; 16],
            ..header()
        })
        .unwrap();
        let slots: Vec<u64> = definitions
            .iter()
            .map(|text| {
                let definition =
                    struct_observation_codec::SpanDefinition::from_json(text.as_bytes()).unwrap();
                encoder
                    .add_span_definition(&definition, &binding("obs_wide"))
                    .unwrap()
            })
            .collect();
        let contribution = |index: usize| Contribution {
            slot: slots[index],
            completion: Completion::Ended,
            fields: &values[index],
        };
        let spans: Vec<(u8, Vec<usize>)> = if with_refused {
            vec![(1, vec![0, 1]), (2, vec![2])]
        } else {
            vec![(2, vec![2])]
        };
        for (id, contributions) in &spans {
            let contributions: Vec<Contribution<'_>> =
                contributions.iter().map(|i| contribution(*i)).collect();
            encoder
                .add_span(&Span {
                    trace_id: [7; 16],
                    span_id: [*id; 8],
                    parent_span_id: None,
                    flags: 1,
                    trace_state: "",
                    start_unix_nano: BASE,
                    duration_ns: 1_000,
                    status_code: StatusCode::Unset,
                    status_message: "",
                    completion: Completion::Ended,
                    links: &[],
                    contributions: &contributions,
                })
                .unwrap();
        }
        encoder.finish(&Trailer::default()).unwrap()
    };
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let mixed = encode(true);
    let alone = encode(false);
    let mixed = checked_with(&mixed, &known);
    let alone = checked_with(&alone, &known);
    let refused: Vec<_> = mixed.refused.iter().map(|r| r.reason).collect();
    assert_eq!(refused, ["signature_mismatch"]);
    assert_eq!(mixed.span_columns(), SPAN_COLUMNS);
    assert_eq!(mixed.span_insert_count(), 1);
    assert_eq!(mixed.span_insert(0), alone.span_insert(0));
}

/// A wide batch stored in part is repaired under a saturated 16 MiB writer budget: the repair
/// keeps its bytes while it reads the stored positions, a copy of the batch arriving meanwhile
/// writes nothing of its own, the one repair insert is exactly the missing narrow rows under the
/// tail header, and the whole budget is free again after each is acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wide_repair_keeps_its_bytes_under_a_saturated_budget_and_returns_them_all() {
    const BUDGET: usize = 16 << 20;
    let (stand, endpoint) = stand().await;
    // 30 events of 121 fields, then 30 of one field; the wide ones are stored.
    let widths: Vec<usize> = (0..60).map(|i| if i < 30 { 121 } else { 1 }).collect();
    let (batch, definitions) = wide_events(73, &widths);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let stored: String = (0..30).map(|p| format!("{p}\n")).collect();
    let all: String = (0..60).map(|p| format!("{p}\n")).collect();
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([73u8; 16])));
    *stand.positions.lock().unwrap() = vec![stored, all];
    stand.hold("positions");
    let (sender, source) = channel(1 << 22);
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 5, BUDGET)
            .unwrap()
            .combining(Combine::OPEN_SOURCE.within(BUDGET)),
        catalogs: CatalogCache::default(),
    });
    let consumer = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        std::future::pending(),
        &known,
    );
    let first = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    until(|| stand.holding() == 1).await;
    assert!(free_kib(&typed.clickhouse, BUDGET / 1024) < BUDGET / 1024);

    // A contender for the whole budget waits: the repair holds its bytes while it reads.
    let mut contender = std::pin::pin!(typed.clickhouse.reserve(BUDGET));
    assert!(futures::poll!(&mut contender).is_pending());
    let copy = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    stand.release();
    assert_eq!(within(first).await, Ok(()));
    // The repair's bytes are all back once it is acknowledged: the contender gets the budget.
    drop(within(contender).await.unwrap());
    assert_eq!(within(copy).await, Ok(()));
    assert_eq!(free_kib(&typed.clickhouse, BUDGET / 1024), BUDGET / 1024);

    let inserts = stand.inserts_into("observation_events");
    assert_eq!(inserts.len(), 1, "one repair, none for the copy");
    let processed = checked_with(&batch, &known);
    let expected = processed.missing_event_rows(&(0..30).collect()).unwrap();
    assert_eq!(inserts[0].body, expected, "the 30 narrow rows, exactly");
    let named = column_names(&inserts[0].body);
    assert!(named.iter().any(|name| name == "TailStates"), "{named:?}");
    drop(sender);
    within(consumer).await.unwrap();
}

/// Aborting the consumer while its wide insert, or the stored-position read of its repair, is held
/// deadlocks nothing and leaks no bytes: once ClickHouse answers, a new consumer that receives the
/// same batch again writes only what is missing, under the tail header, and the whole 16 MiB budget
/// is free once it drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_wide_write_returns_its_bytes_and_a_redelivery_writes_only_what_is_missing() {
    const BUDGET: usize = 16 << 20;
    const KIB: usize = BUDGET / 1024;
    let widths: Vec<usize> = (0..40).map(|i| if i % 2 == 0 { 121 } else { 1 }).collect();
    for repair in [false, true] {
        let seed = if repair { 82 } else { 81 };
        let (batch, definitions) = wide_events(seed, &widths);
        let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
        let processed = checked_with(&batch, &known);
        let (stand, endpoint) = stand().await;
        let hex_seed = hex::encode_upper([seed; 16]);
        let wide_positions: String = (0..40).step_by(2).map(|p| format!("{p}\n")).collect();
        let all: String = (0..40).map(|p| format!("{p}\n")).collect();
        if repair {
            // An earlier attempt stored the wide rows; this one reads which, and is held there.
            stand
                .stored_seeds
                .lock()
                .unwrap()
                .push(format!("{hex_seed}\t1\t0"));
            *stand.positions.lock().unwrap() = vec![wide_positions.clone(), all.clone()];
            stand.hold("positions");
        } else {
            stand.hold("observation_events");
        }
        let typed = Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings(&endpoint), 5, BUDGET)
                .unwrap()
                .combining(Combine::OPEN_SOURCE.within(BUDGET)),
            catalogs: CatalogCache::default(),
        });
        let (sender, source) = channel(1 << 22);
        let first = consume_knowing(
            &endpoint,
            source,
            run::Window::UNBOUNDED,
            typed.clone(),
            std::future::pending(),
            &known,
        );
        let unacknowledged = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
        until(|| stand.holding() == 1).await;
        assert!(free_kib(&typed.clickhouse, KIB) < KIB);
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        drop(unacknowledged);
        drop(sender);

        // ClickHouse answers the held request; the batch is delivered again to a new consumer.
        stand.release();
        until(|| stand.holding() == 0).await;
        if repair {
            // The aborted repair stored nothing: the wide rows are still the only ones there.
            *stand.positions.lock().unwrap() = vec![wide_positions, all];
        } else {
            stand
                .stored_seeds
                .lock()
                .unwrap()
                .push(format!("{hex_seed}\t1\t0"));
            *stand.positions.lock().unwrap() = vec![all];
        }
        let (sender, source) = channel(1 << 22);
        let second = consume_knowing(
            &endpoint,
            source,
            run::Window::UNBOUNDED,
            typed.clone(),
            std::future::pending(),
            &known,
        );
        let again = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
        assert_eq!(within(again).await, Ok(()));
        drop(sender);
        within(second).await.unwrap();
        until(|| free_kib(&typed.clickhouse, KIB) == KIB).await;

        let inserts = stand.inserts_into("observation_events");
        let expected = if repair {
            processed
                .missing_event_rows(&(0..40).step_by(2).collect())
                .unwrap()
        } else {
            processed.event_insert(0)
        };
        assert_eq!(inserts.len(), 1, "repair={repair}");
        assert_eq!(inserts[0].body, expected, "repair={repair}");
        let named = column_names(&inserts[0].body);
        assert!(named.iter().any(|name| name == "TailStates"), "{named:?}");
    }
}

/// Aborting the consumer while its narrow-only repair of a wide batch is in flight: ClickHouse
/// commits part of the held repair, and the batch delivered again writes only the rows still
/// missing, under the tail header, with no deadlock and the whole 16 MiB budget free afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aborted_wide_repair_insert_is_finished_by_the_redelivery_with_only_what_is_missing() {
    const BUDGET: usize = 16 << 20;
    const KIB: usize = BUDGET / 1024;
    let widths: Vec<usize> = (0..40).map(|i| if i % 2 == 0 { 121 } else { 1 }).collect();
    let (batch, definitions) = wide_events(83, &widths);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let processed = checked_with(&batch, &known);
    let (stand, endpoint) = stand().await;
    let wide: std::collections::HashSet<u16> = (0..40).step_by(2).collect();
    let lines = |positions: &std::collections::HashSet<u16>| {
        let mut sorted: Vec<_> = positions.iter().collect();
        sorted.sort();
        sorted.iter().map(|p| format!("{p}\n")).collect::<String>()
    };
    // An earlier attempt stored the wide rows; this one repairs the narrow ones and is held there.
    stand
        .stored_seeds
        .lock()
        .unwrap()
        .push(format!("{}\t1\t0", hex::encode_upper([83u8; 16])));
    *stand.positions.lock().unwrap() = vec![lines(&wide)];
    stand.hold("repair");
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 5, BUDGET)
            .unwrap()
            .combining(Combine::OPEN_SOURCE.within(BUDGET)),
        catalogs: CatalogCache::default(),
    });
    let (sender, source) = channel(1 << 22);
    let first = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        std::future::pending(),
        &known,
    );
    let unacknowledged = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    until(|| stand.holding() == 1).await;
    assert!(free_kib(&typed.clickhouse, KIB) < KIB);
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    drop(unacknowledged);
    drop(sender);

    // ClickHouse answers the held repair having committed only its first ten rows.
    stand.release();
    until(|| stand.holding() == 0).await;
    let mut committed = wide.clone();
    committed.extend((1..20).step_by(2));
    let mut everything = committed.clone();
    everything.extend((21..40).step_by(2));
    *stand.positions.lock().unwrap() = vec![lines(&committed), lines(&everything)];
    let (sender, source) = channel(1 << 22);
    let second = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        std::future::pending(),
        &known,
    );
    let again = sender.send(batch.clone(), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(again).await, Ok(()));
    drop(sender);
    within(second).await.unwrap();
    until(|| free_kib(&typed.clickhouse, KIB) == KIB).await;

    let inserts = stand.inserts_into("observation_events");
    assert_eq!(
        inserts.len(),
        2,
        "the aborted repair and the one finishing it"
    );
    assert_eq!(
        inserts[0].body,
        processed.missing_event_rows(&wide).unwrap()
    );
    assert_eq!(
        inserts[1].body,
        processed.missing_event_rows(&committed).unwrap(),
        "only the ten narrow rows still missing"
    );
    for insert in &inserts {
        let named = column_names(&insert.body);
        assert!(named.iter().any(|name| name == "TailStates"), "{named:?}");
    }
}

/// A wide span refused for its size, not its definition, also leaves its batch's layout alone: its
/// 256 rows each repeat a long service name past the insert cap, and the narrow span beside it is
/// written under the head columns in exactly the bytes it has in a batch of its own.
#[test]
fn a_wide_span_refused_as_too_large_leaves_a_narrow_spans_bytes_alone() {
    use struct_observation_codec::format2::{Completion, Contribution, Span, StatusCode};
    use struct_observations::typed::SPAN_COLUMNS;

    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let shapes = [
        ("big9", wide_span_fields("a", 9, false), false),
        ("big11", wide_span_fields("b", 11, true), true),
        ("small2", wide_span_fields("c", 2, false), false),
    ];
    let definitions: Vec<String> = shapes
        .iter()
        .map(|(id, fields, update)| wide_span_definition(id, fields, *update))
        .collect();
    let values: Vec<Vec<FieldValue<'_>>> = shapes
        .iter()
        .map(|(_, fields, _)| {
            fields
                .iter()
                .enumerate()
                .map(|(i, (name, kind))| {
                    if name == "struct.span.name" {
                        FieldValue::Value(Value::Str("wide.renamed"))
                    } else {
                        wide_span_value(i, kind, &texts[i])
                    }
                })
                .collect()
        })
        .collect();
    // The service name renders the array as about 80 KB of text, which every row repeats.
    let long = "s".repeat(4_096);
    let names: Vec<Value<'_>> = (0..20).map(|_| Value::Str(&long)).collect();
    let resource = [(
        "service.name",
        AttributeValue::Array {
            element: struct_observation_codec::ValueType::String,
            values: &names,
        },
    )];
    let encode = |with_refused: bool| {
        let mut encoder = BatchEncoder::new(&BatchHeader {
            seed: [44; 16],
            resource: &resource,
            ..header()
        })
        .unwrap();
        let slots: Vec<u64> = definitions
            .iter()
            .map(|text| {
                let definition =
                    struct_observation_codec::SpanDefinition::from_json(text.as_bytes()).unwrap();
                encoder
                    .add_span_definition(&definition, &binding("obs_wide"))
                    .unwrap()
            })
            .collect();
        let contribution = |index: usize| Contribution {
            slot: slots[index],
            completion: Completion::Ended,
            fields: &values[index],
        };
        let mut spans: Vec<(u8, Vec<usize>)> = vec![(2, vec![2])];
        if with_refused {
            let mut big = vec![0];
            big.extend(std::iter::repeat_n(1, 255));
            spans.insert(0, (1, big));
        }
        for (id, contributions) in &spans {
            let contributions: Vec<Contribution<'_>> =
                contributions.iter().map(|i| contribution(*i)).collect();
            encoder
                .add_span(&Span {
                    trace_id: [7; 16],
                    span_id: [*id; 8],
                    parent_span_id: None,
                    flags: 1,
                    trace_state: "",
                    start_unix_nano: BASE,
                    duration_ns: 1_000,
                    status_code: StatusCode::Unset,
                    status_message: "",
                    completion: Completion::Ended,
                    links: &[],
                    contributions: &contributions,
                })
                .unwrap();
        }
        encoder.finish(&Trailer::default()).unwrap()
    };
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let mixed = encode(true);
    let alone = encode(false);
    assert!(mixed.len() < 1 << 20, "{} bytes", mixed.len());
    let mixed = checked_with(&mixed, &known);
    let alone = checked_with(&alone, &known);
    let refused: Vec<_> = mixed.refused.iter().map(|r| r.reason).collect();
    assert_eq!(refused, ["output_too_large"]);
    assert_eq!(mixed.span_columns(), SPAN_COLUMNS);
    assert_eq!(mixed.span_insert_count(), 1);
    assert_eq!(mixed.span_insert(0), alone.span_insert(0));
}
