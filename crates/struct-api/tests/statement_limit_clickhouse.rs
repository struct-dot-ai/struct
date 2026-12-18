//! Reads of typed Observation records whose final statements sit at ClickHouse's `max_query_size`,
//! against a real ClickHouse. Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test statement_limit_clickhouse -- --ignored --nocapture
//! ```
//!
//! A reader between the reads and the ClickHouse reader pads each statement that reads typed
//! records with a comment, so that what is sent, after the large array parameters move into the
//! request body and with the answer's `FORMAT` clause, is exactly as long as the reader allows or
//! one byte longer. A statement that isn't an estimate keeps room for the 17 bytes
//! `EXPLAIN ESTIMATE ` adds to it, so an estimate is padded to the limit itself. The final bytes of
//! each are what the ClickHouse reader says it would send.
//!
//! Catalogs of event encodings of nine fields: 2 and 130, which read each attribute by name; and
//! 140 and 4,096, which read them from lists of numbers that, with the encoding numbers, are large
//! enough to travel in the request body. Each is read three ways through the query route and a
//! monitor's check: a raw read ordered by time, which walks windows after an estimate; a count of
//! logs and events together; and an each-new-row check, with its wait for late rows. Each runs at
//! ClickHouse's default limit, with `max_query_size` raised in the reader's settings, and with it
//! raised by the settings profile of the reader's login, which the reader learns from ClickHouse.
//!
//! - At the limit, every read returns the rows, counts and cursors of a reader with no padding.
//! - One byte past it, every read fails with the reason and what to change, ClickHouse logs no
//!   statement that reads typed records, and an each-new-row check emits nothing and returns the
//!   cursor it was given.
//! - With either raised limit, a statement past the default limit is read.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{
    answer_document, bound, Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError,
    Telemetry, TelemetryReader,
};
use struct_api::time::FixedClock;
use struct_ql::interfaces::{NewRows, RowCursor};
use struct_ql::scope::ReadScope;
use struct_ql::{ConditionResult, Json, ReadRequest, ReadSummary, Row};
use struct_telemetry::ClickHouse;
use wide_support::{check_new_rows, connection, micros, slot_values, Spec, SLOT_COLUMNS};

const DATABASE: &str = "struct_api_statement_limit";
/// ClickHouse's default `max_query_size`, and the one the raised reader sends.
const DEFAULT_LIMIT: usize = 262_144;
const RAISED_LIMIT: usize = 300_000;
const ESTIMATE: &str = "EXPLAIN ESTIMATE ";
/// The most encodings a catalog here holds.
const ENCODINGS: usize = 4_096;
/// The catalogs read, by their encodings.
const CATALOGS: [usize; 4] = [2, 130, 140, ENCODINGS];
/// What a padding comment adds besides its filler: `\n/*` and `*/`.
const COMMENT: usize = 5;

/// The login whose settings profile raises `max_query_size` to [`RAISED_LIMIT`].
const PROFILED: (&str, &str) = ("struct_limit_profiled", "profiled-pass");

/// Where a raised `max_query_size` comes from: nowhere, the reader's own settings, or the settings
/// profile of the reader's login.
#[derive(Clone, Copy, Debug)]
enum Raised {
    No,
    Reader,
    Profile,
}

/// What one padded statement was.
#[derive(Clone, Debug)]
struct Sent {
    estimate: bool,
    /// The final bytes the ClickHouse reader sends, or would send.
    bytes: usize,
    /// Whether large array parameters moved into the request body, each placeholder rewritten to
    /// read its table.
    moved: bool,
    /// Whether it reads attributes from lists of numbers.
    lists: bool,
    refused: Option<String>,
}

/// A reader that pads each statement reading typed records so that its final bytes are `over`
/// bytes past what the ClickHouse reader under it allows: `limit` for an estimate, and `limit`
/// less the estimate's prefix for any other.
struct Padded {
    inner: ClickHouseTelemetry,
    limit: usize,
    over: usize,
    sent: Mutex<Vec<Sent>>,
}

