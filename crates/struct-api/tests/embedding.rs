//! What a server embedding this crate uses beside the router: a configuration poll answered without
//! a store, the comparison of a recorded 422 with this server's, and the crates its scheduled
//! checks run with.

use http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::conformance::{compare, Answer, Case};
use struct_api::routes::disabled_runtime_poll;

#[tokio::test]
async fn a_disabled_poll_checks_the_pair_and_answers_a_disabled_descriptor() {
    let now = "2026-12-03T00:00:00Z".parse().unwrap();
    let poll =
        |query| disabled_runtime_poll("scope_a", Some(query), &HeaderMap::new(), "Held here.", now);
    let refused = poll("service=checkout");
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = poll("service=checkout&environment=test");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert!(response.headers().get("etag").is_none());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let descriptor: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(descriptor["kind"], "disabled");
    assert_eq!(descriptor["scope"]["scopeId"], "scope_a");
    assert_eq!(descriptor["reason"]["code"], "client_not_approved");
    assert_eq!(descriptor["reason"]["message"], "Held here.");
    assert!(descriptor.get("result").is_none());
}

#[test]
fn a_recorded_422_is_compared_with_its_secrets_masked() {
    let problem = |secret: &str| {
        json!({"detail": [{"type": "missing", "loc": ["body", "name"],
        "msg": "Field required", "input": {"config": {"hmacSecret": secret}}}]})
    };
    let case = |source: &str| -> Case {
        serde_json::from_value(
            json!({"name": "refuses", "route": "POST /api/x", "source": source,
            "credential": "none", "request": {"method": "POST", "path": "/api/x"},
            "response": {"status": 422, "json": problem("s3cret")}}),
        )
        .unwrap()
    };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    let answer = Answer {
        status: 422,
        headers,
        body: problem(struct_api::validation::MASK)
            .to_string()
            .into_bytes(),
    };
    assert_eq!(compare(&case("recorded"), &answer), Vec::<String>::new());
    assert_eq!(compare(&case("written"), &answer).len(), 1);
}

#[test]
fn the_scheduled_checks_crates_are_reached_through_this_one() {
    let _ = struct_api::struct_scrape::scrape::CLAIM_GAP;
    let _: Option<struct_api::struct_notify::Network> = None;
}
