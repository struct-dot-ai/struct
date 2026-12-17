//! A preview's status from coverage receipts, through the route: which processes it lists, their
//! coverage, the summary, finality, the receipt read's row limit, and a failed or held receipt read.
//! Telemetry is a reader that answers each of the three reads with synthetic rows, or, in the
//! `#[ignore]`d tests, a real ClickHouse holding synthetic records:
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test observation_preview_coverage -- --ignored --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs. Each such test migrates a database of its own
//! and drops it when it passes (`STRUCT_API_TEST_KEEP=1` keeps it).

mod clickhouse_support;

use std::sync::atomic::{AtomicUsize, Ordering};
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
use struct_api::observations::model::{DefinitionRow, DraftRow, OverlayRow, PublicationRow};
use struct_api::observations::preview_status::{COVERAGE_NOTE, MAX_ROWS, TRUNCATED_NOTE};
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

fn published() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 6, 1, 12, 0, 0).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    published() + Span::seconds(seconds)
}

/// What a read answers.
#[derive(Clone)]
enum Answer {
    Rows(Vec<Row>),
    Fail,
    Hang,
}

/// Answers the counts, health and receipt reads, and counts the reads dropped unanswered.
struct Reads {
    counts: Answer,
    health: Answer,
    receipts: Answer,
    dropped: Arc<AtomicUsize>,
    asked: Mutex<Vec<String>>,
}

