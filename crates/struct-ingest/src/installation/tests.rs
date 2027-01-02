//! One installation through the real router: its keys, the in-process queue for all-native
//! batches, compact batches against its definitions, and the limits that protect the process.
//! The collector is a stand-in; everything else is the pipeline as it runs.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
    Router,
};
use struct_observation_codec::{
    decode_to_otlp, format2, BatchEncoder, BatchHeader, Binding, EncodingDefinition, FieldValue,
    Value, MAX_OTLP_BYTES,
};
use tower::ServiceExt;
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

use super::*;
use crate::in_process::{self, Records};
use crate::limits::{MAX_DECOMPRESSED_BODY_SIZE, QUEUE_ADMISSION_PERCENT, WIRE_BODY_LIMIT};
use crate::native_batches::{self, TOPIC};
use crate::observations::{Definitions, BATCHES_PATH, ERROR_HEADER};
use crate::queue::RecordQueue;
use crate::routes::router;
use crate::server::{stop, Drain, FLUSH_TIMEOUT};
use crate::sink::Sink;
use crate::state::Ingest;
use crate::telemetry::{log_queue_full_refusals, log_refusals, log_totals};

const KEY: &str = "pk-installation-key";
const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const OTHER: &str = r#"{"version":1,"kind":"event","definition_id":"def_other","output_id":"out_other","event_name":"other","severity":"WARN","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const BASE: u64 = 1_800_000_000_000_000_000;
const BINDING: Binding<'static> = Binding {
    observation_id: "obs_1",
    overlay_id: None,
    publication_revision: 104,
    code_function_name: None,
    code_file_path: None,
    code_line_number: None,
};

struct Harness {
    app: Router,
    state: Arc<Ingest<Installation>>,
    keys: Arc<InMemoryKeys>,
    records: Option<Records>,
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn definitions() -> Arc<InMemoryDefinitions> {
    let definitions = InMemoryDefinitions::new();
    definitions.add(ONE_INT.as_bytes()).unwrap();
    Arc::new(definitions)
}

/// One installation with `KEY`, OTLP to `collector`, all-native batches to an in-process queue,
/// and at most `max_in_flight` requests at once.
async fn installation(collector: &MockServer, max_in_flight: usize) -> Harness {
    let (queue, records) = in_process::channel(4 * 1024 * 1024, Duration::from_millis(200));
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: Arc::new(queue),
    };
    let mut harness = installation_on(sink, max_in_flight).await;
    harness.records = Some(records);
    harness
}

async fn installation_on(sink: Sink, max_in_flight: usize) -> Harness {
    let keys = Arc::new(InMemoryKeys::new([KEY]));
    let state = Arc::new(Ingest::new(
        Installation::new(keys.clone()),
        sink,
        Definitions::new(definitions(), None),
        max_in_flight,
        true,
    ));
    // What the watcher's first check finds: the receiver is there.
    if let Some(queue) = state.sink.batch_queue() {
        native_batches::check_topic(queue.as_ref(), &state.native_topic_ready).await;
    }
    Harness {
        app: router(state.clone()),
        state,
        keys,
        records: None,
    }
}

async fn accepting_collector() -> MockServer {
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&collector)
        .await;
    collector
}

fn post(path: &str, content_type: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Request<Body> {
    let mut request = Request::post(path)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(
            axum::http::HeaderName::try_from(*name).unwrap(),
            value.parse().unwrap(),
        );
    }
    request
}

async fn send(harness: &Harness, request: Request<Body>) -> Response {
    harness.app.clone().oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8_lossy(&body).into_owned()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// A minimal valid OTLP protobuf traces request: one span named "probe".
fn proto_traces() -> Vec<u8> {
    let span = [&[0x2a, 0x05][..], b"probe"].concat();
    let scope_spans = [&[0x12, span.len() as u8][..], &span].concat();
    let resource_spans = [&[0x12, scope_spans.len() as u8][..], &scope_spans].concat();
    [&[0x0a, resource_spans.len() as u8][..], &resource_spans].concat()
}

fn definition(json: &str) -> EncodingDefinition {
    EncodingDefinition::from_json(json.as_bytes()).unwrap()
}

/// A compact (`SOC1`) batch of one-integer records against `json`.
fn compact_batch(json: &str, values: &[i64]) -> Vec<u8> {
    const HEADER: BatchHeader<'static> = BatchHeader {
        stream_id: [7; 16],
        sequence: 42,
        seed: [9; 16],
        base_time_ns: BASE,
        resource: &[("service.name", Value::Str("acme-api"))],
        schema_url: "https://opentelemetry.io/schemas/1.37.0",
    };
    let mut encoder = BatchEncoder::new(&HEADER, MAX_OTLP_BYTES).unwrap();
    let slot = encoder.add_definition(&definition(json), &BINDING).unwrap();
    for (i, value) in values.iter().enumerate() {
        encoder
            .add_record(
                slot,
                BASE + i as u64,
                None,
                &[FieldValue::Value(Value::Int(*value))],
            )
            .unwrap();
    }
    encoder.finish().unwrap()
}

/// Text that gzip barely shrinks: `len` letters from a fixed pseudo-random sequence.
fn noise(len: usize, seed: u64) -> String {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(b'a' + (state % 26) as u8)
        })
        .collect()
}

