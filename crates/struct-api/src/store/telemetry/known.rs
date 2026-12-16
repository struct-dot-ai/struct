//! Names available to query documents from the telemetry catalog.
//!
//! [`ConditionCatalog::known`] answers the attribute and resource keys, and the metrics with their
//! types, in a sample of each signal asked for. The query route takes a missing name's
//! did-you-mean from it; a listing merges its keys. It never rejects a name: it is a sample.
//!
//! - Each signal is its own read, cached on its own: a traces read never waits on the logs or the
//!   metrics reads. Traces and logs read the first [`SAMPLE_ROWS`] rows of the last 24 hours, and of
//!   7 days only when those hold no key; metrics read each of the four metric tables so, at once,
//!   the first table to fail failing the signal. Every read runs with [`sample_settings`].
//! - A metric name found in several tables takes the type with the most points, a tie going to the
//!   table read first (gauge, sum, histogram); both histogram tables are one histogram, their
//!   points together. Attribute keys that start with `fixture.` are left out ([`is_hidden`]), and
//!   so is every attribute or resource key the reader's scope holds back
//!   ([`struct_ql::scope::ReadScope::hides`]), which Struct QL holds back from results: no listing
//!   or did-you-mean names one.
//! - A signal's answer is kept [`CACHE_SECONDS`]: an answer, or the failure of its read, whose
//!   names then go unchecked for those 5 minutes; except a read ClickHouse refused for capacity,
//!   which the next call reads again. The cache holds at most [`CACHE_ENTRIES`] answers, the least
//!   recently used going first, and every other answer kept with [`ConditionCatalog::store`]
//!   counts toward it, as the hosted catalog keeps its listings in the same cache.
//! - While a signal's read runs, every other caller asking for it waits on that read
//!   ([`ConditionCatalog::shared`]). The read runs while anyone waits for it and stops when every
//!   caller has stopped waiting; a caller arriving after that starts a read of its own.
//!
//! - With the installation's Observation encodings ([`ConditionCatalog::set_encodings`]), traces
//!   and logs also know the names typed Observation records carry: every captured and static name
//!   of the signal's encodings and the names every typed record has ([`ConditionCatalog::typed_names`],
//!   `load_typed_names`), whether or not a sample holds them, since typed records are not in the
//!   maps the samples read. One read of them runs at a time, which every caller meanwhile shares,
//!   the name checks' included ([`ConditionCatalog::shared_typed_names`]); it runs to its end within
//!   [`ENCODING_READ_SECONDS`] whoever waits, and the next call after it reads the version again (the
//!   encodings themselves are kept by version, [`super::encodings`]). A failure only leaves those
//!   names out: the names are suggestions.
//!
//! What is left out, and why: the hosted service shares a read only between callers whose
//! ClickHouse admission deadlines are within 5 seconds of each other, and only within one
//! ClickHouse workload; this server has neither admission deadlines nor workloads, so every caller
//! shares. The hosted service admits at most 16 encodings reads at once across its accounts; one
//! installation has one at a time, so none is ever refused.
//!
//! The API, kept stable for the routes that build on it:
//!
//! - [`ConditionCatalog::new`] over a [`TelemetryReader`]; one per server ([`super::Telemetry`]
//!   holds it, [`super::Telemetry::catalog`]).
//! - [`ConditionCatalog::known`]`(&[Signal]) -> `[`TelemetryCatalog`].
//! - The cache and the shared reads, for other catalog reads to keep their answers beside these:
//!   [`ConditionCatalog::cached`], [`ConditionCatalog::store`], [`ConditionCatalog::shared`], keyed
//!   by a [`CatalogKey`] (the hosted catalog's tuple keys, without the account).
//! - The settings the catalog's reads carry: [`catalog_settings`], [`discovery_settings`],
//!   [`sample_settings`]; and [`is_hidden`], [`KnownFields`], [`TelemetryCatalog`].

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use struct_ql::contract::Signal;
use struct_ql::evaluate::monitor_history_settings;
use struct_ql::interfaces::MetricType;
use struct_ql::{ParamValue, ReadRequest, Row, RowValue, SettingValue};
use tokio::time::Instant;

use super::encodings::{load_due_by, Encodings, Unread};
use super::{QueryReadError, TelemetryReader};

/// How long a catalog answer is kept (`catalog.CACHE_SECONDS`).
pub const CACHE_SECONDS: Duration = Duration::from_secs(300);
/// How long a read of the Observation encodings' names may take (`catalog.ENCODING_READ_SECONDS`).
pub const ENCODING_READ_SECONDS: Duration = Duration::from_secs(10);
/// The most answers the catalog keeps (`catalog.CACHE_ENTRIES`).
pub const CACHE_ENTRIES: usize = 256;
/// The first matching rows one sampled read reads (`catalog.SAMPLE_ROWS`).
pub const SAMPLE_ROWS: u32 = 10_000;
/// Where every sampled read starts (`catalog.RECENT_LOOKBACK`, 24 hours), and how far it widens
/// when those hold nothing (`catalog.KNOWN_LOOKBACK`, 7 days), in seconds.
const RECENT_LOOKBACK_SECONDS: i128 = 86_400;
const KNOWN_LOOKBACK_SECONDS: i128 = 604_800;
/// The signals, in the order the catalog reads and lists them (`catalog.SIGNALS`).
pub const SIGNALS: [Signal; 3] = [Signal::Traces, Signal::Logs, Signal::Metrics];
/// Attribute keys authors never see (`fields.HIDDEN_PREFIXES`).
const HIDDEN_PREFIXES: [&str; 1] = ["fixture."];
/// Where a lookback starts, in ClickHouse's own time (`catalog._SINCE`).
const SINCE: &str = "now() - toIntervalSecond({lookback:UInt32})";
/// The metric tables a metrics read samples, with the type each lists as, in the catalog's order
/// (`catalog._METRIC_TABLES`): both histogram tables list as `histogram`.
const METRIC_TABLES: [(&str, &str); 4] = [
    ("metrics_gauge", "gauge"),
    ("metrics_sum", "sum"),
    ("metrics_histogram", "histogram"),
    ("metrics_exponential_histogram", "histogram"),
];
const EXPONENTIAL_TABLE: &str = "metrics_exponential_histogram";
const HISTOGRAM_TABLES: [&str; 2] = ["metrics_histogram", EXPONENTIAL_TABLE];

