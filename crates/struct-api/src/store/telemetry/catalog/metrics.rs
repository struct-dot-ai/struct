//! Metrics: the listing (`ConditionCatalog._metric_snapshot`), a metric's detail
//! (`_metric_detail`, `_find_metric`, `_metric_detail_reads`) and the hourly rollup's coverage.
//!
//! Metric names, their services and points come from the hourly metric rollup (`metric_series_1h`)
//! for the hours its refresh has computed in the lookback, and from raw points from its coverage
//! on, so their counts and the lookback's edge are approximate; without a coverage every point is
//! read raw. Labels, descriptions and units come from a sample of each table's first points.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, DurationRound, Utc};
use serde_json::{json, Map, Value};
use struct_ql::contract::Signal;
use struct_ql::fields::{resource_map_sql, ENVIRONMENT_KEYS};
use struct_ql::pyfmt::str_repr;
use struct_ql::scope::ReadScope;
use struct_ql::{Row, RowValue, SettingValue};

use super::rank::did_you_mean;
use super::render::{float, metric_json, with_discovery_notice};
use super::{
    attribute_name, cut_sql, int, items, metric_key, text, text_of, truthy, CatalogError,
    CatalogMetric, Discovery, Failure, Lookback, Params, Precision, SignalSnapshot, DETAIL_VALUES,
    ENVIRONMENT_PRESENT_SQL, SAMPLE_ROWS,
};
use crate::store::telemetry::known::is_hidden;
use crate::store::telemetry::{ConditionCatalog, TelemetryReader};

/// The listing's tables, in the order they are read; both histogram tables list as `histogram`.
pub(super) const METRIC_TABLES: [(&str, &str); 4] = [
    ("metrics_gauge", "gauge"),
    ("metrics_sum", "sum"),
    ("metrics_histogram", "histogram"),
    ("metrics_exponential_histogram", "histogram"),
];
pub(super) const EXPONENTIAL_TABLE: &str = "metrics_exponential_histogram";
/// The tables the hourly rollup holds, each with its `MetricType` there.
pub(super) const ROLLED_UP_TABLES: [(&str, &str); 3] = [
    ("metrics_gauge", "gauge"),
    ("metrics_sum", "sum"),
    ("metrics_histogram", "histogram"),
];
const HISTOGRAM_TABLES: [&str; 2] = ["metrics_histogram", EXPONENTIAL_TABLE];
/// The hourly metric rollup's view and its refresh, and the view of every refresh's coverage.
pub(super) const ROLLUP_VIEW: &str = "metric_series_1h";
const ROLLUP_REFRESH: &str = "metric_series_1h_refresh";
const REFRESHES_VIEW: &str = "rollup_refreshes";

/// The raw table a listed type is read from.
pub(super) fn table_for(metric: &CatalogMetric) -> &'static str {
    if metric.exponential {
        return EXPONENTIAL_TABLE;
    }
    match metric.kind.as_str() {
        "gauge" => "metrics_gauge",
        "counter" | "updown_counter" => "metrics_sum",
        _ => "metrics_histogram",
    }
}

/// The rollup's kind for a table it holds.
pub(super) fn rollup_kind(table: &str) -> Option<&'static str> {
    ROLLED_UP_TABLES
        .iter()
        .find(|(t, _)| *t == table)
        .map(|(_, kind)| *kind)
}

fn listed_kind(table: &str) -> &'static str {
    METRIC_TABLES
        .iter()
        .find(|(t, _)| *t == table)
        .map_or("histogram", |(_, kind)| *kind)
}

/// `_type_sql`: the type a table's rows list as.
fn type_sql(table: &str) -> String {
    if table == "metrics_sum" {
        "if(any(IsMonotonic), 'counter', 'updown_counter')".into()
    } else {
        format!("'{}'", listed_kind(table))
    }
}

/// A time of a row, in UTC.
pub(super) fn time_of(value: Option<&RowValue>) -> Option<DateTime<Utc>> {
    match value {
        Some(RowValue::DateTime(at)) => DateTime::from_timestamp_micros(at.unix_micros()),
        _ => None,
    }
}

