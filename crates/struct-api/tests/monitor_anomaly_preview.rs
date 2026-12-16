//! End-to-end and unit tests for `POST /api/monitors/preview` walk-forward anomaly replay:
//!
//! - Single ungrouped and grouped anomaly previews returning full `replay` validated against
//!   `contract/openapi.json` (`MonitorPreviewResult` / `MonitorAnomalyReplay`).
//! - Busiest-group counting via `count_document` + `busiest_groups_from_table`: only passing
//!   `only_groups` when `total > max_groups`, enforcing the cap on returned series too, and setting
//!   `replay.note`.
//! - Compound `all`/`any` detect with an anomaly leaf returning the exact hosted `replay.error`
//!   without failing the preview.
//! - Read failures, ClickHouse capacity refusals, and budget timeouts reported in `replay.error`
//!   without failing the preview (never HTTP 503/500/501).
//! - A replay read at its login's query cap waiting for room as the ClickHouse reader waits, then
//!   reporting the refusal in `replay.error`.
//! - `ReadScope` respected (share settings, database, hidden keys, and Observation encodings).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_ql::monitor_conditions::decode_condition_source;
use struct_ql::scope::{ReadScope, Words};
use struct_ql::{ParamValue, ReadRequest, Row, RowValue, SettingValue, Timestamp};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::auth::keys::new_admin_key;
use struct_api::store::telemetry::check;
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::replay::{anomaly_replay, ReplayConfig, ANOMALY_REPLAY_DAYS};
use struct_api::store::telemetry::room::{random_jitter, with_room, Jitter, DEFAULT_ROOM_WAIT};
use struct_api::store::telemetry::{
    Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};

const NOW: &str = "2026-12-03T12:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

fn assert_matches_openapi_preview(body: &Value) {
    let doc = struct_api::openapi::document();
    let shape = doc
        .pointer("/paths/~1monitors~1preview/post/responses/200/content/application~1json/schema")
        .expect("preview 200 schema");
    let problems = struct_api::schema::check(doc, shape, body);
    assert!(
        problems.is_empty(),
        "preview response failed OpenAPI schema check: {problems:?}\nbody: {body}"
    );

    // Also validate directly against the committed contract/openapi.json.
    let contract_doc: Value = serde_json::from_str(include_str!("../contract/openapi.json"))
        .expect("contract/openapi.json parses");
    let contract_shape = contract_doc
        .pointer("/paths/~1monitors~1preview/post/responses/200/content/application~1json/schema")
        .expect("contract preview 200 schema");
    let contract_problems = struct_api::schema::check(&contract_doc, contract_shape, body);
    assert!(
        contract_problems.is_empty(),
        "preview response failed contract/openapi.json check: {contract_problems:?}\nbody: {body}"
    );
}

struct Server {
    router: Router,
    admin_key: String,
}

async fn server_with(telemetry: Telemetry) -> Server {
    server_with_limits(telemetry, Limits::default()).await
}

async fn server_with_limits(telemetry: Telemetry, limits: Limits) -> Server {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
    let admin_key = new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await.unwrap();
    let monitoring = struct_api::store::monitoring::Monitoring::for_cases(&json!({})).unwrap();
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(monitoring)
    .with_observations_in_memory()
    .with_telemetry(telemetry);
    Server {
        router: router(InstallationKeys::new(app), limits),
        admin_key,
    }
}

async fn post_preview(server: &Server, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/monitors/preview")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {}", server.admin_key))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

