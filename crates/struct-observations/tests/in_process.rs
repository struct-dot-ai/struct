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
use struct_observations::shared::{BoxFuture, Elsewhere, SharedSeeds};
use struct_observations::source::{Batch as _, BatchSource};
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
    /// Milliseconds each `observation_events` insert takes before it is answered.
    events_insert_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Fail the next insert whose rows carry this batch seed, once.
    fail_seed: Arc<Mutex<Option<u8>>>,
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
            events_insert_ms: Arc::default(),
            fail_seed: Arc::default(),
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

    /// Answer the next insert carrying rows of batch `seed` with an error, whichever handler
    /// receives it.
    fn fail_insert_of(&self, seed: u8) {
        *self.fail_seed.lock().unwrap() = Some(seed);
    }

    /// Whether to fail `request` as the insert set by [`Stand::fail_insert_of`], counting it.
    fn fails_insert(&self, request: &Request) -> bool {
        let mut fail = self.fail_seed.lock().unwrap();
        let carries = fail.is_some_and(|seed| {
            request.table().is_some() && request.body.windows(16).any(|window| window == [seed; 16])
        });
        if carries {
            *fail = None;
        }
        carries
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
                // ClickHouse names the query it answers, as the writer checks.
                let query_id = request
                    .target
                    .split(['?', '&'])
                    .find_map(|part| part.strip_prefix("query_id="))
                    .map(|id| format!("x-clickhouse-query-id: {id}\r\n"))
                    .unwrap_or_default();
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
                if key == "observation_events" {
                    let ms = stand.events_insert_ms.load(Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                // The combined writer's start-up reads: nothing in flight, and the stored seeds.
                let text = if request.body.starts_with(b"SELECT (SELECT count()")
                    || request.body.starts_with(b"SELECT (toUnixTimestamp64Milli")
                {
                    let mut busy = stand.busy.lock().unwrap();
                    if busy.is_empty() {
                        "0\n".to_string()
                    } else {
                        busy.remove(0)
                    }
                } else if request.body.starts_with(b"SELECT greatest(0, ") {
                    "0\n".to_string()
                } else if request
                    .body
                    .starts_with(b"SELECT toUnixTimestamp64Milli(now64(3))")
                {
                    "1800000000000\n".to_string()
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
                } else if request
                    .target
                    .contains("query=SELECT DISTINCT hex(BatchSeed)")
                {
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
                let (status, text) = if !stand.fails_insert(&request) && !stand.fails(&key) {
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
                    "HTTP/1.1 {status}\r\n{query_id}content-length: {}\r\n\r\n{text}",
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

/// How far past its sending a test writer's events attempt may start, and so how long a writer
/// without seeds shared waits after it is made: the store suite starts many writers.
const TEST_DEADLINES: Duration = Duration::from_secs(10);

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

/// [`within`], for a test that runs several writers past their start fence and insert timeouts
/// while the rest of the store suite shares ClickHouse.
async fn within_long<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(90), future)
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
    until(|| stand.holding() >= 5).await;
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
            .capping_deadlines(TEST_DEADLINES)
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

/// A channel whose partitions were, once, just handed to this consumer by another.
struct HandedOver {
    channel: ChannelSource,
    moved: std::sync::atomic::AtomicBool,
}

impl BatchSource for HandedOver {
    type Context = ();
    type Batch<'a> = <ChannelSource as BatchSource>::Batch<'a>;

    async fn next(&self) -> Result<Option<Self::Batch<'_>>, String> {
        self.channel.next().await
    }

    fn acknowledge(&self, batch: &Self::Batch<'_>) {
        self.channel.acknowledge(batch);
    }

    fn handed_over(&self) -> bool {
        self.moved.swap(false, Ordering::SeqCst)
    }

    fn stopping(&self) {
        self.channel.stopping();
    }

    fn stop(&self) {
        self.channel.stop();
    }
}

/// After its source reports a handover, the consumer's writer checks a seed it does not remember
/// against the table before combining it: another writer stored it, so it is not inserted again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_handover_a_batch_another_writer_stored_is_not_inserted_again() {
    let (stand, endpoint) = stand().await;
    let (sender, channel) = channel(1 << 20);
    let source = HandedOver {
        channel,
        moved: false.into(),
    };
    let source = Arc::new(source);
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let task = {
        let consuming = source.clone();
        let collector = CollectorSink::new(&endpoint).unwrap();
        let dead_letters = ClickHouseDeadLetters::new(settings(&endpoint)).unwrap();
        let store = MemoryEncodings::new();
        store.insert(ONE_INT).unwrap();
        tokio::spawn(async move {
            run::run_window(
                &*consuming,
                &Installation::new(store),
                &collector,
                &dead_letters,
                &mut InstallationCounts::default(),
                &typed,
                run::Window::default(),
                usize::MAX,
                std::future::pending(),
            )
            .await;
        })
    };
    let send = |seed: u8| {
        let sender = sender.clone();
        async move {
            let written = sender
                .send(seeded(seed, &[300 + i64::from(seed)]), 1_800_000_000_000)
                .await
                .unwrap();
            assert_eq!(within(written).await, Ok(()));
        }
    };
    let lookups = || {
        stand
            .received()
            .iter()
            .filter(|r| r.target.contains("query=SELECT DISTINCT hex(BatchSeed)"))
            .count()
    };
    send(1).await;
    assert_eq!(lookups(), 0);
    assert_eq!(stand.inserts_into("observation_events").len(), 1);

    // Another writer stored seed 2; its partition is now this consumer's.
    *stand.older_seeds.lock().unwrap() = vec![hex::encode_upper([2u8; 16])];
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    source.moved.store(true, Ordering::SeqCst);
    send(2).await;
    assert_eq!(lookups(), 1);
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        1,
        "found stored: not inserted again"
    );
    drop(sender);
    within(task).await.unwrap();
}

#[tokio::test]
async fn a_handover_checks_batches_received_in_time_even_after_definitions_and_catalogs_stall() {
    use struct_observations::combine::Written;
    use struct_observations::definitions::{Lookup, LookupFailed};
    use struct_observations::typed::EVENT_COLUMNS;
    use tokio::time::{advance, pause, resume};

    struct SlowLookup(MemoryEncodings);

    impl Lookup for SlowLookup {
        async fn lookup(&self, ids: &[[u8; 32]]) -> Result<Vec<([u8; 32], String)>, LookupFailed> {
            pause();
            advance(Combine::OPEN_SOURCE.retain + Duration::from_secs(1)).await;
            resume();
            self.0.lookup(ids).await
        }
    }

    let (stand, endpoint) = stand().await;
    let writer = Arc::new(TypedWriter {
        clickhouse: warmed(&endpoint, waiting(Duration::from_millis(100))).await,
        catalogs: CatalogCache::default(),
    });
    *stand.older_seeds.lock().unwrap() = vec![hex::encode_upper([2u8; 16])];
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let early = seeded(2, &[202]);
    let keys = checked_with(&early, &[ONE_INT]).catalog_keys();
    let catalogs = writer.catalogs.claim(&[], &keys);
    let (sender, channel) = channel(1 << 20);
    let source = HandedOver {
        channel,
        moved: true.into(),
    };
    let store = MemoryEncodings::new();
    store.insert(ONE_INT).unwrap();
    let deployment = Installation::new(SlowLookup(store));
    let consumer = {
        let typed = writer.clone();
        let collector = CollectorSink::new(&endpoint).unwrap();
        let dead_letters = ClickHouseDeadLetters::new(settings(&endpoint)).unwrap();
        tokio::spawn(async move {
            run::run_window(
                &source,
                &deployment,
                &collector,
                &dead_letters,
                &mut InstallationCounts::default(),
                &typed,
                run::Window::default(),
                usize::MAX,
                std::future::pending(),
            )
            .await;
        })
    };
    let first = sender.send(early, 1_800_000_000_000).await.unwrap();
    until(|| writer.catalogs.waiting() > 0).await;
    let later = writer
        .clickhouse
        .combiner()
        .unwrap()
        .write(&EVENT_COLUMNS, mixed_events(3, 1, 0))
        .await;
    assert!(matches!(later, Written::Stored));
    drop(catalogs);
    assert_eq!(within(first).await, Ok(()));
    drop(sender);
    within(consumer).await.unwrap();
    let lookups: Vec<_> = stand
        .received()
        .into_iter()
        .filter(|r| r.target.contains("query=SELECT DISTINCT hex(BatchSeed)"))
        .collect();
    assert_eq!(lookups.len(), 1);
    assert!(lookups[0].body.windows(16).any(|w| w == [2; 16]));
    assert!(!lookups[0].body.windows(16).any(|w| w == [3; 16]));
    assert_eq!(insert_seeds(&stand, &[1, 2, 3]), [vec![1], vec![3]]);
}

/// A channel whose one partition is leased from `fence`, as a Kafka consumer's are.
struct Leased {
    channel: ChannelSource,
    fence: Arc<struct_observations::fence::Fence>,
}

struct LeasedBatch {
    batch: struct_observations::channel::ChannelBatch,
    lease: struct_observations::fence::Lease,
}

impl struct_observations::source::Batch for LeasedBatch {
    type Context = ();

    fn payload(&self) -> &[u8] {
        self.batch.payload()
    }

    fn origin(&self) -> Origin {
        self.batch.origin()
    }

    fn context(&self) -> &() {
        &()
    }

    fn lease(&self) -> Option<&struct_observations::fence::Lease> {
        Some(&self.lease)
    }
}

impl BatchSource for Leased {
    type Context = ();
    type Batch<'a> = LeasedBatch;

    async fn next(&self) -> Result<Option<LeasedBatch>, String> {
        Ok(self.channel.next().await?.map(|batch| LeasedBatch {
            lease: self.fence.lease(batch.origin().partition),
            batch,
        }))
    }

    fn acknowledge(&self, batch: &LeasedBatch) {
        self.channel.acknowledge(&batch.batch);
    }

    fn stopping(&self) {
        self.channel.stopping();
    }

    fn stop(&self) {
        self.channel.stop();
    }
}

/// A batch's events insert is in ClickHouse when its partition is taken from the consumer: the
/// consumer stops writing the batch and never acknowledges it (its offset stays where it was), and
/// the revocation returns only once that insert has been answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_whose_partition_is_taken_is_never_acknowledged_and_its_insert_settles_first() {
    use struct_observations::fence::Fence;

    let (stand, endpoint) = stand().await;
    let (sender, channel) = channel(1 << 20);
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let fence = Fence::for_writer(&typed.clickhouse).unwrap();
    fence.assign([0]);
    let source = Leased {
        channel,
        fence: fence.clone(),
    };
    let consumer = {
        let collector = CollectorSink::new(&endpoint).unwrap();
        let dead_letters = ClickHouseDeadLetters::new(settings(&endpoint)).unwrap();
        let store = MemoryEncodings::new();
        store.insert(ONE_INT).unwrap();
        tokio::spawn(async move {
            run::run_window(
                &source,
                &Installation::new(store),
                &collector,
                &dead_letters,
                &mut InstallationCounts::default(),
                &typed,
                run::Window::default(),
                usize::MAX,
                std::future::pending(),
            )
            .await;
        })
    };
    stand.hold("observation_events");
    let written = sender
        .send(seeded(1, &[201]), 1_800_000_000_000)
        .await
        .unwrap();
    until(|| stand.holding() == 1).await;
    let revoking = std::thread::spawn({
        let fence = fence.clone();
        move || fence.revoke(&[0])
    });
    assert_eq!(
        within(written).await,
        Err(NotAcknowledged),
        "the batch is left for the partition's next owner"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!revoking.is_finished(), "its insert is still in ClickHouse");
    stand.release();
    within(tokio::task::spawn_blocking(move || {
        revoking.join().unwrap()
    }))
    .await
    .unwrap();
    drop(sender);
    within(consumer).await.unwrap();
}

/// A channel's batches spread over `partitions` partitions in turn, as a Kafka topic's are.
struct Spread {
    channel: ChannelSource,
    partitions: u64,
    next: AtomicUsize,
}

struct SpreadBatch {
    batch: struct_observations::channel::ChannelBatch,
    origin: Origin,
}

impl struct_observations::source::Batch for SpreadBatch {
    type Context = ();

    fn payload(&self) -> &[u8] {
        self.batch.payload()
    }

    fn origin(&self) -> Origin {
        self.origin
    }

    fn context(&self) -> &() {
        &()
    }
}

impl BatchSource for Spread {
    type Context = ();
    type Batch<'a> = SpreadBatch;

    async fn next(&self) -> Result<Option<SpreadBatch>, String> {
        Ok(self.channel.next().await?.map(|batch| {
            let mut origin = batch.origin();
            origin.partition = self.next.fetch_add(1, Ordering::SeqCst) as u64 % self.partitions;
            SpreadBatch { batch, origin }
        }))
    }

    fn acknowledge(&self, batch: &SpreadBatch) {
        self.channel.acknowledge(&batch.batch);
    }

    fn stopping(&self) {
        self.channel.stopping();
    }

    fn stop(&self) {
        self.channel.stop();
    }
}

/// Sustained load over four partitions whose windows (4 batches each) stay full: batches arrive
/// faster than inserts, which take 200 ms each, acknowledge them. The full windows close each group
/// a quarter of its 1 s wait after its first batch, not at once, so inserts carry many batches
/// rather than one or two each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_full_under_sustained_load_still_make_inserts_of_many_batches() {
    const BATCHES: usize = 160;
    let (stand, endpoint) = stand().await;
    stand.events_insert_ms.store(200, Ordering::SeqCst);
    let (sender, channel) = channel(1 << 24);
    let source = Spread {
        channel,
        partitions: 4,
        next: AtomicUsize::new(0),
    };
    let typed = combining(
        &endpoint,
        Combine {
            wait: Duration::from_secs(1),
            partition_batches: usize::MAX,
            partition_bytes: usize::MAX,
            ..Combine::OPEN_SOURCE
        },
    );
    let consumer = {
        let collector = CollectorSink::new(&endpoint).unwrap();
        let dead_letters = ClickHouseDeadLetters::new(settings(&endpoint)).unwrap();
        let store = MemoryEncodings::new();
        store.insert(ONE_INT).unwrap();
        tokio::spawn(async move {
            run::run_window(
                &source,
                &Installation::new(store),
                &collector,
                &dead_letters,
                &mut InstallationCounts::default(),
                &typed,
                run::Window {
                    per_partition: 4,
                    bytes_per_partition: usize::MAX,
                },
                usize::MAX,
                std::future::pending(),
            )
            .await;
        })
    };
    let started = Instant::now();
    let mut written = Vec::new();
    for seed in 0..BATCHES {
        let batch = seeded(seed as u8, &[201]);
        written.push(sender.send(batch, 1_800_000_000_000).await.unwrap());
    }
    for written in written {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), written)
                .await
                .unwrap(),
            Ok(())
        );
    }
    let took = started.elapsed();
    let inserts = stand.inserts_into("observation_events").len();
    let per_insert = BATCHES as f64 / inserts as f64;
    writeln!(
        std::io::stdout().lock(),
        "sustained load: {BATCHES} batches over 4 full windows in {} ms, {inserts} events \
         inserts, {per_insert:.1} batches each",
        took.as_millis()
    )
    .unwrap();
    assert!(
        per_insert >= 10.0,
        "{inserts} inserts for {BATCHES} batches: {per_insert:.1} each"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// Only the combined writer's events inserts carry the deadline and settlement a partition's
/// revocation waits for: a writer that does not combine refuses a leased batch, whether its
/// partition is still owned or already revoked, and sends nothing to ClickHouse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_does_not_combine_refuses_a_leased_batch_and_sends_nothing() {
    use struct_observations::fence::Fence;

    let (stand, endpoint) = stand().await;
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings(&endpoint), 8).unwrap(),
        catalogs: CatalogCache::default(),
    });
    let other = combining(&endpoint, waiting(Duration::from_millis(20)));
    let fence = Fence::for_writer(&other.clickhouse).unwrap();
    fence.assign([0, 1]);
    let revoked = fence.lease(1);
    fence.revoke(&[1]);
    for lease in [fence.lease(0), revoked] {
        let typed = typed.clone();
        let written = tokio::spawn(async move {
            let batch = seeded(5, &[201]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed_leased(&typed, &processed, Instant::now(), Some(&lease)).await;
        });
        assert!(within(written).await.unwrap_err().is_panic());
    }
    assert!(stand.received().is_empty(), "nothing reached ClickHouse");
}

