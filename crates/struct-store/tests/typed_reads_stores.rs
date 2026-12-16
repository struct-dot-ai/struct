//! The telemetry reads of typed Observation records over this crate's PostgreSQL and a ClickHouse:
//! a server as `struct-server` puts it together, its keys, Observations and monitors in PostgreSQL,
//! its telemetry read with the encodings the Observation store keeps. Ignored by default: every
//! test needs `STRUCT_STORE_TEST_ADMIN_URL` and reads `STRUCT_STORE_TEST_URL` (PgBouncer in
//! transaction mode, as `scripts/test-postgres.sh up --pgbouncer` starts it), as `tests/postgres.rs`
//! does (README.md, "Tests that need PostgreSQL"), and a ClickHouse of your own:
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-store --features api --test typed_reads_stores -- --ignored \
//!     --test-threads 1 --nocapture
//! ```
//!
//! Each test makes a PostgreSQL database and a ClickHouse database of its own and drops both when
//! it passes.
//!
//! - The encoding version's table locked by another transaction while more requests than the pool
//!   has connections read the encodings (the query route, the services, the catalog, a preview and
//!   a monitor's save): each answers by its own deadline or the server's limit, PostgreSQL ends
//!   each waiting read at its caller's deadline, and before the lock goes no session of the
//!   server's waits on it or holds a transaction, every connection is back in the pool, and other
//!   routes, their key checks included, answer.
//! - Each-new-row checks of today's log records and typed events of a built publication: the rows
//!   after a stored cursor once each, then none again; a publication during a check reads again
//!   from the stored cursor; encodings that can't be read, and a version read after the check that
//!   fails or waits past the check's time, keep the cursor; a saved monitor's update whose check
//!   can't read the encodings answers 503 and changes nothing stored.

#[path = "../../struct-api/tests/clickhouse_support/mod.rs"]
mod clickhouse_support;
#[path = "../../struct-api/tests/reads_support/mod.rs"]
mod reads_support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{Connection, Row as _};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::{get, send_json, Answer, ADMIN_KEY};
use struct_api::observations::{Observations, ObservationsConfig};
use struct_api::store::monitoring::{Monitoring, SaveChecks, TableResolver};
use struct_api::store::telemetry::check::{self, Budget, Inputs, Ran};
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::{
    Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_ql::compile::observation::{ObservationCatalog, ObservationEncoding};
use struct_ql::contract::Signal;
use struct_ql::interfaces::RowCursor;
use struct_ql::rollups::Routing;
use struct_ql::{ConditionResult, Json, Monitor, RowValue, Timestamp};
use struct_store::{
    connect_options, migrate, MigrateOptions, PgKeyStore, PgMonitorStore, PgObservations, Schema,
};
use struct_telemetry::{ClickHouse, Connection as ClickHouseConnection};
use tokio::time::Instant;

use reads_support::{body, publish};

const SCHEMA: &str = "struct";
/// The server's own limit on a request, its default (`STRUCT_API_REQUEST_TIMEOUT_SECONDS`).
const SERVER_LIMIT: Duration = Duration::from_secs(60);

/// The router's limits: the server's own limit on a request.
fn limits() -> Limits {
    Limits {
        request_timeout: SERVER_LIMIT,
        ..Limits::default()
    }
}

fn admin_url() -> String {
    std::env::var("STRUCT_STORE_TEST_ADMIN_URL").unwrap_or_else(|_| {
        panic!("STRUCT_STORE_TEST_ADMIN_URL is not set: start a database with scripts/test-postgres.sh")
    })
}

fn runner_url() -> String {
    std::env::var("STRUCT_STORE_TEST_URL").unwrap_or_else(|_| admin_url())
}

fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

fn schema() -> Schema {
    Schema::new(SCHEMA).unwrap()
}

/// Drop the transaction's copy of the sessions' activity, so the next read of `pg_stat_activity`
/// sees them as they are now: within a transaction, PostgreSQL keeps the first copy it read (but
/// each session's wait, read afresh every time).
async fn fresh_activity(connection: &mut sqlx::PgConnection) {
    sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(connection)
        .await
        .unwrap();
}

/// One of the database's sessions (`pg_stat_activity`).
#[derive(Debug)]
#[allow(dead_code)]
struct Session {
    state: String,
    waits_on: String,
    in_transaction: bool,
}

/// A PostgreSQL database of the test's own, and a pool that reaches it as the server would
/// (through PgBouncer when it is set).
struct Postgres {
    name: String,
    admin: PgPool,
    pool: PgPool,
}

impl Postgres {
    async fn create(prefix: &str) -> Postgres {
        let name = format!("{prefix}_{}", stamp());
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&runner_url()).unwrap().database(&name))
            .await
            .unwrap();
        migrate(&pool, &schema(), &MigrateOptions::default())
            .await
            .unwrap();
        Postgres { name, admin, pool }
    }

    /// The database's sessions but the one asking: each one's state, what it waits on, and
    /// whether it has a transaction open. Asked on a connection the test holds already (the one
    /// holding a lock), so asking opens no other.
    async fn sessions_on(&self, connection: &mut sqlx::PgConnection) -> Vec<Session> {
        fresh_activity(connection).await;
        sqlx::query(
            "SELECT coalesce(state, ''), coalesce(wait_event_type, ''), xact_start IS NOT NULL \
             FROM pg_stat_activity WHERE datname = $1 AND pid != pg_backend_pid() \
             AND query NOT LIKE '%pg_stat_activity%'",
        )
        .bind(&self.name)
        .fetch_all(connection)
        .await
        .unwrap()
        .into_iter()
        .map(|row| Session {
            state: row.get(0),
            waits_on: row.get(1),
            in_transaction: row.get(2),
        })
        .collect()
    }

    /// [`Self::sessions_on`] in full, for the record: each session's state, what it waits on,
    /// whether it has a transaction open, and its last statement.
    async fn session_details_on(&self, connection: &mut sqlx::PgConnection) -> Vec<String> {
        fresh_activity(connection).await;
        sqlx::query(
            "SELECT concat_ws(' | ', state, wait_event_type, wait_event, \
             CASE WHEN xact_start IS NULL THEN 'no transaction' ELSE 'a transaction open' END, \
             left(regexp_replace(query, '\\s+', ' ', 'g'), 80)) FROM pg_stat_activity \
             WHERE datname = $1 AND pid != pg_backend_pid() AND query NOT LIKE '%pg_stat_activity%'",
        )
        .bind(&self.name)
        .fetch_all(connection)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect()
    }

    async fn run(&self, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&self.admin)
            .await
            .unwrap();
    }

    async fn finish(self) {
        self.pool.close().await;
        self.admin.close().await;
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
    }
}

