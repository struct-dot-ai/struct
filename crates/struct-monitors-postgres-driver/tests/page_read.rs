#[path = "support/check.rs"]
mod check;
#[path = "../../struct-monitors/tests/installed/support/interleave.rs"]
mod interleave;
mod support;

use check::*;
use interleave::Interleaved;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sqlx::Row;
use struct_monitors::caches::Caches;
use struct_monitors::check_runner::{CheckConfig, CheckRunner};
use struct_monitors::signals::Recorded;
use struct_monitors::store::{MonitorStore, PagePending, PageRead, StoreError};
use struct_ql::json::Json;
use support::*;

/// The page read's own statement, as `pg_stat_activity` shows it.
const PAGE_READ: &str = "%END AS sender FROM%";
/// A delivery row of `firing` for monitor `m1`: `action`, `status`, `attempts`, a lease owner and end
/// (SQL literals, `NULL` for none).
async fn delivery(
    db: &TestDb,
    firing: &str,
    action: &str,
    status: &str,
    attempts: i32,
    owner: &str,
    until: &str,
) {
    db.exec(&format!(
        "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
         next_attempt_at, lease_owner, lease_until) VALUES ('d_{firing}', 'm1', '{firing}', \
         '{action}', '{status}', {attempts}, now(), {owner}, {until})"
    ))
    .await;
}

async fn count(db: &TestDb, sql: &str) -> i64 {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_one(&db.admin)
        .await
        .unwrap()
        .get::<i64, _>(0)
}

/// The store's sessions, other than idle ones, whose last statement was the page read: a read still
/// running, or a transaction left open after it.
async fn page_reads_left(db: &TestDb) -> i64 {
    count(
        db,
        &format!(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND application_name = 'monitor-store' AND state <> 'idle' AND query LIKE '{PAGE_READ}'"
        ),
    )
    .await
}

fn pending(firing: &str, sender: Option<&str>) -> PageRead {
    PageRead::Pending(PagePending {
        firing_id: firing.into(),
        delivery_id: format!("d_{firing}"),
        sender: sender.map(str::to_string),
    })
}

/// The page read finds a firing's page while it is unattempted or held by a live send lease (the first
/// attempt's or a later one's), with that lease's replica; nothing once no attempt holds it (the lease
/// ran out with `attempts` at least 1, a retry waiting for its time, delivered), and nothing for an
/// all-clear. A row handed back unsent (`attempts` 0 again) is unattempted again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_page_is_read_while_unattempted_or_being_sent() {
    let db = leased("page_read", 4, &["m1"], clock()).await;
    let live = format!("'{}'", plus(clock(), 30).iso_us());
    let ended = format!("'{}'", plus(clock(), -1).iso_us());
    // (firing, action, status, attempts, lease owner, lease until)
    let rows = [
        ("f_queued", "DISPATCH_FIRING", "pending", 0, "NULL", "NULL"),
        (
            "f_sending",
            "DISPATCH_FIRING",
            "pending",
            1,
            "'replica-b'",
            live.as_str(),
        ),
        (
            "f_resent",
            "DISPATCH_FIRING",
            "pending",
            2,
            "'replica-a'",
            live.as_str(),
        ),
        (
            "f_cut",
            "DISPATCH_FIRING",
            "pending",
            1,
            "'replica-b'",
            ended.as_str(),
        ),
        (
            "f_back",
            "DISPATCH_FIRING",
            "pending",
            0,
            "'replica-b'",
            ended.as_str(),
        ),
        ("f_retry", "DISPATCH_FIRING", "pending", 2, "NULL", "NULL"),
        ("f_sent", "DISPATCH_FIRING", "delivered", 1, "NULL", "NULL"),
        ("f_clear", "DISPATCH_RESOLVED", "pending", 0, "NULL", "NULL"),
    ];
    for (firing, action, status, attempts, owner, until) in rows {
        delivery(&db, firing, action, status, attempts, owner, until).await;
    }
    let read = |firing: &'static str| {
        let store = db.store.installation();
        async move { store.page_pending(firing, 10.0).await.unwrap() }
    };
    assert_eq!(read("f_queued").await, pending("f_queued", None));
    assert_eq!(
        read("f_sending").await,
        pending("f_sending", Some("replica-b"))
    );
    assert_eq!(
        read("f_resent").await,
        pending("f_resent", Some("replica-a"))
    );
    assert_eq!(read("f_back").await, pending("f_back", None));
    for done in ["f_cut", "f_retry", "f_sent", "f_clear", "f_none"] {
        assert_eq!(read(done).await, PageRead::NotPending, "{done}");
    }
    db.finish().await;
}

