//! The SLO store against PostgreSQL itself. Every test is `#[ignore]`d, like tests/postgres.rs: they
//! need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through `STRUCT_STORE_TEST_URL` when it
//! names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! What only a database can show: the SLOs guard that keeps two adds from both taking the last
//! place, the name constraint, the write lock that refuses a second change at once, the turns that
//! leave a connection for the writes, and a write that commits only while its lock is held.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;
use struct_api::store::slos::{SloChange, SloRecord, SloStore, SloStoreError};
use struct_store::{migrate, MigrateOptions, PgSloStore, Schema, SloTurns};

use postgres::TestDb;

const SCHEMA: &str = "slo_tests";
const OTHER: &str = "slo_tests_other";

async fn migrated(db: &TestDb, schema: &str) -> Schema {
    let schema = Schema::new(schema).unwrap();
    migrate(&db.admin, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    schema
}

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
}

fn slo(id: &str, name: &str, service: &str) -> SloRecord {
    SloRecord {
        id: id.into(),
        name: name.into(),
        service: service.into(),
        filter: None,
        indicator: "availability".into(),
        latency_threshold_ms: None,
        target_thousandths: 99_900,
        window_days: 30,
        enabled: true,
        fast_monitor_id: None,
        slow_monitor_id: None,
        created_by: Some("key-1".into()),
        updated_by: Some("key-1".into()),
        created_at: at(0),
        updated_at: at(0),
    }
}

fn busy<T>(result: Result<T, SloStoreError>) -> bool {
    matches!(result, Err(SloStoreError::Busy))
}

/// Wait until `count` sessions of this database wait for an advisory lock, 10 seconds at most.
async fn until_waiting(db: &TestDb, count: i64) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock' AND wait_event = 'advisory'",
        )
        .fetch_one(&db.admin)
        .await
        .unwrap()
        .get(0);
        if waiting >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("fewer than {count} sessions waited for an advisory lock within 10 seconds");
}

