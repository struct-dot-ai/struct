//! A sign-in other than the installation's keys, as a server built on this crate would write one:
//! two states, picked per request by a header, and callers this crate has no key for (a person with
//! a role). Each request runs on the state its sign-in picked and on no other, readiness included.
//! The router still holds a key caller to its route, refuses a keyed route that has no caller, and
//! keeps one set of limits for the whole process, whatever state serves a request. A person under
//! the rules for API keys changes only the Observations it made. A draft pinned to a review
//! publishes only by a person (or an MCP client acting for one), and only while the review still
//! holds.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::request::Parts;
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

use struct_api::auth::signing::SigningSecret;
use struct_api::auth::{Caller, Scope, Vouched};
use struct_api::contract::Credential;
use struct_api::error::ApiError;
use struct_api::observations::model::{DraftRow, ObservationActor};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{
    route_for, router, ApiConfig, App, AppParts, InstallationKeys, Limits, RouteRef, SignIn,
    SignedIn,
};

const NOW: &str = "2026-12-03T00:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

/// One state, with its own key store, clock, signing secret and Observations.
fn state(installation_id: &str) -> (App, Arc<MemoryStore>) {
    let store = Arc::new(MemoryStore::new());
    let app = App::new(AppParts {
        store: store.clone(),
        clock: Arc::new(FixedClock::new(now())),
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig {
            installation_id: installation_id.into(),
            ..ApiConfig::default()
        },
    })
    .with_observations_in_memory();
    (app, store)
}

/// A person with a role: a caller this crate has no key for.
fn person(name: &str, role: &str) -> Caller {
    Caller::Vouched(Arc::new(Vouched {
        actor: format!("person:{name}"),
        credential_id: format!("session-{name}"),
        // Only an owner is free of the rules for API keys.
        key_rules: role != "owner",
        admin: role == "admin",
        observation_actor: ObservationActor {
            kind: "person".into(),
            channel: "web".into(),
            user_id: Some(name.into()),
            ..ObservationActor::default()
        },
    }))
}

/// A key another service issued, vouched for under the rules for API keys, with an actor kind of
/// its own.
fn outside_key(id: &str) -> Caller {
    Caller::Vouched(Arc::new(Vouched {
        actor: format!("token:{id}"),
        credential_id: id.into(),
        key_rules: true,
        admin: false,
        observation_actor: ObservationActor {
            kind: "outside_key".into(),
            channel: "api".into(),
            credential_id: Some(id.into()),
            ..ObservationActor::default()
        },
    }))
}

/// Holds a request inside the sign-in until it is let go.
#[derive(Default)]
struct Hold {
    entered: Notify,
    release: Notify,
}

