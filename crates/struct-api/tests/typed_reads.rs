//! The telemetry reads of typed Observation records, with an encoding source and a reader that
//! answers from no database: what each read path sends, and how it treats the encodings' version.
//! The statements themselves are compared with the hosted routes' by the recorded cases; these
//! tests hold the paths' own rules.
//!
//! - A monitor's check reads the typed relation when its condition reads traces or logs and the
//!   telemetry has a source, reads the version again after each attempt, runs again once for a new
//!   version, and fails as the hosted check does when the encodings can't be read.
//! - An each-new-row check runs again from its stored cursor, and keeps it when the encodings fail
//!   or their version read after it fails or runs past the budget.
//! - The query route's run, the services listing, the row estimates and the name checks read the
//!   same encodings; the name checks and the catalog share one read of them at a time.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use struct_api::store::telemetry::check::{self, Budget, Inputs, Ran};
use struct_api::store::telemetry::encodings::{
    Encodings, StoredEncodings, STORE_FAILURE, STORE_GRACE,
};
use struct_api::store::telemetry::estimate::{estimate_monitor, Deadline};
use struct_api::store::telemetry::{
    answer_document, typed_event_arrivals_read, Arrival, QueryReadError, Read, ReadError,
    Telemetry, TelemetryReader,
};
use struct_api::time::{Clock, FixedClock, SystemClock};
use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::contract::Signal;
use struct_ql::estimate::MonitorStatementOptions;
use struct_ql::interfaces::RowCursor;
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::validate::{LookupKind, NameLookup};
use struct_ql::{ConditionResult, Json, Monitor, Row, RowValue, Timestamp};
use tokio::sync::Semaphore;

/// A log event's encoding, as `observation_encodings` stores it: `checkout.done`, with one field.
const CHECKOUT: (&str, &str) = (
    "6a130a6467a6228b37b844ba66a8424ff6cf4461c00555731bf0ad8a6e94c38a",
    r#"{"definition_id":"def_checkout","event_name":"checkout.done","fields":[{"name":"checkout.status","type":"int"}],"kind":"event","output_id":"out_done","severity":"info","static":[],"version":1}"#,
);

fn encodings(version: i64) -> Vec<(String, String)> {
    if version == 0 {
        return Vec::new();
    }
    vec![(CHECKOUT.0.to_string(), CHECKOUT.1.to_string())]
}

/// An encoding source whose version is read from `versions` in turn (the last one again once
/// they run out), or that fails every read.
struct Source {
    versions: Vec<i64>,
    version_reads: AtomicUsize,
    loads: AtomicUsize,
    failing: bool,
    /// A new version at every read, for ever: the read's number from 1.
    increasing: bool,
    /// The version reads from the one numbered so on (from 0) fail.
    fails_from: Option<usize>,
    /// The version reads from the one numbered so on (from 0) never end.
    hangs_from: Option<usize>,
    /// The clock each version read moves on, and by how much.
    ticks: Option<(Arc<FixedClock>, chrono::Duration)>,
    /// What each load waits for before it reads: one permit a load.
    gate: Option<Arc<Semaphore>>,
}

impl Source {
    fn with(versions: &[i64]) -> Source {
        Source {
            versions: versions.to_vec(),
            version_reads: AtomicUsize::new(0),
            loads: AtomicUsize::new(0),
            failing: false,
            increasing: false,
            fails_from: None,
            hangs_from: None,
            ticks: None,
            gate: None,
        }
    }

    fn at(versions: &[i64]) -> Arc<Source> {
        Arc::new(Source::with(versions))
    }

    fn failing() -> Arc<Source> {
        Arc::new(Source {
            failing: true,
            ..Source::with(&[1])
        })
    }

