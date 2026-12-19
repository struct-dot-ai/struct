//! A monitor's write guard on PostgreSQL, held by the evaluator's own store in one installation's
//! layout (`struct-monitors-postgres`), as a check holds it while it reads the monitor again and
//! writes its result. While it is held, the API answers an update of that monitor, a silence and
//! the end of a silence with the hosted API's `409` and changes nothing, so no edit lands between a
//! check's last read and its writes. The guard comes before the request's other refusals, as the
//! hosted routes take it first: a silence whose time has passed and a rename to another monitor's
//! name get the same `409` while it is held, and their own refusals once it is free. A delete takes
//! no guard, as in the hosted API, and another monitor's guard holds nothing up. Both sides name one
//! lock, `monitor-grouping:<schema>:<monitor>`: the API's writes are refused only while the
//! evaluator's store holds it.
//!
//! Ignored by default. It needs a PostgreSQL 16 whose role may create databases; the database it
//! makes is dropped at its end:
//!
//! ```text
//! STRUCT_EVALUATOR_TEST_POSTGRES_URL=postgresql://user:password@127.0.0.1:5432/postgres \
//! cargo test -p struct-evaluator --test write_guard_pg -- --ignored
//! ```

use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::postgres::{PgPool, PgPoolOptions};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::{get, send_json, Answer, ADMIN_KEY};
use struct_api::store::monitoring::{Monitoring, SaveChecks, TableResolver};
use struct_api::store::telemetry::Telemetry;
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_monitor_evaluator::config::PIPELINE_EVALUATOR_RUST;
use struct_monitors::MonitorStore as _;
use struct_monitors_postgres::PgStore;
use struct_store::{PgKeyStore, PgMonitorStore, Schema};

/// The installation's schema: the evaluator's store names every monitor's lock with it
/// (`OneSchema`).
const SCHEMA: &str = "struct";
/// The hosted API's answer while the guard is held (`MonitorGroupingBusy`).
const BUSY: &str = "Monitor grouping/state write is busy; retry.";

/// A database of this test's own, with the installation's tables: its pool, and what drops it.
struct Database {
    pool: PgPool,
    name: String,
    admin: PgPool,
}

impl Database {
    /// Close every connection to the database, then drop it.
    async fn drop(self) {
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {}", self.name)))
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn database() -> Database {
    let admin_url = std::env::var("STRUCT_EVALUATOR_TEST_POSTGRES_URL")
        .expect("STRUCT_EVALUATOR_TEST_POSTGRES_URL: see this file's header");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let name = format!("write_guard_pg_{}_{nanos}", std::process::id());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(struct_store::connect_options(&admin_url).unwrap())
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(&name);
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect_with(struct_store::connect_options(url.as_str()).unwrap())
        .await
        .unwrap();
    struct_store::migrate(
        &pool,
        &Schema::new(SCHEMA).unwrap(),
        &struct_store::MigrateOptions::default(),
    )
    .await
    .unwrap();
    Database { pool, name, admin }
}

/// The API over the database, with the administrator key. A save's check passes: these tests
/// read no telemetry.
async fn api(pool: &PgPool) -> App {
    let keys = Arc::new(PgKeyStore::new(pool.clone(), Schema::new(SCHEMA).unwrap()));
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
            pool.clone(),
            Schema::new(SCHEMA).unwrap(),
        )),
        resolver: Arc::new(TableResolver::default()),
        webhook_networks: Vec::new(),
        save_checks: SaveChecks::Pass,
    })
    .with_telemetry(Telemetry::for_cases(None).unwrap())
}

fn admin() -> String {
    format!("Bearer {ADMIN_KEY}")
}

/// A request through the router the server builds over `app`, signed in with the installation's
/// keys.
async fn send(app: &App, method: &str, path: &str, body: Value) -> Answer {
    let routes = router(InstallationKeys::new(app.clone()), Limits::default());
    send_json(&routes, method, path, body, &admin())
        .await
        .unwrap()
}

/// A monitor made through the API: its id.
async fn monitor(app: &App, name: &str) -> String {
    let made = send(
        app,
        "POST",
        "/api/monitors/",
        json!({
            "name": name,
            "sourceType": "condition",
            "sourceConfig": {"condition": {
                "version": "struct-condition/1",
                "kind": "monitor",
                "queries": [{"name": "errors", "signal": "logs",
                             "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
                             "aggregation": "count()"}],
                "window": "5m",
                "cadence": "1m",
                "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10},
                "presentation": {"headline": "checkout logged {value} errors"}
            }},
            "severity": "warning"
        }),
    )
    .await;
    assert_eq!(made.status, 201, "{:?}", made.json());
    made.json().unwrap()["id"].as_str().unwrap().to_owned()
}

