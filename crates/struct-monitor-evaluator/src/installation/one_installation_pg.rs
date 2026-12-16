//! Manual checks on a disposable database with the installed migrations in schema `struct`.
//! ONE_INSTALLATION_TEST_URL must name an isolated database. Run serially: each case clears the monitor tables.

use std::sync::Arc;

use super::Refresh;
use crate::check::{CheckRequest, Lease, LeaseHandle, LeaseState};
use crate::clock::{Clock, SystemClock};
use crate::config::EvaluatorConfig;
use crate::housekeeping::{CleanupSteps, Housekeeping};
use crate::join::{CheckSignals, Joined};
use crate::model::{ClaimedCheck, DeliveryIntent, DeliveryStatus, DELIVERY_ACTION_RESOLVED};
use crate::postgres::InstalledControl;
use crate::repository::{ClaimRequest, DeliveryClaim, EvaluatorRepository, HealthRequest};
use crate::signals::{PostgresLoad, Signals};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use struct_monitors_postgres::{connect_options, PgStore};

const SCHEMA: &str = "struct";

/// Each statement of this suite's own as sqlx's unnamed prepared statement, as the evaluator's are: a
/// named one would stay on a server connection that PgBouncer in transaction mode gives another client
/// next ("prepared statement sqlx_s_1 already exists"), and the suite runs through PgBouncer too.
fn unnamed(sql: &str) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

fn unnamed_as<'q, T>(
    sql: &'q str,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, T, sqlx::postgres::PgArguments>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    sqlx::query_as(sqlx::AssertSqlSafe(sql)).persistent(false)
}
const PIPELINE: &str = "evaluator_rust";

/// A count the condition reads: over its threshold of 10, or under it.
struct Reads(f64);

impl struct_monitors::Reader for Reads {
    fn read(
        &self,
        request: &struct_ql::ReadRequest,
        _budget_seconds: f64,
    ) -> impl std::future::Future<Output = struct_monitors::reader::ReadAnswer> + Send {
        use struct_monitors::reader::ReadAnswer;
        use struct_ql::value::{Row as Answered, RowValue};
        // No rollup refreshed: the condition reads raw rows.
        let answer = if request.sql.contains("rollup") {
            ReadAnswer::Rows(Vec::new())
        } else {
            ReadAnswer::Rows(vec![Answered::new(vec![(
                "value".into(),
                RowValue::Float(self.0),
            )])])
        };
        async move { answer }
    }
}

struct Installation {
    pool: PgPool,
    store: Arc<PgStore>,
    control: Arc<InstalledControl>,
    joined: Joined,
    clock: Arc<dyn Clock>,
}

