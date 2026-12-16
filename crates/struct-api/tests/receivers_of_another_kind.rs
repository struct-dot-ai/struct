//! Receivers given to the server ([`Receivers`]) that send to a kind this server does not name:
//! `pager`, a service paged with a secret routing key, and with it any secret contacts it lists.
//! Monitors and notification groups take it on create and update, its config is checked as those
//! receivers check it, a group's `@alias` of a service is resolved, its receivers are counted with
//! their identities (the service and each contact), its secrets are hidden on every read, in every
//! refusal and from a group search, and kept on a save that sends them back hidden, and a group's
//! test sends to it through them, each send bounded by the test's attempt time. They hand every
//! other destination to [`ServerReceivers`], so a webhook in the same group is tested as this
//! server tests one, and a kind of the hosted service is still refused. Without them the server
//! does not know the kind. Every send stays in this process.

// The stored monitor below is one `json!` deep enough to need more than the default limit.
#![recursion_limit = "256"]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use http::StatusCode;
use serde_json::{json, Map, Value};
use struct_api::conformance::{answer_in, Case, Extras};
use struct_api::error::ApiError;
use struct_api::group_tests::{GroupTestSender, GroupTests, TestReceiver, TestResult};
use struct_api::receivers::{Destination, Fingerprints, Place, Receivers, ServerReceivers};
use struct_api::store::monitoring::Network;
use struct_api::validation::{Issues, Path, MASK};
use struct_notify::slack::Message;
use struct_notify::{Delivery, Outcome, Slack, Webhook};

const PAGER: &str = "pager";
/// The config fields of a pager that are secrets: its routing key and the contacts it pages.
const SECRETS: [&str; 2] = ["routing_key", "contacts"];
/// The services a group may name by an alias (`@<alias>`), as a directory would know them.
const ALIASES: [(&str, &str); 1] = [("checkout-oncall", "checkout")];

fn kind(entry: &Value) -> &str {
    entry.get("type").and_then(Value::as_str).unwrap_or("")
}

fn text<'a>(config: &'a Map<String, Value>, key: &str) -> &'a str {
    config.get(key).and_then(Value::as_str).unwrap_or("")
}

fn config(entry: &Value) -> Map<String, Value> {
    entry
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// What is wrong with a pager's config, if anything: it names a service and holds a routing key
/// (`rk-...`, or one sent back hidden). The refusal of a malformed key repeats it, as a careless
/// check would: the server hides it.
fn problem(config: &Map<String, Value>) -> Option<String> {
    if text(config, "service").trim().is_empty() {
        return Some("pager: service is required".into());
    }
    let key = text(config, "routing_key");
    if key.is_empty() {
        return Some("pager: routing_key is required".into());
    }
    if key != MASK && !key.starts_with("rk-") {
        return Some(format!("pager: {key} is not a routing key"));
    }
    None
}

fn key_required() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "pager_key_required",
        "A pager's routing key or contacts are hidden. Enter them again.",
    )
}

/// Whether a pager's config holds a secret sent back hidden.
fn hides_a_secret(entry: &Value) -> bool {
    let config = config(entry);
    SECRETS
        .iter()
        .any(|field| config.get(*field).and_then(Value::as_str) == Some(MASK))
}

/// Pages a service by its routing key, and every contact it lists: secrets, hidden on reads (the
/// key's last two characters shown as `key_hint`). A group may name the service by an alias. A
/// test page to the service `slow-<ms>` takes that long, to `fail` is refused, and to `stall` never
/// answers.
#[derive(Default)]
struct Pagers {
    /// Each test page sent, as `(service, routing key)`.
    paged: Mutex<Vec<(String, String)>>,
    /// Test pages being sent now, and the most that were sent at once.
    sending: AtomicUsize,
    most_at_once: AtomicUsize,
    /// The services whose test pages finished, in the order they did.
    finished: Mutex<Vec<String>>,
    /// How long the test page that never answers ran before it was stopped.
    stall_lasted: Mutex<Option<Duration>>,
}

/// One test page being sent: counted while it is.
struct Sending<'a>(&'a Pagers);

impl<'a> Sending<'a> {
    fn start(pagers: &'a Pagers) -> Sending<'a> {
        let now = pagers.sending.fetch_add(1, Ordering::SeqCst) + 1;
        pagers.most_at_once.fetch_max(now, Ordering::SeqCst);
        Sending(pagers)
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.sending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Notes how long the test page that never answers ran when the route drops it.
struct Stopped<'a> {
    lasted: &'a Mutex<Option<Duration>>,
    started: tokio::time::Instant,
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        *self.lasted.lock().unwrap() = Some(self.started.elapsed());
    }
}

#[async_trait]
impl Receivers for Pagers {
    fn kinds(&self, place: Place) -> Vec<String> {
        let mut kinds = ServerReceivers.kinds(place);
        kinds.push(PAGER.into());
        kinds
    }

    fn refusal(&self, place: Place, kind: &str) -> Option<ApiError> {
        if kind == PAGER {
            return None;
        }
        ServerReceivers.refusal(place, kind)
    }

    fn check_delivery_config(
        &self,
        issues: &mut Issues,
        body: &Value,
        kind: &str,
        config: &Map<String, Value>,
        allowed: &[Network],
    ) -> bool {
        if kind != PAGER {
            return ServerReceivers.check_delivery_config(issues, body, kind, config, allowed);
        }
        match problem(config) {
            Some(problem) => {
                issues.value_error(&Path::body(), &problem, body.clone());
                false
            }
            None => true,
        }
    }

