//! Where the telemetry routes read telemetry: a trait, so the routes do not wait for ClickHouse, an
//! in-memory implementation for tests, and [`ClickHouseTelemetry`] over `struct-telemetry`'s client.
//!
//! Every read [`ClickHouseTelemetry`] sends is the hosted API's, statement for statement: the same
//! SQL text, parameters and ClickHouse settings, against the same views (`traces`, `logs`,
//! `metrics_*`, `metric_series_1h`, `rollup_refreshes`), in the reader's read scope. Reads never
//! touch the tables under the views.
//!
//! The reader decides where the reads go, not the routes: every statement a route or store compiles
//! is compiled in the reader's read scope ([`TelemetryReader::scope`]), and [`ClickHouseTelemetry`]
//! sends the settings it was built with, and the scope's share setting when it has one, after its
//! own on every read ([`ClickHouseTelemetry::scoped`]), but never one the answers are read by, the
//! database or a read's parameter. A reader built with
//! [`ClickHouseTelemetry::new`] reads one installation's tables: [`ReadScope::single`] of its
//! database, so no read carries a setting that names a share of the tables, and no settings besides
//! its own.

mod arrivals;
pub mod catalog;
pub mod check;
mod clickhouse;
pub mod encodings;
pub mod estimate;
pub mod filter_options;
pub mod known;
mod memory;
pub mod named_sets;
pub mod names;
pub mod plan;
pub(crate) mod query;
pub mod replay;
mod rollup_cache;
pub(crate) mod rollup_log;
pub mod room;
mod rows;
pub mod writer;

pub use arrivals::{
    coverage_read, event_arrivals_read, metric_arrivals_read, typed_event_arrivals_read, Read,
    ARRIVAL_SIGNALS, EVENT_READ_BUDGET,
};
pub use clickhouse::ClickHouseTelemetry;
pub use known::{ConditionCatalog, KnownFields, TelemetryCatalog};
pub use memory::{AskedRead, MemoryTelemetry};
pub use query::{answer_document, bind_variables, QueryResponse};
pub(crate) use query::{run_document, ResultValue};
pub use rows::{typed_rows, OUTPUT_SETTINGS};
pub use writer::{MemoryMetricWriter, MetricWriter, WriteFuture};

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use struct_monitors::named_sets::NamedSetTimeline;
use struct_ql::compile::observation::{ObservationCatalog, PUBLISHED_DURING_EVERY_ATTEMPT};
use struct_ql::limits::ReadBudget;
use struct_ql::rollups::RollupSpec;
use struct_ql::scope::ReadScope;
use struct_ql::{ReadRequest, ReadSummary, Row};

/// One service's records of one signal in a window: how many, and the newest one's own time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arrival {
    /// `service.name`; `""` for records without one.
    pub service_name: String,
    /// `traces`, `logs` or `metrics`.
    pub signal: &'static str,
    /// The newest record's own timestamp, to the microsecond.
    pub last_seen_at: DateTime<Utc>,
    pub count: u64,
}

/// Why a read gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// ClickHouse refused the read for capacity, whatever the read: its login or server at its
    /// query cap, a full workload queue, or its login's memory total reached by other queries. The
    /// read returned nothing and may succeed in seconds.
    Busy(String),
    /// Any other failure: ClickHouse refused the statement, could not be reached, answered what
    /// the statement cannot return, or the read ran past its time budget.
    Failed(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Busy(message) => write!(f, "refused for capacity: {message}"),
            ReadError::Failed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// What the telemetry routes read.
#[async_trait]
pub trait TelemetryReader: Send + Sync + 'static {
    /// The services listing's reads (`TelemetryService.list_service_arrivals`): for traces and for
    /// logs, each service with records whose own timestamps fall in `[since, until)`, and for
    /// metrics each service with points from `since` on, over every metric table; per signal the
    /// first `limit` + 1 services by name, so a caller can tell a list was cut. One [`Arrival`] per
    /// service and signal, the signals read at once; the first read to fail fails them all.
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError>;

    /// [`TelemetryReader::service_arrivals`] with the installation's Observation encodings
    /// (`observations`): the traces and logs statements read the signals' typed Observation records
    /// too ([`arrivals::typed_event_arrivals_read`]), within what is left of `deadline`. A reader
    /// that can't read typed records reads today's alone.
    async fn service_arrivals_with(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
        observations: Arc<ObservationCatalog>,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<Arrival>, ReadError> {
        let _ = (observations, deadline);
        self.service_arrivals(since, until, limit).await
    }

    /// One read a query document's run asks for (`ClickHouseReader.query(sql, parameters,
    /// settings)`), sent as it is asked: its rows, typed as the hosted API's ClickHouse client
    /// returns them, or the failure in that client's words.
    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.query_bound(&bound(request)).await
    }

    /// [`TelemetryReader::query`], with what ClickHouse said the read read (its
    /// `X-ClickHouse-Summary`), when the reader has it: a raw result ordered by time sizes its
    /// windows by it (`struct_ql::windows`). A reader without summaries answers `None`, and its
    /// walks grow by their rows alone, as the recorded corpus's do.
    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        self.query(request).await.map(|rows| (rows, None))
    }

    /// One statement with its parameters already bound as text, as the hosted API's client binds
    /// them, and its settings as text: for a statement a [`ReadRequest`] can't hold, such as one
    /// with an array of tuples. Its rows are typed as [`TelemetryReader::query`]'s.
    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError>;

    /// The read scope every statement read through this reader is compiled in, fixed when the
    /// reader is built: the ClickHouse database the views are read in and that the reads naming a
    /// database name (the rollup catalog's, the logs' status view, the previews' tables), the share
    /// of the tables the reads keep to when several are kept in them, the attribute keys answers
    /// hold back, and the words texts name the data's owner with. A reader of one installation's
    /// tables answers [`ReadScope::single`] of its database. Every route asks its reader; none
    /// chooses a scope of its own, so a reader that wraps another answers the inner one's.
    fn scope(&self) -> &ReadScope;

    /// The ClickHouse database the views are read in: the scope's.
    fn database(&self) -> &str {
        &self.scope().database
    }
}

