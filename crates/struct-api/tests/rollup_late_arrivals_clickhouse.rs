//! Live ClickHouse 26.6.8.7 verification for rollup late-arrival detection & repair:
//! 1. Traces R1: recent backdated spans, pre-sweep historical arrivals, overlapping in-flight
//!    slow insert within the 60 s margin, and live monitor evaluation.
//! 2. Logs R2 at nanosecond minute boundaries, grouped tables, and typed Observation spans
//!    (including late multi-contribution spans changing merged fields) & events.
//! 3. Dirty R3 hours, post-sweep return to R1 (>60 s after arrival with 1h_refresh stopped),
//!    hourly refresh restoring R3 without duplicates, stopped-minute / failing-sweep R3
//!    regression, and 60-day R3-only history preserved across 17 old (>30 d) backdated hours,
//!    17 recent dirty minutes, and probe failure.
//! 4. Live 0046 repair views (ordinary + Observation traces/logs before & after repair),
//!    explicit +58 s / +65 s 60-second boundary check, and 24-hour >10M-row dashboard reads
//!    (single + 4 concurrent) verifying `idx_ingested_at` pruning in `system.query_log`.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use futures_util::future::join_all;
use http::StatusCode;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::routes::answer_dashboard_read;
use struct_api::store::telemetry::check::{self, Budget, Inputs};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::{
    answer_document, Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError, Telemetry,
    TelemetryReader,
};
use struct_api::time::FixedClock;
use struct_ql::limits::DASHBOARD_READ_BUDGET;
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::{Json, Monitor, ReadRequest, Row, Timestamp};
use struct_telemetry::ClickHouse;
use tokio::time::Instant;
use wide_support::{catalog_row, connection, encoding_id};

async fn refresh_view(admin: &ClickHouse, db: &str, view: &str) {
    for op in ["START", "REFRESH", "WAIT", "STOP"] {
        admin
            .execute(&format!("SYSTEM {op} VIEW {db}.{view}"), &[])
            .await
            .unwrap();
    }
}

