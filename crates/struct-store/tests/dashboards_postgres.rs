//! The dashboard routes over PostgreSQL: every one of the 15 that use rows, through the router, with
//! the saved library in [`PgDashboardStore`] on a migrated schema, reached through PgBouncer in
//! transaction mode when `STRUCT_STORE_TEST_URL` names one. Every test is `#[ignore]`d: it needs
//! `STRUCT_STORE_TEST_ADMIN_URL` (README.md, "Tests that need PostgreSQL"). Each test makes a
//! database of its own and drops it when it passes.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use std::collections::BTreeMap;

use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::conformance::{send, CaseRequest};
use struct_api::dashboards::{Dashboards, DashboardsConfig};
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_store::dashboards::PgDashboardStore;
use struct_store::{connect_options, migrate, MigrateOptions, Schema};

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
    admin: PgPool,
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
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&store_url()).unwrap().database(&name))
            .await
            .unwrap();
        TestDb { name, admin, pool }
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&self.admin)
            .await
            .unwrap()
    }

    async fn finish(self) {
        self.pool.close().await;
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
}

/// The API on this database's dashboards, with telemetry in memory, and its administrator key.
async fn api(db: &TestDb) -> (App, String) {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(SystemClock);
    let admin_key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await.unwrap();
    let telemetry = Telemetry::new(Arc::new(MemoryTelemetry::default()));
    let reader = telemetry.dashboard_reader("local");
    let dashboards = PgDashboardStore::new(db.pool.clone(), Schema::new(SCHEMA).unwrap());
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations_in_memory()
    .with_telemetry(telemetry)
    .with_dashboards(Dashboards::new(
        Arc::new(dashboards),
        DashboardsConfig::default(),
        reader,
    ));
    (app, format!("Bearer {admin_key}"))
}

/// One request through the router, answered with its status and its JSON body.
macro_rules! send {
    ($routes:expr, $method:expr, $path:expr, $key:expr, $body:expr $(,)?) => {{
        let request = CaseRequest {
            method: String::from($method),
            path: String::from($path),
            query: None,
            headers: BTreeMap::new(),
            json: $body,
            body: None,
        };
        let answer = send(&$routes, &request, Some($key.clone())).await.unwrap();
        (answer.status, answer.json().unwrap_or(Value::Null))
    }};
}

fn board(title: &str, folder: Option<&str>) -> String {
    let mut document = json!({
        "format":"struct.dashboard/v1", "title":title, "time":{"range":"1h"},
        "queries":{"size":{"kind":"query","result":"scalar","queries":[
            {"name":"n","signal":"traces","aggregation":"count()"}
        ]}},
        "panels":{"depth":{"type":"stat","query":"size"}}, "layout":[["depth"]]
    });
    if let Some(folder) = folder {
        document["folder"] = json!(folder);
    }
    document.to_string()
}

