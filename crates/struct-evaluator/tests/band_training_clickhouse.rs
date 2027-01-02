//! Live ClickHouse 26.6.8.7 verification for grouped `BandTrainer` with late-arriving spans:
//! - Three services (`svc-a`, `svc-b`, `svc-c`), `groupBy: ["service.name"]`, `max_groups = 2`,
//!   with late backdated spans promoting `svc-c` into the top 2 ahead of `svc-b`.
//! - Compares selected groups, `dropped_groups = 1`, zero bands for excluded `svc-b`, and fitted
//!   band values against a raw reference run.
//! - Repeats with a failing late-arrival probe (safe raw fallback) and cancellation during both
//!   count and history probes (zero replacement writes).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use futures::future::BoxFuture;
use struct_evaluator::band_training::{
    BandTrainer, BandTrainingConfig, BandTrainingStatus, ClickHouseRunner,
};
use struct_monitor_evaluator::clickhouse::budget::CheckBudget;
use struct_monitor_evaluator::clickhouse::{Admission, Login, Reader, Settings as ChSettings};
use struct_monitor_evaluator::clock::ManualClock;
use struct_monitor_evaluator::event::Event;
use struct_ql::band_training::{BandRow, TrainedState};
use struct_ql::scope::ReadScope;
use struct_ql::{Json, ReadError, ReadOutcome, ReadRequest, TextParser};
use struct_store::{BandTrainingStore, StoreFuture};
use struct_telemetry::{ClickHouse, Config as TelemetryConfig, Connection, Runner};
use url::Url;

const DATABASE: &str = "struct_evaluator_live_band_late";

fn ch_connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL")
            .expect("set STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL"),
        user: std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER")
            .unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

async fn real_reader(db: &str) -> Arc<Reader> {
    let conn = ch_connection();
    let parsed = Url::parse(&conn.endpoint).unwrap();
    let cfg = ChSettings {
        host: parsed.host_str().unwrap().to_string(),
        port: parsed.port_or_known_default().unwrap(),
        database: db.to_string(),
        username: conn.user,
        password: conn.password,
        login: Login::Shared,
        secure: parsed.scheme() == "https",
    };
    Arc::new(
        Reader::connect_trusting(cfg, Admission::monitor(), &[], ReadScope::single(db))
            .await
            .unwrap(),
    )
}

async fn refresh_view(admin: &ClickHouse, db: &str, view: &str) {
    for op in ["START", "REFRESH", "WAIT", "STOP"] {
        admin
            .execute(&format!("SYSTEM {op} VIEW {db}.{view}"), &[])
            .await
            .unwrap();
    }
}

#[derive(Default)]
struct RecordingStore {
    monitors: Vec<(String, Json)>,
    replaced: Mutex<Vec<(String, Vec<BandRow>)>>,
}

impl RecordingStore {
    fn new(doc: Json) -> Arc<Self> {
        Arc::new(Self {
            monitors: vec![("mon-grouped".into(), doc)],
            replaced: Mutex::new(Vec::new()),
        })
    }
}

impl BandTrainingStore for RecordingStore {
    fn condition_monitors(&self) -> StoreFuture<'_, Vec<(String, Json)>> {
        let out = self.monitors.clone();
        Box::pin(async move { Ok(out) })
    }

    fn condition_document<'a>(&'a self, id: &'a str) -> StoreFuture<'a, Option<Json>> {
        let found = self
            .monitors
            .iter()
            .find(|(m, _)| m == id)
            .map(|(_, d)| d.clone());
        Box::pin(async move { Ok(found) })
    }

    fn training_states(&self) -> StoreFuture<'_, HashMap<String, TrainedState>> {
        Box::pin(async move { Ok(HashMap::new()) })
    }

    fn replace_bands<'a>(
        &'a self,
        monitor_id: &'a str,
        _version: &'a str,
        rows: &'a [BandRow],
        _trained_at: DateTime<Utc>,
    ) -> StoreFuture<'a, bool> {
        self.replaced
            .lock()
            .unwrap()
            .push((monitor_id.to_string(), rows.to_vec()));
        Box::pin(async move { Ok(true) })
    }
}