fn clickhouse_connection() -> ClickHouseConnection {
    ClickHouseConnection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

/// A ClickHouse database of the test's own at the schema's head, every rollup's scheduled refresh
/// stopped (the reads read raw rows; [`clickhouse_support::fresh`]).
struct Records {
    client: ClickHouse,
    database: String,
}

impl Records {
    async fn create(prefix: &str) -> Records {
        let database = format!("{prefix}_{}", stamp());
        let client = clickhouse_support::fresh(&clickhouse_connection(), &database, true).await;
        Records { client, database }
    }

    fn reader(&self) -> Arc<ClickHouseTelemetry> {
        Arc::new(ClickHouseTelemetry::new(
            ClickHouse::new(clickhouse_connection()).unwrap(),
            &self.database,
        ))
    }

    async fn run(&self, sql: &str) {
        self.client.execute(sql, &[]).await.unwrap();
    }

    async fn finish(self) {
        self.run(&format!("DROP DATABASE IF EXISTS {} SYNC", self.database))
            .await;
    }
}

/// A server as `struct-server` puts one together over PostgreSQL and ClickHouse: keys,
/// Observations and monitors in one pool, and the telemetry read with the Observation store's
/// encodings. `side` publishes and builds beside it, over the same store.
struct Server {
    postgres: Postgres,
    records: Records,
    app: App,
    side: Observations,
}

/// Observations that publish and build beside the server's, over the same tables: the key a
/// publication names was checked by the request that started it, so no key row is read.
fn publisher(pool: &PgPool) -> Observations {
    Observations::new(
        Arc::new(PgObservations::new(pool.clone(), schema()).with_keys_here(false)),
        observations_config(),
    )
}

fn observations_config() -> ObservationsConfig {
    ObservationsConfig {
        build_in_background: false,
        ..ObservationsConfig::default()
    }
}

impl Server {
    async fn start(prefix: &str) -> Server {
        let postgres = Postgres::create(prefix).await;
        let records = Records::create(prefix).await;
        let keys = Arc::new(PgKeyStore::new(postgres.pool.clone(), schema()));
        let clock = Arc::new(SystemClock);
        ensure_admin_key(
            keys.as_ref(),
            clock.as_ref(),
            AdminKeySource::Given(ADMIN_KEY.into()),
        )
        .await
        .unwrap();
        let store = Arc::new(PgObservations::new(postgres.pool.clone(), schema()));
        let observations = Observations::new(store, observations_config());
        let encodings = observations.shared_encodings();
        let app = App::new(AppParts {
            store: keys,
            clock,
            signing_secret: SigningSecret::generate("k1").unwrap(),
            verify_only: Vec::new(),
            config: ApiConfig::default(),
        })
        .with_observations(observations)
        .with_monitoring(Monitoring {
            store: Arc::new(PgMonitorStore::new(postgres.pool.clone(), schema())),
            resolver: Arc::new(TableResolver::default()),
            webhook_networks: Vec::new(),
            save_checks: SaveChecks::Run,
        })
        .with_telemetry(Telemetry::new(records.reader()).with_encodings(encodings));
        Server {
            side: publisher(&postgres.pool),
            postgres,
            records,
            app,
        }
    }

    async fn get(&self, path: &str) -> Answer {
        let routes = router(InstallationKeys::new(self.app.clone()), limits());
        get(&routes, path, &format!("Bearer {ADMIN_KEY}"))
            .await
            .unwrap()
    }

    async fn send(&self, method: &str, path: &str, json: Value) -> Answer {
        let routes = router(InstallationKeys::new(self.app.clone()), limits());
        send_json(&routes, method, path, json, &format!("Bearer {ADMIN_KEY}"))
            .await
            .unwrap()
    }

    /// Publish `observations` for `shop` in production, build the configuration, and return the
    /// encodings the store keeps now.
    async fn publish(&self, observations: Vec<Value>) -> Arc<ObservationCatalog> {
        publish(&self.side, "shop", "production", observations).await;
        self.side.builder().drain().await;
        self.side.encodings().catalog().await.unwrap()
    }

    /// The telemetry the server reads, its reads going through `reader`.
    fn telemetry_through(&self, reader: Arc<dyn TelemetryReader>) -> Telemetry {
        Telemetry::new(reader).with_encodings(self.app.observations().unwrap().shared_encodings())
    }

    async fn finish(self) {
        drop(self.app);
        drop(self.side);
        self.postgres.finish().await;
        self.records.finish().await;
    }
}

/// An Observation that emits an event of `name` when its function returns, with the result's
/// `total` as the int attribute `field`.
fn event_observation(name: &str, symbol: &str, field: &str) -> Value {
    json!({"id": name, "description": format!("Records each {name}"), "versions": [{"definition": {
        "target": {"module": "acme.orders", "symbol": symbol}, "at": {"event": "return"},
        "capture": {"total": {"read": "result['total']", "type": "int"}},
        "emit": {"event": {"name": name, "attributes": {field: {"field": "total"}}}}}}]})
}

fn placed() -> Value {
    event_observation("orders.placed", "place", "orders.total")
}

fn shipped() -> Value {
    event_observation("orders.shipped", "ship", "orders.weight")
}

/// The encoding of the event `name`.
fn event_encoding(catalog: &ObservationCatalog, name: &str) -> ObservationEncoding {
    catalog
        .of(Signal::Logs)
        .into_iter()
        .find(|encoding| encoding.event_name == name)
        .unwrap_or_else(|| panic!("no encoding of {name}"))
        .clone()
}

fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

fn ch_time(at: DateTime<Utc>) -> String {
    format!("fromUnixTimestamp64Micro({}, 'UTC')", micros(at))
}

fn timestamp(at: DateTime<Utc>) -> Timestamp {
    Timestamp::from_unix_micros(micros(at)).unwrap()
}

/// The catalog rows the Observation writer writes beside the typed events of `encoding`: its
/// binding (11) and the resource of `shop` in production (21).
async fn catalog_rows(records: &Records, encoding: &ObservationEncoding) {
    let database = &records.database;
    records
        .run(&format!(
            "INSERT INTO {database}.observation_bindings (BindingId, EncodingId, ObservationId, \
             Owner, PublicationRevision, CodeFunctionName, CodeFilePath, CodeLineNumber, LastSeen) \
             VALUES (11, {}, 'orders.placed', '', 1, 'acme.orders.place', NULL, NULL, now())",
            encoding.number
        ))
        .await;
    records
        .run(&format!(
            "INSERT INTO {database}.observation_resources (ResourceId, ResourceSchemaUrl, \
             ResourceAttributes, ScopeName, ScopeVersion, ScopeSchemaUrl, ScopeAttributes, \
             LastSeen) VALUES (21, '', map('service.name', 'shop', \
             'deployment.environment.name', 'production'), 'struct.capture', '', '', map(), now())"
        ))
        .await;
    records
        .run(&format!(
            "INSERT INTO {database}.observation_encodings (EncodingId, DefinitionId, OutputId, \
             EventName, SeverityText, SeverityNumber, SpanKind, SpanNameLiteral, SpanNameField, \
             FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES ({}, '{}', '{}', '{}', \
             '{}', {}, '{}', '{}', {}, [{}], [{}], map(), now())",
            encoding.number,
            encoding.definition_id,
            encoding.output_id,
            encoding.event_name,
            encoding.severity_text,
            encoding.severity_number,
            encoding.span_kind,
            encoding.span_name_literal,
            encoding.span_name_field,
            encoding
                .fields
                .iter()
                .map(|f| format!("'{}'", f.name))
                .collect::<Vec<_>>()
                .join(", "),
            encoding
                .fields
                .iter()
                .map(|f| format!("'{}'", f.slot))
                .collect::<Vec<_>>()
                .join(", "),
        ))
        .await;
}

/// Typed events of `encoding` for `shop`, each `(position, ingested, total)`: written a second
/// before it was stored, its `total` in the encoding's one slot.
async fn typed_events(
    records: &Records,
    encoding: &ObservationEncoding,
    events: &[(u16, DateTime<Utc>, i64)],
) {
    let slot = &encoding.fields[0].slot;
    let rows: Vec<String> = events
        .iter()
        .map(|(position, ingested, total)| {
            format!(
                "('shop', {}, 11, 21, {}, unhex('00000000000000000000000000000000'), \
                 unhex('0000000000000000'), 0, unhex('0000000000000000'), \
                 unhex('00112233445566778899aabbccddeeff'), {position}, 0, {total}, {})",
                encoding.number,
                ch_time(*ingested - chrono::Duration::seconds(1)),
                ch_time(*ingested)
            )
        })
        .collect();
    records
        .run(&format!(
            "INSERT INTO {}.observation_events (ServiceName, EncodingId, BindingId, ResourceId, \
             Timestamp, TraceId, SpanId, TraceFlags, EnclosingSpanId, BatchSeed, Position, \
             StatePack, {slot}, IngestedAt) VALUES {}",
            records.database,
            rows.join(", ")
        ))
        .await;
}

/// Today's log records, each `(service, body, ingested)`: written a second before it was stored.
async fn todays_logs(records: &Records, logs: &[(&str, &str, DateTime<Utc>)]) {
    let rows: Vec<String> = logs
        .iter()
        .map(|(service, text, ingested)| {
            format!(
                "({}, '{service}', 'INFO', 9, '{text}', \
                 map('deployment.environment.name', 'production'), map(), '', {})",
                ch_time(*ingested - chrono::Duration::seconds(1)),
                ch_time(*ingested)
            )
        })
        .collect();
    records
        .run(&format!(
            "INSERT INTO {}.otel_logs (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, \
             ResourceAttributes, LogAttributes, EventName, IngestedAt) VALUES {}",
            records.database,
            rows.join(", ")
        ))
        .await;
}

// ── Encoding reads held by a lock ──

fn count_document() -> Value {
    json!({"document": {
        "version": "struct-condition/1", "kind": "query",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()",
                     "filter": "service.name = 'shop'"}],
        "range": {"last": "1h"}, "result": "scalar"
    }})
}

