//! Describe available telemetry and metric labels for query authors.
//!
//! - [`describe`] answers `GET /api/telemetry/describe`: one signal's services, fields and metrics
//!   with their types, units and top values, searched, ranked and paged ([`rank`]), or one field's
//!   values or one metric's labels.
//! - [`metric_labels`] answers `POST /api/telemetry/metric-labels`: one metric's labels over a
//!   window and a filter, from the hourly metric rollup and a keys-only raw sample of the rest.
//! - [`marked`] adds to a traces or logs describe answer the rollup marks the hosted tool adds
//!   ([`marks`]): `rollup: true` on each field a rollup keeps, and `rollup_note`.
//!
//! Every read is the hosted one, statement for statement: the same SQL text, parameters and
//! ClickHouse settings, in the reader's read scope ([`super::Telemetry::scope`]): one installation's
//! carries no setting that names a share of the tables. A listing part that hits a
//! ClickHouse limit (time, memory, bytes read) is left out and named in `discovery_notice`, never
//! read as no data; any other failure fails the call. Answers are kept five minutes in the
//! server's [`ConditionCatalog`] beside its 7-day keys ([`super::known`]), as the hosted catalog
//! keeps them. Successful empty metric snapshots expire after five seconds to catch the first export.
//!
//! Field names are the query language's: standard fields, bare attribute keys and
//! `resource.<key>`. Attribute keys authors never see (`fixture.`) are not listed ([`super::known::is_hidden`]).
//! Neither is a key the reader's scope holds back ([`ReadScope::hides`]), attribute or resource,
//! which Struct QL holds back from results: listings, the 7-day keys, a metric's labels and the
//! metric labels leave it out, and a field's detail and the labels' `valuesOf` answer it as no field
//! or label.
//! With an [`Encodings`] source, traces and logs reads add the signal's typed Observation rows
//! ([`typed`]); the routes give the one the server gives its telemetry.

mod events;
mod labels;
pub mod marks;
mod metrics;
mod rank;
mod render;
mod typed;

pub use labels::{metric_labels, MetricLabels};
pub use marks::{marked, with_rollup_marks};
pub use typed::Encodings;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use struct_ql::contract::Signal;
use struct_ql::scope::ReadScope;
use struct_ql::{ConditionError, ParamValue, ReadRequest, Row, RowValue, SettingValue};
use tokio::time::Instant;

use super::known::{discovery_settings, limit_reason, sample_settings};
use super::{ConditionCatalog, QueryReadError, Telemetry, TelemetryReader};

/// The first matching rows one sampled read reads.
pub(crate) const SAMPLE_ROWS: i64 = 10_000;
/// Attribute keys kept per map, most common first.
pub(crate) const KEY_LIMIT: i64 = 4_000;
/// Top values shown per field in a listing.
const TOP_VALUES: usize = 5;
/// Top values shown for one field or metric label.
const DETAIL_VALUES: i64 = 25;
/// A value longer than this is cut, and ends with `…`.
const VALUE_CHARS: usize = 200;
const MAX_PAGE_SIZE: i64 = 100;
const SERVICES_SHOWN: usize = 15;
/// Where every sampled read starts: the last 24 hours (or a shorter lookback).
const RECENT_SECONDS: i64 = 86_400;
/// Where a lookback starts, in ClickHouse's own time.
const SINCE: &str = "now() - toIntervalSecond({lookback:UInt32})";
/// `fields.ENVIRONMENT_PRESENT_SQL`: either name of the deployment environment's resource key.
const ENVIRONMENT_PRESENT_SQL: &str = "(mapContains(ResourceAttributes, 'deployment.environment.name') OR mapContains(ResourceAttributes, 'deployment.environment'))";

/// How far back a listing looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lookback {
    Hour,
    Day,
    Week,
}

impl Lookback {
    pub fn parse(text: &str) -> Option<Lookback> {
        match text {
            "1h" => Some(Lookback::Hour),
            "24h" => Some(Lookback::Day),
            "7d" => Some(Lookback::Week),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Lookback::Hour => "1h",
            Lookback::Day => "24h",
            Lookback::Week => "7d",
        }
    }

