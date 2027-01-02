//! The query route's runner over scripted telemetry: what the recorded hosted answers cannot show,
//! because they need a ClickHouse that refuses, fails or never answers at the right read. Each
//! runs `answer_document`, the route's own call, or the route itself.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, compare, Case, INSTALLATION};
use struct_api::store::telemetry::{
    answer_document, Arrival, QueryReadError, ReadError, Telemetry, TelemetryReader,
};
use struct_api::time::{Clock, FixedClock};
use struct_ql::{Json, ReadRequest, Row};

/// A ClickHouse that refuses every read for capacity (`TOO_MANY_SIMULTANEOUS_QUERIES`), as when
/// the reads' login is at its query cap.
struct AtCapacity;

const AT_CAPACITY: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user \
                           default. Current: 1, maximum: 1. (TOO_MANY_SIMULTANEOUS_QUERIES)";

#[async_trait]
impl TelemetryReader for AtCapacity {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Err(ReadError::Busy(AT_CAPACITY.into()))
    }

    async fn query(&self, _request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        Err(QueryReadError::server(Some(202), AT_CAPACITY))
    }

    async fn query_bound(
        &self,
        _read: &struct_api::store::telemetry::Read,
    ) -> Result<Vec<Row>, QueryReadError> {
        unreachable!("a query run sends no bound statement")
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("default"));
        &SCOPE
    }
}

/// A ClickHouse whose answers a test sets: the rollup catalog's reads answer no rows, or fail with
/// `catalog`, or never answer while `hold_catalog` is set; a row estimate (`EXPLAIN ESTIMATE`)
/// answers no rows; every other read fails with `data`. Reads are counted by kind, and so are held
/// reads dropped before they answered.
struct Scripted {
    catalog: Option<QueryReadError>,
    data: QueryReadError,
    hold_catalog: AtomicBool,
    catalog_reads: AtomicUsize,
    data_reads: AtomicUsize,
    dropped: AtomicUsize,
    /// Every statement asked for but the rollup catalog's and the estimates', in order.
    asked: std::sync::Mutex<Vec<String>>,
}

impl Scripted {
    fn new(catalog: Option<QueryReadError>, data: QueryReadError) -> Arc<Scripted> {
        Arc::new(Scripted {
            catalog,
            data,
            hold_catalog: AtomicBool::new(false),
            catalog_reads: AtomicUsize::new(0),
            data_reads: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            asked: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.catalog_reads.load(Ordering::SeqCst),
            self.data_reads.load(Ordering::SeqCst),
        )
    }
}

/// Counts a held read dropped before it answered.
struct Dropped<'a>(&'a AtomicUsize);

impl Drop for Dropped<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl TelemetryReader for Scripted {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        if request.sql.starts_with("EXPLAIN ESTIMATE") {
            return Ok(Vec::new());
        }
        if !request.sql.contains(".rollup_") && !request.sql.contains(".ingested_at_cutovers") {
            self.data_reads.fetch_add(1, Ordering::SeqCst);
            self.asked.lock().unwrap().push(request.sql.clone());
            return Err(self.data.clone());
        }
        self.catalog_reads.fetch_add(1, Ordering::SeqCst);
        if self.hold_catalog.load(Ordering::SeqCst) {
            let _held = Dropped(&self.dropped);
            std::future::pending::<()>().await;
        }
        match &self.catalog {
            None => Ok(Vec::new()),
            Some(failure) => Err(failure.clone()),
        }
    }

    async fn query_bound(
        &self,
        _read: &struct_api::store::telemetry::Read,
    ) -> Result<Vec<Row>, QueryReadError> {
        unreachable!("a query run sends no bound statement")
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("default"));
        &SCOPE
    }
}

fn scalar_count() -> Value {
    json!({
        "version": "struct-condition/1",
        "kind": "query",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
        "range": {"start": "2026-12-03T11:00:00Z", "end": "2026-12-03T13:00:00Z"},
        "result": "scalar"
    })
}

