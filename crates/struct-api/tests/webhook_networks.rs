//! The non-public networks an installation lets webhooks reach (`Monitoring::webhook_networks`),
//! through the routes that save webhooks: a notification group's destination and a monitor's own
//! delivery config, when they are created and when they are changed. With none listed, a webhook
//! naming a private address is refused as the hosted API refuses it (422 when the address is
//! written in the URL, 400 when a host name resolves to it), and a refused change leaves the row as
//! it was. With its network listed, both forms are accepted, and a change that sends a saved
//! webhook back masked keeps what is stored.

use std::sync::Arc;

use axum::body::Body;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::monitoring::{
    MemoryMonitorStore, Monitoring, Network, SaveChecks, TableResolver,
};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// A server whose monitor stores are in memory (returned, to read the rows), whose resolver
/// answers `private.example.com` with 10.0.0.7 and every other name with a public address, and
/// which lets webhooks reach `networks`.
async fn server(networks: &[&str]) -> (App, String, Arc<MemoryMonitorStore>) {
    let monitors = Arc::new(MemoryMonitorStore::new());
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
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(Monitoring {
        store: monitors.clone(),
        resolver: Arc::new(TableResolver::for_cases()),
        webhook_networks: networks
            .iter()
            .map(|network| Network::parse(network).unwrap())
            .collect(),
        // What a monitor reads is not what these tests are about: its save's checks pass.
        save_checks: SaveChecks::Pass,
    });
    (app, admin_key, monitors)
}

