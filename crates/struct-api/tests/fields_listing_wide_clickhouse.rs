//! The fields result's full listing over wide spans, read from a real ClickHouse through the query
//! route within the route's limits (500 MB of memory, 30 seconds). Not run by default: the test is
//! `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test fields_listing_wide_clickhouse -- --ignored --test-threads 1
//! ```
//!
//! An hour holds 60,000 OpenTelemetry request spans of 121 fields each (8 columns, 5 resource
//! attributes and 108 span attributes) and 60,000 typed Observation spans of 108 string fields (8
//! in the slots, 100 in the tail arrays). A quarter of the attributes hold a value of their own on
//! every span; the rest hold one of 10, 1,000 or 50,000 values. Eight more spans hold a key twice
//! in their attribute map, or once.
//!
//! - The full listing of the hour's spans answers within the limits, its statement under 500 MB.
//! - Every attribute of either kind of span lists the values a direct count of every key and value
//!   ranks first (count first, then text), and says it had more exactly when the count found more.
//! - A key held twice in a map counts the value a filter on it reads, its first, once for each
//!   time the key is held.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::ClickHouse;
use wide_support::{answer, catalog_row, connection, encoding_id};

const DATABASE: &str = "struct_api_fields_listing_wide";
const SPANS: u64 = 60_000;
const ATTRIBUTES: u64 = 108;
const TYPED_FIELDS: usize = 108;

/// The value of attribute `i` on span `n`, in SQL: of its own, or one of 10, 1,000 or 50,000.
fn value(n: &str, i: &str) -> String {
    format!(
        "multiIf({i} % 4 = 0, concat('own-', toString({n}), '-', toString({i})), \
         {i} % 4 = 1, concat('ten-', toString({n} % 10)), \
         {i} % 4 = 2, concat('k-', toString({n} % 1000)), concat('u-', toString({n} % 50000)))"
    )
}

fn typed_name(index: usize) -> String {
    format!("typed.f{index:03}")
}

fn typed_definition(id: &str) -> String {
    let fields: Vec<Value> = (0..TYPED_FIELDS)
        .map(|i| json!({"name": typed_name(i), "type": "string"}))
        .collect();
    json!({
        "definition_id": format!("def_{id}"),
        "fields": fields,
        "kind": "span",
        "output_id": format!("out_{id}"),
        "span_kind": "server",
        "span_name": {"literal": "typed request"},
        "static": [],
        "version": 1,
    })
    .to_string()
}