struct Dropped(Arc<AtomicUsize>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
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
        let answer = if request.sql.contains("metrics_sum") {
            &self.counts
        } else if request
            .sql
            .contains("'struct.observations.preview.receipt'")
        {
            &self.receipts
        } else {
            &self.health
        };
        // A held read is pending from the moment it is sent, until it is dropped.
        let _pending = matches!(answer, Answer::Hang).then(|| Dropped(self.dropped.clone()));
        // Each answer waits a turn, as one over the network does, so all three are sent first.
        tokio::task::yield_now().await;
        match answer.clone() {
            Answer::Rows(rows) => Ok(rows),
            Answer::Fail => Err(QueryReadError::server(
                Some(159),
                "Code: 159. DB::Exception: Timeout exceeded",
            )),
            Answer::Hang => {
                std::future::pending::<()>().await;
                unreachable!("a pending read never answers")
            }
        }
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

fn reads(counts: Vec<Row>, receipts: Vec<Row>) -> Reads {
    Reads {
        counts: Answer::Rows(counts),
        health: Answer::Rows(Vec::new()),
        receipts: Answer::Rows(receipts),
        dropped: Arc::new(AtomicUsize::new(0)),
        asked: Mutex::new(Vec::new()),
    }
}

fn text(value: &str) -> RowValue {
    RowValue::Str(value.to_owned())
}

fn millis(at: DateTime<Utc>) -> i128 {
    i128::from(at.timestamp_millis())
}

/// One process's counter total for `job.done` as the counts read returns it.
fn count(instance: &str, matches: i128, last: DateTime<Utc>) -> Row {
    Row::new(vec![
        ("service_name".into(), text("checkout")),
        ("instance_id".into(), text(instance)),
        ("observation_id".into(), text("job.done")),
        ("output".into(), text("/emit/event")),
        ("matches".into(), RowValue::Int(matches)),
        ("last_ms".into(), RowValue::Int(millis(last))),
        ("last_start_ms".into(), RowValue::Int(millis(published()))),
    ])
}

/// A stream's latest receipt as the receipt read returns it, with `received` distinct sequences.
struct Receipt {
    instance: String,
    stream: String,
    state: &'static str,
    reason: &'static str,
    code: &'static str,
    covered_to: DateTime<Utc>,
    matches: i64,
    hooks: i64,
    unavailable: i64,
    sequence: i64,
    received: i128,
    last: bool,
}

fn receipt(instance: &str, stream: &str, covered_to: DateTime<Utc>, matches: i64) -> Receipt {
    Receipt {
        instance: instance.into(),
        stream: stream.into(),
        state: "counting",
        reason: "",
        code: "",
        covered_to,
        matches,
        hooks: matches.saturating_mul(3),
        unavailable: 0,
        sequence: 1,
        received: 1,
        last: false,
    }
}

impl Receipt {
    fn row(&self) -> Row {
        let field =
            |name: &str, value: String| (format!("struct.observations.{name}"), text(&value));
        Row::new(vec![
            ("service_name".into(), text("checkout")),
            ("instance_id".into(), text(&self.instance)),
            ("stream_id".into(), text(&self.stream)),
            ("received".into(), RowValue::Int(self.received)),
            (
                "latest".into(),
                RowValue::Map(vec![
                    field("preview_id", PREVIEW.into()),
                    field("config_revision", "1".into()),
                    field("state", self.state.into()),
                    field("reason", self.reason.into()),
                    field("code", self.code.into()),
                    field("covered_from_unix_ms", millis(published()).to_string()),
                    field("covered_to_unix_ms", millis(self.covered_to).to_string()),
                    field("matches", self.matches.to_string()),
                    field("hook_calls", self.hooks.to_string()),
                    field("unavailable_observations", self.unavailable.to_string()),
                    field("receipt_sequence", self.sequence.to_string()),
                    field("final", self.last.to_string()),
                    field("stream_id", self.stream.clone()),
                ]),
            ),
        ])
    }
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
async fn each_process_is_listed_with_its_coverage_and_the_summary_counts_them() {
    let now = at(200);
    let mut unavailable = receipt("i-3", "r3", at(180), 0);
    unavailable.state = "unavailable";
    unavailable.reason = "incompatible";
    unavailable.code = "parameter_not_found";
    unavailable.unavailable = 1;
    let mut stale = receipt("i-4", "r4", at(20), 0);
    stale.sequence = 4;
    let mut counted = receipt("i-1", "r1", at(180), 5);
    counted.sequence = 3;
    counted.received = 3;
    let receipts = [
        counted,
        receipt("i-2", "r2", at(180), 0),
        unavailable,
        stale,
    ];
    let reads = Arc::new(reads(
        vec![count("i-1", 5, at(180)), count("i-5", 4, at(120))],
        receipts.iter().map(Receipt::row).collect(),
    ));
    let (code, answer) = status(now, reads.clone()).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(reads.asked.lock().unwrap().len(), 3);
    assert_eq!(answer["status"], "counting");
    assert_eq!(answer["final"], false);
    assert_eq!(answer["complete"], true);
    // Receipt-only processes are listed and reported, with counter-based matches of 0.
    assert_eq!(answer["processesReporting"], 5);
    let coverage: Vec<(&str, &Value)> = ["i-1", "i-2", "i-3", "i-4", "i-5"]
        .into_iter()
        .map(|instance| (instance, &process(&answer, instance)["coverage"]))
        .collect();
    assert_eq!(
        coverage,
        vec![
            ("i-1", &json!("counted")),
            ("i-2", &json!("reported_zero")),
            ("i-3", &json!("unavailable")),
            ("i-4", &json!("not_reported")),
            ("i-5", &json!("unknown")),
        ]
    );
    let counted = process(&answer, "i-1");
    assert_eq!(
        (
            &counted["matches"],
            &counted["matchesReported"],
            &counted["hookCalls"]
        ),
        (&json!(5), &json!(5), &json!(15))
    );
    assert_eq!(counted["missingReceipts"], 0);
    let zero = process(&answer, "i-2");
    assert_eq!(
        (&zero["matches"], &zero["matchesPerSecond"]),
        (&json!(0), &json!(0.0))
    );
    let refused = process(&answer, "i-3");
    assert_eq!(
        (
            &refused["reason"],
            &refused["code"],
            &refused["unavailableObservations"]
        ),
        (
            &json!("incompatible"),
            &json!("parameter_not_found"),
            &json!(1)
        )
    );
    let silent = process(&answer, "i-4");
    assert_eq!(silent["missingReceipts"], 3);
    assert_eq!(silent["coveredTo"], "2030-06-01T12:00:20Z");
    let legacy = process(&answer, "i-5");
    for field in [
        "matchesReported",
        "hookCalls",
        "coveredFrom",
        "coveredTo",
        "reason",
        "code",
    ] {
        assert!(legacy[field].is_null(), "{field}: {legacy}");
    }
    assert_eq!(legacy["countsIncomplete"], false);
    assert_eq!(
        answer["coverage"],
        json!({"counted": 1, "reportedZero": 1, "unavailable": 1, "notReported": 1,
               "unknown": 1, "countsIncomplete": 0, "note": COVERAGE_NOTE})
    );
    // Outputs and rates stay counter-based.
    assert_eq!(answer["outputs"][0]["matches"], 9);
    assert_eq!(answer["outputs"][0]["processes"], 2);
}

#[tokio::test]
async fn receipts_alone_make_a_status_counting_and_none_leave_it_no_data_yet() {
    let (code, answer) = status(
        at(60),
        Arc::new(reads(
            Vec::new(),
            vec![receipt("i-1", "r1", at(60), 0).row()],
        )),
    )
    .await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["status"], "counting");
    assert_eq!(answer["processesReporting"], 1);
    assert_eq!(answer["coverage"]["reportedZero"], 1);

    let (code, answer) = status(at(60), Arc::new(reads(Vec::new(), Vec::new()))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["status"], "no_data_yet");
    assert_eq!(answer["processesReporting"], 0);
    assert_eq!(
        answer["coverage"],
        json!({"counted": 0, "reportedZero": 0, "unavailable": 0, "notReported": 0,
               "unknown": 0, "countsIncomplete": 0, "note": COVERAGE_NOTE})
    );
}

#[tokio::test]
async fn a_final_status_flags_a_process_whose_receipts_report_more_than_arrived() {
    let mut last = receipt("i-1", "q1", at(300), 9);
    last.state = "removed";
    last.reason = "ended";
    last.last = true;
    last.sequence = 5;
    last.received = 5;
    let mut silent = receipt("i-2", "q2", at(240), 0);
    silent.sequence = 4;
    silent.received = 4;
    let (code, answer) = status(
        at(601),
        Arc::new(reads(
            vec![count("i-1", 7, at(300))],
            vec![last.row(), silent.row()],
        )),
    )
    .await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(
        (&answer["final"], &answer["status"]),
        (&json!(true), &json!("ended"))
    );
    let counted = process(&answer, "i-1");
    assert_eq!(
        (&counted["coverage"], &counted["countsIncomplete"]),
        (&json!("counted"), &json!(true))
    );
    // Its final receipt never goes stale; the other stream ended without one.
    assert_eq!(process(&answer, "i-2")["coverage"], "not_reported");
    assert_eq!(answer["coverage"]["countsIncomplete"], 1);

    // Before the status is final, the same totals don't flag anything.
    let (_, answer) = status(
        at(320),
        Arc::new(reads(vec![count("i-1", 7, at(300))], vec![last.row()])),
    )
    .await;
    assert_eq!(answer["final"], false);
    assert_eq!(process(&answer, "i-1")["countsIncomplete"], false);
}

/// One process with a final stream and a stale one, and zero-match streams cut exactly 150 and
/// 151 seconds before the read.
fn freshness_receipts(now: DateTime<Utc>) -> Vec<Receipt> {
    let mut last = receipt("i-1", "a", now - Span::seconds(30), 4);
    last.state = "removed";
    last.reason = "ended";
    last.last = true;
    let lagging = receipt("i-1", "b", now - Span::seconds(151), 2);
    vec![
        last,
        lagging,
        receipt("i-2", "c", now - Span::seconds(150), 0),
        receipt("i-3", "d", now - Span::seconds(151), 0),
    ]
}

fn assert_freshness(answer: &Value, now: DateTime<Utc>) {
    let mixed = process(answer, "i-1");
    assert_eq!(mixed["coverage"], "not_reported", "{mixed}");
    assert_eq!(mixed["matchesReported"], 6);
    let lagging = (now - Span::seconds(151)).to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    assert_eq!(mixed["coveredTo"], lagging.as_str());
    assert_eq!(process(answer, "i-2")["coverage"], "reported_zero");
    assert_eq!(process(answer, "i-3")["coverage"], "not_reported");
}

#[tokio::test]
async fn a_stale_stream_outranks_a_final_one_and_staleness_starts_after_150_seconds() {
    let now = at(240);
    let receipts = freshness_receipts(now).iter().map(Receipt::row).collect();
    let (code, answer) = status(now, Arc::new(reads(Vec::new(), receipts))).await;
    assert_eq!(code, 200, "{answer}");
    assert_freshness(&answer, now);
}

/// Two final streams of one process, each with totals at `i64::MAX` and all but one of a huge
/// sequence missing.
fn huge_receipts() -> Vec<Receipt> {
    ["a", "b"]
        .into_iter()
        .map(|stream| {
            let mut huge = receipt("i-1", stream, at(300), i64::MAX);
            huge.hooks = i64::MAX;
            huge.sequence = i64::MAX;
            huge.state = "removed";
            huge.reason = "ended";
            huge.last = true;
            huge
        })
        .collect()
}

fn assert_huge(answer: &Value) {
    let huge = process(answer, "i-1");
    let twice = 2 * u64::try_from(i64::MAX).unwrap();
    assert_eq!(huge["matchesReported"], twice, "{huge}");
    assert_eq!(huge["hookCalls"], twice);
    assert_eq!(huge["missingReceipts"], twice - 2);
    assert_eq!(huge["countsIncomplete"], true);
    assert_eq!(huge["coverage"], "counted");
}

#[tokio::test]
async fn totals_near_the_64_bit_limit_add_up_without_wrapping() {
    let receipts = huge_receipts().iter().map(Receipt::row).collect();
    let (code, answer) = status(at(601), Arc::new(reads(Vec::new(), receipts))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["final"], true);
    assert_huge(&answer);
}

/// The totals a receipt may not give as negative.
const TOTALS: [&str; 3] = ["matches", "hooks", "unavailable"];

/// For each total: a process with a valid final stream of 7 matches beside a final stream giving
/// that total as -7, and a process whose only receipt gives it as -7.
fn negative_receipts() -> Vec<Receipt> {
    TOTALS
        .into_iter()
        .flat_map(|total| {
            let mut valid = receipt(total, "valid", at(300), 7);
            let mut beside = receipt(total, "negative", at(300), 7);
            let mut alone = receipt(&format!("{total}-alone"), "negative", at(300), 7);
            for stream in [&mut valid, &mut beside, &mut alone] {
                stream.state = "removed";
                stream.reason = "ended";
                stream.last = true;
            }
            for stream in [&mut beside, &mut alone] {
                match total {
                    "matches" => stream.matches = -7,
                    "hooks" => stream.hooks = -7,
                    _ => stream.unavailable = -7,
                }
            }
            [valid, beside, alone]
        })
        .collect()
}

fn assert_negative(answer: &Value) {
    for total in TOTALS {
        let kept = process(answer, total);
        assert_eq!(kept["coverage"], "counted", "{total}: {kept}");
        assert_eq!(kept["matchesReported"], 7, "{total}");
        assert_eq!(kept["hookCalls"], 21, "{total}");
        assert_eq!(kept["unavailableObservations"], 0, "{total}");
        assert_eq!(kept["countsIncomplete"], true, "{total}");
        let alone = format!("{total}-alone");
        let listed = answer["processes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["instanceId"] == alone.as_str());
        assert!(!listed, "{alone} is listed: {answer}");
    }
    assert_eq!(answer["processesReporting"], TOTALS.len());
    assert_eq!(answer["coverage"]["counted"], TOTALS.len());
    assert_eq!(answer["coverage"]["reportedZero"], 0);
    assert_eq!(answer["coverage"]["countsIncomplete"], TOTALS.len());
}

#[tokio::test]
async fn a_receipt_with_a_negative_total_is_left_out_and_hides_no_missing_count() {
    let receipts = negative_receipts().iter().map(Receipt::row).collect();
    let (code, answer) = status(at(601), Arc::new(reads(Vec::new(), receipts))).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["final"], true);
    assert_negative(&answer);
}

#[tokio::test]
async fn ten_thousand_receipt_streams_are_complete_and_one_more_is_not() {
    for (streams, complete) in [(MAX_ROWS, true), (MAX_ROWS + 1, false)] {
        let rows: Vec<Row> = (0..streams)
            .map(|i| receipt(&format!("i-{i:05}"), &format!("r{i}"), at(300), 0).row())
            .collect();
        // One more process with counts and no receipt, beside the receipt-only ones.
        let (code, answer) = status(
            at(601),
            Arc::new(reads(vec![count("legacy", 2, at(300))], rows)),
        )
        .await;
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["complete"], complete, "{streams} streams");
        assert_eq!(answer["final"], complete, "{streams} streams");
        assert_eq!(answer["processesReporting"], MAX_ROWS + 1);
        let summary = &answer["coverage"];
        let listed: u64 = [
            "counted",
            "reportedZero",
            "unavailable",
            "notReported",
            "unknown",
        ]
        .iter()
        .map(|state| summary[*state].as_u64().unwrap())
        .sum();
        assert_eq!(listed, MAX_ROWS as u64 + 1);
        assert_eq!(summary["unknown"], 1);
        let truncated = answer["notes"]
            .as_array()
            .unwrap()
            .contains(&json!(TRUNCATED_NOTE));
        assert_eq!(truncated, !complete, "{streams} streams");
    }
}

