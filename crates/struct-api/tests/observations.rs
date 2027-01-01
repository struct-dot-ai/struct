//! The Observation pipeline through the HTTP API, in memory: a draft is created and published, its
//! configuration is built, an SDK pulls it with a signed ingest key and downloads the package, and
//! the Observation consumer reads the encodings its batches name. A server put together without the
//! Observation services answers their routes 500, after each route's own checks.

use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::observations::{
    encodings_by_id, MemoryObservations, Observations, ObservationsConfig,
};
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::time::{Clock, FixedClock, SystemClock};
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use tower::ServiceExt;

const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

const CLIENT: [(&str, &str); 3] = [
    ("X-Struct-Client", "struct-sdk-python/0.6.0"),
    ("X-Struct-Native", "struct-sdk-native/0.1.13; module=0.1.13"),
    (
        "X-Struct-Capabilities",
        "config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable",
    ),
];

struct Server {
    app: App,
    admin: String,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(Arc::new(SystemClock)).await
    }

    async fn start_with(clock: Arc<dyn Clock>) -> Self {
        Self::start_with_installation(clock, ApiConfig::default().installation_id).await
    }

    async fn start_with_installation(clock: Arc<dyn Clock>, installation_id: String) -> Self {
        let Self { app, admin } =
            Self::without_observations_in(clock.clone(), installation_id).await;
        let app = app.with_observations(Observations::new(
            Arc::new(MemoryObservations::new(clock)),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        ));
        Self { app, admin }
    }

    /// The key store and its administrator key, and no Observation services.
    async fn without_observations(clock: Arc<dyn Clock>) -> Self {
        Self::without_observations_in(clock, ApiConfig::default().installation_id).await
    }

    async fn without_observations_in(clock: Arc<dyn Clock>, installation_id: String) -> Self {
        let store = Arc::new(MemoryStore::new());
        let dir =
            std::env::temp_dir().join(format!("struct-api-observations-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("admin-key");
        ensure_admin_key(
            store.as_ref(),
            clock.as_ref(),
            AdminKeySource::WriteTo(file.clone()),
        )
        .await
        .unwrap();
        let admin = std::fs::read_to_string(&file).unwrap().trim().to_owned();
        std::fs::remove_dir_all(&dir).ok();
        let app = App::new(AppParts {
            store,
            clock,
            signing_secret: SigningSecret::generate("k1").unwrap(),
            verify_only: Vec::new(),
            config: ApiConfig {
                installation_id,
                ..ApiConfig::default()
            },
        });
        Self { app, admin }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        key: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> (u16, Vec<u8>, http::HeaderMap) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {key}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = match body {
            Some(json) => {
                request = request.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&json).unwrap())
            }
            None => Body::empty(),
        };
        let response = router(InstallationKeys::new(self.app.clone()), Limits::default())
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes, headers)
    }

    async fn json(&self, method: &str, uri: &str, key: &str, body: Option<Value>) -> (u16, Value) {
        let (status, bytes, _) = self.call(method, uri, key, body, &[]).await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn indexed_versions_warn_during_authoring_without_blocking_publication() {
    let server = Server::start().await;
    let mut document: Value = serde_json::from_str(DOCUMENT).unwrap();
    let versions = document["observations"][0]["versions"]
        .as_array_mut()
        .unwrap();
    let mut indexed = versions[0].clone();
    indexed["definition"]["capture"]["status"]["read"] = json!("result[0].id");
    versions[0]["definition"]["capture"]["status"]["read"] = json!("result['0']");
    versions.push(indexed);
    let (status, validated) = server
        .json(
            "POST",
            "/api/observations/validate",
            &server.admin,
            Some(json!({"document": document.to_string()})),
        )
        .await;
    assert_eq!(status, 200, "{validated}");
    assert_eq!(validated["valid"], true, "{validated}");
    let warnings = validated["diagnostics"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["code"], "index_step_requires_sdk");
    assert_eq!(warnings[0]["path"], "/observations/0/versions/1/definition");
    assert!(warnings[0]["message"]
        .as_str()
        .unwrap()
        .contains("job.done version 2"));

    let (status, draft) = server.json(
        "POST", "/api/observations/drafts", &server.admin,
        Some(json!({"serviceName":"checkout", "environment":"production", "target":{"kind":"baseline"},
            "expectedTargetRevision":0, "document":document.to_string(),
            "operations":[{"kind":"addObservation", "observationId":"job.done"}]})),
    ).await;
    assert_eq!(status, 201, "{draft}");
    let findings = &draft["validation"]["findings"];
    assert_eq!(
        findings,
        &json!([{"code":"index_step_requires_sdk", "observationId":"job.done",
        "message":warnings[0]["message"]}])
    );
    let path = format!("/api/observations/drafts/{}", draft["id"].as_str().unwrap());
    let (_, saved) = server.json("GET", &path, &server.admin, None).await;
    assert_eq!(&saved["validation"]["findings"], findings);
    let (status, receipt) = server
        .json("POST", &format!("{path}/publish"), &server.admin, None)
        .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["publicationRevision"], 1);

    let mut capable = CLIENT;
    let capabilities = format!("{} read:index-step", CLIENT[2].1);
    capable[2].1 = &capabilities;
    let records = server.package_for(&capable).await;
    assert_eq!(records, server.package_for(&CLIENT).await);
    let indexed = records
        .iter()
        .find(|record| {
            record["artifact"]["requirements"]["capabilities"] == json!(["read:index-step"])
        })
        .unwrap();
    assert_eq!(
        indexed["artifact"]["definition"]["capture"]["status"]["read"]["steps"],
        json!([["index", 0], ["stored", "id"]])
    );
}

