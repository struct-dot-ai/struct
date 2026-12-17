//! The synthetic monitor store over PostgreSQL ([`PgSyntheticStore`]), on a migrated schema,
//! reached through PgBouncer in transaction mode when `STRUCT_STORE_TEST_URL` names one: a run is
//! claimed by one of many claimers, recorded behind a fence on the last run, and counted in a row;
//! adds stop at the limit and names are unique. Every test is `#[ignore]`d: it needs
//! `STRUCT_STORE_TEST_ADMIN_URL` (README.md, "Tests that need PostgreSQL"). Each test makes a
//! database of its own and drops it when it passes.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;

use struct_api::synthetic::store::{
    Expected, RunRecord, SyntheticChange, SyntheticRecord, SyntheticStore, SyntheticStoreError,
};
use struct_store::{connect_options, migrate, MigrateOptions, PgSyntheticStore, Schema};

const SCHEMA: &str = "struct_installation";

fn admin_url() -> String {
    std::env::var("STRUCT_STORE_TEST_ADMIN_URL").unwrap_or_else(|_| {
        panic!(
            "STRUCT_STORE_TEST_ADMIN_URL is not set: start a database with scripts/test-postgres.sh \
             (README.md, \"Tests that need PostgreSQL\")"
        )
    })
}

fn store_url() -> String {
    std::env::var("STRUCT_STORE_TEST_URL").unwrap_or_else(|_| admin_url())
}

struct TestDb {
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> TestDb {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let name = format!("synthetic_{stamp}");
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        migrate(
            &admin,
            &Schema::new(SCHEMA).unwrap(),
            &MigrateOptions::default(),
        )
        .await
        .unwrap();
        admin.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&store_url()).unwrap().database(&name))
            .await
            .unwrap();
        TestDb { name, pool }
    }

    fn store(&self) -> PgSyntheticStore {
        PgSyntheticStore::new(self.pool.clone(), Schema::new(SCHEMA).unwrap())
    }

    async fn finish(self) {
        self.pool.close().await;
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
    }
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

fn record(id: &str, name: &str) -> SyntheticRecord {
    let now = Utc::now();
    SyntheticRecord {
        id: id.to_owned(),
        name: name.to_owned(),
        url: "https://api.example.com/health".to_owned(),
        method: "GET".to_owned(),
        headers: Some("sealed-envelope".to_owned()),
        interval_seconds: 60,
        timeout_seconds: 10,
        assertions: json!({"statuses": ["2xx"], "max_duration_ms": null, "body_contains": null}),
        locations: vec!["self-hosted".to_owned()],
        enabled: true,
        alert_monitor_id: None,
        created_by: Some("admin".to_owned()),
        next_run_at: None,
        consecutive_failures: 0,
        last_run_at: None,
        last_success_at: None,
        last_status_code: None,
        last_duration_ms: None,
        last_error: None,
        created_at: now,
        updated_at: now,
    }
}

