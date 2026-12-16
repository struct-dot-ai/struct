//! What Struct can't check is refused when a monitor is saved. A create, an update that admits the
//! condition again (a changed condition, window or form, or turning the monitor back on) and a
//! preview answer `400 invalid_condition` and save nothing, when a check of the monitor would fail
//! before its first read because the evaluator can't run what it uses
//! (`struct_monitors::monitor_evaluation_service::not_ported_before_reading`). The answer's line is
//! the error that check fails with, word for word (`unsupported_error`): what a monitor saved before
//! shows as its last error. A monitor Struct can check saves as before, and a monitor saved before
//! stays editable in what doesn't admit its condition again.
//!
//! One test per kind of refusal the evaluator names. Two only the first step of a check finds,
//! which this server asks before a save: a named set on a date past the members the server holds,
//! and a forecast on a formula of numbers. Two that the admission of the condition refuses first, in
//! its own words: a trace operator, and a text the parser has no answer for. Each test holds the
//! save's answer to the evaluator's answer for the same monitor as stored: the row as its store
//! decodes one, asked with its host (the same named sets, on a clock at the same time, in one
//! installation's read scope) and its parser. A last test pins where the step stops: what a check
//! meets only after a read is left to the save's other checks. Struct holds no set's members: the
//! server and the host here are given a timeline of the one set the language knows, with members of
//! its own, but for the monitor stored with the deprecated-model template, which Struct doesn't
//! offer, checked as a server given no named set checks it.

use std::sync::Arc;

use axum::body::Body;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::monitoring::{
    MemoryMonitorStore, MonitorStore, Monitoring, SaveChecks, TableResolver,
};
use struct_api::store::telemetry::Telemetry;
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_monitor_evaluator::clock::ManualClock;
use struct_monitor_evaluator::join::ProcessHost;
use struct_monitors::monitor_conditions::unsupported_error;
use struct_monitors::monitor_evaluation_service::not_ported_before_reading;
use struct_monitors::named_sets::NamedSetTimeline;
use struct_monitors_test_store::{monitor_from_row, Cell, Row};
use struct_ql::json::Json;
use struct_ql::scope::ReadScope;
use struct_ql::{TextParser, Timestamp};

/// A date the named-set members the server holds reach.
const HELD: &str = "2026-12-03T14:00:00Z";
/// A date past them (the timeline the server is given ends on 2030-05-20).
const PAST: &str = "2030-05-21T14:00:00Z";

/// The named sets the server and the evaluator's host hold: the one set the language knows, from
/// 2026-01-01 through 2030-05-20, with a member of its own.
fn named_sets() -> Vec<Arc<NamedSetTimeline>> {
    let timeline = NamedSetTimeline::from_json(
        r#"{"schema": "named-set-timeline/1", "name": "deprecated_models",
            "scanned": {"from": "2026-01-01", "through": "2030-05-20"},
            "changes": [{"from": "2026-01-01", "members": ["model-a"]}]}"#,
    )
    .unwrap();
    vec![Arc::new(timeline)]
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

/// A server at `now` whose monitor store is in memory and holds `stored` (`{"monitors": [...]}`,
/// as a conformance case stores rows), given `timelines` ([`named_sets`] unless a test says). What a
/// monitor reads is not what these tests are about: the save's checks over the telemetry pass, and
/// the telemetry, in one installation's database, holds nothing.
struct Server {
    app: App,
    key: String,
    clock: Arc<FixedClock>,
    monitors: Arc<MemoryMonitorStore>,
    timelines: Vec<Arc<NamedSetTimeline>>,
}

async fn server(now: &str, stored: Value) -> Server {
    server_holding(now, stored, named_sets()).await
}

