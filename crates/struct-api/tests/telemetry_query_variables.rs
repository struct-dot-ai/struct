//! Dashboard variables beside `document`: check bindings, which requests reach the reader
//! and which inputs must stay out of validation errors.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_api::conformance::{answer_reading, Case};
use struct_api::store::telemetry::{
    Arrival, QueryReadError, ReadError, Telemetry, TelemetryReader,
};
use struct_ql::{ReadRequest, Row};

/// A ClickHouse that answers every read with no rows, but a name lookup, which fails as the hosted
/// tests' stand-in fails it (its names go unchecked and the document runs). It keeps each read
/// asked for, with its parameters.
#[derive(Default)]
struct Quiet {
    asked: Mutex<Vec<String>>,
}

impl Quiet {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl TelemetryReader for Quiet {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.asked
            .lock()
            .unwrap()
            .push(format!("{} {:?}", request.sql, request.parameters));
        if request.sql.contains("AS found") {
            return Err(QueryReadError::server(
                Some(60),
                "Code: 60. DB::Exception: Unknown table expression identifier. (UNKNOWN_TABLE)",
            ));
        }
        Ok(Vec::new())
    }

    async fn query_bound(
        &self,
        _read: &struct_api::store::telemetry::Read,
    ) -> Result<Vec<Row>, QueryReadError> {
        unreachable!("a query run sends no bound statement")
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("default"));
        &SCOPE
    }
}

/// What the route answered, and every read it sent.
struct Answered {
    status: u16,
    json: Value,
    text: String,
    asked: Vec<String>,
}

