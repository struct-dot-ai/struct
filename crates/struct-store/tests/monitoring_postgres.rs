//! `PgMonitorStore` against PostgreSQL itself. Every test is `#[ignore]`d: it needs
//! `STRUCT_STORE_TEST_ADMIN_URL` (a direct URL whose role may create databases) and reads
//! `STRUCT_STORE_TEST_URL`, what the store connects through (PgBouncer in transaction mode for that
//! run; unset, the admin URL). Each test makes a database of its own, migrates it, and drops it when
//! it passes. README.md, "Tests that need PostgreSQL".

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::{send_json, ADMIN_KEY};
use struct_api::error::ApiError;
use struct_api::store::monitoring::{
    AttachedMonitor, CloseFirings, FiringQuery, FiringRecord, FiringRedispatched, FiringResolved,
    GroupCreated, GroupDeleted, GroupRecord, GroupUpdate, GroupUpdated, ListedFiring,
    MonitorChange, MonitorChanged, MonitorCreated, MonitorRecord, MonitorStore, Monitoring,
    RowCursorRecord, SaveChecks, SilenceChanged, SilenceRecord, TableResolver,
};
use struct_api::store::monitoring::{GroupMoved, MovingMonitor};
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_store::{connect_options, migrate, MigrateOptions, PgKeyStore, PgMonitorStore, Schema};

const SCHEMA: &str = "struct_installation";

fn q(sql: &str) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql))
}

fn q_as<'q, O>(
    sql: &'q str,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments>
where
    O: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
}

fn q_scalar<'q, O>(
    sql: &'q str,
) -> sqlx::query::QueryScalar<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments>
where
    (O,): for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
}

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
    admin: PgPool,
    /// What the store connects through.
    pool: PgPool,
    store: PgMonitorStore,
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
        let admin = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        let schema = Schema::new(SCHEMA).unwrap();
        migrate(&admin, &schema, &MigrateOptions::default())
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&store_url()).unwrap().database(&name))
            .await
            .unwrap();
        TestDb {
            name,
            admin,
            pool: pool.clone(),
            store: PgMonitorStore::new(pool, schema),
        }
    }

    async fn finish(self) {
        self.admin.close().await;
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

    async fn monitor(&self, id: &str, name: &str, groups: &[&str], configs: Value) {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitors (id, name, source_type, source_config, \
             evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, \
             notification_group_ids, delivery_configs) \
             VALUES ($1, $2, 'condition', '{{}}', 300, 60, '{{}}', now(), $3, $4)"
        ))
        .bind(id)
        .bind(name)
        .bind(json!(groups))
        .bind(configs)
        .execute(&self.admin)
        .await
        .unwrap();
    }
}

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + seconds, 123_456_000)
        .unwrap()
}

fn group(id: &str, name: &str, destinations: Value, now: DateTime<Utc>) -> GroupRecord {
    GroupRecord {
        id: id.into(),
        name: name.into(),
        description: Some(format!("{name} people")),
        destinations: destinations.as_array().cloned().unwrap_or_default(),
        deleted_at: None,
        created_by: Some("token:admin".into()),
        updated_by: Some("token:admin".into()),
        created_at: now,
        updated_at: now,
    }
}

fn hook(url: &str) -> Value {
    json!({"type": "webhook", "repeat_interval_seconds": null,
           "config": {"url": url, "hmac_secret": "s3cret"}})
}