/// One fence per writer: a second fence for a writer, or for one of its clones that share its
/// combined writer, is refused while the first exists, as is a fence for a writer that does not
/// combine, so two sources can never both count inserts of one combined writer. Once the first
/// fence is gone, the writer can have another. A batch leased from another writer's fence is
/// refused and nothing reaches ClickHouse.
#[tokio::test]
async fn a_writer_has_one_fence_at_a_time() {
    use struct_observations::fence::Fence;

    let (stand, endpoint) = stand().await;
    let typed = combining(&endpoint, waiting(Duration::from_millis(20)));
    let fence = Fence::for_writer(&typed.clickhouse).unwrap();
    let clone = typed.clickhouse.clone();
    for writer in [&typed.clickhouse, &clone] {
        assert!(
            Fence::for_writer(writer).is_err(),
            "a second fence for the writer or its clone"
        );
    }
    let plain = ClickHouse::with_inserts(settings(&endpoint), 8).unwrap();
    assert!(
        Fence::for_writer(&plain).is_err(),
        "a writer that does not combine"
    );

    let other = combining(&endpoint, waiting(Duration::from_millis(20)));
    let foreign = Fence::for_writer(&other.clickhouse).unwrap();
    foreign.assign([0]);
    let lease = foreign.lease(0);
    let written = {
        let typed = typed.clone();
        tokio::spawn(async move {
            let batch = seeded(6, &[201]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed_leased(&typed, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    assert!(within(written).await.unwrap_err().is_panic());
    assert!(stand.received().is_empty(), "nothing reached ClickHouse");

    drop(fence);
    let again = Fence::for_writer(&clone).unwrap();
    again.assign([0]);
    let lease = again.lease(0);
    let batch = seeded(7, &[201]);
    let processed = checked_with(&batch, &[ONE_INT]);
    within(run::write_typed_leased(
        &typed,
        &processed,
        Instant::now(),
        Some(&lease),
    ))
    .await;
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
}

/// One batch with events, then batches with none in the same partition (only refused records, here)
/// until its window is exactly full, by count or by bytes, with no batch beyond it: the group
/// holding the first is inserted then, not after its wait, though it holds less than the
/// partition's share. Until it is, no later batch of the partition is acknowledged. Once the
/// window has room again, a quiet batch waits the whole wait.
async fn a_window_filled_exactly(window: impl FnOnce(&[Vec<u8>]) -> run::Window) {
    const WAIT: Duration = Duration::from_secs(2);
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let combine = Combine {
        wait: WAIT,
        partition_batches: 2,
        partition_bytes: usize::MAX,
        ..Combine::OPEN_SOURCE
    };
    let mut batches = vec![seeded(1, &[201])];
    batches.extend((0..3).map(|_| batch(UNPUBLISHED, &[1])));
    let consumer = consume_typed(
        &endpoint,
        source,
        window(&batches),
        combining(&endpoint, combine),
        std::future::pending(),
    );
    let started = Instant::now();
    let mut sent = Vec::new();
    for batch in batches {
        sent.push(sender.send(batch, 1_800_000_000_000).await.unwrap());
    }
    for written in sent {
        assert_eq!(within(written).await, Ok(()));
    }
    let took = started.elapsed();
    assert!(took < WAIT / 2, "the full window's group waited {took:?}");
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    // The window has room again: a quiet batch's group waits the whole wait.
    let quiet = Instant::now();
    let written = sender
        .send(seeded(2, &[202]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    let waited = quiet.elapsed();
    assert!(
        waited >= WAIT,
        "a stale full window closed the quiet group after {waited:?}"
    );
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    drop(sender);
    within(consumer).await.unwrap();
}

/// A run is cancelled while its partition's window is full: two batches in flight, their group's
/// insert held, and a third set aside. The writer outlives the run: another run on it starts with
/// every window empty, so its first quiet batch waits the whole wait, and the writer's insert
/// permits and bytes come back once the held insert ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_reused_after_a_cancelled_run_waits_the_whole_wait_for_a_quiet_batch() {
    const WAIT: Duration = Duration::from_secs(2);
    let (stand, endpoint) = stand().await;
    let typed = combining(&endpoint, waiting(WAIT));
    let free = typed.clickhouse.free();
    let window = run::Window {
        per_partition: 2,
        bytes_per_partition: usize::MAX,
    };
    stand.hold("observation_events");
    let (sender, source) = channel(1 << 20);
    let first = consume_typed(
        &endpoint,
        source,
        window,
        typed.clone(),
        std::future::pending(),
    );
    let mut sent = Vec::new();
    for seed in 1..=3 {
        sent.push(
            sender
                .send(seeded(seed, &[201]), 1_800_000_000_000)
                .await
                .unwrap(),
        );
    }
    until(|| stand.holding() == 1).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    drop((sender, sent));
    stand.release();
    let freed = Instant::now();
    while typed.clickhouse.free() != free {
        assert!(
            freed.elapsed() < Duration::from_secs(10),
            "permits and bytes come back"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let (sender, source) = channel(1 << 20);
    let second = consume_typed(
        &endpoint,
        source,
        window,
        typed.clone(),
        std::future::pending(),
    );
    let quiet = Instant::now();
    let written = sender
        .send(seeded(4, &[202]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(written).await, Ok(()));
    let waited = quiet.elapsed();
    assert!(
        waited >= WAIT,
        "a full window left by the cancelled run closed the quiet group after {waited:?}"
    );
    drop(sender);
    within(second).await.unwrap();
    assert_eq!(typed.clickhouse.free(), free);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_filled_exactly_by_count_inserts_the_group_at_once() {
    a_window_filled_exactly(|_| run::Window {
        per_partition: 4,
        bytes_per_partition: usize::MAX,
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_filled_exactly_by_bytes_inserts_the_group_at_once() {
    a_window_filled_exactly(|batches| run::Window {
        per_partition: usize::MAX,
        bytes_per_partition: batches.iter().map(Vec::len).sum(),
    })
    .await;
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

/// A group waiting ten minutes closes as soon as one partition's batches in it reach its share, by
/// count or by bytes, and carries every partition's batches it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_closes_once_one_partitions_share_is_full() {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let (stand, endpoint) = stand().await;
    let writer = ClickHouse::with_inserts(settings(&endpoint), 64)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(Combine {
            wait: Duration::from_secs(600),
            partition_batches: 3,
            partition_bytes: 1_000,
            ..Combine::OPEN_SOURCE
        });
    let send = |seed: u8, partition: u64, batch_bytes: usize| {
        let writer = writer.clone();
        async move {
            let batch = seeded(seed, &[400 + i64::from(seed)]);
            let events = checked_with(&batch, &[ONE_INT]);
            let held = writer.reserve(events.event_insert_bytes(0)).await.unwrap();
            let mut rows = events.event_rows().unwrap();
            rows.held = Some(held);
            rows.partition = partition;
            rows.batch_bytes = batch_bytes;
            writer.combiner().unwrap().write(&EVENT_COLUMNS, rows).await
        }
    };
    // Three partitions with two batches each, then a third batch of partition 7: by count.
    let mut sent = Vec::new();
    for (seed, partition) in [(1, 7), (2, 8), (3, 9), (4, 8), (5, 9), (6, 7)] {
        sent.push(tokio::spawn(send(seed, partition, 10)));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        stand.inserts_into("observation_events").is_empty(),
        "no partition's share is full yet"
    );
    sent.push(tokio::spawn(send(7, 7, 10)));
    for written in sent {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        1,
        "one group of 7"
    );

    // By bytes: two batches of one partition reach 1,000 bytes.
    let first = tokio::spawn(send(8, 3, 600));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    assert!(matches!(within(send(9, 3, 400)).await, Written::Stored));
    assert!(matches!(within(first).await.unwrap(), Written::Stored));
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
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

/// Narrow and wide batches arriving interleaved, as mixed traffic sends them: each joins the open
/// group of its own columns, so the four narrow batches go as one `Native` insert and the four
/// wide ones as one RowBinary insert with the tail columns, and every batch is acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interleaved_narrow_and_wide_batches_each_join_the_group_of_their_columns() {
    let (stand, endpoint) = stand().await;
    let (_, definitions) = wide_events(0, &[9]);
    let known = [ONE_INT, definitions[0].as_str()];
    let (sender, source) = channel(1 << 20);
    let consumer = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        combining(&endpoint, waiting(Duration::from_millis(500))),
        std::future::pending(),
        &known,
    );
    let mut written = Vec::new();
    for seed in 90..98 {
        let batch = if seed % 2 == 0 {
            seeded(seed, &[i64::from(seed)])
        } else {
            wide_events(seed, &[9]).0
        };
        written.push(tokio::spawn(
            sender.send(batch, 1_800_000_000_000).await.unwrap(),
        ));
    }
    for written in written {
        assert_eq!(within(written).await.unwrap(), Ok(()));
    }
    let mut formats: Vec<(bool, bool)> = stand
        .inserts_into("observation_events")
        .iter()
        .map(|insert| {
            let native = insert.target.contains("FORMAT Native&");
            let tail = if native {
                insert.target.contains("TailStates")
            } else {
                column_names(&insert.body)
                    .iter()
                    .any(|name| name == "TailStates")
            };
            (native, tail)
        })
        .collect();
    formats.sort_unstable();
    assert_eq!(
        formats,
        [(false, true), (true, false)],
        "one RowBinary insert with the tail columns and one Native insert without them"
    );
    drop(sender);
    within(consumer).await.unwrap();
}

/// A wide batch's event rows under `seed`: one event of nine fields, as `Processed::event_rows`
/// builds them, with the tail columns.
fn wide_rows(seed: u8) -> struct_observations::combine::Rows {
    let (batch, definitions) = wide_events(seed, &[9]);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let processed = checked_with(&batch, &known);
    assert_eq!(
        processed.event_columns(),
        struct_observations::typed::EVENT_TAIL_COLUMNS
    );
    processed.event_rows().unwrap()
}

/// The seeds whose rows each stored `observation_events` insert holds, in the order the stand
/// received them. Every body is RowBinary, so a seed's 16 bytes appear in it as written.
fn insert_seeds(stand: &Stand, seeds: &[u8]) -> Vec<Vec<u8>> {
    stand
        .inserts_into("observation_events")
        .iter()
        .map(|insert| {
            assert!(insert.target.contains("FORMAT RowBinaryWithNamesAndTypes"));
            seeds
                .iter()
                .copied()
                .filter(|seed| insert.body.windows(16).any(|w| w == [*seed; 16]))
                .collect()
        })
        .collect()
}

/// A combining writer on the stand, its seeds already loaded, writing RowBinary.
async fn warmed(endpoint: &str, combine: Combine) -> ClickHouse {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let writer = ClickHouse::with_inserts(settings(endpoint), 64)
        .unwrap()
        .combining(Combine {
            native: false,
            ..combine
        });
    let warm = writer
        .combiner()
        .unwrap()
        .write(&EVENT_COLUMNS, mixed_events(1, 1, 0))
        .await;
    assert!(matches!(warm, Written::Stored));
    writer
}

/// Each layout's group keeps the wait it opened with. A narrow group opens at 0 ms and a wide one
/// at 200 ms, with a 600 ms wait; wide batches keep arriving past the narrow group's end. The
/// narrow group closes at 600 ms with its one batch, and the wide one at 800 ms with all three.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_layout_keeps_its_own_wait_while_the_other_keeps_arriving() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    const WAIT: Duration = Duration::from_millis(600);
    let (stand, endpoint) = stand().await;
    let writer = warmed(&endpoint, waiting(WAIT)).await;
    let start = tokio::time::Instant::now();
    let timed = |columns: &'static [(&'static str, &'static str)],
                 rows: struct_observations::combine::Rows| {
        let writer = writer.clone();
        tokio::spawn(async move {
            let written = writer.combiner().unwrap().write(columns, rows).await;
            assert!(matches!(written, Written::Stored));
            start.elapsed()
        })
    };
    let narrow = timed(&EVENT_COLUMNS, mixed_events(10, 4, 0));
    let mut wide = Vec::new();
    for (at, seed) in [(200, 11), (400, 12), (700, 13)] {
        tokio::time::sleep_until(start + Duration::from_millis(at)).await;
        wide.push(timed(&EVENT_TAIL_COLUMNS, wide_rows(seed)));
    }
    let narrow = within(narrow).await.unwrap();
    assert!(narrow >= WAIT, "{narrow:?}");
    assert!(narrow < Duration::from_millis(800), "{narrow:?}");
    for wide in wide {
        let wide = within(wide).await.unwrap();
        assert!(wide >= Duration::from_millis(800), "{wide:?}");
    }
    let seeds = insert_seeds(&stand, &[1, 10, 11, 12, 13]);
    assert_eq!(seeds, [vec![1], vec![10], vec![11, 12, 13]]);
}

/// A narrow group that fills while a wide one is open is sent at once and the next narrow batch
/// starts a group of its own; the wide group keeps collecting until its wait ends. Every insert
/// keeps to the byte cap, the header included, and no batch is split.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_group_of_one_layout_rolls_over_without_closing_the_others() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    let (stand, endpoint) = stand().await;
    let narrow_bytes = mixed_events(20, 200, 0).bytes;
    // Room for exactly two narrow batches under the narrow header.
    let max_bytes = events_header_len() + 2 * narrow_bytes;
    let writer = warmed(
        &endpoint,
        Combine {
            max_bytes,
            ..waiting(Duration::from_millis(600))
        },
    )
    .await;
    let mut written = Vec::new();
    let mut send = |columns: &'static [(&'static str, &'static str)],
                    rows: struct_observations::combine::Rows| {
        let writer = writer.clone();
        written.push(tokio::spawn(async move {
            writer.combiner().unwrap().write(columns, rows).await
        }));
    };
    send(&EVENT_TAIL_COLUMNS, wide_rows(30));
    tokio::time::sleep(Duration::from_millis(50)).await;
    for seed in [20, 21, 22] {
        send(&EVENT_COLUMNS, mixed_events(seed, 200, 0));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The first two narrow batches fill their group: it goes without waiting.
    until(|| stand.inserts_into("observation_events").len() == 2).await;
    send(&EVENT_TAIL_COLUMNS, wide_rows(31));
    for written in written {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    let seeds = insert_seeds(&stand, &[1, 20, 21, 22, 30, 31]);
    assert_eq!(seeds[..2], [vec![1], vec![20, 21]]);
    let mut rest = seeds[2..].to_vec();
    rest.sort();
    assert_eq!(rest, [vec![22], vec![30, 31]]);
    for insert in stand.inserts_into("observation_events") {
        assert!(insert.body.len() <= max_bytes, "{}", insert.body.len());
    }
}

/// A narrow batch that would take its group past 100 record days starts a new narrow group, while
/// the wide group stays open; a later narrow batch whose days overlap the new group's joins it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_of_one_layout_rolls_over_on_record_days_without_closing_the_others() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS, MAX_INSERT_DAYS};

    let (stand, endpoint) = stand().await;
    let writer = warmed(&endpoint, waiting(Duration::from_millis(600))).await;
    let days = |range: std::ops::Range<u64>| -> std::collections::BTreeSet<u64> {
        range.map(|day| 20_000 + day).collect()
    };
    let narrow = |seed: u8, range: std::ops::Range<u64>| {
        let mut rows = mixed_events(seed, 4, 0);
        rows.days = days(range);
        rows
    };
    assert_eq!(MAX_INSERT_DAYS, 100);
    let mut written = Vec::new();
    for (columns, rows) in [
        (&EVENT_TAIL_COLUMNS[..], wide_rows(40)),
        (&EVENT_COLUMNS[..], narrow(41, 0..60)),
        // With the first: 110 days, so it starts a new group.
        (&EVENT_COLUMNS[..], narrow(42, 50..110)),
        // Within the new group's days.
        (&EVENT_COLUMNS[..], narrow(43, 60..100)),
        (&EVENT_TAIL_COLUMNS[..], wide_rows(44)),
    ] {
        let writer = writer.clone();
        written.push(tokio::spawn(async move {
            writer.combiner().unwrap().write(columns, rows).await
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for written in written {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    let seeds = insert_seeds(&stand, &[1, 40, 41, 42, 43, 44]);
    assert_eq!(
        seeds[..2],
        [vec![1], vec![41]],
        "the first narrow group, at once"
    );
    let mut rest = seeds[2..].to_vec();
    rest.sort();
    assert_eq!(rest, [vec![40, 44], vec![42, 43]]);
}

/// Two layouts' groups whose batches hold most of a shared 1 MiB budget: the narrow group finds no
/// room to join, so each of its four batches goes alone, without waiting for room, while the two
/// small wide batches find room and join. That is five inserts, all held: none of the six batches
/// is acknowledged while they are. Once released, every batch is stored, each seed in exactly one
/// insert, and every insert permit and byte of the budget is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_layouts_under_a_full_budget_send_each_batch_alone_and_return_every_byte() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{names_and_types, EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    const BUDGET: usize = 1 << 20;
    const KIB: usize = BUDGET / 1024;
    let (stand, endpoint) = stand().await;
    let writer = ClickHouse::with_bounds(settings(&endpoint), 16, BUDGET)
        .unwrap()
        .combining(Combine {
            native: false,
            ..waiting(Duration::from_millis(300))
        });
    let warm = writer
        .combiner()
        .unwrap()
        .write(&EVENT_COLUMNS, mixed_events(1, 1, 0))
        .await;
    assert!(matches!(warm, Written::Stored));
    let initial = writer.free();
    assert_eq!(initial, (16, KIB));
    stand.hold("observation_events");
    // Built first, so the burst arrives well within one wait. Each batch reserves its insert's
    // bytes, as run.rs does; the four narrow ones take nearly all of the budget.
    let narrow_bytes = mixed_events(50, 1, 0).bytes;
    let rows_each = (BUDGET / 5 - events_header_len()) / narrow_bytes;
    let seeds: Vec<u8> = (50..56).collect();
    let mut batches = Vec::new();
    for &seed in &seeds {
        let wide = seed % 3 == 2;
        let (columns, rows): (&'static [(&'static str, &'static str)], _) = if wide {
            (&EVENT_TAIL_COLUMNS, wide_rows(seed))
        } else {
            (&EVENT_COLUMNS, mixed_events(seed, rows_each, 0))
        };
        batches.push((columns, rows));
    }
    let mut written = Vec::new();
    for (columns, mut rows) in batches {
        let bytes = names_and_types(&[], columns).len() + rows.bytes;
        rows.held = Some(writer.reserve(bytes).await.unwrap());
        let writer = writer.clone();
        written.push(tokio::spawn(async move {
            writer.combiner().unwrap().write(columns, rows).await
        }));
    }
    until(|| stand.holding() == 5).await;
    assert!(
        free_kib(&writer, KIB) < KIB / 5,
        "the batches hold the budget"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stand.holding(), 5, "five inserts, and no more");
    for written in &written {
        assert!(!written.is_finished(), "acknowledged before stored");
    }
    stand.release();
    for written in written {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    let mut stored = insert_seeds(&stand, &seeds);
    assert_eq!(stored.remove(0), Vec::<u8>::new(), "the warm-up insert");
    stored.sort();
    assert_eq!(
        stored,
        [vec![50, 53], vec![51], vec![52], vec![54], vec![55]],
        "each narrow batch alone, the wide ones joined, each seed once"
    );
    until(|| writer.free() == initial).await;
}

/// Through the consumer, both layouts under a budget held almost full: four narrow batches that
/// would fit one group together and two small wide ones, with most of the writer's budget held
/// elsewhere so no narrow group can reserve room to join. Every events insert is held, and the
/// first narrow batch's insert answers an error after ClickHouse stored its position 0. A
/// stop is requested while all of it is held. No batch is acknowledged and the consumer keeps
/// draining until released. Then every batch is acknowledged, the failed insert is repaired with
/// only its missing rows, every position of every batch is stored exactly once, the consumer
/// stops, and every byte and insert permit is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_consumer_with_both_layouts_under_a_full_budget_drains_once_every_position_is_stored() {
    const BUDGET: usize = 1 << 20;
    const KIB: usize = BUDGET / 1024;
    const NARROW: [u8; 4] = [90, 91, 92, 93];
    const WIDE: [u8; 2] = [94, 95];
    let (stand, endpoint) = stand().await;
    let (_, definitions) = wide_events(0, &[9]);
    let known = [ONE_INT, definitions[0].as_str()];
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 16, BUDGET)
            .unwrap()
            .combining(Combine {
                native: false,
                ..waiting(Duration::from_millis(300)).within(BUDGET)
            }),
        catalogs: CatalogCache::default(),
    });
    let (stop, stopped) = oneshot::channel::<()>();
    let (sender, source) = channel(1 << 22);
    let consumer = consume_knowing(
        &endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        async {
            let _ = stopped.await;
        },
        &known,
    );
    // Warm the catalogs and the seeds with one batch of each layout.
    for batch in [seeded(1, &[1]), wide_events(2, &[9]).0] {
        let warm = sender.send(batch, 1_800_000_000_000).await.unwrap();
        assert_eq!(within(warm).await, Ok(()));
    }
    let writer = &typed.clickhouse;
    let initial = writer.free();
    assert_eq!(initial, (16, KIB));
    let statuses: Vec<i64> = (0..100).collect();
    let mut batches: Vec<(u8, Vec<u8>, usize)> = NARROW
        .iter()
        .map(|&seed| (seed, seeded(seed, &statuses), statuses.len()))
        .collect();
    batches.extend(
        WIDE.iter()
            .map(|&seed| (seed, wide_events(seed, &[9]).0, 1)),
    );
    let inputs: usize = batches
        .iter()
        .map(|(_, batch, _)| {
            let processed = checked_with(batch, &known);
            processed.event_insert_bytes(0).div_ceil(1024)
        })
        .sum();
    let narrow_group: usize = batches[..4]
        .iter()
        .map(|(_, batch, _)| checked_with(batch, &known).event_insert_bytes(0))
        .sum();
    assert!(
        narrow_group < BUDGET / 4,
        "the narrow batches fit one group"
    );
    // Hold all but the batches' inputs and 16 KiB: room for the small wide group, not the narrow.
    let elsewhere = writer.reserve((KIB - inputs - 16) * 1024).await.unwrap();
    *stand.refusal.lock().unwrap() = "gateway timeout".into();
    // ClickHouse counts some rows of the failed insert stored: position 0 of each batch in it.
    *stand.stored_rows.lock().unwrap() = vec!["1".into()];
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    stand.fail_insert_of(NARROW[0]);
    stand.hold("observation_events");
    let mut acknowledged = Vec::new();
    for (_, batch, _) in &batches {
        acknowledged.push(tokio::spawn(
            sender.send(batch.clone(), 1_800_000_000_000).await.unwrap(),
        ));
    }
    // Four narrow inserts, each alone, and one wide insert of both wide batches.
    until(|| stand.holding() == 5).await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stand.holding(), 5);
    assert!(acknowledged.iter().all(|ack| !ack.is_finished()));
    assert!(!consumer.is_finished(), "the stop waits for the batches");
    stand.release();
    for ack in acknowledged {
        assert_eq!(within(ack).await.unwrap(), Ok(()));
    }
    within(consumer).await.unwrap();
    drop(sender);
    drop(elsewhere);
    until(|| writer.free() == initial).await;

    // Each row's BatchSeed is followed by its Position (UInt16, little-endian), whose bytes can
    // equal the seed's: decode a row only where its seed starts.
    let positions = |body: &[u8], seed: u8| -> Vec<u16> {
        body.windows(19)
            .filter(|w| w[0] != seed && w[1..17] == [seed; 16])
            .map(|w| u16::from_le_bytes([w[17], w[18]]))
            .collect()
    };
    let refused = stand.refused.lock().unwrap().clone();
    assert_eq!(refused.len(), 1, "one insert failed");
    let failed: Vec<u8> = batches
        .iter()
        .map(|(seed, _, _)| *seed)
        .filter(|seed| !positions(&refused[0].body, *seed).is_empty())
        .collect();
    assert_eq!(
        failed,
        [NARROW[0]],
        "the failed insert is the first narrow batch's alone"
    );
    let every: Vec<u16> = (0..100).collect();
    assert_eq!(positions(&refused[0].body, NARROW[0]), every);
    // ClickHouse stored position 0 of the failed insert; the stored inserts hold the rest. Every
    // position of every batch appears exactly once.
    let stored = stand.inserts_into("observation_events");
    for (seed, _, rows) in &batches {
        let mut held: Vec<u16> = stored
            .iter()
            .flat_map(|insert| positions(&insert.body, *seed))
            .collect();
        if *seed == NARROW[0] {
            held.push(0);
        }
        held.sort_unstable();
        let expected: Vec<u16> = (0..u16::try_from(*rows).unwrap()).collect();
        assert_eq!(held, expected, "seed {seed}: every position once");
    }
    // The failed insert is repaired once, with only its missing positions 1-99: the one stored
    // insert carrying its seed holds those rows and no other batch's.
    let repairs: Vec<&Request> = stored
        .iter()
        .filter(|insert| !positions(&insert.body, NARROW[0]).is_empty())
        .collect();
    assert_eq!(repairs.len(), 1, "one repair");
    assert!(repairs[0]
        .target
        .contains("FORMAT RowBinaryWithNamesAndTypes"));
    assert_eq!(positions(&repairs[0].body, NARROW[0]), every[1..]);
    for (seed, _, _) in &batches[1..] {
        assert!(
            positions(&repairs[0].body, *seed).is_empty(),
            "seed {seed}: not repaired"
        );
    }
    writeln!(
        std::io::stdout().lock(),
        "failed seed {failed:?}; repaired positions 1..=99 of seed {}; {} batches acknowledged; \
         free {:?}",
        NARROW[0],
        batches.len(),
        writer.free()
    )
    .unwrap();
}

/// The combining writer with `shared`, its seeds loaded, writing RowBinary.
async fn warmed_sharing(endpoint: &str, combine: Combine, shared: Arc<MemorySeeds>) -> ClickHouse {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let writer = ClickHouse::with_inserts(settings(endpoint), 64)
        .unwrap()
        .combining(Combine {
            native: false,
            ..combine
        })
        .sharing(shared);
    let warm = writer
        .combiner()
        .unwrap()
        .write(&EVENT_COLUMNS, mixed_events(1, 1, 0))
        .await;
    assert!(matches!(warm, Written::Stored));
    writer
}

/// A group whose wait ends while another group is being sent takes no more batches. With a 300 ms
/// wait and shared-seed answers that take 400 ms, a narrow group opens at 0 ms and a wide one at
/// 100 ms. The narrow group closes at 300 ms and waits for its answer until about 700 ms, past
/// the wide group's end at 400 ms. A wide batch sent at 500 ms then starts a new group: the
/// earlier wide group is sent with its one batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_whose_wait_ended_while_another_was_sent_takes_no_more_batches() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    let writer = warmed_sharing(
        &endpoint,
        waiting(Duration::from_millis(300)),
        shared.clone(),
    )
    .await;
    *shared.replying.lock().unwrap() = Some(Duration::from_millis(400));
    let start = tokio::time::Instant::now();
    let mut written = Vec::new();
    for (at, columns, rows) in [
        (0, &EVENT_COLUMNS[..], mixed_events(70, 2, 0)),
        (100, &EVENT_TAIL_COLUMNS[..], wide_rows(71)),
        (500, &EVENT_TAIL_COLUMNS[..], wide_rows(72)),
    ] {
        tokio::time::sleep_until(start + Duration::from_millis(at)).await;
        let writer = writer.clone();
        written.push(tokio::spawn(async move {
            writer.combiner().unwrap().write(columns, rows).await
        }));
    }
    for written in written {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    let seeds = insert_seeds(&stand, &[1, 70, 71, 72]);
    assert_eq!(seeds, [vec![1], vec![70], vec![71], vec![72]]);
}

/// Against ClickHouse: four narrow and four wide batches written interleaved, as mixed traffic
/// arrives, are stored in two inserts, one of the narrow batches without the tail columns and one
/// of the wide batches with them, every position of every batch once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn interleaved_layouts_are_stored_once_in_one_insert_each_in_clickhouse() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};

    let settings = store_settings("interleaved");
    let writer = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(500)));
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
    writer
        .select(&format!(
            "CREATE TABLE {db}.observation_events ({columns}, \
             IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             ORDER BY (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
    // Load the (empty) stored seeds before timing anything.
    writer.combiner().unwrap();
    let mut written = Vec::new();
    for seed in 60u8..68 {
        let (columns, rows): (&'static [(&'static str, &'static str)], _) = if seed % 2 == 0 {
            (&EVENT_COLUMNS, mixed_events(seed, 3, 0))
        } else {
            (&EVENT_TAIL_COLUMNS, wide_rows(seed))
        };
        let writer = writer.clone();
        written.push(tokio::spawn(async move {
            writer.combiner().unwrap().write(columns, rows).await
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for written in written {
        assert!(matches!(within(written).await.unwrap(), Written::Stored));
    }
    let stored = writer
        .select(&format!(
            "SELECT hex(BatchSeed), count(), uniqExact(Position), max(length(TailStates)) \
             FROM {db}.observation_events GROUP BY BatchSeed ORDER BY BatchSeed FORMAT TSV"
        ))
        .await
        .unwrap();
    let expected: String = (60u8..68)
        .map(|seed| {
            let (rows, tail) = if seed % 2 == 0 { (3, 0) } else { (1, 1) };
            format!(
                "{}\t{rows}\t{rows}\t{tail}\n",
                hex::encode_upper([seed; 16])
            )
        })
        .collect();
    assert_eq!(stored, expected, "every position of every batch once");
    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = writer
        .select(&format!(
            "SELECT position(query, 'TailStates') > 0, written_rows FROM system.query_log \
             WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, '`{db}`.`observation_events`') > 0 \
             ORDER BY 1 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        inserts, "0\t12\n1\t4\n",
        "one insert per layout, the narrow one without the tail columns"
    );
    writer
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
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
            .capping_deadlines(TEST_DEADLINES)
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
    // The startup check, then the attempt's check until ClickHouse no longer holds it.
    assert_eq!(stand.queries(b"SELECT (SELECT count()").len(), 1);
    assert_eq!(stand.queries(b"SELECT (toUnixTimestamp64Milli").len(), 2);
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
    // ClickHouse counts some rows of the failed insert stored: position 0 of each batch in it.
    *stand.stored_rows.lock().unwrap() = vec!["1".into()];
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
    hundred_and_one_days_of(header().seed)
}

/// [`hundred_and_one_days`] under its own `seed`.
fn hundred_and_one_days_of(seed: [u8; 16]) -> Vec<u8> {
    let header = BatchHeader { seed, ..header() };
    let mut encoder = BatchEncoder::new(&header).unwrap();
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
            .capping_deadlines(TEST_DEADLINES)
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
            .capping_deadlines(TEST_DEADLINES)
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

/// A writer that forgets each seed but the newest as soon as it is stored.
fn forgetting() -> Combine {
    Combine {
        retain: Duration::ZERO,
        keep: 1,
        ..waiting(Duration::from_millis(20))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forgotten_seed_is_looked_up_only_where_its_batchs_event_times_are_stored() {
    const HOUR: u64 = 3_600_000_000_000;
    let (stand, endpoint) = stand().await;
    let (sender, source) = channel(1 << 20);
    let consumer = consume_combined(&endpoint, source, combining(&endpoint, forgetting()));
    for seed in [1, 2] {
        let stored = sender
            .send(seeded(seed, &[200]), 1_800_000_000_000)
            .await
            .unwrap();
        assert_eq!(within(stored).await, Ok(()));
    }
    let lookups = |stand: &Stand| -> Vec<Request> {
        stand
            .received()
            .into_iter()
            .filter(|r| r.target.contains("query=SELECT DISTINCT hex(BatchSeed)"))
            .collect()
    };
    let before = lookups(&stand).len();
    stand
        .older_seeds
        .lock()
        .unwrap()
        .push(hex::encode_upper([7u8; 16]));
    *stand.positions.lock().unwrap() = vec!["0\n1\n".into()];

    // One event 40 days old and one current.
    let old = BASE - 960 * HOUR;
    let resent = sender
        .send(from_service(7, "svc", &[old, BASE]), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(resent).await, Ok(()));

    let lookups = lookups(&stand);
    assert_eq!(lookups.len(), before + 1);
    let lookup = &lookups[before];
    let within_slot = |from: u64| {
        format!(
            "(Timestamp >= fromUnixTimestamp64Nano({from}) \
             AND Timestamp <= fromUnixTimestamp64Nano({}))",
            from + 9_999_999_999
        )
    };
    let expected = format!("WHERE ({} OR {})", within_slot(old), within_slot(BASE));
    assert!(lookup.target.contains(&expected), "{}", lookup.target);
    assert!(lookup.body.windows(16).any(|window| window == [7; 16]));
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        2,
        "the resent batch is not inserted again"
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
            .capping_deadlines(TEST_DEADLINES)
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
        assert_eq!(
            rows.bytes + events_header_len(),
            events.event_insert_bytes(0)
        );
        assert!(rows.events.heap_bytes() <= events.event_insert_bytes(0));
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
        .stored_positions(&writer, recovery.seed(), &Default::default())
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
        .capping_deadlines(TEST_DEADLINES)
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
    let saved = within(combiner.stored_positions(&writer, recovery.seed(), &Default::default()))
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
    let saved = combiner
        .stored_positions(&writer, [21; 16], &Default::default())
        .await
        .unwrap();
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

/// Two copies of the server combine into one table, each remembering only the seeds it stored or
/// read at its start. When a Kafka partition moves from one copy to the other (a restart, a scale
/// change), batches the first copy stored after the second started arrive at a writer that never
/// saw them. Told of the handover, the second writer checks such a batch's seed against the table,
/// so a resend is stored once.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_batch_resent_to_another_writer_after_a_handover_is_stored_once() {
    use struct_observations::combine::Written;
    use struct_observations::typed::EVENT_COLUMNS;

    let settings = store_settings("handover");
    let connect = || {
        ClickHouse::with_inserts(settings.clone(), 8)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(100)))
    };
    let db = &settings.database;
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    admin
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let columns = EVENT_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let table = format!("{db}.observation_events");
    admin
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
        rows.held = Some(held);
        within(writer.combiner().unwrap().write(&EVENT_COLUMNS, rows)).await
    }
    // Both copies are running: each has read the (empty) table at its start.
    let first = connect();
    let second = connect();
    assert!(matches!(send(&first, 30).await, Written::Stored));
    assert!(matches!(send(&second, 31).await, Written::Stored));
    // The first copy stores a batch from a partition it owns, in a group with another, so the
    // resend's insert body differs and ClickHouse's own body-hash check cannot drop it...
    let (a, b) = tokio::join!(send(&first, 32), send(&first, 33));
    assert!(matches!(a, Written::Stored) && matches!(b, Written::Stored));
    // ...the partition moves to the second copy, and the batch is resent to it.
    second.combiner().unwrap().handed_over();
    if let Written::Separately(recovery) = send(&second, 32).await {
        let saved = second
            .combiner()
            .unwrap()
            .stored_positions(
                &second,
                recovery.seed(),
                &struct_observations::event_times::EventTimes::default(),
            )
            .await
            .unwrap();
        assert_eq!(saved, [0, 1].into_iter().collect(), "already stored whole");
        recovery.stored(false);
    }
    let rows = admin
        .select(&format!(
            "SELECT count() FROM {table} WHERE BatchSeed = unhex('{}') FORMAT TSV",
            hex::encode([32_u8; 16])
        ))
        .await
        .unwrap();
    assert_eq!(rows.trim(), "2", "the batch's two rows, once");
    admin.select(&format!("DROP DATABASE {db}")).await.unwrap();
}

/// Use ClickHouse's own RowBinary decoder as the reference for every column.
/// Service cardinalities straddle both dictionary index width changes. The
/// default empty entry also takes a slot in the Native dictionary.
fn mixed_events(seed: u8, count: usize, wide: usize) -> struct_observations::combine::Rows {
    use struct_observations::native::EventColumns;
    use struct_observations::typed::{rowbinary_string, EVENT_COLUMNS};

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
        times: Default::default(),
        bytes: rows.len(),
        events: EventColumns::from_rowbinary(&EVENT_COLUMNS, &rows).unwrap(),
        held: None,
        partition: 0,
        batch_bytes: 0,
        lease: None,
    }
}

/// The events insert's `RowBinaryWithNamesAndTypes` header's length.
fn events_header_len() -> usize {
    use struct_observations::typed::{names_and_types, EVENT_COLUMNS};

    names_and_types(&[], &EVENT_COLUMNS).len()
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
        .capping_deadlines(TEST_DEADLINES)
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
        let header = struct_observations::typed::names_and_types(&[], &EVENT_COLUMNS);
        let reference = [header, input.events.to_rowbinary(&EVENT_COLUMNS)].concat();
        writer
            .insert_direct("reference_events", &EVENT_COLUMNS, false, reference.into())
            .await
            .unwrap();
        let bytes = input.bytes + events_header_len();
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
        .capping_deadlines(TEST_DEADLINES)
        .combining(Combine::OPEN_SOURCE.within(16 << 20));
    let mut wide = mixed_events(10, 2, 4 << 20);
    assert!(wide.bytes > 4 << 20);
    let bytes = wide.bytes + events_header_len();
    wide.held = Some(limited.reserve(bytes).await.unwrap());
    let combiner = limited.combiner().unwrap();
    let result = within(combiner.write(&EVENT_COLUMNS, wide)).await;
    assert!(matches!(result, Written::Stored));
    drop(within(limited.reserve(16 << 20)).await.unwrap());
    let saved = combiner
        .stored_positions(&limited, [10; 16], &Default::default())
        .await
        .unwrap();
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
            .capping_deadlines(TEST_DEADLINES)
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
        .capping_deadlines(TEST_DEADLINES)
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
    // Distinct names need two-byte indexes. Charge what run.rs reserves for the batch: its
    // rows' RowBinary length with the header.
    let rows = if wide == 0 { 4096 } else { 512 };
    let mut input = mixed_events(61, rows, wide);
    let bytes = input.bytes + events_header_len();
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
        let overhead = sample.bytes + events_header_len() - (3 << 20);
        drop(sample);
        let mut remaining = building;
        for seed in 62u8..66 {
            let kib = remaining / usize::from(66 - seed);
            let mut batch = mixed_events(seed, 512, kib * 1024 - overhead);
            assert_eq!(batch.bytes + events_header_len(), kib * 1024);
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

/// Seeds shared in memory by writers in one test: which another writer is writing, and which one
/// was done with.
/// It can also fail the next calls, or answer them for one seed fewer (giving out only the seeds it
/// answers for) or one more, record what `probe` reads at each call, hold each reply for `replying`
/// after taking the seeds it grants (giving them back itself if the call is dropped meanwhile), and
/// pause the `done` of the seed in `pausing` halfway.
#[derive(Default)]
struct MemorySeeds {
    writing: Mutex<std::collections::HashSet<[u8; 16]>>,
    done: Mutex<std::collections::HashSet<[u8; 16]>>,
    asked: AtomicUsize,
    failing: AtomicUsize,
    miscounting: Mutex<Vec<isize>>,
    probe: Mutex<Option<Box<dyn Fn() -> usize + Send>>>,
    probed: Mutex<Vec<usize>>,
    replying: Mutex<Option<Duration>>,
    cleaned: AtomicUsize,
    done_calls: AtomicUsize,
    released: Mutex<Vec<[u8; 16]>>,
    pausing: Mutex<Option<([u8; 16], std::sync::mpsc::Sender<()>)>>,
}

impl MemorySeeds {
    /// Record how many requests `stand` has received at each call.
    fn counting(&self, stand: &Stand) {
        let received = stand.received.clone();
        *self.probe.lock().unwrap() = Some(Box::new(move || received.lock().unwrap().len()));
    }

    /// Record the wall clock, in microseconds since the Unix epoch, at each call.
    fn timing(&self) {
        *self.probe.lock().unwrap() = Some(Box::new(|| {
            usize::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_micros(),
            )
            .unwrap()
        }));
    }

    /// What a provider does once a stopped writer's hold has lasted past any insert it left in
    /// ClickHouse: the seed is free, and may be stored.
    fn expire(&self, seed: [u8; 16]) {
        let mut writing = self.writing.lock().unwrap();
        writing.remove(&seed);
        self.done.lock().unwrap().insert(seed);
    }

    /// The answers for `seeds`, taking each seed it grants.
    fn answer(&self, seeds: &[[u8; 16]]) -> (Vec<Elsewhere>, Vec<[u8; 16]>) {
        let miscount = {
            let mut next = self.miscounting.lock().unwrap();
            (!next.is_empty()).then(|| next.remove(0))
        };
        let answered = match miscount {
            Some(fewer) if fewer < 0 => &seeds[..seeds.len().saturating_sub(1)],
            _ => seeds,
        };
        let mut writing = self.writing.lock().unwrap();
        let done = self.done.lock().unwrap();
        let mut granted = Vec::new();
        let mut answers: Vec<Elsewhere> = answered
            .iter()
            .map(|seed| {
                if writing.contains(seed) {
                    Elsewhere::Writing
                } else {
                    writing.insert(*seed);
                    granted.push(*seed);
                    if done.contains(seed) {
                        Elsewhere::MaybeStored
                    } else {
                        Elsewhere::New
                    }
                }
            })
            .collect();
        if miscount.is_some_and(|more| more > 0) {
            answers.push(Elsewhere::New);
        }
        (answers, granted)
    }
}

/// The seeds one call took and has not answered yet: given back if the call is dropped.
struct Unanswered<'a> {
    seeds: &'a MemorySeeds,
    granted: Vec<[u8; 16]>,
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        if self.granted.is_empty() {
            return;
        }
        let mut writing = self.seeds.writing.lock().unwrap();
        for seed in &self.granted {
            writing.remove(seed);
        }
        self.seeds
            .cleaned
            .fetch_add(self.granted.len(), Ordering::SeqCst);
    }
}

impl SharedSeeds for MemorySeeds {
    fn before_write<'a>(
        &'a self,
        seeds: &'a [[u8; 16]],
    ) -> BoxFuture<'a, Result<Vec<Elsewhere>, String>> {
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if let Some(probe) = &*self.probe.lock().unwrap() {
                self.probed.lock().unwrap().push(probe());
            }
            if self
                .failing
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err("the shared store is unreachable".into());
            }
            let (answers, granted) = self.answer(seeds);
            let replying = *self.replying.lock().unwrap();
            if let Some(wait) = replying {
                let mut unanswered = Unanswered {
                    seeds: self,
                    granted,
                };
                tokio::time::sleep(wait).await;
                unanswered.granted.clear();
            }
            Ok(answers)
        })
    }

    /// Done with `seed`: it moves from writing to done under the writing lock, so no call sees it
    /// in neither.
    fn done(&self, seed: [u8; 16]) {
        self.done_calls.fetch_add(1, Ordering::SeqCst);
        self.released.lock().unwrap().push(seed);
        let mut writing = self.writing.lock().unwrap();
        writing.remove(&seed);
        let paused = {
            let mut pausing = self.pausing.lock().unwrap();
            match &*pausing {
                Some((paused, _)) if *paused == seed => pausing.take(),
                _ => None,
            }
        };
        if let Some((_, paused)) = paused {
            let _ = paused.send(());
            std::thread::sleep(Duration::from_millis(300));
        }
        self.done.lock().unwrap().insert(seed);
    }
}

#[test]
fn a_seed_being_marked_done_is_never_granted_as_new() {
    let shared = Arc::new(MemorySeeds::default());
    let ask = |shared: &MemorySeeds| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(shared.before_write(&[[82; 16]])).unwrap()
    };
    // Writer A holds the seed and has committed its rows.
    assert_eq!(ask(&shared), [Elsewhere::New]);
    assert_eq!(
        ask(&shared),
        [Elsewhere::Writing],
        "B waits while A holds it"
    );
    let (paused, halfway) = std::sync::mpsc::channel();
    *shared.pausing.lock().unwrap() = Some(([82; 16], paused));
    let completing = std::thread::spawn({
        let shared = shared.clone();
        move || shared.done([82; 16])
    });
    // B asks while A's done is halfway through.
    halfway.recv().unwrap();
    let racing = std::thread::spawn({
        let shared = shared.clone();
        move || ask(&shared)
    });
    completing.join().unwrap();
    assert_eq!(
        racing.join().unwrap(),
        [Elsewhere::MaybeStored],
        "B checks the stored positions rather than writing them again"
    );
}

/// A combining writer on the stand-in and its consumer, sharing `shared` with other writers when
/// given.
fn writer(
    endpoint: &str,
    shared: Option<Arc<MemorySeeds>>,
) -> (struct_observations::channel::BatchSender, JoinHandle<()>) {
    let clickhouse = ClickHouse::with_inserts(settings(endpoint), 1_024)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(50)));
    let clickhouse = match shared {
        Some(shared) => clickhouse.sharing(shared),
        None => clickhouse,
    };
    let typed = Arc::new(TypedWriter {
        clickhouse,
        catalogs: CatalogCache::default(),
    });
    let (sender, source) = channel(1 << 20);
    (sender, consume_combined(endpoint, source, typed))
}

/// Writer A stores two batches in one insert. Writer B gets one of them again while A's `done` for
/// it is halfway: B is told it may be stored, finds its position, and inserts nothing, so the batch
/// is not stored again in a body of its own that block deduplication would not recognise.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grouped_seed_sent_again_while_its_writer_is_done_with_it_is_stored_once() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    let (a, a_consumer) = writer(&endpoint, Some(shared.clone()));
    let (b, b_consumer) = writer(&endpoint, Some(shared.clone()));
    let warm = b.send(seeded(85, &[285]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(warm).await, Ok(()));
    let (paused, halfway) = std::sync::mpsc::channel();
    *shared.pausing.lock().unwrap() = Some(([83; 16], paused));
    let first = a.send(seeded(83, &[283]), 1_800_000_000_000).await.unwrap();
    let second = a.send(seeded(84, &[284]), 1_800_000_000_000).await.unwrap();
    within(tokio::task::spawn_blocking(move || halfway.recv()))
        .await
        .unwrap()
        .unwrap();
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let again = b.send(seeded(83, &[283]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(again).await, Ok(()));
    assert_eq!(within(first).await, Ok(()));
    assert_eq!(within(second).await, Ok(()));
    let holding = |insert: &Request, seed: u8| insert.body.windows(16).any(|w| w == [seed; 16]);
    let inserts = stand.inserts_into("observation_events");
    assert!(
        inserts
            .iter()
            .any(|insert| holding(insert, 83) && holding(insert, 84)),
        "A stored both batches in one insert"
    );
    assert_eq!(
        inserts.iter().filter(|insert| holding(insert, 83)).count(),
        1,
        "the batch sent again is not inserted again"
    );
    assert!(shared.writing.lock().unwrap().is_empty());
    drop((a, b));
    within(a_consumer).await.unwrap();
    within(b_consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writers_sharing_seeds_store_a_batch_sent_to_both_once() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    let (a, a_consumer) = writer(&endpoint, Some(shared.clone()));
    let (b, b_consumer) = writer(&endpoint, Some(shared.clone()));
    let first = a.send(seeded(70, &[270]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(first).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    // The other writer never saw it: told it may be stored, it checks positions and finds them.
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let again = b.send(seeded(70, &[270]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(again).await, Ok(()));
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        1,
        "the second writer makes no insert"
    );
    // A batch it has not seen goes in as usual, asked about once with its group.
    let asked = shared.asked.load(Ordering::SeqCst);
    let other = b.send(seeded(71, &[271]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(other).await, Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    assert_eq!(shared.asked.load(Ordering::SeqCst), asked + 1);
    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "every seed is done with"
    );
    drop((a, b));
    within(a_consumer).await.unwrap();
    within(b_consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_another_writer_is_writing_waits_for_it_unacknowledged() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    let (b, consumer) = writer(&endpoint, Some(shared.clone()));
    let warm = b.send(seeded(72, &[272]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(warm).await, Ok(()));
    shared.writing.lock().unwrap().insert([73; 16]);
    *stand.positions.lock().unwrap() = vec!["0\n".into()];
    let waiting = tokio::spawn(b.send(seeded(73, &[273]), 1_800_000_000_000).await.unwrap());
    let beside = tokio::spawn(b.send(seeded(74, &[274]), 1_800_000_000_000).await.unwrap());
    // The rest of its group goes on.
    until(|| stand.inserts_into("observation_events").len() == 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !waiting.is_finished(),
        "not acknowledged while another writes it"
    );
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    // The other writer finishes: this one checks positions, finds them, and inserts nothing.
    shared.done([73; 16]);
    assert_eq!(within(waiting).await.unwrap(), Ok(()));
    assert_eq!(within(beside).await.unwrap(), Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    drop(b);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writers_sharing_nothing_store_a_batch_sent_to_both_at_least_once() {
    let (stand, endpoint) = stand().await;
    let (a, a_consumer) = writer(&endpoint, None);
    let (b, b_consumer) = writer(&endpoint, None);
    for sender in [&a, &b] {
        let written = sender
            .send(seeded(75, &[275]), 1_800_000_000_000)
            .await
            .unwrap();
        assert_eq!(within(written).await, Ok(()));
    }
    // The default asks nobody: each writer knows only its own seeds, and stores the batch.
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    drop((a, b));
    within(a_consumer).await.unwrap();
    within(b_consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_for_the_wrong_number_of_seeds_gives_back_the_seeds_it_gave() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    // The first answer gives out the first seed alone and answers for it alone; the second gives
    // out both and answers for three.
    *shared.miscounting.lock().unwrap() = vec![-1, 1];
    let (a, consumer) = writer(&endpoint, Some(shared.clone()));
    let first = a.send(seeded(77, &[277]), 1_800_000_000_000).await.unwrap();
    let second = a.send(seeded(78, &[278]), 1_800_000_000_000).await.unwrap();
    assert_eq!(within(first).await, Ok(()));
    assert_eq!(within(second).await, Ok(()));
    assert!(shared.asked.load(Ordering::SeqCst) >= 3);
    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "no seed stays given out"
    );
    let stored: Vec<[u8; 16]> = stand
        .inserts_into("observation_events")
        .iter()
        .flat_map(|insert| {
            [[77u8; 16], [78; 16]]
                .into_iter()
                .filter(|seed| insert.body.windows(16).any(|window| window == seed))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(stored.len(), 2, "each batch is inserted once: {stored:?}");
    drop(a);
    within(consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_repair_keeps_its_seed_until_its_insert_attempt_ends() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    // Another writer was done with it: this one repairs it, and ClickHouse holds none of its rows.
    shared.done.lock().unwrap().insert([79; 16]);
    *stand.positions.lock().unwrap() = vec![String::new()];
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(&endpoint), 64, 1 << 20)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared.clone()),
        catalogs: CatalogCache::default(),
    });
    stand.hold("repair");
    let repair = tokio::spawn({
        let typed = typed.clone();
        async move {
            let batch = seeded(79, &[279]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed(&typed, &processed, Instant::now()).await;
        }
    });
    until(|| stand.holding() == 1).await;
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        shared.writing.lock().unwrap().contains(&[79; 16]),
        "the seed stays held while its insert attempt is on its way"
    );
    assert!(
        typed.clickhouse.try_reserve(1 << 20).is_none(),
        "and so do its bytes"
    );
    stand.release();
    until(|| shared.writing.lock().unwrap().is_empty()).await;
    drop(within(typed.clickhouse.reserve(1 << 20)).await.unwrap());
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
}

/// A writer sharing `shared` whose inserts take one slot, so a batch over 101 days, which takes
/// two inserts, is repaired on its own and takes its seed alone.
fn repairing(endpoint: &str, shared: Arc<MemorySeeds>) -> Arc<TypedWriter> {
    Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings(endpoint), 1, 1 << 20)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared),
        catalogs: CatalogCache::default(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seed_taken_alone_gives_back_what_failed_or_miscounted_answers_gave() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    // The first ask fails. The second gives the seed out and answers for two seeds; the third
    // answers for none. Only the fourth is usable.
    shared.failing.store(1, Ordering::SeqCst);
    *shared.miscounting.lock().unwrap() = vec![1, -1];
    shared.counting(&stand);
    let typed = repairing(&endpoint, shared.clone());
    let batch = hundred_and_one_days();
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    assert_eq!(both.event_insert_count(), 2);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert_eq!(shared.asked.load(Ordering::SeqCst), 4);
    let probed = shared.probed.lock().unwrap().clone();
    assert!(
        probed.iter().all(|count| *count == probed[0]),
        "no read and no insert between the asks before the usable grant: {probed:?}"
    );
    let after: Vec<Request> = stand.received().split_off(probed[0]);
    assert!(
        after[0].body.starts_with(b"SELECT DISTINCT Position"),
        "the usable grant is followed first by the read of stored positions"
    );
    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "the seed the miscounted answer gave is given back, and so is the one taken last"
    );
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    // Sent again, the batch is known stored: no ask and no insert.
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert_eq!(shared.asked.load(Ordering::SeqCst), 4);
    assert_eq!(
        stand.inserts_into("observation_events").len(),
        2,
        "each position is written once"
    );
    drop(within(typed.clickhouse.reserve(1 << 20)).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_cancelled_while_taking_its_seed_leaves_the_other_writers_hold() {
    let (stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    // Another writer is writing the batch.
    shared.writing.lock().unwrap().insert([6; 16]);
    shared.counting(&stand);
    let typed = repairing(&endpoint, shared.clone());
    let batch = hundred_and_one_days();
    let repair = tokio::spawn({
        let typed = typed.clone();
        async move {
            let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
            run::write_typed(&typed, &both, Instant::now()).await;
        }
    });
    until(|| shared.asked.load(Ordering::SeqCst) >= 3).await;
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());
    let before = stand.received().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let probed = shared.probed.lock().unwrap().clone();
    assert!(
        probed.iter().all(|count| *count == before),
        "no read and no insert while the seed is another writer's, nor after the cancel: {probed:?}, {before}"
    );
    assert_eq!(stand.received().len(), before);
    assert!(
        shared.writing.lock().unwrap().contains(&[6; 16]),
        "the cancelled repair gives back nothing it was not given"
    );
    assert!(shared.done.lock().unwrap().is_empty());
    assert!(stand.inserts_into("observation_events").is_empty());
    drop(within(typed.clickhouse.reserve(1 << 20)).await.unwrap());
    // The other writer finishes without storing anything. The batch sent again is told it may be
    // stored, finds no position, and writes each once.
    shared.done([6; 16]);
    let batch = hundred_and_one_days();
    let both = checked_with(&batch, &[ONE_INT, UNPUBLISHED]);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert!(shared.writing.lock().unwrap().is_empty());
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    within(run::write_typed(&typed, &both, Instant::now())).await;
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cold_shared_writer_starts_while_other_inserts_keep_the_table_busy() {
    let (stand, endpoint) = stand().await;
    // Other writers' inserts never stop: ClickHouse always holds some.
    *stand.busy.lock().unwrap() = vec!["3\n".into(); 10_000];
    let shared = Arc::new(MemorySeeds::default());
    let (a, a_consumer) = writer(&endpoint, Some(shared.clone()));
    let written = a.send(seeded(80, &[280]), 1_800_000_000_000).await.unwrap();
    let started = Instant::now();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), written)
            .await
            .expect("a cold writer sharing seeds is not held by other inserts"),
        Ok(())
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        stand.queries(b"SELECT (SELECT count()").is_empty(),
        "it never asks whether the table is idle"
    );
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    assert!(shared.writing.lock().unwrap().is_empty());
    // Alone, a writer still waits for the table to go idle before its first write.
    let (b, b_consumer) = writer(&endpoint, None);
    let waiting = tokio::spawn(b.send(seeded(81, &[281]), 1_800_000_000_000).await.unwrap());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!waiting.is_finished());
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    stand.busy.lock().unwrap().clear();
    assert_eq!(within(waiting).await.unwrap(), Ok(()));
    assert_eq!(stand.inserts_into("observation_events").len(), 2);
    drop((a, b));
    within(a_consumer).await.unwrap();
    within(b_consumer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sharing_set_on_a_client_applies_to_its_clones() {
    let (_stand, endpoint) = stand().await;
    let shared = Arc::new(MemorySeeds::default());
    let combining = ClickHouse::with_inserts(settings(&endpoint), 8)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(20)));
    let clone = combining.clone();
    let _sharing = combining.sharing(shared.clone());
    let batch = seeded(80, &[280]);
    let typed = TypedWriter {
        clickhouse: clone,
        catalogs: CatalogCache::default(),
    };
    within(run::write_typed(
        &typed,
        &checked_with(&batch, &[ONE_INT]),
        Instant::now(),
    ))
    .await;
    assert!(
        shared.asked.load(Ordering::SeqCst) >= 1,
        "the clone's writer asks"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[should_panic(expected = "set sharing before the combined writer starts")]
async fn sharing_after_the_combined_writer_starts_is_refused() {
    let (_stand, endpoint) = stand().await;
    let combining = ClickHouse::with_inserts(settings(&endpoint), 8)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(20)));
    combining.combiner().unwrap();
    let _ = combining.sharing(Arc::new(MemorySeeds::default()));
}

/// `observation_events` as the migrations make it, after `leading` columns that lead its key.
async fn events_table(admin: &ClickHouse, leading: &[(&str, &str)]) {
    use struct_observations::typed::EVENT_COLUMNS;

    let db = admin.database();
    let columns = leading
        .iter()
        .chain(&EVENT_COLUMNS)
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    let key = leading
        .iter()
        .map(|(name, _)| format!("{name}, "))
        .collect::<String>();
    admin
        .select(&format!(
            "CREATE TABLE {db}.observation_events ({columns}, \
             IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             PRIMARY KEY ({key}ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND)) \
             ORDER BY ({key}ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
}

/// A fresh database with the five Observation tables, the events table as the migrations make it.
async fn observation_tables(admin: &ClickHouse) {
    use struct_observations::typed::{
        BINDINGS, BINDING_COLUMNS, ENCODINGS, ENCODING_COLUMNS, RESOURCES, RESOURCE_COLUMNS, SPANS,
        SPAN_COLUMNS,
    };

    let db = admin.database();
    admin
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    for (table, columns) in [
        (SPANS, &SPAN_COLUMNS[..]),
        (ENCODINGS, &ENCODING_COLUMNS[..]),
        (BINDINGS, &BINDING_COLUMNS[..]),
        (RESOURCES, &RESOURCE_COLUMNS[..]),
    ] {
        let columns = columns
            .iter()
            .map(|(name, ty)| format!("`{name}` {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        admin
            .select(&format!(
                "CREATE TABLE {db}.{table} ({columns}) ENGINE = MergeTree ORDER BY tuple()"
            ))
            .await
            .unwrap();
    }
    events_table(admin, &[]).await;
}

/// Each position of `seed` in the events table, with how many rows hold it.
async fn stored_rows(admin: &ClickHouse, seed: u8) -> String {
    let db = admin.database();
    admin
        .select(&format!(
            "SELECT Position, count() FROM {db}.observation_events \
             WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) \
             GROUP BY Position ORDER BY Position FORMAT TSV"
        ))
        .await
        .unwrap()
}

fn once_each(count: usize) -> String {
    (0..count)
        .map(|position| format!("{position}\t1\n"))
        .collect()
}

/// Two writers sharing seeds through a test implementation that gives each seed to one writer at a
/// time, on the store suite's ClickHouse: the whole consumer write path, repairs included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn writers_sharing_seeds_store_every_position_once_in_clickhouse() {
    use struct_observations::typed::EVENT_COLUMNS;

    let settings = store_settings("shared_seeds");
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = settings.database.clone();
    observation_tables(&admin).await;

    const BYTES: usize = 64 << 20;
    let shared = Arc::new(MemorySeeds::default());
    let writer = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings.clone(), 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(50)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let (a, b) = (writer(), writer());
    async fn store(writer: Arc<TypedWriter>, batch: Vec<u8>, known: &'static [&'static str]) {
        let processed = checked_with(&batch, known);
        run::write_typed(&writer, &processed, Instant::now()).await;
    }
    const ONE: &[&str] = &[ONE_INT];

    // The same batch to both writers at once, and an unrelated one beside it: each stored once.
    within(async {
        tokio::join!(
            store(a.clone(), seeded(81, &[281, 282]), ONE),
            store(b.clone(), seeded(81, &[281, 282]), ONE),
            store(a.clone(), seeded(82, &[283, 284]), ONE),
        )
    })
    .await;
    assert_eq!(stored_rows(&admin, 81).await, once_each(2));
    assert_eq!(stored_rows(&admin, 82).await, once_each(2));

    // Another writer is writing a batch and has stored only its first row so far. This writer
    // waits, unacknowledged, while a batch beside it goes on; once the other is done, it writes
    // only the missing row.
    shared.writing.lock().unwrap().insert([83; 16]);
    let partial = seeded(83, &[285, 286]);
    let first_row = checked_with(&partial, ONE)
        .missing_event_rows(&[1].into_iter().collect())
        .unwrap();
    admin
        .insert_held("observation_events", &EVENT_COLUMNS, first_row.into())
        .await
        .unwrap();
    let held = tokio::spawn(store(b.clone(), partial, ONE));
    within(store(b.clone(), seeded(84, &[287, 288]), ONE)).await;
    assert_eq!(stored_rows(&admin, 84).await, once_each(2));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !held.is_finished(),
        "not acknowledged while another writes it"
    );
    assert_eq!(stored_rows(&admin, 83).await, once_each(1));
    shared.done([83; 16]);
    within(held).await.unwrap();
    assert_eq!(stored_rows(&admin, 83).await, once_each(2));

    // The shared store fails twice, then answers: the batch is stored once.
    shared.failing.store(2, Ordering::SeqCst);
    within(store(a.clone(), seeded(85, &[289, 290]), ONE)).await;
    assert_eq!(stored_rows(&admin, 85).await, once_each(2));

    // Answers for one seed fewer, then one more: given back, asked again, stored once.
    *shared.miscounting.lock().unwrap() = vec![-1, 1];
    within(async {
        tokio::join!(
            store(a.clone(), seeded(86, &[291, 292]), ONE),
            store(a.clone(), seeded(87, &[293, 294]), ONE),
        )
    })
    .await;
    assert_eq!(stored_rows(&admin, 86).await, once_each(2));
    assert_eq!(stored_rows(&admin, 87).await, once_each(2));

    // A batch over 101 record days needs two inserts and is claimed whole: sent to both writers
    // at once, it is stored once.
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    within(async {
        tokio::join!(
            store(a.clone(), hundred_and_one_days(), BOTH),
            store(b.clone(), hundred_and_one_days(), BOTH),
        )
    })
    .await;
    assert_eq!(stored_rows(&admin, 6).await, once_each(101));

    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "every seed is given back"
    );
    for writer in [&a, &b] {
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    }
    let total = admin
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {db}.observation_events FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(total.trim(), "115\t115");
    writeln!(
        std::io::stdout().lock(),
        "shared seeds: rows/unique={} asked={}",
        total.trim(),
        shared.asked.load(Ordering::SeqCst)
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// One batch of `statuses` from `service`, an event at each of `times`.
fn from_service(seed: u8, service: &'static str, times: &[u64]) -> Vec<u8> {
    let resource = Box::leak(Box::new([(
        "service.name",
        AttributeValue::Scalar(Value::Str(service)),
    )]));
    let header = BatchHeader {
        seed: [seed; 16],
        resource: &resource[..],
        ..header()
    };
    let definition = EncodingDefinition::from_json(ONE_INT.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let slot = encoder
        .add_event_definition(&definition, &binding("obs_one"))
        .unwrap();
    for (index, time) in times.iter().enumerate() {
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: *time,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(index as i64))],
            })
            .unwrap();
    }
    encoder.finish(&Trailer::default()).unwrap()
}

/// Batches resent after the writer has forgotten their seeds, before and after a restart: events
/// from now, from hours ago, and from both 40 days ago and now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_batch_resent_after_its_seed_is_forgotten_is_stored_once_in_clickhouse() {
    const HOUR: u64 = 3_600_000_000_000;
    let settings = store_settings("forgotten");
    let admin = ClickHouse::new(settings.clone()).unwrap();
    observation_tables(&admin).await;
    let start = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_inserts(settings.clone(), 8)
                .unwrap()
                .combining(forgetting()),
            catalogs: CatalogCache::default(),
        })
    };
    let batches = [
        (111, from_service(111, "svc", &[BASE, BASE + 1])),
        (112, from_service(112, "svc", &[BASE - 3 * HOUR])),
        (113, from_service(113, "svc", &[BASE - 960 * HOUR, BASE])),
    ];
    let counts = [2, 1, 2];
    let mut writer = start();
    for round in 0..3_u8 {
        if round == 2 {
            writer = start();
        }
        // Newer batches push the last round's seeds out, and one is new in the same group.
        for seed in [120 + round, 130 + round] {
            store_typed(
                writer.clone(),
                from_service(seed, "svc", &[BASE]),
                &[ONE_INT],
            )
            .await;
        }
        let fresh = (140 + round, from_service(140 + round, "svc", &[BASE]));
        within(futures::future::join_all(
            batches
                .iter()
                .chain([&fresh])
                .map(|(_, batch)| store_typed(writer.clone(), batch.clone(), &[ONE_INT])),
        ))
        .await;
        for ((seed, _), count) in batches.iter().zip(counts) {
            assert_eq!(
                stored_rows(&admin, *seed).await,
                once_each(count),
                "batch {seed} in round {round}"
            );
        }
        assert_eq!(stored_rows(&admin, fresh.0).await, once_each(1));
    }
    admin
        .select(&format!("DROP DATABASE {} SYNC", admin.database()))
        .await
        .unwrap();
}

/// A table whose key starts with a column the writer puts before the table's own: a combined
/// group from two owners reaches ClickHouse as one Native block in the table's whole key order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_leading_column_orders_a_combined_native_block_in_clickhouse() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{columns, rowbinary_string, EVENT_COLUMNS};

    const LEADING: &[(&str, &str)] = &[("Owner", "LowCardinality(String)")];
    let settings = store_settings("leading");
    let writer = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(300)));
    let db = settings.database.clone();
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    events_table(&writer, LEADING).await;
    // The rows as they arrive, before MergeTree sorts them; read on one thread, in order.
    writer
        .select(&format!(
            "CREATE MATERIALIZED VIEW {db}.incoming ENGINE = Memory AS SELECT \
             toString(Owner) AS owner, toString(ServiceName) AS service, \
             toStartOfInterval(Timestamp, INTERVAL 10 SECOND) AS bucket, EncodingId, Timestamp, \
             hex(BatchSeed) AS seed, Position FROM {db}.observation_events"
        ))
        .await
        .unwrap();
    let definitions: HashMap<[u8; 32], Arc<Definition>> = [ONE_INT]
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    let second = 1_000_000_000;
    // Owner y's service sorts first and its rows are earliest; owner x's two rows at BASE tie on
    // the whole key, so they keep their positions' order.
    let batches = [
        ("y", from_service(91, "a-svc", &[BASE + 2 * second, BASE])),
        ("x", from_service(92, "b-svc", &[BASE + second])),
        ("x", from_service(93, "a-svc", &[BASE, BASE])),
    ];
    let event_columns = columns(LEADING, &EVENT_COLUMNS);
    let combiner = writer.combiner().unwrap();
    let writes = batches.iter().map(|(owner, batch)| {
        let processed = process::process(
            batch,
            Origin::default(),
            Prefix {
                columns: LEADING,
                values: rowbinary_string(owner),
            },
            &definitions,
            struct_observation_codec::MAX_OTLP_BYTES,
        );
        let mut rows = processed.event_rows().unwrap();
        let (writer, event_columns) = (&writer, &event_columns);
        async move {
            rows.held = Some(
                writer
                    .reserve(processed.event_insert_bytes(0))
                    .await
                    .unwrap(),
            );
            combiner.write(event_columns, rows).await
        }
    });
    for written in within(futures::future::join_all(writes)).await {
        assert!(matches!(written, Written::Stored));
    }
    let arrived = writer
        .select(&format!(
            "SELECT owner, service, toUnixTimestamp64Nano(Timestamp) - {BASE}, seed, Position \
             FROM {db}.incoming SETTINGS max_threads = 1 FORMAT TSV"
        ))
        .await
        .unwrap();
    let (x, y) = (hex::encode_upper([93u8; 16]), hex::encode_upper([91u8; 16]));
    let b = hex::encode_upper([92u8; 16]);
    assert_eq!(
        arrived,
        format!(
            "x\ta-svc\t0\t{x}\t0\nx\ta-svc\t0\t{x}\t1\nx\tb-svc\t{second}\t{b}\t0\n\
             y\ta-svc\t0\t{y}\t1\ny\ta-svc\t{}\t{y}\t0\n",
            2 * second
        )
    );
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
    writeln!(std::io::stdout().lock(), "leading column order:\n{arrived}").unwrap();
    writer
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A relay in front of the store suite's ClickHouse, one request per connection. While armed, an
/// `INSERT` into `observation_events` is sent on to ClickHouse, which stores it and answers, and the
/// answer is held until [`Relay::release`]: then given to the writer, or dropped with the
/// connection, so the writer cannot tell whether the rows were stored.
#[derive(Clone, Default)]
struct Relay {
    armed: Arc<AtomicUsize>,
    held: Arc<Mutex<Vec<oneshot::Sender<bool>>>>,
    /// Event inserts to pass before holding requests, and requests to hold.
    requests: Arc<Mutex<(usize, usize)>>,
    /// Answer a held request at once with a gateway timeout, as a proxy can while it keeps the
    /// request to send on.
    gateway_timeout: Arc<std::sync::atomic::AtomicBool>,
    /// Send a held request's head and the first half of its body to ClickHouse at once, so its
    /// query starts there, and hold the rest of the body instead of the whole request.
    half_body: Arc<std::sync::atomic::AtomicBool>,
    /// While a held body waits, send one more of its bytes this often, so ClickHouse keeps
    /// receiving inside its 30 s `http_receive_timeout`.
    pace: Arc<Mutex<Option<Duration>>>,
    /// The request targets (percent-decoded) of the requests held so far.
    held_targets: Arc<Mutex<Vec<String>>>,
    /// Each event insert sent on to ClickHouse.
    sent: Arc<Mutex<Vec<Sent>>>,
    /// The table whose inserts it holds, when not `observation_events`.
    table: Arc<Mutex<Option<&'static str>>>,
    /// The bodies of the requests held so far.
    held_bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    /// How the next lookup of forgotten seeds fails.
    lookup_fault: Arc<Mutex<Option<LookupFault>>>,
    /// Each lookup of forgotten seeds and each event insert, in order.
    log: Arc<Mutex<Vec<Passed>>>,
}

#[derive(Clone, Copy, Debug)]
enum LookupFault {
    /// `500` from a proxy, without reaching ClickHouse.
    Refused,
    /// No answer until the writer gives up.
    Unanswered,
    /// ClickHouse answers, and the connection drops before any of it arrives.
    Lost,
    /// The connection drops partway through a seed.
    CutOff,
    /// A complete response whose text ends partway through a seed.
    EndsEarly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Passed {
    /// A lookup that failed, or was answered, and the seeds it carried.
    Failed(Vec<u8>),
    Answered(Vec<u8>),
    Insert,
}

#[derive(Clone)]
struct Sent {
    /// Percent-decoded.
    target: String,
    /// Head and body, as sent.
    request: Vec<u8>,
}

impl Relay {
    async fn start(upstream: &str) -> (Relay, String) {
        let relay = Relay::default();
        let upstream = upstream.trim_start_matches("http://").to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let serving = relay.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(serving.clone().pass(client, upstream.clone()));
            }
        });
        (relay, endpoint)
    }

    /// Pass the next `skip` event inserts, then hold the requests of `count` more before they
    /// reach ClickHouse: [`Relay::release`] sends them on (`true`) or drops them (`false`).
    fn hold_requests(&self, skip: usize, count: usize) {
        *self.requests.lock().unwrap() = (skip, count);
    }

    /// [`Relay::hold_requests`] for inserts into `table` instead of `observation_events`.
    fn hold_requests_into(&self, table: &'static str, count: usize) {
        *self.table.lock().unwrap() = Some(table);
        self.hold_requests(0, count);
    }

    /// [`Relay::hold_requests`], answering each held request at once with `504 Gateway Timeout`.
    fn hold_requests_answering_504(&self, skip: usize, count: usize) {
        self.gateway_timeout.store(true, Ordering::SeqCst);
        self.hold_requests(skip, count);
    }

    /// [`Relay::hold_requests`], sending each held request's head and half its body on at once,
    /// with `max_query_size` set to the statement's length: ClickHouse starts the query and waits
    /// for the rest, which [`Relay::release`] sends
    /// (`true`), or drops with the connection, so the query fails and stores nothing.
    fn hold_bodies(&self, skip: usize, count: usize) {
        self.half_body.store(true, Ordering::SeqCst);
        self.hold_requests(skip, count);
    }

    /// [`Relay::hold_bodies`], sending one more byte of each held body every `pace`.
    fn hold_bodies_paced(&self, skip: usize, count: usize, pace: Duration) {
        *self.pace.lock().unwrap() = Some(pace);
        self.hold_bodies(skip, count);
    }

    /// [`Relay::hold_bodies`], answering each held request at once with `504 Gateway Timeout`: the
    /// first [`Relay::release`] sends its head and half its body on, the second the rest.
    fn hold_bodies_answering_504(&self, skip: usize, count: usize) {
        self.gateway_timeout.store(true, Ordering::SeqCst);
        self.hold_bodies(skip, count);
    }

    /// Hold the answers to the next `count` event inserts.
    fn arm(&self, count: usize) {
        self.armed.store(count, Ordering::SeqCst);
    }

    fn holding(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// Give the held answers to the writers (`answer`), or drop them with their connections.
    fn release(&self, answer: bool) {
        for held in self.held.lock().unwrap().drain(..) {
            let _ = held.send(answer);
        }
    }

    async fn pass(self, client: tokio::net::TcpStream, upstream: String) {
        let mut client = BufReader::new(client);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            if client.read_until(b'\n', &mut head).await.unwrap_or(0) == 0 {
                return;
            }
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let length: usize = text
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        if client.read_exact(&mut body).await.is_err() {
            return;
        }
        let mut lines: Vec<&str> = text
            .split("\r\n")
            .filter(|line| {
                !line.is_empty()
                    && !line
                        .split_once(':')
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case("connection"))
            })
            .collect();
        lines.push("Connection: close");
        let request = format!("{}\r\n\r\n", lines.join("\r\n"));
        let target = percent_decoded(text.split(' ').nth(1).unwrap_or_default());
        let table = self.table.lock().unwrap().unwrap_or("observation_events");
        let insert = target.contains("query=INSERT") && target.contains(table);
        let hold_request = insert && {
            let mut requests = self.requests.lock().unwrap();
            if requests.0 > 0 {
                requests.0 -= 1;
                false
            } else if requests.1 > 0 {
                requests.1 -= 1;
                true
            } else {
                false
            }
        };
        if hold_request && self.half_body.load(Ordering::SeqCst) {
            self.held_targets.lock().unwrap().push(target.clone());
            if self.gateway_timeout.load(Ordering::SeqCst) {
                let _ = client
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
                let _ = client.get_mut().shutdown().await;
                let (tx, rx) = oneshot::channel();
                self.held.lock().unwrap().push(tx);
                if !rx.await.unwrap_or(false) {
                    return;
                }
            }
            let Ok(mut server) = tokio::net::TcpStream::connect(&upstream).await else {
                return;
            };
            // ClickHouse reads a request's body into the query text, up to `max_query_size`,
            // before it starts the query: limited to the statement, it starts at once.
            let statement = target
                .split_once("query=")
                .map(|(_, rest)| rest.split('&').next().unwrap_or_default())
                .unwrap_or_default();
            let request = request.replacen(
                " HTTP/1.1\r\n",
                &format!("&max_query_size={} HTTP/1.1\r\n", statement.len() + 1),
                1,
            );
            let mut half = body.len() / 2;
            if server.write_all(request.as_bytes()).await.is_err()
                || server.write_all(&body[..half]).await.is_err()
            {
                return;
            }
            let (tx, mut rx) = oneshot::channel();
            self.held.lock().unwrap().push(tx);
            let pace = *self.pace.lock().unwrap();
            let released = loop {
                let Some(pace) = pace.filter(|_| half + 1 < body.len()) else {
                    break (&mut rx).await.unwrap_or(false);
                };
                tokio::select! {
                    answer = &mut rx => break answer.unwrap_or(false),
                    () = tokio::time::sleep(pace) => {
                        if server.write_all(&body[half..half + 1]).await.is_err() {
                            return;
                        }
                        half += 1;
                    }
                }
            };
            if !released {
                return;
            }
            self.sent.lock().unwrap().push(Sent {
                target: target.clone(),
                request: [request.as_bytes(), &body].concat(),
            });
            if server.write_all(&body[half..]).await.is_err() {
                return;
            }
            let mut answer = Vec::new();
            let _ = server.read_to_end(&mut answer).await;
            let _ = client.get_mut().write_all(&answer).await;
            let _ = client.get_mut().shutdown().await;
            return;
        }
        if hold_request {
            self.held_targets.lock().unwrap().push(target.clone());
            self.held_bodies.lock().unwrap().push(body.clone());
            let (tx, rx) = oneshot::channel();
            self.held.lock().unwrap().push(tx);
            if self.gateway_timeout.load(Ordering::SeqCst) {
                let _ = client
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
                let _ = client.get_mut().shutdown().await;
            }
            if !rx.await.unwrap_or(false) {
                return;
            }
        }
        let lookup = target.contains("query=SELECT DISTINCT hex(BatchSeed)");
        let fault = lookup
            .then(|| self.lookup_fault.lock().unwrap().take())
            .flatten();
        if lookup {
            let start = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let end = body.windows(4).rposition(|w| w == b"\r\n--").unwrap();
            let seeds = body[start..end].to_vec();
            self.log.lock().unwrap().push(match fault {
                Some(_) => Passed::Failed(seeds),
                None => Passed::Answered(seeds),
            });
        } else if insert {
            self.log.lock().unwrap().push(Passed::Insert);
        }
        match fault {
            Some(LookupFault::Refused) => {
                let _ = client
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
            Some(LookupFault::Unanswered) => {
                let _ = client.read_u8().await;
                return;
            }
            _ => {}
        }
        let hold = insert
            && self
                .armed
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        if insert {
            self.sent.lock().unwrap().push(Sent {
                target: target.clone(),
                request: [request.as_bytes(), &body].concat(),
            });
        }
        let Ok(mut server) = tokio::net::TcpStream::connect(&upstream).await else {
            return;
        };
        if server.write_all(request.as_bytes()).await.is_err()
            || server.write_all(&body).await.is_err()
        {
            return;
        }
        let mut answer = Vec::new();
        if server.read_to_end(&mut answer).await.is_err() {
            return;
        }
        if hold {
            let (tx, rx) = oneshot::channel();
            self.held.lock().unwrap().push(tx);
            if !rx.await.unwrap_or(false) {
                return;
            }
        }
        if let Some(fault) = fault {
            // The one seed ClickHouse found, after the headers.
            let is_hex = |w: &[u8]| w.iter().all(u8::is_ascii_hexdigit);
            let body = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let seed = body + answer[body..].windows(32).position(is_hex).unwrap();
            answer = match fault {
                LookupFault::CutOff => answer[..seed + 15].to_vec(),
                LookupFault::EndsEarly => [
                    b"HTTP/1.1 200 OK\r\ncontent-length: 15\r\nconnection: close\r\n\r\n",
                    &answer[seed..seed + 15],
                ]
                .concat(),
                _ => return,
            };
        }
        let _ = client.get_mut().write_all(&answer).await;
        let _ = client.get_mut().shutdown().await;
    }
}

/// A writer restarted over two million rows it has too many recent seeds to load looks each batch up
/// where that batch's events are stored. The table has no index on `BatchSeed`, as rows stored
/// before the index was added have none until ClickHouse builds it, so what a lookup reads is what
/// it searched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_writer_restarted_over_a_large_table_looks_only_at_each_batchs_event_times() {
    const HOUR: u64 = 3_600_000_000_000;
    const ROWS: u64 = 2_000_000;
    let settings = store_settings("large_restart");
    let admin = ClickHouse::new(settings.clone()).unwrap();
    observation_tables(&admin).await;
    let db = admin.database();
    // Without ClickHouse dropping an insert it has seen, only the lookups keep a resend out.
    for change in [
        "DROP INDEX idx_batch_seed",
        "MODIFY SETTING non_replicated_deduplication_window = 0",
    ] {
        admin
            .select(&format!("ALTER TABLE {db}.observation_events {change}"))
            .await
            .unwrap();
    }
    let start = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_inserts(settings.clone(), 8)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20))),
            catalogs: CatalogCache::default(),
        })
    };
    // One event a day over more days than one insert takes, so written by several.
    let days: Vec<u64> = (0..130).map(|day| BASE - (41 + day) * 24 * HOUR).collect();
    let stored = [
        (151, from_service(151, "svc", &[BASE, BASE + 1])),
        (152, from_service(152, "svc", &[BASE - 3 * HOUR])),
        (153, from_service(153, "svc", &[BASE - 960 * HOUR, BASE])),
        (155, from_service(155, "svc", &days)),
    ];
    let counts = [2, 1, 2, 130];
    let writer = start();
    for (_, batch) in &stored {
        within(store_typed(writer.clone(), batch.clone(), &[ONE_INT])).await;
    }
    drop(writer);
    // One-event batches over the hour before BASE.
    admin
        .select(&format!(
            "INSERT INTO {db}.observation_events (ServiceName, Timestamp, BatchSeed) \
             SELECT 'svc', fromUnixTimestamp64Nano(toInt64({BASE} - number * {})), \
             MD5(toString(number)) FROM numbers({ROWS})",
            HOUR / ROWS
        ))
        .await
        .unwrap();

    let writer = start();
    let new = (154, from_service(154, "svc", &[BASE]));
    within(futures::future::join_all(stored.iter().chain([&new]).map(
        |(_, batch)| store_typed(writer.clone(), batch.clone(), &[ONE_INT]),
    )))
    .await;
    for ((seed, _), count) in stored.iter().zip(counts) {
        assert_eq!(stored_rows(&admin, *seed).await, once_each(count), "{seed}");
    }
    assert_eq!(stored_rows(&admin, new.0).await, once_each(1));

    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let lookups = admin
        .select(&format!(
            "SELECT count(), max(read_rows) FROM system.query_log WHERE type = 'QueryFinish' \
             AND startsWith(query, 'SELECT DISTINCT Position FROM `{db}`') FORMAT TSV"
        ))
        .await
        .unwrap();
    let (count, most) = lookups.trim().split_once('\t').unwrap();
    writeln!(
        std::io::stdout().lock(),
        "restart over {ROWS} rows: {count} lookups, at most {most} rows read by one"
    )
    .unwrap();
    // A batch of several inserts is looked up on its first write too.
    assert_eq!(count, "6", "each batch is looked up");
    // 10 s of the hour is 5,556 rows, in blocks of 8,192.
    assert!(most.parse::<u64>().unwrap() <= 5 * 8_192, "{lookups}");
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// The lookup of forgotten seeds fails in each way it can, with a stored batch resent twice beside a
/// new one. Nothing is inserted or acknowledged until the same lookup is answered; then every
/// position is stored once, and the writer holds no seed or bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_failed_lookup_of_forgotten_seeds_is_repeated_before_any_insert_in_clickhouse() {
    let direct = store_settings("failed_lookup");
    let admin = ClickHouse::new(direct.clone()).unwrap();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                endpoint,
                timeout: Duration::from_secs(2),
                ..direct
            },
            64,
            16 << 20,
        )
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(Combine {
            // Long enough that batches sent together share a group.
            wait: Duration::from_millis(300),
            ..forgetting()
        }),
        catalogs: CatalogCache::default(),
    });
    let write = |batch: Vec<u8>| tokio::spawn(store_typed(typed.clone(), batch, &[ONE_INT]));
    let idle = typed.clickhouse.free();
    let faults = [
        LookupFault::Refused,
        LookupFault::Unanswered,
        LookupFault::Lost,
        LookupFault::CutOff,
        LookupFault::EndsEarly,
    ];
    for (round, fault) in (0_u8..).zip(faults) {
        let (stored, new) = (150 + round, 160 + round);
        let resent = from_service(stored, "svc", &[BASE, BASE + 1]);
        within(write(resent.clone())).await.unwrap();
        for newer in [170 + round, 180 + round] {
            within(write(from_service(newer, "svc", &[BASE])))
                .await
                .unwrap();
        }

        relay.log.lock().unwrap().clear();
        *relay.lookup_fault.lock().unwrap() = Some(fault);
        let writes = [
            write(resent.clone()),
            write(from_service(new, "svc", &[BASE])),
            write(resent.clone()),
        ];
        until(|| !relay.log.lock().unwrap().is_empty()).await;
        // The next attempt is at least half a second away.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(writes.iter().all(|write| !write.is_finished()), "{fault:?}");
        assert_eq!(relay.log.lock().unwrap().len(), 1, "{fault:?}");
        for write in writes {
            within(write).await.unwrap();
        }

        let log = relay.log.lock().unwrap().clone();
        let Passed::Failed(seeds) = &log[0] else {
            panic!("{fault:?}: {log:?}");
        };
        let mut looked_up: Vec<u8> = seeds.chunks(16).map(|seed| seed[0]).collect();
        looked_up.sort_unstable();
        assert_eq!(
            (seeds.len(), looked_up),
            (32, vec![stored, new]),
            "{fault:?}"
        );
        assert_eq!(log[1], Passed::Answered(seeds.clone()), "{fault:?}");
        assert_eq!(log[2..], [Passed::Insert], "{fault:?}: only the new batch");
        assert_eq!(stored_rows(&admin, stored).await, once_each(2), "{fault:?}");
        assert_eq!(stored_rows(&admin, new).await, once_each(1), "{fault:?}");

        within(write(resent)).await.unwrap();
        assert_eq!(stored_rows(&admin, stored).await, once_each(2), "{fault:?}");
        until(|| typed.clickhouse.free() == idle).await;
    }
    admin
        .select(&format!("DROP DATABASE {} SYNC", admin.database()))
        .await
        .unwrap();
}

