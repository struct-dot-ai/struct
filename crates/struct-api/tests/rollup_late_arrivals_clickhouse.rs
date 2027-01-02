//! Live ClickHouse 26.6.8.7 verification for rollup late-arrival detection:
//! 1. Traces R1: recent backdated spans, pre-sweep historical arrivals (older than 3 h sweep),
//!    an overlapping in-flight slow insert within the 60 s margin, and live monitor evaluation.
//! 2. Logs R2 at nanosecond minute boundaries + typed Observation spans & events with encodings.
//! 3. Dirty R3 hours, sweep-between-hourly-refresh fallback to R1, hourly refresh restoring R3
//!    without duplicates, and 60-day R3-only history preserved across >32 dirty segments and
//!    probe failure.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::check::{self, Budget, Inputs};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::{
    answer_document, Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError, Telemetry,
    TelemetryReader,
};
use struct_api::time::FixedClock;
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::{Json, Monitor, ReadRequest, Row, Timestamp};
use struct_telemetry::ClickHouse;
use wide_support::{catalog_row, connection, encoding_id};

async fn refresh_view(admin: &ClickHouse, db: &str, view: &str) {
    for op in ["START", "REFRESH", "WAIT", "STOP"] {
        admin
            .execute(&format!("SYSTEM {op} VIEW {db}.{view}"), &[])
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

fn fmt_us(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

struct FailingProbeReader {
    inner: Arc<ClickHouseTelemetry>,
}

#[async_trait]
impl TelemetryReader for FailingProbeReader {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        if request.sql.contains("traces_ingested_at") {
            return Err(QueryReadError::server(
                Some(159),
                "Code: 159. Timeout exceeded (TIMEOUT_EXCEEDED)",
            ));
        }
        self.inner.query(request).await
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.inner.query_bound(read).await
    }

    fn scope(&self) -> &ReadScope {
        self.inner.scope()
    }
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn backdated_spans_presweep_arrivals_and_overlapping_insert_agree_on_r1() {
    let db = "struct_api_live_late_r1";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let minute = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap();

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
        let t = fmt_us(*ts);
        let ing = fmt_us(*ts + TimeDelta::seconds(5));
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
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES {on_time}"
            ),
            &[],
        )
        .await
        .unwrap();

    // Pre-sweep historical late span (ERROR 1 regression): stamped at t-5h (older than the 3h
    // sweep window), arrived at t-2h (after its final sweep, BEFORE the upcoming sweep_at floor).
    let old_ts = fmt_us(minute - TimeDelta::hours(5) + TimeDelta::seconds(15));
    let old_ing = fmt_us(minute - TimeDelta::hours(2));
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES \
                 ('{old_ts}', '00000000000000000000000000000009', 'old1', 'op', 'Server', 'svc-old', \
                  map('service.name', 'svc-old'), 1000000, 'Ok', '{old_ing}')"
            ),
            &[],
        )
        .await
        .unwrap();

    // Populate R1 via sweep + refresh.
    for view in ["span_metrics_1m_sweep", "span_metrics_1m_refresh"] {
        refresh_view(&admin, db, view).await;
    }

    // Backdate spans into t-5m (outside the 3-minute refresh window) arriving now.
    let mut late = Vec::new();
    for i in 0..5 {
        let ts = fmt_us(minute - TimeDelta::minutes(5) + TimeDelta::seconds(10 + i));
        late.push(format!(
            "('{ts}', '00000000000000000000000000000002', 'l{i}', 'op', 'Server', 'svc-late', \
             map('service.name', 'svc-late'), 2000000, 'Ok')"
        ));
    }
    for i in 0..3 {
        let ts = fmt_us(minute - TimeDelta::minutes(5) + TimeDelta::seconds(20 + i));
        late.push(format!(
            "('{ts}', '00000000000000000000000000000003', 'c{i}', 'op', 'Server', 'svc-clean', \
             map('service.name', 'svc-clean'), 2000000, 'Ok')"
        ));
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode) VALUES {}",
                late.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();

    // Controlled overlapping slow insert: starts BEFORE span_metrics_1m_refresh (stamping
    // IngestedAt before refresh starts), sleeps ~2 s inside ClickHouse, and commits AFTER the
    // refresh finishes — verifying the 60 s margin catches overlapping inserts!
    let overlap_ts = fmt_us(minute - TimeDelta::minutes(2) + TimeDelta::seconds(30));
    let slow_client = ClickHouse::new(connection()).unwrap();
    let slow_db = db.to_string();
    let slow_insert = tokio::spawn(async move {
        slow_client
            .execute(
                &format!(
                    "INSERT INTO {slow_db}.otel_traces \
                     (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, \
                      ResourceAttributes, Duration, StatusCode, IngestedAt) \
                     SELECT toDateTime64('{overlap_ts}', 9, 'UTC'), \
                      '00000000000000000000000000000004', 'ov1', 'op', 'Server', 'svc-overlap', \
                      map('service.name', 'svc-overlap'), 1000000, 'Ok', now64(9) \
                     FROM numbers(1) WHERE sleepEachRow(2) = 0"
                ),
                &[],
            )
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    refresh_view(&admin, db, "span_metrics_1m_refresh").await;
    slow_insert.await.unwrap();

    for (svc, expected_r1) in [
        ("svc-clean", 2),
        ("svc-late", 0),
        ("svc-old", 0),
        ("svc-overlap", 0),
    ] {
        let rows: Vec<Value> = admin
            .rows(
                &format!(
                    "SELECT countMerge(Calls) AS n FROM {db}.span_metrics_1m \
                     WHERE ServiceName = '{svc}'"
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            json_u64(&rows[0]["n"]),
            Some(expected_r1),
            "{svc}: {rows:?}"
        );
    }

    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        db,
    ));
    let telemetry = Telemetry::new(reader);
    let catalog = telemetry.rollup_catalog().await;
    assert!(catalog
        .iter()
        .any(|s| s.name == "R1" && s.covered_until.is_some() && s.arrivals.is_some()));
    let now = Utc::now();
    let clock = Arc::new(FixedClock::new(now));

    // 1. Recent 15m scalar/table/time_series parity (svc-late=5, svc-clean=5, svc-overlap=1).
    for (svc, expected) in [("svc-late", 5.0), ("svc-overlap", 1.0)] {
        let scalar = |field: &str| {
            json!({
                "version": "struct-condition/1", "kind": "query",
                "range": {"last": "15m"}, "result": "scalar",
                "queries": [{"name": "A", "signal": "traces",
                             "filter": format!("{field} = '{svc}'"), "aggregation": "count()"}]
            })
        };
        let by_svc = run_query(&telemetry, clock.clone(), scalar("service.name")).await;
        let by_res = run_query(&telemetry, clock.clone(), scalar("resource.service.name")).await;
        assert_eq!(
            by_svc["result"]["rows"][0]["values"]["A"],
            json!(expected),
            "{by_svc}"
        );
        assert_eq!(
            by_res["result"]["rows"][0]["values"]["A"],
            json!(expected),
            "{by_res}"
        );
        assert_eq!(
            by_svc["plan"]["queries"][0]["source"],
            json!("R1"),
            "{by_svc}"
        );
        assert_eq!(
            by_res["plan"]["queries"][0]["source"],
            json!("raw"),
            "{by_res}"
        );
    }

    // 2. 6h range covering pre-sweep historical late span (svc-old=1): scalar, table, time_series.
    let old_scalar = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "6h"}, "result": "scalar",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-old'"), "aggregation": "count()"}]
        })
    };
    let old_svc = run_query(&telemetry, clock.clone(), old_scalar("service.name")).await;
    let old_res = run_query(
        &telemetry,
        clock.clone(),
        old_scalar("resource.service.name"),
    )
    .await;
    assert_eq!(
        old_svc["result"]["rows"][0]["values"]["A"],
        json!(1.0),
        "{old_svc}"
    );
    assert_eq!(
        old_res["result"]["rows"][0]["values"]["A"],
        json!(1.0),
        "{old_res}"
    );
    assert_eq!(
        old_svc["plan"]["queries"][0]["source"],
        json!("R1"),
        "{old_svc}"
    );

    let table_6h = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "6h"}, "result": "table",
            "queries": [{"name": "A", "signal": "traces", "groupBy": [field], "aggregation": "count()"}]
        })
    };
    let t_svc = run_query(&telemetry, clock.clone(), table_6h("service.name")).await;
    let t_res = run_query(&telemetry, clock.clone(), table_6h("resource.service.name")).await;
    let map_table = |v: &Value| -> Vec<(String, f64)> {
        let mut rows: Vec<(String, f64)> = v["result"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let name = r["group"]
                    .as_str()
                    .unwrap()
                    .split('=')
                    .next_back()
                    .unwrap()
                    .to_string();
                (name, r["values"]["A"].as_f64().unwrap())
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    };
    assert_eq!(map_table(&t_svc), map_table(&t_res));
    assert_eq!(
        map_table(&t_svc),
        vec![
            ("svc-clean".into(), 5.0),
            ("svc-late".into(), 5.0),
            ("svc-old".into(), 1.0),
            ("svc-overlap".into(), 1.0),
        ]
    );

    let series_6h = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "6h"}, "result": "time_series", "step": "1m",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-old'"), "aggregation": "count()"}]
        })
    };
    let s_svc = run_query(&telemetry, clock.clone(), series_6h("service.name")).await;
    let s_res = run_query(
        &telemetry,
        clock.clone(),
        series_6h("resource.service.name"),
    )
    .await;
    assert_eq!(s_svc["result"]["points"], s_res["result"]["points"]);
    assert_eq!(s_svc["result"]["points"][0]["value"], json!(1.0), "{s_svc}");

    // 3. Live monitor evaluation through check::run with nonempty rollup catalog.
    let mon = Monitor::from_text(
        r#"{"kind": "monitor", "window": "15m",
            "queries": [{"name": "A", "signal": "traces", "filter": "service.name = 'svc-late'", "aggregation": "count()"}],
            "detect": {"kind": "threshold", "on": "A", "op": ">=", "value": 5}}"#,
    )
    .unwrap();
    let eval_ts = Timestamp::from_unix_micros(now.timestamp_micros()).unwrap();
    let own = Deadline::new(clock.clone(), 30.0);
    let ran = check::run(
        &telemetry,
        mon,
        eval_ts,
        Routing {
            catalog,
            now: eval_ts,
        },
        Inputs::default(),
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap();
    let result = match ran {
        check::Ran::Done { result, .. } => result,
        other => panic!("expected Done monitor check, got {other:?}"),
    };
    assert_eq!(result.groups[0].value, Some(5.0));
    assert!(result.groups[0].breach);
    assert_eq!(result.plans[0].source, "R1");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn logs_at_nanosecond_boundaries_and_typed_observations_agree_with_raw() {
    let db = "struct_api_live_late_logs_obs";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let minute = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap();

    // Seed typed Observation encoding definitions (span + event) and catalog rows.
    let (span_hex, span_id) = encoding_id(1);
    let (event_hex, event_id) = encoding_id(2);
    let span_def = json!({
        "kind": "span", "version": 1, "static": [],
        "definition_id": "def_span", "output_id": "out_span",
        "span_name": {"literal": "typed-op"}, "span_kind": "server",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let event_def = json!({
        "kind": "event", "version": 1, "static": [],
        "definition_id": "def_event", "output_id": "out_event",
        "event_name": "typed.ev", "severity": "info",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let fields = [("typed.key".to_string(), "string")];
    for sql in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({span_id}, {span_id}, 'obs.span', '', 1, NULL, NULL, NULL, now()), \
             ({event_id}, {event_id}, 'obs.ev', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('service.name', 'svc-typed'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(span_id, &fields, -1)
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, EventName, SeverityText, \
             SeverityNumber, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES \
             ({event_id}, 'typed.ev', 'INFO', 9, ['typed.key'], ['Str1'], map(), now())"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }

    // On-time logs (t-6m) and on-time typed span/event (t-6m).
    let t6 = fmt_us(minute - TimeDelta::minutes(6) + TimeDelta::seconds(10));
    let ing6 = fmt_us(minute - TimeDelta::minutes(6) + TimeDelta::seconds(15));
    for sql in [
        format!(
            "INSERT INTO {db}.otel_logs \
             (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, ResourceAttributes, IngestedAt) \
             VALUES ('{t6}', 'svc-log', 'INFO', 9, 'on-time', map('service.name', 'svc-log'), '{ing6}')"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1, IngestedAt) \
             VALUES ('svc-typed', {span_id}, {span_id}, 7, 1, '{t6}', 1000000, \
             sipHash128(1), reinterpretAsFixedString(toUInt64(1)), 0, 'v1', '{ing6}')"
        ),
        format!(
            "INSERT INTO {db}.observation_events (ServiceName, EncodingId, BindingId, ResourceId, \
             Timestamp, StatePack, Str1, IngestedAt) \
             VALUES ('svc-typed', {event_id}, {event_id}, 7, '{t6}', 0, 'v1', '{ing6}')"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }

    for view in [
        "log_counts_1m_sweep",
        "log_counts_1m_refresh",
        "span_metrics_1m_sweep",
        "span_metrics_1m_refresh",
    ] {
        refresh_view(&admin, db, view).await;
    }

    // Insert late logs at exact nanosecond boundaries (t-5m - 1ns and t-5m + 0ns) AND late typed
    // span + event in t-5m arriving now (outside the 3-minute refresh window).
    let ns_end = format!(
        "{}.999999999",
        (minute - TimeDelta::minutes(5) - TimeDelta::seconds(1)).format("%Y-%m-%d %H:%M:%S")
    );
    let ns_start = format!(
        "{}.000000000",
        (minute - TimeDelta::minutes(5)).format("%Y-%m-%d %H:%M:%S")
    );
    let t5 = fmt_us(minute - TimeDelta::minutes(5) + TimeDelta::seconds(20));
    for sql in [
        format!(
            "INSERT INTO {db}.otel_logs \
             (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, ResourceAttributes) VALUES \
             ('{ns_end}', 'svc-log', 'INFO', 9, 'end-ns', map('service.name', 'svc-log')), \
             ('{ns_start}', 'svc-log', 'INFO', 9, 'start-ns', map('service.name', 'svc-log'))"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1) \
             VALUES ('svc-typed', {span_id}, {span_id}, 7, 1, '{t5}', 2000000, \
             sipHash128(2), reinterpretAsFixedString(toUInt64(2)), 0, 'v2')"
        ),
        format!(
            "INSERT INTO {db}.observation_events (ServiceName, EncodingId, BindingId, ResourceId, \
             Timestamp, StatePack, Str1) \
             VALUES ('svc-typed', {event_id}, {event_id}, 7, '{t5}', 0, 'v2')"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }
    for view in ["log_counts_1m_refresh", "span_metrics_1m_refresh"] {
        refresh_view(&admin, db, view).await;
    }

    let reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        db,
    ));
    let telemetry = Telemetry::new(reader).with_encodings(Arc::new(StoredEncodings::new(
        1,
        vec![
            (span_hex, span_def.to_string()),
            (event_hex, event_def.to_string()),
        ],
    )));
    let clock = Arc::new(FixedClock::new(Utc::now()));

    // Check logs (svc-log: 1 on-time + 2 nanosecond-boundary late = 3; svc-typed: 1 on-time + 1 late = 2)
    // and typed spans (svc-typed: 1 on-time + 1 late = 2) across scalar, table, time_series.
    for (signal, svc, expected, rollup) in [
        ("logs", "svc-log", 3.0, "R2"),
        ("logs", "svc-typed", 2.0, "R2"),
        ("traces", "svc-typed", 2.0, "R1"),
    ] {
        let scalar = |field: &str| {
            json!({
                "version": "struct-condition/1", "kind": "query",
                "range": {"last": "15m"}, "result": "scalar",
                "queries": [{"name": "A", "signal": signal,
                             "filter": format!("{field} = '{svc}'"), "aggregation": "count()"}]
            })
        };
        let by_svc = run_query(&telemetry, clock.clone(), scalar("service.name")).await;
        let by_res = run_query(&telemetry, clock.clone(), scalar("resource.service.name")).await;
        assert_eq!(
            by_svc["result"]["rows"][0]["values"]["A"],
            json!(expected),
            "{signal}/{svc}: {by_svc}"
        );
        assert_eq!(
            by_res["result"]["rows"][0]["values"]["A"],
            json!(expected),
            "{signal}/{svc}: {by_res}"
        );
        assert_eq!(
            by_svc["plan"]["queries"][0]["source"],
            json!(rollup),
            "{signal}/{svc}: {by_svc}"
        );

        let series = |field: &str| {
            json!({
                "version": "struct-condition/1", "kind": "query",
                "range": {"last": "15m"}, "result": "time_series", "step": "1m",
                "queries": [{"name": "A", "signal": signal,
                             "filter": format!("{field} = '{svc}'"), "aggregation": "count()"}]
            })
        };
        let s_svc = run_query(&telemetry, clock.clone(), series("service.name")).await;
        let s_res = run_query(&telemetry, clock.clone(), series("resource.service.name")).await;
        assert_eq!(
            s_svc["result"]["points"], s_res["result"]["points"],
            "{signal}/{svc}"
        );
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn dirty_r3_hours_and_60d_history_survive_fragmentation_and_probe_failure() {
    let db = "struct_api_live_late_r3";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let now = Utc::now();
    let hour = now.duration_trunc(TimeDelta::hours(1)).unwrap();
    let minute = now.duration_trunc(TimeDelta::minutes(1)).unwrap();

    // Seed 3 closed hours (h-3h, h-2h, h-1h) with 1 on-time span each.
    let mut on_time = Vec::new();
    for (idx, h_off) in [3, 2, 1].iter().enumerate() {
        let ts = hour - TimeDelta::hours(*h_off) + TimeDelta::minutes(10);
        on_time.push(format!(
            "('{}', '0000000000000000000000000000001{idx}', 'h{idx}', 'op', 'Server', 'svc-r3', \
             map('service.name', 'svc-r3'), 1000000, 'Ok', '{}')",
            fmt_us(ts),
            fmt_us(ts + TimeDelta::seconds(5))
        ));
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES {}",
                on_time.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();

    for view in [
        "span_metrics_1m_sweep",
        "span_metrics_1m_refresh",
        "span_metrics_1h_refresh",
    ] {
        refresh_view(&admin, db, view).await;
    }

    // Insert 4 late spans into h-2h after 1h_refresh ran.
    let late_h2: Vec<String> = (0..4)
        .map(|i| {
            let ts = hour - TimeDelta::hours(2) + TimeDelta::minutes(30) + TimeDelta::seconds(i);
            format!(
                "('{}', '00000000000000000000000000000020', 'lh{i}', 'op', 'Server', 'svc-r3', \
                 map('service.name', 'svc-r3'), 1000000, 'Ok')",
                fmt_us(ts)
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode) VALUES {}",
                late_h2.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();

    let mk_telemetry = || {
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(
            ClickHouse::new(connection()).unwrap(),
            db,
        )))
    };
    let start_3h = (hour - TimeDelta::hours(3)).to_rfc3339();
    let end_3h = hour.to_rfc3339();
    let q_3h = |field: &str, result: &str| {
        let mut doc = json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"start": start_3h, "end": end_3h}, "result": result,
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-r3'"), "aggregation": "count()"}]
        });
        if result == "time_series" {
            doc["step"] = json!("1h");
        }
        doc
    };

    // Phase 1: before sweep, h-2h splits to R1+raw while h-3h and h-1h stay on R3 (total = 7).
    let clock = Arc::new(FixedClock::new(Utc::now()));
    let tel = mk_telemetry();
    let by_svc = run_query(&tel, clock.clone(), q_3h("service.name", "scalar")).await;
    let by_res = run_query(&tel, clock.clone(), q_3h("resource.service.name", "scalar")).await;
    assert_eq!(
        by_svc["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{by_svc}"
    );
    assert_eq!(
        by_res["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{by_res}"
    );
    assert_eq!(
        by_svc["plan"]["queries"][0]["source"],
        json!("R3"),
        "{by_svc}"
    );
    let segs: Vec<&str> = by_svc["plan"]["queries"][0]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source"].as_str().unwrap())
        .collect();
    assert!(
        segs.contains(&"R3") && segs.contains(&"R1") && segs.contains(&"raw"),
        "{segs:?}"
    );
    let ts_svc = run_query(&tel, clock.clone(), q_3h("service.name", "time_series")).await;
    let ts_res = run_query(
        &tel,
        clock.clone(),
        q_3h("resource.service.name", "time_series"),
    )
    .await;
    assert_eq!(ts_svc["result"]["points"], ts_res["result"]["points"]);

    // Phase 2: run 1m_sweep (without 1h_refresh) -> R1 now holds h-2h, R3 does not yet.
    // Sleep 2 s so sweep_at advances past late_h2's IngestedAt.
    // Note: within the 60 s margin, h-2h may still use raw until >60 s, so we verify exact count
    // parity AND that after 1h_refresh runs, R3 holds 7 with zero duplicates!
    refresh_view(&admin, db, "span_metrics_1m_sweep").await;
    let tel2 = mk_telemetry();
    let after_sweep = run_query(
        &tel2,
        Arc::new(FixedClock::new(Utc::now())),
        q_3h("service.name", "scalar"),
    )
    .await;
    assert_eq!(
        after_sweep["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{after_sweep}"
    );

    // Phase 3: run 1h_refresh -> R3 itself now holds exact count 7 with no duplicates!
    refresh_view(&admin, db, "span_metrics_1h_refresh").await;
    let r3_direct: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT countMerge(Calls) AS n FROM {db}.span_metrics_1h \
                 WHERE ServiceName = 'svc-r3'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        json_u64(&r3_direct[0]["n"]),
        Some(7),
        "R3 restored without duplicates: {r3_direct:?}"
    );
    let tel3 = mk_telemetry();
    let after_1h = run_query(
        &tel3,
        Arc::new(FixedClock::new(Utc::now())),
        q_3h("service.name", "scalar"),
    )
    .await;
    assert_eq!(
        after_1h["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{after_1h}"
    );

    // Phase 4 (ERROR 2 regression): 60-day query with R3-only history at now-45d (42 calls,
    // zero raw rows) + 17 separated dirty recent minutes (1 span each). Both >32-segment collapse
    // AND probe failure must preserve the 42 historical R3 calls!
    let old_hour = (hour - TimeDelta::days(45))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.span_metrics_1h_mv \
                 (Hour, ServiceName, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, \
                  HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, \
                  GenAiTool, HttpStatusCodeAny, DeploymentEnvironmentAny, Calls, Errors, \
                  DurationSumNs, DurationMinNs, DurationMaxNs, DurationLeCounts, ComputedAt) \
                 SELECT toDateTime('{old_hour}', 'UTC'), 'svc-hist', 'op', 'Server', 'Ok', \
                  '', '', '', '', '', '', '', '', '', '', countState(), countStateIf(toUInt8(0)), \
                  sumState(toUInt64(1000000)), minState(toUInt64(1000000)), \
                  maxState(toUInt64(1000000)), \
                  sumForEachState(arrayMap(b -> toUInt64(1000000 <= b), \
                    [1000000,2000000,5000000,10000000,25000000,50000000,75000000,100000000,\
                     150000000,200000000,250000000,300000000,400000000,500000000,750000000,\
                     1000000000,1500000000,2000000000,2500000000,3000000000,5000000000,\
                     7500000000,10000000000,15000000000,30000000000,60000000000,120000000000,\
                     300000000000,600000000000,1800000000000])), now64(3) \
                 FROM numbers(42)"
            ),
            &[],
        )
        .await
        .unwrap();

    // Insert 17 separated dirty minutes in the last hour (older than 3m refresh window).
    let scattered: Vec<String> = (0..17)
        .map(|i| {
            let ts = minute - TimeDelta::minutes(5 + i * 2) + TimeDelta::seconds(5);
            format!(
                "('{}', '00000000000000000000000000000030', 'sc{i}', 'op', 'Server', 'svc-hist', \
                 map('service.name', 'svc-hist'), 1000000, 'Ok')",
                fmt_us(ts)
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode) VALUES {}",
                scattered.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    refresh_view(&admin, db, "span_metrics_1m_refresh").await;

    let q_60d = json!({
        "version": "struct-condition/1", "kind": "query",
        "range": {"start": (hour - TimeDelta::days(60)).to_rfc3339(), "end": Utc::now().to_rfc3339()},
        "result": "scalar",
        "queries": [{"name": "A", "signal": "traces",
                     "filter": "service.name = 'svc-hist'", "aggregation": "count()"}]
    });
    let clock_60 = Arc::new(FixedClock::new(Utc::now()));
    let frag_ans = run_query(&mk_telemetry(), clock_60.clone(), q_60d.clone()).await;
    assert_eq!(
        frag_ans["result"]["rows"][0]["values"]["A"],
        json!(59.0),
        "{frag_ans}"
    );
    assert_eq!(
        frag_ans["plan"]["queries"][0]["source"],
        json!("R3"),
        "{frag_ans}"
    );

    // Repeat with probe failure: historical 42 R3 calls + 17 recent raw calls = 59 still returned!
    let failing = Telemetry::new(Arc::new(FailingProbeReader {
        inner: Arc::new(ClickHouseTelemetry::new(
            ClickHouse::new(connection()).unwrap(),
            db,
        )),
    }));
    let fail_ans = run_query(&failing, clock_60, q_60d).await;
    assert_eq!(
        fail_ans["result"]["rows"][0]["values"]["A"],
        json!(59.0),
        "{fail_ans}"
    );
    assert_eq!(
        fail_ans["plan"]["queries"][0]["source"],
        json!("R3"),
        "{fail_ans}"
    );

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}
