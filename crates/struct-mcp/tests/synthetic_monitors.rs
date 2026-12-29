//! The synthetic monitor tools over the API's own routes, with stores in memory: named, taking
//! arguments and hinted as the hosted service's are. The URL's host never resolves, so no test
//! sends a request, and an address the server refuses is refused through every tool.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use struct_api::synthetic::store::SyntheticChange;

use support::Server;

const READ: [&str; 2] = ["list_synthetic_monitors", "get_synthetic_monitor"];
const ALL: [&str; 7] = [
    READ[0],
    READ[1],
    "create_synthetic_monitor",
    "update_synthetic_monitor",
    "delete_synthetic_monitor",
    "test_synthetic_monitor",
    "run_synthetic_monitor",
];
const SITE: &str = "https://checkout.example.invalid/health";
const SECRET: &str = "s3cr3t-header-value";

async fn done(server: &Server, key: &str, tool: &str, arguments: Value) -> Value {
    let result = server.call(key, tool, arguments).await;
    assert_eq!(result["isError"], false, "{tool}: {result}");
    assert!(!result.to_string().contains(SECRET), "{tool}: {result}");
    result["structuredContent"].clone()
}

/// The status and the detail of a route's refusal, which must be an error.
async fn refused(server: &Server, key: &str, tool: &str, arguments: Value) -> (u64, Value) {
    let result = server.call(key, tool, arguments).await;
    assert_eq!(result["isError"], true, "{tool}: {result}");
    assert!(!result.to_string().contains(SECRET), "{tool}: {result}");
    let answer = &result["structuredContent"];
    (
        answer["status"].as_u64().unwrap_or_default(),
        answer["error"]["detail"].clone(),
    )
}

async fn stored(server: &Server) -> usize {
    let listed = done(server, &server.admin, "list_synthetic_monitors", json!({})).await;
    listed["monitors"].as_array().unwrap().len()
}

