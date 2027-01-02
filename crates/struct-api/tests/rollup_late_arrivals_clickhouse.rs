//! Late/backdated spans in closed rollup minutes must still match raw reads on `service.name`
//! while clean minutes keep using `R1`. Runs against a real ClickHouse (`scripts/store-tests.sh`).

mod clickhouse_support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::{answer_document, ClickHouseTelemetry, Telemetry};
use struct_api::time::FixedClock;
use struct_ql::Json;
use struct_telemetry::{ClickHouse, Connection};

const DATABASE: &str = "struct_api_live_late_arrivals";

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

async fn refresh_view(admin: &ClickHouse, view: &str) {
    for op in ["START", "REFRESH", "WAIT", "STOP"] {
        admin
            .execute(&format!("SYSTEM {op} VIEW {DATABASE}.{view}"), &[])
            .await
            .unwrap();
    }
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

async fn run_query(telemetry: &Telemetry, clock: Arc<FixedClock>, doc: Value) -> Value {
    let json = Json::parse(&doc.to_string()).unwrap();
    let response = answer_document(telemetry, clock, "test", json)
        .await
        .unwrap();
    serde_json::to_value(response).unwrap()
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn backdated_spans_agree_between_service_name_and_resource_service_name() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let minute = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap();
    let fmt = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%d %H:%M:%S%.6f").to_string();

    // On-time spans in closed minutes (t-6m and t-2m) with on-time IngestedAt.
    let on_time = [
        (
            minute - TimeDelta::minutes(6) + TimeDelta::seconds(10),
            "s1",
        ),
        (
            minute - TimeDelta::minutes(2) + TimeDelta::seconds(10),
            "s2",
        ),
    ]
    .iter()
    .map(|(ts, id)| {
        let t = fmt(*ts);
        let ing = fmt(*ts + TimeDelta::seconds(5));
        format!(
            "('{t}', '00000000000000000000000000000001', '{id}', 'op', 'Server', 'svc-clean', \
             map('service.name', 'svc-clean'), 1000000, 'Ok', '{ing}')"
        )
    })
    .collect::<Vec<_>>()
    .join(", ");
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES {on_time}"
            ),
            &[],
        )
        .await
        .unwrap();

    // Populate R1 and record sweep + refresh last_success_time in rollup_refreshes.
    for view in ["span_metrics_1m_sweep", "span_metrics_1m_refresh"] {
        refresh_view(&admin, view).await;
    }

    // Backdate spans into t-5m (outside the 3-minute refresh window) arriving now.
    let mut late = Vec::new();
    for i in 0..5 {
        let ts = fmt(minute - TimeDelta::minutes(5) + TimeDelta::seconds(10 + i));
        late.push(format!(
            "('{ts}', '00000000000000000000000000000002', 'l{i}', 'op', 'Server', 'svc-late', \
             map('service.name', 'svc-late'), 2000000, 'Ok')"
        ));
    }
    for i in 0..3 {
        let ts = fmt(minute - TimeDelta::minutes(5) + TimeDelta::seconds(20 + i));
        late.push(format!(
            "('{ts}', '00000000000000000000000000000003', 'c{i}', 'op', 'Server', 'svc-clean', \
             map('service.name', 'svc-clean'), 2000000, 'Ok')"
        ));
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode) VALUES {}",
                late.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();

    // Re-running the minute refresh still does not touch t-5m (LATE_MINUTES = 3).
    refresh_view(&admin, "span_metrics_1m_refresh").await;
    let clean_r1: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT countMerge(Calls) AS n FROM {DATABASE}.span_metrics_1m \
                 WHERE ServiceName = 'svc-clean'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        json_u64(&clean_r1[0]["n"]),
        Some(2),
        "R1 must hold the 2 on-time spans for svc-clean: {clean_r1:?}"
    );
    let stale: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT countMerge(Calls) AS n FROM {DATABASE}.span_metrics_1m \
                 WHERE ServiceName = 'svc-late'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        json_u64(&stale[0]["n"]),
        Some(0),
        "R1 must genuinely miss backdated spans: {stale:?}"
    );

    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        DATABASE,
    ));
    let telemetry = Telemetry::new(reader);
    let catalog = telemetry.rollup_catalog().await;
    assert!(
        catalog
            .iter()
            .any(|s| s.name == "R1" && s.covered_until.is_some() && s.arrivals.is_some()),
        "R1 must be covered with arrival bounds: {catalog:?}"
    );
    let clock = Arc::new(FixedClock::new(Utc::now()));

    // 1. Scalar: service.name and resource.service.name agree on svc-late (5) while clean
    //    minutes stay on R1.
    let scalar = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "15m"}, "result": "scalar",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-late'"), "aggregation": "count()"}]
        })
    };
    let by_service = run_query(&telemetry, clock.clone(), scalar("service.name")).await;
    let by_resource = run_query(&telemetry, clock.clone(), scalar("resource.service.name")).await;
    assert_eq!(
        by_service["result"]["rows"][0]["values"]["A"],
        json!(5.0),
        "{by_service}"
    );
    assert_eq!(
        by_resource["result"]["rows"][0]["values"]["A"],
        json!(5.0),
        "{by_resource}"
    );
    assert_eq!(
        by_service["plan"]["queries"][0]["source"],
        json!("R1"),
        "{by_service}"
    );
    assert_eq!(
        by_resource["plan"]["queries"][0]["source"],
        json!("raw"),
        "{by_resource}"
    );

    // 2. Table grouped by service.name vs resource.service.name: both see svc-clean=5, svc-late=5.
    let table = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "15m"}, "result": "table",
            "queries": [{"name": "A", "signal": "traces", "groupBy": [field], "aggregation": "count()"}]
        })
    };
    let t_service = run_query(&telemetry, clock.clone(), table("service.name")).await;
    let t_resource = run_query(&telemetry, clock.clone(), table("resource.service.name")).await;
    assert_eq!(
        t_service["result"]["rows"].as_array().unwrap().len(),
        2,
        "{t_service}"
    );
    for row in t_service["result"]["rows"].as_array().unwrap() {
        assert_eq!(row["values"]["A"], json!(5.0), "{t_service}");
    }
    assert_eq!(
        t_resource["result"]["rows"].as_array().unwrap().len(),
        2,
        "{t_resource}"
    );
    for row in t_resource["result"]["rows"].as_array().unwrap() {
        assert_eq!(row["values"]["A"], json!(5.0), "{t_resource}");
    }

    // 3. Time series: service.name and resource.service.name agree on the backdated bucket.
    let series = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "15m"}, "result": "time_series", "step": "1m",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-late'"), "aggregation": "count()"}]
        })
    };
    let s_service = run_query(&telemetry, clock.clone(), series("service.name")).await;
    let s_resource = run_query(&telemetry, clock.clone(), series("resource.service.name")).await;
    assert_eq!(
        s_service["result"]["points"],
        s_resource["result"]["points"]
    );
    assert_eq!(
        s_service["result"]["points"][0]["value"],
        json!(5.0),
        "{s_service}"
    );

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
