//! Accounts through the router, as a browser and the CLI use them: the administrator key makes the
//! first admin once; people sign in with a password and hold a session cookie; a change made with
//! the cookie needs the CSRF token; a member never reaches an admin route; wrong passwords lock an
//! account; invitation and reset links work once; the last admin stays; removal and a new password
//! end sessions; and keys sign in as before, whatever cookie comes with them. The CLI signs in with
//! a device code its person approves in a browser, and its token acts with that person's role.

use std::sync::Arc;

use axum::body::Body;
use axum::Router;
use chrono::{DateTime, TimeDelta, Utc};
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::accounts::{Accounts, AccountsConfig, MemoryAccounts};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::store::monitoring::Monitoring;
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, AccountSignIn, ApiConfig, App, AppParts, Limits};

const PASSWORD: &str = "correct horse battery";

struct Server {
    router: Router,
    clock: Arc<FixedClock>,
    people: Arc<MemoryAccounts>,
    admin_key: String,
}

async fn server() -> Server {
    let now: DateTime<Utc> = "2026-12-17T00:00:00Z".parse().unwrap();
    let clock = Arc::new(FixedClock::new(now));
    let keys = Arc::new(MemoryStore::new());
    let admin_key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        keys.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let people = Arc::new(MemoryAccounts::new());
    let app = App::new(AppParts {
        store: keys,
        clock: clock.clone(),
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations_in_memory()
    .with_monitoring(Monitoring::in_memory())
    .with_accounts(Accounts::new(
        people.clone(),
        AccountsConfig {
            web_url: Some("https://struct.example.com".into()),
            ..AccountsConfig::default()
        },
    ));
    Server {
        router: router(AccountSignIn::new(app), Limits::default()),
        clock,
        people,
        admin_key,
    }
}

struct Answer {
    status: StatusCode,
    body: Value,
    set_cookie: Option<String>,
}

/// What a browser holds after signing in: the cookie's token and the CSRF token.
#[derive(Clone)]
struct Browser {
    cookie: String,
    csrf: String,
}

impl Server {
    async fn send(
        &self,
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
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let set_cookie = response
            .headers()
            .get("set-cookie")
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Answer {
            status,
            body,
            set_cookie,
        }
    }

    /// POST a form, as the CLI's device login does.
    async fn form(&self, path: &str, form: &str) -> Answer {
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let cache = response
            .headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(cache.as_deref(), Some("no-store"), "{path}: {body}");
        Answer {
            status,
            body,
            set_cookie: None,
        }
    }

    /// Start a device login as the CLI does: the device code and the user code.
    async fn start_device(&self) -> (String, String) {
        let started = self
            .form(
                "/api/oauth/device/authorize",
                "client_id=struct-cli&scope=read+write&device_name=Struct+CLI+on+laptop",
            )
            .await;
        assert_eq!(started.status, StatusCode::OK, "{}", started.body);
        (
            started.body["device_code"].as_str().unwrap().to_owned(),
            started.body["user_code"].as_str().unwrap().to_owned(),
        )
    }

    /// One poll of the token endpoint.
    async fn poll(&self, device_code: &str) -> Answer {
        self.form(
            "/api/oauth/token",
            &format!(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code\
                 &client_id=struct-cli&device_code={device_code}"
            ),
        )
        .await
    }

    async fn with_bearer(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Answer {
        let bearer = format!("Bearer {token}");
        self.send(method, path, &[("authorization", &bearer)], body)
            .await
    }

    async fn with_key(&self, method: Method, path: &str, body: Option<Value>) -> Answer {
        let bearer = format!("Bearer {}", self.admin_key);
        self.send(method, path, &[("authorization", &bearer)], body)
            .await
    }

    async fn as_person(
        &self,
        browser: &Browser,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Answer {
        let cookie = format!("struct_session={}", browser.cookie);
        self.send(
            method,
            path,
            &[("cookie", &cookie), ("x-struct-csrf", &browser.csrf)],
            body,
        )
        .await
    }

    async fn sign_in(&self, email: &str, password: &str) -> Answer {
        self.send(
            Method::POST,
            "/api/auth/sign-in",
            &[],
            Some(json!({"email": email, "password": password})),
        )
        .await
    }

    /// Set up the first admin with the administrator key.
    async fn first_admin(&self) -> Browser {
        let answer = self
            .with_key(
                Method::POST,
                "/api/auth/setup",
                Some(json!({"email": " Ada@Example.com ", "name": "Ada", "password": PASSWORD})),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.body);
        browser(&answer)
    }

    /// Invite `email` as `role` and join through the link.
    async fn join(&self, admin: &Browser, email: &str, role: &str) -> (Browser, String) {
        let invited = self
            .as_person(
                admin,
                Method::POST,
                "/api/members/invitations",
                Some(json!({"email": email, "role": role})),
            )
            .await;
        assert_eq!(invited.status, StatusCode::CREATED, "{}", invited.body);
        let token = invited.body["token"].as_str().unwrap().to_owned();
        let joined = self
            .send(
                Method::POST,
                "/api/auth/links/accept",
                &[],
                Some(json!({"token": token, "name": "Grace", "password": PASSWORD})),
            )
            .await;
        assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
        let id = joined.body["user"]["userId"].as_str().unwrap().to_owned();
        (browser(&joined), id)
    }
}

fn browser(answer: &Answer) -> Browser {
    let cookie = answer.set_cookie.as_deref().expect("a session cookie");
    let token = cookie
        .strip_prefix("struct_session=")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    Browser {
        cookie: token.to_owned(),
        csrf: answer.body["csrfToken"].as_str().unwrap().to_owned(),
    }
}

#[tokio::test]
async fn the_administrator_key_makes_the_first_admin_once_and_signs_them_in() {
    let server = server().await;
    let state = server.send(Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(state.body, json!({"setupRequired": true}));

    let body = json!({"email": "ada@example.com", "password": PASSWORD});
    let without_key = server
        .send(Method::POST, "/api/auth/setup", &[], Some(body.clone()))
        .await;
    assert_eq!(without_key.status, StatusCode::UNAUTHORIZED);

    let answer = server
        .with_key(
            Method::POST,
            "/api/auth/setup",
            Some(json!({"email": " Ada@Example.com ", "name": "Ada", "password": PASSWORD})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.body);
    assert_eq!(answer.body["user"]["email"], "ada@example.com");
    assert_eq!(answer.body["user"]["role"], "admin");
    let cookie = answer.set_cookie.clone().unwrap();
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("Secure"), "{cookie}");
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
    let admin = browser(&answer);

    let again = server
        .with_key(Method::POST, "/api/auth/setup", Some(body))
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.body["detail"]["code"], "setup_done");
    let state = server.send(Method::GET, "/api/auth/state", &[], None).await;
    assert_eq!(state.body, json!({"setupRequired": false}));

    let me = server.as_person(&admin, Method::GET, "/api/me", None).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.body["role"], "admin");
    assert_eq!(me.body["permission"], "admin");
    assert_eq!(me.body["user"]["email"], "ada@example.com");

    let audit = server.people.audit_log();
    assert_eq!(audit.last().unwrap().action, "setup");
    assert!(audit.last().unwrap().actor.starts_with("token:"));
}

#[tokio::test]
async fn a_password_must_have_12_characters_and_is_never_repeated_in_an_error() {
    let server = server().await;
    let answer = server
        .with_key(
            Method::POST,
            "/api/auth/setup",
            Some(json!({"email": "ada@example.com", "password": "short-secret"})),
        )
        .await;
    assert_eq!(
        answer.status,
        StatusCode::CREATED,
        "12 characters are enough"
    );
    let answer = server.sign_in("ada@example.com", "").await;
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let wrong = server
        .send(
            Method::POST,
            "/api/auth/sign-in",
            &[],
            Some(json!({"email": 42, "password": "hunter2-secret-text"})),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        !wrong.body.to_string().contains("hunter2"),
        "{}",
        wrong.body
    );
    let short = server
        .send(
            Method::POST,
            "/api/auth/links/accept",
            &[],
            Some(json!({"token": "t", "password": "tiny-secret"})),
        )
        .await;
    assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        !short.body.to_string().contains("tiny-secret"),
        "{}",
        short.body
    );
}

#[tokio::test]
async fn a_change_made_with_the_cookie_needs_the_csrf_token() {
    let server = server().await;
    let admin = server.first_admin().await;
    let cookie = format!("struct_session={}", admin.cookie);
    let invite = json!({"email": "grace@example.com", "role": "member"});
    let forged = server
        .send(
            Method::POST,
            "/api/members/invitations",
            &[("cookie", &cookie)],
            Some(invite.clone()),
        )
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    assert_eq!(forged.body["detail"]["code"], "csrf_token_invalid");
    let wrong = server
        .send(
            Method::POST,
            "/api/members/invitations",
            &[("cookie", &cookie), ("x-struct-csrf", "not-the-token")],
            Some(invite.clone()),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    // A read needs no token, and the session tells a page its token.
    let session = server
        .send(
            Method::GET,
            "/api/auth/session",
            &[("cookie", &cookie)],
            None,
        )
        .await;
    assert_eq!(session.status, StatusCode::OK);
    assert_eq!(session.body["csrfToken"], admin.csrf.as_str());
    let made = server
        .as_person(
            &admin,
            Method::POST,
            "/api/members/invitations",
            Some(invite),
        )
        .await;
    assert_eq!(made.status, StatusCode::CREATED);
    assert!(made.body["url"]
        .as_str()
        .unwrap()
        .starts_with("https://struct.example.com/join#token="));
}

#[tokio::test]
async fn a_member_reaches_everyday_routes_and_never_an_admin_route() {
    let server = server().await;
    let admin = server.first_admin().await;
    let (member, _) = server.join(&admin, "grace@example.com", "member").await;

    let templates = server
        .as_person(&member, Method::GET, "/api/monitors/templates", None)
        .await;
    assert_eq!(templates.status, StatusCode::OK, "{}", templates.body);
    let members = server
        .as_person(&member, Method::GET, "/api/members", None)
        .await;
    assert_eq!(members.status, StatusCode::OK);
    assert_eq!(members.body["members"][0]["role"], "admin", "admins first");
    let me = server
        .as_person(&member, Method::GET, "/api/me", None)
        .await;
    assert_eq!(me.body["permission"], "member");

    for (method, path, body) in [
        (Method::GET, "/api/api-keys/", None),
        (Method::GET, "/api/members/invitations", None),
        (
            Method::POST,
            "/api/members/invitations",
            Some(json!({"email": "x@example.com", "role": "admin"})),
        ),
        (Method::GET, "/api/notification-groups/", None),
        (
            Method::PUT,
            "/api/observations/scopes/s1/archive",
            Some(json!({"expectedHeadRevision": 0, "expectedArchiveVersion": 0})),
        ),
    ] {
        let answer = server.as_person(&member, method.clone(), path, body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(answer.body["detail"]["code"], "admin_required", "{path}");
    }
    let admin_reads = server
        .as_person(&admin, Method::GET, "/api/api-keys/", None)
        .await;
    assert_eq!(admin_reads.status, StatusCode::OK);
    let admin_archives = server
        .as_person(
            &admin,
            Method::PUT,
            "/api/observations/scopes/s1/archive",
            Some(json!({"expectedHeadRevision": 0, "expectedArchiveVersion": 0})),
        )
        .await;
    assert_eq!(admin_archives.body["detail"]["code"], "scope_not_found");
}

#[tokio::test]
async fn a_key_signs_in_as_before_and_a_session_route_takes_no_key() {
    let server = server().await;
    let admin = server.first_admin().await;
    let (member, _) = server.join(&admin, "grace@example.com", "member").await;
    // The key decides when both come: the member's cookie does not narrow the administrator key.
    let bearer = format!("Bearer {}", server.admin_key);
    let cookie = format!("struct_session={}", member.cookie);
    let both = server
        .send(
            Method::GET,
            "/api/api-keys/",
            &[("authorization", &bearer), ("cookie", &cookie)],
            None,
        )
        .await;
    assert_eq!(both.status, StatusCode::OK);
    let session = server
        .with_key(Method::GET, "/api/auth/session", None)
        .await;
    assert_eq!(session.status, StatusCode::UNAUTHORIZED);
    let unknown = server
        .send(
            Method::GET,
            "/api/members",
            &[("cookie", "struct_session=not-a-session")],
            None,
        )
        .await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    let by_key = server.with_key(Method::GET, "/api/members", None).await;
    assert_eq!(by_key.status, StatusCode::OK);
    assert_eq!(by_key.body["members"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn five_wrong_passwords_lock_an_account_and_every_refusal_reads_alike() {
    let server = server().await;
    server.first_admin().await;
    let unknown = server.sign_in("nobody@example.com", PASSWORD).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    for _ in 0..5 {
        let wrong = server.sign_in("ada@example.com", "wrong password!").await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
        assert_eq!(wrong.body, unknown.body);
    }
    let locked = server.sign_in("ada@example.com", PASSWORD).await;
    assert_eq!(locked.status, StatusCode::UNAUTHORIZED);
    assert_eq!(locked.body, unknown.body);
    server.clock.advance(TimeDelta::seconds(15 * 60 + 1));
    let open = server.sign_in("ADA@example.com", PASSWORD).await;
    assert_eq!(open.status, StatusCode::OK, "{}", open.body);
    let outcomes: Vec<String> = server
        .people
        .audit_log()
        .iter()
        .filter(|e| e.action == "sign_in")
        .map(|e| e.outcome.clone())
        .collect();
    assert_eq!(
        outcomes,
        [
            "unknown_email",
            "wrong_password",
            "wrong_password",
            "wrong_password",
            "wrong_password",
            "wrong_password",
            "locked",
            "ok"
        ]
    );
}

#[tokio::test]
async fn links_work_once_until_they_expire_or_are_revoked() {
    let server = server().await;
    let admin = server.first_admin().await;
    let made = server
        .as_person(
            &admin,
            Method::POST,
            "/api/members/invitations",
            Some(json!({"email": "grace@example.com", "role": "member"})),
        )
        .await;
    let token = made.body["token"].as_str().unwrap().to_owned();
    let id = made.body["id"].as_str().unwrap().to_owned();
    let listed = server
        .as_person(&admin, Method::GET, "/api/members/invitations", None)
        .await;
    assert_eq!(listed.body["invitations"][0]["id"], id.as_str());
    assert!(listed.body["invitations"][0].get("token").is_none());
    let revoked = server
        .as_person(
            &admin,
            Method::DELETE,
            &format!("/api/members/invitations/{id}"),
            None,
        )
        .await;
    assert_eq!(revoked.body["status"], "revoked");
    let accept = json!({"token": token, "password": PASSWORD});
    let refused = server
        .send(Method::POST, "/api/auth/links/accept", &[], Some(accept))
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.body["detail"]["code"], "link_invalid");

    let made = server
        .as_person(
            &admin,
            Method::POST,
            "/api/members/invitations",
            Some(json!({"email": "grace@example.com", "role": "member"})),
        )
        .await;
    let token = made.body["token"].as_str().unwrap().to_owned();
    server.clock.advance(TimeDelta::seconds(7 * 24 * 3600 + 1));
    let expired = server
        .send(
            Method::POST,
            "/api/auth/links/accept",
            &[],
            Some(json!({"token": token, "password": PASSWORD})),
        )
        .await;
    assert_eq!(expired.status, StatusCode::NOT_FOUND);

    let admin = browser(&server.sign_in("ada@example.com", PASSWORD).await);
    let (_, _) = server.join(&admin, "grace@example.com", "member").await;
    let twice = server
        .as_person(
            &admin,
            Method::POST,
            "/api/members/invitations",
            Some(json!({"email": "Grace@example.com", "role": "admin"})),
        )
        .await;
    assert_eq!(twice.status, StatusCode::CONFLICT);
    assert_eq!(twice.body["detail"]["code"], "already_member");
}

#[tokio::test]
async fn the_last_admin_stays_and_nobody_changes_their_own_membership() {
    let server = server().await;
    let admin = server.first_admin().await;
    let ada = server
        .as_person(&admin, Method::GET, "/api/me", None)
        .await
        .body["user"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let own = server
        .as_person(
            &admin,
            Method::PATCH,
            &format!("/api/members/{ada}"),
            Some(json!({"role": "member"})),
        )
        .await;
    assert_eq!(own.body["detail"]["code"], "self_change");
    // The administrator key is not a person: only the last-admin rule stops it.
    let last = server
        .with_key(
            Method::PATCH,
            &format!("/api/members/{ada}"),
            Some(json!({"role": "member"})),
        )
        .await;
    assert_eq!(last.status, StatusCode::CONFLICT);
    assert_eq!(last.body["detail"]["code"], "last_admin");
    let last = server
        .with_key(Method::DELETE, &format!("/api/members/{ada}"), None)
        .await;
    assert_eq!(last.body["detail"]["code"], "last_admin");

    let (grace, grace_id) = server.join(&admin, "grace@example.com", "member").await;
    let promoted = server
        .as_person(
            &admin,
            Method::PATCH,
            &format!("/api/members/{grace_id}"),
            Some(json!({"role": "admin"})),
        )
        .await;
    assert_eq!(promoted.body["role"], "admin");
    // The new role holds on the next request, in the same session.
    let keys = server
        .as_person(&grace, Method::GET, "/api/api-keys/", None)
        .await;
    assert_eq!(keys.status, StatusCode::OK);
    let missing = server
        .with_key(Method::DELETE, "/api/members/user_0000", None)
        .await;
    assert_eq!(missing.body["detail"]["code"], "member_not_found");
}

#[tokio::test]
async fn removal_and_a_new_password_end_sessions_at_once() {
    let server = server().await;
    let admin = server.first_admin().await;
    let (grace, grace_id) = server.join(&admin, "grace@example.com", "member").await;
    let second = browser(&server.sign_in("grace@example.com", PASSWORD).await);

    let changed = server
        .as_person(
            &grace,
            Method::POST,
            "/api/auth/password",
            Some(json!({"currentPassword": PASSWORD, "newPassword": "a whole new passphrase"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(
        server
            .as_person(&grace, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::OK,
        "the session that changed it stays"
    );
    assert_eq!(
        server
            .as_person(&second, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    let reset = server
        .as_person(
            &admin,
            Method::POST,
            &format!("/api/members/{grace_id}/password-reset"),
            None,
        )
        .await;
    assert_eq!(reset.status, StatusCode::CREATED);
    assert!(reset.body["url"]
        .as_str()
        .unwrap()
        .contains("/reset-password#token="));
    let used = server
        .send(
            Method::POST,
            "/api/auth/links/accept",
            &[],
            Some(json!({"token": reset.body["token"], "password": "reset to this one"})),
        )
        .await;
    assert_eq!(used.status, StatusCode::OK);
    assert_eq!(
        server
            .as_person(&grace, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let grace = browser(&used);

    let removed = server
        .as_person(
            &admin,
            Method::DELETE,
            &format!("/api/members/{grace_id}"),
            None,
        )
        .await;
    assert_eq!(removed.body, json!({"userId": grace_id, "removed": true}));
    assert_eq!(
        server
            .as_person(&grace, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let gone = server
        .sign_in("grace@example.com", "reset to this one")
        .await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_session_ends_when_idle_too_long_or_at_sign_out() {
    let server = server().await;
    let admin = server.first_admin().await;
    server.clock.advance(TimeDelta::seconds(23 * 3600));
    assert_eq!(
        server
            .as_person(&admin, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::OK
    );
    server.clock.advance(TimeDelta::seconds(23 * 3600));
    assert_eq!(
        server
            .as_person(&admin, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::OK,
        "use keeps it alive"
    );
    server.clock.advance(TimeDelta::seconds(24 * 3600 + 1));
    assert_eq!(
        server
            .as_person(&admin, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "idle for a day"
    );
    let admin = browser(&server.sign_in("ada@example.com", PASSWORD).await);
    let out = server
        .as_person(&admin, Method::POST, "/api/auth/sign-out", None)
        .await;
    assert_eq!(out.status, StatusCode::OK);
    assert!(out.set_cookie.unwrap().contains("Max-Age=0"));
    assert_eq!(
        server
            .as_person(&admin, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // Seven days at most, however busy.
    let admin = browser(&server.sign_in("ada@example.com", PASSWORD).await);
    for _ in 0..8 {
        server.clock.advance(TimeDelta::seconds(20 * 3600));
        server.as_person(&admin, Method::GET, "/api/me", None).await;
    }
    server.clock.advance(TimeDelta::seconds(20 * 3600));
    assert_eq!(
        server
            .as_person(&admin, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_device_code_signs_the_cli_in_as_the_person_who_approves_it() {
    let server = server().await;
    let metadata = server
        .send(
            Method::GET,
            "/.well-known/oauth-authorization-server",
            &[],
            None,
        )
        .await;
    assert_eq!(metadata.status, StatusCode::OK);
    assert_eq!(
        metadata.body["device_authorization_endpoint"],
        "http://localhost/api/oauth/device/authorize"
    );
    assert_eq!(
        metadata.body["token_endpoint"],
        "http://localhost/api/oauth/token"
    );

    let admin = server.first_admin().await;
    let (member, _) = server.join(&admin, "grace@example.com", "member").await;

    let started = server
        .form(
            "/api/oauth/device/authorize",
            "client_id=struct-cli&device_name=Struct+CLI+on+laptop",
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let user_code = started.body["user_code"].as_str().unwrap().to_owned();
    assert_eq!(user_code.len(), 9, "{user_code}");
    assert_eq!(&user_code[4..5], "-");
    assert_eq!(
        started.body["verification_uri"],
        "https://struct.example.com/device"
    );
    assert_eq!(
        started.body["verification_uri_complete"],
        format!("https://struct.example.com/device?user_code={user_code}")
    );
    assert_eq!(started.body["interval"], 5);
    assert_eq!(started.body["expires_in"], 600);
    let device_code = started.body["device_code"].as_str().unwrap().to_owned();

    let first = server.poll(&device_code).await;
    assert_eq!(first.status, StatusCode::BAD_REQUEST);
    assert_eq!(first.body, json!({"error": "authorization_pending"}));
    let early = server.poll(&device_code).await;
    assert_eq!(early.body, json!({"error": "slow_down"}));
    server.clock.advance(TimeDelta::seconds(10));
    assert_eq!(
        server.poll(&device_code).await.body,
        json!({"error": "authorization_pending"})
    );

    let typed = user_code.to_lowercase().replace('-', " ");
    let verify = json!({"userCode": typed});
    let without_csrf = server
        .send(
            Method::POST,
            "/api/oauth/device/verify",
            &[("cookie", &format!("struct_session={}", member.cookie))],
            Some(verify.clone()),
        )
        .await;
    assert_eq!(without_csrf.status, StatusCode::FORBIDDEN);
    assert_eq!(without_csrf.body["detail"]["code"], "csrf_token_invalid");
    let with_key = server
        .with_key(
            Method::POST,
            "/api/oauth/device/verify",
            Some(verify.clone()),
        )
        .await;
    assert_eq!(with_key.status, StatusCode::UNAUTHORIZED);
    let shown = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/verify",
            Some(verify),
        )
        .await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
    assert_eq!(shown.body["userCode"], user_code);
    assert_eq!(shown.body["deviceName"], "Struct CLI on laptop");
    assert_eq!(shown.body["clientId"], "struct-cli");

    let approved = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": user_code, "approved": true})),
        )
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
    assert_eq!(approved.body["approved"], true);
    let again = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": user_code, "approved": true})),
        )
        .await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert_eq!(again.body["detail"]["code"], "invalid_user_code");

    server.clock.advance(TimeDelta::seconds(10));
    let granted = server.poll(&device_code).await;
    assert_eq!(granted.status, StatusCode::OK, "{}", granted.body);
    let token = granted.body["access_token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("ut-"), "{token}");
    assert_eq!(granted.body["token_type"], "Bearer");
    assert_eq!(granted.body["scope"], "read write");
    assert_eq!(granted.body["expires_in"], 90 * 24 * 3600);
    server.clock.advance(TimeDelta::seconds(10));
    assert_eq!(
        server.poll(&device_code).await.body,
        json!({"error": "invalid_grant"})
    );

    let me = server
        .with_bearer(&token, Method::GET, "/api/me", None)
        .await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert!(
        me.body.to_string().contains("grace@example.com"),
        "{}",
        me.body
    );
    let read = server
        .with_bearer(&token, Method::GET, "/api/monitors/templates", None)
        .await;
    assert_eq!(read.status, StatusCode::OK);
    let invite = server
        .with_bearer(
            &token,
            Method::POST,
            "/api/members/invitations",
            Some(json!({"email": "x@example.com", "role": "member"})),
        )
        .await;
    assert_eq!(invite.status, StatusCode::FORBIDDEN);
    assert_eq!(invite.body["detail"]["code"], "admin_required");

    let as_cookie = server
        .send(
            Method::GET,
            "/api/me",
            &[("cookie", &format!("struct_session={token}"))],
            None,
        )
        .await;
    assert_eq!(as_cookie.status, StatusCode::UNAUTHORIZED);
    let browser_as_bearer = server
        .with_bearer(
            &format!("ut-{}", member.cookie),
            Method::GET,
            "/api/me",
            None,
        )
        .await;
    assert_eq!(browser_as_bearer.status, StatusCode::UNAUTHORIZED);

    let (_, other_code) = server.start_device().await;
    let from_cli = server
        .with_bearer(
            &token,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": other_code, "approved": true})),
        )
        .await;
    assert_eq!(from_cli.status, StatusCode::FORBIDDEN);
    assert_eq!(from_cli.body["detail"]["code"], "browser_session_required");

    let signed_out = server
        .with_bearer(&token, Method::POST, "/api/auth/sign-out", None)
        .await;
    assert_eq!(signed_out.status, StatusCode::OK, "{}", signed_out.body);
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let log = server.people.audit_log();
    for action in ["device_start", "device_approve", "device_login"] {
        assert!(log.iter().any(|e| e.action == action), "{action}: {log:?}");
    }
}

/// A CLI token for `person`, through a device code they approve.
async fn cli_token_for(server: &Server, person: &Browser) -> String {
    let (device_code, user_code) = server.start_device().await;
    let approved = server
        .as_person(
            person,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": user_code, "approved": true})),
        )
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
    let granted = server.poll(&device_code).await;
    assert_eq!(granted.status, StatusCode::OK, "{}", granted.body);
    granted.body["access_token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_cli_session_ends_after_thirty_days_unused_or_ninety_days_after_sign_in() {
    let server = server().await;
    let admin = server.first_admin().await;
    let token = cli_token_for(&server, &admin).await;

    server.clock.advance(TimeDelta::days(29));
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::OK,
        "a browser session would have ended"
    );
    server.clock.advance(TimeDelta::days(29));
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::OK,
        "use keeps it alive"
    );
    server
        .clock
        .advance(TimeDelta::days(30) + TimeDelta::seconds(1));
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "unused for 30 days"
    );

    let admin = browser(&server.sign_in("ada@example.com", PASSWORD).await);
    let token = cli_token_for(&server, &admin).await;
    for _ in 0..4 {
        server.clock.advance(TimeDelta::days(20));
        assert_eq!(
            server
                .with_bearer(&token, Method::GET, "/api/me", None)
                .await
                .status,
            StatusCode::OK
        );
    }
    server
        .clock
        .advance(TimeDelta::days(10) + TimeDelta::seconds(1));
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "90 days at most, however busy"
    );
}

#[tokio::test]
async fn a_denied_expired_or_unknown_device_code_never_signs_the_cli_in() {
    let server = server().await;
    let admin = server.first_admin().await;
    let (member, member_id) = server.join(&admin, "grace@example.com", "member").await;

    let (denied, code) = server.start_device().await;
    let decided = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": code, "approved": false})),
        )
        .await;
    assert_eq!(decided.status, StatusCode::OK, "{}", decided.body);
    assert_eq!(
        server.poll(&denied).await.body,
        json!({"error": "access_denied"})
    );

    let (expired, code) = server.start_device().await;
    server.clock.advance(TimeDelta::seconds(601));
    assert_eq!(
        server.poll(&expired).await.body,
        json!({"error": "expired_token"})
    );
    let late = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/verify",
            Some(json!({"userCode": code})),
        )
        .await;
    assert_eq!(late.status, StatusCode::BAD_REQUEST);
    assert_eq!(late.body["detail"]["code"], "invalid_user_code");
    let not_a_code = server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/verify",
            Some(json!({"userCode": "AEIO-UAEI"})),
        )
        .await;
    assert_eq!(not_a_code.body["detail"]["code"], "invalid_user_code");

    assert_eq!(
        server.poll("no-such-code").await.body,
        json!({"error": "invalid_grant"})
    );
    for (form, error) in [
        ("client_id=someone-else", "invalid_client"),
        ("scope=read", "invalid_request"),
        (
            "client_id=struct-cli&client_id=struct-cli",
            "invalid_request",
        ),
        ("client_id=struct-cli&scope=everything", "invalid_scope"),
    ] {
        let answer = server.form("/api/oauth/device/authorize", form).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{form}");
        assert_eq!(answer.body, json!({"error": error}), "{form}");
    }
    for (form, error) in [
        ("grant_type=password&client_id=struct-cli", "unsupported_grant_type"),
        (
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=x&device_code=a",
            "invalid_client",
        ),
        (
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&client_id=struct-cli",
            "invalid_request",
        ),
    ] {
        let answer = server.form("/api/oauth/token", form).await;
        assert_eq!(answer.body, json!({"error": error}), "{form}");
    }

    // An approval whose person is removed before the CLI polls signs nobody in, and a CLI session
    // ends when its person's password changes or they are removed.
    let (orphan, code) = server.start_device().await;
    server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": code, "approved": true})),
        )
        .await;
    let (granted, code) = server.start_device().await;
    server
        .as_person(
            &member,
            Method::POST,
            "/api/oauth/device/approve",
            Some(json!({"userCode": code, "approved": true})),
        )
        .await;
    let token = server.poll(&granted).await.body["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let changed = server
        .as_person(
            &member,
            Method::POST,
            "/api/auth/password",
            Some(json!({"currentPassword": PASSWORD, "newPassword": "another long password"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(
        server
            .with_bearer(&token, Method::GET, "/api/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let removed = server
        .as_person(
            &admin,
            Method::DELETE,
            &format!("/api/members/{member_id}"),
            None,
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_eq!(
        server.poll(&orphan).await.body,
        json!({"error": "invalid_grant"})
    );
}

#[tokio::test]
async fn at_most_a_hundred_device_codes_wait_at_once() {
    let server = server().await;
    for _ in 0..100 {
        server.start_device().await;
    }
    let refused = server
        .form("/api/oauth/device/authorize", "client_id=struct-cli")
        .await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.body, json!({"error": "slow_down"}));
    server.clock.advance(TimeDelta::seconds(601));
    server.start_device().await;
}
