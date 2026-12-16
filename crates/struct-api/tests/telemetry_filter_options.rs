//! End-to-end tests for `GET /api/telemetry/sessions/filter-options`:
//! all 8 kinds, query parameter validation, cross-field `key` requirement, admin-only auth,
//! capacity refusal (503 + Retry-After), error handling (500 + missing reader), and `ReadScope::hides`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::Router;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_ql::scope::{ReadScope, Words};
use struct_ql::{Row, RowValue};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::auth::keys::new_admin_key;
use struct_api::store::telemetry::{
    Arrival, MemoryTelemetry, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};

const NOW: &str = "2026-12-03T00:00:00Z";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

struct Server {
    router: Router,
    admin_key: String,
}

async fn server_with(telemetry: Option<Telemetry>) -> Server {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(now()));
    let admin_key = new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await.unwrap();
    let mut app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations_in_memory();
    if let Some(telemetry) = telemetry {
        app = app.with_telemetry(telemetry);
    }
    Server {
        router: router(InstallationKeys::new(app), Limits::default()),
        admin_key,
    }
}

struct Answer {
    status: StatusCode,
    headers: http::HeaderMap,
    json: Value,
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost");
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Answer {
        status,
        headers,
        json,
    }
}

fn compact_rows(names: &[&str], types: &[&str], rows: &[&[&str]]) -> String {
    let mut lines = vec![
        serde_json::to_string(names).unwrap(),
        serde_json::to_string(types).unwrap(),
    ];
    for row in rows {
        lines.push(serde_json::to_string(row).unwrap());
    }
    format!("{}\n", lines.join("\n"))
}

fn memory_with_read(read: Value) -> (Arc<MemoryTelemetry>, Telemetry) {
    let memory = Arc::new(MemoryTelemetry::default());
    memory.load(&json!({ "reads": [read] })).unwrap();
    let telemetry = Telemetry::new(memory.clone());
    (memory, telemetry)
}