async fn server_holding(now: &str, stored: Value, timelines: Vec<Arc<NamedSetTimeline>>) -> Server {
    let monitors = Arc::new(MemoryMonitorStore::new());
    monitors.load(&stored).unwrap();
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(at(now)));
    let key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(key.clone()),
    )
    .await
    .unwrap();
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await.unwrap();
    let app = App::new(AppParts {
        store,
        clock: clock.clone(),
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(Monitoring {
        store: monitors.clone(),
        resolver: Arc::new(TableResolver::for_cases()),
        webhook_networks: Vec::new(),
        save_checks: SaveChecks::Pass,
    })
    .with_telemetry(
        Telemetry::for_cases_with(Some(&json!({"database": "struct"})), timelines.clone()).unwrap(),
    );
    Server {
        app,
        key,
        clock,
        monitors,
        timelines,
    }
}

async fn send(server: &Server, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let (status, text) = send_text(server, method, path, body).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// [`send`], with the answer's body as the text it was written in.
async fn send_text(
    server: &Server,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {}", server.key));
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router(InstallationKeys::new(server.app.clone()), Limits::default())
        .oneshot(request)
        .await
        .unwrap();
    let status: StatusCode = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status.as_u16(), String::from_utf8(bytes.to_vec()).unwrap())
}

async fn create(server: &Server, body: Value) -> (u16, Value) {
    send(server, "POST", "/api/monitors/", Some(body)).await
}

async fn update(server: &Server, id: &str, body: Value) -> (u16, Value) {
    send(server, "PUT", &format!("/api/monitors/{id}"), Some(body)).await
}

async fn preview(server: &Server, body: Value) -> (u16, Value) {
    send(server, "POST", "/api/monitors/preview", Some(body)).await
}

/// Every live monitor's name, as `GET /monitors/` answers them.
async fn listed(server: &Server) -> Vec<Value> {
    let (status, answer) = send(server, "GET", "/api/monitors/", None).await;
    assert_eq!(status, 200, "{answer}");
    answer["monitors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|monitor| monitor["name"].clone())
        .collect()
}

async fn read(server: &Server, id: &str) -> Value {
    let (status, answer) = send(server, "GET", &format!("/api/monitors/{id}"), None).await;
    assert_eq!(status, 200, "{answer}");
    answer
}

/// `400 invalid_condition` with one line: the problem, then the fix.
fn refusal(line: &str) -> (u16, Value) {
    (
        400,
        json!({"detail": {
            "code": "invalid_condition",
            "message": format!("The condition can't be saved:\n- {line}"),
            "errors": [line],
        }}),
    )
}

/// The save's refusal of what Struct can't check: the error the check fails with, and the fix.
fn cant_check(error: &str) -> (u16, Value) {
    refusal(&format!(
        "condition: {error}; write the condition without it"
    ))
}

fn ql(value: &Value) -> Json {
    Json::parse(&value.to_string()).unwrap()
}

/// The error the evaluator's check of the stored monitor `id` fails with before its first read, at
/// `now`, in the words it records (`unsupported_error` of the refusal `not_ported_before_reading`
/// gives; struct-monitors' own tests hold the check to it): the row as its store decodes one
/// (`struct_monitors_test_store::monitor_from_row`, column by column), asked with the host one installation's
/// evaluator builds (`ProcessHost`, given the server's named sets, on a clock at `now`, reading one
/// database) and its parser. None when the check would read.
async fn the_check_fails_with(server: &Server, id: &str, now: &str) -> Option<String> {
    let record = server.monitors.monitor(id).await.unwrap().unwrap();
    let row: Row = vec![
        ("id".into(), Cell::Text(record.id.clone())),
        ("name".into(), Cell::Text(record.name.clone())),
        ("source_type".into(), Cell::Text(record.source_type.clone())),
        (
            "source_config".into(),
            Cell::Json(ql(&record.source_config)),
        ),
        ("threshold".into(), Cell::Json(ql(&record.threshold))),
        (
            "evaluation_window_seconds".into(),
            Cell::Int(record.evaluation_window_seconds),
        ),
        ("cadence_seconds".into(), Cell::Int(record.cadence_seconds)),
        (
            "group_by_keys".into(),
            Cell::Json(ql(&json!(record.group_by_keys))),
        ),
        ("enabled".into(), Cell::Bool(record.enabled)),
        (
            "next_eval_at".into(),
            Cell::Time(
                Timestamp::from_unix_micros(record.next_eval_at.timestamp_micros()).unwrap(),
            ),
        ),
    ];
    let monitor = monitor_from_row(&row, "local").unwrap();
    let host = ProcessHost::new(
        Arc::new(ManualClock::new(at(now))),
        server.timelines.first().cloned(),
    )
    .with_read_scope(Some(ReadScope::single("struct")));
    not_ported_before_reading(&monitor, &TextParser::shared(), &host)
        .map(|refusal| unsupported_error(&refusal))
}

/// A duration as a condition writes it (`5m`, `1h`), in seconds.
fn seconds(duration: &Value) -> i64 {
    let text = duration.as_str().unwrap();
    let (number, unit) = text.split_at(text.len() - 1);
    let unit = match unit {
        "m" => 60,
        "h" => 3600,
        other => panic!("no unit {other}"),
    };
    number.parse::<i64>().unwrap() * unit
}

/// A condition monitor as a conformance case stores one, saved before this server refused what
/// Struct can't check: `document` canonical as a save stores it, its window and cadence, and
/// `threshold`.
fn stored(id: &str, document: &Value, threshold: Value) -> Value {
    let mut canonical = document.clone();
    for query in canonical["queries"].as_array_mut().unwrap() {
        query["groupBy"] = json!([]);
    }
    for list in ["traceOperators", "formulas"] {
        if canonical.get(list).is_none() {
            canonical[list] = json!([]);
        }
    }
    canonical["mode"] = json!("aggregate");
    json!({"monitors": [{
        "id": id, "name": "Saved before", "description": null, "severity": "warning",
        "sourceType": "condition", "sourceConfig": {"condition": canonical, "preset": null},
        "threshold": threshold,
        "evaluationWindowSeconds": seconds(&document["window"]),
        "cadenceSeconds": seconds(&document["cadence"]), "groupByKeys": [],
        "forSeconds": 0, "recoveryForSeconds": 0, "enabled": true, "silencedUntil": null,
        "currentState": "inactive", "nextEvalAt": "2026-11-01T10:00:00Z", "lastEvaluatedAt": null,
        "labels": {}, "deliveryConfigs": [], "notificationGroupIds": [], "noDataBehavior": "ignore",
        "noDataThresholdSeconds": 600, "groupExpirySeconds": 86400, "deletedAt": null,
        "createdBy": "token:admin", "updatedBy": "token:admin",
        "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T10:00:00Z",
        "failedChecksInARow": 0, "lastCheckError": null, "unhealthySince": null
    }]})
}

fn condition_monitor(name: &str, document: &Value, enabled: bool) -> Value {
    let mut doc = document.clone();
    if let Some(obj) = doc.as_object_mut() {
        obj.entry("presentation")
            .or_insert_with(|| json!({"headline": format!("{name} reached {{value}}")}));
    }
    json!({
        "name": name, "sourceType": "condition", "sourceConfig": {"condition": doc},
        "enabled": enabled,
    })
}

fn raw_condition_monitor(name: &str, document: &Value, enabled: bool) -> Value {
    json!({
        "name": name, "sourceType": "condition", "sourceConfig": {"condition": document},
        "enabled": enabled,
    })
}

fn condition_preview(document: &Value) -> Value {
    json!({"sourceType": "condition", "sourceConfig": {"condition": document}})
}

/// A condition that reads the named set the server holds.
fn reads_the_set() -> Value {
    json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "calls", "signal": "traces", "aggregation": "count()",
                     "filter": "gen_ai.request.model IN catalog('deprecated_models')"}],
        "detect": {"kind": "threshold", "on": "calls", "op": ">", "value": 0}
    })
}