#[tokio::test]
async fn a_published_observation_reaches_an_sdk_and_the_consumer() {
    let server = Server::start().await;
    let admin = server.admin.clone();

    // A draft, then its publication.
    let (status, draft) = server
        .json(
            "POST",
            "/api/observations/drafts",
            &admin,
            Some(json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
                        "expectedTargetRevision": 0, "document": DOCUMENT,
                        "operations": [{"kind": "addObservation", "observationId": "job.done"}]})),
        )
        .await;
    assert_eq!(status, 201, "{draft}");
    assert_eq!(draft["validation"]["findings"], json!([]));
    let definition_id = draft["definitions"][0]["definitionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let draft_id = draft["id"].as_str().unwrap();
    let (status, receipt) = server
        .json(
            "POST",
            &format!("/api/observations/drafts/{draft_id}/publish"),
            &admin,
            None,
        )
        .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["publicationRevision"], 1);
    let scope_id = receipt["scopeId"].as_str().unwrap().to_owned();
    // A retry returns the same receipt.
    let (_, again) = server
        .json(
            "POST",
            &format!("/api/observations/drafts/{draft_id}/publish"),
            &admin,
            None,
        )
        .await;
    assert_eq!(again, receipt);

    // The configuration is preparing until it is built.
    let (_, status_before) = server
        .json(
            "GET",
            &format!("/api/observations/scopes/{scope_id}/publications/1"),
            &admin,
            None,
        )
        .await;
    assert_eq!(status_before["deliveryStatus"], "preparing");
    server.app.observations().unwrap().builder().drain().await;
    let (_, status_after) = server
        .json(
            "GET",
            &format!("/api/observations/scopes/{scope_id}/publications/1"),
            &admin,
            None,
        )
        .await;
    assert_eq!(status_after["deliveryStatus"], "ready");

    // The definition reads back with its authoring source.
    let (_, definitions) = server
        .json(
            "GET",
            &format!("/api/observations/definitions?id={definition_id}"),
            &admin,
            None,
        )
        .await;
    assert_eq!(definitions["missing"], json!([]));
    assert!(definitions["definitions"][0]["source"]
        .as_str()
        .unwrap()
        .contains("\"read\":\"result\""));

    // An SDK pulls the configuration with a signed ingest key.
    let (status, key) = server
        .json(
            "POST",
            "/api/ingest-keys/",
            &admin,
            Some(json!({"name": "sdk"})),
        )
        .await;
    assert_eq!(status, 200, "{key}");
    let ingest = key["token"].as_str().unwrap().to_owned();
    let pair = "service=checkout&environment=production";
    let (status, body, headers) = server
        .call(
            "GET",
            &format!("/api/observations/runtime/config?{pair}"),
            &ingest,
            None,
            &CLIENT,
        )
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let descriptor: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(descriptor["kind"], "full");
    assert_eq!(descriptor["scope"]["scopeId"], "local");
    assert_eq!(descriptor["result"]["revision"], 1);
    let artifact_id = descriptor["result"]["artifactId"]
        .as_str()
        .unwrap()
        .to_owned();
    let etag = headers.get("etag").unwrap().to_str().unwrap().to_owned();
    assert_eq!(headers["x-struct-health-detail"], "1");
    // A repeat poll holding the package is answered 304.
    let mut conditional = CLIENT.to_vec();
    conditional.push(("if-none-match", &etag));
    conditional.push(("x-struct-base-artifact", &artifact_id));
    let (status, _, headers) = server
        .call(
            "GET",
            &format!("/api/observations/runtime/config?{pair}"),
            &ingest,
            None,
            &conditional,
        )
        .await;
    assert_eq!(status, 304);
    assert_eq!(headers["x-struct-health-detail"], "1");

    // It downloads the package: the definition with its encodings, and the Observation.
    let (status, payload, headers) = server
        .call(
            "GET",
            &format!("/api/observations/runtime/artifacts/{artifact_id}?{pair}"),
            &ingest,
            None,
            &CLIENT,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("content-type").unwrap(), "application/gzip");
    assert!(!headers.contains_key("x-struct-health-detail"));
    assert_eq!(
        payload.len() as u64,
        descriptor["compressedBytes"].as_u64().unwrap()
    );
    let mut text = String::new();
    flate2::read::GzDecoder::new(payload.as_slice())
        .read_to_string(&mut text)
        .unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2, "{text}");
    assert_eq!(records[0]["kind"], "definition");
    assert_eq!(
        records[0]["artifact"]["definition_id"],
        definition_id.as_str()
    );
    let encodings = records[0]["encodings"].as_array().unwrap();
    assert_eq!(encodings.len(), 2, "an event and a metric encoding");
    assert_eq!(records[1]["kind"], "observation");
    assert_eq!(records[1]["observationId"], "job.done");
    assert!(records[1].get("description").is_none());

    // The consumer reads the encodings a batch names, by ID; an unknown ID is left out.
    let ids: Vec<[u8; 32]> = encodings
        .iter()
        .map(|item| {
            let hex = item["id"].as_str().unwrap();
            let mut id = [0u8; 32];
            for (index, byte) in id.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap();
            }
            id
        })
        .chain([[7u8; 32]])
        .collect();
    let found = encodings_by_id(server.app.observations().unwrap().store(), &ids)
        .await
        .unwrap();
    assert_eq!(found.len(), 2);
    for (id, text) in &found {
        let parsed = struct_observation_codec::Definition::from_json(text.as_bytes()).unwrap();
        assert_eq!(&parsed.encoding_id(), id);
    }
}