/// The hosted tests' `_DOCUMENT`.
fn document() -> Value {
    json!({"kind": "query", "range": {"last": "1h"}, "result": "scalar",
           "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}]})
}

/// `_filtered_document(text)`.
fn filtered(text: &str) -> Value {
    let mut document = document();
    document["queries"][0]["filter"] = json!(text);
    document
}

/// `_SELECTION`.
fn selection() -> Value {
    json!({"name": "v", "field": "service.name", "value": "cart"})
}

fn with(selection: Value, changes: Value) -> Value {
    let mut selection = selection;
    for (key, value) in changes.as_object().unwrap() {
        selection[key] = value.clone();
    }
    selection
}

/// `POST /api/telemetry/query` with `body`, sent as text, as an administrator, over [`Quiet`].
async fn post(body: &Value) -> Answered {
    let case: Case = serde_json::from_value(json!({
        "name": "a request with dashboard variables",
        "route": "POST /api/telemetry/query",
        "source": "written",
        "now": "2026-12-03T14:00:00Z",
        "credential": "admin",
        "request": {"method": "POST", "path": "/api/telemetry/query",
                    "headers": {"content-type": "application/json"}, "body": body.to_string()},
        "response": {"status": 200}
    }))
    .unwrap();
    let reader = Arc::new(Quiet::default());
    let answer = answer_reading(&case, Telemetry::new(reader.clone()))
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&answer.body).into_owned();
    Answered {
        status: answer.status,
        json: answer.json().unwrap_or(Value::Null),
        text,
        asked: reader.asked(),
    }
}

/// The filter of the first query that ran, as the answer's `boundDocument` says it.
fn bound_filter(answered: &Answered) -> Option<&str> {
    answered.json["boundDocument"]["queries"][0]["filter"].as_str()
}

#[tokio::test]
async fn dashboard_query_selections_reach_the_runner_as_typed_literals() {
    // The hosted test's parameters, each with the filter the hosted binder writes.
    for (text, field, multi, value, expected) in [
        (
            "service.name = $v",
            "service.name",
            false,
            json!("checkout"),
            "service.name = 'checkout'",
        ),
        (
            "duration = $v",
            "duration",
            false,
            json!(12.5),
            "duration = 12.5",
        ),
        (
            "service.name IN $v",
            "service.name",
            true,
            json!(["cart"]),
            "service.name IN ('cart')",
        ),
        (
            "service.name IN $v",
            "service.name",
            true,
            json!(["cart", "checkout"]),
            "service.name IN ('cart', 'checkout')",
        ),
        (
            "service.name IN $v",
            "service.name",
            true,
            json!(["all"]),
            "service.name IN ('all')",
        ),
        (
            "hasAny(attributes.tags, $v)",
            "attributes.tags",
            true,
            json!(["a", "b"]),
            "hasAny(attributes.tags, ['a', 'b'])",
        ),
        (
            "hasAll(attributes.tags, $v)",
            "attributes.tags",
            true,
            json!(["a", "b"]),
            "hasAll(attributes.tags, ['a', 'b'])",
        ),
        (
            "attributes.flag = $v",
            "attributes.flag",
            false,
            json!(true),
            "attributes.flag = true",
        ),
        (
            "attributes.flag = $v",
            "attributes.flag",
            false,
            json!(false),
            "attributes.flag = false",
        ),
        (
            "attributes.flag = $v",
            "attributes.flag",
            false,
            json!("false"),
            "attributes.flag = 'false'",
        ),
        (
            "attributes.flag IN $v",
            "attributes.flag",
            true,
            json!([true, false, "false"]),
            "attributes.flag IN (true, false, 'false')",
        ),
    ] {
        let answered = post(&json!({
            "document": filtered(text),
            "variables": [{"name": "v", "field": field, "multi": multi, "value": value}],
        }))
        .await;
        assert_eq!(answered.status, 200, "{text}: {}", answered.text);
        assert_eq!(answered.json["ok"], true, "{text}: {}", answered.text);
        assert_eq!(bound_filter(&answered), Some(expected), "{text}");
    }
}

#[tokio::test]
async fn all_drops_only_its_parsed_predicate() {
    // The hosted test's parameters, each with the filter the hosted binder writes (none: the
    // filter is left out).
    for (text, expected) in [
        ("service.name IN $v", None),
        (
            "(service.name IN $v OR service.name = 'cart') AND duration > 0",
            Some("(service.name = 'cart') AND duration > 0"),
        ),
        (
            "(service.name IN $v AND service.name IN $v) OR duration > 0",
            Some("duration > 0"),
        ),
        (
            "service.name IN $v AND duration = $limit",
            Some("duration = 1"),
        ),
        (
            "service.name = 'a' service.name IN $v duration > 0 OR service.name = 'b'",
            Some("service.name = 'a' AND duration > 0 OR service.name = 'b'"),
        ),
        (
            "NOT (service.name IN $v OR duration > 0) OR service.name = 'a'",
            Some("NOT (duration > 0) OR service.name = 'a'"),
        ),
        ("NOT (service.name IN $v)", None),
        (
            "NOT (service.name IN $v) AND duration > 0",
            Some("duration > 0"),
        ),
        (
            "NOT (NOT (service.name IN $v) OR duration > 0)",
            Some("NOT (duration > 0)"),
        ),
        ("hasAny(attributes.tags, $v)", None),
        ("hasAll(attributes.tags, $v)", None),
        (
            "hasAny(attributes.tags, $v) AND duration > 0",
            Some("duration > 0"),
        ),
        (
            "hasAll(attributes.tags, $v) AND duration > 0",
            Some("duration > 0"),
        ),
    ] {
        let field = if text.starts_with("hasAny(") || text.starts_with("hasAll(") {
            "attributes.tags"
        } else {
            "service.name"
        };
        let answered = post(&json!({
            "document": filtered(text),
            "variables": [
                {"name": "v", "field": field, "multi": true, "value": "all"},
                {"name": "limit", "field": "duration", "value": 1},
            ],
        }))
        .await;
        assert_eq!(answered.status, 200, "{text}: {}", answered.text);
        assert_eq!(answered.json["ok"], true, "{text}: {}", answered.text);
        assert_eq!(bound_filter(&answered), expected, "{text}");
        if expected.is_none() {
            let query = answered.json["boundDocument"]["queries"][0]
                .as_object()
                .unwrap();
            assert!(!query.contains_key("filter"), "{text}: {query:?}");
        }
    }
}

#[tokio::test]
async fn query_literal_punctuation_and_legacy_dollar_text_keep_their_meaning() {
    let document = filtered("service.name = $v AND duration > 0");
    // Without `variables`, `$v` is the text it always was, and the document runs as sent.
    let legacy = post(&json!({ "document": document })).await;
    assert_eq!(legacy.status, 200, "{}", legacy.text);
    assert_eq!(legacy.json["boundDocument"], document);
    assert!(
        legacy.asked.iter().any(|read| read.contains("\"$v\"")),
        "the literal `$v` is compared: {:?}",
        legacy.asked
    );
    let label = "L'avenir \"OR (demo)\" \\ $next\nline";
    let bound = post(&json!({
        "document": document,
        "variables": [{"name": "v", "field": "service.name", "value": label}],
    }))
    .await;
    assert_eq!(bound.status, 200, "{}", bound.text);
    assert_eq!(bound.json["ok"], true, "{}", bound.text);
    assert_eq!(
        bound_filter(&bound),
        Some("service.name = 'L\\'avenir \"OR (demo)\" \\\\ $next\nline' AND duration > 0")
    );
    let sent = format!("{label:?}");
    assert!(
        bound.asked.iter().any(|read| read.contains(&sent)),
        "the label is compared whole: {:?}",
        bound.asked
    );
}

#[tokio::test]
async fn query_binding_rejects_invalid_or_oversized_inputs_without_running() {
    let all_tags = json!({"name": "v", "field": "attributes.tags", "multi": true, "value": "all"});
    let many: Vec<Value> = (0..21)
        .map(|i| with(selection(), json!({"name": format!("v{i}")})))
        .collect();
    for (text, variables, problem) in [
        (
            "service.name = $v".to_owned(),
            json!([]),
            "undefined variable '$v'",
        ),
        (
            format!("service.name = ${}", "long".repeat(1000)),
            json!([]),
            "undefined variable",
        ),
        (
            "service.name = $v".to_owned(),
            json!([selection(), selection()]),
            "Duplicate variable name",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"name": "not-a-name"}))]),
            "string_pattern_mismatch",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"field": "resource."}))]),
            "cannot read the picker field",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"multi": "true"}))]),
            "bool_type",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"value": ["cart"]}))]),
            "single-select",
        ),
        (
            "service.name IN $v".to_owned(),
            json!([selection()]),
            "uses single-select variable",
        ),
        (
            "service.name IN $v".to_owned(),
            json!([with(selection(), json!({"multi": true}))]),
            "Use a list",
        ),
        (
            "service.name IN $v".to_owned(),
            json!([with(selection(), json!({"multi": true, "value": []}))]),
            "at least one selected value",
        ),
        (
            "service.name != $v".to_owned(),
            json!([with(selection(), json!({"value": "all"}))]),
            "unsupported position",
        ),
        (
            "hasAny('tags', $v)".to_owned(),
            json!([all_tags]),
            "first argument must be a field",
        ),
        (
            "hasAll(['tags'], $v)".to_owned(),
            json!([all_tags]),
            "first argument must be a field",
        ),
        (
            "(service.name = $v OR service.name = $missing)".to_owned(),
            json!([with(selection(), json!({"value": "all"}))]),
            "undefined variable '$missing'",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"value": "'".repeat(6_000)}))]),
            "limit after expanding",
        ),
        (
            "service.name = $v".to_owned(),
            json!([with(selection(), json!({"value": "z".repeat(65_536)}))]),
            "query request is over",
        ),
        ("service.name = $v".to_owned(), json!(many), "too_long"),
    ] {
        let answered = post(&json!({"document": filtered(&text), "variables": variables})).await;
        assert_eq!(answered.status, 422, "{problem}: {}", answered.text);
        assert!(
            answered.json["detail"].to_string().contains(problem),
            "{problem}: {}",
            answered.text
        );
        assert!(answered.text.len() < 1_000, "{problem}: {}", answered.text);
        assert!(answered.asked.is_empty(), "{problem}: {:?}", answered.asked);
    }
}

