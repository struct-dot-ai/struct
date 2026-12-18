//! A preview's status with call counts, through the route: each process's coverage from its call
//! and match points, the coverage summary, and the one counts read that brings both, the call
//! counter's under its call Observation's reserved ID. Telemetry is a
//! reader that answers the counts and health reads with synthetic rows, or, in the `#[ignore]`d
//! test, a real ClickHouse holding synthetic points:
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test observation_preview_calls -- --ignored --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs. The test migrates a database of its own and
//! drops it when it passes (`STRUCT_API_TEST_KEEP=1` keeps it).

mod clickhouse_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use chrono::{DateTime, Duration as Span, TimeZone, Utc};
use http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::ADMIN_KEY;
use struct_api::observations::catalog::CatalogRow;
use struct_api::observations::listing::match_totals_read;
use struct_api::observations::model::{DefinitionRow, DraftRow, OverlayRow, PublicationRow};
use struct_api::observations::{
    MemoryObservations, ObservationStore, Observations, ObservationsConfig,
};
use struct_api::store::telemetry::{
    Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_ql::{ReadRequest, Row, RowValue};
use struct_telemetry::{ClickHouse, Connection};
use tower::ServiceExt;

const DRAFT: &str = "d0c5a1e0-0000-4000-8000-000000000006";
const PREVIEW: &str = "preview-d0c5a1e0-0000-4000-8000-000000000006-1";
const CALLS: &str = "observation_preview.calls.job.done";

fn published() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 6, 1, 12, 0, 0).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    published() + Span::seconds(seconds)
}

/// Answers the counts and health reads with fixed rows, and keeps the statements it was sent.
struct Reads {
    counts: Vec<Row>,
    health: Vec<Row>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl TelemetryReader for Reads {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Err(ReadError::Failed("not read here".into()))
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.asked.lock().unwrap().push(request.sql.clone());
        Ok(if request.sql.contains("metrics_sum") {
            self.counts.clone()
        } else {
            self.health.clone()
        })
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        unreachable!("a preview's status sends no bound statement")
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("default"));
        &SCOPE
    }
}

fn text(value: &str) -> RowValue {
    RowValue::Str(value.to_owned())
}

fn millis(at: DateTime<Utc>) -> i128 {
    i128::from(at.timestamp_millis())
}

/// One process's total for `observation_id` (`job.done`, or its call counter's [`CALLS`]), as the
/// counts read returns it.
fn count(instance: &str, observation_id: &str, total: i128, last: DateTime<Utc>) -> Row {
    Row::new(vec![
        ("service_name".into(), text("checkout")),
        ("instance_id".into(), text(instance)),
        ("observation_id".into(), text(observation_id)),
        ("output".into(), text("/emit/event")),
        ("matches".into(), RowValue::Int(total)),
        ("last_ms".into(), RowValue::Int(millis(last))),
        ("last_start_ms".into(), RowValue::Int(millis(published()))),
    ])
}

/// An SDK health record `event` of stream `stream`'s condition `key` at process sequence
/// `sequence`, naming the Observation `named`, or none when it is empty; with no `reason` it is a
/// representative record.
fn record(event: &str, stream: &str, key: &str, reason: &str, sequence: u32, named: &str) -> Row {
    let field = |name: &str, value: &str| (format!("struct.observations.{name}"), text(value));
    let mut fields = vec![
        field("stream_id", stream),
        field("condition_key", key),
        field("process_sequence", &sequence.to_string()),
        field("observation_id", named),
    ];
    if !reason.is_empty() {
        fields.push(field("reason", reason));
        fields.push(field("code", "capacity"));
    }
    Row::new(vec![
        ("timestamp".into(), text("2030-06-01 12:00:30.000000000")),
        ("event".into(), text(event)),
        ("attributes".into(), RowValue::Map(fields)),
    ])
}

/// An SDK health record saying stream `stream` could not install the preview's `job.done`.
fn not_installed(stream: &str) -> Row {
    not_installed_member(stream, "job.done")
}

