//! Exercise the PostgreSQL failure classes used in encoding errors and
//! `monitor.outcome_cursor_unavailable`. Check the SQLAlchemy and psycopg class names returned by
//! `driver_error_class`.
//!
//! | Failure | Expected class |
//! |---|---|
//! | a missing relation (42P01) | `ProgrammingError` |
//! | a lock timeout (55P03), a statement timeout (57014), a deadlock (40P01) | `OperationalError` |
//! | a connection the server dropped, or the client closed | `OperationalError` |
//! | no pool connection in time | `TimeoutError` |
mod support;

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::Row;
use struct_monitors::store::{Fence, MonitorStore, Owed, StoreError};
use struct_monitors_postgres::PgStore;
use support::*;

/// Another session's transaction holding the encoding-version table, so the store's read waits.
async fn hold_the_version_table(db: &TestDb) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = db.admin.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {SCHEMA}.observation_encoding_versions IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx
}

async fn blocked_store_session(db: &TestDb, pattern: &str) -> i32 {
    for _ in 0..400 {
        let pid = sqlx::query(
            "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
             AND application_name = 'monitor-store' AND wait_event_type = 'Lock' AND query LIKE $1 LIMIT 1",
        )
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
    panic!("the store's read never waited on the lock");
}

fn class_of(store: &PgStore, error: &StoreError) -> String {
    store.installation().driver_error_class(error)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_missing_relation_is_a_programming_error() {
    let db = TestDb::create("err_relation", 3).await;
    db.exec(&format!(
        "ALTER TABLE {SCHEMA}.observation_encodings RENAME TO observation_encodings_gone"
    ))
    .await;
    let error = db.store.installation().encodings().await.unwrap_err();
    assert_eq!(class_of(&db.store, &error), "ProgrammingError", "{error:?}");
    assert!(format!("{error:?}").contains("42P01"), "{error:?}");
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_lock_or_statement_timeout_is_an_operational_error() {
    for (setting, sqlstate) in [("lock_timeout", "55P03"), ("statement_timeout", "57014")] {
        let db = TestDb::create_with(&format!("err_{setting}"), 3, &[(setting, "300ms")]).await;
        let holder = hold_the_version_table(&db).await;
        let error = db
            .store
            .installation()
            .encoding_version()
            .await
            .unwrap_err();
        assert_eq!(class_of(&db.store, &error), "OperationalError", "{error:?}");
        assert!(format!("{error:?}").contains(sqlstate), "{error:?}");
        holder.rollback().await.unwrap();
        db.finish().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_connection_the_server_drops_is_an_operational_error() {
    let db = TestDb::create("err_dropped", 3).await;
    let holder = hold_the_version_table(&db).await;
    let store = db.store.installation();
    let read = tokio::spawn(async move { store.encoding_version().await });
    let pid = blocked_store_session(&db, "%observation_encoding_versions%").await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&db.admin)
        .await
        .unwrap();
    let error = read.await.unwrap().unwrap_err();
    assert_eq!(class_of(&db.store, &error), "OperationalError", "{error:?}");
    holder.rollback().await.unwrap();
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_deadlock_is_an_operational_error() {
    let db = TestDb::create("err_deadlock", 3).await;
    let token = "aaaaaaaa-0000-4000-8000-000000000001";
    db.exec(&format!(
        "INSERT INTO {SCHEMA}.monitors (id, name, source_type, source_config, evaluation_window_seconds, \
         cadence_seconds, threshold, next_eval_at, lease_owner, lease_token, lease_until) VALUES \
         ('m1', 'one', 'condition', '{{}}', 300, 300, '{{}}', now(), 'replica-a', '{token}', \
         now() + interval '1 hour'); \
         INSERT INTO {SCHEMA}.monitor_firings (id, monitor_id, state, started_at, fingerprint) \
         VALUES ('f1', 'm1', 'firing', now(), 'f')"
    ))
    .await;
    // Another session holds the firing; the store's writer locks the monitor (its fence), then waits
    // for the firing; the other session then asks for the monitor. It waits longer before looking
    // for a deadlock, so the writer, which waited first, finds it and is the one rolled back.
    let mut other = db.admin.begin().await.unwrap();
    for statement in [
        "SET LOCAL deadlock_timeout = '30s'".to_string(),
        format!("SELECT 1 FROM {SCHEMA}.monitor_firings WHERE id = 'f1' FOR UPDATE"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut *other)
            .await
            .unwrap();
    }
    let store = db.store.installation();
    let writer = tokio::spawn(async move {
        let fence = Fence {
            monitor_id: "m1".into(),
            token: token.into(),
            pipeline: "evaluator".into(),
        };
        store
            .close_firing_only(
                &fence,
                "f1",
                "resolved",
                t("2026-10-30T12:00:00Z"),
                None,
                &Owed::Nothing,
            )
            .await
    });
    blocked_store_session(&db, "UPDATE%monitor_firings%").await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT 1 FROM {SCHEMA}.monitors WHERE id = 'm1' FOR UPDATE"
    )))
    .execute(&mut *other)
    .await
    .unwrap();
    let error = writer.await.unwrap().unwrap_err();
    assert_eq!(class_of(&db.store, &error), "OperationalError", "{error:?}");
    assert!(format!("{error:?}").contains("40P01"), "{error:?}");
    other.rollback().await.unwrap();
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn no_pool_connection_in_time_is_a_timeout_error() {
    let db = TestDb::create("err_pool", 2).await;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_millis(500))
        .connect_with(db.store.pool().connect_options().as_ref().clone())
        .await
        .unwrap();
    let store = PgStore::open_installed(pool.clone(), SCHEMA).unwrap();
    let held = (pool.acquire().await.unwrap(), pool.acquire().await.unwrap());
    let error = store.installation().encoding_version().await.unwrap_err();
    assert_eq!(class_of(&store, &error), "TimeoutError", "{error:?}");
    drop(held);
    db.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs PostgreSQL: see README.md"]
async fn a_connection_the_client_closed_is_an_operational_error() {
    let db = TestDb::create("err_closed", 2).await;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(db.store.pool().connect_options().as_ref().clone())
        .await
        .unwrap();
    let store = PgStore::open_installed(pool.clone(), SCHEMA).unwrap();
    pool.close().await;
    let error = store.installation().encoding_version().await.unwrap_err();
    assert_eq!(class_of(&store, &error), "OperationalError", "{error:?}");
    db.finish().await;
}