    fn seconds(self) -> i64 {
        match self {
            Lookback::Hour => 3_600,
            Lookback::Day => 86_400,
            Lookback::Week => 604_800,
        }
    }
}

/// Why a catalog call gave no answer.
#[derive(Debug)]
pub enum CatalogError {
    /// A read failed for another reason than a discovery limit: refused for capacity (`busy`), or
    /// any other failure.
    Read(QueryReadError),
    /// The metric labels' filter is refused by the query language.
    Condition(ConditionError),
    /// This server can't answer the call as the hosted API does (the text says why).
    NotBuilt(String),
    /// The Observation encodings couldn't be read, or confirmed unchanged after a read: retryable,
    /// and the describe answer's `error`.
    Encodings(String),
}

/// A part of a listing or detail that hit a ClickHouse limit and was left out.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Failure {
    pub signal: String,
    pub part: String,
    pub reason: &'static str,
}

/// Where a listed field comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Standard,
    Attribute,
    Resource,
}

/// `CatalogField`: one field of a traces or logs listing.
#[derive(Clone, Debug)]
pub(crate) struct CatalogField {
    /// The surface name: `duration`, `http.route`, `resource.k8s.pod.name`.
    pub name: String,
    pub source: Source,
    pub kind: String,
    /// Sampled rows carrying it.
    pub rows: i64,
    pub top_values: Vec<String>,
    pub unit: Option<&'static str>,
    /// False: the 7-day keys saw it, the sample did not.
    pub sampled: bool,
    /// Its map's own sample size, when that read widened alone.
    pub sampled_rows: Option<i64>,
}

/// The newest point's time and how exact it is: a raw point's own time, or the end of the newest
/// rolled-up hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Precision {
    Point,
    Hour,
}

/// `CatalogMetric`: one metric of a metrics listing.
#[derive(Clone, Debug)]
pub(crate) struct CatalogMetric {
    pub name: String,
    /// gauge, counter, updown_counter or histogram.
    pub kind: String,
    pub unit: String,
    /// delta or cumulative (counters, histograms).
    pub temporality: Option<&'static str>,
    pub description: String,
    pub services: Vec<String>,
    pub labels: Vec<String>,
    pub points: i64,
    /// A histogram read from `metrics_exponential_histogram`.
    pub exponential: bool,
    pub last_seen: Option<(DateTime<Utc>, Precision)>,
}

/// `SignalSnapshot`: one signal's listing for a lookback and an optional service (kept).
#[derive(Clone, Debug)]
pub(crate) struct SignalSnapshot {
    pub signal: Signal,
    pub lookback: Lookback,
    pub service: Option<String>,
    pub sampled_rows: i64,
    /// (name, rows), most rows first.
    pub services: Vec<(String, i64)>,
    pub standard: Vec<CatalogField>,
    /// Attribute and resource keys, most common first.
    pub fields: Vec<CatalogField>,
    pub metrics: Vec<CatalogMetric>,
    /// More distinct keys than [`KEY_LIMIT`].
    pub keys_capped: bool,
    pub failures: Vec<Failure>,
}

// ── Settings ──

/// A read's settings: its own first (`add`), then the discovery limits over them
/// (`DISCOVERY_QUERY_SETTINGS`, or `SAMPLE_QUERY_SETTINGS` for a sampled read), as the hosted
/// `_query` merges them (`{**own, **_settings(...)}`), and the scope's.
fn read_settings(
    sample: bool,
    add: &[(&str, SettingValue)],
    scope: &ReadScope,
) -> Vec<(String, SettingValue)> {
    let mut settings: Vec<(String, SettingValue)> = add
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect();
    let base = if sample {
        sample_settings()
    } else {
        discovery_settings()
    };
    for (name, value) in base.into_iter().chain(scope.settings()) {
        match settings.iter_mut().find(|(key, _)| *key == name) {
            Some(slot) => slot.1 = value,
            None => settings.push((name, value)),
        }
    }
    settings
}