fn clock() -> Arc<dyn Clock> {
    let at = DateTime::parse_from_rfc3339("2026-12-03T13:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    Arc::new(FixedClock::new(at))
}

async fn answer(
    telemetry: &Telemetry,
    document: &Value,
) -> Result<Value, struct_api::error::ApiError> {
    let document = Json::parse(&document.to_string()).unwrap();
    answer_document(telemetry, clock(), INSTALLATION, document)
        .await
        .map(|answer| serde_json::to_value(&answer).unwrap())
}

/// A failure that is not a capacity refusal: a table the statement names does not exist.
fn no_table() -> QueryReadError {
    QueryReadError::server(
        Some(60),
        "Code: 60. DB::Exception: Unknown table expression identifier. (UNKNOWN_TABLE)",
    )
}

/// A filter on a named set, on a date past the members this build holds, answers
/// `501 not_built_yet` and runs nothing: no rollup catalog read and no read of the data. Only the
/// name lookups the hosted route makes first, as it validates a document before it runs one, are
/// sent.
#[tokio::test]
async fn a_named_set_past_the_members_this_build_holds_is_not_built_and_runs_nothing() {
    let past = DateTime::parse_from_rfc3339("2030-05-21T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for filter in [
        "gen_ai.request.model IN catalog('deprecated_models')",
        "service.name = 'checkout' OR NOT gen_ai.request.model NOT IN catalog('deprecated_models')",
    ] {
        let reader = Scripted::new(None, no_table());
        let mut document = scalar_count();
        document["queries"][0]["filter"] = json!(filter);
        let refused = answer_document(
            &Telemetry::new(reader.clone()),
            Arc::new(FixedClock::new(past)),
            INSTALLATION,
            Json::parse(&document.to_string()).unwrap(),
        )
        .await
        .map(|answer| serde_json::to_value(&answer).unwrap())
        .expect_err("refused");
        assert_eq!(refused.status, StatusCode::NOT_IMPLEMENTED, "{filter}");
        assert_eq!(
            refused.body()["detail"]["code"],
            "not_built_yet",
            "{filter}"
        );
        assert_eq!(reader.counts().0, 0, "{filter}: no rollup catalog read");
        let asked = reader.asked.lock().unwrap().clone();
        assert!(
            // A name lookup asks whether any record has the key: `SELECT count() AS found ... LIMIT 1`.
            asked
                .iter()
                .all(|sql| sql.contains("AS found") && sql.contains("LIMIT 1")),
            "{filter}: only name lookups, no read of the data: {asked:?}"
        );
    }
}

/// A read refused for capacity answers `503 telemetry_query_busy` with `Retry-After: 5`, as the
/// hosted route does: the route's whole answer, its headers included.
#[tokio::test]
async fn a_read_refused_for_capacity_answers_busy_with_its_retry_after() {
    let case: Case = serde_json::from_value(json!({
        "name": "every read refused for capacity",
        "route": "POST /api/telemetry/query",
        "source": "written",
        "now": "2026-12-03T13:00:00Z",
        "credential": "admin",
        "request": {"method": "POST", "path": "/api/telemetry/query",
                    "json": {"document": scalar_count()}},
        "response": {
            "status": 503,
            "headers": {"content-type": "application/json", "retry-after": "5"},
            "json": {"detail": {
                "code": "telemetry_query_busy",
                "message": "Struct's telemetry reads are busy right now. Try again in 5 seconds."
            }}
        }
    }))
    .unwrap();
    let answer = answer_reading(&case, Telemetry::new(Arc::new(AtCapacity)))
        .await
        .unwrap();
    let problems = compare(&case, &answer);
    assert!(
        problems.is_empty(),
        "{}\n  answer: {} {:?} {}",
        problems.join("\n  "),
        answer.status,
        answer.headers,
        String::from_utf8_lossy(&answer.body)
    );
}

#[tokio::test]
async fn a_trace_without_query_inputs_does_not_warm_the_rollup_catalog() {
    let reader = Scripted::new(None, no_table());
    let telemetry = Telemetry::new(reader.clone());
    let trace = json!({
        "version": "struct-condition/1", "kind": "query",
        "range": {"last": "1h"}, "result": "trace",
        "traceId": "4bf92f3577b34da6a3ce929d0e0e4736"
    });
    let result = answer(&telemetry, &trace).await.unwrap();
    assert!(result["error"].as_str().unwrap().contains("UNKNOWN_TABLE"));
    assert_eq!(reader.counts(), (0, 1));
    assert!(reader.asked.lock().unwrap()[0].contains("FROM traces WHERE"));
    let _ = answer(&telemetry, &scalar_count()).await.unwrap();
    assert_eq!(reader.counts(), (4, 2));
}

/// The rollup catalog as the hosted API keeps it: a catalog read that fails gives no rollups, so
/// the run reads raw rows, and that answer is kept for the next call; a read refused for capacity
/// gives none for this call only, and the next call reads the catalog again.
#[tokio::test]
async fn a_failed_catalog_read_is_kept_and_one_refused_for_capacity_is_not() {
    let capacity = QueryReadError::server(Some(202), AT_CAPACITY);
    for (catalog, catalog_reads) in [(no_table(), 1), (capacity, 2)] {
        let reader = Scripted::new(Some(catalog), no_table());
        let telemetry = Telemetry::new(reader.clone());
        for call in 1..=2 {
            let answer = answer(&telemetry, &scalar_count()).await.unwrap();
            assert!(
                answer["error"].as_str().unwrap().contains("UNKNOWN_TABLE"),
                "call {call}: {answer}"
            );
        }
        // The first catalog read fails, so the other two are not sent; each call reads raw rows.
        assert_eq!(reader.counts(), (catalog_reads, 2));
    }
}

/// A data read ClickHouse stops at the query's own memory limit (code 241, not the login's total)
/// is no capacity refusal: the run answers its error, without the client's URL and the server's
/// version, and no result.
#[tokio::test]
async fn a_read_over_its_own_memory_limit_answers_its_error() {
    let reader = Scripted::new(
        None,
        QueryReadError::server(
            Some(241),
            "Code: 241. DB::Exception: Query memory limit exceeded: would use 9.31 GiB (attempt to \
             allocate chunk of 4.00 MiB bytes), maximum: 9.31 GiB. (MEMORY_LIMIT_EXCEEDED) \
             (version 26.6.8.7 (official build))",
        ),
    );
    let answer = answer(&Telemetry::new(reader.clone()), &scalar_count())
        .await
        .unwrap();
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains("Query memory limit exceeded"), "{answer}");
    assert!(error.ends_with("(MEMORY_LIMIT_EXCEEDED)"), "{answer}");
    assert_eq!(answer["result"], Value::Null, "{answer}");
    // The four catalog reads, then the data read.
    assert_eq!(reader.counts(), (4, 1));
}

