//! A notification group's test sends ten destinations at once and starts the next one whenever any
//! send finishes, as the hosted dispatch's semaphore does: one slow destination does not hold the
//! eleventh back. The answers keep the destinations' order.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use struct_api::conformance::{answer_in, Case, Extras};
use struct_api::group_tests::{GroupTestSender, GroupTests};
use struct_notify::slack::Message;
use struct_notify::{Delivery, Outcome, Slack, Webhook};
use tokio::sync::Notify;

/// The first destination's send waits until the eleventh's has started.
struct HeldFirst {
    eleventh_started: Notify,
}

#[async_trait]
impl GroupTestSender for HeldFirst {
    async fn webhook(&self, _delivery: &Delivery, webhook: &Webhook) -> Outcome {
        if webhook.url.starts_with("https://hook-1.") {
            self.eleventh_started.notified().await;
        } else if webhook.url.starts_with("https://hook-11.") {
            self.eleventh_started.notify_one();
        }
        Outcome::Delivered { thread: None }
    }

    async fn slack(&self, _slack: &Slack, _message: &Message) -> Outcome {
        Outcome::Delivered { thread: None }
    }
}

#[tokio::test]
async fn a_slow_destination_does_not_hold_the_eleventh_back() {
    let destinations: Vec<Value> = (1..=11)
        .map(|n| {
            json!({"type": "webhook", "repeat_interval_seconds": null,
                   "config": {"url": format!("https://hook-{n}.example.com/x")}})
        })
        .collect();
    let case: Case = serde_json::from_value(json!({
        "name": "eleven destinations", "route": "POST /api/notification-groups/{group_id}/test",
        "source": "written", "credential": "admin",
        "stored": {"notificationGroups": [{
            "id": "g-big", "name": "Everyone", "description": null, "destinations": destinations,
            "createdBy": "token:admin", "updatedBy": "token:admin",
            "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-11-01T10:00:00Z"}]},
        "request": {"method": "POST", "path": "/api/notification-groups/g-big/test"},
        "response": {"status": 200},
    }))
    .expect("a case");
    let sender = Arc::new(HeldFirst {
        eleventh_started: Notify::new(),
    });
    let extras = Extras {
        group_tests: Some(GroupTests::new(sender)),
        ..Extras::default()
    };
    let answer = tokio::time::timeout(Duration::from_secs(10), answer_in(&case, extras))
        .await
        .expect("the eleventh send started while the first still waited")
        .expect("an answer");
    assert_eq!(answer.status, 200);
    let body = answer.json().expect("JSON");
    let targets: Vec<&str> = body["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|result| result["target"].as_str().unwrap_or_default())
        .collect();
    let expected: Vec<String> = (1..=11).map(|n| format!("hook-{n}.example.com")).collect();
    assert_eq!(
        targets, expected,
        "the answers keep the destinations' order: {body}"
    );
    assert_eq!(body["ok"], true);
}