#[tokio::test]
async fn all_eight_kinds_send_expected_sql_and_map_results() {
    let cases = [
        (
            "kind=agent_name",
            "SELECT SpanAttributes['gen_ai.agent.name'] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes['gen_ai.agent.name'] != '' \
             GROUP BY SpanAttributes['gen_ai.agent.name'] ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([["window_hours", "720"], ["limit", "10"]]),
            compact_rows(
                &["value", "c"],
                &["String", "UInt64"],
                &[&["triage-agent", "9"], &["", "4"], &["fixer-agent", "2"]],
            ),
            json!(["triage-agent", "fixer-agent"]),
        ),
        (
            "kind=model&search=claude&window_hours=1&limit=1",
            "SELECT SpanAttributes['gen_ai.request.model'] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'chat' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes['gen_ai.request.model'] ILIKE {search:String} \
             GROUP BY SpanAttributes['gen_ai.request.model'] ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["window_hours", "1"],
                ["limit", "1"],
                ["search", "%claude%"]
            ]),
            compact_rows(
                &["value", "c"],
                &["String", "UInt64"],
                &[&["claude-sonnet-4-5", "12"]],
            ),
            json!(["claude-sonnet-4-5"]),
        ),
        (
            "kind=tool&window_hours=2160&limit=50",
            "SELECT SpanAttributes['gen_ai.tool.name'] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'execute_tool' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes['gen_ai.tool.name'] != '' \
             GROUP BY SpanAttributes['gen_ai.tool.name'] ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([["window_hours", "2160"], ["limit", "50"]]),
            compact_rows(
                &["value", "c"],
                &["String", "UInt64"],
                &[&["search_logs", "7"]],
            ),
            json!(["search_logs"]),
        ),
        (
            "kind=provider&search=open",
            "SELECT SpanAttributes['gen_ai.provider.name'] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'chat' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes['gen_ai.provider.name'] ILIKE {search:String} \
             GROUP BY SpanAttributes['gen_ai.provider.name'] ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["window_hours", "720"],
                ["limit", "10"],
                ["search", "%open%"]
            ]),
            compact_rows(&["value", "c"], &["String", "UInt64"], &[&["openai", "5"]]),
            json!(["openai"]),
        ),
        (
            "kind=metadata_key&search=env",
            "SELECT key, count() AS c \
             FROM (SELECT arrayJoin(mapKeys(SpanAttributes)) AS key FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR) \
             WHERE startsWith(key, {prefix:String}) AND key ILIKE {search:String} \
             GROUP BY key ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["window_hours", "720"],
                ["limit", "10"],
                ["prefix", "struct.metadata."],
                ["search", "%struct.metadata.env%"]
            ]),
            compact_rows(
                &["key", "c"],
                &["String", "UInt64"],
                &[
                    &["struct.metadata.env", "10"],
                    &["struct.metadata.env_tier", "4"],
                    &["not.metadata.env", "3"],
                ],
            ),
            json!(["env", "env_tier"]),
        ),
        (
            "kind=metadata_value&key=env&search=prod",
            "SELECT SpanAttributes[{full_key:String}] AS value, count() AS c FROM traces \
             WHERE SpanAttributes['gen_ai.operation.name'] = 'invoke_agent' \
             AND SpanAttributes[{full_key:String}] != '' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND SpanAttributes[{full_key:String}] ILIKE {search:String} \
             GROUP BY value ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["full_key", "struct.metadata.env"],
                ["window_hours", "720"],
                ["limit", "10"],
                ["search", "%prod%"]
            ]),
            compact_rows(
                &["value", "c"],
                &["String", "UInt64"],
                &[&["prod", "8"], &["prod-eu", "3"]],
            ),
            json!(["prod", "prod-eu"]),
        ),
        (
            "kind=resource_metadata_key&search=team",
            "SELECT key, count() AS c \
             FROM (SELECT arrayJoin(mapKeys(ResourceAttributes)) AS key FROM traces \
             WHERE Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR) \
             WHERE startsWith(key, {prefix:String}) AND key ILIKE {search:String} \
             GROUP BY key ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["window_hours", "720"],
                ["limit", "10"],
                ["prefix", "struct.metadata."],
                ["search", "%struct.metadata.team%"]
            ]),
            compact_rows(
                &["key", "c"],
                &["String", "UInt64"],
                &[&["struct.metadata.team", "6"]],
            ),
            json!(["team"]),
        ),
        (
            "kind=resource_metadata_value&key=team&search=plat",
            "SELECT ResourceAttributes[{full_key:String}] AS value, count() AS c FROM traces \
             WHERE ResourceAttributes[{full_key:String}] != '' \
             AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
             AND ResourceAttributes[{full_key:String}] ILIKE {search:String} \
             GROUP BY value ORDER BY c DESC LIMIT {limit:UInt32}",
            json!([
                ["full_key", "struct.metadata.team"],
                ["window_hours", "720"],
                ["limit", "10"],
                ["search", "%plat%"]
            ]),
            compact_rows(
                &["value", "c"],
                &["String", "UInt64"],
                &[&["platform", "5"]],
            ),
            json!(["platform"]),
        ),
    ];

    for (query, sql, parameters, answer, expected_values) in cases {
        let (memory, telemetry) = memory_with_read(json!({
            "sql": sql,
            "parameters": parameters,
            "settings": [["max_execution_time", "30"]],
            "answer": answer,
        }));
        let server = server_with(Some(telemetry)).await;
        let reply = send(
            &server.router,
            "GET",
            &format!("/api/telemetry/sessions/filter-options?{query}"),
            Some(&server.admin_key),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.json);
        assert_eq!(reply.json, json!({ "values": expected_values }), "{query}");
        assert_eq!(memory.asked().len(), 1, "{query}");
    }
}

