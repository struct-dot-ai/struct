//! The evaluator end to end, on a real PostgreSQL and ClickHouse: a monitor whose past points breach
//! and then clear is caught up, pages and then sends its all-clear to an HTTPS webhook receiver, and
//! the tables hold one firing, its two alerts delivered once each, and the ledger rows the checks read.
//! An all-clear the API queued, when a person resolved a paged firing, is sent once, signed. Neither
//! run can omit the installed startup and clean shutdown lines. Run with
//! the old readiness setting, the evaluator opens no port, and starts while another listener holds
//! the one it names.
//!
//! Ignored by default. It needs a PostgreSQL 16 whose role may create databases (directly, or through
//! PgBouncer in transaction mode), and a ClickHouse whose login may create databases; each test makes
//! a database of its own in each:
//!
//! ```text
//! STRUCT_EVALUATOR_TEST_POSTGRES_URL=postgresql://user:password@127.0.0.1:5432/postgres \
//! STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL=http://127.0.0.1:8123 \
//! STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER=default STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-evaluator --test end_to_end -- --ignored
//! ```
//!
//! `scripts/proof.sh up` starts both on private containers.

#[allow(dead_code)]
#[path = "../examples/receiver.rs"]
mod receiver;

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use struct_api::store::monitoring::{FiringResolved, MonitorStore};
use struct_monitor_evaluator::event::Event;

/// Everything the tests' processes log, as a self-hoster's terminal shows it (targets included).
fn logs() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let _ = tracing_subscriber::fmt()
            .with_env_filter("info")
            .with_ansi(false)
            .with_writer(move || Sink(sink.clone()))
            .try_init();
        logs
    })
}

struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn lifecycle_logged(text: &str) -> bool {
    let mut lines = text.lines();
    lines.any(|line| {
        line.split_whitespace()
            .any(|field| field == "struct_evaluator.started")
            && line.split_whitespace().any(|field| field == "name=e2e")
            && line
                .split_whitespace()
                .any(|field| field == "schema=struct")
    }) && lines.any(|line| line.ends_with(" monitor_evaluator.stopped replica=e2e"))
}

fn assert_installed_logs(since: usize) {
    let capture = logs().lock().unwrap();
    let text = String::from_utf8_lossy(&capture);
    assert!(!text.is_empty(), "nothing was logged");
    assert!(
        lifecycle_logged(&String::from_utf8_lossy(&capture[since..])),
        "expected evaluator startup and shutdown"
    );
}

#[test]
fn lifecycle_lines_name_this_process_and_schema_in_order() {
    let start = "INFO struct_evaluator.started name=e2e schema=struct checks=4";
    let end = "INFO monitor_evaluator.stopped replica=e2e";
    let capture = Arc::new(Mutex::new(Vec::new()));
    let sink = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_ansi(false)
        .with_writer(move || Sink(sink.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(name = %"e2e", schema = %"struct", checks = 4, "struct_evaluator.started");
        tracing::info!("monitor_evaluator.stopped replica={}", "e2e");
    });
    let run = String::from_utf8(capture.lock().unwrap().clone()).unwrap();
    assert!(lifecycle_logged(&run));
    assert!(!lifecycle_logged(""));
    assert!(!lifecycle_logged(start));
    assert!(!lifecycle_logged(end));
    assert!(!lifecycle_logged(&format!("{end}\n{start}")));
    assert!(!lifecycle_logged(
        &run.replace("schema=struct", "schema=struct2")
    ));
    assert!(!lifecycle_logged(&run.replace("name=e2e", "name=e2e2")));
    assert!(!lifecycle_logged(
        &run.replace("replica=e2e", "replica=e2e2")
    ));
    assert!(!lifecycle_logged(&run.replace(
        "struct_evaluator.started",
        "struct_evaluator.started_wrong"
    )));
    assert!(!lifecycle_logged(&run.replace(
        "monitor_evaluator.stopped",
        "other_monitor_evaluator.stopped"
    )));
}

/// Each statement of this suite's own as sqlx's unnamed prepared statement, as the evaluator's are: a
/// named one would stay on a server connection that PgBouncer in transaction mode gives another client
/// next ("prepared statement sqlx_s_1 already exists"), and the suite runs through PgBouncer too.
fn unnamed(sql: &str) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn unnamed_as<'q, T>(
    sql: &'q str,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, T, sqlx::postgres::PgArguments>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    sqlx::query_as(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn unnamed_scalar<'q, T>(
    sql: &'q str,
) -> sqlx::query::QueryScalar<'q, sqlx::Postgres, T, sqlx::postgres::PgArguments>
where
    (T,): for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set: see this file's header"))
}

