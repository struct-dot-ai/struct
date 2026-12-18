//! Explore's saved queries through the router, as the web app calls them: people signed in with a
//! session save, list, change and delete them; keys never reach them; every refusal has its code;
//! and a malformed request's 422 never repeats what was sent.

use std::sync::Arc;

use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::accounts::{AccountNames, AccountStore, Accounts, AccountsConfig, MemoryAccounts};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::saved_queries::{SavedQueries, SavedQueriesConfig};
use struct_api::store::saved_queries::MemorySavedQueries;
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, AccountSignIn, ApiConfig, App, AppParts, Limits};

const PASSWORD: &str = "correct horse battery";
const PATH: &str = "/api/explore/saved-queries";
const LOGS: &str = r#"{"version":"struct-condition/1","kind":"query","range":{"last":"4h"},"result":"raw","queries":[{"name":"logs","signal":"logs","filter":"severity_number >= 17","select":["timestamp","body"],"limit":100}]}"#;

struct Server {
    router: Router,
    admin_key: String,
    people: Arc<MemoryAccounts>,
    rows: MemorySavedQueries,
}

struct Answer {
    status: StatusCode,
    body: Value,
    text: String,
    cache_control: Option<String>,
}

#[derive(Clone)]
struct Browser {
    cookie: String,
    csrf: String,
}