fn logs_condition(filter: &str, mode: Option<&str>) -> Value {
    let mut condition = json!({
        "version": "struct-condition/1", "kind": "monitor",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()", "filter": filter}],
        "window": "10m", "cadence": "1m",
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 0},
        "presentation": {"headline": "{value} log lines matched"}
    });
    if let Some(mode) = mode {
        condition["mode"] = json!(mode);
    }
    condition
}

/// The encoding version's table locked by another transaction (`ACCESS EXCLUSIVE`, as a migration
/// or a `VACUUM FULL` takes it) while more requests than the pool has connections read the
/// encodings: three query documents, two services listings, two catalog listings, two previews
/// and two monitor saves. Every read of the encodings waits on the lock in PostgreSQL. Each request
/// answers by its own deadline, or the server's limit of a minute (a preview's and a save's check
/// start after their estimates), and PostgreSQL ends each read at its caller's deadline, a few
/// seconds later at most. Then, the lock still held: no session of the server's waits on it or
/// holds a transaction, every connection is back in the pool, and routes that read other tables
/// answer, each checking its key in PostgreSQL. Once the lock goes, the query route reads the typed
/// events again.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn encoding_reads_held_by_a_lock_end_at_their_callers_deadlines_and_give_every_connection_back(
) {
    let server = Server::start("typed_locked").await;
    let catalog = server.publish(vec![placed()]).await;
    let encoding = event_encoding(&catalog, "orders.placed");
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - chrono::Duration::seconds(seconds);
    catalog_rows(&server.records, &encoding).await;
    typed_events(
        &server.records,
        &encoding,
        &[(0, ago(300), 10), (1, ago(240), 20)],
    )
    .await;
    todays_logs(&server.records, &[("shop", "today", ago(200))]).await;
    let counted = |answer: &Answer| body(answer)["result"]["rows"][0]["values"]["A"].clone();
    let before = server
        .send("POST", "/api/telemetry/query", count_document())
        .await;
    assert_eq!(before.status, 200, "{}", body(&before));
    println!("before the lock: {}", body(&before)["result"]);
    assert_eq!(
        counted(&before),
        json!(3.0),
        "two typed events and one record"
    );

    let mut lock = server.postgres.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.observation_encoding_versions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let preview = json!({
        "sourceType": "condition",
        "sourceConfig": {"condition": logs_condition("service.name = 'shop'", None)},
        "forSeconds": 120
    });
    let save = |name: &str| {
        json!({
            "name": name, "sourceType": "condition",
            "sourceConfig": {"condition": logs_condition("service.name = 'shop'", None)}
        })
    };
    let describe = "/api/telemetry/describe?signal=logs&service=shop";
    let mut requests: Vec<(&str, BoxFuture<'_, (Answer, Duration)>)> = Vec::new();
    for _ in 0..3 {
        let query = server.send("POST", "/api/telemetry/query", count_document());
        requests.push(("query", Box::pin(timed(query))));
    }
    for _ in 0..2 {
        requests.push((
            "services",
            Box::pin(timed(server.get("/api/telemetry/services"))),
        ));
        requests.push(("describe", Box::pin(timed(server.get(describe)))));
        let previewed = server.send("POST", "/api/monitors/preview", preview.clone());
        requests.push(("preview", Box::pin(timed(previewed))));
    }
    for name in ["locked one", "locked two"] {
        let saved = server.send("POST", "/api/monitors/", save(name));
        requests.push(("save", Box::pin(timed(saved))));
    }
    let (names, requests): (Vec<&str>, Vec<_>) = requests.into_iter().unzip();
    assert!(names.len() > server.postgres.pool.options().get_max_connections() as usize);
    let started = Instant::now();
    let (answers, during) = tokio::join!(futures_util::future::join_all(requests), async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        server.postgres.sessions_on(&mut lock).await
    });
    let took = started.elapsed();
    for (name, (answer, after)) in names.iter().zip(&answers) {
        let text = String::from_utf8_lossy(&answer.body);
        println!(
            "{name}: {} after {after:?}: {}",
            answer.status,
            text.chars().take(240).collect::<String>()
        );
    }
    println!("all answered after {took:?}; sessions 3 s in: {during:?}");
    assert!(
        during.iter().any(|session| session.waits_on == "Lock"),
        "the encodings' reads waited on the lock in PostgreSQL: {during:?}"
    );
    // Each answered by its own deadline or the server's limit, a minute, not the lock's end. None
    // answered as if the encodings had been read: each answered as the hosted route answers
    // encodings it can't read in time, or the server's limit came first.
    assert!(took < SERVER_LIMIT + Duration::from_secs(5), "{took:?}");
    for (name, (answer, _)) in names.iter().zip(&answers) {
        let answered = body(answer);
        let unavailable = |text: &Value| {
            text.as_str()
                .is_some_and(|text| text.starts_with("Observation encodings unavailable"))
        };
        let budget = |text: &Value| {
            text.as_str()
                .is_some_and(|text| text.contains("used its whole 60 s time budget"))
        };
        // The server's own answer at its limit.
        let limited = answer.status == 503 && answered["detail"] == "Request timed out";
        let refused = limited
            || match *name {
                // The document's error, or the call's 504.
                "query" => {
                    answer.status == 504
                        || answer.status == 200
                            && answered["ok"] == false
                            && budget(&answered["errors"][0])
                }
                // A read that failed: 500, as every failed read of the listing is.
                "services" => answer.status == 500,
                "describe" => answer.status == 200 && unavailable(&answered["error"]),
                "preview" => answer.status == 200 && budget(&answered["query"]["error"]),
                // Not saved: the check couldn't run (503), or ran out of its time (400).
                "save" => {
                    answer.status == 503
                        && answered["detail"]["code"] == "monitor_check_unavailable"
                        || answer.status == 400
                            && answered["detail"]["code"] == "monitor_check_too_heavy"
                }
                _ => false,
            };
        assert!(refused, "{name}: {} {answered}", answer.status);
    }

    // The lock is still held. A read a request stopped waiting for at the server's limit ends at
    // its own deadline, within seconds of it.
    let clean = |sessions: &[Session]| {
        sessions
            .iter()
            .all(|session| session.waits_on != "Lock" && !session.in_transaction)
    };
    let mut sessions = server.postgres.sessions_on(&mut lock).await;
    let mut idle = server.postgres.pool.num_idle();
    for _ in 0..100 {
        if clean(&sessions) && idle == server.postgres.pool.size() as usize {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sessions = server.postgres.sessions_on(&mut lock).await;
        idle = server.postgres.pool.num_idle();
    }
    println!(
        "under the lock {:?} after the first request: pool {} open, {idle} idle; sessions:",
        started.elapsed(),
        server.postgres.pool.size()
    );
    for session in server.postgres.session_details_on(&mut lock).await {
        println!("  {session}");
    }
    assert!(
        clean(&sessions),
        "a session of the server's still waits on the lock, or holds a transaction: {sessions:?}"
    );
    assert_eq!(
        idle,
        server.postgres.pool.size() as usize,
        "every connection is back in the pool"
    );
    for path in ["/api/observations/scopes", "/api/monitors/"] {
        let answer = server.get(path).await;
        println!("under the lock, {path}: {}", answer.status);
        assert_eq!(answer.status, 200, "{path}: {}", body(&answer));
    }
    lock.rollback().await.unwrap();

    let after = server
        .send("POST", "/api/telemetry/query", count_document())
        .await;
    assert_eq!(after.status, 200, "{}", body(&after));
    assert_eq!(counted(&after), json!(3.0), "{}", body(&after));
    server.finish().await;
}

async fn timed(request: impl std::future::Future<Output = Answer>) -> (Answer, Duration) {
    let started = Instant::now();
    let answer = request.await;
    (answer, started.elapsed())
}

// ── Each new row ──

/// Each statement a reader was asked, with its parameters.
type Asked = Vec<(String, Vec<(String, String)>)>;

/// A reader that runs `hook` once, after the first typed read of new rows was answered: what
/// happens between a check's reads and its version read after them.
struct Hooked {
    inner: Arc<ClickHouseTelemetry>,
    hook: Mutex<Option<BoxFuture<'static, ()>>>,
    asked: Mutex<Asked>,
}

impl Hooked {
    fn new(inner: Arc<ClickHouseTelemetry>, hook: BoxFuture<'static, ()>) -> Arc<Hooked> {
        Arc::new(Hooked {
            inner,
            hook: Mutex::new(Some(hook)),
            asked: Mutex::new(Vec::new()),
        })
    }

    /// The parameters of each read of today's new rows.
    fn todays_reads(&self) -> Vec<Vec<(String, String)>> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| sql.starts_with("WITH new_rows AS"))
            .map(|(_, parameters)| parameters.clone())
            .collect()
    }

    fn typed_reads(&self) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| sql.contains("waiting_first"))
            .count()
    }
}