/// Each events insert attempt the writer sends, a grouped `Native` insert, a batch's own RowBinary
/// insert and the RowBinary repair of the insert whose request was lost, is sent again exactly as
/// it was, before its deadline. ClickHouse accepts each and stores nothing more: the
/// deadline's `now64()` does not turn off block deduplication.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_fenced_attempt_sent_again_with_the_same_body_is_stored_once() {
    let direct = store_settings("fenced_resend");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        timeout: Duration::from_secs(5),
        ..direct.clone()
    };
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(relayed, 8, 64 << 20)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let upstream = direct.endpoint.trim_start_matches("http://").to_string();
    // Send the `index`th events insert again, as it was, before its deadline; it is a fenced
    // attempt in the expected format.
    let resend = |index: usize, format: &'static str| {
        let (relay, upstream) = (&relay, &upstream);
        async move {
            let Sent { target, request } = relay.sent.lock().unwrap()[index].clone();
            assert!(target.contains("throwIf("), "a fenced attempt: {target}");
            assert!(target.contains(&format!("FORMAT {format}")), "{target}");
            let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
            server.write_all(&request).await.unwrap();
            let mut answer = Vec::new();
            server.read_to_end(&mut answer).await.unwrap();
            let answer = String::from_utf8_lossy(&answer);
            assert!(
                answer.starts_with("HTTP/1.1 200"),
                "accepted before its deadline: {target}\n{answer}"
            );
        }
    };

    within(store_typed(writer.clone(), seeded(92, &[1, 2, 3]), BOTH)).await;
    assert_eq!(relay.sent.lock().unwrap().len(), 1, "one group");
    resend(0, "Native").await;
    assert_eq!(
        stored_rows(&admin, 92).await,
        once_each(3),
        "the group once"
    );

    relay.hold_requests(1, 1);
    let lost = tokio::spawn(store_typed(
        writer.clone(),
        with_a_later_definition(93),
        BOTH,
    ));
    until(|| relay.holding() == 1).await;
    resend(1, "RowBinaryWithNamesAndTypes").await;
    assert_eq!(
        stored_rows(&admin, 93).await,
        once_each(101),
        "the batch's first insert once"
    );
    relay.release(false);
    within(lost).await.unwrap();
    assert_eq!(relay.sent.lock().unwrap().len(), 3, "and the repair");
    resend(2, "RowBinaryWithNamesAndTypes").await;
    assert_eq!(
        stored_rows(&admin, 93).await,
        once_each(102),
        "the batch once"
    );
    writeln!(
        std::io::stdout().lock(),
        "fenced resend: a Native group, a RowBinary insert and a RowBinary repair, each sent again \
         before its deadline and answered 200; 3 and 102 rows stored once each"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A batch over 101 record days, one more than an insert may touch, so it is written as two inserts
/// rather than through a combined group: position 1 has a definition published later than the
/// others', and positions 0 and 1 share the first day.
fn with_a_later_definition(seed: u8) -> Vec<u8> {
    const DAY: u64 = 86_400_000_000_000;
    let header = BatchHeader {
        seed: [seed; 16],
        ..header()
    };
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let one = EncodingDefinition::from_json(ONE_INT.as_bytes()).unwrap();
    let later = EncodingDefinition::from_json(UNPUBLISHED.as_bytes()).unwrap();
    let first = encoder
        .add_event_definition(&one, &binding("obs_one"))
        .unwrap();
    let last = encoder
        .add_event_definition(&later, &binding("obs_later"))
        .unwrap();
    let events = [(first, 0), (last, 0)]
        .into_iter()
        .chain((1..=100).map(|day| (first, day)));
    for (index, (slot, day)) in events.enumerate() {
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE + day * DAY,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(index as i64))],
            })
            .unwrap();
    }
    encoder.finish(&Trailer::default()).unwrap()
}