/// `_hour_floor`.
pub(super) fn hour_floor(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(Duration::hours(1)).unwrap_or(at)
}

/// `_rollup_coverage`: the start of the hour the rollup's refresh has computed up to, or `None`
/// when it has not run or its read hit a discovery limit (then the failure says so).
pub(super) async fn rollup_coverage(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    failures: &mut Vec<Failure>,
) -> Result<Option<DateTime<Utc>>, CatalogError> {
    let mut params = Params::new();
    params.text("refresh", ROLLUP_REFRESH);
    let sql = format!("SELECT covered_until FROM {REFRESHES_VIEW} WHERE view = {{refresh:String}}");
    let rows = match super::query(reader, scope, &sql, &params, false, &[]).await {
        Ok(rows) => rows,
        Err(failure) => {
            return match super::limit_of(&failure) {
                Some(reason) => {
                    tracing::warn!(reason, error = %failure.logged, "the metric rollup's coverage is left out");
                    failures.push(Failure {
                        signal: "metrics".into(),
                        part: "rollup.coverage".into(),
                        reason,
                    });
                    Ok(None)
                }
                None => Err(CatalogError::Read(failure)),
            };
        }
    };
    Ok(rows
        .first()
        .and_then(|row| time_of(row.get("covered_until")))
        .map(hour_floor))
}

/// One metric name of one table, as the listing's names and labels reads give it.
#[derive(Clone, Debug, Default)]
struct NameRow {
    name: String,
    kind: String,
    unit: String,
    description: String,
    temporality: i64,
    services: Vec<String>,
    points: i64,
    /// The newest raw point, from a names read.
    last_seen: Option<DateTime<Utc>>,
    /// The newest rolled-up hour, from the rollup's names.
    last_hour: Option<DateTime<Utc>>,
    labels: Vec<String>,
}

/// The rollup's names for the hours it has computed in the lookback, by its kind, and where the raw
/// names start (its coverage, `%Y-%m-%d %H:%M:%S`).
type Rolled = (String, BTreeMap<String, Vec<Row>>);

/// `_rolled_up_names`: one grouped read of the rollup on one thread, from the hour the lookback
/// starts in to its coverage; `None` without a coverage.
async fn rolled_up_names(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    params: &Params,
    service: bool,
    metric: bool,
    failures: &mut Vec<Failure>,
) -> Result<Option<Rolled>, CatalogError> {
    let Some(covered) = rollup_coverage(reader, scope, failures).await? else {
        return Ok(None);
    };
    let until = covered.format("%Y-%m-%d %H:%M:%S").to_string();
    let mut where_ = vec![
        "Hour >= toStartOfHour(now() - toIntervalSecond({lookback:UInt32}))",
        "Hour < toDateTime({until:String}, 'UTC')",
    ];
    if service {
        where_.push("ServiceName = {service:String}");
    }
    if metric {
        where_.push("MetricName = {metric:String}");
    }
    let mut read_params = params.clone();
    read_params.text("until", until.clone());
    let sql = format!(
        "SELECT MetricName AS name, MetricType AS kind, any(MetricUnit) AS unit, any(AggregationTemporality) AS temporality, \
         max(IsMonotonic) AS mono, groupUniqArray(10)(ServiceName) AS services, sum(Samples) AS points, max(Hour) AS last_hour \
         FROM {ROLLUP_VIEW} WHERE {} GROUP BY name, kind",
        where_.join(" AND ")
    );
    let (rows, failure) = Discovery::new(sql, &read_params, "metrics", "rollup.names")
        .whole()
        .settings(vec![("max_threads", SettingValue::Int(1))])
        .read(reader, scope)
        .await?;
    failures.extend(failure);
    let mut by_kind: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for row in rows {
        by_kind.entry(text(&row, "kind")).or_default().push(row);
    }
    Ok(Some((until, by_kind)))
}