async fn installation() -> Installation {
    let url = std::env::var("ONE_INSTALLATION_TEST_URL")
        .expect("ONE_INSTALLATION_TEST_URL: a database with the core's tables in schema struct");
    let options = connect_options(&url).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql(
        "TRUNCATE struct.monitor_delivery, struct.monitor_notifications, struct.monitor_silences, \
         struct.monitor_evaluation_outcomes, struct.monitor_row_cursors, struct.monitor_firings, \
         struct.monitors CASCADE; \
         UPDATE struct.monitor_evaluator_jobs SET next_run_at = now(), lease_owner = NULL, \
         lease_token = NULL, lease_until = NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    let store = Arc::new(PgStore::open_installed(pool.clone(), SCHEMA).unwrap());
    let control = Arc::new(
        InstalledControl::open(
            pool.clone(),
            store.clone(),
            PIPELINE,
            Arc::new(PostgresLoad::new()),
        )
        .unwrap(),
    );
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let mut config = EvaluatorConfig::new("one-a", PIPELINE);
    config.read_scope = Some(struct_ql::scope::ReadScope::single("default"));
    let joined = Joined::new(
        clock.clone(),
        struct_ql::TextParser::shared(),
        Arc::new(CheckSignals {
            signals: Signals::new(None, "one-a"),
        }),
        &config,
        None,
        "default".into(),
    );
    Installation {
        pool,
        store,
        control,
        joined,
        clock,
    }
}

/// A monitor of more than 10 failed checkout spans a minute, due `minutes_ago` minutes ago.
async fn monitor(pool: &PgPool, id: &str, minutes_ago: i64) {
    unnamed(
        "INSERT INTO struct.monitors (id, name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, evaluation_revision) \
         VALUES ($1, $1, 'critical', 'condition', \
         '{\"condition\": {\"version\": \"struct-condition/1\", \"kind\": \"monitor\", \"window\": \"1m\", \
         \"cadence\": \"1m\", \"queries\": [{\"name\": \"A\", \"signal\": \"traces\", \"aggregation\": \"count()\", \
         \"filter\": \"service.name = ''checkout'' AND status = ''error''\"}], \
         \"detect\": {\"kind\": \"threshold\", \"on\": \"A\", \"op\": \">\", \"value\": 10}}, \"preset\": null}', \
         60, 60, '{\"comparator\": \"gt\", \"value\": 10}', \
         date_trunc('minute', now()) - make_interval(mins => $2::int), gen_random_uuid())",
    )
    .bind(id)
    .bind(minutes_ago as i32)
    .execute(pool)
    .await
    .unwrap();
}

fn claim_request(replica: &str) -> ClaimRequest {
    ClaimRequest {
        context_key: SCHEMA.into(),
        replica: replica.into(),
        free_places: 4,
        running_here: Vec::new(),
        context_cap: 10,
        lease_seconds: 60,
        hold_seconds: 0.0,
        lock_timeout_ms: 2_000,
        probe: false,
        polled: None,
    }
}

fn check_request(one: &Installation, claimed: ClaimedCheck) -> CheckRequest {
    let now = one.clock.monotonic();
    let lease = Arc::new(Lease::new(LeaseState {
        claimed_mono: now,
        deadline: now + 58.0,
        renewed_mono: now,
        writing: false,
        ended: false,
        lost: false,
        shutting_down: false,
    }));
    CheckRequest {
        context_key: SCHEMA.into(),
        claimed,
        lease: LeaseHandle::new(lease, one.clock.clone()),
        hold_seconds: Some(0.0),
        poll_error: None,
    }
}

/// Claim the monitor's next point and check it with `value` read.
async fn check(one: &Installation, value: f64) -> crate::check::CheckOutcome {
    let round = one
        .control
        .claim_round(claim_request("one-a"))
        .await
        .unwrap();
    assert_eq!(round.claimed.len(), 1, "{round:?}");
    let claimed = round.claimed.into_iter().next().unwrap();
    let request = check_request(one, claimed);
    one.joined
        .run(&one.store.installation(), &Reads(value), request)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    unnamed(sql).fetch_one(pool).await.unwrap().get(0)
}

#[tokio::test]
#[ignore]
async fn a_check_pages_then_clears_and_its_alerts_are_claimed_on_the_core_tables() {
    let one = installation().await;
    monitor(&one.pool, "m_one", 3).await;
    // The breach: a firing, its page queued with it, the due point moved.
    let paged = check(&one, 25.0).await;
    assert!(
        paged
            .write_back
            .as_ref()
            .is_some_and(|w| w.refusal.is_none()),
        "{paged:?}"
    );
    assert_eq!(paged.delivery_ids.len(), 1, "{paged:?}");
    assert_eq!(
        count(
            &one.pool,
            "SELECT count(*) FROM struct.monitor_firings WHERE ended_at IS NULL"
        )
        .await,
        1
    );
    // The page is claimed under its own lease and finished.
    let claim = DeliveryClaim {
        context_key: SCHEMA.into(),
        replica: "one-a".into(),
        free_deliveries: 4,
        lease_seconds: 60,
        ids: None,
    };
    let rows = one.control.claim_deliveries(claim.clone()).await.unwrap();
    assert_eq!(rows.len(), 1);
    let page = &rows[0];
    assert_eq!(page.id, paged.delivery_ids[0]);
    unnamed(
        "INSERT INTO struct.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
         receiver_key, sent_at) SELECT gen_random_uuid()::text, monitor_id, id, fingerprint, 'webhook', \
         'webhook:0123456789abcdef:firing', now() FROM struct.monitor_firings",
    )
    .execute(&one.pool)
    .await
    .unwrap();
    assert!(one
        .control
        .finish_delivery(
            SCHEMA.into(),
            page.id.clone(),
            page.lease_token,
            DeliveryStatus::Delivered,
            None
        )
        .await
        .unwrap());
    // The next point is clear: the firing closes, and its all-clear is owed (a receiver was paged).
    let cleared = check(&one, 0.0).await;
    assert_eq!(cleared.delivery_ids.len(), 1, "{cleared:?}");
    assert_eq!(
        count(
            &one.pool,
            "SELECT count(*) FROM struct.monitor_firings WHERE state = 'resolved'"
        )
        .await,
        1
    );
    let rows = one.control.claim_deliveries(claim).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, DELIVERY_ACTION_RESOLVED);
    // The cleanup's all-clear for the same firing is already queued: nothing more is written.
    let firing_id = rows[0].firing_id.clone();
    let written = one
        .control
        .enqueue_resolutions(
            SCHEMA.into(),
            vec![DeliveryIntent {
                monitor_id: "m_one".into(),
                firing_id,
                action: DELIVERY_ACTION_RESOLVED.into(),
                repeat_receivers: None,
                repeat_interval_seconds: None,
            }],
        )
        .await
        .unwrap();
    assert!(written.is_empty(), "{written:?}");
    // The health reads, the cleanup job's lease and its steps.
    let health = one
        .control
        .evaluation_health(HealthRequest {
            context_key: SCHEMA.into(),
            hold_seconds: 0.0,
            resumed_at: None,
            late_grace_seconds: 120,
            stale_grace_seconds: 120,
            polled: None,
            catch_up_polled: None,
        })
        .await
        .unwrap();
    assert!(health.is_some());
    let job = one
        .control
        .claim_job("cleanup_stale_firings".into(), "one-a".into(), 60)
        .await
        .unwrap()
        .expect("the core's cleanup job row");
    assert!(one
        .control
        .renew_job(job.clone(), 60)
        .await
        .unwrap()
        .is_some());
    let now = chrono::Utc::now();
    assert_eq!(
        one.control
            .close_stale_pending(SCHEMA.into(), now, PIPELINE.into())
            .await
            .unwrap(),
        0
    );
    one.control
        .delete_old_notifications(SCHEMA.into(), now - chrono::TimeDelta::days(30))
        .await
        .unwrap();
    one.control
        .delete_old_firings(SCHEMA.into(), now - chrono::TimeDelta::days(180))
        .await
        .unwrap();
    one.control
        .find_orphaned_all_clears(SCHEMA.into(), now - chrono::TimeDelta::days(1), now, 200)
        .await
        .unwrap();
    one.control
        .delete_finished_deliveries(SCHEMA.into(), 604_800)
        .await
        .unwrap();
    assert!(one.control.finish_job(job, 21_600).await.unwrap());
}

