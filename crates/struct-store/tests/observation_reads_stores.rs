//! The Observation routes that read telemetry over PostgreSQL and ClickHouse. Ignored by default:
//! every test needs `STRUCT_STORE_TEST_ADMIN_URL` and reads `STRUCT_STORE_TEST_URL` (PgBouncer in
//! transaction mode, as `scripts/test-postgres.sh up --pgbouncer` starts it), as `tests/postgres.rs`
//! does (README.md, "Tests that need PostgreSQL"), and a ClickHouse of your own:
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-store --features api --test observation_reads_stores -- --ignored \
//!     --test-threads 1 --nocapture
//! ```
//!
//! Each test makes a PostgreSQL database and a ClickHouse database of its own (migrated by this
//! crate and by struct-telemetry's runner) and drops both when it passes.
//!
//! - The scenarios of struct-api's `observation_reads_scenarios.rs` (`reads_support`), here with
//!   the Observations in PostgreSQL and every read sent to ClickHouse. A held read is a real one
//!   that ClickHouse runs until the check drops it; ClickHouse is asked afterwards whether it
//!   still runs.
//! - A scope read held by a lock in PostgreSQL: 504 before the server's limit, nothing left
//!   waiting once the lock goes, and the next check answers.
//! - A store read cancelled on request while it waits: 500 for the scope read, 502 for an
//!   encodings read, at once.
//! - 1,001 health conditions of one scope: five pages of 200 read, the rest said truncated.
//! - Typed Observation records, written for the encodings of a built publication with their
//!   binding and resource rows, beside today's records: what the list and the verification count,
//!   and a publication during a read, which reads again with the new encodings.

#[path = "../../struct-api/tests/clickhouse_support/mod.rs"]
mod clickhouse_support;
#[path = "common/postgres.rs"]
mod postgres;
#[path = "../../struct-api/tests/reads_support/mod.rs"]
mod reads_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::postgres::PgPool;
use sqlx::Row as _;
use struct_api::conformance::{get, ADMIN_KEY};
use struct_api::store::telemetry::ClickHouseTelemetry;
use struct_api::{router, InstallationKeys};
use struct_ql::compile::observation::ObservationEncoding;
use struct_ql::contract::Signal;
use struct_store::{migrate, MigrateOptions, PgObservations, Schema};
use struct_telemetry::{ClickHouse, Connection as ClickHouseConnection};
use tokio::sync::Notify;
use tokio::time::Instant;

use postgres::{stamp, TestDb};
use reads_support::*;

const SERVER_LIMIT: Duration = Duration::from_secs(60);

/// The test's PostgreSQL database ([`TestDb`]), its tables in the `struct` schema, and a pool that
/// reaches it as the server would (through PgBouncer when it is set).
struct Postgres {
    db: TestDb,
    pool: PgPool,
}

impl Postgres {
    async fn create(prefix: &str) -> Postgres {
        let db = TestDb::create(prefix).await;
        let pool = db.runner_pool(8).await;
        migrate(
            &pool,
            &Schema::new("struct").unwrap(),
            &MigrateOptions::default(),
        )
        .await
        .unwrap();
        Postgres { db, pool }
    }

    fn store(&self) -> Arc<PgObservations> {
        // Keys are checked by the server's own key store: no key rows here.
        Arc::new(
            PgObservations::new(self.pool.clone(), Schema::new("struct").unwrap())
                .with_keys_here(false),
        )
    }

    /// The database's sessions that are not this test's admin ones, by state and what they wait
    /// on.
    async fn sessions(&self) -> Vec<(String, String)> {
        let mut connection = self.db.admin.acquire().await.unwrap();
        self.sessions_on(&mut connection).await
    }

    /// [`Self::sessions`], asked on a connection the test holds already (the one holding a lock),
    /// so asking opens no other.
    async fn sessions_on(&self, connection: &mut sqlx::PgConnection) -> Vec<(String, String)> {
        sqlx::query(
            "SELECT coalesce(state, ''), coalesce(wait_event_type, '') FROM pg_stat_activity \
             WHERE datname = $1 AND pid != pg_backend_pid() AND query NOT LIKE '%pg_stat_activity%'",
        )
        .bind(&self.db.name)
        .fetch_all(connection)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
    }

