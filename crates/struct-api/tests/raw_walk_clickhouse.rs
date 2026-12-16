//! A raw result ordered by time, read from a real ClickHouse: its windows sized from ClickHouse's
//! read summaries and one estimate of the rest of its range, as the hosted route sizes them
//! (`struct_ql::windows`). Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test raw_walk_clickhouse -- --ignored --test-threads 1 --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs, whose `system.query_log` is on (the default).
//! The test migrates a database of its own with struct-telemetry's runner, writes five log records
//! over an hour, one of them in its newest minute, and asks the query route for the newest two.
//! Then it reads back from `system.query_log` what the route sent: the first window, a minute, holds
//! one record of the three the page needs; the one estimate of the rest finds it about as large as
//! what that minute read, so the rest is one more window; and the plan estimates the two windows it
//! read. The database is dropped at the end.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::{answer_document, ClickHouseTelemetry, Telemetry};
use struct_api::time::FixedClock;
use struct_ql::Json;
use struct_telemetry::{ClickHouse, Config, Connection, Runner};

const DATABASE: &str = "struct_api_live_walk";

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

/// A database at the schema's head.
async fn fresh() -> ClickHouse {
    let admin = ClickHouse::new(connection()).unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
    Runner::new(Config {
        connection: connection(),
        database: DATABASE.into(),
        lock: Default::default(),
    })
    .unwrap()
    .migrate()
    .await
    .unwrap();
    admin
}

/// What one statement of the route was, from `system.query_log`.
#[derive(serde::Deserialize, Debug)]
struct Sent {
    query: String,
    /// `use_query_condition_cache` as the statement set it: `0` for the plan's cold estimates.
    cold: String,
}

#[tokio::test]
#[ignore]
async fn a_time_ordered_raw_read_walks_in_two_windows_after_one_estimate() {
    let admin = fresh().await;
    let t = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let at = |before: TimeDelta| (t - before).format("%Y-%m-%d %H:%M:%S%.6f").to_string();
    // The newest a half minute before the end: in the first window. The others older.
    let records: Vec<String> = [30, 300, 1_200, 2_100, 3_000]
        .iter()
        .enumerate()
        .map(|(i, seconds)| {
            format!(
                "('{}', 'walk', 'line {i}')",
                at(TimeDelta::seconds(*seconds))
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, Body) VALUES {}",
                records.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    #[derive(serde::Deserialize)]
    struct Now {
        now: String,
    }
    let started: Vec<Now> = admin
        .rows("SELECT toString(now64(6)) AS now", &[])
        .await
        .unwrap();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE);
    let telemetry = Telemetry::new(Arc::new(reader));
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let document = json!({
        "version": "struct-condition/1",
        "kind": "query",
        "result": "raw",
        "range": {"start": rfc(t - TimeDelta::hours(1)), "end": rfc(t)},
        "queries": [{"name": "lines", "signal": "logs", "select": ["timestamp", "body"], "limit": 2}]
    });
    let answer = answer_document(
        &telemetry,
        Arc::new(FixedClock::new(t)),
        "walk",
        Json::parse(&document.to_string()).unwrap(),
    )
    .await
    .unwrap();
    let answer: Value = serde_json::to_value(&answer).unwrap();
    println!("{answer}");
    let bodies: Vec<&str> = answer["result"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["fields"]["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["line 0", "line 1"], "{answer}");

    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let sent: Vec<Sent> = admin
        .rows(
            &format!(
                "SELECT query, Settings['use_query_condition_cache'] AS cold FROM system.query_log \
                 WHERE type = 'QueryFinish' AND has(databases, '{DATABASE}') \
                 AND event_time_microseconds >= toDateTime64('{}', 6) \
                 ORDER BY event_time_microseconds",
                started[0].now
            ),
            &[],
        )
        .await
        .unwrap();
    let estimate = |s: &&Sent| s.query.trim_start().starts_with("EXPLAIN ESTIMATE");
    let windows: Vec<&Sent> = sent
        .iter()
        .filter(|s| !estimate(s) && s.query.contains("AS __k0"))
        .collect();
    let walk: Vec<&Sent> = sent
        .iter()
        .filter(estimate)
        .filter(|s| s.cold != "0")
        .collect();
    let plan: Vec<&Sent> = sent
        .iter()
        .filter(estimate)
        .filter(|s| s.cold == "0")
        .collect();
    println!(
        "{} windows, {} estimate of the rest, {} estimates for the plan; estimatedRows {}",
        windows.len(),
        walk.len(),
        plan.len(),
        answer["plan"]["estimatedRows"]
    );
    assert_eq!(
        (windows.len(), walk.len(), plan.len()),
        (2, 1, 2),
        "{sent:#?}"
    );
    assert!(
        answer["plan"]["estimatedRows"]
            .as_i64()
            .is_some_and(|rows| rows > 0),
        "{answer}"
    );
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        admin
            .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
            .await
            .unwrap();
    }
}