#[tokio::test]
async fn malformed_filter_does_not_reach_the_query_runner() {
    let document = filtered("service.name = $v )");
    let legacy = post(&json!({ "document": document })).await;
    assert_eq!(legacy.status, 200, "{}", legacy.text);
    assert_eq!(legacy.json["ok"], false, "{}", legacy.text);
    let opt_in = post(&json!({
        "document": document,
        "variables": [with(selection(), json!({"value": "chosen-literal-fixture"}))],
    }))
    .await;
    assert_eq!(opt_in.status, 422, "{}", opt_in.text);
    assert!(opt_in.text.contains("Fix its syntax"), "{}", opt_in.text);
    assert!(opt_in.text.len() < 1_000 && !opt_in.text.contains("chosen-literal-fixture"));
    assert!(legacy.asked.is_empty(), "{:?}", legacy.asked);
    assert!(opt_in.asked.is_empty(), "{:?}", opt_in.asked);
}

/// A lone surrogate never reaches the binder. The hosted route answers it 422
/// `query_invalid_unicode`; this server's first read of a body refuses it 422 `json_invalid`.
#[tokio::test]
async fn bad_unicode_in_opt_in_query_does_not_escape_validation() {
    let body = json!({"document": filtered("service.name = $v"), "variables": [selection()]})
        .to_string()
        .replace("\"cart\"", "\"\\ud800\"");
    let case: Case = serde_json::from_value(json!({
        "name": "a lone surrogate in a selection",
        "route": "POST /api/telemetry/query",
        "source": "written",
        "now": "2026-12-03T14:00:00Z",
        "credential": "admin",
        "request": {"method": "POST", "path": "/api/telemetry/query",
                    "headers": {"content-type": "application/json"}, "body": body},
        "response": {"status": 422}
    }))
    .unwrap();
    let reader = Arc::new(Quiet::default());
    let answer = answer_reading(&case, Telemetry::new(reader.clone()))
        .await
        .unwrap();
    assert_eq!(answer.status, 422);
    assert_eq!(answer.json().unwrap()["detail"][0]["type"], "json_invalid");
    assert!(reader.asked().is_empty());
}

