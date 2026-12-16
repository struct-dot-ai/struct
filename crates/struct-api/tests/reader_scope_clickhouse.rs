//! The reader's scope and settings over a real ClickHouse, with records in it. Not run by default:
//! each test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test reader_scope_clickhouse -- --ignored --test-threads 1 --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs. Each test migrates a database of its own with
//! struct-telemetry's runner, writes records into the raw tables as the collector does, reads them
//! through a reader built with [`ClickHouseTelemetry::scoped`] and through one installation's
//! reader, and drops the database (`STRUCT_API_TEST_KEEP=1` keeps it).
//!
//! - [`keys_the_scope_holds_back_are_in_no_catalog_answer`]: spans, logs and gauge points carry an
//!   attribute and a resource key under a prefix the scope holds back, and visible ones beside
//!   them. Through the scoped reader no describe listing (each asked twice, the second answered
//!   from the catalog's cache), field or metric detail, metric-labels listing or did-you-mean names
//!   a held-back key or its values: a field's detail answers it as no field and `valuesOf` is
//!   refused. The visible keys and values are there. One installation's reader names the held-back
//!   keys too, so the records hold them.
//! - [`a_reader_with_settings_of_its_own_reads_records`]: the services read and a typed read through
//!   a reader whose settings replace one the client sends and add two answer as one installation's
//!   reader's do, and ClickHouse's query log shows each of its reads ran with the reader's values.

mod clickhouse_support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as Span, SecondsFormat, SubsecRound, Utc};
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case};
use struct_api::store::telemetry::{
    Arrival, ClickHouseTelemetry, Read, Telemetry, TelemetryReader,
};
use struct_ql::scope::ReadScope;
use struct_ql::Row;
use struct_telemetry::{ClickHouse, Connection};

/// The prefix the scoped reader holds back.
const HELD_BACK: &str = "probe.hidden.";

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

/// `database` at the schema's head, with every rollup's scheduled refresh stopped
/// ([`clickhouse_support::fresh`]).
async fn fresh(database: &str) -> ClickHouse {
    clickhouse_support::fresh(&connection(), database, true).await
}

async fn done(client: &ClickHouse, database: &str) {
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
    }
}

/// `at` as ClickHouse reads it from a statement.
fn time_sql(at: DateTime<Utc>) -> String {
    format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros())
}

/// Three spans, three logs and three gauge points of `checkout` in the last half hour before `now`,
/// each carrying `probe.hidden.secret` and `probe.visible` as attributes and `probe.hidden.owner`
/// and `probe.seen.owner` as resource attributes.
async fn seed(client: &ClickHouse, database: &str, now: DateTime<Utc>) {
    let attributes = "map('probe.hidden.secret', 'hidden-value', 'probe.visible', 'visible-value')";
    let resource = "map('probe.hidden.owner', 'hidden-owner', 'probe.seen.owner', 'seen-owner')";
    let at = |i: i64| time_sql(now - Span::minutes(10 + 5 * i));
    let spans: Vec<String> = (0..3)
        .map(|i| {
            format!(
                "({}, 't{i}', 's{i}', 'checkout', 'GET /items', {attributes}, {resource}, 1000000)",
                at(i)
            )
        })
        .collect();
    let logs: Vec<String> = (0..3)
        .map(|i| {
            format!(
                "({}, 'checkout', 'INFO', 9, 'line {i}', {attributes}, {resource})",
                at(i)
            )
        })
        .collect();
    let points: Vec<String> = (0..3)
        .map(|i| {
            format!(
                "('checkout', 'probe.gauge', {attributes}, {resource}, {0}, {0}, {1})",
                at(i),
                1.5 * i as f64
            )
        })
        .collect();
    for statement in [
        format!(
            "INSERT INTO {database}.otel_traces (Timestamp, TraceId, SpanId, ServiceName, SpanName, \
             SpanAttributes, ResourceAttributes, Duration) VALUES {}",
            spans.join(", ")
        ),
        format!(
            "INSERT INTO {database}.otel_logs (Timestamp, ServiceName, SeverityText, \
             SeverityNumber, Body, LogAttributes, ResourceAttributes) VALUES {}",
            logs.join(", ")
        ),
        format!(
            "INSERT INTO {database}.otel_metrics_gauge (ServiceName, MetricName, Attributes, \
             ResourceAttributes, StartTimeUnix, TimeUnix, Value) VALUES {}",
            points.join(", ")
        ),
    ] {
        client.execute(&statement, &[]).await.unwrap();
    }
}

