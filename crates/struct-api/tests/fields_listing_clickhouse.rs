//! Full fields listings through the query route on a disposable ClickHouse.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::scope::ReadScope;
use struct_telemetry::ClickHouse;
use wide_support::{answer, catalog_row, connection, encoding_id};

fn reader(admin: &ClickHouse, db: &str, hidden: Vec<String>) -> Telemetry {
    let scope = ReadScope {
        hidden,
        ..ReadScope::single(db)
    };
    let reader = ClickHouseTelemetry::scoped(admin.clone(), scope, Vec::new()).unwrap();
    let mut definitions = Vec::new();
    for (index, kind) in [(1, "span"), (2, "event")] {
        let mut definition = json!({
            "kind": kind, "version": 1, "static": [],
            "definition_id": format!("def_{kind}"), "output_id": format!("out_{kind}"),
            "fields": [
                {"name":"typed.key","type":"string"},
                {"name":"private.typed","type":"string"},
                {"name":"absent","type":"string"}
            ]
        });
        if kind == "span" {
            definition["span_name"] = json!({"literal":"typed request"});
            definition["span_kind"] = json!("internal");
        } else {
            definition["event_name"] = json!("typed.event");
            definition["severity"] = json!("info");
        }
        definitions.push((encoding_id(index).0, definition.to_string()));
    }
    Telemetry::new(Arc::new(reader)).with_encodings(Arc::new(StoredEncodings::new(1, definitions)))
}

