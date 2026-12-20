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
use struct_ql::compile::observation::{set_tail_columns, ObservationCatalog, TailColumns};
use struct_ql::interfaces::RowCursor;
use struct_telemetry::ClickHouse;
use wide_support::{
    answer, catalog_row, check_new_rows, connection, encoding_id, micros, row_attributes,
};

const DATABASE: &str = "struct_api_narrow_reads_before_tail";
/// The first migration whose columns these reads must not need.
const TAIL_MIGRATION: u32 = 42;

/// `database` at every migration before [`TAIL_MIGRATION`]: no tail column anywhere. Its rollup
/// refreshes are stopped before any of them ran. A refresh at its minute's 30th second would mark
/// the minutes before as covered by a rollup computed before these tests write their rows, and the
/// reads would then count those minutes from the empty rollup instead of the rows.
async fn before_tail_columns(database: &str) -> ClickHouse {
    let admin = ClickHouse::new(connection()).unwrap();
    loop {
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
        let views: Vec<Value> = admin
            .rows(
                &format!("SELECT view FROM system.view_refreshes WHERE database = '{database}'"),
                &[],
            )
            .await
            .unwrap();
        assert!(!views.is_empty(), "the schema refreshes its rollups");
        for view in &views {
            let view = view["view"].as_str().unwrap();
            admin
                .execute(&format!("SYSTEM STOP VIEW {database}.`{view}`"), &[])
                .await
                .unwrap();
        }
        let refreshed: Vec<Value> = admin
            .rows(
                &format!(
                    "SELECT view FROM system.view_refreshes WHERE database = '{database}' \
                     AND (last_success_time IS NOT NULL OR status = 'Running')"
                ),
                &[],
            )
            .await
            .unwrap();
        if refreshed.is_empty() {
            break;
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
    // The exact 95th percentile of 10 and 30 ms is 30 ms; of 50 ms alone, 50 ms.
    for ((group, value), (status, ms)) in p95.iter().zip([("200", 30.0), ("500", 50.0)]) {
        assert!(group.contains(status), "{p95:?}");
        let value = value.as_f64().unwrap();
        assert!((value - ms).abs() < 1e-6, "{status}: {value} ms, {p95:?}");
    }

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
    let mut emitted: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            let attributes = row_attributes(row);
            (attributes["user"].clone(), attributes["status"].clone())
        })
        .collect();
    emitted.sort();
    let stored: Vec<(String, String)> = RECORDS
        .iter()
        .map(|(user, status, _)| (user.to_string(), status.to_string()))
        .collect();
    assert_eq!(emitted, stored, "each event once, with its fields");

    // Raw reads decode each record's refs from its typed columns, a span's from its contributions.
    for signal in ["logs", "traces"] {
        let page = answer(
            &telemetry,
            at,
            json!({"result": "raw", "queries": [{"name": "rows", "signal": signal,
                                                  "limit": 100, "select": ["attributes"]}]}),
        )
        .await;
        let rows = page["result"]["rows"]
            .as_array()
            .unwrap_or_else(|| panic!("{page}"));
        assert_eq!(rows.len(), RECORDS.len(), "{signal}: {page}");
        for row in rows {
            let refs = row["fields"]["attributes"]["struct.capture.refs"]
                .as_str()
                .unwrap_or_else(|| panic!("{signal}: {row}"));
            let definition = if signal == "logs" {
                "def_checkout"
            } else {
                "def_call"
            };
            assert!(refs.contains(definition), "{signal}: {refs}");
        }
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}

/// An event definition of nine int fields, `i1` to `i9`.
fn nine_field_definition() -> String {
    let fields: Vec<Value> = (1..=9)
        .map(|i| json!({"name": format!("i{i}"), "type": "int"}))
        .collect();
    json!({
        "definition_id": "def_nine", "event_name": "nine.done", "kind": "event",
        "output_id": "out_nine", "severity": "info", "static": [], "version": 1,
        "fields": fields,
    })
    .to_string()
}

/// One event of [`nine_field_definition`] holding `i` in field `i`: its ninth in the tail when the
/// table has one, else the row a writer without the tail would have left (eight fields).
async fn store_nine(admin: &ClickHouse, database: &str, at: DateTime<Utc>, tail: bool) {
    let (_, number) = encoding_id(9);
    let (columns, values) = if tail {
        (", TailStates, TailInts", ", [0], [9]")
    } else {
        ("", "")
    };
    let micros = at.timestamp_micros();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, StatePack, Int1, Int2, Int3, Int4, \
                 Int5, Int6, Int7, Int8{columns}, IngestedAt) VALUES ('wide-shop', {number}, \
                 {number}, 7, fromUnixTimestamp64Micro({micros}, 'UTC'), \
                 unhex('ffeeddccbbaa99887766554433221100'), 0, 0, 1, 2, 3, 4, 5, 6, 7, 8{values}, \
                 fromUnixTimestamp64Micro({micros}, 'UTC'))"
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES \
                 ({number}, {number}, 'nine.obs', '', 1, NULL, NULL, NULL, now())"
            ),
            &[],
        )
        .await
        .unwrap();
}

