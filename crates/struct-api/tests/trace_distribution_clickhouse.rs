//! The distribution of trace durations over more traces than a statement can hold IDs for, through
//! the query route on a disposable ClickHouse.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use wide_support::{answer, catalog_row, connection, encoding_id};

/// Each trace's one OpenTelemetry span. ClickHouse holds this many IDs in more than the query
/// route's 500 MB.
const TRACES: u64 = 2_400_000;

fn log_buckets(result: &Value) -> Vec<(f64, u64)> {
    result["result"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["lower"].as_f64().unwrap(), b["count"].as_u64().unwrap()))
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// Trace `n` holds an OpenTelemetry span of 4 ms, or of no time when `n` is odd; every fourth also
/// an Observation span of 28 ms that starts 100 ms after it, so that trace takes 128 ms.
#[tokio::test]
#[ignore]
async fn millions_of_traces_are_counted_exactly_within_the_memory_limit() {
    let db = "struct_api_trace_distribution";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let start = at.timestamp_micros();
    let (id, encoding) = encoding_id(1);
    let fields = [("typed.key".to_string(), "string")];
    for statement in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({encoding}, {encoding}, 'request', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('typed.host', 'host'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(encoding, &fields, -1)
        ),
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, SpanAttributes, Duration) \
             SELECT fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), 'otel', \
             lower(hex(sipHash128(number))), toString(number), \
             map('tier', if(number % 3 = 0, 'gold', 'basic')), if(number % 2 = 0, 4000000, 0) \
             FROM numbers({TRACES})"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1) \
             SELECT 'typed', {encoding}, {encoding}, 7, 1, \
             fromUnixTimestamp64Micro({start} - number * 1000 + 100000, 'UTC'), 28000000, \
             sipHash128(number), reinterpretAsFixedString(number + 1), 0, \
             if(number < 40, 'rare', 'usual') FROM numbers({TRACES}) WHERE number % 4 = 0"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let definition = json!({
        "kind": "span", "version": 1, "static": [], "definition_id": "def_span",
        "output_id": "out_span", "span_name": {"literal": "typed request"}, "span_kind": "internal",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let telemetry =
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(admin.clone(), db))).with_encodings(
            Arc::new(StoredEncodings::new(1, vec![(id, definition.to_string())])),
        );
    let document = |filter: Option<&str>, buckets: Value| {
        let mut query = json!({"name": "spans", "signal": "traces"});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        let mut document = json!({
            "result": "distribution", "count": "traces", "field": "duration", "queries": [query]
        });
        for (name, value) in buckets.as_object().unwrap() {
            document[name] = value.clone();
        }
        document
    };
    let log = || json!({"scale": "log"});
    let (none, short, long) = (0.0, 4.0, 128.0);
    for (filter, expected) in [
        (
            None,
            vec![(none, TRACES / 2), (short, TRACES / 4), (long, TRACES / 4)],
        ),
        // Matched by the Observation span, a trace still counts its other span's time.
        (Some("service.name = 'typed'"), vec![(long, TRACES / 4)]),
        // A field no Observation span has.
        (
            Some("tier = 'gold'"),
            vec![
                (none, TRACES / 6),
                (short, TRACES / 12),
                (long, TRACES / 12),
            ],
        ),
        (
            Some("tier = 'gold' OR service.name = 'typed'"),
            vec![(none, TRACES / 6), (short, TRACES / 12), (long, TRACES / 4)],
        ),
        (Some("typed.key = 'rare'"), vec![(long, 10)]),
    ] {
        let found = answer(&telemetry, at, document(filter, log())).await;
        assert_eq!(log_buckets(&found), expected, "{filter:?}");
    }
    // Equal widths of 32 ms, from the shortest trace to the longest, then by hour too.
    let found = answer(&telemetry, at, document(None, json!({"buckets": 4}))).await;
    let counts: Vec<u64> = found["result"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["count"].as_u64().unwrap())
        .collect();
    assert_eq!(counts, [TRACES / 4 * 3, 0, 0, TRACES / 4]);
    let heatmap = document(
        Some("service.name = 'otel'"),
        json!({"buckets": 4, "step": "1h"}),
    );
    let found = answer(&telemetry, at, heatmap).await;
    let steps = found["result"]["steps"].as_array().unwrap();
    let last: u64 = steps.iter().map(|s| s["counts"][3].as_u64().unwrap()).sum();
    assert_eq!(last, TRACES / 4);
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}