/// Picks the state `x-state` names and signs in the person `x-person` names, with the role
/// `x-role` gives, or else the key of another service `x-key` names; refuses a state it does not
/// have. Remembers every route it is asked about. A request with `x-hold` waits in the sign-in
/// until the test lets it go.
#[derive(Clone)]
struct ByHeader {
    states: Vec<(&'static str, App)>,
    asked: Arc<Mutex<Vec<RouteRef>>>,
    hold: Arc<Hold>,
}

impl ByHeader {
    fn new(states: Vec<(&'static str, App)>) -> Self {
        Self {
            states,
            asked: Arc::default(),
            hold: Arc::default(),
        }
    }
}

#[async_trait]
impl SignIn for ByHeader {
    async fn sign_in(&self, route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError> {
        self.asked.lock().unwrap().push(route);
        let header = |name: &str| request.headers.get(name).and_then(|v| v.to_str().ok());
        let picked =
            header("x-state").and_then(|name| self.states.iter().find(|(state, _)| *state == name));
        let Some((_, app)) = picked else {
            return Err(ApiError::typed(
                StatusCode::FORBIDDEN,
                "no_such_state",
                "No state has that name",
            ));
        };
        if header("x-hold").is_some() {
            self.hold.entered.notify_one();
            self.hold.release.notified().await;
        }
        let caller = match (header("x-person"), header("x-key")) {
            (Some(name), _) => Some(person(name, header("x-role").unwrap_or("member"))),
            (None, Some(id)) => Some(outside_key(id)),
            (None, None) => None,
        };
        Ok(SignedIn {
            app: app.clone(),
            caller,
        })
    }
}

/// Gives every request the same state and the same caller.
struct Fixed {
    app: App,
    caller: Option<Caller>,
}

#[async_trait]
impl SignIn for Fixed {
    async fn sign_in(&self, _route: RouteRef, _request: &Parts) -> Result<SignedIn, ApiError> {
        Ok(SignedIn {
            app: self.app.clone(),
            caller: self.caller.clone(),
        })
    }
}

#[derive(Debug)]
struct Answer {
    status: StatusCode,
    json: Value,
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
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
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        json: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// The ids of the ingest keys a state lists.
async fn ingest_keys(router: &Router, state: &str) -> Vec<String> {
    let listed = send(
        router,
        Method::GET,
        "/api/ingest-keys/",
        &[("x-state", state), ("x-person", "ada"), ("x-role", "owner")],
        None,
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.json);
    listed.json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn each_request_runs_on_the_state_its_sign_in_picked_and_never_the_other() {
    let (a, a_keys) = state("a");
    let (b, b_keys) = state("b");
    let sign_in = ByHeader::new(vec![("a", a.clone()), ("b", b.clone())]);
    let router = router(sign_in, Limits::default());

    let ada = [("x-state", "a"), ("x-person", "ada"), ("x-role", "owner")];
    let made = send(
        &router,
        Method::POST,
        "/api/ingest-keys/",
        &ada,
        Some(json!({"name": "sdk"})),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.json);
    // Recorded as the sign-in names the person.
    assert_eq!(made.json["createdBy"], "person:ada");
    let in_a = made.json["id"].as_str().unwrap().to_owned();
    // Signed with a's secret, for a.
    let token = made.json["token"].as_str().unwrap();
    assert_eq!(a.verifier().verify(token).unwrap().installation, "a");
    assert!(b.verifier().verify(token).is_none());
    // Stored in a's key store, and nowhere else.
    assert_eq!(a_keys.keys().len(), 1);
    assert!(b_keys.keys().is_empty());
    assert_eq!(ingest_keys(&router, "a").await, std::slice::from_ref(&in_a));
    assert!(ingest_keys(&router, "b").await.is_empty());

    // And the other way round, through the same router.
    let bea = [("x-state", "b"), ("x-person", "bea"), ("x-role", "owner")];
    let made = send(
        &router,
        Method::POST,
        "/api/ingest-keys/",
        &bea,
        Some(json!({"name": "sdk"})),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.json);
    assert_eq!(made.json["createdBy"], "person:bea");
    let in_b = made.json["id"].as_str().unwrap().to_owned();
    assert_eq!(ingest_keys(&router, "a").await, [in_a]);
    assert_eq!(ingest_keys(&router, "b").await, [in_b]);
    assert_eq!((a_keys.keys().len(), b_keys.keys().len()), (1, 1));

    // A state the sign-in refuses: its answer, and nothing runs.
    let refused = send(
        &router,
        Method::POST,
        "/api/ingest-keys/",
        &[("x-state", "c"), ("x-person", "ada"), ("x-role", "owner")],
        Some(json!({"name": "sdk"})),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.json,
        json!({"detail": {"code": "no_such_state", "message": "No state has that name"}})
    );
    assert_eq!((a_keys.keys().len(), b_keys.keys().len()), (1, 1));
}

#[tokio::test]
async fn the_router_holds_a_key_caller_to_its_route_and_wants_a_caller_on_a_keyed_route() {
    let (app, keys) = state("a");
    let installation = router(InstallationKeys::new(app.clone()), Limits::default());
    let nobody = router(
        Fixed {
            app: app.clone(),
            caller: None,
        },
        Limits::default(),
    );
    // No caller on a route that takes a key: the answer the installation gives a request with no
    // key, whatever signed it in.
    for path in ["/api/ingest-keys/", "/api/me", "/api/monitors/"] {
        let expected = send(&installation, Method::GET, path, &[], None).await;
        let answer = send(&nobody, Method::GET, path, &[], None).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            (answer.status, &answer.json),
            (expected.status, &expected.json),
            "{path}"
        );
    }
    // A route that takes no key runs without one.
    assert_eq!(
        send(&nobody, Method::GET, "/healthz", &[], None)
            .await
            .status,
        StatusCode::OK
    );

    // A key caller is held to what the route takes, however it was signed in.
    let reader = router(
        Fixed {
            app: app.clone(),
            caller: Some(Caller::ApiKey {
                key_id: "r".into(),
                scopes: vec![Scope::MonitorsRead],
            }),
        },
        Limits::default(),
    );
    let admin_only = send(&reader, Method::GET, "/api/ingest-keys/", &[], None).await;
    assert_eq!(admin_only.status, StatusCode::UNAUTHORIZED);
    assert_eq!(admin_only.json, ApiError::unauthorized().body());
    let made = send(
        &reader,
        Method::POST,
        "/api/ingest-keys/",
        &[],
        Some(json!({"name": "sdk"})),
    )
    .await;
    assert_eq!(made.status, StatusCode::UNAUTHORIZED);
    assert!(keys.keys().is_empty(), "the refused request wrote nothing");
    let write = send(
        &reader,
        Method::POST,
        "/api/monitors/",
        &[],
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(write.status, StatusCode::FORBIDDEN);
    assert_eq!(write.json, ApiError::api_key_scope_required().body());
    let me = send(&reader, Method::GET, "/api/me", &[], None).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.json);
    assert_eq!(me.json["user"]["id"], "token:r");
    assert_eq!(me.json["permission"], "member");
}

#[tokio::test]
async fn the_sign_in_is_asked_about_the_route_route_for_finds() {
    let (a, _) = state("a");
    let sign_in = ByHeader::new(vec![("a", a)]);
    let asked = sign_in.asked.clone();
    let router = router(sign_in, Limits::default());
    let pick = [("x-state", "a"), ("x-person", "ada")];

    let found = route_for(&Method::GET, "/api/monitors/m%20one").unwrap();
    assert_eq!(found.template, "/api/monitors/{monitor_id}");
    assert_eq!(found.credential(), Credential::Scope(Scope::MonitorsRead));
    send(&router, Method::GET, "/api/monitors/m%20one", &pick, None).await;
    let seen = asked.lock().unwrap().last().copied().unwrap();
    assert_eq!(seen.template, found.template);
    assert_eq!(seen.credential(), found.credential());

    // The server's own routes are asked about too: they take no key and have no contract route.
    let health = route_for(&Method::GET, "/healthz").unwrap();
    assert!(health.endpoint.is_none());
    assert_eq!(health.credential(), Credential::None);
    let answer = send(&router, Method::GET, "/healthz", &pick, None).await;
    assert_eq!(answer.status, StatusCode::OK);
    let seen = asked.lock().unwrap().last().copied().unwrap();
    assert_eq!(seen.template, "/healthz");
    assert_eq!(seen.credential(), Credential::None);

    // What the router answers without running a route (405, 307, 404) has none, and asks nothing.
    let before = asked.lock().unwrap().len();
    for (method, path, status) in [
        (Method::DELETE, "/healthz", StatusCode::METHOD_NOT_ALLOWED),
        (Method::GET, "/api/monitors", StatusCode::TEMPORARY_REDIRECT),
        (Method::GET, "/api/nothing-here", StatusCode::NOT_FOUND),
    ] {
        assert!(route_for(&method, path).is_none(), "{method} {path}");
        let answer = send(&router, method.clone(), path, &pick, None).await;
        assert_eq!(answer.status, status, "{method} {path}");
    }
    assert_eq!(asked.lock().unwrap().len(), before);
}

#[tokio::test]
async fn one_set_of_limits_holds_for_every_state() {
    let (a, _) = state("a");
    let (b, _) = state("b");
    let sign_in = ByHeader::new(vec![("a", a), ("b", b)]);
    let hold = sign_in.hold.clone();
    let asked = sign_in.asked.clone();
    let router = router(
        sign_in,
        Limits {
            max_in_flight: 1,
            max_body_bytes: 64,
            request_timeout: Duration::from_secs(60),
        },
    );
    let in_a = [("x-state", "a"), ("x-person", "ada"), ("x-hold", "1")];
    let in_b = [("x-state", "b"), ("x-person", "bea")];

    // One request in flight in a: one in b is refused without running.
    let held = tokio::spawn({
        let router = router.clone();
        async move { send(&router, Method::GET, "/api/me", &in_a, None).await }
    });
    hold.entered.notified().await;
    let busy = send(&router, Method::GET, "/api/me", &in_b, None).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.json, ApiError::server_busy().body());
    hold.release.notify_one();
    assert_eq!(held.await.unwrap().status, StatusCode::OK);
    let me = send(&router, Method::GET, "/api/me", &in_b, None).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.json);
    assert_eq!(me.json["user"]["id"], "person:bea");