/// The backend that holds the one advisory lock taken in this database.
async fn lock_holder(db: &TestDb) -> i32 {
    sqlx::query(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(&db.admin)
    .await
    .unwrap()
    .get(0)
}

fn store(pool: &PgPool, schema: &Schema, turns: &SloTurns) -> PgSloStore {
    PgSloStore::new(pool.clone(), schema.clone(), turns.clone())
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn an_slo_is_added_read_listed_changed_and_removed() {
    let db = TestDb::create("slos_round_trip").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(4).await;
    let slos = store(&pool, &schema, &SloTurns::for_pool(&pool));

    let mut latency = slo("s1", "checkout latency", "checkout");
    latency.indicator = "latency".into();
    latency.latency_threshold_ms = Some(250);
    latency.filter = Some("http.route = '/pay'".into());
    latency.target_thousandths = 99_999;
    latency.window_days = 7;
    assert_eq!(slos.add(latency.clone(), 10).await.unwrap(), latency);
    let upper = slo("s2", "Zeta", "api");
    slos.add(upper.clone(), 10).await.unwrap();
    let lower = slo("s3", "alpha", "api");
    slos.add(lower.clone(), 10).await.unwrap();

    assert_eq!(slos.slo("s1").await.unwrap(), Some(latency.clone()));
    assert_eq!(slos.slo("none").await.unwrap(), None);
    let names: Vec<String> = slos
        .slos(None)
        .await
        .unwrap()
        .into_iter()
        .map(|slo| slo.name)
        .collect();
    assert_eq!(names, ["Zeta", "alpha", "checkout latency"]);
    assert_eq!(
        slos.slos(Some("api")).await.unwrap(),
        vec![upper, lower.clone()]
    );
    let target: String = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT target_percent::text FROM {SCHEMA}.slos WHERE id = 's1'"
    )))
    .fetch_one(&db.admin)
    .await
    .unwrap()
    .get(0);
    assert_eq!(target, "99.999");

    let change = SloChange {
        name: Some("checkout p99".into()),
        filter: Some(None),
        latency_threshold_ms: Some(Some(400)),
        target_thousandths: Some(99_500),
        enabled: Some(false),
        fast_monitor_id: Some(Some("m-fast".into())),
        updated_by: Some(Some("key-2".into())),
        ..SloChange::default()
    };
    let changed = slos.change("s1", &change, at(60)).await.unwrap().unwrap();
    let expected = SloRecord {
        name: "checkout p99".into(),
        filter: None,
        latency_threshold_ms: Some(400),
        target_thousandths: 99_500,
        enabled: false,
        fast_monitor_id: Some("m-fast".into()),
        updated_by: Some("key-2".into()),
        updated_at: at(60),
        ..latency
    };
    assert_eq!(changed, expected);
    assert_eq!(slos.slo("s1").await.unwrap(), Some(expected.clone()));
    assert_eq!(
        slos.change("s1", &SloChange::default(), at(120))
            .await
            .unwrap(),
        Some(expected)
    );
    assert_eq!(slos.change("none", &change, at(60)).await.unwrap(), None);

    assert!(slos.remove("s3").await.unwrap());
    assert!(!slos.remove("s3").await.unwrap());
    assert_eq!(slos.slo("s3").await.unwrap(), None);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_taken_name_is_refused_on_add_and_on_change() {
    let db = TestDb::create("slos_names").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(4).await;
    let slos = store(&pool, &schema, &SloTurns::for_pool(&pool));
    slos.add(slo("s1", "checkout", "checkout"), 10)
        .await
        .unwrap();
    slos.add(slo("s2", "search", "search"), 10).await.unwrap();

    assert_eq!(
        slos.add(slo("s3", "checkout", "api"), 10).await,
        Err(SloStoreError::NameTaken)
    );
    let rename = SloChange {
        name: Some("checkout".into()),
        ..SloChange::default()
    };
    assert_eq!(
        slos.change("s2", &rename, at(1)).await,
        Err(SloStoreError::NameTaken)
    );
    assert_eq!(slos.slo("s2").await.unwrap().unwrap().name, "search");
    assert_eq!(slos.slos(None).await.unwrap().len(), 2);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn adds_at_once_never_take_more_places_than_the_limit() {
    let db = TestDb::create("slos_limit").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(12).await;
    let slos = Arc::new(store(&pool, &schema, &SloTurns::for_pool(&pool)));
    slos.add(slo("s0", "first", "api"), 3).await.unwrap();

    let adds: Vec<_> = (1..=8)
        .map(|n| {
            let slos = slos.clone();
            tokio::spawn(async move {
                slos.add(slo(&format!("s{n}"), &format!("slo {n}"), "api"), 3)
                    .await
            })
        })
        .collect();
    let (mut added, mut refused) = (0, 0);
    for add in adds {
        match add.await.unwrap() {
            Ok(_) => added += 1,
            Err(SloStoreError::LimitReached) => refused += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!((added, refused), (2, 6));
    assert_eq!(slos.slos(None).await.unwrap().len(), 3);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn adds_wait_for_the_slos_guard_another_copy_holds_and_one_takes_the_last_place() {
    let db = TestDb::create("slos_guard").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(4).await;
    let slos = Arc::new(store(&pool, &schema, &SloTurns::for_pool(&pool)));
    slos.add(slo("s0", "first", "api"), 2).await.unwrap();

    let mut guard = db.admin.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("slos:{SCHEMA}"))
        .execute(&mut *guard)
        .await
        .unwrap();
    let adds: Vec<_> = ["s1", "s2"]
        .into_iter()
        .map(|id| {
            let slos = slos.clone();
            tokio::spawn(async move { slos.add(slo(id, id, "api"), 2).await })
        })
        .collect();
    until_waiting(&db, 2).await;
    assert!(adds.iter().all(|add| !add.is_finished()));
    assert_eq!(slos.slos(None).await.unwrap().len(), 1);
    guard.commit().await.unwrap();

    let mut answers = Vec::new();
    for add in adds {
        answers.push(add.await.unwrap().map(|slo| slo.id));
    }
    answers.sort_by_key(|answer| answer.is_err());
    assert!(answers[0].is_ok());
    assert_eq!(answers[1], Err(SloStoreError::LimitReached));
    assert_eq!(slos.slos(None).await.unwrap().len(), 2);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_second_change_of_an_slo_is_refused_at_once_until_the_first_lets_go() {
    let db = TestDb::create("slos_lock").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(4).await;
    let turns = SloTurns::for_pool(&pool);
    let slos = store(&pool, &schema, &turns);
    let elsewhere = store(&pool, &schema, &turns);

    let held = slos.write_lock("s1").await.unwrap();
    assert!(held.holds().await);
    assert!(busy(elsewhere.write_lock("s1").await));
    let other = elsewhere.write_lock("s2").await.unwrap();
    other.release().await;
    held.release().await;
    elsewhere.write_lock("s1").await.unwrap().release().await;
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn locks_leave_a_connection_for_the_writes_on_every_schema_of_a_pool() {
    let db = TestDb::create("slos_turns").await;
    let schema = migrated(&db, SCHEMA).await;
    let other = migrated(&db, OTHER).await;

    let one = db.runner_pool(1).await;
    assert!(busy(
        store(&one, &schema, &SloTurns::for_pool(&one))
            .write_lock("s1")
            .await
    ));
    one.close().await;

    let two = db.runner_pool(2).await;
    let turns = SloTurns::for_pool(&two);
    let (here, there) = (store(&two, &schema, &turns), store(&two, &other, &turns));
    let held = here.write_lock("s1").await.unwrap();
    assert!(busy(there.write_lock("s9").await));
    let added = held
        .under(here.add(slo("s1", "checkout", "checkout"), 10))
        .await
        .unwrap();
    assert_eq!(added.id, "s1");
    held.release().await;
    there.write_lock("s9").await.unwrap().release().await;
    two.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn each_schema_keeps_its_own_slos_names_and_locks() {
    let db = TestDb::create("slos_schemas").await;
    let schema = migrated(&db, SCHEMA).await;
    let other = migrated(&db, OTHER).await;
    let pool = db.runner_pool(4).await;
    let turns = SloTurns::for_pool(&pool);
    let (here, there) = (store(&pool, &schema, &turns), store(&pool, &other, &turns));

    here.add(slo("s1", "checkout", "checkout"), 1)
        .await
        .unwrap();
    there
        .add(slo("s1", "checkout", "checkout"), 1)
        .await
        .unwrap();
    assert_eq!(
        here.add(slo("s2", "search", "search"), 1).await,
        Err(SloStoreError::LimitReached)
    );
    assert!(here.remove("s1").await.unwrap());
    assert_eq!(there.slos(None).await.unwrap().len(), 1);

    let held_here = here.write_lock("s1").await.unwrap();
    let held_there = there.write_lock("s1").await.unwrap();
    held_here.release().await;
    held_there.release().await;
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_write_under_a_lock_that_went_is_rolled_back() {
    let db = TestDb::create("slos_lock_lost").await;
    let schema = migrated(&db, SCHEMA).await;
    let pool = db.runner_pool(4).await;
    let slos = store(&pool, &schema, &SloTurns::for_pool(&pool));
    slos.add(slo("s1", "checkout", "checkout"), 10)
        .await
        .unwrap();

    let held = slos.write_lock("s1").await.unwrap();
    let renamed = SloChange {
        name: Some("checkout api".into()),
        ..SloChange::default()
    };
    held.under(slos.change("s1", &renamed, at(1)))
        .await
        .unwrap()
        .unwrap();

    let holder = lock_holder(&db).await;
    let ended: bool = sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(holder)
        .fetch_one(&db.admin)
        .await
        .unwrap()
        .get(0);
    assert!(ended);
    let again = SloChange {
        name: Some("lost".into()),
        ..SloChange::default()
    };
    assert_eq!(
        held.under(slos.change("s1", &again, at(2))).await,
        Err(SloStoreError::LockLost)
    );
    assert_eq!(
        held.under(slos.add(slo("s2", "search", "search"), 10))
            .await,
        Err(SloStoreError::LockLost)
    );
    assert!(!held.holds().await);
    assert_eq!(slos.slo("s1").await.unwrap().unwrap().name, "checkout api");
    assert_eq!(slos.slo("s2").await.unwrap(), None);
    held.release().await;
    slos.write_lock("s1").await.unwrap().release().await;
    pool.close().await;
    db.finish().await;
}