fn rename(name: &str, now: DateTime<Utc>) -> GroupUpdate<'static> {
    GroupUpdate {
        name: Some(name.into()),
        description: None,
        destinations: None,
        expected_updated_at: None,
        updated_by: Some("token:k2".into()),
        now,
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn groups_are_created_listed_and_read_with_their_secrets() {
    let db = TestDb::create("monitoring_groups").await;
    let store = &db.store;
    let first = group(
        "g1",
        "On-call",
        json!([hook("https://a.example.com/x")]),
        at(0),
    );
    assert!(matches!(
        store.create_group(first.clone()).await.unwrap(),
        GroupCreated::Created(_)
    ));
    store
        .create_group(group("g2", "Archive", json!([]), at(1)))
        .await
        .unwrap();
    assert!(matches!(
        store
            .create_group(group("g3", "On-call", json!([]), at(2)))
            .await
            .unwrap(),
        GroupCreated::NameTaken
    ));
    let live = store.live_groups().await.unwrap();
    assert_eq!(
        live.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
        ["g2", "g1"]
    );
    // Stored as given, secret and microseconds included.
    assert_eq!(store.group("g1").await.unwrap(), Some(first));
    assert_eq!(store.group("nope").await.unwrap(), None);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn counts_and_users_read_live_monitors_that_attach_a_group() {
    let db = TestDb::create("monitoring_usage").await;
    let store = &db.store;
    store
        .create_group(group("g1", "On-call", json!([]), at(0)))
        .await
        .unwrap();
    db.monitor("m2", "zeta", &["g1", "g1"], json!([])).await;
    db.monitor("m1", "alpha", &["g1", "g2"], json!([])).await;
    db.monitor("m3", "gone", &["g1"], json!([])).await;
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET deleted_at = now() WHERE id = 'm3'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    let counts = store.group_monitor_counts().await.unwrap();
    assert_eq!(counts.get("g1"), Some(&2));
    assert_eq!(counts.get("g2"), Some(&1));
    assert_eq!(
        store.monitors_using_group("g1").await.unwrap(),
        vec![
            ("m1".to_owned(), "alpha".to_owned()),
            ("m2".to_owned(), "zeta".to_owned())
        ]
    );
    db.finish().await;
}

/// The API over this database: its keys and monitoring in PostgreSQL, with the administrator key.
async fn api(db: &TestDb) -> App {
    let keys = Arc::new(PgKeyStore::new(
        db.pool.clone(),
        Schema::new(SCHEMA).unwrap(),
    ));
    let clock = Arc::new(SystemClock);
    ensure_admin_key(
        keys.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(ADMIN_KEY.into()),
    )
    .await
    .unwrap();
    App::new(AppParts {
        store: keys,
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(Monitoring {
        store: Arc::new(PgMonitorStore::new(
            db.pool.clone(),
            Schema::new(SCHEMA).unwrap(),
        )),
        resolver: Arc::new(TableResolver::default()),
        webhook_networks: Vec::new(),
        save_checks: SaveChecks::Run,
    })
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn an_update_checks_names_destinations_and_the_read_it_was_made_from() {
    let db = TestDb::create("monitoring_update").await;
    let store = &db.store;
    store
        .create_group(group(
            "g1",
            "On-call",
            json!([hook("https://a.example.com/x")]),
            at(0),
        ))
        .await
        .unwrap();
    store
        .create_group(group(
            "g2",
            "Archive",
            json!([hook("https://b.example.com/y")]),
            at(0),
        ))
        .await
        .unwrap();
    db.monitor(
        "m1",
        "checkout",
        &["g1", "g2"],
        json!([hook("https://m.example.com/z")]),
    )
    .await;
    // A second monitor shares the other group; a third names one that no longer exists.
    db.monitor("m2", "payments", &["g2", "g1"], json!([])).await;
    db.monitor("m3", "search", &["g1", "g-gone"], json!([]))
        .await;

    assert!(matches!(
        store
            .update_group("g1", rename("Archive", at(5)))
            .await
            .unwrap(),
        GroupUpdated::NameTaken
    ));
    assert!(matches!(
        store
            .update_group("nope", rename("x", at(5)))
            .await
            .unwrap(),
        GroupUpdated::NotFound
    ));

    // The edit sees the stored group and the monitors that attach it, with their other groups.
    let seen = std::sync::Mutex::new(Vec::<AttachedMonitor>::new());
    let refuse =
        |existing: &GroupRecord, attached: &[AttachedMonitor]| -> Result<Vec<Value>, ApiError> {
            assert_eq!(existing.id, "g1");
            seen.lock().unwrap().extend(attached.iter().cloned());
            Err(ApiError::internal())
        };
    let refused = store
        .update_group(
            "g1",
            GroupUpdate {
                destinations: Some(&refuse),
                ..rename("Renamed", at(5))
            },
        )
        .await
        .unwrap();
    assert!(matches!(refused, GroupUpdated::Refused(e) if e.status.as_u16() == 500));
    let attached = seen.lock().unwrap().clone();
    let others: Vec<(&str, Vec<&str>)> = attached
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.other_groups.iter().map(|g| g.id.as_str()).collect(),
            )
        })
        .collect();
    assert_eq!(
        others,
        [
            ("checkout", vec!["g2"]),
            ("payments", vec!["g2"]),
            ("search", vec![])
        ]
    );
    // A refusal changes nothing.
    assert_eq!(store.group("g1").await.unwrap().unwrap().name, "On-call");

    // A stale read is refused after the destinations' checks; the current one applies.
    let keep = |existing: &GroupRecord, _: &[AttachedMonitor]| -> Result<Vec<Value>, ApiError> {
        Ok(existing.destinations.clone())
    };
    let stale = store
        .update_group(
            "g1",
            GroupUpdate {
                destinations: Some(&keep),
                expected_updated_at: Some(at(1)),
                ..rename("Renamed", at(5))
            },
        )
        .await
        .unwrap();
    assert!(matches!(stale, GroupUpdated::Changed { updated_at } if updated_at == at(0)));
    let applied = store
        .update_group(
            "g1",
            GroupUpdate {
                description: Some(None),
                expected_updated_at: Some(at(0)),
                ..rename("Renamed", at(5))
            },
        )
        .await
        .unwrap();
    let GroupUpdated::Updated {
        group,
        monitor_count,
    } = applied
    else {
        panic!("not updated: {applied:?}");
    };
    assert_eq!(monitor_count, 3);
    assert_eq!(group.name, "Renamed");
    assert_eq!(group.description, None);
    assert_eq!(group.updated_at, at(5));
    assert_eq!(group.updated_by.as_deref(), Some("token:k2"));
    assert_eq!(store.group("g1").await.unwrap(), Some(group));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_group_in_use_is_kept_and_a_deleted_name_is_free_again() {
    let db = TestDb::create("monitoring_delete").await;
    let store = &db.store;
    store
        .create_group(group("g1", "On-call", json!([]), at(0)))
        .await
        .unwrap();
    db.monitor("m1", "checkout", &["g1"], json!([])).await;
    assert_eq!(
        store
            .delete_group("g1", Some("token:admin"), at(9))
            .await
            .unwrap(),
        GroupDeleted::InUse {
            monitors: vec!["checkout".into()]
        }
    );
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET notification_group_ids = '[]'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    assert_eq!(
        store
            .delete_group("g1", Some("token:admin"), at(9))
            .await
            .unwrap(),
        GroupDeleted::Deleted
    );
    assert_eq!(
        store
            .delete_group("g1", Some("token:admin"), at(9))
            .await
            .unwrap(),
        GroupDeleted::NotFound
    );
    assert_eq!(store.group("g1").await.unwrap(), None);
    assert!(matches!(
        store
            .create_group(group("g2", "On-call", json!([]), at(10)))
            .await
            .unwrap(),
        GroupCreated::Created(_)
    ));
    db.finish().await;
}

fn check_nothing(_: &[MovingMonitor]) -> Result<(), ApiError> {
    Ok(())
}

/// Each monitor's group ids, who changed it last and when, by id.
async fn moved_rows(db: &TestDb) -> Vec<(String, Value, Option<String>, DateTime<Utc>)> {
    q_as(&format!(
        "SELECT id, notification_group_ids, updated_by, updated_at FROM {SCHEMA}.monitors ORDER BY id"
    ))
    .fetch_all(&db.admin)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_move_changes_each_live_monitor_that_attaches_the_group_then_deletes_it() {
    let db = TestDb::create("monitoring_move").await;
    let store = &db.store;
    for (id, name) in [
        ("g1", "One"),
        ("g2", "Two"),
        ("g3", "Three"),
        ("g4", "Four"),
    ] {
        let destinations = json!([hook(&format!("https://{id}.example.com/in"))]);
        store
            .create_group(group(id, name, destinations, at(0)))
            .await
            .unwrap();
    }
    store.delete_group("g3", None, at(1)).await.unwrap();
    db.monitor(
        "mb",
        "b",
        &["g2", "g1"],
        json!([hook("https://b.example.com/in")]),
    )
    .await;
    db.monitor("ma", "a", &["g1"], json!([])).await;
    db.monitor("mc", "c", &["g2"], json!([])).await;
    db.monitor("md", "d", &["g1"], json!([])).await;
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET deleted_at = now() WHERE id = 'md'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET labels = '{{\"team\": \"payments\"}}' WHERE id = 'mb'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    let before = moved_rows(&db).await;

    // Groups that are not live are named in the order given; a refusal changes nothing either.
    let unknown = ["g9".to_owned(), "g2".to_owned(), "g3".to_owned()];
    match store
        .move_and_delete_group("g1", &unknown, &check_nothing, None, at(5))
        .await
        .unwrap()
    {
        GroupMoved::UnknownTargets(missing) => {
            assert_eq!(missing, vec!["g9".to_owned(), "g3".to_owned()])
        }
        other => panic!("not refused: {other:?}"),
    }
    let refuse = |_: &[MovingMonitor]| Err(ApiError::internal());
    assert!(matches!(
        store
            .move_and_delete_group("g1", &["g2".to_owned()], &refuse, None, at(5))
            .await
            .unwrap(),
        GroupMoved::Refused(_)
    ));
    assert_eq!(moved_rows(&db).await, before);
    assert!(store.group("g1").await.unwrap().is_some());

    let read = store.monitor("ma").await.unwrap().unwrap();
    let seen = std::sync::Mutex::new(Vec::new());
    let check = |moving: &[MovingMonitor]| {
        seen.lock().unwrap().extend(moving.iter().map(|m| {
            let live: Vec<String> = m.groups.iter().map(|g| g.id.clone()).collect();
            (
                m.name.clone(),
                m.group_ids.clone(),
                live,
                m.delivery_configs.len(),
                m.labels.clone(),
            )
        }));
        Ok(())
    };
    let targets = ["g4".to_owned(), "g2".to_owned()];
    match store
        .move_and_delete_group("g1", &targets, &check, Some("token:admin"), at(9))
        .await
        .unwrap()
    {
        GroupMoved::Moved { monitors } => assert_eq!(
            monitors,
            vec![
                ("ma".to_owned(), "a".to_owned()),
                ("mb".to_owned(), "b".to_owned())
            ]
        ),
        other => panic!("not moved: {other:?}"),
    }
    let ids = |list: &[&str]| {
        list.iter()
            .map(|g| (*g).to_owned())
            .collect::<Vec<String>>()
    };
    // The check saw each monitor's labels as stored, read in the move's transaction.
    assert_eq!(
        seen.into_inner().unwrap(),
        vec![
            (
                "a".to_owned(),
                ids(&["g4", "g2"]),
                ids(&["g4", "g2"]),
                0,
                json!({})
            ),
            (
                "b".to_owned(),
                ids(&["g2", "g4"]),
                ids(&["g2", "g4"]),
                1,
                json!({"team": "payments"})
            ),
        ]
    );
    let after = moved_rows(&db).await;
    let row = |id: &str| after.iter().find(|r| r.0 == id).unwrap().clone();
    let was = |id: &str| before.iter().find(|r| r.0 == id).unwrap().clone();
    assert_eq!(
        row("ma"),
        (
            "ma".to_owned(),
            json!(["g4", "g2"]),
            Some("token:admin".to_owned()),
            at(9)
        )
    );
    assert_eq!(
        row("mb"),
        (
            "mb".to_owned(),
            json!(["g2", "g4"]),
            Some("token:admin".to_owned()),
            at(9)
        )
    );
    // A monitor that does not attach the group, and a deleted one, are left as they were.
    assert_eq!(row("mc"), was("mc"));
    assert_eq!(row("md"), was("md"));
    assert_eq!(store.group("g1").await.unwrap(), None);
    let (deleted_at, updated_by): (Option<DateTime<Utc>>, Option<String>) = q_as(&format!(
        "SELECT deleted_at, updated_by FROM {SCHEMA}.notification_groups WHERE id = 'g1'"
    ))
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!(
        (deleted_at, updated_by.as_deref()),
        (Some(at(9)), Some("token:admin"))
    );
    // A save made from a read before the move finds the monitor changed, so it can't undo it.
    let mut renamed = read.clone();
    renamed.name = "a again".into();
    assert!(matches!(
        store
            .update_monitor("ma", change(&read, renamed, at(10)))
            .await
            .unwrap(),
        MonitorChanged::Changed
    ));
    assert!(matches!(
        store
            .move_and_delete_group("g1", &targets, &check_nothing, None, at(10))
            .await
            .unwrap(),
        GroupMoved::NotFound
    ));
    db.finish().await;
}

/// A key nothing in the stores takes. While the test holds it, an update of a group's row waits
/// ([`TestDb::pause_group_updates`]) with every lock its transaction took before it.
const PAUSE_KEY: i64 = 8_195_469;

impl TestDb {
    /// Make every update of a group's row wait for [`PAUSE_KEY`], so a write stops there while the
    /// test holds it: a move after it has locked and changed its monitors, a group's edit after
    /// its checks, each holding the groups' guard.
    async fn pause_group_updates(&self) {
        for statement in [
            format!(
                "CREATE FUNCTION {SCHEMA}.pause_group_update() RETURNS trigger LANGUAGE plpgsql \
                 AS $$ BEGIN PERFORM pg_advisory_xact_lock({PAUSE_KEY}); RETURN NEW; END $$"
            ),
            format!(
                "CREATE TRIGGER pause_group_update BEFORE UPDATE ON {SCHEMA}.notification_groups \
                 FOR EACH ROW EXECUTE FUNCTION {SCHEMA}.pause_group_update()"
            ),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&self.admin)
                .await
                .unwrap();
        }
    }

    /// Wait until `count` sessions of this database wait for a lock of one of `kinds`
    /// (`pg_stat_activity.wait_event`: `advisory`, `transactionid`, `tuple`).
    async fn until_waiting(&self, kinds: &[&str], count: i64) {
        let kinds: Vec<String> = kinds.iter().map(|kind| (*kind).to_owned()).collect();
        for _ in 0..500 {
            let waiting: i64 = q_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                 AND wait_event_type = 'Lock' AND wait_event = ANY($1)",
            )
            .bind(&kinds)
            .fetch_one(&self.admin)
            .await
            .unwrap();
            if waiting >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("fewer than {count} sessions waited for {kinds:?} within 10 seconds");
    }
}

async fn hold(holder: &mut sqlx::pool::PoolConnection<sqlx::Postgres>) {
    q(&format!("SELECT pg_advisory_lock({PAUSE_KEY})"))
        .execute(&mut **holder)
        .await
        .unwrap();
}

async fn release(holder: &mut sqlx::pool::PoolConnection<sqlx::Postgres>) {
    q(&format!("SELECT pg_advisory_unlock({PAUSE_KEY})"))
        .execute(&mut **holder)
        .await
        .unwrap();
}

/// A save that meets a move waits for it: the move holds the rows of the monitors it changes until
/// it commits. A save made from a read before the move then finds the monitor changed and writes
/// nothing; the update route reads the monitor again, saves once more and keeps the moved groups.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_save_that_meets_a_move_waits_for_it_and_keeps_the_moved_groups() {
    let db = TestDb::create("monitoring_move_meets_save").await;
    for (id, name) in [("g1", "One"), ("g2", "Two"), ("g3", "Three")] {
        let destinations = json!([hook(&format!("https://{id}.example.com/in"))]);
        db.store
            .create_group(group(id, name, destinations, at(0)))
            .await
            .unwrap();
    }
    db.monitor("m1", "checkout", &["g1"], json!([])).await;
    db.pause_group_updates().await;
    let routes = router(InstallationKeys::new(api(&db).await), Limits::default());
    let admin = format!("Bearer {ADMIN_KEY}");
    let send = |method: &'static str, path: String, body: Value| {
        let (routes, admin) = (routes.clone(), admin.clone());
        tokio::spawn(async move {
            send_json(&routes, method, &path, body, &admin)
                .await
                .unwrap()
        })
    };
    let mut holder = db.admin.acquire().await.unwrap();

    // The store's save, from a read before the move.
    let read = db.store.monitor("m1").await.unwrap().unwrap();
    hold(&mut holder).await;
    let moving = send(
        "POST",
        "/api/notification-groups/g1/move-and-delete".into(),
        json!({"toGroupIds": ["g2"]}),
    );
    db.until_waiting(&["advisory"], 1).await;
    let saving = {
        let store = PgMonitorStore::new(db.pool.clone(), Schema::new(SCHEMA).unwrap());
        tokio::spawn(async move {
            let mut renamed = read.clone();
            renamed.name = "stale".into();
            store
                .update_monitor("m1", change(&read, renamed, at(10)))
                .await
                .unwrap()
        })
    };
    db.until_waiting(&["transactionid", "tuple"], 1).await;
    assert!(!saving.is_finished());
    release(&mut holder).await;
    let moved = moving.await.unwrap();
    assert_eq!(
        (moved.status, moved.json()),
        (
            200,
            Some(json!({"deleted": true, "movedMonitors": [{"id": "m1", "name": "checkout"}]}))
        )
    );
    assert!(matches!(saving.await.unwrap(), MonitorChanged::Changed));
    let row = db.store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(
        (row.name.as_str(), row.notification_group_ids.as_slice()),
        ("checkout", ["g2".to_owned()].as_slice())
    );

    // The route's save, read before the next move.
    hold(&mut holder).await;
    let moving = send(
        "POST",
        "/api/notification-groups/g2/move-and-delete".into(),
        json!({"toGroupIds": ["g3"]}),
    );
    db.until_waiting(&["advisory"], 1).await;
    let saving = send(
        "PUT",
        "/api/monitors/m1".into(),
        json!({"name": "checkout again"}),
    );
    db.until_waiting(&["transactionid", "tuple"], 1).await;
    assert!(!saving.is_finished());
    release(&mut holder).await;
    assert_eq!(moving.await.unwrap().status, 200);
    let saved = saving.await.unwrap();
    assert_eq!(
        saved.status,
        200,
        "{}",
        String::from_utf8_lossy(&saved.body)
    );
    let saved = saved.json().unwrap();
    assert_eq!(
        (&saved["name"], &saved["notificationGroupIds"]),
        (&json!("checkout again"), &json!(["g3"]))
    );
    let row = db.store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(
        (row.name.as_str(), row.notification_group_ids.as_slice()),
        ("checkout again", ["g3".to_owned()].as_slice())
    );
    drop(holder);
    db.finish().await;
}

/// A move and a group's edit that would together take a monitor past 20 receivers run one after
/// the other under the groups' guard, in either order: the second reads what the first saved and
/// is refused, and changes nothing.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_move_and_a_group_edit_that_would_pass_twenty_receivers_are_taken_in_turn() {
    for move_first in [true, false] {
        let db = TestDb::create("monitoring_move_meets_edit").await;
        let hooks = |prefix: &str, count: usize| -> Value {
            (1..=count)
                .map(|i| hook(&format!("https://{prefix}{i}.example.com/in")))
                .collect()
        };
        for (id, name, destinations) in [
            ("g1", "One", hooks("one", 1)),
            ("g2", "Two", hooks("two", 5)),
            ("g3", "Three", hooks("three", 15)),
        ] {
            db.store
                .create_group(group(id, name, destinations, at(0)))
                .await
                .unwrap();
        }
        // 16 receivers; 20 once One gives its place to Two's five, 21 if Two has a sixth.
        db.monitor("m1", "checkout", &["g1", "g3"], json!([])).await;
        db.pause_group_updates().await;
        let routes = router(InstallationKeys::new(api(&db).await), Limits::default());
        let admin = format!("Bearer {ADMIN_KEY}");
        let send = |method: &'static str, path: &'static str, body: Value| {
            let (routes, admin) = (routes.clone(), admin.clone());
            tokio::spawn(async move {
                send_json(&routes, method, path, body, &admin)
                    .await
                    .unwrap()
            })
        };
        let six: Vec<Value> = (1..=6)
            .map(|i| json!({"type": "webhook", "config": {"url": format!("https://two{i}.example.com/in")}}))
            .collect();
        let moving = || {
            send(
                "POST",
                "/api/notification-groups/g1/move-and-delete",
                json!({"toGroupIds": ["g2"]}),
            )
        };
        let editing = || {
            send(
                "PATCH",
                "/api/notification-groups/g2",
                json!({"destinations": six.clone()}),
            )
        };
        let mut holder = db.admin.acquire().await.unwrap();
        hold(&mut holder).await;
        // The first stops at its group's update, holding the guard; the second waits for the guard.
        let first = if move_first { moving() } else { editing() };
        db.until_waiting(&["advisory"], 1).await;
        let second = if move_first { editing() } else { moving() };
        db.until_waiting(&["advisory"], 2).await;
        assert!(!second.is_finished());
        release(&mut holder).await;
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        let body = |answer: &struct_api::conformance::Answer| {
            String::from_utf8_lossy(&answer.body).into_owned()
        };
        assert_eq!(first.status, 200, "{}", body(&first));
        assert_eq!(second.status, 409, "{}", body(&second));
        let row = db.store.monitor("m1").await.unwrap().unwrap();
        let two = db.store.group("g2").await.unwrap().unwrap();
        let one = db.store.group("g1").await.unwrap();
        if move_first {
            assert_eq!(
                second.json(),
                Some(
                    json!({"detail": "This change would make 'checkout' reach more than 20 \
                    receivers. Split the group or remove it from those monitors."})
                )
            );
            assert_eq!(row.notification_group_ids, ["g3", "g2"]);
            assert_eq!(two.destinations.len(), 5);
            assert!(one.is_none());
        } else {
            assert_eq!(
                second.json(),
                Some(
                    json!({"detail": "Moving would make 'checkout' reach more than 20 \
                    receivers. Pick other groups, or change those monitors first."})
                )
            );
            assert_eq!(row.notification_group_ids, ["g1", "g3"]);
            assert_eq!(two.destinations.len(), 6);
            assert!(one.is_some());
        }
        drop(holder);
        db.finish().await;
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn concurrent_creates_of_one_name_store_one_group() {
    let db = TestDb::create("monitoring_race").await;
    let store = Arc::new(db.store.clone());
    let mut tasks = Vec::new();
    for n in 0..8 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store
                .create_group(group(&format!("g{n}"), "On-call", json!([]), at(n)))
                .await
                .unwrap()
        }));
    }
    let mut created = 0;
    for task in tasks {
        if matches!(task.await.unwrap(), GroupCreated::Created(_)) {
            created += 1;
        }
    }
    assert_eq!(created, 1);
    assert_eq!(store.live_groups().await.unwrap().len(), 1);
    db.finish().await;
}

// ── Monitors ──