    // A body past the router's limit is refused before the sign-in is asked, whatever the state.
    let before = asked.lock().unwrap().len();
    let large = send(
        &router,
        Method::POST,
        "/api/ingest-keys/",
        &in_b,
        Some(json!({"name": "x".repeat(100)})),
    )
    .await;
    assert_eq!(large.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(asked.lock().unwrap().len(), before);
}

#[tokio::test]
async fn the_time_limit_covers_the_sign_in_and_gives_its_place_back() {
    let (a, _) = state("a");
    let (b, _) = state("b");
    let router = router(
        ByHeader::new(vec![("a", a), ("b", b)]),
        Limits {
            max_in_flight: 1,
            request_timeout: Duration::from_millis(50),
            ..Limits::default()
        },
    );
    let held = [("x-state", "a"), ("x-person", "ada"), ("x-hold", "1")];
    let answer = send(&router, Method::GET, "/api/me", &held, None).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.json, json!({"detail": "Request timed out"}));
    // The one place in flight it held is free again, for a request in either state.
    let next = send(
        &router,
        Method::GET,
        "/api/me",
        &[("x-state", "b"), ("x-person", "bea")],
        None,
    )
    .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.json);
}

#[tokio::test]
async fn readiness_reports_on_the_state_the_sign_in_picked() {
    let (up, _) = state("up");
    let (down, down_keys) = state("down");
    down_keys.set_unavailable(true);
    let router = router(
        ByHeader::new(vec![("up", up), ("down", down)]),
        Limits::default(),
    );
    let ready = send(&router, Method::GET, "/readyz", &[("x-state", "up")], None).await;
    assert_eq!(
        (ready.status, ready.json),
        (
            StatusCode::OK,
            json!({"status": "ready", "checks": {"store": "ok"}})
        )
    );
    let not_ready = send(
        &router,
        Method::GET,
        "/readyz",
        &[("x-state", "down")],
        None,
    )
    .await;
    assert_eq!(
        (not_ready.status, not_ready.json),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "not_ready", "checks": {"store": "unavailable"}})
        )
    );
}

const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

/// A draft that adds `job.done` to a service's baseline, or to a new overlay for an hour.
fn adding(service: &str, target: Value) -> Value {
    let mut draft = json!({"serviceName": service, "environment": "production", "target": target,
                           "expectedTargetRevision": 0, "document": DOCUMENT,
                           "operations": [{"kind": "addObservation", "observationId": "job.done"}]});
    if draft["target"]["kind"] == "overlay" {
        draft["completion"] = json!({"expiresAfterSeconds": 3600});
    }
    draft
}

/// Creates a draft as `who`, and gives its publish path.
async fn draft(router: &Router, who: &[(&str, &str)], body: Value) -> String {
    let made = send(
        router,
        Method::POST,
        "/api/observations/drafts",
        who,
        Some(body),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json);
    format!(
        "/api/observations/drafts/{}/publish",
        made.json["id"].as_str().unwrap()
    )
}