/// A database name of this run's own.
fn name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("evaluator_e2e_{}_{nanos}", std::process::id())
}

async fn postgres(database: &str) -> (String, PgPool) {
    let admin_url = var("STRUCT_EVALUATOR_TEST_POSTGRES_URL");
    // Through PgBouncer in transaction mode as well as directly: no startup parameter it refuses.
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(struct_store::connect_options(&admin_url).unwrap())
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(database);
    let url = url.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(struct_store::connect_options(&url).unwrap())
        .await
        .unwrap();
    let schema = struct_store::Schema::new("struct").unwrap();
    struct_store::migrate(&pool, &schema, &struct_store::MigrateOptions::default())
        .await
        .unwrap();
    (url, pool)
}

async fn clickhouse(database: &str) -> struct_telemetry::ClickHouse {
    let (url, user, password) = (
        var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL"),
        var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER"),
        var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD"),
    );
    let runner = struct_telemetry::Runner::new(struct_telemetry::Config::new(
        &url, &user, &password, database,
    ))
    .unwrap();
    runner.migrate().await.unwrap();
    struct_telemetry::ClickHouse::new(struct_telemetry::Connection {
        endpoint: url,
        user,
        password,
        timeout: Duration::from_secs(30),
    })
    .unwrap()
}

/// What the receiver has got, by the webhook's `status`: `firing` and `resolved`.
fn received(dir: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_monitor_pages_and_clears_through_a_signed_webhook() {
    let since = logs().lock().unwrap().len();
    let database = name();
    let (url, pool) = postgres(&database).await;
    let clickhouse = clickhouse(&database).await;
    let dir = std::env::temp_dir().join(&database);
    let (port, _server) = receiver::listen(0, dir.clone()).await.unwrap();
    // A monitor due eight minutes ago, every minute, on more than 10 failed checkout spans a minute;
    // 20 such spans a minute from seven to four minutes ago. Its points breach from six minutes ago
    // to four, and clear at three: all of them past the watermark, so they are caught up at once.
    unnamed(&format!(
        "INSERT INTO struct.monitors (id, name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, delivery_configs, \
         evaluation_revision) VALUES ('m_e2e', 'Checkout errors', 'critical', 'condition', \
         '{{\"condition\": {{\"version\": \"struct-condition/1\", \"kind\": \"monitor\", \"window\": \"1m\", \
         \"cadence\": \"1m\", \"queries\": [{{\"name\": \"A\", \"signal\": \"traces\", \"aggregation\": \"count()\", \
         \"filter\": \"service.name = ''checkout'' AND status = ''error''\"}}], \
         \"detect\": {{\"kind\": \"threshold\", \"on\": \"A\", \"op\": \">\", \"value\": 10}}}}, \"preset\": null}}', \
         60, 60, '{{\"comparator\": \"gt\", \"value\": 10}}', date_trunc('minute', now()) - interval '8 minutes', \
         '[{{\"type\": \"webhook\", \"config\": {{\"url\": \"https://127.0.0.1:{port}/hook\", \"hmac_secret\": \"proof-secret\"}}}}]', \
         gen_random_uuid())"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let start: chrono::DateTime<chrono::Utc> =
        unnamed("SELECT date_trunc('minute', now()) - interval '7 minutes'")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get(0);
    clickhouse
        .execute(
            &format!(
                "INSERT INTO {database}.otel_traces (Timestamp, TraceId, SpanId, SpanName, ServiceName, StatusCode) \
                 SELECT toDateTime64('{}', 9, 'UTC') + toIntervalSecond(number * 3), hex(rand64()), hex(rand64()), \
                 'POST /checkout', 'checkout', 'Error' FROM numbers(60)",
                start.format("%Y-%m-%d %H:%M:%S")
            ),
            &[],
        )
        .await
        .unwrap();
    let stop = Arc::new(Event::new());
    let running = tokio::spawn(struct_evaluator::run_until(
        settings(&url, &database, &dir),
        stop.clone(),
    ));
    let began = Instant::now();
    loop {
        let statuses: Vec<String> = received(&dir)
            .iter()
            .filter(|entry| entry["outcome"] == "200")
            .filter_map(|entry| entry["body"]["status"].as_str().map(str::to_string))
            .collect();
        if statuses.iter().any(|status| status == "resolved") {
            assert_eq!(statuses, vec!["firing", "resolved"], "{:?}", received(&dir));
            break;
        }
        assert!(
            began.elapsed() < Duration::from_secs(120),
            "no all-clear within two minutes: {:?}",
            received(&dir)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Every request was signed with the receiver's secret.
    assert!(received(&dir)
        .iter()
        .all(|entry| entry["signature_ok"] == true));
    stop.set();
    assert_eq!(running.await.unwrap(), 0);
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            unnamed(sql)
                .fetch_one(&pool)
                .await
                .unwrap()
                .get::<i64, _>(0)
        }
    };
    assert_eq!(
        count("SELECT count(*) FROM struct.monitor_firings WHERE state = 'resolved'").await,
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM struct.monitor_delivery WHERE status = 'delivered' AND attempts = 1").await,
        2
    );
    assert_eq!(
        count("SELECT count(*) FROM struct.monitor_notifications").await,
        2
    );
    assert_installed_logs(since);
}

/// The settings of an evaluator on `url`'s database and `database`'s ClickHouse, trusting the
/// receiver in `dir`.
fn settings(url: &str, database: &str, dir: &std::path::Path) -> struct_evaluator::Settings {
    settings_with(url, database, dir, &[])
}

/// [`settings`], with `extra` set besides (or in place of) its own.
fn settings_with(
    url: &str,
    database: &str,
    dir: &std::path::Path,
    extra: &[(&str, &str)],
) -> struct_evaluator::Settings {
    struct_evaluator::Settings::from_vars(|name| {
        if let Some((_, value)) = extra.iter().find(|(key, _)| *key == name) {
            return Some((*value).to_string());
        }
        Some(match name {
            "STRUCT_POSTGRES_URL" => url.to_string(),
            "STRUCT_CLICKHOUSE_URL" => var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL"),
            "STRUCT_CLICKHOUSE_USER" => var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER"),
            "STRUCT_CLICKHOUSE_PASSWORD" => var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD"),
            "STRUCT_CLICKHOUSE_DATABASE" => database.to_string(),
            "STRUCT_EVALUATOR_NAME" => "e2e".into(),
            "STRUCT_EVALUATOR_DRAIN_SECONDS" => "5".into(),
            "STRUCT_WEBHOOK_CA_FILE" => dir.join("ca.pem").display().to_string(),
            "STRUCT_WEBHOOK_ALLOWED_NETWORKS" => "127.0.0.0/8".into(),
            _ => return None,
        })
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn an_all_clear_the_api_queued_is_sent_once_and_signed() {
    let since = logs().lock().unwrap().len();
    let database = name();
    let (url, pool) = postgres(&database).await;
    let _clickhouse = clickhouse(&database).await;
    let dir = std::env::temp_dir().join(&database);
    let (port, _server) = receiver::listen(0, dir.clone()).await.unwrap();
    let hook = format!("https://127.0.0.1:{port}/hook");
    // A monitor not due for a day (so no check of it runs here), whose firing paged its webhook: the
    // page's row delivered and the receiver in the ledger, as the evaluator leaves them.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO struct.monitors (id, name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, delivery_configs, \
         evaluation_revision, current_state) VALUES ('m_api', 'Checkout errors', 'critical', 'condition', \
         '{{\"condition\": {{\"version\": \"struct-condition/1\", \"kind\": \"monitor\", \"window\": \"1m\", \
         \"cadence\": \"1m\", \"queries\": [{{\"name\": \"A\", \"signal\": \"traces\", \"aggregation\": \"count()\", \
         \"filter\": \"service.name = ''checkout'' AND status = ''error''\"}}], \
         \"detect\": {{\"kind\": \"threshold\", \"on\": \"A\", \"op\": \">\", \"value\": 10}}}}, \"preset\": null}}', \
         60, 60, '{{\"comparator\": \"gt\", \"value\": 10}}', now() + interval '1 day', \
         '[{{\"type\": \"webhook\", \"config\": {{\"url\": \"{hook}\", \"hmac_secret\": \"proof-secret\"}}}}]', \
         gen_random_uuid(), 'firing'); \
         INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, query_value, fingerprint) \
         VALUES ('f_api', 'm_api', 'firing', now() - interval '10 minutes', 25, 'fp_api'); \
         INSERT INTO struct.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
         next_attempt_at, finished_at) VALUES ('d_page', 'm_api', 'f_api', 'DISPATCH_FIRING', 'delivered', 1, \
         now() - interval '10 minutes', now() - interval '10 minutes'); \
         INSERT INTO struct.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
         receiver_key, sent_at) VALUES ('n_page', 'm_api', 'f_api', 'fp_api', 'webhook', '{}:firing', \
         now() - interval '10 minutes')",
        struct_evaluator::delivery::webhook_key(&hook)
    )))
    .execute(&pool)
    .await
    .unwrap();
    let stop = Arc::new(Event::new());
    let running = tokio::spawn(struct_evaluator::run_until(
        settings(&url, &database, &dir),
        stop.clone(),
    ));
    // A person resolves the firing through the API's store: it closes, and its all-clear is queued
    // in the same transaction for the evaluator to send.
    let store = struct_store::PgMonitorStore::new(
        pool.clone(),
        struct_store::Schema::new("struct").unwrap(),
    );
    let now = chrono::Utc::now();
    let resolved = store
        .resolve_firing(
            "m_api",
            "f_api",
            serde_json::json!({"resolved_reason": "manual", "resolved_by": "admin", "resolved_at": now.to_rfc3339()}),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(resolved, FiringResolved::Resolved(_)));
    let queued: (String, String) = unnamed_as(
        "SELECT action, status FROM struct.monitor_delivery WHERE firing_id = 'f_api' AND id <> 'd_page'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        queued,
        ("DISPATCH_RESOLVED".to_string(), "pending".to_string())
    );
    // The queue's backstop poll finds the row (every 30 s) and sends it.
    let began = Instant::now();
    let all_clears = || {
        received(&dir)
            .into_iter()
            .filter(|entry| entry["body"]["status"] == "resolved")
            .collect::<Vec<_>>()
    };
    while all_clears().is_empty() {
        assert!(
            began.elapsed() < Duration::from_secs(90),
            "no all-clear within 90 s: {:?}",
            received(&dir)
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Another poll's time passes: nothing more arrives.
    tokio::time::sleep(Duration::from_secs(35)).await;
    let sent = all_clears();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["outcome"], "200");
    assert_eq!(sent[0]["signature_ok"], true);
    assert_eq!(received(&dir).len(), 1, "{:?}", received(&dir));
    stop.set();
    assert_eq!(running.await.unwrap(), 0);
    let row: (String, i32) = unnamed_as(
        "SELECT status, attempts FROM struct.monitor_delivery WHERE firing_id = 'f_api' AND id <> 'd_page'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("delivered".to_string(), 1));
    let ledger: Vec<String> = unnamed_scalar(
        "SELECT receiver_key FROM struct.monitor_notifications WHERE firing_id = 'f_api' ORDER BY receiver_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let key = struct_evaluator::delivery::webhook_key(&hook);
    assert_eq!(
        ledger,
        vec![format!("{key}:firing"), format!("{key}:resolved")]
    );
    assert_installed_logs(since);
}

/// The evaluator run on its own opens no readiness port, whatever `STRUCT_EVALUATOR_READINESS_PORT`
/// says (the server's `/readyz` reports on the checks): with the old setting naming a free port,
/// and then a port another listener holds, it gets ready, nothing of its own listens on the port,
/// the held port stays its holder's, and a stop ends the evaluator with 0.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn no_readiness_port_is_opened_or_needed() {
    logs();
    let database = name();
    let (url, _pool) = postgres(&database).await;
    let _clickhouse = clickhouse(&database).await;
    let dir = std::env::temp_dir().join(&database);
    // The receiver writes the certificate authority the settings name.
    let (_port, _server) = receiver::listen(0, dir.clone()).await.unwrap();
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let held_port = held.local_addr().unwrap().port();
    for (replica, port) in [("readiness-free", free), ("readiness-held", held_port)] {
        let port = port.to_string();
        let settings = settings_with(
            &url,
            &database,
            &dir,
            &[
                ("STRUCT_EVALUATOR_NAME", replica),
                ("STRUCT_EVALUATOR_READINESS_PORT", &port),
            ],
        );
        let stop = Arc::new(Event::new());
        let running = tokio::spawn(struct_evaluator::run_until(settings, stop.clone()));
        let ready = format!("Monitor evaluator ready: replica={replica}");
        let began = Instant::now();
        while !String::from_utf8_lossy(&logs().lock().unwrap()).contains(&ready) {
            assert!(
                !running.is_finished(),
                "{replica} ended before it was ready"
            );
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "{replica} was not ready within a minute"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if replica == "readiness-free" {
            assert!(
                std::net::TcpStream::connect(("127.0.0.1", free)).is_err(),
                "something listens on {free}"
            );
        } else {
            // The connection reaches the listener the test holds.
            let _client = std::net::TcpStream::connect(("127.0.0.1", held_port)).unwrap();
            held.accept().unwrap();
        }
        stop.set();
        assert_eq!(running.await.unwrap(), 0, "{replica}");
    }
}