#[tokio::test]
async fn a_named_set_past_the_members_the_server_holds_is_refused_as_its_check_fails() {
    let server = server(HELD, json!({})).await;
    // Saved on a date the members reach: Struct can check it.
    let (status, saved) = create(
        &server,
        condition_monitor("Model calls", &reads_the_set(), true),
    )
    .await;
    assert_eq!(status, 201, "{saved}");
    let id = saved["id"].as_str().unwrap().to_owned();
    assert_eq!(the_check_fails_with(&server, &id, HELD).await, None);

    // Past them, the evaluator's check of that monitor fails before it reads anything, and every
    // save of a monitor that reads the set is refused with the error that check fails with.
    server.clock.set(at(PAST));
    let error = the_check_fails_with(&server, &id, PAST).await.unwrap();
    assert_eq!(
        error,
        "Struct can't check this monitor yet: its check stopped on something Struct doesn't \
         handle yet (the members of named set 'deprecated_models' weren't supplied)"
    );
    let refused = cant_check(&error);
    for body in [
        condition_monitor("Model calls again", &reads_the_set(), true),
        condition_monitor("Model calls, off", &reads_the_set(), false),
    ] {
        assert_eq!(create(&server, body).await, refused);
    }
    assert_eq!(
        preview(&server, condition_preview(&reads_the_set())).await,
        refused
    );
    // A change that admits its condition again is refused; one that doesn't is saved.
    let before = read(&server, &id).await;
    let mut wider = condition_monitor("Model calls", &reads_the_set(), true)["sourceConfig"]
        ["condition"]
        .clone();
    wider["window"] = json!("10m");
    assert_eq!(
        update(
            &server,
            &id,
            json!({"sourceConfig": {"condition": wider, "preset": null}})
        )
        .await,
        refused
    );
    assert_eq!(read(&server, &id).await, before);
    let (status, off) = update(&server, &id, json!({"enabled": false})).await;
    assert_eq!((status, &off["enabled"]), (200, &json!(false)), "{off}");
    assert_eq!(
        update(&server, &id, json!({"enabled": true})).await,
        refused
    );
    assert_eq!(read(&server, &id).await["enabled"], json!(false));
    assert_eq!(listed(&server).await, vec![json!("Model calls")]);
}

