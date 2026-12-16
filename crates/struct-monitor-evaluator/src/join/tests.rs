use chrono::{TimeZone, Utc};
use struct_monitors_test_store::{Cell, MemoryStore, Row, Tables};

use super::*;
use crate::check_loop::CheckLoop;
use crate::clickhouse::failure::ReadFailure;
use crate::clock::{add_seconds, ManualClock};
use crate::config::PIPELINE_EVALUATOR_RUST;
use crate::fakes::{FakeRepository, FakeWatermark};
use crate::model::ClaimRound;
use crate::signals::RecordingMetrics;

#[test]
fn a_read_failure_carries_the_class_the_check_decides_on() {
    let class = |message: &str, type_name: &str| {
        read_failure(ReadFailure::new(message.to_string(), type_name, true)).class
    };
    assert_eq!(
        class(
            "Received ClickHouse exception, code: 202, server response: Code: 202. DB::Exception: Too many simultaneous queries",
            "DatabaseError"
        ),
        ReadErrorClass::Server { code: 202 }
    );
    assert_eq!(
        class("Network Error: connection reset", "OperationalError"),
        ReadErrorClass::Network
    );
    assert_eq!(
        class("HTTP driver received HTTP status 503", "OperationalError"),
        ReadErrorClass::Network
    );
    assert_eq!(
        class("HTTP driver received HTTP status 500", "DatabaseError"),
        ReadErrorClass::Other
    );
    assert_eq!(
        class("waited 10 s for a ClickHouse place", "QueryCapacityBusy"),
        ReadErrorClass::Admission
    );
    assert_eq!(
        class(
            "the condition used its whole 60 s time budget",
            "ConditionTimeBudgetError"
        ),
        ReadErrorClass::Budget
    );
}

#[test]
fn the_checks_duration_carries_the_evaluation_context_and_the_engine_only() {
    let metrics = Arc::new(RecordingMetrics::default());
    let signals = CheckSignals {
        signals: Signals::new(Some(metrics.clone()), "evaluator-a"),
    };
    struct_monitors::Signals::histogram(
        &signals,
        "monitor_evaluation_duration_ms",
        812.0,
        &[
            ("evaluation_context", "t1"),
            ("template_id", "condition"),
            ("result", "success"),
        ],
    );
    let labels = [
        ("engine", "rust"),
        ("result", "success"),
        ("template_id", "condition"),
        ("evaluation_context", "t1"),
    ]
    .map(|(key, value)| (key.to_string(), value.to_string()));
    assert_eq!(
        metrics.gauges(),
        vec![(
            "monitor_evaluation_duration_ms".to_string(),
            812.0,
            labels.into_iter().collect()
        )]
    );
}

#[test]
fn times_round_trip_through_struct_ql() {
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-01T06:11:25.123456Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(wall(timestamp(at)), Some(at));
}

#[tokio::test(start_paused = true)]
async fn a_read_outside_the_conditions_budget_is_bounded_by_the_readers_own_limits_only() {
    use crate::clickhouse::{ATTEMPTS, CONNECT_TIMEOUT_SECONDS, HTTP_TIMEOUT_SECONDS};
    let outside = read_budget(struct_monitors::reader::OUTSIDE_THE_BUDGET);
    let own = f64::from(ATTEMPTS) * (CONNECT_TIMEOUT_SECONDS + HTTP_TIMEOUT_SECONDS) as f64;
    assert!(outside.remaining() > own, "{}", outside.remaining());
    let scope = ReadScope::single("default");
    let (_, catalog_settings) = struct_ql::rollups::catalog_reads_in(&scope).remove(0);
    let capped = outside.cap(&catalog_settings).unwrap();
    assert_eq!(
        capped
            .iter()
            .find(|(name, _)| name == "max_execution_time")
            .map(|(_, value)| value.as_str()),
        Some("30")
    );
    assert_eq!(read_budget(42.5).remaining(), 42.5);
}