    fn normalized(
        &self,
        destination: &Destination,
        allowed: &[Network],
    ) -> Result<Destination, String> {
        if destination.kind != PAGER {
            return ServerReceivers.normalized(destination, allowed);
        }
        if let Some(problem) = problem(&destination.config) {
            return Err(problem);
        }
        let mut config = destination.config.clone();
        let service = text(&destination.config, "service").trim().to_owned();
        config.insert("service".into(), Value::String(service));
        Ok(Destination {
            config,
            ..destination.clone()
        })
    }

    fn unresolved(&self, destination: &Destination) -> bool {
        if destination.kind != PAGER {
            return ServerReceivers.unresolved(destination);
        }
        text(&destination.config, "service").starts_with('@')
    }

    async fn resolve(&self, destinations: &mut [Destination], field: &str) -> Result<(), ApiError> {
        for destination in destinations.iter_mut().filter(|d| d.kind == PAGER) {
            let service = text(&destination.config, "service").to_owned();
            let Some(alias) = service.strip_prefix('@') else {
                continue;
            };
            // Asked of a directory, as a lookup elsewhere would be.
            tokio::task::yield_now().await;
            let Some((_, canonical)) = ALIASES.iter().find(|(name, _)| *name == alias) else {
                return Err(ApiError::typed(
                    StatusCode::BAD_REQUEST,
                    "pager_service_unknown",
                    format!("{field}: no pager service is called {service}."),
                ));
            };
            destination
                .config
                .insert("service".into(), json!(canonical));
        }
        ServerReceivers.resolve(destinations, field).await
    }

    fn identities(&self, entry: &Value) -> Vec<String> {
        if kind(entry) != PAGER {
            return ServerReceivers.identities(entry);
        }
        let config = config(entry);
        let mut identities = vec![format!("pager:{}", text(&config, "service"))];
        // Each contact is paged too; contacts sent back hidden name nobody until they are kept.
        if let Some(contacts) = config.get("contacts").and_then(Value::as_array) {
            identities.extend(
                contacts
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|contact| format!("contact:{contact}")),
            );
        }
        identities
    }

    fn shown(&self, fingerprints: &Fingerprints, entries: &[Value]) -> Vec<Value> {
        let mut shown = ServerReceivers.shown(fingerprints, entries);
        for entry in shown.iter_mut().filter(|entry| kind(entry) == PAGER) {
            let key = text(&config(entry), "routing_key").to_owned();
            let hint: String = key
                .chars()
                .skip(key.chars().count().saturating_sub(2))
                .collect();
            entry["config"]["routing_key"] = json!(MASK);
            entry["config"]["key_hint"] = json!(hint);
            if entry["config"].get("contacts").is_some() {
                entry["config"]["contacts"] = json!(MASK);
            }
        }
        shown
    }

    fn kept(
        &self,
        fingerprints: &Fingerprints,
        sent: Vec<Value>,
        stored: &[Value],
    ) -> Result<Vec<Value>, ApiError> {
        let mut kept = ServerReceivers.kept(fingerprints, sent, stored)?;
        for entry in kept.iter_mut().filter(|entry| kind(entry) == PAGER) {
            let mut fields = config(entry);
            fields.remove("key_hint");
            let service = text(&fields, "service").trim().to_owned();
            // The pager stored for the same service, whatever spaces either was saved with.
            let same = stored
                .iter()
                .filter(|entry| kind(entry) == PAGER)
                .map(config)
                .find(|stored| text(stored, "service").trim() == service);
            for field in SECRETS {
                if fields.get(field).and_then(Value::as_str) == Some(MASK) {
                    let value = same
                        .as_ref()
                        .and_then(|stored| stored.get(field))
                        .cloned()
                        .ok_or_else(key_required)?;
                    fields.insert(field.into(), value);
                }
            }
            entry["config"] = Value::Object(fields);
        }
        Ok(kept)
    }

    fn refuse_hidden(&self, entries: &[Value]) -> Result<(), ApiError> {
        ServerReceivers.refuse_hidden(entries)?;
        match entries
            .iter()
            .any(|entry| kind(entry) == PAGER && hides_a_secret(entry))
        {
            true => Err(key_required()),
            false => Ok(()),
        }
    }

    fn test_receivers(&self, destination: &Value) -> Vec<TestReceiver> {
        if kind(destination) != PAGER {
            return ServerReceivers.test_receivers(destination);
        }
        let mut config = config(destination);
        let service = text(&config, "service").to_owned();
        // What the answer names the receiver by, a send that runs out of time included.
        config.insert("label".into(), json!(service));
        vec![TestReceiver {
            kind: PAGER.into(),
            identity: Some(format!("pager:{service}")),
            config,
        }]
    }