/// A monitor stored with the deprecated-model template, in a server that offers Struct's own catalog
/// and holds no named set: its row reads as stored, and the evaluator's check of it fails before it
/// reads anything, saying Struct can't check it yet, never as a definition that doesn't compile; a
/// monitor beside it is checked. The routes refuse to save, turn on, preview or
/// chart it.
#[tokio::test]
async fn a_monitor_stored_with_a_template_struct_does_not_offer_fails_its_check_saying_so() {
    let above = json!({"comparator": "gt", "value": 0.0});
    let every_call = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "calls", "signal": "traces", "aggregation": "count()"}],
        "detect": {"kind": "threshold", "on": "calls", "op": ">", "value": 0}
    });
    let mut models = stored("m-models", &reads_the_set(), above.clone())["monitors"][0].clone();
    models["name"] = json!("Deprecated models");
    models["sourceType"] = json!("template");
    models["sourceConfig"] = json!({"template_id": "deprecated_model_usage", "params": {}});
    let mut plain = stored("m-plain", &every_call, above)["monitors"][0].clone();
    plain["name"] = json!("Every call");
    let server = server_holding(HELD, json!({"monitors": [models, plain]}), Vec::new()).await;
    assert_eq!(
        the_check_fails_with(&server, "m-models", HELD)
            .await
            .as_deref(),
        Some(
            "Struct can't check this monitor yet: its check stopped on something Struct doesn't \
             handle yet (the members of named set 'deprecated_models' weren't supplied)"
        )
    );
    assert_eq!(the_check_fails_with(&server, "m-plain", HELD).await, None);
    let read = read(&server, "m-models").await;
    assert_eq!(
        (
            &read["sourceType"],
            &read["sourceConfig"],
            &read["cardSummary"]
        ),
        (
            &json!("template"),
            &json!({"template_id": "deprecated_model_usage", "params": {}}),
            &Value::Null
        )
    );
    assert_eq!(
        listed(&server).await,
        vec![json!("Deprecated models"), json!("Every call")]
    );
}

#[tokio::test]
async fn a_forecast_on_a_formula_of_numbers_is_refused_as_its_check_fails() {
    let on_numbers = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "1h", "cadence": "5m",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
        "formulas": [{"name": "F", "expression": "1 + 1", "unit": "1"}],
        "detect": {"kind": "forecast", "on": "F", "method": "linear", "horizon": "1h",
                   "op": ">", "value": 10}
    });
    let server = server(
        HELD,
        stored(
            "m-forecast",
            &on_numbers,
            json!({"comparator": "gt", "value": 10.0}),
        ),
    )
    .await;
    let error = the_check_fails_with(&server, "m-forecast", HELD)
        .await
        .unwrap();
    assert_eq!(
        error,
        "Struct can't check this monitor yet: its check stopped on something Struct doesn't \
         handle yet (a forecast whose `on` reads no query)"
    );
    let refused = cant_check(&error);
    for enabled in [true, false] {
        let body = condition_monitor("Forecast", &on_numbers, enabled);
        assert_eq!(create(&server, body).await, refused);
    }
    assert_eq!(
        preview(&server, condition_preview(&on_numbers)).await,
        refused
    );
    let before = read(&server, "m-forecast").await;
    let mut tuned = on_numbers.clone();
    tuned["detect"]["value"] = json!(20);
    assert_eq!(
        update(
            &server,
            "m-forecast",
            json!({"sourceConfig": {"condition": tuned}})
        )
        .await,
        refused
    );
    assert_eq!(read(&server, "m-forecast").await, before);
    // A rename doesn't admit the condition again: the monitor saved before stays editable.
    let (status, renamed) = update(&server, "m-forecast", json!({"name": "Renamed"})).await;
    assert_eq!(
        (status, &renamed["name"]),
        (200, &json!("Renamed")),
        "{renamed}"
    );
    // A forecast on a query is one Struct checks: it saves, and so does the monitor edited to it.
    let mut on_a_query = on_numbers.clone();
    on_a_query["detect"]["on"] = json!("A");
    let (status, saved) = create(
        &server,
        condition_monitor("Forecast on A", &on_a_query, true),
    )
    .await;
    assert_eq!(status, 201, "{saved}");
    assert_eq!(
        the_check_fails_with(&server, saved["id"].as_str().unwrap(), HELD).await,
        None
    );
    let (status, fixed) = update(
        &server,
        "m-forecast",
        json!({"sourceConfig": {"condition": on_a_query}}),
    )
    .await;
    assert_eq!(status, 200, "{fixed}");
    assert_eq!(
        the_check_fails_with(&server, "m-forecast", HELD).await,
        None
    );
    assert_eq!(
        listed(&server).await,
        vec![json!("Forecast on A"), json!("Renamed")]
    );
}