#[tokio::test]
async fn an_api_key_publishes_only_its_own_additions() {
    let server = Server::start().await;
    let admin = server.admin.clone();
    let (_, key) = server
        .json(
            "POST",
            "/api/api-keys/",
            &admin,
            Some(json!({"name": "agent", "scopes": ["observations:publish"]})),
        )
        .await;
    let api = key["token"].as_str().unwrap().to_owned();
    let body = json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
                      "expectedTargetRevision": 0, "document": DOCUMENT,
                      "operations": [{"kind": "addObservation", "observationId": "job.done"}]});
    let (_, by_admin) = server
        .json(
            "POST",
            "/api/observations/drafts",
            &admin,
            Some(body.clone()),
        )
        .await;
    let (status, refused) = server
        .json(
            "POST",
            &format!(
                "/api/observations/drafts/{}/publish",
                by_admin["id"].as_str().unwrap()
            ),
            &api,
            None,
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(
        refused["detail"]["code"],
        "api_key_observation_draft_not_permitted"
    );
    let (status, own) = server
        .json("POST", "/api/observations/drafts", &api, Some(body))
        .await;
    assert_eq!(status, 201);
    assert_eq!(own["createdBy"]["kind"], "api_key");
    let (status, receipt) = server
        .json(
            "POST",
            &format!(
                "/api/observations/drafts/{}/publish",
                own["id"].as_str().unwrap()
            ),
            &api,
            None,
        )
        .await;
    assert_eq!(status, 200, "{receipt}");
}

/// Entries written at one instant are listed by their IDs, newest first, and a page of one at a
/// time, each continued from its cursor, gives the whole listing, every entry once.
#[tokio::test]
async fn history_pages_entries_of_one_instant_by_their_ids() {
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-03T14:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let server = Server::start_with(Arc::new(FixedClock::new(at))).await;
    let admin = server.admin.clone();
    let draft = |expected: i64| {
        json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
               "expectedTargetRevision": expected, "document": DOCUMENT,
               "operations": [{"kind": "addObservation", "observationId": "job.done"}]})
    };
    let (status, first) = server
        .json("POST", "/api/observations/drafts", &admin, Some(draft(0)))
        .await;
    assert_eq!(status, 201, "{first}");
    let publish = format!(
        "/api/observations/drafts/{}/publish",
        first["id"].as_str().unwrap()
    );
    let (status, receipt) = server.json("POST", &publish, &admin, None).await;
    assert_eq!(status, 200, "{receipt}");
    let (status, pending) = server
        .json("POST", "/api/observations/drafts", &admin, Some(draft(1)))
        .await;
    assert_eq!(status, 201, "{pending}");

    let listing = "/api/observations/history?includeDrafts=true";
    let (status, all) = server.json("GET", listing, &admin, None).await;
    assert_eq!(status, 200, "{all}");
    let entries = all["entries"].as_array().unwrap();
    let ids: Vec<&str> = entries.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 2, "{all}");
    assert!(entries.iter().all(|e| e["at"] == entries[0]["at"]), "{all}");
    let mut by_id = ids.clone();
    by_id.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(ids, by_id);

    let mut paged: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(cursor) => format!("{listing}&limit=1&cursor={cursor}"),
            None => format!("{listing}&limit=1"),
        };
        let (status, page) = server.json("GET", &uri, &admin, None).await;
        assert_eq!(status, 200, "{page}");
        for entry in page["entries"].as_array().unwrap() {
            paged.push(entry["id"].as_str().unwrap().to_owned());
        }
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
        assert!(
            paged.len() <= ids.len(),
            "the pages repeat entries: {paged:?}"
        );
    }
    assert_eq!(paged, ids);
}

/// A server put together without the Observation services: each Observation route makes its own
/// checks first (the key, the input, an ingest key's pair), then answers 500, and no services are
/// made for it in memory.
#[tokio::test]
async fn without_the_observation_services_their_routes_answer_500_after_their_own_checks() {
    let Server { app, admin } = Server::without_observations(Arc::new(SystemClock)).await;
    // Telemetry is there, so the scope check gets as far as the Observations.
    let app = app.with_telemetry(Telemetry::new(Arc::new(MemoryTelemetry::default())));
    let server = Server { app, admin };
    let admin = server.admin.clone();
    let (status, key) = server
        .json(
            "POST",
            "/api/ingest-keys/",
            &admin,
            Some(json!({"name": "sdk", "observationGrants": [{"serviceName": "checkout", "environment": "production"}]})),
        )
        .await;
    assert_eq!(status, 200, "{key}");
    let ingest = key["token"].as_str().unwrap().to_owned();
    let adding = json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
                        "expectedTargetRevision": 0, "document": DOCUMENT,
                        "operations": [{"kind": "addObservation", "observationId": "job.done"}]});

    let internal = json!({"detail": "Internal Server Error"});
    for (method, uri, key, body) in [
        ("GET", "/api/observations/previews", &admin, None),
        ("GET", "/api/observations/scopes", &admin, None),
        ("GET", "/api/observations", &admin, None),
        (
            "GET",
            "/api/observations/scopes/scope-1/verify",
            &admin,
            None,
        ),
        (
            "POST",
            "/api/observations/drafts",
            &admin,
            Some(adding.clone()),
        ),
        (
            "GET",
            "/api/observations/runtime/config?service=checkout&environment=production",
            &ingest,
            None,
        ),
    ] {
        // Asked twice: the second request finds no services made by the first.
        for _ in 0..2 {
            let (status, answer) = server.json(method, uri, key, body.clone()).await;
            assert_eq!((status, &answer), (500, &internal), "{method} {uri}");
        }
    }
    assert!(server.app.observations().is_none());

    // What a route checks before it reads the services answers as it does with them.
    let (status, _) = server
        .json("POST", "/api/observations/drafts", "", Some(adding))
        .await;
    assert_eq!(status, 401);
    let (status, invalid) = server
        .json("POST", "/api/observations/drafts", &admin, Some(json!({})))
        .await;
    assert_eq!(status, 422, "{invalid}");
    let (status, denied) = server
        .json(
            "GET",
            "/api/observations/runtime/config?service=billing&environment=production",
            &ingest,
            None,
        )
        .await;
    assert_eq!(status, 403, "{denied}");
    assert_eq!(
        denied["detail"]["code"],
        "observation_configuration_not_permitted"
    );
    assert!(server.app.observations().is_none());
}