/// The smallest `n` for which `size(n)` passes `limit`, searched between `low` and `high`.
fn first_past(
    limit: usize,
    mut low: usize,
    mut high: usize,
    size: impl Fn(usize) -> usize,
) -> usize {
    assert!(size(low) <= limit && size(high) > limit);
    while high - low > 1 {
        let mid = (low + high) / 2;
        if size(mid) > limit {
            high = mid;
        } else {
            low = mid;
        }
    }
    high
}

/// An all-native (`SOC2`) batch of `records` one-integer events.
fn native_batch(records: usize) -> Vec<u8> {
    let resource = [(
        "service.name",
        format2::AttributeValue::Scalar(Value::Str("acme-api")),
    )];
    let header = format2::BatchHeader {
        stream_id: [7; 16],
        sequence: 43,
        seed: [9; 16],
        base_time_ns: BASE,
        resource: &resource,
        resource_schema_url: "https://opentelemetry.io/schemas/1.37.0",
        scope: format2::Scope {
            name: "struct.capture",
            ..format2::Scope::default()
        },
    };
    let mut encoder = format2::BatchEncoder::new(&header).unwrap();
    let slot = encoder
        .add_event_definition(&definition(ONE_INT), &BINDING)
        .unwrap();
    for i in 0..records {
        encoder
            .add_event(&format2::Event {
                slot,
                time_unix_nano: BASE + i as u64,
                trace: None,
                enclosing_span_id: None,
                fields: &[FieldValue::Value(Value::Int(i as i64))],
            })
            .unwrap();
    }
    encoder.finish(&format2::Trailer::default()).unwrap()
}

