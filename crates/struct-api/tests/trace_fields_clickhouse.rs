//! Selected fields counted by trace, over more traces than a statement can hold IDs for, through the
//! query route on a disposable ClickHouse.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::scope::ReadScope;
use wide_support::{answer, catalog_row, connection, encoding_id, outcome_from};

/// Each trace's one OpenTelemetry span. A value they all carry has this many trace IDs to hold.
const TRACES: u64 = 2_400_000;

/// Trace `n` holds an OpenTelemetry span, an error when `n` is a multiple of 10. Every fourth also
/// holds an Observation span of the same service, an error when `n` is a multiple of 8.
#[tokio::test]
#[ignore]
async fn millions_of_traces_are_counted_exactly_within_the_memory_limit() {
    let db = "struct_api_trace_fields";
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
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, SpanName, \
             SpanKind, StatusCode, SpanAttributes) \
             SELECT fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), 'shop', \
             lower(hex(sipHash128(number))), toString(number), 'GET /', 'Server', \
             if(number % 10 = 0, 'Error', 'Unset'), \
             map('tier', if(number % 3 = 0, 'gold', 'basic')) FROM numbers({TRACES})"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, StatusCode, TraceId, SpanId, StatePack, Str1) \
             SELECT 'shop', {encoding}, {encoding}, 7, 1, \
             fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), \
             if(number % 8 = 0, 'Error', 'Unset'), sipHash128(number), \
             reinterpretAsFixedString(number + 1), 0, if(number < 40, 'rare', 'usual') \
             FROM numbers({TRACES}) WHERE number % 4 = 0"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let definition = json!({
        "kind": "span", "version": 1, "static": [], "definition_id": "def_span",
        "output_id": "out_span", "span_name": {"literal": "typed request"}, "span_kind": "internal",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let encodings = Arc::new(StoredEncodings::new(1, vec![(id, definition.to_string())]));
    let telemetry = Telemetry::new(Arc::new(ClickHouseTelemetry::new(admin.clone(), db)))
        .with_encodings(encodings.clone());
    let document = |filter: Value| {
        json!({
            "result": "fields", "count": "traces",
            "queries": [{
                "name": "spans", "signal": "traces", "filter": filter,
                "select": ["service.name", "span.name", "kind", "status", "tier", "typed.key"]
            }]
        })
    };
    let counts = |answer: &Value, field: &str| -> Vec<(String, u64)> {
        answer["result"]["top"][field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                let value = v["value"].as_str().unwrap().to_string();
                (value, v["count"].as_u64().unwrap())
            })
            .collect()
    };

    let found = answer(&telemetry, at, document(Value::Null)).await;
    assert_eq!(found["error"], Value::Null, "{found}");
    assert_eq!(found["result"]["matched"], TRACES);
    // A trace whose two spans carry one value counts once for it.
    for (field, expected) in [
        ("service.name", vec![("shop", TRACES)]),
        (
            "span.name",
            vec![("GET /", TRACES), ("typed request", TRACES / 4)],
        ),
        ("kind", vec![("server", TRACES), ("internal", TRACES / 4)]),
        (
            "status",
            vec![("unset", TRACES / 40 * 37), ("error", TRACES / 5)],
        ),
        (
            "tier",
            vec![("basic", TRACES / 3 * 2), ("gold", TRACES / 3)],
        ),
        ("typed.key", vec![("usual", TRACES / 4 - 10), ("rare", 10)]),
    ] {
        let expected: Vec<(String, u64)> =
            expected.iter().map(|(v, c)| (v.to_string(), *c)).collect();
        assert_eq!(counts(&found, field), expected, "{field}");
    }

    let found = answer(&telemetry, at, document(json!("status = 'error'"))).await;
    assert_eq!(found["error"], Value::Null, "{found}");
    assert_eq!(found["result"]["matched"], TRACES / 5);
    assert_eq!(
        counts(&found, "service.name"),
        [("shop".to_string(), TRACES / 5)]
    );
    assert_eq!(
        counts(&found, "tier"),
        [
            ("basic".to_string(), TRACES / 15),
            ("gold".to_string(), TRACES / 30)
        ]
    );

    // A reader's own limit on groups refuses the read. It never counts some of the traces.
    let limit = vec![("max_rows_to_group_by".to_string(), "1000".to_string())];
    let limited = ClickHouseTelemetry::scoped(admin.clone(), ReadScope::single(db), limit).unwrap();
    let limited = Telemetry::new(Arc::new(limited)).with_encodings(encodings);
    let start = at - TimeDelta::hours(1);
    let found = outcome_from(&limited, at, start, document(Value::Null)).await;
    let error = found["error"].as_str().unwrap_or_default();
    assert!(error.contains("TOO_MANY_ROWS"), "{found}");
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

/// Nine traces in threes by duration: 2, 9 and 10 ms, which sort another way as text. Each trace
/// holds two OpenTelemetry spans of that duration, or five when it's 10 ms, and the last three also
/// an Observation span of it. Only a span from before the range has a value for `gone`.
#[tokio::test]
#[ignore]
async fn tied_numbers_a_limit_and_empty_fields_read_as_documented() {
    let db = "struct_api_trace_fields_edges";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let start = at.timestamp_micros();
    let (id, encoding) = encoding_id(1);
    let ms = "[2, 9, 10][number % 3 + 1]";
    for statement in [
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(encoding, &[("typed.key".to_string(), "string")], -1)
        ),
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, Duration, \
             SpanAttributes) \
             SELECT fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), 'shop', \
             lower(hex(sipHash128(number))), toString(copy), {ms} * 1000000, \
             map('tier', if(number < 3, 'gold', 'basic'), 'blank', '') \
             FROM numbers(9) ARRAY JOIN range(if(number % 3 = 2, 5, 2)) AS copy"
        ),
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, \
             SpanAttributes) VALUES (fromUnixTimestamp64Micro({start} - 7200000000, 'UTC'), \
             'shop', 'before', '1', map('gone', 'x'))"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, Contributions, Timestamp, \
             Duration, TraceId, SpanId, StatePack, Str1) \
             SELECT 'shop', {encoding}, 1, fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), \
             {ms} * 1000000, sipHash128(number), reinterpretAsFixedString(number + 1), 0, 'seen' \
             FROM numbers(6, 3)"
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
    let document = |filter: Value| {
        json!({
            "result": "fields", "count": "traces",
            "queries": [{
                "name": "spans", "signal": "traces", "filter": filter, "limit": 2,
                "select": ["duration", "tier", "typed.key", "blank", "gone"]
            }]
        })
    };

    let found = answer(&telemetry, at, document(Value::Null)).await;
    let top = |value: &str, count: u64, share: f64| json!({"value": value, "count": count, "share": share});
    assert_eq!(
        found["result"],
        json!({
            "matched": 9,
            "fields": {
                "duration": ["2", "9"], "tier": ["basic", "gold"], "typed.key": ["seen"],
                "blank": [], "gone": []
            },
            "top": {
                "duration": [top("2", 3, 0.3333), top("9", 3, 0.3333)],
                "tier": [top("basic", 6, 0.6667), top("gold", 3, 0.3333)],
                "typed.key": [top("seen", 3, 0.3333)],
                "blank": [], "gone": []
            },
            "truncated": true, "truncatedFields": ["duration"]
        })
    );

    let found = answer(&telemetry, at, document(json!("tier = 'none'"))).await;
    let none = json!({"duration": [], "tier": [], "typed.key": [], "blank": [], "gone": []});
    assert_eq!(
        found["result"],
        json!({"matched": 0, "fields": none, "top": none})
    );
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}