impl Padded {
    /// The bytes the reader under this one would send for `read`: what its refusal of `read`,
    /// padded past any limit, says, less the padding.
    async fn final_bytes(&self, read: &Read) -> usize {
        let filler = RAISED_LIMIT + 1;
        let probe = Read {
            sql: format!("{}\n/*{}*/", read.sql, "x".repeat(filler)),
            ..read.clone()
        };
        let refused = self.inner.query_bound(&probe).await.unwrap_err();
        let message = &refused.error.message;
        let bytes: usize = message
            .split("would be ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{message}"));
        bytes - filler - COMMENT
    }

    /// `read`'s statement padded as this reader pads it, and what it is.
    async fn padded(&self, read: &Read) -> (String, Sent) {
        let estimate = read.sql.starts_with(ESTIMATE);
        let unpadded = self.final_bytes(read).await;
        let room = if estimate { 0 } else { ESTIMATE.len() };
        let target = self.limit + self.over - room;
        let filler = target
            .checked_sub(unpadded + COMMENT)
            .unwrap_or_else(|| panic!("a statement of {unpadded} bytes, past {target}"));
        let suffix = "\nFORMAT JSONCompactEachRowWithNamesAndTypes".len();
        let sent = Sent {
            estimate,
            bytes: target,
            moved: unpadded != read.sql.len() + suffix,
            lists: read.sql.contains("arraySlice("),
            refused: None,
        };
        (format!("{}\n/*{}*/", read.sql, "x".repeat(filler)), sent)
    }

    fn record(&self, mut sent: Sent, error: Option<&QueryReadError>) {
        sent.refused = error.map(|error| error.error.message.clone());
        self.sent.lock().unwrap().push(sent);
    }
}

/// Whether `sql` reads typed records.
fn typed(sql: &str) -> bool {
    sql.contains("obs_events")
}

#[async_trait]
impl TelemetryReader for Padded {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        if !typed(&request.sql) {
            return self.inner.query_summarized(request).await;
        }
        let (sql, sent) = self.padded(&bound(request)).await;
        let padded = ReadRequest {
            sql,
            ..request.clone()
        };
        let answer = self.inner.query_summarized(&padded).await;
        self.record(sent, answer.as_ref().err());
        answer
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        if !typed(&read.sql) {
            return self.inner.query_bound(read).await;
        }
        let (sql, sent) = self.padded(read).await;
        let padded = Read {
            sql,
            ..read.clone()
        };
        let answer = self.inner.query_bound(&padded).await;
        self.record(sent, answer.as_ref().err());
        answer
    }

    fn scope(&self) -> &ReadScope {
        self.inner.scope()
    }
}

/// The nine string fields of the `n`-th encoding: the same names in each.
fn fields(n: usize) -> Vec<(String, String)> {
    (0..9)
        .map(|i| (format!("shared.f{i}"), format!("event {n} field {i}")))
        .collect()
}

fn encoding(n: usize) -> (String, u64) {
    let mut bytes = [0u8; 32];
    bytes[0] = (n % 256) as u8;
    bytes[1] = (n / 256) as u8;
    bytes[2] = 0x51;
    bytes[31] = 0x5a;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    (hex, u64::from_le_bytes(first))
}