#[tokio::test]
async fn otlp_with_the_installations_key_is_forwarded_with_nothing_added() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    // The pipeline passes this through to KeyCheck. The real store verifies the signature.
    let api_key = "sk-v1.installation.k1.nonce.tag";
    harness.keys.add(api_key);
    for headers in [
        [("x-struct-ingest-key", KEY)],
        [("authorization", "Bearer pk-installation-key")],
        [("x-struct-ingest-key", api_key)],
        [("authorization", "bEaReR  sk-v1.installation.k1.nonce.tag ")],
    ] {
        let response = send(
            &harness,
            post(
                "/v1/traces",
                "application/x-protobuf",
                &headers,
                proto_traces(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    // Gzip is undone before the forward, as for any sender.
    let response = send(
        &harness,
        post(
            "/v1/logs",
            "application/json",
            &[("x-struct-ingest-key", KEY), ("content-encoding", "gzip")],
            gzip(br#"{"resourceLogs": []}"#),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let forwarded = collector.received_requests().await.unwrap();
    assert_eq!(forwarded.len(), 5);
    assert_eq!(forwarded[4].body, br#"{"resourceLogs": []}"#);
    for request in &forwarded {
        // The content type and nothing of the sender's: no key, no header naming anyone.
        let names: Vec<&str> = request
            .headers
            .keys()
            .map(|name| name.as_str())
            .filter(|name| name.starts_with("x-") || *name == "authorization")
            .collect();
        assert!(names.is_empty(), "{names:?}");
    }
}

#[test]
fn signed_keys_are_logged_only_by_scheme() {
    assert_eq!(key_for_logs("sk-v1.installation.k1.nonce.tag"), "sk-v1.");
    assert_eq!(key_for_logs("sk-v1.malformed"), "sk-v1.");
    assert_eq!(key_for_logs("pk-v2.installation.k1.nonce.tag"), "pk-v2.");
    assert_eq!(key_for_logs(KEY), "pk-insta");
}

#[tokio::test]
async fn a_wrong_or_missing_key_is_refused_before_anything_is_decoded() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    // Not gzip at all: decoding it would be a 400, and the key check comes first.
    let not_gzip = |headers: &[(&str, &str)]| {
        let mut all = vec![("content-encoding", "gzip")];
        all.extend_from_slice(headers);
        post(
            "/v1/traces",
            "application/x-protobuf",
            &all,
            b"not gzip at all".to_vec(),
        )
    };
    let wrong = send(&harness, not_gzip(&[("x-struct-ingest-key", "pk-wrong")])).await;
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(text(wrong).await, "Invalid API key");
    let missing = send(&harness, not_gzip(&[])).await;
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(text(missing).await, "Missing X-Struct-Ingest-Key header");
    // An opaque API key cannot be used as a bearer credential for ingest.
    let api_key = send(
        &harness,
        not_gzip(&[("authorization", "Bearer sk-api-key")]),
    )
    .await;
    assert_eq!(text(api_key).await, "Missing X-Struct-Ingest-Key header");
    assert!(collector.received_requests().await.unwrap().is_empty());

    // A key taken away is refused from then on; one added is accepted.
    assert!(harness.keys.remove(KEY));
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            proto_traces(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    harness.keys.add("pk-another-key");
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", "pk-another-key")],
            proto_traces(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// A key store that cannot answer, or answers too late.
struct Unanswering {
    hang: bool,
}

impl KeyCheck for Unanswering {
    fn check<'a>(&'a self, _key: &'a str) -> KeyCheckFuture<'a> {
        let hang = self.hang;
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            Err("store down".to_string())
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_key_store_that_cannot_answer_gets_the_retryable_503_never_401() {
    for hang in [false, true] {
        let admission = Installation::new(Arc::new(Unanswering { hang }));
        let started = Instant::now();
        let refusal = admission.admit(KEY).await.unwrap_err();
        assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal.headers()["retry-after"], "2");
        assert_eq!(
            started.elapsed(),
            if hang {
                KEY_CHECK_TIMEOUT
            } else {
                Duration::ZERO
            }
        );
    }
}

#[tokio::test]
async fn native_batches_reach_the_in_process_queue_byte_for_byte() {
    let collector = accepting_collector().await;
    let mut harness = installation(&collector, 64).await;
    let wire = native_batch(3);
    for body in [wire.clone(), gzip(&wire)] {
        let gzipped = body != wire;
        let mut headers = vec![("x-struct-ingest-key", KEY)];
        if gzipped {
            headers.push(("content-encoding", "gzip"));
        }
        let response = send(
            &harness,
            post(BATCHES_PATH, "application/octet-stream", &headers, body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED, "gzip {gzipped}");
    }
    let records = harness.records.as_mut().unwrap();
    for sequence in 0..2 {
        let record = records.try_recv().expect("queued");
        assert_eq!(record.topic(), TOPIC);
        // One installation names nobody: the record carries no headers at all.
        assert!(record.headers().is_empty(), "{:?}", record.headers());
        assert_eq!(&record.body()[..], &wire[..]);
        assert_eq!(record.sequence(), sequence);
    }
    assert!(records.try_recv().is_none());
    // Native batches never go to the collector.
    assert!(collector.received_requests().await.unwrap().is_empty());
    let (_, totals) = harness.state.take_totals();
    assert_eq!(totals.len(), 1);
    let ((sender, path, encoding), counted) = &totals[0];
    assert_eq!((*sender, *path, *encoding), ((), BATCHES_PATH, "native"));
    assert_eq!((counted.received, counted.accepted), (2, 2));
}

#[tokio::test]
async fn with_the_receiver_gone_a_native_batch_waits_retryably() {
    let collector = accepting_collector().await;
    let mut harness = installation(&collector, 64).await;
    drop(harness.records.take());
    let batch = || {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            native_batch(1),
        )
    };
    // Until the next topic check notices, the send itself fails retryably.
    let response = send(&harness, batch()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(text(response).await, "Telemetry queue unavailable; retry");
    // From the next check on, the batch is answered before any work, as for a missing topic.
    let queue = harness.state.sink.batch_queue().unwrap().clone();
    native_batches::check_topic(queue.as_ref(), &harness.state.native_topic_ready).await;
    assert!(!harness.state.native_topic_ready.load(Ordering::Relaxed));
    let response = send(&harness, batch()).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[ERROR_HEADER], "topic_unavailable");
}

#[tokio::test]
async fn compact_batches_decode_against_the_installations_definitions() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    let wire = compact_batch(ONE_INT, &[200, 404, 500]);
    let response = send(
        &harness,
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            wire.clone(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    // Rebuilt into the OTLP logs request the batch stands for, and forwarded as `/v1/logs`.
    let expected = decode_to_otlp(&wire, MAX_OTLP_BYTES, |id| {
        (*id == definition(ONE_INT).encoding_id()).then(|| Arc::new(definition(ONE_INT)))
    })
    .unwrap();
    let forwarded = collector.received_requests().await.unwrap();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].url.path(), "/v1/logs");
    assert_eq!(
        forwarded[0].headers["content-type"],
        "application/x-protobuf"
    );
    assert_eq!(forwarded[0].body, expected.otlp);

    // A definition the installation never published: the retryable unresolved answer.
    let response = send(
        &harness,
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            compact_batch(OTHER, &[1]),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[ERROR_HEADER], "unknown-definition");
    assert_eq!(collector.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn nothing_is_refused_for_its_volume() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    for _ in 0..300 {
        let response = send(
            &harness,
            post(
                "/v1/traces",
                "application/x-protobuf",
                &[("x-struct-ingest-key", KEY)],
                proto_traces(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("x-struct-ingest-limit").is_none());
    }
}

#[tokio::test]
async fn the_size_limits_protect_the_process() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    // A declared length past the wire limit: refused at once, its body never read.
    let mut declared = post(
        "/v1/traces",
        "application/x-protobuf",
        &[("x-struct-ingest-key", KEY)],
        Vec::new(),
    );
    declared.headers_mut().insert(
        "content-length",
        (WIRE_BODY_LIMIT + 1).to_string().parse().unwrap(),
    );
    assert_eq!(
        send(&harness, declared).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // An undeclared body past it: refused as it is read.
    let large = post(
        "/v1/traces",
        "application/x-protobuf",
        &[("x-struct-ingest-key", KEY)],
        vec![0; WIRE_BODY_LIMIT + 1],
    );
    let mut large = large;
    large.headers_mut().remove("content-length");
    assert_eq!(
        send(&harness, large).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Gzip that would expand past the decoded limit.
    let bomb = gzip(&vec![0; MAX_DECOMPRESSED_BODY_SIZE + 1]);
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY), ("content-encoding", "gzip")],
            bomb,
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(collector.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_in_flight_limit_protects_the_process() {
    // A collector that holds each forward until told.
    let release = Arc::new(tokio::sync::Notify::new());
    let arrived = Arc::new(tokio::sync::Notify::new());
    let collector = Router::new().route(
        "/v1/traces",
        axum::routing::post({
            let (release, arrived) = (release.clone(), arrived.clone());
            move || async move {
                arrived.notify_one();
                release.notified().await;
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let collector_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
    let harness = installation_on(
        Sink::Collector {
            http_client: http_client(),
            collector_url,
        },
        1,
    )
    .await;
    let traces = || {
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            proto_traces(),
        )
    };
    let first = tokio::spawn(harness.app.clone().oneshot(traces()));
    arrived.notified().await;
    // The one permit is held: the next request gets the retryable 503, and health still answers.
    let refused = send(&harness, traces()).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "2");
    assert_eq!(text(refused).await, "Ingest is at capacity; retry");
    let health = send(
        &harness,
        Request::get("/health").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(health.status(), StatusCode::OK);
    release.notify_one();
    assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
    assert_eq!(harness.state.refused_at_capacity.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn on_a_queue_sink_otlp_is_checked_and_queued_with_no_headers() {
    let (queue, mut records) = in_process::channel(1024 * 1024, Duration::from_millis(200));
    let harness = installation_on(Sink::Queue(Arc::new(queue)), 64).await;
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            proto_traces(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let record = records.try_recv().unwrap();
    assert_eq!(record.topic(), "otlp-traces-proto");
    assert!(record.headers().is_empty());
    assert_eq!(&record.body()[..], &proto_traces()[..]);
    // What the collector could not read is refused before it is queued.
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            b"\x0a\xff\xff\xff\xff\x0fnot-otlp".to_vec(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(records.try_recv().is_none());
}

/// What the image's collector answers a body it cannot decode: `400` with an OTLP `Status`.
const REFUSAL: &str = r#"{"code":3,"message":"proto: illegal wireType 7"}"#;

/// A collector that refuses every body with `REFUSAL`, as the image's collector refuses OTLP it
/// cannot decode.
async fn refusing_collector() -> MockServer {
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_raw(REFUSAL, "application/json"))
        .mount(&collector)
        .await;
    collector
}

#[tokio::test]
async fn a_body_the_collector_refuses_gets_its_400_as_it_came() {
    // Answered 502, the answer for a collector that fails, the refusal would be sent again, and the
    // same body can never be taken.
    let collector = refusing_collector().await;
    let harness = installation(&collector, 64).await;
    for (path, content_type, body) in [
        (
            "/v1/traces",
            "application/x-protobuf",
            b"\x0a\xff\xff\xff\xff\x0fnot-otlp".to_vec(),
        ),
        (
            "/v1/logs",
            "application/json",
            br#"{"resourceLogs": ["#.to_vec(),
        ),
        // Well formed at the top, where the queue's decode check reads: only the collector's
        // decoder refuses it.
        (
            "/v1/traces",
            "application/json",
            br#"{"resourceSpans": [5]}"#.to_vec(),
        ),
    ] {
        let response = send(
            &harness,
            post(path, content_type, &[("x-struct-ingest-key", KEY)], body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            response.headers()["content-type"],
            "application/json",
            "{path}"
        );
        assert_eq!(text(response).await, REFUSAL, "{path}");
    }
    assert_eq!(collector.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_body_the_collector_takes_is_never_refused_before_it() {
    // Unknown groups before a valid request: the collector's decoder (otelcol-contrib 0.165.0)
    // skips them at any depth and closes each with any end tag. The queue's decode check refuses
    // more than 17 nested groups, and an end tag of another field.
    let deep = [vec![0x13; 18], vec![0x14; 18], proto_traces()].concat();
    let crossed = [vec![0x13, 0x1b, 0x14, 0x1c], proto_traces()].concat();
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    for body in [&deep, &crossed] {
        let response = send(
            &harness,
            post(
                "/v1/traces",
                "application/x-protobuf",
                &[("x-struct-ingest-key", KEY)],
                body.clone(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let forwarded = collector.received_requests().await.unwrap();
    assert_eq!(forwarded.len(), 2);
    assert_eq!(forwarded[0].body, deep);
    assert_eq!(forwarded[1].body, crossed);
}

#[tokio::test]
async fn a_collector_that_fails_is_still_the_servers_error() {
    let collector = MockServer::start().await;
    for status in [429, 500, 503] {
        collector.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&collector)
            .await;
        let harness = installation(&collector, 64).await;
        let response = send(
            &harness,
            post(
                "/v1/traces",
                "application/x-protobuf",
                &[("x-struct-ingest-key", KEY)],
                proto_traces(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{status}");
        assert_eq!(text(response).await, "Collector returned an error");
    }
}

#[tokio::test]
async fn a_collector_that_cannot_be_reached_is_still_the_servers_error() {
    // An address nothing listens on.
    let gone = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let (queue, _records) = in_process::channel(1024 * 1024, Duration::from_millis(200));
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: format!("http://{gone}"),
        batches: Arc::new(queue),
    };
    let harness = installation_on(sink, 64).await;
    let response = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            proto_traces(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(text(response).await, "Failed to reach collector");
}

#[tokio::test]
async fn a_full_queue_answers_503_until_the_consumer_lets_go() {
    let collector = accepting_collector().await;
    let batch = native_batch(1);
    // Room for one batch's record and no more.
    let one = in_process::record_cost(TOPIC, &[], &batch);
    let (queue, mut records) = in_process::channel(one, Duration::from_millis(100));
    let queue = Arc::new(queue);
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: queue.clone(),
    };
    let harness = installation_on(sink, 64).await;
    let post_batch = || {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            batch.clone(),
        )
    };
    assert_eq!(
        send(&harness, post_batch()).await.status(),
        StatusCode::ACCEPTED
    );
    // The consumer takes the record and is still working on it: its room stays taken.
    let held = records.try_recv().unwrap();
    let full = send(&harness, post_batch()).await;
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(full.headers()["retry-after"], "2");
    assert_eq!(text(full).await, "Telemetry queue unavailable; retry");
    assert_eq!(queue.queued_bytes(), one);
    // Nothing else waits on the queue.
    let health = send(
        &harness,
        Request::get("/health").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(health.status(), StatusCode::OK);
    // Once the consumer lets go, the next batch is queued; the refused one never was.
    drop(held);
    assert_eq!(
        send(&harness, post_batch()).await.status(),
        StatusCode::ACCEPTED
    );
    let next = records.try_recv().unwrap();
    assert_eq!((next.sequence(), &next.body()[..]), (1, &batch[..]));
    assert!(records.try_recv().is_none());
}

#[tokio::test]
async fn a_nearly_full_queue_refuses_batches_before_their_bodies_are_read() {
    let collector = accepting_collector().await;
    let batch = native_batch(1);
    // Room for one batch's record and no more: one queued record fills it.
    let one = in_process::record_cost(TOPIC, &[], &batch);
    let (queue, mut records) = in_process::channel(one, Duration::from_millis(100));
    let queue = Arc::new(queue);
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: queue.clone(),
    };
    let keys = Arc::new(InMemoryKeys::new([KEY]));
    let state = Arc::new(
        Ingest::new(
            Installation::new(keys.clone()),
            sink,
            Definitions::new(definitions(), None),
            64,
            true,
        )
        .refuse_batches_while_queue_full(queue.clone()),
    );
    if let Some(batches) = state.sink.batch_queue() {
        native_batches::check_topic(batches.as_ref(), &state.native_topic_ready).await;
    }
    let harness = Harness {
        app: router(state.clone()),
        state,
        keys,
        records: None,
    };
    let post_batch = |body: Vec<u8>| {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            body,
        )
    };
    assert_eq!(
        send(&harness, post_batch(batch.clone())).await.status(),
        StatusCode::ACCEPTED
    );
    let held = records.try_recv().unwrap();
    assert!(queue.is_at_least(QUEUE_ADMISSION_PERCENT));
    // Refused before the body is read: even a body that is no batch at all gets the 503, not the
    // 400 its contents would earn.
    let refused = send(&harness, post_batch(b"not a batch".to_vec())).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "2");
    assert_eq!(text(refused).await, "Telemetry queue is full; retry");
    assert_eq!(harness.state.refused_queue_full.load(Ordering::Relaxed), 1);
    assert_eq!(harness.state.refused_at_capacity.load(Ordering::Relaxed), 0);
    // The gate comes before the key is checked: a missing or wrong key gets the same 503.
    let batch_with_headers = |headers: &[(&str, &str)]| {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            headers,
            batch.clone(),
        )
    };
    let unkeyed = [
        batch_with_headers(&[]),
        batch_with_headers(&[("x-struct-ingest-key", "pk-not-a-key")]),
    ];
    for request in unkeyed {
        let refused = send(&harness, request).await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()["retry-after"], "2");
    }
    assert_eq!(harness.state.refused_queue_full.load(Ordering::Relaxed), 3);
    // OTLP does not wait on this queue and is admitted as before.
    let traces = send(
        &harness,
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            proto_traces(),
        ),
    )
    .await;
    assert_eq!(traces.status(), StatusCode::OK);
    // Once the consumer lets go, batches are admitted again.
    drop(held);
    assert_eq!(
        send(&harness, post_batch(batch.clone())).await.status(),
        StatusCode::ACCEPTED
    );
    drop(records.try_recv().unwrap());
    // With room again, a missing or wrong key is checked and gets its 401.
    for headers in [&[][..], &[("x-struct-ingest-key", "pk-not-a-key")][..]] {
        assert_eq!(
            send(&harness, batch_with_headers(headers)).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(harness.state.refused_queue_full.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn batches_are_admitted_below_the_admission_share_and_refused_at_it() {
    let collector = accepting_collector().await;
    let batch = native_batch(1);
    // Room for ten records of the batch: eight queued is 80%, nine is 90%.
    let one = in_process::record_cost(TOPIC, &[], &batch);
    let (queue, mut records) = in_process::channel(10 * one, Duration::from_millis(100));
    let queue = Arc::new(queue);
    for _ in 0..8 {
        queue.send(TOPIC, &[], &batch).await.unwrap();
    }
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: queue.clone(),
    };
    let keys = Arc::new(InMemoryKeys::new([KEY]));
    let state = Arc::new(
        Ingest::new(
            Installation::new(keys.clone()),
            sink,
            Definitions::new(definitions(), None),
            64,
            true,
        )
        .refuse_batches_while_queue_full(queue.clone()),
    );
    if let Some(batches) = state.sink.batch_queue() {
        native_batches::check_topic(batches.as_ref(), &state.native_topic_ready).await;
    }
    let harness = Harness {
        app: router(state.clone()),
        state,
        keys,
        records: None,
    };
    let post_batch = || {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            batch.clone(),
        )
    };
    // Just below the share: admitted and queued, which brings the queue to it.
    assert!(!queue.is_at_least(QUEUE_ADMISSION_PERCENT));
    assert_eq!(
        send(&harness, post_batch()).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(queue.is_at_least(QUEUE_ADMISSION_PERCENT));
    // At the share: refused at once, with room left in the queue.
    let refused = send(&harness, post_batch()).await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.headers()["retry-after"], "2");
    assert_eq!(harness.state.refused_queue_full.load(Ordering::Relaxed), 1);
    assert!(queue.queued_bytes() < 10 * one);
    // One record written: below the share again, and admitted.
    drop(records.recv().await.unwrap());
    assert_eq!(
        send(&harness, post_batch()).await.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(harness.state.refused_queue_full.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn empty_otlp_cannot_outgrow_the_queue() {
    // OTLP on an in-process queue: the record of an empty request still costs its overhead.
    let empty = in_process::record_cost("otlp-traces-proto", &[], b"");
    let (queue, mut records) = in_process::channel(3 * empty, Duration::from_millis(100));
    let queue = Arc::new(queue);
    let harness = installation_on(Sink::Queue(queue.clone()), 64).await;
    let empty_traces = || {
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY)],
            Vec::new(),
        )
    };
    for _ in 0..3 {
        assert_eq!(
            send(&harness, empty_traces()).await.status(),
            StatusCode::OK
        );
    }
    // Nobody reads: the fourth waits for room, then is refused retryably.
    let full = send(&harness, empty_traces()).await;
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(full.headers()["retry-after"], "2");
    assert_eq!(queue.queued_bytes(), 3 * empty);
    // Reading gives the room back.
    while let Some(record) = records.try_recv() {
        assert!(record.body().is_empty());
    }
    assert_eq!(queue.queued_bytes(), 0);
    assert_eq!(
        send(&harness, empty_traces()).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn stop_waits_for_the_consumer_to_finish_what_it_holds() {
    let collector = accepting_collector().await;
    let mut harness = installation(&collector, 64).await;
    let response = send(
        &harness,
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            native_batch(1),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    // The consumer has taken the record and finishes with it 300 ms into the stop.
    let mut records = harness.records.take().unwrap();
    let held = records.try_recv().unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let consumer = {
        let finished = finished.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            finished.store(true, Ordering::SeqCst);
            drop(held);
            records
        })
    };
    let started = std::time::Instant::now();
    stop(&harness.state, Drain::Complete).await;
    // The stop line waits for the consumer, well inside the flush timeout.
    assert!(finished.load(Ordering::SeqCst));
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(started.elapsed() < FLUSH_TIMEOUT);
    let _records = consumer.await.unwrap();
}

/// Writes what a JSON subscriber logs into a buffer.
#[derive(Clone, Default)]
struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_totals_line_names_no_sender() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    harness
        .state
        .count_received(&(), "/v1/traces", "proto", 100, 300);
    harness.state.count_accepted(&(), "/v1/traces", "proto");
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || log_totals(&harness.state));
    let logged: Vec<serde_json::Value> = String::from_utf8_lossy(&lines.0.lock().unwrap())
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(logged.len(), 1);
    let fields = logged[0]["fields"].as_object().unwrap();
    let mut names: Vec<&str> = fields.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accepted",
            "body_bytes",
            "decoded_bytes",
            "encoding",
            "max_body_bytes",
            "message",
            "path",
            "received",
            "window_ms"
        ]
    );
    assert_eq!(fields["message"], "Telemetry totals");
    assert_eq!(logged[0]["target"], "struct_ingest");
}

#[test]
fn a_checked_batch_gives_its_seed_for_the_queues_key() {
    let checked = crate::native_batches::check(&native_batch(2)).unwrap();
    assert_eq!(checked.records, 2);
    assert_eq!(checked.seed, [9; 16]);
}

#[tokio::test]
async fn queue_refusals_are_logged_apart_once_per_interval_and_not_while_idle() {
    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    // Four intervals, as `log_totals_every` runs them: refusals, idle, more refusals, idle.
    let (mut capacity, mut queue_full) = (0, 0);
    tracing::subscriber::with_default(subscriber, || {
        for refused in [3, 0, 2, 0] {
            harness
                .state
                .refused_queue_full
                .fetch_add(refused, Ordering::Relaxed);
            capacity = log_refusals(&harness.state, capacity);
            queue_full = log_queue_full_refusals(&harness.state, queue_full);
        }
    });
    let logged: Vec<serde_json::Value> = String::from_utf8_lossy(&lines.0.lock().unwrap())
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let seen: Vec<(String, String, u64, u64)> = logged
        .iter()
        .map(|line| {
            let fields = &line["fields"];
            (
                line["level"].as_str().unwrap().to_string(),
                fields["message"].as_str().unwrap().to_string(),
                fields["refused"].as_u64().unwrap(),
                fields["refused_total"].as_u64().unwrap(),
            )
        })
        .collect();
    let line = |refused, total| {
        (
            "WARN".to_string(),
            "Observation batches refused: the queue is full".to_string(),
            refused,
            total,
        )
    };
    // One line for each interval with refusals, none for the idle ones, and no capacity line.
    assert_eq!(seen, [line(3, 3), line(2, 5)]);
    assert_eq!(queue_full, 5);
    assert_eq!(capacity, 0);
}

#[tokio::test]
async fn with_one_gzip_body_a_held_forward_turns_the_next_gzip_or_compact_batch_away() {
    // The first forward is held for a while; every later one is answered at once.
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(1500)))
        .up_to_n_times(1)
        .mount(&collector)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&collector)
        .await;
    let (queue, _records) = in_process::channel(4 * 1024 * 1024, Duration::from_millis(200));
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: Arc::new(queue),
    };
    let state = Arc::new(
        Ingest::new(
            Installation::new(Arc::new(InMemoryKeys::new([KEY]))),
            sink,
            Definitions::new(definitions(), None),
            64,
            true,
        )
        .with_gzip_bodies(1),
    );
    let app = router(state);
    let gzipped = || {
        post(
            "/v1/traces",
            "application/x-protobuf",
            &[("x-struct-ingest-key", KEY), ("content-encoding", "gzip")],
            gzip(&proto_traces()),
        )
    };
    let compact = || {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            compact_batch(ONE_INT, &[200]),
        )
    };
    let held = tokio::spawn(app.clone().oneshot(gzipped()));
    for _ in 0..100 {
        if !collector.received_requests().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The held forward keeps the one gzip permit, which a compact batch's rebuild also needs.
    for request in [gzipped(), compact()] {
        let refused = app.clone().oneshot(request).await.unwrap();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()["retry-after"], "1");
    }
    assert_eq!(held.await.unwrap().unwrap().status(), StatusCode::OK);
    for request in [gzipped(), compact()] {
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn gzip_bodies_either_side_of_the_inline_sizes_arrive_whole_or_are_refused_as_before() {
    use crate::limits::{INLINE_GUNZIP_MAX_BYTES, INLINE_GUNZIP_OUTPUT_MAX_BYTES};

    let collector = accepting_collector().await;
    let harness = installation(&collector, 64).await;
    let logs = |pad: &str| {
        format!(
            r#"{{"resourceLogs":[{{"resource":{{"attributes":[{{"key":"pad","value":{{"stringValue":"{pad}"}}}}]}}}}]}}"#
        )
        .into_bytes()
    };
    let post_gzip = |compressed: Vec<u8>| {
        post(
            "/v1/logs",
            "application/json",
            &[("x-struct-ingest-key", KEY), ("content-encoding", "gzip")],
            compressed,
        )
    };

    // Exactly the inline compressed size, and one byte past it: expanded on the request's own
    // task, then on a blocking thread.
    let past = first_past(
        INLINE_GUNZIP_MAX_BYTES,
        1,
        4 * INLINE_GUNZIP_MAX_BYTES,
        |len| gzip(&logs(&noise(len, 11))).len(),
    );
    let mut sent = Vec::new();
    for len in [past - 1, past] {
        let plain = logs(&noise(len, 11));
        let compressed = gzip(&plain);
        assert_eq!(compressed.len() > INLINE_GUNZIP_MAX_BYTES, len == past);
        let response = send(&harness, post_gzip(compressed)).await;
        assert_eq!(response.status(), StatusCode::OK);
        sent.push(plain);
    }
    // Small bodies that expand to exactly the inline output, one byte past it, and nearly the
    // whole decompressed limit: the first on the request's own task, the others again, whole, on
    // a blocking thread.
    let fixed = logs("").len();
    for pad in [
        INLINE_GUNZIP_OUTPUT_MAX_BYTES - fixed,
        INLINE_GUNZIP_OUTPUT_MAX_BYTES - fixed + 1,
        crate::limits::MAX_DECOMPRESSED_BODY_SIZE - fixed - 1,
    ] {
        let plain = logs(&"a".repeat(pad));
        let compressed = gzip(&plain);
        assert!(compressed.len() <= INLINE_GUNZIP_MAX_BYTES);
        let response = send(&harness, post_gzip(compressed)).await;
        assert_eq!(response.status(), StatusCode::OK);
        sent.push(plain);
    }
    // Two members, and thousands of empty members before a small payload: never expanded on the
    // request's own task, so on a blocking thread.
    let plain = logs(&"b".repeat(INLINE_GUNZIP_OUTPUT_MAX_BYTES));
    let (head, tail) = plain.split_at(100);
    let response = send(&harness, post_gzip([gzip(head), gzip(tail)].concat())).await;
    assert_eq!(response.status(), StatusCode::OK);
    sent.push(plain.clone());
    let small = logs("after empty members");
    let mut members = gzip(b"").repeat(3_000);
    members.extend(gzip(&small));
    assert!(members.len() <= INLINE_GUNZIP_MAX_BYTES);
    let response = send(&harness, post_gzip(members)).await;
    assert_eq!(response.status(), StatusCode::OK);
    sent.push(small);

    // A damaged checksum and a trailer that states the wrong size: 400 after the blocking retry,
    // with nothing forwarded.
    let mut bad_crc = gzip(&logs("checked"));
    let at = bad_crc.len() - 8;
    bad_crc[at] ^= 1;
    let mut forged = gzip(&plain);
    let at = forged.len() - 4;
    forged[at..].copy_from_slice(&1_000u32.to_le_bytes());
    for body in [bad_crc, forged] {
        let response = send(&harness, post_gzip(body)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let forwarded = collector.received_requests().await.unwrap();
    let bodies: Vec<&Vec<u8>> = forwarded.iter().map(|request| &request.body).collect();
    assert_eq!(bodies, sent.iter().collect::<Vec<_>>());
    // Every gzip permit is back once the requests are answered.
    assert_eq!(
        harness.state.gzip_permits.available_permits(),
        crate::limits::MAX_CONCURRENT_GZIP_BODIES
    );
}

/// Wait until `state` has `free` batch-check permits, at most 5 s.
async fn until_check_permits(state: &Ingest<Installation>, free: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while state.native_check_permits.available_permits() != free {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{} free check permits, want {free}",
            state.native_check_permits.available_permits()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_configured_number_of_blocking_checks_admits_that_many_and_recovers_after_hang_ups() {
    const CHECKS: usize = 12;
    let unconfigured = installation(&accepting_collector().await, 64).await;
    assert_eq!(
        unconfigured.state.native_check_permits.available_permits(),
        native_batches::BLOCKING_CHECKS
    );

    let collector = accepting_collector().await;
    let (queue, mut records) = in_process::channel(64 * 1024 * 1024, Duration::from_millis(200));
    let sink = Sink::CollectorAndBatches {
        http_client: http_client(),
        collector_url: collector.uri(),
        batches: Arc::new(queue),
    };
    let gate = Arc::new(native_batches::CheckGate::default());
    let mut state = Ingest::new(
        Installation::new(Arc::new(InMemoryKeys::new([KEY]))),
        sink,
        Definitions::new(definitions(), None),
        64,
        true,
    )
    .with_blocking_checks(CHECKS);
    state.native_check_gate = Some(gate.clone());
    let state = Arc::new(state);
    native_batches::check_topic(
        state.sink.batch_queue().unwrap().as_ref(),
        &state.native_topic_ready,
    )
    .await;
    let app = router(state.clone());
    let large = native_batch(4_000);
    assert!(
        large.len() > native_batches::INLINE_CHECK_MAX_BYTES && large.len() <= 1024 * 1024,
        "{} bytes",
        large.len()
    );
    let request = |body: Vec<u8>| {
        post(
            BATCHES_PATH,
            "application/octet-stream",
            &[("x-struct-ingest-key", KEY)],
            body,
        )
    };

    // Twelve large batches hold every permit at the gate.
    let held: Vec<_> = (0..CHECKS)
        .map(|_| tokio::spawn(app.clone().oneshot(request(large.clone()))))
        .collect();
    until_check_permits(&state, 0).await;

    // The thirteenth is answered at once, retryably.
    let busy = app.clone().oneshot(request(large.clone())).await.unwrap();
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.headers()[ERROR_HEADER], "check_busy");
    assert_eq!(busy.headers()["retry-after"], "2");
    // A small batch is checked inline and needs no permit.
    let small = app.clone().oneshot(request(native_batch(1))).await.unwrap();
    assert_eq!(small.status(), StatusCode::ACCEPTED);

    // Senders that hang up do not free their permits: the checks still own them.
    for sender in &held {
        sender.abort();
    }
    for sender in held {
        assert!(sender.await.unwrap_err().is_cancelled());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(state.native_check_permits.available_permits(), 0);

    // Once the checks end, every permit comes back and a fresh large batch is accepted.
    gate.open();
    until_check_permits(&state, CHECKS).await;
    let fresh = app.clone().oneshot(request(large.clone())).await.unwrap();
    assert_eq!(fresh.status(), StatusCode::ACCEPTED);

    // A malformed large batch is refused, queues nothing, and gives its permit back.
    let malformed = app
        .clone()
        .oneshot(request(large[..large.len() - 1].to_vec()))
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    until_check_permits(&state, CHECKS).await;

    // Only the small batch and the fresh one were queued; the hung-up senders queued nothing.
    let mut queued = Vec::new();
    while let Some(record) = records.try_recv() {
        queued.push(record.body().len());
    }
    assert_eq!(queued, vec![native_batch(1).len(), large.len()]);
    let (_, _, check_busy, _) = state.native_waiting.take();
    assert_eq!(check_busy, 1);
}