/// The read never outlasts its budget, and is out of time rather than failed when the budget runs out:
/// with the delivery table locked by another session (`ACCESS EXCLUSIVE`) across it, the server cancels
/// the statement at the deadline and the rollback leaves its connection idle and usable; with every
/// pool connection held across it, no connection is taken. A missing relation is the database's
/// failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_page_read_runs_out_of_its_budget_and_leaves_nothing_behind() {
    let db = leased("page_budget", 2, &["m1"], clock()).await;
    delivery(&db, "f_1", "DISPATCH_FIRING", "pending", 0, "NULL", "NULL").await;

    // The delivery table locked across the budget.
    let mut locker = db.admin.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {SCHEMA}.monitor_delivery IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *locker)
    .await
    .unwrap();
    let started = Instant::now();
    let read = db
        .store
        .installation()
        .page_pending("f_1", 1.0)
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(read, PageRead::OutOfTime);
    assert!(
        took >= Duration::from_millis(950) && took < Duration::from_millis(1800),
        "took {took:?}"
    );
    assert_eq!(
        page_reads_left(&db).await,
        0,
        "nothing left on a connection"
    );
    locker.rollback().await.unwrap();
    assert_eq!(
        db.store
            .installation()
            .page_pending("f_1", 5.0)
            .await
            .unwrap(),
        pending("f_1", None)
    );

    // Every pool connection held across the budget.
    let pool = db.store.pool();
    let held = (pool.acquire().await.unwrap(), pool.acquire().await.unwrap());
    let started = Instant::now();
    let read = db
        .store
        .installation()
        .page_pending("f_1", 1.0)
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(read, PageRead::OutOfTime);
    assert!(
        took >= Duration::from_millis(950) && took < Duration::from_millis(1800),
        "took {took:?}"
    );
    drop(held);
    assert_eq!(
        db.store
            .installation()
            .page_pending("f_1", 5.0)
            .await
            .unwrap(),
        pending("f_1", None)
    );

    // A real failure.
    match struct_monitors_postgres::PgStore::open_installed(db.store.pool().clone(), "missing")
        .unwrap()
        .installation()
        .page_pending("f_1", 5.0)
        .await
    {
        Err(StoreError::Database(text)) => assert!(text.contains("42P01"), "{text}"),
        other => panic!("a missing relation is the database's failure, not {other:?}"),
    }
    db.finish().await;
}

async fn recovering(prefix: &str) -> TestDb {
    let db = leased(prefix, 3, &["m1"], due()).await;
    let document = r#"{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m","queries":[{"name":"A","signal":"traces","aggregation":"count()"}],"detect":{"kind":"anomaly","on":"A","direction":"above","sensitivity":3}}"#;
    let version = struct_ql::band_training::band_version(&Json::parse(document).unwrap());
    db.exec(&format!(
        "UPDATE {SCHEMA}.monitors SET current_state = 'firing', source_config = jsonb_build_object('condition', '{document}'::jsonb) WHERE id = 'm1'; \
         INSERT INTO {SCHEMA}.monitor_anomaly_bands (monitor_id, group_key, slot, monitor_version, center, spread, model, samples, trained_at) \
         SELECT 'm1', '', slot, '{version}', 100, 1, 'recent', 60, now() FROM generate_series(0,167) AS slot; \
         INSERT INTO {SCHEMA}.monitor_firings (id, monitor_id, state, started_at, fingerprint) \
         VALUES ('f1', 'm1', 'firing', now() - interval '10 minutes', 'fingerprint')"
    )).await;
    delivery(&db, "f1", "DISPATCH_FIRING", "pending", 0, "NULL", "NULL").await;
    db
}
/// Where the check's page wait stands, by this process's clock since the check began: when its line
/// (`handed_sends_unsent`) appeared, at most `within` seconds in.
async fn line_appears(signals: &Recorded, started: Instant, within: f64) -> Option<f64> {
    while started.elapsed().as_secs_f64() < within {
        if !signals
            .lines_starting("monitor_evaluator.handed_sends_unsent")
            .is_empty()
        {
            return Some(started.elapsed().as_secs_f64());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

const BOUND: f64 = 2.0;

/// A recovery check whose page is pending, under a healthy lease, and another session that locks the
/// delivery table (`ACCESS EXCLUSIVE`) between the check's polls and holds it past the bound. Each poll
/// runs within what is left of the bound, so the wait ends at the bound with the lock still held: the
/// line is logged then, no page read is left running or in a transaction, and the check goes on to its
/// close, which waits for the lock as any write does. Once the lock goes, the check completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_recoverys_wait_ends_at_its_bound_with_the_delivery_table_locked_between_polls() {
    let db = recovering("page_wait_lock").await;
    let host = TestClock::new(Some(BOUND));
    let bound =
        struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("metrics"));
    let locker: Mutex<Option<sqlx::Transaction<'static, sqlx::Postgres>>> = Mutex::new(None);
    let installation = db.store.installation();
    let store = Interleaved::new(&installation).before(
        "abandon_write_guard",
        Box::pin(async {
            let mut tx = db.admin.begin().await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "LOCK TABLE {SCHEMA}.monitor_delivery IN ACCESS EXCLUSIVE MODE"
            )))
            .execute(&mut *tx)
            .await
            .unwrap();
            *locker.lock().unwrap() = Some(tx);
        }),
    );
    let reader = Counts::new(false);
    let signals = Recorded::default();
    let caches = Caches::new();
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
    let claimed = claim();
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let check = runner.run(SCHEMA, &claimed, &alive, Some(150.0), None, &hand_over);
    let watch = async {
        let ended = line_appears(&signals, host.started, BOUND + 5.0).await;
        let held = locker.lock().unwrap().is_some();
        let reads_left = page_reads_left(&db).await;
        let tx = locker.lock().unwrap().take();
        if let Some(tx) = tx {
            tx.rollback().await.unwrap();
        }
        (ended, held, reads_left)
    };
    let (outcome, (ended, held, reads_left)) = tokio::join!(check, watch);
    let ended = ended.expect("the wait ended while the lock was held");
    assert!(held, "the lock was taken between the polls");
    assert!(
        (BOUND - 0.05..BOUND + 1.0).contains(&ended),
        "the wait ended {ended:.2} s in"
    );
    assert_eq!(reads_left, 0, "no page read left on a connection");
    let lines = signals.lines_starting("monitor_evaluator.handed_sends_unsent");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(" held_by=queued "), "{}", lines[0]);
    assert_eq!(outcome.unwrap().outcome, "completed");
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT count(*) FROM {SCHEMA}.monitor_delivery WHERE action = 'DISPATCH_RESOLVED'"
            )
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM {SCHEMA}.monitor_firings WHERE ended_at IS NULL")
        )
        .await,
        0
    );
    reader.assert_read();
    drop(runner);
    drop(store);
    db.finish().await;
}