#[tokio::test]
async fn requires_key_for_metadata_value_kinds_after_query_param_validation() {
    let memory = Arc::new(MemoryTelemetry::default());
    let server = server_with(Some(Telemetry::new(memory.clone()))).await;

    for (query, expected_detail) in [
        (
            "kind=metadata_value",
            "key query param is required when kind=metadata_value",
        ),
        (
            "kind=metadata_value&key=",
            "key query param is required when kind=metadata_value",
        ),
        (
            "kind=resource_metadata_value",
            "key query param is required when kind=resource_metadata_value",
        ),
        (
            "kind=resource_metadata_value&key=",
            "key query param is required when kind=resource_metadata_value",
        ),
    ] {
        let reply = send(
            &server.router,
            "GET",
            &format!("/api/telemetry/sessions/filter-options?{query}"),
            Some(&server.admin_key),
            None,
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}: {}",
            reply.json
        );
        assert_eq!(reply.json, json!({ "detail": expected_detail }), "{query}");
    }

    // Query parameter bounds (Pydantic) run before the cross-field key check.
    let bad_limit = send(
        &server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=metadata_value&limit=0",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(bad_limit.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(bad_limit.json["detail"].is_array(), "{}", bad_limit.json);
    assert_eq!(bad_limit.json["detail"][0]["type"], "greater_than_equal");
    assert_eq!(
        bad_limit.json["detail"][0]["loc"],
        json!(["query", "limit"])
    );

    // Non-integer limit is rejected with int_parsing.
    let bad_int = send(
        &server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=model&limit=ten",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(bad_int.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_int.json["detail"][0]["type"], "int_parsing");
    assert_eq!(bad_int.json["detail"][0]["loc"], json!(["query", "limit"]));

    // None of these validation failures sent a ClickHouse query.
    assert!(memory.asked().is_empty());
}

#[tokio::test]
async fn requires_admin_credential_and_refuses_api_and_ingest_keys() {
    let (_, telemetry) = memory_with_read(json!({
        "sql": "SELECT SpanAttributes['gen_ai.provider.name'] AS value, count() AS c FROM traces \
                WHERE SpanAttributes['gen_ai.operation.name'] = 'chat' \
                AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
                AND SpanAttributes['gen_ai.provider.name'] != '' \
                GROUP BY SpanAttributes['gen_ai.provider.name'] ORDER BY c DESC LIMIT {limit:UInt32}",
        "parameters": [["window_hours", "720"], ["limit", "10"]],
        "settings": [["max_execution_time", "30"]],
        "answer": compact_rows(&["value", "c"], &["String", "UInt64"], &[&["anthropic", "3"]]),
    }));
    let server = server_with(Some(telemetry)).await;

    // Mint an API key with telemetry:read and an ingest key.
    let api_key = send(
        &server.router,
        "POST",
        "/api/api-keys/",
        Some(&server.admin_key),
        Some(json!({ "name": "reader", "scopes": ["telemetry:read"] })),
    )
    .await;
    assert_eq!(api_key.status, StatusCode::OK, "{}", api_key.json);
    let api_key_secret = api_key.json["token"].as_str().unwrap().to_string();

    let ingest_key = send(
        &server.router,
        "POST",
        "/api/ingest-keys/",
        Some(&server.admin_key),
        Some(json!({ "name": "ingester" })),
    )
    .await;
    assert_eq!(ingest_key.status, StatusCode::OK, "{}", ingest_key.json);
    let ingest_key_secret = ingest_key.json["token"].as_str().unwrap().to_string();

    let path = "/api/telemetry/sessions/filter-options?kind=provider";

    // No credential -> 401.
    let unauth = send(&server.router, "GET", path, None, None).await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);

    // Non-admin API key (even with telemetry:read) -> 401 on an admin route.
    let with_api_key = send(&server.router, "GET", path, Some(&api_key_secret), None).await;
    assert_eq!(with_api_key.status, StatusCode::UNAUTHORIZED);

    // Signed ingest key -> 401 on an admin route.
    let with_ingest_key = send(&server.router, "GET", path, Some(&ingest_key_secret), None).await;
    assert_eq!(with_ingest_key.status, StatusCode::UNAUTHORIZED);

    // Admin key -> 200.
    let with_admin = send(&server.router, "GET", path, Some(&server.admin_key), None).await;
    assert_eq!(with_admin.status, StatusCode::OK, "{}", with_admin.json);
    assert_eq!(with_admin.json, json!({ "values": ["anthropic"] }));
}

