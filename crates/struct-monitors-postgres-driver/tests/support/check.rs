use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use struct_monitors::monitor_evaluator_repository::ClaimedCheck;
use struct_monitors::reader::ReadAnswer;
use struct_monitors::{Host, Reader};
use struct_ql::value::{Row, RowValue};
use struct_ql::{ReadRequest, Timestamp};

use super::support::{t, TestDb, SCHEMA};

pub const TOKEN_A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
pub const PIPELINE: &str = "evaluator";

pub fn plus(at: Timestamp, seconds: i64) -> Timestamp {
    Timestamp::from_unix_micros(at.unix_micros() + seconds * 1_000_000).unwrap()
}

pub fn clock() -> Timestamp {
    t("2026-10-30T12:02:30Z")
}

pub fn due() -> Timestamp {
    t("2026-10-30T12:00:00Z")
}

pub async fn freeze_clock(db: &TestDb, at: Timestamp) {
    db.exec(&format!(
        "INSERT INTO test_clock.instant (id, at) VALUES (1, '{}') ON CONFLICT (id) DO UPDATE SET at = EXCLUDED.at",
        at.iso_us()
    )).await;
}

pub async fn leased(
    prefix: &str,
    connections: u32,
    monitors: &[&str],
    due_at: Timestamp,
) -> TestDb {
    let db = TestDb::create(prefix, connections).await;
    freeze_clock(&db, clock()).await;
    for monitor in monitors {
        db.exec(&format!(
            "INSERT INTO {SCHEMA}.monitors (id, name, source_type, source_config, evaluation_window_seconds, \
             cadence_seconds, threshold, next_eval_at, lease_owner, lease_token, lease_until, attempts, claimed_at) \
             VALUES ('{monitor}', 'monitor {monitor}', 'condition', '{{}}', 300, 300, '{{}}', '{}', \
             'replica-a', '{TOKEN_A}', '{}', 1, '{}')",
            due_at.iso_us(), plus(clock(), 60).iso_us(), clock().iso_us()
        )).await;
    }
    db
}

pub fn claim() -> ClaimedCheck {
    ClaimedCheck {
        monitor_id: "m1".into(),
        due_at: due(),
        retry_eval_at: None,
        lease_token: TOKEN_A.into(),
        lease_until: plus(clock(), 60),
        attempts: 1,
        lease_expired: false,
        cadence_seconds: Some(300),
        last_evaluated_at: None,
        poll_overdue: false,
    }
}

pub struct TestClock {
    pub started: Instant,
    bound: Option<f64>,
    ids: AtomicU64,
}

impl TestClock {
    pub fn new(bound: Option<f64>) -> Self {
        Self {
            started: Instant::now(),
            bound,
            ids: AtomicU64::new(1),
        }
    }
}

impl Host for TestClock {
    fn now(&self) -> Timestamp {
        clock()
    }
    fn monotonic(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
    fn sleep(&self, seconds: f64) -> impl std::future::Future<Output = ()> + Send {
        tokio::time::sleep(Duration::from_secs_f64(seconds.max(0.0)))
    }
    fn random(&self) -> f64 {
        0.5
    }
    fn new_uuid(&self) -> String {
        let n = self.ids.fetch_add(1, Ordering::Relaxed);
        format!("00000000-0000-4000-8000-{n:012}")
    }
    fn page_wait_until(&self) -> Option<f64> {
        self.bound
    }
}

pub struct Counts {
    grouped: bool,
    queries: AtomicUsize,
}

impl Counts {
    pub fn new(grouped: bool) -> Self {
        Self {
            grouped,
            queries: AtomicUsize::new(0),
        }
    }

    pub fn assert_read(&self) {
        assert_eq!(self.queries.load(Ordering::Relaxed), 4);
    }
}

impl Reader for Counts {
    fn read(
        &self,
        request: &ReadRequest,
        _: f64,
    ) -> impl std::future::Future<Output = ReadAnswer> + Send {
        use struct_ql::SettingValue;
        let sql = &request.sql;
        let catalog = [
            "SELECT RollupFamily, Dimension FROM metrics.rollup_overflow",
            "SELECT view, covered_until, last_success_time FROM metrics.rollup_refreshes",
            "SELECT RollupFamily, Dimension, Since FROM metrics.rollup_dimension_changes",
            "SELECT RawTable, Since FROM metrics.ingested_at_cutovers",
        ];
        let index = self.queries.fetch_add(1, Ordering::Relaxed);
        let rows = if let Some(expected) = catalog.get(index) {
            assert_eq!(sql, expected);
            assert!(request.parameters.is_empty());
            assert_eq!(
                request.settings,
                [("max_execution_time".into(), SettingValue::Int(30))]
            );
            Vec::new()
        } else {
            let (expected, start) = if self.grouped {
                ("SELECT SpanAttributes['http.route'] AS g0, count() AS value FROM traces WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} AND 1 AND CaptureCompletion != 'incomplete' GROUP BY g0", "11:55")
            } else {
                ("SELECT toStartOfInterval(Timestamp, INTERVAL 60 SECOND) AS b, count() AS value FROM traces WHERE Timestamp >= {p0:DateTime64(9, 'UTC')} AND Timestamp < {p1:DateTime64(9, 'UTC')} AND 1 AND CaptureCompletion != 'incomplete' GROUP BY b", "11:45")
            };
            assert_eq!(sql, expected);
            assert_eq!(
                request.parameters,
                [
                    (
                        "p0".into(),
                        struct_ql::ParamValue::str(format!("2026-10-30 {start}:00.000000"))
                    ),
                    (
                        "p1".into(),
                        struct_ql::ParamValue::str("2026-10-30 12:00:00.000000")
                    ),
                ]
            );
            assert_eq!(
                request.settings,
                [
                    ("max_execution_time".into(), SettingValue::Int(30)),
                    (
                        "max_result_rows".into(),
                        SettingValue::Int(if self.grouped { 5000 } else { 100000 })
                    ),
                    (
                        "result_overflow_mode".into(),
                        SettingValue::Str("throw".into())
                    ),
                    ("max_memory_usage".into(), SettingValue::Int(500000000)),
                    ("max_bytes_to_read".into(), SettingValue::Int(10000000000)),
                    ("readonly".into(), SettingValue::Int(1)),
                ]
            );
            if self.grouped {
                ["/a", "/b"]
                    .into_iter()
                    .map(|route| {
                        Row::new(vec![
                            ("g0".into(), RowValue::Str(route.into())),
                            ("value".into(), RowValue::Float(25.0)),
                        ])
                    })
                    .collect()
            } else {
                (1..=15)
                    .rev()
                    .map(|minute| {
                        Row::new(vec![
                            ("b".into(), RowValue::DateTime(plus(due(), -60 * minute))),
                            ("value".into(), RowValue::Float(20.0)),
                        ])
                    })
                    .collect()
            }
        };
        std::future::ready(ReadAnswer::Rows(rows))
    }
}
