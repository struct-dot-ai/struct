//! What the in-process tests share: a stand-in collector, fake stores, settings and requests.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use struct_api::store::MemoryStore;
use struct_server::config::{self, Config};
use struct_server::server::Running;
use struct_server::stores::{Postgres, StartError, Stopping, Stores};

/// What a stand-in received: each request's path, or its SQL, and its body.
#[derive(Clone, Default)]
pub struct Received(pub Arc<Mutex<Vec<(String, Bytes)>>>);

impl Received {
    pub fn paths(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }
}

pub struct Collector {
    pub url: String,
    pub received: Received,
    /// How long it takes to answer, in milliseconds.
    pub delay_ms: Arc<AtomicU64>,
}

/// A stand-in for the collector's OTLP receiver: answers 200 with an empty body, as an older
/// collector does, after `delay_ms`.
pub async fn collector() -> Collector {
    let received = Received::default();
    let delay_ms = Arc::new(AtomicU64::new(0));
    async fn take(
        State((received, delay)): State<(Received, Arc<AtomicU64>)>,
        OriginalUri(uri): OriginalUri,
        body: Bytes,
    ) -> &'static str {
        received
            .0
            .lock()
            .unwrap()
            .push((uri.path().to_string(), body));
        tokio::time::sleep(Duration::from_millis(delay.load(Ordering::SeqCst))).await;
        ""
    }
    let app = Router::new()
        .route("/v1/traces", post(take))
        .route("/v1/logs", post(take))
        .route("/v1/metrics", post(take))
        .with_state((received.clone(), delay_ms.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Collector {
        url: format!("http://{address}"),
        received,
        delay_ms,
    }
}

/// The stores, faked: PostgreSQL is the in-memory key store, and either may be made to fail.
pub struct FakeStores {
    pub keys: Arc<MemoryStore>,
    calls: Arc<Mutex<Vec<String>>>,
    data_dir: PathBuf,
    failing: Option<&'static str>,
}

impl FakeStores {
    pub fn new(data_dir: &Path, failing: Option<&'static str>) -> FakeStores {
        FakeStores {
            keys: Arc::new(MemoryStore::new()),
            calls: Arc::default(),
            data_dir: data_dir.to_path_buf(),
            failing,
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Record a call, with whether first start has already run.
    fn record(&self, store: &str) {
        let key_made = self.data_dir.join("admin-key").exists();
        self.calls
            .lock()
            .unwrap()
            .push(format!("{store} (administrator key made: {key_made})"));
    }
}

impl Stores for FakeStores {
    async fn postgres(&mut self, _stopping: &Stopping) -> Result<Postgres, StartError> {
        self.record("postgres");
        if self.failing == Some("postgres") {
            return Err(StartError::Other(
                "PostgreSQL refused, as the test asked".into(),
            ));
        }
        Ok(Postgres {
            keys: self.keys.clone(),
            pool: None,
        })
    }

    async fn clickhouse(&mut self, _stopping: &Stopping) -> Result<(), StartError> {
        self.record("clickhouse");
        if self.failing == Some("clickhouse") {
            return Err(StartError::Other(
                "ClickHouse refused, as the test asked".into(),
            ));
        }
        Ok(())
    }
}

/// A directory of the test's own, removed when the test ends.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("struct-server-{name}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn settings(data_dir: &Path, collector_url: &str, extra: &[(&str, &str)]) -> Config {
    let mut vars: HashMap<String, String> = [
        // Never connected to: the stores are fakes.
        (
            config::POSTGRES_URL,
            "postgresql://unused@127.0.0.1:1/unused",
        ),
        (config::LISTEN_ADDRESS, "127.0.0.1"),
        (config::PORT, "0"),
        (config::COLLECTOR_URL, collector_url),
        // Nothing listens there: the Observation consumer must never reach a real ClickHouse.
        (config::CLICKHOUSE_URL, "http://127.0.0.1:9"),
    ]
    .iter()
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .collect();
    vars.insert(config::DATA_DIR.to_string(), data_dir.display().to_string());
    for (name, value) in extra {
        vars.insert(name.to_string(), value.to_string());
    }
    Config::from_vars(|name| vars.get(name).cloned()).unwrap()
}

/// A count of dropped log lines, for ingest's totals.
pub fn dropped_lines() -> tracing_appender::non_blocking::ErrorCounter {
    let (writer, guard) = tracing_appender::non_blocking(std::io::sink());
    let dropped = writer.error_counter();
    drop(guard);
    dropped
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

pub async fn get_json(address: SocketAddr, path: &str) -> (u16, Value) {
    let response = client()
        .get(format!("http://{address}{path}"))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Make an ingest key through the API with the administrator key the first start wrote.
pub async fn ingest_key(running: &Running, data_dir: &Path) -> String {
    let admin = std::fs::read_to_string(data_dir.join("admin-key")).unwrap();
    let response = client()
        .post(format!(
            "http://{}/api/ingest-keys/",
            running.addresses().main
        ))
        .bearer_auth(admin.trim())
        .json(&json!({ "name": "test sender" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    let token = body["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("pk-v2.local.k1."), "{token}");
    token
}

/// Send an (empty) OTLP export to ingest with `key`; the answer's status.
pub async fn send(address: SocketAddr, signal: &str, key: &str) -> u16 {
    client()
        .post(format!("http://{address}/v1/{signal}"))
        .header("content-type", "application/x-protobuf")
        .header("x-struct-ingest-key", key)
        .body(Vec::new())
        .send()
        .await
        .map(|response| response.status().as_u16())
        .unwrap_or(0)
}

/// A compact Observation batch of `count` events of one definition, and the definition's canonical
/// text, as today's SDKs send them.
pub fn compact_batch(count: usize) -> (Vec<u8>, String) {
    use struct_observation_codec::{
        BatchEncoder, BatchHeader, Binding, EncodingDefinition, FieldValue, Value,
    };
    const DEFINITION: &str = r#"{"version":1,"kind":"event","definition_id":"def_refund","output_id":"out_refund","event_name":"refund.settled","severity":"INFO","fields":[{"name":"amount","type":"int"}],"static":[]}"#;
    let definition = EncodingDefinition::from_json(DEFINITION.as_bytes()).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let header = BatchHeader {
        stream_id: [7; 16],
        sequence: 1,
        seed: [8; 16],
        base_time_ns: now,
        resource: &[("service.name", Value::Str("refunds"))],
        schema_url: "",
    };
    let mut encoder = BatchEncoder::new(&header, struct_observation_codec::MAX_OTLP_BYTES).unwrap();
    let slot = encoder
        .add_definition(
            &definition,
            &Binding {
                observation_id: "obs_refund",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .unwrap();
    for amount in 0..count {
        encoder
            .add_record(
                slot,
                now,
                None,
                &[FieldValue::Value(Value::Int(100 + amount as i64))],
            )
            .unwrap();
    }
    let canonical = String::from_utf8(definition.canonical_bytes().to_vec()).unwrap();
    (encoder.finish().unwrap(), canonical)
}

/// A stand-in for ClickHouse's HTTP interface: answers every statement 200 with an empty body,
/// and records each one's SQL (the `query` parameter, or the body) and its body.
pub async fn clickhouse() -> (String, Received) {
    let (url, received, _hold) = clickhouse_held(false).await;
    (url, received)
}

/// [`clickhouse`], holding every statement unanswered while the flag is true: a ClickHouse that
/// stalls. Setting it to false releases the held statements and answers the rest at once.
pub async fn clickhouse_held(held: bool) -> (String, Received, tokio::sync::watch::Sender<bool>) {
    let received = Received::default();
    let (hold, holding) = tokio::sync::watch::channel(held);
    async fn take(
        State((received, mut holding)): State<(Received, tokio::sync::watch::Receiver<bool>)>,
        OriginalUri(uri): OriginalUri,
        body: Bytes,
    ) -> &'static str {
        let _ = holding.wait_for(|held| !held).await;
        let query = uri.query().unwrap_or_default();
        let sql = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("query="))
            .map(decode)
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        received.0.lock().unwrap().push((sql, body));
        ""
    }
    let app = Router::new()
        .fallback(post(take))
        // An insert may be larger than the 2 MB axum takes by default.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state((received.clone(), holding));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), received, hold)
}

/// An all-native batch of `count` events whose one string field holds `chars` characters of four
/// bytes each, the batch numbered `sequence` in its stream: large batches, to fill ingest's queue.
pub fn native_batch_of(count: usize, chars: usize, sequence: u64) -> Vec<u8> {
    use struct_observation_codec::format2::{
        AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
    };
    use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, Value};
    const DEFINITION: &str = r#"{"version":1,"kind":"event","definition_id":"def_payload","output_id":"out_payload","event_name":"payload.sent","severity":"INFO","fields":[{"name":"payload","type":"string"}],"static":[]}"#;
    let definition = EncodingDefinition::from_json(DEFINITION.as_bytes()).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let header = BatchHeader {
        stream_id: [7; 16],
        sequence,
        seed: [8; 16],
        base_time_ns: now,
        resource: &[(
            "service.name",
            AttributeValue::Scalar(Value::Str("checkout")),
        )],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let slot = encoder
        .add_event_definition(
            &definition,
            &Binding {
                observation_id: "obs_payload",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .unwrap();
    let payload = "\u{10000}".repeat(chars);
    for _ in 0..count {
        let fields = [FieldValue::Value(Value::Str(&payload))];
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: now,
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

/// A URL-encoded value, decoded.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], escaped) {
            (_, Some(value)) => {
                out.push(value);
                at += 3;
            }
            (b'+', None) => {
                out.push(b' ');
                at += 1;
            }
            (other, None) => {
                out.push(other);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An all-native Observation batch of `count` events of one definition, the definition's
/// canonical text, as the SDK would send them.
pub fn native_batch(count: usize) -> (Vec<u8>, String) {
    native_batch_for(count, "checkout", 6)
}

pub fn native_batch_for(count: usize, service: &str, seed: u8) -> (Vec<u8>, String) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    native_batch_at(count, service, [seed; 16], now)
}

/// [`native_batch_for`] with a whole seed, its events all at `time_ns`.
pub fn native_batch_at(
    count: usize,
    service: &str,
    seed: [u8; 16],
    time_ns: u64,
) -> (Vec<u8>, String) {
    use struct_observation_codec::format2::{
        AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
    };
    use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, Value};
    const DEFINITION: &str = r#"{"version":1,"kind":"event","definition_id":"def_checkout","output_id":"out_checkout","event_name":"checkout.completed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
    let definition = EncodingDefinition::from_json(DEFINITION.as_bytes()).unwrap();
    let header = BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed,
        base_time_ns: time_ns,
        resource: &[("service.name", AttributeValue::Scalar(Value::Str(service)))],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let slot = encoder
        .add_event_definition(
            &definition,
            &Binding {
                observation_id: "obs_checkout",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .unwrap();
    for status in 0..count {
        let fields = [FieldValue::Value(Value::Int(200 + status as i64))];
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: time_ns,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .unwrap();
    }
    let batch = encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .unwrap();
    let canonical = String::from_utf8(definition.canonical_bytes().to_vec()).unwrap();
    (batch, canonical)
}