fn row(pairs: Vec<(&str, RowValue)>) -> Row {
    Row::new(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn collect_param_strings(value: &ParamValue, out: &mut Vec<String>) {
    match value {
        ParamValue::Str(s) => out.push(s.clone()),
        ParamValue::Array(items) => {
            for item in items {
                collect_param_strings(item, out);
            }
        }
        _ => {}
    }
}

/// Extract `(start_sec, end_sec)` from a `ReadRequest`'s DateTime64 parameters.
fn span_bounds_of(request: &ReadRequest) -> Option<(i64, i64)> {
    let mut times: Vec<Timestamp> = request
        .parameters
        .iter()
        .filter_map(|(_, v)| match v {
            ParamValue::Str(s) => struct_ql::compile::decode::as_datetime_text(s),
            _ => None,
        })
        .collect();
    if times.len() < 2 {
        return None;
    }
    times.sort();
    let start = times.first()?.unix_micros() / 1_000_000;
    let end = times.last()?.unix_micros() / 1_000_000;
    Some((start, end))
}

/// Whether `request` belongs to the 51-day replay (either the 51-day group-count table query or a
/// 12-hour `AnomalySeriesRun` chunk) rather than the preview's short history checks (`<= 15m`).
fn is_replay_read(request: &ReadRequest) -> bool {
    !request.sql.starts_with("EXPLAIN ESTIMATE")
        && span_bounds_of(request).is_some_and(|(s, e)| e - s >= 3600)
}

/// Build per-minute rows inside `[chunk_start, chunk_end)` with a steady baseline (`10.0` + slight
/// deterministic variation so MAD is positive and finite) plus an optional 15-minute sustained
/// spike placed 2 days before `replay_end`.
fn build_chunk_series_rows(
    chunk_start: i64,
    chunk_end: i64,
    replay_end: DateTime<Utc>,
    groups: &[&str],
    spike_group: Option<&str>,
) -> Vec<Row> {
    let end_sec = replay_end.timestamp();
    let spike_end = end_sec - 2 * 86_400;
    let spike_start = spike_end - 15 * 60;

    let mut rows = Vec::new();
    // Align to whole minutes.
    let mut ts_sec = chunk_start - chunk_start.rem_euclid(60);
    if ts_sec < chunk_start {
        ts_sec += 60;
    }
    while ts_sec < chunk_end {
        let in_spike_neighborhood = ts_sec >= spike_start - 3600 && ts_sec < spike_end + 3600;
        let on_hour = ts_sec.rem_euclid(3600) == 0;
        let minute_of_hour = (ts_sec / 60) % 60;
        let baseline = 10.0 + ((minute_of_hour % 3) as f64) * 0.5;
        let ts = Timestamp::from_unix_micros(ts_sec * 1_000_000).unwrap();
        let in_spike = ts_sec >= spike_start && ts_sec < spike_end;

        if groups.is_empty() {
            if on_hour || in_spike_neighborhood {
                let val = if in_spike && spike_group.is_some() {
                    500.0
                } else {
                    baseline
                };
                rows.push(row(vec![
                    ("b", RowValue::DateTime(ts)),
                    ("value", RowValue::Float(val)),
                ]));
            }
        } else {
            for &g in groups {
                let is_spike_group = spike_group == Some(g);
                let want_minute = in_spike_neighborhood && is_spike_group;
                let want_point = if is_spike_group {
                    on_hour || want_minute
                } else {
                    ts_sec == chunk_start
                };
                if want_point {
                    let val = if in_spike && is_spike_group {
                        500.0
                    } else {
                        baseline
                    };
                    rows.push(row(vec![
                        ("b", RowValue::DateTime(ts)),
                        ("g0", RowValue::Str(g.to_string())),
                        ("value", RowValue::Float(val)),
                    ]));
                }
            }
        }
        ts_sec += if in_spike_neighborhood { 60 } else { 3600 };
    }
    rows
}

type QueryHandler = Arc<dyn Fn(&ReadRequest) -> Result<Vec<Row>, QueryReadError> + Send + Sync>;

struct ScriptedReader {
    scope: ReadScope,
    seen: Arc<Mutex<Vec<ReadRequest>>>,
    delay_on_replay: Option<Duration>,
    /// How long each of the preview's history reads takes (not its estimates or catalog reads).
    delay_on_history: Option<Duration>,
    handler: QueryHandler,
}

impl ScriptedReader {
    fn new(scope: ReadScope, handler: QueryHandler) -> (Arc<Self>, Arc<Mutex<Vec<ReadRequest>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::new(Self {
            scope,
            seen: seen.clone(),
            delay_on_replay: None,
            delay_on_history: None,
            handler,
        });
        (reader, seen)
    }

    fn with_replay_delay(
        scope: ReadScope,
        delay: Duration,
        handler: QueryHandler,
    ) -> (Arc<Self>, Arc<Mutex<Vec<ReadRequest>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let reader = Arc::new(Self {
            scope,
            seen: seen.clone(),
            delay_on_replay: Some(delay),
            delay_on_history: None,
            handler,
        });
        (reader, seen)
    }

    fn with_history_and_replay_delays(
        scope: ReadScope,
        history: Duration,
        replay: Duration,
        handler: QueryHandler,
    ) -> Arc<Self> {
        Arc::new(Self {
            scope,
            seen: Arc::new(Mutex::new(Vec::new())),
            delay_on_replay: Some(replay),
            delay_on_history: Some(history),
            handler,
        })
    }
}

#[async_trait]
impl TelemetryReader for ScriptedReader {
    fn scope(&self) -> &ReadScope {
        &self.scope
    }

    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, _statement: &Read) -> Result<Vec<Row>, QueryReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.seen.lock().unwrap().push(request.clone());
        if let Some(delay) = self.delay_on_replay {
            if is_replay_read(request) {
                tokio::time::sleep(delay).await;
            }
        }
        if let Some(delay) = self.delay_on_history {
            let history = !is_replay_read(request)
                && !request.sql.starts_with("EXPLAIN ESTIMATE")
                && default_rows_for_non_replay(request).is_none();
            if history {
                tokio::time::sleep(delay).await;
            }
        }
        (self.handler)(request)
    }
}

