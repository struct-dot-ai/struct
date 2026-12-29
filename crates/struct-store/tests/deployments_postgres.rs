//! The deployment store against PostgreSQL itself. Every test is `#[ignore]`d, like
//! tests/postgres.rs: they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through
//! `STRUCT_STORE_TEST_URL` when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! One scenario runs against `struct-api`'s in-memory store and against `PgDeploymentStore`, and
//! each must answer what is written down here. The rest are what only a database can show: calls
//! racing with one key, and what the table itself refuses.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::PgPool;
use struct_api::store::deployments::{
    DeploymentQuery, DeploymentRecord, DeploymentStore, MemoryDeployments, CUSTOM, SUCCESS,
};
use struct_ql::contract::DeploymentRef;
use struct_store::{migrate, MigrateOptions, PgDeploymentStore, Schema};

use postgres::TestDb;

fn schema() -> Schema {
    Schema::new("struct").unwrap()
}

/// The store on a migrated database of the test's own, and its pool.
async fn store(db: &TestDb) -> (PgDeploymentStore, PgPool) {
    let pool = db.runner_pool(10).await;
    migrate(&pool, &schema(), &MigrateOptions::default())
        .await
        .unwrap();
    (PgDeploymentStore::new(pool.clone(), schema()), pool)
}

/// A minute of the scenario, to the microsecond PostgreSQL keeps.
fn at(minute: i64) -> DateTime<Utc> {
    Utc.timestamp_micros(1_800_000_000_123_456 + minute * 60_000_000)
        .unwrap()
}

/// A successful deployment of `repository` to `environment`, recorded a minute after it happened.
fn deployed(
    id: &str,
    repository: &str,
    environment: &str,
    sha: &str,
    minute: i64,
) -> DeploymentRecord {
    let (owner, name) = repository.split_once('/').unwrap();
    DeploymentRecord {
        id: id.into(),
        source: CUSTOM.into(),
        external_id: format!("key-{id}"),
        repository_owner: owner.into(),
        repository_name: name.into(),
        environment: environment.into(),
        sha: sha.into(),
        previous_sha: None,
        status: SUCCESS.into(),
        deployed_at: at(minute),
        created_at: at(minute + 1),
    }
}

async fn ids(store: &dyn DeploymentStore, query: DeploymentQuery) -> Vec<String> {
    let found = store.list(&query).await.unwrap();
    found.into_iter().map(|row| row.id).collect()
}

