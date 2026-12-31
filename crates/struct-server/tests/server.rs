//! The server in one process, with fake stores: start-up order, the roles over HTTP and the stop.
//! A small HTTP server stands in for the collector. Nothing here needs PostgreSQL or ClickHouse;
//! `tests/stores.rs` runs the server against real ones, and `tests/logs.rs` reads the log lines.

mod support;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use struct_api::store::KeyStore;
use struct_server::cli::Role;
use struct_server::config;
use struct_server::server::start;
use struct_server::stores::StartError;
use struct_server::stores::Stopping;
use support::{
    client, collector, dropped_lines, free_port, get_json, ingest_key, send, settings, FakeStores,
    Scratch,
};

#[tokio::test]
async fn the_stores_come_first_then_the_keys_then_the_listeners() {
    let collector = collector().await;
    let dir = Scratch::new("order");
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    assert_eq!(
        stores.calls(),
        vec![
            "postgres (administrator key made: false)",
            "clickhouse (administrator key made: false)",
        ]
    );
    // First start made the administrator key, stored only its hash, and made the signing secret.
    let admin = std::fs::read_to_string(dir.0.join("admin-key")).unwrap();
    let stored = stores.keys.admin_key().await.unwrap().unwrap();
    assert_eq!(
        stored.key_hash,
        struct_api::auth::keys::key_hash(admin.trim())
    );
    assert!(stores.keys.signing_secret().await.unwrap().is_some());
    let (status, body) = get_json(running.addresses().main, "/readyz").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({
            "status": "ready",
            "roles": { "api": "serving", "ingest": "serving", "observations": "serving" },
            "checks": { "postgres": "ok", "collector": "ok" }
        })
    );
    assert_eq!(
        get_json(running.addresses().main, "/healthz").await,
        (200, json!({ "status": "ok" }))
    );
    running.stop().await;
}

#[tokio::test]
async fn a_store_that_fails_stops_the_start_before_anything_serves() {
    let collector = collector().await;
    for failing in ["postgres", "clickhouse"] {
        let dir = Scratch::new(failing);
        let port = free_port();
        let config = settings(&dir.0, &collector.url, &[(config::PORT, &port.to_string())]);
        let mut stores = FakeStores::new(&dir.0, Some(failing));
        let Err(error) = start(
            Role::All,
            &config,
            &mut stores,
            dropped_lines(),
            &Stopping::never(),
        )
        .await
        else {
            panic!("{failing}: the start went on");
        };
        assert!(error.to_string().contains("as the test asked"), "{error}");
        let expected: Vec<String> = match failing {
            "postgres" => vec!["postgres (administrator key made: false)".into()],
            _ => vec![
                "postgres (administrator key made: false)".into(),
                "clickhouse (administrator key made: false)".into(),
            ],
        };
        assert_eq!(stores.calls(), expected);
        assert!(!dir.0.join("admin-key").exists(), "{failing}");
        assert!(stores.keys.admin_key().await.unwrap().is_none());
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "{failing}: something listens"
        );
    }
}

