//! The key store against PostgreSQL itself. Every test is `#[ignore]`d, like tests/postgres.rs:
//! they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through `STRUCT_STORE_TEST_URL`
//! when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! One scenario runs against `struct-api`'s in-memory store and against `PgKeyStore`, and the two
//! must answer alike, call for call. The rest are what only a database can show: copies of the
//! server starting at once.

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use struct_api::auth::bootstrap::{
    ensure_admin_key, ensure_signing_secret, AdminKeyOutcome, AdminKeySource,
};
use struct_api::auth::keys::key_hash;
use struct_api::auth::signing::SigningSecret;
use struct_api::auth::{KeyKind, Scope};
use struct_api::store::{
    GrantRecord, KeyQuery, KeyRecord, KeyStore, MemoryStore, Pair, StoreError,
};
use struct_api::time::SystemClock;
use struct_store::{connect_options, migrate, MigrateOptions, PgKeyStore, Schema};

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

/// A database of the test's own, migrated, with a key store on it.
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

    fn store(&self) -> PgKeyStore {
        PgKeyStore::new(self.pool.clone(), schema())
    }

    /// In a transaction, as everything that may go through PgBouncer.
    async fn count(&self, sql: &str) -> i64 {
        let mut tx = self.pool.begin().await.unwrap();
        let count = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .persistent(false)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        count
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

fn schema() -> Schema {
    Schema::new("struct").unwrap()
}

/// A time the scenario names, whole seconds so both stores keep it exactly.
fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
}

fn key(id: &str, kind: KeyKind, created: i64) -> KeyRecord {
    KeyRecord {
        id: id.into(),
        kind,
        name: format!("key {id}"),
        description: None,
        prefix: format!("pfx-{id}"),
        key_hash: key_hash(id),
        scopes: Vec::new(),
        signing_key_id: None,
        reads_granted_pairs_only: false,
        observation_reads_all: false,
        issued_as_ingest: false,
        expires_at: None,
        created_by: "token:admin".into(),
        created_at: at(created),
        updated_at: at(created),
    }
}

fn grant(id: &str, key_id: &str, service: &str, environment: &str) -> GrantRecord {
    GrantRecord {
        id: id.into(),
        key_id: key_id.into(),
        pair: pair(service, environment),
        created_by: "token:admin".into(),
        created_at: at(60),
        updated_at: at(60),
    }
}

fn pair(service: &str, environment: &str) -> Pair {
    Pair {
        service_name: service.into(),
        environment: environment.into(),
    }
}

fn query(kind: KeyKind) -> KeyQuery {
    KeyQuery {
        kind,
        include_ingest: false,
        active_only: false,
        scope: None,
        now: at(100),
        offset: 0,
        limit: 10,
    }
}

/// What a call answered, as the transcript records it. Errors differ in wording between the
/// stores, so only that it failed is recorded.
fn show<T: Debug>(result: Result<T, StoreError>) -> String {
    match result {
        Ok(value) => format!("{value:?}"),
        Err(_) => "Err".into(),
    }
}

