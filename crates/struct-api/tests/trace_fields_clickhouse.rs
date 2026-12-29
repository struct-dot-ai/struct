//! Selected fields counted by trace, over more traces than a statement can hold IDs for, through the
//! query route on a disposable ClickHouse.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use wide_support::{answer, catalog_row, connection, encoding_id};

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
    let telemetry =
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(admin.clone(), db))).with_encodings(
            Arc::new(StoredEncodings::new(1, vec![(id, definition.to_string())])),
        );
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
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}