/// An SDK health record saying stream `stream` could not install the preview Observation for
/// `member`: a source Observation's ID, or a call counter's label.
fn not_installed_member(stream: &str, member: &str) -> Row {
    let field = |name: &str, value: &str| (format!("struct.observations.{name}"), text(value));
    Row::new(vec![
        ("timestamp".into(), text("2030-06-01 12:00:30.000000000")),
        ("event".into(), text("struct.observations.health")),
        (
            "attributes".into(),
            RowValue::Map(vec![
                field("stream_id", stream),
                field("condition_key", "k1"),
                field("reason", "install_failed"),
                field("process_sequence", "1"),
                field(
                    "observation_id",
                    &format!("observation_preview.{DRAFT}.1.{member}"),
                ),
            ]),
        ),
    ])
}

/// A 5-minute preview of one Observation for `checkout` in `production`, published at
/// [`published`], read at `now`, over `reads`.
async fn status(now: DateTime<Utc>, reads: Arc<dyn TelemetryReader>) -> (u16, Value) {
    let clock = Arc::new(FixedClock::new(published()));
    let memory = Arc::new(MemoryObservations::new(clock.clone()));
    let prefix = format!("observation_preview.{DRAFT}.1.");
    let counting = "c0c5a1e0-0000-4000-8000-000000000006";
    let actor = json!({"kind": "api_key", "channel": "api", "credentialId": "admin"});
    let validation = json!({"compiler": {"languageVersion": "0.1.0",
        "normalizationVersion": "sil-normalized/1", "artifactFormat": "sil-definition/1"},
        "validatedAgainstRevision": 0, "findings": []});
    let mut tx = memory.begin().await.unwrap();
    tx.get_or_create_scope("checkout", "production", "scope-1", "scope_inc_status")
        .await
        .unwrap();
    for (id, kind, overlay, completion, operations) in [
        (
            DRAFT,
            "baseline",
            None,
            None,
            json!([{"kind": "addObservation", "observationId": "job.done", "enabled": true,
                    "description": "When a job finishes",
                    "versions": [{"definitionId": "def_source", "description": null}]}]),
        ),
        (
            counting,
            "overlay",
            Some(PREVIEW.to_owned()),
            Some(json!({"expiresAfterSeconds": 300})),
            json!([{"kind": "addObservation", "observationId": format!("{prefix}job.done"),
                    "enabled": true, "description": "Preview of job.done",
                    "versions": [{"definitionId": "def_06preview", "description": null}]}]),
        ),
    ] {
        tx.create_draft(DraftRow {
            id: id.into(),
            scope_id: "scope-1".into(),
            target_kind: kind.into(),
            target_overlay_id: overlay,
            expected_target_revision: 0,
            dependencies: json!([]),
            completion,
            operations,
            validation: validation.clone(),
            created_by: Some("token:admin".into()),
            creator: Some(actor.clone()),
            created_at: published(),
        })
        .await
        .unwrap();
    }
    assert!(tx
        .create_overlay(OverlayRow {
            scope_id: "scope-1".into(),
            overlay_id: PREVIEW.into(),
            revision: 1,
            expires_at: at(300),
            expiry_generation: 1,
            ended_at: None,
            preview_id: Some(PREVIEW.into()),
            created_at: published(),
            updated_at: published(),
        })
        .await
        .unwrap());
    tx.record_publication(PublicationRow {
        id: "c0c5a1e0-0000-4000-8000-00000000aaaa".into(),
        scope_id: "scope-1".into(),
        draft_id: counting.into(),
        revision: 1,
        target_revision: 1,
        expires_at: Some(at(300)),
        published_by: Some("token:admin".into()),
        publisher: Some(actor),
        created_at: published(),
    })
    .await
    .unwrap();
    tx.create_or_get_definition(DefinitionRow {
        content_digest: "sha256:def_06preview".into(),
        id: "def_06preview".into(),
        artifact_format: "sil-definition/1".into(),
        language_version: "0.1.0".into(),
        normalization_version: "sil-normalized/1".into(),
        artifact_json: json!({"artifact_format": "sil-definition/1", "definition":
            {"target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"}}})
        .to_string(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    clock.set(now);

    let store = Arc::new(MemoryStore::new());
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(ADMIN_KEY.into()),
    )
    .await
    .unwrap();
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_telemetry(Telemetry::new(reads))
    .with_observations(Observations::new(
        memory,
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ));
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/observations/previews/{PREVIEW}"))
        .header("host", "localhost")
        .header("authorization", format!("Bearer {ADMIN_KEY}"))
        .body(Body::empty())
        .unwrap();
    let response = router(InstallationKeys::new(app), Limits::default())
        .oneshot(request)
        .await
        .unwrap();
    let code = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn process<'a>(answer: &'a Value, instance: &str) -> &'a Value {
    answer["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|process| process["instanceId"] == instance)
        .unwrap_or_else(|| panic!("{instance} is not listed: {answer}"))
}

#[tokio::test]
async fn a_call_counter_s_health_is_listed_as_its_source_observation() {
    let reads = Arc::new(Reads {
        counts: Vec::new(),
        // Once for a process whose copy is also unavailable.
        health: vec![
            not_installed("s1"),
            not_installed_member("s1", CALLS),
            not_installed_member("s2", CALLS),
        ],
        asked: Mutex::new(Vec::new()),
    });
    let (code, answer) = status(at(120), reads).await;
    assert_eq!(code, 200, "{answer}");
    let listed: Vec<(&str, &str)> = answer["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["streamId"].as_str().unwrap(),
                item["observationId"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(listed, [("s1", "job.done"), ("s2", "job.done")]);
    assert_eq!(answer["coverage"]["unavailable"], 2);
}

#[tokio::test]
async fn a_whole_slice_condition_whose_representative_is_a_call_counter_names_its_source() {
    let copy = format!("observation_preview.{DRAFT}.1.job.done");
    let calls = format!("observation_preview.{DRAFT}.1.{CALLS}");
    let condition = "struct.observations.health";
    let representative = "struct.observations.health.representative_id";
    let unavailable = |health: Vec<Row>| async move {
        let reads = Arc::new(Reads {
            counts: Vec::new(),
            health,
            asked: Mutex::new(Vec::new()),
        });
        let (code, answer) = status(at(120), reads).await;
        assert_eq!(code, 200, "{answer}");
        let listed: Vec<Value> = answer["unavailable"].as_array().unwrap().clone();
        (listed, answer["coverage"]["unavailable"].clone())
    };
    let active = vec![
        // A whole-slice condition, and its representative at the same sequence: the call counter.
        record(condition, "s1", "slice", "refused", 3, ""),
        record(representative, "s1", "slice", "", 3, &calls),
        // Another preview's representative of the same condition is not this preview's.
        record(
            representative,
            "s1",
            "slice",
            "",
            3,
            "observation_preview.other.1.job.done",
        ),
        // The same reason and code, named directly by the counting copy.
        record(condition, "s1", "direct", "refused", 3, &copy),
    ];
    let (listed, streams) = unavailable(active.clone()).await;
    assert_eq!(
        listed,
        [
            json!({"streamId": "s1", "observationId": "job.done", "reason": "refused",
                "code": "capacity"})
        ]
    );
    assert_eq!(streams, 1);
    // Both conditions recover at a later sequence.
    let mut recovered = active;
    recovered.push(record(condition, "s1", "slice", "recovered", 4, ""));
    recovered.push(record(condition, "s1", "direct", "recovered", 4, &copy));
    let (listed, streams) = unavailable(recovered).await;
    assert_eq!(listed, Vec::<Value>::new());
    assert_eq!(streams, 0);
}

#[tokio::test]
async fn later_call_points_extend_the_match_rate_window() {
    // 3 matches collected at 60 s, then only call points at 120 s: the process kept running the
    // hook and matched nothing more, which a delta counter does not send.
    let reads = Arc::new(Reads {
        counts: vec![
            count("i-1", "job.done", 3, at(60)),
            count("i-1", CALLS, 5, at(120)),
        ],
        health: Vec::new(),
        asked: Mutex::new(Vec::new()),
    });
    let (code, answer) = status(at(150), reads).await;
    assert_eq!(code, 200, "{answer}");
    let view = process(&answer, "i-1");
    assert_eq!(
        (view["matches"].as_i64(), view["calls"].as_i64()),
        (Some(3), Some(5))
    );
    assert_eq!(view["windowSeconds"], 120.0);
    assert_eq!(view["matchesPerSecond"], 0.025);
    assert!(view["lastCollectionAt"]
        .as_str()
        .unwrap()
        .starts_with("2030-06-01T12:02:00"));
    assert_eq!(answer["outputs"][0]["matches"], 3);
    assert_eq!(answer["outputs"][0]["matchesPerSecond"], 0.025);
}

#[tokio::test]
async fn each_process_takes_its_coverage_from_its_call_and_match_points() {
    let reads = Arc::new(Reads {
        counts: vec![
            count("i-1", "job.done", 3, at(60)),
            count("i-1", CALLS, 9, at(60)),
            // Calls arrived, matches did not: it ran the hook and matched nothing.
            count("i-2", CALLS, 4, at(90)),
            // Matches without calls: an SDK or copy that counts no calls.
            count("i-3", "job.done", 2, at(90)),
            // A zero total and no calls says nothing about coverage.
            count("i-4", "job.done", 0, at(90)),
        ],
        health: vec![not_installed("s1"), not_installed("s2")],
        asked: Mutex::new(Vec::new()),
    });
    let (code, answer) = status(at(120), reads.clone()).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["status"], "counting");
    assert_eq!(answer["processesReporting"], 4);
    let states: Vec<(&str, i64, i64)> = ["i-1", "i-2", "i-3", "i-4"]
        .iter()
        .map(|instance| {
            let view = process(&answer, instance);
            (
                view["coverage"].as_str().unwrap(),
                view["matches"].as_i64().unwrap(),
                view["calls"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("counted", 3, 9),
            ("reported_zero", 0, 4),
            ("counted", 2, 0),
            ("unknown", 0, 0)
        ]
    );
    assert_eq!(
        answer["coverage"],
        json!({"counted": 2, "reportedZero": 1, "unknown": 1, "unavailable": 2})
    );
    // Calls are not matches: the output totals hold only the match points.
    assert_eq!(answer["outputs"].as_array().unwrap().len(), 1);
    assert_eq!(answer["outputs"][0]["matches"], 5);
    assert_eq!(answer["outputs"][0]["processes"], 3);
    // One counts read brings both metrics, beside the health read.
    let asked = reads.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2);
    let counts = asked
        .iter()
        .find(|sql| sql.contains("metrics_sum"))
        .unwrap();
    assert!(counts.contains("WHERE MetricName = 'observation_preview'\n"));
}

#[tokio::test]
async fn call_points_alone_make_a_status_counting_and_none_leave_it_no_data_yet() {
    let calls = Arc::new(Reads {
        counts: vec![count("i-1", CALLS, 1, at(30))],
        health: Vec::new(),
        asked: Mutex::new(Vec::new()),
    });
    let (_, answer) = status(at(60), calls).await;
    assert_eq!(answer["status"], "counting");
    assert_eq!(process(&answer, "i-1")["coverage"], "reported_zero");
    assert_eq!(answer["outputs"], json!([]));
    let nothing = Arc::new(Reads {
        counts: Vec::new(),
        health: Vec::new(),
        asked: Mutex::new(Vec::new()),
    });
    let (_, answer) = status(at(60), nothing).await;
    assert_eq!(answer["status"], "no_data_yet");
    assert_eq!(
        answer["coverage"],
        json!({"counted": 0, "reportedZero": 0, "unknown": 0, "unavailable": 0})
    );
}

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

fn clickhouse_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S%.9f").to_string()
}

/// A point for `observation_id` from one process, collected at `last`, as the consumer stores one
/// in `otel_metrics_sum`.
fn point(
    instance: &str,
    observation_id: &str,
    value: f64,
    last: DateTime<Utc>,
    preview: &str,
    service: &str,
) -> Value {
    json!({
        "ResourceAttributes": {"deployment.environment.name": "production",
                               "service.instance.id": instance},
        "ServiceName": service, "ScopeName": "struct-sdk.observations",
        "MetricName": "observation_preview", "MetricUnit": "{match}",
        "Attributes": {"observation_preview.id": preview,
                       "observation_preview.observation_id": observation_id,
                       "observation_preview.output": "/emit/event"},
        "StartTimeUnix": clickhouse_time(published()), "TimeUnix": clickhouse_time(last),
        "Value": value, "AggregationTemporality": 1, "IsMonotonic": true,
    })
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn stored_call_and_match_points_give_each_process_its_coverage() {
    let calls = CALLS;
    let matches = "job.done";
    let ours = |instance: &str, metric: &str, value: f64, seconds: i64| {
        point(instance, metric, value, at(seconds), PREVIEW, "checkout")
    };
    let points = [
        ours("i-1", matches, 2.0, 60),
        ours("i-1", matches, 1.0, 120),
        ours("i-1", calls, 5.0, 60),
        ours("i-1", calls, 4.0, 120),
        ours("i-2", calls, 3.0, 60),
        ours("i-2", calls, 6.0, 120),
        ours("i-3", matches, 1.0, 60),
        // Matches, then only calls a collection later: the match-rate window reaches the calls.
        ours("i-7", matches, 3.0, 60),
        ours("i-7", calls, 5.0, 120),
        // Another preview's and another service's calls, and a point after the cutoff.
        point(
            "i-4",
            calls,
            7.0,
            at(60),
            "preview-someone-else-1",
            "checkout",
        ),
        point("i-5", calls, 7.0, at(60), PREVIEW, "billing"),
        ours("i-6", calls, 7.0, 700),
    ];
    let database = format!("struct_api_preview_calls_{}", std::process::id());
    let client = clickhouse_support::fresh(&connection(), &database, true).await;
    let lines: Vec<String> = points.iter().map(Value::to_string).collect();
    client
        .execute(
            &format!(
                "INSERT INTO {database}.otel_metrics_sum SETTINGS insert_deduplicate = 0 FORMAT JSONEachRow\n{}",
                lines.join("\n")
            ),
            &[],
        )
        .await
        .unwrap();
    // A whole-slice condition whose representative is the call counter, the same issue named by the
    // counting copy, and another preview's representative.
    let copy = format!("observation_preview.{DRAFT}.1.job.done");
    let counter = format!("observation_preview.{DRAFT}.1.{CALLS}");
    let record = |event: &str,
                  key: &str,
                  reason: &str,
                  sequence: u32,
                  named: &str,
                  seconds: i64| {
        let mut attributes = json!({"struct.observations.stream_id": "s1",
            "struct.observations.condition_key": key,
            "struct.observations.process_sequence": sequence.to_string(),
            "struct.observations.observation_id": named});
        if !reason.is_empty() {
            attributes["struct.observations.reason"] = json!(reason);
            attributes["struct.observations.code"] = json!("capacity");
        }
        json!({"Timestamp": at(seconds).format("%Y-%m-%d %H:%M:%S%.9f").to_string(),
               "ServiceName": "checkout", "ScopeName": "struct-sdk.observations", "EventName": event,
               "ResourceAttributes": {"deployment.environment.name": "production"},
               "LogAttributes": attributes})
    };
    let (condition, representative) = (
        "struct.observations.health",
        "struct.observations.health.representative_id",
    );
    let logs = |records: Vec<Value>| {
        let lines: Vec<String> = records.iter().map(Value::to_string).collect();
        format!(
            "INSERT INTO {database}.otel_logs SETTINGS insert_deduplicate = 0 FORMAT JSONEachRow\n{}",
            lines.join("\n")
        )
    };
    client
        .execute(
            &logs(vec![
                record(condition, "slice", "refused", 3, "", 30),
                record(representative, "slice", "", 3, &counter, 30),
                record(
                    representative,
                    "slice",
                    "",
                    3,
                    "observation_preview.other.1.job.done",
                    30,
                ),
                record(condition, "direct", "refused", 3, &copy, 30),
            ]),
            &[],
        )
        .await
        .unwrap();
    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        &database,
    ));
    // The previews list's match totals leave the call counter out.
    let row = CatalogRow {
        scope_id: "scope-1".into(),
        service_name: "checkout".into(),
        environment: "production".into(),
        observation_id: format!("observation_preview.{DRAFT}.1.job.done"),
        description: String::new(),
        enabled: true,
        artifact_ready: true,
        overlay_id: Some(PREVIEW.into()),
        expires_at: Some(at(300)),
        preview_id: Some(PREVIEW.into()),
        preview_state: Some("ended".into()),
        published_at: Some(published()),
    };
    let read = match_totals_read(reader.scope(), &[&row]).unwrap();
    let totals = reader.query_bound(&read).await.unwrap();
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0].get("matches"), Some(&RowValue::Int(7)));
    let (code, answer) = status(at(200), reader.clone()).await;
    println!(
        "{code} {} {} {}",
        answer["coverage"], answer["processes"], answer["unavailable"]
    );
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["processesReporting"], 4);
    assert_eq!(
        answer["coverage"],
        json!({"counted": 3, "reportedZero": 1, "unknown": 0, "unavailable": 1})
    );
    assert_eq!(
        answer["unavailable"],
        json!([{"streamId": "s1", "observationId": "job.done", "reason": "refused",
                "code": "capacity"}])
    );
    let seven = process(&answer, "i-7");
    assert_eq!(
        (&seven["matches"], &seven["calls"], &seven["windowSeconds"]),
        (&json!(3), &json!(5), &json!(120.0))
    );
    assert_eq!(seven["matchesPerSecond"], 0.025);
    let one = process(&answer, "i-1");
    assert_eq!((&one["matches"], &one["calls"]), (&json!(3), &json!(9)));
    let two = process(&answer, "i-2");
    assert_eq!(
        (&two["coverage"], &two["matches"], &two["calls"]),
        (&json!("reported_zero"), &json!(0), &json!(9))
    );
    assert_eq!(process(&answer, "i-3")["calls"], 0);
    assert_eq!(answer["outputs"][0]["matches"], 7);
    // Both conditions recover at a later sequence.
    client
        .execute(
            &logs(vec![
                record(condition, "slice", "recovered", 4, "", 40),
                record(condition, "direct", "recovered", 4, &copy, 40),
            ]),
            &[],
        )
        .await
        .unwrap();
    let (code, answer) = status(at(200), reader).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["unavailable"], json!([]));
    assert_eq!(answer["coverage"]["unavailable"], 0);
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
    }
}