#[tokio::test]
async fn a_trace_operator_is_refused_by_the_admission_and_named_as_its_check_fails() {
    let with_trace_operator = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "5m",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"},
                    {"name": "B", "signal": "traces", "aggregation": "count()"}],
        "traceOperators": [{"name": "T", "expression": "A -> B", "aggregation": "count()",
                            "groupBy": []}],
        "detect": {"kind": "threshold", "on": "B", "op": ">", "value": 1}
    });
    let server = server(
        HELD,
        stored(
            "m-traces",
            &with_trace_operator,
            json!({"comparator": "gt", "value": 1.0}),
        ),
    )
    .await;
    assert_eq!(
        the_check_fails_with(&server, "m-traces", HELD)
            .await
            .unwrap(),
        "Struct can't check this monitor yet: it uses trace operators, which Struct doesn't \
         support yet"
    );
    // The admission refuses it first, in the hosted API's words, which name it too.
    let refused = refusal(
        "condition: trace operators isn't supported yet; express the condition with traces \
         queries and formulas",
    );
    assert_eq!(
        create(
            &server,
            condition_monitor("Traces", &with_trace_operator, true)
        )
        .await,
        refused
    );
    let before = read(&server, "m-traces").await;
    let mut tuned = with_trace_operator.clone();
    tuned["detect"]["value"] = json!(2);
    assert_eq!(
        update(
            &server,
            "m-traces",
            json!({"sourceConfig": {"condition": tuned}})
        )
        .await,
        refused
    );
    assert_eq!(read(&server, "m-traces").await, before);
    assert_eq!(listed(&server).await, vec![json!("Saved before")]);
}

#[tokio::test]
async fn a_text_the_parser_has_no_answer_for_is_refused_by_the_admission_and_named_as_its_check_fails(
) {
    // A formula nested past the frames Python's parser would use: no tree, either side.
    let deep = format!("{}A", "-".repeat(700));
    let with_deep_formula = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "5m",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
        "formulas": [{"name": "F", "expression": deep, "unit": "1"}],
        "detect": {"kind": "threshold", "on": "F", "op": ">", "value": 1}
    });
    let server = server(
        HELD,
        stored(
            "m-deep",
            &with_deep_formula,
            json!({"comparator": "gt", "value": 1.0}),
        ),
    )
    .await;
    assert_eq!(
        the_check_fails_with(&server, "m-deep", HELD).await.unwrap(),
        format!("Struct can't check this monitor yet: its formula '{deep}' is one Struct can't read yet")
    );
    // The admission refuses it first, naming the kind of text it can't read.
    let refused =
        refusal("condition: this server can't check this formula text; simplify the text");
    assert_eq!(
        create(&server, condition_monitor("Deep", &with_deep_formula, true)).await,
        refused
    );
    let before = read(&server, "m-deep").await;
    let mut tuned = with_deep_formula.clone();
    tuned["detect"]["value"] = json!(2);
    assert_eq!(
        update(
            &server,
            "m-deep",
            json!({"sourceConfig": {"condition": tuned}})
        )
        .await,
        refused
    );
    assert_eq!(read(&server, "m-deep").await, before);
    assert_eq!(listed(&server).await, vec![json!("Saved before")]);
}

/// What a check meets only after it has read something is the check's to find: the evaluator's look
/// before the first read finds nothing in these two monitors, so this step doesn't refuse them, and
/// the save goes on to its checks over the telemetry, which pass in this server. With real
/// telemetry those answer as before this step: the policy limits refuse the named set with
/// `501 not_built_yet`, and an enabled monitor's
/// real check stops on the forecast. In the other order of its queries, the check meets the named
/// set first, and this step refuses it.
#[tokio::test]
async fn what_a_check_meets_only_after_a_read_is_left_to_the_saves_other_checks() {
    let plain = json!({"name": "all", "signal": "traces", "aggregation": "count()"});
    let reads_the_set = json!({"name": "calls", "signal": "traces", "aggregation": "count()",
                               "filter": "gen_ai.request.model IN catalog('deprecated_models')"});
    let set_in = |queries: Value| {
        json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
            "queries": queries,
            "detect": {"kind": "threshold", "on": "calls", "op": ">", "value": 0}
        })
    };
    // The check reads `all` before it compiles `calls`.
    let set_later = set_in(json!([plain, reads_the_set]));
    // The check looks the metric's type up before it reaches the forecast.
    let forecast_after_a_lookup = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "1h", "cadence": "5m",
        "queries": [{"name": "depth", "signal": "metrics",
                     "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}}],
        "formulas": [{"name": "F", "expression": "1 + 1", "unit": "1"}],
        "detect": {"kind": "forecast", "on": "F", "method": "linear", "horizon": "1h",
                   "op": ">", "value": 10}
    });
    for (id, document) in [
        ("m-set-later", &set_later),
        ("m-forecast-after-a-lookup", &forecast_after_a_lookup),
    ] {
        let server = server(
            PAST,
            stored(id, document, json!({"comparator": "gt", "value": 0.0})),
        )
        .await;
        assert_eq!(the_check_fails_with(&server, id, PAST).await, None, "{id}");
        let (status, saved) = create(&server, condition_monitor("Later", document, false)).await;
        assert_eq!(status, 201, "{id}: {saved}");
    }
    let set_first = set_in(json!([reads_the_set, plain]));
    let server = server(
        PAST,
        stored(
            "m-set-first",
            &set_first,
            json!({"comparator": "gt", "value": 0.0}),
        ),
    )
    .await;
    let error = the_check_fails_with(&server, "m-set-first", PAST)
        .await
        .unwrap();
    assert!(error.contains("named set 'deprecated_models'"), "{error}");
    assert_eq!(
        create(&server, condition_monitor("First", &set_first, false)).await,
        cant_check(&error)
    );
}

