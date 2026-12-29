//! A listing without `select` over rows whose maps hold a key more than once, read from a real
//! ClickHouse through the query route within the route's limits (500 MB of memory, 30 seconds).
//! Run it with `scripts/store-tests.sh -p struct-api --test fields_listing_repeated_keys_clickhouse`.

mod clickhouse_support;
mod wide_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::ClickHouse;
use wide_support::{answer, connection};

const SPANS: u64 = 60_000;
const ATTRIBUTES: u64 = 108;

fn listing(signal: &str) -> Value {
    let mut query = json!({"name": "A", "signal": signal});
    if signal == "metrics" {
        query["metric"] = json!({"metric": "queue.depth", "time": "latest", "space": "max"});
    } else {
        query["aggregation"] = json!("count()");
    }
    json!({"result": "fields", "queries": [query]})
}

async fn database(name: &str) -> (ClickHouse, Telemetry, DateTime<Utc>, String) {
    let admin = clickhouse_support::fresh(&connection(), name, true).await;
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), name);
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let time = format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros());
    (admin, Telemetry::new(Arc::new(reader)), at, time)
}

/// An hour of 60,000 spans of 121 fields. Every span holds its first attribute and its host twice,
/// the second time as `second`.
#[tokio::test]
#[ignore]
async fn an_hour_of_wide_spans_that_all_repeat_a_key_fits_the_limits() {
    let db = "struct_api_fields_repeated_wide";
    let (admin, telemetry, at, time) = database(db).await;
    // A quarter of the attributes hold a value of their own on every span; the rest hold one of
    // 10, 1,000 or 50,000.
    let value = "multiIf(i % 4 = 0, concat('own-', toString(number), '-', toString(i)), \
                 i % 4 = 1, concat('ten-', toString(number % 10)), \
                 i % 4 = 2, concat('k-', toString(number % 1000)), concat('u-', toString(number % 50000)))";
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces (Timestamp, TraceId, SpanId, SpanName, SpanKind, \
                 ServiceName, ResourceAttributes, SpanAttributes, Duration, StatusCode) \
                 SELECT {time} - INTERVAL number * 59000 MICROSECOND, lower(hex(sipHash128(number))), \
                 leftPad(lower(hex(number + 1)), 16, '0'), 'GET /orders', 'Server', \
                 concat('svc-', toString(number % 5)), \
                 map('host.name', concat('host-', toString(number % 50)), 'cloud.region', \
                 concat('region-', toString(number % 6)), 'host.name', 'second'), \
                 CAST((arrayConcat(arrayMap(i -> concat('a', leftPad(toString(i), 3, '0')), range({ATTRIBUTES})), ['a001']), \
                 arrayConcat(arrayMap(i -> {value}, range({ATTRIBUTES})), ['second'])), \
                 'Map(LowCardinality(String), String)'), (number % 1000) * 1000000, 'Unset' FROM numbers({SPANS})"
            ),
            &[],
        )
        .await
        .unwrap();
    let page = answer(&telemetry, at, listing("traces")).await;
    let fields = page["result"]["fields"].as_object().unwrap();

    let rows: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT k, v FROM (SELECT concat('attributes.', key) AS k, SpanAttributes[key] AS v \
                 FROM {db}.otel_traces ARRAY JOIN mapKeys(SpanAttributes) AS key) \
                 GROUP BY k, v ORDER BY k, count() DESC, v LIMIT 10 BY k \
                 SETTINGS max_block_size = 64, max_threads = 2"
            ),
            &[],
        )
        .await
        .unwrap();
    let mut expected: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for row in &rows {
        expected
            .entry(row["k"].as_str().unwrap())
            .or_default()
            .push(&row["v"]);
    }
    assert_eq!(expected.len(), ATTRIBUTES as usize);
    for (key, values) in expected {
        assert_eq!(fields[key], json!(values), "{key}");
    }
    assert!(!page["result"].to_string().contains("\"second\""));
    let hosts = fields["resource.host.name"].as_array().unwrap();
    assert_eq!((hosts.len(), &hosts[0]), (10, &json!("host-0")));

    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

/// One row holds `dup` three times, first as `one`; two rows hold it once, as `two`.
#[tokio::test]
#[ignore]
async fn a_repeated_key_counts_its_first_value_each_time_it_is_held() {
    let db = "struct_api_fields_repeated";
    let (admin, telemetry, at, time) = database(db).await;
    let map =
        "[map('z','last','dup','one','blank','','dup','x','a','first','blank','x','dup','y'), \
               map('dup','two'), map('dup','two'), map()][number + 1]";
    for insert in [
        format!(
            "otel_traces (Timestamp, TraceId, SpanId, SpanAttributes, ResourceAttributes) \
             SELECT {time}, toString(number), toString(number), {map}, {map}"
        ),
        format!(
            "otel_logs (Timestamp, LogAttributes, ResourceAttributes) SELECT {time}, {map}, {map}"
        ),
        format!(
            "otel_metrics_gauge (MetricName, Attributes, ResourceAttributes, StartTimeUnix, TimeUnix, Value) \
             SELECT 'queue.depth', {map}, {map}, {time}, {time}, number"
        ),
    ] {
        admin
            .execute(&format!("INSERT INTO {db}.{insert} FROM numbers(4)"), &[])
            .await
            .unwrap();
    }
    for signal in ["traces", "logs", "metrics"] {
        let page = answer(&telemetry, at, listing(signal)).await;
        let fields = &page["result"]["fields"];
        for scope in ["attributes", "resource"] {
            let field = |name: &str| &fields[format!("{scope}.{name}")];
            assert_eq!(field("dup"), &json!(["one", "two"]), "{signal} {scope}");
            assert_eq!(field("a"), &json!(["first"]), "{signal} {scope}");
            assert_eq!(field("z"), &json!(["last"]), "{signal} {scope}");
            assert!(field("blank").is_null(), "{signal} {scope}");
        }
    }
    // By trace, the row that repeats it is one trace.
    let mut by_trace = listing("traces");
    by_trace["count"] = json!("traces");
    let page = answer(&telemetry, at, by_trace).await;
    let fields = &page["result"]["fields"];
    assert_eq!(fields["attributes.dup"], json!(["two", "one"]));

    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}