const AT_CAP: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user reader. \
                      Current: 2, maximum: 2. (TOO_MANY_SIMULTANEOUS_QUERIES)";

/// A reader whose login is full for the replay's reads: each is refused at the login's query cap
/// on every try and waited out for `wait`, as the ClickHouse reader waits
/// (`store::telemetry::room::with_room`). Every other read is `inner`'s.
struct ReplayAtCap {
    inner: Arc<ScriptedReader>,
    wait: Duration,
    jitter: Jitter,
    tries: AtomicUsize,
}

#[async_trait]
impl TelemetryReader for ReplayAtCap {
    fn scope(&self) -> &ReadScope {
        self.inner.scope()
    }

    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query_bound(&self, statement: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.inner.query_bound(statement).await
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        if !is_replay_read(request) {
            return self.inner.query(request).await;
        }
        with_room(
            self.wait,
            &self.jitter,
            |_: &()| true,
            || {
                self.tries.fetch_add(1, Ordering::SeqCst);
                async { Err::<Vec<Row>, ()>(()) }
            },
        )
        .await
        .map_err(|()| QueryReadError::server(Some(202), AT_CAP))
    }
}

fn default_rows_for_non_replay(request: &ReadRequest) -> Option<Vec<Row>> {
    if request.sql.contains("rollup_refreshes")
        || request.sql.contains("rollup_overflow")
        || request.sql.contains("rollup_dimension_changes")
    {
        return Some(Vec::new());
    }
    if request.sql.starts_with("EXPLAIN ESTIMATE") {
        return Some(vec![row(vec![
            ("table", RowValue::Str("otel_traces".into())),
            ("rows", RowValue::Int(100)),
        ])]);
    }
    None
}

fn ungrouped_anomaly_preview_body() -> Value {
    json!({
        "sourceType": "condition",
        "sourceConfig": {
            "condition": {
                "version": "struct-condition/1",
                "kind": "monitor",
                "window": "15m",
                "cadence": "5m",
                "queries": [{
                    "name": "A",
                    "signal": "traces",
                    "filter": "service.name = 'checkout'",
                    "aggregation": "count()"
                }],
                "detect": {
                    "kind": "anomaly",
                    "on": "A",
                    "direction": "above",
                    "sensitivity": 3.0,
                    "trigger": {"share": 0.8, "within": "5m"}
                }
            }
        }
    })
}

fn grouped_anomaly_preview_body() -> Value {
    json!({
        "sourceType": "condition",
        "sourceConfig": {
            "condition": {
                "version": "struct-condition/1",
                "kind": "monitor",
                "window": "15m",
                "cadence": "1h",
                "queries": [{
                    "name": "A",
                    "signal": "traces",
                    "filter": "kind = 'server'",
                    "aggregation": "avg(duration)",
                    "groupBy": ["service.name"]
                }],
                "detect": {
                    "kind": "anomaly",
                    "on": "A",
                    "direction": "above",
                    "sensitivity": 3.0,
                    "trigger": {"share": 0.8, "within": "15m"}
                }
            }
        }
    })
}

#[tokio::test]
async fn single_ungrouped_anomaly_preview_runs_walk_forward_replay_and_validates_openapi() {
    let end = now();
    let (reader, seen) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            if is_replay_read(request) {
                let (s, e) = span_bounds_of(request).unwrap();
                return Ok(build_chunk_series_rows(s, e, end, &[], Some("")));
            }
            // Short history check read: steady baseline.
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );

    let server = server_with(Telemetry::new(reader)).await;
    let (status, body) = post_preview(&server, ungrouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert_matches_openapi_preview(&body);
    assert!(body["query"]["error"].is_null());

    let replay = &body["replay"];
    assert!(replay.is_object(), "expected replay object, got: {replay}");
    assert_eq!(replay["days"], ANOMALY_REPLAY_DAYS);
    assert_eq!(replay["sensitivity"], 3.0);
    assert!(
        replay["evaluations"].as_i64().unwrap() > 0,
        "expected evaluations > 0: {replay}"
    );
    assert!(
        replay["episodes"].as_i64().unwrap() >= 1,
        "expected spike to trigger at least one episode: {replay}"
    );
    assert!(replay["firesPerWeek"].as_f64().unwrap() > 0.0);
    assert!(replay["approved"].is_boolean());
    assert!(replay["error"].is_null());
    assert!(replay["note"].is_null());
    assert!(
        replay["episodesByGroup"][""].as_i64().unwrap_or(0) >= 1,
        "expected ungrouped episode count: {replay}"
    );

    // Ungrouped anomaly skips the busiest-group count query: every replay read is a per-minute
    // series chunk (`toStartOfInterval`).
    let replay_queries: Vec<ReadRequest> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| is_replay_read(r))
        .cloned()
        .collect();
    assert!(!replay_queries.is_empty());
    assert!(
        replay_queries
            .iter()
            .all(|r| r.sql.contains("toStartOfInterval")),
        "ungrouped replay must not issue a group-count table query"
    );
}