#[async_trait]
impl TelemetryReader for Hooked {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.asked
            .lock()
            .unwrap()
            .push((read.sql.clone(), read.parameters.clone()));
        let rows = self.inner.query_bound(read).await;
        if read.sql.contains("waiting_first") {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook.await;
            }
        }
        rows
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        self.inner.scope()
    }
}

type Row = struct_ql::Row;

fn each_new_row(filter: &str) -> Monitor {
    let document = logs_condition(filter, Some("each_new_row"));
    Monitor::from_json(&Json::parse(&document.to_string()).unwrap()).unwrap()
}

/// One check of `doc` at `at` from `cursor`, under `seconds` of budget: its result.
async fn check_rows(
    telemetry: &Telemetry,
    doc: Monitor,
    at: DateTime<Utc>,
    cursor: Option<RowCursor>,
    seconds: f64,
) -> ConditionResult {
    let own = Deadline::new(Arc::new(SystemClock), seconds);
    let ran = check::run(
        telemetry,
        doc,
        timestamp(at),
        Routing {
            catalog: Vec::new(),
            now: timestamp(at),
        },
        Inputs {
            cursor,
            ..Inputs::default()
        },
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap();
    match ran {
        Ran::Done { result, .. } => result,
        Ran::Raised { text, .. } => panic!("the check raised: {text}"),
    }
}

/// Each emitted row's time, as the row says it, and the cursor to store next.
fn emitted(result: &ConditionResult) -> (Vec<String>, Option<RowCursor>) {
    let rows = result.new_rows.as_ref().expect("an each-new-row result");
    let times = rows
        .rows
        .iter()
        .map(|row| {
            match row
                .fields
                .iter()
                .find(|(name, _)| name == "timestamp")
                .map(|(_, value)| value)
            {
                Some(RowValue::Str(time)) => time.clone(),
                other => panic!("a row without its time: {other:?}"),
            }
        })
        .collect();
    (times, rows.cursor.clone())
}

/// A record's time as an emitted row writes it: a second before it was stored.
fn written(ingested: DateTime<Utc>) -> String {
    timestamp(ingested - chrono::Duration::seconds(1)).iso_us()
}

/// Each-new-row checks of `shop`'s logs over today's records and the typed events of a built
/// publication, after a stored cursor ten minutes back: rows before it, after it, stored in the
/// last 30 seconds (not read yet), and another service's.
///
/// - A check emits the rows after the cursor once each, today's and typed; the next check from the
///   cursor it returned emits the rows that have since aged past 30 seconds, and the one after it
///   none: no row twice. A filter only typed events match emits those alone.
/// - A publication between the check's reads and its version read after them: it runs again with
///   the new encodings, from the stored cursor, and emits each row once.
/// - Encodings that can't be read, a version read after the reads that fails, and one that waits on
///   a lock past the check's time: the check's error, no row, and the stored cursor. PostgreSQL
///   ends the waiting read at the check's deadline, before the lock goes.
/// - A saved monitor's update that changes its condition while the encodings can't be read: 503
///   `monitor_check_unavailable`, the monitor and its cursor as they were; then, readable, 200.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn each_new_row_checks_read_typed_events_once_and_keep_their_cursor_on_failure() {
    let server = Server::start("typed_rows").await;
    let catalog = server.publish(vec![placed()]).await;
    let encoding = event_encoding(&catalog, "orders.placed");
    println!(
        "encoding version {}: orders.placed is {} ({:?})",
        catalog.version, encoding.number, encoding.fields
    );
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - chrono::Duration::seconds(seconds);
    catalog_rows(&server.records, &encoding).await;
    typed_events(
        &server.records,
        &encoding,
        &[
            (0, ago(660), 100),
            (1, ago(420), 200),
            (2, ago(300), 300),
            (3, ago(5), 400),
        ],
    )
    .await;
    todays_logs(
        &server.records,
        &[
            ("shop", "before", ago(720)),
            ("shop", "after one", ago(480)),
            ("shop", "after two", ago(360)),
            ("shop", "late", ago(10)),
            ("other", "elsewhere", ago(450)),
        ],
    )
    .await;
    let stored = RowCursor {
        ingested_at: timestamp(ago(600)),
        row_hash: None,
    };
    let telemetry = server.app.telemetry().unwrap().clone();
    let shop = || each_new_row("service.name = 'shop'");

    // The rows after the cursor, once each, today's and typed, oldest first.
    let first = check_rows(&telemetry, shop(), now, Some(stored.clone()), 60.0).await;
    let (rows, cursor) = emitted(&first);
    println!("from the stored cursor: {rows:?}, next {cursor:?}");
    assert_eq!(first.error, None);
    let expected = vec![
        written(ago(480)),
        written(ago(420)),
        written(ago(360)),
        written(ago(300)),
    ];
    let mut sorted = rows.clone();
    sorted.sort();
    assert_eq!(sorted, expected);
    let cursor = cursor.unwrap();
    assert_eq!(cursor.ingested_at, timestamp(ago(30)));
    // A minute on: the rows stored in the last 30 seconds then.
    let later = now + chrono::Duration::seconds(60);
    let second = check_rows(&telemetry, shop(), later, Some(cursor), 60.0).await;
    let (rows, cursor) = emitted(&second);
    println!("a minute on: {rows:?}, next {cursor:?}");
    let mut sorted = rows.clone();
    sorted.sort();
    assert_eq!(sorted, vec![written(ago(10)), written(ago(5))]);
    let third = check_rows(
        &telemetry,
        shop(),
        later + chrono::Duration::seconds(60),
        cursor,
        60.0,
    )
    .await;
    assert_eq!(emitted(&third).0, Vec::<String>::new(), "no row twice");
    // Typed events alone match a field only their encoding has.
    let typed_only = check_rows(
        &telemetry,
        each_new_row("orders.total > 0"),
        now,
        Some(stored.clone()),
        60.0,
    )
    .await;
    println!("typed only: {:?}", emitted(&typed_only).0);
    assert_eq!(
        emitted(&typed_only).0,
        vec![written(ago(420)), written(ago(300))]
    );

    // A publication between the check's reads and its version read after them.
    let side = publisher(&server.postgres.pool);
    let publication: BoxFuture<'static, ()> = Box::pin(async move {
        publish(&side, "shop", "production", vec![shipped()]).await;
        side.builder().drain().await;
    });
    let reader = Hooked::new(server.records.reader(), publication);
    let hooked = server.telemetry_through(reader.clone());
    let again = check_rows(&hooked, shop(), now, Some(stored.clone()), 60.0).await;
    let (rows, cursor) = emitted(&again);
    let version = server.side.encodings().version().await.unwrap();
    println!(
        "published during the check (version {} to {version}): {rows:?}, next {cursor:?}",
        catalog.version
    );
    assert_eq!(again.error, None);
    assert!(version > catalog.version);
    let mut sorted = rows.clone();
    sorted.sort();
    assert_eq!(sorted, expected, "each row once");
    assert_eq!(cursor.unwrap().ingested_at, timestamp(ago(30)));
    let reads = reader.todays_reads();
    assert_eq!(reads.len(), 2, "the check ran again");
    assert_eq!(reads[0], reads[1], "from the stored cursor both times");
    assert!(reads[0]
        .iter()
        .any(|(_, value)| *value == stored.ingested_at.ts()));
    assert_eq!(reader.typed_reads(), 2);

    // Encodings that can't be read: the version's table is gone for the moment.
    let unavailable = "Observation encodings unavailable: the installation's Observation \
                       encodings couldn't be read (StoreError)";
    let away = "ALTER TABLE struct.observation_encoding_versions RENAME TO observation_encoding_versions_away";
    let back = "ALTER TABLE struct.observation_encoding_versions_away RENAME TO observation_encoding_versions";
    server.postgres.run(away).await;
    let failed = check_rows(&telemetry, shop(), now, Some(stored.clone()), 60.0).await;
    server.postgres.run(back).await;
    println!("encodings unreadable: {:?}", failed.error);
    assert_eq!(failed.error.as_deref(), Some(unavailable));
    assert_eq!(emitted(&failed), (Vec::new(), Some(stored.clone())));

    // The version read after the check's reads fails.
    let admin = server.postgres.admin.clone();
    let reader = Hooked::new(
        server.records.reader(),
        Box::pin(async move {
            sqlx::query(away).execute(&admin).await.unwrap();
        }),
    );
    let failed = check_rows(
        &server.telemetry_through(reader.clone()),
        shop(),
        now,
        Some(stored.clone()),
        60.0,
    )
    .await;
    server.postgres.run(back).await;
    println!("version read after the reads failed: {:?}", failed.error);
    assert_eq!(reader.todays_reads().len(), 1, "the check read its rows");
    assert_eq!(failed.error.as_deref(), Some(unavailable));
    assert_eq!(emitted(&failed), (Vec::new(), Some(stored.clone())));

    // The version read after the check's reads waits on a lock past the check's time.
    let holder: Arc<tokio::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Postgres>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let admin = server.postgres.admin.clone();
    let holding = holder.clone();
    let reader = Hooked::new(
        server.records.reader(),
        Box::pin(async move {
            let mut lock = admin.begin().await.unwrap();
            sqlx::query("LOCK TABLE struct.observation_encoding_versions IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *lock)
                .await
                .unwrap();
            *holding.lock().await = Some(lock);
        }),
    );
    let started = Instant::now();
    let late = check_rows(
        &server.telemetry_through(reader.clone()),
        shop(),
        now,
        Some(stored.clone()),
        8.0,
    )
    .await;
    let took = started.elapsed();
    let mut lock = holder.lock().await.take().expect("the lock was taken");
    // The pool takes a connection back only after a round trip of its own, once PostgreSQL has
    // ended the connection's transaction: wait for both, as the lock test does.
    let mut sessions = server.postgres.sessions_on(&mut lock).await;
    let mut idle = server.postgres.pool.num_idle();
    for _ in 0..100 {
        if sessions
            .iter()
            .all(|session| session.waits_on != "Lock" && !session.in_transaction)
            && idle == server.postgres.pool.size() as usize
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sessions = server.postgres.sessions_on(&mut lock).await;
        idle = server.postgres.pool.num_idle();
    }
    let open = server.postgres.pool.size() as usize;
    lock.rollback().await.unwrap();
    println!(
        "version read past the check's time: {:?} after {took:?}; under the lock then {sessions:?}, \
         pool {open} open, {idle} idle",
        late.error
    );
    assert_eq!(
        late.error,
        Some(struct_ql::limits::time_budget_error(
            struct_ql::limits::CONDITION_TIME_BUDGET_SECONDS
        ))
    );
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert_eq!(emitted(&late), (Vec::new(), Some(stored.clone())));
    assert!(
        sessions
            .iter()
            .all(|session| session.waits_on != "Lock" && !session.in_transaction),
        "the version read still waits on the lock, or holds a transaction: {sessions:?}"
    );
    assert_eq!(idle, open, "every connection is back in the pool");

    // A saved monitor's update whose check can't read the encodings.
    let created = server
        .send(
            "POST",
            "/api/monitors/",
            json!({
                "name": "New orders", "sourceType": "condition",
                "sourceConfig": {"condition": logs_condition("service.name = 'shop'", Some("each_new_row"))}
            }),
        )
        .await;
    assert_eq!(created.status, 201, "{}", body(&created));
    let id = body(&created)["id"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO struct.monitor_row_cursors (monitor_id, ingested_at_us, row_hash) \
         VALUES ($1, $2, 'v2:0123')",
    )
    .bind(&id)
    .bind(micros(ago(600)))
    .execute(&server.postgres.admin)
    .await
    .unwrap();
    let cursor_row = || async {
        let row = sqlx::query(
            "SELECT ingested_at_us, row_hash, updated_at::text FROM struct.monitor_row_cursors \
             WHERE monitor_id = $1",
        )
        .bind(&id)
        .fetch_one(&server.postgres.admin)
        .await
        .unwrap();
        (
            row.get::<i64, _>(0),
            row.get::<Option<String>, _>(1),
            row.get::<String, _>(2),
        )
    };
    let stored_monitor = body(&server.get(&format!("/api/monitors/{id}")).await);
    let stored_cursor = cursor_row().await;
    let change = json!({"sourceConfig": {"condition": logs_condition(
        "service.name = 'shop' AND severity_text = 'ERROR'", Some("each_new_row"))}});
    server.postgres.run(away).await;
    let refused = server
        .send("PUT", &format!("/api/monitors/{id}"), change.clone())
        .await;
    server.postgres.run(back).await;
    println!(
        "update while the encodings can't be read: {} {:?} {}",
        refused.status,
        refused.headers.get("retry-after"),
        body(&refused)
    );
    assert_eq!(refused.status, 503, "{}", body(&refused));
    assert_eq!(
        body(&refused)["detail"]["code"],
        "monitor_check_unavailable"
    );
    assert_eq!(
        refused
            .headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("60")
    );
    assert_eq!(
        body(&server.get(&format!("/api/monitors/{id}")).await),
        stored_monitor,
        "the monitor as it was"
    );
    assert_eq!(cursor_row().await, stored_cursor, "its cursor as it was");
    let saved = server
        .send("PUT", &format!("/api/monitors/{id}"), change)
        .await;
    assert_eq!(saved.status, 200, "{}", body(&saved));
    assert_eq!(cursor_row().await, stored_cursor, "a save writes no cursor");
    server.finish().await;
}