    async fn test(
        &self,
        receiver: &TestReceiver,
        tests: &GroupTests,
        page: &Delivery,
        message: &Message,
    ) -> TestResult {
        if receiver.kind != PAGER {
            return ServerReceivers.test(receiver, tests, page, message).await;
        }
        assert!(page.test, "a group's test sends its test page");
        let service = text(&receiver.config, "service").to_owned();
        let key = text(&receiver.config, "routing_key").to_owned();
        self.paged.lock().unwrap().push((service.clone(), key));
        let _sending = Sending::start(self);
        let result = match service.as_str() {
            "stall" => {
                let _stopped = Stopped {
                    lasted: &self.stall_lasted,
                    started: tokio::time::Instant::now(),
                };
                return std::future::pending::<TestResult>().await;
            }
            "fail" => TestResult::failed(
                PAGER,
                service.clone(),
                "The pager refused the page.",
                "pager_refused",
            ),
            slow if slow.starts_with("slow-") => {
                let millis: u64 = slow["slow-".len()..].parse().expect("slow-<ms>");
                tokio::time::sleep(Duration::from_millis(millis)).await;
                TestResult::delivered(PAGER, service.clone())
            }
            _ => TestResult::delivered(PAGER, service.clone()),
        };
        self.finished.lock().unwrap().push(service);
        result
    }

    fn secret_fields(&self) -> Vec<String> {
        SECRETS.iter().map(|field| (*field).to_owned()).collect()
    }

    fn searchable(&self, destination: &Value) -> String {
        if kind(destination) != PAGER {
            return ServerReceivers.searchable(destination);
        }
        // The service, never the key or the contacts (which are hidden here anyway).
        text(&config(destination), "service").to_owned()
    }
}

/// A webhook sender that takes every test page, so the webhook beside a pager is delivered.
#[derive(Default)]
struct Webhooks {
    sent: Mutex<Vec<String>>,
}

#[async_trait]
impl GroupTestSender for Webhooks {
    async fn webhook(&self, _delivery: &Delivery, webhook: &Webhook) -> Outcome {
        self.sent.lock().unwrap().push(webhook.url.clone());
        Outcome::Delivered { thread: None }
    }

    async fn slack(&self, _slack: &Slack, _message: &Message) -> Outcome {
        panic!("no Slack destination is tested here")
    }
}

/// The answer to `request` after `steps`, with `stored` rows, as the administrator, with the pagers
/// (or this server's receivers without them) and `webhooks` sending group tests.
async fn answer(
    pagers: Option<Arc<Pagers>>,
    webhooks: Arc<Webhooks>,
    stored: Value,
    steps: Value,
    request: Value,
) -> (u16, Value) {
    let (status, body) =
        answer_text(pagers, GroupTests::new(webhooks), stored, steps, request).await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// [`answer`], with group tests sent with `tests`, and the answer's body as it was sent.
async fn answer_text(
    pagers: Option<Arc<Pagers>>,
    tests: GroupTests,
    stored: Value,
    steps: Value,
    request: Value,
) -> (u16, String) {
    let case: Case = serde_json::from_value(json!({
        "name": "receivers of another kind", "route": "-", "source": "written",
        "credential": "admin", "stored": stored, "steps": steps, "request": request,
        "response": {"status": 200},
    }))
    .expect("a case");
    let extras = Extras {
        group_tests: Some(tests),
        receivers: pagers.map(|pagers| pagers as Arc<dyn Receivers>),
        ..Extras::default()
    };
    let answer = answer_in(&case, extras).await.expect("an answer");
    (
        answer.status,
        String::from_utf8(answer.body).expect("a text answer"),
    )
}

fn post(path: &str, body: Value) -> Value {
    json!({"method": "POST", "path": path, "json": body})
}

fn put(path: &str, body: Value) -> Value {
    json!({"method": "PUT", "path": path, "json": body})
}

fn patch(path: &str, body: Value) -> Value {
    json!({"method": "PATCH", "path": path, "json": body})
}

fn pager(service: &str, key: &str) -> Value {
    json!({"type": "pager", "config": {"service": service, "routing_key": key}})
}

fn stored_pager(service: &str, key: &str) -> Value {
    json!({"type": "pager", "repeat_interval_seconds": null,
           "config": {"service": service, "routing_key": key}})
}

/// A pager that also pages `contacts`, as a request sends it and as a row stores it.
fn pager_with(service: &str, key: &str, contacts: &[String]) -> Value {
    json!({"type": "pager", "config": {"service": service, "routing_key": key, "contacts": contacts}})
}

fn stored_pager_with(service: &str, key: &str, contacts: &[String]) -> Value {
    json!({"type": "pager", "repeat_interval_seconds": null,
           "config": {"service": service, "routing_key": key, "contacts": contacts}})
}

/// `count` distinct contacts: `ops-1@pager.test`, ...
fn contacts(count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("ops-{n}@pager.test")).collect()
}

fn group(id: &str, destinations: Vec<Value>) -> Value {
    json!({"id": id, "name": format!("Group {id}"), "description": null,
           "destinations": destinations, "createdBy": "token:admin", "updatedBy": "token:admin",
           "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T10:00:00Z"})
}

fn condition() -> Value {
    json!({"condition": {"version": "struct-condition/1", "kind": "monitor", "queries": [{
        "name": "errors", "signal": "logs",
        "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
        "aggregation": "count()"}],
        "window": "5m", "cadence": "1m",
        "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10},
        "presentation": {"headline": "checkout logged {value} error log lines"}}})
}

fn new_monitor(delivery: Vec<Value>, groups: Vec<&str>) -> Value {
    json!({"name": "Checkout errors", "sourceType": "condition", "sourceConfig": condition(),
           "deliveryConfigs": delivery, "notificationGroupIds": groups})
}