    async fn next_version(&self) -> Result<i64, String> {
        let read = self.version_reads.fetch_add(1, Ordering::SeqCst);
        if let Some((clock, by)) = &self.ticks {
            clock.advance(*by);
        }
        if self.fails_from.is_some_and(|from| read >= from) {
            return Err(STORE_FAILURE.into());
        }
        if self.hangs_from.is_some_and(|from| read >= from) {
            std::future::pending::<()>().await;
        }
        if self.increasing {
            return Ok(read as i64 + 1);
        }
        Ok(self.versions[read.min(self.versions.len() - 1)])
    }
}

#[async_trait]
impl Encodings for Source {
    async fn version(&self) -> Result<i64, String> {
        if self.failing {
            return Err(STORE_FAILURE.into());
        }
        self.next_version().await
    }

    async fn load(&self) -> Result<Arc<ObservationCatalog>, String> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        let version = self.version().await?;
        let (catalog, _) = ObservationCatalog::from_encodings(version, &encodings(version))
            .map_err(|error| error.class)?;
        Ok(Arc::new(catalog))
    }

    async fn at(&self, version: i64) -> Result<Arc<Vec<(String, String)>>, String> {
        if self.failing {
            return Err(STORE_FAILURE.into());
        }
        Ok(Arc::new(encodings(version)))
    }
}

/// A reader that answers from no database: a count is `count`, everything else no rows. It keeps
/// every statement it is asked.
struct Recording {
    count: i64,
    asked: Mutex<Vec<String>>,
    typed_listings: AtomicI64,
}

impl Recording {
    fn new(count: i64) -> Arc<Recording> {
        Arc::new(Recording {
            count,
            asked: Mutex::new(Vec::new()),
            typed_listings: AtomicI64::new(0),
        })
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn typed(&self) -> Vec<String> {
        self.asked()
            .into_iter()
            .filter(|sql| sql.contains("obs_events"))
            .collect()
    }
}

#[async_trait]
impl TelemetryReader for Recording {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn service_arrivals_with(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
        observations: Arc<ObservationCatalog>,
        _deadline: tokio::time::Instant,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.typed_listings
            .fetch_add(observations.version, Ordering::SeqCst);
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.asked.lock().unwrap().push(read.sql.clone());
        if read.sql.starts_with("SELECT count() AS value") {
            return Ok(vec![Row::new(vec![(
                "value".into(),
                RowValue::Int(self.count.into()),
            )])]);
        }
        if read.sql.starts_with("EXPLAIN ESTIMATE") {
            return Ok(vec![Row::new(vec![
                ("table".into(), RowValue::Str("observation_events".into())),
                ("rows".into(), RowValue::Int(12)),
            ])]);
        }
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        static SCOPE: std::sync::LazyLock<ReadScope> =
            std::sync::LazyLock::new(|| ReadScope::single("telemetry"));
        &SCOPE
    }
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, 14, 0, 0).unwrap()
}

fn timestamp(at: DateTime<Utc>) -> Timestamp {
    Timestamp::from_unix_micros(at.timestamp_micros()).unwrap()
}

fn monitor(signal: &str, filter: &str) -> Monitor {
    let document = serde_json::json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "A", "signal": signal, "aggregation": "count()", "filter": filter}],
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}
    });
    Monitor::from_json(&Json::parse(&document.to_string()).unwrap()).unwrap()
}

fn metrics_monitor() -> Monitor {
    let document = serde_json::json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
        "queries": [{"name": "A", "signal": "metrics",
                     "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}}],
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}
    });
    Monitor::from_json(&Json::parse(&document.to_string()).unwrap()).unwrap()
}

