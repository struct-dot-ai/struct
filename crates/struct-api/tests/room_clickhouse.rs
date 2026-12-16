//! A read someone waits on waits for room at its login's query cap, against a real ClickHouse. Not
//! run by default: each test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test room_clickhouse -- --ignored --test-threads 1 --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs, whose login may make logins. Each test
//! migrates a database of its own with struct-telemetry's runner and makes a login whose settings
//! let it run two queries at once (`max_concurrent_queries_for_user`). Two slow reads of that login
//! hold both, and the query route is asked through a reader signed in as it: ClickHouse refuses the
//! route's read at the login's cap (`TOO_MANY_SIMULTANEOUS_QUERIES`, "for user"), and the reader
//! sends it again until room comes or its wait is over. Describe's reads wait only the 5 seconds
//! its 35 leave after a whole query, and the services list's reads have 30 seconds in all, which end
//! a longer wait first. The login and the database are dropped at the end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case};
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::{ClickHouse, Config, Connection, Runner};

const DATABASE: &str = "struct_api_live_room";
/// The capped login: its name and password.
const LOGIN: (&str, &str) = ("room_reader", "room");
/// The queries it may run at once.
const CAP: usize = 2;

fn connection(login: Option<(&str, &str)>) -> Connection {
    let (user, password) = match login {
        Some((user, password)) => (user.to_owned(), password.to_owned()),
        None => (
            std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
            std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        ),
    };
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user,
        password,
        timeout: Duration::from_secs(120),
    }
}

