//! One installation's consumer end to end, in one process: batches sent through the channel, the
//! real loop, and a stand-in for ClickHouse and the collector that records every request and can
//! refuse or hold the requests for one table or path.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use struct_observation_codec::format2::{
    AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, Value};
use struct_observations::channel::{channel, ChannelSource, NotAcknowledged, SendError};
use struct_observations::clickhouse::{
    CatalogCache, ClickHouse, Flush, Settings, INSERTS_IN_FLIGHT, INSERT_BYTES_IN_FLIGHT,
};
use struct_observations::collector::CollectorSink;
use struct_observations::dead_letter_table::{self, ClickHouseDeadLetters};
use struct_observations::deadletter::{self, Kept, Reader};
use struct_observations::installation::{Installation, InstallationCounts};
use struct_observations::run::{self, TypedWriter};
use struct_observations::store::MemoryEncodings;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinHandle;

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
    fail: Arc<Mutex<HashMap<String, usize>>>,
    held: Arc<Mutex<Option<String>>>,
    /// Never given a permit: closing it lets every held request go at once.
    gate: Arc<Semaphore>,
    holding: Arc<AtomicUsize>,
    most_held: Arc<AtomicUsize>,
}

impl Stand {
    fn new() -> Self {
        Self {
            received: Arc::default(),
            fail: Arc::default(),
            held: Arc::default(),
            gate: Arc::new(Semaphore::new(0)),
            holding: Arc::default(),
            most_held: Arc::default(),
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
                if stand.holds(&key) {
                    let now = stand.holding.fetch_add(1, Ordering::SeqCst) + 1;
                    stand.most_held.fetch_max(now, Ordering::SeqCst);
                    // The gate has no permits: the wait ends when it is closed.
                    let _ = stand.gate.acquire().await;
                    stand.holding.fetch_sub(1, Ordering::SeqCst);
                }
                let status = if !stand.fails(&key) {
                    stand.received.lock().unwrap().push(request);
                    "200 OK"
                } else if request.table().is_some() {
                    "500 Internal Server Error"
                } else {
                    "503 Service Unavailable"
                };
                let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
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
    let settings = settings(endpoint);
    let store = MemoryEncodings::new();
    store.insert(ONE_INT).unwrap();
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

/// The stored rows of `observation_dead_letters`: reason, kind and envelope.
fn dead_letter_rows(stand: &Stand) -> Vec<(String, u8, Vec<u8>)> {
    let header_len =
        struct_observations::typed::names_and_types(&[], &dead_letter_table::COLUMNS).len();
    stand
        .inserts_into(dead_letter_table::TABLE)
        .iter()
        .map(|request| {
            let mut row = Reader(&request.body[header_len..]);
            row.take(8).unwrap();
            let reason = row.text().unwrap().to_string();
            let kind = row.u8().unwrap();
            (reason, kind, row.bytes().unwrap().to_vec())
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
    let definition = EncodingDefinition::from_json(definition.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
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
    until(|| stand.holding() == dead_letter_table::INSERTS_IN_FLIGHT).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        stand.most_held(),
        dead_letter_table::INSERTS_IN_FLIGHT,
        "no more dead-letter inserts in flight than the table allows"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut acknowledgement)
            .await
            .is_err(),
        "not acknowledged while its dead letters are unwritten"
    );

    // The held inserts are answered, the first five with an error, and written again.
    stand.fail_next(dead_letter_table::TABLE, 5);
    stand.release();
    assert_eq!(within(acknowledgement).await, Ok(()));
    assert_eq!(stand.failures_left(dead_letter_table::TABLE), 0);
    let letters = dead_letter_rows(&stand);
    assert_eq!(letters.len(), 300, "every dead letter stored, each once");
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
