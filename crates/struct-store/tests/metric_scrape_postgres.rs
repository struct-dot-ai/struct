//! The metric scrape endpoints' store against PostgreSQL itself. Every test is `#[ignore]`d, like
//! tests/postgres.rs: they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through
//! `STRUCT_STORE_TEST_URL` when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! What only a database can show: the lock that keeps two adds from both taking the last place,
//! the name constraint, a claim that only one of several processes wins in a minute, and a record
//! that never replaces a later one.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use struct_scrape::store::{EndpointRecord, ScrapeStore, StoreError};
use struct_store::{migrate, MigrateOptions, PgScrapeStore, Schema};

use postgres::TestDb;

const SCHEMA: &str = "scrape_tests";

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
}

fn endpoint(id: &str, name: &str) -> EndpointRecord {
    EndpointRecord {
        id: id.into(),
        name: name.into(),
        url: format!("https://{name}.example.com/metrics"),
        preset: "generic".into(),
        auth_type: "bearer".into(),
        credentials: Some("sv1.sealed".into()),
        enabled: true,
        created_by: Some("token:k1".into()),
        last_scrape_at: None,
        last_success_at: None,
        last_error: None,
        last_samples: None,
        created_at: at(0),
        updated_at: at(0),
    }
}

async fn store(db: &TestDb, connections: u32) -> PgScrapeStore {
    let schema = Schema::new(SCHEMA).unwrap();
    migrate(&db.admin, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    PgScrapeStore::new(db.runner_pool(connections).await, schema)
}

#[tokio::test]
#[ignore = "needs STRUCT_STORE_TEST_ADMIN_URL"]
async fn an_endpoint_is_stored_listed_changed_and_removed() {
    let db = TestDb::create("scrape_rows").await;
    let store = store(&db, 4).await;
    let stored = store.add(endpoint("e1", "queue"), 20).await.unwrap();
    assert_eq!(stored, endpoint("e1", "queue"));
    store.add(endpoint("e2", "billing"), 20).await.unwrap();
    assert_eq!(
        store.add(endpoint("e3", "queue"), 20).await,
        Err(StoreError::NameTaken)
    );
    let names = |found: Vec<EndpointRecord>| found.into_iter().map(|e| e.name).collect::<Vec<_>>();
    assert_eq!(
        names(store.endpoints(false).await.unwrap()),
        ["billing", "queue"]
    );

    let off = store
        .set_enabled("e2", false, at(5))
        .await
        .unwrap()
        .unwrap();
    assert!(!off.enabled);
    assert_eq!(off.updated_at, at(5));
    assert_eq!(names(store.endpoints(true).await.unwrap()), ["queue"]);
    assert_eq!(store.set_enabled("none", true, at(5)).await, Ok(None));

    assert_eq!(store.remove("e2").await, Ok(true));
    assert_eq!(store.remove("e2").await, Ok(false));
    assert_eq!(names(store.endpoints(false).await.unwrap()), ["queue"]);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs STRUCT_STORE_TEST_ADMIN_URL"]
async fn adds_at_once_never_pass_the_limit() {
    let db = TestDb::create("scrape_limit").await;
    let store = Arc::new(store(&db, 8).await);
    store.add(endpoint("e0", "first"), 3).await.unwrap();
    let adds: Vec<_> = (1..=8)
        .map(|n| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .add(endpoint(&format!("e{n}"), &format!("endpoint-{n}")), 3)
                    .await
            })
        })
        .collect();
    let mut stored = 0;
    for add in adds {
        match add.await.unwrap() {
            Ok(_) => stored += 1,
            Err(StoreError::LimitReached) => {}
            Err(other) => panic!("{other}"),
        }
    }
    assert_eq!(stored, 2, "two places were left");
    assert_eq!(store.endpoints(false).await.unwrap().len(), 3);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs STRUCT_STORE_TEST_ADMIN_URL"]
async fn one_claim_wins_a_minute_and_an_older_result_never_replaces_a_newer_one() {
    let db = TestDb::create("scrape_claims").await;
    let store = Arc::new(store(&db, 8).await);
    store.add(endpoint("e1", "queue"), 20).await.unwrap();
    let gap = TimeDelta::seconds(45);
    let claims: Vec<_> = (0..6)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.claim("e1", at(60), gap).await.unwrap() })
        })
        .collect();
    let mut won = 0;
    for claim in claims {
        won += usize::from(claim.await.unwrap());
    }
    assert_eq!(won, 1, "one process scrapes the endpoint this minute");
    assert!(
        !store.claim("e1", at(100), gap).await.unwrap(),
        "within the gap"
    );
    assert!(
        store.claim("e1", at(120), gap).await.unwrap(),
        "the next minute"
    );

    store.record("e1", at(120), None, Some(42)).await.unwrap();
    store
        .record("e1", at(60), Some("the endpoint answered HTTP 503"), None)
        .await
        .unwrap();
    let row = &store.endpoints(false).await.unwrap()[0];
    assert_eq!(row.last_scrape_at, Some(at(120)));
    assert_eq!(row.last_success_at, Some(at(120)));
    assert_eq!(
        (row.last_error.as_deref(), row.last_samples),
        (None, Some(42))
    );

    store
        .record("e1", at(180), Some("the endpoint answered HTTP 503"), None)
        .await
        .unwrap();
    let row = &store.endpoints(false).await.unwrap()[0];
    assert_eq!(row.last_scrape_at, Some(at(180)));
    assert_eq!(
        row.last_success_at,
        Some(at(120)),
        "kept from the last good scrape"
    );
    assert_eq!(
        row.last_error.as_deref(),
        Some("the endpoint answered HTTP 503")
    );

    store.set_enabled("e1", false, at(190)).await.unwrap();
    assert!(
        !store.claim("e1", at(300), gap).await.unwrap(),
        "a disabled endpoint is not scraped"
    );
    db.finish().await;
}
