#[path = "support/check.rs"]
mod check;
#[path = "../../struct-monitors/tests/installed/support/interleave.rs"]
mod interleave;
mod support;

use check::*;
use interleave::Interleaved;
use std::sync::Arc;
use std::time::Duration;

use sqlx::Row;
use struct_monitors::caches::Caches;
use struct_monitors::check_runner::{CheckConfig, CheckRunner};
use struct_monitors::model::{Firing, RowOwner};
use struct_monitors::monitor_evaluator_repository::{
    ClaimedCheck, DeliveryIntent, WriteBackOutcome,
};
use struct_monitors::signals::Recorded;
use struct_monitors::store::{
    Committed, Fence, FenceRefusal, FinishCheck, GuardError, MonitorStore, Owed, StoreError,
};
use struct_monitors_postgres::PgStore;
use struct_ql::json::Json;
use support::*;

const TOKEN_B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
fn fence(monitor: &str, token: &str) -> Fence {
    Fence {
        monitor_id: monitor.into(),
        token: token.into(),
        pipeline: PIPELINE.into(),
    }
}

fn firing(id: &str, monitor: &str, state: &str) -> Firing {
    Firing {
        id: id.into(),
        owner: RowOwner::NotStored {
            installation: SCHEMA.into(),
        },
        monitor_id: monitor.into(),
        state: state.into(),
        started_at: due(),
        ended_at: None,
        query_value: Some(25.0),
        evaluation_details: Json::parse(r#"{"facts":{"version":1}}"#).unwrap(),
        group_dimensions: Json::Object(Vec::new()),
        fingerprint: "0".repeat(64),
        created_at: clock(),
        updated_at: clock(),
    }
}

async fn scalar_text(db: &TestDb, sql: &str) -> Option<String> {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&db.admin)
        .await
        .unwrap()
        .and_then(|row| row.get::<Option<String>, _>(0))
}

async fn count(db: &TestDb, sql: &str) -> i64 {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_one(&db.admin)
        .await
        .unwrap()
        .get::<i64, _>(0)
}