/// One check of `doc` over `telemetry` at [`now`], under a fresh 60-second budget.
async fn check_once(telemetry: &Telemetry, doc: Monitor) -> Ran {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let own = Deadline::new(clock, 60.0);
    check::run(
        telemetry,
        doc,
        timestamp(now()),
        Routing {
            catalog: Vec::new(),
            now: timestamp(now()),
        },
        Inputs::default(),
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap()
}

fn value_and_error(ran: &Ran) -> (Option<f64>, Option<String>) {
    match ran {
        Ran::Done { result, .. } => (
            result.groups.first().and_then(|group| group.value),
            result.error.clone(),
        ),
        Ran::Raised { text, .. } => panic!("the check raised: {text}"),
    }
}

const NATIVE: &str = "service.name = 'checkout' AND log.event_name = 'checkout.done'";

#[tokio::test]
async fn a_check_of_logs_reads_the_typed_records_of_the_installation_s_encodings() {
    let reader = Recording::new(24);
    let source = Source::at(&[3]);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    let ran = check_once(&telemetry, monitor("logs", NATIVE)).await;
    assert_eq!(value_and_error(&ran), (Some(24.0), None));
    let typed = reader.typed();
    assert_eq!(
        typed.len(),
        1,
        "one read, of both sources: {:?}",
        reader.asked()
    );
    assert!(typed[0].contains(" UNION ALL "), "{}", typed[0]);
    // The version is read before the attempt (the load) and after it.
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 2);
    assert_eq!(source.loads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_a_source_or_reading_metrics_only_a_check_reads_no_encodings() {
    let reader = Recording::new(24);
    let telemetry = Telemetry::new(reader.clone());
    check_once(&telemetry, monitor("logs", NATIVE)).await;
    assert!(reader.typed().is_empty(), "{:?}", reader.asked());

    let reader = Recording::new(24);
    let source = Source::at(&[3]);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    check_once(&telemetry, metrics_monitor()).await;
    // Metrics have no typed records: the encodings are never read.
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 0);
    assert!(reader.typed().is_empty());
}

#[tokio::test]
async fn an_installation_at_version_0_reads_today_s_rows_alone() {
    let reader = Recording::new(2);
    let source = Source::at(&[0]);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    let ran = check_once(&telemetry, monitor("logs", NATIVE)).await;
    assert_eq!(value_and_error(&ran), (Some(2.0), None));
    assert!(reader.typed().is_empty(), "{:?}", reader.asked());
    // The version is still read after the attempt: a publication meanwhile runs it again.
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_version_published_during_the_check_runs_it_again_with_the_new_encodings() {
    let reader = Recording::new(5);
    // 0 at the first load, 1 after the first attempt; then 1 at the second load and after it.
    let source = Source::at(&[0, 1, 1, 1]);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    let ran = check_once(&telemetry, monitor("logs", NATIVE)).await;
    assert_eq!(value_and_error(&ran), (Some(5.0), None));
    let counts: Vec<String> = reader
        .asked()
        .into_iter()
        .filter(|sql| sql.starts_with("SELECT count() AS value"))
        .collect();
    assert_eq!(counts.len(), 2, "{counts:?}");
    assert!(
        !counts[0].contains("obs_events"),
        "the first attempt had no encodings"
    );
    assert!(counts[1].contains("obs_events"), "the second read them");
    assert_eq!(source.loads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn encodings_that_can_t_be_read_are_the_check_s_error() {
    let reader = Recording::new(5);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::failing());
    let ran = check_once(&telemetry, monitor("logs", NATIVE)).await;
    assert_eq!(
        value_and_error(&ran).1.as_deref(),
        Some(
            "Observation encodings unavailable: the installation's Observation encodings \
             couldn't be read (StoreError)"
        )
    );
    // Nothing was read: the check stops before its reads.
    assert!(reader.asked().is_empty(), "{:?}", reader.asked());
}

#[tokio::test]
async fn a_version_that_changes_during_every_attempt_is_the_check_s_error() {
    let reader = Recording::new(5);
    // A new version at every read, for ever, and ten seconds of the check's sixty gone with each:
    // the check runs three times, then the version read after the third leaves no time.
    let clock = Arc::new(FixedClock::new(now()));
    let source = Arc::new(Source {
        increasing: true,
        ticks: Some((clock.clone(), chrono::Duration::seconds(10))),
        ..Source::with(&[1])
    });
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    let own = Deadline::new(clock, 60.0);
    let ran = check::run(
        &telemetry,
        monitor("logs", NATIVE),
        timestamp(now()),
        Routing {
            catalog: Vec::new(),
            now: timestamp(now()),
        },
        Inputs::default(),
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap();
    // The check's error, never a stale answer.
    assert_eq!(
        value_and_error(&ran),
        (
            None,
            Some(struct_ql::limits::time_budget_error(
                struct_ql::limits::CONDITION_TIME_BUDGET_SECONDS
            ))
        )
    );
    let counts = reader
        .asked()
        .into_iter()
        .filter(|sql| sql.starts_with("SELECT count() AS value"))
        .count();
    assert_eq!(counts, 3);
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 6);
    assert_eq!(source.loads.load(Ordering::SeqCst), 3);
}

/// Each statement a reader was asked, with its parameters.
type Asked = Vec<(String, Vec<(String, String)>)>;

/// A reader that answers an each-new-row check: today's new rows are `rows`, the typed read finds
/// no typed event and none waiting. It keeps every statement with its parameters.
struct NewRowsReader {
    rows: Vec<Row>,
    asked: Mutex<Asked>,
}

impl NewRowsReader {
    fn new(rows: Vec<Row>) -> Arc<NewRowsReader> {
        Arc::new(NewRowsReader {
            rows,
            asked: Mutex::new(Vec::new()),
        })
    }

    /// The parameters of each read of today's new rows.
    fn todays_reads(&self) -> Vec<Vec<(String, String)>> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| sql.starts_with("WITH new_rows AS"))
            .map(|(_, parameters)| parameters.clone())
            .collect()
    }

    fn typed_reads(&self) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(sql, _)| sql.contains("obs_events"))
            .count()
    }
}