#[tokio::test]
async fn grouped_anomaly_preview_counts_busiest_groups_caps_to_20_and_reports_note() {
    let end = now();
    let count_rows: Vec<Row> = (0..25)
        .map(|i| {
            row(vec![
                ("g0", RowValue::Str(format!("svc-{i:02}"))),
                ("value", RowValue::Int((i as i128 + 1) * 100)),
            ])
        })
        .collect();
    let top_20: Arc<Vec<String>> = Arc::new((5..25).map(|i| format!("svc-{i:02}")).collect());
    let count_rows = Arc::new(count_rows);

    let (reader, seen) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            if is_replay_read(request) {
                if request.sql.contains("toStartOfInterval") {
                    let (s, e) = span_bounds_of(request).unwrap();
                    let refs: Vec<&str> = top_20.iter().map(String::as_str).collect();
                    return Ok(build_chunk_series_rows(s, e, end, &refs, Some("svc-24")));
                }
                // Group count query (`count_document` table read).
                return Ok((*count_rows).clone());
            }
            // Short history check read.
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("g0", RowValue::Str("svc-24".into())),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );

    let server = server_with(Telemetry::new(reader)).await;
    let (status, body) = post_preview(&server, grouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert_matches_openapi_preview(&body);
    assert!(body["query"]["error"].is_null());

    let replay = &body["replay"];
    assert!(
        replay["error"].is_null(),
        "unexpected replay error: {replay}"
    );
    assert_eq!(
        replay["note"],
        "replayed the 20 groups with the most events, of 25"
    );
    assert!(
        replay["episodes"].as_i64().unwrap() >= 1,
        "expected spike episode: {replay}"
    );
    let by_group = replay["episodesByGroup"].as_object().unwrap();
    assert!(by_group.len() <= 20);
    assert!(
        by_group
            .get("service.name=svc-24")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            >= 1,
        "expected spike on svc-24: {by_group:?}"
    );
    assert!(!by_group.contains_key("service.name=svc-00"));

    // Verify order: count query ran first, then series chunks filtered to ONLY the top 20 groups.
    let replay_queries: Vec<ReadRequest> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| is_replay_read(r))
        .cloned()
        .collect();
    assert!(replay_queries.len() >= 2, "expected count + series queries");
    assert!(
        !replay_queries[0].sql.contains("toStartOfInterval"),
        "first replay query should be count_document table read"
    );
    assert!(
        replay_queries[1..]
            .iter()
            .all(|r| r.sql.contains("toStartOfInterval")),
        "subsequent replay queries should be AnomalySeriesRun chunks"
    );
    let mut series_params_vec = Vec::new();
    for (_, v) in &replay_queries[1].parameters {
        collect_param_strings(v, &mut series_params_vec);
    }
    let series_params: HashSet<String> = series_params_vec.into_iter().collect();
    assert!(
        series_params.contains("svc-24") && series_params.contains("svc-05"),
        "expected top-20 groups in series filter params: {series_params:?}"
    );
    assert!(
        !series_params.contains("svc-00") && !series_params.contains("svc-04"),
        "quietest 5 groups must not be passed in only_groups: {series_params:?}"
    );
}

#[tokio::test]
async fn grouped_anomaly_preview_with_at_most_20_groups_has_no_note_and_skips_only_groups() {
    let end = now();
    let count_rows = Arc::new(vec![
        row(vec![
            ("g0", RowValue::Str("api".into())),
            ("value", RowValue::Int(500)),
        ]),
        row(vec![
            ("g0", RowValue::Str("worker".into())),
            ("value", RowValue::Int(200)),
        ]),
    ]);
    let (reader, seen) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            if is_replay_read(request) {
                if request.sql.contains("toStartOfInterval") {
                    let (s, e) = span_bounds_of(request).unwrap();
                    return Ok(build_chunk_series_rows(s, e, end, &["api", "worker"], None));
                }
                return Ok((*count_rows).clone());
            }
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("g0", RowValue::Str("api".into())),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );

    let server = server_with(Telemetry::new(reader)).await;
    let (status, body) = post_preview(&server, grouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {body}");
    assert_matches_openapi_preview(&body);
    assert!(body["replay"]["error"].is_null());
    assert!(body["replay"]["note"].is_null());

    // Series query must NOT include an IN filter on the 2 groups when total <= max_groups.
    let series_read = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| is_replay_read(r) && r.sql.contains("toStartOfInterval"))
        .cloned()
        .expect("series query");
    let mut params_strings = Vec::new();
    for (_, v) in &series_read.parameters {
        collect_param_strings(v, &mut params_strings);
    }
    let has_group_filter_param = params_strings.iter().any(|s| s == "api" || s == "worker");
    assert!(
        !has_group_filter_param,
        "did not expect only_groups filter when total <= max_groups: {:?}",
        series_read.parameters
    );
}