#[tokio::test(start_paused = true)]
async fn a_held_or_failed_receipt_read_ends_the_status_and_leaves_no_read_running() {
    for (receipts, others, deadline, dropped) in [
        // The receipt read never answers: the status ends at the deadline, dropping it.
        (Answer::Hang, Answer::Rows(Vec::new()), true, 1),
        // The receipt read fails at once while the other two are held: both are dropped.
        (Answer::Fail, Answer::Hang, false, 2),
    ] {
        let reads = Arc::new(Reads {
            counts: others.clone(),
            health: others,
            receipts,
            dropped: Arc::new(AtomicUsize::new(0)),
            asked: Mutex::new(Vec::new()),
        });
        let started = tokio::time::Instant::now();
        let (code, answer) = status(at(60), reads.clone()).await;
        let took = started.elapsed();
        assert_eq!(code, 503, "{answer}");
        assert_eq!(answer["detail"]["code"], "telemetry_unavailable");
        if deadline {
            assert!(
                took >= Duration::from_secs(30) && took < Duration::from_secs(31),
                "{took:?}"
            );
        } else {
            assert!(took < Duration::from_secs(1), "{took:?}");
        }
        assert_eq!(reads.asked.lock().unwrap().len(), 3);
        assert_eq!(reads.dropped.load(Ordering::SeqCst), dropped);
    }
}

