//! The account store against PostgreSQL itself. Every test is `#[ignore]`d, like tests/postgres.rs:
//! they need `STRUCT_STORE_TEST_ADMIN_URL`, and connect the store through `STRUCT_STORE_TEST_URL`
//! when it names PgBouncer (README.md, "Tests that need PostgreSQL").
//!
//! One scenario runs against `struct-api`'s in-memory store and against `PgAccountStore`, and the
//! two must answer alike, call for call, and so must a scenario of the CLI's device codes. The rest
//! are what only a database can show: setups and demotions racing, and a publication's recheck of
//! a person's session.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use struct_api::accounts::{
    AccountStore, DeviceCodeRecord, DeviceStatus, Guarded, LinkKind, LinkRecord, MemoryAccounts,
    Redeemed, Role, SessionKind, SessionRecord, UserRecord,
};
use struct_api::auth::keys::key_hash;
use struct_store::{
    connect_options, migrate, InstallationTables, MigrateOptions, PgAccountStore, Schema,
    Surroundings,
};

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

    fn store(&self) -> PgAccountStore {
        PgAccountStore::new(self.pool.clone(), schema())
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

fn user(id: &str, email: &str, role: Role) -> UserRecord {
    UserRecord {
        id: id.into(),
        email: email.into(),
        name: Some(format!("name {id}")),
        role,
        password_hash: format!("$argon2id$hash-of-{id}"),
        failed_attempts: 0,
        locked_until: None,
        created_by: "token:admin".into(),
        created_at: at(0),
        updated_at: at(0),
    }
}

fn session(id: &str, user_id: &str, created: i64) -> SessionRecord {
    SessionRecord {
        id: id.into(),
        kind: SessionKind::Browser,
        user_id: user_id.into(),
        token_hash: key_hash(&format!("token-{id}")),
        csrf_hash: key_hash(&format!("csrf-{id}")),
        created_at: at(created),
        last_seen_at: at(created),
        expires_at: at(created + 7 * 86_400),
    }
}

fn device(id: &str, created: i64) -> DeviceCodeRecord {
    DeviceCodeRecord {
        id: id.into(),
        device_code_hash: key_hash(&format!("device-{id}")),
        user_code_hash: key_hash(&format!("user-{id}")),
        client_id: "struct-cli".into(),
        device_name: Some(format!("Struct CLI on {id}")),
        status: DeviceStatus::Pending,
        user_id: None,
        interval_seconds: 5,
        last_polled_at: None,
        created_at: at(created),
        expires_at: at(created + 600),
        decided_at: None,
    }
}

fn cli_session(id: &str, created: i64) -> SessionRecord {
    SessionRecord {
        kind: SessionKind::Cli,
        user_id: String::new(),
        ..session(id, "", created)
    }
}

fn link(id: &str, kind: LinkKind, email: &str, user_id: Option<&str>, created: i64) -> LinkRecord {
    LinkRecord {
        id: id.into(),
        kind,
        email: email.into(),
        role: Role::Member,
        user_id: user_id.map(str::to_owned),
        token_hash: key_hash(&format!("link-{id}")),
        created_by: "user:u1".into(),
        created_at: at(created),
        expires_at: at(created + 7 * 86_400),
        used_at: None,
        revoked_at: None,
    }
}

/// Every call of the scenario, with what it answered.
async fn scenario(store: &dyn AccountStore) -> Vec<String> {
    let mut seen = Vec::new();
    fn note(seen: &mut Vec<String>, what: &str, value: impl Debug) {
        seen.push(format!("{what}: {value:?}"));
    }
    note(&mut seen, "count", store.count_users().await.unwrap());
    note(
        &mut seen,
        "first",
        store
            .insert_first_user(user("u1", "ada@example.com", Role::Admin))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "second first",
        store
            .insert_first_user(user("u9", "eve@example.com", Role::Admin))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "by email",
        store.user_by_email("ada@example.com").await.unwrap(),
    );
    note(
        &mut seen,
        "unknown",
        store.user_by_email("eve@example.com").await.unwrap(),
    );

    store
        .insert_link(link(
            "inv_a",
            LinkKind::Invite,
            "grace@example.com",
            None,
            10,
        ))
        .await
        .unwrap();
    store
        .insert_link(link("inv_b", LinkKind::Invite, "zed@example.com", None, 20))
        .await
        .unwrap();
    note(
        &mut seen,
        "pending",
        store.pending_links(LinkKind::Invite, at(30)).await.unwrap(),
    );
    note(
        &mut seen,
        "revoke b",
        store
            .revoke_link("inv_b", LinkKind::Invite, at(30))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "revoke b again",
        store
            .revoke_link("inv_b", LinkKind::Invite, at(31))
            .await
            .unwrap(),
    );
    let joiner = UserRecord {
        id: "u2".into(),
        email: String::new(),
        ..user("u2", "", Role::Member)
    };
    note(
        &mut seen,
        "redeem revoked",
        store
            .redeem_link(&key_hash("link-inv_b"), joiner.clone(), at(40))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "redeem expired",
        store
            .redeem_link(&key_hash("link-inv_a"), joiner.clone(), at(10 + 7 * 86_400))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "redeem",
        store
            .redeem_link(&key_hash("link-inv_a"), joiner.clone(), at(40))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "redeem twice",
        store
            .redeem_link(&key_hash("link-inv_a"), joiner, at(41))
            .await
            .unwrap(),
    );
    store
        .insert_link(link(
            "inv_c",
            LinkKind::Invite,
            "grace@example.com",
            None,
            50,
        ))
        .await
        .unwrap();
    let again = UserRecord {
        id: "u3".into(),
        ..user("u3", "", Role::Member)
    };
    note(
        &mut seen,
        "redeem taken",
        store
            .redeem_link(&key_hash("link-inv_c"), again, at(60))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "list",
        store
            .list_users()
            .await
            .unwrap()
            .iter()
            .map(|u| (u.id.clone(), u.role))
            .collect::<Vec<_>>(),
    );

    for _ in 0..4 {
        store
            .record_failed_password("u2", 5, at(1000))
            .await
            .unwrap();
    }
    note(
        &mut seen,
        "four wrong",
        store
            .user_by_id("u2")
            .await
            .unwrap()
            .map(|u| (u.failed_attempts, u.locked_until)),
    );
    store
        .record_failed_password("u2", 5, at(1000))
        .await
        .unwrap();
    note(
        &mut seen,
        "fifth wrong",
        store
            .user_by_id("u2")
            .await
            .unwrap()
            .map(|u| (u.failed_attempts, u.locked_until)),
    );
    store
        .record_failed_password("u2", 5, at(1000))
        .await
        .unwrap();
    store.clear_failed_passwords("u2").await.unwrap();
    note(
        &mut seen,
        "cleared",
        store
            .user_by_id("u2")
            .await
            .unwrap()
            .map(|u| u.failed_attempts),
    );

    store
        .insert_session(session("ses_1", "u2", 100))
        .await
        .unwrap();
    store
        .insert_session(session("ses_2", "u2", 110))
        .await
        .unwrap();
    store
        .insert_session(session("ses_3", "u1", 120))
        .await
        .unwrap();
    note(
        &mut seen,
        "by token",
        store
            .session_by_token_hash(&key_hash("token-ses_1"))
            .await
            .unwrap()
            .map(|(s, u)| (s, u.id)),
    );
    store.touch_session("ses_1", at(200)).await.unwrap();
    store.touch_session("ses_1", at(150)).await.unwrap();
    note(
        &mut seen,
        "touched",
        store
            .session_by_id("ses_1")
            .await
            .unwrap()
            .map(|(s, _)| s.last_seen_at),
    );
    note(
        &mut seen,
        "new password",
        store
            .set_password("u2", "$argon2id$new", Some("ses_1"), at(300))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "kept",
        store.session_by_id("ses_1").await.unwrap().is_some(),
    );
    note(
        &mut seen,
        "ended",
        store.session_by_id("ses_2").await.unwrap().is_some(),
    );
    note(
        &mut seen,
        "no such person",
        store
            .set_password("nobody", "x", None, at(300))
            .await
            .unwrap(),
    );

    store
        .insert_link(link(
            "inv_r",
            LinkKind::Reset,
            "grace@example.com",
            Some("u2"),
            400,
        ))
        .await
        .unwrap();
    let reset = UserRecord {
        password_hash: "$argon2id$reset".into(),
        ..user("ignored", "", Role::Member)
    };
    note(
        &mut seen,
        "reset",
        store
            .redeem_link(&key_hash("link-inv_r"), reset, at(410))
            .await
            .unwrap()
            .clone(),
    );
    note(
        &mut seen,
        "reset ends sessions",
        store.session_by_id("ses_1").await.unwrap().is_some(),
    );

    note(
        &mut seen,
        "demote last",
        store.set_role("u1", Role::Member, at(500)).await.unwrap(),
    );
    note(
        &mut seen,
        "remove last",
        store.remove_user("u1").await.unwrap(),
    );
    note(
        &mut seen,
        "promote",
        store.set_role("u2", Role::Admin, at(510)).await.unwrap(),
    );
    note(
        &mut seen,
        "demote",
        store.set_role("u1", Role::Member, at(520)).await.unwrap(),
    );
    note(
        &mut seen,
        "missing",
        store
            .set_role("nobody", Role::Admin, at(520))
            .await
            .unwrap(),
    );
    store
        .insert_session(session("ses_4", "u1", 530))
        .await
        .unwrap();
    note(
        &mut seen,
        "remove",
        store.remove_user("u1").await.unwrap().clone(),
    );
    note(
        &mut seen,
        "removed sessions",
        store.session_by_id("ses_4").await.unwrap().is_some(),
    );
    note(
        &mut seen,
        "remove missing",
        store.remove_user("u1").await.unwrap(),
    );
    store.delete_session("ses_3").await.unwrap();
    note(&mut seen, "count", store.count_users().await.unwrap());
    seen
}

async fn device_scenario(store: &dyn AccountStore) -> Vec<String> {
    let mut seen = Vec::new();
    fn note(seen: &mut Vec<String>, what: &str, value: impl Debug) {
        seen.push(format!("{what}: {value:?}"));
    }
    store
        .insert_first_user(user("u1", "ada@example.com", Role::Admin))
        .await
        .unwrap();
    let hash = |id: &str, kind: &str| key_hash(&format!("{kind}-{id}"));
    for id in ["dev_a", "dev_b", "dev_c"] {
        note(
            &mut seen,
            &format!("insert {id}, at most 2 waiting"),
            store
                .insert_device_code(device(id, 0), 2, at(0))
                .await
                .unwrap(),
        );
    }
    note(
        &mut seen,
        "pending a",
        store
            .pending_device_code(&hash("dev_a", "user"), at(10))
            .await
            .unwrap(),
    );
    for (what, second) in [("poll", 10), ("poll early", 12), ("poll after 10 s", 30)] {
        note(
            &mut seen,
            what,
            store
                .poll_device_code(
                    &hash("dev_a", "device"),
                    cli_session("ses_x", second),
                    at(second),
                )
                .await
                .unwrap(),
        );
    }
    note(
        &mut seen,
        "approve a",
        store
            .decide_device_code(&hash("dev_a", "user"), "u1", true, at(40))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "approve a again",
        store
            .decide_device_code(&hash("dev_a", "user"), "u1", true, at(41))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "deny b",
        store
            .decide_device_code(&hash("dev_b", "user"), "u1", false, at(42))
            .await
            .unwrap()
            .map(|d| d.status),
    );
    note(
        &mut seen,
        "redeem a",
        store
            .poll_device_code(&hash("dev_a", "device"), cli_session("ses_cli", 50), at(50))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "cli session",
        store.session_by_id("ses_cli").await.unwrap(),
    );
    note(
        &mut seen,
        "redeem a again",
        store
            .poll_device_code(&hash("dev_a", "device"), cli_session("ses_y", 70), at(70))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "poll b",
        store
            .poll_device_code(&hash("dev_b", "device"), cli_session("ses_z", 70), at(70))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "unknown",
        store
            .poll_device_code(&hash("dev_q", "device"), cli_session("ses_q", 70), at(70))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "insert c once none waits",
        store
            .insert_device_code(device("dev_c", 100), 2, at(100))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "expired c",
        store
            .poll_device_code(&hash("dev_c", "device"), cli_session("ses_c", 701), at(701))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "expired c is not pending",
        store
            .pending_device_code(&hash("dev_c", "user"), at(701))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "insert d a day later",
        store
            .insert_device_code(device("dev_d", 90_000), 2, at(90_000))
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "a day-old code is gone",
        store
            .poll_device_code(
                &hash("dev_b", "device"),
                cli_session("ses_w", 90_000),
                at(90_000),
            )
            .await
            .unwrap(),
    );
    note(
        &mut seen,
        "the cli session stays",
        store
            .session_by_id("ses_cli")
            .await
            .unwrap()
            .map(|(s, _)| s.kind),
    );
    seen
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgres_answers_the_device_scenario_as_memory_does() {
    let db = TestDb::create("accounts_devices").await;
    let memory = device_scenario(&MemoryAccounts::new()).await;
    let postgres = device_scenario(&db.store()).await;
    for (left, right) in memory.iter().zip(&postgres) {
        assert_eq!(left, right);
    }
    assert_eq!(memory.len(), postgres.len());
    assert!(
        memory
            .iter()
            .any(|line| line.starts_with("redeem a: Redeemed")),
        "{memory:#?}"
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn postgres_answers_the_scenario_as_memory_does() {
    let db = TestDb::create("accounts_scenario").await;
    let memory = scenario(&MemoryAccounts::new()).await;
    let postgres = scenario(&db.store()).await;
    for (left, right) in memory.iter().zip(&postgres) {
        assert_eq!(left, right);
    }
    assert_eq!(memory.len(), postgres.len());
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn racing_setups_make_one_admin_and_racing_demotions_leave_one() {
    let db = TestDb::create("accounts_races").await;
    let store = Arc::new(db.store());
    let mut setups = Vec::new();
    for n in 0..8 {
        let store = store.clone();
        setups.push(tokio::spawn(async move {
            store
                .insert_first_user(user(
                    &format!("u{n}"),
                    &format!("p{n}@example.com"),
                    Role::Admin,
                ))
                .await
                .unwrap()
        }));
    }
    let mut made = 0;
    for setup in setups {
        made += usize::from(setup.await.unwrap());
    }
    assert_eq!(made, 1);
    assert_eq!(store.count_users().await.unwrap(), 1);

    let first = store.list_users().await.unwrap().remove(0);
    let mut second = user("u_second", "second@example.com", Role::Member);
    second.id = "u_second".into();
    store
        .insert_link(link(
            "inv_s",
            LinkKind::Invite,
            "second@example.com",
            None,
            0,
        ))
        .await
        .unwrap();
    let mut joiner = second.clone();
    joiner.email = String::new();
    assert!(matches!(
        store
            .redeem_link(&key_hash("link-inv_s"), joiner, at(1))
            .await
            .unwrap(),
        Redeemed::Done(_)
    ));
    assert!(matches!(
        store
            .set_role("u_second", Role::Admin, at(2))
            .await
            .unwrap(),
        Guarded::Done(_)
    ));
    for _ in 0..5 {
        let (a, b) = tokio::join!(
            store.set_role(&first.id, Role::Member, at(3)),
            store.set_role("u_second", Role::Member, at(3)),
        );
        let outcomes = [a.unwrap(), b.unwrap()];
        let refused = outcomes
            .iter()
            .filter(|o| matches!(o, Guarded::LastAdmin))
            .count();
        assert_eq!(refused, 1, "{outcomes:?}");
        let admins = store
            .list_users()
            .await
            .unwrap()
            .iter()
            .filter(|u| u.role == Role::Admin)
            .count();
        assert_eq!(admins, 1);
        // Both admins again for the next round.
        store.set_role(&first.id, Role::Admin, at(4)).await.unwrap();
        store
            .set_role("u_second", Role::Admin, at(4))
            .await
            .unwrap();
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn only_a_live_session_of_a_person_who_is_still_an_admin_administers() {
    let db = TestDb::create("accounts_administers").await;
    let store = db.store();
    for (id, email) in [("u1", "ada@example.com"), ("u2", "grace@example.com")] {
        let person = user(id, email, Role::Admin);
        if id == "u1" {
            store.insert_first_user(person).await.unwrap();
            continue;
        }
        sqlx::query(
            "INSERT INTO struct.accounts (id, email, role, password_hash, created_by) \
             VALUES ($1, $2, 'admin', 'x', 'invitation')",
        )
        .bind(id)
        .bind(email)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    for (id, person) in [("ses_ada", "u1"), ("ses_grace", "u2")] {
        store.insert_session(session(id, person, 0)).await.unwrap();
    }
    let administers = |id: &'static str, now| {
        let pool = db.pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL search_path TO struct")
                .execute(&mut *tx)
                .await
                .unwrap();
            InstallationTables
                .key_administers(&mut tx, id, now)
                .await
                .unwrap()
        }
    };
    assert!(administers("ses_ada", at(60)).await);
    assert!(administers("ses_grace", at(60)).await);
    assert!(!administers("ses_ada", at(7 * 86_400 + 1)).await);
    assert!(!administers("ses_unknown", at(60)).await);
    store.set_role("u2", Role::Member, at(61)).await.unwrap();
    assert!(!administers("ses_grace", at(62)).await);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publication_rechecks_a_persons_session_as_it_does_a_key() {
    let db = TestDb::create("accounts_recheck").await;
    let store = db.store();
    store
        .insert_first_user(user("u1", "ada@example.com", Role::Admin))
        .await
        .unwrap();
    store
        .insert_session(session("ses_live", "u1", 0))
        .await
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL search_path TO struct")
        .execute(&mut *tx)
        .await
        .unwrap();
    let permits = |id: &'static str, now| {
        let id = id.to_owned();
        (id, now)
    };
    for (id, now, expected) in [
        ("ses_live", at(60), true),
        ("ses_live", at(7 * 86_400 + 1), false),
        ("ses_unknown", at(60), false),
    ] {
        let (id, now) = permits(id, now);
        let allowed = InstallationTables
            .key_permits(&mut tx, &id, "observations:publish", now)
            .await
            .unwrap();
        assert_eq!(allowed, expected, "{id}");
    }
    tx.rollback().await.unwrap();
    store.remove_user("u1").await.ok();
    db.finish().await;
}