/// A monitor as the API writes it on create.
fn monitor_record(id: &str, name: &str, now: DateTime<Utc>) -> MonitorRecord {
    MonitorRecord {
        id: id.into(),
        name: name.into(),
        description: Some("p95 of checkout spans".into()),
        severity: "critical".into(),
        source_type: "condition".into(),
        source_config: json!({"kind": "condition", "document": {"version": 1,
            "queries": [{"name": "latency", "signal": "traces",
                         "filter": "service.name = 'checkout'"}]}}),
        evaluation_window_seconds: 300,
        cadence_seconds: 60,
        threshold: json!({"comparator": ">", "value": 0.5}),
        for_seconds: 120,
        recovery_for_seconds: 0,
        enabled: true,
        silenced_until: None,
        current_state: "inactive".into(),
        next_eval_at: now + chrono::Duration::milliseconds(17_250),
        last_evaluated_at: None,
        labels: json!({"team": "payments", "ünïcode": "✓"}),
        group_by_keys: vec!["service.name".into()],
        delivery_configs: vec![hook("https://m.example.com/z")],
        notification_group_ids: vec![],
        no_data_behavior: "ignore".into(),
        no_data_threshold_seconds: 600,
        group_expiry_seconds: 86_400,
        deleted_at: None,
        created_by: Some("token:admin".into()),
        updated_by: Some("token:admin".into()),
        created_at: now,
        updated_at: now,
        failed_checks_in_a_row: 0,
        last_check_error: None,
        unhealthy_since: None,
    }
}

async fn create(store: &PgMonitorStore, monitor: MonitorRecord) -> MonitorRecord {
    match store.create_monitor(monitor, None).await.unwrap() {
        MonitorCreated::Created(stored) => *stored,
        other => panic!("not created: {other:?}"),
    }
}

fn change<'a>(
    expected: &'a MonitorRecord,
    changed: MonitorRecord,
    now: DateTime<Utc>,
) -> MonitorChange<'a> {
    MonitorChange {
        expected,
        expected_updated_at: None,
        changed,
        groups: None,
        retire_holds: false,
        close: CloseFirings::None,
        now,
    }
}

impl TestDb {
    async fn revision(&self, id: &str) -> Option<String> {
        q_scalar::<Option<String>>(&format!(
            "SELECT evaluation_revision::text FROM {SCHEMA}.monitors WHERE id = $1"
        ))
        .bind(id)
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }

    /// An open firing, as the evaluator writes one.
    async fn firing(
        &self,
        id: &str,
        monitor: &str,
        state: &str,
        started: DateTime<Utc>,
        details: Value,
        dims: Value,
    ) {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_firings (id, monitor_id, state, started_at, \
             evaluation_details, group_dimensions, fingerprint) VALUES ($1, $2, $3, $4, $5, $6, $1)"
        ))
        .bind(id)
        .bind(monitor)
        .bind(state)
        .bind(started)
        .bind(details)
        .bind(dims)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// A receiver the evaluator reached about a firing.
    async fn sent(&self, monitor: &str, firing: &str, key: &str) {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_notifications (id, monitor_id, firing_id, fingerprint, \
             receiver_type, receiver_key, sent_at) VALUES ($1 || $2, $1, $2, $2, 'webhook', $3, now())"
        ))
        .bind(monitor)
        .bind(firing)
        .bind(key)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// `(id, state, ended, evaluation_details)` of a monitor's firings, by id.
    async fn firings(&self, monitor: &str) -> Vec<(String, String, Option<DateTime<Utc>>, Value)> {
        q_as(&format!(
            "SELECT id, state, ended_at, evaluation_details FROM {SCHEMA}.monitor_firings \
             WHERE monitor_id = $1 ORDER BY id"
        ))
        .bind(monitor)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    /// `(firing_id, action, status)` of every queued delivery, by firing.
    async fn deliveries(&self) -> Vec<(String, String, String)> {
        q_as(&format!(
            "SELECT firing_id, action, status FROM {SCHEMA}.monitor_delivery ORDER BY firing_id, action"
        ))
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn monitors_are_created_read_and_named_once() {
    let db = TestDb::create("monitoring_monitors").await;
    let store = &db.store;
    let first = monitor_record("m1", "Checkout latency", at(0));
    // Stored as given: secrets, unicode, microseconds; nothing stamps a revision on create.
    assert_eq!(create(store, first.clone()).await, first);
    assert_eq!(db.revision("m1").await, None);
    assert_eq!(store.monitor("m1").await.unwrap(), Some(first.clone()));
    assert_eq!(
        store.monitor_named("Checkout latency").await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(store.monitor("nope").await.unwrap(), None);
    assert!(matches!(
        store
            .create_monitor(monitor_record("m2", "Checkout latency", at(1)), None)
            .await
            .unwrap(),
        MonitorCreated::NameTaken
    ));
    // The largest no-data threshold the API takes is stored as it is (its column holds 32 bits).
    let largest = MonitorRecord {
        no_data_threshold_seconds: i64::from(i32::MAX),
        ..monitor_record("m3", "Search errors", at(2))
    };
    assert_eq!(create(store, largest.clone()).await, largest);
    assert_eq!(store.monitor("m3").await.unwrap(), Some(largest));
    let live = store.live_monitors().await.unwrap();
    assert_eq!(
        live.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m3", "m1"]
    );

    // Racing creates of one name store one monitor.
    let shared = Arc::new(store.clone());
    let mut tasks = Vec::new();
    for n in 0..8 {
        let store = shared.clone();
        tasks.push(tokio::spawn(async move {
            store
                .create_monitor(monitor_record(&format!("r{n}"), "Raced", at(10 + n)), None)
                .await
                .unwrap()
        }));
    }
    let mut created = 0;
    for task in tasks {
        if matches!(task.await.unwrap(), MonitorCreated::Created(_)) {
            created += 1;
        }
    }
    assert_eq!(created, 1);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_create_checks_the_live_groups_it_names_under_the_guard() {
    let db = TestDb::create("monitoring_monitor_groups").await;
    let store = &db.store;
    store
        .create_group(group("g1", "On-call", json!([]), at(0)))
        .await
        .unwrap();
    store
        .create_group(group("g2", "Gone", json!([]), at(0)))
        .await
        .unwrap();
    store.delete_group("g2", None, at(1)).await.unwrap();
    let mut monitor = monitor_record("m1", "Checkout latency", at(2));
    monitor.notification_group_ids = vec!["g1".into(), "g2".into(), "g1".into()];

    let seen = std::sync::Mutex::new(Vec::<String>::new());
    let refuse = |found: &[GroupRecord]| -> Result<Vec<String>, ApiError> {
        seen.lock()
            .unwrap()
            .extend(found.iter().map(|g| g.id.clone()));
        Err(ApiError::internal())
    };
    let refused = store
        .create_monitor(monitor.clone(), Some(&refuse))
        .await
        .unwrap();
    assert!(matches!(refused, MonitorCreated::Refused(e) if e.status.as_u16() == 500));
    // Live groups only, each once, in the order named; a refusal stores nothing.
    assert_eq!(*seen.lock().unwrap(), ["g1"]);
    assert_eq!(store.monitor("m1").await.unwrap(), None);

    let keep = |found: &[GroupRecord]| -> Result<Vec<String>, ApiError> {
        Ok(found.iter().map(|g| g.id.clone()).collect())
    };
    let stored = match store.create_monitor(monitor, Some(&keep)).await.unwrap() {
        MonitorCreated::Created(stored) => stored,
        other => panic!("not created: {other:?}"),
    };
    assert_eq!(stored.notification_group_ids, ["g1"]);
    assert_eq!(
        store.group_monitor_counts().await.unwrap().get("g1"),
        Some(&1)
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn an_update_writes_what_the_api_owns_and_keeps_what_the_evaluator_wrote() {
    let db = TestDb::create("monitoring_monitor_update").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET current_state = 'firing', last_evaluated_at = $2, \
         failed_checks_in_a_row = 2, last_check_error = 'timeout', unhealthy_since = $2 \
         WHERE id = $1"
    ))
    .bind("m1")
    .bind(at(30))
    .execute(&db.admin)
    .await
    .unwrap();
    // The evaluator's own write stamps nothing: none of the columns it watches changed.
    assert_eq!(db.revision("m1").await, None);
    let read = store.monitor("m1").await.unwrap().unwrap();

    // A rename changes no column the evaluator checks with: no new revision.
    let mut renamed = read.clone();
    renamed.name = "Checkout p95".into();
    renamed.updated_by = Some("token:k2".into());
    let MonitorChanged::Updated(after_rename) = store
        .update_monitor("m1", change(&read, renamed, at(40)))
        .await
        .unwrap()
    else {
        panic!("not updated");
    };
    let after_rename = *after_rename;
    assert_eq!(after_rename.name, "Checkout p95");
    assert_eq!(after_rename.updated_at, at(40));
    assert_eq!(after_rename.updated_by.as_deref(), Some("token:k2"));
    assert_eq!(after_rename.current_state, "firing");
    assert_eq!(after_rename.last_evaluated_at, Some(at(30)));
    assert_eq!(after_rename.failed_checks_in_a_row, 2);
    assert_eq!(after_rename.last_check_error.as_deref(), Some("timeout"));
    assert_eq!(after_rename.unhealthy_since, Some(at(30)));
    assert_eq!(db.revision("m1").await, None);

    // A threshold change does.
    let mut raised = after_rename.clone();
    raised.threshold = json!({"comparator": ">", "value": 0.75});
    store
        .update_monitor("m1", change(&after_rename, raised.clone(), at(41)))
        .await
        .unwrap();
    let stamped = db.revision("m1").await;
    assert!(stamped.is_some());
    // So does a change of the group keys, but not the same keys written again.
    let mut same = raised.clone();
    same.description = Some("again".into());
    store
        .update_monitor("m1", change(&raised, same.clone(), at(42)))
        .await
        .unwrap();
    assert_eq!(db.revision("m1").await, stamped);

    // A change worked out from an older read is refused, and changes nothing.
    let mut stale = read.clone();
    stale.description = Some("stale".into());
    assert!(matches!(
        store
            .update_monitor("m1", change(&read, stale, at(43)))
            .await
            .unwrap(),
        MonitorChanged::Changed
    ));
    // A change naming the updatedAt its caller read is refused once the monitor was saved since,
    // even when no authoring column moved; at the stored updatedAt it applies.
    let held_at = |at_time, changed| MonitorChange {
        expected_updated_at: Some(at_time),
        ..change(&same, changed, at(42))
    };
    let mut described = same.clone();
    described.description = Some("named".into());
    assert!(matches!(
        store
            .update_monitor("m1", held_at(at(41), described))
            .await
            .unwrap(),
        MonitorChanged::Changed
    ));
    assert!(matches!(
        store
            .update_monitor("m1", held_at(at(42), same.clone()))
            .await
            .unwrap(),
        MonitorChanged::Updated(_)
    ));
    // Another live monitor's name is taken; an unknown monitor is not found.
    let mut clash = same.clone();
    clash.name = "Search errors".into();
    assert!(matches!(
        store
            .update_monitor("m1", change(&same, clash, at(44)))
            .await
            .unwrap(),
        MonitorChanged::NameTaken
    ));
    assert!(matches!(
        store
            .update_monitor("nope", change(&same, same.clone(), at(44)))
            .await
            .unwrap(),
        MonitorChanged::NotFound
    ));
    assert_eq!(
        store
            .monitor("m1")
            .await
            .unwrap()
            .unwrap()
            .description
            .as_deref(),
        Some("again")
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn turning_a_monitor_off_closes_its_firings_and_queues_announced_all_clears() {
    let db = TestDb::create("monitoring_monitor_disable").await;
    let store = &db.store;
    let read = create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing(
        "f1",
        "m1",
        "firing",
        at(10),
        json!({"value": 0.9}),
        json!({"service.name": "a"}),
    )
    .await;
    db.firing(
        "f2",
        "m1",
        "pending",
        at(11),
        json!({}),
        json!({"service.name": "b"}),
    )
    .await;
    db.firing("f3", "m1", "no_data", at(12), json!({}), json!({}))
        .await;
    db.firing("f4", "m1", "unhealthy", at(13), json!({}), json!({}))
        .await;
    db.firing(
        "f5",
        "m1",
        "firing",
        at(1),
        json!({}),
        json!({"service.name": "c"}),
    )
    .await;
    q(&format!(
        "UPDATE {SCHEMA}.monitor_firings SET state = 'resolved', ended_at = $1 WHERE id = 'f5'"
    ))
    .bind(at(5))
    .execute(&db.admin)
    .await
    .unwrap();
    db.sent("m1", "f1", "webhook:https://m.example.com/z:firing")
        .await;
    db.sent("m1", "f2", "webhook:https://m.example.com/z:resolved")
        .await;
    db.sent("m1", "f5", "webhook:https://m.example.com/z:firing")
        .await;

    let mut off = read.clone();
    off.enabled = false;
    let now = at(60);
    let MonitorChanged::Updated(stored) = store
        .update_monitor(
            "m1",
            MonitorChange {
                close: CloseFirings::All {
                    reason: "monitor_disabled",
                },
                ..change(&read, off, now)
            },
        )
        .await
        .unwrap()
    else {
        panic!("not updated");
    };
    assert!(!stored.enabled);
    assert_eq!(stored.current_state, "resolved");
    assert_eq!(stored.last_evaluated_at, Some(now));
    assert_eq!(stored.next_eval_at, now + chrono::Duration::seconds(60));
    assert_eq!(
        db.firings("m1").await,
        vec![
            (
                "f1".into(),
                "resolved".into(),
                Some(now),
                json!({"value": 0.9, "resolved_reason": "monitor_disabled"})
            ),
            (
                "f2".into(),
                "resolved".into(),
                Some(now),
                json!({"resolved_reason": "monitor_disabled"})
            ),
            (
                "f3".into(),
                "no_data".into(),
                Some(now),
                json!({"closed_reason": "monitor_disabled"})
            ),
            (
                "f4".into(),
                "resolved".into(),
                Some(now),
                json!({"resolved_reason": "monitor_disabled"})
            ),
            ("f5".into(), "resolved".into(), Some(at(5)), json!({})),
        ]
    );
    // Only the firing a receiver was paged about owes an all-clear.
    assert_eq!(
        db.deliveries().await,
        vec![("f1".into(), "DISPATCH_RESOLVED".into(), "pending".into())]
    );
    assert!(db.revision("m1").await.is_some());

    // Deleting it afterwards closes nothing more and queues nothing twice.
    assert!(store.delete_monitor("m1", at(70)).await.unwrap());
    assert_eq!(db.deliveries().await.len(), 1);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_change_of_group_keys_closes_the_other_groups_and_works_the_state_out_again() {
    let db = TestDb::create("monitoring_monitor_regroup").await;
    let store = &db.store;
    let read = create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing(
        "f1",
        "m1",
        "pending",
        at(10),
        json!({}),
        json!({"region": "eu"}),
    )
    .await;
    db.firing(
        "f2",
        "m1",
        "firing",
        at(11),
        json!({}),
        json!({"service.name": "a"}),
    )
    .await;
    db.firing(
        "f3",
        "m1",
        "firing",
        at(12),
        json!({"no_data_alert": true}),
        json!({"region": "us"}),
    )
    .await;
    db.sent("m1", "f1", "webhook:https://m.example.com/z:firing")
        .await;
    let mut regrouped = read.clone();
    regrouped.group_by_keys = vec!["service.name".into()];
    regrouped.description = Some("by service".into());
    let now = at(60);
    let MonitorChanged::Updated(stored) = store
        .update_monitor(
            "m1",
            MonitorChange {
                close: CloseFirings::OutsideKeys {
                    keys: vec!["service.name".into()],
                    reason: "monitor_grouping_changed",
                },
                ..change(&read, regrouped, now)
            },
        )
        .await
        .unwrap()
    else {
        panic!("not updated");
    };
    let firings = db.firings("m1").await;
    assert_eq!(firings[0].1, "resolved");
    assert_eq!(
        firings[0].3,
        json!({"resolved_reason": "monitor_grouping_changed"})
    );
    // A group with the new keys, and a no-data alert, stay open.
    assert_eq!((firings[1].1.as_str(), firings[1].2), ("firing", None));
    assert_eq!((firings[2].1.as_str(), firings[2].2), ("firing", None));
    assert_eq!(stored.current_state, "firing");
    assert_eq!(stored.last_evaluated_at, Some(now));
    assert_eq!(
        db.deliveries().await,
        vec![("f1".into(), "DISPATCH_RESOLVED".into(), "pending".into())]
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn ending_the_recovery_hold_clears_each_open_firings_marker() {
    let db = TestDb::create("monitoring_monitor_holds").await;
    let store = &db.store;
    let mut held = monitor_record("m1", "Checkout latency", at(0));
    held.recovery_for_seconds = 300;
    create(store, held).await;
    let marker = json!({"value": 1, "recovery": {"since": "2027-01-15T08:00:00+00:00", "clear_seconds": 30}});
    db.firing("f1", "m1", "firing", at(10), marker, json!({}))
        .await;
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET current_state = 'recovering' WHERE id = 'm1'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    let read = store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(read.recovery_for_seconds, 300);
    let mut cleared = read.clone();
    cleared.recovery_for_seconds = 0;
    let MonitorChanged::Updated(stored) = store
        .update_monitor(
            "m1",
            MonitorChange {
                retire_holds: true,
                ..change(&read, cleared, at(60))
            },
        )
        .await
        .unwrap()
    else {
        panic!("not updated");
    };
    assert_eq!(stored.current_state, "firing");
    let firings = db.firings("m1").await;
    assert_eq!(firings[0].3, json!({"value": 1, "recovery": null}));
    assert_eq!(firings[0].2, None);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn deleting_a_monitor_closes_its_firings_and_frees_its_name() {
    let db = TestDb::create("monitoring_monitor_delete").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.sent("m1", "f1", "webhook:https://m.example.com/z:firing")
        .await;
    assert!(store.delete_monitor("m1", at(60)).await.unwrap());
    assert!(!store.delete_monitor("m1", at(61)).await.unwrap());
    assert_eq!(store.monitor("m1").await.unwrap(), None);
    assert!(store.live_monitors().await.unwrap().is_empty());
    let firings = db.firings("m1").await;
    assert_eq!(
        (firings[0].1.as_str(), firings[0].2, &firings[0].3),
        (
            "resolved",
            Some(at(60)),
            &json!({"resolved_reason": "monitor_deleted"})
        )
    );
    assert_eq!(
        db.deliveries().await,
        vec![("f1".into(), "DISPATCH_RESOLVED".into(), "pending".into())]
    );
    // The row stays, marked deleted and stamped as written at the delete, and its name is free
    // again.
    let (deleted, updated): (Option<DateTime<Utc>>, DateTime<Utc>) = q_as(&format!(
        "SELECT deleted_at, updated_at FROM {SCHEMA}.monitors WHERE id = 'm1'"
    ))
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!((deleted, updated), (Some(at(60)), at(60)));
    create(store, monitor_record("m2", "Checkout latency", at(70))).await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_silence_is_mirrored_on_the_monitor_and_ends_early_when_lifted() {
    let db = TestDb::create("monitoring_monitor_silence").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    let silence = SilenceRecord {
        id: "s1".into(),
        monitor_id: "m1".into(),
        silenced_until: at(3_600),
        reason: Some("deploy".into()),
        created_by: Some("token:admin".into()),
        created_at: at(10),
        updated_at: at(10),
    };
    assert_eq!(
        store
            .silence_monitor(silence.clone(), Some("token:admin".into()))
            .await
            .unwrap(),
        SilenceChanged::Done(silence.clone())
    );
    let muted = store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(muted.silenced_until, Some(at(3_600)));
    assert_eq!(muted.updated_at, at(10));
    assert_eq!(
        store
            .silence_monitor(
                SilenceRecord {
                    monitor_id: "nope".into(),
                    ..silence
                },
                None
            )
            .await
            .unwrap(),
        SilenceChanged::NotFound
    );

    assert_eq!(
        store.unsilence_monitor("m1", at(20)).await.unwrap(),
        SilenceChanged::Done(true)
    );
    let ended: DateTime<Utc> = q_scalar(&format!(
        "SELECT silenced_until FROM {SCHEMA}.monitor_silences WHERE id = 's1'"
    ))
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!(ended, at(20));
    assert_eq!(
        store.monitor("m1").await.unwrap().unwrap().silenced_until,
        None
    );
    assert_eq!(
        store.unsilence_monitor("m1", at(21)).await.unwrap(),
        SilenceChanged::Done(false)
    );
    assert_eq!(
        store.unsilence_monitor("nope", at(21)).await.unwrap(),
        SilenceChanged::NotFound
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn firings_are_listed_newest_first_for_live_monitors() {
    let db = TestDb::create("monitoring_firings").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    create(store, monitor_record("m3", "Gone", at(0))).await;
    db.firing("a", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.firing("b", "m1", "pending", at(20), json!({}), json!({}))
        .await;
    db.firing("c", "m2", "firing", at(20), json!({}), json!({}))
        .await;
    db.firing("d", "m3", "firing", at(30), json!({}), json!({}))
        .await;
    q(&format!(
        "UPDATE {SCHEMA}.monitor_firings SET state = 'resolved', ended_at = $1 WHERE id = 'a'"
    ))
    .bind(at(15))
    .execute(&db.admin)
    .await
    .unwrap();
    store.delete_monitor("m3", at(40)).await.unwrap();

    let ids = |firings: Vec<FiringRecord>| firings.into_iter().map(|f| f.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.monitor_firings("m1", 10, 0).await.unwrap()),
        ["b", "a"]
    );
    assert_eq!(ids(store.monitor_firings("m1", 1, 1).await.unwrap()), ["a"]);
    // A deleted monitor's firings still list by its id.
    assert_eq!(
        ids(store.monitor_firings("m3", 10, 0).await.unwrap()),
        ["d"]
    );

    let query = |monitor_id: Option<&str>, open_only, since, limit, offset| FiringQuery {
        monitor_id: monitor_id.map(Into::into),
        open_only,
        since,
        limit,
        offset,
        ..FiringQuery::default()
    };
    let listed = |rows: Vec<ListedFiring>| {
        rows.into_iter()
            .map(|row| format!("{}:{}", row.firing.id, row.monitor_name))
            .collect::<Vec<_>>()
    };
    // Same start: the larger id first. A deleted monitor's firings are left out.
    assert_eq!(
        listed(
            store
                .recent_firings(&query(None, false, None, 10, 0))
                .await
                .unwrap()
        ),
        [
            "c:Search errors",
            "b:Checkout latency",
            "a:Checkout latency"
        ]
    );
    assert_eq!(
        listed(
            store
                .recent_firings(&query(None, true, None, 10, 0))
                .await
                .unwrap()
        ),
        ["c:Search errors", "b:Checkout latency"]
    );
    assert_eq!(
        listed(
            store
                .recent_firings(&query(Some("m1"), false, Some(at(11)), 10, 0))
                .await
                .unwrap()
        ),
        ["b:Checkout latency"]
    );
    assert_eq!(
        listed(
            store
                .recent_firings(&query(None, false, None, 1, 1))
                .await
                .unwrap()
        ),
        ["b:Checkout latency"]
    );
    // `until` bounds when a firing started, that time included, alone or with `since`.
    let until = |until, since| FiringQuery {
        until: Some(until),
        ..query(None, false, since, 10, 0)
    };
    assert_eq!(
        listed(store.recent_firings(&until(at(19), None)).await.unwrap()),
        ["a:Checkout latency"]
    );
    assert_eq!(
        listed(store.recent_firings(&until(at(20), None)).await.unwrap()),
        [
            "c:Search errors",
            "b:Checkout latency",
            "a:Checkout latency"
        ]
    );
    assert_eq!(
        listed(
            store
                .recent_firings(&until(at(20), Some(at(20))))
                .await
                .unwrap()
        ),
        ["c:Search errors", "b:Checkout latency"]
    );
    assert_eq!(
        listed(store.recent_firings(&until(at(9), None)).await.unwrap()),
        Vec::<String>::new()
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn band_summaries_count_groups_and_the_oldest_training_per_version() {
    let db = TestDb::create("monitoring_bands").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    for (group_key, slot, version, trained) in [
        ("a", 0, "v1", at(100)),
        ("a", 1, "v1", at(50)),
        ("b", 0, "v1", at(200)),
        ("a", 2, "v2", at(300)),
    ] {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_anomaly_bands (monitor_id, group_key, slot, \
             monitor_version, center, spread, model, samples, trained_at) \
             VALUES ('m1', $1, $2, $3, 1.0, 0.1, 'seasonal', 50, $4)"
        ))
        .bind(group_key)
        .bind(slot as i16)
        .bind(version)
        .bind(trained)
        .execute(&db.admin)
        .await
        .unwrap();
    }
    let summaries = store
        .band_summaries(&["m1".into(), "m2".into()])
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    let summary = &summaries["m1"];
    assert_eq!(summary.oldest_trained_at["v1"], at(50));
    assert_eq!(summary.oldest_trained_at["v2"], at(300));
    assert_eq!(summary.groups["v1"], 2);
    assert_eq!(summary.groups["v2"], 1);
    assert!(store.band_summaries(&[]).await.unwrap().is_empty());
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn review_facts_read_the_firings_of_90_days_and_the_open_ones() {
    let db = TestDb::create("monitoring_review").await;
    let store = &db.store;
    for (id, name) in [("m1", "Checkout"), ("m2", "Search"), ("m3", "Gone")] {
        create(store, monitor_record(id, name, at(0))).await;
    }
    let day = 86_400;
    let now = at(400 * day);
    let ago = |days: i64| now - chrono::Duration::days(days);
    let errors = json!([{"kind": "webhook", "category": "permanent", "reason": "x", "at": "x"}]);
    for (id, monitor, state, started, ended, details) in [
        // Fired: open, closed this week, closed 30 days ago.
        ("a", "m1", "firing", ago(1), None, json!({})),
        ("b", "m1", "resolved", ago(2), Some(ago(1)), json!({})),
        ("c", "m1", "resolved", ago(30), Some(ago(29)), json!({})),
        // Not fired: pending, an unhealthy episode (the key alone marks it), a data gap.
        ("d", "m1", "pending", ago(0), None, json!({})),
        (
            "e",
            "m1",
            "resolved",
            ago(1),
            Some(ago(1)),
            json!({"unhealthy": false}),
        ),
        ("f", "m1", "no_data", ago(1), Some(ago(1)), json!({})),
        // Started before the 90 days and closed this week: only its delivery problems count.
        (
            "g",
            "m1",
            "resolved",
            ago(200),
            Some(ago(3)),
            json!({"notification_errors": errors}),
        ),
        // Closed before the week, with problems: not read.
        (
            "h",
            "m1",
            "resolved",
            ago(20),
            Some(ago(10)),
            json!({"notification_errors": errors}),
        ),
        // Outside the scan altogether.
        ("i", "m2", "resolved", ago(100), Some(ago(99)), json!({})),
        // A deleted monitor's firing counts too.
        ("j", "m3", "firing", ago(1), None, json!({})),
    ] {
        db.firing(id, monitor, state, started, details, json!({}))
            .await;
        if let Some(ended) = ended {
            q(&format!(
                "UPDATE {SCHEMA}.monitor_firings SET ended_at = $1 WHERE id = $2"
            ))
            .bind(ended)
            .bind(id)
            .execute(&db.admin)
            .await
            .unwrap();
        }
    }
    // Deleted as the evaluator may still find it, its firing left open.
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET deleted_at = $1 WHERE id = 'm3'"
    ))
    .bind(ago(0))
    .execute(&db.admin)
    .await
    .unwrap();

    let facts = store.review_facts(ago(7), ago(90)).await.unwrap();
    assert_eq!(facts.keys().collect::<Vec<_>>(), ["m1", "m3"]);
    let m1 = &facts["m1"];
    assert_eq!(
        (m1.fired_week, m1.last_fired, m1.open),
        (2, Some(ago(1)), 1)
    );
    assert_eq!(m1.errors, vec![errors]);
    assert_eq!((facts["m3"].fired_week, facts["m3"].open), (1, 1));

    let last = store
        .last_fired(&["m1".into(), "m2".into(), "nope".into()])
        .await
        .unwrap();
    assert_eq!(last.len(), 2);
    assert_eq!((last["m1"], last["m2"]), (ago(1), ago(100)));
    assert!(store.last_fired(&[]).await.unwrap().is_empty());
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_check_reads_a_monitor_s_bands_of_one_version_and_its_row_cursor() {
    let db = TestDb::create("monitoring_check_inputs").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    for (monitor, group_key, slot, version, center) in [
        ("m1", "b", 3, "v1", 2.5),
        ("m1", "a", 7, "v1", 1.5),
        ("m1", "a", 2, "v1", 1.0),
        ("m1", "a", 5, "v2", 9.0),
        ("m2", "a", 2, "v1", 4.0),
    ] {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_anomaly_bands (monitor_id, group_key, slot, \
             monitor_version, center, spread, model, samples, trained_at) \
             VALUES ($1, $2, $3, $4, $5, 0.25, 'recent', 12, $6)"
        ))
        .bind(monitor)
        .bind(group_key)
        .bind(slot as i16)
        .bind(version)
        .bind(center)
        .bind(at(60))
        .execute(&db.admin)
        .await
        .unwrap();
    }
    let bands = store.anomaly_bands("m1", "v1").await.unwrap();
    let read: Vec<(&str, i64, f64)> = bands
        .iter()
        .map(|b| (b.group_key.as_str(), b.slot, b.center))
        .collect();
    assert_eq!(read, [("a", 2, 1.0), ("a", 7, 1.5), ("b", 3, 2.5)]);
    let first = &bands[0];
    assert_eq!(
        (first.monitor_id.as_str(), first.monitor_version.as_str()),
        ("m1", "v1")
    );
    assert_eq!((first.spread, first.model.as_str()), (0.25, "recent"));
    assert_eq!((first.samples, first.trained_at), (12, at(60)));
    assert!(store.anomaly_bands("m1", "v3").await.unwrap().is_empty());

    assert_eq!(store.row_cursor("m1").await.unwrap(), None);
    for (monitor, at_us, hash) in [
        ("m1", 1_780_000_000_123_456_i64, Some("v2:abc")),
        ("m2", 1_780_000_001_000_000_i64, None),
    ] {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_row_cursors (monitor_id, ingested_at_us, row_hash) \
             VALUES ($1, $2, $3)"
        ))
        .bind(monitor)
        .bind(at_us)
        .bind(hash)
        .execute(&db.admin)
        .await
        .unwrap();
    }
    assert_eq!(
        store.row_cursor("m1").await.unwrap(),
        Some(RowCursorRecord {
            ingested_at_us: 1_780_000_000_123_456,
            row_hash: Some("v2:abc".into()),
        })
    );
    assert_eq!(
        store.row_cursor("m2").await.unwrap(),
        Some(RowCursorRecord {
            ingested_at_us: 1_780_000_001_000_000,
            row_hash: None,
        })
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_firing_resolved_by_hand_closes_alone_and_queues_its_all_clear() {
    let db = TestDb::create("monitoring_resolve").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    db.firing(
        "f-eu",
        "m1",
        "firing",
        at(10),
        json!({"value": 2}),
        json!({"region": "eu"}),
    )
    .await;
    db.firing(
        "f-us",
        "m1",
        "firing",
        at(11),
        json!({}),
        json!({"region": "us"}),
    )
    .await;
    db.firing(
        "f-gap",
        "m1",
        "no_data",
        at(12),
        json!({"triggered_alert": true, "alerted_at": "x"}),
        json!({}),
    )
    .await;
    db.firing(
        "f-silent",
        "m1",
        "firing",
        at(13),
        json!({"no_data_alert": true}),
        json!({}),
    )
    .await;
    db.firing(
        "f-sick",
        "m1",
        "unhealthy",
        at(14),
        json!({"unhealthy": {"error": "timeout"}}),
        json!({}),
    )
    .await;
    db.firing("f-other", "m2", "firing", at(15), json!({}), json!({}))
        .await;
    db.sent("m1", "f-eu", "webhook:https://m.example.com/z:firing")
        .await;
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET current_state = 'firing', last_evaluated_at = $1 WHERE id = 'm1'"
    ))
    .bind(at(20))
    .execute(&db.admin)
    .await
    .unwrap();
    let manual = |by: &str| json!({"resolved_reason": "manual", "resolved_by": by});

    let resolved = store
        .resolve_firing("m1", "f-eu", manual("token:admin"), at(60))
        .await
        .unwrap();
    let FiringResolved::Resolved(closed) = resolved else {
        panic!("not resolved: {resolved:?}");
    };
    assert_eq!(
        (closed.state.as_str(), closed.ended_at),
        ("resolved", Some(at(60)))
    );
    assert_eq!(
        closed.evaluation_details,
        json!({"value": 2, "resolved_reason": "manual", "resolved_by": "token:admin"})
    );
    // Another group still fires: the monitor's state stays firing, its last check moves to now.
    let monitor = store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(monitor.current_state, "firing");
    assert_eq!(monitor.last_evaluated_at, Some(at(60)));
    assert_eq!(
        db.deliveries().await,
        vec![("f-eu".into(), "DISPATCH_RESOLVED".into(), "pending".into())]
    );
    // Closed already, of another monitor, of no monitor.
    assert!(matches!(
        store.resolve_firing("m1", "f-eu", manual("x"), at(61)).await.unwrap(),
        FiringResolved::AlreadyClosed(firing) if firing.ended_at == Some(at(60))
    ));
    assert!(matches!(
        store
            .resolve_firing("m1", "f-other", manual("x"), at(61))
            .await
            .unwrap(),
        FiringResolved::NotFound
    ));
    assert!(matches!(
        store
            .resolve_firing("nope", "f-eu", manual("x"), at(61))
            .await
            .unwrap(),
        FiringResolved::NotFound
    ));

    // A no-data alert acknowledges the open no-data range so another full gap alerts again.
    store
        .resolve_firing("m1", "f-silent", manual("token:admin"), at(70))
        .await
        .unwrap();
    let firings = db.firings("m1").await;
    let gap = firings.iter().find(|f| f.0 == "f-gap").unwrap();
    assert_eq!(gap.2, None);
    assert_eq!(
        gap.3,
        json!({"alerted_at": "x", "acknowledged_at": "2027-01-15T08:01:10.123456+00:00"})
    );

    // An unhealthy episode's notice closes without touching the monitor's state or schedule.
    q(&format!(
        "UPDATE {SCHEMA}.monitors SET current_state = 'pending' WHERE id = 'm1'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    store
        .resolve_firing("m1", "f-sick", manual("token:admin"), at(80))
        .await
        .unwrap();
    let monitor = store.monitor("m1").await.unwrap().unwrap();
    assert_eq!(monitor.current_state, "pending");
    assert_eq!(monitor.last_evaluated_at, Some(at(70)));
    assert_eq!(db.deliveries().await.len(), 1);
    db.finish().await;
}

// ── A firing's message queued again ──

/// One `monitor_delivery` row of a firing, as the evaluator's queue reads it: id, action, status,
/// attempts, last error, whether any lease column is set, whether it is finished, whether it was
/// queued within the last minute, and whether it is due.
type DeliveryRow = (
    String,
    String,
    String,
    i32,
    Option<String>,
    bool,
    bool,
    bool,
    bool,
);

impl TestDb {
    /// A delivery row of a firing, with `rest` setting its other columns (`attempts = 3, ...`).
    async fn queue(&self, id: &str, firing: &str, action: &str, status: &str, rest: &str) {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status) \
             SELECT $1, monitor_id, id, $3, $4 FROM {SCHEMA}.monitor_firings WHERE id = $2"
        ))
        .bind(id)
        .bind(firing)
        .bind(action)
        .bind(status)
        .execute(&self.admin)
        .await
        .unwrap();
        if !rest.is_empty() {
            q(&format!(
                "UPDATE {SCHEMA}.monitor_delivery SET {rest} WHERE id = $1"
            ))
            .bind(id)
            .execute(&self.admin)
            .await
            .unwrap();
        }
    }

    /// A ledger row an hour old: the receiver `key` (`<receiver>:<bucket>`) was sent the firing.
    async fn reached(&self, firing: &str, key: &str) {
        q(&format!(
            "INSERT INTO {SCHEMA}.monitor_notifications (id, monitor_id, firing_id, fingerprint, \
             receiver_type, receiver_key, sent_at) SELECT gen_random_uuid()::text, monitor_id, id, \
             fingerprint, 'webhook', $2, now() - interval '1 hour' \
             FROM {SCHEMA}.monitor_firings WHERE id = $1"
        ))
        .bind(firing)
        .bind(key)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// Close a firing as the evaluator or a person closes it.
    async fn close(&self, firing: &str, reason: &str) {
        q(&format!(
            "UPDATE {SCHEMA}.monitor_firings SET state = 'resolved', ended_at = now() - interval '5 minutes', \
             evaluation_details = jsonb_build_object('resolved_reason', $2::text) WHERE id = $1"
        ))
        .bind(firing)
        .bind(reason)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    async fn delivery_rows(&self, firing: &str) -> Vec<DeliveryRow> {
        q_as(&format!(
            "SELECT id, action, status, attempts, last_error_kind, \
             (lease_owner IS NOT NULL OR lease_token IS NOT NULL OR lease_until IS NOT NULL), \
             finished_at IS NOT NULL, created_at > clock_timestamp() - interval '1 minute', \
             next_attempt_at <= clock_timestamp() \
             FROM {SCHEMA}.monitor_delivery WHERE firing_id = $1 ORDER BY action, id"
        ))
        .bind(firing)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    async fn ledger(&self, firing: &str) -> Vec<String> {
        q_scalar(&format!(
            "SELECT receiver_key FROM {SCHEMA}.monitor_notifications WHERE firing_id = $1 \
             ORDER BY receiver_key"
        ))
        .bind(firing)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }
}

/// A row pending again from its first attempt, due now, its 24 hours counted from now.
fn rearmed(id: &str, action: &str) -> DeliveryRow {
    (
        id.into(),
        action.into(),
        "pending".into(),
        0,
        None,
        false,
        false,
        true,
        true,
    )
}

fn queued_action(redispatched: FiringRedispatched) -> &'static str {
    match redispatched {
        FiringRedispatched::Queued { action, .. } => action,
        other => panic!("not queued: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_redispatch_queues_an_open_firings_page_again_for_every_receiver() {
    let db = TestDb::create("monitoring_redispatch_open").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({"value": 2}), json!({}))
        .await;
    db.firing("f2", "m1", "firing", at(11), json!({}), json!({}))
        .await;
    // f1's page reached two receivers long ago, after three attempts; a reminder of it is retrying
    // behind an old lease that ran out. f2's page reached one receiver.
    db.queue(
        "d-page",
        "f1",
        "DISPATCH_FIRING",
        "delivered",
        "attempts = 3, last_error_kind = 'webhook_5xx', lease_owner = 'evaluator-a', \
         lease_token = gen_random_uuid(), lease_until = now() - interval '2 days', \
         finished_at = now() - interval '2 days', created_at = now() - interval '2 days', \
         next_attempt_at = now() - interval '2 days'",
    )
    .await;
    db.queue(
        "d-reminder",
        "f1",
        "DISPATCH_REPEAT",
        "pending",
        "attempts = 2, lease_owner = 'evaluator-b', lease_token = gen_random_uuid(), \
         lease_until = now() - interval '1 minute', next_attempt_at = now() + interval '10 minutes', \
         created_at = now() - interval '1 hour'",
    )
    .await;
    db.queue(
        "d-page-2",
        "f2",
        "DISPATCH_FIRING",
        "delivered",
        "attempts = 1, finished_at = now() - interval '8 days'",
    )
    .await;
    db.reached("f1", "webhook:aaaaaaaaaaaaaaaa:firing").await;
    db.reached("f1", "webhook:bbbbbbbbbbbbbbbb:firing").await;
    db.reached("f2", "webhook:aaaaaaaaaaaaaaaa:firing").await;

    let redispatched = store.redispatch_firing("m1", "f1", at(100)).await.unwrap();
    let FiringRedispatched::Queued { firing, action } = redispatched else {
        panic!("not queued: {redispatched:?}");
    };
    assert_eq!(action, "DISPATCH_FIRING");
    assert_eq!(
        (firing.id.as_str(), firing.state.as_str(), firing.ended_at),
        ("f1", "firing", None)
    );
    // The page's row is pending again as from its first attempt; the reminder that would have gone
    // first is dropped, finished as the evaluator finishes a dropped row.
    assert_eq!(
        db.delivery_rows("f1").await,
        vec![
            rearmed("d-page", "DISPATCH_FIRING"),
            (
                "d-reminder".into(),
                "DISPATCH_REPEAT".into(),
                "dropped".into(),
                2,
                Some("superseded_by_redispatch".into()),
                false,
                true,
                false,
                false
            ),
        ]
    );
    // The ledger is as it was: both receivers were told an hour before the row's new `created_at`,
    // so the evaluator pages both again, and both stay owed the all-clear. The firing is as it was.
    assert_eq!(
        db.ledger("f1").await,
        [
            "webhook:aaaaaaaaaaaaaaaa:firing",
            "webhook:bbbbbbbbbbbbbbbb:firing"
        ]
    );
    assert_eq!(db.ledger("f2").await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);
    assert_eq!(
        db.firings("m1").await[0],
        ("f1".into(), "firing".into(), None, json!({"value": 2}))
    );

    // Called again before the evaluator took it: the same one row, pending.
    assert_eq!(
        queued_action(store.redispatch_firing("m1", "f1", at(101)).await.unwrap()),
        "DISPATCH_FIRING"
    );
    assert_eq!(
        db.delivery_rows("f1").await[0],
        rearmed("d-page", "DISPATCH_FIRING")
    );
    assert_eq!(db.delivery_rows("f1").await.len(), 2);

    // Housekeeping deleted the finished row: a new one is queued.
    q(&format!(
        "DELETE FROM {SCHEMA}.monitor_delivery WHERE firing_id = 'f2'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    queued_action(store.redispatch_firing("m1", "f2", at(102)).await.unwrap());
    let rows = db.delivery_rows("f2").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "DISPATCH_FIRING");
    assert_eq!(rows[0].0.len(), 36, "a new id: {:?}", rows[0]);
    assert_eq!(rows[0], rearmed(&rows[0].0, "DISPATCH_FIRING"));
    assert_eq!(db.ledger("f2").await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);

    // An open firing in another state (a pending one, which never paged) is queued as a page too.
    db.firing("f3", "m1", "pending", at(12), json!({}), json!({}))
        .await;
    assert_eq!(
        queued_action(store.redispatch_firing("m1", "f3", at(103)).await.unwrap()),
        "DISPATCH_FIRING"
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_redispatch_leaves_a_send_in_flight_alone() {
    let db = TestDb::create("monitoring_redispatch_lease").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.reached("f1", "webhook:aaaaaaaaaaaaaaaa:firing").await;
    // An evaluator holds the page's row: its send is in flight.
    db.queue(
        "d-page",
        "f1",
        "DISPATCH_FIRING",
        "pending",
        "attempts = 1, lease_owner = 'evaluator-a', \
         lease_token = '00000000-0000-4000-8000-000000000001', \
         lease_until = clock_timestamp() + interval '60 seconds'",
    )
    .await;
    let lease = |db: &TestDb| {
        let admin = db.admin.clone();
        async move {
            q_as::<(i32, Option<String>, Option<String>, bool)>(&format!(
                "SELECT attempts, lease_owner, lease_token::text, lease_until > clock_timestamp() \
                 FROM {SCHEMA}.monitor_delivery WHERE id = 'd-page'"
            ))
            .fetch_one(&admin)
            .await
            .unwrap()
        }
    };
    let held = (
        1,
        Some("evaluator-a".to_owned()),
        Some("00000000-0000-4000-8000-000000000001".to_owned()),
        true,
    );
    assert!(matches!(
        store.redispatch_firing("m1", "f1", at(100)).await.unwrap(),
        FiringRedispatched::Sending
    ));
    // Nothing changed: the lease is the attempt's, and the ledger keeps the receiver it reached.
    assert_eq!(lease(&db).await, held);
    assert_eq!(db.ledger("f1").await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);

    // A reminder in flight holds the firing too, whichever row it is.
    q(&format!(
        "UPDATE {SCHEMA}.monitor_delivery SET status = 'delivered', lease_owner = NULL, \
         lease_token = NULL, lease_until = NULL, finished_at = now() WHERE id = 'd-page'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    db.queue(
        "d-reminder",
        "f1",
        "DISPATCH_REPEAT",
        "pending",
        "attempts = 1, lease_owner = 'evaluator-b', lease_token = gen_random_uuid(), \
         lease_until = clock_timestamp() + interval '60 seconds'",
    )
    .await;
    assert!(matches!(
        store.redispatch_firing("m1", "f1", at(101)).await.unwrap(),
        FiringRedispatched::Sending
    ));
    assert_eq!(db.delivery_rows("f1").await[0].2, "delivered");

    // Once that lease has run out, the evaluator itself would claim the row again: so does this.
    q(&format!(
        "UPDATE {SCHEMA}.monitor_delivery SET lease_until = clock_timestamp() - interval '1 second' \
         WHERE id = 'd-reminder'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    assert_eq!(
        queued_action(store.redispatch_firing("m1", "f1", at(102)).await.unwrap()),
        "DISPATCH_FIRING"
    );
    let rows = db.delivery_rows("f1").await;
    assert_eq!(rows[0], rearmed("d-page", "DISPATCH_FIRING"));
    assert_eq!(
        (rows[1].2.as_str(), rows[1].5),
        ("dropped", false),
        "{rows:?}"
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_redispatch_queues_a_closed_firings_all_clear_where_it_is_missing() {
    let db = TestDb::create("monitoring_redispatch_closed").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    create(store, monitor_record("m2", "Search errors", at(0))).await;
    // Resolved by hand: paged to a and b; a has its all-clear, b's failed for 24 hours.
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.close("f1", "manual").await;
    db.queue(
        "d-page",
        "f1",
        "DISPATCH_FIRING",
        "delivered",
        "attempts = 1, finished_at = now() - interval '2 days'",
    )
    .await;
    db.queue(
        "d-clear",
        "f1",
        "DISPATCH_RESOLVED",
        "exhausted",
        "attempts = 9, last_error_kind = 'webhook_timeout', finished_at = now() - interval '1 hour', \
         created_at = now() - interval '25 hours'",
    )
    .await;
    for key in [
        "webhook:aaaaaaaaaaaaaaaa:firing",
        "webhook:aaaaaaaaaaaaaaaa:resolved",
        "webhook:bbbbbbbbbbbbbbbb:firing",
    ] {
        db.reached("f1", key).await;
    }
    let redispatched = store.redispatch_firing("m1", "f1", at(100)).await.unwrap();
    let FiringRedispatched::Queued { firing, action } = redispatched else {
        panic!("not queued: {redispatched:?}");
    };
    assert_eq!(action, "DISPATCH_RESOLVED");
    assert_eq!(firing.state, "resolved");
    // Only the all-clear's row is pending again; the page's is left finished, and the ledger keeps
    // every row, so the evaluator sends the all-clear to b alone.
    assert_eq!(
        db.delivery_rows("f1").await,
        vec![
            (
                "d-page".into(),
                "DISPATCH_FIRING".into(),
                "delivered".into(),
                1,
                None,
                false,
                true,
                true,
                true
            ),
            rearmed("d-clear", "DISPATCH_RESOLVED"),
        ]
    );
    assert_eq!(db.ledger("f1").await.len(), 3);

    // Closed without a receiver paged about it: no all-clear to send, and nothing is queued.
    db.firing("f2", "m1", "firing", at(20), json!({}), json!({}))
        .await;
    db.close("f2", "checks_succeeded").await;
    assert!(matches!(
        store.redispatch_firing("m1", "f2", at(101)).await.unwrap(),
        FiringRedispatched::NeverAnnounced
    ));
    assert!(db.delivery_rows("f2").await.is_empty());

    // An all-clear in flight holds the firing.
    q(&format!(
        "UPDATE {SCHEMA}.monitor_delivery SET attempts = 1, lease_owner = 'evaluator-a', \
         lease_token = gen_random_uuid(), lease_until = clock_timestamp() + interval '60 seconds' \
         WHERE id = 'd-clear'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    assert!(matches!(
        store.redispatch_firing("m1", "f1", at(102)).await.unwrap(),
        FiringRedispatched::Sending
    ));

    // A deleted monitor's firing: delete closes it and queues its all-clear; housekeeping later
    // deletes the finished row, and the all-clear is queued again on a row of its own.
    db.firing("f3", "m2", "firing", at(30), json!({}), json!({}))
        .await;
    db.reached("f3", "webhook:aaaaaaaaaaaaaaaa:firing").await;
    assert!(store.delete_monitor("m2", at(200)).await.unwrap());
    q(&format!(
        "DELETE FROM {SCHEMA}.monitor_delivery WHERE firing_id = 'f3'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    assert_eq!(
        queued_action(store.redispatch_firing("m2", "f3", at(201)).await.unwrap()),
        "DISPATCH_RESOLVED"
    );
    let rows = db.delivery_rows("f3").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], rearmed(&rows[0].0, "DISPATCH_RESOLVED"));
    assert_eq!(db.ledger("f3").await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);

    // Of another monitor, of no monitor, no such firing.
    for (monitor, firing) in [("m2", "f1"), ("nope", "f1"), ("m1", "nope")] {
        assert!(matches!(
            store
                .redispatch_firing(monitor, firing, at(300))
                .await
                .unwrap(),
            FiringRedispatched::NotFound
        ));
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn concurrent_redispatches_leave_one_pending_row() {
    let db = TestDb::create("monitoring_redispatch_race").await;
    let store = Arc::new(db.store.clone());
    create(&store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.reached("f1", "webhook:aaaaaaaaaaaaaaaa:firing").await;
    let calls: Vec<_> = (0..8)
        .map(|i| {
            let store = store.clone();
            tokio::spawn(async move { store.redispatch_firing("m1", "f1", at(100 + i)).await })
        })
        .collect();
    for call in calls {
        assert_eq!(
            queued_action(call.await.unwrap().unwrap()),
            "DISPATCH_FIRING"
        );
    }
    let rows = db.delivery_rows("f1").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0], rearmed(&rows[0].0, "DISPATCH_FIRING"));
    assert_eq!(db.ledger("f1").await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_redispatched_page_leaves_its_all_clear_owed() {
    let db = TestDb::create("monitoring_redispatch_owed").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    // Both firings paged one receiver an hour ago, and both are queued again.
    for firing in ["f1", "f2"] {
        db.firing(firing, "m1", "firing", at(10), json!({}), json!({}))
            .await;
        db.queue(
            &format!("d-{firing}"),
            firing,
            "DISPATCH_FIRING",
            "delivered",
            "attempts = 1, finished_at = now() - interval '1 hour'",
        )
        .await;
        db.reached(firing, "webhook:aaaaaaaaaaaaaaaa:firing").await;
        queued_action(
            store
                .redispatch_firing("m1", firing, at(100))
                .await
                .unwrap(),
        );
    }
    // f1's resend failed for good, finished as the evaluator finishes it; f2's has not gone out.
    q(&format!(
        "UPDATE {SCHEMA}.monitor_delivery SET status = 'delivered', attempts = 1, \
         last_error_kind = 'permanent', finished_at = clock_timestamp() WHERE id = 'd-f1'"
    ))
    .execute(&db.admin)
    .await
    .unwrap();
    // A person resolves both: each still queues its all-clear for the receiver paged before.
    for firing in ["f1", "f2"] {
        let resolved = store
            .resolve_firing("m1", firing, json!({"resolved_reason": "manual"}), at(200))
            .await
            .unwrap();
        assert!(
            matches!(resolved, FiringResolved::Resolved(_)),
            "{firing}: {resolved:?}"
        );
        let rows = db.delivery_rows(firing).await;
        assert!(
            rows.iter()
                .any(|row| row.1 == "DISPATCH_RESOLVED" && row.2 == "pending"),
            "{firing}: {rows:?}"
        );
        assert_eq!(db.ledger(firing).await, ["webhook:aaaaaaaaaaaaaaaa:firing"]);
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn redispatches_closes_and_a_delete_of_one_monitor_never_wait_on_each_other_in_a_cycle() {
    let db = TestDb::create("monitoring_redispatch_order").await;
    let store = Arc::new(db.store.clone());
    create(&store, monitor_record("m1", "Checkout latency", at(0))).await;
    // Paged firings whose delivery rows housekeeping removed: a re-dispatch inserts one, which
    // takes a key-share lock on the monitor.
    let firings: Vec<String> = (0..12).map(|n| format!("f{n}")).collect();
    for firing in &firings {
        db.firing(firing, "m1", "firing", at(10), json!({}), json!({}))
            .await;
        db.reached(firing, "webhook:aaaaaaaaaaaaaaaa:firing").await;
    }
    let mut calls = Vec::new();
    for firing in firings.iter().take(8) {
        let (a, b) = (store.clone(), store.clone());
        let (fa, fb) = (firing.clone(), firing.clone());
        calls.push(tokio::spawn(async move {
            a.redispatch_firing("m1", &fa, at(100)).await.map(|_| ())
        }));
        calls.push(tokio::spawn(async move {
            b.resolve_firing("m1", &fb, json!({"resolved_reason": "manual"}), at(100))
                .await
                .map(|_| ())
        }));
    }
    for firing in firings.iter().skip(8) {
        let a = store.clone();
        let fa = firing.clone();
        calls.push(tokio::spawn(async move {
            a.redispatch_firing("m1", &fa, at(101)).await.map(|_| ())
        }));
    }
    let deleting = store.clone();
    calls.push(tokio::spawn(async move {
        deleting.delete_monitor("m1", at(102)).await.map(|_| ())
    }));
    for call in calls {
        call.await
            .unwrap()
            .expect("no call fails, no deadlock among them");
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_redispatch_does_not_wait_on_a_delivery_row_another_transaction_holds() {
    let db = TestDb::create("monitoring_redispatch_nowait").await;
    let store = &db.store;
    create(store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.queue("d-page", "f1", "DISPATCH_FIRING", "pending", "")
        .await;
    // Another transaction holds the row, as a claim being committed does.
    let mut held = db.admin.begin().await.unwrap();
    q(&format!(
        "SELECT 1 FROM {SCHEMA}.monitor_delivery WHERE firing_id = 'f1' FOR UPDATE"
    ))
    .execute(&mut *held)
    .await
    .unwrap();
    let answered = tokio::time::timeout(
        Duration::from_secs(5),
        store.redispatch_firing("m1", "f1", at(100)),
    )
    .await
    .expect("answered at once, not after the row is let go");
    assert!(matches!(answered.unwrap(), FiringRedispatched::Sending));
    held.rollback().await.unwrap();
    // Let go, the row is queued again.
    assert_eq!(
        queued_action(store.redispatch_firing("m1", "f1", at(101)).await.unwrap()),
        "DISPATCH_FIRING"
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_reminder_queued_under_the_monitors_lock_is_dropped_by_a_redispatch_after_it() {
    let db = TestDb::create("monitoring_redispatch_reminder").await;
    let store = Arc::new(db.store.clone());
    create(&store, monitor_record("m1", "Checkout latency", at(0))).await;
    db.firing("f1", "m1", "firing", at(10), json!({}), json!({}))
        .await;
    db.queue(
        "d-page",
        "f1",
        "DISPATCH_FIRING",
        "delivered",
        "attempts = 1, finished_at = now() - interval '1 hour'",
    )
    .await;
    db.reached("f1", "webhook:aaaaaaaaaaaaaaaa:firing").await;
    // The evaluator's check holds the monitor and queues a reminder, not committed yet.
    let mut check = db.admin.begin().await.unwrap();
    q(&format!(
        "SELECT 1 FROM {SCHEMA}.monitors WHERE id = 'm1' FOR UPDATE"
    ))
    .execute(&mut *check)
    .await
    .unwrap();
    q(&format!(
        "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status) \
         VALUES ('d-reminder', 'm1', 'f1', 'DISPATCH_REPEAT', 'pending')"
    ))
    .execute(&mut *check)
    .await
    .unwrap();
    let redispatching = {
        let store = store.clone();
        tokio::spawn(async move { store.redispatch_firing("m1", "f1", at(100)).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !redispatching.is_finished(),
        "the re-dispatch waits for the monitor"
    );
    check.commit().await.unwrap();
    assert_eq!(
        queued_action(redispatching.await.unwrap().unwrap()),
        "DISPATCH_FIRING"
    );
    // The reminder committed first, so the re-dispatch saw it and dropped it.
    let rows = db.delivery_rows("f1").await;
    let reminder = rows.iter().find(|row| row.0 == "d-reminder").unwrap();
    assert_eq!(
        (reminder.2.as_str(), reminder.4.as_deref()),
        ("dropped", Some("superseded_by_redispatch"))
    );
    db.finish().await;
}

// ── Lists of firings across monitors, and a chart's window ──

impl TestDb {
    async fn store_case_rows(&self, stored: &Value) {
        q(&format!(
            "TRUNCATE {SCHEMA}.monitor_firings, {SCHEMA}.monitors, {SCHEMA}.notification_groups \
             CASCADE"
        ))
        .execute(&self.admin)
        .await
        .unwrap();
        let rows = |table: &str| -> Vec<Value> {
            stored
                .get(table)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let time = |row: &Value, column: &str| -> Option<DateTime<Utc>> {
            row.get(column).and_then(Value::as_str).map(|text| {
                DateTime::parse_from_rfc3339(text)
                    .unwrap()
                    .with_timezone(&Utc)
            })
        };
        let text = |row: &Value, column: &str, default: &str| -> String {
            row.get(column)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let optional = |row: &Value, column: &str| -> Option<String> {
            row.get(column).and_then(Value::as_str).map(str::to_owned)
        };
        let int = |row: &Value, column: &str, default: i64| -> i32 {
            row.get(column).and_then(Value::as_i64).unwrap_or(default) as i32
        };
        let json_or = |row: &Value, column: &str, default: Value| -> Value {
            row.get(column).cloned().unwrap_or(default)
        };
        for row in rows("monitors") {
            let created = time(&row, "createdAt").unwrap();
            q(&format!(
                "INSERT INTO {SCHEMA}.monitors (id, name, description, severity, source_type, \
                 source_config, evaluation_window_seconds, cadence_seconds, threshold, for_seconds, \
                 recovery_for_seconds, enabled, silenced_until, current_state, next_eval_at, \
                 last_evaluated_at, labels, group_by_keys, delivery_configs, notification_group_ids, \
                 no_data_behavior, no_data_threshold_seconds, group_expiry_seconds, deleted_at, \
                 created_by, updated_by, created_at, updated_at, failed_checks_in_a_row, \
                 last_check_error, unhealthy_since) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, \
                 $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, \
                 $26, $27, $28, $29, $30, $31)"
            ))
            .bind(text(&row, "id", ""))
            .bind(text(&row, "name", ""))
            .bind(optional(&row, "description"))
            .bind(text(&row, "severity", "warning"))
            .bind(text(&row, "sourceType", ""))
            .bind(json_or(&row, "sourceConfig", json!({})))
            .bind(int(&row, "evaluationWindowSeconds", 300))
            .bind(int(&row, "cadenceSeconds", 60))
            .bind(json_or(&row, "threshold", json!({})))
            .bind(int(&row, "forSeconds", 0))
            .bind(int(&row, "recoveryForSeconds", 0))
            .bind(row.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .bind(time(&row, "silencedUntil"))
            .bind(text(&row, "currentState", "inactive"))
            .bind(time(&row, "nextEvalAt").unwrap_or(created))
            .bind(time(&row, "lastEvaluatedAt"))
            .bind(json_or(&row, "labels", json!({})))
            .bind(json_or(&row, "groupByKeys", json!([])))
            .bind(json_or(&row, "deliveryConfigs", json!([])))
            .bind(json_or(&row, "notificationGroupIds", json!([])))
            .bind(text(&row, "noDataBehavior", "ignore"))
            .bind(int(&row, "noDataThresholdSeconds", 600))
            .bind(int(&row, "groupExpirySeconds", 86_400))
            .bind(time(&row, "deletedAt"))
            .bind(optional(&row, "createdBy"))
            .bind(optional(&row, "updatedBy"))
            .bind(created)
            .bind(time(&row, "updatedAt").unwrap_or(created))
            .bind(int(&row, "failedChecksInARow", 0))
            .bind(optional(&row, "lastCheckError"))
            .bind(time(&row, "unhealthySince"))
            .execute(&self.admin)
            .await
            .unwrap();
        }
        for row in rows("firings") {
            let started = time(&row, "startedAt").unwrap();
            q(&format!(
                "INSERT INTO {SCHEMA}.monitor_firings (id, monitor_id, state, started_at, ended_at, \
                 query_value, evaluation_details, group_dimensions, fingerprint, created_at, \
                 updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
            ))
            .bind(text(&row, "id", ""))
            .bind(text(&row, "monitorId", ""))
            .bind(text(&row, "state", ""))
            .bind(started)
            .bind(time(&row, "endedAt"))
            .bind(row.get("queryValue").and_then(Value::as_f64))
            .bind(json_or(&row, "evaluationDetails", json!({})))
            .bind(json_or(&row, "groupDimensions", json!({})))
            .bind(text(&row, "fingerprint", ""))
            .bind(time(&row, "createdAt").unwrap_or(started))
            .bind(time(&row, "updatedAt").unwrap_or(started))
            .execute(&self.admin)
            .await
            .unwrap();
        }
        for row in rows("notificationGroups") {
            let created = time(&row, "createdAt").unwrap();
            q(&format!(
                "INSERT INTO {SCHEMA}.notification_groups (id, name, description, destinations, \
                 deleted_at, created_by, updated_by, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
            ))
            .bind(text(&row, "id", ""))
            .bind(text(&row, "name", ""))
            .bind(optional(&row, "description"))
            .bind(json_or(&row, "destinations", json!([])))
            .bind(time(&row, "deletedAt"))
            .bind(optional(&row, "createdBy"))
            .bind(optional(&row, "updatedBy"))
            .bind(created)
            .bind(time(&row, "updatedAt").unwrap_or(created))
            .execute(&self.admin)
            .await
            .unwrap();
        }
        for row in rows("notifications") {
            q(&format!(
                "INSERT INTO {SCHEMA}.monitor_notifications (id, monitor_id, firing_id, fingerprint, \
                 receiver_type, receiver_key, sent_at) VALUES ($1, $2, $3, $4, $5, $6, $7)"
            ))
            .bind(text(&row, "id", ""))
            .bind(text(&row, "monitorId", ""))
            .bind(optional(&row, "firingId"))
            .bind(text(&row, "fingerprint", ""))
            .bind(text(&row, "receiverType", "webhook"))
            .bind(text(&row, "receiverKey", ""))
            .bind(time(&row, "sentAt").unwrap())
            .execute(&self.admin)
            .await
            .unwrap();
        }
        for (index, row) in rows("deliveries").into_iter().enumerate() {
            q(&format!(
                "INSERT INTO {SCHEMA}.monitor_delivery (id, monitor_id, firing_id, action, status, \
                 attempts, last_error_kind, lease_until, finished_at, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, coalesce($10, now()))"
            ))
            .bind(text(&row, "id", &format!("d-{index}")))
            .bind(text(&row, "monitorId", ""))
            .bind(text(&row, "firingId", ""))
            .bind(text(&row, "action", ""))
            .bind(text(&row, "status", "pending"))
            .bind(int(&row, "attempts", 0))
            .bind(optional(&row, "lastErrorKind"))
            .bind(time(&row, "leaseUntil"))
            .bind(time(&row, "finishedAt"))
            .bind(time(&row, "createdAt"))
            .execute(&self.admin)
            .await
            .unwrap();
        }
    }
}

/// Rows of every shape the firings reads tell apart: details that hold `unhealthy` as a key of any
/// value, as an array's item or as a string; no-data flags of every JSON type; group values with
/// every character PostgreSQL's text escapes, capitals PostgreSQL lowers its own way, and keys it
/// orders by length; a deleted monitor; and firings around one window.
fn firing_shapes() -> Value {
    let monitor = |id: &str, name: &str, severity: &str, deleted: Option<&str>| {
        json!({"id": id, "name": name, "severity": severity, "sourceType": "condition",
               "createdAt": "2026-12-01T00:00:00Z", "deletedAt": deleted})
    };
    let mut firings = Vec::new();
    let mut add = |id: &str,
                   monitor: &str,
                   state: &str,
                   minute: i64,
                   ended: Option<i64>,
                   details: Value,
                   dims: Value| {
        let stamp = |minute: i64| {
            (DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z").unwrap()
                + chrono::Duration::minutes(minute))
            .with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };
        firings.push(json!({"id": id, "monitorId": monitor, "state": state,
            "startedAt": stamp(minute), "endedAt": ended.map(stamp),
            "evaluationDetails": details, "groupDimensions": dims, "fingerprint": id}));
    };
    add("a01", "m-a", "firing", 1, None, json!({}), json!({}));
    add(
        "a02",
        "m-a",
        "pending",
        2,
        None,
        json!({}),
        json!({"region": "EU", "http.route": "/Cart"}),
    );
    add("a03", "m-a", "pending", 3, Some(4), json!({}), json!({}));
    add(
        "a04",
        "m-b",
        "resolved",
        4,
        Some(9),
        json!({"unhealthy": false}),
        json!({}),
    );
    add(
        "a05",
        "m-b",
        "firing",
        5,
        None,
        json!(["unhealthy"]),
        json!({}),
    );
    add(
        "a06",
        "m-b",
        "firing",
        6,
        None,
        json!("unhealthy"),
        json!({}),
    );
    add(
        "a07",
        "m-b",
        "firing",
        7,
        None,
        json!({"nested": {"unhealthy": true}}),
        json!({}),
    );
    add(
        "a08",
        "m-c",
        "expired",
        8,
        Some(30),
        json!({"no_data_alert": "true"}),
        json!({}),
    );
    add(
        "a09",
        "m-c",
        "firing",
        9,
        None,
        json!({"no_data_alert": "TRUE"}),
        json!({}),
    );
    add(
        "a10",
        "m-c",
        "firing",
        10,
        None,
        json!({"no_data_alert": 1}),
        json!({}),
    );
    add(
        "a11",
        "m-c",
        "firing",
        11,
        None,
        json!({"floor_silence": true, "no_data_alert": false}),
        json!({}),
    );
    add(
        "a12",
        "m-c",
        "firing",
        12,
        None,
        json!({"no_data_alert": null}),
        json!({}),
    );
    add(
        "a13",
        "m-c",
        "firing",
        13,
        None,
        json!({"no_data_alert": {"x": 1}}),
        json!({}),
    );
    add(
        "a14",
        "m-a",
        "no_data",
        14,
        None,
        json!({}),
        json!({"path": "C:\\temp\\\"x\""}),
    );
    add(
        "a15",
        "m-a",
        "evaluation_error",
        15,
        Some(16),
        json!({}),
        json!({"line": "a\nb\tc\u{1}d\u{8}e\u{c}f\rg"}),
    );
    add(
        "a16",
        "m-a",
        "stale_pending",
        16,
        Some(17),
        json!({}),
        json!({"city": "İstanbul", "word": "STRASSE ẞ ΣΑΣ"}),
    );
    add(
        "a17",
        "m-a",
        "firing",
        17,
        None,
        json!({}),
        json!({"rate": "100%", "under_score": "x"}),
    );
    add(
        "a18",
        "m-gone",
        "firing",
        18,
        None,
        json!({}),
        json!({"aa": "1", "b": "2", "é": "3"}),
    );
    add(
        "a19",
        "m-gone",
        "resolved",
        19,
        Some(20),
        json!({}),
        json!({"list": ["x", 2], "n": 1.5, "t": true}),
    );
    add(
        "a20",
        "m-b",
        "unhealthy",
        20,
        None,
        json!({"unhealthy": true}),
        json!({}),
    );
    add(
        "a21",
        "m-a",
        "firing",
        21,
        None,
        json!({}),
        json!({"key": "Ǆ ǅ K"}),
    );
    json!({
        "monitors": [
            monitor("m-a", "Checkout errors", "critical", None),
            monitor("m-b", "Search_latency 100%", "info", None),
            monitor("m-c", "Nightly \\ batch", "warning", None),
            monitor("m-gone", "Old ÉTÉ", "critical", Some("2026-12-02T00:00:00Z")),
        ],
        "firings": firings,
    })
}

/// The ids, monitor names, deleted marks and severities a list answers.
fn listed_ids(rows: Vec<ListedFiring>) -> Vec<String> {
    rows.into_iter()
        .map(|row| {
            format!(
                "{} {} {} {}",
                row.firing.id, row.monitor_name, row.monitor_deleted, row.monitor_severity
            )
        })
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn the_firings_list_filters_as_the_hosted_api_s_query_does() {
    let db = TestDb::create("monitoring_firing_filters").await;
    db.store_case_rows(&firing_shapes()).await;
    let store = &db.store;
    let ids = |rows: Vec<ListedFiring>| {
        rows.into_iter()
            .map(|row| row.firing.id)
            .collect::<Vec<_>>()
    };
    let all = |query: FiringQuery| FiringQuery {
        limit: 100,
        ..query
    };
    // Every row of live monitors, newest first; a deleted monitor's rows only when asked for,
    // marked.
    let live = ids(store
        .recent_firings(&all(FiringQuery::default()))
        .await
        .unwrap());
    assert_eq!(live.len(), 19);
    let every = store
        .recent_firings(&all(FiringQuery {
            include_deleted: true,
            ..FiringQuery::default()
        }))
        .await
        .unwrap();
    assert_eq!(every.len(), 21);
    assert_eq!(
        listed_ids(every.into_iter().take(4).collect()),
        [
            "a21 Checkout errors false critical",
            "a20 Search_latency 100% false info",
            "a19 Old ÉTÉ true critical",
            "a18 Old ÉTÉ true critical",
        ]
    );
    let alerts = ids(store
        .recent_firings(&all(FiringQuery {
            alerts_only: true,
            ..FiringQuery::default()
        }))
        .await
        .unwrap());
    // `unhealthy` as a key of any value, an array's item or the details' string is an unhealthy
    // episode; nested, it is not. A pending row counts only while open.
    assert_eq!(
        alerts,
        ["a21", "a17", "a13", "a12", "a11", "a10", "a09", "a08", "a07", "a02", "a01"]
    );
    let silenced = |wanted| {
        all(FiringQuery {
            no_data_alert: Some(wanted),
            ..FiringQuery::default()
        })
    };
    assert_eq!(
        ids(store.recent_firings(&silenced(true)).await.unwrap()),
        ["a11", "a08"]
    );
    assert_eq!(
        ids(store.recent_firings(&silenced(false)).await.unwrap()).len(),
        17
    );
    let in_states = all(FiringQuery {
        states: vec!["pending".into(), "no_data".into()],
        severities: vec!["critical".into()],
        ..FiringQuery::default()
    });
    assert_eq!(
        ids(store.recent_firings(&in_states).await.unwrap()),
        ["a14", "a03", "a02"]
    );
    let search = |text: &str| {
        all(FiringQuery {
            search: Some(text.into()),
            include_deleted: true,
            ..FiringQuery::default()
        })
    };
    for (text, expected) in [
        ("%", vec!["a20", "a17", "a07", "a06", "a05", "a04"]),
        ("_", vec!["a20", "a17", "a07", "a06", "a05", "a04"]),
        (
            "\\",
            vec!["a15", "a14", "a13", "a12", "a11", "a10", "a09", "a08"],
        ),
        ("\\\"x", vec!["a14"]),
        ("\"eu\", \"http", vec!["a02"]),
        ("istanbul", vec!["a16"]),
        ("strasse ß σασ", vec!["a16"]),
        ("ǆ ǆ k", vec!["a21"]),
        ("\\n", vec!["a15"]),
        ("\\u0001", vec!["a15"]),
        ("été", vec!["a19", "a18"]),
        ("{\"b\": \"2\", \"aa\": \"1\", \"é\"", vec!["a18"]),
        ("[\"x\", 2]", vec!["a19"]),
    ] {
        assert_eq!(
            ids(store.recent_firings(&search(text)).await.unwrap()),
            expected,
            "{text}"
        );
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn a_window_reads_the_firings_that_overlap_it_newest_first() {
    let db = TestDb::create("monitoring_overlapping").await;
    db.store_case_rows(&firing_shapes()).await;
    let store = &db.store;
    let minute = |m: i64| {
        DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::minutes(m)
    };
    let ids = |rows: Vec<FiringRecord>| rows.into_iter().map(|f| f.id).collect::<Vec<_>>();
    // Started by the end, and open or ended by the start, whatever the state.
    assert_eq!(
        ids(store
            .overlapping_firings("m-a", minute(4), minute(15), 200)
            .await
            .unwrap()),
        ["a15", "a14", "a03", "a02", "a01"]
    );
    // A row that ended at the start, or started at the end, overlaps.
    assert_eq!(
        ids(store
            .overlapping_firings("m-a", minute(16), minute(16), 200)
            .await
            .unwrap()),
        ["a16", "a15", "a14", "a02", "a01"]
    );
    assert_eq!(
        ids(store
            .overlapping_firings("m-a", minute(4), minute(15), 2)
            .await
            .unwrap()),
        ["a15", "a14"]
    );
    // A deleted monitor's rows read by its id.
    assert_eq!(
        ids(store
            .overlapping_firings("m-gone", minute(0), minute(30), 200)
            .await
            .unwrap()),
        ["a19", "a18"]
    );
    // 201 rows that overlap: the newest 200, the same start ordered by id, last first.
    for index in 0..201 {
        db.firing(
            &format!("x{index:03}"),
            "m-c",
            "no_data",
            minute(40 + i64::from(index % 3 == 0)),
            json!({}),
            json!({}),
        )
        .await;
    }
    let newest = ids(store
        .overlapping_firings("m-c", minute(40), minute(50), 200)
        .await
        .unwrap());
    assert_eq!(newest.len(), 200);
    assert_eq!(&newest[..2], ["x198", "x195"]);
    assert!(!newest.contains(&"x001".to_owned()));
    db.finish().await;
}

/// The same rows in memory and in PostgreSQL list the same firings for every filter, and the same
/// overlapping ones for every window: the in-memory store writes the group values' text, lowers
/// text and escapes the search as PostgreSQL does.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn the_firings_reads_answer_alike_in_memory_and_in_postgres() {
    let db = TestDb::create("monitoring_firings_alike").await;
    let rows = firing_shapes();
    db.store_case_rows(&rows).await;
    let memory = Monitoring::for_cases(&rows).unwrap().store;
    let postgres = &db.store;
    let mut queries = vec![FiringQuery::default()];
    for open_only in [false, true] {
        for include_deleted in [false, true] {
            queries.push(FiringQuery {
                open_only,
                include_deleted,
                ..FiringQuery::default()
            });
            queries.push(FiringQuery {
                alerts_only: true,
                open_only,
                include_deleted,
                ..FiringQuery::default()
            });
            for wanted in [true, false] {
                queries.push(FiringQuery {
                    no_data_alert: Some(wanted),
                    open_only,
                    include_deleted,
                    ..FiringQuery::default()
                });
            }
        }
    }
    for state in [
        "firing",
        "pending",
        "resolved",
        "expired",
        "no_data",
        "unhealthy",
    ] {
        queries.push(FiringQuery {
            states: vec![state.into()],
            ..FiringQuery::default()
        });
    }
    for severity in ["info", "warning", "critical"] {
        queries.push(FiringQuery {
            severities: vec![severity.into()],
            include_deleted: true,
            ..FiringQuery::default()
        });
    }
    for text in [
        "%",
        "_",
        "\\",
        "\"",
        "{",
        "}",
        ":",
        ", ",
        "\": \"",
        "\\\"",
        "\\\\",
        "\\n",
        "\\t",
        "\\b",
        "\\f",
        "\\r",
        "\\u0001",
        "istanbul",
        "İSTANBUL",
        "i̇",
        "ß",
        "ẞ",
        "σ",
        "Σ",
        "ǆ",
        "ǅ",
        "k",
        "K",
        "é",
        "ÉTÉ",
        "1.5",
        "true",
        "[",
        "\"aa\"",
        "\"b\": \"2\", \"aa\"",
        "checkout",
        "CHECKOUT",
        "100%",
        "search_",
        "nightly \\ b",
        "region",
        "/cart",
        "x",
    ] {
        for include_deleted in [false, true] {
            queries.push(FiringQuery {
                search: Some(text.into()),
                include_deleted,
                ..FiringQuery::default()
            });
        }
    }
    for query in &mut queries {
        query.limit = 100;
    }
    queries.push(FiringQuery {
        alerts_only: true,
        limit: 3,
        offset: 2,
        ..FiringQuery::default()
    });
    for query in &queries {
        assert_eq!(
            listed_ids(memory.recent_firings(query).await.unwrap()),
            listed_ids(postgres.recent_firings(query).await.unwrap()),
            "{query:?}"
        );
    }
    let minute = |m: i64| {
        DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::minutes(m)
    };
    for monitor in ["m-a", "m-b", "m-c", "m-gone", "m-none"] {
        for (start, end) in [(0, 30), (4, 15), (16, 16), (9, 9), (25, 40)] {
            for limit in [1, 3, 200] {
                assert_eq!(
                    memory
                        .overlapping_firings(monitor, minute(start), minute(end), limit)
                        .await
                        .unwrap(),
                    postgres
                        .overlapping_firings(monitor, minute(start), minute(end), limit)
                        .await
                        .unwrap(),
                    "{monitor} {start} {end} {limit}"
                );
            }
        }
    }
    db.finish().await;
}

/// The same rows in memory and in PostgreSQL give the same review reads (what fired, and the
/// delivery problems of each firing) when a firing's details are not an object: both read the
/// `unhealthy` and `notification_errors` keys as PostgreSQL's `?` does.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, Tests that need PostgreSQL"]
async fn the_review_reads_answer_alike_in_memory_and_in_postgres() {
    let db = TestDb::create("monitoring_review_alike").await;
    let errors = json!([{"category": "permanent", "receiver_type": "webhook",
                         "at": "2026-12-03T09:00:00+00:00", "reason": "HTTP 410"}]);
    let firing = |id: &str, monitor: &str, state: &str, ended: Option<&str>, details: Value| {
        json!({"id": id, "monitorId": monitor, "state": state,
               "startedAt": "2026-12-03T08:00:00Z", "endedAt": ended,
               "evaluationDetails": details, "fingerprint": id})
    };
    let rows = json!({
        "monitors": [
            {"id": "m-a", "name": "A", "sourceType": "condition", "createdAt": "2026-12-01T00:00:00Z"},
            {"id": "m-b", "name": "B", "sourceType": "condition", "createdAt": "2026-12-01T00:00:00Z"},
            {"id": "m-c", "name": "C", "sourceType": "condition", "createdAt": "2026-12-01T00:00:00Z"},
        ],
        "firings": [
            firing("r1", "m-a", "firing", None, json!(["unhealthy"])),
            firing("r2", "m-a", "resolved", Some("2026-12-03T09:00:00Z"), json!("unhealthy")),
            firing("r3", "m-a", "firing", None, json!({"unhealthy": false})),
            firing("r4", "m-b", "firing", None, json!({"nested": {"unhealthy": true}})),
            firing("r5", "m-b", "resolved", Some("2026-12-03T09:00:00Z"), json!(["notification_errors"])),
            firing("r6", "m-b", "firing", None, json!("notification_errors")),
            firing("r7", "m-c", "firing", None, json!({"notification_errors": errors})),
            firing("r8", "m-c", "expired", Some("2026-12-03T09:00:00Z"), json!([])),
        ],
    });
    db.store_case_rows(&rows).await;
    let memory = Monitoring::for_cases(&rows).unwrap().store;
    let at = |text: &str| {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    };
    let (week_ago, quarter_ago) = (at("2026-11-26T12:00:00Z"), at("2026-09-04T12:00:00Z"));
    let in_memory = memory.review_facts(week_ago, quarter_ago).await.unwrap();
    assert_eq!(
        in_memory,
        db.store.review_facts(week_ago, quarter_ago).await.unwrap()
    );
    // m-a: none fired, as each row's details hold `unhealthy` (an array's item, the string, a key
    // whose value is false); m-b: every row fired, and r5 and r6 count as holding delivery
    // problems, with nothing there to read; m-c: both fired, r7's problems kept as stored.
    let fired_week = |id: &str| in_memory.get(id).map(|facts| facts.fired_week);
    assert_eq!(
        (fired_week("m-a"), fired_week("m-b"), fired_week("m-c")),
        (Some(0), Some(3), Some(2))
    );
    assert_eq!(in_memory["m-b"].errors, vec![Value::Null, Value::Null]);
    assert_eq!(in_memory["m-c"].errors, vec![errors]);
    let ids: Vec<String> = ["m-a", "m-b", "m-c", "m-none"]
        .iter()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        memory.last_fired(&ids).await.unwrap(),
        db.store.last_fired(&ids).await.unwrap()
    );
    db.finish().await;
}