/// The database at the schema's head, and the capped login, which reads it.
async fn fresh() -> ClickHouse {
    let admin = ClickHouse::new(connection(None)).unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
    Runner::new(Config {
        connection: connection(None),
        database: DATABASE.into(),
        lock: Default::default(),
    })
    .unwrap()
    .migrate()
    .await
    .unwrap();
    let (user, password) = LOGIN;
    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!(
            "CREATE USER {user} IDENTIFIED WITH plaintext_password BY '{password}' \
             SETTINGS max_concurrent_queries_for_user = {CAP}"
        ),
        format!("GRANT SELECT ON {DATABASE}.* TO {user}"),
        format!("GRANT SELECT ON system.view_refreshes TO {user}"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    admin
}

async fn finish(admin: &ClickHouse) {
    if std::env::var("STRUCT_API_TEST_KEEP").is_ok() {
        return;
    }
    let (user, _) = LOGIN;
    admin
        .execute(&format!("DROP USER IF EXISTS {user}"), &[])
        .await
        .unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}

/// The capped login's reads, waiting up to `room_wait` for room at its cap.
fn reader(room_wait: Duration) -> Telemetry {
    let client = ClickHouse::new(connection(Some(LOGIN))).unwrap();
    Telemetry::new(Arc::new(
        ClickHouseTelemetry::new(client, DATABASE).with_room_wait(room_wait),
    ))
}

/// [`CAP`] reads of the capped login that run about `seconds` each, holding every query it may run.
/// Waits until ClickHouse runs them all.
async fn hold(admin: &ClickHouse, seconds: u64) -> tokio::task::JoinHandle<()> {
    let client = ClickHouse::new(connection(Some(LOGIN))).unwrap();
    // Half a second a row, one row a block: ClickHouse sleeps at most 3 seconds a block.
    let sql = format!(
        "SELECT sleepEachRow(0.5) FROM numbers({}) SETTINGS max_block_size = 1",
        seconds * 2
    );
    let holds: Vec<_> = (0..CAP)
        .map(|_| {
            let (client, sql) = (client.clone(), sql.clone());
            tokio::spawn(async move { client.text(&sql, &[]).await.map(|_| ()) })
        })
        .collect();
    let (user, _) = LOGIN;
    #[derive(serde::Deserialize)]
    struct Running {
        running: u64,
    }
    for _ in 0..200 {
        let running: Vec<Running> = admin
            .rows(
                &format!(
                    "SELECT count() AS running FROM system.processes WHERE user = '{user}' \
                     AND query LIKE '%sleepEachRow%'"
                ),
                &[],
            )
            .await
            .unwrap();
        if running.first().is_some_and(|r| r.running as usize >= CAP) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::spawn(async move {
        for hold in holds {
            hold.await.unwrap().unwrap();
        }
    })
}

/// How many of the capped login's tries ClickHouse refused at its cap since `since`.
async fn refused_at_cap(admin: &ClickHouse, since: &str) -> u64 {
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    #[derive(serde::Deserialize)]
    struct Count {
        refused: u64,
    }
    let (user, _) = LOGIN;
    let rows: Vec<Count> = admin
        .rows(
            &format!(
                "SELECT count() AS refused FROM system.query_log WHERE user = '{user}' \
                 AND type = 'ExceptionBeforeStart' AND exception_code = 202 \
                 AND event_time_microseconds >= parseDateTime64BestEffort('{since}', 6) \
                 AND query NOT LIKE '%sleepEachRow%'"
            ),
            &[],
        )
        .await
        .unwrap();
    rows.first().map_or(0, |r| r.refused)
}

/// `POST /api/telemetry/query` of a raw logs read: seven columns, a hundred rows of the last hour.
fn raw_logs_query() -> Case {
    serde_json::from_value(json!({
        "name": "raw logs of the last hour",
        "route": "POST /api/telemetry/query",
        "source": "written",
        "keys": [],
        "credential": "admin",
        "stored": {},
        "request": {"method": "POST", "path": "/api/telemetry/query", "json": {"document": {
            "version": "struct-condition/1", "kind": "query", "result": "raw",
            "range": {"last": "1h"},
            "queries": [{"name": "lines", "signal": "logs", "limit": 100, "select": [
                "timestamp", "severity_text", "body", "service.name", "trace_id", "span_id",
                "service.version",
            ]}],
        }}},
        "response": {"status": 200},
        "matchers": {},
    }))
    .unwrap()
}

/// A route asked with `GET`, as the administrator.
fn get(path: &str, query: &str) -> Case {
    serde_json::from_value(json!({
        "name": format!("GET {path}?{query}"),
        "route": format!("GET {path}"),
        "source": "written",
        "keys": [],
        "credential": "admin",
        "stored": {},
        "request": {"method": "GET", "path": path, "query": query},
        "response": {"status": 200},
        "matchers": {},
    }))
    .unwrap()
}

fn now_text() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

#[tokio::test]
#[ignore]
async fn a_query_at_the_login_s_cap_waits_for_room_and_answers() {
    let admin = fresh().await;
    let since = now_text();
    let holding = hold(&admin, 3).await;
    let started = Instant::now();
    let answer = answer_reading(&raw_logs_query(), reader(Duration::from_secs(20)))
        .await
        .unwrap();
    let waited = started.elapsed();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    println!("{} after {waited:?}: {body}", answer.status);
    assert_eq!(answer.status, 200, "{body}");
    assert_eq!(body["error"], Value::Null, "{body}");
    holding.await.unwrap();
    // It waited for the holds to end, and ClickHouse refused its tries at the cap meanwhile.
    assert!(waited >= Duration::from_millis(1500), "{waited:?}");
    assert!(waited < Duration::from_secs(20), "{waited:?}");
    let refused = refused_at_cap(&admin, &since).await;
    println!("ClickHouse refused {refused} tries at the login's cap");
    assert!(refused >= 2, "{refused}");
    finish(&admin).await;
}

#[tokio::test]
#[ignore]
async fn a_query_still_at_the_cap_when_its_wait_ends_is_busy_with_retry_after() {
    let admin = fresh().await;
    let holding = hold(&admin, 5).await;
    let started = Instant::now();
    let answer = answer_reading(&raw_logs_query(), reader(Duration::from_secs(1)))
        .await
        .unwrap();
    let waited = started.elapsed();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    println!("{} after {waited:?}: {body}", answer.status);
    assert_eq!(answer.status, 503, "{body}");
    assert_eq!(answer.headers["retry-after"], "5");
    assert_eq!(body["detail"]["code"], "telemetry_query_busy", "{body}");
    // The wait of a second, not the holds' five.
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    assert!(waited < Duration::from_secs(4), "{waited:?}");
    holding.await.unwrap();
    finish(&admin).await;
}

#[tokio::test]
#[ignore]
async fn a_reader_without_a_wait_is_busy_at_once_as_before() {
    let admin = fresh().await;
    let holding = hold(&admin, 3).await;
    let started = Instant::now();
    let answer = answer_reading(&raw_logs_query(), reader(Duration::ZERO))
        .await
        .unwrap();
    let waited = started.elapsed();
    assert_eq!(answer.status, 503);
    assert!(waited < Duration::from_millis(1500), "{waited:?}");
    holding.await.unwrap();
    finish(&admin).await;
}

#[tokio::test]
#[ignore]
async fn a_describe_at_the_cap_waits_its_five_seconds_for_room() {
    let admin = fresh().await;
    let describe = get("/api/telemetry/describe", "signal=logs");
    // Room within its 5 seconds: it waits for it and answers.
    let holding = hold(&admin, 3).await;
    let started = Instant::now();
    let answer = answer_reading(&describe, reader(Duration::from_secs(20)))
        .await
        .unwrap();
    let waited = started.elapsed();
    holding.await.unwrap();
    println!("describe, room in 3 s: {} after {waited:?}", answer.status);
    assert_eq!(answer.status, 200);
    assert!(waited >= Duration::from_millis(1500), "{waited:?}");
    // No room within them: busy at 5 seconds, not at the setting's 20 nor the route's 35.
    let holding = hold(&admin, 9).await;
    let started = Instant::now();
    let answer = answer_reading(&describe, reader(Duration::from_secs(20)))
        .await
        .unwrap();
    let waited = started.elapsed();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    println!(
        "describe, no room for 9 s: {} after {waited:?}: {body}",
        answer.status
    );
    assert_eq!(answer.status, 503, "{body}");
    assert_eq!(answer.headers["retry-after"], "5");
    assert_eq!(body["detail"]["code"], "telemetry_query_busy", "{body}");
    assert!(waited >= Duration::from_millis(4500), "{waited:?}");
    assert!(waited < Duration::from_secs(8), "{waited:?}");
    holding.await.unwrap();
    finish(&admin).await;
}

#[tokio::test]
#[ignore]
async fn a_services_call_at_the_cap_answers_busy_within_its_reads_budget() {
    let admin = fresh().await;
    let since = now_text();
    let services = get("/api/telemetry/services", "");
    // Both at once while the login stays full for 40 seconds: with the 20-second wait, and with a
    // wait of 60, which the services reads' 30 seconds cut to the same 20: busy then, before the
    // budget runs out.
    let holding = hold(&admin, 40).await;
    let started = Instant::now();
    let timed = |wait: u64| {
        let services = services.clone();
        async move {
            let answer = answer_reading(&services, reader(Duration::from_secs(wait)))
                .await
                .unwrap();
            (answer, started.elapsed())
        }
    };
    let ((default, at_default), (longer, at_longer)) = tokio::join!(timed(20), timed(60));
    holding.await.unwrap();
    let text = |answer: &struct_api::conformance::Answer| {
        String::from_utf8_lossy(&answer.body).to_string()
    };
    println!(
        "services, wait 20: {} after {at_default:?}: {}",
        default.status,
        text(&default)
    );
    println!(
        "services, wait 60: {} after {at_longer:?}: {}",
        longer.status,
        text(&longer)
    );
    println!(
        "ClickHouse refused {} tries at the login's cap",
        refused_at_cap(&admin, &since).await
    );
    for (answer, at) in [(&default, at_default), (&longer, at_longer)] {
        assert_eq!(answer.status, 503, "{}", text(answer));
        assert_eq!(answer.headers["retry-after"], "5");
        assert!(at >= Duration::from_secs(19), "{at:?}");
        assert!(at < Duration::from_secs(25), "{at:?}");
    }
    finish(&admin).await;
}