#[tokio::test]
async fn a_person_under_the_rules_for_api_keys_changes_only_the_observations_it_made() {
    let (a, _) = state("a");
    let router = router(ByHeader::new(vec![("a", a)]), Limits::default());
    // Members are under the rules for API keys.
    let ada = [("x-state", "a"), ("x-person", "ada")];
    let bea = [("x-state", "a"), ("x-person", "bea")];
    let refused = |answer: &Answer, code: &str| {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.json);
        assert_eq!(answer.json["detail"]["code"], code);
    };

    // A draft: published only by the person who made it.
    let made = send(
        &router,
        Method::POST,
        "/api/observations/drafts",
        &ada,
        Some(adding("checkout", json!({"kind": "baseline"}))),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.json);
    assert_eq!(made.json["createdBy"]["kind"], "person");
    assert_eq!(made.json["createdBy"]["userId"], "ada");
    let publish = format!(
        "/api/observations/drafts/{}/publish",
        made.json["id"].as_str().unwrap()
    );
    refused(
        &send(&router, Method::POST, &publish, &bea, None).await,
        "api_key_observation_draft_not_permitted",
    );
    let published = send(&router, Method::POST, &publish, &ada, None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    assert_eq!(published.json["publishedBy"]["userId"], "ada");

    // A preview: started from a draft, and stopped, only by the person who made the draft.
    let publish = draft(
        &router,
        &ada,
        adding("billing", json!({"kind": "baseline"})),
    )
    .await;
    let preview = publish.replace("/publish", "/preview");
    let duration = json!({"durationSeconds": 600});
    refused(
        &send(
            &router,
            Method::POST,
            &preview,
            &bea,
            Some(duration.clone()),
        )
        .await,
        "api_key_observation_draft_not_permitted",
    );
    let started = send(&router, Method::POST, &preview, &ada, Some(duration)).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.json);
    let stop = format!(
        "/api/observations/previews/{}/stop",
        started.json["previewId"].as_str().unwrap()
    );
    refused(
        &send(&router, Method::POST, &stop, &bea, None).await,
        "api_key_observation_overlay_not_permitted",
    );
    let stopped = send(&router, Method::POST, &stop, &ada, None).await;
    assert_eq!(stopped.status, StatusCode::OK, "{}", stopped.json);

    // An overlay: ended only by the person who published it.
    let overlay = json!({"kind": "overlay", "id": "try-1"});
    let publish = draft(&router, &ada, adding("search", overlay.clone())).await;
    let published = send(&router, Method::POST, &publish, &ada, None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    let ending = json!({"serviceName": "search", "environment": "production", "target": overlay,
                        "expectedTargetRevision": 1, "operations": [{"kind": "endOverlay"}]});
    let publish = draft(&router, &bea, ending.clone()).await;
    refused(
        &send(&router, Method::POST, &publish, &bea, None).await,
        "api_key_observation_overlay_not_permitted",
    );
    let publish = draft(&router, &ada, ending).await;
    let ended = send(&router, Method::POST, &publish, &ada, None).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", ended.json);
}

