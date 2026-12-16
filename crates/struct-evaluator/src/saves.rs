//! What a standalone server answers a save of a monitor Struct can't check, with and without a
//! telemetry reader. Only this root builds these tests: like the server it puts together, it is built
//! on `struct_monitors`' standalone root, where the save-time check is bound to the scope of the
//! server's telemetry reader and is skipped without one. The policy limits are untouched by that:
//! with `SaveChecks::Pass` such a save is saved (`201`), with `SaveChecks::Run`, the default, it ends
//! in the existing `500`, and with a reader it is refused with `400 invalid_condition`. Each test
//! serves its server on a local socket.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::store::monitoring::{MemoryMonitorStore, Monitoring, SaveChecks, TableResolver};
use struct_api::store::telemetry::Telemetry;
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, serve, ApiConfig, App, AppParts, InstallationKeys, Limits};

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

/// A monitor whose check stops before its first read: it forecasts a formula of numbers, which
/// reads no query.
fn forecasts_a_formula_of_numbers() -> Value {
    json!({
        "name": "Forecast",
        "sourceType": "condition",
        "sourceConfig": {"condition": {
            "version": "struct-condition/1", "kind": "monitor", "window": "1h", "cadence": "5m",
            "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
            "formulas": [{"name": "F", "expression": "1 + 1", "unit": "1"}],
            "detect": {"kind": "forecast", "on": "F", "method": "linear", "horizon": "1h",
                       "op": ">", "value": 10},
            "presentation": {"headline": "Forecast reached {value}"}
        }}
    })
}

/// `POST /api/monitors/` with `body` to `app`, served on a local socket until it answers: the
/// answer's status and the text after its headers.
async fn create(app: App, key: &str, body: &Value) -> (u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(serve(
        listener,
        router(InstallationKeys::new(app), Limits::default()),
        async move {
            let _ = stopped.await;
        },
    ));
    let body = body.to_string();
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST /api/monitors/ HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {key}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let _ = stop.send(());
    served.await.unwrap().unwrap();
    let status = answer
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap();
    let text = answer
        .split_once("\r\n\r\n")
        .map(|(_, text)| text.to_owned())
        .unwrap_or_default();
    (status, text)
}

#[tokio::test]
async fn pass_without_a_reader_saves_a_monitor_struct_cant_check() {
    let (app, key) = server(SaveChecks::Pass, false).await;
    let (status, text) = create(app, &key, &forecasts_a_formula_of_numbers()).await;
    assert_eq!(status, 201, "{text}");
    assert!(text.contains(r#""name":"Forecast""#), "{text}");
}

#[tokio::test]
async fn run_without_a_reader_ends_that_save_in_the_existing_500() {
    let (app, key) = server(SaveChecks::Run, false).await;
    let (status, text) = create(app, &key, &forecasts_a_formula_of_numbers()).await;
    assert_eq!(status, 500, "{text}");
    assert!(
        text.contains(r#"{"detail":"Internal Server Error"}"#),
        "{text}"
    );
}

#[tokio::test]
async fn with_a_reader_that_save_is_refused_with_400() {
    let (app, key) = server(SaveChecks::Pass, true).await;
    let (status, text) = create(app, &key, &forecasts_a_formula_of_numbers()).await;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains(r#""code":"invalid_condition""#), "{text}");
    assert!(
        text.contains("a forecast whose `on` reads no query"),
        "{text}"
    );
}