/// A stored monitor that sends to `delivery`.
fn stored_monitor(delivery: Vec<Value>) -> Value {
    json!({"id": "m-errors", "name": "Checkout errors", "description": "Errors in checkout",
        "severity": "warning", "forSeconds": 0, "recoveryForSeconds": 0, "enabled": true,
        "silencedUntil": null, "currentState": "inactive", "nextEvalAt": "2026-11-01T10:00:00Z",
        "lastEvaluatedAt": null, "labels": {}, "deliveryConfigs": delivery,
        "notificationGroupIds": [], "noDataBehavior": "ignore", "noDataThresholdSeconds": 600,
        "groupExpirySeconds": 86400, "deletedAt": null, "createdBy": "token:admin",
        "updatedBy": "token:admin", "createdAt": "2026-11-01T10:00:00Z",
        "updatedAt": "2026-11-01T10:00:00Z", "failedChecksInARow": 0, "lastCheckError": null,
        "unhealthySince": null, "sourceType": "condition",
        "sourceConfig": {"condition": {"version": "struct-condition/1", "kind": "monitor",
            "queries": [{"name": "errors", "signal": "logs",
                "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
                "aggregation": "count()", "groupBy": []}],
            "traceOperators": [], "formulas": [], "window": "5m", "cadence": "1m",
            "mode": "aggregate",
            "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10.0}},
            "preset": null},
        "evaluationWindowSeconds": 300, "cadenceSeconds": 60,
        "threshold": {"comparator": "gt", "value": 10.0}, "groupByKeys": []})
}

fn first_message(answer: &Value) -> String {
    answer["detail"][0]["msg"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_group_takes_the_kind_checks_it_and_hides_its_key() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let ask = |request: Value| {
        answer(
            Some(pagers.clone()),
            webhooks.clone(),
            json!({}),
            json!([]),
            request,
        )
    };

    let (status, created) = ask(post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [
            pager(" checkout ", "rk-checkout-01"),
            {"type": "webhook", "config": {"url": "https://hooks.example.com/x"}},
        ]}),
    ))
    .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(
        created["destinations"][0],
        json!({"type": "pager", "repeatIntervalSeconds": null,
               "config": {"service": "checkout", "routing_key": MASK, "key_hint": "01"}})
    );
    assert_eq!(created["destinations"][1]["type"], "webhook");

    // The pager's own check (its words echo the request, so the answer hides them, as it hides
    // every such problem of a group), and a key sent hidden with nothing stored to take it from.
    let (status, refused) = ask(post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [pager("checkout", "")]}),
    ))
    .await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["detail"][0]["type"], "value_error");
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "destinations"]));
    let (status, refused) = ask(post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [pager("checkout", MASK)]}),
    ))
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "pager_key_required");

    // The kinds it lists, and a kind of the hosted service still refused as this server refuses it.
    let (status, refused) = ask(post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [{"type": "fax", "config": {}}]}),
    ))
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        first_message(&refused),
        "Input should be 'slack', 'webhook', 'imessage', 'sms', 'pagerduty' or 'pager'"
    );
    let (status, refused) = ask(post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [
            {"type": "sms", "config": {"numbers": ["+14155550100"]}}]}),
    ))
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "receiver_not_available");

    // This server's own receivers do not know the kind.
    let (status, refused) = answer(
        None,
        webhooks.clone(),
        json!({}),
        json!([]),
        post(
            "/api/notification-groups/",
            json!({"name": "On-call", "destinations": [pager("checkout", "rk-1")]}),
        ),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        first_message(&refused),
        "Input should be 'slack', 'webhook', 'imessage', 'sms' or 'pagerduty'"
    );
}

#[tokio::test]
async fn a_group_keeps_a_hidden_key_and_its_test_pages_through_the_receivers() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let stored = json!({"notificationGroups": [group("g1", vec![stored_pager("checkout", "rk-checkout-01")])]});
    // The update sends the key back hidden, with a webhook added; the test then pages with the
    // key that was kept, and sends the webhook its test page as this server does.
    let steps = json!([{
        "request": patch("/api/notification-groups/g1", json!({"destinations": [
            pager("checkout", MASK),
            {"type": "webhook", "config": {"url": "https://hooks.example.com/x"}},
        ]})),
        "status": 200,
    }]);
    let (status, tested) = answer(
        Some(pagers.clone()),
        webhooks.clone(),
        stored.clone(),
        steps,
        json!({"method": "POST", "path": "/api/notification-groups/g1/test"}),
    )
    .await;
    assert_eq!(status, 200, "{tested}");
    assert_eq!(
        tested["results"],
        json!([
            {"type": "pager", "target": "checkout", "ok": true, "error": null, "errorCode": null},
            {"type": "webhook", "target": "hooks.example.com", "ok": true, "error": null,
             "errorCode": null},
        ])
    );
    assert_eq!(tested["ok"], true);
    assert_eq!(
        *pagers.paged.lock().unwrap(),
        [("checkout".to_owned(), "rk-checkout-01".to_owned())]
    );
    assert_eq!(
        *webhooks.sent.lock().unwrap(),
        ["https://hooks.example.com/x"]
    );

    // A hidden key that matches nothing stored is refused by the receivers' keeping.
    let (status, refused) = answer(
        Some(pagers.clone()),
        webhooks.clone(),
        stored,
        json!([]),
        patch(
            "/api/notification-groups/g1",
            json!({"destinations": [pager("billing", MASK)]}),
        ),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "pager_key_required");
}