/// The backend of `application` (`monitor-store` or `harness`) waiting on a lock in a statement like
/// `pattern`.
async fn blocked(db: &TestDb, application: &str, pattern: &str) -> i32 {
    for _ in 0..400 {
        let pid = sqlx::query(
            "SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND application_name = $1 \
             AND wait_event_type = 'Lock' AND query LIKE $2 LIMIT 1",
        )
        .bind(application)
        .bind(pattern)
        .fetch_optional(&db.admin)
        .await
        .unwrap()
        .map(|row| row.get::<i32, _>(0));
        if let Some(pid) = pid {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {application} session waits on a lock in {pattern}");
}

async fn still_blocked(db: &TestDb, pid: i32) -> bool {
    sqlx::query("SELECT wait_event_type = 'Lock' FROM pg_stat_activity WHERE pid = $1")
        .bind(pid)
        .fetch_optional(&db.admin)
        .await
        .unwrap()
        .is_some_and(|row| row.get::<Option<bool>, _>(0) == Some(true))
}

/// Open a transaction on a direct connection and run `sql` in it, keeping it open.
async fn hold(db: &TestDb, sql: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = db.admin.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

fn page(delivery: &str) -> Owed {
    Owed::Page {
        delivery_id: Some(delivery.into()),
    }
}

/// A writer whose lease another replica took over is refused by its fence, and every writer after it
/// too, the last write-back included: nothing it tries lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_writer_whose_lease_was_taken_over_writes_nothing() {
    let db = leased("conc_takeover", 4, &["m1"], due()).await;
    let a = fence("m1", TOKEN_A);
    let opened = db
        .store
        .installation()
        .create_firing_with_monitor_state(
            &a,
            &firing("f1", "m1", "firing"),
            "firing",
            due(),
            &page("d1"),
        )
        .await
        .unwrap();
    assert_eq!(opened.delivery_ids, vec!["d1".to_string()]);
    // Another replica takes the monitor over (a claim of an expired lease, or a release and a claim).
    db.exec(&format!(
        "UPDATE {SCHEMA}.monitors SET lease_owner = 'replica-b', lease_token = '{TOKEN_B}', \
         lease_until = '{}', attempts = attempts + 1 WHERE id = 'm1'",
        plus(clock(), 60).iso_us()
    ))
    .await;
    let closed = db
        .store
        .installation()
        .close_firing_with_monitor_state(
            &a,
            "f1",
            "resolved",
            "resolved",
            plus(due(), 300),
            plus(due(), 300),
            None,
            &Owed::Resolution {
                delivery_id: "d2".into(),
                all_clear: true,
            },
        )
        .await;
    assert_eq!(closed, Err(StoreError::Fenced(FenceRefusal::LeaseLost)));
    let created = db
        .store
        .installation()
        .create_firing_only(&a, &firing("f2", "m1", "firing"), &page("d3"))
        .await;
    assert_eq!(created, Err(StoreError::Fenced(FenceRefusal::LeaseLost)));
    let mut finish = FinishCheck::bare(due(), WriteBackOutcome::Completed);
    finish.evaluated_at = Some(clock());
    finish.check_at = Some(due());
    finish.intents = vec![DeliveryIntent {
        id: "d4".into(),
        monitor_id: "m1".into(),
        firing_id: "f1".into(),
        action: "DISPATCH_REPEAT".into(),
        repeat_receivers: None,
        repeat_interval_seconds: None,
    }];
    let written = db
        .store
        .installation()
        .finish_check(&a, &finish)
        .await
        .unwrap();
    assert_eq!(written.refusal, Some(FenceRefusal::LeaseLost));
    // The rows are as the first write and the takeover left them.
    assert_eq!(
        scalar_text(&db, &format!("SELECT state || '/' || (ended_at IS NULL) FROM {SCHEMA}.monitor_firings WHERE id = 'f1'")).await,
        Some("firing/true".into())
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM {SCHEMA}.monitor_firings")
        )
        .await,
        1
    );
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT string_agg(id, ',' ORDER BY id) FROM {SCHEMA}.monitor_delivery")
        )
        .await,
        Some("d1".into())
    );
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT current_state || '/' || lease_token || '/' || next_eval_at FROM {SCHEMA}.monitors WHERE id = 'm1'")
        )
        .await,
        Some(format!("firing/{TOKEN_B}/2026-10-30 12:00:00+00"))
    );
    db.finish().await;
}