/// What a read of the monitor shows of its name, severity and silence.
async fn shown(app: &App, id: &str) -> (Value, Value, Value) {
    let routes = router(InstallationKeys::new(app.clone()), Limits::default());
    let read = get(&routes, &format!("/api/monitors/{id}"), &admin())
        .await
        .unwrap();
    assert_eq!(read.status, 200, "{:?}", read.json());
    let read = read.json().unwrap();
    (
        read["name"].clone(),
        read["severity"].clone(),
        read["silencedUntil"].clone(),
    )
}

#[tokio::test]
#[ignore = "needs PostgreSQL: see this file's header"]
async fn the_api_s_edits_wait_out_the_guard_a_check_holds() {
    let db = database().await;
    let pool = db.pool.clone();
    let app = api(&pool).await;
    let checks = PgStore::open_installed(pool.clone(), SCHEMA)
        .unwrap()
        .installation();
    let id = monitor(&app, "Checkout errors").await;
    let other = monitor(&app, "Search errors").await;
    let path = format!("/api/monitors/{id}");
    let silence = format!("/api/monitors/{id}/silence");
    let until = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();

    // A check of the monitor holds its guard: every edit the hosted API guards is refused, and
    // nothing is written.
    let guard = checks
        .write_guard(&id, PIPELINE_EVALUATOR_RUST)
        .await
        .unwrap();
    let rename = json!({"name": "Checkout failures", "severity": "critical"});
    let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let answers = [
        ("an update", send(&app, "PUT", &path, rename.clone()).await),
        (
            "a silence",
            send(&app, "POST", &silence, json!({"silencedUntil": until})).await,
        ),
        (
            "the end of a silence",
            send(&app, "DELETE", &silence, Value::Null).await,
        ),
        // The guard comes before the request's other refusals, as the hosted routes take it first.
        (
            "a silence whose time has passed",
            send(&app, "POST", &silence, json!({"silencedUntil": past})).await,
        ),
        (
            "a rename to another monitor's name",
            send(&app, "PUT", &path, json!({"name": "Search errors"})).await,
        ),
    ];
    let answered: Vec<_> = answers
        .iter()
        .map(|(what, answer)| (*what, answer.status, answer.json()))
        .collect();
    assert_eq!(
        answered,
        [
            "an update",
            "a silence",
            "the end of a silence",
            "a silence whose time has passed",
            "a rename to another monitor's name"
        ]
        .map(|what| (what, 409, Some(json!({"detail": BUSY}))))
    );
    assert_eq!(
        shown(&app, &id).await,
        (json!("Checkout errors"), json!("warning"), Value::Null)
    );
    checks.release_write_guard(guard).await;

    // The check is done: the refusals of their own come back.
    let late = send(&app, "POST", &silence, json!({"silencedUntil": past})).await;
    assert_eq!(
        (late.status, late.json()),
        (
            400,
            Some(json!({"detail": "silencedUntil must be in the future."}))
        )
    );
    let taken = send(&app, "PUT", &path, json!({"name": "Search errors"})).await;
    assert_eq!(
        (taken.status, taken.json()),
        (
            409,
            Some(json!({"detail": "A monitor named 'Search errors' already exists."}))
        )
    );
    assert_eq!(
        shown(&app, &id).await,
        (json!("Checkout errors"), json!("warning"), Value::Null)
    );

    // The same edits go through.
    let renamed = send(&app, "PUT", &path, rename).await;
    assert_eq!(renamed.status, 200, "{:?}", renamed.json());
    let silenced = send(&app, "POST", &silence, json!({"silencedUntil": until})).await;
    assert_eq!(silenced.status, 200, "{:?}", silenced.json());
    let (name, severity, silenced_until) = shown(&app, &id).await;
    assert_eq!(
        (name, severity),
        (json!("Checkout failures"), json!("critical"))
    );
    assert!(silenced_until.is_string(), "{silenced_until}");
    let ended = send(&app, "DELETE", &silence, Value::Null).await;
    assert_eq!(
        ended.json(),
        Some(json!({"unsilenced": true, "ended": true}))
    );

    // The guard is the monitor's own: a check of another monitor holds nothing here up.
    let guard = checks
        .write_guard(&other, PIPELINE_EVALUATOR_RUST)
        .await
        .unwrap();
    let edited = send(&app, "PUT", &path, json!({"description": "Edited"})).await;
    assert_eq!(edited.status, 200, "{:?}", edited.json());
    checks.release_write_guard(guard).await;

    // A delete takes no guard, as in the hosted API.
    let guard = checks
        .write_guard(&id, PIPELINE_EVALUATOR_RUST)
        .await
        .unwrap();
    let deleted = send(&app, "DELETE", &path, Value::Null).await;
    assert_eq!(deleted.json(), Some(json!({"deleted": true})));
    checks.release_write_guard(guard).await;
    db.drop().await;
}