#[tokio::test]
async fn series_exceeding_max_groups_is_capped_and_reports_total_in_note() {
    let end = now();
    let source =
        struct_ql::Json::parse(&grouped_anomaly_preview_body()["sourceConfig"].to_string())
            .unwrap();
    let doc = decode_condition_source(&source).unwrap().document;

    // Count query sees 2 groups (<= max_groups=3, so only_groups is None), while the series query
    // returns 5 groups with distinct weights: busiest_groups must enforce the cap and note it.
    let count_rows = Arc::new(vec![
        row(vec![
            ("g0", RowValue::Str("g0".into())),
            ("value", RowValue::Int(10)),
        ]),
        row(vec![
            ("g0", RowValue::Str("g1".into())),
            ("value", RowValue::Int(20)),
        ]),
    ]);
    let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
    let series_rows = Arc::new(
        (0..5)
            .map(|i| {
                row(vec![
                    ("b", RowValue::DateTime(ts)),
                    ("g0", RowValue::Str(format!("g{i}"))),
                    ("value", RowValue::Float((i + 1) as f64 * 100.0)),
                ])
            })
            .collect::<Vec<_>>(),
    );

    let (reader, _) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(move |request| {
            if request.sql.contains("toStartOfInterval") {
                Ok((*series_rows).clone())
            } else {
                Ok((*count_rows).clone())
            }
        }),
    );

    let telemetry = Telemetry::new(reader);
    let replay = anomaly_replay(
        &telemetry,
        Arc::new(FixedClock::new(now())),
        &doc,
        end,
        Vec::new(),
        HashMap::new(),
        check::parser(),
        ReplayConfig {
            days: 5,
            budget_seconds: 60.0,
            max_groups: 3,
        },
    )
    .await
    .expect("anomaly replay");

    assert!(
        replay.error.is_none(),
        "unexpected error: {:?}",
        replay.error
    );
    assert_eq!(
        replay.note.as_deref(),
        Some("replayed the 3 groups with the most events, of 5")
    );
}

#[tokio::test]
async fn compound_all_and_any_anomaly_preview_returns_exact_hosted_error_without_failing_preview() {
    let end = now();
    for kind in ["all", "any"] {
        let (reader, seen) = ScriptedReader::new(
            ReadScope::single("telemetry"),
            Arc::new(move |request| {
                if let Some(rows) = default_rows_for_non_replay(request) {
                    return Ok(rows);
                }
                let ts =
                    Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
                if request.sql.contains("toStartOfInterval") {
                    return Ok(vec![row(vec![
                        ("b", RowValue::DateTime(ts)),
                        ("value", RowValue::Float(10.0)),
                    ])]);
                }
                Ok(vec![row(vec![("value", RowValue::Float(10.0))])])
            }),
        );

        let server = server_with(Telemetry::new(reader)).await;
        let body = json!({
            "sourceType": "condition",
            "sourceConfig": {
                "condition": {
                    "version": "struct-condition/1",
                    "kind": "monitor",
                    "window": "15m",
                    "cadence": "5m",
                    "queries": [
                        {
                            "name": "A",
                            "signal": "traces",
                            "filter": "service.name = 'checkout'",
                            "aggregation": "count()"
                        },
                        {
                            "name": "B",
                            "signal": "traces",
                            "filter": "service.name = 'checkout' AND status = 'error'",
                            "aggregation": "count()"
                        }
                    ],
                    "detect": {
                        "kind": kind,
                        "conditions": [
                            {
                                "kind": "anomaly",
                                "on": "A",
                                "direction": "above",
                                "sensitivity": 3.5,
                                "trigger": {"share": 0.8, "within": "5m"}
                            },
                            {
                                "kind": "threshold",
                                "on": "B",
                                "op": ">",
                                "value": 5
                            }
                        ]
                    }
                }
            }
        });

        let (status, answer) = post_preview(&server, body).await;
        assert_eq!(status, StatusCode::OK, "kind={kind}: {answer}");
        assert_matches_openapi_preview(&answer);
        assert!(answer["query"]["error"].is_null());

        let replay = &answer["replay"];
        assert_eq!(replay["days"], 30);
        assert_eq!(replay["sensitivity"], 3.5);
        assert_eq!(replay["evaluations"], 0);
        assert_eq!(replay["episodes"], 0);
        assert_eq!(replay["firesPerWeek"], 0.0);
        assert_eq!(replay["approved"], false);
        assert!(replay["suggestedSensitivity"].is_null());
        assert_eq!(replay["episodesByGroup"], json!({}));
        assert!(replay["note"].is_null());
        assert_eq!(
            replay["error"],
            "the replay covers a detect that is one anomaly; an all/any detect isn't replayed yet"
        );

        // No replay query should have been sent for compound detects.
        let long_reads = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| is_replay_read(r))
            .count();
        assert_eq!(
            long_reads, 0,
            "compound detect should not query replay span"
        );
    }
}