/// The names in first order, each once, at most ten (`list(dict.fromkeys(...))[:10]`).
fn first_ten(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    names
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .take(10)
        .collect()
}

fn strings(row: &Row, column: &str) -> Vec<String> {
    items(row, column).iter().map(text_of).collect()
}

/// `_merge_names`: a table's raw names from the coverage on, merged with the rollup's earlier rows.
/// Points add up and services join (at most ten); raw types, units and temporalities win, an empty
/// unit or a zero temporality falls back to the rollup's.
fn merge_names(raw: Vec<NameRow>, rolled: &[Row], table: &str) -> Vec<NameRow> {
    let mut merged = raw;
    // Each name's first row, as a scan from the start finds it.
    let mut at: HashMap<String, usize> = HashMap::new();
    for (index, row) in merged.iter().enumerate() {
        at.entry(row.name.clone()).or_insert(index);
    }
    for r in rolled {
        let name = text(r, "name");
        match at.get(&name).copied() {
            None => {
                at.insert(name.clone(), merged.len());
                let kind = if table == "metrics_sum" {
                    if truthy(r, "mono") {
                        "counter"
                    } else {
                        "updown_counter"
                    }
                } else {
                    listed_kind(table)
                };
                merged.push(NameRow {
                    name,
                    kind: kind.into(),
                    unit: text(r, "unit"),
                    description: String::new(),
                    temporality: int(r, "temporality"),
                    services: strings(r, "services").into_iter().take(10).collect(),
                    points: int(r, "points"),
                    last_seen: None,
                    last_hour: time_of(r.get("last_hour")),
                    labels: Vec::new(),
                });
            }
            Some(index) => {
                let current = &mut merged[index];
                if current.last_hour.is_none() {
                    current.last_hour = time_of(r.get("last_hour"));
                }
                current.points += int(r, "points");
                current.services = first_ten(
                    current
                        .services
                        .iter()
                        .cloned()
                        .chain(strings(r, "services")),
                );
                if current.unit.is_empty() {
                    current.unit = text(r, "unit");
                }
                if current.temporality == 0 {
                    current.temporality = int(r, "temporality");
                }
            }
        }
    }
    merged
}

/// Whether a labels read found any labels.
fn labels_found(rows: &[Row]) -> bool {
    rows.iter()
        .any(|r| truthy(r, "labels") || truthy(r, "resource") || truthy(r, "environment"))
}