/// A call that waits on a read stops after 60 seconds with the hosted route's 504, dropping the
/// read it waited on, and the same telemetry serves the next call.
#[tokio::test(start_paused = true)]
async fn a_call_stops_at_60_seconds_and_the_telemetry_serves_the_next() {
    let reader = Scripted::new(None, no_table());
    reader.hold_catalog.store(true, Ordering::SeqCst);
    let telemetry = Telemetry::new(reader.clone());
    let started = tokio::time::Instant::now();
    let stopped = answer(&telemetry, &scalar_count())
        .await
        .expect_err("the call stops");
    assert_eq!(stopped.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        stopped.body(),
        json!({"detail": "Tool 'query_struct_telemetry' timed out after 60s"})
    );
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    assert_eq!(reader.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(reader.counts(), (1, 0));
    // Nothing was kept from the stopped call: the next reads the catalog, then raw rows.
    reader.hold_catalog.store(false, Ordering::SeqCst);
    let answer = answer(&telemetry, &scalar_count()).await.unwrap();
    assert!(answer["error"].as_str().unwrap().contains("UNKNOWN_TABLE"));
    assert_eq!(reader.counts(), (5, 1));
}

/// Test reader: a statement over `m` minutes reads 60,000 rows of boundary granules plus 1,200 a minute,
/// 1 kB each and half a microsecond each to read, and says so in its read summary; `EXPLAIN
/// ESTIMATE` of it answers that many rows. No row matches. It keeps every window read's minutes and
/// every estimate, the walk's and the plan's apart.
#[derive(Default)]
struct Summarizing {
    windows: std::sync::Mutex<Vec<f64>>,
    walk_estimates: std::sync::Mutex<Vec<f64>>,
    plan_estimates: std::sync::Mutex<Vec<f64>>,
}

impl Summarizing {
    /// The minutes between a statement's `Timestamp` bounds (Python's `time_bounds`).
    fn minutes(request: &ReadRequest) -> f64 {
        let sql = &request.sql;
        let (mut upper, mut lower) = (i64::MAX, i64::MIN);
        for (at, _) in sql.match_indices("Timestamp ") {
            if sql[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            let rest = &sql[at + "Timestamp ".len()..];
            let Some((op, rest)) = rest.split_once(' ') else {
                continue;
            };
            let Some(name) = rest
                .strip_prefix('{')
                .and_then(|rest| rest.split_once(':'))
                .map(|(name, _)| name)
            else {
                continue;
            };
            let Some((_, struct_ql::ParamValue::Str(value))) =
                request.parameters.iter().find(|(n, _)| n == name)
            else {
                continue;
            };
            let us = struct_ql::Timestamp::parse_iso(&format!("{}Z", value.replacen(' ', "T", 1)))
                .unwrap()
                .unix_micros();
            if op.starts_with('<') {
                upper = upper.min(us);
            } else if op.starts_with('>') {
                lower = lower.max(us);
            }
        }
        (i128::from(upper - lower) * 1_000) as f64 / 60e9
    }

    fn rows(minutes: f64) -> u64 {
        60_000 + (1_200.0 * minutes).trunc() as u64
    }
}

#[async_trait]
impl TelemetryReader for Summarizing {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        let Some(statement) = request.sql.strip_prefix("EXPLAIN ESTIMATE ") else {
            // The rollup catalog and the name checks: none here.
            return Ok(Vec::new());
        };
        let minutes = Summarizing::minutes(&ReadRequest {
            sql: statement.to_string(),
            ..request.clone()
        });
        // The plan's estimates read cold (`estimate._COLD`); the walk's are sent as its reads are.
        let cold = request
            .settings
            .iter()
            .any(|(name, _)| name == "use_query_condition_cache");
        let kept = if cold {
            &self.plan_estimates
        } else {
            &self.walk_estimates
        };
        kept.lock().unwrap().push(minutes);
        let rows = Summarizing::rows(minutes);
        Ok(vec![Row::new(vec![
            (
                "database".into(),
                struct_ql::RowValue::Str("default".into()),
            ),
            (
                "table".into(),
                struct_ql::RowValue::Str("otel_traces".into()),
            ),
            ("parts".into(), struct_ql::RowValue::Int(1)),
            ("rows".into(), struct_ql::RowValue::Int(i128::from(rows))),
            (
                "marks".into(),
                struct_ql::RowValue::Int(i128::from(rows / 8192)),
            ),
        ])])
    }

    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<struct_ql::ReadSummary>), QueryReadError> {
        // The walk's estimate is no window.
        if request.sql.starts_with("EXPLAIN ESTIMATE ") {
            return self.query(request).await.map(|rows| (rows, None));
        }
        let minutes = Summarizing::minutes(request);
        self.windows.lock().unwrap().push(minutes);
        let rows = Summarizing::rows(minutes);
        let summary = struct_ql::ReadSummary {
            read_rows: rows,
            read_bytes: rows * 1_000,
            elapsed_ns: (rows as f64 * 0.000_000_5 * 1e9).trunc() as u64,
        };
        Ok((Vec::new(), Some(summary)))
    }

    async fn query_bound(
        &self,
        _read: &struct_api::store::telemetry::Read,
    ) -> Result<Vec<Row>, QueryReadError> {
        unreachable!("a query run sends no bound statement")
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("default"));
        &SCOPE
    }
}

