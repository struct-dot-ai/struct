//! A raw result ordered by time read from a real ClickHouse through a reader whose read summaries
//! say each statement took 0.6 seconds to plan, past which its rows cost more time, or more bytes,
//! than they did: what dense data costs. Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test window_caps_clickhouse -- --ignored --test-threads 1 --nocapture
//! ```
//!
//! Three hours of logs, 500 records a second, and of one Observation event, 200 a second, with
//! records that match the filter among them, are read newest first two to a page: a page that
//! finds its rows in minutes and one that walks most of two hours. The reader sleeps for the time
//! its summaries say, so the document's budget runs down as the summaries spend it. Each case
//! makes one cap decide: the time a window's rows take, the bytes they read, and the time with no
//! summary from the estimate of the rest of the range, which then can't say what planning costs.
//! In each, every window but the first, a remainder that reaches the range's start and one held to
//! the first's width is sized within 2 GB and 6 seconds or half the time left, whichever is less,
//! give or take a granule of each source, which ClickHouse reads whole; and the pages and their
//! cursors are those a reader with ClickHouse's own summaries returns.
//!
//! A short budget: an hour of logs, 100,000 a minute, read through a reader that plans each
//! statement in 0.6 seconds and reads a minute's rows in half a second more, so the first minute's
//! time is within planning's variation and gives no rate. The newest minute holds no match and the
//! next holds four. A verification's run with 3.2 seconds, and the query route's call reaching its
//! first read with 3.2 of its 60 seconds left, each read the second minute alone, finish before
//! their deadline and return the reference's rows and cursor.
//!
//! A slow estimate: the same hour and costs with an estimate that takes 1.2 seconds, longer than
//! the first minute, and 20 seconds of budget. The first minute's time gives no rate, so the rest
//! is not read at once, which would take 30.1 seconds: the second window is at most four minutes,
//! and both reads finish before their deadline with the reference's rows and cursor.
//!
//! No rate at a whole window's time: the same hour, planning 0.1 seconds and a minute's rows 7.9
//! seconds, and an estimate that takes 6 seconds, with a minute's budget. The first minute's time
//! gives no rate while the next window may take exactly 6 seconds; it is held to a minute, as four
//! would take 31.7 seconds.
//!
//! A remainder of few rows: the newest two minutes hold 100,000 logs each and the 58 before them
//! 300,000, read through a reader that plans in 9 seconds and takes 70 microseconds a row, with an
//! estimate of the 400,000 rows left that takes 9 seconds, and 35 of the minute's seconds left
//! after it. The first minute's 16 seconds give no rate; read at once, the rest would take 37
//! seconds. The next window is held to a minute and the page ends there, within the minute.
//!
//! The reader stops each statement at its `max_execution_time`, as ClickHouse does, and in every
//! case no statement reaches it or the 30 seconds one may take.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::observations::telemetry::{Encodings, Ran as ObservationRan, Reads};
use struct_api::observations::MemoryObservations;
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{
    answer_document, bind_text, Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError,
    Telemetry, TelemetryReader,
};
use struct_api::time::FixedClock;
use struct_ql::scope::ReadScope;
use struct_ql::{Json, ReadRequest, ReadSummary, Row, SettingValue};
use struct_telemetry::ClickHouse;
use tokio::time::Instant;
use wide_support::{connection, encoding_id, slot_values, Spec, SLOT_COLUMNS};

const DATABASE: &str = "struct_api_window_caps";
/// The document's time budget, and the caps a window is sized within.
const BUDGET_SECONDS: f64 = 60.0;
const WINDOW_SECONDS: f64 = 6.0;
const WINDOW_BYTES: u64 = 2_000_000_000;
/// A granule of each source: ClickHouse reads whole granules, so a window reads up to one more of
/// each than the rows its width was sized for.
const GRANULE_ROWS: u32 = 2 * 8192;
/// The encoding's width in [`encoding_id`].
const WIDTH: usize = 2;
/// Minutes before the range's end of each record that matches, and whether it is an event.
const HITS: [(i64, bool); 4] = [(2, false), (4, true), (6, false), (60, true)];
/// The page that walks far: its third row.
const FAR: (i64, bool) = (115, false);