#[tokio::test]
async fn replay_capacity_refusal_and_long_read_error_report_in_replay_error_without_failing_preview(
) {
    let end = now();
    let long_msg = "x".repeat(450);

    for (busy, err_msg) in [
        (true, "too many simultaneous queries".to_string()),
        (false, long_msg),
    ] {
        let err_msg_cloned = err_msg.clone();
        let (reader, _) = ScriptedReader::new(
            ReadScope::single("telemetry"),
            Arc::new(move |request| {
                if let Some(rows) = default_rows_for_non_replay(request) {
                    return Ok(rows);
                }
                if is_replay_read(request) {
                    return Err(QueryReadError {
                        error: struct_ql::ReadError {
                            message: err_msg_cloned.clone(),
                            type_name: "DatabaseError".into(),
                        },
                        busy,
                        logged: "DatabaseError".into(),
                    });
                }
                let ts =
                    Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
                Ok(vec![row(vec![
                    ("b", RowValue::DateTime(ts)),
                    ("value", RowValue::Float(10.0)),
                ])])
            }),
        );

        let server = server_with(Telemetry::new(reader)).await;
        let (status, answer) = post_preview(&server, ungrouped_anomaly_preview_body()).await;
        assert_eq!(status, StatusCode::OK, "busy={busy}: {answer}");
        assert_matches_openapi_preview(&answer);
        assert!(answer["query"]["error"].is_null());

        let replay = &answer["replay"];
        assert_eq!(replay["days"], 30);
        assert_eq!(replay["sensitivity"], 3.0);
        assert_eq!(replay["evaluations"], 0);
        assert_eq!(replay["episodes"], 0);
        assert_eq!(replay["approved"], false);
        let error = replay["error"].as_str().expect("replay.error string");
        assert!(
            error.starts_with("the replay couldn't run: "),
            "unexpected replay.error: {error}"
        );
        let tail = error.strip_prefix("the replay couldn't run: ").unwrap();
        assert!(
            tail.chars().count() <= 300,
            "replay.error tail must be truncated to <= 300 chars, got {}",
            tail.chars().count()
        );
        if busy {
            assert!(
                tail.contains("too many simultaneous queries"),
                "expected capacity refusal detail: {tail}"
            );
        }
    }
}