/// A writer that passed its fence holds the monitor row, so its write lands even when the lease runs
/// out before it commits, and a claim of the expired lease waits for that commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_writer_past_its_fence_lands_its_write_after_the_lease_runs_out() {
    let db = leased("conc_expiry", 4, &["m1"], due()).await;
    let a = fence("m1", TOKEN_A);
    db.store
        .installation()
        .create_firing_with_monitor_state(
            &a,
            &firing("f1", "m1", "firing"),
            "firing",
            due(),
            &page("d1"),
        )
        .await
        .unwrap();
    // Another session holds the firing row, so the writer stops right after its fence.
    let holder = hold(
        &db,
        &format!("SELECT 1 FROM {SCHEMA}.monitor_firings WHERE id = 'f1' FOR UPDATE"),
    )
    .await;
    let store = db.store.installation();
    let writer = tokio::spawn({
        let a = a.clone();
        async move {
            store
                .close_firing_with_monitor_state(
                    &a,
                    "f1",
                    "resolved",
                    "resolved",
                    plus(due(), 300),
                    plus(due(), 300),
                    None,
                    &Owed::Resolution {
                        delivery_id: "d2".into(),
                        all_clear: true,
                    },
                )
                .await
        }
    });
    let writer_pid = blocked(&db, "monitor-store", "UPDATE%monitor_firings%").await;
    // The lease runs out by the database clock...
    freeze_clock(&db, plus(clock(), 120)).await;
    // ...and another replica claims it: its update waits on the row the writer's fence locked.
    let admin = db.admin.clone();
    let claim = tokio::spawn(async move {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {SCHEMA}.monitors SET lease_owner = 'replica-b', lease_token = '{TOKEN_B}', \
             lease_until = clock_timestamp() + interval '60 seconds', attempts = attempts + 1 \
             WHERE id = 'm1' AND lease_until <= clock_timestamp()"
        )))
        .execute(&admin)
        .await
        .unwrap()
        .rows_affected()
    });
    let claim_pid = blocked(&db, "harness", "UPDATE%monitors SET lease_owner%").await;
    assert!(still_blocked(&db, writer_pid).await);
    holder.commit().await.unwrap();
    let closed = writer.await.unwrap().unwrap();
    assert_eq!(
        closed.value.as_ref().map(|f| f.state.as_str()),
        Some("resolved")
    );
    // The all-clear is owed: the page is still queued.
    assert_eq!(closed.delivery_ids, vec!["d2".to_string()]);
    assert_eq!(
        claim.await.unwrap(),
        1,
        "the claim takes the expired lease after the commit"
    );
    assert!(!still_blocked(&db, claim_pid).await);
    assert_eq!(
        scalar_text(
            &db,
            &format!(
                "SELECT current_state || '/' || lease_token FROM {SCHEMA}.monitors WHERE id = 'm1'"
            )
        )
        .await,
        Some(format!("resolved/{TOKEN_B}"))
    );
    // The old lease's next write is refused.
    assert_eq!(
        db.store
            .installation()
            .update_monitor_metadata_only(&a, "inactive", plus(due(), 300))
            .await,
        Err(StoreError::Fenced(FenceRefusal::LeaseLost))
    );
    db.finish().await;
}

/// A page and its delivery row are one transaction: killed between the two, neither is left; let
/// through, both are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_page_and_its_delivery_row_commit_together_or_not_at_all() {
    let db = leased("conc_atomic", 4, &["m1", "m2"], due()).await;
    let a = fence("m1", TOKEN_A);
    // Another session's uncommitted row for the same page holds the delivery insert back, after the
    // firing's insert and the monitor's update. (It names another monitor: a row of this one would
    // hold this monitor's row `FOR KEY SHARE` through the foreign key, and the fence would wait.)
    let blocker = hold(
        &db,
        &format!(
            "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
             next_attempt_at) VALUES ('blocker', 'm2', 'f1', 'DISPATCH_FIRING', 'pending', 0, now())"
        ),
    )
    .await;
    let store = db.store.installation();
    let writer = tokio::spawn({
        let a = a.clone();
        async move {
            store
                .create_firing_with_monitor_state(
                    &a,
                    &firing("f1", "m1", "firing"),
                    "firing",
                    due(),
                    &page("d1"),
                )
                .await
        }
    });
    let pid = blocked(&db, "monitor-store", "INSERT INTO%monitor_delivery%").await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&db.admin)
        .await
        .unwrap();
    let killed = writer.await.unwrap();
    assert!(matches!(killed, Err(StoreError::Database(_))), "{killed:?}");
    blocker.rollback().await.unwrap();
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM {SCHEMA}.monitor_firings")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM {SCHEMA}.monitor_delivery")
        )
        .await,
        0
    );
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT current_state FROM {SCHEMA}.monitors WHERE id = 'm1'")
        )
        .await,
        Some("inactive".into())
    );
    // Let through, the page and its row land together.
    let opened = db
        .store
        .installation()
        .create_firing_with_monitor_state(
            &a,
            &firing("f1", "m1", "firing"),
            "firing",
            due(),
            &page("d1"),
        )
        .await
        .unwrap();
    assert_eq!(opened.delivery_ids, vec!["d1".to_string()]);
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT firing_id || '/' || action FROM {SCHEMA}.monitor_delivery")
        )
        .await,
        Some("f1/DISPATCH_FIRING".into())
    );
    db.finish().await;
}