#[tokio::test]
async fn a_read_outside_the_conditions_budget_runs_on_where_one_inside_it_is_stopped() {
    use crate::clickhouse::{Admission, ClientSettings, Login, Settings};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            sockets.push(socket);
        }
    });
    let reader = Reader::new(
        Settings {
            host: "127.0.0.1".into(),
            port,
            database: "default".into(),
            username: "telemetry_monitor".into(),
            password: "secret".into(),
            login: Login::Monitor,
            secure: false,
        },
        Admission::monitor(),
        ClientSettings::python_defaults(),
        ReadScope::single("default"),
    )
    .unwrap();
    let check = CheckReader {
        reader: &reader,
        context_key: "t1",
        cost: crate::cost::CheckCost::default(),
    };
    let request = ReadRequest {
        sql: "SELECT 1 AS x".into(),
        parameters: Vec::new(),
        settings: Vec::new(),
    };
    let started = std::time::Instant::now();
    match struct_monitors::Reader::read(&check, &request, 1.5).await {
        ReadAnswer::Failed(failure) => assert_eq!(failure.class, ReadErrorClass::Budget),
        other => panic!("a read past its budget answered {other:?}"),
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let outside = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        struct_monitors::Reader::read(&check, &request, f64::INFINITY),
    )
    .await;
    assert!(
        outside.is_err(),
        "a read outside the budget ended: {outside:?}"
    );
    held.abort();
}

const TRACE_OPERATORS: &str = r#"{"condition":{"version":"struct-condition/1","kind":"monitor","window":"15m","cadence":"5m","queries":[{"name":"A","signal":"traces","aggregation":"count()"},{"name":"B","signal":"traces","aggregation":"count()"}],"traceOperators":[{"name":"T","expression":"A -> B","aggregation":"count()"}],"detect":{"kind":"threshold","on":"B","op":">","value":1}},"preset":null}"#;

const SPAN_COUNT: &str = r#"{"condition":{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m","queries":[{"name":"A","signal":"traces","aggregation":"count()"}],"detect":{"kind":"threshold","on":"A","op":">","value":10}},"preset":null}"#;

struct NoRows;

impl struct_monitors::Reader for NoRows {
    async fn read(&self, _request: &ReadRequest, _budget_seconds: f64) -> ReadAnswer {
        ReadAnswer::Rows(Vec::new())
    }
}

struct InMemoryChecks {
    joined: Joined,
    store: MemoryStore,
    metrics: Arc<RecordingMetrics>,
}

impl CheckRunner for InMemoryChecks {
    fn run(&self, request: CheckRequest) -> BoxFuture<'_, Result<CheckOutcome, CheckError>> {
        Box::pin(self.joined.run(&self.store, &NoRows, request))
    }
}

fn t0() -> crate::clock::Wall {
    Utc.with_ymd_and_hms(2026, 11, 10, 22, 0, 0)
        .single()
        .unwrap()
}

fn claimed(monitor_id: &str) -> ClaimedCheck {
    ClaimedCheck {
        monitor_id: monitor_id.into(),
        due_at: t0(),
        retry_eval_at: None,
        lease_token: uuid::Uuid::new_v4(),
        lease_until: add_seconds(t0(), 60.0),
        attempts: 1,
        lease_expired: false,
        cadence_seconds: Some(300),
        last_evaluated_at: None,
        poll_overdue: false,
    }
}

fn in_memory_checks(
    clock: Arc<ManualClock>,
    monitors: &[(&ClaimedCheck, &str)],
) -> Arc<InMemoryChecks> {
    let json = |text: &str| Cell::Json(struct_ql::json::Json::parse(text).unwrap());
    let mut tables = Tables::default();
    let created = Cell::Time(timestamp(add_seconds(t0(), -86_400.0)));
    for (claimed, source_config) in monitors {
        let monitor: Row = vec![
            ("id".into(), Cell::Text(claimed.monitor_id.clone())),
            ("name".into(), Cell::Text(claimed.monitor_id.clone())),
            ("severity".into(), Cell::Text("warning".into())),
            ("source_type".into(), Cell::Text("condition".into())),
            ("source_config".into(), json(source_config)),
            ("evaluation_window_seconds".into(), Cell::Int(300)),
            ("cadence_seconds".into(), Cell::Int(300)),
            (
                "threshold".into(),
                json(r#"{"comparator":"gt","value":10}"#),
            ),
            ("for_seconds".into(), Cell::Int(0)),
            ("recovery_for_seconds".into(), Cell::Int(0)),
            ("enabled".into(), Cell::Bool(true)),
            ("silenced_until".into(), Cell::Null),
            ("current_state".into(), Cell::Text("inactive".into())),
            ("next_eval_at".into(), Cell::Time(timestamp(claimed.due_at))),
            ("last_evaluated_at".into(), Cell::Null),
            (
                "evaluation_revision".into(),
                Cell::Uuid(uuid::Uuid::new_v4().to_string()),
            ),
            ("retry_eval_at".into(), Cell::Null),
            ("failed_checks_in_a_row".into(), Cell::Int(0)),
            ("last_check_error".into(), Cell::Null),
            ("unhealthy_since".into(), Cell::Null),
            ("counted_check_ids".into(), Cell::Null),
            ("lease_owner".into(), Cell::Text("evaluator-a".into())),
            (
                "lease_token".into(),
                Cell::Uuid(claimed.lease_token.to_string()),
            ),
            (
                "lease_until".into(),
                Cell::Time(timestamp(claimed.lease_until)),
            ),
            ("attempts".into(), Cell::Int(i64::from(claimed.attempts))),
            ("claimed_at".into(), Cell::Time(timestamp(t0()))),
            ("labels".into(), json("{}")),
            ("group_by_keys".into(), json("[]")),
            ("delivery_configs".into(), json("[]")),
            ("notification_group_ids".into(), json("[]")),
            ("no_data_behavior".into(), Cell::Text("ignore".into())),
            ("no_data_threshold_seconds".into(), Cell::Int(600)),
            ("group_expiry_seconds".into(), Cell::Int(86_400)),
            ("group_last_seen".into(), Cell::Null),
            ("deleted_at".into(), Cell::Null),
            ("created_at".into(), created.clone()),
            ("updated_at".into(), created.clone()),
        ];
        tables.rows_mut("monitors").push(monitor);
    }
    let metrics = Arc::new(RecordingMetrics::default());
    let signals = Arc::new(CheckSignals {
        signals: Signals::new(Some(metrics.clone()), "evaluator-a"),
    });
    let config = EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST);
    Arc::new(InMemoryChecks {
        joined: Joined::new(
            clock,
            struct_ql::TextParser::shared(),
            signals,
            &config,
            None,
            "default".into(),
        ),
        store: MemoryStore::new("alpha", tables, timestamp(t0())),
        metrics,
    })
}