// ── Reads ──

/// The parameters of a read, in the order the hosted read adds them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Params(Vec<(String, ParamValue)>);

impl Params {
    fn new() -> Params {
        Params::default()
    }

    /// Set `name`, where it is when it is there, else at the end.
    fn set(&mut self, name: &str, value: ParamValue) {
        match self.0.iter_mut().find(|(key, _)| key == name) {
            Some(slot) => slot.1 = value,
            None => self.0.push((name.to_string(), value)),
        }
    }

    fn text(&mut self, name: &str, value: impl Into<String>) {
        self.set(name, ParamValue::Str(value.into()));
    }

    fn int(&mut self, name: &str, value: i64) {
        self.set(name, ParamValue::Int(i128::from(value)));
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(key, _)| key == name)
    }

    fn int_of(&self, name: &str) -> i64 {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| match value {
                ParamValue::Int(n) => i64::try_from(*n).ok(),
                _ => None,
            })
            .unwrap_or(0)
    }
}

/// One statement, sent as it is, with the discovery limits (`ConditionCatalog._query`).
async fn query(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    sql: &str,
    params: &Params,
    sample: bool,
    add: &[(&str, SettingValue)],
) -> Result<Vec<Row>, QueryReadError> {
    let request = ReadRequest {
        sql: sql.to_string(),
        parameters: params.0.clone(),
        settings: read_settings(sample, add, scope),
    };
    reader.query(&request).await
}

/// The discovery limit a failed read hit (`_limit_reason`): the first error code's, unless
/// ClickHouse refused the read for capacity, which is no limit.
fn limit_of(failure: &QueryReadError) -> Option<&'static str> {
    if failure.busy {
        return None;
    }
    limit_reason(&failure.error.message)
}

/// What a whole read is checked by before a sampled read widens: rows, and none of `sampled`,
/// `rows` and `series` zero in the first (an aggregate over no rows still returns one row).
fn holds_something(rows: &[Row]) -> bool {
    match rows.first() {
        None => false,
        Some(row) => ["sampled", "rows", "series"]
            .iter()
            .all(|key| row.get(key).is_none_or(RowValue::truthy)),
    }
}

/// One bounded discovery read of a listing or detail part (`ConditionCatalog._discovery_query`).
pub(crate) struct Discovery<'a> {
    pub sql: String,
    /// Its parameters, `lookback` and `sample` among them.
    pub params: &'a Params,
    pub signal: &'static str,
    pub part: String,
    /// A sample reads the last 24 hours (or the shorter lookback asked for) first, and the whole
    /// lookback only when that holds nothing; a whole read reads the lookback asked for.
    pub sample: bool,
    /// What a widened read must find besides rows.
    pub found: Option<fn(&[Row]) -> bool>,
    /// Keep the rows of both windows by this column: a widened read adds older names to recent ones.
    pub keep_by: Option<&'static str>,
    pub add_settings: Vec<(&'static str, SettingValue)>,
}

impl<'a> Discovery<'a> {
    pub(crate) fn new(
        sql: String,
        params: &'a Params,
        signal: &'static str,
        part: impl Into<String>,
    ) -> Self {
        Discovery {
            sql,
            params,
            signal,
            part: part.into(),
            sample: true,
            found: None,
            keep_by: None,
            add_settings: Vec::new(),
        }
    }

    pub(crate) fn whole(mut self) -> Self {
        self.sample = false;
        self
    }