    async fn finish(self) {
        self.pool.close().await;
        self.db.finish().await;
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
struct Telemetry {
    client: ClickHouse,
    database: String,
}

impl Telemetry {
    async fn create(prefix: &str) -> Telemetry {
        let database = format!("{prefix}_{}", stamp());
        let client = clickhouse_support::fresh(&clickhouse_connection(), &database, true).await;
        Telemetry { client, database }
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

    async fn count(&self, sql: &str) -> u64 {
        let rows: Vec<Value> = self.client.rows(sql, &[]).await.unwrap();
        rows.first()
            .and_then(|row| match &row["n"] {
                Value::String(text) => text.parse().ok(),
                number => number.as_u64(),
            })
            .unwrap_or(0)
    }

    /// A read ClickHouse runs, and is seen running, until its caller goes: a minute of one-second
    /// sleeps, a block a row, marked with the database's name.
    fn hold(&self) -> Action {
        Action::Swap {
            sql: format!(
                "SELECT sleepEachRow(1) AS held FROM numbers(600) /* held read in {} */",
                self.database
            ),
            settings: vec![("max_block_size".into(), "1".into())],
        }
    }

    async fn finish(self) {
        self.run(&format!("DROP DATABASE IF EXISTS {} SYNC", self.database))
            .await;
    }
}

fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

fn refs(ids: &[&str]) -> String {
    let items: Vec<String> = ids
        .iter()
        .map(|id| format!("{{\"observation_id\":\"{id}\"}}"))
        .collect();
    format!("[{}]", items.join(","))
}

/// Today's log record: service, environment, event name, attributes as `'key', 'value'` pairs.
fn log(
    at: DateTime<Utc>,
    service: &str,
    environment: &str,
    event: &str,
    attributes: &str,
) -> String {
    format!(
        "(fromUnixTimestamp64Micro({}, 'UTC'), '{service}', 'INFO', 9, 'record', \
         map('deployment.environment.name', '{environment}'), map({attributes}), '{event}')",
        micros(at)
    )
}

/// Today's span, complete or not, naming `ids` in its capture references.
fn span(
    at: DateTime<Utc>,
    id: &str,
    service: &str,
    environment: &str,
    ids: &[&str],
    completion: &str,
) -> String {
    format!(
        "(fromUnixTimestamp64Micro({}, 'UTC'), '4bf92f3577b34da6a3ce929d0e0e4736', '{id}', \
         'charge', 'Internal', '{service}', map('deployment.environment.name', '{environment}'), \
         map('struct.capture.refs', '{}', 'struct.capture.completion', '{completion}'), 1500000, 'Unset')",
        micros(at),
        refs(ids)
    )
}

/// What the ClickHouse scenarios deliver and hold with.
struct ClickHouseSeed {
    telemetry: Arc<Telemetry>,
}

impl ClickHouseSeed {
    async fn logs(&self, rows: &[String]) {
        self.telemetry
            .run(&format!(
                "INSERT INTO {}.otel_logs (Timestamp, ServiceName, SeverityText, SeverityNumber, \
                 Body, ResourceAttributes, LogAttributes, EventName) VALUES {}",
                self.telemetry.database,
                rows.join(", ")
            ))
            .await;
    }

    async fn spans(&self, rows: &[String]) {
        self.telemetry
            .run(&format!(
                "INSERT INTO {}.otel_traces (Timestamp, TraceId, SpanId, SpanName, SpanKind, \
                 ServiceName, ResourceAttributes, SpanAttributes, Duration, StatusCode) VALUES {}",
                self.telemetry.database,
                rows.join(", ")
            ))
            .await;
    }
}

#[async_trait]
impl Seed for ClickHouseSeed {
    async fn deliver(&self, targets: &[(String, String, String)], at: DateTime<Utc>) {
        let rows: Vec<String> = targets
            .iter()
            .map(|(service, environment, id)| {
                log(
                    at,
                    service,
                    environment,
                    "job.done",
                    &format!("'struct.capture.refs', '{}'", refs(&[id])),
                )
            })
            .collect();
        self.logs(&rows).await;
    }

    async fn refuse(&self, target: (String, String, String), reason: &str, at: DateTime<Utc>) {
        let (service, environment, id) = target;
        self.logs(&[log(
            at,
            &service,
            &environment,
            "struct.observations.health",
            &format!(
                "'struct.observations.stream_id', 's1', 'struct.observations.condition_key', \
                 'bind:{id}', 'struct.observations.observation_id', '{id}', \
                 'struct.observations.reason', '{reason}', \
                 'struct.observations.process_sequence', '1'"
            ),
        )])
        .await;
    }

    async fn held_running(&self) -> usize {
        let held = format!(
            "SELECT count() AS n FROM system.processes WHERE query LIKE '%held read in {}%' \
             AND query NOT LIKE '%system.processes%'",
            self.telemetry.database
        );
        let mut running = 0;
        for _ in 0..50 {
            running = self.telemetry.count(&held).await as usize;
            if running == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        running
    }
}

/// A server over PostgreSQL and ClickHouse that lets a request run `request_timeout`.
async fn stores(prefix: &str, request_timeout: Duration) -> (Env, Postgres, Arc<Telemetry>) {
    let postgres = Postgres::create(prefix).await;
    let telemetry = Arc::new(Telemetry::create(prefix).await);
    let env = Env::new(
        postgres.store(),
        telemetry.reader(),
        Arc::new(ClickHouseSeed {
            telemetry: telemetry.clone(),
        }),
        telemetry.hold(),
        request_timeout,
    )
    .await;
    (env, postgres, telemetry)
}

async fn finish(env: Env, postgres: Postgres, telemetry: Arc<Telemetry>) {
    drop(env);
    postgres.finish().await;
    if let Ok(telemetry) = Arc::try_unwrap(telemetry) {
        telemetry.finish().await;
    }
}

// ── The shared scenarios ──

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn four_checks_run_at_a_time_and_the_first_failure_stops_the_rest() {
    let (env, postgres, telemetry) = stores("reads_four", SERVER_LIMIT).await;
    four_checks_at_a_time_and_the_first_failure_stops_the_rest(&env).await;
    println!("sessions after: {:?}", postgres.sessions().await);
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_read_refused_for_capacity_answers_busy_with_retry_after() {
    let (env, postgres, telemetry) = stores("reads_busy", SERVER_LIMIT).await;
    a_read_refused_for_capacity_answers_busy(&env).await;
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_read_running_at_the_budget_end_answers_502_before_the_routes_504() {
    let (env, postgres, telemetry) = stores("reads_slow", Duration::from_secs(3)).await;
    a_read_running_at_the_budget_end_fails_its_document(&env, Duration::from_secs(2)).await;
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn the_last_of_501_observations_is_found_across_pages_and_publications() {
    let (env, postgres, telemetry) = stores("reads_many", SERVER_LIMIT).await;
    the_last_of_501_observations_and_publications_between_pages(&env).await;
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_baseline_awaiting_code_is_told_from_its_live_status() {
    let (env, postgres, telemetry) = stores("reads_awaiting", SERVER_LIMIT).await;
    a_baseline_awaiting_code_says_so_beside_its_status(&env).await;
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn seven_declared_metrics_read_the_first_six() {
    let (env, postgres, telemetry) = stores("reads_metrics", SERVER_LIMIT).await;
    seven_declared_metrics_check_the_first_six(&env).await;
    finish(env, postgres, telemetry).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_delivering_listing_pages_over_failed_and_late_batches() {
    let (env, postgres, telemetry) = stores("reads_batches", SERVER_LIMIT).await;
    a_status_filter_pages_over_batches(&env, Duration::from_secs(11)).await;
    finish(env, postgres, telemetry).await;
}

// ── PostgreSQL's own ──

/// The scope's row locked by another transaction: the check's first store read waits in
/// PostgreSQL. The route answers 504 with its own text a moment after the budget (two seconds of
/// a three-second server limit), before the server's 503; PostgreSQL ends the waiting statement
/// at the check's deadline, so nothing of the server's waits on the lock once the check answered,
/// even before the lock goes. Then the next check answers 200. Three such requests in a row leave
/// the database no more sessions than the first did.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_scope_read_held_by_a_lock_answers_504_and_leaves_nothing_behind() {
    let (env, postgres, telemetry) = stores("reads_locked", Duration::from_secs(3)).await;
    let scope = publish(
        &env.side,
        "verify-locked",
        "production",
        vec![counting("locked.one", 1)],
    )
    .await;
    let path = format!("/api/observations/scopes/{scope}/verify");
    let mut sessions = Vec::new();
    for round in 0..3 {
        let mut lock = postgres.db.admin.begin().await.unwrap();
        sqlx::query("LOCK TABLE struct.observation_scopes IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        // The database's sessions a second into the check, while its read waits.
        let ((answer, took), during) = tokio::join!(
            async {
                let started = Instant::now();
                let answer = env.get(&path).await;
                (answer, started.elapsed())
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                postgres.sessions_on(&mut lock).await
            }
        );
        // Still under the lock: the cancelled read's session goes back to the pool.
        let mut answered = postgres.sessions_on(&mut lock).await;
        for _ in 0..20 {
            if answered.iter().all(|(_, wait)| wait != "Lock") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            answered = postgres.sessions_on(&mut lock).await;
        }
        lock.rollback().await.unwrap();
        println!(
            "round {round}: {} {} after {took:?}; sessions while the check ran {during:?}, \
             once it answered {answered:?}",
            answer.status,
            body(&answer)
        );
        assert_eq!(answer.status, 504);
        assert_eq!(body(&answer)["detail"], json!(TIMED_OUT));
        assert!(
            took >= Duration::from_secs(2) && took < Duration::from_secs(3),
            "{took:?}"
        );
        assert!(
            during.iter().any(|(_, wait)| wait == "Lock"),
            "the scope read waited on the lock in PostgreSQL: {during:?}"
        );
        assert!(
            answered.iter().all(|(_, wait)| wait != "Lock"),
            "the read still waits on the lock after the 504: {answered:?}"
        );
        let mut after = postgres.sessions().await;
        for _ in 0..50 {
            if after.iter().all(|(state, _)| state != "active") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            after = postgres.sessions().await;
        }
        println!("round {round}: sessions once the lock went {after:?}");
        assert!(
            after.iter().all(|(state, _)| state != "active"),
            "{after:?}"
        );
        let answer = env.get(&path).await;
        assert_eq!(answer.status, 200, "{}", body(&answer));
        sessions.push(postgres.sessions().await.len());
    }
    println!("sessions after each round: {sessions:?}");
    assert!(
        sessions[2] <= sessions[0],
        "no session left behind by a round: {sessions:?}"
    );
    finish(env, postgres, telemetry).await;
}

/// A check's store read that someone cancels while it waits on a lock (`pg_cancel_backend`, as an
/// operator ends a statement) fails the check at once, as the hosted check's database error does:
/// the scope read with the server's 500, an encodings read as a failed telemetry read (502). Neither
/// waits for the check's deadline, where the store's own `statement_timeout` ends a read (above).
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_store_read_cancelled_on_request_fails_the_check_at_once() {
    let (env, postgres, telemetry) = stores("reads_cancelled", Duration::from_secs(30)).await;
    let scope = publish(
        &env.side,
        "verify-cancelled",
        "production",
        vec![counting("cancelled.one", 1)],
    )
    .await;
    let path = format!("/api/observations/scopes/{scope}/verify");
    for (locking, status, detail) in [
        (
            "LOCK TABLE struct.observation_scopes IN ACCESS EXCLUSIVE MODE",
            500,
            json!("Internal Server Error"),
        ),
        (
            "LOCK TABLE struct.observation_encoding_versions IN ACCESS EXCLUSIVE MODE",
            502,
            json!({
                "code": "telemetry_query_failed",
                "message": "Observation health query failed: Telemetry query failed.",
                "diagnostics": [],
                "problems": []
            }),
        ),
    ] {
        let mut lock = postgres.db.admin.begin().await.unwrap();
        sqlx::query(locking).execute(&mut *lock).await.unwrap();
        let started = Instant::now();
        let (answer, ()) = tokio::join!(env.get(&path), async {
            loop {
                if started.elapsed() >= Duration::from_secs(10) {
                    let sessions = postgres.sessions_on(&mut lock).await;
                    panic!("no read waited on the lock within 10 s: {sessions:?}");
                }
                let asked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FILTER (WHERE pg_cancel_backend(pid)) FROM pg_stat_activity \
                     WHERE datname = $1 AND wait_event_type = 'Lock' AND pid != pg_backend_pid()",
                )
                .bind(&postgres.db.name)
                .fetch_one(&mut *lock)
                .await
                .unwrap();
                if asked > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let took = started.elapsed();
        lock.rollback().await.unwrap();
        println!(
            "{locking}, the waiting read cancelled: {} {} after {took:?}",
            answer.status,
            body(&answer)
        );
        assert_eq!(answer.status, status, "{}", body(&answer));
        assert_eq!(body(&answer)["detail"], detail);
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
    let answer = env.get(&path).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    finish(env, postgres, telemetry).await;
}

/// More checks at once than the pool has connections, all while another transaction holds the
/// scope table's lock: each answers 504, and PostgreSQL itself ends each check's waiting read at
/// the check's deadline. Before the lock goes, nothing of the server's still waits on it, every
/// connection is back in the pool, and a store read that needs no locked table (the definition
/// read, of `observation_definitions` alone) answers.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn more_checks_than_connections_under_a_held_lock_give_every_connection_back() {
    let (env, postgres, telemetry) = stores("reads_pool", Duration::from_secs(3)).await;
    let scope = publish(
        &env.side,
        "verify-pool",
        "production",
        vec![counting("pool.one", 1)],
    )
    .await;
    let definition = env
        .side
        .list_observations(&scope, None, 1, false)
        .await
        .unwrap()
        .observations[0]
        .versions[0]
        .definition_id
        .clone();
    let path = format!("/api/observations/scopes/{scope}/verify");
    let mut lock = postgres.db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.observation_scopes IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let checks = postgres.pool.options().get_max_connections() as usize + 4;
    let started = Instant::now();
    let answers = futures_util::future::join_all((0..checks).map(|_| env.get(&path))).await;
    let statuses: Vec<u16> = answers.iter().map(|answer| answer.status).collect();
    println!(
        "{checks} checks under the lock: {statuses:?} after {:?}",
        started.elapsed()
    );
    for answer in &answers {
        assert_eq!(answer.status, 504, "{}", body(answer));
        assert_eq!(body(answer)["detail"], json!(TIMED_OUT));
    }
    // The lock is still held.
    let mut during = postgres.sessions_on(&mut lock).await;
    let mut idle = postgres.pool.num_idle();
    for _ in 0..50 {
        let waiting = during.iter().any(|(_, wait)| wait == "Lock");
        if !waiting && idle == postgres.pool.size() as usize {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        during = postgres.sessions_on(&mut lock).await;
        idle = postgres.pool.num_idle();
    }
    println!(
        "under the lock once the checks answered: sessions {during:?}; pool {} open, {idle} idle",
        postgres.pool.size()
    );
    assert!(
        during.iter().all(|(_, wait)| wait != "Lock"),
        "a read of the server's still waits on the lock: {during:?}"
    );
    assert_eq!(
        idle,
        postgres.pool.size() as usize,
        "every connection is back in the pool"
    );
    let read = env
        .get(&format!("/api/observations/definitions?id={definition}"))
        .await;
    assert_eq!(read.status, 200, "{}", body(&read));
    assert_eq!(
        body(&read)["definitions"][0]["definitionId"],
        json!(definition)
    );
    lock.rollback().await.unwrap();
    let answer = env.get(&path).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    finish(env, postgres, telemetry).await;
}

// ── Health conditions ──

/// 1,001 distinct health conditions of one scope's processes in the check's hour: the check reads
/// five pages of 200 and says the rest is truncated.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn a_thousand_and_one_health_conditions_read_five_pages() {
    let (env, postgres, telemetry) = stores("reads_health", SERVER_LIMIT).await;
    let seed = ClickHouseSeed {
        telemetry: telemetry.clone(),
    };
    let scope = publish(
        &env.side,
        "verify-health",
        "production",
        vec![counting("health.one", 1)],
    )
    .await;
    let at = Utc::now() - chrono::Duration::minutes(10);
    let rows: Vec<String> = (0..1001)
        .map(|n| {
            log(
                at + chrono::Duration::milliseconds(n),
                "verify-health",
                "production",
                "struct.observations.health",
                &format!(
                    "'struct.observations.stream_id', 's1', 'struct.observations.condition_key', \
                     'queue:{n:04}', 'struct.observations.reason', 'queue_full', \
                     'struct.observations.process_sequence', '{n}'"
                ),
            )
        })
        .collect();
    seed.logs(&rows).await;
    env.reader.reset();
    let before = env.reader.asked().len();
    let answer = env
        .get(&format!("/api/observations/scopes/{scope}/verify"))
        .await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    let page = body(&answer);
    let issues = page["processHealthIssues"].as_array().unwrap();
    // A page of raw rows reads 201 (one more than it shows); the first page may read several
    // widening windows back from now before it has them.
    let health_reads = env.reader.asked()[before..]
        .iter()
        .filter(|read| {
            read.sql.contains("LIMIT 201")
                && read
                    .parameters
                    .iter()
                    .any(|(_, value)| value.contains("struct.observations.health"))
        })
        .count();
    let keys: std::collections::BTreeSet<&str> = issues
        .iter()
        .map(|issue| issue["conditionKey"].as_str().unwrap())
        .collect();
    println!(
        "{} conditions read in {health_reads} health reads, healthTruncated {}, the first {:?}, \
         the last {:?}",
        issues.len(),
        page["healthTruncated"],
        keys.iter().next(),
        keys.iter().next_back()
    );
    // 1,000 of the 1,001 conditions, and more said to be there: five pages of 200, no sixth.
    assert_eq!(page["healthTruncated"], true);
    assert_eq!(issues.len(), 1000);
    assert_eq!(keys.len(), 1000);
    finish(env, postgres, telemetry).await;
}

// ── Typed Observation records ──

/// The Observations of the typed scenario: one capturing an event, one a span its return updates.
fn typed_observations() -> Vec<Value> {
    vec![
        json!({"id": "orders.placed", "description": "Records each order placed", "versions": [{"definition": {
            "target": {"module": "acme.orders", "symbol": "place"}, "at": {"event": "return"},
            "capture": {"total": {"read": "result['total']", "type": "int"}},
            "emit": {"event": {"name": "orders.placed", "attributes": {"orders.total": {"field": "total"}}}}}}]}),
        json!({"id": "orders.charge", "description": "Traces each charge", "versions": [{"definition": {
            "target": {"module": "acme.orders", "symbol": "charge"},
            "start": {"at": {"event": "enter"}, "capture": {"amount": {"read": "args['amount']", "type": "int"}}},
            "end": {"events": ["return", "unwind"]},
            "emit": {"span": {"name": "orders.charge", "kind": "internal", "parent": "current",
                              "attributes": {"orders.amount": {"field": "amount"}}}},
            "on": [{"at": {"event": "return"}, "capture": {"total": {"read": "result['total']", "type": "int"}},
                    "emit": {"span_update": {"target": "observation",
                                             "attributes": {"orders.total": {"field": "total"}}}}}]}}]}),
    ]
}

/// One typed event: the encoding, binding, resource and service it is written with, and when.
fn typed_event(
    encoding: u64,
    binding: u64,
    resource: u64,
    service: &str,
    at: DateTime<Utc>,
    position: u16,
) -> String {
    format!(
        "('{service}', {encoding}, {binding}, {resource}, fromUnixTimestamp64Micro({}, 'UTC'), \
         unhex('00000000000000000000000000000000'), unhex('0000000000000000'), 0, \
         unhex('0000000000000000'), unhex('00112233445566778899aabbccddeeff'), {position}, 0, 42)",
        micros(at)
    )
}

/// One contribution of a typed span.
#[allow(clippy::too_many_arguments)]
fn typed_contribution(
    encoding: u64,
    binding: u64,
    resource: u64,
    contribution: u8,
    contributions: u16,
    at: DateTime<Utc>,
    span_id: &str,
    completion: &str,
) -> String {
    format!(
        "('typed-shop', {encoding}, {binding}, {resource}, {contribution}, {contributions}, \
         fromUnixTimestamp64Micro({}, 'UTC'), 2500000, unhex('5bf92f3577b34da6a3ce929d0e0e4736'), \
         unhex('{span_id}'), unhex('0000000000000000'), 1, 'Unset', '', '{completion}', \
         '{completion}', 0, 7)",
        micros(at)
    )
}

fn row_of<'a>(page: &'a Value, id: &str) -> &'a Value {
    page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["observationId"] == id)
        .unwrap_or_else(|| panic!("no row of {id} in {page}"))
}

fn item_of<'a>(page: &'a Value, id: &str) -> &'a Value {
    page["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["observationId"] == id)
        .unwrap_or_else(|| panic!("no item of {id} in {page}"))
}

fn time_of(value: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc)
}

/// The encodings a built publication stored for an Observation, by the definition its versions
/// name.
fn encodings_of<'a>(
    encodings: &'a [ObservationEncoding],
    definitions: &BTreeMap<String, String>,
    id: &str,
) -> Vec<&'a ObservationEncoding> {
    encodings
        .iter()
        .filter(|encoding| definitions.get(&encoding.definition_id).map(String::as_str) == Some(id))
        .collect()
}

/// Typed records written for the encodings a built publication stored, with their binding and
/// resource rows, beside today's records naming the same Observations: in the scope's
/// environment and another, another service, in the check's hour, in the list's day and before
/// it, spans complete and not, and spans of one and of two contributions. The list (each row, and
/// delivering only) and the verification count every typed record once with today's; a span of
/// two contributions is one span, an incomplete one none, and nothing outside the scope or the
/// window counts. A publication while the list's delivery read or the check's capture read runs
/// makes it read again with the new encodings, to the same answer.
#[tokio::test]
#[ignore = "needs PostgreSQL and ClickHouse"]
async fn typed_records_count_beside_todays_in_the_list_and_the_verification() {
    let (env, postgres, telemetry) = stores("reads_typed", SERVER_LIMIT).await;
    let seed = ClickHouseSeed {
        telemetry: telemetry.clone(),
    };
    let database = telemetry.database.clone();
    let scope = publish(&env.side, "typed-shop", "production", typed_observations()).await;
    env.build().await;
    let catalog = env.side.encodings().catalog().await.unwrap();
    let page = env
        .side
        .list_observations(&scope, None, 500, false)
        .await
        .unwrap();
    let definitions: BTreeMap<String, String> = page
        .observations
        .iter()
        .flat_map(|o| {
            o.versions
                .iter()
                .map(|v| (v.definition_id.clone(), o.observation_id.clone()))
        })
        .collect();
    let events: Vec<ObservationEncoding> = catalog.of(Signal::Logs).into_iter().cloned().collect();
    let spans: Vec<ObservationEncoding> = catalog.of(Signal::Traces).into_iter().cloned().collect();
    let placed = encodings_of(&events, &definitions, "orders.placed");
    let charge = encodings_of(&spans, &definitions, "orders.charge");
    println!(
        "encoding version {}: orders.placed's events {:?}, orders.charge's spans {:?}",
        catalog.version,
        placed
            .iter()
            .map(|e| (
                e.number,
                e.event_name.clone(),
                e.fields.iter().map(|f| f.slot.clone()).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        charge
            .iter()
            .map(|e| (
                e.number,
                e.span_kind.clone(),
                e.fields.iter().map(|f| f.slot.clone()).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(placed.len(), 1, "one event encoding");
    let event = placed[0].number;
    let starter = charge
        .iter()
        .find(|e| !e.span_kind.is_empty())
        .expect("the span's creator")
        .number;
    let update = charge
        .iter()
        .find(|e| e.span_kind.is_empty())
        .expect("the span's update")
        .number;
    for encoding in placed.iter().chain(&charge) {
        assert!(
            encoding.fields.iter().all(|f| f.slot == "Int1"),
            "one int field, in Int1: {:?}",
            encoding.fields
        );
    }

    // The catalog rows the Observation writer writes beside the records. Times to the microsecond,
    // as the records hold them.
    let today = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    telemetry
        .run(&format!(
            "INSERT INTO {database}.observation_bindings (BindingId, EncodingId, ObservationId, \
             Owner, PublicationRevision, CodeFunctionName, CodeFilePath, CodeLineNumber, LastSeen) \
             VALUES (11, {event}, 'orders.placed', '', 1, 'acme.orders.place', NULL, NULL, now()), \
             (12, {starter}, 'orders.charge', '', 1, 'acme.orders.charge', NULL, NULL, now()), \
             (13, {update}, 'orders.charge', '', 1, 'acme.orders.charge', NULL, NULL, now())"
        ))
        .await;
    telemetry
        .run(&format!(
            "INSERT INTO {database}.observation_resources (ResourceId, ResourceSchemaUrl, \
             ResourceAttributes, ScopeName, ScopeVersion, ScopeSchemaUrl, ScopeAttributes, \
             LastSeen) VALUES \
             (21, '', map('service.name', 'typed-shop', 'deployment.environment.name', 'production'), 'struct.capture', '', '', map(), now()), \
             (22, '', map('service.name', 'typed-shop', 'deployment.environment.name', 'staging'), 'struct.capture', '', '', map(), now()), \
             (23, '', map('service.name', 'other-shop', 'deployment.environment.name', 'production'), 'struct.capture', '', '', map(), now())"
        ))
        .await;
    for encoding in placed.iter().chain(&charge) {
        telemetry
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

    let ago = |minutes: i64| today - chrono::Duration::minutes(minutes);
    // orders.placed: typed events and today's log records.
    telemetry
        .run(&format!(
            "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
             ResourceId, Timestamp, TraceId, SpanId, TraceFlags, EnclosingSpanId, BatchSeed, \
             Position, StatePack, Int1) VALUES {}",
            [
                typed_event(event, 11, 21, "typed-shop", ago(10), 0), // the hour: counted
                typed_event(event, 11, 21, "typed-shop", ago(20), 1), // the hour: counted
                typed_event(event, 11, 21, "typed-shop", ago(120), 2), // the day only
                typed_event(event, 11, 21, "typed-shop", ago(30 * 60), 3), // before the day
                typed_event(event, 11, 22, "typed-shop", ago(15), 4), // staging
                typed_event(event, 11, 23, "other-shop", ago(15), 5), // another service
            ]
            .join(", ")
        ))
        .await;
    let placed_refs = format!("'struct.capture.refs', '{}'", refs(&["orders.placed"]));
    seed.logs(&[
        log(
            ago(5),
            "typed-shop",
            "production",
            "orders.placed",
            &placed_refs,
        ),
        log(
            ago(25 * 60),
            "typed-shop",
            "production",
            "orders.placed",
            &placed_refs,
        ),
    ])
    .await;
    // orders.charge: typed spans of one and two contributions, and today's spans.
    telemetry
        .run(&format!(
            "INSERT INTO {database}.observation_spans (ServiceName, EncodingId, BindingId, \
             ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, \
             ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
             ContributionCompletion, StatePack, Int1) VALUES {}",
            [
                // Two contributions, complete, in the hour: one span.
                typed_contribution(
                    starter,
                    12,
                    21,
                    0,
                    2,
                    ago(12),
                    "a000000000000001",
                    "complete"
                ),
                typed_contribution(
                    update,
                    13,
                    21,
                    1,
                    2,
                    ago(12),
                    "a000000000000001",
                    "complete"
                ),
                // One contribution (it unwound), complete, in the hour.
                typed_contribution(
                    starter,
                    12,
                    21,
                    0,
                    1,
                    ago(14),
                    "a000000000000002",
                    "complete"
                ),
                // Stopped before its end: no count reads it.
                typed_contribution(
                    starter,
                    12,
                    21,
                    0,
                    2,
                    ago(16),
                    "a000000000000003",
                    "stopped"
                ),
                typed_contribution(update, 13, 21, 1, 2, ago(16), "a000000000000003", "stopped"),
                // Two contributions, complete, in the day only.
                typed_contribution(
                    starter,
                    12,
                    21,
                    0,
                    2,
                    ago(180),
                    "a000000000000004",
                    "complete"
                ),
                typed_contribution(
                    update,
                    13,
                    21,
                    1,
                    2,
                    ago(180),
                    "a000000000000004",
                    "complete"
                ),
                // Staging's.
                typed_contribution(
                    starter,
                    12,
                    22,
                    0,
                    2,
                    ago(13),
                    "a000000000000005",
                    "complete"
                ),
                typed_contribution(
                    update,
                    13,
                    22,
                    1,
                    2,
                    ago(13),
                    "a000000000000005",
                    "complete"
                ),
            ]
            .join(", ")
        ))
        .await;
    seed.spans(&[
        span(
            ago(8),
            "b000000000000001",
            "typed-shop",
            "production",
            &["orders.charge"],
            "complete",
        ),
        span(
            ago(9),
            "b000000000000002",
            "typed-shop",
            "production",
            &["orders.charge"],
            "incomplete",
        ),
    ])
    .await;

    // The list: each Observation's day, typed and today's together.
    let list = "/api/observations?service=typed-shop";
    let answer = env.get(list).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    let listed = body(&answer);
    println!("the list: {listed}");
    let row = row_of(&listed, "orders.placed");
    assert_eq!(row["status"], "delivering");
    assert_eq!(row["volume24h"], json!({"events": 4, "spans": 0}));
    assert_eq!(time_of(&row["lastEventAt"]), ago(5));
    let row = row_of(&listed, "orders.charge");
    assert_eq!(row["status"], "delivering");
    assert_eq!(row["volume24h"], json!({"events": 0, "spans": 4}));
    assert_eq!(time_of(&row["lastEventAt"]), ago(8));
    let delivering = body(&env.get(&format!("{list}&status=delivering")).await);
    let ids: Vec<&str> = delivering["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["observationId"].as_str().unwrap())
        .collect::<Vec<_>>()
        .into_iter()
        .collect();
    println!("delivering only: {ids:?}");
    assert_eq!(ids, vec!["orders.charge", "orders.placed"]);

    // The verification: the hour before now.
    let verify = format!("/api/observations/scopes/{scope}/verify");
    let answer = env.get(&verify).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    let checked = body(&answer);
    println!("the verification: {}", checked["observations"]);
    let item = item_of(&checked, "orders.placed");
    assert_eq!(item["status"], "delivering");
    assert_eq!(
        (item["logCount"].clone(), item["traceCount"].clone()),
        (json!(3), json!(0))
    );
    assert_eq!(time_of(&item["lastSeenAt"]), ago(5));
    let item = item_of(&checked, "orders.charge");
    assert_eq!(item["status"], "delivering");
    assert_eq!(
        (item["logCount"].clone(), item["traceCount"].clone()),
        (json!(0), json!(3))
    );
    assert_eq!(time_of(&item["lastSeenAt"]), ago(8));

    // A publication while the list's delivery read runs: read again with its encodings.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.reader.reset();
    env.reader.when(
        is_delivery,
        Action::Gate {
            entered: entered.clone(),
            release: release.clone(),
        },
        Some(1),
    );
    let before = env.reader.asked().len();
    let routes = router(InstallationKeys::new(env.app.clone()), env.limits.clone());
    let request = tokio::spawn(async move {
        get(
            &routes,
            "/api/observations?service=typed-shop",
            &format!("Bearer {ADMIN_KEY}"),
        )
        .await
    });
    entered.notified().await;
    let version = catalog.version;
    publish(
        &env.side,
        "typed-shop",
        "production",
        vec![json!({"id": "orders.extra", "description": "Records each order", "versions": [{"definition": {
            "target": {"module": "acme.orders", "symbol": "extra"}, "at": {"event": "return"},
            "capture": {"total": {"read": "result['total']", "type": "int"}},
            "emit": {"event": {"name": "orders.extra", "attributes": {"orders.total": {"field": "total"}}}}}}]})],
    )
    .await;
    env.build().await;
    let newer = env.side.encodings().catalog().await.unwrap();
    assert!(newer.version > version);
    release.notify_one();
    let answer = request.await.unwrap().unwrap();
    let reads: Vec<_> = env.reader.asked()[before..]
        .iter()
        .filter(|read| is_delivery(read))
        .cloned()
        .collect();
    let again = body(&answer);
    println!(
        "a publication during the delivery read: {} delivery reads, the second {} the first; \
         encoding version {version} then {}",
        reads.len(),
        if reads.len() == 2 && reads[0].sql != reads[1].sql {
            "unlike"
        } else {
            "like"
        },
        newer.version
    );
    assert_eq!(reads.len(), 2, "read again at the new version");
    assert_ne!(reads[0].sql, reads[1].sql, "with the new encodings");
    assert_eq!(again["rows"], listed["rows"]);

    // A publication while the check's capture read runs: the check reads it again.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.reader.reset();
    env.reader.when(
        naming("orders.placed"),
        Action::Gate {
            entered: entered.clone(),
            release: release.clone(),
        },
        Some(1),
    );
    let before = env.reader.asked().len();
    let routes = router(InstallationKeys::new(env.app.clone()), env.limits.clone());
    let path = verify.clone();
    let request =
        tokio::spawn(async move { get(&routes, &path, &format!("Bearer {ADMIN_KEY}")).await });
    entered.notified().await;
    publish(
        &env.side,
        "typed-shop",
        "production",
        vec![json!({"id": "orders.more", "description": "Records each order", "versions": [{"definition": {
            "target": {"module": "acme.orders", "symbol": "more"}, "at": {"event": "return"},
            "capture": {"total": {"read": "result['total']", "type": "int"}},
            "emit": {"event": {"name": "orders.more", "attributes": {"orders.total": {"field": "total"}}}}}}]})],
    )
    .await;
    env.build().await;
    release.notify_one();
    let answer = request.await.unwrap().unwrap();
    let reread = env.reader.asked()[before..]
        .iter()
        .filter(|read| naming("orders.placed")(read))
        .count();
    let rechecked = body(&answer);
    println!(
        "a publication during the capture read: {} {} reads naming orders.placed",
        answer.status, reread
    );
    assert_eq!(answer.status, 200, "{rechecked}");
    for id in ["orders.placed", "orders.charge"] {
        let (now, then) = (item_of(&rechecked, id), item_of(&checked, id));
        for field in ["status", "logCount", "traceCount", "lastSeenAt"] {
            assert_eq!(now[field], then[field], "{id} {field}");
        }
    }
    assert!(
        reread > 4,
        "the capture read of orders.placed ran again: {reread} reads"
    );
    finish(env, postgres, telemetry).await;
}