/// True for attribute keys that authors never see (`fields.is_hidden`).
pub fn is_hidden(key: &str) -> bool {
    HIDDEN_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

fn with(
    mut settings: Vec<(String, SettingValue)>,
    changes: &[(&str, SettingValue)],
) -> Vec<(String, SettingValue)> {
    for (name, value) in changes {
        match settings.iter_mut().find(|(k, _)| k == name) {
            Some(slot) => slot.1 = value.clone(),
            None => settings.push(((*name).to_owned(), value.clone())),
        }
    }
    settings
}

/// `catalog.CATALOG_QUERY_SETTINGS`: the monitor history limits (read-only, 30 s, 10 GB, 500 MB,
/// 100,000 result rows; a result over the row cap fails rather than comes back cut off).
pub fn catalog_settings() -> Vec<(String, SettingValue)> {
    monitor_history_settings()
}

/// `catalog.DISCOVERY_QUERY_SETTINGS`: a discovery read's tighter limits (8 s, 128 MB of memory,
/// 256 MB read, failing rather than cut off), in the hosted order.
pub fn discovery_settings() -> Vec<(String, SettingValue)> {
    with(
        catalog_settings(),
        &[
            ("max_execution_time", SettingValue::Int(8)),
            ("max_memory_usage", SettingValue::Int(128_000_000)),
            ("max_bytes_to_read", SettingValue::Int(256_000_000)),
            ("timeout_overflow_mode", SettingValue::Str("throw".into())),
            (
                "cancel_http_readonly_queries_on_client_close",
                SettingValue::Int(1),
            ),
            (
                "allow_prefetched_read_pool_for_remote_filesystem",
                SettingValue::Int(0),
            ),
            (
                "allow_prefetched_read_pool_for_local_filesystem",
                SettingValue::Int(0),
            ),
        ],
    )
}

/// `catalog.SAMPLE_QUERY_SETTINGS`: a sampled read also runs on one thread, with 1,024-row blocks.
pub fn sample_settings() -> Vec<(String, SettingValue)> {
    with(
        discovery_settings(),
        &[
            ("max_threads", SettingValue::Int(1)),
            ("max_block_size", SettingValue::Int(1_024)),
        ],
    )
}

/// The attribute and resource keys that exist for one signal (`fields.KnownFields`), and what exists
/// in the telemetry as validation checks names against it (`interfaces.TelemetryCatalog`): the
/// query language's own types.
pub use struct_ql::fields::KnownFields;
pub use struct_ql::interfaces::TelemetryCatalog;

/// A catalog answer's key: the hosted catalog's tuple key without the account, such as
/// `["known", "traces"]`.
pub type CatalogKey = Vec<String>;

type Erased = Arc<dyn Any + Send + Sync>;

/// One signal's sampled keys and, for metrics, each metric's type (`catalog._KnownKeys`); `None`:
/// the signal's read failed (`catalog._UNAVAILABLE`).
type KnownKeys = Option<(KnownFields, BTreeMap<String, MetricType>)>;

/// The names typed Observation records carry by signal, or the class of what failed reading them,
/// as every caller of one read of the encodings gets them ([`ConditionCatalog::shared_typed_names`]).
pub type TypedNames =
    Shared<BoxFuture<'static, Result<BTreeMap<Signal, BTreeSet<String>>, String>>>;

/// A read every caller asking for its key meanwhile waits on (`catalog._SharedRead`).
struct SharedRead {
    future: Shared<BoxFuture<'static, Erased>>,
    waiters: usize,
    id: u64,
}

/// The answers a catalog keeps, least recently used first, with when each expires.
#[derive(Default)]
struct Cache {
    entries: Mutex<Vec<(CatalogKey, Instant, Erased)>>,
}

impl Cache {
    fn get<T: Clone + Send + Sync + 'static>(&self, key: &CatalogKey) -> Option<T> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let at = entries.iter().position(|(k, _, _)| k == key)?;
        if Instant::now() > entries[at].1 {
            entries.remove(at);
            return None;
        }
        let entry = entries.remove(at);
        let value = entry.2.downcast_ref::<T>().cloned();
        entries.push(entry);
        value
    }

    fn put<T: Send + Sync + 'static>(&self, key: CatalogKey, value: T, ttl: Duration) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|(k, _, _)| *k != key);
        entries.push((key, Instant::now() + ttl, Arc::new(value)));
        while entries.len() > CACHE_ENTRIES {
            entries.remove(0);
        }
    }
}

/// The telemetry catalog of one server: its reads, and the answers it keeps.
pub struct ConditionCatalog {
    reader: Arc<dyn TelemetryReader>,
    cache: Arc<Cache>,
    /// The reads running now, by their value's type and key.
    reading: Mutex<HashMap<(TypeId, CatalogKey), SharedRead>>,
    next_read: AtomicU64,
    /// Where the installation's Observation encodings are read, for the names typed records carry.
    encodings: OnceLock<Arc<dyn Encodings>>,
    /// The read of those names running now, and its number (`catalog._DISCOVERING`).
    discovering: Arc<Mutex<Option<(u64, TypedNames)>>>,
}

impl std::fmt::Debug for ConditionCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConditionCatalog").finish_non_exhaustive()
    }
}

/// One caller's wait on a shared read: leaving it, the last caller stops the read.
struct Waiter<'a> {
    catalog: &'a ConditionCatalog,
    key: (TypeId, CatalogKey),
    id: u64,
    finished: bool,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut reading = self
            .catalog
            .reading
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = reading.get_mut(&self.key) else {
            return;
        };
        if entry.id != self.id {
            return;
        }
        entry.waiters = entry.waiters.saturating_sub(1);
        if self.finished || entry.waiters == 0 {
            // Done: a caller arriving now reads the kept answer. Left by everyone before it
            // finished: the read stops, and a caller arriving now starts its own.
            reading.remove(&self.key);
        }
    }
}