    pub(crate) fn settings(mut self, add: Vec<(&'static str, SettingValue)>) -> Self {
        self.add_settings = add;
        self
    }

    /// The rows, and the part's failure when it hit a limit (the rows kept by then, none without
    /// `keep_by`). Any other failure fails the read.
    pub(crate) async fn read(
        self,
        reader: &dyn TelemetryReader,
        scope: &ReadScope,
    ) -> Result<(Vec<Row>, Option<Failure>), CatalogError> {
        let window = self.params.int_of("lookback");
        let mut windows = vec![if self.sample {
            window.min(RECENT_SECONDS)
        } else {
            window
        }];
        if self.sample && window != windows[0] {
            windows.push(window);
        }
        let mut kept: Vec<(RowValue, Row)> = Vec::new();
        let mut rows: Vec<Row> = Vec::new();
        for lookback in windows {
            let mut params = self.params.clone();
            params.int("lookback", lookback);
            params.int("sample", SAMPLE_ROWS);
            match query(
                reader,
                scope,
                &self.sql,
                &params,
                self.sample,
                &self.add_settings,
            )
            .await
            {
                Ok(read) => rows = read,
                Err(failure) => {
                    return match limit_of(&failure) {
                        Some(reason) => {
                            tracing::warn!(
                                signal = self.signal,
                                part = %self.part,
                                reason,
                                error = %failure.logged,
                                "a catalog part is left out"
                            );
                            Ok((
                                kept.into_iter().map(|(_, row)| row).collect(),
                                Some(Failure {
                                    signal: self.signal.to_string(),
                                    part: self.part,
                                    reason,
                                }),
                            ))
                        }
                        None => Err(CatalogError::Read(failure)),
                    };
                }
            }
            if let Some(column) = self.keep_by {
                for row in rows {
                    let key = row.get(column).cloned().unwrap_or(RowValue::Null);
                    match kept.iter_mut().find(|(k, _)| *k == key) {
                        Some(slot) => slot.1 = row,
                        None => kept.push((key, row)),
                    }
                }
                rows = kept.iter().map(|(_, row)| row.clone()).collect();
            }
            if holds_something(&rows) && self.found.is_none_or(|found| found(&rows)) {
                break;
            }
        }
        Ok((rows, None))
    }
}

// ── Row values, read as the hosted catalog reads them ──

/// `int(row[name] or 0)`.
fn int(row: &Row, name: &str) -> i64 {
    match row.get(name) {
        Some(value) if value.truthy() => value
            .py_int()
            .ok()
            .and_then(|n| i64::try_from(n).ok())
            .unwrap_or(0),
        _ => 0,
    }
}

/// `str(row[name])`.
fn text_of(value: &RowValue) -> String {
    value.py_str().unwrap_or_default()
}

fn text(row: &Row, name: &str) -> String {
    row.get(name).map(text_of).unwrap_or_default()
}

/// `row[name] or []`.
fn items<'r>(row: &'r Row, name: &str) -> &'r [RowValue] {
    match row.get(name) {
        Some(RowValue::Array(items)) => items,
        _ => &[],
    }
}

fn truthy(row: &Row, name: &str) -> bool {
    row.get(name).is_some_and(RowValue::truthy)
}

/// `_cut_sql`: `expr` cut to 200 characters in ClickHouse, ending with `…` when cut.
fn cut_sql(expr: &str) -> String {
    format!(
        "if(lengthUTF8({expr}) > {VALUE_CHARS}, concat(substringUTF8({expr}, 1, {VALUE_CHARS}), '…'), {expr})"
    )
}

/// `_attribute_name` (`fields.attribute_surface_name`): the name a document writes for an attribute
/// key; a key that is a standard field's name or starts with a reserved prefix is written
/// `attributes.<key>`.
fn attribute_name(signal: Signal, key: &str) -> String {
    if render::standard_names(signal).contains(&key)
        || key.starts_with("attributes.")
        || key.starts_with("resource.")
    {
        format!("attributes.{key}")
    } else {
        key.to_string()
    }
}

// ── What is kept ──

/// The hosted catalog's key for a listing, without the account: `("listing", signal, lookback)`.
fn listing_key(signal: Signal, lookback: Lookback) -> Vec<String> {
    vec![
        "listing".into(),
        signal.as_str().into(),
        lookback.as_str().into(),
    ]
}

