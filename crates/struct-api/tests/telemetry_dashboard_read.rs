//! The open core's dashboard-read operation (`routes::answer_dashboard_read`): `POST
//! /api/telemetry/query` with the dashboard viewer's mark honoured, as the hosted route answers it.
//!
//! The mark's checks are held to what the hosted route's model (`TelemetryQueryRequest`) answers
//! for each mark here. A marked read runs over two readers that keep what each was asked: the
//! telemetry's own, and the one given for the run's own reads. A read without a mark is answered
//! byte for byte as the route answers it. Every stored read and row is synthetic.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::StatusCode;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case, INSTALLATION};
use struct_api::routes::answer_dashboard_read;
use struct_api::store::telemetry::encodings::Encodings;
use struct_api::store::telemetry::room::{with_room, Jitter, DEFAULT_ROOM_WAIT};
use struct_api::store::telemetry::{
    Arrival, MemoryTelemetry, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::time::{Clock, FixedClock};
use struct_api::validation::decode_body;
use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::limits::{ReadBudget, DASHBOARD_READ_BUDGET};
use struct_ql::rollups::{catalog_reads_in, cutovers_read_in};
use struct_ql::scope::ReadScope;
use struct_ql::{ReadRequest, ReadSummary, Row, RowValue, SettingValue, Timestamp};
use tokio::time::Instant;

/// One statement a reader was asked for, with the settings it was sent with.
type Asked = (String, Vec<(String, SettingValue)>);

/// Whether a statement reads the rollup catalog's views.
fn reads_catalog(sql: &str) -> bool {
    sql.contains(".rollup_") || sql.contains(".ingested_at_cutovers")
}

/// A reader that answers as `inner` does and keeps what it is asked. A statement that reads no
/// rollup catalog view fails with `failure` when one is set; otherwise its answer says it read
/// `rows_read` rows, when set.
struct Kept {
    inner: Arc<dyn TelemetryReader>,
    asked: Mutex<Vec<Asked>>,
    failure: Option<QueryReadError>,
    rows_read: Option<u64>,
}

impl Kept {
    fn new(inner: Arc<dyn TelemetryReader>) -> Kept {
        Kept {
            inner,
            asked: Mutex::new(Vec::new()),
            failure: None,
            rows_read: None,
        }
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl TelemetryReader for Kept {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.query_summarized(request).await.map(|(rows, _)| rows)
    }

    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        self.asked
            .lock()
            .unwrap()
            .push((request.sql.clone(), request.settings.clone()));
        if reads_catalog(&request.sql) {
            return self.inner.query(request).await.map(|rows| (rows, None));
        }
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        let rows = self.inner.query(request).await?;
        let summary = self.rows_read.map(|read_rows| ReadSummary {
            read_rows,
            read_bytes: 0,
            elapsed_ns: 0,
        });
        Ok((rows, summary))
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.inner.query_bound(read).await
    }

    fn scope(&self) -> &ReadScope {
        self.inner.scope()
    }
}

/// Telemetry that holds no rows, in `scope`. The rollup catalog's reads find each refresh in
/// `refreshes` (its view and its coverage end) and every recorded dimension change since 1970, or
/// never answer while `hold_catalog` is set; the first of them fails with `catalog_failure` when
/// one is set. Every other read answers no rows.
struct Empty {
    scope: ReadScope,
    refreshes: Vec<(&'static str, &'static str)>,
    hold_catalog: bool,
    catalog_failure: Mutex<Option<QueryReadError>>,
}

impl Empty {
    fn new() -> Empty {
        Empty {
            scope: ReadScope::single("default"),
            refreshes: Vec::new(),
            hold_catalog: false,
            catalog_failure: Mutex::new(None),
        }
    }
}

/// [`Empty`] whose rollups hold the last two days: R1's minutes up to 13:58 and R3's hours up to
/// 13:00.
fn covered() -> Empty {
    Empty {
        refreshes: vec![
            ("span_metrics_1m_refresh", "2026-12-03T13:58:00Z"),
            ("span_metrics_1h_refresh", "2026-12-03T13:00:00Z"),
        ],
        ..Empty::new()
    }
}

fn text(value: &str) -> RowValue {
    RowValue::Str(value.into())
}

fn time(value: &str) -> RowValue {
    RowValue::DateTime(Timestamp::parse_iso(value).unwrap())
}

#[async_trait]
impl TelemetryReader for Empty {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        if !reads_catalog(&request.sql) {
            return Ok(Vec::new());
        }
        if self.hold_catalog {
            std::future::pending::<()>().await;
        }
        if let Some(failure) = self.catalog_failure.lock().unwrap().take() {
            return Err(failure);
        }
        if request.sql.contains("rollup_refreshes") {
            return Ok(self
                .refreshes
                .iter()
                .map(|(view, until)| {
                    Row::new(vec![
                        ("view".into(), text(view)),
                        ("covered_until".into(), time(until)),
                    ])
                })
                .collect());
        }
        if request.sql.contains("rollup_dimension_changes") {
            let changes = [
                ("span_metrics", "http.response.status_code"),
                ("span_metrics", "resource.deployment.environment"),
                ("log_counts", "log.event_name"),
                ("span_metrics", "struct.capture.completion"),
            ];
            return Ok(changes
                .iter()
                .map(|(family, dimension)| {
                    Row::new(vec![
                        ("RollupFamily".into(), text(family)),
                        ("Dimension".into(), text(dimension)),
                        ("Since".into(), time("1970-01-01T00:00:00Z")),
                    ])
                })
                .collect());
        }
        Ok(Vec::new())
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

const NOW: &str = "2026-12-03T14:00:00Z";

fn clock_at(at: &str) -> Arc<dyn Clock> {
    let at = DateTime::parse_from_rfc3339(at)
        .unwrap()
        .with_timezone(&Utc);
    Arc::new(FixedClock::new(at))
}

/// The operation's answer to `body`, sent as it is written, under the standard budget: its status
/// and its body's bytes.
async fn read_raw(
    telemetry: &Telemetry,
    lane: Arc<dyn TelemetryReader>,
    body: &str,
    started: Instant,
) -> (StatusCode, Vec<u8>) {
    let (status, _, bytes) =
        read_under(telemetry, lane, DASHBOARD_READ_BUDGET, body, started).await;
    (status, bytes)
}

/// The operation's answer to `body`, sent as it is written, under `budget`: its status, its
/// `Retry-After` and its body's bytes.
async fn read_under(
    telemetry: &Telemetry,
    lane: Arc<dyn TelemetryReader>,
    budget: ReadBudget,
    body: &str,
    started: Instant,
) -> (StatusCode, Option<String>, Vec<u8>) {
    let value: Option<Value> = serde_json::from_str(body).ok();
    let response = answer_dashboard_read(
        telemetry,
        lane,
        budget,
        clock_at(NOW),
        INSTALLATION,
        value.as_ref(),
        body.as_bytes(),
        started,
    )
    .await;
    let status = response.status();
    let retry = response
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, retry, bytes.to_vec())
}

/// [`read_raw`], with the body read as JSON.
async fn read(
    telemetry: &Telemetry,
    lane: Arc<dyn TelemetryReader>,
    body: &str,
    started: Instant,
) -> (StatusCode, Value) {
    let (status, bytes) = read_raw(telemetry, lane, body, started).await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// A read of telemetry that holds nothing, with a reader of its own for the run.
async fn read_empty(body: &str) -> (StatusCode, Value) {
    let lane: Arc<dyn TelemetryReader> = Arc::new(Empty::new());
    read(
        &Telemetry::new(Arc::new(Empty::new())),
        lane,
        body,
        Instant::now(),
    )
    .await
}

const DOCUMENT: &str = r#"{"version": "struct-condition/1", "kind": "query", "range": {"last": "1h"}, "result": "scalar", "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}]}"#;
const BOUND_DOCUMENT: &str = r#"{"version": "struct-condition/1", "kind": "query", "range": {"last": "1h"}, "result": "scalar", "queries": [{"name": "A", "signal": "traces", "aggregation": "count()", "filter": "service.name = $v"}]}"#;
const VARIABLES: &str = r#"[{"name": "v", "field": "service.name", "value": "cart"}]"#;

fn marked(mark: &str) -> String {
    format!(r#"{{"document": {DOCUMENT}, "dashboard": {mark}}}"#)
}

fn marked_with_variables(mark: &str) -> String {
    format!(r#"{{"document": {BOUND_DOCUMENT}, "variables": {VARIABLES}, "dashboard": {mark}}}"#)
}

/// The hosted route's refusals of a mark, as its model answers them: each problem in the model's
/// order, a key the mark doesn't have in the order it was sent, and beside variables without the
/// values sent, a key the caller chose shown as `<key>`.
#[tokio::test]
async fn the_mark_is_checked_as_the_hosted_route_checks_it() {
    let refused = |detail: Value| json!({ "detail": detail });
    let at = |key: &str| json!(["body", "dashboard", key]);
    let not_an_object = |input: Value| {
        json!([{"type": "model_attributes_type", "loc": ["body", "dashboard"],
                "msg": "Input should be a valid dictionary or object to extract fields from", "input": input}])
    };
    let long_panel = "p".repeat(201);
    let pattern = json!({"pattern": "^[^\\x00]+$"});
    let pattern_msg = "String should match pattern '^[^\\x00]+$'";
    let cases: Vec<(String, Value)> = vec![
        (marked("false"), not_an_object(json!(false))),
        (marked("true"), not_an_object(json!(true))),
        (marked(r#""dash_1""#), not_an_object(json!("dash_1"))),
        (marked("0"), not_an_object(json!(0))),
        (marked(r#"["dash_1"]"#), not_an_object(json!(["dash_1"]))),
        (
            marked("{}"),
            json!([{"type": "missing", "loc": at("id"), "msg": "Field required", "input": {}}]),
        ),
        (
            marked(r#"{"id": 1}"#),
            json!([{"type": "string_type", "loc": at("id"), "msg": "Input should be a valid string", "input": 1}]),
        ),
        (
            marked(r#"{"id": ""}"#),
            json!([{"type": "string_too_short", "loc": at("id"),
                    "msg": "String should have at least 1 character", "input": "", "ctx": {"min_length": 1}}]),
        ),
        (
            marked(r#"{"id": "dash_1", "x": 1}"#),
            json!([{"type": "extra_forbidden", "loc": at("x"), "msg": "Extra inputs are not permitted", "input": 1}]),
        ),
        (
            marked_with_variables("false"),
            json!([{"type": "model_attributes_type", "loc": ["body", "dashboard"],
                    "msg": "Input should be a valid dictionary or object to extract fields from"}]),
        ),
        (
            marked_with_variables(r#"{"id": "dash_1", "x": 1}"#),
            json!([{"type": "extra_forbidden", "loc": ["body", "dashboard", "<key>"],
                    "msg": "Extra inputs are not permitted"}]),
        ),
        // The model's answers to the marks the recordings don't hold.
        (
            marked(&format!(r#"{{"id": "a", "panel": "{long_panel}"}}"#)),
            json!([{"type": "string_too_long", "loc": at("panel"),
                    "msg": "String should have at most 200 characters", "input": long_panel,
                    "ctx": {"max_length": 200}}]),
        ),
        (
            marked(r#"{"id": "a\u0000b"}"#),
            json!([{"type": "string_pattern_mismatch", "loc": at("id"), "msg": pattern_msg,
                    "input": "a\u{0}b", "ctx": pattern}]),
        ),
        (
            marked(r#"{"id": "dash_1", "panel": 3}"#),
            json!([{"type": "string_type", "loc": at("panel"), "msg": "Input should be a valid string", "input": 3}]),
        ),
        (
            marked(r#"{"id": null}"#),
            json!([{"type": "string_type", "loc": at("id"), "msg": "Input should be a valid string", "input": null}]),
        ),
        (
            marked(r#"{"id": "d", "b": 1, "a": 2, "b": 3}"#),
            json!([
                {"type": "extra_forbidden", "loc": at("b"), "msg": "Extra inputs are not permitted", "input": 3},
                {"type": "extra_forbidden", "loc": at("a"), "msg": "Extra inputs are not permitted", "input": 2}
            ]),
        ),
        (
            marked(r#"{"z": 1}"#),
            json!([
                {"type": "missing", "loc": at("id"), "msg": "Field required", "input": {"z": 1}},
                {"type": "extra_forbidden", "loc": at("z"), "msg": "Extra inputs are not permitted", "input": 1}
            ]),
        ),
        (
            r#"{"document": 5, "dashboard": false}"#.to_string(),
            json!([
                {"type": "dict_type", "loc": ["body", "document"], "msg": "Input should be a valid dictionary", "input": 5},
                {"type": "model_attributes_type", "loc": ["body", "dashboard"],
                 "msg": "Input should be a valid dictionary or object to extract fields from", "input": false}
            ]),
        ),
        (
            marked_with_variables(r#"{"id": "a\u0000b"}"#),
            json!([{"type": "string_pattern_mismatch", "loc": at("id"), "msg": pattern_msg}]),
        ),
        (
            marked_with_variables(r#"{"zz": 1, "panel": 2, "id": "x", "aa": 3}"#),
            json!([
                {"type": "string_type", "loc": at("panel"), "msg": "Input should be a valid string"},
                {"type": "extra_forbidden", "loc": ["body", "dashboard", "<key>"], "msg": "Extra inputs are not permitted"},
                {"type": "extra_forbidden", "loc": ["body", "dashboard", "<key>"], "msg": "Extra inputs are not permitted"}
            ]),
        ),
        (
            format!(
                r#"{{"document": {BOUND_DOCUMENT}, "variables": [{{"name": "v"}}], "dashboard": {{}}}}"#
            ),
            json!([
                {"type": "missing", "loc": ["body", "variables", 0, "field"], "msg": "Field required"},
                {"type": "missing", "loc": ["body", "variables", 0, "value"], "msg": "Field required"},
                {"type": "missing", "loc": at("id"), "msg": "Field required"}
            ]),
        ),
    ];
    for (body, detail) in cases {
        let (status, answer) = read_empty(&body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(answer, refused(detail), "{body}");
    }
}

/// The database the stored telemetry is read in.
const DATABASE: &str = "struct_dashboard_read";

/// The statement [`SERVER_SPANS`] reads, and its row estimate's.
const SERVER_SPANS_SQL: &str = "SELECT count() AS value FROM traces WHERE Timestamp >= {p0:DateTime64(9, 'UTC')} AND Timestamp < {p1:DateTime64(9, 'UTC')} AND SpanKind = {p2:String} AND CaptureCompletion != 'incomplete'";

/// Stored telemetry for a scalar count of the server spans over two hours ([`SERVER_SPANS`]): an
/// empty rollup catalog (no overflow, no refresh, a few dimension changes since 1970), 25 server
/// spans and a row estimate of 27. Its reads keep no settings, so they answer a statement sent with
/// the dashboard read budget's limits too.
fn server_spans() -> Value {
    let span_params = json!([
        ["p0", "2026-12-03 11:00:00.000000"],
        ["p1", "2026-12-03 13:00:00.000000"],
        ["p2", "Server"]
    ]);
    json!({
        "database": DATABASE,
        "reads": [
            {
                "sql": format!("SELECT RollupFamily, Dimension FROM {DATABASE}.rollup_overflow"),
                "parameters": [],
                "answer": "[\"RollupFamily\", \"Dimension\"]\n[\"LowCardinality(String)\", \"LowCardinality(String)\"]\n"
            },
            {
                "sql": format!("SELECT view, covered_until, last_success_time FROM {DATABASE}.rollup_refreshes"),
                "parameters": [],
                "answer": "[\"view\", \"covered_until\", \"last_success_time\"]\n[\"String\", \"Nullable(DateTime)\", \"Nullable(DateTime)\"]\n"
            },
            {
                "sql": format!("SELECT RollupFamily, Dimension, Since FROM {DATABASE}.rollup_dimension_changes"),
                "parameters": [],
                "answer": "[\"RollupFamily\", \"Dimension\", \"Since\"]\n[\"String\", \"String\", \"DateTime('UTC')\"]\n[\"log_counts\", \"log.event_name\", \"1970-01-01T00:00:00Z\"]\n[\"span_metrics\", \"http.response.status_code\", \"1970-01-01T00:00:00Z\"]\n[\"span_metrics\", \"resource.deployment.environment\", \"1970-01-01T00:00:00Z\"]\n[\"span_metrics\", \"struct.capture.completion\", \"1970-01-01T00:00:00Z\"]\n"
            },
            {
                "sql": format!("SELECT RawTable, Since FROM {DATABASE}.ingested_at_cutovers"),
                "parameters": [],
                "answer": "[\"RawTable\", \"Since\"]\n[\"String\", \"DateTime('UTC')\"]\n"
            },
            {
                "sql": SERVER_SPANS_SQL,
                "parameters": span_params.clone(),
                "answer": "[\"value\"]\n[\"UInt64\"]\n[\"25\"]\n"
            },
            {
                "sql": format!("EXPLAIN ESTIMATE {SERVER_SPANS_SQL}"),
                "parameters": span_params,
                "answer": format!("[\"database\", \"table\", \"parts\", \"rows\", \"marks\"]\n[\"String\", \"String\", \"UInt64\", \"UInt64\", \"UInt64\"]\n[\"{DATABASE}\", \"otel_traces\", \"1\", \"27\", \"1\"]\n")
            }
        ]
    })
}

fn memory(stored: &Value) -> Arc<dyn TelemetryReader> {
    let memory = MemoryTelemetry::default();
    memory.load(stored).unwrap();
    Arc::new(memory)
}

const SERVER_SPANS: &str = r#"{"version": "struct-condition/1", "kind": "query", "queries": [{"name": "A", "signal": "traces", "filter": "kind = 'server'", "aggregation": "count()"}], "range": {"start": "2026-12-03T11:00:00Z", "end": "2026-12-03T13:00:00Z"}, "result": "scalar"}"#;

fn setting<'a>(settings: &'a [(String, SettingValue)], name: &str) -> Option<&'a SettingValue> {
    settings
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// A marked read waits for no name check, runs its own reads through the reader it is given, each
/// under the dashboard read budget's limits (10 seconds, and 10,000,000 rows read for a traces
/// statement), and runs no row estimate: every `estimatedRows` is null, and the plan says the rows
/// ClickHouse reported the run's reads read. The rollup catalog is read by the telemetry's own
/// reader, as any read's is.
#[tokio::test]
async fn a_marked_read_runs_its_own_reads_through_its_reader_under_the_budget() {
    let stored = server_spans();
    let own = Arc::new(Kept::new(memory(&stored)));
    let lane = Arc::new(Kept {
        rows_read: Some(27),
        ..Kept::new(memory(&stored))
    });
    let telemetry = Telemetry::new(own.clone());
    let body = format!(
        r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1", "panel": "p1"}}}}"#
    );
    let (status, answer) = read(&telemetry, lane.clone(), &body, Instant::now()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer,
        json!({
            "ok": true,
            "errors": [],
            "parsedFilters": {"A": "kind = 'server'"},
            "evalTime": "2026-12-03T14:00:00+00:00",
            "range": null,
            "result": {"rows": [{"group": "", "values": {"A": 25.0}}], "ordered": false},
            "plan": {
                "queries": [{
                    "query": "A",
                    "source": "raw",
                    "estimatedRows": null,
                    "reason": "no rollup holds traces",
                    "segments": [{"source": "raw", "start": "2026-12-03T11:00:00Z",
                                  "end": "2026-12-03T13:00:00Z", "startInclusive": true,
                                  "endInclusive": false}]
                }],
                "estimatedRows": null,
                "summary": "A: raw rows (no rollup holds traces)",
                "readRows": 27
            },
            "error": null,
            "budgetStop": null,
            "stepWidened": null,
            "boundDocument": serde_json::from_str::<Value>(SERVER_SPANS).unwrap(),
            "namesUnchecked": null
        })
    );
    // The run's one read went through its own reader, with the budget's limits.
    let ran = lane.asked();
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(ran[0].0.starts_with("SELECT count() AS value FROM traces"));
    assert_eq!(
        setting(&ran[0].1, "max_execution_time"),
        Some(&SettingValue::Int(10))
    );
    assert_eq!(
        setting(&ran[0].1, "max_rows_to_read"),
        Some(&SettingValue::Int(10_000_000))
    );
    // The telemetry's own reader read the rollup catalog alone: no estimate, no data.
    let own_reads = own.asked();
    assert_eq!(own_reads.len(), 4, "{own_reads:?}");
    assert!(own_reads.iter().all(|(sql, _)| reads_catalog(sql)));
    assert!(lane
        .asked()
        .iter()
        .all(|(sql, _)| !sql.starts_with("EXPLAIN")));
}

/// With no read that said what it read, `readRows` is null.
#[tokio::test]
async fn a_marked_read_whose_reads_reported_nothing_has_no_read_rows() {
    let stored = server_spans();
    let telemetry = Telemetry::new(memory(&stored));
    let body = format!(r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1"}}}}"#);
    let (status, answer) = read(&telemetry, memory(&stored), &body, Instant::now()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["plan"]["readRows"], Value::Null);
    assert_eq!(answer["result"]["rows"][0]["values"]["A"], json!(25.0));
}

/// A statement the budget stopped answers 200 with `error` and `budgetStop`, which name the limit;
/// the plan still says where the read read, with no rows reported. Any other failure is the read's
/// error, as without a mark.
#[tokio::test]
async fn a_statement_the_budget_stopped_answers_its_limit() {
    let rows = QueryReadError::server(
        Some(158),
        "Code: 158. DB::Exception: Limit for rows (controlled by 'max_rows_to_read' setting) \
         exceeded, max rows: 10.00 million, current rows: 61.20 million. (TOO_MANY_ROWS)",
    );
    let time = QueryReadError::server(
        Some(159),
        "Code: 159. DB::Exception: Timeout exceeded: elapsed 10.000312 seconds, maximum: 10. \
         (TIMEOUT_EXCEEDED)",
    );
    let memory_limit = QueryReadError::server(
        Some(241),
        "Code: 241. DB::Exception: Memory limit (for query) exceeded. (MEMORY_LIMIT_EXCEEDED)",
    );
    let rows_message = "This read stopped at the dashboard limit of 10,000,000 rows read per \
                        statement. Narrow the time range or the filter.";
    let time_message = "This read stopped at the dashboard time limit: 10 s per statement, 15 s \
                        in all. Narrow the time range or the filter.";
    let stored = server_spans();
    for (failure, stop) in [
        (rows, Some(("rows", rows_message))),
        (time, Some(("time", time_message))),
        (memory_limit, None),
    ] {
        let lane = Arc::new(Kept {
            failure: Some(failure),
            ..Kept::new(memory(&stored))
        });
        let telemetry = Telemetry::new(memory(&stored));
        let body = format!(r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1"}}}}"#);
        let (status, answer) = read(&telemetry, lane, &body, Instant::now()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["ok"], json!(true));
        assert_eq!(answer["result"], Value::Null);
        assert_eq!(answer["plan"]["queries"][0]["source"], json!("raw"));
        assert_eq!(answer["plan"]["readRows"], Value::Null);
        match stop {
            Some((limit, message)) => {
                assert_eq!(answer["error"], json!(message));
                assert_eq!(
                    answer["budgetStop"],
                    json!({"code": "telemetry_query_over_budget", "limit": limit, "message": message})
                );
            }
            None => {
                assert!(answer["error"]
                    .as_str()
                    .unwrap()
                    .contains("MEMORY_LIMIT_EXCEEDED"));
                assert_eq!(answer["budgetStop"], Value::Null);
            }
        }
    }
}

/// The whole read stops 15 seconds after it started: a read with less than a second of that left
/// isn't sent, the rollup catalog's included, and the read stops at the time limit.
#[tokio::test]
async fn a_read_with_no_time_left_of_its_fifteen_seconds_stops_at_the_time_limit() {
    let stored = server_spans();
    let lane = Arc::new(Kept::new(memory(&stored)));
    let own = Arc::new(Kept::new(memory(&stored)));
    let telemetry = Telemetry::new(own.clone());
    let body = format!(r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1"}}}}"#);
    let started = Instant::now() - Duration::from_millis(14_500);
    let (status, answer) = read(&telemetry, lane.clone(), &body, started).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["budgetStop"]["limit"], json!("time"));
    assert!(lane.asked().is_empty(), "{:?}", lane.asked());
    assert!(own.asked().is_empty(), "{:?}", own.asked());
}

/// A rollup catalog read that outlasts the read's 15 seconds is its stop at the time limit, with no
/// plan entry and no rows reported.
#[tokio::test(start_paused = true)]
async fn a_catalog_read_past_the_fifteen_seconds_stops_the_read() {
    let telemetry = Telemetry::new(Arc::new(Empty {
        hold_catalog: true,
        ..Empty::new()
    }));
    let lane = Arc::new(Kept::new(Arc::new(Empty::new())));
    let started = Instant::now();
    let (status, answer) = read(&telemetry, lane.clone(), &marked(r#"{"id": "d"}"#), started).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(started.elapsed(), Duration::from_secs(15));
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(answer["budgetStop"]["limit"], json!("time"));
    assert_eq!(answer["plan"]["queries"], json!([]));
    assert_eq!(answer["plan"]["readRows"], Value::Null);
    assert!(lane.asked().is_empty());
}

/// Observation encodings at version 0 whose version never answers once `lane` was asked a
/// statement: the version read that follows a run's reads.
struct StallsAfterReads {
    lane: Arc<Kept>,
}

#[async_trait]
impl Encodings for StallsAfterReads {
    async fn version(&self) -> Result<i64, String> {
        if !self.lane.asked().is_empty() {
            std::future::pending::<()>().await;
        }
        Ok(0)
    }

    async fn load(&self) -> Result<Arc<ObservationCatalog>, String> {
        self.version().await?;
        Ok(Arc::new(ObservationCatalog::empty()))
    }

    async fn at(&self, _version: i64) -> Result<Arc<Vec<(String, String)>>, String> {
        Ok(Arc::new(Vec::new()))
    }
}

/// An encoding version read after the run's reads that outlasts the read's 15 seconds stops the
/// read at the time limit, with no result. The plan still says where the run read and the rows
/// ClickHouse reported reading, as the hosted route keeps every read the run planned
/// (`capture_plans`).
#[tokio::test(start_paused = true)]
async fn a_version_read_past_the_fifteen_seconds_keeps_the_plan_of_the_reads_before_it() {
    let stored = server_spans();
    let lane = Arc::new(Kept {
        rows_read: Some(27),
        ..Kept::new(memory(&stored))
    });
    let telemetry = Telemetry::new(memory(&stored))
        .with_encodings(Arc::new(StallsAfterReads { lane: lane.clone() }));
    let body = format!(r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1"}}}}"#);
    let (status, answer) = read(&telemetry, lane.clone(), &body, Instant::now()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(lane.asked().len(), 1, "{:?}", lane.asked());
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(answer["result"], Value::Null);
    assert_eq!(answer["budgetStop"]["limit"], json!("time"), "{answer}");
    assert_eq!(
        answer["plan"],
        json!({
            "queries": [{
                "query": "A",
                "source": "raw",
                "estimatedRows": null,
                "reason": "no rollup holds traces",
                "segments": [{"source": "raw", "start": "2026-12-03T11:00:00Z",
                              "end": "2026-12-03T13:00:00Z", "startInclusive": true,
                              "endInclusive": false}]
            }],
            "estimatedRows": null,
            "summary": "A: raw rows (no rollup holds traces)",
            "readRows": 27
        })
    );
}

/// A time series with more buckets per series than a dashboard draws is read at the finest wider
/// step that fits, and the answer says so; one that fits keeps its step.
#[tokio::test]
async fn a_time_series_past_the_buckets_a_dashboard_draws_is_read_at_a_wider_step() {
    let series = |step: &str| {
        marked(r#"{"id": "d"}"#).replace(
            DOCUMENT,
            &format!(
                r#"{{"version": "struct-condition/1", "kind": "query", "range": {{"last": "2d"}}, "result": "time_series", "step": "{step}", "queries": [{{"name": "A", "signal": "traces", "aggregation": "count()"}}]}}"#
            ),
        )
    };
    // The last 2 days, after their start up to now, touch 2,881 one-minute buckets (Python's
    // `series_step` for the same document and time).
    let (status, answer) = read_empty(&series("1m")).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["stepWidened"],
        json!({"step": "2m", "requestedStep": "1m", "requestedBuckets": 2881})
    );
    let (status, answer) = read_empty(&series("2m")).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["stepWidened"], Value::Null);
}

/// Each plan entry that read a rollup says from when the rollups it read hold its query's data.
#[tokio::test]
async fn an_entry_that_read_rollups_says_from_when_they_hold_its_data() {
    let telemetry = Telemetry::new(Arc::new(covered()));
    let body = marked(r#"{"id": "d"}"#).replace(r#""last": "1h""#, r#""last": "2d""#);
    let (status, answer) = read(&telemetry, Arc::new(covered()), &body, Instant::now()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let entry = &answer["plan"]["queries"][0];
    assert_eq!(entry["source"], json!("R3"), "{entry}");
    // R3 keeps a year from its first whole hour, and R1's minutes reach it.
    assert_eq!(
        entry["rollupsFrom"],
        json!("2025-12-03T14:00:00Z"),
        "{entry}"
    );
    // Read without a mark, the same entry has none.
    let unmarked = Telemetry::new(Arc::new(covered()));
    let (_, answer) = read(
        &unmarked,
        Arc::new(covered()),
        &format!(
            r#"{{"document": {}}}"#,
            DOCUMENT.replace(r#""last": "1h""#, r#""last": "2d""#)
        ),
        Instant::now(),
    )
    .await;
    assert_eq!(answer["plan"]["queries"][0]["source"], json!("R3"));
    assert_eq!(answer["plan"]["queries"][0].get("rollupsFrom"), None);
    assert_eq!(answer["plan"].get("readRows"), None);
}

/// A marked read waits for no name check: a name whose lookup hasn't answered yet is pending, and
/// the read runs anyway.
#[tokio::test]
async fn a_marked_read_waits_for_no_name_check() {
    let customer = |mark: &str| {
        let document = DOCUMENT.replace(
            r#""aggregation": "count()""#,
            r#""aggregation": "count()", "filter": "attributes.customer = 'acme'""#,
        );
        format!(r#"{{"document": {document}{mark}}}"#)
    };
    let (status, answer) = read_empty(&customer(r#", "dashboard": {"id": "d"}"#)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(
        answer["namesUnchecked"]["names"][0]["reason"],
        json!("pending"),
        "{answer}"
    );
    // Without a mark, the check waits for the lookup, which finds no such name.
    let (status, answer) = read_empty(&customer("")).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["namesUnchecked"], Value::Null, "{answer}");
    assert_eq!(answer["ok"], json!(false), "{answer}");
}

/// A reader for the run that reads another scope than the telemetry's is refused before anything
/// is read.
#[tokio::test]
async fn a_reader_of_another_scope_is_refused() {
    let lane = Arc::new(Kept::new(Arc::new(Empty {
        scope: ReadScope::single("another"),
        ..Empty::new()
    })));
    let telemetry = Telemetry::new(Arc::new(Empty::new()));
    let (status, _) = read(
        &telemetry,
        lane.clone(),
        &marked(r#"{"id": "d"}"#),
        Instant::now(),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(lane.asked().is_empty());
}

/// A wider budget than the standard one, as a caller may give for an expanded dashboard read: 15
/// seconds and 25,000,000 rows read a statement, 25 seconds in all.
const EXPANDED: ReadBudget = ReadBudget {
    statement_seconds: 15.0,
    statement_rows: 25_000_000,
    call_seconds: 25.0,
};

/// A marked read runs under the budget it is given: its statements carry that budget's limits, and
/// a stop names that budget's numbers in the hosted route's words, as the hosted route answers under
/// expanded limits.
#[tokio::test]
async fn a_marked_read_runs_under_the_budget_it_is_given_and_names_its_numbers() {
    let rows = QueryReadError::server(
        Some(158),
        "Code: 158. DB::Exception: Limit for rows (controlled by 'max_rows_to_read' setting) \
         exceeded, max rows: 25.00 million, current rows: 61.20 million. (TOO_MANY_ROWS)",
    );
    let time = QueryReadError::server(
        Some(159),
        "Code: 159. DB::Exception: Timeout exceeded: elapsed 15.000312 seconds, maximum: 15. \
         (TIMEOUT_EXCEEDED)",
    );
    let rows_message = "This read stopped at the dashboard limit of 25,000,000 rows read per \
                        statement. Narrow the time range or the filter.";
    let time_message = "This read stopped at the dashboard time limit: 15 s per statement, 25 s \
                        in all. Narrow the time range or the filter.";
    let stored = server_spans();
    let body = format!(r#"{{"document": {SERVER_SPANS}, "dashboard": {{"id": "dash_1"}}}}"#);
    for (failure, limit, message) in [(rows, "rows", rows_message), (time, "time", time_message)] {
        let lane = Arc::new(Kept {
            failure: Some(failure),
            ..Kept::new(memory(&stored))
        });
        let telemetry = Telemetry::new(memory(&stored));
        let (status, _, bytes) =
            read_under(&telemetry, lane.clone(), EXPANDED, &body, Instant::now()).await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["error"], json!(message));
        assert_eq!(
            answer["budgetStop"],
            json!({"code": "telemetry_query_over_budget", "limit": limit, "message": message})
        );
        let ran = lane.asked();
        assert_eq!(ran.len(), 1, "{ran:?}");
        assert_eq!(
            setting(&ran[0].1, "max_execution_time"),
            Some(&SettingValue::Int(15))
        );
        assert_eq!(
            setting(&ran[0].1, "max_rows_to_read"),
            Some(&SettingValue::Int(25_000_000))
        );
    }
}

/// Under the expanded budget, a rollup catalog read that outlasts the read's 25 seconds is its stop
/// at the time limit, in that budget's words.
#[tokio::test(start_paused = true)]
async fn a_catalog_read_past_its_budget_s_seconds_stops_the_read_in_that_budget_s_words() {
    let telemetry = Telemetry::new(Arc::new(Empty {
        hold_catalog: true,
        ..Empty::new()
    }));
    let lane = Arc::new(Kept::new(Arc::new(Empty::new())));
    let started = Instant::now();
    let (status, _, bytes) = read_under(
        &telemetry,
        lane.clone(),
        EXPANDED,
        &marked(r#"{"id": "d"}"#),
        started,
    )
    .await;
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(started.elapsed(), Duration::from_secs(25));
    assert_eq!(
        answer["budgetStop"]["message"],
        json!(
            "This read stopped at the dashboard time limit: 15 s per statement, 25 s in all. \
             Narrow the time range or the filter."
        )
    );
    assert!(lane.asked().is_empty());
}

/// [`DOCUMENT`] over the last two days, which R3's hours serve, with `mark` after it.
fn two_days(mark: &str) -> String {
    format!(
        r#"{{"document": {}{mark}}}"#,
        DOCUMENT.replace(r#""last": "1h""#, r#""last": "2d""#)
    )
}

/// The rollup catalog's statements `reader` was asked for, in order.
fn catalog_reads(reader: &Kept) -> Vec<Asked> {
    reader
        .asked()
        .into_iter()
        .filter(|(sql, _)| reads_catalog(sql))
        .collect()
}

/// A marked read's cold rollup catalog is read under its budget, as the hosted service reads it:
/// each of the three statements carries the budget's seconds, cut to what is left of the call, and
/// its rows, whatever the read's signal. A kept catalog is read again by no one: the next read,
/// marked or not, sends none of its statements. A read without a mark reads a cold catalog with the
/// catalog's own settings, as before. Under either budget.
#[tokio::test(start_paused = true)]
async fn a_cold_catalog_is_read_under_the_budget_and_a_kept_one_by_no_one() {
    let marked = two_days(r#", "dashboard": {"id": "d"}"#);
    let unmarked = two_days("");
    for (budget, seconds, rows) in [
        (DASHBOARD_READ_BUDGET, 10, 10_000_000),
        (EXPANDED, 15, 25_000_000),
    ] {
        for (left, sent) in [(budget.call_seconds, seconds), (7.0, 7)] {
            let own = Arc::new(Kept::new(Arc::new(covered())));
            let telemetry = Telemetry::new(own.clone());
            let started = Instant::now() - Duration::from_secs_f64(budget.call_seconds - left);
            let (status, _, bytes) =
                read_under(&telemetry, Arc::new(covered()), budget, &marked, started).await;
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                answer["plan"]["queries"][0]["source"],
                json!("R3"),
                "{answer}"
            );
            let catalog = catalog_reads(&own);
            assert_eq!(catalog.len(), 4, "{catalog:?}");
            for (_, settings) in &catalog {
                assert_eq!(
                    setting(settings, "max_execution_time"),
                    Some(&SettingValue::Int(sent)),
                    "{budget:?}, {left} s left"
                );
                assert_eq!(
                    setting(settings, "max_rows_to_read"),
                    Some(&SettingValue::Int(rows)),
                    "{budget:?}"
                );
            }
            for body in [&marked, &unmarked] {
                let (status, _, _) = read_under(
                    &telemetry,
                    Arc::new(covered()),
                    budget,
                    body,
                    Instant::now(),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
            }
            assert_eq!(catalog_reads(&own).len(), 4, "{budget:?}");
        }
    }
    let own = Arc::new(Kept::new(Arc::new(covered())));
    let telemetry = Telemetry::new(own.clone());
    let (status, _, _) = read_under(
        &telemetry,
        Arc::new(covered()),
        EXPANDED,
        &unmarked,
        Instant::now(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut expected = catalog_reads_in(&ReadScope::single("default"));
    expected.push(cutovers_read_in(&ReadScope::single("default")));
    assert_eq!(catalog_reads(&own), expected);
}

/// A cold catalog read the budget stops is the read's stop, as the hosted service answers it: 200
/// with `error` and `budgetStop` in the budget's words, no result, and a plan of no read, having
/// sent no statement of its own. The catalog keeps nothing: the next read, here one without a mark,
/// reads it again and plans from it whole, never from an empty catalog. Without a mark, the same
/// failure is the catalog's failure, as before, and no stop. Under either budget.
#[tokio::test]
async fn a_cold_catalog_the_budget_stops_is_the_read_s_stop_and_keeps_nothing() {
    let rows = |max: &str| {
        QueryReadError::server(
            Some(158),
            &format!(
                "Code: 158. DB::Exception: Limit for rows (controlled by 'max_rows_to_read' \
                 setting) exceeded, max rows: {max} million, current rows: 61.20 million. \
                 (TOO_MANY_ROWS)"
            ),
        )
    };
    let time = |seconds: &str| {
        QueryReadError::server(
            Some(159),
            &format!(
                "Code: 159. DB::Exception: Timeout exceeded: elapsed {seconds}.000312 seconds, \
                 maximum: {seconds}. (TIMEOUT_EXCEEDED)"
            ),
        )
    };
    let failing = |failure: QueryReadError| {
        Arc::new(Kept::new(Arc::new(Empty {
            catalog_failure: Mutex::new(Some(failure)),
            ..covered()
        })))
    };
    let marked = two_days(r#", "dashboard": {"id": "d"}"#);
    let unmarked = two_days("");
    for (budget, max, seconds, rows_message, time_message) in [
        (
            DASHBOARD_READ_BUDGET,
            "10.00",
            "10",
            "This read stopped at the dashboard limit of 10,000,000 rows read per statement. \
             Narrow the time range or the filter.",
            "This read stopped at the dashboard time limit: 10 s per statement, 15 s in all. \
             Narrow the time range or the filter.",
        ),
        (
            EXPANDED,
            "25.00",
            "15",
            "This read stopped at the dashboard limit of 25,000,000 rows read per statement. \
             Narrow the time range or the filter.",
            "This read stopped at the dashboard time limit: 15 s per statement, 25 s in all. \
             Narrow the time range or the filter.",
        ),
    ] {
        for (failure, limit, message) in [
            (rows(max), "rows", rows_message),
            (time(seconds), "time", time_message),
        ] {
            let own = failing(failure);
            let telemetry = Telemetry::new(own.clone());
            let lane = Arc::new(Kept::new(Arc::new(covered())));
            let (status, _, bytes) =
                read_under(&telemetry, lane.clone(), budget, &marked, Instant::now()).await;
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["ok"], json!(true));
            assert_eq!(answer["result"], Value::Null);
            assert_eq!(answer["error"], json!(message));
            assert_eq!(
                answer["budgetStop"],
                json!({"code": "telemetry_query_over_budget", "limit": limit, "message": message})
            );
            assert_eq!(answer["plan"]["queries"], json!([]));
            assert_eq!(answer["plan"]["readRows"], Value::Null);
            assert!(lane.asked().is_empty(), "{:?}", lane.asked());
            assert_eq!(catalog_reads(&own).len(), 1);
            let (status, _, bytes) =
                read_under(&telemetry, lane.clone(), budget, &unmarked, Instant::now()).await;
            let answer: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                answer["plan"]["queries"][0]["source"],
                json!("R3"),
                "{answer}"
            );
            assert_eq!(catalog_reads(&own).len(), 5);
        }
    }
    let telemetry = Telemetry::new(failing(rows("10.00")));
    let (status, _, bytes) = read_under(
        &telemetry,
        Arc::new(covered()),
        DASHBOARD_READ_BUDGET,
        &unmarked,
        Instant::now(),
    )
    .await;
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["error"], Value::Null);
    assert_eq!(
        answer["plan"]["queries"][0]["source"],
        json!("raw"),
        "{answer}"
    );
}

const AT_CAP: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user reader. \
                      Current: 4, maximum: 4. (TOO_MANY_SIMULTANEOUS_QUERIES)";

/// A reader for the run whose login stays full: every try of a statement refused at its query cap,
/// waited out as the ClickHouse reader waits (`room::with_room`), each pause its longest.
struct AtCap {
    scope: ReadScope,
    jitter: Jitter,
}

impl AtCap {
    fn new() -> AtCap {
        AtCap {
            scope: ReadScope::single("default"),
            jitter: Arc::new(|_, high| high),
        }
    }
}

#[async_trait]
impl TelemetryReader for AtCap {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        with_room(
            DEFAULT_ROOM_WAIT,
            &self.jitter,
            |_: &()| true,
            || async { Err(()) },
        )
        .await
        .map_err(|()| QueryReadError::server(Some(202), AT_CAP))
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

/// A read whose login stays at its query cap waits for room only while its budget still leaves a
/// whole statement to run, then answers 503 `telemetry_query_busy` with `Retry-After: 5`: 5 seconds
/// after it began under the standard budget (15 less 10), and 10 under the expanded one (25 less 15),
/// as the hosted service's admission waits.
#[tokio::test(start_paused = true)]
async fn a_read_waits_for_room_only_while_its_budget_leaves_a_whole_statement() {
    for (budget, waited) in [(DASHBOARD_READ_BUDGET, 5), (EXPANDED, 10)] {
        let telemetry = Telemetry::new(Arc::new(Empty::new()));
        let started = Instant::now();
        let (status, retry, bytes) = read_under(
            &telemetry,
            Arc::new(AtCap::new()),
            budget,
            &marked(r#"{"id": "d"}"#),
            started,
        )
        .await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
        assert_eq!(retry.as_deref(), Some("5"));
        assert_eq!(answer["detail"]["code"], json!("telemetry_query_busy"));
        assert_eq!(started.elapsed(), Duration::from_secs(waited), "{budget:?}");
    }
}

/// A budget whose seconds or rows aren't positive is refused before anything is read: ClickHouse
/// would take a limit of 0 for none.
#[tokio::test]
async fn a_budget_without_positive_seconds_and_rows_is_refused() {
    for budget in [
        ReadBudget {
            statement_rows: 0,
            ..DASHBOARD_READ_BUDGET
        },
        ReadBudget {
            statement_seconds: 0.0,
            ..DASHBOARD_READ_BUDGET
        },
        ReadBudget {
            call_seconds: -1.0,
            ..DASHBOARD_READ_BUDGET
        },
        ReadBudget {
            call_seconds: f64::NAN,
            ..DASHBOARD_READ_BUDGET
        },
        ReadBudget {
            statement_seconds: f64::INFINITY,
            ..DASHBOARD_READ_BUDGET
        },
    ] {
        let lane = Arc::new(Kept::new(Arc::new(Empty::new())));
        let telemetry = Telemetry::new(Arc::new(Empty::new()));
        let (status, _, _) = read_under(
            &telemetry,
            lane.clone(),
            budget,
            &marked(r#"{"id": "d"}"#),
            Instant::now(),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{budget:?}");
        assert!(lane.asked().is_empty());
    }
}

/// Requests without a mark (none, or `null`), each answered by the route over [`server_spans`]: a
/// read, a read beside variables, a monitor, a document the models refuse, a refused `sql` and an
/// empty body.
fn unmarked_requests() -> Vec<String> {
    let monitor = r#"{"version": "struct-condition/1", "kind": "monitor", "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}], "window": "15m", "cadence": "5m", "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 0}}"#;
    vec![
        format!(r#"{{"document": {SERVER_SPANS}}}"#),
        format!(r#"{{"document": {SERVER_SPANS}, "dashboard": null}}"#),
        format!(r#"{{"document": {BOUND_DOCUMENT}, "variables": {VARIABLES}, "dashboard": null}}"#),
        format!(r#"{{"document": {monitor}}}"#),
        r#"{"document": {"version": "struct-condition/1", "kind": "query", "result": "scalar"}}"#
            .to_owned(),
        r#"{"sql": "SELECT 1"}"#.to_owned(),
        String::new(),
    ]
}

/// A read without a mark is answered byte for byte as the route answers it, under either budget:
/// each of [`unmarked_requests`], run through both over the same stored telemetry, at the same time.
#[tokio::test]
async fn a_read_without_a_mark_is_answered_as_the_route_answers_it() {
    let stored = json!({ "telemetry": server_spans() });
    let now = "2026-12-03T14:00:00Z";
    let mut statuses = Vec::new();
    for raw in &unmarked_requests() {
        let case: Case = serde_json::from_value(json!({
            "name": raw,
            "route": "POST /api/telemetry/query",
            "source": "synthetic",
            "now": now,
            "credential": "admin",
            "request": {
                "method": "POST",
                "path": "/api/telemetry/query",
                "body": raw,
                "headers": {"content-type": "application/json"}
            },
            "response": {"status": 200},
            "stored": stored
        }))
        .unwrap();
        let routed = answer_reading(
            &case,
            Telemetry::for_cases(stored.get("telemetry")).unwrap(),
        )
        .await
        .unwrap();
        statuses.push(routed.status);
        let body = decode_body(Some("application/json"), raw.as_bytes()).unwrap();
        for budget in [DASHBOARD_READ_BUDGET, EXPANDED] {
            let telemetry = Telemetry::for_cases(stored.get("telemetry")).unwrap();
            let response = answer_dashboard_read(
                &telemetry,
                telemetry.reader.clone(),
                budget,
                clock_at(now),
                INSTALLATION,
                body.as_ref(),
                raw.as_bytes(),
                Instant::now(),
            )
            .await;
            assert_eq!(response.status().as_u16(), routed.status, "{raw}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                String::from_utf8_lossy(&bytes),
                String::from_utf8_lossy(&routed.body),
                "{raw}"
            );
        }
    }
    // The route ran the reads, and refused what it refuses.
    assert_eq!(statuses, [200, 200, 200, 200, 200, 422, 422]);
}

/// A marked read whose document raises with no read the budget stopped straight before it is the
/// document's to fix, as for a read without a mark: `ok: false` with the error, no `budgetStop` and
/// no plan. Here a metric with no samples: its type lookup answers, with no rows.
#[tokio::test]
async fn a_marked_read_that_raises_after_no_stopped_read_is_the_document_s_to_fix() {
    let body = marked(r#"{"id": "d"}"#).replace(
        DOCUMENT,
        r#"{"version": "struct-condition/1", "kind": "query", "range": {"last": "1h"}, "result": "scalar", "queries": [{"name": "A", "signal": "metrics", "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}}]}"#,
    );
    let (status, answer) = read_empty(&body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], json!(false), "{answer}");
    assert_eq!(answer["budgetStop"], Value::Null);
    assert_eq!(answer["error"], Value::Null);
    assert_eq!(answer["plan"], Value::Null);
    let errors = answer["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{answer}");
    assert!(
        errors[0]
            .as_str()
            .unwrap()
            .contains("unknown metric 'queue.depth'"),
        "{answer}"
    );
}