/// `catalog.load_typed_names`, within [`ENCODING_READ_SECONDS`]: each of traces and logs with
/// encodings in `source`, and the names its typed records carry.
async fn load_typed_names(
    source: &Arc<dyn Encodings>,
) -> Result<BTreeMap<Signal, BTreeSet<String>>, String> {
    let catalog = match load_due_by(source, Instant::now() + ENCODING_READ_SECONDS).await {
        Ok(catalog) => catalog,
        Err(Unread::Late) => return Err("TimeoutError".to_owned()),
        Err(Unread::Failed(class)) => return Err(class),
    };
    Ok([Signal::Traces, Signal::Logs]
        .into_iter()
        .map(|signal| (signal, catalog.record_names(signal)))
        .filter(|(_, names)| !names.is_empty())
        .collect())
}

impl ConditionCatalog {
    pub fn new(reader: Arc<dyn TelemetryReader>) -> ConditionCatalog {
        ConditionCatalog {
            reader,
            cache: Arc::new(Cache::default()),
            reading: Mutex::new(HashMap::new()),
            next_read: AtomicU64::new(0),
            encodings: OnceLock::new(),
            discovering: Arc::new(Mutex::new(None)),
        }
    }

    /// Know the names typed Observation records carry, from `source`'s encodings. Given once, when
    /// the server is put together ([`super::Telemetry::with_encodings`]); a second call changes
    /// nothing.
    pub fn set_encodings(&self, source: Arc<dyn Encodings>) {
        let _ = self.encodings.set(source);
    }

    /// The names typed Observation records carry ([`Self::shared_typed_names`]'s answer).
    pub async fn typed_names(&self) -> Result<BTreeMap<Signal, BTreeSet<String>>, String> {
        self.shared_typed_names().await
    }

    /// `catalog.shared_typed_names`: the read of the names typed Observation records carry already
    /// running, or a new one. It runs to its end, within [`ENCODING_READ_SECONDS`] and due by then
    /// in the store too, whoever waits for it, so a caller that stops waiting never stops it for
    /// the others; once it ended, the next caller starts another, which reads the version again.
    /// Its answer (`load_typed_names`): each of traces and logs with encodings, and the names its
    /// typed records carry; empty without a source or without encodings. Err: the class of what
    /// failed, `TimeoutError` when the read took too long.
    pub fn shared_typed_names(&self) -> TypedNames {
        let Some(source) = self.encodings.get().cloned() else {
            return futures_util::future::ready(Ok(BTreeMap::new()))
                .boxed()
                .shared();
        };
        let mut discovering = self.discovering.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, running)) = discovering.as_ref() {
            return running.clone();
        }
        let id = self.next_read.fetch_add(1, Ordering::Relaxed);
        let slot = self.discovering.clone();
        let task = tokio::spawn(async move {
            let names = load_typed_names(&source).await;
            let mut discovering = slot.lock().unwrap_or_else(|e| e.into_inner());
            if discovering
                .as_ref()
                .is_some_and(|(running, _)| *running == id)
            {
                *discovering = None;
            }
            names
        });
        let running: TypedNames =
            async move { task.await.unwrap_or_else(|_| Err("JoinError".to_owned())) }
                .boxed()
                .shared();
        *discovering = Some((id, running.clone()));
        running
    }

    /// The reader the catalog reads with.
    pub fn reader(&self) -> &Arc<dyn TelemetryReader> {
        &self.reader
    }

    /// The answer kept for `key`, if it is unexpired and of type `T`; it
    /// becomes the most recently used (`ConditionCatalog._cached`).
    pub fn cached<T: Clone + Send + Sync + 'static>(&self, key: &CatalogKey) -> Option<T> {
        self.cache.get(key)
    }

    /// Keep `value` for `key`, as the most recently used answer, dropping the least recently
    /// used past [`CACHE_ENTRIES`] (`ConditionCatalog._store`).
    pub fn store<T: Send + Sync + 'static>(&self, key: CatalogKey, value: T) {
        self.cache.put(key, value, CACHE_SECONDS);
    }

    pub(super) fn store_for<T: Send + Sync + 'static>(
        &self,
        key: CatalogKey,
        value: T,
        ttl: Duration,
    ) {
        self.cache.put(key, value, ttl);
    }

    /// `read`'s answer, or the answer of the same read another caller already started for `key`
    /// (`ConditionCatalog._shared`). The read runs while anyone waits for it, and stops when every
    /// caller has stopped waiting before it finished.
    pub async fn shared<T, F>(&self, key: CatalogKey, read: F) -> T
    where
        T: Clone + Send + Sync + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let slot = (TypeId::of::<T>(), key);
        let (future, id) = {
            let mut reading = self.reading.lock().unwrap_or_else(|e| e.into_inner());
            match reading.get_mut(&slot) {
                Some(entry) => {
                    entry.waiters += 1;
                    (entry.future.clone(), entry.id)
                }
                None => {
                    let id = self.next_read.fetch_add(1, Ordering::Relaxed);
                    let erased: BoxFuture<'static, Erased> =
                        Box::pin(async move { Arc::new(read.await) as Erased });
                    let future = erased.shared();
                    reading.insert(
                        slot.clone(),
                        SharedRead {
                            future: future.clone(),
                            waiters: 1,
                            id,
                        },
                    );
                    (future, id)
                }
            }
        };
        let mut waiter = Waiter {
            catalog: self,
            key: slot,
            id,
            finished: false,
        };
        let value = future.await;
        waiter.finished = true;
        drop(waiter);
        match value.downcast_ref::<T>() {
            Some(value) => value.clone(),
            // A key's reads all answer T: the type is part of the key.
            None => unreachable!("a shared read answers the type of its key"),
        }
    }

    /// The attribute and resource keys, and the metrics, in a sample of each of `signals`
    /// (`ConditionCatalog.known`). A signal that isn't asked for, or whose read failed, is left
    /// out; `metric_types` is `None` unless metrics are asked for and read.
    pub async fn known(&self, signals: &[Signal]) -> TelemetryCatalog {
        let wanted: Vec<Signal> = SIGNALS
            .into_iter()
            .filter(|signal| signals.contains(signal))
            .collect();
        let reads =
            futures_util::future::join_all(wanted.iter().map(|signal| self.known_keys(*signal)))
                .await;
        let mut catalog = TelemetryCatalog::default();
        for (signal, read) in wanted.iter().copied().zip(reads) {
            if let Some((fields, metric_types)) = read {
                catalog.fields.insert(signal, fields);
                if signal == Signal::Metrics {
                    catalog.metric_types = Some(metric_types);
                }
            }
        }
        // The names the installation's Observation encodings give typed records: known from the
        // encodings themselves, sampled or not, since typed records are not in the maps sampled.
        if wanted
            .iter()
            .any(|signal| matches!(signal, Signal::Traces | Signal::Logs))
        {
            let typed = self.typed_names().await.unwrap_or_else(|class| {
                tracing::warn!(%class, "Condition catalog: Observation encodings unavailable");
                BTreeMap::new()
            });
            for (signal, names) in typed {
                if wanted.contains(&signal) {
                    catalog
                        .fields
                        .entry(signal)
                        .or_default()
                        .attributes
                        .extend(names);
                }
            }
        }
        catalog
    }

    /// One signal's keys (and, for metrics, each metric's type); `None` while its read is failed
    /// (`ConditionCatalog._known_keys`).
    async fn known_keys(&self, signal: Signal) -> KnownKeys {
        let key = vec!["known".to_owned(), signal.as_str().to_owned()];
        if let Some(cached) = self.cached::<KnownKeys>(&key) {
            return cached;
        }
        // A sample the call answers without, often left running for the cache: tried once at the
        // login's query cap ([`super::room::advisory`]).
        let read = super::room::advisory(read_known_keys(
            self.reader.clone(),
            self.cache.clone(),
            signal,
            key.clone(),
        ));
        self.shared(key, read).await
    }
}