#[tokio::test]
async fn capacity_refusal_returns_503_with_retry_after_and_missing_reader_returns_500() {
    let provider_sql = "SELECT SpanAttributes['gen_ai.provider.name'] AS value, count() AS c \
                        FROM traces WHERE SpanAttributes['gen_ai.operation.name'] = 'chat' \
                        AND Timestamp > now() - INTERVAL {window_hours:UInt32} HOUR \
                        AND SpanAttributes['gen_ai.provider.name'] != '' \
                        GROUP BY SpanAttributes['gen_ai.provider.name'] \
                        ORDER BY c DESC LIMIT {limit:UInt32}";
    let (_, busy_telemetry) = memory_with_read(json!({
        "sql": provider_sql,
        "parameters": [["window_hours", "720"], ["limit", "10"]],
        "settings": [["max_execution_time", "30"]],
        "failure": {
            "code": 241,
            "message": "Code: 241. DB::Exception: Memory limit (for user) exceeded: would use 9.31 GiB, maximum: 9.31 GiB. (MEMORY_LIMIT_EXCEEDED)"
        }
    }));
    let busy_server = server_with(Some(busy_telemetry)).await;
    let busy = send(
        &busy_server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=provider",
        Some(&busy_server.admin_key),
        None,
    )
    .await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        busy.headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("5")
    );
    assert_eq!(
        busy.json,
        json!({
            "detail": {
                "code": "telemetry_query_busy",
                "message": "Struct's telemetry reads are busy right now. Try again in 5 seconds."
            }
        })
    );

    // Server built without a telemetry reader answers 500.
    let no_reader_server = server_with(None).await;
    let no_reader = send(
        &no_reader_server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=provider",
        Some(&no_reader_server.admin_key),
        None,
    )
    .await;
    assert_eq!(no_reader.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(no_reader.json, json!({ "detail": "Internal Server Error" }));
}

struct ScopedStubReader {
    scope: ReadScope,
    rows: Vec<Row>,
    asked: Mutex<Vec<Read>>,
}

#[async_trait]
impl TelemetryReader for ScopedStubReader {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.asked.lock().unwrap().push(read.clone());
        Ok(self.rows.clone())
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

#[tokio::test]
async fn read_scope_hides_filters_metadata_keys_and_short_circuits_hidden_values() {
    let reader = Arc::new(ScopedStubReader {
        scope: ReadScope::with_share(
            "shared_db",
            "SQL_probe_share",
            "s-42",
            "probe.share",
            vec!["struct.metadata.secret".into(), "gen_ai.agent.name".into()],
            Words {
                owner: "owner".into(),
                place: "place".into(),
            },
        ),
        rows: vec![
            Row::new(vec![(
                "key".into(),
                RowValue::Str("struct.metadata.secret".into()),
            )]),
            Row::new(vec![(
                "key".into(),
                RowValue::Str("struct.metadata.env".into()),
            )]),
        ],
        asked: Mutex::new(Vec::new()),
    });
    let server = server_with(Some(Telemetry::new(reader.clone()))).await;

    // Hidden metadata_value key short-circuits with empty values and zero queries.
    let hidden_meta = send(
        &server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=metadata_value&key=secret",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(hidden_meta.status, StatusCode::OK);
    assert_eq!(hidden_meta.json, json!({ "values": [] }));
    assert!(reader.asked.lock().unwrap().is_empty());

    // Hidden standard attribute short-circuits too.
    let hidden_agent = send(
        &server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=agent_name",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(hidden_agent.status, StatusCode::OK);
    assert_eq!(hidden_agent.json, json!({ "values": [] }));
    assert!(reader.asked.lock().unwrap().is_empty());

    // metadata_key filters out hidden keys from results and forwards the scope's share setting.
    let keys = send(
        &server.router,
        "GET",
        "/api/telemetry/sessions/filter-options?kind=metadata_key",
        Some(&server.admin_key),
        None,
    )
    .await;
    assert_eq!(keys.status, StatusCode::OK);
    assert_eq!(keys.json, json!({ "values": ["env"] }));
    let asked = reader.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        asked[0].settings,
        vec![
            ("max_execution_time".into(), "30".into()),
            ("SQL_probe_share".into(), "s-42".into()),
        ]
    );
}
