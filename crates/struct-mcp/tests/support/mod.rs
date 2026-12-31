//! A server for the tests: the API's router over stores in memory, the MCP server in front of it
//! with one origin listed, and clients of both protocol eras.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::observations::{MemoryObservations, Observations, ObservationsConfig};
use struct_api::store::monitoring::{MemoryMonitorStore, Monitoring, SaveChecks, TableResolver};
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::store::MemoryStore;
use struct_api::synthetic::{HeaderSealer, Refusal, Synthetics};
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_mcp::{origin, McpConfig};

pub const MODERN: &str = "2026-07-28";
pub const LEGACY: &str = "2025-11-25";
pub const AGENT_ORIGIN: &str = "https://agent.example.com";

pub fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-11T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

pub struct Server {
    pub app: App,
    pub api: Router,
    pub mcp: Router,
    pub admin: String,
    pub monitors: Arc<MemoryMonitorStore>,
}

impl Server {
    pub async fn start() -> Server {
        Self::start_with(|app| app).await
    }

    /// A server that also keeps synthetic monitors, in memory, whose requests reach only public
    /// addresses, as a server's do unless its operator allows more.
    pub async fn with_synthetics() -> Server {
        Self::with_these_synthetics(Synthetics::in_memory()).await
    }

    /// A server that keeps and sends synthetic monitors as `synthetics` does, and tries a failed
    /// attempt again at once.
    pub async fn with_these_synthetics(synthetics: Synthetics) -> Server {
        Self::start_with(|app| {
            app.with_synthetics(
                Synthetics {
                    retry_pause: Duration::ZERO,
                    ..synthetics
                }
                .with_header_sealer(Arc::new(Sealer)),
            )
        })
        .await
    }

    /// A server that also reads telemetry, from an empty store in memory.
    pub async fn with_telemetry() -> Server {
        Self::start_with(|app| {
            app.with_telemetry(Telemetry::new(Arc::new(MemoryTelemetry::default())))
        })
        .await
    }

    async fn start_with(more: impl FnOnce(App) -> App) -> Server {
        let monitors = Arc::new(MemoryMonitorStore::new());
        let store = Arc::new(MemoryStore::new());
        let clock = Arc::new(FixedClock::new(now()));
        let admin = struct_api::auth::keys::new_admin_key();
        ensure_admin_key(
            store.as_ref(),
            clock.as_ref(),
            AdminKeySource::Given(admin.clone()),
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
        .with_observations(Observations::new(
            Arc::new(MemoryObservations::new(clock)),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        ));
        let app = more(app);
        let api = router(InstallationKeys::new(app.clone()), Limits::default());
        let mcp = struct_mcp::router(
            api.clone(),
            InstallationKeys::new(app.clone()),
            McpConfig {
                allowed_origins: vec![origin(AGENT_ORIGIN).unwrap()],
                ..McpConfig::default()
            },
        );
        Server {
            app,
            api,
            mcp,
            admin,
            monitors,
        }
    }

    /// A request straight to the API.
    pub async fn api(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        answer(self.api.clone().oneshot(request).await.unwrap()).await
    }

    /// A key of `kind` (`api-keys` or `ingest-keys`) made with the administrator key.
    pub async fn key(&self, kind: &str, body: Value) -> String {
        let (status, key) = self
            .api("POST", &format!("/api/{kind}/"), &self.admin.clone(), body)
            .await;
        assert_eq!(status, StatusCode::OK, "{key}");
        key["token"].as_str().unwrap().to_owned()
    }

    /// A POST to `/mcp` with `headers` and `body` as they are.
    pub async fn post(&self, headers: &[(&str, &str)], body: &Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "struct.example.com")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        answer(self.mcp.clone().oneshot(request).await.unwrap()).await
    }

    /// A 2026-07-28 request: its version, method and name in the headers and its client context
    /// in `_meta`.
    pub async fn modern(&self, key: &str, method: &str, params: Value) -> (StatusCode, Value) {
        let name = params["name"].as_str().map(str::to_owned);
        let bearer = format!("Bearer {key}");
        let mut headers = vec![
            ("authorization", bearer.as_str()),
            ("mcp-protocol-version", MODERN),
            ("mcp-method", method),
        ];
        if let Some(name) = &name {
            headers.push(("mcp-name", name.as_str()));
        }
        self.post(&headers, &modern_body(method, params)).await
    }

    /// A request of the initialize era, after its handshake: the version header and no session.
    pub async fn legacy(&self, key: &str, method: &str, params: Value) -> (StatusCode, Value) {
        let bearer = format!("Bearer {key}");
        let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        self.post(
            &[
                ("authorization", bearer.as_str()),
                ("mcp-protocol-version", LEGACY),
            ],
            &body,
        )
        .await
    }

    /// A tool's result, called in the 2026-07-28 era.
    pub async fn call(&self, key: &str, tool: &str, arguments: Value) -> Value {
        let (status, body) = self
            .modern(
                key,
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["result"].clone()
    }

    pub async fn tools(&self, key: &str) -> Vec<Value> {
        let (status, body) = self.modern(key, "tools/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["result"]["tools"].as_array().unwrap().clone()
    }

    pub async fn tool_names(&self, key: &str) -> Vec<String> {
        self.tools(key)
            .await
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The names of the tools `key` sees out of `names`, in order.
    pub async fn seen(&self, key: &str, names: &[&'static str]) -> Vec<&'static str> {
        let seen = self.tool_names(key).await;
        let mut names = names.to_vec();
        names.retain(|name| seen.iter().any(|tool| tool == name));
        names
    }
}

/// Keeps header values as JSON: what a real one encrypts is tested where it is.
struct Sealer;

impl HeaderSealer for Sealer {
    fn seal(&self, _id: &str, headers: &[(String, String)]) -> Result<String, Refusal> {
        Ok(json!(headers).to_string())
    }

    fn open(&self, _id: &str, sealed: &str) -> Result<Vec<(String, String)>, String> {
        serde_json::from_str(sealed).map_err(|error| error.to_string())
    }
}

pub fn modern_body(method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "struct-mcp-tests", "version": "1"}
    });
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
}

pub async fn answer(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

pub fn group_with_secrets() -> Value {
    json!({
        "name": "On-call",
        "description": "Pages the on-call engineer",
        "destinations": [
            {"type": "slack", "config": {"channel": "C0123ABCDE", "bot_token": "xoxb-1-secret-token"}},
            {"type": "webhook", "config": {"url": "https://hooks.example.com/alerts",
                                           "hmac_secret": "whsec-signing-secret"}},
            {"type": "pagerduty", "config": {"routing_key": "0123456789abcdef0123456789abcdef",
                                             "label": "Payments on-call"}}
        ]
    })
}

/// One Python Observation in SIL: a job's status when it returns, as an event and a counter.
pub const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

/// A draft that adds the Observation in [`DOCUMENT`] to checkout's production baseline.
pub fn baseline_draft() -> Value {
    json!({"serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
           "expectedTargetRevision": 0, "document": DOCUMENT,
           "operations": [{"kind": "addObservation", "observationId": "job.done"}]})
}

pub fn condition() -> Value {
    json!({
        "version": "struct-condition/1",
        "kind": "monitor",
        "queries": [{"name": "errors", "signal": "logs",
                     "filter": "service.name = 'checkout' AND severity_text = 'ERROR'",
                     "aggregation": "count()"}],
        "window": "5m",
        "cadence": "1m",
        "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 10},
        "presentation": {"headline": "Checkout errors reached {value}"}
    })
}