/// Read one signal's keys and keep the answer (`ConditionCatalog._read_known_keys`): an answer is
/// kept, and so is a failure, as `None`, except a refusal for capacity.
async fn read_known_keys(
    reader: Arc<dyn TelemetryReader>,
    cache: Arc<Cache>,
    signal: Signal,
    key: CatalogKey,
) -> KnownKeys {
    let started = Instant::now();
    let read = match signal {
        Signal::Metrics => metric_keys(&reader).await,
        _ => event_keys(&reader, signal).await,
    };
    let seconds = started.elapsed().as_secs_f64();
    match read {
        Ok((fields, types)) => {
            tracing::info!(
                signal = signal.as_str(),
                outcome = "ok",
                "Condition catalog load: {} keys in {seconds:.1} s",
                signal.as_str()
            );
            let answer = Some((fields, types));
            cache.put(key, answer.clone(), CACHE_SECONDS);
            answer
        }
        Err(failure) => {
            let outcome = if failure.busy {
                "busy"
            } else {
                limit_reason(&failure.error.message).unwrap_or("error")
            };
            tracing::warn!(
                signal = signal.as_str(),
                outcome,
                error = %failure.logged,
                "Condition catalog load: {} keys unavailable after {seconds:.1} s",
                signal.as_str()
            );
            // A capacity refusal is read again by the next call.
            if !failure.busy {
                cache.put::<KnownKeys>(key, None, CACHE_SECONDS);
            }
            None
        }
    }
}

/// `catalog._limit_reason`: the reason a read that hit a ClickHouse limit gives (its code:
/// 159 a timeout, 241 memory, 307 bytes read), or `None` for any other failure. The code is the
/// first `Code:` or `code:` followed by digits (`(?:Code:|code:)\s*(\d+)`).
pub fn limit_reason(message: &str) -> Option<&'static str> {
    let code = message.char_indices().find_map(|(at, _)| {
        let rest = message[at..]
            .strip_prefix("Code:")
            .or_else(|| message[at..].strip_prefix("code:"))?;
        let digits: String = rest
            .trim_start_matches(char::is_whitespace)
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        (!digits.is_empty()).then_some(digits)
    })?;
    match code.as_str() {
        "159" => Some("timeout"),
        "241" => Some("memory"),
        "307" => Some("bytes_read"),
        _ => None,
    }
}

/// A sampled read (`ConditionCatalog._sampled`): the first [`SAMPLE_ROWS`] rows of the last 24
/// hours, or of 7 days when those hold nothing `holds` accepts.
async fn sampled(
    reader: &Arc<dyn TelemetryReader>,
    sql: &str,
    holds: impl Fn(&[Row]) -> bool,
) -> Result<Vec<Row>, QueryReadError> {
    let mut rows = Vec::new();
    for lookback in [RECENT_LOOKBACK_SECONDS, KNOWN_LOOKBACK_SECONDS] {
        let request = ReadRequest {
            sql: sql.to_owned(),
            parameters: vec![
                ("lookback".into(), ParamValue::Int(lookback)),
                ("sample".into(), ParamValue::Int(i128::from(SAMPLE_ROWS))),
            ],
            settings: sample_settings(),
        };
        rows = reader.query(&request).await?;
        if holds(&rows) {
            break;
        }
    }
    Ok(rows)
}

/// The text of a list column's items (`row["a"] or []`).
fn texts(row: Option<&Row>, column: &str) -> Vec<String> {
    match row.and_then(|row| row.get(column)) {
        Some(RowValue::Array(items)) => {
            items.iter().filter_map(|item| item.py_str().ok()).collect()
        }
        _ => Vec::new(),
    }
}

fn truthy_list(row: &Row, column: &str) -> bool {
    matches!(row.get(column), Some(RowValue::Array(items)) if !items.is_empty())
}