/// `("snapshot", signal, lookback, service)`; a listing of every service has no fourth part.
fn snapshot_key(signal: Signal, lookback: Lookback, service: Option<&str>) -> Vec<String> {
    let mut key = vec![
        "snapshot".into(),
        signal.as_str().into(),
        lookback.as_str().into(),
    ];
    key.extend(service.map(str::to_string));
    key
}

/// `("metric", metric, lookback, service)`: one metric's own listing.
fn metric_key(metric: &str, lookback: Lookback, service: Option<&str>) -> Vec<String> {
    let mut key = vec!["metric".into(), metric.into(), lookback.as_str().into()];
    key.extend(service.map(str::to_string));
    key
}

// ── Describe ──

/// What `GET /api/telemetry/describe` asks for.
#[derive(Clone, Debug)]
pub struct Describe {
    pub signal: Signal,
    pub search: Option<String>,
    pub service: Option<String>,
    pub field: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub lookback: Lookback,
}

/// `ConditionCatalog.describe`: one ranked page, or one field's or metric's detail, as the hosted
/// tool returns it (before the route adds `error`). A traces or logs listing without a service
/// merges the signal's 7-day keys (`ConditionCatalog.known`), read beside its own reads, when the
/// merged listing is not kept.
pub async fn describe(
    telemetry: &Telemetry,
    typed: Typed<'_>,
    request: &Describe,
) -> Result<Map<String, Value>, CatalogError> {
    let reader = telemetry.reader.as_ref();
    let scope = telemetry.scope();
    let catalog = telemetry.catalog().as_ref();
    let service = request.service.clone().filter(|s| !s.is_empty());
    if let Some(field) = request.field.as_deref().filter(|f| !f.is_empty()) {
        if request.signal == Signal::Metrics {
            return metrics::metric_detail(
                reader,
                catalog,
                scope,
                field,
                request.lookback,
                service.as_deref(),
            )
            .await;
        }
        let (signal, lookback, service) = (request.signal, request.lookback, service.as_deref());
        return typed::with_encodings(
            typed.encodings,
            signal,
            typed.deadline,
            &scope.words.place,
            |observations| async move {
                events::field_detail(
                    reader,
                    scope,
                    signal,
                    field,
                    lookback,
                    service,
                    observations.as_deref(),
                )
                .await
            },
        )
        .await;
    }
    let snap = if request.signal != Signal::Metrics && service.is_none() {
        let key = listing_key(request.signal, request.lookback);
        match catalog.cached::<Arc<SignalSnapshot>>(&key) {
            Some(merged) => merged,
            None => {
                // Read together; the listing failing stops the key read.
                let (snap, known) = tokio::try_join!(
                    snapshot(
                        reader,
                        catalog,
                        scope,
                        typed,
                        request.signal,
                        request.lookback,
                        None
                    ),
                    async { Ok::<_, CatalogError>(catalog.known(&[request.signal]).await) },
                )?;
                let merged = Arc::new(render::with_known_keys(
                    &snap,
                    known.fields.get(&request.signal),
                    scope,
                ));
                catalog.store(key, merged.clone());
                merged
            }
        }
    } else {
        snapshot(
            reader,
            catalog,
            scope,
            typed,
            request.signal,
            request.lookback,
            service.as_deref(),
        )
        .await?
    };
    Ok(render::describe_snapshot(
        &snap,
        request.search.as_deref(),
        request.page,
        request.page_size,
    ))
}

/// Where a call's typed Observation rows come from: the encoding source (none: today's rows alone)
/// and the call's deadline, which bounds the encoding reads and their retries.
#[derive(Clone, Copy, Default)]
pub struct Typed<'a> {
    pub encodings: Option<&'a Arc<dyn Encodings>>,
    pub deadline: Option<Instant>,
}

/// Keep populated pages stable and avoid retrying partial reads sooner. An empty metric listing
/// or exact-name lookup can predate the first export, so refresh it after a short polling interval.
fn store_snapshot(catalog: &ConditionCatalog, key: Vec<String>, snap: &Arc<SignalSnapshot>) {
    if snap.signal == Signal::Metrics && snap.metrics.is_empty() && snap.failures.is_empty() {
        catalog.store_for(key, snap.clone(), Duration::from_secs(5));
    } else {
        catalog.store(key, snap.clone());
    }
}