fn run(at_text: &str, passed: bool, next: &str) -> RunRecord {
    RunRecord {
        at: at(at_text),
        next_run_at: at(next),
        passed,
        error: (!passed).then(|| "status: the endpoint answered HTTP 503".to_owned()),
        status_code: Some(if passed { 200 } else { 503 }),
        duration_ms: Some(42),
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: STRUCT_STORE_TEST_ADMIN_URL"]
async fn a_synthetic_monitor_is_stored_changed_and_removed() {
    let db = TestDb::create().await;
    let store = db.store();
    let added = store.add(record("a", "checkout"), 50).await.unwrap();
    assert_eq!(added.locations, vec!["self-hosted"]);
    assert_eq!(added.headers.as_deref(), Some("sealed-envelope"));
    assert_eq!(store.get("a").await.unwrap(), Some(added.clone()));
    assert_eq!(
        store.add(record("b", "checkout"), 50).await,
        Err(SyntheticStoreError::NameTaken)
    );
    store.add(record("b", "billing"), 50).await.unwrap();
    let names: Vec<String> = store
        .list(false)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, vec!["billing", "checkout"]);

    let change = SyntheticChange {
        name: Some("checkout-api".to_owned()),
        headers: Some(None),
        interval_seconds: Some(300),
        enabled: Some(false),
        alert_monitor_id: Some(Some("rule-1".to_owned())),
        ..SyntheticChange::default()
    };
    let changed = store
        .change("a", &change, Some(&Expected::of(&added)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.name, "checkout-api");
    assert_eq!(changed.headers, None);
    assert_eq!(changed.interval_seconds, 300);
    assert!(!changed.enabled);
    assert_eq!(changed.alert_monitor_id.as_deref(), Some("rule-1"));
    assert_eq!(changed.url, added.url);
    assert_eq!(store.list(true).await.unwrap().len(), 1);
    // A change checked against a definition no longer stored writes nothing.
    let stale = SyntheticChange {
        url: Some("https://other.example.com/".to_owned()),
        ..SyntheticChange::default()
    };
    assert_eq!(
        store.change("a", &stale, Some(&Expected::of(&added))).await,
        Ok(None)
    );
    assert_eq!(store.get("a").await.unwrap().unwrap().url, added.url);
    let taken = SyntheticChange {
        name: Some("billing".to_owned()),
        ..SyntheticChange::default()
    };
    assert_eq!(
        store.change("a", &taken, None).await,
        Err(SyntheticStoreError::NameTaken)
    );
    assert_eq!(
        store
            .change(
                "a",
                &SyntheticChange::default(),
                Some(&Expected::of(&changed))
            )
            .await,
        Ok(Some(changed.clone()))
    );

    assert!(store.remove("a").await.unwrap());
    assert!(!store.remove("a").await.unwrap());
    assert_eq!(store.change("a", &change, None).await, Ok(None));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: STRUCT_STORE_TEST_ADMIN_URL"]
async fn adds_at_once_stop_at_the_limit() {
    let db = TestDb::create().await;
    let store = db.store();
    let adds = (0..12).map(|i| {
        let store = store.clone();
        async move {
            store
                .add(record(&format!("m{i}"), &format!("check {i}")), 5)
                .await
        }
    });
    let results = futures_util::future::join_all(adds).await;
    let added = results.iter().filter(|r| r.is_ok()).count();
    let refused = results
        .iter()
        .filter(|r| **r == Err(SyntheticStoreError::LimitReached))
        .count();
    assert_eq!((added, refused), (5, 7), "{results:?}");
    assert_eq!(store.list(false).await.unwrap().len(), 5);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: STRUCT_STORE_TEST_ADMIN_URL"]
async fn a_due_run_is_claimed_once_and_recorded_behind_its_fence() {
    let db = TestDb::create().await;
    let store = db.store();
    store.add(record("a", "checkout"), 50).await.unwrap();
    let mut off = record("b", "off");
    off.enabled = false;
    store.add(off, 50).await.unwrap();
    let tick = at("2026-12-03T00:00:00Z");
    let due: Vec<String> = store
        .due(tick)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(due, vec!["a"]);

    // Eight claimers at once: one takes it.
    let until = at("2026-12-03T00:00:55Z");
    let claims = (0..8).map(|_| {
        let store = store.clone();
        async move { store.claim("a", tick, until).await.unwrap() }
    });
    let claimed: Vec<_> = futures_util::future::join_all(claims)
        .await
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].next_run_at, Some(until));
    assert!(store.due(tick).await.unwrap().is_empty());
    assert_eq!(store.claim("b", tick, until).await.unwrap(), None);

    // Failures in a row are counted in the row; a pass sets them back to 0.
    let failed = run("2026-12-03T00:00:01Z", false, "2026-12-03T00:00:55Z");
    assert_eq!(store.record_run("a", &failed).await.unwrap(), Some(1));
    let failed = run("2026-12-03T00:01:01Z", false, "2026-12-03T00:01:55Z");
    assert_eq!(store.record_run("a", &failed).await.unwrap(), Some(2));
    // An older run, recorded late, changes nothing.
    let older = run("2026-12-03T00:00:30Z", true, "2026-12-03T00:09:00Z");
    assert_eq!(store.record_run("a", &older).await.unwrap(), None);
    let row = store.get("a").await.unwrap().unwrap();
    assert_eq!(row.consecutive_failures, 2);
    assert_eq!(row.last_status_code, Some(503));
    assert_eq!(row.last_success_at, None);
    assert_eq!(row.next_run_at, Some(at("2026-12-03T00:01:55Z")));
    let passed = run("2026-12-03T00:02:01Z", true, "2026-12-03T00:02:55Z");
    assert_eq!(store.record_run("a", &passed).await.unwrap(), Some(0));
    let row = store.get("a").await.unwrap().unwrap();
    assert_eq!(row.last_success_at, Some(at("2026-12-03T00:02:01Z")));
    assert_eq!(row.last_error, None);
    assert_eq!(row.last_duration_ms, Some(42));
    assert_eq!(store.record_run("gone", &passed).await.unwrap(), None);
    db.finish().await;
}