/// The traces or logs keys of a sample (`ConditionCatalog._event_keys`).
async fn event_keys(
    reader: &Arc<dyn TelemetryReader>,
    signal: Signal,
) -> Result<(KnownFields, BTreeMap<String, MetricType>), QueryReadError> {
    let (view, attributes) = match signal {
        Signal::Logs => ("logs", "LogAttributes"),
        _ => ("traces", "SpanAttributes"),
    };
    let mut bounds = vec![format!("Timestamp >= {SINCE}")];
    if signal == Signal::Logs {
        bounds.push(format!("TimestampTime >= toDateTime({SINCE})"));
    }
    let sql = format!(
        "SELECT groupUniqArrayArray(mapKeys({attributes})) AS a, \
         groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT {attributes}, \
         ResourceAttributes FROM {view} WHERE {} LIMIT {{sample:UInt32}})",
        bounds.join(" AND ")
    );
    let rows = sampled(reader, &sql, |rows| {
        rows.first()
            .is_some_and(|row| truthy_list(row, "a") || truthy_list(row, "r"))
    })
    .await?;
    let row = rows.first();
    let scope = reader.scope();
    Ok((
        KnownFields {
            attributes: texts(row, "a")
                .into_iter()
                .filter(|key| !is_hidden(key) && !scope.hides(key))
                .collect(),
            resource: texts(row, "r")
                .into_iter()
                .filter(|key| !scope.hides(key))
                .collect(),
        },
        BTreeMap::new(),
    ))
}

/// The SQL of a metric table's type (`ConditionCatalog._type_sql`).
fn type_sql(table: &str, listed: &str) -> String {
    if table == "metrics_sum" {
        "if(any(IsMonotonic), 'counter', 'updown_counter')".into()
    } else {
        format!("'{listed}'")
    }
}

/// A row's whole number (`int(row[column] or 0)`).
fn whole(row: &Row, column: &str) -> i128 {
    row.get(column)
        .filter(|value| value.truthy())
        .and_then(|value| value.py_int().ok())
        .unwrap_or(0)
}

fn text(row: &Row, column: &str) -> String {
    row.get(column)
        .and_then(|value| value.py_str().ok())
        .unwrap_or_default()
}