async fn store(admin: &ClickHouse, at_micros: i64, number: u64) {
    let step = 3_600_000_000 / i64::try_from(SPANS).unwrap() - 1;
    let per_span = value("number", "i");
    let otel_attributes = format!(
        "CAST((arrayMap(i -> concat('otel.a', leftPad(toString(i), 3, '0')), range({ATTRIBUTES})), \
         arrayMap(i -> {per_span}, range({ATTRIBUTES}))), 'Map(LowCardinality(String), String)')"
    );
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces (Timestamp, TraceId, SpanId, ParentSpanId, \
                 SpanName, SpanKind, ServiceName, ResourceAttributes, ScopeName, SpanAttributes, \
                 Duration, StatusCode, StatusMessage) \
                 SELECT fromUnixTimestamp64Micro({at_micros} - number * {step}, 'UTC'), \
                 lower(hex(sipHash128(number))), leftPad(lower(hex(number + 1)), 16, '0'), '', \
                 'GET /orders', 'Server', concat('svc-', toString(number % 5)), \
                 map('service.name', concat('svc-', toString(number % 5)), 'host.name', \
                 concat('host-', toString(number % 50)), 'cloud.region', \
                 concat('region-', toString(number % 6)), 'deployment.environment.name', 'prod', \
                 'service.version', concat('v', toString(number % 3))), 'wide', \
                 {otel_attributes}, (number % 1000) * 1000000, 'Unset', '' \
                 FROM numbers({SPANS})"
            ),
            &[],
        )
        .await
        .unwrap();
    // Three spans hold dup.key twice, first then second; five hold it once, as other.
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces (Timestamp, TraceId, SpanId, ParentSpanId, \
                 SpanName, SpanKind, ServiceName, SpanAttributes, Duration, StatusCode, StatusMessage) \
                 SELECT fromUnixTimestamp64Micro({at_micros} - number * 1000000, 'UTC'), \
                 lower(hex(sipHash128(number + {SPANS}))), '00000000000000aa', '', 'dup', 'Server', \
                 'svc-dup', if(number < 3, \
                 CAST((['dup.key', 'dup.key'], ['first', 'second']), 'Map(LowCardinality(String), String)'), \
                 CAST((['dup.key'], ['other']), 'Map(LowCardinality(String), String)')), 1000000, 'Unset', '' \
                 FROM numbers(8)"
            ),
            &[],
        )
        .await
        .unwrap();
    let tail = TYPED_FIELDS - 8;
    let slots: Vec<String> = (0..8).map(|i| value("number", &i.to_string())).collect();
    let tail_values = format!("arrayMap(i -> {per_span}, range(8, {TYPED_FIELDS}))");
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_spans (ServiceName, EncodingId, BindingId, \
                 ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, \
                 ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
                 ContributionCompletion, StatePack, Str1, Str2, Str3, Str4, Str5, Str6, Str7, Str8, \
                 TailStates, TailStrs) \
                 SELECT 'typed-svc', {number}, {number}, 7, 0, 1, \
                 fromUnixTimestamp64Micro({at_micros} - number * {step}, 'UTC'), \
                 (number % 1000) * 1000000, sipHash128(number + 1000000), \
                 reinterpretAsFixedString(number + 1), unhex('0000000000000000'), 1, 'Unset', '', \
                 'complete', 'complete', 0, {}, arrayWithConstant({tail}, 0), {tail_values} \
                 FROM numbers({SPANS})",
                slots.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let names: Vec<(String, &str)> = (0..TYPED_FIELDS)
        .map(|i| (typed_name(i), "string"))
        .collect();
    for statement in [
        format!(
            "INSERT INTO {DATABASE}.observation_bindings VALUES \
             ({number}, {number}, 'typed.request', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_resources VALUES \
             (7, '', map('service.name', 'typed-svc'), 'wide', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(number, &names, -1)
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
}

/// Each attribute's first values by a direct count of every key and value, the most counted first
/// and ties by text, and whether it has more: one past the 10 listed. A key held twice counts
/// `map[key]`, its first value, each time.
async fn counted(
    admin: &ClickHouse,
    start_micros: i64,
    end_micros: i64,
) -> BTreeMap<String, Vec<String>> {
    let range = format!(
        "Timestamp > fromUnixTimestamp64Micro({start_micros}, 'UTC') \
         AND Timestamp <= fromUnixTimestamp64Micro({end_micros}, 'UTC')"
    );
    let names: Vec<String> = (0..TYPED_FIELDS)
        .map(|i| format!("'attributes.{}'", typed_name(i)))
        .collect();
    let pairs = format!(
        "SELECT concat('attributes.', key) AS k, SpanAttributes[key] AS v \
         FROM {DATABASE}.otel_traces ARRAY JOIN mapKeys(SpanAttributes) AS key WHERE {range} \
         UNION ALL SELECT pair.1 AS k, pair.2 AS v FROM {DATABASE}.observation_spans \
         ARRAY JOIN arrayZip([{}], arrayConcat([Str1, Str2, Str3, Str4, Str5, Str6, Str7, Str8], \
         TailStrs)) AS pair WHERE {range}",
        names.join(", ")
    );
    let rows: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT k, v FROM (SELECT k, v, count() AS c FROM ({pairs}) WHERE v != '' \
                 GROUP BY k, v) ORDER BY k, c DESC, v LIMIT 11 BY k \
                 SETTINGS max_block_size = 64, max_threads = 2"
            ),
            &[],
        )
        .await
        .unwrap();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        out.entry(row["k"].as_str().unwrap().to_string())
            .or_default()
            .push(row["v"].as_str().unwrap().to_string());
    }
    out
}

#[tokio::test]
#[ignore]
async fn the_listing_of_an_hour_of_wide_spans_fits_the_limits_and_counts_every_value() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let (id, number) = encoding_id(TYPED_FIELDS);
    store(&admin, at.timestamp_micros(), number).await;

    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE);
    let telemetry = Telemetry::new(Arc::new(reader)).with_encodings(Arc::new(
        StoredEncodings::new(1, vec![(id, typed_definition("typed"))]),
    ));
    let started = Utc::now();
    let page = answer(
        &telemetry,
        at,
        json!({"result": "fields", "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}]}),
    )
    .await;
    let fields = page["result"]["fields"].as_object().unwrap();
    let truncated: BTreeSet<&str> = page["result"]["truncatedFields"]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().unwrap()).collect())
        .unwrap_or_default();

    let end = (at + TimeDelta::minutes(1)).timestamp_micros();
    let expected = counted(&admin, (at - TimeDelta::hours(1)).timestamp_micros(), end).await;
    assert_eq!(expected.len(), 1 + ATTRIBUTES as usize + TYPED_FIELDS);
    for (key, values) in &expected {
        let listed: Vec<&str> = fields
            .get(key)
            .unwrap_or_else(|| panic!("{key} isn't listed"))
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let first: Vec<&str> = values.iter().take(10).map(String::as_str).collect();
        assert_eq!(listed, first, "{key}");
        assert_eq!(
            truncated.contains(key.as_str()),
            values.len() == 11,
            "{key}"
        );
    }
    assert_eq!(fields["attributes.dup.key"], json!(["first", "other"]));

    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let sent: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT memory_usage, query_duration_ms FROM system.query_log \
                 WHERE type = 'QueryFinish' AND has(databases, '{DATABASE}') \
                 AND query LIKE 'SELECT k, v, m, count() AS c%' \
                 AND event_time >= toDateTime('{}', 'UTC')",
                started.format("%Y-%m-%d %H:%M:%S")
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let memory = &sent[0]["memory_usage"];
    let memory: u64 = memory
        .as_u64()
        .or_else(|| memory.as_str().and_then(|m| m.parse().ok()))
        .unwrap();
    println!(
        "the listing: {} MiB, {} ms",
        memory >> 20,
        sent[0]["query_duration_ms"]
    );
    assert!(memory < 500_000_000, "{memory}");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