/// The default router stops a request at 60 seconds. A preview whose history reads take a while
/// and whose replay would take longer gets a replay budget of what the request has left, less the
/// answer's two seconds, so it answers 200 with `replay.error`, not the router's 503.
#[tokio::test(start_paused = true)]
async fn a_slow_replay_is_cut_to_what_the_request_has_left_and_still_answered() {
    let end = now();
    let reader = ScriptedReader::with_history_and_replay_delays(
        ReadScope::single("telemetry"),
        Duration::from_secs(2),
        Duration::from_secs(70),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );
    let server = server_with(Telemetry::new(reader)).await;
    let (status, answer) = post_preview(&server, ungrouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {answer}");
    assert!(answer["query"]["error"].is_null(), "{answer}");
    let error = answer["replay"]["error"].as_str().unwrap();
    let seconds: f64 = error
        .strip_prefix("the replay didn't finish within ")
        .and_then(|rest| rest.strip_suffix(" s; preview fewer groups or a narrower filter"))
        .unwrap_or_else(|| panic!("{error}"))
        .parse()
        .unwrap();
    assert!((1.0..58.0).contains(&seconds), "{error}");
}

#[tokio::test(start_paused = true)]
async fn replay_timeout_reports_exact_hosted_error_without_failing_preview() {
    let end = now();
    let (reader, _) = ScriptedReader::with_replay_delay(
        ReadScope::single("telemetry"),
        Duration::from_secs(70),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );

    let server = server_with_limits(
        Telemetry::new(reader),
        Limits {
            request_timeout: Duration::from_secs(120),
            ..Limits::default()
        },
    )
    .await;
    let (status, answer) = post_preview(&server, ungrouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {answer}");
    assert_matches_openapi_preview(&answer);
    assert!(answer["query"]["error"].is_null());

    let replay = &answer["replay"];
    assert_eq!(replay["days"], 30);
    assert_eq!(replay["sensitivity"], 3.0);
    assert_eq!(replay["evaluations"], 0);
    assert_eq!(replay["episodes"], 0);
    assert_eq!(replay["approved"], false);
    assert_eq!(
        replay["error"],
        "the replay didn't finish within 60 s; preview fewer groups or a narrower filter"
    );
}

/// A replay read refused at its login's query cap waits for room as the ClickHouse reader waits,
/// for the reader's whole wait: the replay gives that wait no deadline of its own, as the hosted
/// preview's replay runs outside any (`MonitorEvaluationService._preview_replay`), and its budget
/// is longer. ClickHouse's last refusal is then the replay's error, and the preview is answered.
#[tokio::test(start_paused = true)]
async fn a_replay_read_at_its_login_s_cap_waits_for_room_then_reports_the_refusal() {
    let end = now();
    let (inner, _) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );
    let reader = Arc::new(ReplayAtCap {
        inner,
        wait: DEFAULT_ROOM_WAIT,
        jitter: random_jitter(),
        tries: AtomicUsize::new(0),
    });
    let server = server_with(Telemetry::new(reader.clone())).await;
    let started = tokio::time::Instant::now();
    let (status, answer) = post_preview(&server, ungrouped_anomaly_preview_body()).await;
    let took = started.elapsed();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_matches_openapi_preview(&answer);
    assert!(answer["query"]["error"].is_null(), "{answer}");
    let error = answer["replay"]["error"].as_str().unwrap();
    assert!(error.starts_with("the replay couldn't run: "), "{error}");
    assert!(
        error.contains("Too many simultaneous queries for user"),
        "{error}"
    );
    let tries = reader.tries.load(Ordering::SeqCst);
    assert!(tries > 1, "the read was tried {tries} times");
    assert!(took >= DEFAULT_ROOM_WAIT, "{took:?}");
    assert!(
        took < DEFAULT_ROOM_WAIT + Duration::from_secs(1),
        "{took:?}"
    );
}

#[tokio::test]
async fn replay_respects_read_scope_share_settings_encodings_and_hidden_keys() {
    let end = now();
    let custom_scope = ReadScope::with_share(
        "scoped_db",
        "SQL_scoped_share",
        "share-42",
        "scoped.share",
        vec!["secret.".into()],
        Words {
            owner: "scoped owner".into(),
            place: "in this scoped place".into(),
        },
    );

    let count_rows = Arc::new(vec![row(vec![
        ("g0", RowValue::Str("checkout".into())),
        ("value", RowValue::Int(42)),
    ])]);
    let (reader, seen) = ScriptedReader::new(
        custom_scope.clone(),
        Arc::new(move |request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            if is_replay_read(request) {
                if request.sql.contains("toStartOfInterval") {
                    let (s, e) = span_bounds_of(request).unwrap();
                    return Ok(build_chunk_series_rows(s, e, end, &["checkout"], None));
                }
                return Ok((*count_rows).clone());
            }
            let ts = Timestamp::from_unix_micros(end.timestamp() * 1_000_000 - 60_000_000).unwrap();
            Ok(vec![row(vec![
                ("b", RowValue::DateTime(ts)),
                ("g0", RowValue::Str("checkout".into())),
                ("value", RowValue::Float(10.0)),
            ])])
        }),
    );

    let encodings = Arc::new(StoredEncodings::new(1, Vec::new()));
    let telemetry = Telemetry::new(reader).with_encodings(encodings);
    let server = server_with(telemetry).await;
    let (status, answer) = post_preview(&server, grouped_anomaly_preview_body()).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {answer}");
    assert_matches_openapi_preview(&answer);
    assert!(answer["replay"]["error"].is_null());

    // Every replay query (count + every 12h series chunk) carries the ReadScope's share setting.
    let replay_queries: Vec<ReadRequest> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| is_replay_read(r))
        .cloned()
        .collect();
    assert!(replay_queries.len() >= 2);
    assert!(!replay_queries[0].sql.contains("toStartOfInterval"));
    assert!(replay_queries[1..]
        .iter()
        .all(|r| r.sql.contains("toStartOfInterval")));
    for req in &replay_queries {
        assert!(
            req.settings
                .iter()
                .any(|(k, v)| k == "SQL_scoped_share" && *v == SettingValue::Str("share-42".into())),
            "replay query missing ReadScope share setting: {:?}\nsql: {}",
            req.settings,
            req.sql
        );
    }

    // Verify ReadScope::hides is preserved on the scope and unreadable encodings report in the
    // scope's Words without failing the preview.
    assert!(custom_scope.hides("secret.token"));
    assert!(!custom_scope.hides("service.name"));

    struct FailingEncodings;
    #[async_trait]
    impl struct_api::store::telemetry::encodings::Encodings for FailingEncodings {
        async fn version(&self) -> Result<i64, String> {
            Err("StoreError".into())
        }
        async fn load(
            &self,
        ) -> Result<Arc<struct_ql::compile::observation::ObservationCatalog>, String> {
            Err("StoreError".into())
        }
        async fn at(&self, _version: i64) -> Result<Arc<Vec<(String, String)>>, String> {
            Err("StoreError".into())
        }
    }

    let source =
        struct_ql::Json::parse(&ungrouped_anomaly_preview_body()["sourceConfig"].to_string())
            .unwrap();
    let doc = decode_condition_source(&source).unwrap().document;
    let (empty_reader, _) = ScriptedReader::new(custom_scope, Arc::new(|_| Ok(Vec::new())));
    let failing_telemetry = Telemetry::new(empty_reader).with_encodings(Arc::new(FailingEncodings));
    let replay = anomaly_replay(
        &failing_telemetry,
        Arc::new(FixedClock::new(now())),
        &doc,
        end,
        Vec::new(),
        HashMap::new(),
        check::parser(),
        ReplayConfig::default(),
    )
    .await
    .expect("anomaly replay");
    let err = replay.error.as_deref().expect("encodings error");
    assert!(
        err.starts_with("the replay couldn't run: ") && err.contains("in this scoped place"),
        "expected replay error in ReadScope words, got: {err}"
    );
}