async fn store_typed(writer: Arc<TypedWriter>, batch: Vec<u8>, known: &'static [&'static str]) {
    let processed = checked_with(&batch, known);
    run::write_typed(&writer, &processed, Instant::now()).await;
}

/// Writer A's repair is cancelled after ClickHouse stored its rows but before A heard so; its
/// answer is then lost. Writer B, sharing seeds with it, waits for A's attempt to end, though another
/// client's insert stays queued in ClickHouse all along, then finds every position stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_cancelled_shared_repair_holds_its_seed_until_its_own_insert_ends_in_clickhouse() {
    use struct_observations::typed::EVENT_COLUMNS;

    let direct = store_settings("cancelled_shared");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        ..direct.clone()
    };
    const BYTES: usize = 64 << 20;
    let shared = Arc::new(MemorySeeds::default());
    let writer = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(relayed.clone(), 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let (a, b) = (writer(), writer());
    const ONE: &[&str] = &[ONE_INT];
    within(store_typed(a.clone(), seeded(96, &[1]), ONE)).await;
    within(store_typed(b.clone(), seeded(97, &[2]), ONE)).await;

    // Another client's insert stays queued in ClickHouse for a minute.
    admin
        .select(&format!(
            "INSERT INTO {db}.observation_events (BatchSeed) SETTINGS async_insert = 1, \
             wait_for_async_insert = 0, async_insert_use_adaptive_busy_timeout = 0, \
             async_insert_busy_timeout_max_ms = 60000, async_insert_busy_timeout_min_ms = 60000 \
             VALUES (unhex(repeat('ee', 16)))"
        ))
        .await
        .unwrap();
    let queued = || async {
        admin
            .select(&format!(
                "SELECT count() FROM system.asynchronous_inserts WHERE database = '{db}'"
            ))
            .await
            .unwrap()
    };
    assert_eq!(queued().await.trim(), "1");

    // Position 2 of a three-row batch is stored; another writer was done with it, so A repairs it.
    let partial = seeded(95, &[10, 11, 12]);
    let last_row = checked_with(&partial, ONE)
        .missing_event_rows(&[0, 1].into_iter().collect())
        .unwrap();
    admin
        .insert_held("observation_events", &EVENT_COLUMNS, last_row.into())
        .await
        .unwrap();
    shared.done.lock().unwrap().insert([95; 16]);
    relay.arm(1);
    let repair = tokio::spawn(store_typed(a.clone(), partial.clone(), ONE));
    until(|| relay.holding() == 1).await;
    assert_eq!(
        stored_rows(&admin, 95).await,
        once_each(3),
        "ClickHouse stored A's rows"
    );
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());

    let resend = tokio::spawn(store_typed(b.clone(), partial, ONE));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        shared.writing.lock().unwrap().contains(&[95; 16]),
        "A holds the seed while its accepted insert has no answer"
    );
    assert!(!resend.is_finished(), "B is not acknowledged meanwhile");
    relay.release(false);
    within(resend).await.unwrap();
    assert_eq!(stored_rows(&admin, 95).await, once_each(3));
    assert_eq!(
        queued().await.trim(),
        "1",
        "the other client's insert is still queued"
    );
    assert!(shared.writing.lock().unwrap().is_empty());
    for writer in [&a, &b] {
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    }
    writeln!(
        std::io::stdout().lock(),
        "cancelled shared repair: positions once each, other insert still queued"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A writer without shared seeds and with one insert permit, taken by an insert whose answer is
/// held. Its repair of a batch too wide for one insert is cancelled while the first insert waits for
/// the permit, and the batch comes again once a later definition makes another of its rows
/// acceptable: positions {0, 2..=100} wait to be sent, and the resend would build {0, 1, 2..=100}.
/// The resend waits for the cancelled attempt, so no position is stored twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_cancelled_repair_without_sharing_keeps_its_claim_until_its_attempt_ends_in_clickhouse() {
    let direct = store_settings("cancelled_local");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const BYTES: usize = 64 << 20;
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                endpoint,
                ..direct.clone()
            },
            1,
            BYTES,
        )
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    // The catalogs hold both definitions, so the repair's only wait is for the insert permit.
    within(store_typed(
        writer.clone(),
        with_a_later_definition(99),
        &[ONE_INT, UNPUBLISHED],
    ))
    .await;

    relay.arm(1);
    let occupying = tokio::spawn(store_typed(writer.clone(), seeded(100, &[2]), &[ONE_INT]));
    until(|| relay.holding() == 1).await;
    let batch = with_a_later_definition(98);
    let repair = tokio::spawn(store_typed(writer.clone(), batch.clone(), &[ONE_INT]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());
    let resend = tokio::spawn(store_typed(writer.clone(), batch, &[ONE_INT, UNPUBLISHED]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    relay.release(true);
    within(occupying).await.unwrap();
    within(resend).await.unwrap();
    assert_eq!(stored_rows(&admin, 98).await, once_each(102));
    drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    writeln!(
        std::io::stdout().lock(),
        "cancelled local repair: positions once each"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Another client's insert stays queued in ClickHouse for a minute when a writer sharing seeds
/// starts: the hooked writer stores its first batch at once, while a writer without a hook waits
/// for the table to go idle and writes nothing meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_cold_shared_writer_starts_while_another_insert_is_queued_in_clickhouse() {
    let settings = store_settings("cold_shared");
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = settings.database.clone();
    observation_tables(&admin).await;
    admin
        .select(&format!(
            "INSERT INTO {db}.observation_events (BatchSeed) SETTINGS async_insert = 1, \
             wait_for_async_insert = 0, async_insert_use_adaptive_busy_timeout = 0, \
             async_insert_busy_timeout_max_ms = 60000, async_insert_busy_timeout_min_ms = 60000 \
             VALUES (unhex(repeat('ee', 16)))"
        ))
        .await
        .unwrap();
    let queued = || async {
        admin
            .select(&format!(
                "SELECT count() FROM system.asynchronous_inserts \
                 WHERE database = '{db}' AND table = 'observation_events'"
            ))
            .await
            .unwrap()
    };
    assert_eq!(queued().await.trim(), "1");
    let writer = |shared: Option<Arc<MemorySeeds>>| {
        let clickhouse = ClickHouse::with_inserts(settings.clone(), 8)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)));
        Arc::new(TypedWriter {
            clickhouse: match shared {
                Some(shared) => clickhouse.sharing(shared),
                None => clickhouse,
            },
            catalogs: CatalogCache::default(),
        })
    };
    let shared = Arc::new(MemorySeeds::default());
    let started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(10),
        store_typed(
            writer(Some(shared.clone())),
            seeded(91, &[1, 2, 3]),
            &[ONE_INT],
        ),
    )
    .await
    .expect("the writer sharing seeds is not held by the queued insert");
    let took = started.elapsed();
    assert_eq!(stored_rows(&admin, 91).await, once_each(3));
    assert_eq!(
        queued().await.trim(),
        "1",
        "the other insert is still queued"
    );
    assert!(shared.writing.lock().unwrap().is_empty());

    let alone = tokio::spawn(store_typed(writer(None), seeded(92, &[4]), &[ONE_INT]));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !alone.is_finished(),
        "a writer without a hook waits for the table to go idle"
    );
    assert_eq!(stored_rows(&admin, 92).await, "");
    assert_eq!(queued().await.trim(), "1");
    alone.abort();
    writeln!(
        std::io::stdout().lock(),
        "cold shared writer: stored 3 positions once each in {} ms with another insert queued; \
         a writer without a hook wrote nothing in 2 s",
        took.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A batch over 101 days takes its seed alone. The hook first fails, then grants the seed in an
/// answer for two seeds, then answers for none, then grants it: ClickHouse gets no events query
/// between the asks, the first after the usable grant reads stored positions, every grant is given
/// back, and each position is stored once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_seed_taken_alone_after_failed_and_miscounted_answers_is_stored_once_in_clickhouse() {
    let settings = store_settings("taken_alone");
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = settings.database.clone();
    observation_tables(&admin).await;
    let shared = Arc::new(MemorySeeds::default());
    shared.failing.store(1, Ordering::SeqCst);
    *shared.miscounting.lock().unwrap() = vec![1, -1];
    *shared.probe.lock().unwrap() = Some(Box::new(|| {
        usize::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros(),
        )
        .unwrap()
    }));
    const BYTES: usize = 64 << 20;
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings.clone(), 8, BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared.clone()),
        catalogs: CatalogCache::default(),
    });
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    within(store_typed(
        writer.clone(),
        with_a_later_definition(90),
        BOTH,
    ))
    .await;
    assert_eq!(shared.asked.load(Ordering::SeqCst), 4);
    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "every grant is given back"
    );
    assert_eq!(stored_rows(&admin, 90).await, once_each(102));
    within(store_typed(
        writer.clone(),
        with_a_later_definition(90),
        BOTH,
    ))
    .await;
    assert_eq!(
        shared.asked.load(Ordering::SeqCst),
        4,
        "a resend asks nothing"
    );
    assert_eq!(stored_rows(&admin, 90).await, once_each(102));
    drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());

    let asks = shared.probed.lock().unwrap().clone();
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let log = admin
        .select(&format!(
            "SELECT toUnixTimestamp64Micro(query_start_time_microseconds), \
             replaceRegexpAll(substring(query, 1, 40), '\\s+', ' ') \
             FROM system.query_log WHERE type = 'QueryFinish' \
             AND query NOT LIKE '%query_log%' AND event_time_microseconds >= now64(6) - 120 \
             AND query LIKE '%{db}%observation_events%' \
             ORDER BY query_start_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap();
    let queries: Vec<(usize, &str)> = log
        .lines()
        .map(|line| {
            let (at, text) = line.split_once('\t').unwrap();
            (at.parse().unwrap(), text)
        })
        .collect();
    let (first, last) = (asks[0], asks[3]);
    assert!(
        queries.iter().all(|(at, _)| *at < first || *at > last),
        "no events query between the first ask and the usable grant: {asks:?}\n{log}"
    );
    let after: Vec<&str> = queries
        .iter()
        .filter(|(at, _)| *at > last)
        .map(|(_, text)| *text)
        .collect();
    assert!(
        after[0].contains("Position"),
        "the usable grant is followed first by the read of stored positions: {after:?}"
    );
    let inserts = after
        .iter()
        .filter(|text| text.starts_with("INSERT INTO `"))
        .count();
    assert_eq!(
        inserts, 2,
        "two inserts, and none for the resend: {after:?}"
    );
    writeln!(
        std::io::stdout().lock(),
        "seed taken alone: asks at {asks:?} us; events queries after the usable grant: {after:?}; \
         102 positions once each, no seed held, byte bound free"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Microseconds since the Unix epoch, as `system.query_log` records them.
fn now_micros() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros(),
    )
    .unwrap()
}

/// The queries on the events table that name `seed`, and every events insert a writer sent, with
/// when each started, since `since` (microseconds since the Unix epoch).
async fn events_queries(admin: &ClickHouse, seed: u8, since: u64) -> Vec<(u64, String)> {
    let db = admin.database();
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    admin
        .select(&format!(
            "SELECT toUnixTimestamp64Micro(query_start_time_microseconds), \
             replaceRegexpAll(substring(query, 1, 40), '\\s+', ' ') \
             FROM system.query_log WHERE type = 'QueryFinish' \
             AND query NOT LIKE '%query_log%' AND event_time_microseconds >= now64(6) - 300 \
             AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} \
             AND ((query LIKE 'SELECT DISTINCT Position%' AND query LIKE '%{seed:02x}{seed:02x}%') \
                  OR query LIKE 'INSERT INTO `{db}`.`observation_events`%') \
             ORDER BY query_start_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap()
        .lines()
        .map(|line| {
            let (at, text) = line.split_once('\t').unwrap();
            (at.parse().unwrap(), text.to_string())
        })
        .collect()
}

/// Writer A's repair of a batch over 101 record days commits its first insert (positions 0 to
/// 100) and its second is held before it reaches ClickHouse; then A stops, keeping its grant while
/// that insert can still commit. Writer B starts cold, after A stopped, and gets the same batch. It
/// reads no position, inserts nothing and is not acknowledged while A's insert can commit; once
/// that insert commits late or is dropped, B writes only what is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_cold_shared_writer_waits_for_a_stopped_writers_insert_then_repairs_only_the_gap() {
    let direct = store_settings("cold_handover");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    // A request lost without an answer holds its seed until its deadline, the insert timeout.
    const TIMEOUT: Duration = Duration::from_secs(5);
    let relayed = Settings {
        endpoint,
        timeout: TIMEOUT,
        ..direct.clone()
    };
    const BYTES: usize = 64 << 20;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(relayed.clone(), 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let positions = |seed: u8| {
        let admin = admin.clone();
        async move {
            admin
                .select(&format!(
                    "SELECT count(), uniqExact(Position) FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) FORMAT TSV",
                    db = admin.database()
                ))
                .await
                .unwrap()
                .trim()
                .to_string()
        }
    };
    let mut report = String::new();
    for (seed, commits) in [(88u8, true), (89, false)] {
        let a = writer();
        within(store_typed(
            a.clone(),
            with_a_later_definition(seed + 20),
            BOTH,
        ))
        .await;
        shared.done.lock().unwrap().insert([seed; 16]);
        relay.hold_requests(1, 1);
        let batch = with_a_later_definition(seed);
        let repair = tokio::spawn(store_typed(a.clone(), batch.clone(), BOTH));
        until(|| relay.holding() == 1).await;
        assert_eq!(
            positions(seed).await,
            "101\t101",
            "A's first insert is visible"
        );
        repair.abort();
        assert!(repair.await.unwrap_err().is_cancelled());
        drop(a);
        let stopped = now_micros();

        shared.probed.lock().unwrap().clear();
        shared.timing();
        let b = writer();
        let resend = tokio::spawn(store_typed(b.clone(), batch, BOTH));
        // B first writes its catalog rows, within ClickHouse's 3 s flush window.
        until(|| shared.probed.lock().unwrap().len() >= 2).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            shared.writing.lock().unwrap().contains(&[seed; 16]),
            "A's grant is kept"
        );
        assert!(
            !resend.is_finished(),
            "B is not acknowledged while A's insert can commit"
        );
        let asked = shared.probed.lock().unwrap().len();
        assert!(asked >= 2, "B asks and is told to wait: {asked}");
        assert_eq!(positions(seed).await, "101\t101");
        let released = now_micros();
        relay.release(commits);
        within(resend).await.unwrap();
        let acknowledged = now_micros();
        let bound = u64::try_from((TIMEOUT + Duration::from_secs(5)).as_micros()).unwrap();
        assert!(
            acknowledged - released < bound,
            "B finishes within the insert timeout and 5 s of A's insert ending"
        );
        assert_eq!(positions(seed).await, "102\t102", "every position once");
        assert!(shared.writing.lock().unwrap().is_empty());
        drop(within(b.clickhouse.reserve(BYTES)).await.unwrap());
        let queries = events_queries(&admin, seed, stopped).await;
        assert!(
            queries.iter().all(|(at, _)| *at >= released),
            "no position read and no insert while A's insert could commit: {queries:?}"
        );
        let inserts = queries
            .iter()
            .filter(|(_, text)| text.starts_with("INSERT"))
            .count();
        assert_eq!(
            inserts, 1,
            "A's late insert, or B's repair of position 101 alone: {queries:?}"
        );
        report.push_str(&format!(
            "\n{}: A stopped at {stopped}; B asked {asked} times, unacknowledged; \
             A's insert ended at {released}; B acknowledged at {acknowledged} ({} ms later); \
             events queries since A stopped: {queries:?}",
            if commits {
                "late commit"
            } else {
                "dropped insert"
            },
            (acknowledged - released) / 1_000
        ));
    }
    writeln!(
        std::io::stdout().lock(),
        "cold handover: 102 rows = 102 positions for each seed, no seed held, byte bound free{report}"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A batch over 101 record days takes its seed alone while the hook holds each reply for 1 s. The
/// caller is cancelled first while another writer holds the seed, then while the hook has granted
/// the seed but not replied. The other writer's hold stays, the hook gives back only the grant of
/// the cancelled call, and nothing reaches the events table; the resend writes only the missing
/// positions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_seed_taken_alone_and_cancelled_while_the_hook_replies_is_stored_once_in_clickhouse() {
    use struct_observations::typed::EVENT_COLUMNS;

    let settings = store_settings("taken_cancelled");
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = settings.database.clone();
    observation_tables(&admin).await;
    const BYTES: usize = 64 << 20;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings.clone(), 8, BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared.clone()),
        catalogs: CatalogCache::default(),
    });
    // Another writer holds the seed and has stored positions 0 and 1.
    let batch = with_a_later_definition(86);
    let first_day = checked_with(&batch, BOTH)
        .missing_event_rows(&(2..=101).collect())
        .unwrap();
    admin
        .insert_held("observation_events", &EVENT_COLUMNS, first_day.into())
        .await
        .unwrap();
    assert_eq!(stored_rows(&admin, 86).await, once_each(2));
    shared.writing.lock().unwrap().insert([86; 16]);
    *shared.replying.lock().unwrap() = Some(Duration::from_secs(1));
    shared.timing();
    let start = now_micros();

    // Cancelled while the hook replies that the other writer holds the seed.
    let asking = tokio::spawn(store_typed(writer.clone(), batch.clone(), BOTH));
    until(|| shared.asked.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    asking.abort();
    assert!(asking.await.unwrap_err().is_cancelled());
    assert!(
        shared.writing.lock().unwrap().contains(&[86; 16]),
        "the other writer's hold stays"
    );
    assert_eq!(shared.cleaned.load(Ordering::SeqCst), 0);
    assert_eq!(shared.done_calls.load(Ordering::SeqCst), 0);

    // The other writer is done. Cancelled while the hook has granted the seed but not replied.
    shared.done([86; 16]);
    let granted = tokio::spawn(store_typed(writer.clone(), batch.clone(), BOTH));
    until(|| shared.writing.lock().unwrap().contains(&[86; 16])).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    granted.abort();
    assert!(granted.await.unwrap_err().is_cancelled());
    assert!(
        shared.writing.lock().unwrap().is_empty(),
        "the hook gives back the cancelled call's own grant"
    );
    assert_eq!(shared.cleaned.load(Ordering::SeqCst), 1);
    assert_eq!(
        shared.done_calls.load(Ordering::SeqCst),
        1,
        "only the other writer's done"
    );
    let cancelled = now_micros();
    assert!(
        events_queries(&admin, 86, start).await.is_empty(),
        "no position read and no insert before a usable grant"
    );
    assert_eq!(stored_rows(&admin, 86).await, once_each(2));

    *shared.replying.lock().unwrap() = None;
    within(store_typed(writer.clone(), batch, BOTH)).await;
    assert_eq!(stored_rows(&admin, 86).await, once_each(102));
    assert!(shared.writing.lock().unwrap().is_empty());
    drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    let queries = events_queries(&admin, 86, start).await;
    assert!(queries.iter().all(|(at, _)| *at > cancelled));
    assert!(queries[0].1.contains("Position"), "{queries:?}");
    let asks = shared.probed.lock().unwrap().clone();
    writeln!(
        std::io::stdout().lock(),
        "seed taken alone, cancelled while the hook replied: asks at {asks:?} us; \
         cancelled by {cancelled}; the other writer's hold kept, the cancelled call's grant given \
         back by the hook (1), done called once (the other writer); events queries: {queries:?}; \
         102 positions once each, byte bound free"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Writer A runs on a runtime of its own. Its repair of a batch over 101 record days commits its
/// first insert (positions 0 to 100), and its second is held before it reaches ClickHouse; a
/// grouped batch of A's has its seed granted and waits for A's one insert slot. A's runtime then
/// shuts down. The seed whose insert may still commit is not given back; the grouped batch's unused
/// grant is. Writer B gets the repaired batch: it is told to wait and does no events work while A's
/// insert can commit. Once that insert commits late and the provider expires A's hold, B finds every
/// position stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_writer_whose_runtime_stops_mid_insert_keeps_that_seed_held_in_clickhouse() {
    let direct = store_settings("runtime_stops");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        ..direct.clone()
    };
    const BYTES: usize = 64 << 20;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = |inserts: usize| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(relayed.clone(), inserts, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let positions = || {
        let admin = admin.clone();
        async move {
            admin
                .select(&format!(
                    "SELECT count(), uniqExact(Position) FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('57', 16)) FORMAT TSV",
                    db = admin.database()
                ))
                .await
                .unwrap()
                .trim()
                .to_string()
        }
    };
    let b = writer(64);
    within(store_typed(b.clone(), with_a_later_definition(77), BOTH)).await;

    let a_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let a = writer(1);
    within(a_runtime.spawn(store_typed(a.clone(), with_a_later_definition(78), BOTH)))
        .await
        .unwrap();
    within(a_runtime.spawn(store_typed(a.clone(), seeded(79, &[1]), &[ONE_INT])))
        .await
        .unwrap();
    // Another writer was done with seed 0x57, so A repairs it.
    shared.done.lock().unwrap().insert([0x57; 16]);
    relay.hold_requests(1, 1);
    let batch = with_a_later_definition(0x57);
    a_runtime.spawn(store_typed(a.clone(), batch.clone(), BOTH));
    until(|| relay.holding() == 1).await;
    assert_eq!(positions().await, "101\t101", "A's first insert is visible");
    // A grouped batch is granted its seed, then waits for the slot A's held insert has.
    a_runtime.spawn(store_typed(a.clone(), seeded(80, &[2]), &[ONE_INT]));
    until(|| shared.writing.lock().unwrap().contains(&[80; 16])).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let released_before = shared.released.lock().unwrap().len();
    drop(a);
    a_runtime.shutdown_background();
    let stopped = now_micros();
    until(|| shared.released.lock().unwrap().contains(&[80; 16])).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let released: Vec<[u8; 16]> = shared.released.lock().unwrap()[released_before..].to_vec();
    assert_eq!(
        released,
        [[80; 16]],
        "the unused grant is given back, the seed whose insert may commit is not"
    );
    assert!(shared.writing.lock().unwrap().contains(&[0x57; 16]));

    shared.timing();
    let asked = shared.asked.load(Ordering::SeqCst);
    let resend = tokio::spawn(store_typed(b.clone(), batch, BOTH));
    until(|| shared.asked.load(Ordering::SeqCst) >= asked + 3).await;
    assert!(
        !resend.is_finished(),
        "B is not acknowledged while A's insert can commit"
    );
    assert_eq!(positions().await, "101\t101");
    let late = now_micros();
    relay.release(true);
    for _ in 0..100 {
        if positions().await == "102\t102" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        positions().await,
        "102\t102",
        "A's held insert commits late"
    );
    assert!(!resend.is_finished());
    let expired = now_micros();
    shared.expire([0x57; 16]);
    within(resend).await.unwrap();
    let acknowledged = now_micros();
    assert_eq!(positions().await, "102\t102", "every position once");
    assert!(shared.writing.lock().unwrap().is_empty());
    drop(within(b.clickhouse.reserve(BYTES)).await.unwrap());
    let queries = events_queries(&admin, 0x57, stopped).await;
    assert!(
        queries
            .iter()
            .all(|(at, text)| *at >= expired || (*at >= late && text.starts_with("INSERT"))),
        "no events work from B while A's insert could commit: {queries:?}"
    );
    let asks = shared.probed.lock().unwrap().len();
    writeln!(
        std::io::stdout().lock(),
        "runtime stops mid-insert: released on shutdown {released:?} (the unused grant only); \
         A's runtime stopped at {stopped}; B asked {asks} times, unacknowledged; A's held insert \
         sent on at {late}; hold expired at {expired}; B acknowledged at {acknowledged}; \
         events queries since the stop: {queries:?}; 102 rows = 102 positions, no seed held, \
         B's byte bound free"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Writer A's repair of a batch over 101 record days is held on its way to ClickHouse past A's
/// 2 s insert timeout, and A's caller is cancelled with A's runtime still running. A's attempt
/// waits until ClickHouse's clock passes its deadline, then gives the seed back; B repairs the
/// batch. A's request is then forwarded: ClickHouse refuses it, as it starts after its deadline,
/// and every position is stored once. A control: an insert ClickHouse rejects outright gives its
/// seed back at once, without waiting for the deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_request_held_past_its_deadline_is_refused_when_it_reaches_clickhouse() {
    use struct_observations::typed::EVENT_COLUMNS;

    let direct = store_settings("past_deadline");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const TIMEOUT: Duration = Duration::from_secs(2);
    const BYTES: usize = 64 << 20;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = |settings: Settings| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings, 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let a = writer(Settings {
        endpoint,
        timeout: TIMEOUT,
        ..direct.clone()
    });
    let b = writer(direct.clone());
    within(store_typed(a.clone(), with_a_later_definition(74), BOTH)).await;
    within(store_typed(b.clone(), with_a_later_definition(75), BOTH)).await;
    let positions = |seed: u8| {
        let admin = admin.clone();
        async move {
            admin
                .select(&format!(
                    "SELECT count(), uniqExact(Position) FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) FORMAT TSV",
                    db = admin.database()
                ))
                .await
                .unwrap()
                .trim()
                .to_string()
        }
    };

    // Positions 0 and 1 are stored, so A's first repair insert holds positions 2 to 100.
    let batch = with_a_later_definition(76);
    let store_all_but = |kept: std::collections::HashSet<u16>| {
        let rows = checked_with(&batch, BOTH)
            .missing_event_rows(&(0..=101).filter(|p| !kept.contains(p)).collect())
            .unwrap();
        let admin = admin.clone();
        async move {
            admin
                .insert_direct("observation_events", &EVENT_COLUMNS, false, rows.into())
                .await
                .unwrap()
        }
    };
    store_all_but([0, 1].into_iter().collect()).await;
    shared.done.lock().unwrap().insert([76; 16]);
    relay.hold_requests(0, 1);
    let repair = tokio::spawn(store_typed(a.clone(), batch.clone(), BOTH));
    until(|| relay.holding() == 1).await;
    let held = now_micros();
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());
    // Position 2 is stored meanwhile, so B's repair body differs from A's and block
    // deduplication cannot drop A's request if it commits.
    store_all_but([2].into_iter().collect()).await;
    let resend = tokio::spawn(store_typed(b.clone(), batch, BOTH));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        shared.writing.lock().unwrap().contains(&[76; 16]),
        "A holds the seed before its deadline"
    );
    assert!(!resend.is_finished());
    within(resend).await.unwrap();
    let acknowledged = now_micros();
    assert_eq!(positions(76).await, "102\t102", "B repaired the batch");
    let forwarded = now_micros();
    relay.release(true);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(
        positions(76).await,
        "102\t102",
        "A's late request stores nothing"
    );
    let mut refused = String::new();
    for _ in 0..50 {
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        refused = admin
            .select(&format!(
                "SELECT query_id, type, toUnixTimestamp64Micro(query_start_time_microseconds), \
                 exception_code FROM system.query_log \
                 WHERE type != 'QueryStart' AND query_id LIKE 'struct-observations-%' \
                 AND position(exception, 'started after its deadline') > 0 \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {forwarded} \
                 AND position(query, '{db}') > 0 FORMAT TSV"
            ))
            .await
            .unwrap();
        if !refused.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        refused.lines().count(),
        1,
        "ClickHouse refused A's request: {refused}"
    );
    assert_eq!(positions(76).await, "102\t102");

    // Control: an outright rejection gives the seed back without waiting for the deadline.
    admin
        .select(&format!(
            "ALTER TABLE {db}.observation_events ADD CONSTRAINT no_seed_73 \
             CHECK BatchSeed != unhex(repeat('49', 16))"
        ))
        .await
        .unwrap();
    shared.done.lock().unwrap().insert([73; 16]);
    let rejected = with_a_later_definition(73);
    let released_before = shared.released.lock().unwrap().len();
    let refusing = tokio::spawn(store_typed(a.clone(), rejected.clone(), BOTH));
    let since = now_micros();
    let mut answered = 0;
    for _ in 0..100 {
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        let text = admin
            .select(&format!(
                "SELECT count() FROM system.query_log WHERE type = 'ExceptionWhileProcessing' \
                 AND query_id LIKE 'struct-observations-%' AND has(databases, '{db}') \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since}"
            ))
            .await
            .unwrap();
        answered = text.trim().parse().unwrap();
        if answered > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(answered > 0, "ClickHouse rejected the insert");
    refusing.abort();
    assert!(refusing.await.unwrap_err().is_cancelled());
    let cancelled = Instant::now();
    until(|| shared.released.lock().unwrap()[released_before..].contains(&[73; 16])).await;
    let gave_back = cancelled.elapsed();
    assert!(
        gave_back < TIMEOUT,
        "given back without waiting for the deadline: {gave_back:?}"
    );
    assert_eq!(positions(73).await, "0\t0");
    admin
        .select(&format!(
            "ALTER TABLE {db}.observation_events DROP CONSTRAINT no_seed_73"
        ))
        .await
        .unwrap();
    within(store_typed(b.clone(), rejected, BOTH)).await;
    assert_eq!(positions(73).await, "102\t102");
    assert!(shared.writing.lock().unwrap().is_empty());
    for writer in [&a, &b] {
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    }
    writeln!(
        std::io::stdout().lock(),
        "held past its deadline: A's request held at {held}; B acknowledged at {acknowledged} \
         ({} ms later) with 102 = 102 positions; A's request forwarded at {forwarded} and refused: \
         {}; still 102 = 102. Outright rejection: seed given back {} ms after the cancel, then \
         102 = 102 positions; no seed held, byte bounds free",
        (acknowledged - held) / 1_000,
        refused.trim(),
        gave_back.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A writer configured with a 60 s insert timeout still gives each events attempt a deadline 30 s
/// after its sending (`MAX_ATTEMPT_DEADLINE`), with no test cap. A relay holds a grouped `Native`
/// insert, then a RowBinary repair, before ClickHouse for 35 s while the writer's HTTP request stays
/// open, then sends each on: ClickHouse refuses it with code 395 and stores no row from it, and the
/// writer's retry stores each position once. A control starts its query at once and holds the
/// rest of its body until 40 s after the sending, past the cap and inside the timeout: it commits
/// once, as the cap limits when a query starts, not how long it runs. Its body receives a byte every
/// 10 s meanwhile, as ClickHouse ends a request whose body pauses for 30 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_sixty_second_timeout_still_refuses_an_attempt_that_starts_thirty_seconds_after_its_sending(
) {
    use struct_observations::clickhouse::MAX_ATTEMPT_DEADLINE;
    use struct_observations::typed::EVENT_COLUMNS;

    let direct = store_settings("sixty_seconds");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let a = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                endpoint,
                timeout: Duration::from_secs(60),
                ..direct.clone()
            },
            64,
            LEASED_BYTES,
        )
        .unwrap()
        .combining(waiting(Duration::from_millis(20)))
        .sharing(shared.clone()),
        catalogs: CatalogCache::default(),
    });
    within(store_typed(a.clone(), seeded(129, &[1]), &[ONE_INT])).await;
    let refusals = |since: u64| {
        let admin = admin.clone();
        let db = db.clone();
        async move {
            let mut text = String::new();
            for _ in 0..50 {
                admin.select("SYSTEM FLUSH LOGS").await.unwrap();
                text = admin
                    .select(&format!(
                        "SELECT query_id, exception_code, written_rows FROM system.query_log \
                         WHERE type != 'QueryStart' AND query_id LIKE 'struct-observations-%' \
                         AND position(exception, 'started after its deadline') > 0 \
                         AND toUnixTimestamp64Milli(query_start_time_microseconds) >= {since} \
                         AND position(query, '{db}') > 0 FORMAT TSV"
                    ))
                    .await
                    .unwrap();
                if !text.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            text
        }
    };
    let mut lines = Vec::new();

    // Each held attempt: its deadline lies 30 s after its sending, ClickHouse refuses it when
    // it arrives 35 s after, and the writer's retry stores the batch.
    let refused_after_35_s = |format: &'static str, store: JoinHandle<()>| {
        let relay = relay.clone();
        let admin = admin.clone();
        async move {
            until(|| relay.holding() == 1).await;
            let held = Instant::now();
            let sent = server_millis(&admin).await;
            let target = relay.held_targets.lock().unwrap().last().unwrap().clone();
            assert!(target.contains(format), "{target}");
            let deadline = deadline_in(&target);
            let after = deadline.saturating_sub(sent);
            assert!(
                (MAX_ATTEMPT_DEADLINE.as_millis() as u64 - 1_000
                    ..=MAX_ATTEMPT_DEADLINE.as_millis() as u64)
                    .contains(&after),
                "deadline {after} ms after the sending"
            );
            tokio::time::sleep_until((held + Duration::from_secs(35)).into()).await;
            assert!(
                !store.is_finished(),
                "the writer still waits for its answer"
            );
            let forwarded = server_millis(&admin).await;
            relay.release(true);
            within_long(store).await.unwrap();
            let refused = refusals(forwarded).await;
            let rows: Vec<Vec<&str>> = refused
                .lines()
                .map(|line| line.split('\t').collect())
                .collect();
            assert_eq!(
                rows.len(),
                1,
                "ClickHouse refused the held attempt: {refused}"
            );
            assert_eq!(rows[0][1], "395", "{refused}");
            assert_eq!(
                rows[0][2], "0",
                "the refused attempt wrote no row: {refused}"
            );
            format!(
                "{format}: deadline {after} ms after the sending, forwarded {} ms after, refused \
                 ({}, code 395, 0 rows written)",
                forwarded - sent,
                rows[0][0]
            )
        }
    };

    // A grouped Native insert.
    relay.hold_requests(0, 1);
    let store = tokio::spawn(store_typed(a.clone(), seeded(130, &[1, 2, 3]), &[ONE_INT]));
    lines.push(refused_after_35_s("FORMAT Native&", store).await);
    assert_eq!(stored_rows(&admin, 130).await, once_each(3));

    // A RowBinary repair: positions 0 and 1 are stored, so the repair holds positions 2 to 100.
    let batch = with_a_later_definition(131);
    let rows = checked_with(&batch, BOTH)
        .missing_event_rows(&(2..=101).collect())
        .unwrap();
    admin
        .insert_direct("observation_events", &EVENT_COLUMNS, false, rows.into())
        .await
        .unwrap();
    shared.done.lock().unwrap().insert([131; 16]);
    relay.hold_requests(0, 1);
    let store = tokio::spawn(store_typed(a.clone(), batch, BOTH));
    lines.push(refused_after_35_s("FORMAT RowBinaryWithNamesAndTypes", store).await);
    assert_eq!(stored_rows(&admin, 131).await, once_each(102));

    // Control: the query starts at once and runs past the cap with half its body, which receives
    // a byte every 10 s.
    relay.hold_bodies_paced(0, 1, Duration::from_secs(10));
    let store = tokio::spawn(store_typed(a.clone(), seeded(132, &[1, 2, 3]), &[ONE_INT]));
    until(|| relay.holding() == 1).await;
    let held = Instant::now();
    let sent = server_millis(&admin).await;
    tokio::time::sleep_until((held + Duration::from_secs(40)).into()).await;
    assert!(!store.is_finished());
    relay.release(true);
    within_long(store).await.unwrap();
    assert_eq!(stored_rows(&admin, 132).await, once_each(3));
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let ran = admin
        .select(&format!(
            "SELECT type, query_duration_ms, written_rows FROM system.query_log \
             WHERE type != 'QueryStart' AND query_id LIKE 'struct-observations-%' \
             AND query_kind = 'Insert' AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 \
             AND position(query, 'FORMAT Native') > 0 \
             AND toUnixTimestamp64Milli(query_start_time_microseconds) >= {} FORMAT TSV",
            sent - 1_000
        ))
        .await
        .unwrap();
    let fields: Vec<&str> = ran.trim().split('\t').collect();
    assert_eq!(
        fields.len(),
        3,
        "one Native events insert since the control was sent: {ran}"
    );
    assert_eq!(fields[0], "QueryFinish", "{ran}");
    let duration: u64 = fields[1].parse().unwrap();
    assert!(
        duration > MAX_ATTEMPT_DEADLINE.as_millis() as u64,
        "the control ran past the cap: {ran}"
    );
    lines.push(format!(
        "control: started at once, ran {duration} ms with half its body, committed {} rows",
        fields[2]
    ));
    assert!(shared.writing.lock().unwrap().is_empty());
    all_free(&a).await;
    writeln!(
        std::io::stdout().lock(),
        "60 s timeout, 30 s cap: {}; 130 and 132 three positions once each, 131 102 once each; \
         no seed held, permits and bytes free",
        lines.join("; ")
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A proxy answers writer A's repair upload at once with `504 Gateway Timeout` while it keeps the
/// request, and A's caller is cancelled with A's runtime still running. The 504 names no
/// ClickHouse query, so A's attempt keeps its seed until ClickHouse's clock passes the deadline;
/// B, given the batch with a definition A lacked (so its body would differ from A's), waits. The proxy then sends A's request on
/// before the deadline and ClickHouse stores it; B then writes only what is missing, and every
/// position is stored once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_proxy_error_for_a_request_it_still_holds_keeps_the_seed_until_the_deadline() {
    let direct = store_settings("proxy_error");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const TIMEOUT: Duration = Duration::from_secs(2);
    const BYTES: usize = 64 << 20;
    const ONE: &[&str] = &[ONE_INT];
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = |settings: Settings| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings, 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let a = writer(Settings {
        endpoint,
        timeout: TIMEOUT,
        ..direct.clone()
    });
    let b = writer(direct.clone());
    within(store_typed(a.clone(), with_a_later_definition(74), BOTH)).await;
    within(store_typed(b.clone(), with_a_later_definition(75), BOTH)).await;

    // Another writer was done with seed 80, so A repairs it: without the later definition, its
    // first insert holds positions 0 and 2 to 100.
    let batch = with_a_later_definition(80);
    shared.done.lock().unwrap().insert([80; 16]);
    relay.hold_requests_answering_504(0, 1);
    let repair = tokio::spawn(store_typed(a.clone(), batch.clone(), ONE));
    until(|| relay.holding() == 1).await;
    let held = Instant::now();
    tokio::time::sleep(Duration::from_millis(100)).await;
    repair.abort();
    assert!(repair.await.unwrap_err().is_cancelled());
    let resend = tokio::spawn(store_typed(b.clone(), batch, BOTH));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        shared.writing.lock().unwrap().contains(&[80; 16]),
        "A keeps the seed after the proxy's 504"
    );
    assert!(!resend.is_finished(), "B waits for A's attempt");
    assert_eq!(stored_rows(&admin, 80).await, "", "B wrote nothing yet");
    let forwarded = held.elapsed();
    relay.release(true);
    within(resend).await.unwrap();
    let acknowledged = held.elapsed();
    assert!(
        acknowledged >= TIMEOUT,
        "B acknowledged {acknowledged:?} after the hold, before A's deadline"
    );
    assert_eq!(stored_rows(&admin, 80).await, once_each(102));
    assert!(shared.writing.lock().unwrap().is_empty());
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let a_insert = admin
        .select(&format!(
            "SELECT query_id, written_rows FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND query_id LIKE 'struct-observations-%' \
             AND has(databases, '{db}') AND written_rows = 100 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        a_insert.lines().count(),
        1,
        "A's request was stored: {a_insert}"
    );
    for writer in [&a, &b] {
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    }
    writeln!(
        std::io::stdout().lock(),
        "proxy error: A's request answered 504 and held; sent on {} ms after the hold and stored \
         ({}); B acknowledged {} ms after the hold, after A's deadline; 102 rows = 102 positions, \
         no seed held, byte bounds free",
        forwarded.as_millis(),
        a_insert.trim(),
        acknowledged.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// The deadline in an insert statement held by the relay: milliseconds since the Unix epoch.
fn deadline_in(statement: &str) -> u64 {
    let key = "now64(3)) > ";
    let rest = &statement[statement.find(key).expect(statement) + key.len()..];
    rest[..rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len())]
        .parse()
        .unwrap()
}

/// ClickHouse's clock: milliseconds since the Unix epoch.
async fn server_millis(admin: &ClickHouse) -> u64 {
    admin
        .select("SELECT toUnixTimestamp64Milli(now64(3))")
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Writers whose clocks are 3 s off ClickHouse's, with a 2 s insert timeout, for a grouped
/// (`Native`) batch and one written separately (RowBinary). With ClickHouse ahead, every attempt
/// starts past its deadline: ClickHouse refuses it with code 395 and stores no row. With the
/// writer ahead, a request held before ClickHouse makes the attempt wait until ClickHouse's clock
/// passes the deadline, 5 s after sending rather than 2 s; the seed is given back only after that,
/// and every position is stored once. Catalog rows are flushed within 200 ms: the fixed 3 s
/// window would outlast the 2 s timeout, so their inserts would be retried until one joined an
/// earlier buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_writer_clock_3_s_off_is_refused_or_waits_for_clickhouses_clock() {
    let direct = store_settings("skewed_clock");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const TIMEOUT: Duration = Duration::from_secs(2);
    const SKEW_MS: i64 = 3_000;
    const ONE: &[&str] = &[ONE_INT];
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = |endpoint: String, skew: i64| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_inserts(
                Settings {
                    endpoint,
                    timeout: TIMEOUT,
                    ..direct.clone()
                },
                64,
            )
            .unwrap()
            .skewing_deadlines(skew)
            .capping_deadlines(TEST_DEADLINES)
            .flushing(Flush::Adaptive {
                max_ms: 200,
                max_bytes: 64 << 20,
            })
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let (behind, ahead) = (
        writer(direct.endpoint.clone(), -SKEW_MS),
        writer(endpoint, SKEW_MS),
    );
    within(store_typed(
        ahead.clone(),
        with_a_later_definition(70),
        BOTH,
    ))
    .await;
    within(store_typed(ahead.clone(), seeded(71, &[1]), ONE)).await;

    // ClickHouse ahead: each attempt reaches it after its deadline.
    let since = now_micros();
    let grouped = tokio::spawn(store_typed(behind.clone(), seeded(90, &[1, 2]), ONE));
    let separate = tokio::spawn(store_typed(
        behind.clone(),
        with_a_later_definition(91),
        BOTH,
    ));
    let mut refused = String::new();
    for _ in 0..100 {
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        refused = admin
            .select(&format!(
                "SELECT if(position(query, 'FORMAT Native') > 0, 'Native', 'RowBinary') AS format, \
                 any(exception_code), count(), sum(written_rows), \
                 min(toInt64(toUnixTimestamp64Milli(query_start_time_microseconds)) - \
                 toInt64(extract(query, 'now64\\\\(3\\\\)\\\\) > ([0-9]+)'))), \
                 any(toUInt64(extract(query, 'now64\\\\(3\\\\)\\\\) > ([0-9]+)'))) \
                 FROM system.query_log WHERE type = 'ExceptionWhileProcessing' \
                 AND query_id LIKE 'struct-observations-%' AND has(databases, '{db}') \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} \
                 GROUP BY format ORDER BY format FORMAT TSV"
            ))
            .await
            .unwrap();
        if refused.lines().count() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    grouped.abort();
    separate.abort();
    let rows: Vec<Vec<&str>> = refused.lines().map(|l| l.split('\t').collect()).collect();
    assert_eq!(
        rows.iter().map(|row| row[0]).collect::<Vec<_>>(),
        ["Native", "RowBinary"],
        "both formats refused: {refused}"
    );
    for row in &rows {
        assert_eq!(row[1], "395", "{refused}");
        assert_eq!(row[3], "0", "a refused attempt writes no row: {refused}");
        let late: i64 = row[4].parse().unwrap();
        assert!(late > 0, "started after the deadline: {refused}");
    }
    for seed in [90, 91] {
        assert_eq!(stored_rows(&admin, seed).await, "", "seed {seed}");
    }

    // The writer ahead: a request held before ClickHouse waits for ClickHouse's clock.
    let mut waited = Vec::new();
    for (seed, batch, known, format) in [
        (92, seeded(92, &[1, 2]), ONE, "Native"),
        (93, with_a_later_definition(93), BOTH, "RowBinary"),
    ] {
        relay.hold_requests(0, 1);
        let since = now_micros();
        let store = tokio::spawn(store_typed(ahead.clone(), batch, known));
        until(|| relay.holding() == 1).await;
        let held = Instant::now();
        let target = relay.held_targets.lock().unwrap().last().unwrap().clone();
        assert!(target.contains(&format!("FORMAT {format}")), "{target}");
        let deadline = deadline_in(&target);
        let sent = server_millis(&admin).await;
        assert!(
            deadline > sent + 4_000,
            "the deadline is ClickHouse's now plus the timeout and the skew: {deadline} vs {sent}"
        );
        let given_back = loop {
            let released = shared.released.lock().unwrap().contains(&[seed; 16]);
            let now = server_millis(&admin).await;
            if released {
                assert!(
                    now > deadline,
                    "seed {seed} given back at {now}, before the deadline {deadline}"
                );
                break held.elapsed();
            }
            assert!(
                held.elapsed() < Duration::from_secs(20),
                "seed {seed} never given back"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        within(store).await.unwrap();
        relay.release(false);
        assert_eq!(
            stored_rows(&admin, seed).await,
            once_each(if format == "Native" { 2 } else { 102 })
        );
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        let starts = admin
            .select(&format!(
                "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) \
                 FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
                 AND written_rows > 0 AND query_id LIKE 'struct-observations-%' \
                 AND has(databases, '{db}') \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since}"
            ))
            .await
            .unwrap();
        let first: u64 = starts.trim().parse().unwrap();
        assert!(
            first > deadline,
            "no events insert started before the deadline: {first} vs {deadline}"
        );
        waited.push((
            format,
            deadline - sent,
            given_back.as_millis(),
            first - deadline,
        ));
    }
    assert!(shared
        .writing
        .lock()
        .unwrap()
        .iter()
        .all(|seed| seed[0] == 90 || seed[0] == 91));
    writeln!(
        std::io::stdout().lock(),
        "clock 3 s off, 2 s timeout. ClickHouse ahead (format, code, refusals, rows, ms past the \
         deadline at start, deadline): {refused}Writer ahead (format, deadline ms after \
         ClickHouse's clock at the hold, seed given back ms after the hold, retry started ms \
         after the deadline): {waited:?}"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Events inserts take 3 s in ClickHouse (a view on the table sleeps per block), past the writers'
/// 1 s answer timeout. Each attempt keeps its insert permit until ClickHouse has finished it, so a
/// writer with one permit never has two events inserts running in ClickHouse, nor a writer with 16
/// more than 16, across grouped (`Native`) batches and RowBinary repairs sent one after another
/// and all at once. Every position is stored once and the byte bounds are free afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_timed_out_insert_keeps_its_slot_until_clickhouse_finishes_it() {
    let direct = store_settings("slot_kept");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    const BYTES: usize = 64 << 20;
    const ONE: &[&str] = &[ONE_INT];
    let shared = Arc::new(MemorySeeds::default());
    // Catalog rows are buffered for ClickHouse's 3 s flush window, so each writer's catalogs are
    // warmed through a patient client first; its events inserts then answer within 1 s or time out.
    let writer = |permits: usize, seed: u8| {
        let shared = shared.clone();
        let direct = direct.clone();
        async move {
            let warm = Arc::new(TypedWriter {
                clickhouse: ClickHouse::with_bounds(direct.clone(), permits, BYTES).unwrap(),
                catalogs: CatalogCache::default(),
            });
            within(store_typed(warm.clone(), seeded(seed, &[1]), ONE)).await;
            let catalogs = Arc::try_unwrap(warm).ok().unwrap().catalogs;
            let writer = Arc::new(TypedWriter {
                clickhouse: ClickHouse::with_bounds(
                    Settings {
                        timeout: Duration::from_secs(1),
                        ..direct
                    },
                    permits,
                    BYTES,
                )
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared),
                catalogs,
            });
            within(store_typed(writer.clone(), seeded(seed + 1, &[1]), ONE)).await;
            writer
        }
    };
    let (one, sixteen) = (writer(1, 1).await, writer(16, 3).await);
    for statement in [
        format!("CREATE TABLE {db}.slow (BatchSeed FixedString(16)) ENGINE = Memory"),
        format!(
            "CREATE MATERIALIZED VIEW {db}.slow_view TO {db}.slow AS SELECT BatchSeed \
             FROM {db}.observation_events WHERE sleep(3) = 0"
        ),
    ] {
        admin.select(&statement).await.unwrap();
    }
    // The most events inserts ClickHouse is running at once for each writer, sampled.
    let running = |since: u64| {
        let (admin, db) = (admin.clone(), db.clone());
        async move {
            admin
                .select(&format!(
                    "SELECT count() FROM system.processes WHERE query_id LIKE \
                     'struct-observations-%' AND position(query, '`{db}`.`observation_events`') > 0 \
                     AND toUnixTimestamp64Micro(now64(6)) - elapsed * 1000000 >= {since}"
                ))
                .await
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap()
        }
    };
    let mut seen = Vec::new();
    for (writer, seeds, gap) in [
        (&one, 10..=13u8, Duration::from_millis(300)),
        (&sixteen, 20..=63u8, Duration::ZERO),
    ] {
        let since = now_micros();
        let mut stores = Vec::new();
        for seed in seeds.clone() {
            // Even seeds are new and grouped; odd ones another writer was done with, so they are
            // repaired, each in an insert of its own.
            if seed % 2 == 1 {
                shared.done.lock().unwrap().insert([seed; 16]);
            }
            stores.push(tokio::spawn(store_typed(
                writer.clone(),
                seeded(seed, &[1, 2, 3]),
                ONE,
            )));
            tokio::time::sleep(gap).await;
        }
        let mut most = 0;
        while !stores.iter().all(JoinHandle::is_finished) {
            most = most.max(running(since).await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for store in stores {
            store.await.unwrap();
        }
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        let log = admin
            .select(&format!(
                "SELECT toUnixTimestamp64Micro(query_start_time_microseconds), \
                 toUnixTimestamp64Micro(event_time_microseconds), query_duration_ms \
                 FROM system.query_log WHERE type != 'QueryStart' AND query_kind = 'Insert' \
                 AND query_id LIKE 'struct-observations-%' AND has(databases, '{db}') \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} FORMAT TSV"
            ))
            .await
            .unwrap();
        let mut edges: Vec<(u64, isize)> = Vec::new();
        let mut slow = 0;
        for line in log.lines() {
            let f: Vec<u64> = line.split('\t').map(|x| x.parse().unwrap()).collect();
            edges.extend([(f[0], 1), (f[1], -1)]);
            slow += usize::from(f[2] >= 3_000);
        }
        edges.sort();
        let (mut now, mut peak) = (0isize, 0usize);
        for (_, step) in edges {
            now += step;
            peak = peak.max(now.unsigned_abs());
        }
        let cap = if seeds.start() == &10 { 1 } else { 16 };
        assert!(slow > 0, "inserts outlived the 1 s timeout: {log}");
        assert!(most <= cap, "{most} running at once, cap {cap}");
        assert!(
            peak <= cap,
            "{peak} overlapping in query_log, cap {cap}:\n{log}"
        );
        for seed in seeds.clone() {
            assert_eq!(stored_rows(&admin, seed).await, once_each(3), "seed {seed}");
        }
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
        seen.push((cap, log.lines().count(), slow, most, peak));
    }
    assert!(shared.writing.lock().unwrap().is_empty());
    writeln!(
        std::io::stdout().lock(),
        "slot kept past a timed-out answer (cap, inserts, inserts over 3 s, most running sampled, \
         most overlapping in query_log): {seen:?}; every position once, byte bounds free"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A writer whose rows lead with a `DateTime64(9, 'UTC')` and an `Enum8` column, types that quote
/// their own parameters and have no `Native` conversion: a grouped batch goes as RowBinary and a
/// batch another writer was done with is repaired, both through the deadline's `input()`. Each is
/// acknowledged, its leading values stored unchanged and every position once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn leading_columns_with_quoted_types_pass_the_deadline_in_clickhouse() {
    use struct_observations::typed::{
        BINDINGS, BINDING_COLUMNS, ENCODINGS, ENCODING_COLUMNS, RESOURCES, RESOURCE_COLUMNS, SPANS,
        SPAN_COLUMNS,
    };

    const LEADING: &[(&str, &str)] = &[
        ("OwnerTime", "DateTime64(9, 'UTC')"),
        ("Kind", "Enum8('it\\'s' = 1, 'back\\\\slash' = 2)"),
    ];
    const BYTES: usize = 64 << 20;
    let settings = store_settings("quoted_types");
    let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
    let db = settings.database.clone();
    admin
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    for (table, columns) in [
        (SPANS, &SPAN_COLUMNS[..]),
        (ENCODINGS, &ENCODING_COLUMNS[..]),
        (BINDINGS, &BINDING_COLUMNS[..]),
        (RESOURCES, &RESOURCE_COLUMNS[..]),
    ] {
        let columns = LEADING
            .iter()
            .chain(columns)
            .map(|(name, ty)| format!("`{name}` {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        admin
            .select(&format!(
                "CREATE TABLE {db}.{table} ({columns}) ENGINE = MergeTree ORDER BY tuple()"
            ))
            .await
            .unwrap();
    }
    events_table(&admin, LEADING).await;
    let shared = Arc::new(MemorySeeds::default());
    let writer = TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings.clone(), 8, BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)))
            .sharing(shared.clone()),
        catalogs: CatalogCache::default(),
    };
    let definitions: HashMap<[u8; 32], Arc<Definition>> = [ONE_INT, UNPUBLISHED]
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    // 2026-01-02 03:04:05.123456789 UTC, and the enum's second value.
    const AT: i64 = 1_767_323_045_123_456_789;
    let mut values = AT.to_le_bytes().to_vec();
    values.push(2);
    let write = |batch: Vec<u8>| {
        let (writer, definitions, values) = (&writer, &definitions, values.clone());
        async move {
            let processed = process::process(
                &batch,
                Origin::default(),
                Prefix {
                    columns: LEADING,
                    values,
                },
                definitions,
                struct_observation_codec::MAX_OTLP_BYTES,
            );
            within(run::write_typed(writer, &processed, Instant::now())).await;
        }
    };
    let since = now_micros();
    write(seeded(60, &[1, 2, 3])).await;
    shared.done.lock().unwrap().insert([61; 16]);
    write(with_a_later_definition(61)).await;
    assert_eq!(stored_rows(&admin, 60).await, once_each(3));
    assert_eq!(stored_rows(&admin, 61).await, once_each(102));
    let leading = admin
        .select(&format!(
            "SELECT DISTINCT toString(OwnerTime), toString(Kind), \
             toUnixTimestamp64Nano(OwnerTime) FROM {db}.observation_events FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        leading,
        format!("2026-01-02 03:04:05.123456789\tback\\\\slash\t{AT}\n")
    );
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = admin
        .select(&format!(
            "SELECT type, position(query, 'FORMAT Native') > 0, position(query, 'input(') > 0, \
             written_rows FROM system.query_log WHERE type != 'QueryStart' \
             AND query_kind = 'Insert' AND query_id LIKE 'struct-observations-%' \
             AND has(databases, '{db}') \
             AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} \
             ORDER BY event_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        inserts, "QueryFinish\t0\t1\t3\nQueryFinish\t0\t1\t101\nQueryFinish\t0\t1\t1\n",
        "a grouped RowBinary insert and the repair's two, each through input()"
    );
    assert!(shared.writing.lock().unwrap().is_empty());
    drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    writeln!(
        std::io::stdout().lock(),
        "quoted leading types: inserts (type, Native, input(), rows):\n{inserts}leading values \
         stored: {leading}3 + 102 positions once each, no seed held, byte bound free"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// `sharing` refuses a client that does not combine, and a second provider on a clone of a client
/// that already shares, with the documented messages. The refused second provider never replaces
/// the first: a clone kept from before writes a batch once, asking only the first provider, which
/// gets its grant back once, soon after the acknowledgement, and the byte bound is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sharing_is_refused_without_combining_or_twice_and_keeps_the_first_provider() {
    let message = |payload: Box<dyn std::any::Any + Send>| {
        payload
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default()
    };
    let (stand, endpoint) = stand().await;
    const BYTES: usize = 1 << 20;
    let (first, second) = (
        Arc::new(MemorySeeds::default()),
        Arc::new(MemorySeeds::default()),
    );

    let plain = ClickHouse::with_inserts(settings(&endpoint), 8).unwrap();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        plain.sharing(first.clone())
    }));
    assert_eq!(
        message(refused.err().expect("refused without combining")),
        "sharing configures the combined writer: call combining first"
    );

    let client = ClickHouse::with_bounds(settings(&endpoint), 8, BYTES)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(5)));
    let kept = client.clone();
    let other = client.clone();
    drop(client.sharing(first.clone()));
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        other.sharing(second.clone())
    }));
    assert_eq!(
        message(refused.err().expect("refused a second provider")),
        "the combined writer already shares seeds"
    );

    let typed = TypedWriter {
        clickhouse: kept,
        catalogs: CatalogCache::default(),
    };
    let batch = seeded(7, &[1, 2]);
    within(run::write_typed(
        &typed,
        &checked_with(&batch, &[ONE_INT]),
        Instant::now(),
    ))
    .await;
    assert!(
        first.asked.load(Ordering::SeqCst) >= 1,
        "the first provider is asked"
    );
    assert_eq!(
        second.asked.load(Ordering::SeqCst),
        0,
        "the refused one never is"
    );
    assert_eq!(stand.inserts_into("observation_events").len(), 1);
    until(|| first.writing.lock().unwrap().is_empty()).await;
    drop(within(typed.clickhouse.reserve(BYTES)).await.unwrap());
    assert_eq!(*first.released.lock().unwrap(), vec![[7; 16]]);
}