/// What the reader's summaries say a statement cost.
#[derive(Clone, Copy, Debug)]
struct Cost {
    /// Planning, whatever the statement reads.
    plan: Duration,
    /// Each row it read, in time and in bytes.
    row: Duration,
    row_bytes: u64,
    /// How long the estimate of the rest of the range takes: planning the same statements.
    estimate: Duration,
    /// Whether the estimate of the rest of the range says how long it took.
    estimate_said: bool,
}

/// One statement read through [`Paced`]: the window bounds it read within, the time left of
/// the budget when it was sent, and what its summary said.
#[derive(Clone, Debug)]
struct Sent {
    bounds: Vec<String>,
    left: f64,
    seconds: f64,
    bytes: u64,
}

/// A reader of ClickHouse whose summaries say what [`Cost`] says the read cost, and that takes
/// that long to answer.
struct Paced {
    inner: ClickHouseTelemetry,
    cost: Cost,
    deadline: Mutex<Option<Instant>>,
    sent: Mutex<Vec<Sent>>,
    /// The time left when each estimate of the rest was sent, and the seconds it took.
    estimates: Mutex<Vec<(f64, f64)>>,
    /// Time spent before the next read is sent, once: how a call arrives near its deadline.
    head_start: Mutex<Option<Duration>>,
    /// The statements that would have taken longer than their `max_execution_time`: what each
    /// would have taken and the limit it was sent with.
    timed_out: Mutex<Vec<(f64, f64)>>,
}

impl Paced {
    fn new(database: &str, cost: Cost) -> Paced {
        Paced {
            inner: ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), database),
            cost,
            deadline: Mutex::new(None),
            sent: Mutex::new(Vec::new()),
            estimates: Mutex::new(Vec::new()),
            head_start: Mutex::new(None),
            timed_out: Mutex::new(Vec::new()),
        }
    }
}

impl Paced {
    fn left(&self) -> f64 {
        let deadline = self.deadline.lock().unwrap().expect("a deadline");
        deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
    }
}

#[async_trait]
impl TelemetryReader for Paced {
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
        let head_start = self.head_start.lock().unwrap().take();
        if let Some(head_start) = head_start {
            tokio::time::sleep(head_start).await;
        }
        let started = Instant::now();
        let left = self.left();
        let (rows, said) = self.inner.query_summarized(request).await?;
        let estimate = request.sql.trim_start().starts_with("EXPLAIN ESTIMATE");
        // The plan's own estimates, after the run, are read cold; they cost the walk nothing.
        let planned = request.settings.iter().any(|(name, value)| {
            name == "use_query_condition_cache" && format!("{value:?}").contains('0')
        });
        if estimate && planned {
            return Ok((rows, said));
        }
        let Some(said) = said else {
            return Ok((rows, None));
        };
        let (seconds, bytes) = if estimate {
            (self.cost.estimate, 0)
        } else {
            (
                self.cost.plan + self.cost.row * said.read_rows as u32,
                said.read_rows * self.cost.row_bytes,
            )
        };
        // ClickHouse stops a statement at its `max_execution_time` (code 159).
        let limit = request
            .settings
            .iter()
            .find(|(name, _)| name == "max_execution_time")
            .and_then(|(_, value)| match value {
                SettingValue::Int(seconds) => Some(*seconds as f64),
                SettingValue::Float(seconds) => Some(*seconds),
                SettingValue::Str(text) => text.parse().ok(),
            });
        if let Some(limit) = limit.filter(|limit| seconds.as_secs_f64() > *limit) {
            tokio::time::sleep_until(started + Duration::from_secs_f64(limit)).await;
            self.timed_out
                .lock()
                .unwrap()
                .push((seconds.as_secs_f64(), limit));
            return Err(QueryReadError::server(
                Some(159),
                "Code: 159. DB::Exception: Timeout exceeded: elapsed past the limit. \
                 (TIMEOUT_EXCEEDED)",
            ));
        }
        tokio::time::sleep_until(started + seconds).await;
        if estimate {
            self.estimates
                .lock()
                .unwrap()
                .push((left, seconds.as_secs_f64()));
            let summary = self.cost.estimate_said.then_some(ReadSummary {
                read_rows: said.read_rows,
                read_bytes: said.read_bytes,
                elapsed_ns: seconds.as_nanos() as u64,
            });
            return Ok((rows, summary));
        }
        let mut bounds: Vec<String> = request
            .parameters
            .iter()
            .map(|(_, value)| bind_text(value))
            .filter(|text| text.len() >= 19 && text.as_bytes()[4] == b'-')
            .collect();
        bounds.sort();
        bounds.dedup();
        self.sent.lock().unwrap().push(Sent {
            bounds,
            left,
            seconds: seconds.as_secs_f64(),
            bytes,
        });
        Ok((
            rows,
            Some(ReadSummary {
                read_rows: said.read_rows,
                read_bytes: bytes,
                elapsed_ns: seconds.as_nanos() as u64,
            }),
        ))
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.inner.query_bound(read).await
    }

    fn scope(&self) -> &ReadScope {
        self.inner.scope()
    }
}