/// The same check with every free pool connection taken by another task just before the check reads
/// its page, inside its write phase, and held past the bound: the read takes no connection in time, so
/// the gate ends the wait at the bound and says the page could not be read, and the check goes on to
/// its close, which waits for a connection. Once they are given back, the check completes and every
/// connection is back in the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_recoverys_gate_read_ends_at_the_bound_when_no_pool_connection_frees() {
    let db = recovering("page_wait_pool").await;
    let host = TestClock::new(Some(BOUND));
    let bound =
        struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("metrics"));
    let pool = db.store.pool().clone();
    let held: Mutex<Vec<sqlx::pool::PoolConnection<sqlx::Postgres>>> = Mutex::new(Vec::new());
    let installation = db.store.installation();
    let store = Interleaved::new(&installation).before(
        "page_pending",
        Box::pin(async {
            // The write guard holds one; take every other one, including one still on its way back
            // to the pool, until none comes within 200 ms.
            let mut taken = Vec::new();
            while let Ok(conn) =
                tokio::time::timeout(Duration::from_millis(200), pool.acquire()).await
            {
                taken.push(conn.unwrap());
            }
            *held.lock().unwrap() = taken;
        }),
    );
    let reader = Counts::new(false);
    let signals = Recorded::default();
    let caches = Caches::new();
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
    let claimed = claim();
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let check = runner.run(SCHEMA, &claimed, &alive, Some(150.0), None, &hand_over);
    let watch = async {
        let ended = line_appears(&signals, host.started, BOUND + 5.0).await;
        let taken = held.lock().unwrap().len();
        held.lock().unwrap().clear();
        (ended, taken)
    };
    let (outcome, (ended, taken)) = tokio::join!(check, watch);
    let ended = ended.expect("the wait ended while the connections were held");
    assert!(taken > 0, "the pool's connections were taken");
    assert!(
        (BOUND - 0.05..BOUND + 1.0).contains(&ended),
        "the wait ended {ended:.2} s in"
    );
    let lines = signals.lines_starting("monitor_evaluator.handed_sends_unsent");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(" page=unknown held_by=unread "),
        "{}",
        lines[0]
    );
    assert_eq!(outcome.unwrap().outcome, "completed");
    let mut back = false;
    for _ in 0..100 {
        if pool.size() == u32::try_from(pool.num_idle()).unwrap() {
            back = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(back, "every connection back in the pool");
    assert_eq!(page_reads_left(&db).await, 0);
    reader.assert_read();
    drop(runner);
    drop(store);
    db.finish().await;
}