#[async_trait]
impl TelemetryReader for NewRowsReader {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.asked
            .lock()
            .unwrap()
            .push((read.sql.clone(), read.parameters.clone()));
        if read.sql.contains("waiting_first") {
            // No typed event, and none waiting: one row with an empty hash.
            return Ok(vec![Row::new(vec![
                ("h".into(), RowValue::Str(String::new())),
                ("waiting_first".into(), RowValue::Null),
            ])]);
        }
        if read.sql.starts_with("WITH new_rows AS") {
            return Ok(self.rows.clone());
        }
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        static SCOPE: std::sync::LazyLock<ReadScope> =
            std::sync::LazyLock::new(|| ReadScope::single("telemetry"));
        &SCOPE
    }
}

/// One of today's new log rows of `checkout`, ingested at `ingested`.
fn new_row(hash: &str, ingested: DateTime<Utc>) -> Row {
    let text = |value: &str| RowValue::Str(value.to_owned());
    Row::new(vec![
        (
            "Timestamp".into(),
            RowValue::DateTime(timestamp(ingested - chrono::Duration::seconds(1))),
        ),
        ("ingested".into(), RowValue::DateTime(timestamp(ingested))),
        ("ServiceName".into(), text("checkout")),
        ("SeverityText".into(), text("INFO")),
        ("Body".into(), text("checkout done")),
        ("TraceId".into(), text("")),
        ("SpanId".into(), text("")),
        ("LogAttributes".into(), RowValue::Map(Vec::new())),
        ("h".into(), text(hash)),
    ])
}

fn each_new_row_monitor() -> Monitor {
    let document = serde_json::json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "mode": "each_new_row",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()",
                     "filter": "service.name = 'checkout'"}],
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 0}
    });
    Monitor::from_json(&Json::parse(&document.to_string()).unwrap()).unwrap()
}

/// The cursor a monitor's earlier checks stored: ten minutes before [`now`].
fn stored_cursor() -> RowCursor {
    RowCursor {
        ingested_at: timestamp(now() - chrono::Duration::minutes(10)),
        row_hash: None,
    }
}