#[tokio::test]
async fn new_condition_monitors_require_presentation_while_legacy_updates_remain_optional() {
    let legacy_doc = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "errors", "signal": "logs",
                     "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
                     "aggregation": "count()"}],
        "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10}
    });
    let server = server(
        HELD,
        stored(
            "m-legacy",
            &legacy_doc,
            json!({"comparator": "gt", "value": 10.0}),
        ),
    )
    .await;

    // Missing presentation is refused on create (400 presentation_required) with no row saved.
    let (status, body) = create(
        &server,
        raw_condition_monitor("Missing pres", &legacy_doc, false),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["detail"]["code"], "presentation_required", "{body}");
    let suggested = body["detail"]["suggestedPresentation"].clone();
    assert!(suggested.is_object(), "{body}");
    assert_eq!(listed(&server).await, vec![json!("Saved before")]);

    // Blank headline (including Python-whitespace control chars like U+001C..U+001F) is refused too.
    for blank in ["   ", "\u{001c}", "\u{001f}"] {
        let mut blank_doc = legacy_doc.clone();
        blank_doc["presentation"] = json!({"headline": blank});
        let (status, blank_body) = create(
            &server,
            raw_condition_monitor("Blank pres", &blank_doc, false),
        )
        .await;
        assert_eq!(status, 400, "{blank_body}");
        assert_eq!(
            blank_body["detail"]["code"], "presentation_required",
            "{blank_body}"
        );
    }
    assert_eq!(listed(&server).await, vec![json!("Saved before")]);

    // Applying the returned suggestedPresentation succeeds on retry.
    let mut fixed_doc = legacy_doc.clone();
    fixed_doc["presentation"] = suggested;
    let (status, saved) = create(
        &server,
        raw_condition_monitor("Applied suggestion", &fixed_doc, false),
    )
    .await;
    assert_eq!(status, 201, "{saved}");

    // Negated/OR service and negated/equivalent severity filters produce accurate suggestions that save on retry.
    for (mon_name, filter, expect_not_contains, expect_contains) in [
        (
            "Non-checkout logs",
            "NOT service.name = 'checkout' AND NOT severity_number >= 17",
            "checkout",
            "{value} log lines",
        ),
        (
            "Two services errors",
            "(service.name = 'checkout' OR service.name = 'payments') AND severity_number > 16",
            "checkout",
            "{value} error lines",
        ),
        (
            "Compact severity",
            "service.name = 'api' AND severity_number>=17",
            "log lines",
            "api logged {value} error lines",
        ),
    ] {
        let doc = json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
            "queries": [{"name": "errors", "signal": "logs", "filter": filter, "aggregation": "count()"}],
            "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 5}
        });
        let (status, rbody) = create(&server, raw_condition_monitor(mon_name, &doc, false)).await;
        assert_eq!(status, 400, "{rbody}");
        let sug = rbody["detail"]["suggestedPresentation"].clone();
        let hl = sug["headline"].as_str().unwrap_or("");
        assert!(!hl.contains(expect_not_contains), "{mon_name}: {sug}");
        assert!(hl.contains(expect_contains), "{mon_name}: {sug}");
        let mut retried = doc.clone();
        retried["presentation"] = sug;
        let (s2, b2) = create(&server, raw_condition_monitor(mon_name, &retried, false)).await;
        assert_eq!(s2, 201, "{mon_name}: {b2}");
    }

    // Compound detect: partial or control-char-blank headlines refused, complete per-leaf headlines accepted.
    let compound_base = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [
            {"name": "A", "signal": "logs", "filter": "service.name = 'checkout'", "aggregation": "count()"},
            {"name": "B", "signal": "traces", "filter": "service.name = 'checkout'", "aggregation": "count()"}
        ],
        "detect": {"kind": "any", "conditions": [
            {"kind": "threshold", "on": "A", "op": ">", "value": 10},
            {"kind": "threshold", "on": "B", "op": ">", "value": 5}
        ]}
    });
    for bad_pres in [
        json!({"headlines": {"A": "checkout logged {A} lines"}}),
        json!({"headlines": {"A": "checkout logged {A} lines", "B": "\u{001d}"}}),
    ] {
        let mut partial = compound_base.clone();
        partial["presentation"] = bad_pres;
        let (status, pbody) = create(
            &server,
            raw_condition_monitor("Partial compound", &partial, false),
        )
        .await;
        assert_eq!(status, 400, "{pbody}");
        assert_eq!(pbody["detail"]["code"], "presentation_required", "{pbody}");
    }

    let mut complete = compound_base.clone();
    complete["presentation"] = json!({
        "headlines": {"A": "checkout logged {A} lines", "B": "checkout had {B} spans"}
    });
    let (status, cbody) = create(
        &server,
        raw_condition_monitor("Complete compound", &complete, false),
    )
    .await;
    assert_eq!(status, 201, "{cbody}");

    // Legacy update without presentation remains allowed.
    let mut tuned = legacy_doc.clone();
    tuned["detect"]["value"] = json!(25);
    let (status, updated) = update(
        &server,
        "m-legacy",
        json!({"sourceConfig": {"condition": tuned}}),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
}