#[tokio::test]
#[ignore]
async fn two_claims_take_a_due_monitor_once_and_a_lost_lease_writes_nothing() {
    let one = installation().await;
    monitor(&one.pool, "m_one", 3).await;
    let (a, b) = tokio::join!(
        one.control.claim_round(claim_request("one-a")),
        one.control.claim_round(claim_request("one-b")),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.claimed.len() + b.claimed.len(), 1, "{a:?} {b:?}");
    let claimed = a.claimed.into_iter().chain(b.claimed).next().unwrap();
    // The lease runs out before the check writes: the fence refuses every write.
    unnamed("UPDATE struct.monitors SET lease_until = clock_timestamp() - interval '1 second'")
        .execute(&one.pool)
        .await
        .unwrap();
    let request = check_request(&one, claimed);
    let outcome = one
        .joined
        .run(&one.store.installation(), &Reads(25.0), request)
        .await;
    let written = count(&one.pool, "SELECT count(*) FROM struct.monitor_firings").await
        + count(&one.pool, "SELECT count(*) FROM struct.monitor_delivery").await;
    assert_eq!(written, 0, "{outcome:?}");
}

#[tokio::test]
#[ignore]
async fn a_monitor_this_build_cant_run_fails_its_own_check_alone() {
    let one = installation().await;
    monitor(&one.pool, "m_ok", 0).await;
    monitor(&one.pool, "m_trace", 0).await;
    unnamed(
        "UPDATE struct.monitors SET source_config = '{\"condition\": {\"version\": \"struct-condition/1\", \
         \"kind\": \"monitor\", \"window\": \"1m\", \"cadence\": \"1m\", \"queries\": [{\"name\": \"A\", \
         \"signal\": \"traces\", \"aggregation\": \"count()\"}, {\"name\": \"B\", \"signal\": \"traces\", \
         \"aggregation\": \"count()\"}], \"traceOperators\": [{\"name\": \"T\", \"expression\": \"A -> B\", \
         \"aggregation\": \"count()\"}], \"detect\": {\"kind\": \"threshold\", \"on\": \"B\", \"op\": \">\", \
         \"value\": 1}}, \"preset\": null}' WHERE id = 'm_trace'",
    )
    .execute(&one.pool)
    .await
    .unwrap();
    let points = "SELECT extract(epoch FROM next_eval_at)::float8 FROM struct.monitors ORDER BY id";
    let due: Vec<f64> = unnamed_as::<(f64,)>(points)
        .fetch_all(&one.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(at,)| at)
        .collect();
    let round = one
        .control
        .claim_round(claim_request("one-a"))
        .await
        .unwrap();
    assert_eq!(round.claimed.len(), 2, "{round:?}");
    for claimed in round.claimed {
        let request = check_request(&one, claimed);
        let outcome = one
            .joined
            .run(&one.store.installation(), &Reads(25.0), request)
            .await
            .unwrap();
        assert_eq!(outcome.outcome, "completed", "{outcome:?}");
    }
    // Each check wrote back and ended its lease, its point moved on a minute; only m_trace failed.
    let next: Vec<f64> = unnamed_as::<(f64,)>(points)
        .fetch_all(&one.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(at,)| at)
        .collect();
    assert_eq!(next, due.iter().map(|at| at + 60.0).collect::<Vec<_>>());
    let seen: Vec<(String, i32, Option<String>, bool)> = unnamed_as(
        "SELECT id, failed_checks_in_a_row, last_check_error, lease_token IS NULL \
         FROM struct.monitors ORDER BY id",
    )
    .fetch_all(&one.pool)
    .await
    .unwrap();
    assert_eq!(
        seen,
        vec![
            ("m_ok".into(), 0, None, true),
            (
                "m_trace".into(),
                1,
                Some(
                    "Struct can't check this monitor yet: it uses trace operators, which Struct \
                     doesn't support yet"
                        .into()
                ),
                true
            ),
        ]
    );
}

