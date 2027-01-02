//! Concurrent catalog calls against a reader with an independent answer for each of the three
//! views. Every read takes a millisecond so that concurrent calls overlap deterministically.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::join_all;
use struct_api::store::telemetry::{
    Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_ql::rollups::{catalog_reads_in, cutovers_read_in};
use struct_ql::scope::{ReadScope, Words};
use struct_ql::{ReadRequest, Row, RowValue};

type Answer = Result<Vec<Row>, QueryReadError>;

struct Reader {
    scope: ReadScope,
    sent: Mutex<Vec<usize>>,
    answers: Mutex<[Answer; 4]>,
}

fn row(columns: &[(&str, &str)]) -> Row {
    Row::new(
        columns
            .iter()
            .map(|(name, value)| (name.to_string(), RowValue::Str(value.to_string())))
            .collect(),
    )
}

fn busy() -> Answer {
    Err(QueryReadError::server(
        Some(202),
        "Too many simultaneous queries for user",
    ))
}

impl Reader {
    fn new(share: &str) -> Arc<Self> {
        Arc::new(Self {
            scope: ReadScope::with_share(
                "default",
                "SQL_struct_share",
                share,
                "struct.share",
                Vec::new(),
                Words::installation(),
            ),
            sent: Mutex::default(),
            answers: Mutex::new([
                Ok(Vec::new()),
                Ok(vec![row(&[
                    ("view", "span_metrics_1m_refresh"),
                    ("covered_until", "2026-12-09T20:00:00Z"),
                ])]),
                Ok(vec![row(&[
                    ("RollupFamily", "span_metrics"),
                    ("Dimension", "struct.capture.completion"),
                    ("Since", "2026-12-01T00:00:00Z"),
                ])]),
                Ok(vec![row(&[
                    ("RawTable", "otel_traces"),
                    ("Since", "2026-12-01T00:00:00Z"),
                ])]),
            ]),
        })
    }

    fn sent(&self) -> Vec<usize> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }
}

#[async_trait]
impl TelemetryReader for Reader {
    async fn query(&self, request: &ReadRequest) -> Answer {
        let mut expected = catalog_reads_in(self.scope());
        expected.push(cutovers_read_in(self.scope()));
        let index = expected
            .iter()
            .position(|(sql, settings)| sql == &request.sql && settings == &request.settings)
            .expect("only the reader's scoped catalog reads with their original settings");
        self.sent.lock().unwrap().push(index);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        self.answers.lock().unwrap()[index].clone()
    }

    async fn service_arrivals(
        &self,
        _: DateTime<Utc>,
        _: DateTime<Utc>,
        _: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        unreachable!()
    }