/// One table's names, merged with the rollup's, each with its labels and description.
#[allow(clippy::too_many_arguments)]
async fn table_rows(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    table: &'static str,
    where_: &str,
    params: &Params,
    rolled: Option<&Rolled>,
    failures: &std::sync::Mutex<Vec<Failure>>,
) -> Result<Vec<NameRow>, CatalogError> {
    let until = rolled.map(|(until, _)| until.as_str());
    let temporality = if table == "metrics_gauge" {
        "0"
    } else {
        "any(AggregationTemporality)"
    };
    // Computed hours come from the rollup, raw points from its coverage on.
    let names_where = if until.is_some() && rollup_kind(table).is_some() {
        format!("{where_} AND TimeUnix >= toDateTime64({{until:String}}, 9, 'UTC')")
    } else {
        where_.to_string()
    };
    let mut names_params = params.clone();
    if let Some(until) = until {
        names_params.text("until", until);
    }
    let names_sql = format!(
        "SELECT MetricName AS name, {} AS type, any(MetricUnit) AS unit, '' AS description, {temporality} AS temporality, \
         groupUniqArray(10)(ServiceName) AS services, count() AS points, max(TimeUnix) AS last_seen \
         FROM {table} WHERE {names_where} GROUP BY name",
        type_sql(table)
    );
    // The environment is read apart from the capped keys: the cap keeps the first keys it sees.
    let labels_sql = format!(
        "SELECT name, {} AS type, groupUniqArrayArray(50)(keys) AS labels, groupUniqArrayArray(20)(rkeys) AS resource, \
         max(environment) AS environment, any(description) AS description \
         FROM (SELECT MetricName AS name, mapKeys(Attributes) AS keys, mapKeys(ResourceAttributes) AS rkeys, \
         MetricDescription AS description, {ENVIRONMENT_PRESENT_SQL} AS environment{} \
         FROM {table} WHERE {where_} LIMIT {{sample:UInt32}}) GROUP BY name",
        type_sql(table),
        if table == "metrics_sum" { ", IsMonotonic" } else { "" }
    );
    let mut labels = Discovery::new(labels_sql, params, "metrics", format!("{table}.labels"));
    labels.found = Some(labels_found);
    labels.keep_by = Some("name");
    let ((names, names_failure), (label_rows, labels_failure)) = tokio::try_join!(
        Discovery::new(
            names_sql,
            &names_params,
            "metrics",
            format!("{table}.names")
        )
        .whole()
        .read(reader, scope),
        labels.read(reader, scope),
    )?;
    {
        let mut failures = failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.extend(names_failure);
        failures.extend(labels_failure);
    }
    let mut by_name: Vec<NameRow> = names
        .iter()
        .map(|r| NameRow {
            name: text(r, "name"),
            kind: text(r, "type"),
            unit: text(r, "unit"),
            description: text(r, "description"),
            temporality: int(r, "temporality"),
            services: strings(r, "services"),
            points: int(r, "points"),
            last_seen: time_of(r.get("last_seen")),
            last_hour: None,
            labels: Vec::new(),
        })
        .collect();
    if let (Some((_, by_kind)), Some(kind)) = (rolled, rollup_kind(table)) {
        by_name = merge_names(by_name, by_kind.get(kind).map_or(&[], Vec::as_slice), table);
    }
    // Each name's description from its last label row, as a scan from the end finds it.
    let mut descriptions: HashMap<String, String> = HashMap::new();
    for r in &label_rows {
        descriptions.insert(text(r, "name"), text(r, "description"));
    }
    let description_of = |name: &str| descriptions.get(name).cloned().unwrap_or_default();
    for row in &mut by_name {
        if row.description.is_empty() {
            row.description = description_of(&row.name);
        }
    }
    // A name the labels read found and the names read did not (a limit, or another window) still lists.
    let named: BTreeSet<String> = by_name.iter().map(|r| r.name.clone()).collect();
    for r in &label_rows {
        let name = text(r, "name");
        if !named.contains(&name) && truthy(r, "type") {
            by_name.push(NameRow {
                name,
                kind: text(r, "type"),
                description: text(r, "description"),
                ..NameRow::default()
            });
        }
    }
    let mut label_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &label_rows {
        let mut attributes: Vec<String> = strings(r, "labels")
            .into_iter()
            .filter(|key| !is_hidden(key) && !scope.hides(key))
            .map(|key| attribute_name(Signal::Metrics, &key))
            .collect();
        attributes.sort();
        let mut resource: BTreeSet<String> = strings(r, "resource").into_iter().collect();
        if truthy(r, "environment") {
            resource.extend(ENVIRONMENT_KEYS.iter().map(|k| k.to_string()));
        }
        resource.retain(|key| !scope.hides(key));
        attributes.extend(resource.into_iter().map(|k| format!("resource.{k}")));
        label_map.insert(text(r, "name"), attributes);
    }
    for row in &mut by_name {
        row.labels = label_map.get(&row.name).cloned().unwrap_or_default();
    }
    Ok(by_name)
}

/// `_last_seen`: a row's newest point, raw (`point`) or the end of its newest rolled-up hour
/// (`hour`). An empty `max()` reads the epoch, which is no point.
fn last_seen(row: &NameRow) -> Option<(DateTime<Utc>, Precision)> {
    let after_epoch = |at: &DateTime<Utc>| at.year() > 1970;
    if let Some(at) = row.last_seen.filter(after_epoch) {
        return Some((at, Precision::Point));
    }
    row.last_hour
        .filter(after_epoch)
        .map(|hour| (hour + Duration::hours(1), Precision::Hour))
}

