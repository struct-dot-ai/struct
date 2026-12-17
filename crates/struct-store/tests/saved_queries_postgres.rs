//! Explore's saved-query store against PostgreSQL itself. Every test is `#[ignore]`d, like
//! tests/postgres.rs: they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through
//! `STRUCT_STORE_TEST_URL` when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! One scenario runs against `struct-api`'s in-memory store and against `PgSavedQueryStore`, and the
//! two must answer alike, call for call. The rest are what only a database can show: saves racing
//! for the last place, and the rule of a delete held by the statement itself.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use struct_api::store::saved_queries::{
    Added, MemorySavedQueries, SavedQueryChange, SavedQueryRecord, SavedQueryStore,
};
use struct_store::saved_queries::PgSavedQueryStore;
use struct_store::{connect_options, migrate, MigrateOptions, Schema};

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

fn schema() -> Schema {
    Schema::new("struct").unwrap()
}

struct TestDb {
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create(prefix: &str) -> TestDb {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let name = format!("{prefix}_{stamp}");
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&store_url()).unwrap().database(&name))
            .await
            .unwrap();
        migrate(&pool, &schema(), &MigrateOptions::default())
            .await
            .unwrap();
        TestDb { name, pool }
    }

    fn store(&self) -> PgSavedQueryStore {
        PgSavedQueryStore::new(self.pool.clone(), schema())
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

/// A time the scenario names, whole seconds so both stores keep it exactly.
fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
}

fn query(id: &str, owner: &str, signal: &str, name: &str, visibility: &str) -> SavedQueryRecord {
    SavedQueryRecord {
        id: id.into(),
        owner_user_id: owner.into(),
        signal: signal.into(),
        name: name.into(),
        visibility: visibility.into(),
        // Key order and spelling as the writer sent them; JSONB would change both.
        document_text: format!(
            r#"{{"version":"struct-condition/1","kind":"query","result":"raw","queries":[{{"name":"{id}","signal":"{signal}","limit":1.50}}]}}"#
        ),
        created_at: at(0),
        updated_at: at(0),
    }
}

/// Every call of the scenario, with what it answered.
async fn scenario(store: &dyn SavedQueryStore) -> Vec<String> {
    let mut seen = Vec::new();
    fn note<T: Debug>(seen: &mut Vec<String>, call: &str, answer: T) {
        seen.push(format!("{call}: {answer:?}"));
    }
    for (id, owner, signal, name, visibility) in [
        ("q1", "user-sam", "logs", "b sam private", "private"),
        ("q2", "user-sam", "logs", "c sam team", "team"),
        ("q3", "user-riley", "logs", "a riley team", "team"),
        ("q4", "user-riley", "logs", "d riley private", "private"),
        ("q5", "user-sam", "traces", "a sam traces", "team"),
        ("q6", "user-sam", "logs", "b sam private", "private"),
    ] {
        note(
            &mut seen,
            "add",
            store
                .add(query(id, owner, signal, name, visibility), 10)
                .await,
        );
    }
    note(
        &mut seen,
        "full",
        store
            .add(query("q7", "user-sam", "logs", "x", "team"), 6)
            .await,
    );
    note(
        &mut seen,
        "sam logs",
        store.visible("user-sam", "logs").await,
    );
    note(
        &mut seen,
        "riley logs",
        store.visible("user-riley", "logs").await,
    );
    note(
        &mut seen,
        "riley traces",
        store.visible("user-riley", "traces").await,
    );
    note(&mut seen, "get", store.get("q4").await);
    note(&mut seen, "get missing", store.get("missing").await);

    let rename = SavedQueryChange {
        name: Some("e renamed".into()),
        ..SavedQueryChange::default()
    };
    note(
        &mut seen,
        "change not the owner",
        store.change("q2", "user-riley", &rename, at(5)).await,
    );
    note(
        &mut seen,
        "change missing",
        store.change("missing", "user-sam", &rename, at(5)).await,
    );
    note(
        &mut seen,
        "rename",
        store.change("q2", "user-sam", &rename, at(5)).await,
    );
    let everything = SavedQueryChange {
        name: Some("f moved".into()),
        visibility: Some("private".into()),
        document: Some((
            r#"{"kind":"query","queries":[{"signal":"metrics","name":"m"}]}"#.into(),
            "metrics".into(),
        )),
    };
    note(
        &mut seen,
        "move",
        store.change("q1", "user-sam", &everything, at(9)).await,
    );

    note(
        &mut seen,
        "member deletes a team query",
        store.remove("q3", "user-sam", false).await,
    );
    note(
        &mut seen,
        "admin deletes a private one",
        store.remove("q4", "user-sam", true).await,
    );
    note(
        &mut seen,
        "admin deletes a team one",
        store.remove("q3", "user-sam", true).await,
    );
    note(
        &mut seen,
        "owner deletes",
        store.remove("q4", "user-riley", false).await,
    );
    note(
        &mut seen,
        "again",
        store.remove("q4", "user-riley", false).await,
    );
    note(
        &mut seen,
        "sam logs after",
        store.visible("user-sam", "logs").await,
    );
    note(
        &mut seen,
        "sam metrics after",
        store.visible("user-sam", "metrics").await,
    );
    seen
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgresql_answers_every_call_as_the_memory_store_does() {
    let db = TestDb::create("saved_queries_same").await;
    let memory = scenario(&MemorySavedQueries::new()).await;
    let postgres = scenario(&db.store()).await;
    for (left, right) in memory.iter().zip(&postgres) {
        assert_eq!(left, right);
    }
    assert_eq!(memory.len(), postgres.len());
    // The scenario covers what it says: the list kept to the reader, the move and the refusals.
    assert!(memory.iter().any(|line| line.starts_with("full: Ok(Full)")));
    assert!(memory
        .iter()
        .any(|line| line.contains("signal: \"metrics\"")));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn of_eight_saves_at_once_into_the_last_place_one_is_stored() {
    let db = TestDb::create("saved_queries_race").await;
    let store = Arc::new(db.store());
    for i in 0..4 {
        let added = store
            .add(
                query(&format!("kept{i}"), "user-sam", "logs", "kept", "team"),
                5,
            )
            .await
            .unwrap();
        assert!(matches!(added, Added::Stored(_)));
    }
    let saves = (0..8).map(|i| {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .add(
                    query(&format!("race{i}"), "user-riley", "logs", "race", "team"),
                    5,
                )
                .await
                .unwrap()
        })
    });
    let mut stored = 0;
    for save in saves {
        if matches!(save.await.unwrap(), Added::Stored(_)) {
            stored += 1;
        }
    }
    assert_eq!(stored, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM struct.explore_saved_queries")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 5);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_document_is_kept_as_written_and_the_table_refuses_unknown_tabs() {
    let db = TestDb::create("saved_queries_text").await;
    let store = db.store();
    let written = query("q1", "user-sam", "logs", "kept", "private");
    store.add(written.clone(), 10).await.unwrap();
    let read = store.get("q1").await.unwrap().unwrap();
    assert_eq!(read.document_text, written.document_text);
    assert!(read.document_text.contains(r#""limit":1.50"#));
    let refused = store
        .add(query("q2", "user-sam", "spans", "x", "private"), 10)
        .await;
    assert!(refused
        .unwrap_err()
        .0
        .contains("ck_explore_saved_queries_signal"));
    let refused = store
        .add(query("q3", "user-sam", "logs", "x", "everyone"), 10)
        .await;
    assert!(refused
        .unwrap_err()
        .0
        .contains("ck_explore_saved_queries_visibility"));
    db.finish().await;
}
