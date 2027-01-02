//! Which reads wait for room at the login's query cap and which are tried once: the routes through
//! the production reader ([`ClickHouseTelemetry`]) over a stand-in ClickHouse that refuses every
//! statement at the login's cap (202, "for user") twice and answers the third try with no rows.
//! A read someone waits on is sent three times and answers, and says once that it waited; a read
//! the answer goes without (`store::telemetry::room::advisory`) is sent once, refused, says nothing,
//! and its caller keeps its fallback:
//! a name check's lookup and the sample of known keys (the names are left unchecked, "busy"), the
//! rollup catalog (the query reads raw rows), the plan's and a preview's row estimates (no
//! estimate), and the first hour a rollup holds (left unchecked). Some are reached only when another
//! read answers: the first hour held needs the catalog to load (answered at once, the span rollups
//! covered), and the known keys a missing name's suggestions read in tasks of their own need the
//! name's lookup to answer that it isn't there.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case};
use struct_api::store::telemetry::plan::{first_held, Reach};
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_api::time::FixedClock;
use struct_ql::contract::Signal;
use struct_ql::Timestamp;
use struct_telemetry::{ClickHouse, Connection};

const REFUSAL: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user reader. \
                       Current: 2, maximum: 2. (TOO_MANY_SIMULTANEOUS_QUERIES)";

/// What each statement is, by its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Catalog,
    NameCheck,
    KnownKeys,
    Estimate,
    FirstHeld,
    /// A read the answer is made of.
    Data,
}

fn kind(sql: &str) -> Kind {
    if sql.trim_start().starts_with("EXPLAIN ESTIMATE") {
        Kind::Estimate
    } else if [
        "rollup_overflow",
        "rollup_refreshes",
        "rollup_dimension_changes",
        "ingested_at_cutovers",
    ]
    .iter()
    .any(|table| sql.contains(table))
    {
        Kind::Catalog
    } else if sql.contains(" AS found FROM ") || sql.contains(" AS type, count() AS points ") {
        Kind::NameCheck
    } else if sql.contains("groupUniqArrayArray(mapKeys(") || sql.contains("MetricName AS name") {
        Kind::KnownKeys
    } else if sql.contains("minOrNull(") && sql.contains(" AS first") {
        Kind::FirstHeld
    } else {
        Kind::Data
    }
}

#[derive(Clone, Copy)]
enum Fault {
    Busy,
    Memory,
    Pending,
}

#[derive(Default)]
struct StandIn {
    data_fault: Option<Fault>,
    /// Each statement (its text and parameters), how many times it was sent.
    sent: Mutex<BTreeMap<String, (Kind, usize)>>,
    /// Answer the first catalog reads at once, with the span rollups covered.
    catalog: bool,
    /// Answer a name's lookup at once: not there.
    names_missing: bool,
}

async fn answer(
    State(stand_in): State<Arc<StandIn>>,
    uri: Uri,
    sql: String,
) -> axum::response::Response {
    let kind = kind(&sql);
    // The statement's parameters, as sent: a retry sends the same.
    let parameters: Vec<&str> = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| pair.starts_with("param_"))
        .collect();
    let key = format!("{sql}\n{}", parameters.join("&"));
    let tries = {
        let mut sent = stand_in.sent.lock().unwrap();
        let entry = sent.entry(key).or_insert((kind, 0));
        entry.1 += 1;
        entry.1
    };
    if stand_in.catalog && kind == Kind::Catalog && tries == 1 {
        let body = if sql.contains("rollup_refreshes") {
            "[\"view\",\"covered_until\"]\n[\"String\",\"Nullable(DateTime)\"]\n\
             [\"span_metrics_1h_refresh\",\"2026-12-09T20:00:00Z\"]\n\
             [\"log_counts_1m_refresh\",\"2026-12-09T20:00:00Z\"]\n\
             [\"span_metrics_1m_refresh\",\"2026-12-09T20:00:00Z\"]\n"
        } else if sql.contains("rollup_dimension_changes") {
            r#"["RollupFamily","Dimension","Since"]
["String","String","DateTime"]
["span_metrics","struct.capture.completion","2026-12-01T00:00:00Z"]
"#
        } else {
            "[]\n[]\n"
        };
        return (StatusCode::OK, body).into_response();
    }
    if stand_in.names_missing && kind == Kind::NameCheck && sql.contains(" AS found FROM ") {
        return (StatusCode::OK, "[\"found\"]\n[\"UInt64\"]\n[0]\n").into_response();
    }
    if kind == Kind::Data {
        match stand_in.data_fault {
            Some(Fault::Pending) => return std::future::pending().await,
            Some(Fault::Memory) => return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [("x-clickhouse-exception-code", "241")],
                "Code: 241. DB::Exception: Query memory limit exceeded private-value (MEMORY_LIMIT_EXCEEDED)",
            ).into_response(),
            _ => {}
        }
    }
    if tries <= 2 || (kind == Kind::Data && matches!(stand_in.data_fault, Some(Fault::Busy))) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("x-clickhouse-exception-code", "202")],
            REFUSAL,
        )
            .into_response();
    }
    let body = if sql.trim_end().ends_with("FORMAT JSONEachRow") {
        ""
    } else {
        "[]\n[]\n"
    };
    (StatusCode::OK, body).into_response()
}