#[tokio::test]
async fn a_key_of_another_kind_publishes_a_draft_only_its_own_legacy_credential_made() {
    let (a, _) = state("a");
    let router = router(ByHeader::new(vec![("a", a.clone())]), Limits::default());
    // A draft as the previous format stored it, by the name of its credential alone: a copy of one
    // made through the routes.
    let made = draft(
        &router,
        &[("x-state", "a"), ("x-person", "ada")],
        adding("checkout", json!({"kind": "baseline"})),
    )
    .await;
    let made_id = made
        .trim_start_matches("/api/observations/drafts/")
        .trim_end_matches("/publish");
    let legacy_id = uuid::Uuid::new_v4().to_string();
    let mut tx = a.observations().unwrap().store().begin().await.unwrap();
    let row = tx.draft(made_id).await.unwrap().unwrap();
    tx.create_draft(DraftRow {
        id: legacy_id.clone(),
        creator: None,
        created_by: Some("token:k-1".into()),
        ..row
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let read = send(
        &router,
        Method::GET,
        &format!("/api/observations/drafts/{legacy_id}"),
        &[("x-state", "a"), ("x-person", "ada"), ("x-role", "owner")],
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.json);
    assert_eq!(read.json["createdBy"]["kind"], "legacy_credential");

    let publish = format!("/api/observations/drafts/{legacy_id}/publish");
    let refused = send(
        &router,
        Method::POST,
        &publish,
        &[("x-state", "a"), ("x-key", "k-2")],
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.json);
    assert_eq!(
        refused.json["detail"]["code"],
        "api_key_observation_draft_not_permitted"
    );
    let published = send(
        &router,
        Method::POST,
        &publish,
        &[("x-state", "a"), ("x-key", "k-1")],
        None,
    )
    .await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    assert_eq!(published.json["publishedBy"]["kind"], "outside_key");
    assert_eq!(published.json["publishedBy"]["credentialId"], "k-1");
}

// ── A review pin (`validation.agentReview`) ──
//
// Another writer of the store may pin a draft to the review it had: the scope's incarnation it was
// reviewed in, and a deadline (`validUntil`, or none). This crate writes no pin; its publication
// honours one it finds.

/// The answer to a draft whose review no longer holds.
fn review_stale() -> Value {
    json!({"detail": {"code": "agent_review_stale",
                      "message": "The reviewed configuration changed. Create and review a new draft.",
                      "diagnostics": [], "problems": []}})
}

/// The answer to a caller that may not publish what it asked to.
fn publication_forbidden() -> Value {
    json!({"detail": {"code": "publication_forbidden",
                      "message": "Publishing needs a current key that may publish Observations.",
                      "diagnostics": [], "problems": []}})
}

/// The writer of the pinned drafts: neither a person nor a key of this state.
fn writer() -> ObservationActor {
    ObservationActor {
        kind: "outside_writer".into(),
        channel: "api".into(),
        credential_id: Some("w-1".into()),
        ..ObservationActor::default()
    }
}

/// A state whose clock the test holds.
fn clocked_state() -> (App, Arc<FixedClock>) {
    let clock = Arc::new(FixedClock::new(now()));
    let app = App::new(AppParts {
        store: Arc::new(MemoryStore::new()),
        clock: clock.clone(),
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig {
            installation_id: "a".into(),
            ..ApiConfig::default()
        },
    })
    .with_observations_in_memory();
    (app, clock)
}

/// A router that signs every request in as `caller`.
fn signed_in_as(app: &App, caller: Caller) -> Router {
    router(
        Fixed {
            app: app.clone(),
            caller: Some(caller),
        },
        Limits::default(),
    )
}

/// A draft that adds `task.done`, an Observation of its own, to a service's baseline or overlay.
fn adding_task(service: &str, target: Value) -> Value {
    let mut draft = adding(service, target);
    draft["document"] = Value::String(DOCUMENT.replace("job", "task"));
    draft["operations"][0]["observationId"] = json!("task.done");
    draft
}

/// The draft `publish` names, copied as `creator` made it with `pin` as its review. Gives the
/// copy's publish path.
async fn pinned(app: &App, publish: &str, creator: &ObservationActor, pin: Value) -> String {
    let id = publish
        .trim_start_matches("/api/observations/drafts/")
        .trim_end_matches("/publish");
    let copy = uuid::Uuid::new_v4().to_string();
    let mut tx = app.observations().unwrap().store().begin().await.unwrap();
    let mut row = tx.draft(id).await.unwrap().unwrap();
    row.validation["agentReview"] = pin;
    tx.create_draft(DraftRow {
        id: copy.clone(),
        creator: Some(creator.stored()),
        created_by: creator.legacy_name(),
        ..row
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    format!("/api/observations/drafts/{copy}/publish")
}

/// The scope a draft's publish path names, as a person reads it.
async fn scope_of(router: &Router, publish: &str) -> Value {
    let draft = send(
        router,
        Method::GET,
        publish.trim_end_matches("/publish"),
        &[],
        None,
    )
    .await;
    assert_eq!(draft.status, StatusCode::OK, "{}", draft.json);
    let scope = send(
        router,
        Method::GET,
        &format!(
            "/api/observations/scopes/{}",
            draft.json["scopeId"].as_str().unwrap()
        ),
        &[],
        None,
    )
    .await;
    assert_eq!(scope.status, StatusCode::OK, "{}", scope.json);
    scope.json
}

/// A person not under the rules for API keys, as the hosted service signs in a session.
fn owner() -> Caller {
    person("ada", "owner")
}

/// A pin naming another incarnation of the scope, or none, or a pin that is not an object.
#[tokio::test]
async fn a_review_pinned_to_another_incarnation_of_the_scope_is_stale() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let scope = scope_of(&ada, &made).await;
    let incarnation = scope["incarnation"].as_str().unwrap();
    for pin in [
        json!({"scopeIncarnation": "scope_inc_replaced", "validUntil": null}),
        json!({"validUntil": null}),
        json!({"scopeIncarnation": null}),
        json!(null),
        json!(incarnation),
        json!([incarnation]),
    ] {
        let publish = pinned(&app, &made, &writer(), pin.clone()).await;
        let refused = send(&ada, Method::POST, &publish, &[], None).await;
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{pin}: {}",
            refused.json
        );
        assert_eq!(refused.json, review_stale(), "{pin}");
    }
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 0);
}

/// An overlay of another Observation moves the scope's head and leaves its baseline as it was: the
/// pinned draft is refused, and the same draft without the pin still publishes.
#[tokio::test]
async fn a_review_validated_against_an_earlier_head_is_stale() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    let publish = pinned(
        &app,
        &made,
        &writer(),
        json!({"scopeIncarnation": incarnation, "validUntil": null}),
    )
    .await;
    let overlay = draft(
        &ada,
        &[],
        adding_task("checkout", json!({"kind": "overlay", "id": "try-1"})),
    )
    .await;
    let opened = send(&ada, Method::POST, &overlay, &[], None).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.json);
    let scope = scope_of(&ada, &made).await;
    assert_eq!(
        (&scope["headRevision"], &scope["baselineRevision"]),
        (&json!(1), &json!(0))
    );

    let refused = send(&ada, Method::POST, &publish, &[], None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);
    assert_eq!(refused.json, review_stale());
    let published = send(&ada, Method::POST, &made, &[], None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 2);
}