/// The refusal of a new condition monitor without a presentation block is the hosted API's, byte for
/// byte: `detail`'s keys in its order, and the block the alert templates' port suggests in the order
/// Python writes it, both as `suggestedPresentation` and in the JSON its message quotes. Each expected
/// answer is the hosted create route's for the same document and name (its own steps, written by
/// FastAPI's JSON response): a grouped count, a share and a compound condition's headlines, each
/// of whose keys Python writes in an order other than sorted.
#[tokio::test]
async fn the_presentation_refusal_is_the_hosted_apis_byte_for_byte() {
    let server = server(HELD, json!({})).await;
    let grouped_count = json!({
        "kind": "monitor", "window": "15m",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()",
                     "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
                     "groupBy": ["http.route"]}],
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 2.0}
    });
    let share = json!({
        "kind": "monitor", "window": "15m",
        "queries": [
            {"name": "A", "signal": "traces", "aggregation": "count()",
             "filter": "service.name = 'api' AND http.status_code >= 503"},
            {"name": "B", "signal": "traces", "aggregation": "count()",
             "filter": "service.name = 'api'"}
        ],
        "formulas": [{"name": "F", "expression": "A / B * 100", "unit": "%"}],
        "detect": {"kind": "threshold", "on": "F", "op": ">", "value": 5.0}
    });
    let compound = json!({
        "kind": "monitor", "window": "15m",
        "queries": [
            {"name": "A", "signal": "logs", "aggregation": "count()",
             "filter": "service.name = 'checkout' AND level = 'error'", "groupBy": ["http.route"]},
            {"name": "B", "signal": "traces", "aggregation": "p95(duration)",
             "filter": "service.name = 'checkout'"}
        ],
        "detect": {"kind": "all", "conditions": [
            {"kind": "threshold", "on": "A", "op": ">", "value": 50.0},
            {"kind": "threshold", "on": "B", "op": ">", "value": 400.0}
        ]}
    });
    for (name, document, expected) in [
        (
            "checkout-api 5xx rate",
            &grouped_count,
            r#"{"detail":{"code":"presentation_required","message":"The monitor can't be saved without a presentation block:\n- sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headline\": \"{group.http.route} checkout logged {value} log lines\", \"groupNoun\": \"route\", \"subject\": \"checkout\"})","errors":["sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headline\": \"{group.http.route} checkout logged {value} log lines\", \"groupNoun\": \"route\", \"subject\": \"checkout\"})"],"suggestedPresentation":{"headline":"{group.http.route} checkout logged {value} log lines","groupNoun":"route","subject":"checkout"}}}"#,
        ),
        (
            "API 503s",
            &share,
            r#"{"detail":{"code":"presentation_required","message":"The monitor can't be saved without a presentation block:\n- sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headline\": \"{value} of api spans matched http.status_code >= 503\", \"detail\": \"{A} of {B} spans\", \"subject\": \"api\"})","errors":["sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headline\": \"{value} of api spans matched http.status_code >= 503\", \"detail\": \"{A} of {B} spans\", \"subject\": \"api\"})"],"suggestedPresentation":{"headline":"{value} of api spans matched http.status_code >= 503","detail":"{A} of {B} spans","subject":"api"}}}"#,
        ),
        (
            "checkout-api 5xx rate",
            &compound,
            r#"{"detail":{"code":"presentation_required","message":"The monitor can't be saved without a presentation block:\n- sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headlines\": {\"A\": \"{group.http.route} checkout logged {A} log lines\", \"B\": \"{group.http.route} checkout spans took {B} at p95\"}, \"groupNoun\": \"route\", \"subject\": \"checkout\"})","errors":["sourceConfig.condition.presentation: presentation is required when creating a condition monitor; add a presentation block to the condition document (e.g. {\"headlines\": {\"A\": \"{group.http.route} checkout logged {A} log lines\", \"B\": \"{group.http.route} checkout spans took {B} at p95\"}, \"groupNoun\": \"route\", \"subject\": \"checkout\"})"],"suggestedPresentation":{"headlines":{"A":"{group.http.route} checkout logged {A} log lines","B":"{group.http.route} checkout spans took {B} at p95"},"groupNoun":"route","subject":"checkout"}}}"#,
        ),
    ] {
        let (status, body) = send_text(
            &server,
            "POST",
            "/api/monitors/",
            Some(raw_condition_monitor(name, document, false)),
        )
        .await;
        assert_eq!((status, body.as_str()), (400, expected), "{name}");
    }
    assert_eq!(listed(&server).await, Vec::<Value>::new());
}

