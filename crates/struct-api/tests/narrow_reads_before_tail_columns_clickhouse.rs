//! Reads of Observation events and spans whose definitions have at most eight fields name no tail
//! column, so they also run on a schema from before the tail columns (migration 0042), as an
//! installation that has not run it yet has. Against migrations 0001 to 0041 only: an event of two
//! fields and a span of two fields, then a log count, a log count filtered on a field, a log count
//! grouped by a field, a trace count, a trace duration p95 grouped by a field and an each-new-row
//! check each read them exactly. The live suites at the schema's head cover reads of the tail.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::interfaces::RowCursor;
use struct_telemetry::ClickHouse;
use wide_support::{answer, catalog_row, check_new_rows, connection, encoding_id, micros};

const DATABASE: &str = "struct_api_narrow_reads_before_tail";
/// The first migration whose columns these reads must not need.
const TAIL_MIGRATION: u32 = 42;

/// `database` at every migration before [`TAIL_MIGRATION`]: no tail column anywhere.
async fn before_tail_columns(database: &str) -> ClickHouse {
    let admin = ClickHouse::new(connection()).unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
    admin
        .execute(&format!("CREATE DATABASE {database}"), &[])
        .await
        .unwrap();
    for migration in struct_telemetry::migrations::all()
        .into_iter()
        .filter(|m| m.version < TAIL_MIGRATION)
    {
        for statement in migration.statements(database) {
            admin.execute(&statement, &[]).await.unwrap();
        }
    }
    let tail: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT table, name FROM system.columns WHERE database = '{database}' \
                 AND name LIKE 'Tail%'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(tail, Vec::<Value>::new(), "no tail column before 0042");
    admin
}

fn event_definition() -> String {
    json!({
        "definition_id": "def_checkout", "event_name": "checkout.done", "kind": "event",
        "output_id": "out_checkout", "severity": "info", "static": [], "version": 1,
        "fields": [{"name": "user", "type": "string"}, {"name": "status", "type": "int"}],
    })
    .to_string()
}

fn span_definition() -> String {
    json!({
        "definition_id": "def_call", "kind": "span", "output_id": "out_call", "static": [],
        "version": 1, "span_kind": "server", "span_name": {"literal": "call"},
        "fields": [{"name": "user.id", "type": "string"},
                   {"name": "http.status_code", "type": "int"}],
    })
    .to_string()
}

/// The users, statuses and span durations (ms) stored, one event and one span each.
const RECORDS: [(&str, i64, i64); 3] = [("ana", 200, 10), ("bo", 200, 30), ("cy", 500, 50)];