#[tokio::test]
async fn an_agent_checks_makes_changes_runs_and_deletes_a_synthetic_monitor() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let request = json!({"url": SITE, "headers": {"X-Api-Key": SECRET}, "timeout_seconds": 1,
        "statuses": ["200"], "max_duration_ms": 900, "body_contains": "healthy"});

    // A test takes no name and stores nothing.
    let tried = done(&server, &admin, "test_synthetic_monitor", request.clone()).await;
    assert_eq!(tried["passed"], false, "{tried}");
    assert_eq!(tried["errorType"], "dns", "{tried}");
    assert_eq!(tried["attempts"], 2, "{tried}");
    assert_eq!(stored(&server).await, 0);

    // The same arguments and a name: what counts as a pass reaches the route as its assertions.
    let mut definition = request;
    definition["name"] = json!("Checkout");
    let made = done(&server, &admin, "create_synthetic_monitor", definition).await;
    let id = made["id"].as_str().unwrap().to_owned();
    assert_eq!(
        made["assertions"],
        json!({"statuses": ["200"], "maxDurationMs": 900, "bodyContains": "healthy"})
    );
    assert_eq!(made["headers"], json!({"X-Api-Key": "********"}));
    assert_eq!(made["timeoutSeconds"], 1);
    let alert = server.monitors.monitors();
    assert_eq!(alert.len(), 1);
    assert_eq!(made["alertMonitorId"], alert[0].id.as_str());

    // Only what is supplied changes; an argument given as null is not supplied.
    let change = json!({"monitor_id": id, "interval_seconds": 300, "name": null, "statuses": null,
                        "headers": {"X-Api-Key": "********"}});
    let changed = done(&server, &admin, "update_synthetic_monitor", change).await;
    assert_eq!(changed["intervalSeconds"], 300);
    assert_eq!(changed["name"], "Checkout");
    assert_eq!(changed["assertions"], made["assertions"]);
    let kept = &server.app.synthetics().unwrap().store;
    let kept = kept.get(&id).await.unwrap().unwrap().headers.unwrap();
    assert!(kept.contains(SECRET));
    // What counts as a pass is one group: one of the three replaces all of it.
    let change = json!({"monitor_id": id, "statuses": ["2xx", "304"]});
    let changed = done(&server, &admin, "update_synthetic_monitor", change).await;
    assert_eq!(
        changed["assertions"],
        json!({"statuses": ["2xx", "304"], "maxDurationMs": null, "bodyContains": null})
    );

    // A run on request answers how it went and leaves the last run as it was.
    let ran = json!({"monitor_id": id});
    let ran = done(&server, &admin, "run_synthetic_monitor", ran).await;
    assert_eq!(ran["errorType"], "dns", "{ran}");
    let reader = server
        .key(
            "api-keys",
            json!({"name": "reader", "scopes": ["monitors:read"]}),
        )
        .await;
    let one = json!({"monitor_id": id});
    let read = done(&server, &reader, "get_synthetic_monitor", one.clone()).await;
    assert_eq!(read["lastRunAt"], Value::Null, "{read}");
    let listed = done(&server, &reader, "list_synthetic_monitors", json!({})).await;
    assert_eq!(listed["monitors"], json!([read]));

    let deleted = server
        .call(&admin, "delete_synthetic_monitor", one.clone())
        .await;
    assert_eq!(deleted["isError"], false, "{deleted}");
    assert!(server.monitors.monitors()[0].deleted_at.is_some());
    let (status, _) = refused(&server, &admin, "get_synthetic_monitor", one).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn an_address_that_is_not_public_is_refused_through_every_tool() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let made = json!({"name": "Checkout", "url": SITE, "alert": false});
    let made = done(&server, &admin, "create_synthetic_monitor", made).await;
    let id = made["id"].as_str().unwrap().to_owned();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let inside = format!("http://{}/", listener.local_addr().unwrap());
    let reached = Arc::new(AtomicUsize::new(0));
    let counted = reached.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });

    for url in [
        inside.as_str(),
        "http://localhost/",
        "http://10.0.0.1/",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "https://user:password@checkout.example.invalid/",
        "file:///etc/passwd",
    ] {
        for (tool, arguments) in [
            ("test_synthetic_monitor", json!({"url": url})),
            (
                "create_synthetic_monitor",
                json!({"url": url, "name": "Inside"}),
            ),
            (
                "update_synthetic_monitor",
                json!({"url": url, "monitor_id": id}),
            ),
        ] {
            let (status, detail) = refused(&server, &admin, tool, arguments).await;
            assert_eq!(status, 400, "{tool} {url}: {detail}");
            assert_eq!(
                detail["code"], "unsafe_synthetic_monitor_url",
                "{tool} {url}"
            );
        }
    }
    let one = json!({"monitor_id": id});
    let read = done(&server, &admin, "get_synthetic_monitor", one.clone()).await;
    assert_eq!(read["url"], SITE);
    assert_eq!(stored(&server).await, 1);

    // One stored when its address was public is checked again when it is run.
    let moved = SyntheticChange {
        url: Some(inside),
        ..SyntheticChange::default()
    };
    let store = &server.app.synthetics().unwrap().store;
    store.change(&id, &moved, None).await.unwrap().unwrap();
    let ran = done(&server, &admin, "run_synthetic_monitor", one).await;
    assert_eq!(ran["passed"], false, "{ran}");
    assert_eq!(ran["errorType"], "unsafe_url", "{ran}");
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_api_key_reads_synthetic_monitors_and_changes_or_sends_nothing() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let made = json!({"name": "Checkout", "url": SITE});
    let made = done(&server, &admin, "create_synthetic_monitor", made).await;
    let id = made["id"].as_str().unwrap();
    assert_eq!(server.seen(&admin, &ALL).await, ALL);

    let scopes = json!(["monitors:read", "monitors:write"]);
    let agent = json!({"name": "agent", "scopes": scopes});
    let agent = server.key("api-keys", agent).await;
    assert_eq!(server.seen(&agent, &ALL).await, READ);
    for (tool, arguments) in [
        (
            "create_synthetic_monitor",
            json!({"name": "Other", "url": SITE}),
        ),
        (
            "update_synthetic_monitor",
            json!({"monitor_id": id, "enabled": false}),
        ),
        ("delete_synthetic_monitor", json!({"monitor_id": id})),
        ("test_synthetic_monitor", json!({"url": SITE})),
        ("run_synthetic_monitor", json!({"monitor_id": id})),
    ] {
        let (status, _) = refused(&server, &agent, tool, arguments).await;
        assert_eq!(status, 401, "{tool}");
    }
    let one = json!({"monitor_id": id});
    let read = done(&server, &agent, "get_synthetic_monitor", one.clone()).await;
    assert_eq!(read, made);
    assert_eq!(stored(&server).await, 1);

    let other = json!({"name": "other", "scopes": ["telemetry:read"]});
    let other = server.key("api-keys", other).await;
    assert!(server.seen(&other, &ALL).await.is_empty());
    for (tool, arguments) in [(READ[0], json!({})), (READ[1], one)] {
        let (status, _) = refused(&server, &other, tool, arguments).await;
        assert_eq!(status, 403, "{tool}");
    }
}

#[tokio::test]
async fn a_refused_definition_repeats_no_header() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let unsendable = format!("{SECRET}\n");
    for headers in [
        json!({"X-Private-Name": unsendable}),
        json!({"X-Private-Name": [SECRET]}),
        json!({"X-Private-Name": SECRET, "Host": SECRET}),
    ] {
        for tool in ["test_synthetic_monitor", "create_synthetic_monitor"] {
            let arguments = json!({"name": "Checkout", "url": SITE, "headers": headers});
            let result = server.call(&admin, tool, arguments).await;
            assert_eq!(result["isError"], true, "{tool}: {result}");
            let text = result.to_string();
            assert!(!text.contains(SECRET), "{tool}: {text}");
            assert!(!text.contains("X-Private-Name"), "{tool}: {text}");
        }
    }
    assert_eq!(stored(&server).await, 0);
}

#[tokio::test]
async fn the_synthetic_monitor_tools_carry_the_hosted_services_hints() {
    let server = Server::with_synthetics().await;
    let tools = server.tools(&server.admin).await;
    let hints = |name: &str| {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let hints = &tool["annotations"];
        [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ]
        .map(|hint| hints[hint].as_bool().unwrap())
    };
    for name in READ {
        assert_eq!(hints(name), [true, false, true, false], "{name}");
    }
    for name in [
        "create_synthetic_monitor",
        "test_synthetic_monitor",
        "run_synthetic_monitor",
    ] {
        assert_eq!(hints(name), [false, false, false, true], "{name}");
    }
    assert_eq!(hints("update_synthetic_monitor"), [false, true, true, true]);
    assert_eq!(
        hints("delete_synthetic_monitor"),
        [false, true, true, false]
    );
}