/// `_metric_snapshot`: the metrics listing, or with `metric` one metric's own listing (a detail the
/// listing missed).
pub(super) async fn metric_snapshot(
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    lookback: Lookback,
    service: Option<&str>,
    metric: Option<&str>,
) -> Result<SignalSnapshot, CatalogError> {
    let mut where_ = "TimeUnix >= now() - toIntervalSecond({lookback:UInt32})".to_string();
    if service.is_some() {
        where_.push_str(" AND ServiceName = {service:String}");
    }
    let mut params = Params::new();
    params.int("lookback", lookback.seconds());
    params.int("sample", SAMPLE_ROWS);
    if let Some(service) = service {
        params.text("service", service);
    }
    if let Some(metric) = metric {
        where_.push_str(" AND MetricName = {metric:String}");
        params.text("metric", metric);
    }
    let mut failures = Vec::new();
    let rolled = rolled_up_names(
        reader,
        scope,
        &params,
        service.is_some(),
        metric.is_some(),
        &mut failures,
    )
    .await?;
    let shared = std::sync::Mutex::new(failures);
    let read = |table| {
        table_rows(
            reader,
            scope,
            table,
            &where_,
            &params,
            rolled.as_ref(),
            &shared,
        )
    };
    let (gauge, sum, histogram, exponential) = tokio::try_join!(
        read(METRIC_TABLES[0].0),
        read(METRIC_TABLES[1].0),
        read(METRIC_TABLES[2].0),
        read(METRIC_TABLES[3].0),
    )?;
    let failures = shared.into_inner().unwrap_or_else(|e| e.into_inner());
    let per_table: [(&str, Vec<NameRow>); 4] = [
        (METRIC_TABLES[0].0, gauge),
        (METRIC_TABLES[1].0, sum),
        (METRIC_TABLES[2].0, histogram),
        (METRIC_TABLES[3].0, exponential),
    ];
    // `_histogram_totals`: both histogram tables' points by name, and the names the exponential one has.
    let mut histogram_points: BTreeMap<String, i64> = BTreeMap::new();
    let mut exponential_names: BTreeSet<String> = BTreeSet::new();
    let mut histogram_services: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut histogram_labels: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (table, rows) in &per_table {
        if !HISTOGRAM_TABLES.contains(table) {
            continue;
        }
        for row in rows {
            *histogram_points.entry(row.name.clone()).or_default() += row.points;
            if *table == EXPONENTIAL_TABLE {
                exponential_names.insert(row.name.clone());
            }
            histogram_services
                .entry(row.name.clone())
                .or_default()
                .extend(row.services.iter().cloned());
            histogram_labels
                .entry(row.name.clone())
                .or_default()
                .extend(row.labels.iter().cloned());
        }
    }
    let mut newest: BTreeMap<String, (DateTime<Utc>, Precision)> = BTreeMap::new();
    for row in per_table.iter().flat_map(|(_, rows)| rows) {
        if let Some(seen) = last_seen(row) {
            let replace = match newest.get(&row.name) {
                None => true,
                Some(kept) => {
                    (seen.0, seen.1 == Precision::Point) > (kept.0, kept.1 == Precision::Point)
                }
            };
            if replace {
                newest.insert(row.name.clone(), seen);
            }
        }
    }
    let mut metrics: Vec<CatalogMetric> = Vec::new();
    // Where each name's metric sits in `metrics`.
    let mut placed: HashMap<String, usize> = HashMap::new();
    let mut services: BTreeMap<String, i64> = BTreeMap::new();
    for (table, rows) in &per_table {
        for r in rows {
            for service in &r.services {
                *services.entry(service.clone()).or_default() += r.points;
            }
            let histogram = HISTOGRAM_TABLES.contains(table);
            // The name's histogram is its exponential row when that table has it, with both tables' points.
            if histogram && (*table == EXPONENTIAL_TABLE) != exponential_names.contains(&r.name) {
                continue;
            }
            let points = if histogram {
                histogram_points.get(&r.name).copied().unwrap_or(0)
            } else {
                r.points
            };
            let current = placed.get(&r.name).copied();
            // The type with the most points wins; ties go to the table read first.
            if current.is_some_and(|i| points <= metrics[i].points) {
                continue;
            }
            let labels = if histogram {
                let mut labels: Vec<String> = histogram_labels
                    .get(&r.name)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default();
                labels.sort_by(|a, b| {
                    (a.starts_with("resource."), a).cmp(&(b.starts_with("resource."), b))
                });
                labels
            } else {
                r.labels.clone()
            };
            let mut metric_services: Vec<String> = if histogram {
                histogram_services
                    .get(&r.name)
                    .map(|set| set.iter().cloned().collect())
                    .unwrap_or_default()
            } else {
                r.services.clone()
            };
            metric_services.sort();
            let metric = CatalogMetric {
                name: r.name.clone(),
                kind: r.kind.clone(),
                unit: r.unit.clone(),
                temporality: if r.kind == "gauge" {
                    None
                } else {
                    match r.temporality {
                        1 => Some("delta"),
                        2 => Some("cumulative"),
                        _ => None,
                    }
                },
                description: r.description.clone(),
                services: metric_services,
                labels,
                points,
                exponential: *table == EXPONENTIAL_TABLE,
                last_seen: newest.get(&r.name).copied(),
            };
            match current {
                Some(i) => metrics[i] = metric,
                None => {
                    placed.insert(metric.name.clone(), metrics.len());
                    metrics.push(metric);
                }
            }
        }
    }
    metrics.sort_by(|a, b| b.points.cmp(&a.points).then_with(|| a.name.cmp(&b.name)));
    let mut service_list: Vec<(String, i64)> = services.into_iter().collect();
    service_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(SignalSnapshot {
        signal: Signal::Metrics,
        lookback,
        service: service.map(str::to_string),
        sampled_rows: metrics.iter().map(|m| m.points).sum(),
        services: service_list,
        standard: Vec::new(),
        fields: Vec::new(),
        metrics,
        keys_capped: false,
        failures,
    })
}

