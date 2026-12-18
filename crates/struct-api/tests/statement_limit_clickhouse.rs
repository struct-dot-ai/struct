//! Typed Observation reads through a login whose settings profile allows only short statements,
//! against a real ClickHouse. Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test statement_limit_clickhouse -- --ignored --nocapture
//! ```
//!
//! Two event encodings of nine fields, one event of each, read by a login whose `max_query_size`
//! is 6,000 bytes, less than a typed read's statement. ClickHouse refuses the statement, and the
//! reader says why and what to change: a raw read through the query route fails with that text,
//! and an each-new-row check fails with it, emits nothing and keeps its cursor. The same reads
//! through the default login return both events.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{answer_document, ClickHouseTelemetry, Telemetry};
use struct_api::time::FixedClock;
use struct_ql::interfaces::{NewRows, RowCursor};
use struct_ql::Json;
use struct_telemetry::ClickHouse;
use wide_support::{check_new_rows, connection, micros, slot_values, Spec, SLOT_COLUMNS};

const DATABASE: &str = "struct_api_statement_limit";
/// The login whose settings profile holds statements to [`SMALL_LIMIT`] bytes.
const SMALL: (&str, &str) = ("struct_limit_small", "small-pass");
const SMALL_LIMIT: usize = 6_000;
const ENCODINGS: usize = 2;
/// What the reader says of a statement ClickHouse refused as too long.
const TOO_LARGE: &str = "ClickHouse refused this read's statement as longer than the \
     max_query_size it applies to the telemetry reader's login; filter the query to fewer \
     Observation events or spans, select fewer attributes, or raise max_query_size for that login";

fn encoding(n: usize) -> (String, u64) {
    let mut bytes = [0u8; 32];
    bytes[0] = n as u8;
    bytes[2] = 0x51;
    bytes[31] = 0x5a;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    (hex, u64::from_le_bytes(first))
}

/// One event of each encoding, ten minutes before `now`, and their definitions.
async fn store(admin: &ClickHouse, now: DateTime<Utc>) -> Vec<(String, String)> {
    let execute = |sql: String| async move { admin.execute(&sql, &[]).await.unwrap() };
    for n in 0..ENCODINGS {
        let (_, number) = encoding(n);
        let at = now - TimeDelta::minutes(10) + TimeDelta::milliseconds(n as i64);
        let specs: Vec<Spec> = (0..9)
            .map(|i| Spec {
                kind: "string",
                text: format!("event {n} field {i}"),
                state: 0,
            })
            .collect();
        execute(format!(
            "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
             ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES \
             ('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
             unhex('00112233445566778899aabbccddeeff'), {n}, {}, \
             fromUnixTimestamp64Micro({}, 'UTC'))",
            (at - TimeDelta::seconds(1)).timestamp_micros(),
            slot_values(&specs),
            at.timestamp_micros(),
        ))
        .await;
        execute(format!(
            "INSERT INTO {DATABASE}.observation_bindings VALUES \
             ({number}, {number}, 'limit.obs.{n}', '', 1, NULL, NULL, NULL, now())"
        ))
        .await;
    }
    execute(format!(
        "INSERT INTO {DATABASE}.observation_resources VALUES \
         (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
    ))
    .await;
    (0..ENCODINGS)
        .map(|n| {
            let fields: Vec<Value> = (0..9)
                .map(|i| json!({"name": format!("shared.f{i}"), "type": "string"}))
                .collect();
            let definition = json!({
                "definition_id": format!("def_limit_{n}"),
                "event_name": format!("limit.{n}"),
                "fields": fields,
                "kind": "event",
                "output_id": format!("out_limit_{n}"),
                "severity": "info",
                "static": [],
                "version": 1,
            });
            (encoding(n).0, definition.to_string())
        })
        .collect()
}

/// The query route's raw read of the hour's events: its rows, or its error.
async fn raw(telemetry: &Telemetry, now: DateTime<Utc>) -> Result<Value, String> {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let document = json!({
        "version": "struct-condition/1", "kind": "query", "result": "raw",
        "range": {"start": rfc(now - TimeDelta::hours(1)), "end": rfc(now)},
        "queries": [{"name": "rows", "signal": "logs", "limit": 5,
                     "filter": "service.name = 'wide-shop'", "select": ["attributes"]}],
    });
    let answer = answer_document(
        telemetry,
        Arc::new(FixedClock::new(now)),
        "wide",
        Json::parse(&document.to_string()).unwrap(),
    )
    .await
    .unwrap();
    let answer = serde_json::to_value(&answer).unwrap();
    match &answer["error"] {
        Value::Null => Ok(answer["result"]["rows"].clone()),
        Value::String(error) => Err(error.clone()),
        other => panic!("{other}"),
    }
}

#[tokio::test]
#[ignore]
async fn a_statement_past_the_login_s_query_size_fails_with_what_to_change() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let encodings = Arc::new(StoredEncodings::new(1, store(&admin, now).await));
    let (user, password) = SMALL;
    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!("DROP SETTINGS PROFILE IF EXISTS {user}_profile"),
        format!("CREATE USER {user} IDENTIFIED WITH plaintext_password BY '{password}'"),
        format!(
            "CREATE SETTINGS PROFILE {user}_profile SETTINGS max_query_size = {SMALL_LIMIT} \
             TO {user}"
        ),
        format!("GRANT SELECT ON {DATABASE}.* TO {user}"),
        format!("GRANT SELECT ON system.view_refreshes TO {user}"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let telemetry = |small: bool| {
        let mut login = connection();
        if small {
            login.user = user.into();
            login.password = password.into();
        }
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(
            ClickHouse::new(login).unwrap(),
            DATABASE,
        )))
        .with_encodings(encodings.clone())
    };
    let from = RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(15)),
        row_hash: None,
    };

    // The default login reads both events.
    let rows = raw(&telemetry(false), now).await.unwrap();
    assert_eq!(rows.as_array().unwrap().len(), ENCODINGS, "{rows}");
    let checked = check_new_rows(&telemetry(false), now, Some(from.clone())).await;
    assert_eq!(checked.error, None);
    assert_eq!(checked.new_rows.unwrap().rows.len(), ENCODINGS);

    // The small login's statements are refused, and the reads say why.
    let error = raw(&telemetry(true), now).await.unwrap_err();
    println!("raw read: {error}");
    assert_eq!(error, format!("a query failed: {TOO_LARGE}"));
    let checked = check_new_rows(&telemetry(true), now, Some(from.clone())).await;
    println!("each-new-row check: {:?}", checked.error);
    assert_eq!(checked.error, Some(format!("a query failed: {TOO_LARGE}")));
    assert_eq!(
        checked.new_rows,
        Some(NewRows {
            rows: Vec::new(),
            cursor: Some(from),
        })
    );

    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!("DROP SETTINGS PROFILE IF EXISTS {user}_profile"),
        format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
}