async fn send(
    app: &App,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {key}"));
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router(InstallationKeys::new(app.clone()), Limits::default())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post(app: &App, key: &str, path: &str, body: Value) -> (StatusCode, Value) {
    send(app, key, "POST", path, Some(body)).await
}

fn group(url: &str) -> Value {
    json!({"name": "On-call", "destinations": [{"type": "webhook", "config": {"url": url}}]})
}

fn monitor(url: &str) -> Value {
    json!({
        "name": "Checkout errors",
        "sourceType": "condition",
        "sourceConfig": {"condition": {
            "version": "struct-condition/1",
            "kind": "monitor",
            "queries": [{"name": "errors", "signal": "logs", "aggregation": "count()"}],
            "window": "5m",
            "cadence": "1m",
            "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10},
            "presentation": {"headline": "Checkout errors reached {value}"}
        }},
        "deliveryConfigs": [{"type": "webhook", "config": {"url": url}}]
    })
}

/// What each route answers for `url`, with these networks allowed: (group, monitor).
async fn answers(networks: &[&str], url: &str) -> ((StatusCode, Value), (StatusCode, Value)) {
    let (app, key, _) = server(networks).await;
    let group = post(&app, &key, "/api/notification-groups/", group(url)).await;
    let monitor = post(&app, &key, "/api/monitors/", monitor(url)).await;
    (group, monitor)
}

#[tokio::test]
async fn a_private_address_is_refused_by_default_in_either_form() {
    // Written in the URL: refused by the body's checks, as the hosted API's validation refuses it.
    let ((group, _), (monitor, body)) = answers(&[], "https://10.0.0.7/hook").await;
    assert_eq!(group, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(monitor, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["msg"], "Invalid value.", "{body}");
    assert!(body["detail"][0].get("input").is_none(), "{body}");
    // A host name that resolves there: refused when the save resolves it.
    let ((group, group_body), (monitor, monitor_body)) =
        answers(&[], "https://private.example.com/hook").await;
    assert_eq!(group, StatusCode::BAD_REQUEST, "{group_body}");
    assert_eq!(monitor, StatusCode::BAD_REQUEST, "{monitor_body}");
    assert!(
        monitor_body
            .to_string()
            .contains("resolves to non-public IP 10.0.0.7 (private)"),
        "{monitor_body}"
    );
}

#[tokio::test]
async fn a_private_address_in_an_allowed_network_is_accepted_in_either_form() {
    for url in ["https://10.0.0.7/hook", "https://private.example.com/hook"] {
        let ((group, group_body), (monitor, monitor_body)) = answers(&["10.0.0.0/8"], url).await;
        assert_eq!(group, StatusCode::CREATED, "{url}: {group_body}");
        assert_eq!(monitor, StatusCode::CREATED, "{url}: {monitor_body}");
    }
}

#[tokio::test]
async fn an_allowed_network_opens_only_itself() {
    // 10.0.0.7 is outside 192.168.0.0/16: still refused, in either form.
    let ((group, _), (monitor, _)) = answers(&["192.168.0.0/16"], "https://10.0.0.7/hook").await;
    assert_eq!(group, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(monitor, StatusCode::UNPROCESSABLE_ENTITY);
    let ((group, _), (monitor, _)) =
        answers(&["192.168.0.0/16"], "https://private.example.com/hook").await;
    assert_eq!(group, StatusCode::BAD_REQUEST);
    assert_eq!(monitor, StatusCode::BAD_REQUEST);
    // A single address is a network of one.
    let ((group, _), (monitor, _)) = answers(&["10.0.0.7"], "https://10.0.0.7/hook").await;
    assert_eq!(group, StatusCode::CREATED);
    assert_eq!(monitor, StatusCode::CREATED);
}

/// A public webhook, which every server here accepts.
const PUBLIC_URL: &str = "https://hooks.example.com/hook";

fn webhooks(url: &str) -> Value {
    json!([{"type": "webhook", "config": {"url": url}}])
}

/// What each change answers for `url`, with these networks allowed: (the group's `PATCH`, the
/// monitor's `PUT`), each changing the webhook of a group or a monitor saved with a public one.
/// An accepted change stores `url`; a refused one leaves the row as it was.
async fn update_answers(
    networks: &[&str],
    url: &str,
) -> ((StatusCode, Value), (StatusCode, Value)) {
    let (app, key, store) = server(networks).await;
    let (status, group) = post(&app, &key, "/api/notification-groups/", group(PUBLIC_URL)).await;
    assert_eq!(status, StatusCode::CREATED, "{group}");
    let (status, monitor) = post(&app, &key, "/api/monitors/", monitor(PUBLIC_URL)).await;
    assert_eq!(status, StatusCode::CREATED, "{monitor}");

    let before = store.groups();
    let path = format!("/api/notification-groups/{}", group["id"].as_str().unwrap());
    let change = json!({"destinations": webhooks(url)});
    let group = send(&app, &key, "PATCH", &path, Some(change)).await;
    let after = store.groups();
    if group.0 == StatusCode::OK {
        assert_eq!(
            after[0].destinations[0]["config"]["url"], url,
            "{}",
            group.1
        );
    } else {
        assert_eq!(after, before, "{url}: a refused change changed the group");
    }

    let before = store.monitors();
    let path = format!("/api/monitors/{}", monitor["id"].as_str().unwrap());
    let change = json!({"deliveryConfigs": webhooks(url)});
    let monitor = send(&app, &key, "PUT", &path, Some(change)).await;
    let after = store.monitors();
    if monitor.0 == StatusCode::OK {
        assert_eq!(
            after[0].delivery_configs[0]["config"]["url"], url,
            "{}",
            monitor.1
        );
    } else {
        assert_eq!(after, before, "{url}: a refused change changed the monitor");
    }
    (group, monitor)
}

#[tokio::test]
async fn a_change_to_a_private_address_is_checked_as_a_save_is() {
    // Its network listed: accepted, in either form.
    for url in ["https://10.0.0.7/hook", "https://private.example.com/hook"] {
        let ((group, group_body), (monitor, monitor_body)) =
            update_answers(&["10.0.0.0/8"], url).await;
        assert_eq!(group, StatusCode::OK, "{url}: {group_body}");
        assert_eq!(monitor, StatusCode::OK, "{url}: {monitor_body}");
    }
    // No network listed, or another one: refused, 422 when the address is written in the URL and
    // 400 when the change resolves a host name to it.
    for networks in [&[][..], &["192.168.0.0/16"][..]] {
        let ((group, _), (monitor, body)) = update_answers(networks, "https://10.0.0.7/hook").await;
        assert_eq!(group, StatusCode::UNPROCESSABLE_ENTITY, "{networks:?}");
        assert_eq!(
            monitor,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{networks:?}: {body}"
        );
        assert_eq!(body["detail"][0]["msg"], "Invalid value.", "{body}");
        assert!(body["detail"][0].get("input").is_none(), "{body}");
        let ((group, group_body), (monitor, monitor_body)) =
            update_answers(networks, "https://private.example.com/hook").await;
        for (status, body) in [(group, group_body), (monitor, monitor_body)] {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{networks:?}: {body}");
            assert!(
                body.to_string()
                    .contains("resolves to non-public IP 10.0.0.7 (private)"),
                "{body}"
            );
        }
    }
}

/// A saved webhook reads back masked: its URL's path, its secret and its header values. A change
/// that sends the masked webhooks back keeps what is stored and answers masked again, for a group
/// and for a monitor, whether the address in the allowed network is written in the URL or resolved
/// from its host name.
#[tokio::test]
async fn a_change_that_sends_masked_webhooks_back_keeps_them() {
    let (app, key, store) = server(&["10.0.0.0/8"]).await;
    let saved_webhooks = json!([
        {"type": "webhook", "config": {
            "url": "https://10.0.0.7/hook/path-secret-1",
            "hmacSecret": "hmac-secret-1",
            "headers": {"Authorization": "Bearer header-secret-1"}
        }},
        {"type": "webhook", "config": {
            "url": "https://private.example.com/hook?token=path-secret-2",
            "hmacSecret": "hmac-secret-2",
            "headers": {"X-Token": "header-secret-2"}
        }}
    ]);
    let masked = |answer: &Value| {
        let text = answer.to_string();
        assert!(text.contains("********"), "{text}");
        for secret in ["path-secret", "hmac-secret", "header-secret"] {
            assert!(!text.contains(secret), "{secret} is shown: {text}");
        }
    };

    // A notification group's destinations.
    let body = json!({"name": "On-call", "destinations": saved_webhooks});
    let (status, created) = post(&app, &key, "/api/notification-groups/", body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    masked(&created);
    let stored = store.groups()[0].destinations.clone();
    for secret in ["path-secret-1", "hmac-secret-2", "header-secret-1"] {
        assert!(Value::Array(stored.clone()).to_string().contains(secret));
    }
    let path = format!(
        "/api/notification-groups/{}",
        created["id"].as_str().unwrap()
    );
    let (status, read) = send(&app, &key, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    masked(&read);
    let change = json!({"name": "On-call, renamed", "destinations": read["destinations"]});
    let (status, changed) = send(&app, &key, "PATCH", &path, Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    masked(&changed);
    let group = &store.groups()[0];
    assert_eq!(group.name, "On-call, renamed");
    assert_eq!(group.destinations, stored);

    // A monitor's own deliveries.
    let mut body = monitor(PUBLIC_URL);
    body["deliveryConfigs"] = saved_webhooks;
    let (status, created) = post(&app, &key, "/api/monitors/", body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    masked(&created);
    let stored = store.monitors()[0].delivery_configs.clone();
    for secret in ["path-secret-1", "hmac-secret-2", "header-secret-1"] {
        assert!(Value::Array(stored.clone()).to_string().contains(secret));
    }
    let path = format!("/api/monitors/{}", created["id"].as_str().unwrap());
    let (status, read) = send(&app, &key, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    masked(&read);
    let change =
        json!({"name": "Checkout errors, renamed", "deliveryConfigs": read["deliveryConfigs"]});
    let (status, changed) = send(&app, &key, "PUT", &path, Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    masked(&changed);
    let monitor = &store.monitors()[0];
    assert_eq!(monitor.name, "Checkout errors, renamed");
    assert_eq!(monitor.delivery_configs, stored);
}