/// The hosted preview counts a grouped formula's queries one check at a time
/// (`_busiest_group_keys`), so a query that filters `IN query('Q')` is checked without `Q` and the
/// replay ends with that check's error, before any series is read.
#[tokio::test]
async fn a_formula_whose_query_reads_in_query_q_answers_the_hosted_count_error() {
    let (reader, seen) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(|request| Ok(default_rows_for_non_replay(request).unwrap_or_default())),
    );
    let server = server_with(Telemetry::new(reader)).await;
    let body = json!({
        "sourceType": "condition",
        "sourceConfig": {"condition": {
            "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "5m",
            "queries": [
                {"name": "Q", "signal": "traces", "filter": "service.name = 'live-api'", "aggregation": "count()",
                 "groupBy": ["http.route"], "having": "count() > 10", "window": "1h"},
                {"name": "E", "signal": "traces", "filter": "status = 'error' AND http.route IN query('Q')",
                 "aggregation": "count()", "groupBy": ["http.route"]},
                {"name": "T", "signal": "traces", "filter": "http.route IN query('Q')", "aggregation": "count()",
                 "groupBy": ["http.route"]}
            ],
            "formulas": [{"name": "err_rate", "expression": "E / T * 100", "unit": "%"}],
            "detect": {"kind": "anomaly", "on": "err_rate", "direction": "above", "sensitivity": 3.0,
                       "trigger": {"share": 0.8, "within": "15m"}}
        }}
    });
    let (status, answer) = post_preview(&server, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["replay"]["error"],
        "the replay couldn't run: `IN query('Q')` needs Q's values, and this read didn't compute them; \
         read Q first; a planned rollup can't serve a semijoin, so it reads raw rows"
    );
    assert_eq!(answer["replay"]["evaluations"], 0);
    // The preview's own history reads Q over its hour; no 12-hour chunk of a series is read.
    let chunks = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| span_bounds_of(r).is_some_and(|(s, e)| e - s >= 12 * 3600))
        .count();
    assert_eq!(chunks, 0, "no series read after the count check's error");
}

#[tokio::test]
async fn non_anomaly_preview_returns_null_replay() {
    let (reader, _) = ScriptedReader::new(
        ReadScope::single("telemetry"),
        Arc::new(|request| {
            if let Some(rows) = default_rows_for_non_replay(request) {
                return Ok(rows);
            }
            Ok(vec![row(vec![("value", RowValue::Float(1.0))])])
        }),
    );

    let server = server_with(Telemetry::new(reader)).await;
    let body = json!({
        "sourceType": "condition",
        "sourceConfig": {
            "condition": {
                "version": "struct-condition/1",
                "kind": "monitor",
                "window": "15m",
                "cadence": "5m",
                "queries": [{
                    "name": "A",
                    "signal": "traces",
                    "filter": "service.name = 'checkout'",
                    "aggregation": "count()"
                }],
                "detect": {
                    "kind": "threshold",
                    "on": "A",
                    "op": ">",
                    "value": 10
                }
            }
        }
    });
    let (status, answer) = post_preview(&server, body).await;
    assert_eq!(status, StatusCode::OK, "unexpected body: {answer}");
    assert_matches_openapi_preview(&answer);
    assert!(answer["replay"].is_null());
}
