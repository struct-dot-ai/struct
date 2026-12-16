//! PagerDuty notification group destinations in struct-api: create, read masking, update
//! restoration, 422 secret scrubbing, hosted service_id refusal, and POST /test.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use struct_api::conformance::{answer_in, Case, Extras};
use struct_api::group_tests::{GroupTestSender, GroupTests};
use struct_notify::slack::Message;
use struct_notify::{Delivery, Outcome, PagerDuty, Slack, Webhook};

const KEY_A: &str = "0123456789abcdef0123456789abcdef";
const KEY_B: &str = "fedcba9876543210fedcba9876543210";

#[derive(Default)]
struct RecordingSender {
    seen: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl GroupTestSender for RecordingSender {
    async fn webhook(&self, _delivery: &Delivery, _webhook: &Webhook) -> Outcome {
        Outcome::Delivered { thread: None }
    }

    async fn slack(&self, _slack: &Slack, _message: &Message) -> Outcome {
        Outcome::Delivered { thread: None }
    }

    async fn pagerduty(&self, _delivery: &Delivery, pagerduty: &PagerDuty) -> Outcome {
        self.seen.lock().unwrap().push((
            pagerduty.routing_key.expose().to_owned(),
            pagerduty.region.as_str().to_owned(),
        ));
        Outcome::Delivered { thread: None }
    }
}

async fn run(stored: Value, request: Value, sender: Option<Arc<RecordingSender>>) -> (u16, Value) {
    let case: Case = serde_json::from_value(json!({
        "name": "pagerduty test",
        "route": request["path"],
        "source": "written",
        "credential": "admin",
        "stored": stored,
        "request": request,
        "response": {"status": 200}
    }))
    .unwrap();
    let mut extras = Extras::default();
    if let Some(sender) = sender {
        extras.group_tests = Some(GroupTests::new(sender));
    }
    let answered = answer_in(&case, extras).await.unwrap();
    let body: Value = serde_json::from_slice(&answered.body).unwrap_or(Value::Null);
    (answered.status, body)
}

#[tokio::test]
async fn pagerduty_create_masks_key_and_refuses_hosted_service_id() {
    let (status, created) = run(
        json!({}),
        json!({
            "method": "POST",
            "path": "/api/notification-groups/",
            "json": {
                "name": "On-call PD",
                "destinations": [{
                    "type": "pagerduty",
                    "config": {"routingKey": KEY_A, "region": "eu", "label": "EU Pager"}
                }]
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, 201, "{created}");
    let shown_key = created["destinations"][0]["config"]["routing_key"]
        .as_str()
        .unwrap();
    assert!(shown_key.starts_with("********#"), "{shown_key}");
    assert!(!created.to_string().contains(KEY_A));

    // Hosted-only connected service_id is refused with 400 receiver_not_available.
    let (status, refused) = run(
        json!({}),
        json!({
            "method": "POST",
            "path": "/api/notification-groups/",
            "json": {
                "name": "Hosted PD",
                "destinations": [{
                    "type": "pagerduty",
                    "config": {"serviceId": "P123ABC"}
                }]
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["detail"]["code"], "receiver_not_available");

    // Bad routing key fails 422 without echoing the secret value.
    let secret_like = "my-super-secret-bad-key-value";
    let (status, invalid) = run(
        json!({}),
        json!({
            "method": "POST",
            "path": "/api/notification-groups/",
            "json": {
                "name": "Bad PD",
                "destinations": [{
                    "type": "pagerduty",
                    "config": {"routingKey": secret_like}
                }]
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, 422, "{invalid}");
    assert!(!invalid.to_string().contains(secret_like));
}

#[tokio::test]
async fn pagerduty_patch_restores_masked_key_and_test_dispatches() {
    let stored = json!({
        "notificationGroups": [{
            "id": "g-pd",
            "name": "On-call PD",
            "description": null,
            "destinations": [{
                "type": "pagerduty",
                "repeat_interval_seconds": null,
                "config": {"routing_key": KEY_A, "region": "us", "label": "Primary"}
            }],
            "createdBy": "token:admin",
            "updatedBy": "token:admin",
            "createdAt": "2026-12-08T00:00:00Z",
            "updatedAt": "2026-12-08T00:00:00Z"
        }]
    });

    // Read masked tag first.
    let (status, fetched) = run(
        stored.clone(),
        json!({"method": "GET", "path": "/api/notification-groups/g-pd"}),
        None,
    )
    .await;
    assert_eq!(status, 200, "{fetched}");
    let masked_key = fetched["destinations"][0]["config"]["routing_key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(masked_key.starts_with("********#"));

    // Updating label while echoing masked routing_key succeeds and keeps the secret hidden.
    let (status, updated) = run(
        stored.clone(),
        json!({
            "method": "PATCH",
            "path": "/api/notification-groups/g-pd",
            "json": {
                "destinations": [
                    {"type": "pagerduty", "config": {"routingKey": masked_key, "region": "us", "label": "Renamed"}},
                    {"type": "pagerduty", "config": {"routingKey": KEY_B, "region": "eu", "label": "Backup"}}
                ]
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert!(!updated.to_string().contains(KEY_A));
    assert!(!updated.to_string().contains(KEY_B));

    // Unmatched masked placeholder fails 400 pagerduty_key_required.
    let (status, bad_patch) = run(
        stored.clone(),
        json!({
            "method": "PATCH",
            "path": "/api/notification-groups/g-pd",
            "json": {
                "destinations": [
                    {"type": "pagerduty", "config": {"routingKey": "********#0000000000000000", "region": "us"}}
                ]
            }
        }),
        None,
    )
    .await;
    assert_eq!(status, 400, "{bad_patch}");
    assert_eq!(bad_patch["detail"]["code"], "pagerduty_key_required");

    // POST /test sends the real key through GroupTestSender and reports the label (not key).
    let recorder = Arc::new(RecordingSender::default());
    let (status, tested) = run(
        stored,
        json!({"method": "POST", "path": "/api/notification-groups/g-pd/test"}),
        Some(Arc::clone(&recorder)),
    )
    .await;
    assert_eq!(status, 200, "{tested}");
    assert_eq!(tested["ok"], true);
    assert_eq!(tested["results"][0]["type"], "pagerduty");
    assert_eq!(tested["results"][0]["target"], "Primary");
    assert!(!tested.to_string().contains(KEY_A));
    let calls = recorder.seen.lock().unwrap().clone();
    assert_eq!(calls, vec![(KEY_A.to_owned(), "us".to_owned())]);
}