/// A block the create route suggested before it took its suggestion from the alert templates' port
/// is a presentation block like any other: a monitor created with one saves, and a monitor stored
/// with one stays editable, though the route now suggests another block for the same document. The
/// earlier blocks are what the route's own copy, now removed, wrote for these documents and names.
#[tokio::test]
async fn blocks_the_route_suggested_before_still_save_and_stay_editable() {
    let heartbeat = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()"}],
        "detect": {"kind": "threshold", "on": "A", "op": "<=", "value": 0}
    });
    let burn = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "queries": [
            {"name": "bad", "signal": "traces", "aggregation": "count()"},
            {"name": "total", "signal": "traces", "aggregation": "count()"}
        ],
        "formulas": [
            {"name": "burn_fast", "expression": "(bad / total) / 0.001", "unit": "1"},
            {"name": "burn_slow", "expression": "(bad / total) / 0.001", "unit": "1"}
        ],
        "detect": {"kind": "all", "conditions": [
            {"kind": "threshold", "on": "burn_fast", "op": ">", "value": 14.4},
            {"kind": "threshold", "on": "burn_slow", "op": ">", "value": 14.4}
        ]}
    });
    let earlier_heartbeat =
        json!({"headline": "{value} log lines", "subject": "Billing heartbeat"});
    let earlier_burn = json!({
        "headlines": {
            "burn_fast": "Checkout SLO reached {burn_fast}",
            "burn_slow": "Checkout SLO reached {burn_slow}"
        },
        "subject": "Checkout SLO"
    });
    let mut stored_burn = burn.clone();
    stored_burn["presentation"] = earlier_burn.clone();
    let server = server(
        HELD,
        stored(
            "m-burn",
            &stored_burn,
            json!({"comparator": "gt", "value": 14.4}),
        ),
    )
    .await;

    // The route now suggests the port's block for each document.
    for (name, document, suggested) in [
        (
            "Billing heartbeat",
            &heartbeat,
            json!({"headline": "Billing heartbeat stopped reporting", "subject": "Billing heartbeat"}),
        ),
        (
            "Checkout SLO",
            &burn,
            json!({
                "headline": "Checkout SLO is burning its error budget at {burn_fast}\u{d7}",
                "subject": "Checkout SLO"
            }),
        ),
    ] {
        let (status, body) = create(&server, raw_condition_monitor(name, document, false)).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["detail"]["suggestedPresentation"], suggested, "{name}");
    }

    // The block it suggested before still saves, as it was sent.
    let mut with_earlier = heartbeat.clone();
    with_earlier["presentation"] = earlier_heartbeat.clone();
    let (status, saved) = create(
        &server,
        raw_condition_monitor("Billing heartbeat", &with_earlier, false),
    )
    .await;
    assert_eq!(status, 201, "{saved}");
    let id = saved["id"].as_str().unwrap().to_owned();
    assert_eq!(
        read(&server, &id).await["sourceConfig"]["condition"]["presentation"],
        earlier_heartbeat
    );

    // A monitor stored with one stays editable: a change that admits its condition again keeps it.
    let mut tuned = stored_burn.clone();
    tuned["detect"]["conditions"][1]["value"] = json!(6);
    let (status, updated) = update(
        &server,
        "m-burn",
        json!({"sourceConfig": {"condition": tuned}}),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(
        read(&server, "m-burn").await["sourceConfig"]["condition"]["presentation"],
        earlier_burn
    );
}