async fn refresh_repair_pair(admin: &ClickHouse, db: &str, minute_view: &str, hour_view: &str) {
    // hour_view DEPENDS ON minute_view, so start both, trigger minute_view, wait both, then stop.
    for view in [minute_view, hour_view] {
        admin
            .execute(&format!("SYSTEM START VIEW {db}.{view}"), &[])
            .await
            .unwrap();
    }
    admin
        .execute(&format!("SYSTEM REFRESH VIEW {db}.{minute_view}"), &[])
        .await
        .unwrap();
    admin
        .execute(&format!("SYSTEM WAIT VIEW {db}.{minute_view}"), &[])
        .await
        .unwrap();
    admin
        .execute(&format!("SYSTEM REFRESH VIEW {db}.{hour_view}"), &[])
        .await
        .unwrap();
    admin
        .execute(&format!("SYSTEM WAIT VIEW {db}.{hour_view}"), &[])
        .await
        .unwrap();
    for view in [hour_view, minute_view] {
        admin
            .execute(&format!("SYSTEM STOP VIEW {db}.{view}"), &[])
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

fn table_pairs(v: &Value) -> Vec<(String, f64)> {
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
}

fn segment_sources(v: &Value) -> Vec<String> {
    v["plan"]["queries"][0]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source"].as_str().unwrap().to_string())
        .collect()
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

    // On-time spans in closed minutes (t-6m and t-2m) + pre-sweep historical late span
    // (t-5h arriving at t-2h, before the upcoming sweep_at floor).
    let on_time = [
        (
            minute - TimeDelta::minutes(6) + TimeDelta::seconds(10),
            "s1",
            "svc-clean",
            minute - TimeDelta::minutes(6) + TimeDelta::seconds(15),
        ),
        (
            minute - TimeDelta::minutes(2) + TimeDelta::seconds(10),
            "s2",
            "svc-clean",
            minute - TimeDelta::minutes(2) + TimeDelta::seconds(15),
        ),
        (
            minute - TimeDelta::hours(5) + TimeDelta::seconds(15),
            "old1",
            "svc-old",
            minute - TimeDelta::hours(2),
        ),
    ]
    .iter()
    .map(|(ts, id, svc, ing)| {
        format!(
            "('{}', '00000000000000000000000000000001', '{id}', 'op', 'Server', '{svc}', \
             map('service.name', '{svc}'), 1000000, 'Ok', '{}')",
            fmt_us(*ts),
            fmt_us(*ing)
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

    // Overlapping slow insert: starts BEFORE span_metrics_1m_refresh, commits ~2s AFTER.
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
    let now = Utc::now();
    let clock = Arc::new(FixedClock::new(now));

    for (svc, expected, range) in [
        ("svc-late", 5.0, "15m"),
        ("svc-overlap", 1.0, "15m"),
        ("svc-old", 1.0, "6h"),
    ] {
        let scalar = |field: &str| {
            json!({
                "version": "struct-condition/1", "kind": "query",
                "range": {"last": range}, "result": "scalar",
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
    }

    let table_6h = |field: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "6h"}, "result": "table",
            "queries": [{"name": "A", "signal": "traces", "groupBy": [field], "aggregation": "count()"}]
        })
    };
    let t_svc = run_query(&telemetry, clock.clone(), table_6h("service.name")).await;
    let t_res = run_query(&telemetry, clock.clone(), table_6h("resource.service.name")).await;
    assert_eq!(table_pairs(&t_svc), table_pairs(&t_res));
    assert_eq!(
        table_pairs(&t_svc),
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

    // Live monitor evaluation through check::run with nonempty rollup catalog.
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
async fn logs_nanosecond_boundaries_grouped_tables_and_multicontrib_observations() {
    let db = "struct_api_live_late_logs_obs";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let minute = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap();

    let (span_hex, span_id) = encoding_id(1);
    let (event_hex, event_id) = encoding_id(2);
    let (update_hex, update_id) = encoding_id(3);
    let span_def = json!({
        "kind": "span", "version": 1, "static": [],
        "definition_id": "def_span", "output_id": "out_span",
        "span_name": {"literal": "typed-op"}, "span_kind": "server",
        "fields": [{"name": "http.route", "type": "string"}]
    });
    // Span update encodings omit `span_kind` so the compiler knows multi-contribution merging applies.
    let update_def = json!({
        "kind": "span", "version": 1, "static": [],
        "definition_id": "def_span", "output_id": "out_span_update",
        "fields": [{"name": "http.route", "type": "string"}]
    });
    let event_def = json!({
        "kind": "event", "version": 1, "static": [],
        "definition_id": "def_event", "output_id": "out_event",
        "event_name": "typed.ev", "severity": "info",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let span_fields = [("http.route".to_string(), "string")];
    for sql in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({span_id}, {span_id}, 'obs.span', '', 1, NULL, NULL, NULL, now()), \
             ({update_id}, {update_id}, 'obs.span', '', 1, NULL, NULL, NULL, now()), \
             ({event_id}, {event_id}, 'obs.ev', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('service.name', 'svc-typed'), '', '', '', map(), now()), \
             (8, '', map('service.name', 'svc-multi'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}, {}",
            catalog_row(span_id, &span_fields, -1),
            catalog_row(update_id, &span_fields, -1).replacen("'Internal'", "''", 1)
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, EventName, SeverityText, \
             SeverityNumber, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES \
             ({event_id}, 'typed.ev', 'INFO', 9, ['typed.key'], ['Str1'], map(), now())"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }

    // On-time logs (t-6m), single-contribution typed span/event (t-6m), and contribution 0 of
    // a 2-contribution span (t-5m) whose contribution 1 arrives late and updates http.route!
    let t6 = fmt_us(minute - TimeDelta::minutes(6) + TimeDelta::seconds(10));
    let ing6 = fmt_us(minute - TimeDelta::minutes(6) + TimeDelta::seconds(15));
    let t5 = fmt_us(minute - TimeDelta::minutes(5) + TimeDelta::seconds(20));
    let ing5 = fmt_us(minute - TimeDelta::minutes(5) + TimeDelta::seconds(25));
    for sql in [
        format!(
            "INSERT INTO {db}.otel_logs \
             (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, ResourceAttributes, IngestedAt) \
             VALUES ('{t6}', 'svc-log', 'INFO', 9, 'on-time', map('service.name', 'svc-log'), '{ing6}')"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1, IngestedAt) \
             VALUES \
             ('svc-typed', {span_id}, {span_id}, 7, 0, 1, '{t6}', 1000000, \
              sipHash128(1), reinterpretAsFixedString(toUInt64(1)), 0, '/v1', '{ing6}'), \
             ('svc-multi', {span_id}, {span_id}, 8, 0, 2, '{t5}', 3000000, \
              sipHash128(9), reinterpretAsFixedString(toUInt64(9)), 0, '/old', '{ing5}')"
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

    // Late arrivals: nanosecond-boundary logs, late single-contribution span/event, and late
    // contribution 1 completing the multi-contribution span with updated http.route = '/new'.
    let ns_end = format!(
        "{}.999999999",
        (minute - TimeDelta::minutes(5) - TimeDelta::seconds(1)).format("%Y-%m-%d %H:%M:%S")
    );
    let ns_start = format!(
        "{}.000000000",
        (minute - TimeDelta::minutes(5)).format("%Y-%m-%d %H:%M:%S")
    );
    for sql in [
        format!(
            "INSERT INTO {db}.otel_logs \
             (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, ResourceAttributes) VALUES \
             ('{ns_end}', 'svc-log', 'INFO', 9, 'end-ns', map('service.name', 'svc-log')), \
             ('{ns_start}', 'svc-log', 'INFO', 9, 'start-ns', map('service.name', 'svc-log'))"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1) \
             VALUES \
             ('svc-typed', {span_id}, {span_id}, 7, 0, 1, '{t5}', 2000000, \
              sipHash128(2), reinterpretAsFixedString(toUInt64(2)), 0, '/v1'), \
             ('svc-multi', {update_id}, {update_id}, 8, 1, 2, '{t5}', 3000000, \
              sipHash128(9), reinterpretAsFixedString(toUInt64(9)), 0, '/new')"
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
            (update_hex, update_def.to_string()),
            (event_hex, event_def.to_string()),
        ],
    )));
    let clock = Arc::new(FixedClock::new(Utc::now()));

    // Grouped tables for BOTH logs and traces (including multi-contribution span with http.route='/new').
    for (signal, rollup, expected_groups) in [
        (
            "logs",
            "R2",
            vec![("svc-log".to_string(), 3.0), ("svc-typed".to_string(), 2.0)],
        ),
        (
            "traces",
            "R1",
            vec![
                ("svc-multi".to_string(), 1.0),
                ("svc-typed".to_string(), 2.0),
            ],
        ),
    ] {
        let tbl = |field: &str| {
            json!({
                "version": "struct-condition/1", "kind": "query",
                "range": {"last": "15m"}, "result": "table",
                "queries": [{"name": "A", "signal": signal, "groupBy": [field], "aggregation": "count()"}]
            })
        };
        let t_svc = run_query(&telemetry, clock.clone(), tbl("service.name")).await;
        let t_res = run_query(&telemetry, clock.clone(), tbl("resource.service.name")).await;
        assert_eq!(table_pairs(&t_svc), expected_groups, "{signal}: {t_svc}");
        assert_eq!(table_pairs(&t_svc), table_pairs(&t_res), "{signal}");
        assert_eq!(
            t_svc["plan"]["queries"][0]["source"],
            json!(rollup),
            "{signal}"
        );
    }

    // Confirm late contribution 1 updated merged span's http.route to '/new' (not '/old').
    let multi_q = |field: &str, route: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"last": "15m"}, "result": "scalar",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": format!("{field} = 'svc-multi' AND http.route = '{route}'"),
                         "aggregation": "count()"}]
        })
    };
    let new_svc = run_query(&telemetry, clock.clone(), multi_q("service.name", "/new")).await;
    let new_res = run_query(
        &telemetry,
        clock.clone(),
        multi_q("resource.service.name", "/new"),
    )
    .await;
    let old_svc = run_query(&telemetry, clock.clone(), multi_q("service.name", "/old")).await;
    assert_eq!(
        new_svc["result"]["rows"][0]["values"]["A"],
        json!(1.0),
        "{new_svc}"
    );
    assert_eq!(
        new_res["result"]["rows"][0]["values"]["A"],
        json!(1.0),
        "{new_res}"
    );
    assert_eq!(
        old_svc["result"]["rows"][0]["values"]["A"],
        json!(0.0),
        "{old_svc}"
    );

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn dirty_r3_post_sweep_r1_stopped_minute_and_60d_old_hours() {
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

    // Insert 4 late spans into h-2h with IngestedAt = now - 90s (>60s BEFORE the upcoming sweep,
    // so after sweep runs while 1h_refresh stays stopped, h-2h MUST route to R1 with zero raw!).
    let late_ing = fmt_us(Utc::now() - TimeDelta::seconds(90));
    let late_h2: Vec<String> = (0..4)
        .map(|i| {
            let ts = hour - TimeDelta::hours(2) + TimeDelta::minutes(30) + TimeDelta::seconds(i);
            format!(
                "('{}', '00000000000000000000000000000020', 'lh{i}', 'op', 'Server', 'svc-r3', \
                 map('service.name', 'svc-r3'), 1000000, 'Ok', '{late_ing}')",
                fmt_us(ts)
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES {}",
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

    // Phase 1: after sweep (>60s after late_ing) while 1h_refresh stays stopped -> h-2h routes
    // to R1 (ZERO raw segments!), clean h-3h & h-1h stay on R3, total = 7.
    refresh_view(&admin, db, "span_metrics_1m_sweep").await;
    let tel_post_sweep = mk_telemetry();
    let post_sweep = run_query(
        &tel_post_sweep,
        Arc::new(FixedClock::new(Utc::now())),
        q_3h("service.name", "scalar"),
    )
    .await;
    assert_eq!(
        post_sweep["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{post_sweep}"
    );
    assert_eq!(
        segment_sources(&post_sweep),
        vec!["R3", "R1", "R3"],
        "dirty hour must use R1 after sweep while clean hours stay on R3: {post_sweep}"
    );

    // Phase 2: run 1h_refresh -> span_metrics_1h holds exact count 7 with zero duplicates;
    // then run repair pair (which DEPENDS ON 1m_repair, so no 60s sweep-to-1h gap is needed)
    // and verify all 3 hours restore to a single R3 segment with exact count 7.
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
        "span_metrics_1h must hold exact count 7 without duplicates: {r3_direct:?}"
    );
    refresh_repair_pair(
        &admin,
        db,
        "span_metrics_1m_repair",
        "span_metrics_1h_repair",
    )
    .await;
    let tel_post_1h = mk_telemetry();
    let post_1h = run_query(
        &tel_post_1h,
        Arc::new(FixedClock::new(Utc::now())),
        q_3h("service.name", "scalar"),
    )
    .await;
    assert_eq!(
        post_1h["result"]["rows"][0]["values"]["A"],
        json!(7.0),
        "{post_1h}"
    );
    assert_eq!(
        segment_sources(&post_1h),
        vec!["R3"],
        "all 3 hours must return to R3 after 1h_refresh + repair: {post_1h}"
    );

    // Phase 3 (ERROR 2 regression): 60-day query with R3-only history at now-45d (42 calls, zero
    // raw rows) + 17 separated backdated hours OLDER than 30d (now-40d..now-32d, before TTL
    // cleanup!) + 17 separated dirty recent minutes (1 span each). Neither old-hour backdating,
    // >32-segment fragmentation, nor probe failure may discard the 42 R3-only historical calls!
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

    // 17 separated hours >30d old (TTL merges disabled in test container) + 17 dirty recent mins.
    let mut scattered = Vec::new();
    for i in 0..17 {
        let old_ts = hour - TimeDelta::days(35) - TimeDelta::hours(i * 2) + TimeDelta::minutes(5);
        scattered.push(format!(
            "('{}', '00000000000000000000000000000031', 'oh{i}', 'op', 'Server', 'svc-hist', \
             map('service.name', 'svc-hist'), 1000000, 'Ok')",
            fmt_us(old_ts)
        ));
        let recent_ts = minute - TimeDelta::minutes(5 + i * 2) + TimeDelta::seconds(5);
        scattered.push(format!(
            "('{}', '00000000000000000000000000000030', 'sc{i}', 'op', 'Server', 'svc-hist', \
             map('service.name', 'svc-hist'), 1000000, 'Ok')",
            fmt_us(recent_ts)
        ));
    }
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

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn live_repair_views_60s_boundary_and_10m_row_24h_dashboard_probe() {
    let db = "struct_api_live_late_repair_scale";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let now = Utc::now();
    let hour = now.duration_trunc(TimeDelta::hours(1)).unwrap();

    // 1. Live 0046 repair views (ordinary + Observation traces & logs in historical t-5h bucket).
    let (span_hex, span_id) = encoding_id(1);
    let (event_hex, event_id) = encoding_id(2);
    let span_def = json!({
        "kind": "span", "version": 1, "static": [],
        "definition_id": "def_rep_span", "output_id": "out_rep_span",
        "span_name": {"literal": "rep-op"}, "span_kind": "server",
        "fields": [{"name": "http.route", "type": "string"}]
    });
    let event_def = json!({
        "kind": "event", "version": 1, "static": [],
        "definition_id": "def_rep_event", "output_id": "out_rep_event",
        "event_name": "rep.ev", "severity": "info",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    for sql in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({span_id}, {span_id}, 'obs.rs', '', 1, NULL, NULL, NULL, now()), \
             ({event_id}, {event_id}, 'obs.re', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('service.name', 'svc-rep-obs'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(span_id, &[("http.route".to_string(), "string")], -1)
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, EventName, SeverityText, \
             SeverityNumber, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES \
             ({event_id}, 'rep.ev', 'INFO', 9, ['typed.key'], ['Str1'], map(), now())"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }

    // Seed baseline refreshes first so R1/R2/R3 are covered before late historical arrivals land.
    for view in [
        "span_metrics_1m_sweep",
        "span_metrics_1m_refresh",
        "span_metrics_1h_refresh",
        "log_counts_1m_sweep",
        "log_counts_1m_refresh",
        "log_counts_1h_refresh",
    ] {
        refresh_view(&admin, db, view).await;
    }

    // Historical late OTLP + typed spans/logs at h-5h (outside 3h sweep!) arriving 90s ago
    // (inside repair's 10m+60s first-run lookback, and >60s before repair runs so post-repair
    // queries return cleanly to R3!).
    let h5 = fmt_us(hour - TimeDelta::hours(5) + TimeDelta::minutes(15));
    let ing_90 = fmt_us(Utc::now() - TimeDelta::seconds(90));
    for sql in [
        format!(
            "INSERT INTO {db}.otel_traces \
             (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
              Duration, StatusCode, IngestedAt) VALUES \
             ('{h5}', '00000000000000000000000000000051', 'rp1', 'op', 'Server', 'svc-rep', \
              map('service.name', 'svc-rep'), 1000000, 'Ok', '{ing_90}')"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1, IngestedAt) \
             VALUES ('svc-rep-obs', {span_id}, {span_id}, 7, 0, 1, '{h5}', 1000000, \
             sipHash128(51), reinterpretAsFixedString(toUInt64(51)), 0, '/rep', '{ing_90}')"
        ),
        format!(
            "INSERT INTO {db}.otel_logs \
             (Timestamp, ServiceName, SeverityText, SeverityNumber, Body, ResourceAttributes, IngestedAt) \
             VALUES ('{h5}', 'svc-rep', 'INFO', 9, 'late-log', map('service.name', 'svc-rep'), '{ing_90}')"
        ),
        format!(
            "INSERT INTO {db}.observation_events (ServiceName, EncodingId, BindingId, ResourceId, \
             Timestamp, StatePack, Str1, IngestedAt) \
             VALUES ('svc-rep-obs', {event_id}, {event_id}, 7, '{h5}', 0, 'v', '{ing_90}')"
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }

    let mk_tel = || {
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(
            ClickHouse::new(connection()).unwrap(),
            db,
        )))
        .with_encodings(Arc::new(StoredEncodings::new(
            1,
            vec![
                (span_hex.clone(), span_def.to_string()),
                (event_hex.clone(), event_def.to_string()),
            ],
        )))
    };
    let start_6h = (hour - TimeDelta::hours(6)).to_rfc3339();
    let end_h = hour.to_rfc3339();
    let q_hist = |signal: &str, svc: &str| {
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"start": start_6h, "end": end_h}, "result": "scalar",
            "queries": [{"name": "A", "signal": signal,
                         "filter": format!("service.name = '{svc}'"), "aggregation": "count()"}]
        })
    };

    // Before repair: falls back to raw for h-5h and returns exact count 1.
    for (signal, svc) in [
        ("traces", "svc-rep"),
        ("traces", "svc-rep-obs"),
        ("logs", "svc-rep"),
        ("logs", "svc-rep-obs"),
    ] {
        let pre = run_query(
            &mk_tel(),
            Arc::new(FixedClock::new(Utc::now())),
            q_hist(signal, svc),
        )
        .await;
        assert_eq!(
            pre["result"]["rows"][0]["values"]["A"],
            json!(1.0),
            "pre {signal}/{svc}: {pre}"
        );
        assert!(
            segment_sources(&pre).contains(&"raw".to_string()),
            "pre {signal}/{svc}: {pre}"
        );
    }

    // Run live 0046 minute & hourly repair views!
    refresh_repair_pair(
        &admin,
        db,
        "span_metrics_1m_repair",
        "span_metrics_1h_repair",
    )
    .await;
    refresh_repair_pair(&admin, db, "log_counts_1m_repair", "log_counts_1h_repair").await;

    // After repair: R3 holds exact counts with zero duplicates and serves [h-6h, h) purely from R3!
    for (signal, svc) in [
        ("traces", "svc-rep"),
        ("traces", "svc-rep-obs"),
        ("logs", "svc-rep"),
        ("logs", "svc-rep-obs"),
    ] {
        let post = run_query(
            &mk_tel(),
            Arc::new(FixedClock::new(Utc::now())),
            q_hist(signal, svc),
        )
        .await;
        assert_eq!(
            post["result"]["rows"][0]["values"]["A"],
            json!(1.0),
            "post {signal}/{svc}: {post}"
        );
        assert_eq!(
            segment_sources(&post),
            vec!["R3"],
            "post {signal}/{svc}: {post}"
        );
    }

    // 2. Explicit 60-second boundary check while repair views are active (WARNING 5):
    //    Use separate minutes and anchor directly to the catalog's min(refresh_at, repair_at):
    //    - IngestedAt = base - 58s (inside 60s margin) -> detected, matches raw (1.0 == 1.0).
    //    - IngestedAt = base - 65s (outside 60s margin, simulating an insert held >60s
    //      before visibility) -> documented residual boundary (R3 stays 0.0, raw is 1.0).
    let cat_b = mk_tel().rollup_catalog().await;
    let r3_b = cat_b
        .iter()
        .find(|s| s.name == "R3" && s.signal == struct_ql::contract::Signal::Traces)
        .unwrap()
        .arrivals
        .as_ref()
        .unwrap();
    let base_us = r3_b
        .refresh_at
        .unix_micros()
        .min(r3_b.repair_at.unwrap().unix_micros())
        .min(r3_b.source_refresh_at.unwrap().unix_micros())
        .min(r3_b.source_repair_at.unwrap().unix_micros());
    let base_dt = DateTime::<Utc>::from_timestamp_micros(base_us).unwrap();
    let b58_ts = fmt_us(hour - TimeDelta::hours(4) + TimeDelta::minutes(10));
    let b65_ts = fmt_us(hour - TimeDelta::hours(4) + TimeDelta::minutes(20));
    let ing_58 = fmt_us(base_dt - TimeDelta::seconds(58));
    let ing_65 = fmt_us(base_dt - TimeDelta::seconds(65));
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES \
                 ('{b58_ts}', '00000000000000000000000000000058', 'b58', 'op', 'Server', 'svc-m58', \
                  map('service.name', 'svc-m58'), 1000000, 'Ok', '{ing_58}'), \
                 ('{b65_ts}', '00000000000000000000000000000065', 'b65', 'op', 'Server', 'svc-m65', \
                  map('service.name', 'svc-m65'), 1000000, 'Ok', '{ing_65}')"
            ),
            &[],
        )
        .await
        .unwrap();
    let tel_b = mk_tel();
    let m58_svc = run_query(
        &tel_b,
        Arc::new(FixedClock::new(Utc::now())),
        q_hist("traces", "svc-m58"),
    )
    .await;
    assert_eq!(
        m58_svc["result"]["rows"][0]["values"]["A"],
        json!(1.0),
        "inside 60s margin must match raw: {m58_svc}"
    );
    let m65_svc = run_query(
        &tel_b,
        Arc::new(FixedClock::new(Utc::now())),
        q_hist("traces", "svc-m65"),
    )
    .await;
    let m65_raw = run_query(
        &tel_b,
        Arc::new(FixedClock::new(Utc::now())),
        json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"start": start_6h, "end": end_h}, "result": "scalar",
            "queries": [{"name": "A", "signal": "traces",
                         "filter": "resource.service.name = 'svc-m65'", "aggregation": "count()"}]
        }),
    )
    .await;
    assert_eq!(
        m65_svc["result"]["rows"][0]["values"]["A"],
        json!(0.0),
        "outside 60s margin demonstrates documented residual boundary: {m65_svc}"
    );
    assert_eq!(m65_raw["result"]["rows"][0]["values"]["A"], json!(1.0));

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn ten_million_row_24h_dashboard_probe_prunes_via_idx_ingested_at() {
    let db = "struct_api_live_late_scale_10m";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let hour = Utc::now().duration_trunc(TimeDelta::hours(1)).unwrap();
    let end_h = hour.to_rfc3339();

    for view in [
        "span_metrics_1m_sweep",
        "span_metrics_1m_refresh",
        "span_metrics_1h_refresh",
    ] {
        refresh_view(&admin, db, view).await;
    }

    // 24-hour >10M-row scale & concurrency check under DASHBOARD_READ_BUDGET (10s / 10M rows,
    // 15s call): seed 24 hourly parts × 440,000 on-time spans = 10,560,000 rows + 1 fresh late
    // span at h-12h; verify `idx_ingested_at` prunes >90% of rows and 4 concurrent dashboard
    // reads all succeed with exact parity!
    for h_off in (1..=24).rev() {
        let h_start = hour - TimeDelta::hours(h_off);
        let h_epoch = h_start.timestamp();
        admin
            .execute(
                &format!(
                    "INSERT INTO {db}.otel_traces \
                     (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, Duration, StatusCode, IngestedAt) \
                     SELECT toDateTime64({h_epoch} + (number % 3500), 9, 'UTC'), \
                      '', '', 'op', 'Server', concat('scale-', toString(number % 4)), \
                      1000000, 'Ok', toDateTime64({h_epoch} + (number % 3500) + 5, 9, 'UTC') \
                     FROM numbers(440000)"
                ),
                &[],
            )
            .await
            .unwrap();
    }
    // Seed R3 for those 24 hours so scale-0 has 2,640,000 in R3, then refresh repair views.
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.span_metrics_1h_mv \
                 (Hour, ServiceName, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, \
                  HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, \
                  GenAiTool, HttpStatusCodeAny, DeploymentEnvironmentAny, Calls, Errors, \
                  DurationSumNs, DurationMinNs, DurationMaxNs, DurationLeCounts, ComputedAt) \
                 SELECT toStartOfHour(Timestamp), ServiceName, 'op', 'Server', 'Ok', \
                  '', '', '', '', '', '', '', '', '', '', countState(), countStateIf(toUInt8(0)), \
                  sumState(Duration), minState(Duration), maxState(Duration), \
                  sumForEachState(arrayMap(b -> toUInt64(Duration <= b), \
                    [1000000,2000000,5000000,10000000,25000000,50000000,75000000,100000000,\
                     150000000,200000000,250000000,300000000,400000000,500000000,750000000,\
                     1000000000,1500000000,2000000000,2500000000,3000000000,5000000000,\
                     7500000000,10000000000,15000000000,30000000000,60000000000,120000000000,\
                     300000000000,600000000000,1800000000000])), now64(3) \
                 FROM {db}.otel_traces WHERE startsWith(ServiceName, 'scale-') \
                 GROUP BY toStartOfHour(Timestamp), ServiceName"
            ),
            &[],
        )
        .await
        .unwrap();
    // Also populate R1 for h-12h so fallback of the dirty hour to R1 + raw(1 min) is exact.
    let h12_start = fmt_us(hour - TimeDelta::hours(12));
    let h12_end = fmt_us(hour - TimeDelta::hours(11));
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.span_metrics_1m_mv \
                 (Minute, ServiceName, SpanName, SpanKind, StatusCode, HttpRoute, HttpStatusCode, \
                  HttpMethod, DeploymentEnvironment, GenAiProvider, GenAiModel, GenAiOperation, \
                  GenAiTool, HttpStatusCodeAny, DeploymentEnvironmentAny, Calls, Errors, \
                  DurationSumNs, DurationMinNs, DurationMaxNs, DurationLeCounts, ComputedAt) \
                 SELECT toStartOfMinute(Timestamp), ServiceName, 'op', 'Server', 'Ok', \
                  '', '', '', '', '', '', '', '', '', '', countState(), countStateIf(toUInt8(0)), \
                  sumState(Duration), minState(Duration), maxState(Duration), \
                  sumForEachState(arrayMap(b -> toUInt64(Duration <= b), \
                    [1000000,2000000,5000000,10000000,25000000,50000000,75000000,100000000,\
                     150000000,200000000,250000000,300000000,400000000,500000000,750000000,\
                     1000000000,1500000000,2000000000,2500000000,3000000000,5000000000,\
                     7500000000,10000000000,15000000000,30000000000,60000000000,120000000000,\
                     300000000000,600000000000,1800000000000])), now64(3) \
                 FROM {db}.otel_traces \
                 WHERE startsWith(ServiceName, 'scale-') \
                   AND Timestamp >= '{h12_start}' AND Timestamp < '{h12_end}' \
                 GROUP BY toStartOfMinute(Timestamp), ServiceName"
            ),
            &[],
        )
        .await
        .unwrap();
    refresh_repair_pair(
        &admin,
        db,
        "span_metrics_1m_repair",
        "span_metrics_1h_repair",
    )
    .await;

    // Insert 1 fresh late span at h-12h + 15m arriving now (after repair ran!).
    let late_12 =
        fmt_us(hour - TimeDelta::hours(12) + TimeDelta::minutes(15) + TimeDelta::seconds(5));
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, Duration, StatusCode) \
                 VALUES ('{late_12}', '', '', 'op', 'Server', 'scale-0', 1000000, 'Ok')"
            ),
            &[],
        )
        .await
        .unwrap();

    let scale_reader = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        db,
    ));
    let scale_tel = Telemetry::new(scale_reader.clone());
    let start_24h = (hour - TimeDelta::hours(24)).to_rfc3339();
    let dash_body = |result: &str| {
        let mut doc = json!({
            "version": "struct-condition/1", "kind": "query",
            "range": {"start": start_24h, "end": end_h}, "result": result,
            "queries": [{"name": "A", "signal": "traces",
                         "filter": "service.name = 'scale-0'", "aggregation": "count()"}]
        });
        if result == "time_series" {
            doc["step"] = json!("1h");
        }
        if result == "table" {
            doc["queries"][0]["groupBy"] = json!(["service.name"]);
        }
        json!({"document": doc, "dashboard": {"id": "dash_scale"}}).to_string()
    };

    // Individual scalar/table/time_series + 4 concurrent dashboard requests under DASHBOARD_READ_BUDGET.
    let call_dash = |body: String| {
        let tel = scale_tel.clone();
        let lane: Arc<dyn TelemetryReader> = scale_reader.clone();
        async move {
            let val: Value = serde_json::from_str(&body).unwrap();
            let resp = answer_dashboard_read(
                &tel,
                lane,
                DASHBOARD_READ_BUDGET,
                Arc::new(FixedClock::new(Utc::now())),
                "test",
                Some(&val),
                body.as_bytes(),
                Instant::now(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };
    for shape in ["scalar", "table", "time_series"] {
        let ans = call_dash(dash_body(shape)).await;
        assert_eq!(ans["budgetStop"], Value::Null, "{shape}: {ans}");
        assert_eq!(ans["error"], Value::Null, "{shape}: {ans}");
        if shape != "time_series" {
            assert_eq!(
                ans["result"]["rows"][0]["values"]["A"],
                json!(2_640_001.0),
                "{shape}: {ans}"
            );
        }
    }
    let concurrent = join_all((0..4).map(|_| call_dash(dash_body("scalar")))).await;
    for ans in &concurrent {
        assert_eq!(ans["budgetStop"], Value::Null, "{ans}");
        assert_eq!(
            ans["result"]["rows"][0]["values"]["A"],
            json!(2_640_001.0),
            "{ans}"
        );
    }

    // Verify in system.query_log that `idx_ingested_at` pruned >90% of the 10.56M rows on probes.
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let probe_logs: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT read_rows, read_bytes, query_duration_ms, memory_usage \
                 FROM system.query_log \
                 WHERE type = 'QueryFinish' AND current_database = '{db}' \
                   AND query LIKE '%FROM traces_ingested_at%' \
                 ORDER BY event_time_microseconds DESC LIMIT 10"
            ),
            &[],
        )
        .await
        .unwrap();
    assert!(
        !probe_logs.is_empty(),
        "expected probe entries in system.query_log"
    );
    for entry in &probe_logs {
        let read_rows = json_u64(&entry["read_rows"]).unwrap();
        assert!(
            read_rows < 1_000_000,
            "idx_ingested_at must prune >90% of 10.56M rows, read {read_rows}: {entry}"
        );
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {db} SYNC"), &[])
        .await
        .unwrap();
}
