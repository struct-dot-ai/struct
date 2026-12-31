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
fn a_recorded_422_still_reports_a_repeated_secret_and_every_other_difference() {
    let problem = |secret: &str| {
        json!({"detail": [{"type": "missing", "loc": ["body", "name"],
        "msg": "Field required", "input": {"config": {"hmacSecret": secret}}}]})
    };
    let case = |source: &str, status: u16| -> Case {
        serde_json::from_value(
            json!({"name": "refuses", "route": "POST /api/x", "source": source,
            "credential": "none", "request": {"method": "POST", "path": "/api/x"},
            "response": {"status": status, "headers": {"content-type": "application/json"},
            "json": problem("s3cret")}}),
        )
        .unwrap()
    };
    let answer = |status: u16, content_type: &'static str, body: Value| {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static(content_type));
        Answer {
            status,
            headers,
            body: body.to_string().into_bytes(),
        }
    };
    let masked = problem(struct_api::validation::MASK);
    let conforming = answer(422, "application/json", masked.clone());
    assert_eq!(
        compare(&case("recorded", 422), &conforming),
        Vec::<String>::new()
    );
    let mut reworded = masked.clone();
    reworded["detail"][0]["msg"] = json!("Field is required");
    for (name, case, answer) in [
        (
            "an answer that repeats the secret",
            case("recorded", 422),
            answer(422, "application/json", problem("s3cret")),
        ),
        (
            "another message",
            case("recorded", 422),
            answer(422, "application/json", reworded),
        ),
        (
            "another status",
            case("recorded", 422),
            answer(400, "application/json", masked.clone()),
        ),
        (
            "another content type",
            case("recorded", 422),
            answer(422, "text/plain", masked.clone()),
        ),
        (
            "a recorded 400",
            case("recorded", 400),
            answer(400, "application/json", masked.clone()),
        ),
        ("a written 422", case("written", 422), conforming.clone()),
    ] {
        assert_eq!(compare(&case, &answer).len(), 1, "{name}");
    }
}

#[test]
fn a_recorded_422_keeps_the_placeholder_of_a_matched_secret() {
    let mask = struct_api::validation::MASK;
    let body = |name: &str, secret: Value, token: Value, other: &str| {
        json!({"detail": [{"type": "missing", "loc": ["body", "sourceType"],
        "msg": "Field required", "input": {"name": name, "deliveryConfigs": [
            {"config": {"hmacSecret": secret, "headers": {"X-Token": token, "X-Other": other}}},
        ]}}]})
    };
    let config = "/detail/0/input/deliveryConfigs/0/config";
    let secret = format!("{config}/hmacSecret");
    let token = format!("{config}/headers/X-Token");
    let every_secret = "/detail/*/input/deliveryConfigs/*/config/hmacSecret".to_owned();
    let case = |source: &str, secret_at: &str, form: &str, expected: Value| -> Case {
        serde_json::from_value(
            json!({"name": "refuses", "route": "POST /api/x", "source": source,
            "credential": "none", "request": {"method": "POST", "path": "/api/x"},
            "response": {"status": 422, "json": expected},
            "matchers": {"/detail/0/input/name": "string", secret_at: form, &token: "string"}}),
        )
        .unwrap()
    };
    let placeholders = |form: &str, other: &str| {
        body(
            "<string>",
            json!(format!("<{form}>")),
            json!("<string>"),
            other,
        )
    };
    let answer = |body: Value| Answer {
        status: 422,
        headers: HeaderMap::new(),
        body: body.to_string().into_bytes(),
    };
    let masked = answer(body("checkout", json!(mask), json!(mask), mask));

    // The matched secret, the matched header and the matched name each keep their placeholder; the
    // header no matcher names is still compared masked.
    for at in [&secret, &every_secret] {
        let recorded = case(
            "recorded",
            at,
            "string",
            placeholders("string", "tok-other"),
        );
        assert_eq!(compare(&recorded, &masked), Vec::<String>::new(), "{at}");
        // A matched secret's form is still checked.
        let number = answer(body("checkout", json!(7), json!(mask), mask));
        let problems = compare(&recorded, &number);
        assert!(problems[0].ends_with("7 is not a string"), "{problems:?}");
        let another_form = case("recorded", at, "uuid", placeholders("uuid", "tok-other"));
        let problems = compare(&another_form, &masked);
        assert!(problems[0].ends_with("is not a uuid"), "{problems:?}");
        // A secret no matcher names is still reported when the answer repeats it.
        let leak = answer(body("checkout", json!(mask), json!(mask), "tok-other"));
        let problems = compare(&recorded, &leak);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("X-Other: expected"), "{problems:?}");
        // A written case is compared as written, matched places aside.
        let written = case("written", at, "string", placeholders("string", mask));
        assert_eq!(compare(&written, &masked), Vec::<String>::new());
        let written = case("written", at, "string", placeholders("string", "tok-other"));
        assert_eq!(compare(&written, &masked).len(), 1);
    }
}

#[test]
fn the_scheduled_checks_crates_are_reached_through_this_one() {
    let _ = struct_api::struct_scrape::scrape::CLAIM_GAP;
    let _: Option<struct_api::struct_notify::Network> = None;
}