/// `filler` processes with one match each, then process `z` whose call row for `zeta` sorts
/// before its match row, as the counts read orders them.
fn rows_across_the_cut(filler: usize) -> Vec<Row> {
    let mut rows: Vec<Row> = (0..filler)
        .map(|index| count(&format!("i-{index:05}"), "job.done", 1, at(60)))
        .collect();
    rows.push(count("z", "observation_preview.calls.zeta", 5, at(120)));
    rows.push(count("z", "zeta", 2, at(120)));
    rows
}

#[tokio::test]
async fn call_rows_share_the_row_limit_and_a_cut_read_is_neither_complete_nor_final() {
    // Read after the grace deadline: 10,000 rows are complete and final.
    let reads = |rows: Vec<Row>| {
        Arc::new(Reads {
            counts: rows,
            health: Vec::new(),
            asked: Mutex::new(Vec::new()),
        })
    };
    let (code, answer) = status(at(700), reads(rows_across_the_cut(9_998))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(true), &json!(true))
    );
    let z = process(&answer, "z");
    assert_eq!(
        (&z["coverage"], &z["matches"], &z["calls"]),
        (&json!("counted"), &json!(2), &json!(5))
    );
    assert_eq!(
        answer["coverage"],
        json!({"counted": 9_999, "reportedZero": 0, "unknown": 0, "unavailable": 0})
    );
    let totals: Vec<(&str, i64)> = answer["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|output| {
            (
                output["observationId"].as_str().unwrap(),
                output["matches"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(totals, [("job.done", 9_998), ("zeta", 2)]);
    assert!(!answer["notes"].to_string().contains("exceeded 10,000 rows"));

    // 10,001 rows: the cut keeps `z`'s calls and drops its matches. The read says it is partial,
    // and never becomes final; the summary counts what was kept, and calls stay out of the totals.
    let (code, answer) = status(at(700), reads(rows_across_the_cut(9_999))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(false), &json!(false))
    );
    assert!(answer["notes"].to_string().contains("exceeded 10,000 rows"));
    let z = process(&answer, "z");
    assert_eq!(
        (&z["coverage"], &z["matches"], &z["calls"]),
        (&json!("reported_zero"), &json!(0), &json!(5))
    );
    assert_eq!(
        answer["coverage"],
        json!({"counted": 9_999, "reportedZero": 1, "unknown": 0, "unavailable": 0})
    );
    let totals: Vec<(&str, i64)> = answer["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|output| {
            (
                output["observationId"].as_str().unwrap(),
                output["matches"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(totals, [("job.done", 9_999)]);

    // A later read within the limit is complete again.
    let (code, answer) = status(at(700), reads(rows_across_the_cut(0))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(true), &json!(true))
    );
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn stored_call_rows_share_the_row_limit_with_match_rows() {
    let database = format!("struct_api_preview_limit_{}", std::process::id());
    let client = clickhouse_support::fresh(&connection(), &database, true).await;
    let insert = |instances: std::ops::Range<usize>, extra: Vec<Value>| {
        let mut lines: Vec<String> = instances
            .map(|index| {
                point(
                    &format!("i-{index:05}"),
                    "job.done",
                    1.0,
                    at(60),
                    PREVIEW,
                    "checkout",
                )
                .to_string()
            })
            .collect();
        lines.extend(extra.iter().map(Value::to_string));
        format!(
            "INSERT INTO {database}.otel_metrics_sum SETTINGS insert_deduplicate = 0 FORMAT JSONEachRow\n{}",
            lines.join("\n")
        )
    };
    // 9,998 processes with one match each, and `z` with a call row and a match row: 10,000 grouped
    // rows, `z`'s calls sorting before its matches.
    client
        .execute(
            &insert(
                0..9_998,
                vec![
                    point(
                        "z",
                        "observation_preview.calls.zeta",
                        5.0,
                        at(120),
                        PREVIEW,
                        "checkout",
                    ),
                    point("z", "zeta", 2.0, at(120), PREVIEW, "checkout"),
                ],
            ),
            &[],
        )
        .await
        .unwrap();
    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        &database,
    ));
    // Read after the grace deadline.
    let (code, answer) = status(at(700), reader.clone()).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(answer["processesReporting"], 9_999);
    let z = process(&answer, "z");
    assert_eq!(
        (&z["coverage"], &z["matches"], &z["calls"]),
        (&json!("counted"), &json!(2), &json!(5))
    );
    println!(
        "10,000 rows: complete {} final {} coverage {}",
        answer["complete"], answer["final"], answer["coverage"]
    );

    // One more process: 10,001 grouped rows. The limit cuts `z`'s match row and keeps its calls.
    client
        .execute(&insert(9_998..9_999, Vec::new()), &[])
        .await
        .unwrap();
    let (code, answer) = status(at(700), reader.clone()).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(false), &json!(false))
    );
    assert!(answer["notes"].to_string().contains("exceeded 10,000 rows"));
    let z = process(&answer, "z");
    assert_eq!(
        (&z["coverage"], &z["matches"], &z["calls"]),
        (&json!("reported_zero"), &json!(0), &json!(5))
    );
    assert_eq!(
        answer["coverage"],
        json!({"counted": 9_999, "reportedZero": 1, "unknown": 0, "unavailable": 0})
    );
    assert_eq!(
        answer["outputs"],
        json!([{"observationId": "job.done", "output": "/emit/event",
        "record": answer["outputs"][0]["record"], "matches": 9_999,
        "matchesPerSecond": answer["outputs"][0]["matchesPerSecond"], "processes": 9_999}])
    );
    println!(
        "10,001 rows: complete {} final {} coverage {} z {}",
        answer["complete"], answer["final"], answer["coverage"], z
    );

    // Back within the limit, the next read is complete and final again.
    client
        .execute(
            &format!(
                "DELETE FROM {database}.otel_metrics_sum WHERE ResourceAttributes['service.instance.id'] LIKE 'i-%'"
            ),
            &[],
        )
        .await
        .unwrap();
    let (code, answer) = status(at(700), reader).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["complete"], &answer["final"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(process(&answer, "z")["coverage"], "counted");
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
    }
}