/// `ConditionCatalog.snapshot`: a signal's listing, kept.
async fn snapshot(
    reader: &dyn TelemetryReader,
    catalog: &ConditionCatalog,
    scope: &ReadScope,
    typed: Typed<'_>,
    signal: Signal,
    lookback: Lookback,
    service: Option<&str>,
) -> Result<Arc<SignalSnapshot>, CatalogError> {
    let key = snapshot_key(signal, lookback, service);
    if let Some(snap) = catalog.cached::<Arc<SignalSnapshot>>(&key) {
        return Ok(snap);
    }
    let snap = Arc::new(if signal == Signal::Metrics {
        metrics::metric_snapshot(reader, scope, lookback, service, None).await?
    } else {
        typed::with_encodings(
            typed.encodings,
            signal,
            typed.deadline,
            &scope.words.place,
            |observations| async move {
                events::event_snapshot(
                    reader,
                    scope,
                    signal,
                    lookback,
                    service,
                    observations.as_deref(),
                )
                .await
            },
        )
        .await?
    });
    store_snapshot(catalog, key, &snap);
    Ok(snap)
}

/// The metrics of the last 24 hours that `metrics` names, as the hosted
/// `metric_catalog.load_metric_displays` reads them for an alert card's words: from the listing of
/// every service that `describe` answers (`ConditionCatalog.snapshot(…, "metrics", lookback="24h")`),
/// kept as `describe` keeps it, each with the unit and description its instrument declared. A
/// metric the listing doesn't hold is left out.
pub(crate) async fn listed_metrics(
    telemetry: &Telemetry,
    metrics: &[String],
) -> Result<Vec<CatalogMetric>, CatalogError> {
    let snap = snapshot(
        telemetry.reader.as_ref(),
        telemetry.catalog().as_ref(),
        telemetry.scope(),
        Typed::default(),
        Signal::Metrics,
        Lookback::Day,
        None,
    )
    .await?;
    Ok(snap
        .metrics
        .iter()
        .filter(|metric| metrics.contains(&metric.name))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sampled_read_has_the_hosted_settings_in_their_order() {
        let names: Vec<String> = read_settings(
            true,
            &[("max_threads", SettingValue::Int(1))],
            &ReadScope::single("db"),
        )
        .into_iter()
        .map(|(name, _)| name)
        .collect();
        assert_eq!(
            names,
            [
                "max_threads",
                "max_execution_time",
                "max_result_rows",
                "result_overflow_mode",
                "max_memory_usage",
                "max_bytes_to_read",
                "readonly",
                "timeout_overflow_mode",
                "cancel_http_readonly_queries_on_client_close",
                "allow_prefetched_read_pool_for_remote_filesystem",
                "allow_prefetched_read_pool_for_local_filesystem",
                "max_block_size",
            ]
        );
    }

    #[test]
    fn a_limit_is_named_by_the_first_code() {
        let failure = |code: u32, message: &str| QueryReadError::server(Some(code), message);
        assert_eq!(
            limit_of(&failure(159, "Code: 159. DB::Exception: Timeout exceeded")),
            Some("timeout")
        );
        assert_eq!(
            limit_of(&failure(
                307,
                "Code: 307. DB::Exception: Limit for bytes to read exceeded"
            )),
            Some("bytes_read")
        );
        assert_eq!(
            limit_of(&failure(
                241,
                "Code: 241. DB::Exception: Query memory limit exceeded"
            )),
            Some("memory")
        );
        // The login's memory total is capacity, not a limit of the read.
        assert_eq!(
            limit_of(&failure(
                241,
                "Code: 241. DB::Exception: Memory limit (for user) exceeded"
            )),
            None
        );
        assert_eq!(limit_of(&failure(60, "Code: 60. Unknown table")), None);
        assert_eq!(
            limit_of(&QueryReadError::other("OperationalError", "timed out")),
            None
        );
    }
}