/// `_names_partial`: a names read failed in some table, so its points, and its types, are incomplete.
fn names_partial(snap: &SignalSnapshot) -> bool {
    snap.failures.iter().any(|f| f.part.ends_with(".names"))
}

/// A metric's listing entry and the listing it came from.
pub(super) struct Found {
    pub metric: Option<CatalogMetric>,
    pub snap: Arc<SignalSnapshot>,
    /// The error a detail answers with when no read confirms the metric or its type.
    pub refusal: Option<Map<String, Value>>,
}

/// `_find_metric`: the metric in the listing, or in its own listing when the listing misses it or
/// its names read was partial.
pub(super) async fn find_metric(
    reader: &dyn TelemetryReader,
    catalog: &ConditionCatalog,
    scope: &ReadScope,
    metric: &str,
    lookback: Lookback,
    service: Option<&str>,
) -> Result<Found, CatalogError> {
    let listing = super::snapshot(
        reader,
        catalog,
        scope,
        super::Typed::default(),
        Signal::Metrics,
        lookback,
        service,
    )
    .await?;
    let mut snap = listing.clone();
    let mut found = listing.metrics.iter().find(|m| m.name == metric).cloned();
    let mut own = false;
    if found.is_none() || names_partial(&listing) {
        // Read that name alone before trusting the listing.
        let key = metric_key(metric, lookback, service);
        snap = match catalog.cached::<Arc<SignalSnapshot>>(&key) {
            Some(snap) => snap,
            None => {
                let snap = Arc::new(
                    metric_snapshot(reader, scope, lookback, service, Some(metric)).await?,
                );
                super::store_snapshot(catalog, key, &snap);
                snap
            }
        };
        own = true;
        if let Some(own_found) = snap.metrics.iter().find(|m| m.name == metric) {
            found = Some(own_found.clone());
        }
    }
    if found.is_none() || (own && names_partial(&snap)) {
        let names: Vec<String> = listing.metrics.iter().map(|m| m.name.clone()).collect();
        let close = did_you_mean(metric, &names);
        let confirm = if found.is_some() {
            "the type of metric"
        } else {
            "metric"
        };
        let error = if snap.failures.is_empty() {
            format!(
                "no metric named {} in the last {}",
                str_repr(metric),
                lookback.as_str()
            )
        } else {
            format!(
                "could not confirm {confirm} {} in the last {}",
                str_repr(metric),
                lookback.as_str()
            )
        };
        let mut out = Map::new();
        out.insert("error".into(), json!(error));
        if !close.is_empty() && found.is_none() {
            out.insert("did_you_mean".into(), json!(close));
        }
        let failures = snap.failures.clone();
        return Ok(Found {
            metric: found,
            snap,
            refusal: Some(with_discovery_notice(out, &failures)),
        });
    }
    Ok(Found {
        metric: found,
        snap,
        refusal: None,
    })
}