fn monitor_row(checks: &InMemoryChecks, monitor_id: &str) -> Row {
    checks
        .store
        .dump()
        .rows("monitors")
        .iter()
        .find(|row| {
            row.iter()
                .any(|(column, cell)| column == "id" && cell.text() == Some(monitor_id))
        })
        .cloned()
        .unwrap()
}

fn cell<'r>(row: &'r Row, column: &str) -> &'r Cell {
    &row.iter().find(|(name, _)| name == column).unwrap().1
}

#[tokio::test]
async fn a_check_this_build_cant_run_fails_alone_and_its_context_is_checked_as_usual() {
    let clock = Arc::new(ManualClock::new(t0()));
    let refresh = crate::fakes::ready("alpha", clock.clone());
    let (unsupported, counted) = (claimed("m_1"), claimed("m_2"));
    let checks = in_memory_checks(
        clock.clone(),
        &[(&unsupported, TRACE_OPERATORS), (&counted, SPAN_COUNT)],
    );
    let repository = Arc::new(FakeRepository::with_clock(clock.clone()));
    repository.with(|state| {
        state.db_now = Some(t0());
        state.rounds.insert(
            "alpha".into(),
            [ClaimRound {
                claimed: vec![unsupported.clone(), counted.clone()],
                ..ClaimRound::empty(t0())
            }]
            .into(),
        );
    });
    let check_loop = CheckLoop::for_owner(
        repository.clone(),
        checks.clone(),
        refresh.clone(),
        Arc::new(FakeWatermark::new(clock.clone(), 120.0)),
        Arc::new(EvaluatorConfig::new("evaluator-a", PIPELINE_EVALUATOR_RUST)),
        clock.clone(),
        Signals::new(None, "evaluator-a"),
        refresh.clone(),
        None,
    );
    check_loop.claim_round().await;
    check_loop.wait_for("m_1").await;
    check_loop.wait_for("m_2").await;
    assert_eq!(
        checks.metrics.total(
            "monitor_evaluator_checks_total",
            &[("outcome", "completed")]
        ),
        2.0
    );
    let next = Cell::Time(timestamp(add_seconds(t0(), 300.0)));
    let m_1 = monitor_row(&checks, "m_1");
    let error = cell(&m_1, "last_check_error").text().unwrap_or_default();
    assert_eq!(
        error,
        "Struct can't check this monitor yet: it uses trace operators, which Struct doesn't support yet"
    );
    assert_eq!(cell(&m_1, "failed_checks_in_a_row"), &Cell::Int(1));
    assert_eq!(cell(&m_1, "next_eval_at"), &next);
    assert_eq!(cell(&m_1, "lease_token"), &Cell::Null);
    let m_2 = monitor_row(&checks, "m_2");
    assert_eq!(cell(&m_2, "last_check_error"), &Cell::Null);
    assert_eq!(cell(&m_2, "failed_checks_in_a_row"), &Cell::Int(0));
    assert_eq!(cell(&m_2, "next_eval_at"), &next);
    assert_eq!(cell(&m_2, "lease_token"), &Cell::Null);
    assert_eq!(refresh.current(), Some("alpha"));
    assert!(refresh.hold("alpha").is_none());
    let claims = repository.with(|state| state.claims.len());
    clock.advance(300.0);
    check_loop.claim_round().await;
    assert!(
        repository.with(|state| state.claims.len()) > claims,
        "claimed there again"
    );
}