#[tokio::test]
async fn query_document_expansion_is_bounded_across_all_subqueries() {
    let queries: Vec<Value> = (0..6)
        .map(|i| {
            json!({"name": format!("Q{i}"), "signal": "traces", "aggregation": "count()",
                   "filter": "service.name = $v", "having": format!("{}value > 0", " ".repeat(1100))})
        })
        .collect();
    let mut document = document();
    document["output"] = json!("Q0");
    document["queries"] = json!(queries);
    let answered = post(&json!({
        "document": document,
        "variables": [with(selection(), json!({"value": "x".repeat(9900)}))],
    }))
    .await;
    assert_eq!(answered.status, 422, "{}", answered.text);
    assert!(
        answered.text.contains("expanded query document is over"),
        "{}",
        answered.text
    );
    assert!(answered.asked.is_empty(), "{:?}", answered.asked);
}

#[tokio::test]
async fn invalid_query_document_is_sanitized_only_when_selections_are_present() {
    let mut time_series = document();
    time_series["result"] = json!("time_series");
    for (id, document) in [
        (
            "missing-range-and-result",
            json!({"kind": "query", "queries": document()["queries"]}),
        ),
        ("time-series-without-step", time_series),
    ] {
        let legacy = post(&json!({ "document": document })).await;
        assert_eq!(legacy.status, 200, "{id}: {}", legacy.text);
        assert_eq!(legacy.json["ok"], false, "{id}: {}", legacy.text);
        assert!(
            !legacy.json["errors"].as_array().unwrap().is_empty(),
            "{id}"
        );
        for variables in [json!([]), json!([selection()])] {
            let opt_in = post(&json!({"document": document, "variables": variables})).await;
            assert_eq!(opt_in.status, 422, "{id}: {}", opt_in.text);
            let details = opt_in.json["detail"].as_array().unwrap();
            assert!(!details.is_empty(), "{id}");
            for error in details {
                let keys: Vec<&String> = error.as_object().unwrap().keys().collect();
                assert_eq!(keys, ["loc", "msg", "type"], "{id}: {error}");
                assert_eq!(error["loc"][0], "body", "{id}: {error}");
                assert_eq!(error["loc"][1], "document", "{id}: {error}");
            }
            assert!(opt_in.asked.is_empty(), "{id}: {:?}", opt_in.asked);
        }
        assert!(legacy.asked.is_empty(), "{id}: {:?}", legacy.asked);
    }
}