/// Every call of the trait, with the answers a store gave, in order.
async fn scenario(store: &dyn KeyStore) -> Vec<String> {
    let mut log = Vec::new();
    let now = at(100);
    macro_rules! record {
        ($label:expr, $call:expr) => {
            log.push(format!("{}: {}", $label, show($call.await)));
        };
    }

    // The administrator key: one, then replaced.
    let first_admin = KeyRecord {
        created_by: "first-start".into(),
        ..key("admin-1", KeyKind::Admin, 1)
    };
    let second_admin = KeyRecord {
        created_by: "first-start".into(),
        ..key("admin-2", KeyKind::Admin, 2)
    };
    record!("no admin yet", store.admin_key());
    record!(
        "first admin",
        store.insert_admin_key_if_none(first_admin.clone())
    );
    record!(
        "second admin refused",
        store.insert_admin_key_if_none(second_admin.clone())
    );
    record!("admin", store.admin_key());
    record!(
        "replace admin",
        store.replace_admin_key(second_admin.clone())
    );
    record!("admin replaced", store.admin_key());
    record!("old admin gone", store.key_by_hash(&first_admin.key_hash));

    // The signing secret: made once.
    let first_secret = SigningSecret::generate("k1").unwrap();
    let other_secret = SigningSecret::generate("k2").unwrap();
    record!("no secret yet", store.signing_secret());
    record!(
        "first secret",
        store.insert_signing_secret_if_none(first_secret.clone())
    );
    record!(
        "second secret refused",
        store.insert_signing_secret_if_none(other_secret)
    );
    let kept = store.signing_secret().await;
    log.push(format!(
        "secret kept: {:?}",
        kept.map(|secret| secret.map(|secret| (secret.key_id.clone(), secret == first_secret)))
    ));

    // Keys of each kind, with and without scopes, expiry, signing and grants.
    let a1 = KeyRecord {
        scopes: vec![Scope::ObservationsRead, Scope::MonitorsRead],
        ..key("a1", KeyKind::Api, 10)
    };
    let a2 = KeyRecord {
        scopes: vec![Scope::DeploymentsWrite],
        description: Some("second".into()),
        ..key("a2", KeyKind::Api, 20)
    };
    let a3 = KeyRecord {
        scopes: vec![Scope::MonitorsRead],
        expires_at: Some(at(5)),
        ..key("a3", KeyKind::Api, 30)
    };
    let sdk = KeyRecord {
        scopes: Scope::RUNTIME.to_vec(),
        signing_key_id: Some("k1".into()),
        observation_reads_all: true,
        issued_as_ingest: true,
        ..key("sdk", KeyKind::Api, 35)
    };
    let i1 = KeyRecord {
        signing_key_id: Some("k1".into()),
        reads_granted_pairs_only: true,
        ..key("i1", KeyKind::Ingest, 40)
    };
    let i2 = KeyRecord {
        signing_key_id: Some("k1".into()),
        expires_at: Some(at(1000)),
        ..key("i2", KeyKind::Ingest, 50)
    };
    let i3 = key("i3", KeyKind::Ingest, 50);
    for record in [&a1, &a2, &a3, &sdk, &i2, &i3] {
        record!(
            format!("insert {}", record.id),
            store.insert_key(record.clone(), Vec::new())
        );
    }
    record!(
        "insert i1 with grants",
        store.insert_key(
            i1.clone(),
            vec![
                grant("g1", "i1", "svc-b", "prod"),
                grant("g2", "i1", "svc-a", "prod"),
                grant("g3", "i1", "svc-a", "dev"),
            ],
        )
    );
    record!(
        "a duplicate hash is refused",
        store.insert_key(
            KeyRecord {
                id: "dup".into(),
                ..a1.clone()
            },
            Vec::new()
        )
    );
    for record in [&a1, &a2, &a3, &sdk, &i1, &i2, &i3] {
        record!(
            format!("by hash {}", record.id),
            store.key_by_hash(&record.key_hash)
        );
    }
    record!("unknown hash", store.key_by_hash(&key_hash("nobody")));

    // Lists: newest first, ties by id, with each key's grants by service then environment.
    record!("api keys", store.list_keys(&query(KeyKind::Api)));
    record!(
        "live api keys",
        store.list_keys(&KeyQuery {
            active_only: true,
            ..query(KeyKind::Api)
        })
    );
    record!(
        "api keys with monitors:read",
        store.list_keys(&KeyQuery {
            scope: Some(Scope::MonitorsRead),
            ..query(KeyKind::Api)
        })
    );
    record!("ingest keys", store.list_keys(&query(KeyKind::Ingest)));
    for scope in [
        None,
        Some(Scope::TelemetryWrite),
        Some(Scope::ObservationsRead),
        Some(Scope::DeploymentsWrite),
    ] {
        record!(
            format!("unified page {scope:?}"),
            store.list_keys(&KeyQuery {
                include_ingest: true,
                scope,
                offset: 1,
                limit: 2,
                ..query(KeyKind::Api)
            })
        );
    }
    record!(
        "second ingest key alone",
        store.list_keys(&KeyQuery {
            offset: 1,
            limit: 1,
            ..query(KeyKind::Ingest)
        })
    );
    record!(
        "past the end",
        store.list_keys(&KeyQuery {
            offset: 7,
            ..query(KeyKind::Ingest)
        })
    );

    // Grants.
    let new_grant = |id: &str, service: &str| grant(id, "ignored", service, "prod");
    for (label, kind, key_id) in [
        ("api key without observations:read", KeyKind::Api, "a2"),
        ("expired api key", KeyKind::Api, "a3"),
        ("wrong kind", KeyKind::Ingest, "a1"),
        ("ingest key reading every pair", KeyKind::Ingest, "i2"),
        ("signed API key reading every pair", KeyKind::Api, "sdk"),
        ("signed SDK key via ingest", KeyKind::Ingest, "sdk"),
        ("unsigned ingest key", KeyKind::Ingest, "i3"),
        ("administrator key", KeyKind::Admin, "admin-2"),
        ("no such key", KeyKind::Api, "missing"),
    ] {
        record!(
            format!("grant on {label}"),
            store.add_grant(kind, key_id, new_grant("gx", "svc-a"), now)
        );
    }
    record!(
        "grant on a1",
        store.add_grant(KeyKind::Api, "a1", new_grant("ga", "svc-a"), now)
    );
    record!(
        "the same pair again",
        store.add_grant(KeyKind::Api, "a1", new_grant("gb", "svc-a"), now)
    );
    record!(
        "grant on i1",
        store.add_grant(KeyKind::Ingest, "i1", new_grant("gc", "svc-c"), now)
    );

    // Reads of Observation configuration.
    for (label, key_id, service, environment, when) in [
        ("a1 granted", "a1", "svc-a", "prod", now),
        ("a1 not granted", "a1", "svc-z", "prod", now),
        ("signed api any pair", "sdk", "svc-z", "prod", now),
        ("i1 granted", "i1", "svc-a", "dev", now),
        ("i1 not granted", "i1", "svc-z", "dev", now),
        ("i2 any pair", "i2", "svc-z", "dev", now),
        ("i2 expired", "i2", "svc-z", "dev", at(2000)),
        ("i3 unsigned", "i3", "svc-a", "dev", now),
        ("a2 without the scope", "a2", "svc-a", "prod", now),
        ("a3 expired", "a3", "svc-a", "prod", now),
        ("administrator", "admin-2", "svc-a", "prod", now),
        ("no such key", "missing", "svc-a", "prod", now),
    ] {
        record!(
            format!("read {label}"),
            store.read_permitted(key_id, &pair(service, environment), when)
        );
    }

    // Removing grants and keys.
    for kind in [KeyKind::Api, KeyKind::Ingest] {
        record!(
            format!("remove grant from every pair via {kind:?}"),
            store.remove_grant(kind, "sdk", "none")
        );
    }
    record!(
        "remove i1's grant as an api key",
        store.remove_grant(KeyKind::Api, "i1", "g1")
    );
    record!(
        "remove a grant i1 does not have",
        store.remove_grant(KeyKind::Ingest, "i1", "ga")
    );
    record!(
        "remove i1's grant",
        store.remove_grant(KeyKind::Ingest, "i1", "g1")
    );
    record!(
        "remove it again",
        store.remove_grant(KeyKind::Ingest, "i1", "g1")
    );
    record!(
        "delete i1 as an api key",
        store.delete_key(KeyKind::Api, "i1")
    );
    record!("delete i1", store.delete_key(KeyKind::Ingest, "i1"));
    record!("delete i1 again", store.delete_key(KeyKind::Ingest, "i1"));
    record!(
        "i1's grants went with it",
        store.remove_grant(KeyKind::Ingest, "i1", "g2")
    );
    record!(
        "i1 reads nothing",
        store.read_permitted("i1", &pair("svc-a", "dev"), now)
    );
    record!("ingest keys left", store.list_keys(&query(KeyKind::Ingest)));
    record!(
        "revoke SDK key via ingest",
        store.delete_key(KeyKind::Ingest, "sdk")
    );
    record!("ping", store.ping());
    log
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgres_answers_every_call_as_the_in_memory_store_does() {
    let db = TestDb::create("keys_scenario").await;
    let memory = scenario(&MemoryStore::new()).await;
    let postgres = scenario(&db.store()).await;
    for (expected, found) in memory.iter().zip(&postgres) {
        assert_eq!(found, expected);
    }
    assert_eq!(postgres.len(), memory.len());
    // Only hashes were stored, and the grants of the deleted key went with it.
    assert_eq!(db.count("SELECT count(*) FROM struct.keys").await, 6);
    assert_eq!(
        db.count("SELECT count(*) FROM struct.keys WHERE key_hash !~ '^[0-9a-f]{64}$'")
            .await,
        0
    );
    assert_eq!(
        db.count("SELECT count(*) FROM struct.observation_read_grants WHERE key_id = 'i1'")
            .await,
        0
    );
    db.finish().await;
}

/// A directory of the test's own, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("struct-store-{name}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn copies_starting_together_store_one_administrator_key_and_one_secret() {
    let db = TestDb::create("keys_first_start").await;
    let scratch = Scratch::new("first-start");
    // Eight copies of the server, each with a data directory of its own, start at once.
    let starts: Vec<_> = (0..8)
        .map(|copy| {
            let store = db.store();
            let file = scratch.0.join(format!("copy-{copy}-admin-key"));
            tokio::spawn(async move {
                let admin = ensure_admin_key(&store, &SystemClock, AdminKeySource::WriteTo(file))
                    .await
                    .unwrap();
                let secret = ensure_signing_secret(&store, None).await.unwrap();
                (admin, secret)
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for start in starts {
        outcomes.push(start.await.unwrap());
    }
    let created: Vec<&AdminKeyOutcome> = outcomes
        .iter()
        .map(|(admin, _)| admin)
        .filter(|admin| matches!(admin, AdminKeyOutcome::Created { .. }))
        .collect();
    assert_eq!(created.len(), 1, "{outcomes:?}");
    // A copy that reads the store after another copy's key is stored finds it there and makes
    // none; one that read before it makes a key, loses, and removes its file.
    assert!(
        outcomes.iter().all(|(admin, _)| matches!(
            admin,
            AdminKeyOutcome::Created { .. }
                | AdminKeyOutcome::StoredByAnotherServer
                | AdminKeyOutcome::AlreadyStored
        )),
        "{outcomes:?}"
    );
    // The one key file left is the stored key.
    let AdminKeyOutcome::Created { file } = created[0] else {
        unreachable!()
    };
    let written = std::fs::read_to_string(file).unwrap();
    let stored = db.store().admin_key().await.unwrap().unwrap();
    assert_eq!(stored.key_hash, key_hash(written.trim()));
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 1);
    // Every copy signs with the same secret, and one is stored.
    let first = &outcomes[0].1;
    assert!(outcomes.iter().all(|(_, secret)| secret == first));
    assert_eq!(
        db.count("SELECT count(*) FROM struct.keys WHERE kind = 'admin'")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT count(*) FROM struct.ingest_key_signing_secrets")
            .await,
        1
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn replacing_the_administrator_key_never_leaves_two_or_none() {
    let db = TestDb::create("keys_replace").await;
    let store = Arc::new(db.store());
    for round in 0..5 {
        let tasks: Vec<_> = (0..6)
            .map(|copy| {
                let store = store.clone();
                let record = KeyRecord {
                    created_by: "first-start".into(),
                    ..key(&format!("admin-{round}-{copy}"), KeyKind::Admin, round)
                };
                tokio::spawn(async move {
                    if copy % 2 == 0 {
                        store.replace_admin_key(record).await.map(|()| true)
                    } else {
                        store.insert_admin_key_if_none(record).await
                    }
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(
            db.count("SELECT count(*) FROM struct.keys WHERE kind = 'admin'")
                .await,
            1,
            "round {round}"
        );
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn adding_and_removing_one_pair_at_once_never_fails() {
    let db = TestDb::create("keys_grant_race").await;
    let store = Arc::new(db.store());
    let key = KeyRecord {
        scopes: vec![Scope::ObservationsRead],
        ..key("racer", KeyKind::Api, 1)
    };
    store.insert_key(key, Vec::new()).await.unwrap();
    let now = at(100);
    // Additions and removals of one pair, interleaved every way the scheduler finds.
    let tasks: Vec<_> = (0..40)
        .map(|round| {
            let store = store.clone();
            tokio::spawn(async move {
                let added = store
                    .add_grant(
                        KeyKind::Api,
                        "racer",
                        grant(&format!("g{round}"), "racer", "checkout-api", "prod"),
                        now,
                    )
                    .await?;
                let struct_api::store::AddGrant::Granted(granted) = added else {
                    panic!("{added:?}");
                };
                store
                    .remove_grant(KeyKind::Api, "racer", &granted.id)
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert!(
        db.count("SELECT count(*) FROM struct.observation_read_grants")
            .await
            <= 1
    );
    db.finish().await;
}