    async fn query_bound(&self, _: &Read) -> Answer {
        unreachable!()
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

#[tokio::test(start_paused = true)]
async fn concurrent_misses_share_success_or_refusal_but_the_next_call_can_retry() {
    let reader = Reader::new("one");
    let telemetry = Telemetry::new(reader.clone());
    reader.answers.lock().unwrap()[0] = busy();
    let burst = || join_all((0..24).map(|_| telemetry.rollup_catalog()));
    assert!(burst().await.iter().all(Vec::is_empty));
    assert_eq!(reader.sent(), [0]);

    reader.answers.lock().unwrap()[0] = Ok(Vec::new());
    let catalogs = burst().await;
    assert_eq!(catalogs[0].len(), 1);
    assert!(catalogs.iter().all(|c| *c == catalogs[0]));
    assert_eq!(reader.sent(), [0, 1, 2, 3]);
    assert_eq!(telemetry.rollup_catalog().await, catalogs[0]);
    assert!(reader.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancelling_one_waiter_preserves_the_read_for_the_other_and_scopes_stay_separate() {
    let a = Reader::new("a");
    let b = Reader::new("b");
    b.answers.lock().unwrap()[1] = Ok(Vec::new());
    let first = Telemetry::new(a.clone());
    let mut other = first.clone();
    other.reader = b.clone();

    let mut leader = Box::pin(first.rollup_catalog());
    assert!(futures_util::poll!(&mut leader).is_pending());
    let mut waiter = Box::pin(first.rollup_catalog());
    assert!(futures_util::poll!(&mut waiter).is_pending());
    drop(leader);
    let (one, two) = tokio::join!(waiter, other.rollup_catalog());
    assert_eq!(one.len(), 1);
    assert!(two.is_empty());
    assert_eq!(a.sent(), [0, 1, 2, 3]);
    assert_eq!(b.sent(), [0, 1, 2, 3]);
    assert!(other.rollup_catalog().await.is_empty());
    assert_eq!(first.rollup_catalog().await, one);
    assert!(a.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn throttling_reuses_only_verified_coverage_and_never_resets_its_expiry() {
    use tokio::time::{advance, Duration, Instant};

    for refused in 0..4 {
        let reader = Reader::new("one");
        reader.answers.lock().unwrap()[0] = Ok(vec![row(&[
            ("RollupFamily", "span_metrics"),
            ("Dimension", "http.route"),
        ])]);
        let telemetry = Telemetry::new(reader.clone());
        let started = Instant::now();
        let verified = telemetry.rollup_catalog().await;
        assert!(!verified[0].dimensions.iter().any(|d| d == "http.route"));
        assert_eq!(reader.sent(), [0, 1, 2, 3]);
        reader.answers.lock().unwrap()[refused] = busy();
        let burst = || join_all((0..24).map(|_| telemetry.rollup_catalog()));

        advance(Duration::from_secs(49)).await;
        assert_eq!(telemetry.rollup_catalog().await, verified);
        assert!(reader.sent().is_empty());
        for seconds in [50, 53, 56, 59] {
            advance(Duration::from_secs(seconds) - started.elapsed()).await;
            assert!(burst().await.iter().all(|c| *c == verified));
            assert_eq!(reader.sent(), &([0, 1, 2, 3][..=refused]));
            // A busy response does not send the next burst straight back to ClickHouse.
            assert!(burst().await.iter().all(|c| *c == verified));
            assert!(reader.sent().is_empty());
        }

        // Exactly 60 seconds from the start of verification, even inside the last pause.
        advance(Duration::from_secs(60) - started.elapsed()).await;
        assert!(burst().await.iter().all(Vec::is_empty));
        assert_eq!(reader.sent(), &([0, 1, 2, 3][..=refused]));
        advance(Duration::from_secs(60)).await;
        assert!(burst().await.iter().all(Vec::is_empty));
        assert_eq!(reader.sent(), &([0, 1, 2, 3][..=refused]));

        // As soon as the refusal lifts, the next call succeeds.
        let recovered = Reader::new("one");
        *reader.answers.lock().unwrap() = recovered.answers.lock().unwrap().clone();
        let fresh = telemetry.rollup_catalog().await;
        assert!(fresh[0].dimensions.iter().any(|d| d == "http.route"));
        assert_eq!(reader.sent(), [0, 1, 2, 3]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_partial_refresh_that_saw_a_change_disqualifies_the_old_answer() {
    let overflow = row(&[
        ("RollupFamily", "span_metrics"),
        ("Dimension", "http.route"),
    ]);
    for (index, changed) in [(0, vec![overflow]), (1, Vec::new())] {
        let reader = Reader::new("one");
        let telemetry = Telemetry::new(reader.clone());
        assert_eq!(telemetry.rollup_catalog().await.len(), 1);
        tokio::time::advance(std::time::Duration::from_secs(50)).await;
        reader.answers.lock().unwrap()[index] = Ok(changed);
        reader.answers.lock().unwrap()[index + 1] = busy();
        assert!(telemetry.rollup_catalog().await.is_empty());
        reader.answers.lock().unwrap()[0] = busy();
        assert!(telemetry.rollup_catalog().await.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn successful_invalidation_and_non_capacity_failures_replace_the_old_catalog() {
    let denied = Err(QueryReadError::server(Some(497), "ACCESS_DENIED"));
    let too_heavy = Err(QueryReadError::server(
        Some(241),
        "Query memory limit exceeded",
    ));
    let invalid = Ok(vec![Row::default()]);
    for replacement in [Ok(Vec::new()), denied, too_heavy, invalid] {
        let reader = Reader::new("one");
        let telemetry = Telemetry::new(reader.clone());
        assert_eq!(telemetry.rollup_catalog().await.len(), 1);
        tokio::time::advance(std::time::Duration::from_secs(50)).await;
        reader.answers.lock().unwrap()[1] = replacement;
        assert!(telemetry.rollup_catalog().await.is_empty());
        reader.sent();
        reader.answers.lock().unwrap()[0] = busy();
        tokio::time::advance(std::time::Duration::from_secs(51)).await;
        assert!(telemetry.rollup_catalog().await.is_empty());
        assert!(reader.sent().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_waiter_cannot_revive_coverage_after_invalidation() {
    let reader = Reader::new("one");
    let telemetry = Telemetry::new(reader.clone());
    let mut delayed = Box::pin(telemetry.rollup_catalog());
    assert!(futures_util::poll!(&mut delayed).is_pending());
    assert_eq!(telemetry.rollup_catalog().await.len(), 1);
    tokio::time::advance(std::time::Duration::from_secs(50)).await;
    reader.answers.lock().unwrap()[1] = Ok(Vec::new());
    assert!(telemetry.rollup_catalog().await.is_empty());
    assert!(delayed.await.is_empty());
    assert_eq!(reader.sent(), [0, 1, 2, 3, 0, 1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_last_waiter_discards_partial_evidence_and_abandons_the_refresh() {
    use tokio::time::{advance, Duration};

    let reader = Reader::new("one");
    let telemetry = Telemetry::new(reader.clone());
    assert_eq!(telemetry.rollup_catalog().await.len(), 1);
    assert_eq!(reader.sent(), [0, 1, 2, 3]);

    advance(Duration::from_secs(50)).await;
    reader.answers.lock().unwrap()[0] = Ok(vec![row(&[
        ("RollupFamily", "span_metrics"),
        ("Dimension", "http.route"),
    ])]);
    let mut only = Box::pin(telemetry.rollup_catalog());
    assert!(futures_util::poll!(&mut only).is_pending());
    advance(Duration::from_millis(2)).await;
    assert!(futures_util::poll!(&mut only).is_pending());
    assert_eq!(reader.sent(), [0, 1]);
    drop(only);

    // The interrupted refresh saw a changed overflow set. A new attempt starts at the
    // first view, and even inside the original TTL a refusal cannot reuse the old answer.
    reader.answers.lock().unwrap()[0] = busy();
    assert!(telemetry.rollup_catalog().await.is_empty());
    assert_eq!(reader.sent(), [0]);
    reader.answers.lock().unwrap()[0] = Ok(Vec::new());
    assert_eq!(telemetry.rollup_catalog().await.len(), 1);
    assert_eq!(reader.sent(), [0, 1, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn missing_cutovers_view_keeps_catalog_without_arrival_bounds_while_other_errors_fall_back() {
    let reader = Reader::new("one");
    reader.answers.lock().unwrap()[1] = Ok(vec![row(&[
        ("view", "span_metrics_1m_refresh"),
        ("covered_until", "2026-12-09T20:00:00Z"),
        ("last_success_time", "2026-12-09T20:00:30Z"),
    ])]);
    reader.answers.lock().unwrap()[3] = Err(QueryReadError::server(
        Some(60),
        "Code: 60. DB::Exception: Table default.ingested_at_cutovers does not exist. (UNKNOWN_TABLE)",
    ));
    let telemetry = Telemetry::new(reader.clone());
    let specs = telemetry.rollup_catalog().await;
    assert_eq!(specs.len(), 1);
    assert!(specs[0].arrivals.is_none());

    // A non-missing-table error on ingested_at_cutovers fails closed to raw rows.
    let reader = Reader::new("two");
    reader.answers.lock().unwrap()[3] = Err(QueryReadError::server(Some(497), "ACCESS_DENIED"));
    let telemetry = Telemetry::new(reader);
    assert!(telemetry.rollup_catalog().await.is_empty());
}