/// One each-new-row check at [`now`] from `cursor`, under a sixty-second budget on `clock`: its
/// result.
async fn check_rows_from(
    telemetry: &Telemetry,
    cursor: Option<RowCursor>,
    clock: Arc<dyn Clock>,
) -> ConditionResult {
    let own = Deadline::new(clock, 60.0);
    let ran = check::run(
        telemetry,
        each_new_row_monitor(),
        timestamp(now()),
        Routing {
            catalog: Vec::new(),
            now: timestamp(now()),
        },
        Inputs {
            cursor,
            ..Inputs::default()
        },
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap();
    match ran {
        Ran::Done { result, .. } => result,
        Ran::Raised { text, .. } => panic!("the check raised: {text}"),
    }
}

/// The emitted rows' hashes and the cursor to store next.
fn rows_and_cursor(result: &ConditionResult) -> (Vec<String>, Option<RowCursor>) {
    let new_rows = result.new_rows.as_ref().expect("an each-new-row result");
    (
        new_rows.rows.iter().map(|row| row.id.clone()).collect(),
        new_rows.cursor.clone(),
    )
}

#[tokio::test]
async fn an_each_new_row_check_runs_again_from_its_stored_cursor_after_a_publication() {
    let reader = NewRowsReader::new(vec![
        new_row("a1", now() - chrono::Duration::minutes(5)),
        new_row("a2", now() - chrono::Duration::minutes(4)),
    ]);
    // 3 at the load, 4 after the first attempt; then 4 at the second load and after it.
    let source = Source::at(&[3, 4, 4, 4]);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source.clone());
    let result = check_rows_from(&telemetry, Some(stored_cursor()), Arc::new(SystemClock)).await;
    assert_eq!(result.error, None);
    // Each row once, and the cursor after them: the second attempt's answer alone.
    let (rows, cursor) = rows_and_cursor(&result);
    assert_eq!(rows, ["a1", "a2"]);
    assert_eq!(
        cursor,
        Some(RowCursor {
            ingested_at: timestamp(now() - chrono::Duration::seconds(30)),
            row_hash: None,
        })
    );
    // Both attempts read from the stored cursor, the second as the first did, typed side and all.
    let reads = reader.todays_reads();
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert_eq!(reads[0], reads[1]);
    let from = stored_cursor().ingested_at.ts();
    assert!(
        reads[0].iter().any(|(_, value)| *value == from),
        "{from} in {:?}",
        reads[0]
    );
    assert_eq!(reader.typed_reads(), 2);
    assert_eq!(source.loads.load(Ordering::SeqCst), 2);
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn an_each_new_row_check_whose_encodings_can_t_be_loaded_keeps_its_cursor() {
    let unavailable = "Observation encodings unavailable: the installation's Observation \
                       encodings couldn't be read (StoreError)";
    for cursor in [Some(stored_cursor()), None] {
        let reader = NewRowsReader::new(vec![new_row("a1", now() - chrono::Duration::minutes(5))]);
        let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::failing());
        let result = check_rows_from(&telemetry, cursor.clone(), Arc::new(SystemClock)).await;
        assert_eq!(result.error.as_deref(), Some(unavailable));
        assert_eq!(rows_and_cursor(&result), (Vec::new(), cursor));
        assert!(reader.asked.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_each_new_row_check_whose_version_read_after_it_fails_keeps_its_cursor() {
    let reader = NewRowsReader::new(vec![new_row("a1", now() - chrono::Duration::minutes(5))]);
    // The load's version read answers; the one after the attempt fails.
    let source = Arc::new(Source {
        fails_from: Some(1),
        ..Source::with(&[3])
    });
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source);
    let result = check_rows_from(&telemetry, Some(stored_cursor()), Arc::new(SystemClock)).await;
    assert_eq!(
        result.error.as_deref(),
        Some(
            "Observation encodings unavailable: the installation's Observation encodings \
             couldn't be read (StoreError)"
        )
    );
    // The attempt read a row; none is emitted, and the cursor stays where it was.
    assert_eq!(reader.todays_reads().len(), 1);
    assert_eq!(
        rows_and_cursor(&result),
        (Vec::new(), Some(stored_cursor()))
    );
}

#[tokio::test(start_paused = true)]
async fn an_each_new_row_check_whose_version_read_after_it_runs_past_the_budget_keeps_its_cursor() {
    let reader = NewRowsReader::new(vec![new_row("a1", now() - chrono::Duration::minutes(5))]);
    let source = Arc::new(Source {
        hangs_from: Some(1),
        ..Source::with(&[3])
    });
    let telemetry = Telemetry::new(reader.clone()).with_encodings(source);
    let started = tokio::time::Instant::now();
    let result = check_rows_from(
        &telemetry,
        Some(stored_cursor()),
        Arc::new(FixedClock::new(now())),
    )
    .await;
    // Stopped once the store had its time to end it at the check's deadline: the budget's error.
    assert_eq!(started.elapsed(), Duration::from_secs(60) + STORE_GRACE);
    assert_eq!(
        result.error,
        Some(struct_ql::limits::time_budget_error(
            struct_ql::limits::CONDITION_TIME_BUDGET_SECONDS
        ))
    );
    assert_eq!(reader.todays_reads().len(), 1);
    assert_eq!(
        rows_and_cursor(&result),
        (Vec::new(), Some(stored_cursor()))
    );
}

#[tokio::test]
async fn the_query_route_runs_a_document_with_the_installation_s_encodings() {
    let reader = Recording::new(3);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::at(&[3]));
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(now()));
    let document = Json::parse(
        &serde_json::json!({
            "version": "struct-condition/1", "kind": "query",
            "queries": [{"name": "events", "signal": "logs", "filter": NATIVE,
                         "select": ["timestamp", "service.name", "log.event_name"], "limit": 10}],
            "range": {"last": "15m"}, "result": "raw"
        })
        .to_string(),
    )
    .unwrap();
    let answer = answer_document(&telemetry, clock, "local", document)
        .await
        .unwrap();
    let answer = serde_json::to_value(&answer).unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["error"], serde_json::Value::Null, "{answer}");
    assert!(!reader.typed().is_empty(), "{:?}", reader.asked());
    // The plan estimates each read the run sent, though the encodings' asks came before them:
    // every statement the run read is estimated, typed side included.
    let sent: Vec<String> = reader
        .asked()
        .into_iter()
        .filter(|sql| sql.contains("obs_events") && !sql.starts_with("EXPLAIN"))
        .collect();
    let explained: Vec<String> = reader
        .asked()
        .into_iter()
        .filter_map(|sql| sql.strip_prefix("EXPLAIN ESTIMATE ").map(str::to_owned))
        .collect();
    assert!(!sent.is_empty());
    for statement in &sent {
        assert!(
            explained.contains(statement),
            "{statement} is not estimated"
        );
    }
    assert_eq!(
        answer["plan"]["estimatedRows"],
        12 * explained.len(),
        "{answer}"
    );

    // Encodings that can't be read are the answer's error, as a failed read is.
    let reader = Recording::new(3);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::failing());
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(now()));
    let document = Json::parse(
        &serde_json::json!({
            "version": "struct-condition/1", "kind": "query",
            "queries": [{"name": "A", "signal": "logs", "aggregation": "count()", "filter": NATIVE}],
            "range": {"last": "15m"}, "result": "scalar"
        })
        .to_string(),
    )
    .unwrap();
    let answer = answer_document(&telemetry, clock, "local", document)
        .await
        .unwrap();
    let answer = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        answer["error"],
        "Observation encodings unavailable: the installation's Observation encodings couldn't \
         be read (StoreError)",
        "{answer}"
    );
}