// ── The same over a real ClickHouse ──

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

/// A receipt record as the consumer stores one in `otel_logs`, made at its `covered_to`.
fn stored(receipt: &Receipt, preview: &str, environment: &str) -> Value {
    let Some(RowValue::Map(fields)) = receipt.row().get("latest").cloned() else {
        unreachable!("a receipt row holds its attributes")
    };
    let attributes: serde_json::Map<String, Value> = fields
        .into_iter()
        .map(|(key, value)| match value {
            RowValue::Str(text) if key == "struct.observations.preview_id" => {
                (key, json!(if text == PREVIEW { preview } else { &text }))
            }
            RowValue::Str(text) => (key, json!(text)),
            _ => unreachable!("receipt attributes are strings"),
        })
        .collect();
    json!({
        "Timestamp": clickhouse_time(receipt.covered_to),
        "ServiceName": "checkout", "ScopeName": "struct-sdk.observations",
        "EventName": "struct.observations.preview.receipt",
        "SeverityText": "INFO", "SeverityNumber": 9,
        "ResourceAttributes": {"deployment.environment.name": environment,
                               "service.instance.id": receipt.instance},
        "LogAttributes": attributes,
    })
}

/// A counter point of `job.done` for one process, collected at `last`.
fn point(instance: &str, value: f64, last: DateTime<Utc>) -> Value {
    json!({
        "ResourceAttributes": {"deployment.environment.name": "production",
                               "service.instance.id": instance},
        "ServiceName": "checkout", "ScopeName": "struct-sdk.observations",
        "MetricName": "observation_preview", "MetricUnit": "{match}",
        "Attributes": {"observation_preview.id": PREVIEW,
                       "observation_preview.observation_id": "job.done",
                       "observation_preview.output": "/emit/event"},
        "StartTimeUnix": clickhouse_time(published()), "TimeUnix": clickhouse_time(last),
        "Value": value, "AggregationTemporality": 1, "IsMonotonic": true,
    })
}