async fn housekeeping(
    one: &Installation,
    replica: &str,
    handed_over: Arc<std::sync::Mutex<Vec<String>>>,
) -> Arc<Housekeeping> {
    let mut config = EvaluatorConfig::new(replica, PIPELINE);
    let roster = Refresh::new(SCHEMA.into(), one.clock.clone(), config.words);
    roster.refresh();
    roster.record_progress(true);
    assert_eq!(roster.current(), Some(SCHEMA));
    config.cleanup_job = "cleanup_stale_firings".into();
    Housekeeping::for_owner(
        one.control.clone(),
        roster,
        one.control.clone(),
        Arc::new(move |_schema: &str, ids: &[String]| {
            handed_over.lock().unwrap().extend_from_slice(ids)
        }),
        Arc::new(config),
        one.clock.clone(),
    )
}

#[tokio::test]
#[ignore]
async fn the_cleanup_of_two_copies_closes_a_stale_pending_firing_and_queues_one_missing_all_clear()
{
    let one = installation().await;
    monitor(&one.pool, "m_one", 3).await;
    // A pending firing ten minutes old (past max(2 x for_seconds, 5 minutes)), and a firing resolved
    // ten minutes ago whose page reached a receiver and whose all-clear has no ledger row or alert.
    sqlx::raw_sql(
        "INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, fingerprint) \
         VALUES ('f_stale', 'm_one', 'pending', now() - interval '10 minutes', 'fp_stale'); \
         INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, ended_at, fingerprint) \
         VALUES ('f_orphan', 'm_one', 'resolved', now() - interval '30 minutes', \
         now() - interval '10 minutes', 'fp_orphan'); \
         INSERT INTO struct.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
         receiver_key, sent_at) VALUES ('n_orphan', 'm_one', 'f_orphan', 'fp_orphan', 'webhook', \
         'webhook:0123456789abcdef:firing', now() - interval '29 minutes')",
    )
    .execute(&one.pool)
    .await
    .unwrap();
    let handed_over = Arc::new(std::sync::Mutex::new(Vec::new()));
    let a = housekeeping(&one, "one-a", handed_over.clone()).await;
    let b = housekeeping(&one, "one-b", handed_over.clone()).await;
    // Both copies ask for the due job at once: one runs it.
    let (ran_a, ran_b) = tokio::join!(a.run_once(), b.run_once());
    let (ran_a, ran_b) = (ran_a.unwrap(), ran_b.unwrap());
    assert!(ran_a ^ ran_b, "a ran: {ran_a}, b ran: {ran_b}");
    let stale: (String, bool) = unnamed_as(
        "SELECT state, ended_at IS NOT NULL FROM struct.monitor_firings WHERE id = 'f_stale'",
    )
    .fetch_one(&one.pool)
    .await
    .unwrap();
    assert_eq!(stale, ("stale_pending".to_string(), true));
    let queued: Vec<(String, String, String)> =
        unnamed_as("SELECT id, firing_id, status FROM struct.monitor_delivery WHERE action = $1")
            .bind(DELIVERY_ACTION_RESOLVED)
            .fetch_all(&one.pool)
            .await
            .unwrap();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(
        (queued[0].1.as_str(), queued[0].2.as_str()),
        ("f_orphan", "pending")
    );
    assert_eq!(*handed_over.lock().unwrap(), vec![queued[0].0.clone()]);
    // The job is not due again for six hours: neither copy runs it.
    assert!(!a.run_once().await.unwrap());
    assert!(!b.run_once().await.unwrap());
    // Made due again, it runs once more and queues no second all-clear (the alert isn't sent yet, so
    // the firing still reads as missing one).
    unnamed("UPDATE struct.monitor_evaluator_jobs SET next_run_at = now() WHERE name = 'cleanup_stale_firings'")
        .execute(&one.pool)
        .await
        .unwrap();
    assert!(b.run_once().await.unwrap());
    assert_eq!(
        count(&one.pool, "SELECT count(*) FROM struct.monitor_delivery").await,
        1
    );
    assert_eq!(handed_over.lock().unwrap().len(), 1);
}