/// Report the allowed tags without repeating the submitted `kind`.
#[tokio::test]
async fn a_derived_kind_none_of_its_tags_is_refused_without_the_kind_sent() {
    let expected = json!({"detail": [{
        "type": "union_tag_invalid",
        "loc": ["body", "document", "derived", 0],
        "msg": "The tag doesn't match any of the expected tags: 'extract', 'map', 'template'",
    }]});
    for kind in [
        json!("sensitive-fixture"),
        json!(7),
        json!(true),
        Value::Null,
    ] {
        let mut document = document();
        document["derived"] =
            json!([{"name": "#d", "signal": "traces", "field": "span.name", "kind": kind}]);
        for variables in [json!([]), json!([selection()])] {
            let opt_in = post(&json!({"document": document, "variables": variables})).await;
            assert_eq!(opt_in.status, 422, "{kind}: {}", opt_in.text);
            assert_eq!(opt_in.json, expected, "{kind}: {}", opt_in.text);
            assert!(
                !opt_in.text.contains("sensitive-fixture"),
                "{}",
                opt_in.text
            );
            assert!(opt_in.asked.is_empty(), "{kind}: {:?}", opt_in.asked);
        }
    }
}

#[tokio::test]
async fn opt_in_query_document_shape_errors_cap_details_and_mask_input() {
    let mut document = document();
    for i in 0..12 {
        document[format!("fixture-key-{i}")] = json!(format!("fixture-value-{i}"));
    }
    let opt_in = post(&json!({"document": document, "variables": []})).await;
    assert_eq!(opt_in.status, 422, "{}", opt_in.text);
    let details = opt_in.json["detail"].as_array().unwrap();
    assert_eq!(details.len(), 8, "{}", opt_in.text);
    for error in details {
        assert_eq!(error.as_object().unwrap().len(), 3, "{error}");
        assert_eq!(
            error["loc"],
            json!(["body", "document", "<key>"]),
            "{error}"
        );
    }
    assert!(!opt_in.text.contains("fixture-key-") && !opt_in.text.contains("fixture-value-"));
    assert!(opt_in.asked.is_empty(), "{:?}", opt_in.asked);
}

#[tokio::test]
async fn the_answer_carries_the_document_that_ran_with_variables_bound_and_an_all_predicate_removed(
) {
    let sent = json!({
        "kind": "query", "range": {"last": "1h"}, "result": "scalar",
        "queries": [{
            "name": "A", "signal": "traces", "aggregation": "count()",
            "filter": "service.name = $service AND http.route IN $route",
        }],
    });
    let answered = post(&json!({
        "document": sent,
        "variables": [
            {"name": "service", "field": "service.name", "value": "checkout-api"},
            {"name": "route", "field": "http.route", "multi": true, "value": "all"},
        ],
    }))
    .await;
    assert_eq!(answered.status, 200, "{}", answered.text);
    assert_eq!(answered.json["ok"], true, "{}", answered.text);
    assert_eq!(
        bound_filter(&answered),
        Some("service.name = 'checkout-api'")
    );
    // What ran is the bound document: its value is read, and the removed predicate's field is
    // neither looked up nor read.
    assert!(
        answered
            .asked
            .iter()
            .any(|read| read.contains("\"checkout-api\"")),
        "{:?}",
        answered.asked
    );
    assert!(
        answered
            .asked
            .iter()
            .all(|read| !read.contains("http.route")),
        "{:?}",
        answered.asked
    );
    let plain = post(&json!({ "document": document() })).await;
    assert_eq!(plain.json["boundDocument"], document());
}
