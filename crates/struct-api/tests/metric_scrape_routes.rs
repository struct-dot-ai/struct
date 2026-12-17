//! The six metric scrape routes through the router, over endpoints kept in memory: what each
//! answers, how each refuses, and that a sign-in is never shown, as the hosted API answers.

use std::sync::Arc;

use axum::body::Body;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_credentials::Credentials;
use struct_notify::outbound::JobHttp;
use struct_notify::SystemResolver;
use struct_scrape::fetch::Fetcher;
use struct_scrape::seal::NO_KEY;
use struct_scrape::store::{MemoryScrapeStore, ScrapeStore};
use struct_scrape::Scrapes;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn key() -> Credentials {
    Credentials::from_key_text("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap()
}

/// A server whose endpoints are in memory (returned, to read the rows), sealing sign-ins with
/// `sealer`, whose scrapes may reach this machine.
async fn server(sealer: Credentials) -> (App, String, Arc<MemoryScrapeStore>) {
    let endpoints = Arc::new(MemoryScrapeStore::new());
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
    let http = JobHttp::new(vec!["127.0.0.0/8".parse().unwrap()], None).unwrap();
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_scrapes(Scrapes::new(
        endpoints.clone(),
        Arc::new(sealer),
        Fetcher::new(http, Arc::new(SystemResolver)),
    ));
    (app, admin_key, endpoints)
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
        .uri(format!("/api{path}"))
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

/// An endpoint on this machine answering every request with `text`.
async fn endpoint(text: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    format!("http://{address}/metrics")
}

#[tokio::test]
async fn an_endpoint_is_listed_added_turned_off_and_removed_without_its_sign_in() {
    let (app, admin, stored) = server(key()).await;
    let (status, listed) = send(&app, &admin, "GET", "/metric-scrape-endpoints", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        listed,
        json!({"observabilityEnabled": true, "scraping": false, "scrapeIntervalSeconds": 60,
               "maxEndpoints": 20, "endpoints": []})
    );

    let (status, added) = send(
        &app,
        &admin,
        "POST",
        "/metric-scrape-endpoints",
        Some(
            json!({"name": "billing-db", "url": "https://metrics.example.com/metrics",
                    "auth": {"type": "bearer", "token": "s3cret-token"}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let id = added["id"].as_str().unwrap().to_owned();
    assert_eq!(
        added,
        json!({"id": id, "name": "billing-db", "url": "https://metrics.example.com/metrics",
               "preset": "generic", "authType": "bearer", "enabled": true, "lastScrapeAt": null,
               "lastSuccessAt": null, "lastError": null, "lastSamples": null})
    );
    let row = &stored.endpoints(false).await.unwrap()[0];
    let sealed = row.credentials.as_deref().unwrap();
    assert!(
        !sealed.contains("s3cret-token"),
        "the sign-in is stored sealed"
    );

    let (status, again) = send(
        &app,
        &admin,
        "POST",
        "/metric-scrape-endpoints",
        Some(json!({"name": "billing-db", "url": "https://other.example.com/metrics"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        again,
        json!({"detail": {"code": "endpoint_name_taken",
                          "message": "An endpoint named billing-db already exists"}})
    );

    let path = format!("/metric-scrape-endpoints/{id}");
    let (status, changed) = send(
        &app,
        &admin,
        "PATCH",
        &path,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed["enabled"], json!(false));
    let (_, listed) = send(&app, &admin, "GET", "/metric-scrape-endpoints", None).await;
    assert_eq!(listed["endpoints"], json!([changed]));
    assert!(!listed.to_string().contains("s3cret-token"));

    let (status, _) = send(&app, &admin, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for (method, body) in [("DELETE", None), ("PATCH", Some(json!({"enabled": true})))] {
        let (status, gone) = send(&app, &admin, method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(gone, json!({"detail": "Scrape endpoint not found"}));
    }
}

#[tokio::test]
async fn an_endpoint_that_cannot_be_stored_is_refused_as_the_hosted_api_refuses_it() {
    let (app, admin, stored) = server(key()).await;
    let add = |body: Value| {
        let app = app.clone();
        let admin = admin.clone();
        async move { send(&app, &admin, "POST", "/metric-scrape-endpoints", Some(body)).await }
    };
    let (status, unsafe_url) = add(json!({"url": "https://user:pw@metrics.example.com/m"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(unsafe_url["detail"]["code"], "unsafe_provider_url");
    let (status, missing) = add(json!({"preset": "supabase"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(missing["detail"]["code"], "invalid_endpoint", "{missing}");
    let (status, unknown) =
        add(json!({"preset": "nonesuch", "url": "https://m.example.com/"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(unknown["detail"]["code"], "invalid_endpoint", "{unknown}");

    // A malformed body is a 422 that never repeats a secret.
    let (status, invalid) =
        add(json!({"url": 7, "auth": {"type": "digest", "password": ["hunter2"]}})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let locations: Vec<&Value> = invalid["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| &issue["loc"])
        .collect();
    assert_eq!(
        locations,
        [
            &json!(["body", "url"]),
            &json!(["body", "auth", "type"]),
            &json!(["body", "auth", "password"])
        ]
    );
    assert!(!invalid.to_string().contains("hunter2"), "{invalid}");
    let (status, absent) = send(&app, &admin, "POST", "/metric-scrape-endpoints", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(absent["detail"][0]["loc"], json!(["body"]));
    let (status, _) = send(
        &app,
        &admin,
        "PATCH",
        "/metric-scrape-endpoints/x",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(stored.endpoints(false).await.unwrap().is_empty());

    // Without the installation's key, a sign-in can't be sealed, but an endpoint without one is
    // stored.
    let (app, admin, _) = server(Credentials::default()).await;
    let (status, refused) = send(
        &app,
        &admin,
        "POST",
        "/metric-scrape-endpoints",
        Some(json!({"name": "db", "url": "https://metrics.example.com/m", "auth": {"type": "basic", "username": "u", "password": "p"}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refused,
        json!({"detail": {"code": "invalid_endpoint", "message": NO_KEY}})
    );
    let (status, _) = send(
        &app,
        &admin,
        "POST",
        "/metric-scrape-endpoints",
        Some(json!({"name": "db", "url": "https://metrics.example.com/m"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_presets_are_listed_and_a_test_scrape_says_what_came_back_and_stores_nothing() {
    let (app, admin, stored) = server(key()).await;
    let (status, presets) = send(
        &app,
        &admin,
        "GET",
        "/metric-scrape-endpoints/presets",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let keys: Vec<&str> = presets["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "supabase",
            "temporal_cloud",
            "redpanda_cloud",
            "clickhouse_cloud",
            "generic"
        ]
    );

    let url = endpoint(
        "# TYPE jobs_queued gauge\njobs_queued 7\n# TYPE rpc summary\nrpc_sum 1\nrpc_count 2\n",
    )
    .await;
    let (status, tested) = send(
        &app,
        &admin,
        "POST",
        "/metric-scrape-endpoints/test",
        Some(json!({"name": "queue", "url": url})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tested}");
    assert_eq!(tested["ok"], json!(true), "{tested}");
    assert_eq!(tested["error"], Value::Null);
    assert_eq!(tested["samples"], json!(3));
    assert_eq!(tested["metricCount"], json!(2));
    assert_eq!(
        tested["metrics"],
        json!([{"name": "jobs_queued", "type": "gauge", "samples": 1},
               {"name": "rpc", "type": "summary", "samples": 2}])
    );
    assert_eq!(tested["notAlertable"], json!(["rpc"]));
    assert!(stored.endpoints(false).await.unwrap().is_empty());
}