#[tokio::test]
async fn a_check_this_build_cant_run_ends_its_lease_with_its_last_write_back() {
    use crate::check::{Lease, LeaseHandle, LeaseState};
    let clock = Arc::new(ManualClock::new(t0()));
    let unsupported = claimed("m_1");
    let checks = in_memory_checks(clock.clone(), &[(&unsupported, TRACE_OPERATORS)]);
    let now = clock.monotonic();
    let lease = Arc::new(Lease::new(LeaseState {
        claimed_mono: now,
        deadline: now + 58.0,
        renewed_mono: now,
        writing: false,
        ended: false,
        lost: false,
        shutting_down: false,
    }));
    let outcome = CheckRunner::run(
        &*checks,
        CheckRequest {
            context_key: "alpha".into(),
            claimed: unsupported,
            lease: LeaseHandle::new(lease.clone(), clock.clone()),
            hold_seconds: None,
            poll_error: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.outcome, "completed");
    assert!(
        lease.get().ended,
        "its lease ended with its last write-back"
    );
}

#[test]
fn a_page_waited_for_is_this_replicas_another_replicas_or_left_to_a_poll() {
    use crate::check::{Lease, LeaseHandle, LeaseState};
    use crate::delivery_loop::Delivering;
    use struct_monitors::store::PagePending;
    use struct_monitors::Host;
    let clock = Arc::new(ManualClock::new(t0()));
    let process = ProcessHost::new(clock.clone(), None);
    let write_slots = WriteSlots::new(3);
    let now = clock.monotonic();
    let lease = LeaseHandle::new(
        Arc::new(Lease::new(LeaseState {
            claimed_mono: now,
            deadline: now + 58.0,
            renewed_mono: now,
            writing: false,
            ended: false,
            lost: false,
            shutting_down: false,
        })),
        clock.clone(),
    );
    let queued_here: StillAwaited = Arc::new(|ids: &[String]| ids.iter().any(|id| id == "d_here"));
    let standing = Arc::new(std::sync::Mutex::new(Delivering::Here));
    let delivering: DeliveringFor = Arc::new({
        let standing = standing.clone();
        move |_: &str| *standing.lock().unwrap()
    });
    let host = CheckHost {
        process: &process,
        write_slots: &write_slots,
        lease: &lease,
        page_wait_until: now + 38.0,
        replica: "evaluator-a",
        still_awaited: Some(&queued_here),
        delivering: Some(&delivering),
    };
    let page = |delivery: &str, sender: Option<&str>| PagePending {
        firing_id: "f_1".into(),
        delivery_id: delivery.into(),
        sender: sender.map(str::to_string),
    };
    assert_eq!(host.page_wait_until(), Some(now + 38.0));
    assert_eq!(
        host.page_held_by(&page("d_1", Some("evaluator-a"))),
        "this_replica"
    );
    assert_eq!(
        host.page_held_by(&page("d_1", Some("evaluator-b"))),
        "replica:evaluator-b"
    );
    assert_eq!(host.page_held_by(&page("d_here", None)), "this_replica");
    assert_eq!(
        host.page_held_by(&page("d_1", None)),
        "another_replica_or_poll"
    );
    let (queued, sending) = (page("d_1", None), page("d_1", Some("evaluator-b")));
    assert!(!host.page_wait_cut("alpha", &queued) && !host.page_wait_cut("alpha", &sending));
    *standing.lock().unwrap() = Delivering::Left;
    assert!(host.page_wait_cut("alpha", &queued));
    assert!(!host.page_wait_cut("alpha", &sending));
    *standing.lock().unwrap() = Delivering::Stopping;
    assert!(host.page_wait_cut("alpha", &queued) && host.page_wait_cut("alpha", &sending));
    let before_the_delivery_loop = CheckHost {
        still_awaited: None,
        delivering: None,
        ..host
    };
    assert_eq!(
        before_the_delivery_loop.page_held_by(&page("d_here", None)),
        "another_replica_or_poll"
    );
    assert!(!before_the_delivery_loop.page_wait_cut("alpha", &queued));
}