#[tokio::test]
async fn an_invalid_rust_rule_withholds_configuration_and_downloads() {
    use struct_api::observations::runtime::ClientRule;

    let clock = Arc::new(SystemClock);
    let mut server = Server::without_observations(clock.clone()).await;
    let mut config = ObservationsConfig::default();
    config.client_policy.clients.insert(
        "struct-sdk-rust".into(),
        ClientRule {
            min_version: Some("2.0".into()),
            ..ClientRule::default()
        },
    );
    server.app = server.app.with_observations(Observations::new(
        Arc::new(MemoryObservations::new(clock)),
        config,
    ));
    let (status, key) = server
        .json(
            "POST",
            "/api/ingest-keys/",
            &server.admin,
            Some(json!({"name": "sdk"})),
        )
        .await;
    assert_eq!(status, 200);
    let ingest = key["token"].as_str().unwrap();
    let pair = "service=checkout&environment=production";
    let uri = format!("/api/observations/runtime/config?{pair}");
    let (status, body, _) = server.call("GET", &uri, ingest, None, &CLIENT).await;
    assert_eq!(status, 200);
    let full: Value = serde_json::from_slice(&body).unwrap();
    let id = full["result"]["artifactId"].as_str().unwrap();
    let path = format!("/api/observations/runtime/artifacts/{id}?{pair}");
    assert_eq!(
        server.call("GET", &path, ingest, None, &CLIENT).await.0,
        200
    );
    let rust = [("X-Struct-Client", "struct-sdk-rust/1.0.0")];
    let (status, body, _) = server.call("GET", &uri, ingest, None, &rust).await;
    assert_eq!(status, 200);
    let disabled: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(disabled["kind"], "disabled");
    assert_eq!(disabled["reason"]["code"], "client_not_approved");
    let (status, body, _) = server.call("GET", &path, ingest, None, &rust).await;
    assert_eq!(status, 403);
    let denied: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(denied["detail"]["code"], "client_not_approved");
}

#[tokio::test]
async fn runtime_descriptors_emit_the_configured_installation_scope_id() {
    let server = Server::start_with_installation(Arc::new(SystemClock), "prod-eu".into()).await;
    let admin = server.admin.clone();
    let (status, key) = server
        .json(
            "POST",
            "/api/ingest-keys/",
            &admin,
            Some(json!({"name": "sdk"})),
        )
        .await;
    assert_eq!(status, 200, "{key}");
    let ingest = key["token"].as_str().unwrap().to_owned();
    let uri = "/api/observations/runtime/config?service=checkout&environment=production";

    // Unpublished empty full descriptor.
    let (status, body, _) = server.call("GET", uri, &ingest, None, &CLIENT).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let empty: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(empty["kind"], "full");
    assert_eq!(empty["scope"]["scopeId"], "prod-eu");

    // Unapproved client disabled descriptor.
    let (status, body, _) = server.call("GET", uri, &ingest, None, &[]).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let unapproved: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(unapproved["kind"], "disabled");
    assert_eq!(unapproved["reason"]["code"], "client_not_approved");
    assert_eq!(unapproved["scope"]["scopeId"], "prod-eu");

    // Published full descriptor.
    let (status, draft) = server
        .json(
            "POST",
            "/api/observations/drafts",
            &admin,
            Some(json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
                        "expectedTargetRevision": 0, "document": DOCUMENT,
                        "operations": [{"kind": "addObservation", "observationId": "job.done"}]})),
        )
        .await;
    assert_eq!(status, 201, "{draft}");
    let draft_id = draft["id"].as_str().unwrap();
    let (status, receipt) = server
        .json(
            "POST",
            &format!("/api/observations/drafts/{draft_id}/publish"),
            &admin,
            None,
        )
        .await;
    assert_eq!(status, 200, "{receipt}");
    server.app.observations().unwrap().builder().drain().await;
    let (status, body, _) = server.call("GET", uri, &ingest, None, &CLIENT).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let published: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(published["kind"], "full");
    assert_eq!(published["result"]["revision"], 1);
    assert_eq!(published["scope"]["scopeId"], "prod-eu");

    // Switch routes are removed (404).
    let (status, _) = server
        .json("GET", "/api/observations/switch", &admin, None)
        .await;
    assert_eq!(status, 404);
    let (status, _) = server
        .json(
            "PUT",
            "/api/observations/switch",
            &admin,
            Some(json!({"enabled": false, "reason": "maintenance"})),
        )
        .await;
    assert_eq!(status, 404);
}

/// A document with one Observation whose event has `fields` attributes, each a captured value.
fn wide_document(id: &str, fields: usize) -> String {
    let attributes: serde_json::Map<String, Value> = (0..fields)
        .map(|index| (format!("job.f{index:03}"), json!({"field": "status"})))
        .collect();
    json!({"version": "0.1.0", "runtime": "python", "observations": [
        {"id": id, "description": "A wide event", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "capture": {"status": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "job.wide", "attributes": attributes}}}}]}]})
    .to_string()
}

