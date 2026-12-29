//! The dashboard routes through the router, as a request reaches them: the key each takes, the
//! answers' shapes and cache policy, and a save whose panels run over the installation's
//! telemetry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;

use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::request::Parts;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::auth::{Caller, Vouched};
use struct_api::dashboards::service::Names;
use struct_api::dashboards::{Dashboards, DashboardsConfig};
use struct_api::error::ApiError;
use struct_api::observations::model::ObservationActor;
use struct_api::store::dashboards::MemoryDashboards;
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::store::StoreError;
use struct_api::time::FixedClock;
use struct_api::{
    router, ApiConfig, App, AppParts, InstallationKeys, Limits, RouteRef, SignIn, SignedIn,
};

fn now() -> DateTime<Utc> {
    "2026-12-03T00:00:00Z".parse().unwrap()
}

struct Answer {
    status: StatusCode,
    cache: Option<String>,
    json: Value,
}

/// One request; an empty `key` sends no credential.
async fn send(router: &Router, method: &str, path: &str, key: &str, body: Option<Value>) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost");
    if !key.is_empty() {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let cache = response
        .headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        cache,
        json: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// A server whose dashboards are in memory and whose save checks read the installation's
/// telemetry, with its administrator key.
async fn server(web_url: Option<&str>) -> (Router, String) {
    server_named(web_url, None).await
}

/// [`server`], its views naming people and keys with `names` when given.
async fn server_named(web_url: Option<&str>, names: Option<Arc<dyn Names>>) -> (Router, String) {
    let (app, admin_key) = app(web_url, names).await;
    (
        router(InstallationKeys::new(app), Limits::default()),
        admin_key,
    )
}

/// The app behind [`server_named`], and its administrator key.
async fn app(web_url: Option<&str>, names: Option<Arc<dyn Names>>) -> (App, String) {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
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
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations_in_memory()
    .with_telemetry(telemetry)
    .with_dashboards({
        let dashboards = Dashboards::new(
            Arc::new(MemoryDashboards::new()),
            DashboardsConfig {
                web_url: web_url.map(str::to_owned),
                ..DashboardsConfig::default()
            },
            reader,
        );
        match names {
            Some(names) => dashboards.with_names(names),
            None => dashboards,
        }
    });
    (app, admin_key)
}

fn board(title: &str) -> String {
    json!({
        "format":"struct.dashboard/v1", "title":title, "time":{"range":"1h"},
        "queries":{"size":{"kind":"query","result":"scalar","queries":[
            {"name":"n","signal":"traces","aggregation":"count()"}
        ]}},
        "panels":{"depth":{"type":"stat","query":"size"}}, "layout":[["depth"]]
    })
    .to_string()
}

async fn api_key(router: &Router, admin: &str, scopes: &[&str]) -> String {
    let created = send(
        router,
        "POST",
        "/api/api-keys/",
        admin,
        Some(json!({"name": "automation", "scopes": scopes})),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json);
    created.json["token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_saved_dashboard_is_served_through_the_routes() {
    let (router, admin) = server(Some("https://struct.example")).await;
    let created = send(
        &router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": board("Queue"), "visibility": "team"})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    assert_eq!(created.cache.as_deref(), Some("private, no-store"));
    let id = created.json["dashboard"]["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        created.json["link"],
        format!("https://struct.example/dashboards/{id}")
    );
    let panel = &created.json["panels"][0];
    assert_eq!(panel["panelId"], "depth");
    assert_eq!(panel["queries"], json!(["size"]));
    assert_ne!(panel["status"], "not_run");

    let listed = send(&router, "GET", "/api/dashboards", &admin, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.json);
    assert_eq!(listed.json["dashboards"][0]["id"], id);

    let read = send(
        &router,
        "GET",
        &format!("/api/dashboards/{id}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.json["documentText"], board("Queue"));

    let versions = send(
        &router,
        "GET",
        &format!("/api/dashboards/{id}/versions"),
        &admin,
        None,
    )
    .await;
    assert_eq!(versions.status, StatusCode::OK);
    assert_eq!(versions.json["versions"].as_array().unwrap().len(), 1);

    let home = send(
        &router,
        "PUT",
        "/api/dashboard-home",
        &admin,
        Some(json!({"dashboardId": id})),
    )
    .await;
    assert_eq!(home.status, StatusCode::OK, "{}", home.json);
    assert_eq!(home.json["source"], "chosen");
    let folders = send(&router, "GET", "/api/dashboard-folders", &admin, None).await;
    assert_eq!(folders.status, StatusCode::OK, "{}", folders.json);
}

#[tokio::test]
async fn a_key_reads_and_writes_only_with_its_dashboard_scopes() {
    let (router, admin) = server(None).await;
    let reader = api_key(&router, &admin, &["dashboards:read"]).await;
    let writer = api_key(&router, &admin, &["dashboards:read", "dashboards:write"]).await;
    let body = Some(json!({"document": board("Queue")}));

    let refused = send(&router, "POST", "/api/dashboards", &reader, body.clone()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json["detail"]["code"], "api_key_scope_required");

    let created = send(&router, "POST", "/api/dashboards", &writer, body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    let summary = &created.json["dashboard"]["dashboard"];
    assert_eq!(summary["visibility"], "team");
    let id = summary["id"].as_str().unwrap().to_owned();
    assert_eq!(created.json["link"], format!("/dashboards/{id}"));

    let listed = send(&router, "GET", "/api/dashboards", &reader, None).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json["dashboards"][0]["id"], id);

    // Visibility, deletion, the home and the folders take the administrator key: an API key is
    // not one.
    for (method, path) in [
        ("DELETE", format!("/api/dashboards/{id}")),
        ("GET", "/api/dashboard-home".to_owned()),
        ("GET", "/api/dashboard-folders".to_owned()),
    ] {
        let answer = send(&router, method, &path, &writer, None).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn the_schema_takes_a_dashboard_reader_and_every_answer_of_it_is_private() {
    let (app, admin) = app(None, None).await;
    let keys = router(InstallationKeys::new(app.clone()), Limits::default());
    let people = router(People { app }, Limits::default());
    let reader = api_key(&keys, &admin, &["dashboards:read"]).await;
    let other = api_key(&keys, &admin, &["monitors:read"]).await;
    for (router, method, key, status, code) in [
        (&keys, "GET", admin.as_str(), 200, Value::Null),
        (&keys, "GET", &reader, 200, Value::Null),
        (&people, "GET", "bo", 200, Value::Null),
        (&keys, "GET", &other, 403, json!("api_key_scope_required")),
        (&keys, "GET", "", 401, Value::Null),
        (&keys, "POST", &reader, 405, Value::Null),
    ] {
        let answer = send(router, method, "/api/dashboard-schema", key, None).await;
        assert_eq!(answer.status, status, "{method}: {}", answer.json);
        assert_eq!(answer.json["detail"]["code"], code, "{status}");
        let format = &answer.json["schema"]["x-format"];
        assert_eq!(format == "struct.dashboard/v1", status == 200, "{status}");
        assert_eq!(answer.cache.as_deref(), Some("private, no-store"));
    }
}

#[tokio::test]
async fn a_heatmap_keeps_the_roles_the_viewer_colors_and_takes_no_other() {
    let (router, admin) = server(None).await;
    let list = "/api/dashboards";
    let mut document: Value = serde_json::from_str(&board("Latency")).unwrap();
    document["queries"]["size"] = json!({"kind": "query", "result": "distribution", "step": "5m",
        "field": "duration", "buckets": 20, "queries": [{"name": "d", "signal": "traces"}]});
    document["panels"]["depth"]["type"] = json!("heatmap");
    for role in [None, Some("ok"), Some("error")] {
        if let Some(role) = role {
            document["panels"]["depth"]["role"] = json!(role);
        }
        let body = Some(json!({"document": document.to_string()}));
        let saved = send(&router, "POST", list, &admin, body).await;
        assert_eq!(saved.status, StatusCode::CREATED, "{}", saved.json);
        let id = saved.json["dashboard"]["dashboard"]["id"].as_str().unwrap();
        let read = send(&router, "GET", &format!("{list}/{id}"), &admin, None).await;
        assert_eq!(read.json["documentText"], document.to_string());
    }
    document["panels"]["depth"]["role"] = json!("primary");
    let body = Some(json!({"document": document.to_string()}));
    let refused = send(&router, "POST", list, &admin, body).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let at = &refused.json["detail"]["errors"][0]["where"];
    assert_eq!(at, "/panels/depth/role", "{}", refused.json);
    let listed = send(&router, "GET", list, &admin, None).await;
    assert_eq!(listed.json["dashboards"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn an_invalid_document_is_refused_and_nothing_is_saved() {
    let (router, admin) = server(None).await;
    let refused = send(
        &router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": "{\"format\": \"struct.dashboard/v1\"}"})),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused.json["detail"]["code"], "dashboard_invalid");
    let listed = send(&router, "GET", "/api/dashboards", &admin, None).await;
    assert_eq!(listed.json["dashboards"], json!([]));
}

/// Everyone named by their id, upper-cased.
struct Shouted;

#[async_trait]
impl Names for Shouted {
    async fn people(
        &self,
        user_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(user_ids
            .iter()
            .map(|id| (id.clone(), id.to_uppercase()))
            .collect())
    }

    async fn keys(
        &self,
        key_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(key_ids
            .iter()
            .map(|id| (id.clone(), id.to_uppercase()))
            .collect())
    }
}

#[tokio::test]
async fn the_names_the_dashboards_are_given_name_their_people() {
    let (router, admin) = server_named(None, Some(Arc::new(Shouted))).await;
    let created = send(
        &router,
        "POST",
        "/api/dashboards",
        &admin,
        Some(json!({"document": board("Queue")})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    assert_eq!(
        created.json["dashboard"]["dashboard"]["owner"]["name"],
        "ADMIN"
    );
    let listed = send(&router, "GET", "/api/dashboards", &admin, None).await;
    assert_eq!(listed.json["dashboards"][0]["updatedBy"]["name"], "ADMIN");
}

/// A sign-in other than the installation's keys: the bearer names a person, and `ada` is an
/// administrator of the workspace.
struct People {
    app: App,
}

#[async_trait]
impl SignIn for People {
    async fn sign_in(&self, _route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError> {
        let name = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_owned();
        let caller = Caller::Vouched(Arc::new(Vouched {
            actor: format!("person:{name}"),
            credential_id: format!("session-{name}"),
            key_rules: false,
            admin: name == "ada",
            observation_actor: ObservationActor {
                kind: "person".into(),
                channel: "web".into(),
                user_id: Some(name),
                ..ObservationActor::default()
            },
        }));
        Ok(SignedIn {
            app: self.app.clone(),
            caller: Some(caller),
        })
    }
}

#[tokio::test]
async fn a_vouched_administrator_chooses_the_home_and_a_member_does_not() {
    let (app, _) = app(None, None).await;
    let router = router(People { app }, Limits::default());
    let team = |title: &str| Some(json!({"document": board(title), "visibility": "team"}));
    let ada = send(&router, "POST", "/api/dashboards", "ada", team("Queue")).await;
    assert_eq!(ada.status, StatusCode::CREATED, "{}", ada.json);
    let ada_id = ada.json["dashboard"]["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bo = send(&router, "POST", "/api/dashboards", "bo", team("Payments")).await;
    assert_eq!(bo.status, StatusCode::CREATED, "{}", bo.json);
    let bo_id = bo.json["dashboard"]["dashboard"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let home = Some(json!({"dashboardId": ada_id}));
    let refused = send(&router, "PUT", "/api/dashboard-home", "bo", home.clone()).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.json);
    assert_eq!(refused.json["detail"]["code"], "dashboard_forbidden");
    let chosen = send(&router, "PUT", "/api/dashboard-home", "ada", home).await;
    assert_eq!(chosen.status, StatusCode::OK, "{}", chosen.json);
    let read = send(&router, "GET", "/api/dashboard-home", "bo", None).await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.json);
    assert_eq!(read.json["dashboard"]["id"], ada_id.as_str());

    let path = |id: &str| format!("/api/dashboards/{id}?expectedVersion=1");
    let not_hers = send(&router, "DELETE", &path(&ada_id), "bo", None).await;
    assert_eq!(not_hers.status, StatusCode::FORBIDDEN, "{}", not_hers.json);
    let deleted = send(&router, "DELETE", &path(&bo_id), "ada", None).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.json);
    let restore = format!("/api/dashboards/{bo_id}/restore");
    let restored = send(&router, "POST", &restore, "ada", None).await;
    assert_eq!(restored.status, StatusCode::OK, "{}", restored.json);
}