#[tokio::test]
async fn a_name_only_typed_records_carry_exists() {
    let lookups: BTreeSet<NameLookup> = [NameLookup {
        signal: Signal::Logs,
        kind: LookupKind::Attribute,
        keys: vec!["checkout.status".into()],
    }]
    .into_iter()
    .collect();
    let exists = |check: &struct_api::store::telemetry::names::NameCheck| {
        check
            .catalog
            .fields
            .get(&Signal::Logs)
            .is_some_and(|known| known.attributes.contains("checkout.status"))
    };
    // Today's maps don't hold it: without encodings it is missing.
    let telemetry = Telemetry::new(Recording::new(0));
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert!(!exists(&check));
    assert!(check.unchecked.is_empty());
    // An encoding of logs names it: it exists.
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(Source::at(&[3]));
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert!(exists(&check), "{check:?}");
    assert!(check.unchecked.is_empty());
    // Encodings that can't be read leave it unchecked, not missing.
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(Source::failing());
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert_eq!(check.unchecked.len(), 1, "{check:?}");
    assert!(exists(&check));
}

fn checkout_status() -> BTreeSet<NameLookup> {
    [NameLookup {
        signal: Signal::Logs,
        kind: LookupKind::Attribute,
        keys: vec!["checkout.status".into()],
    }]
    .into_iter()
    .collect()
}