async fn scenario(store: &dyn DeploymentStore) {
    // Recorded out of order: `late` happened before `b`, and `f` failed.
    let first = deployed("a", "Acme/Checkout", "production", "aaaaaaa", 0);
    assert_eq!(store.record(first.clone()).await.unwrap(), first);
    for (record, replaced) in [
        // Another spelling of the repository is the same one; it is kept as sent.
        (
            deployed("b", "acme/checkout", "production", "BBBBBBB", 20),
            Some("aaaaaaa"),
        ),
        (
            DeploymentRecord {
                status: "failure".into(),
                ..deployed("f", "acme/checkout", "production", "fffffff", 30)
            },
            Some("BBBBBBB"),
        ),
        // A deployment replaces the last successful one, not the failed one after it.
        (
            deployed("c", "acme/checkout", "production", "ccccccc", 40),
            Some("BBBBBBB"),
        ),
        (
            deployed("late", "acme/checkout", "production", "1111111", 10),
            Some("aaaaaaa"),
        ),
        // The one of the very same time is not before it.
        (
            deployed("same", "acme/checkout", "production", "2222222", 40),
            Some("BBBBBBB"),
        ),
        (
            deployed("s", "acme/checkout", "Production", "3333333", 41),
            None,
        ),
        (
            deployed("o", "acme/other", "production", "4444444", 42),
            None,
        ),
        (
            deployed("é", "Équipe/API", "production", "5555555", 43),
            None,
        ),
        (
            deployed("é2", "Équipe/api", "production", "6666666", 44),
            Some("5555555"),
        ),
        (
            DeploymentRecord {
                previous_sha: Some("9999999".into()),
                ..deployed("g", "acme/other", "production", "7777777", 45)
            },
            Some("9999999"),
        ),
    ] {
        let kept = store.record(record.clone()).await.unwrap();
        let expected = DeploymentRecord {
            previous_sha: replaced.map(str::to_owned),
            ..record
        };
        assert_eq!(kept, expected);
        assert_eq!(store.get(&expected.id).await.unwrap(), Some(expected));
    }

    // A repeated key keeps nothing and answers the first, whatever else the repeat says.
    let repeat = DeploymentRecord {
        external_id: "key-a".into(),
        ..deployed("again", "acme/other", "staging", "8888888", 60)
    };
    assert_eq!(store.record(repeat).await.unwrap(), first);
    assert_eq!(store.get("again").await.unwrap(), None);

    let all = DeploymentQuery {
        limit: 100,
        ..DeploymentQuery::default()
    };
    let checkout = DeploymentQuery {
        repository: Some(("ACME".into(), "CHECKOUT".into())),
        environment: Some("production".into()),
        ..all.clone()
    };
    for (query, expected) in [
        // Newest first; the two of one time by id, last first.
        (all.clone(), "g é2 é o s same c f b late a"),
        (checkout.clone(), "same c f b late a"),
        (
            DeploymentQuery {
                status: Some("failure".into()),
                ..all.clone()
            },
            "f",
        ),
        (
            DeploymentQuery {
                since: Some(at(20)),
                until: Some(at(40)),
                ..checkout.clone()
            },
            "same c f b",
        ),
        (
            DeploymentQuery {
                limit: 2,
                offset: 1,
                ..checkout.clone()
            },
            "c f",
        ),
        (
            DeploymentQuery {
                offset: 50,
                ..checkout.clone()
            },
            "",
        ),
        (
            DeploymentQuery {
                repository: Some(("acme".into(), "check%".into())),
                ..all.clone()
            },
            "",
        ),
    ] {
        let what = format!("{query:?}");
        assert_eq!(ids(store, query).await.join(" "), expected, "{what}");
    }

    let nth = |repository: &str, nth| DeploymentRef {
        id: None,
        repository: Some(repository.into()),
        environment: Some("production".into()),
        nth,
    };
    for (asked, expected) in [
        (nth("acme/checkout", None), Some("same")),
        (nth("ACME/Checkout", Some(3)), Some("b")),
        (nth("acme/checkout", Some(6)), None),
        (nth("acme/none", None), None),
        (
            DeploymentRef {
                id: Some("F".into()),
                repository: None,
                environment: None,
                nth: None,
            },
            Some("f"),
        ),
    ] {
        let found = store.find_for_range(&asked).await.unwrap();
        assert_eq!(found.map(|row| row.id).as_deref(), expected, "{asked:?}");
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgresql_and_the_memory_store_record_list_and_find_alike() {
    scenario(&MemoryDeployments::new()).await;
    let db = TestDb::create("deployments_same").await;
    let (store, pool) = store(&db).await;
    scenario(&store).await;
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn of_eight_calls_at_once_with_one_key_one_is_kept_and_all_answer_it() {
    let db = TestDb::create("deployments_race").await;
    let (store, pool) = store(&db).await;
    let store = Arc::new(store);
    let calls = (0..8).map(|i| {
        let store = store.clone();
        tokio::spawn(async move {
            let call = DeploymentRecord {
                external_id: "one-key".into(),
                ..deployed(&format!("call{i}"), "acme/api", "production", "aaaaaaa", i)
            };
            store.record(call).await.unwrap()
        })
    });
    let mut answers = Vec::new();
    for call in calls.collect::<Vec<_>>() {
        answers.push(call.await.unwrap());
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM struct.deployments")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let kept = store.get(&answers[0].id).await.unwrap().unwrap();
    assert!(answers.iter().all(|answer| *answer == kept), "{answers:?}");
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_table_refuses_an_unknown_source_or_status() {
    let db = TestDb::create("deployments_checks").await;
    let (store, pool) = store(&db).await;
    let known = deployed("a", "acme/api", "production", "aaaaaaa", 0);
    for (refused, constraint) in [
        (
            DeploymentRecord {
                source: "gitlab".into(),
                ..known.clone()
            },
            "ck_deployments_source",
        ),
        (
            DeploymentRecord {
                status: "pending".into(),
                ..known.clone()
            },
            "ck_deployments_status",
        ),
    ] {
        let error = store.record(refused).await.unwrap_err();
        assert!(error.0.contains(constraint), "{}", error.0);
    }
    store.record(known).await.unwrap();
    pool.close().await;
    db.finish().await;
}