async fn server(limit: u64) -> Server {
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
    let rows = MemorySavedQueries::new();
    let app = App::new(AppParts {
        store: keys,
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_telemetry(Telemetry::new(Arc::new(MemoryTelemetry::default())))
    .with_saved_queries(
        SavedQueries::new(
            Arc::new(rows.clone()),
            SavedQueriesConfig {
                limit,
                ..SavedQueriesConfig::default()
            },
        )
        .with_names(Arc::new(AccountNames::new(people.clone()))),
    )
    .with_accounts(Accounts::new(people.clone(), AccountsConfig::default()));
    Server {
        router: router(AccountSignIn::new(app), Limits::default()),
        admin_key,
        people,
        rows,
    }
}

impl Server {
    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<String>,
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
                Body::from(body)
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
        let cache_control = response
            .headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap().to_owned());
        let set_cookie = response
            .headers()
            .get("set-cookie")
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let mut body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let (Some(cookie), Value::Object(map)) = (set_cookie, &mut body) {
            map.insert("_cookie".into(), Value::String(cookie));
        }
        Answer {
            status,
            body,
            text,
            cache_control,
        }
    }

    async fn as_person(
        &self,
        who: &Browser,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Answer {
        let cookie = format!("struct_session={}", who.cookie);
        self.send(
            method,
            path,
            &[("cookie", &cookie), ("x-struct-csrf", &who.csrf)],
            body,
        )
        .await
    }

    async fn with_key(&self, method: Method, path: &str, body: Option<String>) -> Answer {
        let bearer = format!("Bearer {}", self.admin_key);
        self.send(method, path, &[("authorization", &bearer)], body)
            .await
    }

    /// The first admin, Ada, and a member, Grace, each signed in.
    async fn people(&self) -> (Browser, Browser, String) {
        let setup = self
            .with_key(
                Method::POST,
                "/api/auth/setup",
                Some(
                    json!({"email": "ada@example.com", "name": "Ada", "password": PASSWORD})
                        .to_string(),
                ),
            )
            .await;
        assert_eq!(setup.status, StatusCode::CREATED, "{}", setup.text);
        let ada = browser(&setup);
        let invited = self
            .as_person(
                &ada,
                Method::POST,
                "/api/members/invitations",
                Some(json!({"email": "grace@example.com", "role": "member"}).to_string()),
            )
            .await;
        assert_eq!(invited.status, StatusCode::CREATED, "{}", invited.text);
        let joined = self
            .send(
                Method::POST,
                "/api/auth/links/accept",
                &[],
                Some(
                    json!({"token": invited.body["token"], "name": "Grace", "password": PASSWORD})
                        .to_string(),
                ),
            )
            .await;
        assert_eq!(joined.status, StatusCode::OK, "{}", joined.text);
        let id = joined.body["user"]["userId"].as_str().unwrap().to_owned();
        (ada, browser(&joined), id)
    }

    async fn save(&self, who: &Browser, name: &str, visibility: &str) -> Answer {
        let body = format!(
            r#"{{"name":"{name}","signal":"logs","visibility":"{visibility}","document":{LOGS}}}"#
        );
        self.as_person(who, Method::POST, PATH, Some(body)).await
    }
}

fn browser(answer: &Answer) -> Browser {
    let cookie = answer.body["_cookie"].as_str().expect("a session cookie");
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

fn one(path: &str) -> String {
    format!("{PATH}/{path}")
}

#[tokio::test]
async fn people_save_list_change_and_delete_by_the_rules() {
    let server = server(1_000).await;
    let (ada, grace, grace_id) = server.people().await;

    let saved = server.save(&grace, "  Checkout errors  ", "private").await;
    assert_eq!(saved.status, StatusCode::CREATED, "{}", saved.text);
    assert_eq!(saved.body["name"], "Checkout errors");
    assert_eq!(saved.body["ownerName"], "Grace");
    assert_eq!(
        (saved.body["mine"].clone(), saved.body["canDelete"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(saved.body["createdAt"], "2026-12-17T00:00:00Z");
    // The document comes back as kept: without its range, in its writer's key order.
    assert!(
        saved.text.contains(
            r#""document":{"version":"struct-condition/1","kind":"query","result":"raw","queries":"#
        ),
        "{}",
        saved.text
    );
    let at = |key: &str| saved.text.find(&format!("\"{key}\":")).unwrap();
    assert!(at("id") < at("name") && at("name") < at("signal") && at("signal") < at("document"));
    let private_id = saved.body["id"].as_str().unwrap().to_owned();
    let team = server.save(&grace, "Ledger failures", "team").await;
    let team_id = team.body["id"].as_str().unwrap().to_owned();

    let listed = server
        .as_person(&ada, Method::GET, &format!("{PATH}?signal=logs"), None)
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.cache_control.as_deref(), Some("private, no-store"));
    let queries = listed.body["queries"].as_array().unwrap();
    assert_eq!(queries.len(), 1, "{}", listed.text);
    assert_eq!(queries[0]["name"], "Ledger failures");
    assert_eq!(queries[0]["ownerName"], "Grace");
    assert_eq!(
        (queries[0]["mine"].clone(), queries[0]["canDelete"].clone()),
        (json!(false), json!(true))
    );
    let theirs = server
        .as_person(&grace, Method::GET, &format!("{PATH}?signal=logs"), None)
        .await;
    let names: Vec<&str> = theirs.body["queries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Checkout errors", "Ledger failures"]);
    let traces = server
        .as_person(&grace, Method::GET, &format!("{PATH}?signal=traces"), None)
        .await;
    assert_eq!(traces.body, json!({"queries": []}));

    // An admin can't change someone else's query, and can't see a private one at all.
    let rename = Some(json!({"name": "Mine now"}).to_string());
    let forbidden = server
        .as_person(&ada, Method::PATCH, &one(&team_id), rename.clone())
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert_eq!(forbidden.body["detail"]["code"], "saved_query_forbidden");
    for (method, body) in [(Method::PATCH, rename.clone()), (Method::DELETE, None)] {
        let hidden = server
            .as_person(&ada, method, &one(&private_id), body)
            .await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND);
        assert_eq!(
            hidden.body,
            json!({"detail": {"code": "saved_query_not_found", "message": "Saved query not found"}})
        );
    }

    // The owner changes it; an admin deletes a team query; the owner deletes their own.
    let changed = server
        .as_person(
            &grace,
            Method::PATCH,
            &one(&private_id),
            Some(json!({"name": "Retries", "visibility": "team"}).to_string()),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.text);
    assert_eq!(
        (
            changed.body["name"].clone(),
            changed.body["visibility"].clone()
        ),
        (json!("Retries"), json!("team"))
    );
    let deleted = server
        .as_person(&ada, Method::DELETE, &one(&team_id), None)
        .await;
    assert_eq!(
        (deleted.status, deleted.text.as_str()),
        (StatusCode::NO_CONTENT, "")
    );
    let member_delete = server
        .as_person(&grace, Method::DELETE, &one(&private_id), None)
        .await;
    assert_eq!(member_delete.status, StatusCode::NO_CONTENT);
    assert!(server.rows.all().is_empty());

    // Someone removed since is shown without a name.
    server.save(&grace, "Left behind", "team").await;
    server.people.remove_user(&grace_id).await.unwrap();
    let listed = server
        .as_person(&ada, Method::GET, &format!("{PATH}?signal=logs"), None)
        .await;
    assert_eq!(listed.body["queries"][0]["ownerName"], "A person");
}

#[tokio::test]
async fn keys_never_reach_them_and_a_cookie_write_needs_its_csrf_token() {
    let server = server(1_000).await;
    let (_, grace, _) = server.people().await;
    let body = Some(format!(
        r#"{{"name":"x","signal":"logs","document":{LOGS}}}"#
    ));
    for (method, path, body) in [
        (Method::GET, format!("{PATH}?signal=logs"), None),
        (Method::POST, PATH.to_owned(), body.clone()),
        (
            Method::PATCH,
            one("abc"),
            Some(json!({"name": "y"}).to_string()),
        ),
        (Method::DELETE, one("abc"), None),
    ] {
        let answer = server.with_key(method.clone(), &path, body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let anonymous = server.send(method.clone(), &path, &[], body).await;
        assert_eq!(
            anonymous.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
    let cookie = format!("struct_session={}", grace.cookie);
    let without = server
        .send(Method::POST, PATH, &[("cookie", &cookie)], body)
        .await;
    assert_eq!(without.status, StatusCode::FORBIDDEN);
    assert_eq!(without.body["detail"]["code"], "csrf_token_invalid");
    assert!(server.rows.all().is_empty());
}

#[tokio::test]
async fn a_malformed_request_is_refused_without_repeating_it() {
    let server = server(1_000).await;
    let (_, grace, _) = server.people().await;
    let problem = |answer: &Answer| -> Vec<(String, Value, String)> {
        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            answer.text
        );
        answer.body["detail"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", answer.text))
            .iter()
            .map(|p| {
                assert!(p.get("input").is_none() && p.get("ctx").is_none(), "{p}");
                (
                    p["type"].as_str().unwrap().to_owned(),
                    p["loc"].clone(),
                    p["msg"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let list = server.as_person(&grace, Method::GET, PATH, None).await;
    assert_eq!(
        problem(&list),
        [(
            "missing".into(),
            json!(["query", "signal"]),
            "Field required".into()
        )]
    );
    let list = server
        .as_person(&grace, Method::GET, &format!("{PATH}?signal=spans"), None)
        .await;
    assert_eq!(
        problem(&list)[0].2,
        "Input should be 'logs', 'traces' or 'metrics'"
    );

    let secret = "sk-pasted-by-mistake";
    for (name, msg) in [
        (json!("   "), "Value error, Name the query."),
        (
            json!(format!("a\n{secret}")),
            "Value error, A name can't contain control characters.",
        ),
        (
            json!("n".repeat(121)),
            "Value error, A name has at most 120 characters.",
        ),
        (json!(7), "Input should be a valid string"),
    ] {
        let body =
            json!({"name": name, "signal": "logs", "document": {"kind": "query"}}).to_string();
        let answer = server
            .as_person(&grace, Method::POST, PATH, Some(body))
            .await;
        assert_eq!(
            problem(&answer),
            [(
                if name.is_string() {
                    "value_error"
                } else {
                    "string_type"
                }
                .into(),
                json!(["body", "name"]),
                msg.into()
            )]
        );
        assert!(!answer.text.contains(secret));
    }
    let missing = server
        .as_person(&grace, Method::POST, PATH, Some("{}".into()))
        .await;
    let locs: Vec<Value> = problem(&missing)
        .into_iter()
        .map(|(_, loc, _)| loc)
        .collect();
    assert_eq!(
        locs,
        [
            json!(["body", "name"]),
            json!(["body", "signal"]),
            json!(["body", "document"])
        ]
    );
    let big = json!({"name": "Big", "signal": "logs", "document": {"kind": "query", "pad": "x".repeat(65_536)}}).to_string();
    let answer = server
        .as_person(&grace, Method::POST, PATH, Some(big))
        .await;
    assert_eq!(
        problem(&answer)[0].2,
        "Value error, the query document is over 65,536 characters"
    );
    let list_document = json!({"name": "List", "signal": "logs", "document": [1]}).to_string();
    assert_eq!(
        problem(
            &server
                .as_person(&grace, Method::POST, PATH, Some(list_document))
                .await
        )[0]
        .0,
        "dict_type"
    );

    let nothing = server
        .as_person(
            &grace,
            Method::PATCH,
            &one("abc"),
            Some(json!({"name": null}).to_string()),
        )
        .await;
    assert_eq!(
        problem(&nothing),
        [(
            "value_error".into(),
            json!(["body"]),
            "Value error, Change the name, signal, visibility or document.".into()
        )]
    );
    let long_id = server
        .as_person(
            &grace,
            Method::PATCH,
            &one(&"a".repeat(37)),
            Some(json!({"name": "x"}).to_string()),
        )
        .await;
    assert_eq!(problem(&long_id)[0].1, json!(["path", "query_id"]));
    assert!(server.rows.all().is_empty());
}

#[tokio::test]
async fn a_document_a_run_would_refuse_or_a_full_installation_is_refused_with_its_code() {
    let server = server(1).await;
    let (_, grace, _) = server.people().await;
    let monitor = LOGS.replace(r#""kind":"query""#, r#""kind":"monitor""#);
    for (signal, document, reason) in [
        (
            "logs",
            monitor.as_str(),
            r#"The query can't run: kind: save a query document (kind "query")."#,
        ),
        (
            "metrics",
            LOGS,
            r#"This query opens on Explore's logs tab, so its signal is "logs", not "metrics"."#,
        ),
    ] {
        let body = format!(r#"{{"name":"x","signal":"{signal}","document":{document}}}"#);
        let answer = server
            .as_person(&grace, Method::POST, PATH, Some(body))
            .await;
        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            answer.body,
            json!({"detail": {"code": "invalid_saved_query", "message": reason}})
        );
    }
    assert_eq!(
        server.save(&grace, "First", "private").await.status,
        StatusCode::CREATED
    );
    let full = server.save(&grace, "Second", "private").await;
    assert_eq!(full.status, StatusCode::CONFLICT);
    assert_eq!(
        full.body,
        json!({"detail": {"code": "saved_queries_full", "message": "An installation can keep 1 saved queries. Delete one first."}})
    );
    assert_eq!(server.rows.all().len(), 1);
}