async fn seed_typed(admin: &ClickHouse, db: &str, at: &str, spans: u64) {
    let span = encoding_id(1).1;
    let event = encoding_id(2).1;
    let names = ["typed.key", "private.typed", "absent"].map(|n| (n.to_string(), "string"));
    for statement in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({span}, {span}, 'request', '', 1, NULL, NULL, NULL, now()), \
             ({event}, {event}, 'event', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('typed.host','host','private.owner','secret-owner'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(span, &names, -1)
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1, Str2) \
             SELECT 'typed', {span}, {span}, 7, 1, {at}, 100000000, sipHash128(number), \
             reinterpretAsFixedString(number + 1), 256, 'captured', 'secret-typed' FROM numbers({spans})"
        ),
        format!(
            "INSERT INTO {db}.observation_events (ServiceName, EncodingId, BindingId, ResourceId, \
             Timestamp, StatePack, Str1, Str2) SELECT 'typed', {event}, {event}, 7, {at}, \
             256, 'captured', 'secret-typed'"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
}

#[tokio::test]
#[ignore]
async fn listings_rank_visible_values_and_keep_capture_metadata_key_only() {
    let db = "struct_api_fields_visibility";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let time = format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros());
    seed_typed(&admin, db, &time, 1).await;
    let attributes = "map('private.key','secret-value','empty','','dup','first','dup','second', \
                      'color',['red','red','red','blue','blue','amber','green'][number+1])";
    let resource = "map('private.host','secret-host','host','one','host','two','blank','')";
    for statement in [
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, SpanAttributes, \
             ResourceAttributes, Duration) SELECT {time}, 'otel', if(number < 3, 'r', toString(number)), \
             toString(number), {attributes}, {resource}, [10,10,10,2,2,2,100][number+1] * 1000000 FROM numbers(7)"
        ),
        format!(
            "INSERT INTO {db}.otel_logs (Timestamp, ServiceName, LogAttributes, ResourceAttributes) \
             SELECT {time}, 'otel', {attributes}, {resource} FROM numbers(7)"
        ),
        format!(
            "INSERT INTO {db}.otel_metrics_gauge (ServiceName, MetricName, Attributes, ResourceAttributes, \
             StartTimeUnix, TimeUnix, Value) SELECT 'otel', 'queue.depth', \
             mapConcat({attributes}, map('timestamp','label')), {resource}, {time}, {time}, number FROM numbers(7)"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let single = reader(&admin, db, vec![]);
    let scoped = reader(&admin, db, vec!["private.".into()]);
    let mut rankings = Vec::new();
    for count in ["count()", "uniqExact(TraceId)"] {
        let rows: Vec<Value> = admin
            .rows(
                &format!(
                    "SELECT SpanAttributes['color'] AS color FROM {db}.otel_traces \
                     GROUP BY color ORDER BY {count} DESC, color LIMIT 3"
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
        rankings.push(json!([rows[0]["color"], rows[1]["color"]]));
    }
    assert_ne!(rankings[0], rankings[1]);
    for signal in ["traces", "logs", "metrics"] {
        let mut query = json!({"name":"A", "signal":signal, "limit":2});
        if signal == "metrics" {
            query["metric"] = json!({"metric":"queue.depth","time":"latest","space":"max"});
        } else {
            query["aggregation"] = json!("count()");
        }
        let mut doc = json!({"result":"fields","queries":[query]});
        let control = answer(&single, at, doc.clone()).await;
        let all = &control["result"]["fields"];
        assert_eq!(all["attributes.private.key"], json!(["secret-value"]));
        assert_eq!(all["resource.private.host"], json!(["secret-host"]));
        let page = answer(&scoped, at, doc.clone()).await;
        let result = &page["result"];
        let fields = &result["fields"];
        assert!(!result.to_string().contains("private."));
        assert!(!result.to_string().contains("secret-"));
        assert_eq!(fields["attributes.dup"], json!(["first"]));
        assert_eq!(fields["resource.host"], json!(["one"]));
        assert!(fields.get("attributes.empty").is_none());
        assert!(fields.get("resource.blank").is_none());
        assert!(fields.get("scope.version").is_none());
        assert_eq!(fields["attributes.color"], rankings[0]);
        let cut = result["truncatedFields"].as_array().unwrap();
        assert!(cut.contains(&json!("attributes.color")));
        assert!(!cut.contains(&json!("attributes.dup")));
        if signal == "metrics" {
            assert!(fields.get("timestamp").is_none());
            assert_eq!(fields["attributes.timestamp"], json!(["label"]));
            continue;
        }
        assert_eq!(all["attributes.private.typed"], json!(["secret-typed"]));
        assert_eq!(all["resource.private.owner"], json!(["secret-owner"]));
        assert_eq!(fields["attributes.typed.key"], json!(["captured"]));
        assert_eq!(fields["resource.typed.host"], json!(["host"]));
        assert_eq!(fields["attributes.struct.capture.refs"], json!([]));
        assert_eq!(fields["attributes.struct.capture.field_states"], json!([]));
        assert!(fields["timestamp"].is_array());
        if signal == "traces" {
            assert_eq!(fields["duration"], json!(["2", "10"]));
            assert!(cut.contains(&json!("duration")));
            doc["count"] = json!("traces");
            let distinct = answer(&scoped, at, doc).await;
            assert_eq!(
                distinct["result"]["fields"]["attributes.color"],
                rankings[1]
            );
        }
    }
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore]
async fn ten_spans_with_a_large_resource_catalog() {
    let db = "struct_api_fields_catalog";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let time = format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros());
    seed_typed(&admin, db, &time, 10).await;
    let telemetry = reader(&admin, db, vec![]);
    let document = json!({
        "result": "fields",
        "queries": [{
            "name": "A", "signal": "traces", "filter": "service.name = 'typed'",
            "aggregation": "count()"
        }]
    });
    let small = answer(&telemetry, at, document.clone()).await;
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.observation_resources SELECT number + 100, '', \
                 map('other', repeat(hex(reinterpretAsFixedString(number)), 512)), '', '', '', map(), now() \
                 FROM numbers(100000) SETTINGS max_block_size=1024"
            ),
            &[],
        )
        .await
        .unwrap();
    let page = answer(&telemetry, at, document).await;
    assert_eq!(page["result"], small["result"]);
    let fields = &page["result"]["fields"];
    assert_eq!(fields["resource.typed.host"], json!(["host"]));
    assert!(fields.get("resource.other").is_none());
    assert_eq!(fields["attributes.typed.key"], json!(["captured"]));
    if std::env::var_os("STRUCT_API_TEST_KEEP").is_none() {
        admin
            .execute(&format!("DROP DATABASE {db} SYNC"), &[])
            .await
            .unwrap();
    }
}