/// A deadline before now or at it, one that can't be read as a time with its offset, and a
/// deadline an hour away once the hour has passed.
#[tokio::test]
async fn a_review_past_its_deadline_is_stale() {
    let (app, clock) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    for deadline in [
        json!("2026-12-02T23:59:59+00:00"),
        json!("2026-12-03T00:00:00+00:00"),
        json!("2026-12-03T00:00:00Z"),
        json!("2026-12-04T00:00:00"),
        json!("tomorrow"),
        json!(""),
        json!(1_796_342_400),
        json!({"at": "2026-12-04T00:00:00+00:00"}),
    ] {
        let publish = pinned(
            &app,
            &made,
            &writer(),
            json!({"scopeIncarnation": incarnation, "validUntil": deadline}),
        )
        .await;
        let refused = send(&ada, Method::POST, &publish, &[], None).await;
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{deadline}: {}",
            refused.json
        );
        assert_eq!(refused.json, review_stale(), "{deadline}");
    }
    let publish = pinned(
        &app,
        &made,
        &writer(),
        json!({"scopeIncarnation": incarnation, "validUntil": "2026-12-03T01:00:00.000001+00:00"}),
    )
    .await;
    clock.set(now() + chrono::Duration::hours(1) + chrono::Duration::microseconds(1));
    let refused = send(&ada, Method::POST, &publish, &[], None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);
    assert_eq!(refused.json, review_stale());
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 0);
}

/// With no deadline, or one later than now; a retry answers with the receipt, whatever the pin
/// says then.
#[tokio::test]
async fn a_person_publishes_a_draft_whose_review_still_holds() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    for (service, deadline) in [
        ("checkout", json!(null)),
        ("billing", json!("2026-12-03T00:00:00.000001+00:00")),
        ("search", json!("2026-12-03T01:00:00Z")),
    ] {
        let made = draft(&ada, &[], adding(service, json!({"kind": "baseline"}))).await;
        let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
        let publish = pinned(
            &app,
            &made,
            &writer(),
            json!({"scopeIncarnation": incarnation, "validUntil": deadline,
                   "requesterUserId": "ada"}),
        )
        .await;
        let published = send(&ada, Method::POST, &publish, &[], None).await;
        assert_eq!(
            published.status,
            StatusCode::OK,
            "{service}: {}",
            published.json
        );
        assert_eq!(published.json["publicationRevision"], 1);
        assert_eq!(published.json["publishedBy"]["kind"], "person");
        assert_eq!(published.json["publishedBy"]["userId"], "ada");
        let again = send(&ada, Method::POST, &publish, &[], None).await;
        assert_eq!(
            (again.status, &again.json),
            (StatusCode::OK, &published.json)
        );
    }
}

/// The administrator key, under no rule for API keys, is still not a person. An API key publishes
/// only its own drafts, and not its own once one is pinned. A caller that may not publish the draft
/// is refused before its receipt is looked up, once a person has published it. A draft without a
/// pin publishes as before.
#[tokio::test]
async fn only_a_person_publishes_a_pinned_draft() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let admin = signed_in_as(
        &app,
        Caller::Admin {
            key_id: "admin".into(),
        },
    );
    let key = signed_in_as(
        &app,
        Caller::ApiKey {
            key_id: "k-1".into(),
            scopes: vec![Scope::ObservationsPublish],
        },
    );
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    let review = json!({"scopeIncarnation": incarnation, "validUntil": null});
    let theirs = pinned(&app, &made, &writer(), review.clone()).await;
    let keys_own = pinned(&app, &made, &ObservationActor::key("k-1"), review.clone()).await;
    let forbidden = |answer: &Answer| {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.json);
        assert_eq!(answer.json, publication_forbidden());
    };

    forbidden(&send(&admin, Method::POST, &theirs, &[], None).await);
    let not_its_own = send(&key, Method::POST, &theirs, &[], None).await;
    assert_eq!(
        not_its_own.status,
        StatusCode::FORBIDDEN,
        "{}",
        not_its_own.json
    );
    assert_eq!(
        not_its_own.json["detail"]["code"],
        "api_key_observation_draft_not_permitted"
    );
    forbidden(&send(&key, Method::POST, &keys_own, &[], None).await);
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 0);

    let published = send(&ada, Method::POST, &theirs, &[], None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    forbidden(&send(&admin, Method::POST, &theirs, &[], None).await);
    let again = send(&ada, Method::POST, &theirs, &[], None).await;
    assert_eq!(
        (again.status, &again.json),
        (StatusCode::OK, &published.json)
    );

    let mut adding_next = adding_task("checkout", json!({"kind": "baseline"}));
    adding_next["expectedTargetRevision"] = json!(1);
    let unpinned = draft(&admin, &[], adding_next).await;
    let published = send(&admin, Method::POST, &unpinned, &[], None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    assert_eq!(published.json["publishedBy"]["kind"], "api_key");
}

/// The MCP client Ada connected, vouched for as her sign-in would vouch for it; under the rules for
/// API keys when `key_rules`.
fn mcp_client(key_rules: bool) -> Caller {
    Caller::Vouched(Arc::new(Vouched {
        actor: "mcp:ada".into(),
        credential_id: "mcp-ada".into(),
        key_rules,
        admin: false,
        observation_actor: ObservationActor {
            kind: "mcp_client".into(),
            channel: "mcp".into(),
            user_id: Some("ada".into()),
            credential_id: Some("mcp-ada".into()),
            ..ObservationActor::default()
        },
    }))
}

/// An MCP client acting for a person publishes a pinned draft whose review holds, as the person
/// would: the receipt names the MCP client, and a retry answers it again. A pin naming another
/// incarnation or a deadline that passed is stale for it too, and moves nothing. Under the rules
/// for API keys it publishes only drafts it created: another's is refused before its receipt is
/// looked up, also once the draft is published.
#[tokio::test]
async fn an_mcp_client_acting_for_a_person_publishes_a_pinned_draft_whose_review_holds() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let mcp = signed_in_as(&app, mcp_client(false));
    let keyed = signed_in_as(&app, mcp_client(true));
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    for pin in [
        json!({"scopeIncarnation": "scope_inc_replaced", "validUntil": null}),
        json!({"scopeIncarnation": incarnation, "validUntil": "2026-12-02T23:59:59Z"}),
    ] {
        let publish = pinned(&app, &made, &writer(), pin.clone()).await;
        let refused = send(&mcp, Method::POST, &publish, &[], None).await;
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{pin}: {}",
            refused.json
        );
        assert_eq!(refused.json, review_stale(), "{pin}");
    }
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 0);

    let review =
        json!({"scopeIncarnation": incarnation, "validUntil": null, "requesterUserId": "ada"});
    let publish = pinned(&app, &made, &writer(), review).await;
    let not_its_own = |answer: &Answer| {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.json);
        assert_eq!(
            answer.json["detail"]["code"],
            "api_key_observation_draft_not_permitted"
        );
    };
    not_its_own(&send(&keyed, Method::POST, &publish, &[], None).await);
    let published = send(&mcp, Method::POST, &publish, &[], None).await;
    assert_eq!(published.status, StatusCode::OK, "{}", published.json);
    assert_eq!(published.json["publicationRevision"], 1);
    assert_eq!(published.json["publishedBy"]["kind"], "mcp_client");
    assert_eq!(published.json["publishedBy"]["userId"], "ada");
    let again = send(&mcp, Method::POST, &publish, &[], None).await;
    assert_eq!(
        (again.status, &again.json),
        (StatusCode::OK, &published.json)
    );
    not_its_own(&send(&keyed, Method::POST, &publish, &[], None).await);
}