/// A migrated database of its own holding `points` and `logs`, read through a reader of it.
async fn holding(
    name: &str,
    points: &[Value],
    logs: &[Value],
) -> (ClickHouse, String, Arc<dyn TelemetryReader>) {
    let database = format!("struct_api_preview_coverage_{name}_{}", std::process::id());
    let client = clickhouse_support::fresh(&connection(), &database, true).await;
    for (table, rows) in [("otel_metrics_sum", points), ("otel_logs", logs)] {
        if rows.is_empty() {
            continue;
        }
        let lines: Vec<String> = rows.iter().map(Value::to_string).collect();
        client
            .execute(
                &format!(
                    "INSERT INTO {database}.{table} SETTINGS insert_deduplicate = 0 FORMAT JSONEachRow\n{}",
                    lines.join("\n")
                ),
                &[],
            )
            .await
            .unwrap();
    }
    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        &database,
    ));
    (client, database, reader)
}

async fn done(client: &ClickHouse, database: &str) {
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn stored_receipts_give_each_process_its_coverage_once_whatever_was_resent() {
    let receipt_at = |instance: &str, stream: &str, to: i64, matches: i64, sequence: i64| {
        let mut receipt = receipt(instance, stream, at(to), matches);
        receipt.sequence = sequence;
        receipt
    };
    let mut refused = receipt_at("i-3", "r3", 60, 0, 1);
    refused.state = "unavailable";
    refused.reason = "incompatible";
    refused.code = "parameter_not_found";
    refused.unavailable = 1;
    let logs: Vec<Value> = [
        (receipt_at("i-1", "r1", 60, 1, 1), PREVIEW, "production"),
        // Sequence 2 stored twice.
        (receipt_at("i-1", "r1", 120, 3, 2), PREVIEW, "production"),
        (receipt_at("i-1", "r1", 120, 3, 2), PREVIEW, "production"),
        (receipt_at("i-1", "r1", 180, 5, 3), PREVIEW, "production"),
        (receipt_at("i-2", "r2", 180, 0, 2), PREVIEW, "production"),
        (refused, PREVIEW, "production"),
        // Three of its four receipts never arrived, and it stopped at 00:20.
        (receipt_at("i-4", "r4", 20, 0, 4), PREVIEW, "production"),
        // Another preview's, and another environment's.
        (
            receipt_at("i-6", "r5", 180, 8, 1),
            "preview-someone-else-1",
            "production",
        ),
        (receipt_at("i-7", "r6", 180, 8, 1), PREVIEW, "staging"),
    ]
    .iter()
    .map(|(receipt, preview, environment)| stored(receipt, preview, environment))
    .collect();
    let points = [point("i-1", 5.0, at(180)), point("i-5", 4.0, at(120))];
    let (client, database, reader) = holding("resent", &points, &logs).await;
    let (code, answer) = status(at(200), reader).await;
    println!("{code} {}", answer["coverage"]);
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["processesReporting"], 5);
    assert_eq!(
        answer["coverage"],
        json!({"counted": 1, "reportedZero": 1, "unavailable": 1, "notReported": 1,
               "unknown": 1, "countsIncomplete": 0, "note": COVERAGE_NOTE})
    );
    let counted = process(&answer, "i-1");
    assert_eq!(
        (&counted["matchesReported"], &counted["missingReceipts"]),
        (&json!(5), &json!(0))
    );
    assert_eq!(process(&answer, "i-2")["missingReceipts"], 1);
    assert_eq!(process(&answer, "i-3")["code"], "parameter_not_found");
    assert_eq!(process(&answer, "i-4")["missingReceipts"], 3);
    done(&client, &database).await;
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn ten_thousand_stored_receipt_streams_are_complete_and_one_more_is_not() {
    for (streams, complete) in [(MAX_ROWS, true), (MAX_ROWS + 1, false)] {
        let logs: Vec<Value> = (0..streams)
            .map(|i| {
                stored(
                    &receipt(&format!("i-{i:05}"), &format!("r{i}"), at(240), 0),
                    PREVIEW,
                    "production",
                )
            })
            .collect();
        let points = [point("legacy", 2.0, at(240))];
        let (client, database, reader) = holding(&format!("rows{streams}"), &points, &logs).await;
        let started = std::time::Instant::now();
        let (code, answer) = status(at(601), reader).await;
        println!(
            "{streams} receipt streams: {code}, complete {}, final {}, {} processes, coverage {}, {:?}",
            answer["complete"], answer["final"], answer["processesReporting"], answer["coverage"],
            started.elapsed()
        );
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["complete"], complete);
        assert_eq!(answer["final"], complete);
        assert_eq!(answer["processesReporting"], MAX_ROWS + 1);
        assert_eq!(answer["coverage"]["unknown"], 1);
        let truncated = answer["notes"]
            .as_array()
            .unwrap()
            .contains(&json!(TRUNCATED_NOTE));
        assert_eq!(truncated, !complete);
        done(&client, &database).await;
    }
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn stored_streams_keep_their_precedence_freshness_finality_and_wide_totals() {
    // Freshness and precedence, read at 04:00.
    let now = at(240);
    let logs: Vec<Value> = freshness_receipts(now)
        .iter()
        .map(|receipt| stored(receipt, PREVIEW, "production"))
        .collect();
    let (client, database, reader) = holding("fresh", &[], &logs).await;
    let (code, answer) = status(now, reader).await;
    println!("freshness: {code} {}", answer["processes"]);
    assert_eq!(code, 200, "{answer}");
    assert_freshness(&answer, now);
    done(&client, &database).await;

    // 9 reported against 7 counted: flagged only once the status is final.
    let mut last = receipt("i-1", "q1", at(300), 9);
    last.state = "removed";
    last.reason = "ended";
    last.last = true;
    let logs = [stored(&last, PREVIEW, "production")];
    let points = [point("i-1", 7.0, at(300))];
    let (client, database, reader) = holding("loss", &points, &logs).await;
    for (now, flagged) in [(at(320), false), (at(601), true)] {
        let (code, answer) = status(now, reader.clone()).await;
        let counted = process(&answer, "i-1");
        println!(
            "9 reported, 7 counted, read at {now}: {code}, final {}, countsIncomplete {}",
            answer["final"], counted["countsIncomplete"]
        );
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["final"], flagged);
        assert_eq!(counted["countsIncomplete"], flagged);
        assert_eq!(answer["coverage"]["countsIncomplete"], u64::from(flagged));
    }
    done(&client, &database).await;

    // Totals at the 64-bit limit.
    let logs: Vec<Value> = huge_receipts()
        .iter()
        .map(|receipt| stored(receipt, PREVIEW, "production"))
        .collect();
    let (client, database, reader) = holding("huge", &[], &logs).await;
    let (code, answer) = status(at(601), reader).await;
    println!("wide totals: {code} {}", process(&answer, "i-1"));
    assert_eq!(code, 200, "{answer}");
    assert_huge(&answer);
    done(&client, &database).await;

    // Negative totals, beside a valid stream and alone.
    let logs: Vec<Value> = negative_receipts()
        .iter()
        .map(|receipt| stored(receipt, PREVIEW, "production"))
        .collect();
    let (client, database, reader) = holding("negative", &[], &logs).await;
    let (code, answer) = status(at(601), reader).await;
    println!(
        "negative totals: {code} processes {} coverage {}",
        answer["processes"], answer["coverage"]
    );
    assert_eq!(code, 200, "{answer}");
    assert_negative(&answer);
    done(&client, &database).await;
}