fn slo_board(slo: &str) -> String {
    json!({
        "format":"struct.dashboard/v1", "title":"Budgets", "time":{"range":"1h"},
        "panels":{"budget":{"type":"slo","slo":slo}}, "layout":[["budget"]]
    })
    .to_string()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn every_dashboard_route_reads_and_writes_postgresql() {
    let db = TestDb::create("dashboard_routes").await;
    let (app, admin) = api(&db).await;
    let router = router(InstallationKeys::new(app), Limits::default());

    let (status, created) = send!(
        router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": board("Queue", Some("Ops")), "idempotencyKey": "first"})),
    );
    assert_eq!(status, 201, "{created}");
    let id = created["dashboard"]["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, again) = send!(
        router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": board("Queue", Some("Ops")), "idempotencyKey": "first"})),
    );
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["dashboard"]["dashboard"]["id"], id.as_str());
    let table = format!("{SCHEMA}.dashboards");
    assert_eq!(db.count(&format!("SELECT count(*) FROM {table}")).await, 1);

    let (status, listed) = send!(router, "GET", "/api/dashboards", &admin, None);
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["dashboards"][0]["id"], id.as_str());
    let (status, read) = send!(
        router,
        "GET",
        &format!("/api/dashboards/{id}"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["documentText"], board("Queue", Some("Ops")));

    let (status, updated) = send!(
        router,
        "PUT",
        &format!("/api/dashboards/{id}"),
        &admin,
        Some(json!({"document": board("Queue depth", Some("Ops")), "expectedVersion": 1})),
    );
    assert_eq!(status, 200, "{updated}");
    let (status, stale) = send!(
        router,
        "PUT",
        &format!("/api/dashboards/{id}"),
        &admin,
        Some(json!({"document": board("Lost", Some("Ops")), "expectedVersion": 1})),
    );
    assert_eq!(status, 409, "{stale}");
    let (status, panel) = send!(
        router,
        "PUT",
        &format!("/api/dashboards/{id}/panels/depth"),
        &admin,
        Some(
            json!({"panel": {"type":"stat","query":"size","title":"Depth"}, "expectedVersion": 2})
        ),
    );
    assert_eq!(status, 200, "{panel}");

    let (status, versions) = send!(
        router,
        "GET",
        &format!("/api/dashboards/{id}/versions"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{versions}");
    assert_eq!(versions["versions"].as_array().unwrap().len(), 3);
    let (status, first) = send!(
        router,
        "GET",
        &format!("/api/dashboards/{id}/versions/1"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["documentText"], board("Queue", Some("Ops")));
    let (status, diff) = send!(
        router,
        "GET",
        &format!("/api/dashboards/{id}/diff?from=1&to=3"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{diff}");
    let (status, restored) = send!(
        router,
        "POST",
        &format!("/api/dashboards/{id}/versions/1/restore"),
        &admin,
        Some(json!({"expectedVersion": 3})),
    );
    assert_eq!(status, 200, "{restored}");
    let versions = format!("{SCHEMA}.dashboard_versions");
    assert_eq!(
        db.count(&format!(
            "SELECT count(*) FROM {versions} WHERE restored_from_version = 1"
        ))
        .await,
        1
    );

    let (status, latest) = send!(
        router,
        "GET",
        &format!("/api/dashboards/{id}"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{latest}");
    let updated_at = latest["dashboard"]["updatedAt"].clone();
    assert!(updated_at.is_string(), "{latest}");
    let (status, visibility) = send!(
        router,
        "PUT",
        &format!("/api/dashboards/{id}/visibility"),
        &admin,
        Some(
            json!({"visibility": "private", "expectedVersion": 4, "expectedUpdatedAt": updated_at})
        ),
    );
    assert_eq!(status, 200, "{visibility}");
    let (status, refused) = send!(
        router,
        "PUT",
        "/api/dashboard-home",
        &admin,
        Some(json!({"dashboardId": id}))
    );
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["detail"]["code"], "dashboard_private");
    let updated_at = visibility["dashboard"]["updatedAt"].clone();
    let (status, shared) = send!(
        router,
        "PUT",
        &format!("/api/dashboards/{id}/visibility"),
        &admin,
        Some(json!({"visibility": "team", "expectedVersion": 4, "expectedUpdatedAt": updated_at}))
    );
    assert_eq!(status, 200, "{shared}");
    let (status, home) = send!(
        router,
        "PUT",
        "/api/dashboard-home",
        &admin,
        Some(json!({"dashboardId": id}))
    );
    assert_eq!(status, 200, "{home}");
    let (status, home) = send!(router, "GET", "/api/dashboard-home", &admin, None);
    assert_eq!(status, 200, "{home}");
    assert_eq!(home["source"], "chosen");
    let (status, folders) = send!(router, "GET", "/api/dashboard-folders", &admin, None);
    assert_eq!(status, 200, "{folders}");
    assert!(folders.to_string().contains("Ops"), "{folders}");

    let (status, deleted) = send!(
        router,
        "DELETE",
        &format!("/api/dashboards/{id}?expectedVersion=4"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(
        db.count(&format!(
            "SELECT count(*) FROM {table} WHERE deleted_at IS NOT NULL"
        ))
        .await,
        1
    );
    let (status, back) = send!(
        router,
        "POST",
        &format!("/api/dashboards/{id}/restore"),
        &admin,
        None
    );
    assert_eq!(status, 200, "{back}");
    assert_eq!(
        db.count(&format!(
            "SELECT count(*) FROM {table} WHERE deleted_at IS NULL"
        ))
        .await,
        1
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn concurrent_saves_of_one_version_keep_exactly_one() {
    let db = TestDb::create("dashboard_races").await;
    let (app, admin) = api(&db).await;
    let router = router(InstallationKeys::new(app), Limits::default());
    let (status, created) = send!(
        router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": board("Queue", None)}))
    );
    assert_eq!(status, 201, "{created}");
    let id = created["dashboard"]["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let saves = (0..6).map(|n| {
        let router = router.clone();
        let admin = admin.clone();
        let path = format!("/api/dashboards/{id}");
        tokio::spawn(async move {
            send!(
                router,
                "PUT",
                &path,
                admin,
                Some(json!({"document": board(&format!("Queue {n}"), None), "expectedVersion": 1}))
            )
            .0
        })
    });
    let mut statuses = Vec::new();
    for save in saves.collect::<Vec<_>>() {
        statuses.push(save.await.unwrap());
    }
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 409).count(),
        5,
        "{statuses:?}"
    );
    let versions = format!("{SCHEMA}.dashboard_versions");
    assert_eq!(
        db.count(&format!("SELECT count(*) FROM {versions}")).await,
        2
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_slo_panel_is_checked_against_the_installations_slos() {
    let db = TestDb::create("dashboard_slos").await;
    let (app, admin) = api(&db).await;
    let router = router(InstallationKeys::new(app), Limits::default());
    let (status, refused) = send!(
        router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": slo_board("checkout")}))
    );
    assert_eq!(status, 422, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("names SLO 'checkout', which this installation doesn't have"),
        "{refused}"
    );
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {SCHEMA}.slos (id, name, service, indicator, target_percent, window_days, enabled) \
         VALUES ('checkout', 'Checkout', 'checkout', 'availability', 99.9, 30, true)"
    )))
    .execute(&db.admin)
    .await
    .unwrap();
    let (status, created) = send!(
        router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": slo_board("checkout")}))
    );
    assert_eq!(status, 201, "{created}");
    db.finish().await;
}