/// A leading column named like a part of the insert statement, `Owner FORMAT Label` or
/// `Owner {deadline}`, each in a table of its own: a grouped batch goes as a `Native` block and a
/// batch over 101 days that another writer was done with is repaired in two RowBinary inserts,
/// all through the deadline's `input()`. Each is acknowledged, the column keeps its name and
/// values, every position is stored once and the byte bound is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn leading_columns_named_like_statement_parts_are_stored_in_clickhouse() {
    use struct_observations::typed::{
        rowbinary_string, BINDINGS, BINDING_COLUMNS, ENCODINGS, ENCODING_COLUMNS, RESOURCES,
        RESOURCE_COLUMNS, SPANS, SPAN_COLUMNS,
    };

    const FORMAT_NAME: &[(&str, &str)] = &[("Owner FORMAT Label", "LowCardinality(String)")];
    const DEADLINE_NAME: &[(&str, &str)] = &[("Owner {deadline}", "LowCardinality(String)")];
    const BYTES: usize = 64 << 20;
    let definitions: HashMap<[u8; 32], Arc<Definition>> = [ONE_INT, UNPUBLISHED]
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    let mut seen = Vec::new();
    for (name, leading) in [
        ("format_name", FORMAT_NAME),
        ("deadline_name", DEADLINE_NAME),
    ] {
        let settings = store_settings(name);
        let admin = ClickHouse::with_inserts(settings.clone(), 8).unwrap();
        let db = settings.database.clone();
        admin
            .select(&format!("CREATE DATABASE {db}"))
            .await
            .unwrap();
        for (table, columns) in [
            (SPANS, &SPAN_COLUMNS[..]),
            (ENCODINGS, &ENCODING_COLUMNS[..]),
            (BINDINGS, &BINDING_COLUMNS[..]),
            (RESOURCES, &RESOURCE_COLUMNS[..]),
        ] {
            let columns = leading
                .iter()
                .chain(columns)
                .map(|(name, ty)| format!("`{name}` {ty}"))
                .collect::<Vec<_>>()
                .join(", ");
            admin
                .select(&format!(
                    "CREATE TABLE {db}.{table} ({columns}) ENGINE = MergeTree ORDER BY tuple()"
                ))
                .await
                .unwrap();
        }
        let quoted: Vec<(String, &str)> = leading
            .iter()
            .map(|(name, ty)| (format!("`{name}`"), *ty))
            .collect();
        let quoted: Vec<(&str, &str)> = quoted.iter().map(|(n, t)| (n.as_str(), *t)).collect();
        events_table(&admin, &quoted).await;
        let shared = Arc::new(MemorySeeds::default());
        let writer = TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings.clone(), 8, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        };
        const VALUE: &str = "acme FORMAT Native {deadline}";
        let write = |batch: Vec<u8>| {
            let (writer, definitions) = (&writer, &definitions);
            async move {
                let processed = process::process(
                    &batch,
                    Origin::default(),
                    Prefix {
                        columns: leading,
                        values: rowbinary_string(VALUE),
                    },
                    definitions,
                    struct_observation_codec::MAX_OTLP_BYTES,
                );
                within(run::write_typed(writer, &processed, Instant::now())).await;
            }
        };
        let since = now_micros();
        write(seeded(60, &[1, 2, 3])).await;
        shared.done.lock().unwrap().insert([61; 16]);
        write(with_a_later_definition(61)).await;
        assert_eq!(stored_rows(&admin, 60).await, once_each(3));
        assert_eq!(stored_rows(&admin, 61).await, once_each(102));
        let column = leading[0].0;
        let stored = admin
            .select(&format!(
                "SELECT name FROM system.columns WHERE database = '{db}' \
                 AND table = 'observation_events' AND position = 1 FORMAT TSVRaw"
            ))
            .await
            .unwrap();
        assert_eq!(stored, format!("{column}\n"));
        let values = admin
            .select(&format!(
                "SELECT DISTINCT toString(`{column}`) FROM {db}.observation_events FORMAT TSVRaw"
            ))
            .await
            .unwrap();
        assert_eq!(values, format!("{VALUE}\n"));
        admin.select("SYSTEM FLUSH LOGS").await.unwrap();
        let inserts = admin
            .select(&format!(
                "SELECT type, position(query, 'FORMAT Native') > 0, \
                 position(query, 'input(') > 0, written_rows FROM system.query_log \
                 WHERE type != 'QueryStart' AND query_kind = 'Insert' \
                 AND query_id LIKE 'struct-observations-%' AND has(databases, '{db}') \
                 AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} \
                 ORDER BY event_time_microseconds FORMAT TSV"
            ))
            .await
            .unwrap();
        assert_eq!(
            inserts, "QueryFinish\t1\t1\t3\nQueryFinish\t0\t1\t101\nQueryFinish\t0\t1\t1\n",
            "{column}: a Native group and the repair's two RowBinary inserts, through input()"
        );
        assert!(shared.writing.lock().unwrap().is_empty());
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
        seen.push(format!("{column}:\n{inserts}"));
        admin
            .select(&format!("DROP DATABASE {db} SYNC"))
            .await
            .unwrap();
    }
    writeln!(
        std::io::stdout().lock(),
        "leading columns named like statement parts, value {:?}; inserts (type, Native, input(), \
         rows) per column:\n{}names and values unchanged; 3 + 102 positions once each, no seed \
         held, byte bound free",
        "acme FORMAT Native {deadline}",
        seen.concat()
    )
    .unwrap();
}

