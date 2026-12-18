//! The server against a real PostgreSQL and ClickHouse. Every test is `#[ignore]`d: it needs
//!
//! - `STRUCT_SERVER_TEST_POSTGRES_URL`, a direct URL whose role may create databases, and
//! - `STRUCT_SERVER_TEST_CLICKHOUSE_URL`, `_USER` and `_PASSWORD`, a login that may create
//!   databases.
//!
//! Each test makes a PostgreSQL database and a ClickHouse database of its own, and drops both when
//! it passes. A small HTTP server stands in for the collector; the README's manual proof runs the
//! real one. Never point these at a server you care about. The README says how to run them.

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::OriginalUri;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::Connection;
use struct_server::cli::Role;
use struct_server::config::{self, Config};
use struct_server::server::{start, Running};
use struct_server::stores::{RealStores, Stopping, Stores};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} is not set: see the README, \"Tests that need PostgreSQL and ClickHouse\"")
    })
}

fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

/// A PostgreSQL database and a ClickHouse database of the test's own, and a directory.
struct Fresh {
    name: String,
    dir: PathBuf,
}

impl Fresh {
    async fn new(prefix: &str) -> Fresh {
        let name = format!("{prefix}_{}", stamp());
        let options: PgConnectOptions = var("STRUCT_SERVER_TEST_POSTGRES_URL").parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let dir = std::env::temp_dir().join(format!("struct-server-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        Fresh { name, dir }
    }

    /// The settings of one copy of the server on these stores, with a data directory of its own.
    fn config(&self, copy: &str, collector_url: &str) -> Config {
        let mut url = reqwest::Url::parse(&var("STRUCT_SERVER_TEST_POSTGRES_URL")).unwrap();
        url.set_path(&format!("/{}", self.name));
        let url = url.to_string();
        let data_dir = self.dir.join(copy);
        let vars: HashMap<&str, String> = HashMap::from([
            (config::POSTGRES_URL, url),
            (
                config::CLICKHOUSE_URL,
                var("STRUCT_SERVER_TEST_CLICKHOUSE_URL"),
            ),
            (
                config::CLICKHOUSE_USER,
                var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
            ),
            (
                config::CLICKHOUSE_PASSWORD,
                var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD"),
            ),
            (config::CLICKHOUSE_DATABASE, self.name.clone()),
            (config::DATA_DIR, data_dir.display().to_string()),
            (config::LISTEN_ADDRESS, "127.0.0.1".to_string()),
            (config::PORT, "0".to_string()),
            (config::COLLECTOR_URL, collector_url.to_string()),
        ]);
        Config::from_vars(|name| vars.get(name).cloned()).unwrap()
    }

    async fn postgres_count(&self, sql: &str) -> i64 {
        let options: PgConnectOptions = var("STRUCT_SERVER_TEST_POSTGRES_URL").parse().unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.database(&self.name))
            .await
            .unwrap();
        let count = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        count
    }

    async fn clickhouse(&self, sql: &str) -> String {
        let response = reqwest::Client::new()
            .post(format!("{}/", var("STRUCT_SERVER_TEST_CLICKHOUSE_URL")))
            .basic_auth(
                var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
                Some(var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD")),
            )
            .body(sql.to_string())
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{sql}");
        response.text().await.unwrap()
    }

    async fn finish(self) {
        let options: PgConnectOptions = var("STRUCT_SERVER_TEST_POSTGRES_URL").parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
        self.clickhouse(&format!("DROP DATABASE IF EXISTS {}", self.name))
            .await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A stand-in for the collector that answers every export with 200.
async fn collector() -> (String, Arc<Mutex<Vec<String>>>) {
    let received: Arc<Mutex<Vec<String>>> = Arc::default();
    let app = Router::new().route(
        "/v1/{signal}",
        post({
            let received = received.clone();
            move |OriginalUri(uri): OriginalUri| async move {
                received.lock().unwrap().push(uri.path().to_string());
                ""
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), received)
}

fn dropped_lines() -> tracing_appender::non_blocking::ErrorCounter {
    let (writer, guard) = tracing_appender::non_blocking(std::io::sink());
    let dropped = writer.error_counter();
    drop(guard);
    dropped
}

async fn run(config: &Config) -> Running {
    start(
        Role::All,
        config,
        &mut RealStores::new(config),
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap()
}

async fn make_ingest_key(running: &Running, admin: &str) -> String {
    let body: Value = reqwest::Client::new()
        .post(format!(
            "http://{}/api/ingest-keys/",
            running.addresses().main
        ))
        .bearer_auth(admin)
        .json(&json!({ "name": "proof" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["token"].as_str().unwrap().to_string()
}

async fn send_traces(running: &Running, key: &str) -> u16 {
    reqwest::Client::new()
        .post(format!("http://{}/v1/traces", running.addresses().main))
        .header("content-type", "application/x-protobuf")
        .header("x-struct-ingest-key", key)
        .body(Vec::new())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

fn admin_key_in(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("admin-key"))
        .ok()
        .map(|key| key.trim().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn migrate_brings_both_databases_to_head_and_again_changes_nothing() {
    let fresh = Fresh::new("struct_server_migrate").await;
    let config = fresh.config("one", "http://127.0.0.1:1");
    for _ in 0..2 {
        let mut stores = RealStores::new(&config);
        let postgres = stores.postgres(&Stopping::never()).await.unwrap();
        postgres.pool.unwrap().close().await;
        stores.clickhouse(&Stopping::never()).await.unwrap();
    }
    let migrations = struct_store::MIGRATOR.iter().count() as i64;
    assert_eq!(
        fresh
            .postgres_count("SELECT count(*) FROM struct._sqlx_migrations")
            .await,
        migrations
    );
    let applied = fresh
        .clickhouse(&format!(
            "SELECT count() FROM {}.struct_migrations",
            fresh.name
        ))
        .await;
    assert_eq!(
        applied.trim(),
        struct_telemetry::migrations::all().len().to_string()
    );
    let columns = fresh
        .clickhouse(&format!(
            "DESC TABLE {}.otel_logs FORMAT TabSeparated",
            fresh.name
        ))
        .await;
    assert!(columns.lines().any(|line| line.starts_with("EventName\t")));
    // The Observation consumer's dead letters' table is a migration's, with the runner's
    // deduplication window on a plain engine.
    let dead_letters = fresh
        .clickhouse(&format!(
            "SELECT engine_full FROM system.tables WHERE database = '{}' \
             AND name = 'observation_dead_letters'",
            fresh.name
        ))
        .await;
    assert!(
        dead_letters.contains("non_replicated_deduplication_window = 10000"),
        "{dead_letters}"
    );
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn copies_starting_together_store_one_administrator_key_and_share_their_keys() {
    let fresh = Fresh::new("struct_server_copies").await;
    let (collector_url, received) = collector().await;
    let configs: Vec<Config> = ["a", "b", "c"]
        .iter()
        .map(|copy| fresh.config(copy, &collector_url))
        .collect();
    let starts: Vec<_> = configs
        .iter()
        .cloned()
        .map(|config| tokio::spawn(async move { run(&config).await }))
        .collect();
    let mut copies = Vec::new();
    for started in starts {
        copies.push(started.await.unwrap());
    }
    // One administrator key, written by the one copy that stored it.
    let written: Vec<String> = configs
        .iter()
        .filter_map(|config| admin_key_in(&config.data_dir))
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    assert_eq!(
        fresh
            .postgres_count("SELECT count(*) FROM struct.keys WHERE kind = 'admin'")
            .await,
        1
    );
    assert_eq!(
        fresh
            .postgres_count("SELECT count(*) FROM struct.ingest_key_signing_secrets")
            .await,
        1
    );
    // A key made on one copy is taken by every copy's ingest.
    let key = make_ingest_key(&copies[0], &written[0]).await;
    for copy in &copies {
        assert_eq!(send_traces(copy, &key).await, 200);
    }
    assert_eq!(received.lock().unwrap().len(), 3);
    for copy in copies {
        copy.stop().await;
    }
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn keys_survive_a_restart() {
    let fresh = Fresh::new("struct_server_restart").await;
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    let first = run(&config).await;
    let admin = admin_key_in(&config.data_dir).unwrap();
    let key = make_ingest_key(&first, &admin).await;
    assert_eq!(send_traces(&first, &key).await, 200);
    first.stop().await;

    let second = run(&config).await;
    // Nothing new was made: the same administrator key signs in, and the ingest key still sends.
    assert_eq!(admin_key_in(&config.data_dir).unwrap(), admin);
    assert_eq!(send_traces(&second, &key).await, 200);
    let me = reqwest::Client::new()
        .get(format!(
            "http://{}/api/ingest-keys/",
            second.addresses().main
        ))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status().as_u16(), 200);
    second.stop().await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn compact_batch_definitions_are_read_from_postgresql() {
    use struct_ingest::observations::DefinitionStore;
    use struct_server::definitions::PgDefinitions;
    use tokio::time::{Duration, Instant};

    let fresh = Fresh::new("struct_server_definitions").await;
    let config = fresh.config("one", "http://127.0.0.1:1");
    let postgres = RealStores::new(&config)
        .postgres(&Stopping::never())
        .await
        .unwrap();
    let pool = postgres.pool.unwrap();
    // The table holds a definition's text under the SHA-256 of that text.
    let text = r#"{"kind":"event","version":1}"#;
    let id = struct_api::auth::keys::key_hash(text);
    sqlx::query(
        "INSERT INTO struct.observation_encodings (encoding_id, definition_json) VALUES ($1, $2)",
    )
    .bind(&id)
    .bind(text)
    .execute(&pool)
    .await
    .unwrap();
    let store = PgDefinitions::new(pool.clone(), &config.postgres.schema);
    let unknown = "0".repeat(64);
    let soon = || Instant::now() + Duration::from_secs(5);

    let mut found = Vec::new();
    store
        .lookup(
            &(),
            &[id.clone(), unknown.clone()],
            1 << 20,
            soon(),
            &mut found,
        )
        .await
        .unwrap();
    assert_eq!(found, vec![Some(text.to_string()), None]);

    // Reading stops after the answer that takes the text past what the batch may hold.
    let mut found = Vec::new();
    store
        .lookup(
            &(),
            &[id.clone(), id.clone(), id.clone()],
            1,
            soon(),
            &mut found,
        )
        .await
        .unwrap();
    assert_eq!(found.len(), 1);

    // No query starts without the time to finish it.
    let mut found = Vec::new();
    assert!(store
        .lookup(&(), &[id], 1 << 20, Instant::now(), &mut found)
        .await
        .is_err());
    assert!(found.is_empty());
    pool.close().await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn a_lock_left_by_a_dead_process_is_named_and_cleared_only_by_hand() {
    use std::time::Duration;
    use struct_server::stores::{migrate_clickhouse, unlock_clickhouse, Unlocked};

    let fresh = Fresh::new("struct_server_lock").await;
    let mut config = fresh.config("one", "http://127.0.0.1:1");
    config.migration_lock_wait = Duration::from_secs(2);
    // A process that died while it migrated left its lock behind.
    let holder = "host=gone pid=4242 started_ms=1 id=00000000deadbeef struct-telemetry=0.1.0";
    fresh
        .clickhouse(&format!("CREATE DATABASE IF NOT EXISTS {}", fresh.name))
        .await;
    fresh
        .clickhouse(&format!(
            "CREATE TABLE {}.struct_migrations_lock (created DateTime64(3, 'UTC') DEFAULT now64(3)) \
             ENGINE = MergeTree ORDER BY tuple() COMMENT '{holder}'",
            fresh.name
        ))
        .await;
    let never = Stopping::never();
    let migrate = || {
        migrate_clickhouse(
            &config.clickhouse,
            config.store_wait,
            config.migration_lock_wait,
            &never,
        )
    };
    let message = migrate().await.unwrap_err().to_string();
    assert!(
        message.contains(&format!("The holder: {holder}.")),
        "{message}"
    );
    assert!(message.contains(", since 20"), "{message}");
    assert!(
        message.contains(&format!("struct-server migrate --unlock '{holder}'")),
        "{message}"
    );
    // A stop asked for while the start waits for the lock ends the wait, and leaves the lock.
    let (ask, asked) = tokio::sync::watch::channel(false);
    let waiting = {
        let clickhouse = config.clickhouse.clone();
        let store_wait = config.store_wait;
        tokio::spawn(async move {
            let stopping = Stopping::new(asked);
            migrate_clickhouse(&clickhouse, store_wait, Duration::from_secs(60), &stopping)
                .await
                .map_err(|error| error.to_string())
        })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let asked_at = std::time::Instant::now();
    ask.send(true).unwrap();
    let stopped = waiting.await.unwrap();
    assert_eq!(
        stopped,
        Err("a stop was asked for before the start finished".to_string())
    );
    assert!(asked_at.elapsed() < Duration::from_millis(1500));
    let still = fresh
        .clickhouse(&format!(
            "SELECT comment FROM system.tables WHERE database = '{}' AND name = 'struct_migrations_lock'",
            fresh.name
        ))
        .await;
    assert_eq!(still.trim(), holder);
    // Naming another holder clears nothing.
    assert_eq!(
        unlock_clickhouse(&config.clickhouse, "host=someone-else")
            .await
            .unwrap(),
        Unlocked::HeldBy(holder.to_string())
    );
    // The holder named clears it once, and the next start applies the migrations.
    assert_eq!(
        unlock_clickhouse(&config.clickhouse, holder).await.unwrap(),
        Unlocked::Cleared
    );
    assert_eq!(
        unlock_clickhouse(&config.clickhouse, holder).await.unwrap(),
        Unlocked::Free
    );
    migrate().await.unwrap();
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn a_compact_batch_is_rebuilt_against_definitions_in_postgresql() {
    let fresh = Fresh::new("struct_server_compact").await;
    let (collector_url, received) = collector().await;
    let mut config = fresh.config("one", &collector_url);
    // A schema other than the default.
    config.postgres.schema = struct_store::Schema::new("obs_test").unwrap();
    let running = run(&config).await;
    let admin = admin_key_in(&config.data_dir).unwrap();
    let key = make_ingest_key(&running, &admin).await;
    let (batch, definition) = support::compact_batch(2);
    let send = |batch: Vec<u8>| {
        let address = running.addresses().main;
        let key = key.clone();
        async move {
            reqwest::Client::new()
                .post(format!("http://{address}/v1/observations/batches"))
                .header("content-type", "application/octet-stream")
                .header("x-struct-ingest-key", &key)
                .body(batch)
                .send()
                .await
                .unwrap()
        }
    };
    // Before its definition is published: a retryable 503 that names it, and nothing forwarded.
    let refused = send(batch.clone()).await;
    assert_eq!(refused.status().as_u16(), 503);
    assert_eq!(
        refused.headers()["x-struct-observation-error"],
        "unknown-definition"
    );
    assert!(received.lock().unwrap().is_empty());
    // Published in the configured schema: rebuilt into OTLP logs and forwarded.
    let options: PgConnectOptions = var("STRUCT_SERVER_TEST_POSTGRES_URL").parse().unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.database(&fresh.name))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO obs_test.observation_encodings (encoding_id, definition_json) VALUES ($1, $2)",
    )
    .bind(struct_api::auth::keys::key_hash(&definition))
    .bind(&definition)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let accepted = send(batch).await;
    assert_eq!(accepted.status().as_u16(), 200);
    assert_eq!(received.lock().unwrap().as_slice(), ["/v1/logs"]);
    running.stop().await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn an_all_native_batch_lands_in_clickhouse_as_typed_rows() {
    let fresh = Fresh::new("struct_server_native").await;
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    let running = run(&config).await;
    // Publishing stores a definition's canonical text under its SHA-256.
    let (batch, definition) = support::native_batch(3);
    let options: PgConnectOptions = var("STRUCT_SERVER_TEST_POSTGRES_URL").parse().unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.database(&fresh.name))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO struct.observation_encodings (encoding_id, definition_json) VALUES ($1, $2)",
    )
    .bind(struct_api::auth::keys::key_hash(&definition))
    .bind(&definition)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let admin = admin_key_in(&config.data_dir).unwrap();
    let key = make_ingest_key(&running, &admin).await;
    let answer = reqwest::Client::new()
        .post(format!(
            "http://{}/v1/observations/batches",
            running.addresses().main
        ))
        .header("content-type", "application/octet-stream")
        .header("x-struct-ingest-key", &key)
        .body(batch)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 202);
    let count = |table: &'static str| {
        let fresh = &fresh;
        async move {
            fresh
                .clickhouse(&format!("SELECT count() FROM {}.{table}", fresh.name))
                .await
                .trim()
                .to_string()
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while count("observation_events").await != "3" {
        assert!(
            std::time::Instant::now() < deadline,
            "events: {}, dead letters: {}",
            count("observation_events").await,
            count("observation_dead_letters").await
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(count("observation_dead_letters").await, "0");
    running.stop().await;
    fresh.finish().await;
}

// Exercise the server's own writer construction and observe the bridge's queue charge.
// A repeated four-byte character expands once per RowBinary row but stays small on ingress.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn server_groups_whole_batches_within_the_writer_budget() {
    use std::io::Write;
    use std::time::Duration;
    use struct_ingest::in_process;
    use struct_ingest::queue::RecordQueue;
    use struct_observation_codec::Definition;
    use struct_observations::combine::Combine;
    use struct_observations::process::{process, Origin};
    use struct_observations::store::MemoryEncodings;
    use struct_observations::typed::Prefix;
    use struct_server::observations::Consumer;
    use tokio::time::{sleep, timeout, Instant};

    let service = "\u{10000}".repeat(4_000);
    for (budget, rows, fit) in [(1 << 30, 1024, 4), (16 << 20, 128, 2)] {
        let fresh = Fresh::new("struct_server_groups").await;
        let (url, _received) = collector().await;
        let mut config = fresh.config("one", &url);
        assert_eq!(config.clickhouse.insert_bytes_in_flight, 1 << 30);
        config.clickhouse.insert_bytes_in_flight = budget;
        RealStores::new(&config)
            .clickhouse(&Stopping::never())
            .await
            .unwrap();
        let (sample, text) = support::native_batch_for(rows, &service, 1);
        let lookup = MemoryEncodings::new();
        let id = lookup.insert(&text).unwrap();
        let definition = Definition::from_json(text.as_bytes()).unwrap();
        let definitions = HashMap::from([(id, Arc::new(definition))]);
        let input = process(
            &sample,
            Origin::default(),
            Prefix::none(),
            &definitions,
            struct_observation_codec::MAX_OTLP_BYTES,
        )
        .event_rows()
        .unwrap();
        assert_eq!(input.count, rows);
        let bytes = input.rows.len();
        let header = input.header.len();
        drop(input);
        let limit = Combine::OPEN_SOURCE.within(budget).max_bytes;
        assert!(header + bytes * fit <= limit);
        assert!(header + bytes * (fit + 1) > limit);

        let wait = Duration::from_secs(5);
        let (queue, records) = in_process::channel(config.ingest.queue_bytes, wait);
        let consumer = Consumer::start(records, &config, lookup).unwrap();
        let db = &fresh.name;
        let totals = format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {db}.observation_events FORMAT TSV"
        );
        // Fill the last few bytes with a one-row batch. Verify its encoded
        // length independently so a change in framing cannot move the boundary.
        let width = bytes / rows;
        let whole = (limit - header) / width;
        let tail = whole - rows * fit;
        let extra = (limit - header) % width - (width - service.len());
        let mut padding = "\u{10000}".repeat(extra / 4);
        padding.push_str(&"x".repeat(extra % 4));
        let pad = support::native_batch_for(1, &padding, 2).0;
        let last = process(
            &pad,
            Origin::default(),
            Prefix::none(),
            &definitions,
            struct_observation_codec::MAX_OTLP_BYTES,
        )
        .event_insert_bytes(0);
        assert_eq!(whole * width + last, limit);

        let mut total = 0;
        let mut seed = 10;
        // Warm the catalogs, time an isolated batch, then exceed the cap by one batch.
        let mut phases = vec![(1, 1), (1, rows), (fit + 1, rows), (fit, rows)];
        if budget == 16 << 20 {
            phases.push((1, 3 * rows));
        }
        for (count, size) in phases {
            let mut batches = Vec::new();
            for _ in 0..count {
                seed += 1;
                batches.push(support::native_batch_for(size, &service, seed).0);
            }
            let isolated = count == 1 && size == rows;
            if isolated {
                // The materialized view delays the insert acknowledgement even
                // after the grouping timer has expired.
                fresh
                    .clickhouse(&format!(
                        "CREATE MATERIALIZED VIEW {db}.delay ENGINE = Null AS \
                         SELECT Position FROM {db}.observation_events WHERE sleep(0.6) = 1"
                    ))
                    .await;
            }
            let mut group = header + width * size * count.min(fit);
            let mut added = count * size;
            if count == fit {
                seed += 1;
                batches.push(support::native_batch_for(tail, &service, seed).0);
                batches.push(pad.clone());
                group = limit;
                added += tail + 1;
            }
            let sent_count = batches.len();
            let started = Instant::now();
            for batch in batches {
                let sent = queue.send("observation-batches", &[], &batch);
                sent.await.unwrap();
            }
            let queued = queue.queued_bytes();
            if isolated {
                sleep(Duration::from_millis(250)).await;
                assert_eq!(queue.queued_bytes(), queued);
                assert!(queued > 0);
                assert_eq!(fresh.clickhouse(&totals).await.trim(), "1\t1");
                let active = format!(
                    "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
                     AND elapsed > 0.1 AND position(replaceAll(query, '`', ''), \
                     '{db}.observation_events') > 0"
                );
                timeout(wait, async {
                    while fresh.clickhouse(&active).await.trim() == "0" {
                        sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .unwrap();
                let held = queue.queued_bytes();
                assert_eq!(held, queued);
                let ms = started.elapsed().as_millis();
                writeln!(
                    std::io::stdout().lock(),
                    "budget={budget} insert_active_after_ms={ms} held_queue_bytes={held}"
                )
                .unwrap();
            }
            timeout(Duration::from_secs(30), async {
                while queue.queued_bytes() != 0 {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let elapsed = started.elapsed().as_millis();
            total += added;
            let stored = fresh.clickhouse(&totals).await;
            assert_eq!(stored.trim(), format!("{total}\t{total}"));
            writeln!(
                std::io::stdout().lock(),
                "budget={budget} batches={sent_count} rows={added} queued={queued} \
                 largest_input_group={group} drain_ms={elapsed} count/unique={}",
                stored.trim()
            )
            .unwrap();
            if isolated {
                assert!(elapsed >= 1_500);
                fresh.clickhouse(&format!("DROP TABLE {db}.delay")).await;
            }
        }
        drop(queue);
        consumer.stop(Instant::now() + Duration::from_secs(5)).await;
        fresh.clickhouse("SYSTEM FLUSH LOGS").await;
        let inserts = fresh
            .clickhouse(&format!(
                "SELECT written_rows, if(position(query, 'FORMAT Native') > 0, 'Native', \
                 if(position(query, 'FORMAT RowBinaryWithNamesAndTypes') > 0, 'RowBinary', '?')) \
                 FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
                 AND position(query, '`{db}`.`observation_events`') > 0 ORDER BY written_rows FORMAT TSV"
            ))
            .await;
        writeln!(std::io::stdout().lock(), "inserts\n{inserts}").unwrap();
        let mut expected = [1, rows, rows, rows * fit, whole + 1]
            .map(|n| format!("{n}\tNative\n"))
            .concat();
        if budget == 16 << 20 {
            expected.push_str("384\tRowBinary\n");
        }
        assert_eq!(inserts, expected);
        fresh.finish().await;
    }
}

/// What the ClickHouse stand-in does to the next `observation_events` insert.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    None,
    /// Store it, then answer with an error: the acknowledgement is lost.
    Lost,
    /// Store only its earliest record day's rows, then answer with an error: a cut insert that
    /// spanned two days.
    OneDay,
}

/// A stand-in for ClickHouse in front of the real one. It passes every request through, except
/// that it applies `fault` to the next insert into `database`'s `observation_events` and counts
/// the rows a [`Fault::OneDay`] kept.
async fn faulty_clickhouse(
    database: String,
    fault: Arc<Mutex<Fault>>,
    kept: Arc<Mutex<u64>>,
) -> String {
    use axum::body::Bytes;
    use axum::extract::RawQuery;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;

    let upstream = var("STRUCT_SERVER_TEST_CLICKHOUSE_URL");
    let client = reqwest::Client::new();
    let handler = move |RawQuery(raw): RawQuery, headers: HeaderMap, body: Bytes| {
        let (upstream, client, database) = (upstream.clone(), client.clone(), database.clone());
        let (fault, kept) = (fault.clone(), kept.clone());
        async move {
            let mut url = reqwest::Url::parse(&format!("{upstream}/")).unwrap();
            url.set_query(raw.as_deref());
            let table = format!("`{database}`.`observation_events`");
            let statement = url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            let applied = if statement.starts_with("INSERT INTO") && statement.contains(&table) {
                std::mem::replace(&mut *fault.lock().unwrap(), Fault::None)
            } else {
                Fault::None
            };
            if applied == Fault::OneDay {
                let staged = statement.replace(&table, &format!("`{database}`.`staging`"));
                let pairs: Vec<(String, String)> = url
                    .query_pairs()
                    .map(|(name, value)| {
                        let value = if name == "query" {
                            staged.clone()
                        } else {
                            value.into_owned()
                        };
                        (name.into_owned(), value)
                    })
                    .collect();
                url.query_pairs_mut().clear().extend_pairs(pairs);
            }
            let mut request = client.post(url).body(body.to_vec());
            for name in ["authorization", "content-type", "content-encoding"] {
                if let Some(value) = headers.get(name) {
                    request = request.header(name, value.as_bytes());
                }
            }
            let response = request.send().await.unwrap();
            let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
            let exception = response
                .headers()
                .get("x-clickhouse-exception-code")
                .cloned();
            let text = response.bytes().await.unwrap();
            if applied == Fault::None {
                let mut answer = (status, text).into_response();
                if let Some(code) = exception {
                    answer.headers_mut().insert(
                        "x-clickhouse-exception-code",
                        code.as_bytes().try_into().unwrap(),
                    );
                }
                return answer;
            }
            assert!(status.is_success(), "{}", String::from_utf8_lossy(&text));
            if applied == Fault::OneDay {
                let first = format!(
                    "toDate(Timestamp) = (SELECT min(toDate(Timestamp)) FROM {database}.staging)"
                );
                let count = clickhouse_at(
                    &client,
                    &format!("SELECT count() FROM {database}.staging WHERE {first}"),
                )
                .await;
                *kept.lock().unwrap() += count.trim().parse::<u64>().unwrap();
                for sql in [
                    format!(
                        "INSERT INTO {database}.observation_events SELECT * FROM {database}.staging \
                         WHERE {first}"
                    ),
                    format!("TRUNCATE TABLE {database}.staging"),
                ] {
                    clickhouse_at(&client, &sql).await;
                }
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{applied:?} (the test's fault)"),
            )
                .into_response()
        }
    };
    let app = Router::new()
        .route("/", axum::routing::any(handler))
        .layer(axum::extract::DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

async fn clickhouse_at(client: &reqwest::Client, sql: &str) -> String {
    let response = client
        .post(format!("{}/", var("STRUCT_SERVER_TEST_CLICKHOUSE_URL")))
        .basic_auth(
            var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
            Some(var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD")),
        )
        .body(sql.to_string())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{sql}");
    response.text().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn combined_groups_pass_65536_rows_and_store_each_row_once_through_faults_and_restarts() {
    use std::time::Duration;
    use struct_ingest::in_process;
    use struct_ingest::queue::RecordQueue;
    use struct_observations::store::MemoryEncodings;
    use struct_server::observations::Consumer;
    use tokio::time::{sleep, timeout, Instant};

    let fresh = Fresh::new("struct_server_combine_faults").await;
    let db = fresh.name.clone();
    let (collector_url, _received) = collector().await;
    let mut config = fresh.config("one", &collector_url);
    assert_eq!(config.clickhouse.insert_bytes_in_flight, 1 << 30);
    RealStores::new(&config)
        .clickhouse(&Stopping::never())
        .await
        .unwrap();
    fresh
        .clickhouse(&format!(
            "CREATE TABLE {db}.staging AS {db}.observation_events ENGINE = Memory"
        ))
        .await;
    let fault = Arc::new(Mutex::new(Fault::None));
    let kept = Arc::new(Mutex::new(0));
    config.clickhouse.url = faulty_clickhouse(db.clone(), fault.clone(), kept.clone()).await;

    // Batches of 4,096 events, each in one record day: today or yesterday, alternately.
    const ROWS: usize = 4_096;
    const BURST: u32 = 24;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let batch = |n: u32, rows: usize| {
        let mut seed = [9u8; 16];
        seed[..4].copy_from_slice(&n.to_be_bytes());
        let day = u64::from(n % 2) * 86_400 * 1_000_000_000;
        support::native_batch_at(rows, "combine-probe", seed, now - day).0
    };
    let text = support::native_batch_at(1, "combine-probe", [0; 16], now).1;
    let lookup = || {
        let lookup = MemoryEncodings::new();
        lookup.insert(&text).unwrap();
        lookup
    };
    let totals = format!(
        "SELECT count(), uniqExact(BatchSeed, Position), uniqExact(toDate(Timestamp)) \
         FROM {db}.observation_events FORMAT TSV"
    );
    let largest_native = |since: &str| {
        format!(
            "SELECT max(written_rows) FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, 'FORMAT Native') > 0 \
             AND position(query, '`{db}`.`observation_events`') > 0 \
             AND event_time_microseconds >= toDateTime64('{since}', 6) FORMAT TSV"
        )
    };
    let clock = "SELECT now64(6) FORMAT TSV";
    let busy = format!(
        "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
         AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
    );
    let wait = Duration::from_secs(5);
    async fn send(queue: &in_process::InProcessQueue, bodies: Vec<Vec<u8>>) {
        for body in bodies {
            queue.send("observation-batches", &[], &body).await.unwrap();
        }
    }
    async fn drained(queue: &in_process::InProcessQueue) {
        timeout(Duration::from_secs(60), async {
            while queue.queued_bytes() != 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    let batches = |numbers: std::ops::Range<u32>, rows: usize| -> Vec<Vec<u8>> {
        numbers.map(|n| batch(n, rows)).collect()
    };
    let expect = |rows: usize| format!("{rows}\t{rows}\t2");

    let (queue, records) = in_process::channel(config.ingest.queue_bytes, wait);
    let consumer = Consumer::start(records, &config, lookup()).unwrap();

    // 1. One group of 24 batches, 98,304 rows across two days, whose acknowledgement is lost.
    let since = fresh.clickhouse(clock).await.trim().to_string();
    *fault.lock().unwrap() = Fault::Lost;
    send(&queue, batches(0..BURST, ROWS)).await;
    drained(&queue).await;
    assert_eq!(*fault.lock().unwrap(), Fault::None);
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(24 * ROWS));
    fresh.clickhouse("SYSTEM FLUSH LOGS").await;
    let largest: usize = fresh
        .clickhouse(&largest_native(&since))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(largest > 65_536, "{largest}");

    // 2. A group cut after its first day: the writer stores the missing rows.
    *fault.lock().unwrap() = Fault::OneDay;
    send(&queue, batches(BURST..2 * BURST, ROWS)).await;
    drained(&queue).await;
    assert_eq!(*fault.lock().unwrap(), Fault::None);
    assert_eq!(*kept.lock().unwrap(), 12 * ROWS as u64);
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(48 * ROWS));

    // 3. After both faults, the writer's budget is whole again: the next group is Native.
    let since = fresh.clickhouse(clock).await.trim().to_string();
    send(&queue, batches(2 * BURST..3 * BURST, ROWS)).await;
    drained(&queue).await;
    fresh.clickhouse("SYSTEM FLUSH LOGS").await;
    let largest: usize = fresh
        .clickhouse(&largest_native(&since))
        .await
        .trim()
        .parse()
        .unwrap();
    assert!(largest > 65_536, "{largest}");
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(72 * ROWS));

    // 4. Every batch resent, to this writer and to a restarted one: nothing is stored twice.
    send(&queue, batches(0..3 * BURST, ROWS)).await;
    drained(&queue).await;
    drop(queue);
    consumer.stop(Instant::now() + Duration::from_secs(5)).await;
    let (queue, records) = in_process::channel(config.ingest.queue_bytes, wait);
    let consumer = Consumer::start(records, &config, lookup()).unwrap();
    send(&queue, batches(0..3 * BURST, ROWS)).await;
    drained(&queue).await;
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(72 * ROWS));

    // 5. A writer stopped as soon as its group is queued, then restarted and sent it again.
    send(&queue, batches(3 * BURST..4 * BURST, ROWS)).await;
    drop(queue);
    consumer.stop(Instant::now()).await;
    timeout(Duration::from_secs(30), async {
        while fresh.clickhouse(&busy).await.trim() != "0" {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let (queue, records) = in_process::channel(config.ingest.queue_bytes, wait);
    let consumer = Consumer::start(records, &config, lookup()).unwrap();
    send(&queue, batches(3 * BURST..4 * BURST, ROWS)).await;
    drained(&queue).await;
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(96 * ROWS));

    // 6. A lone small batch is stored once its group's second has passed.
    let started = Instant::now();
    send(&queue, batches(4 * BURST..4 * BURST + 1, 10)).await;
    drained(&queue).await;
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(
        fresh.clickhouse(&totals).await.trim(),
        expect(96 * ROWS + 10)
    );

    drop(queue);
    consumer.stop(Instant::now() + Duration::from_secs(5)).await;
    fresh.finish().await;
}

/// One Observation definition, as an author writes it: an event and a counter when a job returns.
const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

/// An SDK's account of itself, one the API's client policy accepts.
const SDK: [(&str, &str); 3] = [
    ("x-struct-client", "struct-sdk-python/0.5.23"),
    ("x-struct-native", "struct-sdk-native/0.1.13; module=0.1.13"),
    (
        "x-struct-capabilities",
        "config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable",
    ),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn an_observation_published_through_the_api_is_built_in_postgresql_and_kept_across_a_restart()
{
    let fresh = Fresh::new("struct_server_observations").await;
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    let first = run(&config).await;
    let admin = admin_key_in(&config.data_dir).unwrap();
    let client = reqwest::Client::new();
    let api = format!("http://{}", first.addresses().main);

    let draft: Value = client
        .post(format!("{api}/api/observations/drafts"))
        .bearer_auth(&admin)
        .json(&json!({
            "serviceName": "checkout", "environment": "production",
            "target": {"kind": "baseline"}, "expectedTargetRevision": 0, "document": DOCUMENT,
            "operations": [{"kind": "addObservation", "observationId": "job.done"}],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let draft_id = draft["id"].as_str().unwrap_or_else(|| panic!("{draft}"));
    let receipt: Value = client
        .post(format!("{api}/api/observations/drafts/{draft_id}/publish"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(receipt["publicationRevision"], 1, "{receipt}");
    let scope = receipt["scopeId"].as_str().unwrap().to_string();

    // The server builds it in the background, into PostgreSQL.
    let publication = |api: String| {
        let (client, admin, scope) = (client.clone(), admin.clone(), scope.clone());
        async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let status: Value = client
                    .get(format!(
                        "{api}/api/observations/scopes/{scope}/publications/1"
                    ))
                    .bearer_auth(&admin)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if status["deliveryStatus"] == "ready" {
                    return status;
                }
                assert!(std::time::Instant::now() < deadline, "not built: {status}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    };
    let built = publication(api.clone()).await;
    let artifact = built["artifactId"].as_str().unwrap().to_string();
    let postgres = RealStores::new(&config)
        .postgres(&Stopping::never())
        .await
        .unwrap();
    let pool = postgres.pool.unwrap();
    let encodings: i64 = sqlx::query_scalar("SELECT count(*) FROM struct.observation_encodings")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(
        encodings > 0,
        "the encodings ingest and the consumer read are stored"
    );

    // An SDK holding an ingest key granted the pair pulls the package.
    let key: Value = client
        .post(format!("{api}/api/ingest-keys/"))
        .bearer_auth(&admin)
        .json(&json!({
            "name": "sdk",
            "observationGrants": [{"serviceName": "checkout", "environment": "production"}],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = key["token"].as_str().unwrap().to_string();
    let mut pull = client
        .get(format!(
            "{api}/api/observations/runtime/config?service=checkout&environment=production"
        ))
        .bearer_auth(&key);
    for (name, value) in SDK {
        pull = pull.header(name, value);
    }
    let pulled = pull.send().await.unwrap();
    assert_eq!(pulled.status().as_u16(), 200);
    let descriptor: Value = pulled.json().await.unwrap();
    assert_eq!(descriptor["result"]["artifactId"], artifact.as_str());
    first.stop().await;

    // Kept in PostgreSQL, so a restart serves the same publication.
    let second = run(&config).await;
    let again = publication(format!("http://{}", second.addresses().main)).await;
    assert_eq!(again["artifactId"], artifact.as_str());
    second.stop().await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn monitors_groups_and_telemetry_are_served_from_the_stores_and_kept_across_a_restart() {
    let fresh = Fresh::new("struct_server_monitors").await;
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    let client = reqwest::Client::new();
    let first = run(&config).await;
    let admin = admin_key_in(&config.data_dir).unwrap();
    let api = format!("http://{}", first.addresses().main);

    // A public address, so it needs no DNS and no allowed network; nothing is sent to it.
    let created = client
        .post(format!("{api}/api/notification-groups/"))
        .bearer_auth(&admin)
        .json(&json!({
            "name": "On call",
            "destinations": [{"type": "webhook",
                "config": {"url": "https://1.1.1.1/hooks/struct", "hmacSecret": "proof-secret"}}],
        }))
        .send()
        .await
        .unwrap();
    let status = created.status().as_u16();
    let group: Value = created.json().await.unwrap();
    assert_eq!(status, 201, "{group}");
    let group_id = group["id"].as_str().unwrap().to_string();
    let created = client
        .post(format!("{api}/api/monitors/"))
        .bearer_auth(&admin)
        .json(&json!({
            "name": "Checkout errors",
            "severity": "critical",
            "sourceType": "condition",
            "sourceConfig": {"condition": {
                "version": "struct-condition/1", "kind": "monitor", "window": "1m", "cadence": "1m",
                "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                             "filter": "service.name = 'checkout' AND status = 'error'"}],
                "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 10},
                "presentation": {"headline": "checkout had {value} failed spans in a minute"}}},
            "notificationGroupIds": [group_id],
        }))
        .send()
        .await
        .unwrap();
    let status = created.status().as_u16();
    let monitor: Value = created.json().await.unwrap();
    assert_eq!(status, 201, "{monitor}");
    let monitor_id = monitor["id"].as_str().unwrap().to_string();
    // The telemetry routes read the configured ClickHouse database: nothing was sent yet.
    let services = client
        .get(format!("{api}/api/telemetry/services"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(services.status().as_u16(), 200);
    let services: Value = services.json().await.unwrap();
    assert_eq!(services["services"], json!([]), "{services}");
    first.stop().await;

    // In PostgreSQL, so a restart serves them.
    let second = run(&config).await;
    let api = format!("http://{}", second.addresses().main);
    for path in [
        format!("/api/monitors/{monitor_id}"),
        format!("/api/notification-groups/{group_id}"),
    ] {
        let kept = client
            .get(format!("{api}{path}"))
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap();
        assert_eq!(kept.status().as_u16(), 200, "{path}");
    }
    second.stop().await;
    fresh.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn the_evaluator_is_ready_once_its_first_round_of_checks_has_run() {
    let fresh = Fresh::new("struct_server_evaluator_ready").await;
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    let running = run(&config).await;
    let url = format!("http://{}/readyz", running.addresses().main);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let body = loop {
        let answer = reqwest::get(&url).await.unwrap();
        let status = answer.status().as_u16();
        let body: Value = answer.json().await.unwrap();
        // Never ready while the evaluator is still starting.
        assert!(
            !(status == 200 && body["roles"]["evaluator"] != "serving"),
            "{body}"
        );
        if status == 200 {
            break body;
        }
        assert!(std::time::Instant::now() < deadline, "never ready: {body}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(body["roles"]["evaluator"], "serving");
    running.stop().await;
    fresh.finish().await;
}
