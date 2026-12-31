//! The server end to end, in process: first start, the life of a key, and the limits that protect
//! the process.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use axum::Router;
use struct_api::auth::bootstrap::{
    ensure_admin_key, ensure_signing_secret, AdminKeyOutcome, AdminKeySource,
};
use struct_api::auth::signing::{SigningSecret, Verifier};
use struct_api::auth::{authorize_observation_read, check, keys, Caller, KeyKind, Scope};
use struct_api::contract::Credential;
use struct_api::store::{KeyRecord, KeyStore, MemoryStore, Pair};
use struct_api::time::{Clock, FixedClock};
use struct_api::{router, ApiConfig, ApiKeyIssuance, App, AppParts, InstallationKeys, Limits};

mod support;
use support::ControlledStore;

const NOW: &str = "2026-12-03T00:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

struct Server {
    app: App,
    /// One router for the server's life, so its limits hold across requests.
    router: Router,
    store: Arc<MemoryStore>,
    clock: Arc<FixedClock>,
    admin_key: String,
}

impl Server {
    /// Restart with a different issuer over the same live keys and verification secret.
    fn restart(&mut self, api_key_issuance: ApiKeyIssuance) {
        self.app = App::new(AppParts {
            store: self.store.clone(),
            clock: self.clock.clone(),
            signing_secret: self.app.signing_secret().clone(),
            verify_only: Vec::new(),
            config: ApiConfig {
                api_key_issuance,
                ..self.app.config().clone()
            },
        })
        .with_observations_in_memory();
        self.router = router(InstallationKeys::new(self.app.clone()), Limits::default());
    }

    async fn manage(&self, method: &str, path: &str, body: Option<Value>, status: u16) -> Value {
        let answer = send(&self.router, method, path, Some(&self.admin_key), body).await;
        assert_eq!(answer.status, status, "{method} {path}");
        answer.json
    }

    async fn get_as(&self, key: &str, path: &str) -> StatusCode {
        send(&self.router, "GET", path, Some(key), None)
            .await
            .status
    }
}

async fn server_with(limits: Limits) -> Server {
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
        store: store.clone(),
        clock: clock.clone(),
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations_in_memory();
    Server {
        router: router(InstallationKeys::new(app.clone()), limits),
        app,
        store,
        clock,
        admin_key,
    }
}

async fn server() -> Server {
    server_with(Limits::default()).await
}