/// The draft's baseline moved, and with it the scope's head: the publication's projection, before
/// any lock, refuses first.
#[tokio::test]
async fn a_stale_baseline_answers_before_a_stale_review() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding("checkout", json!({"kind": "baseline"}))).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    let publish = pinned(
        &app,
        &made,
        &writer(),
        json!({"scopeIncarnation": incarnation, "validUntil": null}),
    )
    .await;
    let other = draft(
        &ada,
        &[],
        adding_task("checkout", json!({"kind": "baseline"})),
    )
    .await;
    let moved = send(&ada, Method::POST, &other, &[], None).await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json);

    let refused = send(&ada, Method::POST, &publish, &[], None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);
    assert_eq!(refused.json["detail"]["code"], "target_revision_stale");
    assert_eq!(
        refused.json["detail"]["message"],
        "Review the current diff and create a new draft."
    );
}

/// A draft that adds `job.done` and `work.done` to a service's baseline: two Observations, so a
/// diff of one a page has a cursor.
fn adding_two(service: &str) -> Value {
    let mut draft = adding(service, json!({"kind": "baseline"}));
    let mut document: Value = serde_json::from_str(DOCUMENT).unwrap();
    let mut work: Value = serde_json::from_str(&DOCUMENT.replace("job", "work")).unwrap();
    document["observations"]
        .as_array_mut()
        .unwrap()
        .push(work["observations"][0].take());
    draft["document"] = Value::String(document.to_string());
    draft["operations"] = json!([{"kind": "addObservation", "observationId": "job.done"},
                                 {"kind": "addObservation", "observationId": "work.done"}]);
    draft
}

/// Asks for both diffs of the draft `publish` names and to preview it, which reads its diff: each
/// is refused because the review no longer holds.
async fn refused_as_stale(router: &Router, publish: &str) {
    let mut answers = Vec::new();
    for (method, path, body) in [
        (Method::GET, publish.replace("/publish", "/diff"), None),
        (
            Method::GET,
            publish.replace("/publish", "/diff/observations?observationId=job.done"),
            None,
        ),
        (
            Method::POST,
            publish.replace("/publish", "/preview"),
            Some(json!({"durationSeconds": 600})),
        ),
    ] {
        answers.push((path.clone(), send(router, method, &path, &[], body).await));
    }
    let statuses: Vec<(&str, StatusCode)> = answers
        .iter()
        .map(|(path, answer)| (path.as_str(), answer.status))
        .collect();
    let refused: Vec<(&str, StatusCode)> = answers
        .iter()
        .map(|(path, _)| (path.as_str(), StatusCode::CONFLICT))
        .collect();
    assert_eq!(statuses, refused);
    for (path, answer) in &answers {
        assert_eq!(answer.json, review_stale(), "{path}");
    }
}