#[tokio::test]
async fn telemetry_sent_with_a_key_made_through_the_api_reaches_the_collector() {
    let collector = collector().await;
    let dir = Scratch::new("telemetry");
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    for signal in ["traces", "logs", "metrics"] {
        assert_eq!(send(address, signal, &key).await, 200, "{signal}");
    }
    // The key may also come as a bearer token.
    let bearer = client()
        .post(format!("http://{address}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .bearer_auth(&key)
        .body(Vec::new())
        .send()
        .await
        .unwrap();
    assert_eq!(bearer.status().as_u16(), 200);
    assert_eq!(
        collector.received.paths(),
        vec!["/v1/traces", "/v1/logs", "/v1/metrics", "/v1/traces"]
    );

    // A key this installation never made, a key it signed but never stored, and the
    // administrator key are refused, and nothing more reaches the collector.
    let admin = std::fs::read_to_string(dir.0.join("admin-key")).unwrap();
    let unstored = stores
        .keys
        .signing_secret()
        .await
        .unwrap()
        .unwrap()
        .mint("local", None)
        .unwrap();
    for wrong in ["pk-v2.local.k1.nope.nope", unstored.as_str(), admin.trim()] {
        assert_eq!(send(address, "traces", wrong).await, 401, "{wrong}");
    }
    assert_eq!(collector.received.paths().len(), 4);

    // A body that only starts like an all-native batch is refused before it is queued.
    let batch = client()
        .post(format!("http://{address}/v1/observations/batches"))
        .header("content-type", "application/octet-stream")
        .header("x-struct-ingest-key", &key)
        .body(b"SOC2".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status().as_u16(), 400);

    // Revoking the key stops it, once ingest's kept answer runs out.
    let keys = client()
        .get(format!("http://{address}/api/ingest-keys/"))
        .bearer_auth(admin.trim())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let id = keys["data"][0]["id"].as_str().unwrap().to_string();
    let revoked = client()
        .delete(format!("http://{address}/api/ingest-keys/{id}"))
        .bearer_auth(admin.trim())
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status().as_u16(), 200);
    assert!(stores
        .keys
        .key_by_hash(&struct_api::auth::keys::key_hash(&key))
        .await
        .unwrap()
        .is_none());
    running.stop().await;
}

#[tokio::test]
async fn a_signed_key_sends_and_reads_only_what_its_scopes_allow() {
    let collector = collector().await;
    let dir = Scratch::new("signed");
    let config = settings(
        &dir.0,
        &collector.url,
        &[
            (config::API_KEY_ISSUANCE, "signed"),
            (config::INSTALLATION_ID, "east"),
        ],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let admin = std::fs::read_to_string(dir.0.join("admin-key")).unwrap();
    let http = client();
    for (route, body, write, read) in [
        ("ingest-keys", json!({"name":"sdk"}), 200, 200),
        (
            "api-keys",
            json!({"name":"sender", "scopes":["telemetry:write"]}),
            200,
            403,
        ),
        (
            "api-keys",
            json!({"name":"reader", "scopes":["observations:read"], "observationReads":"every_pair"}),
            401,
            200,
        ),
        ("api-keys", json!({"name":"deploy"}), 401, 403),
    ] {
        let created = http
            .post(format!("http://{address}/api/{route}/"))
            .bearer_auth(admin.trim())
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let key = created["token"].as_str().unwrap();
        assert!(key.starts_with("sk-v1.east."));
        assert_eq!(send(address, "traces", key).await, write);
        let response = http
            .get(format!("http://{address}/api/observations/runtime/config?service=checkout&environment=prod"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), read);
    }
    assert_eq!(collector.received.paths(), vec!["/v1/traces", "/v1/traces"]);
    running.stop().await;
}

#[tokio::test]
async fn ingest_on_a_port_of_its_own_serves_only_ingest_and_readiness() {
    let collector = collector().await;
    let dir = Scratch::new("ports");
    let config = settings(&dir.0, &collector.url, &[(config::INGEST_PORT, "0")]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let main = running.addresses().main;
    let ingest = running.addresses().ingest.expect("ingest has its own port");
    assert_ne!(main, ingest);
    let key = ingest_key(&running, &dir.0).await;
    assert_eq!(send(ingest, "traces", &key).await, 200);
    // The main port answers ingest's paths as the API answers any path it lacks.
    assert_eq!(send(main, "traces", &key).await, 404);
    let api_on_ingest = client()
        .get(format!("http://{ingest}/api/ingest-keys/"))
        .send()
        .await
        .unwrap();
    assert_eq!(api_on_ingest.status().as_u16(), 404);
    assert_eq!(get_json(ingest, "/readyz").await.0, 200);
    running.stop().await;
}

#[tokio::test]
async fn each_role_runs_only_its_own_part() {
    let collector = collector().await;
    let dir = Scratch::new("roles");
    // The API alone: no ingest routes, no collector check, and the administrator key is made.
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::Api,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let (status, body) = get_json(running.addresses().main, "/readyz").await;
    assert_eq!(status, 200);
    assert_eq!(body["roles"], json!({ "api": "serving" }));
    assert_eq!(body["checks"], json!({ "postgres": "ok" }));
    assert!(dir.0.join("admin-key").exists());
    assert_eq!(send(running.addresses().main, "traces", "pk-x").await, 404);
    running.stop().await;

    // Ingest alone: no API, and no administrator key is made.
    let dir = Scratch::new("roles-ingest");
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::Ingest,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let (status, body) = get_json(running.addresses().main, "/readyz").await;
    assert_eq!(status, 200);
    assert_eq!(
        body["roles"],
        json!({ "ingest": "serving", "observations": "serving" })
    );
    assert!(!dir.0.join("admin-key").exists());
    let api = client()
        .get(format!(
            "http://{}/api/ingest-keys/",
            running.addresses().main
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(api.status().as_u16(), 404);
    running.stop().await;

    // The evaluator alone needs a PostgreSQL to run on, which the fake stores do not have.
    let mut stores = FakeStores::new(&dir.0, None);
    match start(
        Role::Evaluator,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    {
        Err(StartError::NothingToRun(message)) => {
            assert!(message.contains("needs PostgreSQL"), "{message}")
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("the evaluator role started without PostgreSQL"),
    }
    assert_eq!(stores.calls().len(), 2);
}

#[tokio::test]
async fn the_api_port_serves_the_web_app_beside_the_api() {
    let collector = collector().await;
    let dir = Scratch::new("web");
    let web = dir.0.join("web");
    std::fs::create_dir_all(web.join("assets")).unwrap();
    std::fs::write(
        web.join("index.html"),
        "<!doctype html><title>Struct</title>",
    )
    .unwrap();
    std::fs::write(web.join("assets/index-1a2b.js"), "export {}").unwrap();
    let web_dir = web.to_str().unwrap();
    let config = settings(&dir.0, &collector.url, &[(config::WEB_DIR, web_dir)]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let main = running.addresses().main;
    for path in ["/", "/monitors/m1/edit", "/services/checkout.v2"] {
        let page = client()
            .get(format!("http://{main}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(page.status().as_u16(), 200, "{path}");
        assert_eq!(page.headers()["cache-control"], "no-cache");
        assert_eq!(
            page.text().await.unwrap(),
            "<!doctype html><title>Struct</title>"
        );
    }
    let script = client()
        .get(format!("http://{main}/assets/index-1a2b.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        script.headers()["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(script.text().await.unwrap(), "export {}");
    let gone = client()
        .get(format!("http://{main}/assets/index-old.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status().as_u16(), 404);
    // The API, readiness and ingest answer as they do without the app.
    let (status, body) = get_json(main, "/api/not-a-route").await;
    assert_eq!(status, 404);
    assert!(body.is_object(), "the API's own 404: {body}");
    assert_eq!(get_json(main, "/api/me").await.0, 401);
    assert_eq!(get_json(main, "/readyz").await.0, 200);
    let (status, metadata) = get_json(main, "/.well-known/oauth-authorization-server").await;
    assert_eq!(
        status, 200,
        "the CLI's device login finds its endpoint: {metadata}"
    );
    assert_eq!(
        metadata["device_authorization_endpoint"],
        format!("http://{main}/api/oauth/device/authorize")
    );
    let key = ingest_key(&running, &dir.0).await;
    assert_eq!(send(main, "traces", &key).await, 200);
    running.stop().await;

    // Ingest alone never serves the app, and a build without its page stops the start.
    let dir = Scratch::new("web-ingest");
    let config = settings(&dir.0, &collector.url, &[(config::WEB_DIR, web_dir)]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::Ingest,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let root = client()
        .get(format!("http://{}/", running.addresses().main))
        .send()
        .await
        .unwrap();
    assert_eq!(root.status().as_u16(), 404);
    running.stop().await;
    std::fs::remove_file(web.join("index.html")).unwrap();
    let config = settings(&dir.0, &collector.url, &[(config::WEB_DIR, web_dir)]);
    let mut stores = FakeStores::new(&dir.0, None);
    match start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    {
        Err(StartError::Other(message)) => {
            assert!(message.starts_with("STRUCT_WEB_DIR "), "{message}");
            assert!(message.ends_with("no index.html"), "{message}");
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("started without the web app's page"),
    }
    assert!(stores.calls().is_empty(), "refused before the stores");
}

#[tokio::test]
async fn a_stop_finishes_the_requests_in_flight_within_its_budget() {
    let collector = collector().await;
    let dir = Scratch::new("stop");
    let config = settings(
        &dir.0,
        &collector.url,
        &[(config::SHUTDOWN_TIMEOUT_SECONDS, "4")],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    // A request the collector takes a second to answer is in flight when the stop begins.
    collector.delay_ms.store(1000, Ordering::SeqCst);
    let in_flight = tokio::spawn({
        let key = key.clone();
        async move { send(address, "traces", &key).await }
    });
    while collector.received.paths().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let readiness = running.readiness().clone();
    let started = Instant::now();
    running.stop().await;
    let took = started.elapsed();
    assert_eq!(
        in_flight.await.unwrap(),
        200,
        "the request in flight was finished"
    );
    assert!(took >= Duration::from_millis(800), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(readiness.report().await.body["status"], "stopping");
    // Nothing listens any more.
    assert_eq!(send(address, "traces", &key).await, 0);
}

#[tokio::test]
async fn a_stop_never_outlasts_its_budget() {
    let collector = collector().await;
    let dir = Scratch::new("budget");
    let config = settings(
        &dir.0,
        &collector.url,
        &[(config::SHUTDOWN_TIMEOUT_SECONDS, "2")],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    // The collector holds this request far longer than the stop may take.
    collector.delay_ms.store(60_000, Ordering::SeqCst);
    let _held = tokio::spawn(async move { send(address, "traces", &key).await });
    while collector.received.paths().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = Instant::now();
    running.stop().await;
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(1), "{took:?}");
    assert!(took < Duration::from_millis(2600), "{took:?}");
}

#[tokio::test]
async fn a_key_store_that_cannot_answer_gives_a_retryable_503_then_recovers() {
    let collector = collector().await;
    let dir = Scratch::new("outage");
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    // The key has not been checked yet, so nothing is kept for it: the store is read.
    stores.keys.set_unavailable(true);
    let answer = client()
        .post(format!("http://{address}/v1/traces"))
        .header("content-type", "application/x-protobuf")
        .header("x-struct-ingest-key", &key)
        .body(Vec::new())
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 503);
    assert!(answer.headers().contains_key("retry-after"));
    assert!(collector.received.paths().is_empty());
    // A key this installation never signed is still refused, without the store.
    assert_eq!(
        send(address, "traces", "pk-v2.local.k1.nope.nope").await,
        401
    );
    stores.keys.set_unavailable(false);
    assert_eq!(send(address, "traces", &key).await, 200);
    running.stop().await;
}

#[tokio::test]
async fn an_all_native_batch_reaches_the_observation_consumer_and_clickhouse() {
    let collector = collector().await;
    let (clickhouse_url, statements) = support::clickhouse().await;
    let dir = Scratch::new("native");
    let config = settings(
        &dir.0,
        &collector.url,
        &[(config::CLICKHOUSE_URL, &clickhouse_url)],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    let (batch, _definition) = support::native_batch(3);
    let answer = client()
        .post(format!("http://{address}/v1/observations/batches"))
        .header("content-type", "application/octet-stream")
        .header("x-struct-ingest-key", &key)
        .body(batch)
        .send()
        .await
        .unwrap();
    // Accepted once queued, as ingest answers an all-native batch.
    assert_eq!(answer.status().as_u16(), 202);
    // The fake stores publish no definition, so the consumer refuses the batch's records and
    // writes each as a dead letter in ClickHouse, then acknowledges the batch.
    let deadline = Instant::now() + Duration::from_secs(10);
    let dead_letters = loop {
        let found: Vec<(String, axum::body::Bytes)> = statements
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| sql.contains("observation_dead_letters"))
            .cloned()
            .collect();
        if !found.is_empty() || Instant::now() > deadline {
            break found;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        !dead_letters.is_empty(),
        "no dead letter reached ClickHouse"
    );
    assert!(dead_letters.iter().all(|(_, body)| !body.is_empty()));
    // The stop waits for nothing: the batch was written.
    let started = Instant::now();
    running.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// What ingest answered a batch: its status, and its `retry-after` if it sent one.
struct Answer {
    status: u16,
    retry_after: Option<String>,
}

/// One all-native batch sent to ingest with `key`, its last `held_back` bytes only once ingest has
/// answered and closed the connection.
///
/// Ingest refuses a batch before it reads the body and then closes the connection, so the rest of
/// the body can meet a broken pipe with the refusal already here. An HTTP client may report the
/// broken pipe and drop the answer, so this reads the connection itself while it writes. Only a
/// whole 503 excuses a broken connection: with another answer, or none, this panics.
async fn post_batch(
    address: std::net::SocketAddr,
    key: &str,
    batch: &[u8],
    held_back: usize,
) -> Answer {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let head = format!(
        "POST /v1/observations/batches HTTP/1.1\r\nhost: {address}\r\n\
         content-type: application/octet-stream\r\nx-struct-ingest-key: {key}\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        batch.len()
    );
    let (first, rest) = batch.split_at(batch.len() - held_back);
    let connection = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut reader, mut writer) = connection.into_split();
    let (close, closed) = tokio::sync::oneshot::channel();
    let mut answer = Vec::new();
    let write = async {
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(first).await?;
        if !rest.is_empty() {
            let _ = closed.await;
        }
        writer.write_all(rest).await
    };
    let read = async {
        let read = reader.read_to_end(&mut answer).await;
        let _ = close.send(());
        read
    };
    let (sent, read) =
        tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(write, read) })
            .await
            .expect("ingest answers and closes the connection");

    let text = String::from_utf8(answer).unwrap();
    let seen = format!("sent {sent:?}, read {read:?}: {text:?}");
    let (head, body) = text.split_once("\r\n\r\n").expect(&seen);
    let header = |name: &str| {
        head.lines()
            .filter_map(|line| line.split_once(": "))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.to_string())
    };
    let status = head.split(' ').nth(1).expect(&seen).parse().expect(&seen);
    assert_eq!(
        header("content-length"),
        Some(body.len().to_string()),
        "{seen}"
    );
    for error in [sent.err(), read.err()].into_iter().flatten() {
        use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
        assert!(
            status == 503 && matches!(error.kind(), BrokenPipe | ConnectionReset),
            "{seen}"
        );
    }
    Answer {
        status,
        retry_after: header("retry-after"),
    }
}

/// Every event the stand-in ClickHouse stored: its batch's sequence and its position there, in
/// order. The fake stores publish no definition, so the consumer stores each as a dead letter.
fn stored_events(statements: &support::Received) -> Vec<(u64, u64)> {
    use struct_observation_codec::format2::parse_record_header;
    use struct_observations::dead_letter_table::{COLUMNS, TABLE};
    use struct_observations::deadletter::{decode, Kept, Reader};

    let names = struct_observations::typed::names_and_types(&[], &COLUMNS).len();
    let mut events = Vec::new();
    for (sql, body) in statements.0.lock().unwrap().iter() {
        if !sql.contains(TABLE) {
            continue;
        }
        let mut rows = Reader(&body[names..]);
        while !rows.is_empty() {
            let (_timestamp, _reason) = (rows.take(8).unwrap(), rows.bytes().unwrap());
            let _kind = rows.u8().unwrap();
            let Kept::Record(event) = decode(rows.bytes().unwrap()).unwrap().kept else {
                panic!("a whole batch was refused");
            };
            let batch = parse_record_header(event.record_header).unwrap();
            events.push((batch.sequence, event.position));
        }
    }
    events.sort_unstable();
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_consumer_that_cannot_write_fills_the_queue_to_its_bound_then_recovers() {
    let collector = collector().await;
    let (clickhouse_url, statements, hold) = support::clickhouse_held(true).await;
    let dir = Scratch::new("saturated");
    let config = settings(
        &dir.0,
        &collector.url,
        &[
            (config::CLICKHOUSE_URL, &clickhouse_url),
            (config::INGEST_QUEUE_BYTES, "16777216"),
        ],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;

    // ClickHouse holds every insert, so the consumer writes nothing and ingest's queue fills: past
    // its bound a batch gets a retryable 503, and what was accepted fits within the bound.
    // The consumer writes at most 1,000 dead letters a minute, so the batches that fit hold fewer.
    const EVENTS: usize = 50;
    let size = support::native_batch_of(EVENTS, 4000, 0).len();
    let mut accepted = 0;
    let mut refusal = None;
    for sequence in 1..=64 {
        let batch = support::native_batch_of(EVENTS, 4000, sequence);
        let answer = post_batch(address, &key, &batch, 0).await;
        match answer.status {
            202 => accepted += 1,
            503 => {
                refusal = Some(answer.retry_after.is_some());
                break;
            }
            other => panic!("batch {sequence}: {other}"),
        }
    }
    assert_eq!(
        refusal,
        Some(true),
        "a full queue refuses with a retryable 503"
    );
    assert!(accepted >= 1, "some batches were accepted first");
    assert!(
        accepted * size <= 16 * 1024 * 1024 + size,
        "{accepted} batches of {size} bytes held"
    );
    // A batch only half sent gets the same answer, whatever then happens to its other half.
    let batch = support::native_batch_of(EVENTS, 4000, 100);
    let answer = post_batch(address, &key, &batch, size / 2).await;
    assert_eq!((answer.status, answer.retry_after.is_some()), (503, true));

    // Released, the consumer writes what it held and ingest takes batches again.
    hold.send(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let answer = post_batch(address, &key, &support::native_batch_of(1, 10, 1_000), 0).await;
        if answer.status == 202 {
            break;
        }
        assert_eq!(answer.status, 503);
        assert!(Instant::now() < deadline, "admission never recovered");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Every event of every accepted batch is stored once, and none of a refused batch.
    let mut expected: Vec<(u64, u64)> = (1..=accepted as u64)
        .flat_map(|sequence| (0..EVENTS as u64).map(move |position| (sequence, position)))
        .collect();
    expected.push((1_000, 0));
    while stored_events(&statements).len() < expected.len() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    running.stop().await;
    let stored = stored_events(&statements);
    assert!(
        stored == expected,
        "{} events stored, {} accepted",
        stored.len(),
        expected.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_while_the_consumer_cannot_write_keeps_its_budget() {
    let collector = collector().await;
    let (clickhouse_url, _statements, _hold) = support::clickhouse_held(true).await;
    let dir = Scratch::new("stalled_stop");
    let config = settings(
        &dir.0,
        &collector.url,
        &[
            (config::CLICKHOUSE_URL, &clickhouse_url),
            (config::SHUTDOWN_TIMEOUT_SECONDS, "2"),
        ],
    );
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    for sequence in 1..=3 {
        let batch = support::native_batch_of(10, 100, sequence);
        assert_eq!(post_batch(address, &key, &batch, 0).await.status, 202);
    }
    // The consumer holds batches it cannot write; the stop still ends within its budget (the
    // binary keeps a second of it for its exit), the consumer aborted past the deadline.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    running.stop().await;
    let took = started.elapsed();
    assert!(took < Duration::from_millis(2_700), "{took:?}");
}
