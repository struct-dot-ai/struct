//! The seven synthetic monitor routes through the router, with the synthetic monitors and the
//! monitors in memory and an endpoint on loopback, which these tests let requests reach. A
//! synthetic monitor that alerts owns an ordinary condition monitor, written through the monitor
//! routes; header values are stored sealed and never answered or repeated; a test and a run on
//! request store nothing.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode as AxumStatus;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::monitoring::{MemoryMonitorStore, MonitorStore, Monitoring, SaveChecks};
use struct_api::store::MemoryStore;
use struct_api::synthetic::alert::OWNER_LABEL;
use struct_api::synthetic::store::{MemorySyntheticStore, SyntheticStore};
use struct_api::synthetic::{HeaderSealer, Refusal, Synthetics, Wording, MASK, MAX_MONITORS};
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_credentials::Credentials;
use struct_notify::outbound::JobHttp;
use struct_notify::Network;

const SECRET: &str = "s3cr3t-header-value";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

struct Server {
    app: App,
    key: String,
    synthetic: Arc<MemorySyntheticStore>,
    monitors: Arc<MemoryMonitorStore>,
    base: String,
}

/// An endpoint on loopback: `/ok` answers 200, `/fail` 503.
async fn endpoint() -> String {
    let app = Router::new()
        .route("/ok", get(|| async { "healthy" }))
        .route("/fail", get(|| async { AxumStatus::SERVICE_UNAVAILABLE }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

async fn server_with(credentials: Credentials) -> Server {
    server_given(credentials, |synthetics| synthetics).await
}

async fn server_given(
    credentials: Credentials,
    given: impl FnOnce(Synthetics) -> Synthetics,
) -> Server {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
    let key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(key.clone()),
    )
    .await
    .unwrap();
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await.unwrap();
    let monitors = Arc::new(MemoryMonitorStore::new());
    let synthetic = Arc::new(MemorySyntheticStore::new());
    let http = JobHttp::new(vec!["127.0.0.1".parse::<Network>().unwrap()], None).unwrap();
    let synthetics = given(Synthetics {
        retry_pause: Duration::ZERO,
        ..Synthetics::new(synthetic.clone(), http, credentials)
    });
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(Monitoring {
        store: monitors.clone(),
        save_checks: SaveChecks::Pass,
        ..Monitoring::in_memory()
    })
    .with_synthetics(synthetics);
    Server {
        app,
        key,
        synthetic,
        monitors,
        base: endpoint().await,
    }
}

async fn server() -> Server {
    server_with(Credentials::from_key_text("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap())
        .await
}

impl Server {
    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api{path}"))
            .header("host", "localhost")
            .header("authorization", format!("Bearer {}", self.key));
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = router(InstallationKeys::new(self.app.clone()), Limits::default())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn json(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, text) = self.send(method, path, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn definition(&self, name: &str, path: &str) -> Value {
        json!({
            "name": name,
            "url": format!("{}{path}", self.base),
            "intervalSeconds": 300,
            "timeoutSeconds": 5,
            "headers": {"X-Api-Key": SECRET},
        })
    }
}

#[tokio::test]
async fn a_synthetic_monitor_is_created_read_listed_changed_and_deleted_with_its_alert() {
    let server = server().await;
    let (status, created) = server
        .json(
            "POST",
            "/synthetic-monitors",
            Some(server.definition("checkout", "/ok")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["headers"], json!({"X-Api-Key": MASK}));
    assert_eq!(created["severity"], "critical");
    assert_eq!(created["locations"], json!(["self-hosted"]));
    assert_eq!(created["assertions"]["statuses"], json!(["2xx"]));

    // Its alert: a condition monitor labelled with it, that ignores missing data.
    let rule_id = created["alertMonitorId"].as_str().unwrap().to_owned();
    let rule = server.monitors.monitor(&rule_id).await.unwrap().unwrap();
    assert_eq!(rule.source_type, "condition");
    assert_eq!(rule.labels[OWNER_LABEL], json!(id));
    let condition = rule.source_config["condition"].to_string();
    assert!(
        condition.contains("synthetic.monitor.consecutive_failures"),
        "{condition}"
    );
    let (_, read) = server
        .json("GET", &format!("/monitors/{rule_id}"), None)
        .await;
    assert_eq!(read["kind"], "synthetic", "{read}");

    // The value is sealed in the store and never answered.
    let stored = server.synthetic.get(&id).await.unwrap().unwrap();
    assert!(!stored.headers.as_deref().unwrap().contains(SECRET));
    let (status, listed) = server.send("GET", "/synthetic-monitors", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!listed.contains(SECRET));
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["maxMonitors"], MAX_MONITORS);
    assert_eq!(listed["monitors"][0]["id"], json!(id));

    // A change that sends the mask back keeps the stored value; one rename renames the rule.
    let (status, changed) = server
        .json(
            "PATCH",
            &format!("/synthetic-monitors/{id}"),
            Some(json!({"name": "checkout-api", "headers": {"X-Api-Key": MASK}, "severity": "warning"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["name"], "checkout-api");
    assert_eq!(changed["severity"], "warning");
    let synthetics = server.app.synthetics().unwrap();
    let stored = server.synthetic.get(&id).await.unwrap().unwrap();
    assert_eq!(
        synthetics.open(&id, stored.headers.as_deref()).unwrap(),
        vec![("X-Api-Key".to_owned(), SECRET.to_owned())]
    );
    let rule = server.monitors.monitor(&rule_id).await.unwrap().unwrap();
    assert!(rule.name.contains("checkout-api"), "{}", rule.name);

    // Alerting turned off deletes the rule; back on makes a new one.
    let (_, off) = server
        .json(
            "PATCH",
            &format!("/synthetic-monitors/{id}"),
            Some(json!({"alert": false})),
        )
        .await;
    assert_eq!(off["alertMonitorId"], Value::Null);
    assert!(server.monitors.monitor(&rule_id).await.unwrap().is_none());
    let (_, on) = server
        .json(
            "PATCH",
            &format!("/synthetic-monitors/{id}"),
            Some(json!({"alert": true})),
        )
        .await;
    let new_rule = on["alertMonitorId"].as_str().unwrap().to_owned();

    let (status, _) = server
        .send("DELETE", &format!("/synthetic-monitors/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(server.monitors.monitor(&new_rule).await.unwrap().is_none());
    let (status, _) = server
        .send("GET", &format!("/synthetic-monitors/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .send("DELETE", &format!("/synthetic-monitors/{id}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_test_and_a_run_on_request_answer_the_run_and_store_nothing() {
    let server = server().await;
    let (status, passed) = server
        .json(
            "POST",
            "/synthetic-monitors/test",
            Some(server.definition("probe", "/ok")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{passed}");
    assert_eq!(passed["passed"], true);
    assert_eq!(passed["attempts"], 1);
    assert_eq!(passed["statusCode"], 200);
    assert!(server.synthetic.list(false).await.unwrap().is_empty());

    let mut definition = server.definition("down", "/fail");
    definition["alert"] = json!(false);
    let (_, created) = server
        .json("POST", "/synthetic-monitors", Some(definition))
        .await;
    let id = created["id"].as_str().unwrap();
    let (status, run) = server
        .json("POST", &format!("/synthetic-monitors/{id}/run"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["passed"], false);
    assert_eq!(run["attempts"], 2);
    assert_eq!(run["errorType"], "status");
    let stored = server.synthetic.get(id).await.unwrap().unwrap();
    assert_eq!(stored.last_run_at, None);
    assert_eq!(stored.consecutive_failures, 0);
    assert!(server.monitors.live_monitors().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_definition_never_repeats_what_was_sent() {
    let server = server().await;
    // A body that fails validation: 422 without its input.
    let (status, text) = server
        .send(
            "POST",
            "/synthetic-monitors",
            Some(json!({"name": "x", "url": "https://example.com/", "headers": {"X-Api-Key": 7}, "timeoutSeconds": SECRET})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
    assert!(!text.contains(SECRET), "{text}");
    // A header the guard owns: 400 naming its place.
    let mut definition = server.definition("x", "/ok");
    definition["headers"] = json!({"Host": SECRET});
    let (status, text) = server
        .send("POST", "/synthetic-monitors", Some(definition))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("invalid_synthetic_monitor"));
    assert!(!text.contains(SECRET), "{text}");
    // A private address outside the allowed networks.
    let mut definition = server.definition("x", "/ok");
    definition["url"] = json!("http://10.0.0.7/health");
    let (status, text) = server
        .send("POST", "/synthetic-monitors", Some(definition))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("unsafe_synthetic_monitor_url"), "{text}");
    assert!(server.synthetic.list(false).await.unwrap().is_empty());
}

#[tokio::test]
async fn names_are_unique_and_an_installation_has_at_most_fifty() {
    let server = server().await;
    let quiet =
        |name: String| json!({"name": name, "url": format!("{}/ok", server.base), "alert": false});
    for i in 0..MAX_MONITORS {
        let (status, body) = server
            .json(
                "POST",
                "/synthetic-monitors",
                Some(quiet(format!("check-{i}"))),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = server
        .json("POST", "/synthetic-monitors", Some(quiet("check-0".into())))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let first = server.synthetic.list(false).await.unwrap()[0].id.clone();
    server
        .send("DELETE", &format!("/synthetic-monitors/{first}"), None)
        .await;
    let (status, body) = server
        .json("POST", "/synthetic-monitors", Some(quiet("check-1".into())))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "synthetic_monitor_name_taken");
}

#[tokio::test]
async fn headers_need_the_servers_key_and_a_definition_without_them_does_not() {
    let server = server_with(Credentials::default()).await;
    let (status, text) = server
        .send(
            "POST",
            "/synthetic-monitors",
            Some(server.definition("x", "/ok")),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE"));
    let (status, text) = server
        .send(
            "POST",
            "/synthetic-monitors",
            Some(json!({"name": "x", "url": format!("{}/ok", server.base)})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
}

/// A host's sealer: the synthetic monitor's id and its headers as JSON, reversed. What it stores
/// is what it opens, for that synthetic monitor only.
struct Reversed;

impl HeaderSealer for Reversed {
    fn seal(&self, id: &str, headers: &[(String, String)]) -> Result<String, Refusal> {
        Ok(serde_json::to_string(&(id, headers))
            .unwrap()
            .chars()
            .rev()
            .collect())
    }

    fn open(&self, id: &str, sealed: &str) -> Result<Vec<(String, String)>, String> {
        let text: String = sealed.chars().rev().collect();
        let (owner, headers): (String, Vec<(String, String)>) =
            serde_json::from_str(&text).map_err(|_| "unreadable".to_owned())?;
        if owner == id {
            Ok(headers)
        } else {
            Err("sealed for another synthetic monitor".to_owned())
        }
    }
}

#[tokio::test]
async fn a_host_gives_its_own_sealer_location_and_words() {
    let words = "A workspace can have 50 synthetic monitors.";
    let server = server_given(Credentials::default(), |synthetics| {
        synthetics
            .with_header_sealer(Arc::new(Reversed))
            .with_location("region-a")
            .with_wording(Wording {
                limit_reached: words.to_owned(),
            })
    })
    .await;
    let mut definition = server.definition("first", "/ok");
    definition["alert"] = json!(false);
    let (status, body) = server
        .json("POST", "/synthetic-monitors", Some(definition))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["headers"], json!({"X-Api-Key": MASK}));
    assert_eq!(body["locations"], json!(["region-a"]));
    let stored = server.synthetic.list(false).await.unwrap().remove(0);
    let sealed = stored.headers.clone().unwrap();
    assert!(Reversed.open(&stored.id, &sealed).unwrap()[0].1 == SECRET);
    assert_eq!(stored.locations, vec!["region-a".to_owned()]);

    let (status, body) = server
        .json(
            "POST",
            &format!("/synthetic-monitors/{}/run", stored.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["passed"], json!(true), "{body}");

    for i in 1..MAX_MONITORS {
        let quiet = json!({"name": format!("check-{i}"), "url": format!("{}/ok", server.base), "alert": false});
        let (status, body) = server
            .json("POST", "/synthetic-monitors", Some(quiet))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let quiet = json!({"name": "one-more", "url": format!("{}/ok", server.base), "alert": false});
    let (status, text) = server
        .send("POST", "/synthetic-monitors", Some(quiet))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(words), "{text}");
    assert!(!text.contains(SECRET));
}