/// The hosted walk over the route: with ClickHouse's read summaries, the newest spans of a quiet
/// hour are read in two windows, a minute and then the rest, after one estimate of the rest; the
/// plan estimates the two windows it read (not the walk's estimate) and sums them.
#[tokio::test]
async fn a_raw_read_ordered_by_time_sizes_its_windows_from_clickhouse_s_read_summaries() {
    let reader = Arc::new(Summarizing::default());
    let telemetry = Telemetry::new(reader.clone());
    let document = json!({
        "version": "struct-condition/1",
        "kind": "query",
        "queries": [{"name": "Q", "signal": "traces", "select": ["span.name"], "limit": 2}],
        "range": {"start": "2026-12-03T12:00:00Z", "end": "2026-12-03T13:00:00Z"},
        "result": "raw"
    });
    let answer = answer(&telemetry, &document).await.unwrap();
    assert_eq!(answer["result"]["rows"], json!([]), "{answer}");
    assert_eq!(*reader.windows.lock().unwrap(), [1.0, 59.0]);
    assert_eq!(*reader.walk_estimates.lock().unwrap(), [59.0]);
    assert_eq!(*reader.plan_estimates.lock().unwrap(), [1.0, 59.0]);
    let summed = Summarizing::rows(1.0) + Summarizing::rows(59.0);
    assert_eq!(answer["plan"]["estimatedRows"], json!(summed), "{answer}");
}
