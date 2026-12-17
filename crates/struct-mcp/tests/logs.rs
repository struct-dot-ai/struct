//! What the logs say of a change made through the MCP server: the API's request line `via=mcp` and
//! the audit line `channel=mcp`, which a header sent straight to the API cannot set; and no secret
//! in any line. Alone in its test binary, so no other test's thread caches the log lines' interest
//! before its subscriber is set.

mod support;

use std::sync::Arc;

use axum::body::Body;
use http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use support::{answer, baseline_draft, group_with_secrets, Server};

/// Log lines, as JSON, while `run` runs on this thread.
#[derive(Clone, Default)]
struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn of(&self, target: &str) -> Vec<Value> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["target"] == target)
            .collect()
    }
}

#[tokio::test]
async fn a_change_through_mcp_is_marked_and_a_header_cannot_mark_one() {
    let server = Server::start().await;
    let admin = server.admin.clone();
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_writer(move || writer.clone())
        .finish();
    let _default = tracing::subscriber::set_default(subscriber);

    let created = server
        .call(&admin, "create_notification_group", group_with_secrets())
        .await;
    assert_eq!(created["isError"], false, "{created}");
    // Straight to the API, with headers that try to say otherwise.
    let request = Request::builder()
        .method("POST")
        .uri("/api/notification-groups/")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .header("via", "mcp")
        .header("x-struct-via", "mcp")
        .body(Body::from(
            json!({"name": "By hand", "destinations": [{"type": "webhook",
                   "config": {"url": "https://hooks.example.com/by-hand"}}]})
            .to_string(),
        ))
        .unwrap();
    let (status, _) = answer(server.api.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::CREATED);

    let requests: Vec<(String, String)> = lines
        .of("struct_api::request")
        .iter()
        .map(|line| (line["route"].to_string(), line["via"].to_string()))
        .collect();
    assert_eq!(
        requests,
        [
            (
                "\"/api/notification-groups/\"".to_owned(),
                "\"mcp\"".to_owned()
            ),
            (
                "\"/api/notification-groups/\"".to_owned(),
                "\"-\"".to_owned()
            ),
        ]
    );
    let audits: Vec<String> = lines
        .of("struct_api::audit")
        .iter()
        .map(|line| line["channel"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(audits, ["mcp", "api"]);
    let tool_calls = lines.of("struct_mcp");
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0]["tool"], "create_notification_group");
    assert_eq!(tool_calls[0]["status"], 201);
    let everything = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    assert!(!everything.contains("xoxb-1-secret-token"));
    assert!(!everything.contains("whsec-signing-secret"));

    // An Observation drafted and published through MCP: each of its requests says so.
    let draft = server
        .call(
            &admin,
            "draft_observations",
            json!({"request": baseline_draft()}),
        )
        .await;
    assert_eq!(draft["isError"], false, "{draft}");
    let draft_id = draft["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let receipt = server
        .call(
            &admin,
            "publish_observations",
            json!({"draft_id": draft_id}),
        )
        .await;
    assert_eq!(receipt["isError"], false, "{receipt}");
    let observations: Vec<(String, String)> = lines
        .of("struct_api::request")
        .iter()
        .filter(|line| {
            line["route"]
                .as_str()
                .is_some_and(|route| route.starts_with("/api/observations/"))
        })
        .map(|line| (line["route"].to_string(), line["via"].to_string()))
        .collect();
    assert_eq!(
        observations,
        [
            (
                "\"/api/observations/drafts\"".to_owned(),
                "\"mcp\"".to_owned()
            ),
            (
                "\"/api/observations/drafts/{draft_id}/publish\"".to_owned(),
                "\"mcp\"".to_owned()
            ),
        ]
    );
    let tools: Vec<String> = lines
        .of("struct_mcp")
        .iter()
        .map(|line| line["tool"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        tools,
        [
            "create_notification_group",
            "draft_observations",
            "publish_observations"
        ]
    );
}