/// The delivery row's unique index: a page or all-clear offered again, by the last write-back or by
/// a writer that raced another session's insert of it, writes nothing and returns no id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_second_offer_of_the_same_page_is_a_no_op_that_returns_no_id() {
    let db = leased("conc_unique", 4, &["m1", "m2"], due()).await;
    let a = fence("m1", TOKEN_A);
    let opened: Committed<Firing> = db
        .store
        .installation()
        .create_firing_with_monitor_state(
            &a,
            &firing("f1", "m1", "firing"),
            "firing",
            due(),
            &page("d1"),
        )
        .await
        .unwrap();
    assert_eq!(opened.delivery_ids, vec!["d1".to_string()]);
    assert!(opened.row_owed);
    // Re-offered by the last write-back, as every owed page is.
    let mut finish = FinishCheck::bare(due(), WriteBackOutcome::Completed);
    finish.evaluated_at = Some(clock());
    finish.check_at = Some(due());
    finish.intents = vec![DeliveryIntent {
        id: "d2".into(),
        monitor_id: "m1".into(),
        firing_id: "f1".into(),
        action: "DISPATCH_FIRING".into(),
        repeat_receivers: None,
        repeat_interval_seconds: None,
    }];
    let written = db
        .store
        .installation()
        .finish_check(&a, &finish)
        .await
        .unwrap();
    assert_eq!(written.refusal, None);
    assert!(
        written.delivery_ids.is_empty(),
        "{:?}",
        written.delivery_ids
    );
    // Racing another session's insert of the same all-clear: the writer waits for it, then writes
    // nothing; its close still commits.
    db.exec(&format!(
        "UPDATE {SCHEMA}.monitors SET lease_token = '{TOKEN_A}', lease_until = '{}' WHERE id = 'm1'",
        plus(clock(), 60).iso_us()
    ))
    .await;
    let racer = hold(
        &db,
        &format!(
            "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
             next_attempt_at) VALUES ('other', 'm2', 'f1', 'DISPATCH_RESOLVED', 'pending', 0, now())"
        ),
    )
    .await;
    let store = db.store.installation();
    let writer = tokio::spawn({
        let a = a.clone();
        async move {
            store
                .close_firing_only(
                    &a,
                    "f1",
                    "resolved",
                    plus(due(), 300),
                    None,
                    &Owed::Resolution {
                        delivery_id: "d3".into(),
                        all_clear: true,
                    },
                )
                .await
        }
    });
    blocked(&db, "monitor-store", "INSERT INTO%monitor_delivery%").await;
    racer.commit().await.unwrap();
    let closed = writer.await.unwrap().unwrap();
    assert_eq!(
        closed.value.as_ref().map(|f| f.state.as_str()),
        Some("resolved")
    );
    assert!(closed.delivery_ids.is_empty(), "{:?}", closed.delivery_ids);
    // The close owed its all-clear (the page is still queued) and got no id back: the case
    // struct-monitors' tripwire counts as `monitor_evaluator_delivery_owed_missing_total`.
    assert!(closed.row_owed);
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT string_agg(id, ',' ORDER BY id) FROM {SCHEMA}.monitor_delivery")
        )
        .await,
        Some("d1,other".into())
    );
    db.finish().await;
}