/// One event of each of [`ENCODINGS`] encodings, ten minutes before `now`, a millisecond apart,
/// and three plain logs among them; the encodings' definitions.
async fn store(admin: &ClickHouse, now: DateTime<Utc>) -> Vec<(String, String)> {
    let at = |n: usize| now - TimeDelta::minutes(10) + TimeDelta::milliseconds(n as i64);
    let rows: Vec<String> = (0..ENCODINGS)
        .map(|n| {
            let (_, number) = encoding(n);
            let specs: Vec<Spec> = fields(n)
                .into_iter()
                .map(|(_, text)| Spec {
                    kind: "string",
                    text,
                    state: 0,
                })
                .collect();
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {n}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (at(n) - TimeDelta::seconds(1)).timestamp_micros(),
                slot_values(&specs),
                at(n).timestamp_micros(),
            )
        })
        .collect();
    let execute = |sql: String| async move { admin.execute(&sql, &[]).await.unwrap() };
    execute(format!(
        "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
         ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
        rows.join(", ")
    ))
    .await;
    let bindings: Vec<String> = (0..ENCODINGS)
        .map(|n| {
            let (_, number) = encoding(n);
            format!("({number}, {number}, 'limit.obs.{n}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    execute(format!(
        "INSERT INTO {DATABASE}.observation_bindings VALUES {}",
        bindings.join(", ")
    ))
    .await;
    execute(format!(
        "INSERT INTO {DATABASE}.observation_resources VALUES \
         (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
    ))
    .await;
    for i in 0..3 {
        execute(format!(
            "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, Body, LogAttributes) \
             VALUES (fromUnixTimestamp64Micro({}, 'UTC'), 'wide-shop', 'plain {i}', map())",
            (at(i * 7) - TimeDelta::milliseconds(500)).timestamp_micros()
        ))
        .await;
    }
    (0..ENCODINGS)
        .map(|n| {
            let fields: Vec<Value> = fields(n)
                .into_iter()
                .map(|(name, _)| json!({"name": name, "type": "string"}))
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

/// What the three reads returned: the raw page's rows and cursor, the count, and the check's
/// rows and cursor; or each one's error.
#[derive(Debug, PartialEq)]
struct Answers {
    page: Result<(Value, Value), String>,
    count: Result<Value, String>,
    check: Result<(usize, Option<RowCursor>), String>,
}

async fn route(telemetry: &Telemetry, now: DateTime<Utc>, query: Value) -> Result<Value, String> {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut document = json!({
        "version": "struct-condition/1", "kind": "query",
        "range": {"start": rfc(now - TimeDelta::hours(1)), "end": rfc(now)},
    });
    for (key, value) in query.as_object().unwrap() {
        document[key] = value.clone();
    }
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
        Value::Null => Ok(answer["result"].clone()),
        error => Err(error.to_string()),
    }
}

async fn answers(telemetry: &Telemetry, now: DateTime<Utc>) -> Answers {
    let page = route(
        telemetry,
        now,
        json!({"result": "raw", "queries": [{"name": "rows", "signal": "logs", "limit": 5,
               "filter": "service.name = 'wide-shop'", "select": ["body", "attributes"]}]}),
    )
    .await
    .map(|result| (result["rows"].clone(), result["nextCursor"].clone()));
    let count = route(
        telemetry,
        now,
        json!({"result": "scalar", "queries": [{"name": "A", "signal": "logs",
               "aggregation": "count()", "filter": "service.name = 'wide-shop'"}]}),
    )
    .await;
    let from = RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(15)),
        row_hash: None,
    };
    let checked: ConditionResult = check_new_rows(telemetry, now, Some(from.clone())).await;
    let check = match (checked.error, checked.new_rows) {
        (None, Some(rows)) => Ok((rows.rows.len(), rows.cursor)),
        (Some(error), new_rows) => {
            // A failed check emits nothing and leaves its cursor where it was.
            let unchanged = NewRows {
                rows: Vec::new(),
                cursor: Some(from),
            };
            assert_eq!(new_rows, Some(unchanged), "{error}");
            Err(error)
        }
        (None, None) => panic!("an each-new-row check without new rows"),
    };
    Answers { page, count, check }
}

#[derive(Deserialize)]
struct Logged {
    typed: u64,
}

/// How many statements reading typed records ClickHouse logged since `since`.
async fn typed_statements(admin: &ClickHouse, since: &str) -> u64 {
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let rows: Vec<Logged> = admin
        .rows(
            &format!(
                "SELECT count() AS typed FROM system.query_log WHERE type != 'QueryStart' \
                 AND (has(databases, '{DATABASE}') OR position(query, '{DATABASE}.') > 0) \
                 AND position(query, 'obs_events') > 0 \
                 AND position(query, 'system.query_log') = 0 \
                 AND event_time_microseconds >= toDateTime64('{since}', 6)"
            ),
            &[],
        )
        .await
        .unwrap();
    rows[0].typed
}

#[derive(Deserialize)]
struct ServerNow {
    at: String,
}

