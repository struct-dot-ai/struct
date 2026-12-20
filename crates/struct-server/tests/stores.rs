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
        let bytes = input.bytes;
        let header = struct_observations::typed::names_and_types(
            &[],
            &struct_observations::typed::EVENT_COLUMNS,
        )
        .len();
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
    /// Also copy it, in the order it arrived, into `incoming`, then store it.
    Capture,
    /// Hold it until released, then store it (`true`) or drop it, and answer with an error.
    Hold(bool),
}

/// The ClickHouse stand-in's state, shared with the test.
#[derive(Default)]
struct Proxy {
    fault: Mutex<Option<Fault>>,
    /// Rows a [`Fault::OneDay`] kept.
    kept: Mutex<u64>,
    /// A held insert has arrived whole.
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
    /// A held insert has been stored or dropped.
    finished: tokio::sync::Notify,
    /// Hold the writer's first read of the stored seeds, which it makes before its first group,
    /// so that batches pile up waiting for it.
    hold_seeds: Mutex<bool>,
    seeds_arrived: tokio::sync::Notify,
    seeds_release: tokio::sync::Notify,
    /// The format of the last insert held by [`Fault::Hold`].
    held_format: Mutex<String>,
    /// Each faulted insert, as it arrived.
    snapshots: Mutex<Vec<Snapshot>>,
}

/// A faulted insert: its format, rows and record days, and for [`Fault::OneDay`] the rows kept.
#[derive(Debug, Default)]
struct Snapshot {
    format: String,
    rows: u64,
    days: u64,
    kept: u64,
}

impl Proxy {
    fn next(&self, fault: Fault) {
        *self.fault.lock().unwrap() = Some(fault);
    }

    fn applied(&self) -> bool {
        self.fault.lock().unwrap().is_none()
    }
}