fn names_it(check: &struct_api::store::telemetry::names::NameCheck) -> bool {
    check
        .catalog
        .fields
        .get(&Signal::Logs)
        .is_some_and(|known| known.attributes.contains("checkout.status"))
}

#[tokio::test]
async fn concurrent_name_checks_and_the_catalog_share_one_read_of_the_encodings() {
    let gate = Arc::new(Semaphore::new(0));
    let source = Arc::new(Source {
        gate: Some(gate.clone()),
        ..Source::with(&[3])
    });
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(source.clone());
    let lookups = checkout_status();
    let opened = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        gate.add_permits(1);
    };
    // Two checks and the catalog ask while the one read waits.
    let (first, second, known, ()) = tokio::join!(
        telemetry.names().check(&lookups, Duration::from_secs(2)),
        telemetry.names().check(&lookups, Duration::from_secs(2)),
        telemetry.catalog().known(&[Signal::Logs]),
        opened
    );
    assert_eq!(source.loads.load(Ordering::SeqCst), 1);
    assert!(
        names_it(&first) && names_it(&second),
        "{first:?} {second:?}"
    );
    assert!(first.unchecked.is_empty() && second.unchecked.is_empty());
    assert!(known.fields[&Signal::Logs]
        .attributes
        .contains("checkout.status"));
    // Once it ended, the next caller reads the version again.
    gate.add_permits(1);
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert!(names_it(&check));
    assert_eq!(source.loads.load(Ordering::SeqCst), 2);
    assert_eq!(source.version_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_read_of_the_encodings_names_that_does_not_end_stops_after_ten_seconds() {
    // A read that waits for ever: the checks don't wait past their 2 seconds, the shared read
    // stops at its 10 (and the store's grace), the catalog leaves the names out, and the next
    // caller reads again.
    let gate = Arc::new(Semaphore::new(0));
    let source = Arc::new(Source {
        gate: Some(gate.clone()),
        ..Source::with(&[3])
    });
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(source.clone());
    let lookups = checkout_status();
    let started = tokio::time::Instant::now();
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    // Pending: today's maps don't hold it, and the encodings weren't read in time.
    assert_eq!(check.unchecked.len(), 1, "{check:?}");
    let known = telemetry.catalog().known(&[Signal::Logs]).await;
    assert_eq!(started.elapsed(), Duration::from_secs(10) + STORE_GRACE);
    assert!(known
        .fields
        .get(&Signal::Logs)
        .is_none_or(|logs| !logs.attributes.contains("checkout.status")));
    assert_eq!(source.loads.load(Ordering::SeqCst), 1);
    gate.add_permits(1);
    let check = telemetry
        .names()
        .check(&lookups, Duration::from_secs(2))
        .await;
    assert!(names_it(&check), "{check:?}");
    assert_eq!(source.loads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_catalog_knows_the_names_typed_records_carry() {
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(Source::at(&[3]));
    let known = telemetry.catalog().known(&[Signal::Logs]).await;
    let logs = known.fields.get(&Signal::Logs).unwrap();
    assert!(logs.attributes.contains("checkout.status"));
    assert!(logs.attributes.contains("log.record.uid"));
    // Traces have no encoding: nothing typed for them.
    let known = telemetry.catalog().known(&[Signal::Traces]).await;
    assert!(known
        .fields
        .get(&Signal::Traces)
        .is_none_or(|traces| !traces.attributes.contains("checkout.status")));
}

#[tokio::test]
async fn the_services_listing_reads_typed_records_with_the_version_it_compiled_with() {
    let reader = Recording::new(0);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::at(&[3]));
    telemetry
        .service_arrivals(now() - chrono::Duration::hours(1), now(), 1000)
        .await
        .unwrap();
    assert_eq!(reader.typed_listings.load(Ordering::SeqCst), 3);

    let (catalog, _) = ObservationCatalog::from_encodings(3, &encodings(3)).unwrap();
    let since = now() - chrono::Duration::hours(1);
    let logs =
        typed_event_arrivals_read(Signal::Logs, since, now(), 1000, "30".into(), &catalog).unwrap();
    assert!(logs.sql.contains(" UNION ALL "), "{}", logs.sql);
    assert!(logs.sql.contains("FROM obs_events"), "{}", logs.sql);
    assert!(
        logs.sql
            .ends_with("GROUP BY service ORDER BY service LIMIT 1001"),
        "{}",
        logs.sql
    );
    // No encoding of traces: today's statement alone.
    let traces =
        typed_event_arrivals_read(Signal::Traces, since, now(), 1000, "30".into(), &catalog)
            .unwrap();
    assert!(!traces.sql.contains("obs_"), "{}", traces.sql);

    // Encodings that can't be read fail the listing.
    let telemetry = Telemetry::new(Recording::new(0)).with_encodings(Source::failing());
    let failed = telemetry.service_arrivals(since, now(), 1000).await;
    assert!(matches!(failed, Err(ReadError::Failed(text)) if text.contains("StoreError")));
}

#[tokio::test]
async fn a_monitor_s_estimate_counts_its_typed_reads() {
    let reader = Recording::new(0);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::at(&[3]));
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(now()));
    let doc = monitor("logs", NATIVE);
    estimate_monitor(
        clock,
        &telemetry,
        &doc,
        timestamp(now()),
        MonitorStatementOptions {
            scope: ReadScope::single("telemetry"),
            rollups: None,
            named_sets: Default::default(),
        },
        struct_ql::TextParser::shared(),
        10.0,
    )
    .await
    .unwrap();
    let explained: Vec<String> = reader
        .asked()
        .into_iter()
        .filter(|sql| sql.starts_with("EXPLAIN ESTIMATE"))
        .collect();
    assert_eq!(explained.len(), 1, "{explained:?}");
    assert!(explained[0].contains("obs_events"), "{}", explained[0]);

    // Encodings that can't be read: no query is estimated, nothing is read.
    let reader = Recording::new(0);
    let telemetry = Telemetry::new(reader.clone()).with_encodings(Source::failing());
    let estimates = estimate_monitor(
        Arc::new(FixedClock::new(now())),
        &telemetry,
        &doc,
        timestamp(now()),
        MonitorStatementOptions {
            scope: ReadScope::single("telemetry"),
            rollups: None,
            named_sets: Default::default(),
        },
        struct_ql::TextParser::shared(),
        10.0,
    )
    .await
    .unwrap();
    assert_eq!(estimates, vec![("A".to_string(), None)]);
    assert!(reader.asked().is_empty());
}

#[tokio::test]
async fn a_stored_source_reads_its_encodings_as_published() {
    let source = StoredEncodings::new(3, encodings(3));
    let catalog = source.load().await.unwrap();
    assert_eq!(catalog.version, 3);
    assert_eq!(catalog.of(Signal::Logs).len(), 1);
    assert_eq!(source.at(3).await.unwrap().len(), 1);
}
