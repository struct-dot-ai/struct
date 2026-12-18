//! A read at its login's query cap waits for room only as long as its call's own time allows,
//! through the routes, on a paused clock. The reader here is refused at the cap by every try, as a
//! full login refuses it, and waits for room as the ClickHouse reader does
//! (`store::telemetry::room::with_room`), so each route's answer and the time it took show where its
//! call cut the wait: describe at the 5 seconds its 35 leave after a whole query; a monitor's check
//! and an Observation's verification run at the 30 their 60 leave, busy and not stopped by the
//! budget; and a verification's raw walk, whose estimate of the rest waits as its reads do.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case};
use struct_api::observations::telemetry::{Encodings, Ran as ObservationRan, Reads};
use struct_api::observations::MemoryObservations;
use struct_api::store::telemetry::check::{self, Budget, Inputs, Ran};
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::room::{random_jitter, with_room, Jitter};
use struct_api::store::telemetry::{
    Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::time::Clock;
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::{Json, Monitor, Row, Timestamp};
use tokio::time::Instant;

const AT_CAP: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user reader. \
                      Current: 2, maximum: 2. (TOO_MANY_SIMULTANEOUS_QUERIES)";

/// A ClickHouse reader whose login stays full: every try refused at its cap, waited out for
/// `wait` as the ClickHouse reader waits.
struct AtCap {
    wait: Duration,
    jitter: Jitter,
    tries: AtomicUsize,
}

impl AtCap {
    fn new(wait: u64) -> AtCap {
        AtCap {
            wait: Duration::from_secs(wait),
            jitter: random_jitter(),
            tries: AtomicUsize::new(0),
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
        Err(ReadError::Busy(AT_CAP.into()))
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        with_room(
            self.wait,
            &self.jitter,
            |_: &()| true,
            || {
                self.tries.fetch_add(1, Ordering::SeqCst);
                async { Err(()) }
            },
        )
        .await
        .map_err(|()| QueryReadError::server(Some(202), AT_CAP))
    }

    fn scope(&self) -> &ReadScope {
        static SCOPE: std::sync::LazyLock<ReadScope> =
            std::sync::LazyLock::new(|| ReadScope::single("default"));
        &SCOPE
    }
}

fn case(method: &str, path: &str, query: &str, body: Option<Value>) -> Case {
    let mut request = json!({"method": method, "path": path, "query": query});
    if let Some(body) = body {
        request["json"] = body;
    }
    serde_json::from_value(json!({
        "name": format!("{method} {path}"),
        "route": format!("{method} {path}"),
        "source": "written",
        "keys": [],
        "credential": "admin",
        "stored": {},
        "request": request,
        "response": {"status": 200},
        "matchers": {},
    }))
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn describe_s_reads_wait_at_most_the_five_seconds_its_deadline_leaves() {
    let reader = Arc::new(AtCap::new(20));
    let started = Instant::now();
    let answer = answer_reading(
        &case("GET", "/api/telemetry/describe", "signal=logs", None),
        Telemetry::new(reader.clone()),
    )
    .await
    .unwrap();
    let took = started.elapsed();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    println!(
        "describe: {} after {took:?}, {} tries: {body}",
        answer.status,
        reader.tries.load(Ordering::SeqCst)
    );
    assert_eq!(answer.status, 503, "{body}");
    assert_eq!(answer.headers["retry-after"], "5");
    assert_eq!(body["detail"]["code"], "telemetry_query_busy", "{body}");
    // Its 5 seconds, not the reader's 20 nor the route's 35.
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(6), "{took:?}");
    assert!(reader.tries.load(Ordering::SeqCst) > 1);
}

/// The time as tokio's clock moves it, from `at`: a paused test's budgets run down with it.
struct Following {
    at: DateTime<Utc>,
    from: Instant,
}

impl Clock for Following {
    fn now(&self) -> DateTime<Utc> {
        self.at + chrono::Duration::from_std(self.from.elapsed()).unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn a_monitor_check_at_the_cap_ends_busy_before_its_budget_does() {
    // A wait of 60, which the check's 60 seconds cut to the 30 they leave after a whole query: the
    // read is answered busy, which a save check reads as ClickHouse unavailable and a preview as a
    // failed point, where the budget ending the wait would have called the condition too heavy.
    let reader = Arc::new(AtCap::new(60));
    let telemetry = Telemetry::new(reader.clone());
    let at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .into();
    let clock = Arc::new(Following {
        at,
        from: Instant::now(),
    });
    // A check's own budget (`routes::monitors_checks::CHECK_BUDGET_SECONDS`).
    let deadline = Deadline::new(clock, 60.0);
    let doc = Monitor::from_json(
        &Json::parse(
            r#"{"version": "struct-condition/1", "kind": "monitor",
                "queries": [{"name": "errors", "signal": "logs", "aggregation": "count()",
                             "filter": "service.name = 'checkout'"}],
                "window": "5m", "cadence": "1m",
                "detect": {"kind": "threshold", "on": "errors", "op": ">=", "value": 2}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let now = Timestamp::parse_iso("2026-12-03T00:00:00Z").unwrap();
    let started = Instant::now();
    let ran = check::run(
        &telemetry,
        doc,
        now,
        Routing {
            catalog: Vec::new(),
            now,
        },
        Inputs {
            bands: None,
            cursor: None,
            metric_types: Vec::new(),
            named_sets: HashMap::new(),
        },
        Budget {
            own: &deadline,
            outer: None,
        },
    )
    .await
    .unwrap();
    let took = started.elapsed();
    let Ran::Done { result, .. } = ran else {
        panic!("the check raised");
    };
    let error = result.error.expect("a failed read");
    println!(
        "check: after {took:?}, {} tries: {error}",
        reader.tries.load(Ordering::SeqCst)
    );
    assert!(
        error.contains("Too many simultaneous queries for user"),
        "{error}"
    );
    assert!(!error.contains("time budget"), "{error}");
    assert!(took >= Duration::from_secs(30), "{took:?}");
    assert!(took < Duration::from_secs(31), "{took:?}");
}

#[tokio::test(start_paused = true)]
async fn an_observation_verification_run_at_the_cap_ends_busy_before_its_budget_does() {
    // The verification's query document, with a wait of 60 and its 60 seconds: busy at 30, a
    // failed read refused for capacity, where the budget ending the wait would have raised its
    // time budget's error.
    let telemetry = Telemetry::new(Arc::new(AtCap::new(60)));
    let at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .into();
    let clock: Arc<dyn Clock> = Arc::new(Following {
        at,
        from: Instant::now(),
    });
    let encodings = Encodings::new(Arc::new(MemoryObservations::new(clock)));
    let reads = Reads {
        telemetry: &telemetry,
        encodings: &encodings,
        installation: "installation",
        scope: ReadScope::single("default"),
        routing: None,
    };
    let document = Json::parse(
        r#"{"version": "struct-condition/1", "kind": "query", "result": "scalar",
            "range": {"last": "1h"},
            "queries": [{"name": "A", "signal": "logs", "aggregation": "count()"}]}"#,
    )
    .unwrap();
    let now = Timestamp::parse_iso("2026-12-03T00:00:00Z").unwrap();
    let started = Instant::now();
    let ran = reads
        .run(&document, now, Duration::from_secs(60))
        .await
        .unwrap();
    let took = started.elapsed();
    println!("verification: after {took:?}: {ran:?}");
    match ran {
        ObservationRan::Failed { text, busy, logged } => {
            assert!(busy, "{text}");
            assert!(
                text.contains("Too many simultaneous queries for user"),
                "{text}"
            );
            // What a log line says of it is the refusal's code and name, never ClickHouse's words.
            assert_eq!(
                logged,
                "Received ClickHouse exception, code: 202 (TOO_MANY_SIMULTANEOUS_QUERIES)"
            );
        }
        other => panic!("not a busy failure: {other:?}"),
    }
    assert!(took >= Duration::from_secs(30), "{took:?}");
    assert!(took < Duration::from_secs(31), "{took:?}");
}

/// A login that fills after a raw walk's first window. That read answers with no rows and
/// ClickHouse's read summary; every try after it is refused at the cap and waited out as `AtCap`
/// waits. The tries are counted by what they read: the walk's `EXPLAIN ESTIMATE` of the rest, the
/// plan's cold estimates, and the windows.
struct FullAfterFirstWindow {
    wait: Duration,
    jitter: Jitter,
    windows: AtomicUsize,
    walk_estimate_tries: AtomicUsize,
    plan_estimate_tries: AtomicUsize,
    window_tries: AtomicUsize,
}

impl FullAfterFirstWindow {
    fn new(wait: u64) -> FullAfterFirstWindow {
        FullAfterFirstWindow {
            wait: Duration::from_secs(wait),
            jitter: random_jitter(),
            windows: AtomicUsize::new(0),
            walk_estimate_tries: AtomicUsize::new(0),
            plan_estimate_tries: AtomicUsize::new(0),
            window_tries: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl TelemetryReader for FullAfterFirstWindow {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_summarized(
        &self,
        request: &struct_ql::ReadRequest,
    ) -> Result<(Vec<Row>, Option<struct_ql::ReadSummary>), QueryReadError> {
        // The walk's estimate is no window.
        if request.sql.starts_with("EXPLAIN ESTIMATE ") {
            return self.query(request).await.map(|rows| (rows, None));
        }
        if self.windows.fetch_add(1, Ordering::SeqCst) == 0 {
            let summary = struct_ql::ReadSummary {
                read_rows: 60_000,
                read_bytes: 60_000_000,
                elapsed_ns: 30_000_000,
            };
            return Ok((Vec::new(), Some(summary)));
        }
        self.query(request).await.map(|rows| (rows, None))
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        let tries = if !read.sql.starts_with("EXPLAIN ESTIMATE ") {
            &self.window_tries
        } else if read
            .settings
            .iter()
            .any(|(name, _)| name == "use_query_condition_cache")
        {
            &self.plan_estimate_tries
        } else {
            &self.walk_estimate_tries
        };
        with_room(
            self.wait,
            &self.jitter,
            |_: &()| true,
            || {
                tries.fetch_add(1, Ordering::SeqCst);
                async { Err(()) }
            },
        )
        .await
        .map_err(|()| QueryReadError::server(Some(202), AT_CAP))
    }

    fn scope(&self) -> &ReadScope {
        static SCOPE: std::sync::LazyLock<ReadScope> =
            std::sync::LazyLock::new(|| ReadScope::single("default"));
        &SCOPE
    }
}

#[tokio::test(start_paused = true)]
async fn a_verification_walk_s_estimate_at_the_cap_is_tried_once_and_the_run_ends_busy_at_once() {
    // A raw read of health records, as the verification pages them, with 10 seconds left and a
    // wait of 60. Its first window answers, then the login is full. With less than a whole query
    // left, the walk's estimate of the rest is tried once, as the run's reads are, and left
    // unanswered; the next window is refused the same way, and the run ends busy at once. An
    // estimate that waited out the budget would leave the next read no time, and the verification
    // would answer that the read failed rather than that the reads are busy.
    let reader = Arc::new(FullAfterFirstWindow::new(60));
    let telemetry = Telemetry::new(reader.clone());
    let at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-12-03T12:00:00Z")
        .unwrap()
        .into();
    let clock: Arc<dyn Clock> = Arc::new(Following {
        at,
        from: Instant::now(),
    });
    let encodings = Encodings::new(Arc::new(MemoryObservations::new(clock)));
    let reads = Reads {
        telemetry: &telemetry,
        encodings: &encodings,
        installation: "installation",
        scope: ReadScope::single("default"),
        routing: None,
    };
    let document = Json::parse(
        r#"{"version": "struct-condition/1", "kind": "query", "result": "raw",
            "range": {"start": "2026-12-03T11:00:00Z", "end": "2026-12-03T12:00:00Z"},
            "queries": [{"name": "health", "signal": "logs",
                         "filter": "service.name = 'checkout'",
                         "select": ["timestamp", "severity_number", "attributes"],
                         "limit": 100}]}"#,
    )
    .unwrap();
    let now = Timestamp::parse_iso("2026-12-03T12:00:00Z").unwrap();
    let started = Instant::now();
    let ran = reads
        .run(&document, now, Duration::from_secs(10))
        .await
        .unwrap();
    let took = started.elapsed();
    let tries = |n: &AtomicUsize| n.load(Ordering::SeqCst);
    println!(
        "verification walk: after {took:?}, {} windows, estimate tries {} (plan {}), window tries {}: {ran:?}",
        tries(&reader.windows),
        tries(&reader.walk_estimate_tries),
        tries(&reader.plan_estimate_tries),
        tries(&reader.window_tries),
    );
    match ran {
        ObservationRan::Failed { text, busy, logged } => {
            assert!(busy, "{text}");
            assert!(
                text.contains("Too many simultaneous queries for user"),
                "{text}"
            );
            // What a log line says of it is the refusal's code and name, never ClickHouse's words.
            assert_eq!(
                logged,
                "Received ClickHouse exception, code: 202 (TOO_MANY_SIMULTANEOUS_QUERIES)"
            );
        }
        other => panic!("not a busy failure: {other:?}"),
    }
    assert_eq!(tries(&reader.windows), 2);
    assert_eq!(tries(&reader.walk_estimate_tries), 1);
    assert_eq!(tries(&reader.window_tries), 1);
    assert!(took < Duration::from_secs(1), "{took:?}");
}
