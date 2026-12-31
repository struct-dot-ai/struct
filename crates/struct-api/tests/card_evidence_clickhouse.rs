//! What a "went quiet" card reads of its monitor's telemetry, through the API's own reader, against
//! a real ClickHouse: the rows in the monitor's groups, and samples of every metric type. Ignored by
//! default, and run as `statement_limit_clickhouse` is.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_alerts::{family::Family, quiet, shared::MonitorSource};
use struct_api::auth::signing::SigningSecret;
use struct_api::store::telemetry::{check, ClickHouseTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::{routes::document_evidence, time::FixedClock, ApiConfig, App, AppParts};
use struct_ql::Json;

const DATABASE: &str = "struct_api_card_evidence";

fn read(value: &Value) -> Json {
    Json::parse(&value.to_string()).unwrap()
}

fn written(json: &Json) -> Value {
    serde_json::from_str(&json.python_dumps(false, false, true).unwrap()).unwrap()
}

/// The evidence the no-data card of the monitor of `query` stores when it opens at `now`.
async fn opened(app: &App, query: Value, now: DateTime<Utc>) -> Value {
    let monitor = MonitorSource {
        source_type: "condition".into(),
        source_config: read(&json!({"condition": {
            "kind": "monitor", "version": "struct-condition/1", "window": "5m", "cadence": "1m",
            "queries": [query], "detect": {"kind": "threshold", "on": "A", "op": "<", "value": 1.0}
        }})),
    };
    let ctx = quiet::Context {
        monitor: &monitor,
        name: "Quiet",
        evaluation_window_seconds: 300,
        for_seconds: 0,
        no_data_threshold_seconds: 600,
        threshold: &Json::Null,
        state: "firing",
        evaluation_details: &read(&json!({"no_data_alert": true})),
        started_at: now,
        ended_at: None,
        group: &[("_no_data_alert".to_string(), Json::Bool(true))],
    };
    let (family, parser) = (Family::new("E", "no data", true), check::parser());
    let mut answers = std::collections::BTreeMap::new();
    for (name, document) in quiet::documents(&ctx, &family, now, false, &*parser).unwrap() {
        // One that fails is left out, as the card leaves it out.
        match document_evidence(app, &written(&document), now, 3.0).await {
            Ok(answer) => drop(answers.insert(name, read(&answer))),
            Err(error) => println!("{name} wasn't read: {error}"),
        }
    }
    let reads = quiet::Reads {
        arrivals: answers.get("arrivals"),
        last_line: answers.get("last_line"),
    };
    written(&quiet::gathered(&ctx, &family, now, &reads, &*parser).unwrap())
}

#[tokio::test]
#[ignore]
async fn a_card_counts_the_rows_in_its_monitors_groups_and_samples_of_every_metric_type() {
    let client = clickhouse_support::fresh(&wide_support::connection(), DATABASE, true).await;
    let reader = ClickHouseTelemetry::new(client.clone(), DATABASE);
    let app = App::new(AppParts {
        store: Arc::new(MemoryStore::new()),
        clock: Arc::new(FixedClock::new(Utc::now())),
        signing_secret: SigningSecret::generate("test").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_telemetry(Telemetry::new(Arc::new(reader)));
    // A whole column's end, so what each column holds is known.
    let now = Utc::now().duration_trunc(TimeDelta::minutes(2)).unwrap();
    let at = |minutes: &str| {
        let now = now.timestamp_micros();
        format!("fromUnixTimestamp64Micro({now}) - toIntervalMinute({minutes})")
    };
    // Two of each a minute, from 20 to 15 minutes ago: four in each of three columns.
    let columns = |last: f64| json!([&[0.0; 20][..], &[4.0, 4.0, 4.0, last], &[0.0; 6]].concat());

    // Lines of two routes, the last 14 minutes ago; then one without a route and one with an empty
    // one, which are in no group. A severity number of 0 is a value.
    let lines = format!(
        "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, SeverityNumber, Body, LogAttributes) \
         SELECT {}, 'shop', 0, if(number = 12, 'the last of a route', 'a line'), \
         CAST(multiIf(number < 13, map('route', if(number % 2 = 0, '/pay', '/cart')), \
         number = 13, map(), map('route', '')), 'Map(String, String)') FROM numbers(15)",
        at("if(number < 12, 15 + intDiv(number, 2), [14, 3, 1][number - 11])")
    );
    client.execute(&lines, &[]).await.unwrap();
    for filter in [json!("service.name = 'shop'"), Value::Null] {
        let query = json!({"name": "A", "signal": "logs", "aggregation": "count()",
                           "filter": filter, "groupBy": ["route", "severity_number"]});
        let stored = opened(&app, query, now).await;
        assert_eq!(stored["counts"], columns(1.0), "{stored}");
        assert_eq!(stored["last_line"]["body"], "the last of a route");
        let since: DateTime<Utc> = stored["since"].as_str().unwrap().parse().unwrap();
        assert_eq!(since, now - TimeDelta::minutes(14));
    }

    // A span's kind and status are stored as words, not empty for a span that has none.
    let twelve = at("15 + intDiv(number, 2)");
    let spans = format!(
        "INSERT INTO {DATABASE}.otel_traces (Timestamp, SpanKind, StatusCode) \
         SELECT {twelve}, 'Unspecified', 'Unset' FROM numbers(12)"
    );
    client.execute(&spans, &[]).await.unwrap();
    let query = json!({"name": "A", "signal": "traces", "aggregation": "count()",
                       "groupBy": ["kind", "status"]});
    assert_eq!(opened(&app, query, now).await["counts"], columns(0.0));

    let types = [
        ("gauge", "Value", "7", Some("latest"), "avg"),
        ("sum", "Value, IsMonotonic", "7, true", Some("rate"), "sum"),
        ("histogram", "Count", "9", None, "p95"),
        ("exponential_histogram", "Count", "9", None, "p95"),
    ];
    for (table, names, values, time, space) in types {
        let samples = format!(
            "INSERT INTO {DATABASE}.otel_metrics_{table} (MetricName, Attributes, TimeUnix, {names}) \
             SELECT 'shop.{table}', map('host', toString(number % 2)), {twelve}, {values} FROM numbers(12)"
        );
        client.execute(&samples, &[]).await.unwrap();
        let metric = json!({"metric": format!("shop.{table}"), "time": time, "space": space});
        let query = json!({"name": "A", "signal": "metrics", "metric": metric});
        let stored = opened(&app, query, now).await;
        assert_eq!(stored["counts"], columns(0.0), "{table}");
    }
}