/// A parameter's value as the hosted API's client binds it at the top level.
pub fn bind_text(value: &struct_ql::ParamValue) -> String {
    arrivals::bind_value(value)
}

/// `request` with its parameters and settings written as the hosted API's client sends them.
pub fn bound(request: &ReadRequest) -> Read {
    Read {
        sql: request.sql.clone(),
        parameters: request
            .parameters
            .iter()
            .map(|(name, value)| (name.clone(), arrivals::bind_value(value)))
            .collect(),
        settings: request
            .settings
            .iter()
            .map(|(name, value)| (name.clone(), clickhouse::setting_text(value)))
            .collect(),
    }
}

/// A read of a query document's run that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryReadError {
    /// The failure as the hosted API's client raises it: for a ClickHouse error,
    /// `Received ClickHouse exception, code: <code>, server response: <ClickHouse's message>`.
    /// ClickHouse's message can quote the statement and the values it was sent with: an answer
    /// carries it where the hosted API's answer does, and a log line never does ([`Self::logged`]).
    pub error: struct_ql::ReadError,
    /// ClickHouse refused the read for capacity ([`refused_for_capacity`]).
    pub busy: bool,
    /// What a log line says of the failure: for a refusal, ClickHouse's code and the error's name
    /// ([`refused_text`]); otherwise the client's own text, which holds no value either.
    pub logged: String,
}

impl QueryReadError {
    /// The hosted client's error for a statement ClickHouse refused, its name read from the end
    /// of `message` ([`struct_telemetry::client::exception_name`]): for a message kept whole.
    pub fn server(code: Option<u32>, message: &str) -> QueryReadError {
        let name = struct_telemetry::client::exception_name(message);
        QueryReadError::refused(code, name, message)
    }

    /// [`QueryReadError::server`] with the error's name as the client read it from ClickHouse's
    /// whole answer, before `message` was cut to its length.
    pub fn refused(code: Option<u32>, name: Option<&str>, message: &str) -> QueryReadError {
        QueryReadError {
            error: struct_ql::ReadError {
                message: match code {
                    Some(code) => format!(
                        "Received ClickHouse exception, code: {code}, server response: {message}"
                    ),
                    None => message.to_owned(),
                },
                type_name: "DatabaseError".into(),
            },
            busy: refused_for_capacity(code, message),
            logged: refused_text(code, name),
        }
    }

    /// The hosted client's error for a read that got no answer, or an answer it could not read.
    /// `message` is logged as it is: it must hold no value of the read.
    pub fn other(type_name: &str, message: impl Into<String>) -> QueryReadError {
        let message = message.into();
        QueryReadError {
            logged: format!("{type_name}: {message}"),
            error: struct_ql::ReadError {
                message,
                type_name: type_name.into(),
            },
            busy: false,
        }
    }
}