async fn store(admin: &ClickHouse, database: &str, at: DateTime<Utc>) -> (u64, u64) {
    let (_, event) = encoding_id(2);
    let (_, span) = encoding_id(3);
    let events: Vec<String> = RECORDS
        .iter()
        .enumerate()
        .map(|(i, (user, status, _))| {
            format!(
                "('wide-shop', {event}, {event}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {i}, 0, {status}, '{user}', \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (at + TimeDelta::seconds(i as i64)).timestamp_micros(),
                (at + TimeDelta::seconds(i as i64)).timestamp_micros(),
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, StatePack, Int1, Str1, IngestedAt) \
                 VALUES {}",
                events.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let spans: Vec<String> = RECORDS
        .iter()
        .enumerate()
        .map(|(i, (user, status, ms))| {
            format!(
                "('wide-shop', {span}, {span}, 7, 0, 1, fromUnixTimestamp64Micro({}, 'UTC'), \
                 {}, unhex('5bf92f3577b34da6a3ce929d0e0e473{i}'), unhex('00f067aa0ba902b{i}'), \
                 unhex('0000000000000000'), 1, 'Unset', '', 'complete', 'complete', 0, {status}, \
                 '{user}')",
                (at + TimeDelta::seconds(i as i64)).timestamp_micros(),
                ms * 1_000_000,
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_spans (ServiceName, EncodingId, BindingId, \
                 ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, \
                 ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
                 ContributionCompletion, StatePack, Int1, Str1) VALUES {}",
                spans.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES \
                 ({event}, {event}, 'checkout.obs', '', 1, NULL, NULL, NULL, now()), \
                 ({span}, {span}, 'call.obs', '', 1, NULL, NULL, NULL, now())"
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
    let span_fields = [
        ("user.id".to_string(), "string"),
        ("http.status_code".to_string(), "int"),
    ];
    let row = catalog_row(span, &span_fields, -1).replacen("'Internal', ''", "'Server', 'call'", 1);
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_encodings (EncodingId, SpanKind, \
                 SpanNameLiteral, SpanNameField, FieldNames, FieldSlots, StaticAttributes, \
                 LastSeen) VALUES {row}"
            ),
            &[],
        )
        .await
        .unwrap();
    (event, span)
}

/// Each row's group and its value of the one query, `q`.
async fn table(telemetry: &Telemetry, at: DateTime<Utc>, query: Value) -> Vec<(String, Value)> {
    let mut query = query;
    query["name"] = json!("q");
    let page = answer(
        telemetry,
        at,
        json!({"result": "table", "queries": [query]}),
    )
    .await;
    let rows = page["result"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{page}"));
    let mut out: Vec<(String, Value)> = rows
        .iter()
        .map(|row| {
            (
                row["group"].as_str().unwrap_or_default().to_string(),
                row["values"]["q"].clone(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[tokio::test]
#[ignore]
async fn reads_of_up_to_eight_fields_run_on_a_schema_without_tail_columns() {
    let admin = before_tail_columns(DATABASE).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    store(&admin, DATABASE, at - TimeDelta::minutes(2)).await;
    let encodings = vec![
        (encoding_id(2).0, event_definition()),
        (encoding_id(3).0, span_definition()),
    ];
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let count = |n: f64| json!(n);

    let logs = json!({"signal": "logs", "aggregation": "count()"});
    assert_eq!(
        table(&telemetry, at, logs).await,
        vec![(String::new(), count(3.0))]
    );
    let filtered = json!({"signal": "logs", "aggregation": "count()", "filter": "status = 200"});
    assert_eq!(
        table(&telemetry, at, filtered).await,
        vec![(String::new(), count(2.0))]
    );
    let grouped = json!({"signal": "logs", "aggregation": "count()", "groupBy": ["user"]});
    let groups = table(&telemetry, at, grouped).await;
    assert_eq!(groups.len(), 3, "{groups:?}");
    for ((group, value), (user, _, _)) in groups.iter().zip(RECORDS) {
        assert!(group.contains(user), "{groups:?}");
        assert_eq!(value, &count(1.0), "{groups:?}");
    }
    let traces = json!({"signal": "traces", "aggregation": "count()"});
    assert_eq!(
        table(&telemetry, at, traces).await,
        vec![(String::new(), count(3.0))]
    );
    let p95 = json!({"signal": "traces", "aggregation": "p95(duration)",
                     "groupBy": ["http.status_code"]});
    let p95 = table(&telemetry, at, p95).await;
    assert_eq!(p95.len(), 2, "{p95:?}");
    assert!(
        p95[0].0.contains("200") && p95[1].0.contains("500"),
        "{p95:?}"
    );
    assert!(
        p95.iter().all(|(_, v)| v.as_f64().is_some_and(|v| v > 0.0)),
        "{p95:?}"
    );

    let result = check_new_rows(
        &telemetry,
        at,
        Some(RowCursor {
            ingested_at: micros(at - TimeDelta::minutes(15)),
            row_hash: None,
        }),
    )
    .await;
    assert_eq!(result.error, None);
    let rows = result.new_rows.unwrap().rows;
    assert_eq!(rows.len(), RECORDS.len(), "{rows:?}");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
