//! The synthetic monitor tools over the API's own routes, with stores in memory. The URL's host
//! never resolves, so only the test with an endpoint of its own sends a request, and an address the
//! server refuses is refused through every tool. What a failed create or update leaves behind is what
//! the tools' descriptions say, and an endpoint that never answers holds no place past its deadline.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde_json::{json, Value};
use struct_api::synthetic::store::{
    Expected, MemorySyntheticStore, RunRecord, SyntheticChange, SyntheticRecord, SyntheticStore,
    SyntheticStoreError,
};
use struct_api::synthetic::Synthetics;
use struct_api::{router, InstallationKeys, Limits};
use struct_mcp::McpConfig;
use struct_notify::outbound::JobHttp;
use struct_notify::Network;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
async fn each_synthetic_monitor_tool_says_whether_it_changes_or_sends_anything() {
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

/// What a tool says about itself.
async fn description(server: &Server, name: &str) -> String {
    let tools = server.tools(&server.admin).await;
    let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
    tool["description"].as_str().unwrap().to_owned()
}

/// The alerts that are not deleted: each one's id, name and condition.
fn alerts(server: &Server) -> Vec<(String, String, String)> {
    let kept = server.monitors.monitors().into_iter();
    kept.filter(|alert| alert.deleted_at.is_none())
        .map(|alert| (alert.id, alert.name, alert.source_config.to_string()))
        .collect()
}

/// A store that refuses one of its writes, as a database that fails does.
#[derive(Default)]
struct Failing {
    kept: MemorySyntheticStore,
    /// `remove`, or `link` for the change that names the alert.
    fails: Mutex<&'static str>,
}

type Stored<T> = Result<T, SyntheticStoreError>;

impl Failing {
    fn write(&self, name: &str) -> Stored<()> {
        if *self.fails.lock().unwrap() == name {
            return Err(SyntheticStoreError::Failed("the test failed it".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl SyntheticStore for Failing {
    async fn list(&self, enabled_only: bool) -> Stored<Vec<SyntheticRecord>> {
        self.kept.list(enabled_only).await
    }

    async fn get(&self, id: &str) -> Stored<Option<SyntheticRecord>> {
        self.kept.get(id).await
    }

    async fn add(&self, record: SyntheticRecord, limit: usize) -> Stored<SyntheticRecord> {
        self.kept.add(record, limit).await
    }

    async fn change(
        &self,
        id: &str,
        change: &SyntheticChange,
        expecting: Option<&Expected>,
    ) -> Stored<Option<SyntheticRecord>> {
        if change.alert_monitor_id.is_some() {
            self.write("link")?;
        }
        self.kept.change(id, change, expecting).await
    }

    async fn remove(&self, id: &str) -> Stored<bool> {
        self.write("remove")?;
        self.kept.remove(id).await
    }

    async fn due(&self, at: DateTime<Utc>) -> Stored<Vec<SyntheticRecord>> {
        self.kept.due(at).await
    }

    async fn claim(
        &self,
        id: &str,
        due_at: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Stored<Option<SyntheticRecord>> {
        self.kept.claim(id, due_at, until).await
    }

    async fn record_run(&self, id: &str, run: &RunRecord) -> Stored<Option<i64>> {
        self.kept.record_run(id, run).await
    }
}

#[tokio::test]
async fn a_failed_create_leaves_what_its_description_says_and_can_be_finished() {
    let store = Arc::new(Failing::default());
    let server = Server::with_these_synthetics(Synthetics {
        store: store.clone(),
        ..Synthetics::in_memory()
    })
    .await;
    let admin = server.admin.clone();
    let create = "create_synthetic_monitor";
    let said = description(&server, create).await;
    assert!(said.contains("can stay with no alert linked"), "{said}");
    assert!(
        said.contains("Correct any input the error names first"),
        "{said}"
    );

    // Which write fails after the synthetic monitor is stored, and whether it stays.
    for (fails, alerts_down, groups, status, stays) in [
        ("", false, json!(["no-such-group"]), 400, false),
        ("link", false, json!([]), 500, false),
        ("remove", false, json!(["no-such-group"]), 400, true),
        ("", true, json!([]), 500, true),
    ] {
        let case = format!("{fails:?}, alerts down: {alerts_down}");
        *store.fails.lock().unwrap() = fails;
        server.monitors.set_unavailable(alerts_down);
        let mut definition = json!({"name": "Checkout", "url": SITE});
        definition["notification_group_ids"] = groups;
        let (answered, detail) = refused(&server, &admin, create, definition.clone()).await;
        assert_eq!(answered, status, "{case}: {detail}");
        *store.fails.lock().unwrap() = "";
        server.monitors.set_unavailable(false);
        assert_eq!(alerts(&server), [], "{case}");
        let listed = done(&server, &admin, "list_synthetic_monitors", json!({})).await;
        let kept = listed["monitors"].as_array().unwrap();
        assert_eq!(kept.len(), usize::from(stays), "{case}");
        let Some(kept) = kept.first() else {
            continue;
        };
        assert_eq!(kept["name"], "Checkout");
        assert_eq!(kept["enabled"], true);
        assert_eq!(kept["alertMonitorId"], Value::Null);

        // It holds its name. An update gives it the alert it lacks, and a delete removes both.
        let again = json!({"name": "Checkout", "url": SITE});
        let (answered, detail) = refused(&server, &admin, create, again).await;
        assert_eq!(answered, 409, "{case}");
        assert_eq!(detail["code"], "synthetic_monitor_name_taken", "{case}");
        let mut alert = json!({"monitor_id": kept["id"], "alert": true});
        if status == 400 {
            alert["notification_group_ids"] = definition["notification_group_ids"].clone();
            let update = refused(&server, &admin, "update_synthetic_monitor", alert.clone());
            assert_eq!(update.await.0, 400, "{case}");
            alert["notification_group_ids"] = json!([]);
        }
        let updated = done(&server, &admin, "update_synthetic_monitor", alert).await;
        let made = alerts(&server);
        assert_eq!(made.len(), 1, "{case}");
        assert_eq!(updated["alertMonitorId"], made[0].0.as_str(), "{case}");
        let one = json!({"monitor_id": kept["id"]});
        let gone = server.call(&admin, "delete_synthetic_monitor", one).await;
        assert_eq!(gone["isError"], false, "{case}: {gone}");
        assert_eq!((stored(&server).await, alerts(&server).len()), (0, 0));
    }
}

#[tokio::test]
async fn an_update_whose_alert_fails_is_stored_and_the_same_call_finishes_it() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let made = json!({"name": "Checkout", "url": SITE});
    let made = done(&server, &admin, "create_synthetic_monitor", made).await;
    let before = alerts(&server);
    let update = "update_synthetic_monitor";
    let change = json!({"monitor_id": made["id"], "name": "Checkout API", "interval_seconds": 300});

    server.monitors.set_unavailable(true);
    let (status, detail) = refused(&server, &admin, update, change.clone()).await;
    assert_eq!(status, 500, "{detail}");
    let said = description(&server, update).await;
    assert!(said.contains(&status.to_string()), "{said}");
    server.monitors.set_unavailable(false);
    let one = json!({"monitor_id": made["id"]});
    let read = done(&server, &admin, "get_synthetic_monitor", one).await;
    assert_eq!(read["name"], "Checkout API");
    assert_eq!(read["intervalSeconds"], 300);
    assert_eq!(alerts(&server), before);

    let finished = done(&server, &admin, update, change).await;
    assert_eq!(finished["alertMonitorId"], made["alertMonitorId"]);
    let after = alerts(&server);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].0, before[0].0);
    assert_eq!(after[0].1, "Synthetic monitor: Checkout API");
    assert_ne!(after[0].2, before[0].2);
}

#[tokio::test]
async fn an_update_its_alert_refuses_is_refused_again_until_its_input_is_corrected() {
    let server = Server::with_synthetics().await;
    let admin = server.admin.clone();
    let (create, update) = ("create_synthetic_monitor", "update_synthetic_monitor");
    let said = description(&server, update).await;
    assert!(said.contains("the same call gets the same error"), "{said}");
    let hook = json!({"type": "webhook", "config": {"url": "https://hooks.example.com/on-call"}});
    let group = json!({"name": "On call", "destinations": [hook]});
    let group = done(&server, &admin, "create_notification_group", group).await;
    // Another monitor has the name that the alert of "Taken" would get.
    let other = json!({"name": "Other", "url": SITE});
    let other = done(&server, &admin, create, other).await["alertMonitorId"].clone();
    let other = json!({"monitor_id": other, "name": "Synthetic monitor: Taken"});
    done(&server, &admin, "update_monitor", other).await;

    let groups = "notification_group_ids";
    for (status, input, wrong, right) in [
        (400, groups, json!(["no-such-group"]), json!([group["id"]])),
        (409, "name", json!("Taken"), json!("Shop")),
    ] {
        let made = json!({"name": "Checkout", "url": SITE});
        let made = done(&server, &admin, create, made).await;
        let one = json!({"monitor_id": made["id"]});
        let before = server.monitors.monitors();
        let mut change = json!({"monitor_id": made["id"], "name": "Shop", "interval_seconds": 300});
        change[input] = wrong;
        for _ in 0..2 {
            let (answered, detail) = refused(&server, &admin, update, change.clone()).await;
            assert_eq!(answered, status, "{detail}");
            let read = done(&server, &admin, "get_synthetic_monitor", one.clone()).await;
            assert_eq!(read["name"], change["name"]);
            assert_eq!(read["intervalSeconds"], 300);
            assert_eq!(server.monitors.monitors(), before);
        }
        change[input] = right;
        done(&server, &admin, update, change.clone()).await;
        let after = server.monitors.monitors();
        assert_eq!(after.len(), before.len());
        let changed: Vec<_> = after
            .iter()
            .filter(|alert| !before.contains(alert))
            .collect();
        assert_eq!(changed.len(), 1);
        assert_eq!(made["alertMonitorId"], changed[0].id.as_str());
        assert_eq!(changed[0].name, "Synthetic monitor: Shop");
        let sent = change.get(groups).cloned().unwrap_or(json!([]));
        assert_eq!(json!(changed[0].notification_group_ids), sent);
        done(&server, &admin, "delete_synthetic_monitor", one).await;
    }
}

/// An endpoint on loopback: `/ok` answers 200, and any other path never answers. How many
/// connections it has taken, and how many of them are open.
async fn endpoint() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (taken, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let counts = (taken.clone(), open.clone());
    tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            counts.0.fetch_add(1, Ordering::SeqCst);
            counts.1.fetch_add(1, Ordering::SeqCst);
            let open = counts.1.clone();
            tokio::spawn(async move {
                let mut sent = [0; 4096];
                while matches!(connection.read(&mut sent).await, Ok(1..)) {
                    if sent.starts_with(b"GET /ok ") {
                        let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                        connection.write_all(ok).await.unwrap();
                    }
                }
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (base, taken, open)
}

#[tokio::test]
async fn an_endpoint_that_never_answers_times_out_and_holds_no_place() {
    let (base, taken, open) = endpoint().await;
    let loopback = vec!["127.0.0.1".parse::<Network>().unwrap()];
    let server = Server::with_these_synthetics(Synthetics {
        http: JobHttp::new(loopback, None).unwrap(),
        ..Synthetics::in_memory()
    })
    .await;
    let admin = server.admin.clone();
    let test = "test_synthetic_monitor";
    let slow = json!({"url": format!("{base}/slow"), "timeout_seconds": 1});
    let mut made = slow.clone();
    made["name"] = json!("Slow");
    let made = done(&server, &admin, "create_synthetic_monitor", made).await;
    let one = json!({"monitor_id": made["id"]});

    // Two attempts of a second each, of a definition and of a stored one.
    for (tool, arguments) in [(test, &slow), ("run_synthetic_monitor", &one)] {
        let (before, started) = (taken.load(Ordering::SeqCst), Instant::now());
        let ran = done(&server, &admin, tool, arguments.clone()).await;
        let took = started.elapsed();
        assert_eq!(ran["passed"], false, "{tool}: {ran}");
        assert_eq!(ran["errorType"], "timeout", "{tool}: {ran}");
        assert_eq!(ran["attempts"], 2, "{tool}: {ran}");
        assert!(took >= Duration::from_secs(2), "{tool}: {took:?}");
        assert!(took < Duration::from_secs(10), "{tool}: {took:?}");
        assert_eq!(taken.load(Ordering::SeqCst) - before, 2, "{tool}");
    }

    // One place, and a deadline before the first attempt's own. The server gives the endpoint and
    // the API one deadline; the API's is a little later here, so the endpoint's always answers.
    let deadline = Duration::from_millis(500);
    let limits = Limits {
        request_timeout: deadline + Duration::from_millis(100),
        max_in_flight: 1,
        ..Limits::default()
    };
    let api = router(InstallationKeys::new(server.app.clone()), limits);
    let config = McpConfig {
        request_timeout: deadline,
        max_in_flight: 1,
        ..McpConfig::default()
    };
    let keys = InstallationKeys::new(server.app.clone());
    let mcp = struct_mcp::router(api.clone(), keys, config);
    let short = Server { api, mcp, ..server };
    let before = taken.load(Ordering::SeqCst);
    let run = json!({"name": "run_synthetic_monitor", "arguments": one});
    let (stopped, (busy, waited)) = tokio::join!(short.modern(&admin, "tools/call", run), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        let refused = short.modern(&admin, "tools/list", json!({})).await;
        (refused, started.elapsed())
    });
    assert_eq!(stopped.0, StatusCode::SERVICE_UNAVAILABLE, "{}", stopped.1);
    assert_eq!(stopped.1["error"]["message"], "Request timed out");
    assert_eq!(busy.0, StatusCode::SERVICE_UNAVAILABLE, "{}", busy.1);
    assert_eq!(busy.1["error"]["message"], "Struct is busy. Retry later.");
    assert!(waited < Duration::from_millis(300), "{waited:?}");
    // Past when a second attempt would have started: none was made, and nothing is still open.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(taken.load(Ordering::SeqCst) - before, 1);
    assert_eq!(open.load(Ordering::SeqCst), 0);
    // The one place is free: another call goes through, and no run was recorded.
    let ok = json!({"url": format!("{base}/ok")});
    assert_eq!(done(&short, &admin, test, ok).await["passed"], true);
    let read = done(&short, &admin, "get_synthetic_monitor", one).await;
    assert_eq!(read["lastRunAt"], Value::Null, "{read}");
    assert_eq!(read["consecutiveFailures"], 0, "{read}");
}
