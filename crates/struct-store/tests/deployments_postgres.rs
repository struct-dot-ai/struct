//! The deployment store against PostgreSQL itself. Every test is `#[ignore]`d, like
//! tests/postgres.rs: they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through
//! `STRUCT_STORE_TEST_URL` when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! One scenario runs against `struct-api`'s in-memory store and against `PgDeploymentStore` on
//! databases of three locales, and each must answer what is written down here. The rest are what only a
//! database can show: calls racing with one key, a call cancelled while it waits, and what the table
//! itself refuses.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::PgPool;
use struct_api::store::deployments::{
    DeploymentQuery, DeploymentRecord, DeploymentStore, MemoryDeployments, CUSTOM, SUCCESS,
};
use struct_ql::contract::DeploymentRef;
use struct_store::{migrate, MigrateOptions, PgDeploymentStore, Schema};
use tokio::time::{sleep, timeout};

use postgres::TestDb;

fn schema() -> Schema {
    Schema::new("struct").unwrap()
}

/// The store on a migrated database of the test's own, and its pool of `connections`.
async fn store(db: &TestDb, connections: u32) -> (PgDeploymentStore, PgPool) {
    let pool = db.runner_pool(connections).await;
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

/// Wait until `count` calls wait for a lock.
async fn until_waiting(db: &TestDb, count: i64) {
    let waiting = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                   AND wait_event_type = 'Lock'";
    let reached = async {
        while sqlx::query_scalar::<_, i64>(waiting)
            .fetch_one(&db.admin)
            .await
            .unwrap()
            != count
        {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(10), reached).await.unwrap();
}

async fn kept(db: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM struct.deployments")
        .fetch_one(&db.admin)
        .await
        .unwrap()
}

async fn ids(store: &dyn DeploymentStore, query: DeploymentQuery) -> String {
    let found = store.list(&query).await.unwrap();
    let ids: Vec<String> = found.into_iter().map(|row| row.id).collect();
    ids.join(" ")
}

/// What each deployment is recorded with, in order, and the commit it is then said to replace. `-` is
/// none.
const RECORDED: &str = "
    id   source repository     environment commit  status  minute  given   replaced

    # Another spelling of the repository is the same one; it is kept as sent.
    a    custom Acme/Checkout  production  aaaaaaa success  0      -       -
    b    custom acme/checkout  production  BBBBBBB success 20      -       aaaaaaa
    f    custom acme/checkout  production  fffffff failure 30      -       BBBBBBB
    # A deployment replaces the last successful one, not the failed one after it.
    c    custom acme/checkout  production  ccccccc success 40      -       BBBBBBB
    # Recorded out of order: it happened before `b`.
    late custom acme/checkout  production  1111111 success 10      -       aaaaaaa
    # The one of the very same time is not before it.
    same custom acme/checkout  production  2222222 success 40      -       BBBBBBB
    s    custom acme/checkout  Production  3333333 success 41      -       -
    o    custom acme/other     production  4444444 success 42      -       -
    é    custom Équipe/API     production  5555555 success 43      -       -
    é2   custom équipe/api     production  6666666 success 44      -       5555555
    g    custom acme/other     production  7777777 success 45      9999999 9999999
    # Letters are compared in no language: `I` is `i`, and neither is the Turkish `ı` or `İ`.
    i    custom INFRA/Mobile   production  a111111 success 46      -       -
    i2   custom infra/mobile   production  a222222 success 47      -       a111111
    ı    custom ınfra/mobile   production  a333333 success 48      -       -
    i3   custom İnfra/mobile   production  a444444 success 49      -       -
    # The one replaced may have been recorded another way; a failed one between them is not it.
    m1   github acme/mixed     production  b111111 success 50      -       -
    m2   custom acme/mixed     production  b222222 success 51      -       b111111
    m3   github acme/mixed     production  b333333 error   52      -       b222222
    m4   github acme/mixed     production  b444444 success 53      -       b222222
    m5   custom acme/mixed     production  b555555 success 54      9999999 9999999
    # A UUID as some clients write one.
    6F1D2C3B-1A2B-4C3D-8E9F-0123456789AB custom acme/ids production c111111 success 55 - -
";

/// What a list asks for (repository, environment, status, since, until, limit and offset) and finds:
/// newest first, and the two of one time by id, last first.
const LISTED: [(&str, &str); 10] = [
    (
        "- - - - - 100 0",
        "6f1d2c3b-1a2b-4c3d-8e9f-0123456789ab m5 m4 m3 m2 m1 i3 ı i2 i g é2 é o s same c f b late a",
    ),
    ("ACME/CHECKOUT production - - - 100 0", "same c f b late a"),
    ("ACME/CHECKOUT production - 20 40 100 0", "same c f b"),
    ("ACME/CHECKOUT production - - - 2 1", "c f"),
    ("ÉQUIPE/Api - - - - 100 0", "é2 é"),
    ("Infra/MOBILE - - - - 100 0", "i2 i"),
    ("acme/check% - - - - 100 0", ""),
    ("- - failure - - 100 0", "f"),
    ("- - error - - 100 0", "m3"),
    ("- - - - - 100 50", ""),
];

async fn scenario(store: &dyn DeploymentStore) {
    let given = |cell: &str| (cell != "-").then(|| cell.to_owned());
    let rows = RECORDED.lines().map(str::trim).skip(2);
    for row in rows.filter(|row| !row.is_empty() && !row.starts_with('#')) {
        let cells: Vec<&str> = row.split_whitespace().collect();
        let [id, source, repository, environment, sha, status, minute, previous, replaced] =
            cells[..]
        else {
            panic!("{row}")
        };
        let record = DeploymentRecord {
            source: source.into(),
            status: status.into(),
            previous_sha: given(previous),
            ..deployed(id, repository, environment, sha, minute.parse().unwrap())
        };
        let expected = DeploymentRecord {
            id: id.to_ascii_lowercase(),
            previous_sha: given(replaced),
            ..record.clone()
        };
        assert_eq!(store.record(record).await.unwrap(), expected);
        for id in [id, &expected.id, &id.to_ascii_uppercase()] {
            assert_eq!(store.get(id).await.unwrap(), Some(expected.clone()));
        }
    }

    let first = deployed("a", "Acme/Checkout", "production", "aaaaaaa", 0);
    let new = deployed("new", "acme/other", "staging", "8888888", 60);
    let saying = |change: &dyn Fn(&mut DeploymentRecord)| {
        let mut call = new.clone();
        change(&mut call);
        call
    };
    let long = || "é".repeat(256);
    // With a key of its own, each of these is refused, and so is an id that is taken. With a key that is
    // known, each answers the first deployment, as a repeat that could be stored does.
    let refused = [
        saying(&|call| call.status = "pending".into()),
        saying(&|call| call.environment = long()),
        saying(&|call| call.repository_name = long()),
        saying(&|call| (call.sha, call.previous_sha) = (long(), Some(long()))),
        saying(&|call| call.id = "B".into()),
    ];
    let unknown_source = saying(&|call| call.source = "gitlab".into());
    assert!(store.record(unknown_source).await.is_err());
    for call in refused.iter().chain([&new]) {
        let repeat = DeploymentRecord {
            external_id: "key-a".into(),
            ..call.clone()
        };
        assert_eq!(store.record(repeat).await.unwrap(), first, "{call:?}");
    }
    for call in refused {
        assert!(store.record(call.clone()).await.is_err(), "{call:?}");
    }
    assert_eq!(store.get("new").await.unwrap(), None);

    for (asked, expected) in LISTED {
        let cells: Vec<Option<String>> = asked.split_whitespace().map(given).collect();
        let number = |i: usize| cells[i].as_ref().map(|cell| cell.parse::<i64>().unwrap());
        let halves = cells[0].as_ref().map(|name| name.split_once('/').unwrap());
        let query = DeploymentQuery {
            repository: halves.map(|(owner, name)| (owner.into(), name.into())),
            environment: cells[1].clone(),
            status: cells[2].clone(),
            since: number(3).map(at),
            until: number(4).map(at),
            limit: number(5).unwrap().try_into().unwrap(),
            offset: number(6).unwrap().try_into().unwrap(),
        };
        assert_eq!(ids(store, query).await, expected, "{asked}");
    }
    assert_eq!(ids(store, DeploymentQuery::default()).await, "");

    let by_id = |id: &str| DeploymentRef {
        id: Some(id.into()),
        repository: None,
        environment: None,
        nth: None,
    };
    let nth = |repository: &str, nth| DeploymentRef {
        id: None,
        repository: Some(repository.into()),
        environment: Some("production".into()),
        nth,
    };
    let uuid = "6f1d2c3b-1a2b-4c3d-8e9f-0123456789ab";
    for (asked, expected) in [
        (nth("acme/checkout", None), Some("same")),
        (nth("ACME/Checkout", Some(3)), Some("b")),
        (nth("acme/checkout", Some(6)), None),
        (nth("ÉQUIPE/Api", Some(2)), Some("é")),
        (nth("acme/none", None), None),
        (by_id("F"), Some("f")),
        (by_id("6F1D2C3B-1A2B-4C3D-8E9F-0123456789AB"), Some(uuid)),
        (by_id("6f1D2c3B-1A2b-4c3d-8E9f-0123456789aB"), Some(uuid)),
        (by_id(uuid), Some(uuid)),
    ] {
        let found = store.find_for_range(&asked).await.unwrap();
        assert_eq!(found.map(|row| row.id).as_deref(), expected, "{asked:?}");
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgresql_and_the_memory_store_record_list_and_find_alike() {
    scenario(&MemoryDeployments::new()).await;
    // The server's own locale, then two that lowercase these letters each its own way.
    for (options, lowercase) in [
        ("", ""),
        ("TEMPLATE template0 ENCODING 'UTF8' LOCALE 'C'", "iÉ"),
        (
            "TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'tr-TR'",
            "ıé",
        ),
    ] {
        let db = TestDb::create_with("deployments_same", options).await;
        let lower: String = sqlx::query_scalar("SELECT lower('IÉ')")
            .fetch_one(&db.admin)
            .await
            .unwrap();
        assert!(
            options.is_empty() || lower == lowercase,
            "{options}: {lower}"
        );
        let (store, pool) = store(&db, 10).await;
        scenario(&store).await;
        pool.close().await;
        db.finish().await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn of_eight_calls_at_once_with_one_key_one_is_kept_and_all_answer_it() {
    let db = TestDb::create("deployments_race").await;
    let (store, pool) = store(&db, 10).await;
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
    assert_eq!(kept(&db).await, 1);
    let first = store.get(&answers[0].id).await.unwrap().unwrap();
    assert!(answers.iter().all(|answer| *answer == first), "{answers:?}");
    pool.close().await;
    db.finish().await;
}

/// The first call has found no such key and waits to insert it. The repeat, which no table would take,
/// waits for it rather than being refused, and answers the first one's row.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_repeat_that_cannot_be_stored_waits_for_the_first_call_and_answers_it() {
    let db = TestDb::create("deployments_repeat").await;
    let (store, pool) = store(&db, 10).await;
    let first = deployed("first", "acme/api", "production", "aaaaaaa", 0);
    let repeat = DeploymentRecord {
        id: "repeat".into(),
        status: "pending".into(),
        environment: "é".repeat(256),
        ..first.clone()
    };
    // Reads go on; inserts wait.
    let mut lock = db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.deployments IN SHARE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let record = |call: DeploymentRecord| {
        let store = store.clone();
        tokio::spawn(async move { store.record(call).await })
    };
    let one = record(first.clone());
    until_waiting(&db, 1).await;
    let two = record(repeat);
    until_waiting(&db, 2).await;
    lock.rollback().await.unwrap();
    assert_eq!(one.await.unwrap().unwrap(), first);
    assert_eq!(two.await.unwrap().unwrap(), first);
    assert_eq!(kept(&db).await, 1);
    pool.close().await;
    db.finish().await;
}

/// The lock is still held when the pool's only connection works again, so it is the statement's own
/// limit that ended the wait. Twice, to show that nothing is used up.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_call_cancelled_while_it_waits_gives_its_connection_back_and_keeps_nothing() {
    let db = TestDb::create("deployments_cancel").await;
    let (store, pool) = store(&db, 1).await;
    let mut lock = db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.deployments IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let call = deployed("a", "acme/api", "production", "aaaaaaa", 0);
    for _ in 0..2 {
        let waiting = timeout(Duration::from_secs(1), store.record(call.clone()));
        let (ended, ()) = tokio::join!(waiting, until_waiting(&db, 1));
        assert!(
            ended.is_err(),
            "it waits for the lock until it is cancelled"
        );
        timeout(
            Duration::from_secs(2),
            sqlx::query("SELECT 1").execute(&pool),
        )
        .await
        .expect("the connection is back within two seconds")
        .unwrap();
        until_waiting(&db, 0).await;
    }
    lock.rollback().await.unwrap();
    assert_eq!(kept(&db).await, 0);
    assert_eq!(store.record(call.clone()).await.unwrap(), call);
    let limit: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(limit, "0", "the limit ends with its transaction");
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_table_refuses_an_unknown_source_or_status() {
    let db = TestDb::create("deployments_checks").await;
    let (store, pool) = store(&db, 10).await;
    let known = deployed("a", "acme/api", "production", "aaaaaaa", 0);
    for (source, status, constraint) in [
        ("gitlab", SUCCESS, "ck_deployments_source"),
        (CUSTOM, "pending", "ck_deployments_status"),
    ] {
        let refused = DeploymentRecord {
            source: source.into(),
            status: status.into(),
            ..known.clone()
        };
        let error = store.record(refused).await.unwrap_err();
        assert!(error.0.contains(constraint), "{}", error.0);
    }
    store.record(known).await.unwrap();
    let uppercase = sqlx::query("UPDATE struct.deployments SET id = 'A'").execute(&db.admin);
    let error = uppercase.await.unwrap_err().to_string();
    assert!(error.contains("ck_deployments_id"), "{error}");
    pool.close().await;
    db.finish().await;
}
