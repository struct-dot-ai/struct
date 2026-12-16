//! The MCP server over the API's own router, with stores in memory: both protocol eras on the one
//! endpoint, the refusals before the protocol is read (origin, key) and the SDK's (version,
//! headers), `tools/list` following what the key may call, and tools that do exactly what their
//! routes do: a notification group whose secrets go in as arguments and never come back, kept when
//! its destinations are sent back as read, a monitor made with a `monitors:write` key, and a
//! route's refusal as a tool error.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use http::request::Parts;
use http::{Request, StatusCode};
use serde_json::json;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use struct_api::error::ApiError;
use struct_api::{InstallationKeys, RouteRef, SignIn, SignedIn};
use struct_mcp::{origin, McpConfig};
use support::{
    answer, condition, group_with_secrets, modern_body, Server, AGENT_ORIGIN, LEGACY, MODERN,
};

#[tokio::test]
async fn both_protocol_eras_are_served_on_the_one_endpoint() {
    let server = Server::start().await;
    let admin = server.admin.clone();

    // 2026-07-28: discovery, then the tools, with no handshake and no session.
    let (status, discovered) = server.modern(&admin, "server/discover", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{discovered}");
    let versions = discovered["result"]["supportedVersions"]
        .as_array()
        .unwrap();
    assert!(versions.contains(&json!(MODERN)), "{discovered}");
    assert!(versions.contains(&json!(LEGACY)), "{discovered}");
    assert!(discovered["result"]["capabilities"]["tools"].is_object());
    let every = struct_mcp::tools::catalog().len();
    assert_eq!(server.tool_names(&admin).await.len(), every);

    // The initialize era: the handshake is answered without a session, and requests after it
    // carry only the version.
    let bearer = format!("Bearer {admin}");
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": LEGACY, "capabilities": {},
        "clientInfo": {"name": "an-older-client", "version": "1"}}});
    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", &bearer)
        .body(Body::from(initialize.to_string()))
        .unwrap();
    let response = server.mcp.clone().oneshot(request).await.unwrap();
    assert!(response.headers().get("mcp-session-id").is_none());
    let (status, initialized) = answer(response).await;
    assert_eq!(status, StatusCode::OK, "{initialized}");
    assert_eq!(initialized["result"]["protocolVersion"], LEGACY);
    assert_eq!(initialized["result"]["serverInfo"]["name"], "struct");
    assert!(initialized["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("model provider"));
    let (status, _) = server
        .post(
            &[
                ("authorization", bearer.as_str()),
                ("mcp-protocol-version", LEGACY),
            ],
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, listed) = server.legacy(&admin, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), every);
    let (status, called) = server
        .legacy(
            &admin,
            "tools/call",
            json!({"name": "list_notification_groups", "arguments": {}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{called}");
    assert_eq!(called["result"]["isError"], false, "{called}");

    // No stream to open and no session to end.
    for method in ["GET", "DELETE"] {
        let request = Request::builder()
            .method(method)
            .uri("/mcp")
            .header("host", "struct.example.com")
            .header("authorization", &bearer)
            .header("accept", "text/event-stream")
            .body(Body::empty())
            .unwrap();
        let response = server.mcp.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "{method}"
        );
    }
}

#[tokio::test]
async fn refusals_come_before_the_protocol_and_from_it() {
    let server = Server::start().await;
    let admin = server.admin.clone();
    let bearer = format!("Bearer {admin}");
    let list = modern_body("tools/list", json!({}));
    let modern = [
        ("mcp-protocol-version", MODERN),
        ("mcp-method", "tools/list"),
    ];

    // An origin not listed, even with the administrator key; and one listed, in another case.
    let mut headers = vec![
        ("authorization", bearer.as_str()),
        ("origin", "https://evil.example.com"),
    ];
    headers.extend(modern);
    let (status, refused) = server.post(&headers, &list).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("STRUCT_MCP_ALLOWED_ORIGINS"));
    let mut headers = vec![("origin", "https://evil.example.com")];
    headers.extend(modern);
    let (status, _) = server.post(&headers, &list).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the origin is refused before the key is read"
    );
    let mut headers = vec![
        ("authorization", bearer.as_str()),
        ("origin", "HTTPS://Agent.Example.com:443"),
    ];
    headers.extend(modern);
    let (status, listed) = server.post(&headers, &list).await;
    assert_eq!(status, StatusCode::OK, "{listed}");

    // No key, a key the installation does not have, and an ingest key.
    let (status, refused) = server.post(&modern, &list).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{refused}");
    let unknown = format!("Bearer {}", struct_api::auth::keys::new_api_key());
    let mut headers = vec![("authorization", unknown.as_str())];
    headers.extend(modern);
    let (status, _) = server.post(&headers, &list).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let ingest = server.key("ingest-keys", json!({"name": "sdk"})).await;
    let ingest = format!("Bearer {ingest}");
    let mut headers = vec![("authorization", ingest.as_str())];
    headers.extend(modern);
    let (status, refused) = server.post(&headers, &list).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("ingest key"));

    // A version the server does not speak.
    let (status, refused) = server
        .post(
            &[
                ("authorization", bearer.as_str()),
                ("mcp-protocol-version", "1999-01-01"),
            ],
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let mut unspoken = list.clone();
    unspoken["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("1999-01-01");
    let (status, refused) = server
        .post(
            &[
                ("authorization", bearer.as_str()),
                ("mcp-protocol-version", "1999-01-01"),
                ("mcp-method", "tools/list"),
            ],
            &unspoken,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"]["code"], -32022, "{refused}");

    // Headers that contradict the body: the method, the tool's name, the version.
    let call = modern_body(
        "tools/call",
        json!({"name": "list_monitors", "arguments": {}}),
    );
    for (header, value) in [
        ("mcp-method", "tools/list"),
        ("mcp-name", "delete_monitor"),
        ("mcp-protocol-version", LEGACY),
    ] {
        let mut headers = vec![
            ("authorization", bearer.as_str()),
            ("mcp-protocol-version", MODERN),
            ("mcp-method", "tools/call"),
            ("mcp-name", "list_monitors"),
        ];
        headers.retain(|(name, _)| *name != header);
        headers.push((header, value));
        let (status, refused) = server.post(&headers, &call).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{header}: {refused}");
        assert_eq!(refused["error"]["code"], -32020, "{header}: {refused}");
    }

    // A tool the server does not have.
    let (status, refused) = server
        .modern(
            &admin,
            "tools/call",
            json!({"name": "create_api_key", "arguments": {}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{refused}");
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
}

#[tokio::test]
async fn a_key_sees_and_calls_only_what_its_routes_let_it() {
    let server = Server::start().await;
    let reader = server
        .key(
            "api-keys",
            json!({"name": "reader", "scopes": ["monitors:read"]}),
        )
        .await;
    let mut tools = server.tool_names(&reader).await;
    tools.sort();
    assert_eq!(
        tools,
        [
            "get_monitor",
            "get_monitor_firing",
            "get_monitor_timeseries",
            "list_monitor_firings",
            "list_monitor_templates",
            "list_monitors",
            "preview_monitor",
        ]
    );
    let telemetry = server
        .key(
            "api-keys",
            json!({"name": "telemetry", "scopes": ["telemetry:read"]}),
        )
        .await;
    let mut tools = server.tool_names(&telemetry).await;
    tools.sort();
    assert_eq!(
        tools,
        ["condition_guide", "describe_telemetry", "query_telemetry"]
    );

    // A tool the list does not offer is refused by its route, as the route refuses the key: an
    // API key without the scope with 403, and on a route of the administrator key with 401.
    let refused = server
        .call(
            &reader,
            "create_monitor",
            json!({"name": "m", "source_type": "condition", "source_config": {"condition": condition()}}),
        )
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(refused["structuredContent"]["status"], 403, "{refused}");
    let refused = server
        .call(&reader, "list_notification_groups", json!({}))
        .await;
    assert_eq!(refused["structuredContent"]["status"], 401, "{refused}");
    assert!(server.monitors.monitors().is_empty());
}

#[tokio::test]
async fn secrets_go_in_as_arguments_and_never_come_back() {
    let server = Server::start().await;
    let admin = server.admin.clone();

    let created = server
        .call(&admin, "create_notification_group", group_with_secrets())
        .await;
    assert_eq!(created["isError"], false, "{created}");
    let text = created.to_string();
    assert!(!text.contains("xoxb-1-secret-token"), "{text}");
    assert!(!text.contains("whsec-signing-secret"), "{text}");
    assert!(!text.contains("0123456789abcdef0123456789abcdef"), "{text}");
    let group = &created["structuredContent"];
    let id = group["id"].as_str().unwrap().to_owned();
    assert_eq!(group["destinations"][0]["config"]["bot_token"], "********");
    assert_eq!(
        group["destinations"][1]["config"]["hmac_secret"],
        "********"
    );
    assert!(group["destinations"][2]["config"]["routing_key"]
        .as_str()
        .unwrap()
        .starts_with("********#"));
    let stored = server.monitors.groups();
    assert_eq!(
        stored[0].destinations[0]["config"]["bot_token"],
        "xoxb-1-secret-token"
    );
    assert_eq!(stored[0].created_by, stored[0].updated_by);

    // Sent back as read, with a change of name: the stored secrets stay.
    let read = server
        .call(&admin, "get_notification_group", json!({"group_id": id}))
        .await;
    let read = &read["structuredContent"];
    let updated = server
        .call(
            &admin,
            "update_notification_group",
            json!({"group_id": id, "name": "Paging", "destinations": read["destinations"],
                   "expected_updated_at": read["updatedAt"]}),
        )
        .await;
    assert_eq!(updated["isError"], false, "{updated}");
    assert_eq!(updated["structuredContent"]["name"], "Paging");
    let stored = server.monitors.groups();
    assert_eq!(
        stored[0].destinations[0]["config"]["bot_token"],
        "xoxb-1-secret-token"
    );
    assert_eq!(
        stored[0].destinations[1]["config"]["hmac_secret"],
        "whsec-signing-secret"
    );
    assert_eq!(
        stored[0].destinations[2]["config"]["routing_key"],
        "0123456789abcdef0123456789abcdef"
    );

    // A Slack channel's name is refused, as the route refuses it; the answer repeats no secret.
    let mut named = group_with_secrets();
    named["name"] = json!("By name");
    named["destinations"][0]["config"]["channel"] = json!("#alerts");
    let refused = server
        .call(&admin, "create_notification_group", named)
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(refused["structuredContent"]["status"], 400, "{refused}");
    assert_eq!(
        refused["structuredContent"]["error"]["detail"]["code"],
        "slack_channel_id_required"
    );
    assert!(!refused.to_string().contains("xoxb-1-secret-token"));
}

#[tokio::test]
async fn a_monitor_is_made_and_read_through_its_routes() {
    let server = Server::start().await;
    let admin = server.admin.clone();
    let group = server
        .call(&admin, "create_notification_group", group_with_secrets())
        .await;
    let group_id = group["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let writer = server
        .key(
            "api-keys",
            json!({"name": "agent", "scopes": ["monitors:read", "monitors:write"]}),
        )
        .await;

    let created = server
        .call(
            &writer,
            "create_monitor",
            json!({"name": "Checkout errors", "source_type": "condition",
                   "source_config": {"condition": condition()}, "severity": "critical",
                   "notification_group_ids": [group_id]}),
        )
        .await;
    assert_eq!(created["isError"], false, "{created}");
    let monitor_id = created["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let stored = server.monitors.monitors();
    assert_eq!(stored.len(), 1);
    assert!(stored[0]
        .created_by
        .as_deref()
        .unwrap()
        .starts_with("token:"));

    let listed = server
        .call(&writer, "list_monitors", json!({"q": "checkout"}))
        .await;
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(
        listed["structuredContent"]["monitors"][0]["id"],
        monitor_id.as_str()
    );
    let firings = server
        .call(
            &writer,
            "list_monitor_firings",
            json!({"monitor_id": monitor_id, "limit": 5}),
        )
        .await;
    assert_eq!(firings["isError"], false, "{firings}");

    // A route's refusal is the tool's error, with the route's status and answer.
    let missing = server
        .call(
            &writer,
            "get_monitor",
            json!({"monitor_id": "no-such-monitor"}),
        )
        .await;
    assert_eq!(missing["isError"], true, "{missing}");
    assert_eq!(missing["structuredContent"]["status"], 404, "{missing}");
    // An argument the path needs, missing.
    let incomplete = server.call(&writer, "get_monitor", json!({})).await;
    assert_eq!(incomplete["isError"], true, "{incomplete}");
    assert_eq!(
        incomplete["content"][0]["text"],
        "get_monitor needs monitor_id."
    );
    // An ID that would reach another route: a word of that route's path, or a `/`, which the API
    // decodes before it finds the route.
    let admin = server.admin.clone();
    for (key, tool, arguments) in [
        (&writer, "get_monitor", json!({"monitor_id": "firings"})),
        (
            &admin,
            "delete_monitor",
            json!({"monitor_id": format!("{monitor_id}/silence")}),
        ),
        (
            &admin,
            "delete_notification_group",
            json!({"group_id": "x/move-and-delete"}),
        ),
    ] {
        let refused = server.call(key, tool, arguments).await;
        assert_eq!(refused["isError"], true, "{refused}");
        assert!(refused["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("takes IDs as the API gives them"));
    }
    assert_eq!(server.monitors.monitors().len(), 1);
    assert!(server.monitors.silences().is_empty());
}

#[test]
fn every_tool_reaches_its_own_route() {
    for tool in struct_mcp::tools::catalog() {
        let sample = tool
            .path
            .split('/')
            .map(|part| if part.starts_with('{') { "x" } else { part })
            .collect::<Vec<_>>()
            .join("/");
        let route = struct_api::route_for(&tool.method, &sample)
            .unwrap_or_else(|| panic!("{} reaches no route", tool.name));
        assert_eq!(route.template, tool.path, "{}", tool.name);
    }
}

#[tokio::test]
async fn a_listed_origin_gets_what_its_browser_needs() {
    let server = Server::start().await;
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("origin", AGENT_ORIGIN)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization, content-type, mcp-protocol-version, mcp-method",
        )
        .body(Body::empty())
        .unwrap();
    let response = server.mcp.clone().oneshot(preflight).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let headers = response.headers();
    assert_eq!(headers["access-control-allow-origin"], AGENT_ORIGIN);
    assert_eq!(headers["access-control-allow-methods"], "POST");
    assert_eq!(
        headers["access-control-allow-headers"],
        "authorization, content-type, mcp-protocol-version, mcp-method"
    );
    let bearer = format!("Bearer {}", server.admin);
    let request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("origin", AGENT_ORIGIN)
        .header("authorization", &bearer)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", "tools/list")
        .body(Body::from(modern_body("tools/list", json!({})).to_string()))
        .unwrap();
    let response = server.mcp.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        AGENT_ORIGIN
    );
    // Another origin's preflight is refused, without the headers a browser would need.
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("origin", "https://evil.example.com")
        .body(Body::empty())
        .unwrap();
    let response = server.mcp.clone().oneshot(preflight).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response
        .headers()
        .get("access-control-allow-origin")
        .is_none());
}

#[test]
fn origins_are_compared_with_their_ports() {
    assert_eq!(
        origin("https://Agent.Example.com").unwrap(),
        "https://agent.example.com:443"
    );
    assert_eq!(
        origin("http://localhost:3000/").unwrap(),
        "http://localhost:3000"
    );
    assert_eq!(origin(" http://[::1] ").unwrap(), "http://[::1]:80");
    for not_an_origin in [
        "agent.example.com",
        "https://",
        "https://a.example.com/path",
        "https://user@a.example.com",
        "null",
        "",
    ] {
        assert_eq!(origin(not_an_origin), None, "{not_an_origin}");
    }
}

#[tokio::test]
async fn each_tool_carries_the_hosted_services_hints() {
    let server = Server::start().await;
    let (status, listed) = server
        .modern(&server.admin.clone(), "tools/list", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let hints = |name: &str| {
        let tool = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()
            .clone();
        let annotations = &tool["annotations"];
        [
            annotations["readOnlyHint"].clone(),
            annotations["destructiveHint"].clone(),
            annotations["idempotentHint"].clone(),
            annotations["openWorldHint"].clone(),
        ]
    };
    assert_eq!(
        hints("list_monitors"),
        [json!(true), json!(false), json!(true), json!(false)]
    );
    assert_eq!(
        hints("create_monitor"),
        [json!(false), json!(false), json!(false), json!(true)]
    );
    assert_eq!(
        hints("update_monitor"),
        [json!(false), json!(true), json!(true), json!(true)]
    );
    assert_eq!(
        hints("silence_monitor"),
        [json!(false), json!(true), json!(false), json!(false)]
    );
    assert_eq!(
        hints("test_notification_group"),
        [json!(false), json!(false), json!(false), json!(true)]
    );
    assert_eq!(
        hints("update_notification_group"),
        [json!(false), json!(true), json!(true), json!(true)]
    );
}

/// A sign-in that waits for its gate before it checks the key, as a key store that does not answer.
struct Held {
    keys: InstallationKeys,
    gate: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl SignIn for Held {
    async fn sign_in(&self, route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError> {
        let _pass = self.gate.acquire().await.expect("the gate stays open");
        self.keys.sign_in(route, request).await
    }
}

fn listing(key: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", "tools/list")
        .body(Body::from(modern_body("tools/list", json!({})).to_string()))
        .unwrap()
}

#[tokio::test]
async fn a_key_store_that_does_not_answer_holds_no_more_than_the_limit() {
    let server = Server::start().await;
    let gate = Arc::new(Semaphore::new(0));
    let mcp = struct_mcp::router(
        server.api.clone(),
        Held {
            keys: InstallationKeys::new(server.app.clone()),
            gate: gate.clone(),
        },
        McpConfig {
            max_in_flight: 1,
            request_timeout: Duration::from_millis(500),
            ..McpConfig::default()
        },
    );

    // The one place goes to a request whose key's check waits.
    let first = tokio::spawn(mcp.clone().oneshot(listing(&server.admin)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Another, with a key the installation does not have, is refused at once, before its check.
    let started = Instant::now();
    let unknown = struct_api::auth::keys::new_api_key();
    let response = mcp.clone().oneshot(listing(&unknown)).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "1");
    assert!(started.elapsed() < Duration::from_millis(250));
    // The first is stopped at the deadline, and its place is free again.
    let (status, stopped) = answer(first.await.unwrap().unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{stopped}");
    assert_eq!(stopped["error"]["message"], "Request timed out");
    // Once keys are checked again, a limit of one still lists the tools and runs one: the tool's
    // call to its route takes one of the API's places, not the endpoint's.
    gate.add_permits(1000);
    let (status, listed) = answer(mcp.clone().oneshot(listing(&server.admin)).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let call = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "struct.example.com")
        .header("authorization", format!("Bearer {}", server.admin))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", "tools/call")
        .header("mcp-name", "list_notification_groups")
        .body(Body::from(
            modern_body(
                "tools/call",
                json!({"name": "list_notification_groups", "arguments": {}}),
            )
            .to_string(),
        ))
        .unwrap();
    let (status, called) = answer(mcp.oneshot(call).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{called}");
    assert_eq!(called["result"]["isError"], false, "{called}");
}