fn written(route: &str, now: DateTime<Utc>, request: Value) -> Case {
    serde_json::from_value(json!({
        "name": route,
        "route": route,
        "source": "written",
        "now": now.to_rfc3339_opts(SecondsFormat::Secs, true),
        "credential": "admin",
        "request": request,
        "response": {"status": 200}
    }))
    .unwrap()
}

/// A route's status and body for `request`, read through `telemetry`.
async fn ask(telemetry: &Telemetry, now: DateTime<Utc>, request: Value) -> (u16, String) {
    let route = format!(
        "{} {}",
        request["method"].as_str().unwrap(),
        request["path"].as_str().unwrap()
    );
    let answer = answer_reading(&written(&route, now, request), telemetry.clone())
        .await
        .unwrap();
    (
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    )
}

fn describe(query: &str) -> Value {
    json!({"method": "GET", "path": "/api/telemetry/describe", "query": query})
}

fn labels(now: DateTime<Utc>, values_of: Option<&str>) -> Value {
    let mut body = json!({
        "metric": "probe.gauge",
        "start": (now - Span::hours(2)).to_rfc3339_opts(SecondsFormat::Secs, true),
        "end": now.to_rfc3339_opts(SecondsFormat::Secs, true),
    });
    if let Some(label) = values_of {
        body["valuesOf"] = json!(label);
    }
    json!({"method": "POST", "path": "/api/telemetry/metric-labels", "json": body})
}

/// A query whose filter misspells the held-back attribute and resource key, so its errors name
/// the known keys nearest them.
fn misspelled(signal: &str, now: DateTime<Utc>) -> Value {
    json!({"method": "POST", "path": "/api/telemetry/query", "json": {"document": {
        "version": "struct-condition/1",
        "kind": "query",
        "queries": [{
            "name": "A",
            "signal": signal,
            "filter": "probe.hidden.secre = 'x' AND resource.probe.hidden.owne = 'x'",
            "aggregation": "count()"
        }],
        "range": {
            "start": (now - Span::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true),
            "end": now.to_rfc3339_opts(SecondsFormat::Secs, true)
        },
        "result": "scalar"
    }}})
}

/// The values the held-back keys carry: no answer through the scoped reader may hold them.
const HELD_BACK_VALUES: [&str; 2] = ["hidden-value", "hidden-owner"];