#[tokio::test]
async fn a_monitor_takes_the_kind_on_create_and_update() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let ask = |stored: Value, request: Value| {
        answer(
            Some(pagers.clone()),
            webhooks.clone(),
            stored,
            json!([]),
            request,
        )
    };

    let (status, created) = ask(
        json!({}),
        post(
            "/api/monitors/",
            new_monitor(vec![pager("checkout", "rk-checkout-01")], vec![]),
        ),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(
        created["deliveryConfigs"],
        json!([{"type": "pager", "repeatIntervalSeconds": null,
                "config": {"service": "checkout", "routing_key": MASK, "key_hint": "01"}}])
    );

    let (status, refused) = ask(
        json!({}),
        post(
            "/api/monitors/",
            new_monitor(vec![pager(" ", "rk-1")], vec![]),
        ),
    )
    .await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(first_message(&refused), "Invalid value.");
    assert!(refused["detail"][0].get("input").is_none(), "{refused}");
    let (status, refused) = ask(
        json!({}),
        post(
            "/api/monitors/",
            new_monitor(vec![json!({"type": "fax", "config": {}})], vec![]),
        ),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(first_message(&refused), "Invalid value.");
    assert!(refused["detail"][0].get("input").is_none(), "{refused}");
    // Slack is still refused on a monitor's own deliveries, as this server refuses it.
    let (status, refused) = ask(
        json!({}),
        post(
            "/api/monitors/",
            new_monitor(
                vec![json!({"type": "slack", "config": {"channel": "C0RECEIVER"}})],
                vec![],
            ),
        ),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "receiver_not_available");

    // An update that sends the key back hidden keeps the stored one: the answer shows its hint.
    let stored =
        json!({"monitors": [stored_monitor(vec![stored_pager("checkout", "rk-checkout-01")])]});
    let (status, updated) = ask(
        stored.clone(),
        put(
            "/api/monitors/m-errors",
            json!({"deliveryConfigs": [pager("checkout", MASK)]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(
        updated["deliveryConfigs"][0]["config"],
        json!({"service": "checkout", "routing_key": MASK, "key_hint": "01"})
    );
    let (status, refused) = ask(
        stored,
        put(
            "/api/monitors/m-errors",
            json!({"deliveryConfigs": [pager("billing", MASK)]}),
        ),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "pager_key_required");
}

#[tokio::test]
async fn the_receiver_limit_counts_the_kinds_receivers() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let services = |names: Vec<String>| -> Value {
        json!({"notificationGroups": [group(
            "g-pagers",
            names.iter().map(|name| stored_pager(name, "rk-1")).collect(),
        )]})
    };
    let webhook = json!({"type": "webhook", "config": {"url": "https://hooks.example.com/x"}});
    let create = post(
        "/api/monitors/",
        new_monitor(vec![webhook], vec!["g-pagers"]),
    );

    // Twenty pagers of distinct services and the monitor's own webhook: 21 receivers.
    let distinct: Vec<String> = (1..=20).map(|n| format!("service-{n}")).collect();
    let (status, refused) = answer(
        Some(pagers.clone()),
        webhooks.clone(),
        services(distinct),
        json!([]),
        create.clone(),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["detail"],
        "This monitor would reach more than 20 receivers through its delivery configs and \
         notification groups (each Slack channel in a group counts once)."
    );

    // Two of them page the same service, which the receivers count once: 20 receivers.
    let mut repeated: Vec<String> = (1..=19).map(|n| format!("service-{n}")).collect();
    repeated.push("service-1".into());
    let (status, created) = answer(
        Some(pagers),
        webhooks,
        services(repeated),
        json!([]),
        create,
    )
    .await;
    assert_eq!(status, 201, "{created}");
}

/// A routing key and a contact made up for these tests, and a key the pager's check refuses by
/// repeating it.
const SYNTHETIC_KEY: &str = "rk-synthetic-7f3a9c2e";
const SYNTHETIC_CONTACT: &str = "synthetic-lead@pager.test";
const MALFORMED_KEY: &str = "synthetic-malformed-41d8";

/// The refusal of a monitor's own receivers past the limit.
const MONITOR_LIMIT: &str = "This monitor would reach more than 20 receivers through its delivery \
                             configs and notification groups (each Slack channel in a group counts \
                             once).";
/// The refusal of a group's receivers past the limit.
const GROUP_LIMIT: &str =
    "destinations: a group reaches at most 20 receivers (each Slack channel, \
                           webhook URL, iMessage recipient, phone number and PagerDuty destination counts once)";

fn get(path: &str) -> Value {
    json!({"method": "GET", "path": path})
}

#[tokio::test]
async fn no_refusal_repeats_a_secret_of_the_kind() {
    let pagers = Arc::new(Pagers::default());
    let with_key = |key: &str| pager_with("checkout", key, &[SYNTHETIC_CONTACT.to_owned()]);
    let stored = json!({
        "monitors": [stored_monitor(vec![stored_pager("checkout", "rk-checkout-01")])],
        "notificationGroups": [group("g1", vec![stored_pager("checkout", "rk-checkout-01")])],
    });
    let mut early_create = new_monitor(vec![with_key(SYNTHETIC_KEY)], vec![]);
    early_create["forSeconds"] = json!(-1);
    let as_text = |body: &Value| {
        json!({"method": "POST", "path": "/api/monitors/",
               "headers": {"content-type": "text/plain"}, "body": body.to_string()})
    };
    // Each body holds the secrets; each is refused by the pager's own check (whose words repeat the
    // key it refuses), by a problem of the body found before it (which repeats the whole body), or
    // by a body sent as text (repeated whole).
    let requests = [
        post(
            "/api/monitors/",
            new_monitor(vec![with_key(MALFORMED_KEY)], vec![]),
        ),
        post("/api/monitors/", early_create.clone()),
        as_text(&early_create),
        put(
            "/api/monitors/m-errors",
            json!({"deliveryConfigs": [with_key(MALFORMED_KEY)]}),
        ),
        put(
            "/api/monitors/m-errors",
            json!({"sourceType": "condition", "deliveryConfigs": [with_key(SYNTHETIC_KEY)]}),
        ),
        post(
            "/api/notification-groups/",
            json!({"name": "On-call", "destinations": [with_key(MALFORMED_KEY)]}),
        ),
        post(
            "/api/notification-groups/",
            json!({"name": "", "destinations": [with_key(SYNTHETIC_KEY)]}),
        ),
        patch(
            "/api/notification-groups/g1",
            json!({"destinations": [with_key(MALFORMED_KEY)]}),
        ),
        patch(
            "/api/notification-groups/g1",
            json!({"name": " ", "destinations": [with_key(SYNTHETIC_KEY)]}),
        ),
    ];
    for request in requests {
        let (status, body) = answer_text(
            Some(pagers.clone()),
            GroupTests::new(Arc::new(Webhooks::default())),
            stored.clone(),
            json!([]),
            request.clone(),
        )
        .await;
        assert_eq!(status, 422, "{request}: {body}");
        for secret in [SYNTHETIC_KEY, MALFORMED_KEY, SYNTHETIC_CONTACT] {
            assert!(!body.contains(secret), "{request} repeats {secret}: {body}");
        }
    }

    // Monitor create 422s are input-free: neither the malformed key nor the submitted body is repeated.
    let (_, refused) = answer(
        Some(pagers),
        Arc::new(Webhooks::default()),
        json!({}),
        json!([]),
        post(
            "/api/monitors/",
            new_monitor(vec![pager("checkout", MALFORMED_KEY)], vec![]),
        ),
    )
    .await;
    assert_eq!(first_message(&refused), "Invalid value.");
    assert!(refused["detail"][0].get("input").is_none(), "{refused}");
    assert!(!refused.to_string().contains(MALFORMED_KEY), "{refused}");
}

#[tokio::test]
async fn a_monitor_without_groups_counts_its_own_receivers() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let ask = |stored: Value, steps: Value, request: Value| {
        answer(
            Some(pagers.clone()),
            webhooks.clone(),
            stored,
            steps,
            request,
        )
    };
    // A pager that pages 20 contacts reaches 21 receivers with its service; at 19 contacts, 20. A
    // contact listed twice, or a second pager of the same service, is the same receiver.
    let over = vec![pager_with("checkout", "rk-checkout-01", &contacts(20))];
    let at_limit = vec![pager_with("checkout", "rk-checkout-01", &contacts(19))];
    let mut twice = contacts(19);
    twice.extend(contacts(19));
    let repeated = vec![
        pager_with("checkout", "rk-checkout-01", &twice),
        pager_with("checkout", "rk-checkout-02", &contacts(5)),
    ];

    let create = post("/api/monitors/", new_monitor(over.clone(), vec![]));
    let (status, refused) = ask(json!({}), json!([]), create.clone()).await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"], MONITOR_LIMIT);
    let (status, listed) = ask(
        json!({}),
        json!([{"request": create, "status": 400}]),
        get("/api/monitors/"),
    )
    .await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["monitors"], json!([]));
    for delivery in [&at_limit, &repeated] {
        let (status, created) = ask(
            json!({}),
            json!([]),
            post("/api/monitors/", new_monitor(delivery.clone(), vec![])),
        )
        .await;
        assert_eq!(status, 201, "{created}");
    }

    // An update with no groups, before or after (sent empty or not sent).
    let stored =
        json!({"monitors": [stored_monitor(vec![stored_pager("checkout", "rk-checkout-01")])]});
    let unchanged = json!([{"type": "pager", "repeatIntervalSeconds": null,
                            "config": {"service": "checkout", "routing_key": MASK, "key_hint": "01"}}]);
    for body in [
        json!({"deliveryConfigs": over}),
        json!({"deliveryConfigs": over, "notificationGroupIds": []}),
    ] {
        let update = put("/api/monitors/m-errors", body);
        let (status, refused) = ask(stored.clone(), json!([]), update.clone()).await;
        assert_eq!(status, 400, "{refused}");
        assert_eq!(refused["detail"], MONITOR_LIMIT);
        let (status, read) = ask(
            stored.clone(),
            json!([{"request": update, "status": 400}]),
            get("/api/monitors/m-errors"),
        )
        .await;
        assert_eq!(status, 200, "{read}");
        assert_eq!(read["deliveryConfigs"], unchanged);
        assert_eq!(read["updatedAt"], "2026-11-01T10:00:00Z");
    }
    for delivery in [at_limit, repeated] {
        let (status, updated) = ask(
            stored.clone(),
            json!([]),
            put(
                "/api/monitors/m-errors",
                json!({"deliveryConfigs": delivery}),
            ),
        )
        .await;
        assert_eq!(status, 200, "{updated}");
    }
}

#[tokio::test]
async fn a_group_counts_its_receivers_with_the_hidden_values_put_back() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let ask = |steps: Value, request: Value| {
        // An unattached group whose one pager reaches 20 receivers: its service and 19 hidden
        // contacts.
        let stored = json!({"notificationGroups": [group(
            "g1",
            vec![stored_pager_with("checkout", "rk-checkout-01", &contacts(19))],
        )]});
        answer(
            Some(pagers.clone()),
            webhooks.clone(),
            stored,
            steps,
            request,
        )
    };
    let read = get("/api/notification-groups/g1");
    let (status, shown) = ask(json!([]), read.clone()).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["destinations"][0]["config"]["contacts"], MASK);

    // Sent back as read, with one more receiver: two receivers as sent, 21 once the contacts are put
    // back under the guard.
    let mut grown = shown["destinations"].clone();
    grown
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "webhook", "config": {"url": "https://hooks.example.com/new"}}));
    let update = patch(
        "/api/notification-groups/g1",
        json!({"destinations": grown}),
    );
    let (status, refused) = ask(json!([]), update.clone()).await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["detail"], GROUP_LIMIT);
    let (status, after) = ask(json!([{"request": update, "status": 422}]), read).await;
    assert_eq!(status, 200, "{after}");
    assert_eq!(after, shown);

    // Sent back as read: the same 20 receivers.
    let (status, kept) = ask(
        json!([]),
        patch(
            "/api/notification-groups/g1",
            json!({"destinations": shown["destinations"]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{kept}");
    assert_eq!(kept["destinations"], shown["destinations"]);
}

#[tokio::test]
async fn a_group_resolves_an_alias_before_it_counts_and_stores_it() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    let ask = |stored: Value, steps: Value, request: Value| {
        answer(
            Some(pagers.clone()),
            webhooks.clone(),
            stored,
            steps,
            request,
        )
    };
    // The alias and the service it names, each with the same 19 contacts: 21 receivers as sent, 20
    // once the alias is resolved.
    let create = post(
        "/api/notification-groups/",
        json!({"name": "On-call", "destinations": [
            pager_with("@checkout-oncall", "rk-checkout-01", &contacts(19)),
            pager_with("checkout", "rk-checkout-02", &contacts(19)),
        ]}),
    );
    let (status, created) = ask(json!({}), json!([]), create.clone()).await;
    assert_eq!(status, 201, "{created}");
    for destination in created["destinations"].as_array().unwrap() {
        assert_eq!(destination["config"]["service"], "checkout");
    }
    // Its test pages the service once, with the first destination's key.
    let (status, tested) = ask(
        json!({}),
        json!([{"request": create, "status": 201}]),
        post("/api/notification-groups/{0:/id}/test", json!(null)),
    )
    .await;
    assert_eq!(status, 200, "{tested}");
    assert_eq!(
        tested["results"],
        json!([{"type": "pager", "target": "checkout", "ok": true, "error": null,
                "errorCode": null}])
    );
    assert_eq!(
        *pagers.paged.lock().unwrap(),
        [("checkout".to_owned(), "rk-checkout-01".to_owned())]
    );

    // An alias nobody answers to is refused, and nothing is stored.
    let unknown = json!({"destinations": [pager("@nobody", "rk-1")]});
    let mut created_unknown = unknown.clone();
    created_unknown["name"] = json!("On-call");
    let (status, refused) = ask(
        json!({}),
        json!([]),
        post("/api/notification-groups/", created_unknown.clone()),
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(
        refused["detail"],
        json!({"code": "pager_service_unknown",
               "message": "destinations: no pager service is called @nobody."})
    );
    let (status, listed) = ask(
        json!({}),
        json!([{"request": post("/api/notification-groups/", created_unknown), "status": 400}]),
        get("/api/notification-groups/"),
    )
    .await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["groups"], json!([]));
    let stored =
        json!({"notificationGroups": [group("g1", vec![stored_pager("checkout", "rk-1")])]});
    let (_, before) = ask(
        stored.clone(),
        json!([]),
        get("/api/notification-groups/g1"),
    )
    .await;
    let update = patch("/api/notification-groups/g1", unknown);
    let (status, refused) = ask(stored.clone(), json!([]), update.clone()).await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "pager_service_unknown");
    let (_, after) = ask(
        stored,
        json!([{"request": update, "status": 400}]),
        get("/api/notification-groups/g1"),
    )
    .await;
    assert_eq!(after, before);
}

#[tokio::test(start_paused = true)]
async fn a_group_test_bounds_each_send_and_answers_in_order() {
    let pagers = Arc::new(Pagers::default());
    let webhooks = Arc::new(Webhooks::default());
    // Below the request's time limit (a minute).
    let attempt = Duration::from_millis(300);
    let mut tests = GroupTests::new(webhooks.clone());
    tests.attempt_timeout = attempt;
    let services = [
        "slow-120", "slow-60", "stall", "slow-30", "slow-90", "slow-10", "slow-150", "slow-45",
        "slow-75",
    ];
    let mut destinations = vec![json!({"type": "webhook", "repeat_interval_seconds": null,
                    "config": {"url": "https://hooks.example.com/a"}})];
    destinations.extend(
        services
            .iter()
            .map(|service| stored_pager(service, &format!("rk-{service}"))),
    );
    // The same service again, with another key; then one the pager refuses and one it takes at once.
    destinations.push(stored_pager("slow-120", "rk-second"));
    destinations.push(stored_pager("fail", "rk-fail"));
    destinations.push(stored_pager("checkout", "rk-checkout"));
    let stored = json!({"notificationGroups": [group("g-mixed", destinations)]});

    let started = tokio::time::Instant::now();
    let (status, body) = answer_text(
        Some(pagers.clone()),
        tests,
        stored,
        json!([]),
        json!({"method": "POST", "path": "/api/notification-groups/g-mixed/test"}),
    )
    .await;
    let took = started.elapsed();
    assert_eq!(status, 200, "{body}");
    let tested: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(tested["ok"], false);
    let delivered = |kind: &str, target: &str| json!({"type": kind, "target": target, "ok": true, "error": null, "errorCode": null});
    // Each receiver once, in the group's order, whenever its send finished.
    let mut expected = vec![delivered("webhook", "hooks.example.com")];
    for service in services {
        expected.push(match service {
            "stall" => json!({"type": "pager", "target": "stall", "ok": false,
                              "error": "Delivery timed out before the destination answered.",
                              "errorCode": "timeout"}),
            other => delivered("pager", other),
        });
    }
    expected.push(json!({"type": "pager", "target": "fail", "ok": false,
                         "error": "The pager refused the page.", "errorCode": "pager_refused"}));
    expected.push(delivered("pager", "checkout"));
    assert_eq!(tested["results"], json!(expected));
    assert_eq!(
        *pagers.finished.lock().unwrap(),
        [
            "fail", "checkout", "slow-10", "slow-30", "slow-45", "slow-60", "slow-75", "slow-90",
            "slow-120", "slow-150",
        ]
    );
    // The repeated service was paged once, with its first destination's key.
    let paged = pagers.paged.lock().unwrap().clone();
    assert_eq!(paged.len(), 11, "{paged:?}");
    assert!(paged.contains(&("slow-120".to_owned(), "rk-slow-120".to_owned())));
    assert!(!paged.iter().any(|(_, key)| key == "rk-second"));
    // Twelve receivers, at most ten sent to at once.
    assert_eq!(pagers.most_at_once.load(Ordering::SeqCst), 10);
    // The page that never answered was stopped at the attempt's deadline, and the answer came then.
    assert_eq!(*pagers.stall_lasted.lock().unwrap(), Some(attempt));
    assert!(
        took >= attempt && took < attempt + Duration::from_millis(50),
        "{took:?}"
    );
    for (_, key) in &paged {
        assert!(!body.contains(key.as_str()), "the answer repeats {key}");
    }
}

#[tokio::test]
async fn a_monitor_keeps_the_key_of_a_service_saved_with_spaces() {
    // Created, read, and saved back as read: the hidden key matches the stored pager of the same
    // service, whatever spaces either was saved with.
    let steps = json!([
        {"request": post("/api/monitors/",
                         new_monitor(vec![pager(" checkout ", "rk-checkout-01")], vec![])),
         "status": 201},
        {"request": get("/api/monitors/{0:/id}"), "status": 200},
    ]);
    let shown = |field: &str| json!(format!("{{1:/deliveryConfigs/0/config/{field}}}"));
    let (status, updated) = answer(
        Some(Arc::new(Pagers::default())),
        Arc::new(Webhooks::default()),
        json!({}),
        steps,
        put(
            "/api/monitors/{0:/id}",
            json!({"deliveryConfigs": [{"type": "pager", "config": {
                "service": shown("service"), "routing_key": shown("routing_key"),
                "key_hint": shown("key_hint")}}]}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(
        updated["deliveryConfigs"][0]["config"],
        json!({"service": " checkout ", "routing_key": MASK, "key_hint": "01"})
    );
}

#[tokio::test]
async fn a_group_search_reads_what_the_receivers_let_it() {
    let webhooks = Arc::new(Webhooks::default());
    let stored = json!({"notificationGroups": [
        group("g1", vec![stored_pager_with("checkout", "rk-checkout-01", &contacts(2))]),
        group("g2", vec![json!({"type": "webhook", "repeat_interval_seconds": null,
                                "config": {"url": "https://hooks.example.com/x"}})]),
    ]});
    let search = |query: &str| {
        json!({"method": "GET", "path": "/api/notification-groups/",
               "query": format!("query={query}")})
    };
    let found = |listed: &Value| -> Vec<String> {
        listed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|group| group["id"].as_str().unwrap().to_owned())
            .collect()
    };
    // The pager's service is searched; its key and contacts, hidden from readers, are not.
    for (query, groups) in [
        ("CHECKOUT", vec!["g1"]),
        ("hooks.example", vec!["g2"]),
        ("rk-checkout", vec![]),
        ("ops-1", vec![]),
        ("group", vec!["g1", "g2"]),
    ] {
        let (status, listed) = answer(
            Some(Arc::new(Pagers::default())),
            webhooks.clone(),
            stored.clone(),
            json!([]),
            search(query),
        )
        .await;
        assert_eq!(status, 200, "{listed}");
        assert_eq!(found(&listed), groups, "{query}");
    }
    // This server's own receivers read only the kinds they know.
    let (status, listed) = answer(None, webhooks, stored, json!([]), search("checkout")).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(found(&listed), Vec::<String>::new());
}