/// The write guard is busy, as `MonitorGroupingBusy`, when another session holds the monitor's lock
/// and when no guard slot is free; it is taken once they are free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_busy_write_guard_is_refused_at_once() {
    // A pool of 2: one guard slot.
    let db = leased("conc_busy", 2, &["m1", "m2"], due()).await;
    let held = hold(
        &db,
        &format!(
            "SELECT pg_advisory_xact_lock(hashtextextended('monitor-grouping:{SCHEMA}:m1', 0))"
        ),
    )
    .await;
    assert_eq!(
        db.store
            .installation()
            .write_guard("m1", PIPELINE)
            .await
            .err(),
        Some(GuardError::Busy)
    );
    held.rollback().await.unwrap();
    let first = db
        .store
        .installation()
        .write_guard("m1", PIPELINE)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .installation()
            .write_guard("m2", PIPELINE)
            .await
            .err(),
        Some(GuardError::Busy),
        "the pool's last connection is its writers'"
    );
    db.store.installation().release_write_guard(first).await;
    let second = db
        .store
        .installation()
        .write_guard("m2", PIPELINE)
        .await
        .unwrap();
    db.store.installation().release_write_guard(second).await;
    // A store over one connection would starve its own writers: refused.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(db.admin.connect_options().as_ref().clone());
    assert!(PgStore::open_installed(pool, SCHEMA).is_err());
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_dropped_write_guard_ends_its_transaction() {
    let db = leased("conc_cancel", 4, &["m1"], due()).await;
    let guard = db
        .store
        .installation()
        .write_guard("m1", PIPELINE)
        .await
        .unwrap();
    let free = || async {
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("monitor-grouping:{SCHEMA}:m1"))
            .fetch_one(&db.admin)
            .await
            .unwrap()
    };
    assert!(!free().await);
    drop(guard);
    let mut freed = false;
    for _ in 0..200 {
        if free().await {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(freed, "the dropped guard still holds the advisory lock");
    let again = db
        .store
        .installation()
        .write_guard("m1", PIPELINE)
        .await
        .unwrap();
    db.store.installation().release_write_guard(again).await;
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_guard_whose_commit_fails_is_logged_with_pythons_exception_text() {
    let db = leased("conc_guard_log", 4, &["m1"], due()).await;
    let signals = Arc::new(Recorded::default());
    let store = db
        .store
        .clone()
        .with_signals(signals.clone())
        .installation();
    let guard = store.write_guard("m1", PIPELINE).await.unwrap();
    db.exec(
        "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .await;
    store.release_write_guard(guard).await;
    let lines = signals.lines_starting("monitor_evaluator.write_guard_release_failed");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let prefix = "monitor_evaluator.write_guard_release_failed monitor_id=m1: \
         OperationalError: (psycopg.OperationalError) ";
    assert!(lines[0].starts_with(prefix), "{}", lines[0]);
    eprintln!("logged: {}", lines[0]);
    let again = store.write_guard("m1", PIPELINE).await.unwrap();
    store.release_write_guard(again).await;
    assert_eq!(
        signals
            .lines_starting("monitor_evaluator.write_guard_release_failed")
            .len(),
        1
    );
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_check_cancelled_between_two_writes_keeps_the_first_whole_and_frees_its_guard() {
    let monitor = "m1";
    let db = leased("conc_cancel_check", 4, &[monitor], due()).await;
    db.exec(r#"UPDATE struct.monitors SET group_by_keys = '["http.route"]',
        source_config = '{"condition":{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m","queries":[{"name":"A","signal":"traces","aggregation":"count()","groupBy":["http.route"]}],"detect":{"kind":"threshold","on":"A","op":">","value":10}},"preset":null}'
        WHERE id = 'm1'"#).await;
    let db_now = clock();
    let host = TestClock::new(None);
    let bound =
        struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("metrics"));
    let claimed = claim();
    let hold = Some(150.0);
    let caches = Caches::new();
    let signals = Recorded::default();
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let monitor_row = |column: &str| {
        format!("SELECT {column}::text FROM {SCHEMA}.monitors WHERE id = '{monitor}'")
    };
    let due_before = scalar_text(&db, &monitor_row("next_eval_at")).await;
    let firings = format!("SELECT count(*) FROM {SCHEMA}.monitor_firings");
    let pages = format!(
        "SELECT count(*) FROM {SCHEMA}.monitor_delivery d JOIN {SCHEMA}.monitor_firings f \
         ON f.id = d.firing_id WHERE d.action = 'DISPATCH_FIRING' AND f.state = 'firing'"
    );
    let deliveries = format!("SELECT count(*) FROM {SCHEMA}.monitor_delivery");

    // The first check, cut once its first write has committed: its future is dropped there.
    let (reached, cut) = tokio::sync::oneshot::channel::<()>();
    {
        let installation = db.store.installation();
        let store = Interleaved::new(&installation).after_commit(
            1,
            Box::pin(async move {
                let _ = reached.send(());
                std::future::pending::<()>().await;
            }),
        );
        let reader = Counts::new(true);
        let runner = CheckRunner {
            store: &store,
            reader: &reader,
            host: &bound,
            signals: &signals,
            parser: struct_ql::TextParser::shared(),
            caches: &caches,
            config: CheckConfig {
                pipeline: PIPELINE.into(),
                ..CheckConfig::default()
            },
        };
        {
            let check = runner.run(SCHEMA, &claimed, &alive, hold, None, &hand_over);
            tokio::select! {
                _ = check => panic!("the check finished before its second write"),
                _ = cut => {}
            }
        }
        assert_eq!(store.commits(), 1);
        reader.assert_read();
    }

    // The guard's transaction ended with the dropped future.
    let key = format!("monitor-grouping:{SCHEMA}:{monitor}");
    let in_transaction = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                          AND application_name = 'monitor-store' AND state LIKE 'idle in transaction%'";
    let mut freed = false;
    for _ in 0..200 {
        let mut tx = db.admin.begin().await.unwrap();
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(&key)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        if locked && count(&db, in_transaction).await == 0 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(freed, "the cancelled check's guard still holds its locks");

    // Nothing half-written: the first group's firing with its page row, nothing of the second, no
    // write-back (the due time and the lease are as claimed).
    assert_eq!(count(&db, &firings).await, 1);
    assert_eq!(count(&db, &pages).await, 1);
    assert_eq!(count(&db, &deliveries).await, 1);
    assert_eq!(
        scalar_text(
            &db,
            &format!("SELECT group_dimensions::text FROM {SCHEMA}.monitor_firings")
        )
        .await
        .as_deref(),
        Some(r#"{"http.route": "/a"}"#)
    );
    assert_eq!(
        scalar_text(&db, &monitor_row("next_eval_at")).await,
        due_before
    );
    assert_eq!(
        scalar_text(&db, &monitor_row("lease_token"))
            .await
            .as_deref(),
        Some(claimed.lease_token.as_str())
    );

    // The lease runs out and the next claim takes the monitor: its check takes the guard and
    // finishes the work, paging the second group once and the first not again.
    let token = "cccccccc-0000-4000-8000-000000000003";
    db.exec(&format!(
        "UPDATE {SCHEMA}.monitors SET lease_owner = 'evaluator-b', lease_token = '{token}', \
         lease_until = '{}', attempts = attempts + 1 WHERE id = '{monitor}'",
        plus(db_now, 60).iso_us()
    ))
    .await;
    let next = ClaimedCheck {
        lease_token: token.into(),
        lease_until: plus(db_now, 60),
        ..claimed.clone()
    };
    let outcome = {
        let reader = Counts::new(true);
        let runner = CheckRunner {
            store: &db.store.installation(),
            reader: &reader,
            host: &bound,
            signals: &signals,
            parser: struct_ql::TextParser::shared(),
            caches: &Caches::new(),
            config: CheckConfig {
                pipeline: PIPELINE.into(),
                ..CheckConfig::default()
            },
        };
        let outcome = runner
            .run(SCHEMA, &next, &alive, hold, None, &hand_over)
            .await
            .unwrap();
        reader.assert_read();
        outcome
    };
    assert_eq!(
        (outcome.outcome.as_str(), outcome.refusal.as_deref()),
        ("completed", None)
    );
    assert_eq!(count(&db, &firings).await, 2);
    assert_eq!(count(&db, &pages).await, 2);
    assert_eq!(count(&db, &deliveries).await, 2);
    assert_eq!(scalar_text(&db, &monitor_row("lease_token")).await, None);
    assert_ne!(
        scalar_text(&db, &monitor_row("next_eval_at")).await,
        due_before
    );
    db.finish().await;
}