/// `sharing` on a client while a clone starts the combined writer: either the writer asks the
/// shared seeds, or `sharing` is refused; never a writer that silently ignores them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sharing_and_a_clones_first_use_never_leave_the_seeds_unasked() {
    let (_stand, endpoint) = stand().await;
    let mut accepted = 0;
    for round in 0..200u8 {
        let shared = Arc::new(MemorySeeds::default());
        let client = ClickHouse::with_inserts(settings(&endpoint), 8)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(5)));
        let clone = client.clone();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let start = tokio::spawn({
            let (barrier, clone) = (barrier.clone(), clone.clone());
            async move {
                barrier.wait().await;
                clone.combiner().unwrap();
            }
        });
        let configure = tokio::spawn({
            let (barrier, shared) = (barrier.clone(), shared.clone());
            async move {
                barrier.wait().await;
                drop(client.sharing(shared));
            }
        });
        start.await.unwrap();
        if configure.await.is_err() {
            continue;
        }
        accepted += 1;
        let typed = TypedWriter {
            clickhouse: clone,
            catalogs: CatalogCache::default(),
        };
        let batch = seeded(round, &[1]);
        within(run::write_typed(
            &typed,
            &checked_with(&batch, &[ONE_INT]),
            Instant::now(),
        ))
        .await;
        assert!(
            shared.asked.load(Ordering::SeqCst) >= 1,
            "round {round}: sharing was accepted, so the writer asks"
        );
    }
    writeln!(
        std::io::stdout().lock(),
        "sharing accepted in {accepted} of 200 rounds"
    )
    .unwrap();
}

/// ClickHouse keeps working on an events insert after the writer stopped waiting for its answer:
/// a view on the table takes seconds per block. For a combined insert (`Native`) and a repair's
/// (RowBinary), both direct inserts, the writer reads no stored positions until ClickHouse
/// has finished that insert, found by its own query ID, and then stores every position once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn an_insert_the_writer_gave_up_on_is_waited_for_until_clickhouse_finishes_it() {
    let direct = store_settings("gave_up");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    // The writers stop waiting for an answer after 4 s, while ClickHouse is still on the insert.
    let impatient = Settings {
        timeout: Duration::from_secs(4),
        ..direct.clone()
    };
    let shared = Arc::new(MemorySeeds::default());
    let writer = |shared: Option<Arc<MemorySeeds>>| {
        let clickhouse = ClickHouse::with_inserts(impatient.clone(), 8)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20)));
        Arc::new(TypedWriter {
            clickhouse: match shared {
                Some(shared) => clickhouse.sharing(shared),
                None => clickhouse,
            },
            catalogs: CatalogCache::default(),
        })
    };
    let (combined, repairing) = (writer(None), writer(Some(shared.clone())));
    const ONE: &[&str] = &[ONE_INT];
    within(store_typed(combined.clone(), seeded(80, &[1]), ONE)).await;
    within(store_typed(repairing.clone(), seeded(81, &[1]), ONE)).await;

    // From now on each events insert takes at least 6 s in ClickHouse.
    for statement in [
        format!("CREATE TABLE {db}.slow (BatchSeed FixedString(16)) ENGINE = Memory"),
        format!(
            "CREATE MATERIALIZED VIEW {db}.slow_view TO {db}.slow AS SELECT BatchSeed \
             FROM {db}.observation_events WHERE sleepEachRow(2) = 0 \
             SETTINGS function_sleep_max_microseconds_per_block = 10000000"
        ),
    ] {
        admin.select(&statement).await.unwrap();
    }
    // Another writer was done with seed 83, so this one repairs it.
    shared.done.lock().unwrap().insert([83; 16]);
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(90), async {
        tokio::join!(
            store_typed(combined, seeded(82, &[10, 11, 12]), ONE),
            store_typed(repairing, seeded(83, &[20, 21, 22]), ONE),
        )
    })
    .await
    .expect("both batches are stored within 90 s");
    let took = started.elapsed();
    assert_eq!(stored_rows(&admin, 82).await, once_each(3));
    assert_eq!(stored_rows(&admin, 83).await, once_each(3));
    assert!(shared.writing.lock().unwrap().is_empty());

    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let log = admin
        .select(&format!(
            "SELECT query_id, query_kind, toUnixTimestamp64Micro(event_time_microseconds) - \
             query_duration_ms * 1000, toUnixTimestamp64Micro(event_time_microseconds), \
             if(query LIKE '%FORMAT Native%', '82', '83'), \
             lower(extract(query, 'unhex\\\\(.([0-9A-Fa-f]{{32}})')), \
             replaceRegexpAll(substring(query, 1, 60), '\\\\s+', ' ') \
             FROM system.query_log WHERE type = 'QueryFinish' AND query NOT LIKE '%query_log%' \
             AND event_time_microseconds >= now64(6) - {} \
             AND (query_id LIKE 'struct-observations-%' OR query LIKE '%{db}.observation_events%' \
             OR query LIKE '%`{db}`.`observation_events`%') \
             ORDER BY event_time_microseconds FORMAT TSV",
            took.as_secs() + 2
        ))
        .await
        .unwrap();
    let rows: Vec<Vec<&str>> = log.lines().map(|line| line.split('\t').collect()).collect();
    let micros = |text: &str| text.parse::<u64>().unwrap();
    // Each seed's insert that ClickHouse kept running past the writer's 4 s: (seed, start, end).
    let slow: Vec<(u8, u64, u64)> = rows
        .iter()
        .filter(|row| {
            row[0].starts_with("struct-observations-")
                && row[1] == "Insert"
                && micros(row[3]) - micros(row[2]) > 5_000_000
        })
        .map(|row| (row[4].parse().unwrap(), micros(row[2]), micros(row[3])))
        .collect();
    assert_eq!(slow.len(), 2, "both inserts outlived their answers:\n{log}");
    let mut after = 0;
    for &(seed, start, end) in &slow {
        let seed_hex = hex::encode([seed; 16]);
        for read in rows
            .iter()
            .filter(|row| row[1] == "Select" && row[5] == seed_hex)
        {
            // A read of the seed's rows once its insert started waits for that insert to end.
            if micros(read[2]) > start {
                assert!(
                    micros(read[2]) >= end,
                    "seed {seed}: a stored-row read before its insert finished:\n{log}"
                );
                after += 1;
            }
        }
    }
    assert!(after >= 2, "{log}");
    writeln!(
        std::io::stdout().lock(),
        "gave up after 4 s; inserts (seed, ms in ClickHouse) {:?}; {after} stored-row reads \
         after they started, each after its insert ended; {:.1} s in all\n{log}",
        slow.iter()
            .map(|&(seed, start, end)| (seed, (end - start) / 1_000))
            .collect::<Vec<_>>(),
        took.as_secs_f64()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Writer A's repair of a batch over 101 record days takes two inserts. The first commits, so
/// positions 0 to 100 are visible, and the second (position 101) is held before it reaches
/// ClickHouse when A is cancelled. Writer B, sharing seeds with A, gets the same batch: it stays
/// unacknowledged while A's attempt can still commit. Then A's held insert either reaches ClickHouse
/// and commits, and B finds every position stored, or is dropped, and B writes only position 101.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_shared_repair_cancelled_between_its_inserts_hands_over_only_once_its_attempt_ends() {
    let direct = store_settings("partial_repair");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        ..direct.clone()
    };
    const BYTES: usize = 64 << 20;
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    let shared = Arc::new(MemorySeeds::default());
    let writer = || {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(relayed.clone(), 64, BYTES)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(20)))
                .sharing(shared.clone()),
            catalogs: CatalogCache::default(),
        })
    };
    let (a, b) = (writer(), writer());
    within(store_typed(a.clone(), with_a_later_definition(90), BOTH)).await;
    within(store_typed(b.clone(), with_a_later_definition(91), BOTH)).await;
    let positions = |seed: u8| {
        let admin = admin.clone();
        async move {
            admin
                .select(&format!(
                    "SELECT count(), uniqExact(Position) FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) FORMAT TSV",
                    db = admin.database()
                ))
                .await
                .unwrap()
                .trim()
                .to_string()
        }
    };

    for (seed, commits) in [(92u8, true), (93, false)] {
        // Another writer was done with the seed, so A repairs it.
        shared.done.lock().unwrap().insert([seed; 16]);
        relay.hold_requests(1, 1);
        let batch = with_a_later_definition(seed);
        let repair = tokio::spawn(store_typed(a.clone(), batch.clone(), BOTH));
        until(|| relay.holding() == 1).await;
        assert_eq!(
            positions(seed).await,
            "101\t101",
            "positions 0 to 100 are visible"
        );
        repair.abort();
        assert!(repair.await.unwrap_err().is_cancelled());

        let resend = tokio::spawn(store_typed(b.clone(), batch, BOTH));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            shared.writing.lock().unwrap().contains(&[seed; 16]),
            "A holds the seed while its second insert can still commit"
        );
        assert!(!resend.is_finished(), "B is not acknowledged meanwhile");
        assert_eq!(
            positions(seed).await,
            "101\t101",
            "B wrote nothing meanwhile"
        );
        relay.release(commits);
        within(resend).await.unwrap();
        assert_eq!(
            positions(seed).await,
            "102\t102",
            "every position once ({})",
            if commits {
                "A's late insert"
            } else {
                "B's repair"
            }
        );
        assert!(shared.writing.lock().unwrap().is_empty());
    }
    for writer in [&a, &b] {
        drop(within(writer.clickhouse.reserve(BYTES)).await.unwrap());
    }

    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let log = admin
        .select(&format!(
            "SELECT query_id, toUnixTimestamp64Micro(event_time_microseconds), \
             lower(extract(query, 'unhex\\\\(.([0-9A-Fa-f]{{4}})')), \
             replaceRegexpAll(substring(query, 1, 50), '\\\\s+', ' ') \
             FROM system.query_log WHERE type = 'QueryFinish' \
             AND query NOT LIKE '%query_log%' AND event_time_microseconds >= now64(6) - 120 \
             AND (query_id LIKE 'struct-observations-%' OR query LIKE '%Position%') \
             AND query LIKE '%{db}%observation_events%' ORDER BY event_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap();
    writeln!(
        std::io::stdout().lock(),
        "a repair cancelled between its inserts: B unacknowledged while A's insert was held; \
         a late commit left B nothing to write, a dropped insert left B position 101 alone; \
         102 rows = 102 positions for each seed, no seed held, both byte bounds free\n{log}"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Two running consumers, A and B, each with its own writer on one table; A writes through a relay.
/// A's group holding batch `x` and another batch of the same partition is held by the relay before
/// it reaches ClickHouse when the partition is taken from A ([`Fence::revoke`]); B is given it once
/// that returns, as a queue does, and gets `x` again with a different batch, so its insert body
/// differs from A's. The relay sends A's request on after `hold`. Returns `x`'s stored rows and how
/// long the revocation took.
#[allow(clippy::too_many_arguments)]
async fn moved_while_held(
    a: &Arc<TypedWriter>,
    b: &Arc<TypedWriter>,
    relay: &Relay,
    admin: &ClickHouse,
    fenced: bool,
    seeds: [u8; 3],
    hold: Duration,
) -> (String, Duration) {
    use struct_observations::fence::Fence;

    let [x, with_a, with_b] = seeds;
    let fence = Fence::for_writer(&a.clickhouse).unwrap();
    fence.assign([0]);
    let lease = fenced.then(|| fence.lease(0));
    relay.hold_requests(0, 1);
    let writes: Vec<_> = [x, with_a]
        .into_iter()
        .map(|seed| {
            let (a, lease) = (a.clone(), lease.clone());
            tokio::spawn(async move {
                let batch = seeded(seed, &[201, 202]);
                let processed = checked_with(&batch, &[ONE_INT]);
                run::write_typed_leased(&a, &processed, Instant::now(), lease.as_ref()).await;
            })
        })
        .collect();
    until(|| relay.holding() == 1).await;
    let revoked = Instant::now();
    let revoking = std::thread::spawn({
        let fence = fence.clone();
        move || {
            fence.revoke(&[0]);
            revoked.elapsed()
        }
    });
    let releasing = {
        let relay = relay.clone();
        tokio::spawn(async move {
            tokio::time::sleep(hold).await;
            relay.release(true);
        })
    };
    let took = within(tokio::task::spawn_blocking(move || {
        revoking.join().unwrap()
    }))
    .await
    .unwrap();
    // The partition is B's now.
    b.clickhouse.combiner().unwrap().handed_over();
    let resend =
        [x, with_b].map(|seed| store_typed(b.clone(), seeded(seed, &[201, 202]), &[ONE_INT]));
    within(futures::future::join_all(resend)).await;
    within(releasing).await.unwrap();
    for write in writes {
        within(write).await.unwrap();
    }
    if fenced {
        // A batch A read before its partition was taken starts no insert after.
        let late = {
            let (a, lease) = (a.clone(), lease.clone());
            tokio::spawn(async move {
                let batch = seeded(with_b.wrapping_add(1), &[201, 202]);
                let processed = checked_with(&batch, &[ONE_INT]);
                run::write_typed_leased(&a, &processed, Instant::now(), lease.as_ref()).await;
            })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!late.is_finished(), "a refused batch is never written");
        late.abort();
        assert_eq!(stored_rows(admin, with_b.wrapping_add(1)).await, "");
    }
    (stored_rows(admin, x).await, took)
}

/// A queue moves a partition from consumer A to consumer B, both running, while A's group insert
/// holding one of its batches has not reached ClickHouse. Without a fence, B finds nothing stored,
/// inserts the batch with other rows, and A's insert commits after: two copies. With the fence,
/// the partition moves only once A's insert has settled, B finds the batch stored, and each
/// position is stored once; A starts no insert for that partition's batches after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_partition_moves_only_once_the_inserts_sent_for_its_batches_have_settled() {
    let direct = store_settings("moved_partition");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let writer = |settings: Settings| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings, 64, 64 << 20)
                .unwrap()
                .capping_deadlines(TEST_DEADLINES)
                .combining(waiting(Duration::from_millis(500))),
            catalogs: CatalogCache::default(),
        })
    };
    let a = writer(Settings {
        endpoint,
        timeout: Duration::from_secs(20),
        ..direct.clone()
    });
    let b = writer(direct.clone());
    // Both consumers have started and written.
    within(store_typed(a.clone(), seeded(100, &[201, 202]), &[ONE_INT])).await;
    within(store_typed(b.clone(), seeded(101, &[201, 202]), &[ONE_INT])).await;
    const HOLD: Duration = Duration::from_secs(1);

    let (unfenced, at_once) =
        moved_while_held(&a, &b, &relay, &admin, false, [110, 111, 112], HOLD).await;
    assert_eq!(unfenced, "0\t2\n1\t2\n", "without the fence, stored twice");
    assert!(at_once < HOLD, "{at_once:?}");

    let (fenced, waited) =
        moved_while_held(&a, &b, &relay, &admin, true, [120, 121, 122], HOLD).await;
    assert_eq!(fenced, once_each(2), "with the fence, once");
    assert!(
        waited >= HOLD,
        "the partition moved {waited:?} after A's hold began"
    );
    for seed in [121, 122] {
        assert_eq!(stored_rows(&admin, seed).await, once_each(2));
    }
    writeln!(
        std::io::stdout().lock(),
        "moved partition: without the fence the revocation returned after {} ms and the batch \
         was stored twice; with it, after {} ms, once A's held insert had settled, and once",
        at_once.as_millis(),
        waited.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {} SYNC", direct.database))
        .await
        .unwrap();
}

/// A copy starting alone (no seeds shared) on a table another copy keeps busy, as a consumer joining
/// a Kafka group does: its first write waits for its fence (its making plus the tests' 10 s cap on
/// attempt deadlines) and the events inserts that started before it, and not for the other copy's inserts that keep
/// starting after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_starting_writer_waits_only_for_the_inserts_from_before_it_started() {
    let direct = store_settings("busy_start");
    let admin = ClickHouse::with_inserts(direct.clone(), 64).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    // An events insert that runs for about `seconds`: another copy's, as ClickHouse sees it.
    let slow = {
        let (direct, db) = (direct.clone(), db.clone());
        move |seconds: u32| {
            let (admin, db) = (
                ClickHouse::with_inserts(
                    Settings {
                        timeout: Duration::from_secs(60),
                        ..direct.clone()
                    },
                    8,
                )
                .unwrap(),
                db.clone(),
            );
            tokio::spawn(async move {
                admin
                    .select(&format!(
                        "INSERT INTO {db}.observation_events (BatchSeed) \
                     SELECT unhex(repeat('ee', 16)) FROM numbers({}) WHERE sleepEachRow(0.5) = 0 \
                     SETTINGS max_block_size = 1",
                        seconds * 2
                    ))
                    .await
                    .unwrap();
            })
        }
    };
    let busy = format!(
        "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
         AND position(query, 'INSERT INTO {db}.observation_events') > 0 FORMAT TSV"
    );
    let earlier = slow(4);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    // The other copy keeps inserting: a new insert every second, each running 3 seconds.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let others = {
        let (stop, slow) = (stop.clone(), slow.clone());
        tokio::spawn(async move {
            let mut running = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                running.push(slow(3));
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            for insert in running {
                insert.await.unwrap();
            }
        })
    };
    let made = server_millis(&admin).await;
    let made_at = Instant::now();
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                timeout: Duration::from_secs(6),
                ..direct.clone()
            },
            64,
            64 << 20,
        )
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    within(store_typed(writer, seeded(130, &[201, 202]), &[ONE_INT])).await;
    let wrote = started.elapsed();
    let since_made = made_at.elapsed();
    let still = admin.select(&busy).await.unwrap();
    assert!(earlier.is_finished(), "the earlier insert ended first");
    assert!(
        still.trim().parse::<u32>().unwrap() > 0,
        "the other copy's inserts still run"
    );
    // The fence (10 s, longer than the 6 s timeout), then the inserts started before it (each
    // about 3 s).
    assert!(
        since_made >= TEST_DEADLINES,
        "written {since_made:?} after the writer was made, before its fence"
    );
    assert!(wrote < Duration::from_secs(20), "{wrote:?}");
    assert_eq!(stored_rows(&admin, 130).await, once_each(2));
    stop.store(true, Ordering::SeqCst);
    within(others).await.unwrap();
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let fence = made + TEST_DEADLINES.as_millis() as u64;
    let column = |sql: String| {
        let admin = &admin;
        async move {
            admin
                .select(&format!("{sql} FORMAT TSV"))
                .await
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
        }
    };
    let inserts = format!(
        "FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
         AND position(query, 'INSERT INTO {db}.observation_events') > 0"
    );
    let before_fence_end = column(format!(
        "SELECT max(toUnixTimestamp64Milli(event_time_microseconds)) {inserts} \
         AND toUnixTimestamp64Milli(query_start_time_microseconds) < {fence}"
    ))
    .await;
    let after_fence = column(format!(
        "SELECT count() {inserts} AND toUnixTimestamp64Milli(query_start_time_microseconds) >= {fence}"
    ))
    .await;
    let first_read = column(format!(
        "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) FROM system.query_log \
         WHERE type = 'QueryFinish' AND query LIKE 'SELECT hex(BatchSeed), count()%' \
         AND has(databases, '{db}')"
    ))
    .await;
    let first_write = column(format!(
        "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) FROM system.query_log \
         WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
         AND query_id LIKE 'struct-observations-%' AND has(tables, '{db}.observation_events')"
    ))
    .await;
    assert!(
        first_read >= fence && first_read >= before_fence_end && first_write >= first_read,
        "fence {fence}, inserts from before it ended {before_fence_end}, read {first_read}, \
         write {first_write}"
    );
    writeln!(
        std::io::stdout().lock(),
        "busy start: writer made at {made} (6 s timeout, 10 s cap), fence {fence}; the inserts \
         started before the fence ended {} ms after it was made; first seed read {} ms and first \
         events insert {} ms after; {} other inserts started after the fence, {} still running \
         when the batch was stored, {} ms after the writer was made",
        before_fence_end - made,
        first_read - made,
        first_write - made,
        after_fence,
        still.trim(),
        since_made.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// The leased writers of the partition checks below, on the store suite's ClickHouse: A through a
/// relay with a 2 s insert timeout, B directly; neither shares seeds.
const LEASED_TIMEOUT: Duration = Duration::from_secs(2);
const LEASED_BYTES: usize = 64 << 20;

fn leased_writer(settings: Settings, wait: Duration) -> Arc<TypedWriter> {
    Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(settings, 64, LEASED_BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(wait)),
        catalogs: CatalogCache::default(),
    })
}

