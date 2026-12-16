//! What Struct can't check, where both of `struct_monitors`' roots answer alike. With a telemetry
//! reader, a save of a monitor whose check would fail before its first read is refused with
//! `400 invalid_condition`. With `SaveChecks::Run` and no reader, a save of a condition Struct can
//! check ends in the existing `500`: the policy limits have nothing to read. What a standalone
//! server answers without a reader for a condition Struct can't check is its own, tested on its
//! root (`struct-evaluator`'s standalone root).

use std::sync::Arc;

use axum::body::Body;
use chrono::{DateTime, Utc};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::monitoring::{MemoryMonitorStore, Monitoring, SaveChecks, TableResolver};
use struct_api::store::telemetry::Telemetry;
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};

/// A server whose stores are in memory, with `save_checks`, and, when `reader`, a telemetry reader
/// in one installation's database.
async fn server(save_checks: SaveChecks, reader: bool) -> (App, String) {
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(FixedClock::new(
        DateTime::parse_from_rfc3339("2026-12-03T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
    ));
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
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_monitoring(Monitoring {
        store: Arc::new(MemoryMonitorStore::new()),
        resolver: Arc::new(TableResolver::for_cases()),
        webhook_networks: Vec::new(),
        save_checks,
    });
    let app = if reader {
        app.with_telemetry(
            Telemetry::for_cases_with(Some(&json!({"database": "struct"})), Vec::new()).unwrap(),
        )
    } else {
        app
    };
    (app, key)
}

async fn create(app: &App, key: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/monitors/")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(InstallationKeys::new(app.clone()), Limits::default())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn monitor(name: &str, mut condition: Value) -> Value {
    condition["presentation"] = json!({"headline": format!("{name} reached {{value}}")});
    json!({"name": name, "sourceType": "condition", "sourceConfig": {"condition": condition}})
}

/// A condition whose check stops before its first read: it forecasts a formula of numbers, which
/// reads no query.
fn forecasts_a_formula_of_numbers() -> Value {
    json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "1h", "cadence": "5m",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
        "formulas": [{"name": "F", "expression": "1 + 1", "unit": "1"}],
        "detect": {"kind": "forecast", "on": "F", "method": "linear", "horizon": "1h",
                   "op": ">", "value": 10}
    })
}

/// A condition Struct can check.
fn counts_logs() -> Value {
    json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "calls", "signal": "logs", "aggregation": "count()"}],
        "detect": {"kind": "threshold", "on": "calls", "op": ">", "value": 0}
    })
}

#[tokio::test]
async fn with_a_telemetry_reader_a_monitor_struct_cant_check_is_refused() {
    let (app, key) = server(SaveChecks::Pass, true).await;
    let (status, body) = create(
        &app,
        &key,
        &monitor("Forecast", forecasts_a_formula_of_numbers()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "invalid_condition", "{body}");
    assert_eq!(
        body["detail"]["errors"],
        json!([
            "condition: Struct can't check this monitor yet: its check stopped on something Struct \
             doesn't handle yet (a forecast whose `on` reads no query); write the condition without it"
        ]),
        "{body}"
    );
}

#[tokio::test]
async fn run_without_a_telemetry_reader_ends_a_save_in_the_existing_500() {
    let (app, key) = server(SaveChecks::Run, false).await;
    let (status, body) = create(&app, &key, &monitor("Error logs", counts_logs())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body, json!({"detail": "Internal Server Error"}));
}