/// `_metric_detail`: one metric's labels with their values, its series, and a histogram's bucket
/// bounds or an exponential histogram's scales.
pub(super) async fn metric_detail(
    reader: &dyn TelemetryReader,
    catalog: &ConditionCatalog,
    scope: &ReadScope,
    metric: &str,
    lookback: Lookback,
    service: Option<&str>,
) -> Result<Map<String, Value>, CatalogError> {
    let found = find_metric(reader, catalog, scope, metric, lookback, service).await?;
    let (Some(entry), None) = (found.metric, found.refusal.clone()) else {
        return Ok(found.refusal.unwrap_or_default());
    };
    let table = table_for(&entry);
    let mut where_ =
        "MetricName = {metric:String} AND TimeUnix >= now() - toIntervalSecond({lookback:UInt32})"
            .to_string();
    if service.is_some() {
        where_.push_str(" AND ServiceName = {service:String}");
    }
    let mut params = Params::new();
    params.text("metric", metric);
    params.int("lookback", lookback.seconds());
    params.int("sample", SAMPLE_ROWS);
    if let Some(service) = service {
        params.text("service", service);
    }
    let labels_sql = |column: &str| {
        format!(
            "SELECT k, topK({DETAIL_VALUES})({}) AS top, uniq(v) AS distinct FROM (SELECT {column} AS m FROM {table} \
             WHERE {where_} LIMIT {{sample:UInt32}}) ARRAY JOIN mapKeys(m) AS k, mapValues(m) AS v GROUP BY k ORDER BY k",
            cut_sql("v")
        )
    };
    // The stored map: reading the environment's keys as one field must not change what a series is.
    let series_sql = format!(
        "SELECT uniq(ServiceName, Attributes, ResourceAttributes, ScopeName, ScopeVersion) AS series \
         FROM (SELECT ServiceName, Attributes, ResourceAttributes, ScopeName, ScopeVersion \
         FROM {table} WHERE {where_} LIMIT {{sample:UInt32}})"
    );
    let histogram = entry.kind == "histogram";
    let buckets_sql = if histogram && entry.exponential {
        // An exponential histogram has no bucket edges to show, only its scales.
        Some((
            format!(
                "SELECT Scale AS scale, count() AS points FROM (SELECT Scale FROM {table} WHERE {where_} \
                 LIMIT {{sample:UInt32}}) GROUP BY scale ORDER BY points DESC, scale DESC LIMIT 3"
            ),
            "histogram_scales",
        ))
    } else if histogram {
        Some((
            format!(
                "SELECT ExplicitBounds AS bounds, count() AS points FROM (SELECT ExplicitBounds FROM {table} WHERE {where_} \
                 LIMIT {{sample:UInt32}}) GROUP BY bounds ORDER BY points DESC LIMIT 3"
            ),
            "histogram_bounds",
        ))
    } else {
        None
    };
    let buckets = async {
        match buckets_sql {
            Some((sql, part)) => Discovery::new(sql, &params, "metrics", part)
                .read(reader, scope)
                .await
                .map(Some),
            None => Ok(None),
        }
    };
    let ((attribute_rows, f1), (series_rows, f2), (resource_rows, f3), buckets) = tokio::try_join!(
        Discovery::new(labels_sql("Attributes"), &params, "metrics", "labels").read(reader, scope),
        Discovery::new(series_sql, &params, "metrics", "series").read(reader, scope),
        Discovery::new(
            labels_sql(&resource_map_sql()),
            &params,
            "metrics",
            "resources"
        )
        .read(reader, scope),
        buckets,
    )?;
    let mut failures = found.snap.failures.clone();
    failures.extend([f1, f2, f3].into_iter().flatten());
    let label = |name: String, row: &Row| {
        json!({
            "name": name,
            "distinct_values": int(row, "distinct"),
            "values": strings(row, "top"),
        })
    };
    let mut labels: Vec<Value> = attribute_rows
        .iter()
        .filter(|r| !scope.hides(&text(r, "k")))
        .map(|r| label(attribute_name(Signal::Metrics, &text(r, "k")), r))
        .collect();
    labels.extend(
        resource_rows
            .iter()
            .filter(|r| !scope.hides(&text(r, "k")))
            .map(|r| label(format!("resource.{}", text(r, "k")), r)),
    );
    let mut out = Map::new();
    out.insert("signal".into(), json!("metrics"));
    out.insert("metric".into(), metric_json(&entry));
    out.insert("lookback".into(), json!(lookback.as_str()));
    out.insert(
        "series".into(),
        json!(series_rows.first().map_or(0, |r| int(r, "series"))),
    );
    out.insert("labels".into(), Value::Array(labels));
    if let Some((rows, failure)) = buckets {
        failures.extend(failure);
        if entry.exponential {
            out.insert("buckets".into(), json!("exponential"));
            out.insert(
                "scales".into(),
                json!(rows.iter().map(|r| int(r, "scale")).collect::<Vec<_>>()),
            );
        } else {
            let bounds: Vec<Value> = rows
                .iter()
                .map(|r| {
                    Value::Array(
                        items(r, "bounds")
                            .iter()
                            .map(|b| b.py_float().map_or(Value::Null, float))
                            .collect(),
                    )
                })
                .collect();
            out.insert("bucket_bounds".into(), Value::Array(bounds));
        }
    }
    Ok(with_discovery_notice(out, &failures))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(columns: Vec<(&str, RowValue)>) -> Row {
        Row::new(
            columns
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    #[test]
    fn rolled_up_names_add_their_points_and_services_to_the_raw_ones() {
        let raw = vec![NameRow {
            name: "queue.depth".into(),
            kind: "gauge".into(),
            services: vec!["a".into()],
            points: 3,
            ..NameRow::default()
        }];
        let rolled = vec![
            row(vec![
                ("name", RowValue::Str("queue.depth".into())),
                ("unit", RowValue::Str("1".into())),
                (
                    "services",
                    RowValue::Array(vec![RowValue::Str("b".into()), RowValue::Str("a".into())]),
                ),
                ("points", RowValue::Int(7)),
            ]),
            row(vec![
                ("name", RowValue::Str("requests".into())),
                ("mono", RowValue::Int(1)),
                ("points", RowValue::Int(2)),
            ]),
        ];
        let merged = merge_names(raw, &rolled, "metrics_sum");
        assert_eq!(merged[0].points, 10);
        assert_eq!(merged[0].services, ["a", "b"]);
        assert_eq!(merged[0].unit, "1");
        assert_eq!(merged[1].kind, "counter");
    }

    #[test]
    fn an_empty_max_is_no_point() {
        let epoch = DateTime::from_timestamp(0, 0);
        let row = NameRow {
            last_seen: epoch,
            last_hour: DateTime::from_timestamp(1_796_256_000, 0),
            ..NameRow::default()
        };
        let (at, precision) = last_seen(&row).unwrap();
        assert_eq!(precision, Precision::Hour);
        assert_eq!(at.to_rfc3339(), "2026-12-03T01:00:00+00:00");
    }
}