/// What a log line says of a read ClickHouse refused, as
/// `Received ClickHouse exception, code: 60 (UNKNOWN_TABLE)`: its code and the error's name, never
/// ClickHouse's message, which can quote the statement and the values it was sent with.
pub fn refused_text(code: Option<u32>, name: Option<&str>) -> String {
    match (code, name) {
        (Some(code), Some(name)) => format!("Received ClickHouse exception, code: {code} ({name})"),
        (Some(code), None) => format!("Received ClickHouse exception, code: {code}"),
        (None, _) => "ClickHouse refused the read, with no error code".into(),
    }
}

/// The telemetry a server reads, given to it with [`crate::App::with_telemetry`].
#[derive(Clone)]
pub struct Telemetry {
    pub reader: Arc<dyn TelemetryReader>,
    /// The last rollup catalog and the read in progress for this reader.
    rollups: rollup_cache::RollupCache,
    /// What the telemetry holds, as a document's names are checked against it ([`known`]).
    catalog: Arc<ConditionCatalog>,
    /// The name lookups running now and the answers kept ([`names`]).
    names: Arc<names::NameChecker>,
    /// Where the installation's Observation encodings are read, for typed records ([`encodings`]).
    encodings: Option<Arc<dyn encodings::Encodings>>,
    /// The named sets' members a filter reads (`IN catalog('<name>')`), given with
    /// [`Telemetry::with_named_sets`]; none until then ([`named_sets`]).
    named_sets: Arc<[Arc<NamedSetTimeline>]>,
}

impl Telemetry {
    pub fn new(reader: Arc<dyn TelemetryReader>) -> Telemetry {
        let catalog = Arc::new(ConditionCatalog::new(reader.clone()));
        Telemetry {
            names: Arc::new(names::NameChecker::new(reader.clone(), catalog.clone())),
            catalog,
            reader,
            rollups: rollup_cache::RollupCache::default(),
            encodings: None,
            named_sets: Arc::new([]),
        }
    }

    /// These reads with the members of the named sets `timelines` hold, each read on the date a
    /// read is for ([`named_sets`]). Struct holds no set's members: without them a filter that
    /// reads a set is not run.
    pub fn with_named_sets(mut self, timelines: Vec<Arc<NamedSetTimeline>>) -> Telemetry {
        self.named_sets = timelines.into();
        self
    }

    /// The named sets' timelines these reads were given ([`Telemetry::with_named_sets`]).
    pub fn named_sets(&self) -> &[Arc<NamedSetTimeline>] {
        &self.named_sets
    }

    /// The name checks every request of this server shares ([`names`]).
    pub fn names(&self) -> &Arc<names::NameChecker> {
        &self.names
    }

    /// The condition catalog every request of this server shares: the names in the telemetry,
    /// and the answers it keeps ([`known`]).
    pub fn catalog(&self) -> &Arc<ConditionCatalog> {
        &self.catalog
    }

    /// The read scope the routes compile every statement in: the reader's
    /// ([`TelemetryReader::scope`]).
    pub fn scope(&self) -> &ReadScope {
        self.reader.scope()
    }

    /// The reader's rollups with verified coverage. Concurrent callers share the same three
    /// advisory reads. A capacity refusal can reuse verified coverage within its original
    /// 60 seconds. Otherwise it gives no rollups and the next caller tries again.
    pub async fn rollup_catalog(&self) -> Vec<RollupSpec> {
        // The reader is public. Even a clone given a different reader must never inherit
        // the original reader's in-flight or cached coverage.
        if !Arc::ptr_eq(&self.reader, self.catalog.reader()) {
            return rollup_cache::RollupCache::default().get(&self.reader).await;
        }
        self.rollups.get(&self.reader).await
    }