enum Mode {
    PassThrough,
    RawOnly,
    FailProbe,
    CancelOnProbe(usize),
}

struct WrappedReader {
    inner: Arc<Reader>,
    mode: Mode,
    stop: Arc<Event>,
    probes_seen: Mutex<usize>,
}

impl ClickHouseRunner for WrappedReader {
    fn read<'a>(
        &'a self,
        request: &'a ReadRequest,
        budget: &'a CheckBudget,
    ) -> BoxFuture<'a, ReadOutcome> {
        Box::pin(async move {
            match self.mode {
                Mode::RawOnly
                    if request.sql.contains("rollup_")
                        || request.sql.contains("ingested_at_cutovers") =>
                {
                    return ReadOutcome::Rows(Vec::new());
                }
                Mode::FailProbe if request.sql.contains("traces_ingested_at") => {
                    return ReadOutcome::Failed(ReadError {
                        message: "Code: 159. Timeout exceeded".into(),
                        type_name: "DatabaseError".into(),
                    });
                }
                Mode::CancelOnProbe(target) if request.sql.contains("traces_ingested_at") => {
                    let mut n = self.probes_seen.lock().unwrap();
                    *n += 1;
                    if *n == target {
                        self.stop.set();
                    }
                }
                _ => {}
            }
            ClickHouseRunner::read(self.inner.as_ref(), request, budget).await
        })
    }
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn grouped_band_trainer_selects_late_promoted_service_and_handles_failure_and_cancel() {
    let conn = ch_connection();
    let admin = ClickHouse::new(conn.clone()).unwrap();
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
    Runner::new(TelemetryConfig {
        connection: conn,
        database: DATABASE.into(),
        lock: Default::default(),
    })
    .unwrap()
    .migrate()
    .await
    .unwrap();
    let views: Vec<serde_json::Value> = admin
        .rows(
            &format!("SELECT view FROM system.view_refreshes WHERE database = '{DATABASE}'"),
            &[],
        )
        .await
        .unwrap();
    for v in views {
        let name = v["view"].as_str().unwrap();
        admin
            .execute(&format!("SYSTEM STOP VIEW {DATABASE}.`{name}`"), &[])
            .await
            .unwrap();
    }

    let now = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap();
    let fmt = |t: DateTime<Utc>| t.format("%Y-%m-%d %H:%M:%S%.6f").to_string();

    // Seed 30 hours of on-time spans so all 3 services have enough points to fit bands:
    // svc-a: 4 per hour (120 total), svc-b: 3 per hour (90 total), svc-c: 1 per hour (30 total).
    let mut rows = Vec::new();
    for h in 1..=30 {
        let base = now - TimeDelta::hours(h) + TimeDelta::minutes(10);
        let ing = fmt(base + TimeDelta::seconds(5));
        for (svc, count) in [("svc-a", 4), ("svc-b", 3), ("svc-c", 1)] {
            for k in 0..count {
                let ts = fmt(base + TimeDelta::seconds(k));
                rows.push(format!(
                    "('{ts}', '', '', 'op', 'Server', '{svc}', map('service.name', '{svc}'), 1000000, 'Ok', '{ing}')"
                ));
            }
        }
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode, IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();

    // Populate R1 for all 30 seeded on-time hours (the 3-hour sweep only covers the last 3h)
    // and run sweep + refresh so rollup_refreshes records live timestamps.
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.span_metrics_1m_mv \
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
                 FROM {DATABASE}.otel_traces \
                 GROUP BY toStartOfMinute(Timestamp), ServiceName"
            ),
            &[],
        )
        .await
        .unwrap();
    for view in ["span_metrics_1m_sweep", "span_metrics_1m_refresh"] {
        refresh_view(&admin, DATABASE, view).await;
    }

    // Insert 100 late backdated spans for svc-c at now-5m (outside 3m refresh window),
    // raising svc-c from 30 -> 130 so top-2 becomes [svc-c, svc-a] and svc-b (90) is dropped!
    let late_rows: Vec<String> = (0..100)
        .map(|k| {
            let ts = fmt(now - TimeDelta::minutes(5) + TimeDelta::milliseconds(k * 100));
            format!(
                "('{ts}', '', '', 'op', 'Server', 'svc-c', map('service.name', 'svc-c'), 1000000, 'Ok')"
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.otel_traces \
                 (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, ResourceAttributes, \
                  Duration, StatusCode) VALUES {}",
                late_rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    refresh_view(&admin, DATABASE, "span_metrics_1m_refresh").await;

    let doc = Json::parse(
        r#"{
            "version": "struct-condition/1",
            "kind": "monitor",
            "queries": [{
                "name": "A", "signal": "traces",
                "aggregation": "count()", "window": "1h",
                "groupBy": ["service.name"]
            }],
            "detect": {"kind": "anomaly", "on": "A", "direction": "above"}
        }"#,
    )
    .unwrap();
    let mut cfg = BandTrainingConfig::new(DATABASE, Duration::from_secs(60));
    cfg.max_groups = 2;

    let reader = real_reader(DATABASE).await;
    let run_mode = |mode: Mode| {
        let doc = doc.clone();
        let cfg = cfg.clone();
        let reader = Arc::clone(&reader);
        async move {
            let store = RecordingStore::new(doc);
            let stop = Arc::new(Event::new());
            let wrapped = Arc::new(WrappedReader {
                inner: reader,
                mode,
                stop: Arc::clone(&stop),
                probes_seen: Mutex::new(0),
            });
            let trainer = BandTrainer::new(
                store.clone(),
                wrapped,
                TextParser::shared(),
                Arc::new(ManualClock::new(Utc::now())),
                cfg,
            );
            let reports = trainer.run_sweep(&stop).await;
            let bands = store.replaced.lock().unwrap().clone();
            (reports, bands)
        }
    };

    // Reference raw run vs rollup+probe run vs probe-failure fallback run.
    let (raw_reports, raw_bands) = run_mode(Mode::RawOnly).await;
    let (routed_reports, routed_bands) = run_mode(Mode::PassThrough).await;
    let (fail_reports, fail_bands) = run_mode(Mode::FailProbe).await;

    let group_keys = |bands: &[(String, Vec<BandRow>)]| -> Vec<String> {
        let mut keys: Vec<String> = bands[0]
            .1
            .iter()
            .map(|b| b.group_key.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        keys.sort();
        keys
    };

    for (label, reports, bands) in [
        ("raw", &raw_reports, &raw_bands),
        ("routed", &routed_reports, &routed_bands),
        ("probe_fail", &fail_reports, &fail_bands),
    ] {
        assert_eq!(reports[0].status, BandTrainingStatus::Trained, "{label}");
        assert_eq!(
            reports[0].outcome.dropped_groups, 1,
            "{label}: dropped_groups=1"
        );
        let keys = group_keys(bands);
        assert_eq!(
            keys,
            vec!["service.name=svc-a", "service.name=svc-c"],
            "{label}: late rows must promote svc-c into top 2 and exclude svc-b"
        );
        assert!(
            !bands[0].1.iter().any(|b| b.group_key.contains("svc-b")),
            "{label}: excluded group svc-b must have no bands"
        );
    }
    let sorted = |bands: &[(String, Vec<BandRow>)]| -> Vec<BandRow> {
        let mut rows = bands[0].1.clone();
        rows.sort_by(|a, b| a.group_key.cmp(&b.group_key).then(a.slot.cmp(&b.slot)));
        rows
    };
    assert_eq!(
        sorted(&routed_bands),
        sorted(&raw_bands),
        "routed bands must match raw reference"
    );
    assert_eq!(
        sorted(&fail_bands),
        sorted(&raw_bands),
        "probe-failure bands must match raw reference"
    );

    // Cancellation during count probe (1st probe) and history probe (2nd probe): zero writes!
    for probe_idx in [1usize, 2usize] {
        let (_reports, bands) = run_mode(Mode::CancelOnProbe(probe_idx)).await;
        assert!(
            bands.is_empty(),
            "cancellation at probe {probe_idx} must write zero replacement bands"
        );
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