#[tokio::test]
#[ignore]
async fn keys_the_scope_holds_back_are_in_no_catalog_answer() {
    let database = "struct_api_live_held_back";
    let client = fresh(database).await;
    let now = Utc::now().trunc_subsecs(0);
    seed(&client, database, now).await;
    let scope = ReadScope {
        hidden: vec![HELD_BACK.into()],
        ..ReadScope::single(database)
    };
    let scoped = Telemetry::new(Arc::new(
        ClickHouseTelemetry::scoped(client.clone(), scope, Vec::new()).unwrap(),
    ));
    let single = Telemetry::new(Arc::new(ClickHouseTelemetry::new(client.clone(), database)));
    let mut failures: Vec<String> = Vec::new();
    let mut check = |what: &str, ok: bool, body: &str| {
        println!("{} {what}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            failures.push(format!("{what}: {body}"));
        }
    };

    // Listings, each twice: the second is the catalog's cached answer.
    for signal in ["traces", "logs", "metrics"] {
        for round in ["first", "cached"] {
            let (status, body) = ask(&scoped, now, describe(&format!("signal={signal}"))).await;
            check(
                &format!("{signal} listing ({round}) names no held-back key or value"),
                status == 200
                    && !body.contains(HELD_BACK)
                    && !HELD_BACK_VALUES.iter().any(|v| body.contains(v)),
                &body,
            );
            let visible = if signal == "metrics" {
                "probe.gauge"
            } else {
                "probe.visible"
            };
            check(
                &format!("{signal} listing ({round}) names the visible ones"),
                body.contains(visible) && body.contains("probe.seen.owner"),
                &body,
            );
        }
        let (status, body) = ask(&single, now, describe(&format!("signal={signal}"))).await;
        check(
            &format!("{signal} listing through one installation's reader names the held-back keys"),
            status == 200
                && body.contains("probe.hidden.secret")
                && body.contains("probe.hidden.owner"),
            &body,
        );
    }

    // A field's detail: a held-back key is no field; a visible one has its values.
    for signal in ["traces", "logs"] {
        for field in ["probe.hidden.secret", "resource.probe.hidden.owner"] {
            let (status, body) = ask(
                &scoped,
                now,
                describe(&format!("signal={signal}&field={field}")),
            )
            .await;
            check(
                &format!("{signal} detail of {field} answers no field"),
                status == 200
                    && body.contains("no field named")
                    && !HELD_BACK_VALUES.iter().any(|v| body.contains(v)),
                &body,
            );
        }
        let (status, body) = ask(
            &scoped,
            now,
            describe(&format!("signal={signal}&field=probe.visible")),
        )
        .await;
        check(
            &format!("{signal} detail of probe.visible has its value"),
            status == 200 && body.contains("visible-value"),
            &body,
        );
    }

    // A metric's detail lists its visible labels only.
    let (status, body) = ask(&scoped, now, describe("signal=metrics&field=probe.gauge")).await;
    check(
        "the metric's detail names no held-back label or value",
        status == 200
            && !body.contains(HELD_BACK)
            && !HELD_BACK_VALUES.iter().any(|v| body.contains(v))
            && body.contains("probe.visible")
            && body.contains("resource.probe.seen.owner"),
        &body,
    );

    // The metric labels, and their values: a held-back label's are refused.
    for round in ["first", "again"] {
        let (status, body) = ask(&scoped, now, labels(now, None)).await;
        check(
            &format!("the metric labels ({round}) name the visible labels only"),
            status == 200
                && !body.contains(HELD_BACK)
                && body.contains("probe.visible")
                && body.contains("resource.probe.seen.owner"),
            &body,
        );
    }
    for label in ["probe.hidden.secret", "resource.probe.hidden.owner"] {
        let (status, body) = ask(&scoped, now, labels(now, Some(label))).await;
        check(
            &format!("valuesOf {label} is refused"),
            status == 422
                && body.contains("no label named")
                && !HELD_BACK_VALUES.iter().any(|v| body.contains(v)),
            &body,
        );
    }
    let (status, body) = ask(&scoped, now, labels(now, Some("probe.visible"))).await;
    check("valuesOf probe.visible is answered", status == 200, &body);
    let (status, body) = ask(&single, now, labels(now, None)).await;
    check(
        "the metric labels through one installation's reader name the held-back ones",
        status == 200 && body.contains("probe.hidden.secret"),
        &body,
    );

    // A misspelled name is never answered with a held-back key.
    for signal in ["traces", "logs"] {
        let (status, body) = ask(&scoped, now, misspelled(signal, now)).await;
        check(
            &format!("{signal}: no did-you-mean names a held-back key"),
            status == 200
                && body.contains("unknown field")
                && !body.contains("probe.hidden.secret'")
                && !body.contains("probe.hidden.owner'"),
            &body,
        );
        let (_, body) = ask(&single, now, misspelled(signal, now)).await;
        check(
            &format!("{signal}: one installation's reader suggests them"),
            body.contains("did you mean 'probe.hidden.secret'"),
            &body,
        );
    }

    done(&client, database).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The reads' typed answer: each row's columns as text.
fn shown(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|row| format!("{:?}", row.columns))
        .collect()
}

fn sorted(mut arrivals: Vec<Arrival>) -> Vec<Arrival> {
    arrivals.sort_by(|a, b| (a.signal, &a.service_name).cmp(&(b.signal, &b.service_name)));
    arrivals
}