fn definition() -> String {
    json!({
        "definition_id": "def_caps",
        "event_name": "caps.event",
        "fields": [{"name": "hit", "type": "string"}, {"name": "other", "type": "string"}],
        "kind": "event",
        "output_id": "out_caps",
        "severity": "info",
        "static": [],
        "version": 1,
    })
    .to_string()
}

fn event_slots(hit: &str) -> String {
    slot_values(&[
        Spec {
            kind: "string",
            text: hit.into(),
            state: 0,
        },
        Spec {
            kind: "string",
            text: "yes".into(),
            state: 0,
        },
    ])
}

/// Three hours to `end` of records that don't match, and [`HITS`] and [`FAR`] that do.
async fn store(admin: &ClickHouse, end: DateTime<Utc>) {
    let micros = |at: DateTime<Utc>| at.timestamp_micros();
    let start = micros(end - TimeDelta::hours(3));
    // Every record holds a value 'yes', so no index of the attribute values skips a granule.
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, Body, LogAttributes) \
                 SELECT fromUnixTimestamp64Micro({start} + number * 2000, 'UTC'), 'caps', \
                 'noise', map('hit', 'no', 'other', 'yes') FROM numbers(5400000)"
            ),
            &[],
        )
        .await
        .unwrap();
    let (_, number) = encoding_id(WIDTH);
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) \
                 SELECT 'caps', {number}, {number}, 7, \
                 fromUnixTimestamp64Micro({start} + number * 5000, 'UTC'), \
                 unhex(lpad(hex(intDiv(number, 60000)), 32, '0')), number % 60000, {}, \
                 now64(6) FROM numbers(2160000)",
                event_slots("no")
            ),
            &[],
        )
        .await
        .unwrap();
    for (i, (minutes, event)) in HITS.iter().chain([&FAR]).enumerate() {
        let at = micros(end - TimeDelta::minutes(*minutes)) + 1_001;
        let sql = if *event {
            format!(
                "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES \
                 ('caps', {number}, {number}, 7, fromUnixTimestamp64Micro({at}, 'UTC'), \
                 unhex('ffeeddccbbaa99887766554433221100'), {i}, {}, now64(6))",
                event_slots("yes")
            )
        } else {
            format!(
                "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, Body, LogAttributes) \
                 VALUES (fromUnixTimestamp64Micro({at}, 'UTC'), 'caps', 'hit {i}', \
                 map('hit', 'yes'))"
            )
        };
        admin.execute(&sql, &[]).await.unwrap();
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_bindings VALUES \
                 ({number}, {number}, 'caps.obs', '', 1, NULL, NULL, NULL, now())"
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_resources VALUES \
                 (7, '', map('service.name', 'caps'), 'caps', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
}

/// The page of two after `cursor` of the records that match, newest first.
async fn page(telemetry: &Telemetry, end: DateTime<Utc>, cursor: Option<&Value>) -> Value {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut query = json!({"name": "hits", "signal": "logs", "limit": 2,
                           "filter": "service.name = 'caps' AND attributes.hit = 'yes'",
                           "select": ["timestamp", "body", "attributes.hit"]});
    if let Some(cursor) = cursor {
        query["cursor"] = cursor.clone();
    }
    let document = json!({
        "version": "struct-condition/1", "kind": "query", "result": "raw",
        "range": {"start": rfc(end - TimeDelta::hours(3)), "end": rfc(end)},
        "queries": [query],
    });
    let answer = answer_document(
        telemetry,
        Arc::new(FixedClock::new(end)),
        "caps",
        Json::parse(&document.to_string()).unwrap(),
    )
    .await
    .unwrap();
    let answer = serde_json::to_value(&answer).unwrap();
    assert_eq!(answer["error"], Value::Null, "{answer}");
    answer
}

/// What a page returns and where the next starts.
fn returned(answer: &Value) -> (Value, Value) {
    (
        answer["result"]["rows"].clone(),
        answer["result"]["nextCursor"].clone(),
    )
}

/// Each window's statements, in the order the walk read them: its bounds, the time left when it
/// was sized, its seconds and bytes.
fn windows(sent: &[Sent]) -> Vec<(Vec<String>, f64, f64, u64)> {
    let mut out: Vec<(Vec<String>, f64, f64, u64)> = Vec::new();
    for s in sent {
        match out.last_mut() {
            Some(last) if last.0 == s.bounds => {
                last.2 += s.seconds;
                last.3 += s.bytes;
            }
            _ => out.push((s.bounds.clone(), s.left, s.seconds, s.bytes)),
        }
    }
    out
}

#[tokio::test]
#[ignore]
async fn dense_windows_stay_within_the_time_and_byte_caps_and_page_as_clickhouse_s_own_summaries_do(
) {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let end = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    store(&admin, end).await;
    admin
        .execute(&format!("OPTIMIZE TABLE {DATABASE}.otel_logs FINAL"), &[])
        .await
        .unwrap();
    let encodings = vec![(encoding_id(WIDTH).0, definition())];
    let telemetry_of = |reader: Arc<dyn TelemetryReader>| {
        Telemetry::new(reader).with_encodings(Arc::new(StoredEncodings::new(1, encodings.clone())))
    };

    // The reference: ClickHouse's own summaries, where every window reads little.
    let reference = telemetry_of(Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        DATABASE,
    )));
    let first = page(&reference, end, None).await;
    let (first_rows, first_cursor) = returned(&first);
    let second = page(&reference, end, Some(&first_cursor)).await;
    let (second_rows, second_cursor) = returned(&second);
    let times = |rows: &Value| -> Vec<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                row["fields"]["attributes.hit"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    };
    println!("reference: {first_rows} / {second_rows}");
    assert_eq!(times(&first_rows), ["yes", "yes"]);
    assert_eq!(times(&second_rows), ["yes", "yes"]);

    let ms = Duration::from_millis;
    let us = Duration::from_micros;
    let cases = [
        (
            "time",
            Cost {
                plan: ms(300),
                estimate: ms(300),
                row: us(10),
                row_bytes: 100,
                estimate_said: true,
            },
        ),
        (
            "bytes",
            Cost {
                plan: ms(300),
                estimate: ms(300),
                row: us(1),
                row_bytes: 5_000,
                estimate_said: true,
            },
        ),
        (
            "time, no estimate summary",
            Cost {
                plan: ms(300),
                estimate: ms(300),
                row: us(10),
                row_bytes: 100,
                estimate_said: false,
            },
        ),
    ];
    let mut failures = Vec::new();
    for (what, cost) in cases {
        let paced = Arc::new(Paced::new(DATABASE, cost));
        let telemetry = telemetry_of(paced.clone());
        let mut pages = BTreeMap::new();
        for (name, cursor) in [("first", None), ("second", Some(&first_cursor))] {
            paced.sent.lock().unwrap().clear();
            *paced.deadline.lock().unwrap() =
                Some(Instant::now() + Duration::from_secs_f64(BUDGET_SECONDS));
            let answer = page(&telemetry, end, cursor).await;
            pages.insert(name, returned(&answer));
            let walked = windows(&paced.sent.lock().unwrap());
            let mut shrunk = false;
            let mut fullest = 0.0f64;
            let slack_seconds = (cost.row * GRANULE_ROWS).as_secs_f64();
            let slack_bytes = u64::from(GRANULE_ROWS) * cost.row_bytes;
            for (i, (bounds, left, seconds, bytes)) in walked.iter().enumerate() {
                let allowed = WINDOW_SECONDS.min(left / 2.0);
                // Not the first window, a remainder that reaches the range's start, or one held to
                // the first's minute.
                let ordinary = i != 0 && bounds.len() == 2 && {
                    let at = |text: &str| {
                        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").unwrap()
                    };
                    let (far, near) = (at(&bounds[0]), at(&bounds[1]));
                    far != (end - TimeDelta::hours(3)).naive_utc()
                        && near - far != TimeDelta::minutes(1)
                };
                if ordinary {
                    shrunk |= left / 2.0 < WINDOW_SECONDS;
                    fullest = fullest
                        .max(seconds / allowed)
                        .max(*bytes as f64 / WINDOW_BYTES as f64);
                }
                println!(
                    "{what}, {name} page, window {i}: {bounds:?}, {left:.2} s left, \
                     {seconds:.3} s of {allowed:.3}, {bytes} bytes"
                );
                if ordinary
                    && (*seconds > allowed + slack_seconds + 0.05
                        || *bytes > WINDOW_BYTES + slack_bytes)
                {
                    failures.push(format!(
                        "{what}, {name} page, window {i}: {seconds:.3} s of {allowed:.3}, \
                         {bytes} bytes"
                    ));
                }
            }
            println!(
                "{what}, {name} page: {} windows, shrunk {shrunk}",
                walked.len()
            );
            if name == "second" {
                // The cap decided some window, and the time cases ran the budget down past 12 s.
                assert!(
                    fullest > 0.8,
                    "{what}: the fullest window took {fullest:.2} of a cap"
                );
                assert_eq!(shrunk, what.starts_with("time"), "{what}");
            }
        }
        assert_eq!(
            pages["first"],
            (first_rows.clone(), first_cursor.clone()),
            "{what}"
        );
        assert_eq!(
            pages["second"],
            (second_rows.clone(), second_cursor.clone()),
            "{what}"
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}

const SHORT_DATABASE: &str = "struct_api_window_caps_short";
const SLOW_ESTIMATE_DATABASE: &str = "struct_api_window_caps_slow_estimate";
const NO_RATE_DATABASE: &str = "struct_api_window_caps_no_rate";
const FEW_ROWS_DATABASE: &str = "struct_api_window_caps_few_rows";
/// The logs of [`store_hour`] before its newest two minutes, 100,000 a minute.
const DENSE_OLDER_ROWS: u64 = 5_800_000;
/// The seconds ClickHouse lets one statement of a query document take.
const STATEMENT_SECONDS: f64 = 30.0;
/// The budget of a call that has little left: its first minute and the estimate of the rest leave
/// 1.5 seconds of it.
const SHORT_SECONDS: f64 = 3.2;

/// An hour to `end` of logs in `database`, none of which match: 100,000 a minute in the newest two
/// minutes and `older` spread evenly over the 58 before them. Four that match lie between 90 and
/// 110 seconds before `end`: the second minute the walk reads.
async fn store_hour(admin: &ClickHouse, database: &str, end: DateTime<Utc>, older: u64) {
    let start = (end - TimeDelta::hours(1)).timestamp_micros();
    let recent = (end - TimeDelta::minutes(2)).timestamp_micros();
    let step = (recent - start) / older as i64;
    for (from, step, rows) in [(start, step, older), (recent, 600, 200_000)] {
        admin
            .execute(
                &format!(
                    "INSERT INTO {database}.otel_logs (Timestamp, ServiceName, Body, \
                     LogAttributes) SELECT fromUnixTimestamp64Micro({from} + number * {step}, \
                     'UTC'), 'caps', 'noise', map('hit', 'no') FROM numbers({rows})"
                ),
                &[],
            )
            .await
            .unwrap();
    }
    for (i, seconds) in [90, 100, 105, 110].into_iter().enumerate() {
        let at = (end - TimeDelta::seconds(seconds)).timestamp_micros() + 1_001;
        admin
            .execute(
                &format!(
                    "INSERT INTO {database}.otel_logs (Timestamp, ServiceName, Body, \
                     LogAttributes) VALUES (fromUnixTimestamp64Micro({at}, 'UTC'), 'caps', \
                     'hit {i}', map('hit', 'yes'))"
                ),
                &[],
            )
            .await
            .unwrap();
    }
}

/// The first three records of the hour to `end` that match, newest first.
fn hour_document(end: DateTime<Utc>) -> Json {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let document = json!({
        "version": "struct-condition/1", "kind": "query", "result": "raw",
        "range": {"start": rfc(end - TimeDelta::hours(1)), "end": rfc(end)},
        "queries": [{"name": "hits", "signal": "logs", "limit": 3,
                     "filter": "service.name = 'caps' AND attributes.hit = 'yes'",
                     "select": ["timestamp", "body", "attributes.hit"]}],
    });
    Json::parse(&document.to_string()).unwrap()
}

/// What `paced` read: each window's bounds, the time left when it was sent and its seconds, and
/// each estimate's.
fn report(what: &str, paced: &Paced) {
    for (i, (bounds, left, seconds, bytes)) in
        windows(&paced.sent.lock().unwrap()).iter().enumerate()
    {
        println!("{what}, window {i}: {bounds:?}, {left:.2} s left, {seconds:.3} s, {bytes} bytes");
    }
    for (left, seconds) in paced.estimates.lock().unwrap().iter() {
        println!("{what}, estimate: {left:.2} s left, {seconds:.3} s");
    }
}

#[tokio::test]
#[ignore]
async fn a_window_whose_timing_is_all_planning_still_fits_a_short_budget() {
    // Planning takes 0.6 s, and a minute's 100,000 rows, 100 bytes each, half a second more: the
    // first minute's 1.1 s is within planning's variation of it and gives no rate. 3.2 seconds
    // leave 1.5 after the first minute and the estimate.
    let cost = Cost {
        plan: Duration::from_millis(600),
        estimate: Duration::from_millis(600),
        row: Duration::from_micros(5),
        row_bytes: 100,
        estimate_said: true,
    };
    walk_on_a_budget(SHORT_DATABASE, SHORT_SECONDS, cost, DENSE_OLDER_ROWS).await;
}

#[tokio::test]
#[ignore]
async fn an_estimate_slower_than_the_first_window_leaves_the_rest_in_bounded_windows() {
    // The same costs, with an estimate that takes 1.2 s, more than the whole first minute: its
    // time past planning is nothing and gives no rate, so the rest's time is unknown, not cheap.
    // Read at once, the 59 minutes would take 30.1 s of a 20 s budget.
    let cost = Cost {
        plan: Duration::from_millis(600),
        estimate: Duration::from_millis(1_200),
        row: Duration::from_micros(5),
        row_bytes: 100,
        estimate_said: true,
    };
    walk_on_a_budget(SLOW_ESTIMATE_DATABASE, 20.0, cost, DENSE_OLDER_ROWS).await;
}

#[tokio::test]
#[ignore]
async fn a_first_minute_that_gives_no_rate_holds_the_next_window_under_the_statement_limit() {
    // Planning takes 0.1 s and a minute's 100,000 rows, 100 bytes each, 7.9 s more: the first
    // minute reads 10 MB in about 8 s. The estimate of the rest counts 5.9 million rows and takes
    // 6 s, so the minute's time past it is within its variation and gives no rate. With a minute's
    // budget, the next window may take exactly 6 s: four minutes would take 31.7 s, past the 30 s
    // a statement may take, and the minute's whole time per microsecond holds it to a minute.
    let cost = Cost {
        plan: Duration::from_millis(100),
        estimate: Duration::from_secs(6),
        row: Duration::from_micros(79),
        row_bytes: 100,
        estimate_said: true,
    };
    walk_on_a_budget(NO_RATE_DATABASE, BUDGET_SECONDS, cost, DENSE_OLDER_ROWS).await;
}

#[tokio::test]
#[ignore]
async fn a_remainder_of_few_rows_still_keeps_its_window_under_the_statement_limit() {
    // Planning takes 9 s and each row 70 microseconds: the newest minute's 100,000 rows, 10 MB,
    // take 16 s. The rest holds 400,000 rows, the next minute's 100,000 and 300,000 over the 58
    // before it, and its estimate takes 9 s, so the minute's time past it is within its variation
    // and gives no rate. 35 s are left. Read at once, the rest would take 37 s, past the 30 s a
    // statement may take; the next window is held to a minute, 16 s, and the page ends there.
    let cost = Cost {
        plan: Duration::from_secs(9),
        estimate: Duration::from_secs(9),
        row: Duration::from_micros(70),
        row_bytes: 100,
        estimate_said: true,
    };
    walk_on_a_budget(FEW_ROWS_DATABASE, BUDGET_SECONDS, cost, 300_000).await;
}

/// An hour of [`store_hour`]'s logs in `database`, `older` before its newest two minutes, read through a reader that costs what `cost`
/// says, by a verification's run with `seconds` of budget and by the query route's call reaching
/// its first read with `seconds` of its 60 left. Each reads its second window no wider than four
/// minutes, returns the rows and cursor of a reader with ClickHouse's own summaries, and finishes
/// before its deadline.
async fn walk_on_a_budget(database: &str, seconds: f64, cost: Cost, older: u64) {
    let admin = clickhouse_support::fresh(&connection(), database, true).await;
    let end = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    store_hour(&admin, database, end, older).await;
    admin
        .execute(&format!("OPTIMIZE TABLE {database}.otel_logs FINAL"), &[])
        .await
        .unwrap();
    let document = hour_document(end);
    let now = struct_ql::Timestamp::from_unix_micros(end.timestamp_micros()).unwrap();
    let clock: Arc<dyn struct_api::time::Clock> = Arc::new(FixedClock::new(end));
    let encodings = Encodings::new(Arc::new(MemoryObservations::new(clock.clone())));
    let reads_of = |telemetry| Reads {
        telemetry,
        encodings: &encodings,
        installation: "caps",
        scope: ReadScope::single(database),
        routing: None,
    };
    let bounded = |what: &str, paced: &Paced| {
        let walked = windows(&paced.sent.lock().unwrap());
        assert!(walked.len() >= 2, "{what}: {walked:?}");
        let at = |text: &str| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").unwrap()
        };
        let second = &walked[1].0;
        let width = at(&second[1]) - at(&second[0]);
        assert!(width <= TimeDelta::minutes(4), "{what}: {second:?}");
        assert_eq!(paced.estimates.lock().unwrap().len(), 1, "{what}");
        let timed_out = paced.timed_out.lock().unwrap();
        assert!(timed_out.is_empty(), "{what}: {timed_out:?}");
        let sent = paced.sent.lock().unwrap();
        assert!(
            sent.iter().all(|s| s.seconds <= STATEMENT_SECONDS),
            "{what}: {sent:?}"
        );
    };

    // The reference: ClickHouse's own summaries and a whole budget.
    let reference = Telemetry::new(Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        database,
    )));
    let expected = reads_of(&reference)
        .run(&document, now, Duration::from_secs(60))
        .await
        .unwrap();
    let ObservationRan::Result(rows) = &expected else {
        panic!("{expected:?}");
    };
    println!("reference: {rows:?}");
    assert_eq!(
        format!("{rows:?}").matches("\"yes\"").count(),
        3,
        "{rows:?}"
    );

    // A verification's run with `seconds` of budget.
    let paced = Arc::new(Paced::new(database, cost));
    let telemetry = Telemetry::new(paced.clone());
    let budget = Duration::from_secs_f64(seconds);
    let started = Instant::now();
    *paced.deadline.lock().unwrap() = Some(started + budget);
    let ran = reads_of(&telemetry)
        .run(&document, now, budget)
        .await
        .unwrap();
    let took = started.elapsed();
    report("verification", &paced);
    println!("verification: {took:?} of {budget:?}");
    assert_eq!(ran, expected);
    assert!(took < budget, "{took:?}");
    bounded("verification", &paced);

    // The query route's call, arriving at its first read with `seconds` of its 60 left.
    let route = |telemetry: &Telemetry| {
        let telemetry = telemetry.clone();
        let clock = clock.clone();
        let document = document.clone();
        async move {
            let answer = answer_document(&telemetry, clock, "caps", document)
                .await
                .unwrap();
            let answer = serde_json::to_value(&answer).unwrap();
            assert_eq!(answer["error"], Value::Null, "{answer}");
            returned(&answer)
        }
    };
    let expected = route(&reference).await;
    let paced = Arc::new(Paced::new(database, cost));
    let telemetry = Telemetry::new(paced.clone());
    let budget = Duration::from_secs_f64(BUDGET_SECONDS);
    let started = Instant::now();
    *paced.deadline.lock().unwrap() = Some(started + budget);
    *paced.head_start.lock().unwrap() = Some(budget - Duration::from_secs_f64(seconds));
    let answered = route(&telemetry).await;
    let took = started.elapsed();
    report("route", &paced);
    println!("route: {took:?} of {budget:?}");
    assert_eq!(answered, expected);
    assert!(took < budget, "{took:?}");
    bounded("route", &paced);
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}