/// A stand-in ClickHouse, and the open core's reader over it.
async fn stand_in(catalog: bool, names_missing: bool) -> (Arc<StandIn>, Telemetry) {
    start(StandIn {
        catalog,
        names_missing,
        ..StandIn::default()
    })
    .await
}

async fn start(state: StandIn) -> (Arc<StandIn>, Telemetry) {
    let state = Arc::new(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/", post(answer))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = ClickHouse::new(Connection {
        endpoint: format!("http://{address}"),
        user: "reader".into(),
        password: "reader".into(),
        timeout: std::time::Duration::from_secs(30),
    })
    .unwrap();
    let reader = ClickHouseTelemetry::new(client, "default");
    // The persistent refusal case needs the busy answer, without a 20-second wait in the test.
    let reader = if matches!(state.data_fault, Some(Fault::Busy)) {
        reader.with_room_wait(std::time::Duration::ZERO)
    } else {
        reader
    };
    (state, Telemetry::new(Arc::new(reader)))
}

/// Each statement sent, with its kind and how many times, for the record.
fn statements(stand_in: &StandIn) -> String {
    stand_in
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(key, (kind, tries))| {
            let sql: String = key.chars().take(160).collect();
            format!("  {kind:?} x{tries}: {}", sql.replace('\n', " "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// How many times each statement of each kind was sent, sorted.
fn tries(stand_in: &StandIn) -> BTreeMap<Kind, Vec<usize>> {
    let mut out: BTreeMap<Kind, Vec<usize>> = BTreeMap::new();
    for (kind, tries) in stand_in.sent.lock().unwrap().values() {
        out.entry(*kind).or_default().push(*tries);
    }
    for tries in out.values_mut() {
        tries.sort();
    }
    out
}

fn case(route: &str, path: &str, body: Value) -> Case {
    serde_json::from_value(json!({
        "name": route,
        "route": route,
        "source": "written",
        "keys": [],
        "credential": "admin",
        "stored": {},
        "request": {"method": "POST", "path": path, "json": body},
        "response": {"status": 200},
        "matchers": {},
    }))
    .unwrap()
}

fn query(document: Value) -> Case {
    case(
        "POST /api/telemetry/query",
        "/api/telemetry/query",
        json!({ "document": document }),
    )
}

/// Every line logged while `run` runs, and its output.
async fn logged<F: std::future::Future>(run: F) -> (Vec<String>, F::Output) {
    #[derive(Clone)]
    struct Lines(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let lines = Lines(Arc::new(Mutex::new(Vec::new())));
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let output = {
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        run.await
    };
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    (text.lines().map(str::to_owned).collect(), output)
}

/// The reads that waited for room, by the lines they logged: those that got it, and those answered
/// busy. Each read the stand-in answers after refusing it twice waited once; no other read did.
fn waited(lines: &[String], sent: &BTreeMap<Kind, Vec<usize>>) {
    let room = lines
        .iter()
        .filter(|l| l.contains("waited for room") && l.contains("got it"));
    let busy = lines
        .iter()
        .filter(|l| l.contains("waited for room") && l.contains("busy"));
    let required: usize = sent
        .get(&Kind::Data)
        .map_or(0, |tries| tries.iter().map(|n| n / 3).sum());
    assert_eq!(room.count(), required, "{lines:#?}\n{sent:?}");
    assert_eq!(busy.count(), 0, "{lines:#?}");
}

#[tokio::test]
async fn a_read_the_answer_goes_without_is_tried_once_at_the_cap_and_the_others_wait() {
    // A count of spans carrying an attribute no sample has named: the catalog and the name check
    // refused once each (its names left unchecked, busy); the count waited for; the plan's
    // estimates refused once (no estimate).
    let (state, telemetry) = stand_in(false, false).await;
    let (lines, answer) = logged(answer_reading(
        &query(json!({
            "version": "struct-condition/1",
            "kind": "query",
            "result": "scalar",
            "range": {"last": "1h"},
            "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                         "filter": "attributes.probe.custom = 'x'"}]
        })),
        telemetry,
    ))
    .await;
    let answer = answer.unwrap();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    let sent = tries(&state);
    println!(
        "query: {} {body}\nsent: {sent:?}\n{}",
        answer.status,
        statements(&state)
    );
    assert_eq!(answer.status, 200, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(
        body["namesUnchecked"]["names"][0]["reason"], "busy",
        "{body}"
    );
    assert_eq!(body["plan"]["estimatedRows"], Value::Null, "{body}");
    assert_eq!(
        body["plan"]["queries"][0]["reason"], "no rollup holds traces",
        "{body}"
    );
    assert!(
        lines.iter().any(|line| {
            line.contains("rollup_catalog_result=\"busy\"")
                && line.contains("rollup_miss_reason=\"no_rollup\"")
        }),
        "{lines:?}"
    );
    for kind in [Kind::Catalog, Kind::NameCheck, Kind::Estimate] {
        let tried = sent
            .get(&kind)
            .unwrap_or_else(|| panic!("no {kind:?} read: {sent:?}"));
        assert!(tried.iter().all(|n| *n == 1), "{kind:?}: {sent:?}");
    }
    assert!(sent[&Kind::Data].iter().all(|n| *n == 3), "{sent:?}");
    waited(&lines, &sent);
}

#[tokio::test]
async fn request_logs_distinguish_catalog_hits_from_plans_and_omit_query_values() {
    let (_, telemetry) = stand_in(true, false).await;
    for (cache, filter, hits, misses) in [
        ("miss", "service.name = 'private-probe'", 1, 0),
        ("hit", "span.id = 'private-probe'", 0, 1),
    ] {
        let (lines, answer) = logged(answer_reading(
            &query(json!({
                "version": "struct-condition/1", "kind": "query", "result": "scalar",
                "range": {"start": "2026-12-09T19:00:30Z", "end": "2026-12-09T20:00:00Z"},
                "queries": [{"name": "private_probe", "signal": "traces",
                             "aggregation": "count()", "filter": filter}]
            })),
            telemetry.clone(),
        ))
        .await;
        let body: Value = serde_json::from_slice(&answer.unwrap().body).unwrap();
        let request = lines
            .iter()
            .find(|l| l.contains("struct_api::request"))
            .unwrap();
        for field in [
            format!("rollup_catalog=\"{cache}\""),
            "rollup_catalog_result=\"available\"".into(),
            format!("rollup_hits={hits}"),
            format!("rollup_misses={misses}"),
            format!("rollup_raw_edges={hits}"),
        ] {
            assert!(request.contains(&field), "{field}: {request} {body}");
        }
        if misses > 0 {
            assert!(
                request.contains("rollup_miss_reason=\"ineligible\""),
                "{request}"
            );
        }
        assert!(
            !request.contains("private") && !request.contains("span.id"),
            "{request}"
        );
    }
}

/// The runner reports its plans even when a data read fails, but a router timeout can drop
/// the runner before it reports them. In that case the catalog lookup alone is known.
#[tokio::test]
async fn request_log_distinguishes_failed_plans_from_a_runner_dropped_at_the_router_deadline() {
    use std::time::Duration;

    use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
    use struct_api::conformance::{case_signing_secret, send};
    use struct_api::store::MemoryStore;
    use struct_api::time::SystemClock;
    use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};

    let case = query(json!({
        "version": "struct-condition/1", "kind": "query", "result": "scalar",
        "range": {"start": "2026-12-09T19:54:20Z", "end": "2026-12-09T19:59:20Z"},
        "queries": [{"name": "private_probe", "signal": "logs", "aggregation": "count()",
                     "groupBy": ["severity_text"]}]
    }));
    let store = Arc::new(MemoryStore::new());
    let key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        &SystemClock,
        AdminKeySource::Given(key.clone()),
    )
    .await
    .unwrap();
    for fault in [Fault::Busy, Fault::Memory, Fault::Pending] {
        let (state, telemetry) = start(StandIn {
            catalog: true,
            data_fault: Some(fault),
            ..StandIn::default()
        })
        .await;
        assert!(!telemetry.rollup_catalog().await.is_empty());
        let app = App::new(AppParts {
            store: store.clone(),
            clock: Arc::new(SystemClock),
            signing_secret: case_signing_secret(),
            verify_only: Vec::new(),
            config: ApiConfig::default(),
        })
        .with_telemetry(telemetry);
        let router = router(
            InstallationKeys::new(app),
            Limits {
                request_timeout: Duration::from_secs(1),
                ..Limits::default()
            },
        );
        let (lines, answer) =
            logged(send(&router, &case.request, Some(format!("Bearer {key}")))).await;
        let answer = answer.unwrap();
        let body = answer.json().unwrap();
        let requests: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("struct_api::request"))
            .collect();
        assert_eq!(requests.len(), 1, "{lines:?}");
        let log = requests[0];
        assert!(log.contains(&format!("status={}", answer.status)), "{log}");
        assert!(
            lines
                .iter()
                .all(|l| !l.contains("private") && !l.contains(&key)),
            "{lines:?}"
        );
        assert!(
            log.contains("rollup_catalog=\"hit\"")
                && log.contains("rollup_catalog_result=\"available\""),
            "{log}"
        );
        assert_eq!(tries(&state)[&Kind::Catalog], [1, 1, 1, 1]);
        assert_eq!(tries(&state)[&Kind::Data], [1]);
        assert!(!log.contains("rollup_miss_reason"), "{log}");
        match fault {
            Fault::Busy => {
                assert_eq!(answer.status, 503, "{body}");
                assert_eq!(body["detail"]["code"], "telemetry_query_busy");
                assert_eq!(answer.headers["retry-after"], "5");
            }
            Fault::Memory => {
                assert_eq!(answer.status, 200, "{body}");
                assert!(body["error"]
                    .as_str()
                    .unwrap()
                    .contains("MEMORY_LIMIT_EXCEEDED"));
                assert_eq!(body["plan"]["queries"][0]["source"], "R2");
            }
            Fault::Pending => {
                assert_eq!(answer.status, 503, "{body}");
                assert_eq!(body, json!({"detail": "Request timed out"}));
            }
        }
        for (field, count) in [
            ("rollup_hits", 1),
            ("rollup_misses", 0),
            ("rollup_raw_edges", 2),
        ] {
            if matches!(fault, Fault::Pending) {
                assert!(!log.contains(field), "{log}");
            } else {
                assert!(log.contains(&format!("{field}={count}")), "{log}");
            }
        }
    }
}

#[tokio::test]
async fn a_busy_recheck_preserves_the_rollup_boundary_and_the_raw_tail() {
    let (state, telemetry) = stand_in(true, false).await;
    let case = query(json!({
        "version": "struct-condition/1", "kind": "query", "result": "scalar",
        "range": {"start": "2026-12-09T19:59:00Z", "end": "2026-12-09T20:01:00Z"},
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}]
    }));
    let mut plans = Vec::new();
    for result in ["available", "reused"] {
        let (lines, answer) = logged(answer_reading(&case, telemetry.clone())).await;
        let body: Value = serde_json::from_slice(&answer.unwrap().body).unwrap();
        assert_eq!(body["ok"], true, "{body}");
        let segments = &body["plan"]["queries"][0]["segments"];
        assert_eq!(segments[0]["source"], "R1", "{body}");
        assert_eq!(segments[0]["end"], "2026-12-09T20:00:00Z");
        assert_eq!(segments[1]["source"], "raw");
        assert_eq!(segments[1]["start"], segments[0]["end"]);
        let request = lines
            .iter()
            .find(|l| l.contains("struct_api::request"))
            .unwrap();
        assert!(
            request.contains(&format!("rollup_catalog_result=\"{result}\"")),
            "{request}"
        );
        let age = request
            .split_whitespace()
            .find_map(|field| field.strip_prefix("rollup_catalog_age_ms="))
            .map(|value| value.parse::<u64>().unwrap());
        if result == "reused" {
            assert!(
                age.is_some_and(|ms| (50_000..60_000).contains(&ms)),
                "{request}"
            );
        } else {
            assert_eq!(age, None, "{request}");
        }
        plans.push(segments.clone());
        // Move the monotonic clock between real HTTP calls, never during one.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(50)).await;
        tokio::time::resume();
    }
    assert_eq!(plans[0], plans[1]);
    assert_eq!(tries(&state)[&Kind::Catalog], [1, 1, 1, 2]);
}

#[tokio::test]
async fn a_monitor_preview_s_points_wait_and_its_estimates_and_catalog_do_not() {
    // Its points waited for; the catalog and the row estimates, read by more than one caller,
    // refused at each try and never waited out: the preview's points read raw rows, without an
    // estimate.
    let (state, telemetry) = stand_in(false, false).await;
    let (lines, answer) = logged(answer_reading(
        &case(
            "POST /api/monitors/preview",
            "/api/monitors/preview",
            json!({
                "sourceType": "condition",
                "sourceConfig": {"condition": {
                    "version": "struct-condition/1", "kind": "monitor",
                    "queries": [{"name": "errors", "signal": "logs", "aggregation": "count()",
                                 "filter": "service.name = 'checkout'"}],
                    "window": "5m", "cadence": "1m",
                    "detect": {"kind": "threshold", "on": "errors", "op": ">=", "value": 2}
                }}
            }),
        ),
        telemetry,
    ))
    .await;
    let answer = answer.unwrap();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    let sent = tries(&state);
    println!(
        "preview: {} {body}\nsent: {sent:?}\n{}",
        answer.status,
        statements(&state)
    );
    assert_eq!(answer.status, 200, "{body}");
    assert!(sent.contains_key(&Kind::Estimate) && sent.contains_key(&Kind::Catalog));
    assert!(sent[&Kind::Data].iter().all(|n| *n == 3), "{sent:?}");
    waited(&lines, &sent);
}

fn describe_logs() -> Case {
    serde_json::from_value(json!({
        "name": "describe", "route": "GET /api/telemetry/describe", "source": "written",
        "keys": [], "credential": "admin", "stored": {},
        "request": {"method": "GET", "path": "/api/telemetry/describe", "query": "signal=logs"},
        "response": {"status": 200}, "matchers": {},
    }))
    .unwrap()
}

#[tokio::test]
async fn describe_s_listing_waits_and_its_known_keys_are_tried_once() {
    let (state, telemetry) = stand_in(false, false).await;
    let (lines, answer) = logged(answer_reading(&describe_logs(), telemetry)).await;
    let answer = answer.unwrap();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    let sent = tries(&state);
    println!("describe: {} {body}\nsent: {sent:?}", answer.status);
    assert_eq!(answer.status, 200, "{body}");
    assert_eq!(sent[&Kind::KnownKeys], [1], "{sent:?}");
    assert!(sent[&Kind::Data].iter().all(|n| *n == 3), "{sent:?}");
    waited(&lines, &sent);
}

#[tokio::test]
async fn a_missing_name_s_suggestions_read_their_known_keys_once() {
    // The name's lookup answers that it isn't there, so the query's validation reads the known keys
    // to suggest others, in tasks of their own: refused once, it answers without suggestions.
    let (state, telemetry) = stand_in(false, true).await;
    let (lines, answer) = logged(answer_reading(
        &query(json!({
            "version": "struct-condition/1",
            "kind": "query",
            "result": "scalar",
            "range": {"last": "1h"},
            "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                         "filter": "attributes.probe.custom = 'x'"}]
        })),
        telemetry,
    ))
    .await;
    let answer = answer.unwrap();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    let sent = tries(&state);
    println!("query: {} {body}\nsent: {sent:?}", answer.status);
    assert_eq!(answer.status, 200, "{body}");
    assert_eq!(sent[&Kind::KnownKeys], [1], "{sent:?}");
    assert!(
        body["errors"][0]
            .as_str()
            .is_some_and(|error| error.contains("unknown field")),
        "{body}"
    );
    waited(&lines, &sent);
}

#[tokio::test]
async fn the_first_hour_a_rollup_holds_is_tried_once_at_the_cap() {
    // The plan's read of from when the hourly span rollup holds the installation's spans, for a
    // reach older than raw rows keep: refused once, the reach is left unchecked.
    let (state, telemetry) = stand_in(false, false).await;
    let at = |text: &str| Timestamp::parse_iso(text).unwrap();
    let catalog: Vec<_> = struct_ql::rollups::rollups()
        .into_iter()
        .map(|spec| struct_ql::rollups::RollupSpec {
            covered_until: Some(at("2026-12-02T00:00:00Z")),
            ..spec
        })
        .collect();
    let hourly = catalog
        .iter()
        .find(|spec| spec.signal == Signal::Traces && spec.grain_seconds == 3600)
        .expect("the hourly span rollup");
    let reaches = [Reach {
        source: hourly.name.clone(),
        signal: Signal::Traces,
        start: at("2026-10-01T00:00:00Z"),
        end: at("2026-11-03T00:00:00Z"),
    }];
    let clock = Arc::new(FixedClock::new(
        chrono::DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
            .unwrap()
            .into(),
    ));
    let (lines, held) = logged(first_held(
        clock,
        telemetry.reader.as_ref(),
        telemetry.scope(),
        &catalog,
        &reaches,
        10.0,
    ))
    .await;
    let sent = tries(&state);
    println!(
        "first held: {held:?}\nsent: {sent:?}\n{}",
        statements(&state)
    );
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(sent[&Kind::FirstHeld], [1], "{sent:?}");
    waited(&lines, &sent);
}