/// The metrics' labels, resource keys and types in a sample of each metric table
/// (`ConditionCatalog._metric_keys`).
async fn metric_keys(
    reader: &Arc<dyn TelemetryReader>,
) -> Result<(KnownFields, BTreeMap<String, MetricType>), QueryReadError> {
    let statements: Vec<String> = METRIC_TABLES
        .iter()
        .map(|(table, listed)| {
            let monotonic = if *table == "metrics_sum" {
                ", IsMonotonic"
            } else {
                ""
            };
            format!(
                "SELECT MetricName AS name, {} AS type, count() AS points, \
                 groupUniqArrayArray(mapKeys(Attributes)) AS a, \
                 groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT MetricName, \
                 Attributes, ResourceAttributes{monotonic} FROM {table} WHERE TimeUnix >= now() - \
                 toIntervalSecond({{lookback:UInt32}}) LIMIT {{sample:UInt32}}) GROUP BY name",
                type_sql(table, listed)
            )
        })
        .collect();
    // Read together; the first to fail fails them all (`gather_cancelling`).
    let per_table = futures_util::future::try_join_all(
        statements
            .iter()
            .map(|sql| sampled(reader, sql, |rows| !rows.is_empty())),
    )
    .await?;
    // `_histogram_totals`: a name in both histogram tables is one histogram, its points the sum,
    // read from the exponential table.
    let mut histogram_points: HashMap<String, i128> = HashMap::new();
    let mut exponential: BTreeSet<String> = BTreeSet::new();
    for ((table, _), rows) in METRIC_TABLES.iter().zip(&per_table) {
        if !HISTOGRAM_TABLES.contains(table) {
            continue;
        }
        for row in rows {
            let name = text(row, "name");
            *histogram_points.entry(name.clone()).or_insert(0) += whole(row, "points");
            if *table == EXPONENTIAL_TABLE {
                exponential.insert(name);
            }
        }
    }
    let scope = reader.scope();
    let mut labels = BTreeSet::new();
    let mut resource = BTreeSet::new();
    let mut chosen: BTreeMap<String, (String, i128)> = BTreeMap::new();
    for ((table, _), rows) in METRIC_TABLES.iter().zip(&per_table) {
        for row in rows {
            let name = text(row, "name");
            let points = if HISTOGRAM_TABLES.contains(table) {
                histogram_points.get(&name).copied().unwrap_or(0)
            } else {
                whole(row, "points")
            };
            let candidate = (text(row, "type"), points);
            // `_histogram_candidate` and `_metric_choice`: the type with the most points, a tie
            // going to the table read first.
            let stands_for_name = !HISTOGRAM_TABLES.contains(table)
                || (*table == EXPONENTIAL_TABLE) == exponential.contains(&name);
            if stands_for_name
                && chosen
                    .get(&name)
                    .is_none_or(|current| candidate.1 > current.1)
            {
                chosen.insert(name.clone(), candidate);
            }
            labels.extend(
                texts(Some(row), "a")
                    .into_iter()
                    .filter(|key| !is_hidden(key) && !scope.hides(key)),
            );
            resource.extend(
                texts(Some(row), "r")
                    .into_iter()
                    .filter(|key| !scope.hides(key)),
            );
        }
    }
    let types = chosen
        .into_iter()
        .filter_map(|(name, (kind, _))| MetricType::parse(&kind).map(|kind| (name, kind)))
        .collect();
    Ok((
        KnownFields {
            attributes: labels,
            resource,
        },
        types,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::telemetry::catalog::{describe, Describe, Lookback, Typed};
    use crate::store::telemetry::{Arrival, ReadError, Telemetry};
    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use std::sync::atomic::AtomicUsize;

    type Answer = Box<dyn Fn(&ReadRequest) -> Result<Vec<Row>, QueryReadError> + Send + Sync>;

    /// Answers each read from a function of its request, counting reads, in one installation's
    /// scope unless a test gives it another.
    struct Fake {
        answer: Answer,
        reads: Mutex<Vec<ReadRequest>>,
        delay: Duration,
        started: AtomicUsize,
        scope: struct_ql::scope::ReadScope,
    }

    impl Fake {
        fn new(
            answer: impl Fn(&ReadRequest) -> Result<Vec<Row>, QueryReadError> + Send + Sync + 'static,
        ) -> Fake {
            Fake {
                answer: Box::new(answer),
                reads: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
                started: AtomicUsize::new(0),
                scope: struct_ql::scope::ReadScope::single("telemetry"),
            }
        }

        fn reads(&self) -> Vec<ReadRequest> {
            self.reads.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TelemetryReader for Fake {
        async fn service_arrivals(
            &self,
            _since: DateTime<Utc>,
            _until: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<Arrival>, ReadError> {
            Ok(Vec::new())
        }

        async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.reads.lock().unwrap().push(request.clone());
            (self.answer)(request)
        }

        async fn query_bound(
            &self,
            _read: &crate::store::telemetry::Read,
        ) -> Result<Vec<Row>, QueryReadError> {
            unreachable!("these reads send no bound statement")
        }

        fn scope(&self) -> &struct_ql::scope::ReadScope {
            &self.scope
        }
    }

    fn strings(items: &[&str]) -> RowValue {
        RowValue::Array(items.iter().map(|s| RowValue::Str((*s).into())).collect())
    }

    fn keys_row(a: &[&str], r: &[&str]) -> Row {
        Row::new(vec![("a".into(), strings(a)), ("r".into(), strings(r))])
    }

    fn metric_row(name: &str, kind: &str, points: i128, a: &[&str]) -> Row {
        Row::new(vec![
            ("name".into(), RowValue::Str(name.into())),
            ("type".into(), RowValue::Str(kind.into())),
            ("points".into(), RowValue::Int(points)),
            ("a".into(), strings(a)),
            ("r".into(), strings(&["service.name"])),
        ])
    }

    fn lookback(request: &ReadRequest) -> i128 {
        match request.parameters.first() {
            Some((_, ParamValue::Int(seconds))) => *seconds,
            other => panic!("no lookback: {other:?}"),
        }
    }

    fn settings_text(settings: &[(String, SettingValue)]) -> Vec<(String, String)> {
        settings
            .iter()
            .map(|(name, value)| {
                let text = match value {
                    SettingValue::Int(n) => n.to_string(),
                    SettingValue::Str(s) => s.clone(),
                    SettingValue::Float(f) => f.to_string(),
                };
                (name.clone(), text)
            })
            .collect()
    }

    fn metric_requests() -> [Describe; 2] {
        let listing = Describe {
            signal: Signal::Metrics,
            lookback: Lookback::Hour,
            service: Some("api".into()),
            search: None,
            field: None,
            page: 1,
            page_size: 10,
        };
        let detail = Describe {
            field: Some("requests".into()),
            ..listing.clone()
        };
        [listing, detail]
    }

    #[tokio::test(start_paused = true)]
    async fn partial_metric_misses_keep_the_full_cache_lifetime() {
        let reader = Arc::new(Fake::new(|request| {
            if request.sql.contains("FROM metrics_gauge") && request.sql.contains("AS points") {
                return Err(QueryReadError::server(
                    Some(159),
                    "Code: 159. DB::Exception: Timeout exceeded. (TIMEOUT_EXCEEDED)",
                ));
            }
            Ok(Vec::new())
        }));
        let telemetry = Telemetry::new(reader.clone());
        let requests = metric_requests();
        let mut first_reads = 0;
        let mut previous = 0;
        for now in [0, 5, 6, 299, 300, 301] {
            tokio::time::advance(Duration::from_secs(now - previous)).await;
            previous = now;
            for request in &requests {
                let response = describe(&telemetry, Typed::default(), request)
                    .await
                    .unwrap();
                assert_eq!(response["discovery_notice"]["partial"], true);
                if request.field.is_some() {
                    assert!(response["error"]
                        .as_str()
                        .unwrap()
                        .contains("could not confirm"));
                } else {
                    assert!(response["metrics"].as_array().unwrap().is_empty());
                }
            }
            match now {
                0 => first_reads = reader.reads().len(),
                301 => assert_eq!(reader.reads().len(), 2 * first_reads),
                _ => assert_eq!(reader.reads().len(), first_reads),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_metric_refreshes_empty_discovery_and_exact_misses() {
        use std::sync::atomic::AtomicBool;

        for populated in [false, true] {
            let received = Arc::new(AtomicBool::new(false));
            let sending = received.clone();
            let reader = Arc::new(Fake::new(move |request| {
                if !request.sql.contains("FROM metrics_gauge") || !request.sql.contains("AS points")
                {
                    return Ok(Vec::new());
                }
                let name = if sending.load(Ordering::SeqCst) {
                    "requests"
                } else if populated && !request.sql.contains("MetricName =") {
                    "existing"
                } else {
                    return Ok(Vec::new());
                };
                Ok(vec![metric_row(name, "gauge", 1, &[])])
            }));
            let telemetry = Telemetry::new(reader.clone());
            let [listing, detail] = metric_requests();
            let first = describe(&telemetry, Typed::default(), &listing)
                .await
                .unwrap();
            assert_eq!(
                first["metrics"].as_array().unwrap().len(),
                usize::from(populated)
            );
            let missing = describe(&telemetry, Typed::default(), &detail)
                .await
                .unwrap();
            assert!(missing["error"]
                .as_str()
                .unwrap()
                .contains("no metric named"));
            let reads = reader.reads().len();
            received.store(true, Ordering::SeqCst);

            // A clean miss remains cached through the deadline, even after data arrives.
            tokio::time::advance(Duration::from_secs(5)).await;
            let at_expiry = describe(&telemetry, Typed::default(), &detail)
                .await
                .unwrap();
            assert_eq!(at_expiry, missing);
            assert_eq!(reader.reads().len(), reads);
            tokio::time::advance(Duration::from_secs(1)).await;
            let refreshed = describe(&telemetry, Typed::default(), &listing)
                .await
                .unwrap();
            if populated {
                assert_eq!(reader.reads().len(), reads);
            } else {
                assert_eq!(refreshed["metrics"][0]["name"], "requests");
            }
            let found = describe(&telemetry, Typed::default(), &detail)
                .await
                .unwrap();
            assert_eq!(found["metric"]["name"], "requests");

            if populated {
                // The exact miss refreshed independently of the still-populated listing.
                let reads = reader.reads().len();
                tokio::time::advance(Duration::from_secs(294)).await;
                let retained = describe(&telemetry, Typed::default(), &listing)
                    .await
                    .unwrap();
                assert_eq!(retained["metrics"][0]["name"], "existing");
                assert_eq!(reader.reads().len(), reads);
                tokio::time::advance(Duration::from_secs(1)).await;
                let updated = describe(&telemetry, Typed::default(), &listing)
                    .await
                    .unwrap();
                assert_eq!(updated["metrics"][0]["name"], "requests");
                assert!(reader.reads().len() > reads);
            }
        }
    }

    #[test]
    fn the_sample_settings_are_the_hosted_ones_in_its_order() {
        let expected: Vec<(String, String)> = [
            ("max_execution_time", "8"),
            ("max_result_rows", "100000"),
            ("result_overflow_mode", "throw"),
            ("max_memory_usage", "128000000"),
            ("max_bytes_to_read", "256000000"),
            ("readonly", "1"),
            ("timeout_overflow_mode", "throw"),
            ("cancel_http_readonly_queries_on_client_close", "1"),
            ("allow_prefetched_read_pool_for_remote_filesystem", "0"),
            ("allow_prefetched_read_pool_for_local_filesystem", "0"),
            ("max_threads", "1"),
            ("max_block_size", "1024"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        assert_eq!(settings_text(&sample_settings()), expected);
    }

    #[tokio::test]
    async fn keys_the_readers_scope_holds_back_are_not_known() {
        let mut fake = Fake::new(|request| {
            let attributes = ["http.route", "probe.hidden.secret"];
            let resource = ["host.name", "probe.hidden.owner"];
            Ok(if request.sql.contains("FROM traces ") {
                vec![keys_row(&attributes, &resource)]
            } else if request.sql.contains("FROM metrics_gauge ") {
                vec![Row::new(vec![
                    ("name".into(), RowValue::Str("queue.depth".into())),
                    ("type".into(), RowValue::Str("gauge".into())),
                    ("points".into(), RowValue::Int(3)),
                    ("a".into(), strings(&attributes)),
                    ("r".into(), strings(&resource)),
                ])]
            } else {
                Vec::new()
            })
        });
        fake.scope.hidden = vec!["probe.hidden.".into()];
        let catalog = ConditionCatalog::new(Arc::new(fake));
        let known = catalog.known(&[Signal::Traces, Signal::Metrics]).await;
        for signal in [Signal::Traces, Signal::Metrics] {
            let fields = &known.fields[&signal];
            assert_eq!(fields.attributes, BTreeSet::from(["http.route".to_owned()]));
            assert_eq!(fields.resource, BTreeSet::from(["host.name".to_owned()]));
        }
    }

    #[tokio::test]
    async fn each_signal_reads_a_day_then_a_week_and_drops_hidden_keys() {
        let fake = Arc::new(Fake::new(|request| {
            Ok(if request.sql.contains("FROM traces ") {
                // Traces hold keys in the last day.
                vec![keys_row(&["http.route", "fixture.case"], &["host.name"])]
            } else if request.sql.contains("FROM logs ") {
                // Logs hold none in the last day, and some in the week.
                if lookback(request) == RECENT_LOOKBACK_SECONDS {
                    vec![keys_row(&[], &[])]
                } else {
                    vec![keys_row(&["queue"], &[])]
                }
            } else {
                Vec::new()
            })
        }));
        let catalog = ConditionCatalog::new(fake.clone());
        let known = catalog.known(&[Signal::Logs, Signal::Traces]).await;
        let traces = &known.fields[&Signal::Traces];
        assert_eq!(traces.attributes, BTreeSet::from(["http.route".to_owned()]));
        assert_eq!(traces.resource, BTreeSet::from(["host.name".to_owned()]));
        assert_eq!(
            known.fields[&Signal::Logs].attributes,
            BTreeSet::from(["queue".to_owned()])
        );
        assert_eq!(known.metric_types, None);
        let reads = fake.reads();
        let sql: Vec<&str> = reads.iter().map(|r| r.sql.as_str()).collect();
        assert!(sql.contains(&"SELECT groupUniqArrayArray(mapKeys(SpanAttributes)) AS a, groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT SpanAttributes, ResourceAttributes FROM traces WHERE Timestamp >= now() - toIntervalSecond({lookback:UInt32}) LIMIT {sample:UInt32})"));
        assert!(sql.contains(&"SELECT groupUniqArrayArray(mapKeys(LogAttributes)) AS a, groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT LogAttributes, ResourceAttributes FROM logs WHERE Timestamp >= now() - toIntervalSecond({lookback:UInt32}) AND TimestampTime >= toDateTime(now() - toIntervalSecond({lookback:UInt32})) LIMIT {sample:UInt32})"));
        // Traces read one day; logs a day, then a week.
        assert_eq!(reads.len(), 3);
        assert_eq!(
            reads[0].parameters,
            vec![
                ("lookback".to_owned(), ParamValue::Int(86_400)),
                ("sample".to_owned(), ParamValue::Int(10_000)),
            ]
        );
        assert!(reads.iter().all(|r| r.settings == sample_settings()));
    }

    #[tokio::test]
    async fn a_metric_takes_the_type_with_the_most_points() {
        let fake = Arc::new(Fake::new(|request| {
            let rows = if request.sql.contains("FROM metrics_gauge ") {
                vec![
                    metric_row("queue.depth", "gauge", 5, &["queue"]),
                    metric_row("both", "gauge", 3, &[]),
                    metric_row("tie", "gauge", 2, &[]),
                ]
            } else if request.sql.contains("FROM metrics_sum ") {
                vec![
                    metric_row("both", "counter", 4, &["fixture.x", "route"]),
                    metric_row("tie", "updown_counter", 2, &[]),
                ]
            } else {
                // Both histogram tables.
                vec![metric_row("latency", "histogram", 2, &[])]
            };
            Ok(rows)
        }));
        let catalog = ConditionCatalog::new(fake.clone());
        let known = catalog.known(&[Signal::Metrics]).await;
        let types = known.metric_types.unwrap();
        assert_eq!(types["queue.depth"], MetricType::Gauge);
        assert_eq!(types["both"], MetricType::Counter);
        // A tie goes to the table read first.
        assert_eq!(types["tie"], MetricType::Gauge);
        assert_eq!(types["latency"], MetricType::Histogram);
        let fields = &known.fields[&Signal::Metrics];
        assert_eq!(
            fields.attributes,
            BTreeSet::from(["queue".to_owned(), "route".to_owned()])
        );
        let sum = fake
            .reads()
            .into_iter()
            .find(|r| r.sql.contains("metrics_sum"))
            .unwrap();
        assert_eq!(sum.sql, "SELECT MetricName AS name, if(any(IsMonotonic), 'counter', 'updown_counter') AS type, count() AS points, groupUniqArrayArray(mapKeys(Attributes)) AS a, groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT MetricName, Attributes, ResourceAttributes, IsMonotonic FROM metrics_sum WHERE TimeUnix >= now() - toIntervalSecond({lookback:UInt32}) LIMIT {sample:UInt32}) GROUP BY name");
        let exponential = fake
            .reads()
            .into_iter()
            .find(|r| r.sql.contains("metrics_exponential_histogram"))
            .unwrap();
        assert_eq!(exponential.sql, "SELECT MetricName AS name, 'histogram' AS type, count() AS points, groupUniqArrayArray(mapKeys(Attributes)) AS a, groupUniqArrayArray(mapKeys(ResourceAttributes)) AS r FROM (SELECT MetricName, Attributes, ResourceAttributes FROM metrics_exponential_histogram WHERE TimeUnix >= now() - toIntervalSecond({lookback:UInt32}) LIMIT {sample:UInt32}) GROUP BY name");
    }

    #[tokio::test]
    async fn a_histogram_in_both_tables_counts_both_tables_points() {
        let fake = Arc::new(Fake::new(|request| {
            Ok(if request.sql.contains("FROM metrics_sum ") {
                vec![metric_row("m", "counter", 3, &[])]
            } else if request.sql.contains("FROM metrics_histogram ")
                || request.sql.contains("FROM metrics_exponential_histogram ")
            {
                vec![metric_row("m", "histogram", 2, &[])]
            } else {
                Vec::new()
            })
        }));
        let known = ConditionCatalog::new(fake).known(&[Signal::Metrics]).await;
        assert_eq!(known.metric_types.unwrap()["m"], MetricType::Histogram);
    }

    #[tokio::test(start_paused = true)]
    async fn answers_and_failures_are_kept_five_minutes_and_a_capacity_refusal_is_not() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let fake = Arc::new(Fake::new(move |request| {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            if request.sql.contains("FROM logs ") {
                if n < 2 {
                    Err(QueryReadError::server(
                        Some(202),
                        "Code: 202. DB::Exception: Too many simultaneous queries. (TOO_MANY_SIMULTANEOUS_QUERIES)",
                    ))
                } else {
                    Err(QueryReadError::server(
                        Some(159),
                        "Code: 159. DB::Exception: Timeout exceeded. (TIMEOUT_EXCEEDED)",
                    ))
                }
            } else {
                Ok(vec![keys_row(&["k"], &[])])
            }
        }));
        let catalog = ConditionCatalog::new(fake.clone());
        let first = catalog.known(&[Signal::Traces, Signal::Logs]).await;
        assert!(first.fields.contains_key(&Signal::Traces));
        assert!(!first.fields.contains_key(&Signal::Logs));
        // Traces are kept; logs were refused for capacity, so they are read again.
        let reads = fake.reads().len();
        catalog.known(&[Signal::Traces, Signal::Logs]).await;
        assert_eq!(fake.reads().len(), reads + 1);
        // That read failed otherwise: kept as unavailable.
        catalog.known(&[Signal::Traces, Signal::Logs]).await;
        assert_eq!(fake.reads().len(), reads + 1);
        tokio::time::advance(CACHE_SECONDS + Duration::from_secs(1)).await;
        catalog.known(&[Signal::Traces, Signal::Logs]).await;
        assert_eq!(fake.reads().len(), reads + 3);
    }

    #[tokio::test(start_paused = true)]
    async fn callers_asking_at_once_share_one_read() {
        let mut fake = Fake::new(|_| Ok(vec![keys_row(&["k"], &[])]));
        fake.delay = Duration::from_secs(1);
        let fake = Arc::new(fake);
        let catalog = Arc::new(ConditionCatalog::new(fake.clone()));
        let (a, b) = tokio::join!(
            catalog.known(&[Signal::Traces]),
            catalog.known(&[Signal::Traces])
        );
        assert_eq!(a, b);
        assert_eq!(fake.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_everyone_stopped_waiting_for_stops_and_is_read_again() {
        let mut fake = Fake::new(|_| Ok(vec![keys_row(&["k"], &[])]));
        fake.delay = Duration::from_secs(10);
        let fake = Arc::new(fake);
        let catalog = Arc::new(ConditionCatalog::new(fake.clone()));
        let gave_up =
            tokio::time::timeout(Duration::from_secs(1), catalog.known(&[Signal::Traces])).await;
        assert!(gave_up.is_err());
        assert!(catalog.reading.lock().unwrap().is_empty());
        let known = catalog.known(&[Signal::Traces]).await;
        assert!(known.fields.contains_key(&Signal::Traces));
        assert_eq!(fake.started.load(Ordering::SeqCst), 2);
        assert_eq!(fake.reads().len(), 1);
    }

    #[test]
    fn the_least_recently_used_answer_goes_first() {
        let catalog = ConditionCatalog::new(Arc::new(Fake::new(|_| Ok(Vec::new()))));
        for i in 0..CACHE_ENTRIES {
            catalog.store(vec![i.to_string()], i);
        }
        assert_eq!(catalog.cached::<usize>(&vec!["0".to_owned()]), Some(0));
        catalog.store(vec!["new".to_owned()], 1usize);
        assert_eq!(catalog.cached::<usize>(&vec!["1".to_owned()]), None);
        assert_eq!(catalog.cached::<usize>(&vec!["0".to_owned()]), Some(0));
    }

    #[test]
    fn limit_reasons_are_read_from_the_code() {
        assert_eq!(
            limit_reason("Received ClickHouse exception, code: 159, server response: x"),
            Some("timeout")
        );
        assert_eq!(limit_reason("Code: 241. DB::Exception: x"), Some("memory"));
        assert_eq!(limit_reason("Code: 307. x"), Some("bytes_read"));
        assert_eq!(limit_reason("Code: 60. x"), None);
        assert_eq!(limit_reason("connection refused"), None);
    }
}