#[tokio::test]
#[ignore]
async fn a_nine_field_definition_is_left_out_without_tail_columns_and_read_with_them() {
    let database = format!("{DATABASE}_nine");
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let encodings = vec![
        (encoding_id(2).0, event_definition()),
        (encoding_id(3).0, span_definition()),
        (encoding_id(9).0, nine_field_definition()),
    ];
    let reader = |database: &str| {
        let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), database);
        Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, encodings.clone())))
    };
    let count = |n: f64| vec![(String::new(), json!(n))];
    let logs = |filter: &str| json!({"signal": "logs", "aggregation": "count()", "filter": filter});

    // Without the tail columns, every field takes a head slot as before the tail existed, so the
    // nine-int definition is left out with the warning a reader gave then, and each query shape
    // still runs.
    let (_, skipped) =
        ObservationCatalog::from_encodings_for(1, &encodings, TailColumns::Absent).unwrap();
    let warnings: Vec<String> = skipped.iter().map(|s| s.warning()).collect();
    assert_eq!(
        warnings,
        vec![format!(
            "Observation encoding {} can't be read as typed rows (more than 8 fields of one type)",
            &encoding_id(9).0[..16]
        )]
    );
    set_tail_columns(TailColumns::Absent);
    let admin = before_tail_columns(&database).await;
    store(&admin, &database, at - TimeDelta::minutes(2)).await;
    store_nine(&admin, &database, at - TimeDelta::minutes(2), false).await;
    let telemetry = reader(&database);
    assert_eq!(
        table(&telemetry, at, logs("status = 200")).await,
        count(2.0)
    );
    let mut left_out = logs("i1 = 1");
    left_out["name"] = json!("q");
    let page = answer(
        &telemetry,
        at,
        json!({"result": "table", "queries": [left_out]}),
    )
    .await;
    assert!(
        page["errors"][0]
            .as_str()
            .unwrap()
            .contains("unknown field 'i1'"),
        "{page}"
    );
    let grouped = json!({"signal": "logs", "aggregation": "count()", "groupBy": ["user"]});
    let groups = table(&telemetry, at, grouped).await;
    for (user, _, _) in RECORDS {
        assert!(
            groups.iter().any(|(group, _)| group.contains(user)),
            "{groups:?}"
        );
    }
    let traces = json!({"signal": "traces", "aggregation": "count()"});
    assert_eq!(table(&telemetry, at, traces).await, count(3.0));
    let p95 = json!({"signal": "traces", "aggregation": "p95(duration)",
                     "groupBy": ["http.status_code"]});
    assert_eq!(table(&telemetry, at, p95).await.len(), 2);
    let cursor = RowCursor {
        ingested_at: micros(at - TimeDelta::minutes(15)),
        row_hash: None,
    };
    let result = check_new_rows(&telemetry, at, Some(cursor.clone())).await;
    assert_eq!(result.error, None);
    let rows = result.new_rows.unwrap().rows;
    // The nine-field event is still a row, with none of its fields read.
    assert_eq!(rows.len(), RECORDS.len() + 1, "{rows:?}");
    assert!(
        rows.iter()
            .all(|row| row_attributes(row).keys().all(|k| !k.starts_with('i'))),
        "{rows:?}"
    );

    // With them, at the schema's head, the definition is read, its ninth field from the tail.
    set_tail_columns(TailColumns::Available);
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    store(&admin, &database, at - TimeDelta::minutes(2)).await;
    store_nine(&admin, &database, at - TimeDelta::minutes(2), true).await;
    let telemetry = reader(&database);
    assert_eq!(table(&telemetry, at, logs("i9 = 9")).await, count(1.0));
    assert_eq!(
        table(&telemetry, at, logs("status = 200")).await,
        count(2.0)
    );
    let result = check_new_rows(&telemetry, at, Some(cursor)).await;
    assert_eq!(result.error, None);
    let rows = result.new_rows.unwrap().rows;
    assert_eq!(rows.len(), RECORDS.len() + 1, "{rows:?}");
    assert!(
        rows.iter()
            .any(|row| row_attributes(row).get("i9").map(String::as_str) == Some("9")),
        "{rows:?}"
    );
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}