/// A stand-in for ClickHouse in front of the real one. It passes every request through and applies
/// the proxy's fault to the next insert into `database`'s `observation_events`.
async fn faulty_clickhouse(database: String, proxy: Arc<Proxy>) -> String {
    use axum::body::Bytes;
    use axum::extract::RawQuery;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;

    let handler = move |RawQuery(raw): RawQuery, headers: HeaderMap, body: Bytes| {
        let (database, proxy) = (database.clone(), proxy.clone());
        // In a task of its own, so that a held insert finishes after its client has gone.
        let work = tokio::spawn(async move {
            let client = reqwest::Client::new();
            let mut url =
                reqwest::Url::parse(&format!("{}/", var("STRUCT_SERVER_TEST_CLICKHOUSE_URL")))
                    .unwrap();
            url.set_query(raw.as_deref());
            let table = format!("`{database}`.`observation_events`");
            let statement = url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            if body.starts_with(b"SELECT hex(BatchSeed)")
                && std::mem::take(&mut *proxy.hold_seeds.lock().unwrap())
            {
                proxy.seeds_arrived.notify_one();
                proxy.seeds_release.notified().await;
            }
            let fault = if statement.starts_with("INSERT INTO") && statement.contains(&table) {
                proxy.fault.lock().unwrap().take().unwrap_or(Fault::None)
            } else {
                Fault::None
            };
            let to = |name: &str| {
                let statement = statement.replace(&table, &format!("`{database}`.`{name}`"));
                let mut url = url.clone();
                let pairs: Vec<(String, String)> = url
                    .query_pairs()
                    .map(|(key, value)| {
                        let value = if key == "query" {
                            statement.clone()
                        } else {
                            value.into_owned()
                        };
                        (key.into_owned(), value)
                    })
                    .collect();
                url.query_pairs_mut().clear().extend_pairs(pairs);
                url
            };
            let forward = |url: reqwest::Url| {
                let mut request = client.post(url).body(body.to_vec());
                for name in ["authorization", "content-type", "content-encoding"] {
                    if let Some(value) = headers.get(name) {
                        request = request.header(name, value.as_bytes());
                    }
                }
                async move {
                    let response = request.send().await.unwrap();
                    let status = response.status().as_u16();
                    let exception = response
                        .headers()
                        .get("x-clickhouse-exception-code")
                        .map(|code| code.as_bytes().to_vec());
                    (status, exception, response.bytes().await.unwrap())
                }
            };
            let stored = |(status, exception, text): (u16, Option<Vec<u8>>, Bytes)| {
                assert!(
                    status == 200 && exception.is_none(),
                    "{}",
                    String::from_utf8_lossy(&text)
                );
            };
            if fault != Fault::None {
                stored(forward(to("snapshot")).await);
                let counted = clickhouse_at(&format!(
                    "SELECT count(), uniqExact(toDate(Timestamp)) FROM {database}.snapshot FORMAT TSV"
                ))
                .await;
                clickhouse_at(&format!("TRUNCATE TABLE {database}.snapshot")).await;
                let mut counts = counted.split_whitespace().map(|n| n.parse().unwrap());
                let format = statement.rsplit("FORMAT ").next().unwrap_or_default();
                proxy.snapshots.lock().unwrap().push(Snapshot {
                    format: format
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    rows: counts.next().unwrap(),
                    days: counts.next().unwrap(),
                    kept: 0,
                });
            }
            match fault {
                Fault::None => return forward(url).await,
                Fault::Capture => {
                    stored(forward(to("incoming")).await);
                    return forward(url).await;
                }
                Fault::Lost => stored(forward(url).await),
                Fault::OneDay => {
                    stored(forward(to("staging")).await);
                    let first = format!(
                        "toDate(Timestamp) = (SELECT min(toDate(Timestamp)) FROM {database}.staging)"
                    );
                    let count = clickhouse_at(&format!(
                        "SELECT count() FROM {database}.staging WHERE {first}"
                    ))
                    .await;
                    let kept = count.trim().parse::<u64>().unwrap();
                    *proxy.kept.lock().unwrap() += kept;
                    if let Some(snapshot) = proxy.snapshots.lock().unwrap().last_mut() {
                        snapshot.kept = kept;
                    }
                    clickhouse_at(&format!(
                        "INSERT INTO {database}.observation_events SELECT * FROM {database}.staging \
                         WHERE {first}"
                    ))
                    .await;
                    clickhouse_at(&format!("TRUNCATE TABLE {database}.staging")).await;
                }
                Fault::Hold(store) => {
                    *proxy.held_format.lock().unwrap() = statement
                        .rsplit("FORMAT ")
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    proxy.arrived.notify_one();
                    proxy.release.notified().await;
                    if store {
                        stored(forward(url).await);
                    }
                    proxy.finished.notify_one();
                }
            }
            (
                500,
                None,
                Bytes::from(format!("{fault:?} (the test's fault)")),
            )
        });
        async move {
            let (status, exception, text) = work.await.unwrap();
            let mut answer = (StatusCode::from_u16(status).unwrap(), text).into_response();
            if let Some(code) = exception {
                answer.headers_mut().insert(
                    "x-clickhouse-exception-code",
                    code.as_slice().try_into().unwrap(),
                );
            }
            answer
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

async fn clickhouse_at(sql: &str) -> String {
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
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{sql}: {text}");
    text
}

/// Two event definitions: every field type, and a second shape with fewer fields.
const ORDER: &str = r#"{"version":1,"kind":"event","definition_id":"def_order","output_id":"out_order","event_name":"order.placed","severity":"INFO","fields":[{"name":"status","type":"int"},{"name":"route","type":"string"},{"name":"amount","type":"float"},{"name":"paid","type":"bool"}],"static":[]}"#;
const REFUND: &str = r#"{"version":1,"kind":"event","definition_id":"def_refund","output_id":"out_refund","event_name":"refund.issued","severity":"WARN","fields":[{"name":"code","type":"int"},{"name":"reason","type":"string"}],"static":[]}"#;
const SERVICES: [&str; 4] = ["checkout", "cart", "search", "payments"];

/// Batch `n` of `rows` events: one of four services, today or yesterday by `n`, both definitions,
/// times spread over a minute out of order, some events in a trace or an enclosing span, and some
/// fields missing.
fn varied_batch(n: u32, rows: usize, now: u64) -> Vec<u8> {
    use struct_observation_codec::format2::{
        AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
    };
    use struct_observation_codec::{
        Binding, EncodingDefinition, FieldState, FieldValue, TraceContext, Value,
    };
    let mut seed = [3u8; 16];
    seed[..4].copy_from_slice(&n.to_be_bytes());
    let base = now - u64::from(n / 4 % 2) * 86_400_000_000_000;
    let header = BatchHeader {
        stream_id: [5; 16],
        sequence: u64::from(n),
        seed,
        base_time_ns: base,
        resource: &[(
            "service.name",
            AttributeValue::Scalar(Value::Str(SERVICES[n as usize % 4])),
        )],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let mut slots = Vec::new();
    for (text, id) in [(ORDER, "obs_order"), (REFUND, "obs_refund")] {
        let definition = EncodingDefinition::from_json(text.as_bytes()).unwrap();
        let binding = Binding {
            observation_id: id,
            overlay_id: None,
            publication_revision: 1,
            code_function_name: None,
            code_file_path: None,
            code_line_number: None,
        };
        slots.push(encoder.add_event_definition(&definition, &binding).unwrap());
    }
    let routes = ["/cart", "/checkout/{id}", "/pay", "", "/items/ünïcode"];
    for i in 0..rows {
        let x = (u64::from(n) << 20 | i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let route = routes[(x >> 7) as usize % routes.len()];
        let missing = FieldValue::Unusable(FieldState::Missing);
        let order = [
            FieldValue::Value(Value::Int((x % 600) as i64 - 100)),
            if i % 11 == 0 {
                missing
            } else {
                FieldValue::Value(Value::Str(route))
            },
            FieldValue::Value(Value::Float((x % 100_000) as f64 / 7.0)),
            FieldValue::Value(Value::Bool(x & 1 == 1)),
        ];
        let refund = [
            FieldValue::Value(Value::Int(-((x >> 3) as i64 % 1000))),
            FieldValue::Value(Value::Str(route)),
        ];
        let (slot, fields): (u64, &[FieldValue]) = if i % 3 == 0 {
            (slots[1], &refund)
        } else {
            (slots[0], &order)
        };
        let trace = (i % 2 == 0).then(|| TraceContext {
            trace_id: (x as u128 | 1).to_le_bytes(),
            span_id: (x >> 1).to_le_bytes(),
            flags: (i % 4 == 0) as u8,
        });
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: base - (x % 60_000_000_000),
                trace,
                enclosing_span_id: (i % 5 == 0).then(|| ((x >> 2) | 1).to_le_bytes()),
                fields,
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

/// Event times at the edge of what a sorted Native block may hold, through the combined writer
/// into the migrated `observation_events`: partitioned by `toDate(Timestamp)` and sorted by
/// `toStartOfInterval(Timestamp, 10 s)`, whose seconds are UInt32. A batch inside the last such
/// bucket goes as Native; one past it, at the end of DateTime64(9) (i64::MAX ns) or past it goes
/// as RowBinary, and a time past the type is stored at its end. Each case's columns hold its
/// RowBinary insert's bytes, and its rows land, positions and partitions included, as that insert
/// lands them in a copy of the table; the writer's room comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn times_at_the_bucket_edge_and_past_the_type_land_as_their_rowbinary_inserts() {
    use std::time::Duration;
    use struct_observation_codec::format2::{BatchEncoder, BatchHeader, Event, Scope, Trailer};
    use struct_observation_codec::{
        Binding, Definition, EncodingDefinition, FieldValue, Value as Field,
    };
    use struct_observations::clickhouse::{ClickHouse, Settings};
    use struct_observations::combine::{Combine, Written};
    use struct_observations::process::{process, Origin};
    use struct_observations::store::MemoryEncodings;
    use struct_observations::typed::{self, Prefix, EVENT_COLUMNS};

    let fresh = Fresh::new("struct_server_time_edges").await;
    let db = fresh.name.clone();
    let (collector_url, _received) = collector().await;
    let config = fresh.config("one", &collector_url);
    RealStores::new(&config)
        .clickhouse(&Stopping::never())
        .await
        .unwrap();
    fresh
        .clickhouse(&format!(
            "CREATE TABLE {db}.reference AS {db}.observation_events"
        ))
        .await;
    let writer = ClickHouse::with_inserts(
        Settings {
            endpoint: var("STRUCT_SERVER_TEST_CLICKHOUSE_URL"),
            username: var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
            password: var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD"),
            database: db.clone(),
            timeout: Duration::from_secs(10),
        },
        8,
    )
    .unwrap()
    .combining(Combine {
        wait: Duration::from_millis(20),
        ..Combine::OPEN_SOURCE
    });
    let full = writer.free();

    const SECOND: u64 = 1_000_000_000;
    let last_bucket = u64::from(u32::MAX) / 10 * 10 * SECOND;
    let next_bucket = last_bucket + 10 * SECOND;
    let end = i64::MAX as u64;
    // Name, the batch's base time, its three event times, and whether it goes as Native.
    let cases = [
        (
            "last bucket",
            last_bucket - SECOND,
            [last_bucket, next_bucket - 1, last_bucket - 1],
            true,
        ),
        (
            "next bucket",
            next_bucket - SECOND,
            [next_bucket, next_bucket - 1, next_bucket + SECOND],
            false,
        ),
        (
            "type end",
            end - SECOND,
            [end, end - 1, end - SECOND],
            false,
        ),
        ("past the type", end + 1, [end + 1, u64::MAX, end], false),
    ];
    let text = {
        let definition = EncodingDefinition::from_json(ORDER.as_bytes()).unwrap();
        String::from_utf8(definition.canonical_bytes().to_vec()).unwrap()
    };
    let id = MemoryEncodings::new().insert(&text).unwrap();
    let definitions: HashMap<_, _> = HashMap::from([(
        id,
        Arc::new(Definition::from_json(text.as_bytes()).unwrap()),
    )]);
    let definition = EncodingDefinition::from_json(ORDER.as_bytes()).unwrap();
    let header_len = typed::names_and_types(&[], &EVENT_COLUMNS).len();
    let client = reqwest::Client::new();
    for (n, (case, base, times, _)) in cases.iter().enumerate() {
        let header = BatchHeader {
            stream_id: [5; 16],
            sequence: n as u64,
            seed: [n as u8 + 1; 16],
            base_time_ns: *base,
            resource: &[(
                "service.name",
                struct_observation_codec::format2::AttributeValue::Scalar(Field::Str("checkout")),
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
                    observation_id: "obs_order",
                    overlay_id: None,
                    publication_revision: 1,
                    code_function_name: None,
                    code_file_path: None,
                    code_line_number: None,
                },
            )
            .unwrap();
        for (i, time) in times.iter().enumerate() {
            let fields = [
                FieldValue::Value(Field::Int(i as i64)),
                FieldValue::Value(Field::Str("/edge")),
                FieldValue::Value(Field::Float(1.5)),
                FieldValue::Value(Field::Bool(true)),
            ];
            encoder
                .add_event(&Event {
                    slot,
                    time_unix_nano: *time,
                    trace: None,
                    enclosing_span_id: None,
                    fields: &fields,
                })
                .unwrap();
        }
        let body = encoder.finish(&Trailer::default()).unwrap();
        let batch = process(
            &body,
            Origin::default(),
            Prefix::none(),
            &definitions,
            struct_observation_codec::MAX_OTLP_BYTES,
        );
        assert_eq!(batch.event_insert_count(), 1, "{case}");
        let insert = batch.event_insert(0);
        let mut rows = batch.event_rows().unwrap();
        assert_eq!(rows.positions, [0, 1, 2], "{case}");
        assert_eq!(
            rows.events.to_rowbinary(&EVENT_COLUMNS),
            insert[header_len..],
            "{case}"
        );
        let response = client
            .post(format!("{}/", var("STRUCT_SERVER_TEST_CLICKHOUSE_URL")))
            .basic_auth(
                var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
                Some(var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD")),
            )
            .query(&[(
                "query",
                format!("INSERT INTO {db}.reference FORMAT RowBinaryWithNamesAndTypes"),
            )])
            .body(insert)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{case}");
        rows.held = Some(writer.reserve(batch.event_insert_bytes(0)).await.unwrap());
        let written = tokio::time::timeout(
            Duration::from_secs(30),
            writer.combiner().unwrap().write(&EVENT_COLUMNS, rows),
        )
        .await
        .unwrap();
        assert!(matches!(written, Written::Stored), "{case}");
    }

    let all = EVENT_COLUMNS
        .iter()
        .map(|(column, _)| format!("`{column}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let events = format!("{db}.observation_events");
    let reference = format!("{db}.reference");
    for (from, to) in [(&events, &reference), (&reference, &events)] {
        let missing = fresh
            .clickhouse(&format!(
                "SELECT count() FROM (SELECT {all}, _partition_id FROM {from} \
                 EXCEPT ALL SELECT {all}, _partition_id FROM {to}) FORMAT TSV"
            ))
            .await;
        assert_eq!(missing.trim(), "0", "rows in {from} and not in {to}");
    }
    let stored = fresh
        .clickhouse(&format!(
            "SELECT groupArray(Position), groupArray(toUnixTimestamp64Nano(Timestamp)), \
             groupArray(partition) FROM (SELECT BatchSeed, Position, Timestamp, \
             _partition_id AS partition FROM {events} ORDER BY Position) \
             GROUP BY BatchSeed ORDER BY BatchSeed FORMAT TSV"
        ))
        .await;
    let stored: Vec<&str> = stored.lines().collect();
    assert_eq!(stored.len(), cases.len(), "{stored:?}");
    let partition = |nanos: u64| {
        let seconds = nanos.min(end) / SECOND;
        // toDate's UInt16 days wrap past 2149-06-06: the end of DateTime64(9) lands in 2082.
        let days = seconds / 86_400 % 65_536;
        let date = chrono::DateTime::from_timestamp(days as i64 * 86_400, 0).unwrap();
        format!("'{}'", date.format("%Y%m%d"))
    };
    for ((case, _, times, _), line) in cases.iter().zip(&stored) {
        let clipped = times.map(|time| time.min(end).to_string()).join(",");
        let partitions = times.map(partition).join(",");
        assert_eq!(
            *line,
            format!("[0,1,2]\t[{clipped}]\t[{partitions}]"),
            "{case}"
        );
    }
    let counts = fresh
        .clickhouse(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {events} FORMAT TSV"
        ))
        .await;
    assert_eq!(counts.trim(), "12\t12");
    fresh.clickhouse("SYSTEM FLUSH LOGS").await;
    let sent = fresh
        .clickhouse(&format!(
            "SELECT if(position(query, 'FORMAT Native') > 0, 'Native', 'RowBinary') \
             FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
             AND position(replaceAll(query, '`', ''), '{events}') > 0 \
             ORDER BY event_time_microseconds FORMAT TSV"
        ))
        .await;
    let expected: Vec<&str> = cases
        .iter()
        .map(|(_, _, _, native)| if *native { "Native" } else { "RowBinary" })
        .collect();
    assert_eq!(sent.lines().collect::<Vec<_>>(), expected);
    assert_eq!(
        writer.free(),
        full,
        "every insert permit and its room are back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scripts/store-tests.sh --quick"]
async fn combined_groups_pass_65536_rows_and_store_each_row_once_through_faults_and_restarts() {
    use std::io::Write;
    use std::time::Duration;
    use struct_ingest::in_process::{self, InProcessQueue};
    use struct_ingest::queue::RecordQueue;
    use struct_observation_codec::Definition;
    use struct_observations::process::{process, Origin};
    use struct_observations::store::MemoryEncodings;
    use struct_observations::typed::Prefix;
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
    for table in ["staging", "incoming", "snapshot", "reference"] {
        fresh
            .clickhouse(&format!(
                "CREATE TABLE {db}.{table} AS {db}.observation_events ENGINE = Memory"
            ))
            .await;
    }
    let proxy = Arc::new(Proxy::default());
    config.clickhouse.url = faulty_clickhouse(db.clone(), proxy.clone()).await;

    const ROWS: usize = 4_096;
    const BURST: u32 = 24;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let texts: Vec<String> = [ORDER, REFUND]
        .iter()
        .map(|text| {
            let definition =
                struct_observation_codec::EncodingDefinition::from_json(text.as_bytes()).unwrap();
            String::from_utf8(definition.canonical_bytes().to_vec()).unwrap()
        })
        .collect();
    let lookup = || {
        let lookup = MemoryEncodings::new();
        for text in &texts {
            lookup.insert(text).unwrap();
        }
        lookup
    };
    let definitions: HashMap<_, _> = texts
        .iter()
        .map(|text| {
            let id = MemoryEncodings::new().insert(text).unwrap();
            (
                id,
                Arc::new(Definition::from_json(text.as_bytes()).unwrap()),
            )
        })
        .collect();
    let batches = |numbers: std::ops::Range<u32>, rows: usize| -> Vec<Vec<u8>> {
        numbers.map(|n| varied_batch(n, rows, now)).collect()
    };
    // The same rows as single-batch RowBinary inserts, the reference every stored column must match.
    let reference = |bodies: &[Vec<u8>]| {
        let rows: Vec<Vec<u8>> = bodies
            .iter()
            .map(|body| {
                let processed = process(
                    body,
                    Origin::default(),
                    Prefix::none(),
                    &definitions,
                    struct_observation_codec::MAX_OTLP_BYTES,
                );
                assert_eq!(processed.event_insert_count(), 1);
                processed.event_insert(0)
            })
            .collect();
        let db = db.clone();
        async move {
            let client = reqwest::Client::new();
            for body in rows {
                let response = client
                    .post(format!("{}/", var("STRUCT_SERVER_TEST_CLICKHOUSE_URL")))
                    .basic_auth(
                        var("STRUCT_SERVER_TEST_CLICKHOUSE_USER"),
                        Some(var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD")),
                    )
                    .query(&[(
                        "query",
                        format!("INSERT INTO {db}.reference FORMAT RowBinaryWithNamesAndTypes"),
                    )])
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                assert!(response.status().is_success());
            }
        }
    };
    let columns = struct_observations::typed::EVENT_COLUMNS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let differ = format!(
        "SELECT (SELECT count() FROM (SELECT {columns} FROM {db}.observation_events \
         EXCEPT SELECT {columns} FROM {db}.reference)) + \
         (SELECT count() FROM (SELECT {columns} FROM {db}.reference \
         EXCEPT SELECT {columns} FROM {db}.observation_events)) FORMAT TSV"
    );
    let totals = format!(
        "SELECT count(), uniqExact(BatchSeed, Position), uniqExact(toDate(Timestamp)), \
         uniqExact(ServiceName), uniqExact(EncodingId) FROM {db}.observation_events FORMAT TSV"
    );
    let expect = |rows: usize| format!("{rows}\t{rows}\t2\t4\t2");
    let busy = format!(
        "SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
         AND position(replaceAll(query, '`', ''), '{db}.observation_events') > 0 FORMAT TSV"
    );
    let wait = Duration::from_secs(5);
    async fn send(queue: &InProcessQueue, bodies: &[Vec<u8>]) {
        for body in bodies {
            queue.send("observation-batches", &[], body).await.unwrap();
        }
    }
    async fn drained(queue: &InProcessQueue) {
        timeout(Duration::from_secs(60), async {
            while queue.queued_bytes() != 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    // Every insert permit and every KiB of the writer's budget free again, and nothing in flight.
    async fn whole(
        writer: &struct_observations::clickhouse::ClickHouse,
        config: &Config,
        fresh: &Fresh,
        busy: &str,
    ) {
        free_within(writer, config, fresh, busy, Duration::from_secs(5)).await;
    }
    async fn free_within(
        writer: &struct_observations::clickhouse::ClickHouse,
        config: &Config,
        fresh: &Fresh,
        busy: &str,
        within: Duration,
    ) {
        let full = (
            config.clickhouse.inserts_in_flight,
            config.clickhouse.insert_bytes_in_flight / 1024,
        );
        timeout(within, async {
            while writer.free() != full {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("free {:?} of {full:?}", writer.free()));
        assert_eq!(fresh.clickhouse(busy).await.trim(), "0");
    }
    // A held insert is answered by the proxy, not by ClickHouse: its attempt keeps its permit and
    // room until its deadline, the send time plus the 30 s insert timeout, has passed in
    // ClickHouse, and then gives them back. The writer checks that with backoff up to 30 s, so the
    // release comes up to that much after the deadline. `sent` is when the proxy received it.
    async fn whole_after_deadline(
        writer: &struct_observations::clickhouse::ClickHouse,
        config: &Config,
        fresh: &Fresh,
        busy: &str,
        sent: Instant,
    ) {
        let full = (
            config.clickhouse.inserts_in_flight,
            config.clickhouse.insert_bytes_in_flight / 1024,
        );
        assert_ne!(writer.free(), full, "held while its deadline is ahead");
        free_within(writer, config, fresh, busy, Duration::from_secs(75)).await;
        let held = sent.elapsed();
        assert!(held >= Duration::from_secs(25), "given back after {held:?}");
    }
    // Until the writer has at most `kib` of its budget free: taken by batches waiting for it.
    async fn waiting(consumer: &Consumer, kib: usize) {
        let writer = consumer.writer();
        timeout(Duration::from_secs(30), async {
            while writer.free().1 > kib {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} KiB free, not {kib}", writer.free().1));
    }
    let start = |config: &Config| {
        let (queue, records) = in_process::channel(config.ingest.queue_bytes, wait);
        (queue, Consumer::start(records, config, lookup()).unwrap())
    };

    // 1-5. Five rounds of 24 batches each: 98,304 rows, about 22 MiB of RowBinary (short of 64 MiB)
    //    over two record days. In each, the new writer's startup read of stored seeds is held until
    //    every batch waits for it with its room taken, so all 24 reach the writer together as one
    //    group, closed on its one-second wait: one Native insert of 98,304 rows over two days. The
    //    proxy records that insert's format, rows and days, then applies the round's fault:
    //    1. copied in arrival order, which must already be sorted by the table's key;
    //    2. stored, its acknowledgement lost;
    //    3. cut after its first day: some, not all, of its rows stored;
    //    4. held whole at the door while its writer is stopped, then stored;
    //    5. the same, then dropped.
    //    A writer that was not stopped drains, and is sent every batch again. Each writer is then
    //    stopped, its old work finished, a new one started and sent the round's batches again.
    //    After each round: every column equal to the RowBinary reference, count() equal to
    //    uniqExact(BatchSeed, Position), no insert running and the writers' whole budgets free: in
    //    4 and 5 only once the held insert's deadline has passed, as the proxy, not ClickHouse,
    //    answers it.
    //    `server_groups_whole_batches_within_the_writer_budget` covers the 64 MiB limit.
    let mut sent = 0;
    let faults = [
        Fault::Capture,
        Fault::Lost,
        Fault::OneDay,
        Fault::Hold(true),
        Fault::Hold(false),
    ];
    let mut input = 0;
    for fault in faults {
        let group = batches(sent..sent + BURST, ROWS);
        sent += BURST;
        input = group
            .iter()
            .map(|body| {
                let processed = process(
                    body,
                    Origin::default(),
                    Prefix::none(),
                    &definitions,
                    struct_observation_codec::MAX_OTLP_BYTES,
                );
                assert_eq!(processed.event_insert_count(), 1);
                processed.event_insert_bytes(0)
            })
            .sum();
        assert!(input < 64 << 20, "{input}");
        *proxy.hold_seeds.lock().unwrap() = true;
        let (queue, consumer) = start(&config);
        proxy.next(fault);
        send(&queue, &group).await;
        timeout(Duration::from_secs(30), proxy.seeds_arrived.notified())
            .await
            .unwrap();
        // Every batch holds its room: only a little more than the 1 GiB less their input is free.
        waiting(&consumer, (1 << 20) - input / 1024 * 9 / 10).await;
        proxy.seeds_release.notify_one();
        let old = consumer.writer();
        let mut held_since = None;
        if let Fault::Hold(_) = fault {
            timeout(Duration::from_secs(30), proxy.arrived.notified())
                .await
                .unwrap();
            held_since = Some(Instant::now());
            drop(queue);
            consumer.stop(Instant::now()).await;
            proxy.release.notify_one();
            proxy.finished.notified().await;
        } else {
            drained(&queue).await;
            whole(&old, &config, &fresh, &busy).await;
            send(&queue, &group).await;
            drained(&queue).await;
            drop(queue);
            consumer.stop(Instant::now() + wait).await;
        }
        assert!(proxy.applied());
        // The stopped writer's inserts finish on their own, as a stopped process's would in
        // ClickHouse; its whole budget comes back, after the held insert's deadline.
        match held_since {
            Some(sent) => whole_after_deadline(&old, &config, &fresh, &busy, sent).await,
            None => whole(&old, &config, &fresh, &busy).await,
        }
        let snapshot = proxy.snapshots.lock().unwrap().pop().unwrap();
        writeln!(
            std::io::stdout().lock(),
            "fault={fault:?} input_rowbinary_bytes={input} faulted insert: format={} rows={} \
             days={} kept={}",
            snapshot.format,
            snapshot.rows,
            snapshot.days,
            snapshot.kept
        )
        .unwrap();
        assert_eq!(snapshot.format, "Native");
        assert_eq!(snapshot.rows, 24 * ROWS as u64);
        assert_eq!(snapshot.days, 2);
        match fault {
            Fault::OneDay => assert!(snapshot.kept > 0 && snapshot.kept < snapshot.rows),
            Fault::Capture => {
                let sorted = format!(
                    "SELECT count(), groupArray(key) = arraySort(groupArray(key)) FROM \
                     (SELECT (ServiceName, toStartOfInterval(Timestamp, INTERVAL 10 SECOND), \
                     EncodingId, Timestamp) AS key FROM {db}.incoming) \
                     SETTINGS max_threads = 1 FORMAT TSV"
                );
                assert_eq!(
                    fresh.clickhouse(&sorted).await.trim(),
                    format!("{}\t1", snapshot.rows)
                );
            }
            _ => {}
        }
        let (queue, consumer) = start(&config);
        send(&queue, &group).await;
        drained(&queue).await;
        reference(&group).await;
        assert_eq!(
            fresh.clickhouse(&totals).await.trim(),
            expect(sent as usize * ROWS)
        );
        assert_eq!(fresh.clickhouse(&differ).await.trim(), "0");
        whole(&consumer.writer(), &config, &fresh, &busy).await;
        drop(queue);
        consumer.stop(Instant::now() + wait).await;
    }

    // 6. A lone small batch is stored once its group's second has passed.
    let (queue, consumer) = start(&config);
    let lone = batches(sent..sent + 1, 10);
    sent += 1;
    let started = Instant::now();
    send(&queue, &lone).await;
    drained(&queue).await;
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    reference(&lone).await;
    let stored = (sent as usize - 1) * ROWS + 10;
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(stored));
    whole(&consumer.writer(), &config, &fresh, &busy).await;
    drop(queue);
    consumer.stop(Instant::now() + wait).await;

    // 7. The smallest budget, 16 MiB. The startup read is held until the waiting batches hold
    //    nearly all of it, so no group finds room to join its batches or for Native workspace:
    //    the first insert goes at once as RowBinary, without waiting. It is held at the door
    //    while the writer is stopped, then stored; the writer restarts as in 4 and 5, and its whole
    //    budget is free once the held insert's deadline has passed.
    config.clickhouse.insert_bytes_in_flight = 16 << 20;
    *proxy.hold_seeds.lock().unwrap() = true;
    let (queue, consumer) = start(&config);
    let tight = batches(sent..sent + BURST, ROWS);
    proxy.next(Fault::Hold(true));
    send(&queue, &tight).await;
    timeout(Duration::from_secs(30), proxy.seeds_arrived.notified())
        .await
        .unwrap();
    // Less than one batch's room is free.
    waiting(&consumer, input / 1024 / 24).await;
    proxy.seeds_release.notify_one();
    timeout(Duration::from_secs(30), proxy.arrived.notified())
        .await
        .unwrap();
    let held_since = Instant::now();
    assert_eq!(
        *proxy.held_format.lock().unwrap(),
        "RowBinaryWithNamesAndTypes"
    );
    drop(queue);
    let old = consumer.writer();
    consumer.stop(Instant::now()).await;
    proxy.release.notify_one();
    proxy.finished.notified().await;
    whole_after_deadline(&old, &config, &fresh, &busy, held_since).await;
    let (queue, consumer) = start(&config);
    send(&queue, &tight).await;
    drained(&queue).await;
    reference(&tight).await;
    let stored = stored + BURST as usize * ROWS;
    assert_eq!(fresh.clickhouse(&totals).await.trim(), expect(stored));
    assert_eq!(fresh.clickhouse(&differ).await.trim(), "0");
    whole(&consumer.writer(), &config, &fresh, &busy).await;
    drop(queue);
    consumer.stop(Instant::now() + wait).await;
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

/// What the stand-in in front of ClickHouse loses, and what it saw.
#[derive(Default)]
struct Losses {
    /// Send the next statistics `ALTER` to ClickHouse and close the connection without its reply.
    statistics_reply: bool,
    /// Close the connection on the next statistics `ALTER` without sending it.
    statistics_request: bool,
    /// Once a request that drops the migration lock arrives, close the connection without sending
    /// it, and every such request after it, until the next probe arrives.
    lock_drops: bool,
    /// Hold every request that drops the migration lock for a minute, then close the connection
    /// without sending it.
    stall_drops: bool,
    /// Answer the next statistics `ALTER` with a gateway's HTTP 502 and no ClickHouse error code,
    /// after sending it to ClickHouse (`Some(true)`) or without sending it (`Some(false)`).
    statistics_gateway: Option<bool>,
    /// Probes answered with a gateway's HTTP 502 once the statistics `ALTER` got one.
    probes_after_gateway: u32,
    /// Probes still to be answered with a gateway's HTTP 502.
    gateway_probes: u32,
    gateway_answers: u32,
    lost_replies: u32,
    failed_drops: u32,
}

/// A stand-in for ClickHouse over plain HTTP/1.1, one request per connection, applying `losses`.
async fn lossy_clickhouse(losses: Arc<Mutex<Losses>>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let losses = losses.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                let header_end = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&request[..header_end]).to_string();
                let mut lines = head.split("\r\n");
                let target = lines.next().unwrap().split(' ').nth(1).unwrap().to_string();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|line| line.split_once(": "))
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
                    .collect();
                let length: usize = headers
                    .iter()
                    .find(|(name, _)| name == "content-length")
                    .map_or(0, |(_, value)| value.parse().unwrap());
                while request.len() < header_end + length {
                    let n = socket.read(&mut chunk).await.unwrap();
                    request.extend_from_slice(&chunk[..n]);
                }
                let body = request[header_end..header_end + length].to_vec();
                let sql = String::from_utf8_lossy(&body).to_string();
                let stall = sql.starts_with("DROP TABLE")
                    && sql.contains("struct_migrations_lock")
                    && losses.lock().unwrap().stall_drops;
                if stall {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    return;
                }
                let (lose_reply, fail, gateway, forward_first) = {
                    let mut losses = losses.lock().unwrap();
                    let probe = sql.trim() == "SELECT 1";
                    if probe && losses.gateway_probes > 0 {
                        losses.gateway_probes -= 1;
                        losses.gateway_answers += 1;
                        (false, false, true, false)
                    } else {
                        if probe && losses.failed_drops > 0 {
                            losses.lock_drops = false;
                        }
                        let alter = sql.contains("MODIFY SETTING auto_statistics_types");
                        let gateway = if alter {
                            losses.statistics_gateway.take()
                        } else {
                            None
                        };
                        if gateway.is_some() {
                            losses.gateway_answers += 1;
                            losses.gateway_probes = losses.probes_after_gateway;
                        }
                        let lose_reply = alter && std::mem::take(&mut losses.statistics_reply);
                        let lose_request = alter && std::mem::take(&mut losses.statistics_request);
                        let fail = lose_request
                            || (losses.lock_drops
                                && sql.starts_with("DROP TABLE")
                                && sql.contains("struct_migrations_lock"));
                        losses.lost_replies += u32::from(lose_reply || lose_request);
                        losses.failed_drops += u32::from(fail && !lose_request);
                        (lose_reply, fail, gateway.is_some(), gateway == Some(true))
                    }
                };
                if fail {
                    return;
                }
                let gateway_answer = b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 11\r\nconnection: close\r\n\r\nBad Gateway";
                if gateway && !forward_first {
                    socket.write_all(gateway_answer).await.unwrap();
                    socket.shutdown().await.unwrap();
                    return;
                }
                let mut forward = reqwest::Client::new()
                    .post(format!(
                        "{}{target}",
                        var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").trim_end_matches('/')
                    ))
                    .body(body);
                for (name, value) in &headers {
                    if [
                        "authorization",
                        "content-type",
                        "x-clickhouse-user",
                        "x-clickhouse-key",
                    ]
                    .contains(&name.as_str())
                    {
                        forward = forward.header(name, value);
                    }
                }
                let response = forward.send().await.unwrap();
                let status = response.status().as_u16();
                let code = response
                    .headers()
                    .get("x-clickhouse-exception-code")
                    .map(|code| code.to_str().unwrap().to_string());
                let text = response.bytes().await.unwrap();
                if lose_reply {
                    return;
                }
                if gateway {
                    socket.write_all(gateway_answer).await.unwrap();
                    socket.shutdown().await.unwrap();
                    return;
                }
                let mut answer = format!(
                    "HTTP/1.1 {status} Answer\r\ncontent-length: {}\r\nconnection: close\r\n",
                    text.len()
                );
                if let Some(code) = code {
                    answer.push_str(&format!("x-clickhouse-exception-code: {code}\r\n"));
                }
                answer.push_str("\r\n");
                socket.write_all(answer.as_bytes()).await.unwrap();
                socket.write_all(&text).await.unwrap();
                socket.shutdown().await.unwrap();
            });
        }
    });
    format!("http://{address}")
}

/// A start whose statistics `ALTER` ClickHouse applied but whose reply was lost, once with the
/// lock released and once with the lock's release lost too, still reaches the head: the retry
/// doesn't wait for its own lock, finds the setting in place and drops the lock. A start whose
/// `ALTER` never reached ClickHouse, its lock's release lost too, takes its own lock back and
/// applies the setting under it. The ledger is unchanged and a later start changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn a_start_whose_statistics_reply_and_lock_release_are_lost_still_reaches_the_head() {
    use std::time::{Duration, Instant};
    use struct_server::stores::migrate_clickhouse;

    let fresh = Fresh::new("struct_server_lost_reply").await;
    let never = Stopping::never();
    let direct = fresh.config("one", "http://127.0.0.1:1");
    let lock_wait = Duration::from_secs(60);
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    let supported = fresh
        .clickhouse(
            "SELECT count() FROM system.merge_tree_settings WHERE name = 'auto_statistics_types'",
        )
        .await;
    if supported.trim() == "0" {
        fresh.finish().await;
        return;
    }
    let db = fresh.name.clone();
    let setting = format!(
        "SELECT engine_full LIKE '%auto_statistics_types = \\'\\'%' FROM system.tables \
         WHERE database = '{db}' AND name = 'observation_events'"
    );
    let ledger = format!("SELECT count() FROM {db}.struct_migrations");
    let lock = format!(
        "SELECT count() FROM system.tables WHERE database = '{db}' \
         AND name = 'struct_migrations_lock'"
    );
    let recorded = fresh.clickhouse(&ledger).await;
    let losses = Arc::new(Mutex::new(Losses::default()));
    let mut lossy = direct.clone();
    lossy.clickhouse.url = lossy_clickhouse(losses.clone()).await;
    for (applied, release_lost) in [(true, false), (true, true), (false, true)] {
        fresh
            .clickhouse(&format!(
                "ALTER TABLE {db}.observation_events RESET SETTING auto_statistics_types"
            ))
            .await;
        assert_eq!(fresh.clickhouse(&setting).await.trim(), "0");
        {
            let mut losses = losses.lock().unwrap();
            *losses = Losses {
                statistics_reply: applied,
                statistics_request: !applied,
                lock_drops: release_lost,
                ..Losses::default()
            };
        }
        let started = Instant::now();
        migrate_clickhouse(
            &lossy.clickhouse,
            Duration::from_secs(60),
            lock_wait,
            &never,
        )
        .await
        .unwrap();
        let took = started.elapsed();
        {
            let losses = losses.lock().unwrap();
            assert_eq!(
                losses.lost_replies, 1,
                "applied: {applied}, release lost: {release_lost}"
            );
            assert_eq!(losses.failed_drops > 0, release_lost);
        }
        assert!(took < Duration::from_secs(20), "{took:?}");
        assert_eq!(
            fresh.clickhouse(&setting).await.trim(),
            "1",
            "applied: {applied}, release lost: {release_lost}"
        );
        assert_eq!(fresh.clickhouse(&ledger).await, recorded);
        assert_eq!(
            fresh.clickhouse(&lock).await.trim(),
            "0",
            "applied: {applied}, release lost: {release_lost}"
        );
    }
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    assert_eq!(fresh.clickhouse(&setting).await.trim(), "1");
    assert_eq!(fresh.clickhouse(&ledger).await, recorded);
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "0");
    fresh.finish().await;
}

/// A start whose statistics `ALTER` a gateway answers with HTTP 502 and no ClickHouse error code,
/// whether or not the gateway sent it on, and whose next probe gets a 502 too, with and without
/// the lock's release lost, waits and still reaches the head: the setting is in place, the
/// ledger is unchanged and no lock is left. Asked to stop while it waits to try again, such a
/// start drops the lock its lost release left, and returns by the stop's deadline when that drop
/// stalls; one that gives up when its wait runs out drops it too. A gateway that keeps answering
/// every probe with 502 ends the start once the wait runs out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs PostgreSQL and ClickHouse: README.md, \"Tests that need PostgreSQL and ClickHouse\""]
async fn a_start_whose_gateway_answers_instead_of_clickhouse_waits_and_reaches_the_head() {
    use std::time::{Duration, Instant};
    use struct_server::stores::{migrate_clickhouse, StartError};

    let fresh = Fresh::new("struct_server_gateway").await;
    let never = Stopping::never();
    let direct = fresh.config("one", "http://127.0.0.1:1");
    let lock_wait = Duration::from_secs(60);
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    let supported = fresh
        .clickhouse(
            "SELECT count() FROM system.merge_tree_settings WHERE name = 'auto_statistics_types'",
        )
        .await;
    if supported.trim() == "0" {
        fresh.finish().await;
        return;
    }
    let db = fresh.name.clone();
    let setting = format!(
        "SELECT engine_full LIKE '%auto_statistics_types = \\'\\'%' FROM system.tables \
         WHERE database = '{db}' AND name = 'observation_events'"
    );
    let ledger = format!("SELECT count() FROM {db}.struct_migrations");
    let lock = format!(
        "SELECT count() FROM system.tables WHERE database = '{db}' \
         AND name = 'struct_migrations_lock'"
    );
    let recorded = fresh.clickhouse(&ledger).await;
    let losses = Arc::new(Mutex::new(Losses::default()));
    let mut lossy = direct.clone();
    lossy.clickhouse.url = lossy_clickhouse(losses.clone()).await;
    for forwarded in [false, true] {
        for release_lost in [false, true] {
            let case = format!("forwarded: {forwarded}, release lost: {release_lost}");
            fresh
                .clickhouse(&format!(
                    "ALTER TABLE {db}.observation_events RESET SETTING auto_statistics_types"
                ))
                .await;
            assert_eq!(fresh.clickhouse(&setting).await.trim(), "0");
            {
                let mut losses = losses.lock().unwrap();
                *losses = Losses {
                    statistics_gateway: Some(forwarded),
                    probes_after_gateway: 1,
                    lock_drops: release_lost,
                    ..Losses::default()
                };
            }
            let started = Instant::now();
            migrate_clickhouse(
                &lossy.clickhouse,
                Duration::from_secs(60),
                lock_wait,
                &never,
            )
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
            let took = started.elapsed();
            {
                let losses = losses.lock().unwrap();
                assert_eq!(losses.gateway_answers, 2, "{case}");
                assert_eq!(losses.failed_drops > 0, release_lost, "{case}");
            }
            assert!(took < Duration::from_secs(20), "{case}: {took:?}");
            assert_eq!(fresh.clickhouse(&setting).await.trim(), "1", "{case}");
            assert_eq!(fresh.clickhouse(&ledger).await, recorded, "{case}");
            assert_eq!(fresh.clickhouse(&lock).await.trim(), "0", "{case}");
        }
    }
    // Stopped while it waits to try again, the start drops the lock its lost release left.
    fresh
        .clickhouse(&format!(
            "ALTER TABLE {db}.observation_events RESET SETTING auto_statistics_types"
        ))
        .await;
    {
        let mut losses = losses.lock().unwrap();
        *losses = Losses {
            statistics_gateway: Some(true),
            probes_after_gateway: u32::MAX,
            lock_drops: true,
            ..Losses::default()
        };
    }
    let (ask, asked) = tokio::sync::watch::channel(false);
    let stopping = {
        let clickhouse = lossy.clickhouse.clone();
        tokio::spawn(async move {
            migrate_clickhouse(
                &clickhouse,
                Duration::from_secs(60),
                lock_wait,
                &Stopping::new(asked),
            )
            .await
            .map_err(|error| error.to_string())
        })
    };
    let failed = Instant::now();
    while losses.lock().unwrap().failed_drops == 0 {
        assert!(failed.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    while losses.lock().unwrap().gateway_answers < 2 {
        assert!(failed.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "1");
    losses.lock().unwrap().lock_drops = false;
    let asked_at = Instant::now();
    ask.send(true).unwrap();
    assert_eq!(
        stopping.await.unwrap(),
        Err("a stop was asked for before the start finished".to_string())
    );
    assert!(
        asked_at.elapsed() < Duration::from_secs(5),
        "{:?}",
        asked_at.elapsed()
    );
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "0");
    assert_eq!(fresh.clickhouse(&ledger).await, recorded);
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    assert_eq!(fresh.clickhouse(&setting).await.trim(), "1");

    // The same stop, with the lock's drop stalled, still returns by the stop's deadline.
    fresh
        .clickhouse(&format!(
            "ALTER TABLE {db}.observation_events RESET SETTING auto_statistics_types"
        ))
        .await;
    {
        let mut losses = losses.lock().unwrap();
        *losses = Losses {
            statistics_gateway: Some(true),
            probes_after_gateway: u32::MAX,
            lock_drops: true,
            ..Losses::default()
        };
    }
    let (ask, asked) = tokio::sync::watch::channel(false);
    let asked_at = Arc::new(Mutex::new(None));
    let budget = Duration::from_secs(1);
    let stopping = {
        let clickhouse = lossy.clickhouse.clone();
        let stopping = Stopping::within(asked, asked_at.clone(), budget);
        tokio::spawn(async move {
            migrate_clickhouse(&clickhouse, Duration::from_secs(60), lock_wait, &stopping)
                .await
                .map_err(|error| error.to_string())
        })
    };
    let failed = Instant::now();
    while losses.lock().unwrap().gateway_answers < 2 || losses.lock().unwrap().failed_drops == 0 {
        assert!(failed.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    {
        let mut losses = losses.lock().unwrap();
        losses.lock_drops = false;
        losses.stall_drops = true;
    }
    let stop_at = Instant::now();
    *asked_at.lock().unwrap() = Some(stop_at);
    ask.send(true).unwrap();
    assert_eq!(
        stopping.await.unwrap(),
        Err("a stop was asked for before the start finished".to_string())
    );
    let took = stop_at.elapsed();
    assert!(took < budget + Duration::from_millis(500), "{took:?}");
    assert_eq!(fresh.clickhouse(&ledger).await, recorded);
    losses.lock().unwrap().stall_drops = false;
    fresh
        .clickhouse(&format!("DROP TABLE {db}.struct_migrations_lock"))
        .await;
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    assert_eq!(fresh.clickhouse(&setting).await.trim(), "1");

    // A start that gives up when its wait runs out drops the lock its lost release left.
    fresh
        .clickhouse(&format!(
            "ALTER TABLE {db}.observation_events RESET SETTING auto_statistics_types"
        ))
        .await;
    {
        let mut losses = losses.lock().unwrap();
        *losses = Losses {
            statistics_gateway: Some(true),
            probes_after_gateway: u32::MAX,
            lock_drops: true,
            ..Losses::default()
        };
    }
    let wait = Duration::from_secs(3);
    let giving_up = {
        let clickhouse = lossy.clickhouse.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let result = migrate_clickhouse(&clickhouse, wait, lock_wait, &Stopping::never()).await;
            (result, started.elapsed())
        })
    };
    let failed = Instant::now();
    while losses.lock().unwrap().gateway_answers < 2 || losses.lock().unwrap().failed_drops == 0 {
        assert!(failed.elapsed() < wait);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "1");
    losses.lock().unwrap().lock_drops = false;
    let (result, took) = giving_up.await.unwrap();
    let error = result.unwrap_err();
    assert!(
        matches!(error, StartError::ClickHouseUnreachable { .. }),
        "{error}"
    );
    assert!(
        took >= wait && took < wait + Duration::from_secs(10),
        "{took:?}"
    );
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "0");
    assert_eq!(fresh.clickhouse(&ledger).await, recorded);
    migrate_clickhouse(&direct.clickhouse, direct.store_wait, lock_wait, &never)
        .await
        .unwrap();
    assert_eq!(fresh.clickhouse(&setting).await.trim(), "1");

    {
        let mut losses = losses.lock().unwrap();
        *losses = Losses {
            gateway_probes: u32::MAX,
            ..Losses::default()
        };
    }
    let started = Instant::now();
    let error = migrate_clickhouse(&lossy.clickhouse, wait, lock_wait, &never)
        .await
        .unwrap_err();
    let took = started.elapsed();
    assert!(
        matches!(error, StartError::ClickHouseUnreachable { .. }),
        "{error}"
    );
    assert!(
        took >= wait && took < wait + Duration::from_secs(10),
        "{took:?}"
    );
    assert!(losses.lock().unwrap().gateway_answers > 1);
    assert_eq!(fresh.clickhouse(&ledger).await, recorded);
    assert_eq!(fresh.clickhouse(&lock).await.trim(), "0");
    fresh.finish().await;
}