/// One read as ClickHouse's query log has it: the changed settings it ran with that the test names.
#[derive(serde::Deserialize, Debug, PartialEq)]
struct Logged {
    cancel: String,
    threads: String,
}

/// The finished reads that carried `SQL_probe_run` = `run`. The log keeps a setting only when its
/// value is not the default, and a custom setting's value as a quoted literal.
async fn logged(client: &ClickHouse, run: &str) -> Vec<Logged> {
    client
        .rows(
            &format!(
                "SELECT Settings['cancel_http_readonly_queries_on_client_close'] AS cancel, \
                 Settings['max_threads'] AS threads FROM system.query_log \
                 WHERE type = 'QueryFinish' AND Settings['SQL_probe_run'] = '\\'{run}\\''"
            ),
            &[],
        )
        .await
        .unwrap()
}

#[tokio::test]
#[ignore]
async fn a_reader_with_settings_of_its_own_reads_records() {
    let database = "struct_api_live_reader_settings";
    let client = fresh(database).await;
    let now = Utc::now().trunc_subsecs(0);
    seed(&client, database, now).await;
    let run = |name: &str| format!("live-{}-{name}", now.timestamp());
    let reader = |settings: Vec<(&str, String)>| {
        ClickHouseTelemetry::scoped(
            client.clone(),
            ReadScope::single(database),
            settings
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
        )
        .unwrap()
    };
    // Ours replaces a setting the client sends with every read and adds two; plain only names its
    // run, so its reads carry the client's value.
    let ours = reader(vec![
        ("cancel_http_readonly_queries_on_client_close", "0".into()),
        ("max_threads", "3".into()),
        ("SQL_probe_run", run("ours")),
    ]);
    let plain = reader(vec![("SQL_probe_run", run("plain"))]);
    let single = ClickHouseTelemetry::new(client.clone(), database);

    let (since, until) = (now - Span::hours(1), now + Span::minutes(1));
    let theirs = sorted(single.service_arrivals(since, until, 10).await.unwrap());
    for reader in [&ours, &plain] {
        let arrivals = sorted(reader.service_arrivals(since, until, 10).await.unwrap());
        println!("services: {arrivals:?}");
        assert_eq!(arrivals, theirs);
    }
    assert_eq!(
        theirs.len(),
        3,
        "a span, a log and a gauge service: {theirs:?}"
    );
    assert!(theirs
        .iter()
        .all(|a| a.service_name == "checkout" && a.count == 3));

    // A typed read: 64-bit counts, times and maps.
    let read = Read {
        sql: "SELECT ServiceName AS service, count() AS spans, max(Timestamp) AS newest, \
              any(SpanAttributes) AS attributes FROM traces GROUP BY service ORDER BY service"
            .into(),
        parameters: Vec::new(),
        settings: vec![("max_execution_time".into(), "30".into())],
    };
    let theirs = shown(&single.query_bound(&read).await.unwrap());
    println!("typed: {theirs:?}");
    assert_eq!(theirs.len(), 1);
    for reader in [&ours, &plain] {
        assert_eq!(shown(&reader.query_bound(&read).await.unwrap()), theirs);
    }

    // Each reader's reads, the services read's four statements and the typed read, ran with its
    // values: ours with the client's setting at its value (the default, which the log leaves out)
    // and three threads; plain with the client's.
    client.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let (ours, plain) = (
        logged(&client, &run("ours")).await,
        logged(&client, &run("plain")).await,
    );
    println!("logged, ours: {ours:?}\nlogged, plain: {plain:?}");
    assert_eq!(ours.len(), 5, "{ours:?}");
    assert_eq!(plain.len(), 5, "{plain:?}");
    for entry in &ours {
        assert_eq!((entry.cancel.as_str(), entry.threads.as_str()), ("", "3"));
    }
    for entry in &plain {
        assert_eq!(entry.cancel, "1");
        assert_ne!(entry.threads, "3");
    }
    done(&client, database).await;
}