#[tokio::test]
async fn an_event_of_more_fields_than_struct_stores_is_refused_at_publication() {
    let server = Server::start().await;
    let admin = server.admin.clone();
    let mut revision = 0;
    for fields in [121, 122] {
        let id = format!("job.wide{fields}");
        let (status, draft) = server
            .json(
                "POST",
                "/api/observations/drafts",
                &admin,
                Some(
                    json!({"serviceName": "checkout", "environment": "production",
                            "target": {"kind": "baseline"}, "expectedTargetRevision": revision,
                            "document": wide_document(&id, fields),
                            "operations": [{"kind": "addObservation", "observationId": id}]}),
                ),
            )
            .await;
        assert_eq!(status, 201, "{draft}");
        let definition_id = draft["definitions"][0]["definitionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let draft_id = draft["id"].as_str().unwrap();
        let (status, answer) = server
            .json(
                "POST",
                &format!("/api/observations/drafts/{draft_id}/publish"),
                &admin,
                None,
            )
            .await;
        if fields == 121 {
            assert_eq!(status, 200, "{answer}");
            revision = answer["publicationRevision"].as_i64().unwrap();
            continue;
        }
        assert_eq!(status, 422, "{answer}");
        assert_eq!(answer["detail"]["code"], "too_many_fields");
        let message = answer["detail"]["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("Definition {definition_id}: output out_"))
                && message.ends_with(
                    "has 122 fields; Struct stores at most 121 fields in one event or span. \
                     Emit fewer captured attributes."
                ),
            "{message}"
        );
    }
}

/// An event definition with `captured` attributes read from the result and `statics` literal ones.
fn event_definition(captured: usize, statics: usize) -> Value {
    let attributes: serde_json::Map<String, Value> = (0..captured)
        .map(|index| (format!("job.f{index:03}"), json!({"field": "status"})))
        .chain((0..statics).map(|index| (format!("job.s{index:03}"), json!("fixed"))))
        .collect();
    json!({"target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
           "capture": {"status": {"read": "result", "type": "int"}},
           "emit": {"event": {"name": "job.wide", "attributes": attributes}}})
}

/// A paired span of `captured` attributes read at entry, and one literal attribute.
fn span_definition(captured: usize) -> Value {
    let mut attributes: serde_json::Map<String, Value> = (0..captured)
        .map(|index| (format!("job.f{index:03}"), json!({"field": "size"})))
        .collect();
    attributes.insert("job.kind".into(), json!("batch"));
    json!({"target": {"module": "acme.jobs", "symbol": "run"},
           "start": {"at": {"event": "enter"},
                     "capture": {"size": {"read": "args['size']", "type": "int"}}},
           "end": {"events": ["return", "unwind"]},
           "emit": {"span": {"name": "job.run", "kind": "internal", "parent": "current",
                             "attributes": attributes}}})
}

/// A paired span whose rule at return updates it: a name taken from a capture, which counts as a
/// field, `captured` attributes and one literal attribute.
fn update_definition(captured: usize) -> Value {
    let mut attributes: serde_json::Map<String, Value> = (0..captured)
        .map(|index| (format!("job.f{index:03}"), json!({"field": "stage"})))
        .collect();
    attributes.insert("job.done".into(), json!(true));
    json!({"target": {"module": "acme.jobs", "symbol": "step"},
           "start": {"at": {"event": "enter"}}, "end": {"events": ["return", "unwind"]},
           "emit": {"span": {"name": "job.run", "kind": "internal", "parent": "current"}},
           "on": [{"at": {"event": "return"},
                   "capture": {"stage": {"read": "result", "type": "string"}},
                   "emit": {"span_update": {"target": "observation", "name": {"field": "stage"},
                                            "attributes": attributes}}}]})
}

impl Server {
    /// Draft and publish `definition` as Observation `id`, after `revision`: the answer to the
    /// publication.
    async fn publish_one(&self, revision: i64, id: &str, definition: Value) -> (u16, Value) {
        let document = json!({"version": "0.1.0", "runtime": "python", "observations": [
            {"id": id, "description": id, "versions": [{"definition": definition}]}]});
        let (status, draft) = self
            .json(
                "POST",
                "/api/observations/drafts",
                &self.admin,
                Some(
                    json!({"serviceName": "checkout", "environment": "production",
                            "target": {"kind": "baseline"}, "expectedTargetRevision": revision,
                            "document": document.to_string(),
                            "operations": [{"kind": "addObservation", "observationId": id}]}),
                ),
            )
            .await;
        assert_eq!(status, 201, "{draft}");
        let draft_id = draft["id"].as_str().unwrap();
        self.json(
            "POST",
            &format!("/api/observations/drafts/{draft_id}/publish"),
            &self.admin,
            None,
        )
        .await
    }

    /// The package records an SDK downloads for checkout in production.
    async fn package(&self) -> Vec<Value> {
        self.package_for(&CLIENT).await
    }

    async fn package_for(&self, headers: &[(&str, &str)]) -> Vec<Value> {
        self.app.observations().unwrap().builder().drain().await;
        let (_, key) = self
            .json(
                "POST",
                "/api/ingest-keys/",
                &self.admin,
                Some(json!({"name": "sdk"})),
            )
            .await;
        let ingest = key["token"].as_str().unwrap().to_owned();
        let pair = "service=checkout&environment=production";
        let (status, body, _) = self
            .call(
                "GET",
                &format!("/api/observations/runtime/config?{pair}"),
                &ingest,
                None,
                headers,
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let descriptor: Value = serde_json::from_slice(&body).unwrap();
        let artifact_id = descriptor["result"]["artifactId"].as_str().unwrap();
        let (status, payload, _) = self
            .call(
                "GET",
                &format!("/api/observations/runtime/artifacts/{artifact_id}?{pair}"),
                &ingest,
                None,
                headers,
            )
            .await;
        assert_eq!(status, 200);
        let mut text = String::new();
        flate2::read::GzDecoder::new(payload.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

#[tokio::test]
async fn empty_span_updates_are_refused_before_drafting_and_a_name_change_publishes() {
    let server = Server::start().await;
    let document = include_str!("../../../contracts/sil/examples/invalid/empty_span_update.json");
    let (status, validation) = server
        .json(
            "POST",
            "/api/observations/validate",
            &server.admin,
            Some(json!({"document": document})),
        )
        .await;
    assert_eq!(status, 200, "{validation}");
    assert_eq!(validation["valid"], false);
    let problem = &validation["diagnostics"][0];
    assert_eq!(
        problem["path"],
        "/observations/0/versions/0/definition/on/0/emit/span_update"
    );
    assert_eq!(
        problem["message"],
        "A span update must set at least one attribute, change the name or status, or add a link."
    );
    let (status, refused) = server
        .json(
            "POST",
            "/api/observations/drafts",
            &server.admin,
            Some(json!({
                "serviceName": "checkout", "environment": "production",
                "target": {"kind": "baseline"}, "expectedTargetRevision": 0,
                "document": document,
                "operations": [{"kind": "addObservation", "observationId": "job.trace"}]
            })),
        )
        .await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["detail"]["code"], "sil_refused");
    assert_eq!(refused["detail"]["diagnostics"], validation["diagnostics"]);

    let mut document: Value = serde_json::from_str(document).unwrap();
    let mut definition = document["observations"][0]["versions"][0]["definition"].take();
    definition["on"][0]["emit"]["span_update"]["name"] = json!("job.completed");
    let (status, receipt) = server.publish_one(0, "job.trace", definition).await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["publicationRevision"], 1);
    let package = server.package().await;
    let record = package.iter().find(|r| r["kind"] == "definition").unwrap();
    let artifact = &record["artifact"];
    assert_eq!(
        artifact["definition"]["on"][0]["emit"]["span_update"]["name"],
        "job.completed"
    );
    sil_core::compile_artifact(artifact.to_string().as_bytes()).unwrap();
}

/// Publication counts the captured fields of every event, span and span update output, a name
/// taken from a capture included and literal attributes left out: 121 publish, 122 answer 422
/// `too_many_fields` naming the output and its count, and the scope stays where it was, so the next
/// valid draft publishes the next revision. An output past the codec's 128 attributes publishes as
/// before, without an encoding.
#[tokio::test]
async fn publication_counts_the_captured_fields_of_every_event_and_span_output() {
    let server = Server::start().await;
    let mut revision = 0;
    let cases = [
        (
            "job.event",
            event_definition(121, 6),
            event_definition(122, 0),
            "/emit/event",
        ),
        (
            "job.span",
            span_definition(121),
            span_definition(122),
            "/emit/span",
        ),
        (
            "job.update",
            update_definition(120),
            update_definition(121),
            "/on/0/emit/span_update",
        ),
    ];
    for (id, fits, wide, path) in cases {
        let (status, refused) = server
            .publish_one(revision, &format!("{id}.wide"), wide)
            .await;
        assert_eq!(status, 422, "{id}: {refused}");
        assert_eq!(refused["detail"]["code"], "too_many_fields", "{id}");
        let message = refused["detail"]["message"].as_str().unwrap();
        assert!(
            message.contains(": output out_") && message.contains(" has 122 fields; "),
            "{id}: {message}"
        );
        let (status, receipt) = server.publish_one(revision, id, fits).await;
        assert_eq!(status, 200, "{id} ({path}): {receipt}");
        assert_eq!(receipt["publicationRevision"], revision + 1, "{id}");
        revision += 1;
    }
    let (status, receipt) = server
        .publish_one(revision, "job.past_the_codec", event_definition(129, 0))
        .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["publicationRevision"], revision + 1);

    let records = server.package().await;
    let observations: Vec<&str> = records
        .iter()
        .filter(|record| record["kind"] == "observation")
        .map(|record| record["observationId"].as_str().unwrap())
        .collect();
    assert_eq!(
        observations,
        ["job.event", "job.past_the_codec", "job.span", "job.update"]
    );
    let encodings = |symbol_attributes: usize| -> usize {
        records
            .iter()
            .filter(|record| record["kind"] == "definition")
            .filter(|record| {
                let emit = &record["artifact"]["definition"]["emit"]["event"]["attributes"];
                emit.as_object().map(serde_json::Map::len) == Some(symbol_attributes)
            })
            .map(|record| record["encodings"].as_array().map_or(0, Vec::len))
            .sum()
    };
    assert_eq!(encodings(127), 1, "121 captured and 6 literal attributes");
    assert_eq!(encodings(129), 0, "past the codec's 128 attributes");
    for record in records
        .iter()
        .filter(|record| record["kind"] == "definition")
    {
        let definition = &record["artifact"]["definition"];
        if definition.get("start").is_some() {
            // The span, and the update of the rule at return when there is one.
            let outputs = 1 + definition["on"].as_array().map_or(0, Vec::len);
            assert_eq!(
                record["encodings"].as_array().unwrap().len(),
                outputs,
                "{record}"
            );
        }
    }
}

impl Server {
    /// The administrator's POST.
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.json("POST", path, &self.admin, Some(body)).await
    }

    /// Draft operations on checkout in production.
    async fn draft(&self, target: Value, expected: i64, operations: Value) -> Value {
        let mut body = json!({"serviceName": "checkout", "environment": "production",
            "target": target, "expectedTargetRevision": expected, "operations": operations});
        if operations[0]["kind"] == "addObservation" {
            body["document"] = json!(DOCUMENT);
        }
        if target["kind"] == "overlay" && expected == 0 {
            body["completion"] = json!({"expiresAfterSeconds": 600});
        }
        let (status, draft) = self.post("/api/observations/drafts", body).await;
        assert_eq!(status, 201, "{draft}");
        draft
    }

    /// Draft and publish them: the answer to the publication.
    async fn change(&self, target: Value, expected: i64, operations: Value) -> (u16, Value) {
        let draft = self.draft(target, expected, operations).await;
        self.publish(&draft).await
    }

    async fn publish(&self, draft: &Value) -> (u16, Value) {
        let path = format!(
            "/api/observations/drafts/{}/publish",
            draft["id"].as_str().unwrap()
        );
        self.json("POST", &path, &self.admin, None).await
    }

    async fn read(&self, path: &str) -> Value {
        let (status, body) = self.json("GET", path, &self.admin, None).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// Archive `scope` as last read at this head revision and archive version.
    async fn archive(&self, scope: &str, head: i64, version: i64) -> (u16, Value) {
        let path = format!("/api/observations/scopes/{scope}/archive");
        let seen = json!({"expectedHeadRevision": head, "expectedArchiveVersion": version});
        self.json("PUT", &path, &self.admin, Some(seen)).await
    }

    async fn build(&self) {
        self.app.observations().unwrap().builder().drain().await;
    }
}

fn refusal((status, body): (u16, Value)) -> (u16, String) {
    let code = body["detail"]["code"].as_str().unwrap_or_default();
    (status, code.to_owned())
}

#[tokio::test]
async fn an_archived_scope_leaves_the_list_and_its_sdk_reads_on_until_a_publication_reopens_it() {
    let server = Server::start().await;
    let baseline = || json!({"kind": "baseline"});
    let add = || json!([{"kind": "addObservation", "observationId": "job.done"}]);
    let (_, receipt) = server.change(baseline(), 0, add()).await;
    let scope = receipt["scopeId"].as_str().unwrap().to_owned();
    let not_empty = (409, "scope_not_empty".to_owned());
    assert_eq!(refusal(server.archive(&scope, 1, 0).await), not_empty);
    // A paused Observation is still in the baseline.
    let on_job = |kind: &str| json!([{"kind": kind, "observationId": "job.done"}]);
    server
        .change(baseline(), 1, on_job("stopObservation"))
        .await;
    assert_eq!(refusal(server.archive(&scope, 2, 0).await), not_empty);
    server
        .change(baseline(), 2, on_job("removeObservation"))
        .await;
    assert_eq!(
        refusal(server.archive(&scope, 3, 0).await),
        (409, "scope_empty_config_not_ready".to_owned())
    );
    server.build().await;

    let scope_path = format!("/api/observations/scopes/{scope}");
    let history_path = format!("/api/observations/history?scopeId={scope}");
    let pair = "service=checkout&environment=production";
    let config_path = format!("/api/observations/runtime/config?{pair}");
    let sdk = json!({"name": "sdk"});
    let (_, key) = server.post("/api/ingest-keys/", sdk).await;
    let ingest = key["token"].as_str().unwrap();
    let (status, _, headers) = server
        .call("GET", &config_path, ingest, None, &CLIENT)
        .await;
    assert_eq!(status, 200);
    let before = server.read(&scope_path).await;
    let history = server.read(&history_path).await;
    let packaged = server.package().await;
    let waiting = server.draft(baseline(), 3, add()).await;

    // Only the head and version the scope has now archive it.
    let conflict = (409, "scope_archive_conflict".to_owned());
    for (head, version) in [(2, 0), (3, 1), (i64::MAX, i64::MAX)] {
        let refused = refusal(server.archive(&scope, head, version).await);
        assert_eq!(refused, conflict, "{head} {version}");
    }
    assert_eq!(server.read(&scope_path).await, before);
    let (status, archived) = server.archive(&scope, 3, 0).await;
    assert_eq!(status, 200, "{archived}");
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let mut expected = before.clone();
    expected["archivedAt"] = archived["archivedAt"].clone();
    expected["archiveVersion"] = json!(1);
    assert_eq!(archived, expected);
    // Asked again, as it was asked or as the scope reads now, it writes nothing more.
    for version in [0, 1] {
        let again = server.archive(&scope, 3, version).await;
        assert_eq!(again, (200, archived.clone()));
    }

    assert_eq!(server.read(&scope_path).await, archived);
    let listed = server.read("/api/observations/scopes").await;
    assert_eq!(listed["scopes"], json!([]));
    let all = "/api/observations/scopes?includeArchived=true";
    assert_eq!(server.read(all).await["scopes"], json!([archived]));
    assert_eq!(server.read(&history_path).await, history);
    // The SDK holds the package it is still offered, and one that starts now downloads it.
    let (status, body, now) = server
        .call("GET", &config_path, ingest, None, &CLIENT)
        .await;
    assert_eq!(status, 200);
    assert_eq!(now["etag"], headers["etag"]);
    let descriptor: Value = serde_json::from_slice(&body).unwrap();
    let mut held = CLIENT.to_vec();
    held.push(("if-none-match", now["etag"].to_str().unwrap()));
    held.push((
        "x-struct-base-artifact",
        descriptor["result"]["artifactId"].as_str().unwrap(),
    ));
    let (status, _, _) = server.call("GET", &config_path, ingest, None, &held).await;
    assert_eq!(status, 304);
    assert_eq!(server.package().await, packaged);

    // A draft made before the archive stays refused; a fresh one reopens the scope.
    let stale = (409, "scope_archive_state_stale".to_owned());
    assert_eq!(refusal(server.publish(&waiting).await), stale);
    let (status, receipt) = server.change(baseline(), 3, add()).await;
    assert_eq!((status, &receipt["scopeId"]), (200, &json!(scope)));
    let listed = server.read("/api/observations/scopes").await;
    assert_eq!(listed["scopes"][0]["archivedAt"], Value::Null);
    assert_eq!(listed["scopes"][0]["archiveVersion"], 2);
    assert_eq!(refusal(server.archive(&scope, 3, 0).await), conflict);
}

#[tokio::test]
async fn a_live_overlay_keeps_an_empty_scope_from_being_archived_until_it_ends_or_expires() {
    for preview in [false, true] {
        let clock = Arc::new(FixedClock::new("2026-12-20T09:00:00Z".parse().unwrap()));
        let server = Server::start_with(clock.clone()).await;
        let overlay = |id: &str| json!({"kind": "overlay", "id": id});
        // Start one for ten minutes. A preview is an overlay the server names.
        let start = async |id: &str| {
            let add = json!([{"kind": "addObservation", "observationId": "job.done"}]);
            let (status, started) = if preview {
                let draft = server.draft(json!({"kind": "baseline"}), 0, add).await;
                let draft = draft["id"].as_str().unwrap();
                let path = format!("/api/observations/drafts/{draft}/preview");
                server.post(&path, json!({"durationSeconds": 600})).await
            } else {
                server.change(overlay(id), 0, add).await
            };
            assert_eq!(status, 200, "{started}");
            started
        };
        let live = (409, "scope_has_live_overlays".to_owned());
        let not_ready = (409, "scope_empty_config_not_ready".to_owned());
        let started = start("try-1").await;
        let scope = started["scopeId"].as_str().unwrap();
        assert_eq!(refusal(server.archive(scope, 1, 0).await), live);
        let (status, ended) = if preview {
            let started = started["previewId"].as_str().unwrap();
            let path = format!("/api/observations/previews/{started}/stop");
            server.json("POST", &path, &server.admin, None).await
        } else {
            let end = json!([{"kind": "endOverlay"}]);
            server.change(overlay("try-1"), 1, end).await
        };
        assert_eq!(status, 200, "{ended}");
        assert_eq!(refusal(server.archive(scope, 2, 0).await), not_ready);
        server.build().await;
        assert_eq!(server.archive(scope, 2, 0).await.0, 200);

        // The next one reopens the scope, which can be archived again the moment it has expired.
        start("try-2").await;
        clock.advance(chrono::Duration::seconds(599));
        assert_eq!(refusal(server.archive(scope, 3, 2).await), live);
        clock.advance(chrono::Duration::seconds(1));
        assert_eq!(refusal(server.archive(scope, 3, 2).await), not_ready);
        server.build().await;
        let (status, archived) = server.archive(scope, 3, 2).await;
        assert_eq!((status, &archived["archiveVersion"]), (200, &json!(3)));
    }
}

#[tokio::test]
async fn an_archive_takes_the_administrator_key_and_the_scope_as_it_was_read() {
    let server = Server::start().await;
    let add = json!([{"kind": "addObservation", "observationId": "job.done"}]);
    let draft = server.draft(json!({"kind": "baseline"}), 0, add).await;
    let scope = draft["scopeId"].as_str().unwrap();
    let path = format!("/api/observations/scopes/{scope}/archive");
    let seen = json!({"expectedHeadRevision": 0, "expectedArchiveVersion": 0});
    let ci = json!({"name": "ci", "scopes": ["observations:publish"]});
    let sdk = json!({"name": "sdk"});
    for (at, body) in [("/api/api-keys/", ci), ("/api/ingest-keys/", sdk)] {
        let (_, key) = server.post(at, body).await;
        let key = key["token"].as_str().unwrap();
        let answer = server.json("PUT", &path, key, Some(seen.clone())).await;
        assert_eq!(answer, (401, json!({"detail": "Unauthorized"})), "{at}");
    }
    let unknown = server.archive("nope", 0, 0).await;
    assert_eq!(refusal(unknown), (404, "scope_not_found".to_owned()));

    // Problems name where they are, path first, and never repeat the input.
    let bad = "/api/observations/scopes/no%20scope/archive";
    let numbers = json!({"expectedHeadRevision": -1, "expectedArchiveVersion": "x"});
    let (status, body) = server.json("PUT", bad, &server.admin, Some(numbers)).await;
    let problems = body["detail"].as_array().unwrap().iter();
    let problems = problems.map(|at| json!([at["loc"][1], at["type"]]));
    let expected = json!([
        ["scope_id", "string_pattern_mismatch"],
        ["expectedHeadRevision", "greater_than_equal"],
        ["expectedArchiveVersion", "int_parsing"]
    ]);
    assert_eq!((status, problems.collect::<Value>()), (422, expected));
    assert!(body["detail"][0].get("input").is_none(), "{body}");
    for body in [
        None,
        Some(json!([])),
        Some(json!({"expectedHeadRevision": 0})),
    ] {
        let (status, _) = server.json("PUT", &path, &server.admin, body).await;
        assert_eq!(status, 422);
    }

    // A scope that only has drafts has no configuration to wait for.
    let (status, archived) = server.archive(scope, 0, 0).await;
    assert_eq!((status, &archived["archiveVersion"]), (200, &json!(1)));
}