struct Answer {
    status: StatusCode,
    headers: http::HeaderMap,
    json: Value,
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost");
    if let Some(key) = key {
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
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer {
        status,
        headers,
        json,
    }
}

#[tokio::test]
async fn the_administrator_key_written_at_first_start_signs_in() {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
    let dir = std::env::temp_dir().join(format!("struct-api-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("admin-key");
    let outcome = ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::WriteTo(file.clone()),
    )
    .await
    .unwrap();
    assert_eq!(outcome, AdminKeyOutcome::Created { file: file.clone() });
    let key = std::fs::read_to_string(&file).unwrap().trim().to_owned();
    let app = App::new(AppParts {
        store: store.clone(),
        clock,
        signing_secret: ensure_signing_secret(store.as_ref(), None).await.unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    });
    let router = router(InstallationKeys::new(app), Limits::default());
    let me = send(&router, "GET", "/api/me", Some(&key), None).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.json["role"], "admin");
    assert_eq!(me.json["permission"], "admin");
    // Nothing that names the key is stored but its hash.
    let stored = store.admin_key().await.unwrap().unwrap();
    assert_ne!(stored.key_hash, key);
    assert!(!format!("{:?}", store.keys()).contains(&key));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn an_api_key_made_here_signs_in_with_its_scopes_until_it_is_revoked() {
    let server = server().await;
    let created = send(
        &server.router,
        "POST",
        "/api/api-keys/",
        Some(&server.admin_key),
        Some(json!({"name": "automation", "scopes": ["monitors:read"]})),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json);
    let token = created.json["token"].as_str().unwrap().to_owned();
    let id = created.json["id"].as_str().unwrap().to_owned();
    assert_eq!(created.json["prefix"], json!(&token[..8]));
    assert_eq!(
        created.json["createdBy"].as_str().unwrap(),
        format!(
            "token:{}",
            server.store.admin_key().await.unwrap().unwrap().id
        )
    );

    // Its scope opens the monitors routes and not the telemetry ones.
    assert_eq!(
        send(
            &server.router,
            "GET",
            "/api/monitors/templates",
            Some(&token),
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    let telemetry = send(
        &server.router,
        "GET",
        "/api/telemetry/describe",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(telemetry.status, StatusCode::FORBIDDEN);
    assert_eq!(telemetry.json["detail"]["code"], "api_key_scope_required");
    // It cannot manage keys.
    assert_eq!(
        send(&server.router, "GET", "/api/api-keys/", Some(&token), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    let listed = send(
        &server.router,
        "GET",
        "/api/api-keys/",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(listed.json["data"][0]["id"], json!(id));
    assert!(listed.json["data"][0].get("token").is_none());

    let revoked = send(
        &server.router,
        "DELETE",
        &format!("/api/api-keys/{id}"),
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(revoked.json, json!({"deleted": true}));
    assert_eq!(
        send(&server.router, "GET", "/api/monitors/", Some(&token), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn signed_issuance_is_explicit_and_pausing_keeps_verification_and_revocation() {
    let mut server = server().await;
    let config = "/api/observations/runtime/config?service=checkout&environment=prod";
    let all =
        json!({"name":"read", "scopes":["observations:read"], "observationReads":"every_pair"});
    let unavailable = json!({"detail": {
        "code":"api_key_issuance_unavailable",
        "message":"Struct cannot create API keys right now. Existing keys keep working."
    }});
    assert_eq!(
        server
            .manage("POST", "/api/api-keys/", Some(all.clone()), 503)
            .await,
        unavailable
    );
    let legacy = server
        .manage(
            "POST",
            "/api/api-keys/",
            Some(json!({"name":"deploy"})),
            200,
        )
        .await;
    assert_eq!(legacy["scopes"], json!(["deployments:write"]));
    assert_eq!(legacy["observationReads"], "none");
    server.restart(ApiKeyIssuance::Signed);
    let created = server
        .manage("POST", "/api/api-keys/", Some(all), 200)
        .await;
    let key = created["token"].as_str().unwrap();
    assert!(server.app.verifier().verify_api(key).is_some());
    assert_eq!(created["prefix"], keys::display_prefix(key));
    assert_eq!(created["tokenType"], "api_key");
    assert_eq!(created["observationReads"], "every_pair");
    assert!(created.get("issuedAsIngest").is_none());
    let id = created["id"].as_str().unwrap();
    let path = format!("/api/api-keys/{id}");
    let pair = json!({"serviceName":"checkout", "environment":"prod"});
    for (method, suffix, body) in [("POST", "", Some(pair)), ("DELETE", "/missing", None)] {
        let result = server
            .manage(
                method,
                &format!("{path}/observation-grants{suffix}"),
                body,
                409,
            )
            .await;
        assert_eq!(result["detail"]["code"], "api_key_reads_every_pair");
    }
    server
        .manage("DELETE", &format!("/api/ingest-keys/{id}"), None, 404)
        .await;
    server.restart(ApiKeyIssuance::Paused);
    for endpoint in ["/api/ingest-keys/", "/api/api-keys/"] {
        assert_eq!(
            server
                .manage("POST", endpoint, Some(json!({"name":"paused"})), 503)
                .await,
            unavailable
        );
    }
    let original = legacy["token"].as_str().unwrap();
    assert_eq!(server.get_as(original, "/api/me").await, 200);
    assert_eq!(server.get_as(key, config).await, 200);
    server.manage("DELETE", &path, None, 200).await;
    assert_eq!(server.get_as(key, config).await, 401);
}

#[tokio::test]
async fn unified_list_filters_effective_scopes_before_paging_and_preserves_ingest_views() {
    let mut server = server().await;
    let ingest = "/api/ingest-keys/";
    let legacy = server
        .manage("POST", ingest, Some(json!({"name":"old"})), 200)
        .await;
    // A pre-signing ingest key carries no API permissions, even with stale scope data.
    server
        .store
        .insert_key(
            KeyRecord {
                id: "unsigned".into(),
                key_hash: keys::key_hash("pk-unsigned"),
                scopes: vec![Scope::DeploymentsWrite],
                signing_key_id: None,
                created_at: now() - chrono::Duration::seconds(1),
                ..server
                    .store
                    .key_by_hash(&keys::key_hash(legacy["token"].as_str().unwrap()))
                    .await
                    .unwrap()
                    .unwrap()
            },
            vec![],
        )
        .await
        .unwrap();
    server.restart(ApiKeyIssuance::Signed);
    server.clock.advance(chrono::Duration::seconds(1));
    let sdk = server
        .manage("POST", ingest, Some(json!({"name":"sdk"})), 200)
        .await;
    assert_eq!(sdk["tokenType"], "ingest_key");
    assert_eq!(sdk["observationReads"], "every_pair");
    assert!(sdk.get("scopes").is_none());
    assert!(server
        .app
        .verifier()
        .verify_api(sdk["token"].as_str().unwrap())
        .is_some());
    let sdk_id = sdk["id"].as_str().unwrap();
    let api = server
        .manage(
            "POST",
            "/api/api-keys/",
            Some(json!({"name":"automation", "scopes":["monitors:read"]})),
            200,
        )
        .await;
    let token = api["token"].as_str().unwrap();
    assert_eq!(server.get_as(token, "/api/monitors/templates").await, 200);
    assert_eq!(server.get_as(token, "/api/telemetry/describe").await, 403);
    let listed = server.manage("GET", "/api/api-keys/", None, 200).await;
    assert_eq!(listed["pagination"]["total_items"], 1);
    assert_eq!(listed["data"][0]["id"], api["id"]);
    let old_list = server.manage("GET", ingest, None, 200).await;
    assert_eq!(old_list["pagination"]["total_items"], 3);
    assert_eq!(old_list["data"][0]["id"], sdk_id);
    assert_eq!(old_list["data"][0]["tokenType"], "ingest_key");
    assert!(old_list["data"][0].get("scopes").is_none());
    let unified = "/api/api-keys/?include_ingest=true";
    let reads = server
        .manage(
            "GET",
            &format!("{unified}&scope=observations:read"),
            None,
            200,
        )
        .await;
    assert_eq!(reads["pagination"]["total_items"], 2);
    assert_eq!(reads["data"][0]["tokenType"], "api_key");
    assert_eq!(reads["data"][0]["id"], sdk_id);
    assert_eq!(reads["data"][1]["tokenType"], "ingest_key");
    for row in reads["data"].as_array().unwrap() {
        assert_eq!(
            row["scopes"],
            json!(["telemetry:write", "observations:read"])
        );
        assert_eq!(row["observationReads"], "every_pair");
        assert!(row.get("token").is_none());
    }
    let page = server
        .manage(
            "GET",
            &format!("{unified}&scope=telemetry:write&page=2&limit=1"),
            None,
            200,
        )
        .await;
    assert_eq!(page["pagination"]["total_items"], 3);
    assert_eq!(page["data"][0]["id"], "unsigned");
    assert_eq!(page["data"][0]["scopes"], json!(["telemetry:write"]));
    assert_eq!(page["data"][0]["observationReads"], "none");
    let deployments = server
        .manage(
            "GET",
            &format!("{unified}&scope=deployments:write"),
            None,
            200,
        )
        .await;
    assert_eq!(deployments["pagination"]["total_items"], 0);
    let conflict = server
        .manage(
            "DELETE",
            &format!("{ingest}{sdk_id}/observation-grants/nonexistent"),
            None,
            409,
        )
        .await;
    assert_eq!(conflict["detail"]["code"], "ingest_key_takes_no_pairs");
    server
        .manage("DELETE", &format!("{ingest}{sdk_id}"), None, 200)
        .await;
    server
        .manage("DELETE", &format!("/api/api-keys/{sdk_id}"), None, 404)
        .await;
}

#[tokio::test]
async fn selected_pairs_stay_restricted_when_the_last_grant_is_removed_from_either_view() {
    let mut server = server().await;
    server.restart(ApiKeyIssuance::Signed);
    let pair = json!({"serviceName":"checkout", "environment":"prod"});
    let config = "/api/observations/runtime/config?service=checkout&environment=prod";
    let sdk = server
        .manage(
            "POST",
            "/api/ingest-keys/",
            Some(json!({"name":"sdk", "observationGrants":[pair]})),
            200,
        )
        .await;
    let key = sdk["token"].as_str().unwrap();
    let id = sdk["id"].as_str().unwrap();
    let mut grant = sdk["observationGrants"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for view in ["ingest-keys", "api-keys"] {
        let grants = format!("/api/{view}/{id}/observation-grants");
        assert_eq!(server.get_as(key, config).await, 200);
        server
            .manage("DELETE", &format!("{grants}/{grant}"), None, 200)
            .await;
        assert_eq!(server.get_as(key, config).await, 403);
        let list = server
            .manage("GET", "/api/api-keys/?include_ingest=true", None, 200)
            .await;
        assert_eq!(list["data"][0]["observationReads"], "granted_pairs");
        assert_eq!(list["data"][0]["observationGrants"], json!([]));
        let added = server
            .manage("POST", &grants, Some(pair.clone()), 200)
            .await;
        grant = added["id"].as_str().unwrap().to_owned();
    }
}

#[tokio::test]
async fn versioned_api_keys_must_verify_for_this_installation_before_lookup() {
    let server = server().await;
    let signer = server.app.signing_secret();
    let other = SigningSecret::generate(&signer.key_id).unwrap();
    server.store.set_unavailable(true);
    for key in [
        "sk-v1.bad".to_owned(),
        "sk-v2.unknown".to_owned(),
        signer.mint_api("elsewhere", None).unwrap(),
        other.mint_api("local", None).unwrap(),
    ] {
        let answer = send(&server.router, "GET", "/api/me", Some(&key), None).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }
    let local = signer.mint_api("local", None).unwrap();
    let answer = send(&server.router, "GET", "/api/me", Some(&local), None).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    let error = check(
        Credential::AnyKey,
        Some(&format!("Bearer {local}").parse().unwrap()),
        server.app.store(),
        &Verifier::default(),
        "local",
        now(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn signed_api_reads_need_matching_identity_scope_and_explicit_all_pairs() {
    let server = server().await;
    let signer = server.app.signing_secret();
    let signed = Some(signer.key_id.as_str());
    let path = "/api/observations/runtime/config?service=checkout&environment=production";
    let denied = StatusCode::FORBIDDEN;
    let invalid = StatusCode::UNAUTHORIZED;
    for (kind, opaque, kid, read, all, expected) in [
        (KeyKind::Api, false, signed, true, true, StatusCode::OK),
        (KeyKind::Api, false, signed, true, false, denied),
        (KeyKind::Api, false, signed, false, true, denied),
        (KeyKind::Api, false, None, true, true, invalid),
        (KeyKind::Api, false, Some("other"), true, true, invalid),
        (KeyKind::Ingest, false, signed, true, true, invalid),
        (KeyKind::Api, true, signed, true, true, invalid),
        (KeyKind::Api, true, None, true, true, denied),
    ] {
        let key = if opaque {
            keys::new_api_key()
        } else {
            signer.mint_api("local", None).unwrap()
        };
        let row = KeyRecord {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            name: "runtime".into(),
            description: None,
            prefix: keys::display_prefix(&key),
            key_hash: keys::key_hash(&key),
            scopes: if read {
                vec![Scope::ObservationsRead]
            } else {
                vec![Scope::TelemetryWrite]
            },
            signing_key_id: kid.map(str::to_owned),
            reads_granted_pairs_only: false,
            observation_reads_all: all,
            issued_as_ingest: false,
            expires_at: Some(server.clock.now() + chrono::Duration::seconds(60)),
            created_by: "token:admin".into(),
            created_at: now(),
            updated_at: now(),
        };
        server.store.insert_key(row, vec![]).await.unwrap();
        let answer = send(&server.router, "GET", path, Some(&key), None).await;
        assert_eq!(answer.status, expected);
        if expected == StatusCode::OK {
            server.clock.advance(chrono::Duration::seconds(60));
            let expired = send(&server.router, "GET", path, Some(&key), None).await;
            assert_eq!(expired.status, StatusCode::UNAUTHORIZED);
        }
    }
}

#[tokio::test]
async fn an_ingest_key_made_here_reads_configuration_for_its_pairs_only() {
    let server = server().await;
    let created = send(
        &server.router,
        "POST",
        "/api/ingest-keys/",
        Some(&server.admin_key),
        Some(json!({"name": "sdk", "observationGrants": [{"serviceName": "checkout", "environment": "production"}]})),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json);
    assert_eq!(created.json["observationReads"], "granted_pairs");
    let token = created.json["token"].as_str().unwrap().to_owned();
    let id = created.json["id"].as_str().unwrap().to_owned();
    let parsed = server
        .app
        .verifier()
        .verify(&token)
        .expect("the key is signed by this installation");
    assert_eq!(parsed.installation, "local");

    // The key check of the configuration routes lets it in; which pairs it reads is checked per
    // request: its own pair answers, another is refused.
    let config = "/api/observations/runtime/config?service=checkout&environment=production";
    assert_eq!(
        send(&server.router, "GET", config, Some(&token), None)
            .await
            .status,
        StatusCode::OK
    );
    let other = "/api/observations/runtime/config?service=billing&environment=production";
    assert_eq!(
        send(&server.router, "GET", other, Some(&token), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let caller = check(
        Credential::ConfigReader,
        Some(&format!("Bearer {token}").parse().unwrap()),
        server.app.store(),
        server.app.verifier(),
        &server.app.config().installation_id,
        server.clock.now(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(caller, Caller::IngestKey { key_id: id.clone() });
    let pair = |service: &str| Pair {
        service_name: service.into(),
        environment: "production".into(),
    };
    let store = server.app.store();
    assert!(
        authorize_observation_read(store, &caller, &pair("checkout"), now())
            .await
            .is_ok()
    );
    let refused = authorize_observation_read(store, &caller, &pair("api"), now())
        .await
        .unwrap_err();
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let grant = send(
        &server.router,
        "POST",
        &format!("/api/ingest-keys/{id}/observation-grants"),
        Some(&server.admin_key),
        Some(json!({"serviceName": "api", "environment": "production"})),
    )
    .await;
    assert_eq!(grant.status, StatusCode::OK, "{}", grant.json);
    assert!(
        authorize_observation_read(store, &caller, &pair("api"), now())
            .await
            .is_ok()
    );
    let grant_id = grant.json["id"].as_str().unwrap();
    let path = format!("/api/ingest-keys/{id}/observation-grants/{grant_id}");
    assert_eq!(
        send(
            &server.router,
            "DELETE",
            &path,
            Some(&server.admin_key),
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    assert!(
        authorize_observation_read(store, &caller, &pair("api"), now())
            .await
            .is_err()
    );

    send(
        &server.router,
        "DELETE",
        &format!("/api/ingest-keys/{id}"),
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(
        send(&server.router, "GET", config, Some(&token), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_time_outside_the_years_1_to_9999_is_refused_in_a_body_and_a_query() {
    let server = server().await;
    let after = "dates after 9999 are not supported as unix timestamps";
    let before = "dates before 0000 are not supported as unix timestamps";
    let year_0 = "year 0 is out of range";
    for (value, reason) in [
        (json!(1_766_200_000_000_000_i64), after),
        (json!(-62_135_596_801_000_i64), year_0),
        (json!(-1e14), before),
        (json!("0000-01-01"), year_0),
    ] {
        let body = json!({"name": "k", "scopes": ["telemetry:read"], "expiresAt": value});
        let refused = server
            .manage("POST", "/api/api-keys/", Some(body), 422)
            .await;
        assert_eq!(
            refused,
            json!({"detail": [{"type": "datetime_parsing", "loc": ["body", "expiresAt"], "input": value,
                "msg": format!("Input should be a valid datetime, {reason}"), "ctx": {"error": reason}}]})
        );
    }
    let kept = server.manage("GET", "/api/api-keys/", None, 200).await;
    assert_eq!(kept["pagination"]["total_items"], 0);

    for (since, kind, msg, reason) in [
        (
            "1766200000000000.5",
            "datetime_from_date_parsing",
            "Input should be a valid datetime or date, dates after 9999 are not supported as unix timestamps",
            Some(after),
        ),
        (
            "0000-12-31T23:30:00-01:00",
            "datetime_parsing",
            "Input should be a valid datetime, year 0 is out of range",
            Some(year_0),
        ),
        ("0000-01-01", "timezone_aware", "Input should have timezone info", None),
    ] {
        let path = format!("/api/monitors/firings?since={since}");
        let mut expected =
            json!({"type": kind, "loc": ["query", "since"], "input": since, "msg": msg});
        if let Some(reason) = reason {
            expected["ctx"] = json!({"error": reason});
        }
        let refused = server.manage("GET", &path, None, 422).await;
        assert_eq!(refused, json!({"detail": [expected]}));
    }
}

#[tokio::test]
async fn a_key_stops_signing_in_when_it_expires() {
    let server = server().await;
    let created = send(
        &server.router,
        "POST",
        "/api/api-keys/",
        Some(&server.admin_key),
        Some(json!({"name": "short", "scopes": ["monitors:read"], "expiresAt": "2026-12-03T01:00:00Z"})),
    )
    .await;
    assert_eq!(created.json["expiresAt"], "2026-12-03T01:00:00Z");
    let token = created.json["token"].as_str().unwrap().to_owned();
    assert_eq!(
        send(&server.router, "GET", "/api/me", Some(&token), None)
            .await
            .status,
        StatusCode::OK
    );
    server.clock.advance(chrono::Duration::hours(2));
    assert_eq!(
        send(&server.router, "GET", "/api/me", Some(&token), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let live = send(
        &server.router,
        "GET",
        "/api/api-keys/",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(live.json["pagination"]["total_items"], 0);
}

#[tokio::test]
async fn a_store_that_cannot_be_read_answers_503_and_never_401() {
    let server = server().await;
    server.store.set_unavailable(true);
    let me = send(
        &server.router,
        "GET",
        "/api/me",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(me.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(me.json["detail"]["code"], "credential_store_unavailable");
    let ready = send(&server.router, "GET", "/readyz", None, None).await;
    assert_eq!(ready.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(ready.json["status"], "not_ready");
    assert_eq!(
        send(&server.router, "GET", "/healthz", None, None)
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_body_over_the_limit_is_refused_before_it_is_read() {
    let server = server_with(Limits {
        max_body_bytes: 64,
        ..Limits::default()
    })
    .await;
    let big = json!({"name": "x".repeat(100)});
    let declared = send(
        &server.router,
        "POST",
        "/api/ingest-keys/",
        Some(&server.admin_key),
        Some(big),
    )
    .await;
    assert_eq!(declared.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(declared.json["detail"]["code"], "request_too_large");
    // A body that does not declare its length is cut off at the limit too.
    let chunks = futures_util::stream::iter(
        (0..10).map(|_| Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b' '; 20]))),
    );
    let request = Request::post("/api/ingest-keys/")
        .header("authorization", format!("Bearer {}", server.admin_key))
        .body(Body::from_stream(chunks))
        .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_request_over_the_time_limit_is_stopped_and_the_next_one_runs() {
    let store = Arc::new(ControlledStore::default());
    let admin_key = struct_api::auth::keys::new_admin_key();
    let clock = Arc::new(FixedClock::new(now()));
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let app = App::new(AppParts {
        store: store.clone(),
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    });
    let router = router(
        InstallationKeys::new(app),
        Limits {
            request_timeout: Duration::from_millis(50),
            max_in_flight: 1,
            ..Limits::default()
        },
    );
    store.hold_lookups.store(true, Ordering::SeqCst);
    let answer = send(&router, "GET", "/api/me", Some(&admin_key), None).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    // Text, not a typed refusal: the CLI must not assume nothing was saved.
    assert_eq!(answer.json, json!({"detail": "Request timed out"}));
    // The stopped request gave its place back: with one place, the next request runs.
    store.release_all();
    let next = send(&router, "GET", "/api/me", Some(&admin_key), None).await;
    assert_eq!(next.status, StatusCode::OK);
}

#[tokio::test]
async fn a_start_sharing_the_key_file_never_deletes_the_stored_key() {
    // A makes a key, writes the shared file and waits to store it; B, sharing the file, reads
    // A's key from it and stores it first. A must keep the file: it holds the stored key.
    let store = Arc::new(ControlledStore::default());
    let clock = Arc::new(FixedClock::new(now()));
    let dir = std::env::temp_dir().join(format!("struct-api-shared-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("admin-key");
    store.hold_first_admin_insert.store(true, Ordering::SeqCst);
    let held = store.admin_insert_held.notified();
    let a = tokio::spawn({
        let (store, clock, file) = (store.clone(), clock.clone(), file.clone());
        async move {
            ensure_admin_key(
                store.as_ref(),
                clock.as_ref(),
                AdminKeySource::WriteTo(file),
            )
            .await
        }
    });
    held.await;
    let b = ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::WriteTo(file.clone()),
    )
    .await
    .unwrap();
    assert_eq!(b, AdminKeyOutcome::TakenFromFile { file: file.clone() });
    store.release_all();
    let a = a.await.unwrap().unwrap();
    assert_eq!(a, AdminKeyOutcome::Created { file: file.clone() });

    assert_eq!(
        store.inner.keys().len(),
        1,
        "exactly one administrator key is stored"
    );
    let key = std::fs::read_to_string(&file).unwrap().trim().to_owned();
    let app = App::new(AppParts {
        store: store.clone(),
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    });
    let router = router(InstallationKeys::new(app), Limits::default());
    let me = send(&router, "GET", "/api/me", Some(&key), None).await;
    assert_eq!(me.status, StatusCode::OK, "the key in the file signs in");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "no temporary file is left"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn every_answer_carries_protective_headers_and_its_request_id() {
    let server = server().await;
    let request = Request::get("/api/no-such-route")
        .header("x-request-id", "trace-123")
        .body(Body::empty())
        .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    let headers = response.headers();
    assert_eq!(headers["x-request-id"], "trace-123");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "DENY");
    assert_eq!(headers["content-security-policy"], "frame-ancestors 'none'");
    assert_eq!(headers["referrer-policy"], "same-origin");
    let other = send(&server.router, "GET", "/healthz", None, None).await;
    assert_eq!(other.headers["x-request-id"].to_str().unwrap().len(), 36);
}

#[tokio::test]
async fn the_server_serves_the_openapi_document_it_writes() {
    let server = server().await;
    let document = send(&server.router, "GET", "/api/openapi.json", None, None).await;
    assert_eq!(document.status, StatusCode::OK);
    assert_eq!(document.json["openapi"], "3.1.0");
    assert_eq!(
        document.json["paths"]["/ingest-keys/"]["post"]["x-struct-built"],
        true
    );
    assert_eq!(
        document.json["paths"]["/monitors/{monitor_id}/timeseries"]["get"]["x-struct-built"],
        true
    );
    assert_eq!(
        document.json["paths"]["/monitors/{monitor_id}/firings/{firing_id}/redispatch"]["post"]
            ["x-struct-built"],
        true
    );
    assert_eq!(
        document.json["paths"]["/deployments/"]["get"]["x-struct-built"],
        false
    );
    assert_eq!(&document.json, struct_api::openapi::document());
}

#[tokio::test]
async fn two_servers_starting_at_once_store_one_administrator_key() {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
    let dir = std::env::temp_dir().join(format!("struct-api-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = tokio::join!(
        ensure_admin_key(
            store.as_ref(),
            clock.as_ref(),
            AdminKeySource::WriteTo(dir.join("a"))
        ),
        ensure_admin_key(
            store.as_ref(),
            clock.as_ref(),
            AdminKeySource::WriteTo(dir.join("b"))
        ),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, AdminKeyOutcome::Created { .. }))
            .count(),
        1,
        "{outcomes:?}"
    );
    assert_eq!(store.keys().len(), 1);
    // Only the file whose key was stored remains.
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_verifier_keeps_old_secrets_after_a_rotation() {
    let old = SigningSecret::generate("k1").unwrap();
    let new = SigningSecret::generate("k2").unwrap();
    let old_key = old.mint("local", None).unwrap();
    let verifier = Verifier::new([old.clone(), new.clone()]);
    assert!(verifier.verify(&old_key).is_some());
    assert!(verifier.verify(&new.mint("local", None).unwrap()).is_some());
    assert!(Verifier::new([new]).verify(&old_key).is_none());
}