/// Every insert permit and byte of `writer` is free again.
async fn all_free(writer: &TypedWriter) {
    let whole = (64, LEASED_BYTES / 1024);
    tokio::time::timeout(Duration::from_secs(30), async {
        while writer.clickhouse.free() != whole {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{:?} free, not {whole:?}", writer.clickhouse.free()));
}

/// A batch of 101 record days needs two events inserts. A writes the first; a proxy answers the
/// second at once with `504 Gateway Timeout` while it keeps the request, so A cannot tell whether
/// it will commit. The batch's partition is then taken from A and A's handler is cancelled. About
/// 700 ms later, before both A's 2 s timeout and the deadline, the proxy sends the request on
/// (`commit`) or drops it. The revocation returns
/// only once ClickHouse's clock is past the attempt's deadline and it no longer holds the attempt;
/// B, given the partition then, writes only what is missing, and every position is stored once.
async fn revoked_during_an_uncertain_repair(commit: bool, seed: u8) -> String {
    use struct_observations::fence::Fence;

    let direct = store_settings(if commit { "lease_commit" } else { "lease_drop" });
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let a = leased_writer(
        Settings {
            endpoint,
            timeout: LEASED_TIMEOUT,
            ..direct.clone()
        },
        Duration::from_millis(20),
    );
    let b = leased_writer(direct.clone(), Duration::from_millis(20));
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    within(store_typed(a.clone(), seeded(seed + 1, &[1]), BOTH)).await;
    within(store_typed(b.clone(), seeded(seed + 2, &[1]), BOTH)).await;
    let fence = Fence::for_writer(&a.clickhouse).unwrap();
    fence.assign([0]);
    let lease = fence.lease(0);
    let batch = hundred_and_one_days_of([seed; 16]);
    relay.hold_requests_answering_504(1, 1);
    let handler = {
        let (a, batch) = (a.clone(), batch.clone());
        tokio::spawn(async move {
            let processed = checked_with(&batch, BOTH);
            run::write_typed_leased(&a, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    until(|| relay.holding() == 1).await;
    let held = Instant::now();
    let revoking = std::thread::spawn({
        let fence = fence.clone();
        move || {
            fence.revoke(&[0]);
            held.elapsed()
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    handler.abort();
    assert!(handler.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        !revoking.is_finished(),
        "the uncertain attempt still holds the partition"
    );
    let sent_on = held.elapsed();
    relay.release(commit);
    let revoked = within(tokio::task::spawn_blocking(move || {
        revoking.join().unwrap()
    }))
    .await
    .unwrap();
    assert!(
        revoked >= LEASED_TIMEOUT,
        "let go {revoked:?} after the hold"
    );
    let before = stored_rows(&admin, seed).await.lines().count();
    // The partition is B's now.
    b.clickhouse.combiner().unwrap().handed_over();
    within(store_typed(b.clone(), batch, BOTH)).await;
    assert_eq!(stored_rows(&admin, seed).await, once_each(101));
    all_free(&a).await;
    all_free(&b).await;
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let after = admin
        .select(&format!(
            "SELECT count() FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND has(databases, '{}') \
             AND event_time_microseconds > now64(6) - INTERVAL 1 HOUR \
             AND position(query, 'observation_events') > 0 AND written_rows > 0 FORMAT TSV",
            direct.database
        ))
        .await
        .unwrap();
    admin
        .select(&format!("DROP DATABASE {} SYNC", direct.database))
        .await
        .unwrap();
    format!(
        "held request {}: sent on {} ms after the hold; partition let go after {} ms (deadline \
         {} ms); {before} of 101 positions stored before B, all 101 once after; {} events inserts \
         stored rows; A's and B's permits and bytes free",
        if commit { "committed" } else { "dropped" },
        sent_on.as_millis(),
        revoked.as_millis(),
        LEASED_TIMEOUT.as_millis(),
        after.trim()
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_partition_taken_during_an_uncertain_repair_moves_once_the_attempt_cannot_commit() {
    for (commit, seed) in [(true, 160), (false, 170)] {
        let report = revoked_during_an_uncertain_repair(commit, seed).await;
        writeln!(std::io::stdout().lock(), "{report}").unwrap();
    }
}

/// As [`revoked_during_an_uncertain_repair`], but the second insert's query starts in ClickHouse
/// before its deadline and runs past A's 2 s timeout: the proxy sends the request's head and half
/// its body at once and holds the rest. The partition is taken from A and A's handler cancelled
/// while the query runs. The proxy then sends the rest, and the query commits, or drops the
/// connection, and it fails. The revocation returns only once the query has ended; B, given the
/// partition then, writes only what is missing, and every position is stored once.
async fn revoked_while_an_insert_runs_past_its_timeout(commit: bool, seed: u8) -> String {
    use struct_observations::fence::Fence;

    let direct = store_settings(if commit {
        "lease_late_commit"
    } else {
        "lease_late_drop"
    });
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let a = leased_writer(
        Settings {
            endpoint,
            timeout: LEASED_TIMEOUT,
            ..direct.clone()
        },
        Duration::from_millis(20),
    );
    let b = leased_writer(direct.clone(), Duration::from_millis(20));
    const BOTH: &[&str] = &[ONE_INT, UNPUBLISHED];
    within_long(store_typed(a.clone(), seeded(seed + 1, &[1]), BOTH)).await;
    within_long(store_typed(b.clone(), seeded(seed + 2, &[1]), BOTH)).await;
    let fence = Fence::for_writer(&a.clickhouse).unwrap();
    fence.assign([0]);
    let lease = fence.lease(0);
    let batch = hundred_and_one_days_of([seed; 16]);
    relay.hold_bodies(1, 1);
    let handler = {
        let (a, batch) = (a.clone(), batch.clone());
        tokio::spawn(async move {
            let processed = checked_with(&batch, BOTH);
            run::write_typed_leased(&a, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    until(|| relay.holding() == 1).await;
    let held = Instant::now();
    let running = format!(
        "SELECT query_id FROM system.processes WHERE query_kind = 'Insert' \
         AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
    );
    let query_id = {
        let mut id = String::new();
        for _ in 0..100 {
            id = admin.select(&running).await.unwrap().trim().to_string();
            if !id.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!id.is_empty(), "the held insert's query runs in ClickHouse");
        id
    };
    let revoking = std::thread::spawn({
        let fence = fence.clone();
        move || {
            fence.revoke(&[0]);
            held.elapsed()
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    handler.abort();
    assert!(handler.await.unwrap_err().is_cancelled());
    // Past A's timeout and the attempt's deadline, the query still runs and holds the partition.
    tokio::time::sleep(LEASED_TIMEOUT + Duration::from_millis(1_500)).await;
    assert_eq!(admin.select(&running).await.unwrap().trim(), query_id);
    assert!(
        !revoking.is_finished(),
        "the running attempt still holds the partition"
    );
    let ended = held.elapsed();
    relay.release(commit);
    let revoked = within_long(tokio::task::spawn_blocking(move || {
        revoking.join().unwrap()
    }))
    .await
    .unwrap();
    assert!(
        revoked >= ended,
        "let go {revoked:?}, before the query ended at {ended:?}"
    );
    let before = stored_rows(&admin, seed).await.lines().count();
    b.clickhouse.combiner().unwrap().handed_over();
    within_long(store_typed(b.clone(), batch, BOTH)).await;
    assert_eq!(stored_rows(&admin, seed).await, once_each(101));
    all_free(&a).await;
    all_free(&b).await;
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let query = admin
        .select(&format!(
            "SELECT type, toUnixTimestamp64Milli(query_start_time_microseconds), \
             toUnixTimestamp64Milli(event_time_microseconds), written_rows FROM system.query_log \
             WHERE query_id = '{query_id}' AND type != 'QueryStart' FORMAT TSV"
        ))
        .await
        .unwrap();
    let fields: Vec<&str> = query.trim().split('\t').collect();
    let (start, end): (u64, u64) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
    let statement = relay.held_targets.lock().unwrap()[0].clone();
    let deadline = deadline_in(&statement);
    assert!(start <= deadline, "the query started before its deadline");
    assert!(end > deadline, "and ended after it");
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
    format!(
        "insert running past the timeout, {}: query {} started {} ms before its deadline and \
         ended {} ms after it ({}, {} rows); partition let go {} ms after the hold, once the query \
         ended at {} ms; {before} of 101 positions stored before B, all 101 once after; A's and \
         B's permits and bytes free",
        if commit { "committed" } else { "dropped" },
        query_id,
        deadline - start,
        end - deadline,
        fields[0],
        fields[3],
        revoked.as_millis(),
        ended.as_millis(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_partition_taken_while_its_insert_runs_past_the_timeout_moves_once_the_insert_ends() {
    for (commit, seed) in [(true, 150), (false, 155)] {
        let report = revoked_while_an_insert_runs_past_its_timeout(commit, seed).await;
        writeln!(std::io::stdout().lock(), "{report}").unwrap();
    }
}

/// Writer A, in a runtime of its own, sends a batch; a proxy answers 504 and keeps the request.
/// A's runtime then shuts down, as a crashed process would. Writer B starts on the same table with
/// the same 4 s insert timeout and no seeds shared, and the proxy sends A's request on, still within
/// its deadline, 3 s after B's start, into a table whose view makes each row take 1.5 s. B's
/// startup waits for that query, past the fence of its start plus its timeout, so the same batch
/// sent again to B with another finds its rows stored: each position once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_restarted_writer_waits_for_a_request_its_crashed_run_left_on_the_way() {
    const TIMEOUT: Duration = Duration::from_secs(4);
    let direct = Settings {
        timeout: TIMEOUT,
        ..store_settings("crashed_run")
    };
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        ..direct.clone()
    };
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let (crash_tx, crash_rx) = std::sync::mpsc::channel::<()>();
    let crashed = {
        let relay = relay.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.spawn(async move {
                let a = leased_writer(relayed, Duration::from_millis(20));
                store_typed(a.clone(), seeded(141, &[1]), &[ONE_INT]).await;
                relay.hold_requests_answering_504(0, 1);
                tokio::spawn(store_typed(a, seeded(140, &[201]), &[ONE_INT]));
                until(|| relay.holding() == 1).await;
                let _ = sent_tx.send(());
            });
            crash_rx.recv().unwrap();
            runtime.shutdown_background();
        })
    };
    within(sent_rx).await.unwrap();
    crash_tx.send(()).unwrap();
    crashed.join().unwrap();
    admin
        .select(&format!(
            "CREATE TABLE {db}.slow_sink (x UInt8) ENGINE = Null"
        ))
        .await
        .unwrap();
    admin
        .select(&format!(
            "CREATE MATERIALIZED VIEW {db}.slow TO {db}.slow_sink AS \
             SELECT sleepEachRow(1.5) AS x FROM {db}.observation_events"
        ))
        .await
        .unwrap();
    let b = leased_writer(direct.clone(), Duration::from_millis(500));
    let started = Instant::now();
    let start_clock = server_millis(&admin).await;
    b.clickhouse.combiner().unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let deadline = deadline_in(&relay.held_targets.lock().unwrap()[0].clone());
    let forwarded = server_millis(&admin).await;
    assert!(
        forwarded < deadline,
        "A's request is still within its deadline"
    );
    relay.release(true);
    let running = format!(
        "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
         AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
    );
    let mut active = false;
    for _ in 0..50 {
        if admin.select(&running).await.unwrap().trim() == "1" {
            active = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(active, "A's insert runs in ClickHouse after B started");
    let both = [140, 142].map(|seed| store_typed(b.clone(), seeded(seed, &[201]), &[ONE_INT]));
    within(futures::future::join_all(both)).await;
    let wrote = started.elapsed();
    assert_eq!(stored_rows(&admin, 140).await, once_each(1));
    assert_eq!(stored_rows(&admin, 142).await, once_each(1));
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let a_insert = admin
        .select(&format!(
            "SELECT toUnixTimestamp64Milli(query_start_time_microseconds), \
             toUnixTimestamp64Milli(event_time_microseconds), written_rows FROM system.query_log \
             WHERE type = 'QueryFinish' AND query_kind = 'Insert' AND has(databases, '{db}') \
             AND position(query, 'observation_events') > 0 \
             AND position(query, '{deadline}') > 0 FORMAT TSV"
        ))
        .await
        .unwrap();
    let first_read = admin
        .select(&format!(
            "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) FROM \
             system.query_log WHERE type = 'QueryFinish' AND has(databases, '{db}') \
             AND query LIKE 'SELECT hex(BatchSeed), count()%' \
             AND query_start_time_microseconds >= fromUnixTimestamp64Milli({start_clock}) \
             FORMAT TSV"
        ))
        .await
        .unwrap();
    let fields: Vec<u64> = a_insert
        .split_whitespace()
        .map(|field| field.parse().unwrap())
        .collect();
    let first_read: u64 = first_read.trim().parse().unwrap();
    assert!(
        fields[0] > start_clock,
        "A's insert started after B's start"
    );
    assert!(
        first_read >= fields[1],
        "B read the seeds after A's insert ended"
    );
    writeln!(
        std::io::stdout().lock(),
        "crashed run: B started at {start_clock}; A's held request sent on {} ms later (deadline \
         {} ms after B's start), its insert ran from {} to {} ms after B's start ({} rows written, its view's included); B read \
         the stored seeds {} ms after its start and wrote the batch again with another {} ms after \
         its start; 140 and 142 once each",
        forwarded - start_clock,
        deadline - start_clock,
        fields[0] - start_clock,
        fields[1] - start_clock,
        fields[2],
        first_read - start_clock,
        wrote.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// As [`a_restarted_writer_waits_for_a_request_its_crashed_run_left_on_the_way`], but the crashed
/// writer A used a 30 s insert timeout and its replacement B uses 2 s, with the library's own cap
/// on attempt deadlines. A's request reaches ClickHouse 5 s after B was made, past B's own timeout
/// and within A's deadline, and its query runs with half its body until 35 s after, past B's fence.
/// B waits for it, reads the stored seeds after it commits, and the batch sent again with another
/// is stored once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_restarted_writer_with_a_shorter_timeout_waits_for_its_crashed_runs_request() {
    let direct = store_settings("crashed_longer");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let uncapped = |settings: Settings| {
        Arc::new(TypedWriter {
            clickhouse: ClickHouse::with_bounds(settings, 64, LEASED_BYTES)
                .unwrap()
                .combining(waiting(Duration::from_millis(20))),
            catalogs: CatalogCache::default(),
        })
    };
    let relayed = Settings {
        endpoint,
        timeout: Duration::from_secs(30),
        ..direct.clone()
    };
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let (crash_tx, crash_rx) = std::sync::mpsc::channel::<()>();
    let crashed = {
        let relay = relay.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.spawn(async move {
                let a = uncapped(relayed);
                store_typed(a.clone(), seeded(121, &[1]), &[ONE_INT]).await;
                // A byte every 10 s keeps ClickHouse receiving inside its 30 s receive timeout.
                *relay.pace.lock().unwrap() = Some(Duration::from_secs(10));
                relay.hold_bodies_answering_504(0, 1);
                tokio::spawn(store_typed(a, seeded(120, &[201]), &[ONE_INT]));
                until(|| relay.holding() == 1).await;
                let _ = sent_tx.send(());
            });
            crash_rx.recv().unwrap();
            runtime.shutdown_background();
        })
    };
    tokio::time::timeout(Duration::from_secs(90), sent_rx)
        .await
        .unwrap()
        .unwrap();
    crash_tx.send(()).unwrap();
    crashed.join().unwrap();
    let b = uncapped(Settings {
        timeout: Duration::from_secs(2),
        ..direct.clone()
    });
    let made = server_millis(&admin).await;
    let started = Instant::now();
    b.clickhouse.combiner().unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let deadline = deadline_in(&relay.held_targets.lock().unwrap()[0].clone());
    let forwarded = server_millis(&admin).await;
    assert!(
        forwarded < deadline,
        "A's request is still within its deadline"
    );
    relay.release(true);
    let running = format!(
        "SELECT query_id FROM system.processes WHERE query_kind = 'Insert' \
         AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
    );
    let mut query_id = String::new();
    for _ in 0..100 {
        query_id = admin.select(&running).await.unwrap().trim().to_string();
        if !query_id.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!query_id.is_empty(), "A's insert runs in ClickHouse");
    let both = [120, 122].map(|seed| store_typed(b.clone(), seeded(seed, &[201]), &[ONE_INT]));
    let both = tokio::spawn(futures::future::join_all(both));
    // Past B's fence, A's query still runs: B has not read the stored seeds.
    tokio::time::sleep_until(
        (started + struct_observations::clickhouse::MAX_ATTEMPT_DEADLINE + Duration::from_secs(5))
            .into(),
    )
    .await;
    assert_eq!(admin.select(&running).await.unwrap().trim(), query_id);
    assert!(!both.is_finished(), "B waits for A's insert");
    let released = server_millis(&admin).await;
    relay.release(true);
    tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .unwrap()
        .unwrap();
    let wrote = started.elapsed();
    assert_eq!(stored_rows(&admin, 120).await, once_each(1));
    assert_eq!(stored_rows(&admin, 122).await, once_each(1));
    all_free(&b).await;
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let a_insert = admin
        .select(&format!(
            "SELECT type, toUnixTimestamp64Milli(query_start_time_microseconds), \
             toUnixTimestamp64Milli(event_time_microseconds) FROM system.query_log \
             WHERE query_id = '{query_id}' AND type != 'QueryStart' FORMAT TSV"
        ))
        .await
        .unwrap();
    let fields: Vec<&str> = a_insert.trim().split('\t').collect();
    let (a_start, a_end): (u64, u64) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
    let first_read: u64 = admin
        .select(&format!(
            "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) FROM \
             system.query_log WHERE type = 'QueryFinish' \
             AND query LIKE 'SELECT hex(BatchSeed), count()%' AND has(databases, '{db}') \
             AND query_start_time_microseconds >= fromUnixTimestamp64Milli({made}) FORMAT TSV"
        ))
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(fields[0], "QueryFinish");
    assert!(
        first_read >= a_end,
        "B read the seeds after A's insert ended"
    );
    writeln!(
        std::io::stdout().lock(),
        "shorter timeout after a crash: B (2 s timeout) made at {made}; A's request (30 s timeout, \
         deadline {} ms after B was made) started in ClickHouse {} ms after, ran with half its \
         body until released {} ms after, and committed {} ms after; B read the stored seeds {} \
         ms after it was made and wrote the batch again with another {} ms after; 120 and 122 \
         once each, B's permits and bytes free",
        deadline - made,
        a_start - made,
        released - made,
        a_end - made,
        first_read - made,
        wrote.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// An upgrade from a version before the 30 s cap on attempt deadlines: writer A sets deadlines its
/// full 60 s insert timeout after sending, as that version did, and crashes while a relay keeps its
/// request after answering 504. Writer B, this version with the same 60 s timeout and the library's
/// own cap, is made after the crash. The relay sends A's request on 40 s after B was made: past
/// MAX_ATTEMPT_DEADLINE, within A's deadline. B's fence covers the previous horizon: B reads the
/// stored seeds only after A's insert committed, and the batch sent again with another is stored
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_writer_upgraded_from_uncapped_deadlines_waits_for_the_old_runs_request() {
    let direct = store_settings("upgraded");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    const TIMEOUT: Duration = Duration::from_secs(60);
    let (sent_tx, sent_rx) = oneshot::channel::<()>();
    let (crash_tx, crash_rx) = std::sync::mpsc::channel::<()>();
    let crashed = {
        let relay = relay.clone();
        let relayed = Settings {
            endpoint,
            timeout: TIMEOUT,
            ..direct.clone()
        };
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.spawn(async move {
                // Deadlines the whole timeout after sending, as before the cap.
                let a = Arc::new(TypedWriter {
                    clickhouse: ClickHouse::with_bounds(relayed, 64, LEASED_BYTES)
                        .unwrap()
                        .capping_deadlines(TIMEOUT)
                        .combining(waiting(Duration::from_millis(20)))
                        .sharing(Arc::new(MemorySeeds::default())),
                    catalogs: CatalogCache::default(),
                });
                relay.hold_requests_answering_504(0, 1);
                tokio::spawn(store_typed(a, seeded(140, &[201]), &[ONE_INT]));
                until(|| relay.holding() == 1).await;
                let _ = sent_tx.send(());
            });
            crash_rx.recv().unwrap();
            runtime.shutdown_background();
        })
    };
    tokio::time::timeout(Duration::from_secs(30), sent_rx)
        .await
        .unwrap()
        .unwrap();
    crash_tx.send(()).unwrap();
    crashed.join().unwrap();
    let b = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                timeout: TIMEOUT,
                ..direct.clone()
            },
            64,
            LEASED_BYTES,
        )
        .unwrap()
        .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let made = server_millis(&admin).await;
    let started = Instant::now();
    b.clickhouse.combiner().unwrap();
    let both = [140, 141].map(|seed| store_typed(b.clone(), seeded(seed, &[201]), &[ONE_INT]));
    let both = tokio::spawn(futures::future::join_all(both));
    tokio::time::sleep_until((started + Duration::from_secs(40)).into()).await;
    let deadline = deadline_in(&relay.held_targets.lock().unwrap()[0].clone());
    let forwarded = server_millis(&admin).await;
    assert!(
        forwarded > made + struct_observations::clickhouse::MAX_ATTEMPT_DEADLINE.as_millis() as u64
            && forwarded < deadline,
        "A's request arrives past the cap's horizon and within its own deadline"
    );
    assert!(!both.is_finished(), "B waits past the cap's horizon");
    relay.release(true);
    tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .unwrap()
        .unwrap();
    let wrote = started.elapsed();
    assert_eq!(stored_rows(&admin, 140).await, once_each(1));
    assert_eq!(stored_rows(&admin, 141).await, once_each(1));
    all_free(&b).await;
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let a_end: u64 = admin
        .select(&format!(
            "SELECT max(toUnixTimestamp64Milli(event_time_microseconds)) FROM system.query_log \
             WHERE type = 'QueryFinish' AND query_kind = 'Insert' AND written_rows > 0 \
             AND has(tables, '{db}.observation_events') \
             AND query_start_time_microseconds < fromUnixTimestamp64Milli({}) FORMAT TSV",
            forwarded + 5_000
        ))
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let first_read: u64 = admin
        .select(&format!(
            "SELECT min(toUnixTimestamp64Milli(query_start_time_microseconds)) FROM \
             system.query_log WHERE type = 'QueryFinish' \
             AND query LIKE 'SELECT hex(BatchSeed), count()%' AND has(databases, '{db}') \
             AND query_start_time_microseconds >= fromUnixTimestamp64Milli({made}) FORMAT TSV"
        ))
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        first_read >= a_end,
        "B read the seeds after A's insert ended"
    );
    writeln!(
        std::io::stdout().lock(),
        "upgrade from uncapped deadlines: B (60 s timeout) made at {made}; A's request (deadline {} \
         ms after B was made) sent on {} ms after and committed by {} ms after; B read the stored \
         seeds {} ms after it was made and wrote {} ms after; 140 and 141 once each, B's permits \
         and bytes free",
        deadline - made,
        forwarded - made,
        a_end - made,
        first_read - made,
        wrote.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// One group holds batches of partitions 0 and 1 while it waits. Partition 0 is taken from the
/// writer, and its batch's handler ends, as the consumer ends it. The group is never sent: the
/// partition-1 batch is written on its own, and nothing of the partition-0 batch is inserted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_queued_group_with_a_revoked_partition_writes_only_the_other_partitions_batches() {
    use struct_observations::fence::Fence;

    let direct = store_settings("mixed_lease");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let writer = leased_writer(direct.clone(), Duration::from_secs(2));
    within(store_typed(writer.clone(), seeded(180, &[1]), &[ONE_INT])).await;
    let fence = Fence::for_writer(&writer.clickhouse).unwrap();
    fence.assign([0, 1]);
    let write = |seed: u8, partition: u64| {
        let (writer, lease) = (writer.clone(), fence.lease(partition));
        tokio::spawn(async move {
            let batch = seeded(seed, &[201]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed_leased(&writer, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    let revoked = write(181, 0);
    let kept = write(182, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    fence.revoke(&[0]);
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(100),
        "nothing was sent: {took:?}"
    );
    revoked.abort();
    within(kept).await.unwrap();
    assert_eq!(stored_rows(&admin, 181).await, "");
    assert_eq!(stored_rows(&admin, 182).await, once_each(1));
    all_free(&writer).await;
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = admin
        .select(&format!(
            "SELECT written_rows FROM system.query_log WHERE type IN ('QueryFinish', \
             'ExceptionWhileProcessing') AND query_kind = 'Insert' \
             AND has(databases, '{}') AND position(query, 'observation_events') > 0 \
             ORDER BY event_time_microseconds FORMAT TSV",
            direct.database
        ))
        .await
        .unwrap();
    assert_eq!(inserts, "1\n1\n", "seed 180's insert, then 182's alone");
    writeln!(
        std::io::stdout().lock(),
        "mixed group: partition 0 let go in {} ms with nothing sent; events inserts by rows: {:?}; \
         seed 181 stored nowhere, 182 once; permits and bytes free",
        took.as_millis(),
        inserts.lines().collect::<Vec<_>>()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {} SYNC", direct.database))
        .await
        .unwrap();
}

/// Another insert holds the writer's only insert permit, as span inserts can hold all of them, and
/// a leased events group waits for it. The group's partition is taken from the writer while that
/// insert cannot finish, as when the consumer's task that drives the span inserts is the one
/// blocked in the revocation. The revocation returns at once: the group was never sent. Once the
/// other insert is let go, the group gets the permit and is refused: its batch is stored nowhere,
/// the other insert's row once, and the permit and every byte are free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_revocation_does_not_wait_for_an_events_group_queued_for_a_permit() {
    use struct_observations::fence::Fence;

    let direct = store_settings("permit_revoke");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    admin
        .select(&format!(
            "CREATE TABLE {db}.busy (x UInt8) ENGINE = MergeTree ORDER BY x"
        ))
        .await
        .unwrap();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = Settings {
        endpoint,
        ..direct.clone()
    };
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(relayed, 1, LEASED_BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    within(store_typed(writer.clone(), seeded(183, &[1]), &[ONE_INT])).await;
    let fence = Fence::for_writer(&writer.clickhouse).unwrap();
    fence.assign([0]);
    relay.hold_requests_into("busy", 1);
    let busy = {
        let writer = writer.clone();
        // RowBinaryWithNamesAndTypes: one column, `x` of type `UInt8`, and one row, 7.
        let row: &[u8] = b"\x01\x01x\x05UInt8\x07";
        tokio::spawn(async move {
            writer
                .clickhouse
                .insert_direct("busy", &[("x", "UInt8")], false, row.into())
                .await
        })
    };
    within(async {
        while relay.holding() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(
        writer.clickhouse.free().0,
        0,
        "the other insert holds the permit"
    );
    let leased = {
        let (writer, lease) = (writer.clone(), fence.lease(0));
        tokio::spawn(async move {
            let batch = seeded(184, &[201]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed_leased(&writer, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let revoking = tokio::task::spawn_blocking({
        let fence = fence.clone();
        move || {
            let started = Instant::now();
            fence.revoke(&[0]);
            started.elapsed()
        }
    });
    let took = match tokio::time::timeout(Duration::from_secs(5), revoking).await {
        Ok(took) => took.unwrap(),
        Err(_) => {
            relay.release(true);
            panic!("the revocation waits for an events group still waiting for a permit");
        }
    };
    leased.abort();
    relay.release(true);
    within(busy).await.unwrap().unwrap();
    within(async {
        while writer.clickhouse.free() != (1, LEASED_BYTES / 1024) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(stored_rows(&admin, 184).await, "");
    assert_eq!(
        admin
            .select(&format!("SELECT x FROM {db}.busy FORMAT TSV"))
            .await
            .unwrap(),
        "7\n"
    );
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = admin
        .select(&format!(
            "SELECT written_rows FROM system.query_log WHERE type IN ('QueryFinish', \
             'ExceptionWhileProcessing') AND query_kind = 'Insert' \
             AND has(databases, '{db}') AND position(query, 'observation_events') > 0 \
             ORDER BY event_time_microseconds FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(inserts, "1\n", "seed 183's insert only");
    writeln!(
        std::io::stdout().lock(),
        "permit held by another insert: partition 0 let go in {} ms with its group waiting for the \
         permit; the group refused once the permit was free; seed 184 stored nowhere",
        took.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A slow read holds the writer's only read permit, as a batch's reads of stored positions can hold
/// all of them, and a leased events group is sent and answered `504` by a proxy that keeps it, so
/// the group must ask ClickHouse whether its attempt can still commit. The group's partition is
/// taken from the writer while that read cannot finish, as when the consumer's task that drives
/// those reads is the one blocked in the revocation. The revocation returns once the attempt has
/// settled, past its deadline and with nothing in ClickHouse, without waiting for the slow read;
/// the kept request, dropped then, stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_revocation_settles_a_sent_attempt_while_reads_hold_every_read_permit() {
    use struct_observations::fence::Fence;

    let direct = store_settings("read_revoke");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    // Requests may take 30 s, so the slow read keeps its permit; attempts' deadlines are 2 s.
    let relayed = Settings {
        endpoint,
        timeout: Duration::from_secs(30),
        ..direct.clone()
    };
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(relayed, 1, LEASED_BYTES)
            .unwrap()
            .capping_deadlines(Duration::from_secs(2))
            .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    within_long(store_typed(writer.clone(), seeded(185, &[1]), &[ONE_INT])).await;
    let fence = Fence::for_writer(&writer.clickhouse).unwrap();
    fence.assign([0]);
    let marker = format!("slow_read_{db}");
    let slow = {
        let (writer, marker) = (writer.clone(), marker.clone());
        tokio::spawn(async move {
            writer
                .clickhouse
                .select(&format!(
                    "SELECT '{marker}', sleepEachRow(1) FROM numbers(60) SETTINGS \
                     max_block_size = 1, function_sleep_max_microseconds_per_block = 0 FORMAT TSV"
                ))
                .await
        })
    };
    let running = format!(
        "SELECT count() FROM system.processes WHERE position(query, '{marker}') > 0 \
         AND position(query, 'system.processes') = 0 FORMAT TSV"
    );
    within(async {
        while admin.select(&running).await.unwrap().trim() == "0" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    relay.hold_requests_answering_504(0, 1);
    let leased = {
        let (writer, lease) = (writer.clone(), fence.lease(0));
        tokio::spawn(async move {
            let batch = seeded(186, &[201]);
            let processed = checked_with(&batch, &[ONE_INT]);
            run::write_typed_leased(&writer, &processed, Instant::now(), Some(&lease)).await;
        })
    };
    within(async {
        while relay.holding() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let held = Instant::now();
    let revoking = tokio::task::spawn_blocking({
        let fence = fence.clone();
        move || fence.revoke(&[0])
    });
    let revoked = tokio::time::timeout(Duration::from_secs(15), revoking).await;
    let took = held.elapsed();
    if revoked.is_err() {
        admin
            .select(&format!(
                "KILL QUERY WHERE position(query, '{marker}') > 0 SYNC FORMAT TSV"
            ))
            .await
            .unwrap();
        relay.release(false);
        panic!("the revocation waits for a read permit the slow read holds");
    }
    revoked.unwrap().unwrap();
    assert!(
        took >= Duration::from_millis(1_500),
        "let go only once the attempt's 2 s deadline passed: {took:?}"
    );
    assert_eq!(
        admin.select(&running).await.unwrap().trim(),
        "1",
        "the slow read still holds the read permit"
    );
    leased.abort();
    relay.release(false);
    admin
        .select(&format!(
            "KILL QUERY WHERE position(query, '{marker}') > 0 SYNC FORMAT TSV"
        ))
        .await
        .unwrap();
    let _ = within(slow).await;
    within(async {
        while writer.clickhouse.free() != (1, LEASED_BYTES / 1024) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(stored_rows(&admin, 186).await, "");
    assert_eq!(stored_rows(&admin, 185).await, once_each(1));
    writeln!(
        std::io::stdout().lock(),
        "every read permit held: partition 0 let go {} ms after the 504, once the attempt settled; \
         seed 186 stored nowhere",
        took.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Events queued as an asynchronous insert before a writer starts are flushed only after its start
/// (3 s after they were queued), through a view that makes the flush take about two seconds. The writer's startup waits for that
/// flush, reads the stored seeds after it ends, and finds the batch stored when it arrives again
/// with another: each position once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_starting_writer_waits_for_a_flush_of_entries_queued_before_it_started() {
    let direct = store_settings("late_flush");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    admin
        .select(&format!(
            "CREATE TABLE {db}.slow_sink (x UInt8) ENGINE = Null"
        ))
        .await
        .unwrap();
    admin
        .select(&format!(
            "CREATE MATERIALIZED VIEW {db}.slow TO {db}.slow_sink AS \
             SELECT sleepEachRow(1) AS x FROM {db}.observation_events"
        ))
        .await
        .unwrap();
    let seed = hex::encode([190u8; 16]);
    admin
        .select(&format!(
            "INSERT INTO {db}.observation_events (BatchSeed, Position, Timestamp) \
             SETTINGS async_insert = 1, wait_for_async_insert = 0, \
             async_insert_use_adaptive_busy_timeout = 0, async_insert_busy_timeout_max_ms = 3000 \
             VALUES (unhex('{seed}'), 0, fromUnixTimestamp64Nano({BASE})), (unhex('{seed}'), 1, fromUnixTimestamp64Nano({BASE}))"
        ))
        .await
        .unwrap();
    let queued = admin
        .select(&format!(
            "SELECT count() FROM system.asynchronous_inserts WHERE database = '{db}' FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(queued.trim(), "1", "queued before the writer starts");
    // The writer is made now, while the entry is still queued.
    let made = server_millis(&admin).await;
    let writer = leased_writer(direct.clone(), Duration::from_millis(20));
    let started = Instant::now();
    writer.clickhouse.combiner().unwrap();
    let both =
        [190, 191].map(|seed| store_typed(writer.clone(), seeded(seed, &[201, 202]), &[ONE_INT]));
    within(futures::future::join_all(both)).await;
    let wrote = started.elapsed();
    assert_eq!(stored_rows(&admin, 190).await, once_each(2));
    assert_eq!(stored_rows(&admin, 191).await, once_each(2));
    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let times = |filter: &str| {
        let (admin, filter) = (&admin, filter.to_string());
        async move {
            admin
                .select(&format!(
                    "SELECT query_id, toUnixTimestamp64Milli(query_start_time_microseconds), \
                     toUnixTimestamp64Milli(event_time_microseconds) FROM system.query_log \
                     WHERE type = 'QueryFinish' AND {filter} ORDER BY event_time_microseconds \
                     FORMAT TSV"
                ))
                .await
                .unwrap()
        }
    };
    let flush = times(&format!(
        "query_kind = 'AsyncInsertFlush' AND has(tables, '{db}.observation_events')"
    ))
    .await;
    let reads = times(&format!(
        "query LIKE 'SELECT hex(BatchSeed), count()%' AND has(databases, '{db}')"
    ))
    .await;
    let column = |text: &str, line: usize, index: usize| -> u64 {
        text.lines()
            .nth(line)
            .unwrap()
            .split('\t')
            .nth(index)
            .unwrap()
            .parse()
            .unwrap()
    };
    let (flush_start, flush_end) = (column(&flush, 0, 1), column(&flush, 0, 2));
    let first_read = column(&reads, 0, 1);
    assert!(
        flush_start > made,
        "the flush began after the writer was made: flush {flush} made {made} reads {reads}"
    );
    assert!(
        first_read >= flush_end,
        "the seeds were read after the flush ended"
    );
    writeln!(
        std::io::stdout().lock(),
        "late flush: entry queued before the start; writer made at {made}; flush {} \
         from {flush_start} to {flush_end} ({} ms); first seed read at {first_read}; both batches \
         written {} ms after the start; 190 and 191 once each",
        flush.lines().next().unwrap().split('\t').next().unwrap(),
        flush_end - flush_start,
        wrote.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// Isolates startup's wait for asynchronous work. Events are queued as an asynchronous insert
/// before a writer with a 2 s fence (a 2 s timeout and cap) is made, and stay queued past the fence (flushed 5 s after
/// they were queued, through a view that makes the flush of its rows take about two seconds). A
/// direct insert
/// started after the fence keeps running throughout. The writer reads no seed and writes no event
/// while the entry is queued or flushing, then finds the queued seed stored when it arrives again
/// with another, while the later direct insert still runs: each position once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_starting_writer_waits_for_entries_queued_past_its_fence_but_not_for_later_inserts() {
    use struct_observations::typed::EVENT_COLUMNS;

    let direct = store_settings("queued_past_fence");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let db = direct.database.clone();
    let seed = hex::encode([195u8; 16]);
    admin
        .select(&format!(
            "CREATE TABLE {db}.slow_sink (x UInt8) ENGINE = Null"
        ))
        .await
        .unwrap();
    admin
        .select(&format!(
            "CREATE MATERIALIZED VIEW {db}.slow TO {db}.slow_sink AS \
             SELECT sleepEachRow(1) AS x FROM {db}.observation_events \
             WHERE BatchSeed = unhex('{seed}')"
        ))
        .await
        .unwrap();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let relayed = ClickHouse::with_inserts(
        Settings {
            endpoint,
            timeout: Duration::from_secs(60),
            ..direct.clone()
        },
        8,
    )
    .unwrap();
    admin
        .select(&format!(
            "INSERT INTO {db}.observation_events (BatchSeed, Position, Timestamp) \
             SETTINGS async_insert = 1, wait_for_async_insert = 0, \
             async_insert_use_adaptive_busy_timeout = 0, async_insert_busy_timeout_max_ms = 5000 \
             VALUES (unhex('{seed}'), 0, fromUnixTimestamp64Nano({BASE})), (unhex('{seed}'), 1, fromUnixTimestamp64Nano({BASE}))"
        ))
        .await
        .unwrap();
    const FENCE: Duration = Duration::from_secs(2);
    let made = server_millis(&admin).await;
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                timeout: FENCE,
                ..direct.clone()
            },
            64,
            LEASED_BYTES,
        )
        .unwrap()
        .capping_deadlines(FENCE)
        .combining(waiting(Duration::from_millis(20))),
        catalogs: CatalogCache::default(),
    });
    let started = Instant::now();
    writer.clickhouse.combiner().unwrap();
    let both =
        [195, 196].map(|seed| store_typed(writer.clone(), seeded(seed, &[201, 202]), &[ONE_INT]));
    let both = tokio::spawn(futures::future::join_all(both));

    // Past the fence by ClickHouse's clock, the entry is still queued.
    let fence = made + FENCE.as_millis() as u64;
    while server_millis(&admin).await <= fence + 200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let queued_at_fence = admin
        .select(&format!(
            "SELECT count() FROM system.asynchronous_inserts WHERE database = '{db}' \
             AND table = 'observation_events' FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(queued_at_fence.trim(), "1", "queued past the fence");
    // A direct insert starts after the fence and runs on with half its body.
    relay.hold_bodies(0, 1);
    let later = {
        let rows = checked_with(&seeded(197, &[1]), &[ONE_INT])
            .missing_event_rows(&std::collections::HashSet::new())
            .unwrap();
        tokio::spawn(async move {
            relayed
                .insert_direct("observation_events", &EVENT_COLUMNS, false, rows.into())
                .await
                .unwrap();
        })
    };
    until(|| relay.holding() == 1).await;

    within(both).await.unwrap();
    let wrote = started.elapsed();
    let running = admin
        .select(&format!(
            "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
             AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(running.trim(), "1", "the later direct insert still runs");
    relay.release(true);
    within(later).await.unwrap();
    assert_eq!(stored_rows(&admin, 195).await, once_each(2));
    assert_eq!(stored_rows(&admin, 196).await, once_each(2));
    assert_eq!(stored_rows(&admin, 197).await, once_each(1));
    all_free(&writer).await;

    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let times = |filter: String| {
        let admin = &admin;
        async move {
            admin
                .select(&format!(
                    "SELECT toUnixTimestamp64Milli(query_start_time_microseconds), \
                     toUnixTimestamp64Milli(event_time_microseconds) FROM system.query_log \
                     WHERE type = 'QueryFinish' AND {filter} \
                     AND query_start_time_microseconds >= fromUnixTimestamp64Milli({made}) \
                     ORDER BY query_start_time_microseconds FORMAT TSV"
                ))
                .await
                .unwrap()
        }
    };
    let first = |text: &str, index: usize| -> u64 {
        text.lines()
            .next()
            .unwrap_or_else(|| panic!("no row: {text}"))
            .split('\t')
            .nth(index)
            .unwrap()
            .parse()
            .unwrap()
    };
    let flush = times(format!(
        "query_kind = 'AsyncInsertFlush' AND has(tables, '{db}.observation_events')"
    ))
    .await;
    let reads = times(format!(
        "query LIKE 'SELECT hex(BatchSeed), count()%' AND has(databases, '{db}')"
    ))
    .await;
    let writes = times(format!(
        "query_kind = 'Insert' AND query_id LIKE 'struct-observations-%' \
         AND has(tables, '{db}.observation_events')"
    ))
    .await;
    let (flush_start, flush_end) = (first(&flush, 0), first(&flush, 1));
    let (first_read, first_write) = (first(&reads, 0), first(&writes, 0));
    assert!(
        flush_start > fence,
        "the flush began past the fence: {flush}"
    );
    assert!(
        first_read >= flush_end && first_write >= flush_end,
        "no seed read or event write before the flush ended: flush {flush} reads {reads} writes {writes}"
    );
    writeln!(
        std::io::stdout().lock(),
        "queued past the fence: writer made at {made}, fence {fence}; entry still queued at the \
         fence; flush from {} to {} ms after the start; a direct insert started after the fence \
         still ran when both batches were written; first seed read {} ms and first event write {} \
         ms after the start; both written {} ms after; 195, 196 and 197 once each, permits and \
         bytes free",
        flush_start - made,
        flush_end - made,
        first_read - made,
        first_write - made,
        wrote.as_millis()
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// A [`SharedSeeds`] whose answers take as long, and say, what the test sets, one per call, then
/// `New` at once; it records when each call began.
#[derive(Default)]
struct TimedSeeds {
    script: Mutex<std::collections::VecDeque<(Duration, Option<Elsewhere>)>>,
    calls: Mutex<Vec<(Instant, Vec<[u8; 16]>)>>,
    held: Mutex<std::collections::HashSet<[u8; 16]>>,
}

impl SharedSeeds for TimedSeeds {
    fn before_write<'a>(
        &'a self,
        seeds: &'a [[u8; 16]],
    ) -> BoxFuture<'a, Result<Vec<Elsewhere>, String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((Instant::now(), seeds.to_vec()));
            let next = self.script.lock().unwrap().pop_front();
            let (delay, answer) = next.unwrap_or((Duration::ZERO, Some(Elsewhere::New)));
            tokio::time::sleep(delay).await;
            let answer = answer.ok_or_else(|| "unavailable".to_string())?;
            if answer != Elsewhere::Writing {
                self.held.lock().unwrap().extend(seeds.iter().copied());
            }
            Ok(vec![answer; seeds.len()])
        })
    }

    fn done(&self, seed: [u8; 16]) {
        self.held.lock().unwrap().remove(&seed);
    }
}

/// The group wait counted from the first batch's arrival, through a writer with a one-second wait,
/// a provider whose answers are delayed, and the store suite's ClickHouse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_groups_wait_counts_from_its_first_batchs_arrival_through_a_delayed_provider() {
    let direct = store_settings("arrival_wait");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    observation_tables(&admin).await;
    let provider = Arc::new(TimedSeeds::default());
    let writer = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(direct.clone(), 64, LEASED_BYTES)
            .unwrap()
            .capping_deadlines(TEST_DEADLINES)
            .combining(waiting(Duration::from_secs(1)))
            .sharing(provider.clone()),
        catalogs: CatalogCache::default(),
    });
    within(store_typed(writer.clone(), seeded(200, &[1]), &[ONE_INT])).await;
    let script = |steps: &[(u64, Option<Elsewhere>)]| {
        let mut script = provider.script.lock().unwrap();
        script.extend(
            steps
                .iter()
                .map(|(ms, answer)| (Duration::from_millis(*ms), *answer)),
        );
    };
    let send = |seed: u8| {
        let writer = writer.clone();
        let arrived = Instant::now();
        (
            arrived,
            tokio::spawn(store_typed(writer, seeded(seed, &[201, 202]), &[ONE_INT])),
        )
    };
    // When the provider was asked about `seed`, each time, after `since`.
    let asked = |seed: u8, since: Instant| -> Vec<u64> {
        provider
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, seeds)| seeds.contains(&[seed; 16]))
            .map(|(at, _)| at.duration_since(since).as_millis() as u64)
            .collect()
    };
    let near = |got: u64, want: u64| got >= want && got <= want + 150;
    let mut report = Vec::new();

    // 1. A short check: batch 201's group forms a second after it arrived; batch 202 arrives
    //    while that check runs, and its group forms a second after it arrived, not after the check.
    script(&[(300, Some(Elsewhere::New)), (0, Some(Elsewhere::New))]);
    let (t0, first) = send(201);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (t1, second) = send(202);
    within(first).await.unwrap();
    within(second).await.unwrap();
    let (a, b) = (asked(201, t0), asked(202, t1));
    assert!(
        near(a[0], 1000) && near(b[0], 1000),
        "short check: {a:?} {b:?}"
    );
    report.push(format!("short check: 201 formed {} ms after it arrived, 202 (arrived during the 300 ms check) {} ms after", a[0], b[0]));

    // 2. A check longer than the wait: batch 204 arrives 200 ms into a 1.5 s check, and its group
    //    forms as soon as the check ends, its wait already spent.
    script(&[(1500, Some(Elsewhere::New)), (0, Some(Elsewhere::New))]);
    let (t2, third) = send(203);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (t3, fourth) = send(204);
    within(third).await.unwrap();
    within(fourth).await.unwrap();
    let (c, d) = (asked(203, t2), asked(204, t3));
    assert!(near(c[0], 1000), "long check: {c:?}");
    assert!(near(d[0], 1300), "formed when the check ended: {d:?}");
    report.push(format!("long check: 203 formed at {} ms; 204 (arrived 200 ms into a 1.5 s check) at {} ms, as the check ended", c[0], d[0]));

    // 3. Another writer is writing batch 205's seed, then the provider fails, then gives it: put
    //    back after each answer and its backoff (50, then 100 ms), keeping its arrival, so each
    //    later group forms at once. Batch 206 arrives meanwhile and waits its own second.
    script(&[
        (300, Some(Elsewhere::Writing)),
        (300, None),
        (300, Some(Elsewhere::New)),
    ]);
    let (t4, fifth) = send(205);
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let (t5, sixth) = send(206);
    within(fifth).await.unwrap();
    within(sixth).await.unwrap();
    let (e, f) = (asked(205, t4), asked(206, t5));
    assert_eq!(e.len(), 3, "{e:?}");
    assert!(
        near(e[0], 1000) && near(e[1], 1350) && near(e[2], 1750),
        "requeued: {e:?}"
    );
    report.push(format!(
        "requeued: 205 asked at {e:?} ms after it arrived; 206 at {f:?} ms after"
    ));

    // 4. After an idle spell, a batch waits a whole second again.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (t6, seventh) = send(207);
    within(seventh).await.unwrap();
    let g = asked(207, t6);
    assert!(near(g[0], 1000), "after idle: {g:?}");
    report.push(format!("after 3 s idle: 207 formed at {} ms", g[0]));

    for seed in 201..=207 {
        assert_eq!(stored_rows(&admin, seed).await, once_each(2), "seed {seed}");
    }
    assert!(
        provider.held.lock().unwrap().is_empty(),
        "every seed given back"
    );
    all_free(&writer).await;
    writeln!(
        std::io::stdout().lock(),
        "arrival wait: {}; every position once, every seed given back, permits and bytes free",
        report.join("; ")
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {} SYNC", direct.database))
        .await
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
        .capping_deadlines(TEST_DEADLINES)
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

/// A deployment's leading columns of types a `Native` block does not hold, `DateTime64(9, 'UTC')`
/// and an `Enum8` with quoted names, ahead of an event with a field after the eighth: the combined
/// writer sends the batch's rows as they were written, in one RowBinary insert, and ClickHouse
/// stores the leading values, the head and the tail.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn a_wide_event_after_leading_columns_of_quoted_types_is_stored_in_one_insert() {
    use struct_observations::combine::Written;
    use struct_observations::typed::{columns, EVENT_TAIL_COLUMNS};

    const LEADING: &[(&str, &str)] = &[
        ("OwnerTime", "DateTime64(9, 'UTC')"),
        ("Kind", "Enum8('it\\'s' = 1, 'back\\\\slash' = 2)"),
    ];
    // 2026-01-02 03:04:05.123456789 UTC, and the enum's second value.
    const AT: i64 = 1_767_323_045_123_456_789;
    let settings = store_settings("wide_quoted");
    let writer = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(20)));
    let db = settings.database.clone();
    writer
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let all = columns(LEADING, &EVENT_TAIL_COLUMNS);
    let declared = all
        .iter()
        .map(|(name, ty)| format!("`{name}` {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    writer
        .select(&format!(
            "CREATE TABLE {db}.observation_events ({declared}, \
             IngestedAt DateTime64(9) DEFAULT now64(9)) ENGINE = MergeTree \
             PARTITION BY toDate(Timestamp) ORDER BY (OwnerTime, Kind, ServiceName, \
             toStartOfInterval(Timestamp, INTERVAL 10 SECOND), EncodingId, Timestamp)"
        ))
        .await
        .unwrap();

    let (batch, texts) = wide_events(33, &[9]);
    let definitions: HashMap<[u8; 32], Arc<Definition>> = texts
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    let mut values = AT.to_le_bytes().to_vec();
    values.push(2);
    let processed = process::process(
        &batch,
        Origin::default(),
        Prefix {
            columns: LEADING,
            values,
        },
        &definitions,
        struct_observation_codec::MAX_OTLP_BYTES,
    );
    assert!(processed.refused.is_empty());
    assert_eq!(processed.event_columns(), EVENT_TAIL_COLUMNS);
    let combiner = writer.combiner().unwrap();
    let held = writer
        .reserve(processed.event_insert_bytes(0))
        .await
        .unwrap();
    let mut rows = processed.event_rows().unwrap();
    rows.held = Some(held);
    let since = now_micros();
    let written = within(combiner.write(&all, rows)).await;
    assert!(matches!(written, Written::Stored));

    let stored = writer
        .select(&format!(
            "SELECT toString(OwnerTime), toString(Kind), StatePack, Int1, Float1, Bools, Str1, \
             TailStates, TailInts, TailFloats, TailBools, TailStrs \
             FROM {db}.observation_events FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        stored,
        format!(
            "2026-01-02 03:04:05.123456789\tback\\\\slash\t{}\n",
            wide_row(9)
        )
    );
    writer.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = writer
        .select(&format!(
            "SELECT position(query, 'FORMAT Native') > 0, written_rows FROM system.query_log \
             WHERE type = 'QueryFinish' AND query_kind = 'Insert' AND has(databases, '{db}') \
             AND toUnixTimestamp64Micro(query_start_time_microseconds) >= {since} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(inserts, "0\t1\n", "one RowBinary insert of the one event");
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

/// A batch of one event under each of `widths`' [`wide_definition`]s, at positions 0, 1, ...: in
/// each, field 30 (a float) is `null`, field 32 (a string) cut and field 41 (an int) `missing`.
/// Also the definitions and what ClickHouse returns for each row, as [`wide_span_row`] does.
fn unusable_wide_events(seed: u8, widths: &[usize]) -> (Vec<u8>, Vec<String>, Vec<String>) {
    let header = BatchHeader {
        seed: [seed; 16],
        ..header()
    };
    let texts: Vec<String> = (0..128).map(|i| format!("v{i}")).collect();
    let definitions: Vec<String> = widths.iter().map(|width| wide_definition(*width)).collect();
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let mut rows = Vec::new();
    for (text, width) in definitions.iter().zip(widths) {
        let fields: Vec<(String, &str)> = (0..*width)
            .map(|i| {
                (
                    format!("f{}", i + 1),
                    ["int", "float", "bool", "string"][i % 4],
                )
            })
            .collect();
        let definition = EncodingDefinition::from_json(text.as_bytes()).unwrap();
        let slot = encoder
            .add_event_definition(&definition, &binding("obs_wide"))
            .unwrap();
        let values: Vec<FieldValue<'_>> = fields
            .iter()
            .enumerate()
            .map(|(i, (_, kind))| wide_span_value(i, kind, &texts[i]))
            .collect();
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &values,
            })
            .unwrap();
        rows.push(format!(
            "-3\t1.25\t1\tv3\t{}",
            wide_span_row(&fields, &texts)
        ));
    }
    (
        encoder.finish(&Trailer::default()).unwrap(),
        definitions,
        rows,
    )
}

/// The combined writer, as the open-source consumer runs it: two batches with fields after the
/// eighth, holding null, cut and missing tail fields, arrive together, then a narrow batch. The two
/// wide batches are stored in one RowBinary insert of both batches' rows as written, the narrow one
/// in its own `Native` insert, each position once with exact head and tail values and states, and
/// each batch acknowledged once stored. When the answer to a joined wide insert is lost after
/// ClickHouse stored it, neither batch is acknowledged until the attempt has settled and the stored
/// positions confirm every row, and nothing is stored twice; a batch delivered again stores nothing
/// more, and the whole 16 MiB budget is free once the consumer drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn wide_batches_joined_in_one_insert_beside_a_native_one_are_stored_once_in_clickhouse() {
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};
    const BUDGET: usize = 16 << 20;
    const KIB: usize = BUDGET / 1024;

    let direct = store_settings("joined_wide");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let columns = EVENT_TAIL_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    admin
        .select(&format!("DROP TABLE {db}.observation_events SYNC"))
        .await
        .unwrap();
    admin
        .select(&format!(
            "CREATE TABLE {db}.observation_events ({columns}, \
             IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             ORDER BY (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::with_bounds(
            Settings {
                endpoint,
                ..direct.clone()
            },
            5,
            BUDGET,
        )
        .unwrap()
        .capping_deadlines(TEST_DEADLINES)
        .combining(waiting(Duration::from_millis(500)).within(BUDGET)),
        catalogs: CatalogCache::default(),
    });
    let (_stand, stand_endpoint) = stand().await;

    const FIRST: &[usize] = &[8, 9, 121];
    const SECOND: &[usize] = &[121, 8, 9, 121];
    const NARROW: &[usize] = &[8, 8];
    let (_, definitions, _) = unusable_wide_events(0, FIRST);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let (sender, source) = channel(1 << 24);
    let consumer = consume_knowing(
        &stand_endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        std::future::pending(),
        &known,
    );
    let rows = |seed: u8| {
        let (admin, db) = (&admin, &db);
        async move {
            admin
                .select(&format!(
                    "SELECT Int1, Float1, Bools, Str1, StatePack, TailStates, TailInts, \
                     TailFloats, TailBools, TailStrs FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) \
                     ORDER BY Position FORMAT TSV"
                ))
                .await
                .unwrap()
        }
    };
    let inserts = || {
        let (admin, db) = (&admin, &db);
        async move {
            admin.select("SYSTEM FLUSH LOGS").await.unwrap();
            admin
                .select(&format!(
                    "SELECT if(position(query, 'FORMAT Native') > 0, 'Native', \
                     if(position(query, 'FORMAT RowBinaryWithNamesAndTypes') > 0, 'RowBinary', \
                     '?')), written_rows FROM system.query_log WHERE type = 'QueryFinish' \
                     AND query_kind = 'Insert' \
                     AND position(query, '`{db}`.`observation_events`') > 0 \
                     ORDER BY event_time_microseconds FORMAT TSV"
                ))
                .await
                .unwrap()
        }
    };
    let check = |seed: u8, widths: &'static [usize]| {
        let rows = &rows;
        let admin = &admin;
        async move {
            let (_, _, expected) = unusable_wide_events(seed, widths);
            assert_eq!(stored_rows(admin, seed).await, once_each(widths.len()));
            assert_eq!(
                rows(seed).await.lines().collect::<Vec<_>>(),
                expected,
                "{seed}"
            );
        }
    };

    // Two wide batches together: one RowBinary insert of the seven wide rows. The consumer hands
    // batches to the writer in any order, and a group closes at a batch of other columns, so the
    // narrow batch follows once both are stored: one Native insert of its two rows.
    let (a, _, _) = unusable_wide_events(0x71, FIRST);
    let (b, _, _) = unusable_wide_events(0x72, SECOND);
    let (n, _, _) = unusable_wide_events(0x73, NARROW);
    assert_eq!(checked_with(&n, &known).event_columns(), EVENT_COLUMNS);
    let acks = [
        sender.send(a.clone(), 1_800_000_000_000).await.unwrap(),
        sender.send(b, 1_800_000_000_000).await.unwrap(),
    ];
    for ack in acks {
        assert_eq!(within(ack).await, Ok(()));
    }
    let ack = sender.send(n, 1_800_000_000_000).await.unwrap();
    assert_eq!(within(ack).await, Ok(()));
    check(0x71, FIRST).await;
    check(0x72, SECOND).await;
    check(0x73, NARROW).await;
    let mut sent = inserts()
        .await
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    sent.sort();
    assert_eq!(sent, ["Native\t2", "RowBinary\t7"]);

    // The answer to the next joined wide insert is lost after ClickHouse stored it: neither batch
    // is acknowledged until the attempt has settled and the stored positions confirm every row,
    // and each row is stored once.
    relay.arm(1);
    let c_ack = tokio::spawn(
        sender
            .send(unusable_wide_events(0x74, FIRST).0, 1_800_000_000_000)
            .await
            .unwrap(),
    );
    let d_ack = tokio::spawn(
        sender
            .send(unusable_wide_events(0x75, SECOND).0, 1_800_000_000_000)
            .await
            .unwrap(),
    );
    until(|| relay.holding() == 1).await;
    assert_eq!(stored_rows(&admin, 0x74).await, once_each(FIRST.len()));
    assert_eq!(stored_rows(&admin, 0x75).await, once_each(SECOND.len()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!c_ack.is_finished() && !d_ack.is_finished());
    relay.release(false);
    assert_eq!(within(c_ack).await.unwrap(), Ok(()));
    assert_eq!(within(d_ack).await.unwrap(), Ok(()));
    check(0x74, FIRST).await;
    check(0x75, SECOND).await;

    // The first batch delivered again stores nothing more.
    let again = sender.send(a, 1_800_000_000_000).await.unwrap();
    assert_eq!(within(again).await, Ok(()));
    check(0x71, FIRST).await;

    drop(sender);
    within(consumer).await.unwrap();
    until(|| free_kib(&typed.clickhouse, KIB) == KIB).await;
    let all = inserts().await;
    assert!(!all.contains('?'), "{all}");
    writeln!(
        std::io::stdout().lock(),
        "joined wide batches: inserts (format, rows) in order:\n{all}"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}

/// The writer without a combiner, the one the consumer on Kafka runs: a mixed batch of 8-, 9- and
/// 121-field events with null, cut and missing tail fields goes through the real loop to the store
/// suite's ClickHouse as one whole RowBinary insert naming the tail columns. A refused first insert
/// and an answer lost after ClickHouse stored the rows are each sent again in the same bytes; the
/// batch is acknowledged only once stored, every position holds one row, a redelivery in the same
/// layout stores nothing more, and the insert bytes are all free afterwards. A batch whose narrow
/// events were stored before in the head layout, as by a version that refused its wide events,
/// stores those narrow events a second time, as the upgrade guide says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn without_a_combiner_wide_event_batches_are_resent_whole_in_the_same_bytes() {
    use struct_observations::typed::{EVENT_COLUMNS, EVENT_TAIL_COLUMNS};
    const KIB: usize = INSERT_BYTES_IN_FLIGHT / 1024;

    let direct = store_settings("no_combiner_wide");
    let admin = ClickHouse::with_inserts(direct.clone(), 8).unwrap();
    let db = direct.database.clone();
    observation_tables(&admin).await;
    let columns = EVENT_TAIL_COLUMNS
        .iter()
        .map(|(name, ty)| format!("{name} {ty}"))
        .collect::<Vec<_>>()
        .join(", ");
    admin
        .select(&format!("DROP TABLE {db}.observation_events SYNC"))
        .await
        .unwrap();
    admin
        .select(&format!(
            "CREATE TABLE {db}.observation_events ({columns}, \
             IngestedAt DateTime64(9) DEFAULT now64(9), \
             INDEX idx_batch_seed BatchSeed TYPE bloom_filter(0.001) GRANULARITY 1) \
             ENGINE = MergeTree PARTITION BY toDate(Timestamp) \
             ORDER BY (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
             EncodingId, Timestamp) SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
    let (relay, endpoint) = Relay::start(&direct.endpoint).await;
    let typed = Arc::new(TypedWriter {
        clickhouse: ClickHouse::new(Settings {
            endpoint,
            ..direct.clone()
        })
        .unwrap(),
        catalogs: CatalogCache::default(),
    });
    assert!(typed.clickhouse.combiner().is_none());
    let (_stand, stand_endpoint) = stand().await;

    let widths = [8, 9, 121, 8, 121];
    let (_, definitions, expected) = unusable_wide_events(0, &widths);
    let known: Vec<&str> = definitions.iter().map(String::as_str).collect();
    let (sender, source) = channel(1 << 24);
    let consumer = consume_knowing(
        &stand_endpoint,
        source,
        run::Window::UNBOUNDED,
        typed.clone(),
        std::future::pending(),
        &known,
    );
    let rows = |seed: u8| {
        let (admin, db) = (&admin, &db);
        async move {
            admin
                .select(&format!(
                    "SELECT Int1, Float1, Bools, Str1, StatePack, TailStates, TailInts, \
                     TailFloats, TailBools, TailStrs FROM {db}.observation_events \
                     WHERE BatchSeed = unhex(repeat('{seed:02x}', 16)) \
                     ORDER BY Position FORMAT TSV"
                ))
                .await
                .unwrap()
        }
    };
    let body = |request: &[u8]| {
        let at = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        request[at + 4..].to_vec()
    };
    let tail_insert = |target: &str, body: &[u8]| {
        assert!(
            target.contains("FORMAT RowBinaryWithNamesAndTypes"),
            "{target}"
        );
        let named = column_names(body);
        for (name, _) in &EVENT_TAIL_COLUMNS[EVENT_COLUMNS.len()..] {
            assert!(named.iter().any(|n| n == name), "{name} in {named:?}");
        }
    };

    // The first insert is refused before it reaches ClickHouse; the writer sends it again.
    let (refused, _, _) = unusable_wide_events(61, &widths);
    relay.hold_requests_answering_504(0, 1);
    let ack = sender
        .send(refused.clone(), 1_800_000_000_000)
        .await
        .unwrap();
    assert_eq!(within(ack).await, Ok(()));
    let sent = relay.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "the refused insert was not sent on");
    assert_eq!(relay.held_bodies.lock().unwrap().len(), 1);
    let held = relay.held_bodies.lock().unwrap()[0].clone();
    assert_eq!(body(&sent[0].request), held, "sent again in the same bytes");
    tail_insert(&sent[0].target, &held);
    assert_eq!(stored_rows(&admin, 61).await, once_each(widths.len()));
    assert_eq!(rows(61).await.lines().collect::<Vec<_>>(), expected);
    relay.release(false);

    // ClickHouse stores the next insert, and its answer is lost: the batch waits, unacknowledged,
    // until the insert sent again in the same bytes is answered; ClickHouse stores nothing more.
    let (lost, _, _) = unusable_wide_events(62, &widths);
    relay.arm(1);
    let ack = tokio::spawn(sender.send(lost.clone(), 1_800_000_000_000).await.unwrap());
    until(|| relay.holding() == 1).await;
    assert_eq!(stored_rows(&admin, 62).await, once_each(widths.len()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !ack.is_finished(),
        "not acknowledged while the answer is held"
    );
    relay.release(false);
    assert_eq!(within(ack).await.unwrap(), Ok(()));
    let sent = relay.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "the lost insert and its second attempt");
    assert_eq!(body(&sent[1].request), body(&sent[2].request));
    tail_insert(&sent[2].target, &body(&sent[2].request));
    assert_eq!(stored_rows(&admin, 62).await, once_each(widths.len()));
    assert_eq!(rows(62).await.lines().collect::<Vec<_>>(), expected);

    // Delivered again in the same layout, the batch is written in the same bytes, stored once.
    let again = sender.send(lost, 1_800_000_000_000).await.unwrap();
    assert_eq!(within(again).await, Ok(()));
    let sent = relay.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 4);
    assert_eq!(body(&sent[3].request), body(&sent[2].request));
    assert_eq!(stored_rows(&admin, 62).await, once_each(widths.len()));

    // Its narrow events stored before in the head layout, by a writer that left out the wide ones,
    // the batch is a different insert: the narrow events at positions 0 and 3 are stored twice.
    let (earlier, _, _) = unusable_wide_events(63, &widths);
    let narrow_only = [known[0]];
    let processed = checked_with(&earlier, &narrow_only);
    assert_eq!(processed.event_columns(), EVENT_COLUMNS);
    run::write_typed(&typed, &processed, Instant::now()).await;
    assert_eq!(stored_rows(&admin, 63).await, "0\t1\n3\t1\n");
    let replay = sender.send(earlier, 1_800_000_000_000).await.unwrap();
    assert_eq!(within(replay).await, Ok(()));
    assert_eq!(
        stored_rows(&admin, 63).await,
        "0\t2\n1\t1\n2\t1\n3\t2\n4\t1\n"
    );

    drop(sender);
    within(consumer).await.unwrap();
    until(|| free_kib(&typed.clickhouse, KIB) == KIB).await;
    writeln!(
        std::io::stdout().lock(),
        "no combiner: a refused insert and a lost answer each sent again in the same bytes, \
         5 rows stored once each with exact tail values and states; a same-layout redelivery \
         stored nothing more; narrow events stored before in the head layout stored twice"
    )
    .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}