/// `receipt` stored with its sequence spelled `sequence`.
fn spelled(receipt: &Receipt, sequence: &str) -> Value {
    let mut stored = stored(receipt, PREVIEW, "production");
    stored["LogAttributes"]["struct.observations.receipt_sequence"] = json!(sequence);
    stored
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn stored_sequences_count_once_by_value_and_an_invalid_one_counts_as_missing() {
    let at_sequence = |instance: &str, to: i64, matches: i64, sequence: i64| {
        let mut receipt = receipt(instance, "s", at(to), matches);
        receipt.sequence = sequence;
        receipt
    };
    let finish = |mut receipt: Receipt| {
        receipt.state = "removed";
        receipt.reason = "ended";
        receipt.last = true;
        receipt
    };
    // A stray sequence 0, then the final receipt 3: sequences 1 and 2 never arrived.
    let zero = [
        spelled(&at_sequence("zero", 60, 0, 0), "0"),
        spelled(&finish(at_sequence("zero", 300, 7, 3)), "3"),
    ];
    // 1 and 01 are the same sequence: only 2 never arrived.
    let padded = [
        spelled(&at_sequence("padded", 60, 2, 1), "1"),
        spelled(&at_sequence("padded", 120, 4, 1), "01"),
        spelled(&finish(at_sequence("padded", 300, 7, 3)), "3"),
    ];
    // Sequence 1 is valid, but the latest, 2, gives a negative total: the stream is left out.
    let mut negative = finish(at_sequence("invalid-latest", 120, 7, 2));
    negative.matches = -7;
    let invalid = [
        spelled(&at_sequence("invalid-latest", 60, 2, 1), "1"),
        spelled(&negative, "2"),
    ];
    let once: Vec<Value> = [&zero[..], &padded, &invalid].concat();
    let twice: Vec<Value> = once.iter().chain(&once).cloned().collect();
    for (name, logs) in [("sequences", &once), ("resent", &twice)] {
        let (client, database, reader) = holding(name, &[], logs).await;
        let (code, answer) = status(at(601), reader).await;
        let missing = |instance| process(&answer, instance)["missingReceipts"].clone();
        println!(
            "{name} ({} rows): {code}, missingReceipts zero {}, padded {}, invalid latest listed {}",
            logs.len(),
            missing("zero"),
            missing("padded"),
            answer["processes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["instanceId"] == "invalid-latest")
        );
        assert_eq!(code, 200, "{answer}");
        assert_eq!(missing("zero"), 2, "{answer}");
        assert_eq!(missing("padded"), 1, "{answer}");
        assert_eq!(process(&answer, "padded")["matchesReported"], 7);
        assert_eq!(answer["processes"].as_array().unwrap().len(), 2, "{answer}");
        done(&client, &database).await;
    }
}

/// What the proxy does with the status reads.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// Relays every read.
    Pass,
    /// Relays the receipt read to ClickHouse but never its answer.
    HoldReceipts,
    /// Drops the receipt read's connection at once, and never relays the other two answers.
    FailReceiptsHoldOthers,
}

/// A TCP proxy in front of ClickHouse that can withhold or drop answers.
struct Proxy {
    address: std::net::SocketAddr,
    fault: Arc<Mutex<Fault>>,
    /// Connections open now.
    open: Arc<AtomicUsize>,
    /// Withheld connections the client has closed.
    closed: Arc<AtomicUsize>,
}

async fn proxy(upstream: String) -> Proxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy {
        address: listener.local_addr().unwrap(),
        fault: Arc::new(Mutex::new(Fault::Pass)),
        open: Arc::new(AtomicUsize::new(0)),
        closed: Arc::new(AtomicUsize::new(0)),
    };
    let (fault, open, closed) = (
        proxy.fault.clone(),
        proxy.open.clone(),
        proxy.closed.clone(),
    );
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let (fault, open, closed, upstream) = (
                fault.clone(),
                open.clone(),
                closed.clone(),
                upstream.clone(),
            );
            tokio::spawn(async move {
                open.fetch_add(1, Ordering::SeqCst);
                relay(client, &upstream, fault, closed).await;
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    proxy
}

async fn relay(
    client: tokio::net::TcpStream,
    upstream: &str,
    fault: Arc<Mutex<Fault>>,
    closed: Arc<AtomicUsize>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let to_server = {
        let held = held.clone();
        async move {
            let mut buffer = vec![0u8; 1 << 16];
            loop {
                let read = match client_read.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let fault = *fault.lock().unwrap();
                let receipts = text.contains("preview.receipt");
                let others =
                    text.contains("metrics_sum") || text.contains("struct.observations.health");
                if fault == Fault::FailReceiptsHoldOthers && receipts {
                    // The read fails: its connection goes before any answer.
                    return false;
                }
                if (fault == Fault::HoldReceipts && receipts)
                    || (fault == Fault::FailReceiptsHoldOthers && others)
                {
                    held.store(true, Ordering::SeqCst);
                }
                if server_write.write_all(&buffer[..read]).await.is_err() {
                    break;
                }
            }
            true
        }
    };
    let to_client = {
        let held = held.clone();
        async move {
            let mut buffer = vec![0u8; 1 << 16];
            loop {
                let read = match server_read.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                if !held.load(Ordering::SeqCst)
                    && client_write.write_all(&buffer[..read]).await.is_err()
                {
                    break;
                }
            }
            // ClickHouse answered: keep the client's side until the client closes it.
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        client_closed = to_server => {
            if client_closed && held.load(Ordering::SeqCst) {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        }
        _ = to_client => {}
    }
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn a_held_failed_or_abandoned_receipt_read_leaves_no_connection_or_query_behind() {
    let logs = [stored(
        &receipt("i-1", "r1", at(50), 1),
        PREVIEW,
        "production",
    )];
    let points = [point("i-1", 1.0, at(50))];
    let (client, database, _) = holding("faults", &points, &logs).await;
    let upstream = connection()
        .endpoint
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let proxy = proxy(upstream).await;
    let through = Connection {
        endpoint: format!("http://{}", proxy.address),
        ..connection()
    };
    let reader: Arc<dyn TelemetryReader> = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(through).unwrap(),
        &database,
    ));
    let running = |client: &ClickHouse| {
        let (client, database) = (client.clone(), database.clone());
        async move { reads_running(&client, &database).await.iter().sum::<u64>() }
    };
    // (fault, how long the request may run before it is abandoned, held connections it leaves)
    for (fault, abandon, held) in [
        (Fault::HoldReceipts, None, 1),
        (Fault::HoldReceipts, None, 1),
        (Fault::FailReceiptsHoldOthers, None, 2),
        (Fault::FailReceiptsHoldOthers, None, 2),
        (Fault::HoldReceipts, Some(Duration::from_secs(2)), 1),
        (Fault::HoldReceipts, Some(Duration::from_secs(2)), 1),
    ] {
        *proxy.fault.lock().unwrap() = fault;
        let closed_before = proxy.closed.load(Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        let outcome = match abandon {
            None => Some(status(at(60), reader.clone()).await),
            Some(after) => tokio::time::timeout(after, status(at(60), reader.clone()))
                .await
                .ok(),
        };
        let answered = tokio::time::Instant::now();
        let took = answered - started;
        match (abandon, &outcome) {
            (None, Some((code, answer))) => {
                assert_eq!(*code, 503, "{fault:?}: {answer}");
                assert_eq!(answer["detail"]["code"], "telemetry_unavailable");
                if fault == Fault::HoldReceipts {
                    assert!(
                        took >= Duration::from_secs(30) && took < Duration::from_secs(32),
                        "{took:?}"
                    );
                } else {
                    assert!(took < Duration::from_secs(2), "{took:?}");
                }
            }
            (Some(_), None) => {}
            _ => panic!("{fault:?}: unexpected outcome {outcome:?}"),
        }
        // The held connections close with the request, not left waiting.
        let mut waited = Duration::ZERO;
        while proxy.closed.load(Ordering::SeqCst) < closed_before + held
            && waited < Duration::from_secs(5)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += Duration::from_millis(50);
        }
        assert_eq!(
            proxy.closed.load(Ordering::SeqCst),
            closed_before + held,
            "{fault:?}"
        );
        let queries = running(&client).await;
        let drained = tokio::time::Instant::now();
        while running(&client).await > 0 && drained.elapsed() < Duration::from_secs(21) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let left = running(&client).await;
        let draining = drained.elapsed();
        // A pooled connection idle for the client's 5-second timeout closes at the pool's next
        // sweep, which runs once per timeout: within 10 s of its last use.
        let idle = tokio::time::Instant::now();
        while proxy.open.load(Ordering::SeqCst) > 0 && idle.elapsed() < Duration::from_secs(12) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let open = proxy.open.load(Ordering::SeqCst);
        println!(
            "{fault:?}{}: {} after {took:?}; {held} held connection(s) closed within {waited:?}; \
             {queries} preview reads running then, {left} after {:?}; {open} proxy connections open after {:?}",
            if abandon.is_some() { ", abandoned after 2 s" } else { "" },
            outcome.as_ref().map_or("abandoned".to_owned(), |(code, _)| code.to_string()),
            draining,
            idle.elapsed()
        );
        assert_eq!(left, 0, "{fault:?}");
        assert_eq!(open, 0, "{fault:?}: {open} connections open");
    }
    *proxy.fault.lock().unwrap() = Fault::Pass;
    let (code, answer) = status(at(60), reader.clone()).await;
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["coverage"]["counted"], 1);
    println!(
        "Pass: 200, {} proxy connections open",
        proxy.open.load(Ordering::SeqCst)
    );

    // A receipt read that is still running in ClickHouse when the status is abandoned stops
    // there too: 3,000,000 receipts of one more stream keep it busy for several seconds.
    let template = stored(&receipt("i-slow", "slow", at(50), 1), PREVIEW, "production");
    let attributes: Vec<String> = template["LogAttributes"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(key, _)| !key.ends_with("receipt_sequence"))
        .map(|(key, value)| format!("'{key}', '{}'", value.as_str().unwrap()))
        .collect();
    client
        .execute(
            &format!(
                "INSERT INTO {database}.otel_logs (Timestamp, ServiceName, ScopeName, EventName, \
                 SeverityText, SeverityNumber, ResourceAttributes, LogAttributes) \
                 SELECT toDateTime64('{}', 9) + toIntervalNanosecond(number), 'checkout', \
                 'struct-sdk.observations', 'struct.observations.preview.receipt', 'INFO', 9, \
                 map('deployment.environment.name', 'production', 'service.instance.id', 'i-slow'), \
                 mapUpdate(map({}), map('struct.observations.receipt_sequence', toString(number + 1))) \
                 FROM numbers(3000000) SETTINGS max_block_size = 65536, max_insert_threads = 1",
                at(50).format("%Y-%m-%d %H:%M:%S"),
                attributes.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    for _ in 0..2 {
        let closed_before = proxy.closed.load(Ordering::SeqCst);
        let abandoned =
            tokio::time::timeout(Duration::from_secs(2), status(at(60), reader.clone()));
        let probe = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            reads_running(&client, &database).await
        };
        let (outcome, during) = tokio::join!(abandoned, probe);
        assert!(
            outcome.is_err(),
            "the status answered within 2 s: {outcome:?}"
        );
        let stopped = tokio::time::Instant::now();
        while reads_running(&client, &database).await[2] > 0
            && stopped.elapsed() < Duration::from_secs(21)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let gone = stopped.elapsed();
        let after = reads_running(&client, &database).await;
        let idle = tokio::time::Instant::now();
        while proxy.open.load(Ordering::SeqCst) > 0 && idle.elapsed() < Duration::from_secs(12) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let open = proxy.open.load(Ordering::SeqCst);
        println!(
            "Slow receipt read, abandoned after 2 s: running 1 s in [counts, health, receipts] {during:?}; \
             the receipt read gone {gone:?} after; then {after:?}; {open} proxy connections open after {:?}",
            idle.elapsed()
        );
        assert_eq!(during[2], 1, "the receipt read was not running: {during:?}");
        assert!(
            gone < Duration::from_secs(2),
            "the receipt read ran on for {gone:?}"
        );
        assert_eq!(after, [0, 0, 0]);
        assert_eq!(open, 0);
        assert_eq!(proxy.closed.load(Ordering::SeqCst), closed_before);
    }
    let started = tokio::time::Instant::now();
    let (code, answer) = status(at(60), reader).await;
    let took = started.elapsed();
    println!(
        "Slow receipt read, waited for: {code} after {took:?}, coverage {}, i-slow missingReceipts {}",
        answer["coverage"],
        process(&answer, "i-slow")["missingReceipts"]
    );
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["coverage"]["counted"], 2);
    // Abandoned at 2 s, the reads stopped well before a read left to run would have ended.
    assert!(took > Duration::from_millis(2500), "{took:?}");
    done(&client, &database).await;
}

/// The preview reads on `database` that ClickHouse is running now: `[counts, health, receipts]`.
async fn reads_running(client: &ClickHouse, database: &str) -> [u64; 3] {
    #[derive(serde::Deserialize)]
    struct Running {
        counts: u64,
        health: u64,
        receipts: u64,
    }
    let rows: Vec<Running> = client
        .rows(
            &format!(
                "SELECT countIf(query LIKE '%{database}.metrics_sum%') AS counts, \
                 countIf(query LIKE '%{database}.logs%' AND query NOT LIKE '%preview.receipt%') AS health, \
                 countIf(query LIKE '%preview.receipt%') AS receipts \
                 FROM system.processes \
                 WHERE query LIKE '%{database}.%' AND query NOT LIKE '%system.processes%'"
            ),
            &[],
        )
        .await
        .unwrap();
    [rows[0].counts, rows[0].health, rows[0].receipts]
}