/// A draft's diff reads the review as its publication does, whoever asks, and so does a preview's
/// start, which reads the diff. Once the scope is another incarnation, its deadline has passed or
/// its head has moved, both diffs and the start are refused and nothing is written. A cursor or a
/// list of IDs the diff refuses is refused first; a cursor the head has outrun, after the review.
/// When the baseline moved too, the diff answers with the review, where the publication answers
/// with the baseline. The draft it was copied from, which has no pin, is diffed as before.
#[tokio::test]
async fn a_draft_whose_review_no_longer_holds_is_neither_diffed_nor_previewed() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding_two("checkout")).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    let review = |until: Value| json!({"scopeIncarnation": incarnation, "validUntil": until});

    let replaced = pinned(
        &app,
        &made,
        &writer(),
        json!({"scopeIncarnation": "scope_inc_replaced", "validUntil": null}),
    )
    .await;
    refused_as_stale(&ada, &replaced).await;
    let expired = pinned(
        &app,
        &made,
        &writer(),
        review(json!("2026-12-03T00:00:00+00:00")),
    )
    .await;
    refused_as_stale(&ada, &expired).await;
    let refused = send(
        &ada,
        Method::GET,
        &replaced.replace("/publish", "/diff?cursor=not-a-cursor"),
        &[],
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.json);
    assert_eq!(refused.json["detail"]["code"], "invalid_cursor");
    let many: Vec<String> = (0..51).map(|i| format!("observationId=o{i}")).collect();
    let refused = send(
        &ada,
        Method::GET,
        &replaced.replace(
            "/publish",
            &format!("/diff/observations?{}", many.join("&")),
        ),
        &[],
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.json);
    assert_eq!(refused.json["detail"]["code"], "too_many_observations");
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 0);

    let current = pinned(&app, &made, &writer(), review(json!(null))).await;
    let page = send(
        &ada,
        Method::GET,
        &current.replace("/publish", "/diff?limit=1"),
        &[],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.json);
    let cursor = page.json["nextCursor"].as_str().unwrap().to_owned();
    let overlay = draft(
        &ada,
        &[],
        adding_task("checkout", json!({"kind": "overlay", "id": "try-1"})),
    )
    .await;
    let opened = send(&ada, Method::POST, &overlay, &[], None).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.json);
    refused_as_stale(&ada, &current).await;
    let refused = send(
        &ada,
        Method::GET,
        &current.replace("/publish", &format!("/diff?limit=1&cursor={cursor}")),
        &[],
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);
    assert_eq!(refused.json, review_stale());
    assert_eq!(scope_of(&ada, &made).await["headRevision"], 1);

    let mut adding_step = adding("checkout", json!({"kind": "baseline"}));
    adding_step["document"] = Value::String(DOCUMENT.replace("job", "step"));
    adding_step["operations"][0]["observationId"] = json!("step.done");
    let baseline = draft(&ada, &[], adding_step).await;
    let moved = send(&ada, Method::POST, &baseline, &[], None).await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json);
    refused_as_stale(&ada, &current).await;
    let refused = send(&ada, Method::POST, &current, &[], None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.json);
    assert_eq!(refused.json["detail"]["code"], "target_revision_stale");
    let unpinned = send(
        &ada,
        Method::GET,
        &made.replace("/publish", "/diff"),
        &[],
        None,
    )
    .await;
    assert_eq!(unpinned.status, StatusCode::OK, "{}", unpinned.json);
    assert_eq!(unpinned.json["comparedToRevision"], 2);
}

/// A draft whose review still holds, with no deadline or one later than now, is diffed on both
/// routes as the draft it was copied from, which has no pin.
#[tokio::test]
async fn a_draft_whose_review_holds_is_diffed_as_one_without_a_pin() {
    let (app, _) = clocked_state();
    let ada = signed_in_as(&app, owner());
    let made = draft(&ada, &[], adding_two("checkout")).await;
    let incarnation = scope_of(&ada, &made).await["incarnation"].clone();
    let read = |publish: &str| {
        let diff = publish.replace("/publish", "/diff");
        let detail = publish.replace(
            "/publish",
            "/diff/observations?observationId=job.done&observationId=gone",
        );
        let ada = ada.clone();
        async move {
            let diff = send(&ada, Method::GET, &diff, &[], None).await;
            assert_eq!(diff.status, StatusCode::OK, "{}", diff.json);
            let detail = send(&ada, Method::GET, &detail, &[], None).await;
            assert_eq!(detail.status, StatusCode::OK, "{}", detail.json);
            (diff.json, detail.json)
        }
    };
    let (diff, detail) = read(&made).await;
    assert_eq!(diff["summary"]["added"], 2);
    assert_eq!(detail["missing"], json!(["gone"]));
    for deadline in [
        json!(null),
        json!("2026-12-03T00:00:00.000001+00:00"),
        json!("2026-12-03T01:00:00Z"),
    ] {
        let publish = pinned(
            &app,
            &made,
            &writer(),
            json!({"scopeIncarnation": incarnation, "validUntil": deadline,
                   "requesterUserId": "ada"}),
        )
        .await;
        let id = publish
            .trim_start_matches("/api/observations/drafts/")
            .trim_end_matches("/publish");
        let (pinned_diff, pinned_detail) = read(&publish).await;
        let mut expected = (diff.clone(), detail.clone());
        expected.0["draftId"] = json!(id);
        expected.1["draftId"] = json!(id);
        assert_eq!((pinned_diff, pinned_detail), expected, "{deadline}");
    }
}