    /// [`Telemetry::rollup_catalog`] for a dashboard viewer's read, under its
    /// `budget` and within `deadline`, the end of its call: the kept catalog before its recheck,
    /// with no read; otherwise three reads of its own, under the budget, which no other caller joins.
    /// A read the budget stops is the caller's stop and keeps nothing ([`rollup_cache`]).
    async fn rollup_catalog_within(
        &self,
        budget: &ReadBudget,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<RollupSpec>, rollup_cache::CatalogStop> {
        if !Arc::ptr_eq(&self.reader, self.catalog.reader()) {
            return rollup_cache::RollupCache::default()
                .get_within(self.reader.as_ref(), budget, deadline)
                .await;
        }
        self.rollups
            .get_within(self.reader.as_ref(), budget, deadline)
            .await
    }

    /// The telemetry a conformance case stores (`stored.telemetry`, see [`MemoryTelemetry::load`]).
    pub fn for_cases(stored: Option<&Value>) -> Result<Telemetry, String> {
        Telemetry::for_cases_with(stored, Vec::new())
    }

    /// [`Telemetry::for_cases`] with the members of the named sets `timelines` hold: the reads,
    /// and a stored read's named-set parameter, read them ([`MemoryTelemetry::with_named_sets`]).
    pub fn for_cases_with(
        stored: Option<&Value>,
        timelines: Vec<Arc<NamedSetTimeline>>,
    ) -> Result<Telemetry, String> {
        let memory = MemoryTelemetry::default().with_named_sets(timelines.clone());
        if let Some(stored) = stored {
            memory.load(stored)?;
        }
        Ok(Telemetry::new(Arc::new(memory)).with_named_sets(timelines))
    }

    /// These reads with the installation's Observation encodings read from `source`, so reads of
    /// traces and logs read its typed records too, as the hosted service's do once its app
    /// registers its encoding source at startup.
    pub fn with_encodings(mut self, source: Arc<dyn encodings::Encodings>) -> Telemetry {
        self.catalog.set_encodings(source.clone());
        self.encodings = Some(source);
        self
    }

    /// Where the installation's Observation encodings are read; `None` reads today's rows alone.
    pub fn encodings(&self) -> Option<&Arc<dyn encodings::Encodings>> {
        self.encodings.as_ref()
    }

    /// The services listing's reads ([`TelemetryReader::service_arrivals`]). With the installation's
    /// Observation encodings, traces and logs read typed records too, as a query document does
    /// (`arrivals.service_arrivals` with `with_current_encodings`): the reads run with the
    /// encodings of their version and are kept only when the version read after them is the same,
    /// else run again with the new ones; the encodings' reads, the reads and their reruns all
    /// within [`EVENT_READ_BUDGET`]. Encodings that can't be read, or a version that changes during
    /// every attempt, fail the listing, as a failed read does.
    pub async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        let Some(source) = &self.encodings else {
            return self.reader.service_arrivals(since, until, limit).await;
        };
        let deadline = tokio::time::Instant::now() + EVENT_READ_BUDGET;
        let words = &self.scope().words;
        let remaining = || {
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_secs_f64()
        };
        let mut catalog =
            encodings::within(remaining, words, |by| encodings::load_due_by(source, by))
                .await
                .map_err(ReadError::Failed)?;
        loop {
            let arrivals = self
                .reader
                .service_arrivals_with(since, until, limit, catalog.clone(), deadline)
                .await?;
            let version =
                encodings::within(remaining, words, |by| encodings::version_due_by(source, by))
                    .await
                    .map_err(ReadError::Failed)?;
            if version == catalog.version {
                return Ok(arrivals);
            }
            if remaining() <= 0.0 {
                return Err(ReadError::Failed(PUBLISHED_DURING_EVERY_ATTEMPT.to_owned()));
            }
            catalog = encodings::within(remaining, words, |by| encodings::load_due_by(source, by))
                .await
                .map_err(ReadError::Failed)?;
        }
    }
}

/// `clients.clickhouse_client.refused_for_capacity`: whether ClickHouse refused a statement for
/// capacity rather than for anything in it. `TOO_MANY_SIMULTANEOUS_QUERIES` (202) and
/// `SERVER_OVERLOADED` (745) always are; `MEMORY_LIMIT_EXCEEDED` (241) is when the login's queries
/// together reached its memory total, not when one query passed its own limit.
pub fn refused_for_capacity(code: Option<u32>, message: &str) -> bool {
    match code {
        Some(202) | Some(745) => true,
        Some(241) => [
            "DB::Exception: User memory limit exceeded",
            "DB::Exception: Memory limit (for user) exceeded",
        ]
        .iter()
        .any(|text| message.contains(text)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_refusals_are_told_from_other_failures() {
        assert!(refused_for_capacity(
            Some(202),
            "Code: 202. DB::Exception: Too many simultaneous queries."
        ));
        assert!(refused_for_capacity(
            Some(745),
            "Code: 745. DB::Exception: overloaded"
        ));
        assert!(refused_for_capacity(
            Some(241),
            "Code: 241. DB::Exception: Memory limit (for user) exceeded: would use 9.31 GiB"
        ));
        assert!(refused_for_capacity(
            Some(241),
            "Code: 241. DB::Exception: User memory limit exceeded: would use 9.31 GiB"
        ));
        // One query over its own limit is too heavy, not refused for capacity.
        assert!(!refused_for_capacity(
            Some(241),
            "Code: 241. DB::Exception: Query memory limit exceeded: would use 9.31 GiB"
        ));
        assert!(!refused_for_capacity(
            Some(159),
            "Code: 159. DB::Exception: Timeout exceeded"
        ));
        assert!(!refused_for_capacity(None, "connection refused"));
    }
}