#[tokio::test]
#[ignore]
async fn typed_statements_at_the_query_size_are_read_and_one_byte_past_it_are_refused() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let encodings = store(&admin, now).await;
    // A login whose settings profile raises `max_query_size`; the reader sends no value of its own.
    let (user, password) = PROFILED;
    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!("DROP SETTINGS PROFILE IF EXISTS {user}_profile"),
        format!("CREATE USER {user} IDENTIFIED WITH plaintext_password BY '{password}'"),
        format!(
            "CREATE SETTINGS PROFILE {user}_profile SETTINGS max_query_size = {RAISED_LIMIT} \
             TO {user}"
        ),
        format!("GRANT SELECT ON {DATABASE}.* TO {user}"),
        format!("GRANT SELECT ON system.view_refreshes TO {user}"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let reader = |raised: Raised| match raised {
        Raised::No => ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE),
        Raised::Reader => ClickHouseTelemetry::scoped(
            ClickHouse::new(connection()).unwrap(),
            ReadScope::single(DATABASE),
            vec![("max_query_size".into(), RAISED_LIMIT.to_string())],
        )
        .unwrap(),
        Raised::Profile => {
            let mut login = connection();
            login.user = user.into();
            login.password = password.into();
            ClickHouseTelemetry::new(ClickHouse::new(login).unwrap(), DATABASE)
        }
    };
    let mut failures = Vec::new();
    let mut shapes = std::collections::BTreeSet::new();
    for count in CATALOGS {
        let catalog = Arc::new(StoredEncodings::new(1, encodings[..count].to_vec()));
        let reference = answers(
            &Telemetry::new(Arc::new(reader(Raised::No))).with_encodings(catalog.clone()),
            now,
        )
        .await;
        let (rows, _) = reference.page.as_ref().unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 5, "{count}: {rows}");
        // Every event is counted, whatever the catalog: a count reads no attribute.
        assert_eq!(
            reference.count.as_ref().unwrap()["rows"][0]["values"]["A"],
            json!((ENCODINGS + 3) as f64),
            "{count}"
        );
        let (checked, cursor) = reference.check.as_ref().unwrap();
        println!("{count} encodings: the check emitted {checked} rows, to {cursor:?}");
        assert!(*checked > 0 && cursor.is_some(), "{count}");
        for (raised, limit) in [
            (Raised::No, DEFAULT_LIMIT),
            (Raised::Reader, RAISED_LIMIT),
            (Raised::Profile, RAISED_LIMIT),
        ] {
            for over in [0, 1] {
                let padded = Arc::new(Padded {
                    inner: reader(raised),
                    limit,
                    over,
                    sent: Mutex::new(Vec::new()),
                });
                let since: Vec<ServerNow> = admin
                    .rows("SELECT toString(now64(6)) AS at", &[])
                    .await
                    .unwrap();
                let telemetry = Telemetry::new(padded.clone()).with_encodings(catalog.clone());
                let answered = answers(&telemetry, now).await;
                let typed = typed_statements(&admin, &since[0].at).await;
                let sent = padded.sent.lock().unwrap().clone();
                let label = format!("{count} encodings, {raised:?}, limit {limit}, {over} past it");
                for s in &sent {
                    println!(
                        "{label}: {} of {} bytes{}{}{}",
                        if s.estimate { "estimate" } else { "statement" },
                        s.bytes,
                        if s.lists { ", lists" } else { "" },
                        if s.moved { ", arrays in the body" } else { "" },
                        if s.refused.is_some() { ", refused" } else { "" },
                    );
                }
                println!("{label}: ClickHouse logged {typed} typed statements");
                assert!(!sent.is_empty(), "{label}");
                shapes.insert((
                    count,
                    sent.iter().any(|s| s.lists),
                    sent.iter().any(|s| s.moved),
                ));
                if over == 0 {
                    if answered != reference {
                        failures.push(format!("{label}: {answered:?}"));
                    }
                    assert!(sent.iter().any(|s| s.estimate), "{label}");
                    assert!(sent.iter().all(|s| s.refused.is_none()), "{label}");
                    assert!(typed > 0, "{label}");
                } else {
                    let reason =
                        format!("past the {limit} bytes ClickHouse accepts (max_query_size)");
                    let fix = "filter the query to fewer Observation events or spans, select \
                               fewer attributes, or raise the max_query_size ClickHouse applies \
                               to the telemetry reader's login";
                    for error in [
                        answered.page.as_ref().err(),
                        answered.count.as_ref().err(),
                        answered.check.as_ref().err(),
                    ] {
                        let error = error.unwrap_or_else(|| panic!("{label}: {answered:?}"));
                        assert!(error.contains(&reason), "{label}: {error}");
                        assert!(error.contains(fix), "{label}: {error}");
                    }
                    assert!(sent.iter().all(|s| s.refused.is_some()), "{label}");
                    assert_eq!(typed, 0, "{label}");
                }
            }
        }
    }
    println!("catalogs (encodings, lists, arrays in the body): {shapes:?}");
    let expected = [
        (2, false, false),
        (130, false, false),
        (140, true, true),
        (ENCODINGS, true, true),
    ];
    assert_eq!(shapes, expected.into_iter().collect(), "{shapes:?}");
    assert!(failures.is_empty(), "{failures:#?}");
    admin
        .execute(&format!("DROP USER IF EXISTS {user}"), &[])
        .await
        .unwrap();
    admin
        .execute(
            &format!("DROP SETTINGS PROFILE IF EXISTS {user}_profile"),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
