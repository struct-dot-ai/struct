//! Rollup routing: the rollup catalog (`rollup_catalog`), the planner (`planner`) and the
//! rollup compile backend (`rollup_sql`).
//!
//! A rollup can serve a traces or logs query only when it answers it exactly as raw rows would:
//! every filter field and group key is one of its dimensions (matched by expression), the
//! aggregations merge exactly (`count()`, `rate()`, `sum`/`avg`/`min`/`max` of `duration`), and
//! the window holds whole buckets the rollup has computed. The coarsest eligible rollup serves the
//! whole buckets, finer ones the partial buckets at the edges, raw rows the rest.
//!
//! **The catalog is the caller's to read.** Python's catalog read reads three small views per scope
//! ([`catalog_reads_in`]) and builds the scope's catalog from them ([`catalog_from_rows`], ported
//! here); the caller runs the reads, applies Python's cache and failure rules (see the crate README)
//! and passes the catalog with the planner's clock in `EvaluateOptions::rollups`.
//!
//! The first two rules, applied to one field name or one aggregation alone ([`rollup_fields`],
//! [`rollup_aggregations`]), with what else still reads raw rows ([`ROLLUP_EXCEPTIONS`],
//! [`ROLLUP_TIME_GAPS`]), say which fields a describe answer marks `rollup: true` and what its note
//! says. Passing them makes a query eligible, never certain.

use std::collections::BTreeSet;

use crate::compile::backend::{CompileRequest, Segment, MEASURE_COLUMNS};
use crate::compile::spans::Span;
use crate::compile::sql::{filter_sql, group_exprs, span_where, FilterEnv, Params};
use crate::contract::{Query, Signal};
use crate::derived::used_names;
use crate::errors::{ConditionError, Fail};
use crate::fields::{resolve, Field, FieldKind, ENVIRONMENT_SQL, HTTP_STATUS_CODE_SQL};
use crate::interfaces::QueryPlan;
use crate::parse::{having_aggregations, percentile_level, Agg, FilterNode, Operands};
use crate::parser::{call, Parser};
use crate::pyfmt::str_repr;
use crate::scope::{ReadScope, Words};
use crate::time::Timestamp;
use crate::value::{Row, RowValue, SettingValue};

/// `planner.RAW`.
pub const RAW: &str = "raw";
/// `planner.ROUTING_OFF` in `words`: the reason without a catalog.
pub fn routing_off(words: &Words) -> String {
    format!("rollup routing is off for this {}", words.place)
}
/// `planner.CANT_SERVE`.
pub const CANT_SERVE: &str = "can't serve it";
/// `rollup_catalog`'s catalog TTL: how long one scope's catalog read is reused.
pub const CATALOG_TTL_SECONDS: f64 = 60.0;
/// `clickhouse_client.CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS`, which the catalog reads carry.
pub const CATALOG_READ_MAX_EXECUTION_TIME: i64 = 30;
const SECOND_US: i64 = 1_000_000;

/// Rollup routing for one check (`evaluate_condition`'s `catalog` and `planner`): the scope's
/// catalog as Python's catalog read returns it (empty when its read failed: every query then reads
/// raw rows), and the time the planner's clock reads (`rollup_sql._utcnow`, the wall clock in
/// production), which decides retention.
#[derive(Clone, Debug, PartialEq)]
pub struct Routing {
    pub catalog: Vec<RollupSpec>,
    pub now: Timestamp,
}

/// `rollup_catalog.Measure`: what a rollup row stores, and how to merge it across rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Measure {
    pub name: String,
    pub column: String,
    pub read_sql: String,
    pub unit: String,
    pub exact: bool,
}

/// `rollup_catalog.RollupSpec`: one rollup, as one owner can use it.
#[derive(Clone, Debug, PartialEq)]
pub struct RollupSpec {
    /// `R1`, `R2`, `R3` or `R3m`: the plan's source.
    pub name: String,
    pub signal: Signal,
    pub grain_seconds: i64,
    /// Condition-language fields.
    pub dimensions: Vec<String>,
    pub measures: Vec<Measure>,
    pub retention_days: i64,
    /// dimension -> when the rollup started holding it; absent: since its creation.
    pub dimension_added_at: Vec<(String, Timestamp)>,
    pub view: String,
    pub time_column: String,
    /// dimension -> column
    pub columns: Vec<(String, String)>,
    /// dimension -> the raw expression its column holds
    pub raw_sql: Vec<(String, String)>,
    /// Dimensions the cardinality cap can collapse.
    pub capped: BTreeSet<String>,
    pub family: Option<String>,
    pub built_from: String,
    /// The refreshable view whose `covered_until` bounds this rollup.
    pub refresh: Option<String>,
    /// Every bucket before it has been computed; None on the static definitions.
    pub covered_until: Option<Timestamp>,
    /// Every aggregate needs the current source semantics from here on.
    pub available_from: Option<Timestamp>,
}

fn lookup<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

impl RollupSpec {
    pub fn measure(&self, name: &str) -> Option<&Measure> {
        self.measures.iter().find(|m| m.name == name)
    }

    /// `RollupSpec.dimension_for`: the dimension whose column holds the raw expression `sql`
    /// (exactly, or as `toString(<raw>)`).
    pub fn dimension_for(&self, sql: &str) -> Option<&str> {
        self.dimensions.iter().map(String::as_str).find(|dim| {
            lookup(&self.raw_sql, dim)
                .is_some_and(|raw| sql == raw || sql == format!("toString({raw})"))
        })
    }

    /// The spec for one owner, as Python's `RollupSpec` derives it: without the dimensions the
    /// owner's cap records hold.
    pub fn for_owner(&self, overflowed: &BTreeSet<(String, String)>) -> RollupSpec {
        let lost: BTreeSet<&str> = overflowed
            .iter()
            .filter(|(family, _)| Some(family) == self.family.as_ref())
            .map(|(_, dim)| dim.as_str())
            .filter(|dim| self.capped.contains(*dim))
            .collect();
        if lost.is_empty() {
            return self.clone();
        }
        RollupSpec {
            dimensions: self
                .dimensions
                .iter()
                .filter(|d| !lost.contains(d.as_str()))
                .cloned()
                .collect(),
            ..self.clone()
        }
    }
}

// --------------------------------------------------------------------------- the definitions

struct Dimension {
    field: &'static str,
    raw_sql: String,
    column: &'static str,
    capped: bool,
}

fn dim(field: &'static str, raw_sql: &str, column: &'static str, capped: bool) -> Dimension {
    Dimension {
        field,
        raw_sql: raw_sql.to_string(),
        column,
        capped,
    }
}

fn span_attribute(name: &'static str, column: &'static str) -> Dimension {
    dim(name, &format!("SpanAttributes['{name}']"), column, true)
}

fn measure(name: &str, column: &str, read_sql: &str, unit: &str, exact: bool) -> Measure {
    Measure {
        name: name.into(),
        column: column.into(),
        read_sql: read_sql.into(),
        unit: unit.into(),
        exact,
    }
}

#[allow(clippy::too_many_arguments)]
fn spec(
    dimensions: Vec<Dimension>,
    name: &str,
    signal: Signal,
    grain_seconds: i64,
    measures: Vec<Measure>,
    retention_days: i64,
    view: &str,
    time_column: &str,
    family: Option<&str>,
    refresh: &str,
) -> RollupSpec {
    RollupSpec {
        name: name.into(),
        signal,
        grain_seconds,
        dimensions: dimensions.iter().map(|d| d.field.to_string()).collect(),
        measures,
        retention_days,
        dimension_added_at: Vec::new(),
        view: view.into(),
        time_column: time_column.into(),
        columns: dimensions
            .iter()
            .map(|d| (d.field.to_string(), d.column.to_string()))
            .collect(),
        raw_sql: dimensions
            .iter()
            .map(|d| (d.field.to_string(), d.raw_sql.clone()))
            .collect(),
        capped: dimensions
            .iter()
            .filter(|d| d.capped)
            .map(|d| d.field.to_string())
            .collect(),
        family: family.map(str::to_string),
        built_from: "raw".into(),
        refresh: Some(refresh.into()),
        covered_until: None,
        available_from: None,
    }
}

/// `rollup_catalog.ROLLUPS`: R1, R3 (spans), R2, R3 (logs) and R3m, before an owner's records.
pub fn rollups() -> Vec<RollupSpec> {
    let span_dimensions = || {
        vec![
            dim("service.name", "ServiceName", "ServiceName", true),
            dim("span.name", "SpanName", "SpanName", true),
            dim("kind", "SpanKind", "SpanKind", false),
            dim("status", "StatusCode", "StatusCode", false),
            span_attribute("http.route", "HttpRoute"),
            dim(
                "http.response.status_code",
                HTTP_STATUS_CODE_SQL,
                "HttpStatusCodeAny",
                true,
            ),
            span_attribute("http.request.method", "HttpMethod"),
            dim(
                "resource.deployment.environment",
                ENVIRONMENT_SQL,
                "DeploymentEnvironmentAny",
                true,
            ),
            span_attribute("gen_ai.provider.name", "GenAiProvider"),
            span_attribute("gen_ai.request.model", "GenAiModel"),
            span_attribute("gen_ai.operation.name", "GenAiOperation"),
            span_attribute("gen_ai.tool.name", "GenAiTool"),
        ]
    };
    let span_measures = || {
        vec![
            measure("count", "Calls", "countMerge(Calls)", "1", true),
            measure("errors", "Errors", "countMerge(Errors)", "1", true),
            measure(
                "duration_sum",
                "DurationSumNs",
                "sumMerge(DurationSumNs) / 1e6",
                "ms",
                true,
            ),
            measure(
                "duration_min",
                "DurationMinNs",
                "minMerge(DurationMinNs) / 1e6",
                "ms",
                true,
            ),
            measure(
                "duration_max",
                "DurationMaxNs",
                "maxMerge(DurationMaxNs) / 1e6",
                "ms",
                true,
            ),
            measure(
                "duration_le",
                "DurationLeCounts",
                "sumForEachMerge(DurationLeCounts)",
                "1",
                false,
            ),
        ]
    };
    let log_dimensions = || {
        vec![
            dim("service.name", "ServiceName", "ServiceName", true),
            dim("severity_text", "SeverityText", "SeverityText", true),
            dim("severity_number", "SeverityNumber", "SeverityNumber", false),
            dim("scope.name", "ScopeName", "ScopeName", true),
            dim("log.event_name", "EventName", "EventName", true),
        ]
    };
    let log_measures = || vec![measure("count", "Logs", "countMerge(Logs)", "1", true)];
    let r1 = spec(
        span_dimensions(),
        "R1",
        Signal::Traces,
        60,
        span_measures(),
        30,
        "span_metrics_1m",
        "Minute",
        Some("span_metrics"),
        "span_metrics_1m_refresh",
    );
    let r3_spans = RollupSpec {
        name: "R3".into(),
        grain_seconds: 3600,
        retention_days: 365,
        view: "span_metrics_1h".into(),
        time_column: "Hour".into(),
        built_from: "R1".into(),
        refresh: Some("span_metrics_1h_refresh".into()),
        ..r1.clone()
    };
    let r2 = spec(
        log_dimensions(),
        "R2",
        Signal::Logs,
        60,
        log_measures(),
        30,
        "log_counts_1m",
        "Minute",
        Some("log_counts"),
        "log_counts_1m_refresh",
    );
    let r3_logs = RollupSpec {
        name: "R3".into(),
        grain_seconds: 3600,
        retention_days: 365,
        view: "log_counts_1h".into(),
        time_column: "Hour".into(),
        built_from: "R2".into(),
        refresh: Some("log_counts_1h_refresh".into()),
        ..r2.clone()
    };
    let r3m = spec(
        vec![dim("service.name", "ServiceName", "ServiceName", false)],
        "R3m",
        Signal::Metrics,
        3600,
        vec![
            measure("samples", "Samples", "sum(Samples)", "1", true),
            measure(
                "latest",
                "LastValue",
                "argMax(LastValue, LastTime)",
                "1",
                true,
            ),
            measure(
                "first",
                "FirstValue",
                "argMin(FirstValue, FirstTime)",
                "1",
                true,
            ),
            measure("min", "MinValue", "min(MinValue)", "1", true),
            measure("max", "MaxValue", "max(MaxValue)", "1", true),
            measure("sum", "SumValue", "sum(SumValue)", "1", true),
            measure("increase", "Increase", "sum(Increase)", "1", true),
            measure(
                "histogram_buckets",
                "BucketIncrease",
                "sumForEach(BucketIncrease)",
                "1",
                true,
            ),
            measure(
                "histogram_count",
                "CountIncrease",
                "sum(CountIncrease)",
                "1",
                true,
            ),
            measure(
                "histogram_sum",
                "SumIncrease",
                "sum(SumIncrease)",
                "1",
                true,
            ),
        ],
        365,
        "metric_series_1h",
        "Hour",
        None,
        "metric_series_1h_refresh",
    );
    vec![r1, r3_spans, r2, r3_logs, r3m]
}

// --------------------------------------------------------------------------- the catalog

/// `rollup_catalog.RECORDED_CHANGES`: the dimension and source changes each environment records.
const RECORDED_CHANGES: [(&str, &str); 4] = [
    ("span_metrics", "http.response.status_code"),
    ("span_metrics", "resource.deployment.environment"),
    ("log_counts", "log.event_name"),
    ("span_metrics", "struct.capture.completion"),
];

/// The three reads of Python's catalog read, in order, each with its settings: the owner's overflow
/// records, every refresh's `covered_until`, and the dimension changes, in `scope`: its database's
/// tables, with its share's setting.
pub fn catalog_reads_in(scope: &ReadScope) -> Vec<(String, Vec<(String, SettingValue)>)> {
    let mut settings = scope.settings();
    settings.push((
        "max_execution_time".to_string(),
        SettingValue::Int(CATALOG_READ_MAX_EXECUTION_TIME),
    ));
    [
        format!(
            "SELECT RollupFamily, Dimension FROM {}",
            scope.table("rollup_overflow")
        ),
        format!(
            "SELECT view, covered_until FROM {} WHERE covered_until IS NOT NULL",
            scope.table("rollup_refreshes")
        ),
        format!(
            "SELECT RollupFamily, Dimension, Since FROM {}",
            scope.table("rollup_dimension_changes")
        ),
    ]
    .into_iter()
    .map(|sql| (sql, settings.clone()))
    .collect()
}

fn text_of(row: &Row, column: &str) -> Result<String, ConditionError> {
    row.get(column)
        .ok_or_else(|| {
            ConditionError::new(
                format!("a catalog row has no {column}"),
                "read the catalog again",
            )
        })?
        .py_str()
        .map_err(|e| ConditionError::new(e.0, "read the catalog again"))
}

fn time_of(row: &Row, column: &str) -> Result<Timestamp, ConditionError> {
    row.get(column)
        .and_then(crate::compile::decode::as_datetime)
        .or_else(|| match row.get(column) {
            Some(RowValue::Str(s)) => Timestamp::parse_iso(s),
            _ => None,
        })
        .ok_or_else(|| {
            ConditionError::new(
                format!("a catalog row's {column} isn't a time"),
                "read the catalog again",
            )
        })
}

/// Python's catalog read after its three reads succeeded: [`rollups`] without the dimensions the
/// owner's cap records, each with its refresh's `covered_until` (a rollup whose refresh has none is
/// left out), traces rollups' `available_from` and every recorded dimension change's start. A
/// failed read is the caller's: Python's catalog is then empty (no rollups).
pub fn catalog_from_rows(
    overflow: &[Row],
    refreshes: &[Row],
    changes: &[Row],
) -> Result<Vec<RollupSpec>, ConditionError> {
    let mut records: BTreeSet<(String, String)> = BTreeSet::new();
    for row in overflow {
        records.insert((text_of(row, "RollupFamily")?, text_of(row, "Dimension")?));
    }
    let mut covered: Vec<(String, Timestamp)> = Vec::new();
    for row in refreshes {
        let view = text_of(row, "view")?;
        let at = time_of(row, "covered_until")?;
        match covered.iter_mut().find(|(v, _)| *v == view) {
            Some(slot) => slot.1 = at,
            None => covered.push((view, at)),
        }
    }
    let unrecorded = Timestamp::from_unix_micros(253_402_300_799_999_999)
        .ok_or_else(|| ConditionError::new("datetime.max isn't a time", "report this"))?;
    let mut starts: Vec<((String, String), Timestamp)> = RECORDED_CHANGES
        .iter()
        .map(|(f, d)| ((f.to_string(), d.to_string()), unrecorded))
        .collect();
    for row in changes {
        let key = (text_of(row, "RollupFamily")?, text_of(row, "Dimension")?);
        let at = time_of(row, "Since")?;
        match starts.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = at,
            None => starts.push((key, at)),
        }
    }
    let completion = starts
        .iter()
        .find(|((f, d), _)| f == "span_metrics" && d == "struct.capture.completion")
        .map(|(_, at)| *at);
    let mut out = Vec::new();
    for spec in rollups() {
        let Some(refresh) = &spec.refresh else {
            continue;
        };
        let Some((_, covered_until)) = covered.iter().find(|(v, _)| v == refresh) else {
            continue;
        };
        let mut owned = spec.for_owner(&records);
        owned.covered_until = Some(*covered_until);
        owned.available_from = if spec.signal == Signal::Traces {
            completion
        } else {
            None
        };
        for ((family, dimension), at) in &starts {
            if Some(family) == spec.family.as_ref() && lookup(&spec.raw_sql, dimension).is_some() {
                match owned
                    .dimension_added_at
                    .iter_mut()
                    .find(|(d, _)| d == dimension)
                {
                    Some(slot) => slot.1 = *at,
                    None => owned.dimension_added_at.push((dimension.clone(), *at)),
                }
            }
        }
        out.push(owned);
    }
    Ok(out)
}

// --------------------------------------------------------------------------- planning

/// `planner.Route`: the plan for one query, with the segments that cover its span.
#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub query: String,
    pub source: String,
    pub reason: Option<String>,
    pub span: Span,
    pub segments: Vec<Segment>,
    pub rollups: Vec<String>,
}

impl Route {
    pub fn plan(&self) -> QueryPlan {
        QueryPlan {
            query: self.query.clone(),
            source: self.source.clone(),
            estimated_rows: None,
            reason: self.reason.clone(),
        }
    }
}

fn raw(query: &Query, span: Span, reason: impl Into<String>) -> Route {
    Route {
        query: query.name.clone(),
        source: RAW.into(),
        reason: Some(reason.into()),
        span,
        segments: vec![Segment {
            source: RAW.into(),
            span,
        }],
        rollups: Vec::new(),
    }
}

/// `planner._duration_text`.
fn duration_text(seconds: i64) -> String {
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if seconds % size == 0 {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

fn canonical(signal: Signal, name: &str) -> Option<Field> {
    resolve(signal, name).ok()
}

/// `planner._raw_expressions`: each dimension's raw expression -> its name.
fn raw_expressions(spec: &RollupSpec, dims: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut put = |k: String, v: &str| match out.iter_mut().find(|(key, _)| *key == k) {
        Some(slot) => slot.1 = v.to_string(),
        None => out.push((k, v.to_string())),
    };
    for dim in dims {
        if let Some(raw) = lookup(&spec.raw_sql, dim) {
            put(raw.to_string(), dim);
            put(format!("toString({raw})"), dim);
            continue;
        }
        if let Some(f) = canonical(spec.signal, dim) {
            put(f.sql, dim);
        }
    }
    out
}

fn missing_dimension(
    spec: &RollupSpec,
    label: &str,
    key: &str,
    f: Option<&Field>,
    words: &Words,
) -> String {
    if let Some(f) = f {
        let dims: Vec<String> = spec.raw_sql.iter().map(|(d, _)| d.clone()).collect();
        let known = raw_expressions(spec, &dims);
        if let Some(dim) = lookup(&known, &f.sql) {
            if spec.capped.contains(dim) {
                return format!(
                    "{label} {} is over its cardinality cap for this {} (its values are collapsed)",
                    str_repr(key),
                    words.place
                );
            }
        }
    }
    format!("{label} {} isn't one of its dimensions", str_repr(key))
}

fn filter_leaves<'a>(node: &'a FilterNode, out: &mut Vec<&'a FilterNode>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                filter_leaves(item, out);
            }
        }
        FilterNode::Not(item) => filter_leaves(item, out),
        leaf => out.push(leaf),
    }
}

/// `planner._EXACT_MEASURES`.
fn exact_measures(func: &str, arg: Option<&str>) -> Option<&'static [&'static str]> {
    Some(match (func, arg) {
        ("count", None) | ("rate", None) => &["count"],
        ("sum", Some("duration")) | ("avg", Some("duration")) => &["duration_sum", "count"],
        ("min", Some("duration")) => &["duration_min", "count"],
        ("max", Some("duration")) => &["duration_max", "count"],
        _ => return None,
    })
}

/// `planner._aggregation_reason`: why the rollup can't compute `func(arg)` exactly.
fn aggregation_reason(agg: &Agg, signal: Signal, measures: &BTreeSet<String>) -> Option<String> {
    let arg = agg.arg.as_deref();
    let args = match &agg.order_by {
        Some(order_by) => format!("{}, {order_by}", arg.unwrap_or("None")),
        None => arg.unwrap_or("").to_string(),
    };
    let text = format!("{}({args})", agg.func);
    if arg == Some("timestamp") {
        return Some(format!(
            "{text} needs each row's time, which rollups don't keep"
        ));
    }
    if percentile_level(&agg.func).is_some() {
        return Some(format!(
            "{text} needs exact percentiles; rollups keep bucketed durations, which aren't exact"
        ));
    }
    if agg.func == "count_distinct" {
        return Some(format!("{text} can't be merged across rollup buckets"));
    }
    if arg.is_some() && !(signal == Signal::Traces && arg == Some("duration")) {
        return Some(format!(
            "{text} reads a field rollups don't aggregate (they keep span duration only)"
        ));
    }
    let Some(needed) = exact_measures(&agg.func, arg) else {
        return Some(format!("{text} isn't an aggregation rollups keep"));
    };
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|m| !measures.contains(*m))
        .collect();
    if !missing.is_empty() {
        return Some(format!(
            "{text} needs the {} measure, which it doesn't keep",
            missing.join(", ")
        ));
    }
    None
}

/// `planner._EXACT_MEASURES`'s keys, in its order: the aggregations [`exact_measures`] answers.
const EXACT_AGGREGATIONS: [(&str, Option<&str>); 6] = [
    ("count", None),
    ("rate", None),
    ("sum", Some("duration")),
    ("avg", Some("duration")),
    ("min", Some("duration")),
    ("max", Some("duration")),
];

/// `planner.ROLLUP_EXCEPTIONS`: per signal, what still sends a query whose fields and aggregation a
/// rollup keeps ([`rollup_fields`], [`rollup_aggregations`]) to raw rows, in the words a describe
/// answer's `rollup_note` uses. They are the refusals an author controls, of [`route_query`] and of
/// the runner's check that a split plan's parts merge exactly (which sends an `IN query(...)` filter
/// to raw rows). Fields, aggregations and these make a query eligible, never certain: its plan says
/// what it read.
pub const ROLLUP_EXCEPTIONS: [(Signal, &[&str]); 2] = [
    (
        Signal::Traces,
        &[
            "EXISTS on an attribute",
            "an IN query(...) filter",
            "perEntity",
            "a having on another aggregation",
            "a time-series step that isn't whole minutes",
        ],
    ),
    (
        Signal::Logs,
        &[
            "full-text search of log bodies",
            "an IN query(...) filter",
            "perEntity",
            "a having on another aggregation",
            "a time-series step that isn't whole minutes",
        ],
    ),
];

/// [`ROLLUP_EXCEPTIONS`] of `signal`; None for metrics, which no query reads from a rollup yet.
pub fn rollup_exceptions(signal: Signal) -> Option<&'static [&'static str]> {
    ROLLUP_EXCEPTIONS
        .iter()
        .find(|(s, _)| *s == signal)
        .map(|(_, exceptions)| *exceptions)
}

/// `planner.ROLLUP_TIME_GAPS`: the time no whole rollup bucket covers ([`split`], [`decompose`]);
/// those parts read raw rows whatever the query.
pub const ROLLUP_TIME_GAPS: &str = "time outside the whole buckets a rollup has computed and still keeps (the latest minute or two, partial minutes at a range's edges, data past its retention)";

/// `planner.rollup_fields`: the `names` a rollup of `signal` in `catalog` keeps, each matched as
/// [`route_query`] matches a filter field or group key: by the expression it resolves to, never by
/// its spelling, so `http.status_code` and `http.response.status_code` are one field and
/// `resource.service.name` is not `service.name`. A catalog built by [`catalog_from_rows`] leaves out
/// a dimension the cardinality cap collapsed, so its names aren't kept there. A describe answer marks
/// these names `rollup: true`.
pub fn rollup_fields<'n>(
    signal: Signal,
    names: impl IntoIterator<Item = &'n str>,
    catalog: &[RollupSpec],
) -> BTreeSet<String> {
    let kept: BTreeSet<String> = catalog
        .iter()
        .filter(|spec| spec.signal == signal)
        .flat_map(|spec| raw_expressions(spec, &spec.dimensions))
        .map(|(sql, _)| sql)
        .collect();
    names
        .into_iter()
        .filter(|name| canonical(signal, name).is_some_and(|f| kept.contains(&f.sql)))
        .map(str::to_string)
        .collect()
}

/// `planner.rollup_aggregations`: the aggregations a rollup of `signal` in `catalog` answers
/// exactly, as a document writes them, in `_EXACT_MEASURES`' order: `count()` and `rate()`, and on
/// traces `sum`, `avg`, `min` and `max` of `duration`, for the measures the signal's rollups keep.
/// Every other one reads raw rows. Each text is parsed as Python parses it; one that doesn't parse
/// is refused with the parser's error, never left out.
pub fn rollup_aggregations(
    signal: Signal,
    catalog: &[RollupSpec],
) -> Result<Vec<String>, crate::ParseError> {
    let measures: BTreeSet<String> = catalog
        .iter()
        .filter(|spec| spec.signal == signal)
        .flat_map(|spec| spec.measures.iter().map(|m| m.name.clone()))
        .collect();
    let mut out = Vec::new();
    for (func, arg) in EXACT_AGGREGATIONS {
        let text = format!("{func}({})", arg.unwrap_or(""));
        let agg = crate::parse::parse_aggregation(&text)?;
        if aggregation_reason(&agg, signal, &measures).is_none() {
            out.push(text);
        }
    }
    Ok(out)
}

/// `planner._Tier`: one eligible rollup and where its usable buckets are.
struct Tier<'c> {
    spec: &'c RollupSpec,
    grain_us: i64,
    available_from_us: i64,
    available_until_us: i64,
}

/// `planner._fit`: whether `spec` can serve `query` (its tier), or why not.
fn fit<'c>(
    query: &Query,
    spec: &'c RollupSpec,
    now: Timestamp,
    step: Option<i64>,
    parser: &dyn Parser,
    words: &Words,
) -> Result<Result<Tier<'c>, String>, Fail> {
    let dims = raw_expressions(spec, &spec.dimensions);
    let mut used: Vec<String> = Vec::new();
    if let Some(text) = query.filter_text() {
        let tree = call::filter(parser, text)?;
        let mut leaves = Vec::new();
        filter_leaves(&tree, &mut leaves);
        for node in leaves {
            if let FilterNode::FullText { text } = node {
                return Ok(Err(format!(
                    "full-text search ({}) reads log bodies, which rollups don't keep",
                    str_repr(text)
                )));
            }
            let Some(key) = node.key() else { continue };
            let f = canonical(query.signal, key);
            let Some(dim) = f.as_ref().and_then(|f| lookup(&dims, &f.sql)) else {
                return Ok(Err(missing_dimension(
                    spec,
                    "filter field",
                    key,
                    f.as_ref(),
                    words,
                )));
            };
            if matches!(node, FilterNode::Exists { .. })
                && f.as_ref().is_some_and(|f| f.kind == FieldKind::Attribute)
            {
                return Ok(Err(format!(
                    "{key} EXISTS can't be told apart from an empty value in a rollup"
                )));
            }
            used.push(dim.to_string());
        }
    }
    for key in &query.group_by {
        let f = canonical(query.signal, key);
        let Some(dim) = f.as_ref().and_then(|f| lookup(&dims, &f.sql)) else {
            return Ok(Err(missing_dimension(
                spec,
                "group key",
                key,
                f.as_ref(),
                words,
            )));
        };
        used.push(dim.to_string());
    }
    let measures: BTreeSet<String> = spec.measures.iter().map(|m| m.name.clone()).collect();
    let agg = call::aggregation(parser, query.aggregation_or("count()"))?;
    if let Some(reason) = aggregation_reason(&agg, query.signal, &measures) {
        return Ok(Err(reason));
    }
    if let Some(text) = query.having_text() {
        let having = call::having(parser, text)?;
        // `planner._having_aggregations`: the right operand of a comparison first.
        for having_agg in having_aggregations(&having, Operands::RightFirst) {
            if let Some(reason) = aggregation_reason(having_agg, query.signal, &measures) {
                return Ok(Err(format!("in having, {reason}")));
            }
        }
    }
    let grain = spec.grain_seconds;
    if let Some(step) = step {
        if grain != 0 && step % grain != 0 {
            return Ok(Err(format!(
                "step {} isn't a whole number of its {} buckets",
                duration_text(step),
                duration_text(grain)
            )));
        }
    }
    let Some(covered_until) = spec.covered_until else {
        return Ok(Err(
            "its refresh hasn't computed any bucket yet (no coverage end)".into(),
        ));
    };
    let mut available_from = now.unix_micros() - spec.retention_days * 86_400 * SECOND_US;
    if let Some(start) = spec.available_from {
        available_from = available_from.max(start.unix_micros());
    }
    for dim in &used {
        if let Some((_, added)) = spec.dimension_added_at.iter().find(|(d, _)| d == dim) {
            available_from = available_from.max(added.unix_micros());
        }
    }
    Ok(Ok(Tier {
        spec,
        grain_us: grain * SECOND_US,
        available_from_us: available_from,
        available_until_us: covered_until.unix_micros(),
    }))
}

fn is_empty(span: &Span) -> bool {
    if span.start < span.end {
        return false;
    }
    !(span.start == span.end && span.lo_inc && span.hi_inc)
}

fn at(us: i64) -> Result<Timestamp, Fail> {
    Timestamp::from_unix_micros(us).ok_or_else(|| {
        Fail::Refused(crate::errors::Refusal::invalid(
            "a rollup bucket leaves the representable times",
        ))
    })
}

/// `planner._split`: (left edge, whole buckets, right edge), or None when no bucket fits.
fn split(rng: &Span, tier: &Tier) -> Result<Option<(Span, Span, Span)>, Fail> {
    let g = tier.grain_us;
    let (start, end) = (rng.start.unix_micros(), rng.end.unix_micros());
    let ceil = |x: i64| -((-x).div_euclid(g)) * g;
    let mut first = ceil(start);
    if first == start && !rng.lo_inc {
        first += g;
    }
    first = first.max(ceil(tier.available_from_us));
    let mut last = end.div_euclid(g) * g;
    last = last.min(tier.available_until_us.div_euclid(g) * g);
    if first >= last {
        return Ok(None);
    }
    let (first_at, last_at) = (at(first)?, at(last)?);
    Ok(Some((
        Span {
            start: rng.start,
            end: first_at,
            lo_inc: rng.lo_inc,
            hi_inc: false,
        },
        Span {
            start: first_at,
            end: last_at,
            lo_inc: true,
            hi_inc: false,
        },
        Span {
            start: last_at,
            end: rng.end,
            lo_inc: true,
            hi_inc: rng.hi_inc,
        },
    )))
}

/// `planner._decompose`: cover `rng` exactly, coarsest tier first, raw rows for the rest.
fn decompose(rng: Span, tiers: &[Tier], i: usize, out: &mut Vec<Segment>) -> Result<(), Fail> {
    if is_empty(&rng) {
        return Ok(());
    }
    let Some(tier) = tiers.get(i) else {
        out.push(Segment {
            source: RAW.into(),
            span: rng,
        });
        return Ok(());
    };
    match split(&rng, tier)? {
        None => decompose(rng, tiers, i + 1, out),
        Some((left, interior, right)) => {
            decompose(left, tiers, i + 1, out)?;
            out.push(Segment {
                source: tier.spec.name.clone(),
                span: interior,
            });
            decompose(right, tiers, i + 1, out)
        }
    }
}

/// `planner.route_query`: plan one aggregated traces or logs query over `span`. `catalog` None
/// means routing is off; `now` (the planner's clock) bounds retention; `step` is a time series'
/// bucket width.
pub fn route_query(
    query: &Query,
    span: Span,
    catalog: Option<&[RollupSpec]>,
    now: Timestamp,
    step: Option<i64>,
    parser: &dyn Parser,
    words: &Words,
) -> Result<Route, Fail> {
    let Some(catalog) = catalog else {
        return Ok(raw(query, span, routing_off(words)));
    };
    if query.signal == Signal::Metrics {
        return Ok(raw(
            query,
            span,
            "metric queries read raw points; rollup routing covers traces and logs for now",
        ));
    }
    if query.per_entity.is_some() {
        return Ok(raw(query, span, "per-entity aggregation reads raw rows"));
    }
    // Before the catalog is read for the query's signal, as Python's planner checks it.
    if let Some(name) = used_names(query, parser)?.first() {
        return Ok(raw(
            query,
            span,
            format!("derived field {name} is computed from each raw row, which rollups don't keep"),
        ));
    }
    let candidates: Vec<&RollupSpec> = catalog
        .iter()
        .filter(|s| s.signal == query.signal)
        .collect();
    if candidates.is_empty() {
        return Ok(raw(
            query,
            span,
            format!("no rollup holds {}", query.signal.as_str()),
        ));
    }
    let mut fits = Vec::with_capacity(candidates.len());
    for spec in &candidates {
        fits.push((*spec, fit(query, spec, now, step, parser, words)?));
    }
    let mut tiers: Vec<&Tier> = fits.iter().filter_map(|(_, f)| f.as_ref().ok()).collect();
    tiers.sort_by_key(|t| std::cmp::Reverse(t.grain_us));
    if tiers.is_empty() {
        let mut best: Option<&(&RollupSpec, Result<Tier, String>)> = None;
        for candidate in &fits {
            if best.is_none_or(|b| candidate.0.grain_seconds < b.0.grain_seconds) {
                best = Some(candidate);
            }
        }
        let reason = match best {
            Some((spec, Err(reason))) => format!("{} {CANT_SERVE}: {reason}", spec.name),
            _ => format!("no rollup holds {}", query.signal.as_str()),
        };
        return Ok(raw(query, span, reason));
    }
    let tiers: Vec<Tier> = tiers
        .iter()
        .map(|t| Tier {
            spec: t.spec,
            grain_us: t.grain_us,
            available_from_us: t.available_from_us,
            available_until_us: t.available_until_us,
        })
        .collect();
    let mut segments = Vec::new();
    decompose(span, &tiers, 0, &mut segments)?;
    let used: BTreeSet<&str> = segments
        .iter()
        .map(|s| s.source.as_str())
        .filter(|s| *s != RAW)
        .collect();
    let Some(finest) = tiers.last() else {
        return Ok(raw(
            query,
            span,
            format!("no rollup holds {}", query.signal.as_str()),
        ));
    };
    if used.is_empty() {
        return Ok(raw(
            query,
            span,
            format!(
                "no whole {} bucket of {} fits in the window and the data the rollup holds",
                duration_text(finest.grain_us / SECOND_US),
                finest.spec.name
            ),
        ));
    }
    let mut rollups: Vec<String> = Vec::new();
    for t in &tiers {
        if used.contains(t.spec.name.as_str()) && !rollups.contains(&t.spec.name) {
            rollups.push(t.spec.name.clone());
        }
    }
    Ok(Route {
        query: query.name.clone(),
        source: rollups.first().cloned().unwrap_or_else(|| RAW.into()),
        reason: None,
        span,
        segments,
        rollups,
    })
}

/// `planner.rollups_from`: from when `catalog`'s rollups hold `query`'s data without a gap up to
/// the latest time any of them holds, or None when none of them can serve it.
///
/// Each rollup that can serve the query holds the whole buckets from the latest of its retention,
/// its source's `available_from` and the `dimension_added_at` of each dimension the query uses, up
/// to its refresh's `covered_until` ([`fit`]). Starting from the one that holds the latest time,
/// every rollup whose buckets meet or overlap those joins them, and the earliest bucket they reach
/// is the answer. A read of `query` through `catalog` over a window that starts there or later
/// reads raw rows only for the partial buckets at its edges and for the time after that latest
/// one, as any shorter window ending at the same time does; one that starts earlier reads raw rows
/// for the time before it too. The step a time series needs isn't checked: pass only the rollups a
/// read of it used. `words` only words the reasons a rollup can't serve it, which this drops.
pub fn rollups_from(
    query: &Query,
    catalog: &[RollupSpec],
    now: Timestamp,
    parser: &dyn Parser,
    words: &Words,
) -> Result<Option<Timestamp>, Fail> {
    let mut held: Vec<(i64, i64)> = Vec::new();
    for spec in catalog {
        if spec.signal != query.signal {
            continue;
        }
        let Ok(tier) = fit(query, spec, now, None, parser, words)? else {
            continue;
        };
        let g = tier.grain_us;
        if g <= 0 {
            // Python divides by it, and raises.
            return Err(Fail::Refused(crate::errors::Refusal::invalid(
                "a rollup's buckets have no width",
            )));
        }
        let first = -(-tier.available_from_us).div_euclid(g) * g;
        let last = tier.available_until_us.div_euclid(g) * g;
        if first < last {
            held.push((first, last));
        }
    }
    // Python's `max` keeps the first of equal ends.
    let Some(mut start) = held
        .iter()
        .fold(None, |best: Option<(i64, i64)>, &span| match best {
            Some(best) if best.1 >= span.1 => Some(best),
            _ => Some(span),
        })
        .map(|(first, _)| first)
    else {
        return Ok(None);
    };
    while let Some(reach) = held
        .iter()
        .filter(|(first, last)| *first < start && start <= *last)
        .map(|(first, _)| *first)
        .min()
    {
        start = reach;
    }
    at(start).map(Some)
}

// --------------------------------------------------------------------------- compiling

/// `rollup_sql._column_resolver`: a field as on raw rows, read from the rollup column that holds
/// its raw expression.
fn column_field(spec: &RollupSpec, signal: Signal, name: &str) -> Result<Field, ConditionError> {
    let f = resolve(signal, name)?;
    let Some(dim) = spec.dimension_for(&f.sql) else {
        return Err(ConditionError::new(
            format!("{} isn't one of {}'s dimensions", str_repr(name), spec.name),
            "plan this query on raw rows",
        ));
    };
    let raw = lookup(&spec.raw_sql, dim).unwrap_or_default();
    let column = lookup(&spec.columns, dim).unwrap_or_default();
    Ok(Field {
        sql: f.sql.replace(raw, column),
        kind: f.kind,
        num_sql: f.num_sql.replace(raw, column),
        unit: f.unit,
        present_sql: None,
    })
}

fn on_boundary(t: Timestamp, grain_us: i64) -> bool {
    grain_us != 0 && t.unix_micros().rem_euclid(grain_us) == 0
}

fn span_text(span: &Span) -> String {
    format!(
        "{}{}, {}{}",
        if span.lo_inc { "[" } else { "(" },
        span.start.isoformat(),
        span.end.isoformat(),
        if span.hi_inc { "]" } else { ")" }
    )
}

fn grain_text(seconds: i64) -> String {
    if seconds % 3600 == 0 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}m", seconds / 60)
    }
}

/// `rollup_sql.RollupBackend.compile_partial`: the partial `SELECT` over whole buckets of one
/// rollup (`source`), from the static definitions as Python's registered backends read them.
pub fn compile_partial(
    source: &str,
    request: &CompileRequest,
    measures: &BTreeSet<&'static str>,
    params: &Params,
) -> Result<String, Fail> {
    let q = request.query;
    let specs = rollups();
    let Some(spec) = specs
        .iter()
        .find(|s| s.name == source && s.signal == q.signal)
    else {
        return Err(ConditionError::new(
            format!("{source} holds no {}", q.signal.as_str()),
            "plan the query on raw rows",
        )
        .into());
    };
    let span = &request.span;
    let grain_us = spec.grain_seconds * SECOND_US;
    if !(span.lo_inc
        && !span.hi_inc
        && on_boundary(span.start, grain_us)
        && on_boundary(span.end, grain_us))
    {
        return Err(ConditionError::new(
            format!(
                "{source} reads whole {} buckets, [start, end) on bucket boundaries, not {}",
                grain_text(spec.grain_seconds),
                span_text(span)
            ),
            "plan the query so finer rollups or raw rows read the partial buckets",
        )
        .into());
    }
    let mut order: Vec<&str> = vec!["count"];
    order.extend(measures.iter().copied().filter(|m| *m != "count"));
    let mut reads: Vec<(&str, String)> = Vec::new();
    for name in order {
        let found = MEASURE_COLUMNS
            .iter()
            .any(|(m, _)| *m == name)
            .then(|| spec.measure(name))
            .flatten();
        let Some(m) = found else {
            return Err(ConditionError::new(
                format!("{source} has no {name} measure for {}", q.signal.as_str()),
                "plan the query on raw rows",
            )
            .into());
        };
        reads.push((name, m.read_sql.clone()));
    }
    let read = |name: &str| {
        reads
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, r)| r.clone())
            .unwrap_or_default()
    };
    let resolver = |s: Signal, n: &str| column_field(spec, s, n);
    let mut selects: Vec<String> = group_exprs(q.signal, &q.group_by, &resolver)?
        .iter()
        .enumerate()
        .map(|(i, g)| format!("{g} AS g{i}"))
        .collect();
    let mut groups: Vec<String> = (0..q.group_by.len()).map(|i| format!("g{i}")).collect();
    if let Some(step) = request.step {
        selects.insert(
            0,
            format!(
                "toStartOfInterval({}, INTERVAL {step} SECOND) AS b",
                spec.time_column
            ),
        );
        groups.insert(0, "b".into());
    }
    for (name, column) in MEASURE_COLUMNS {
        if measures.contains(name) {
            selects.push(format!("{} AS {column}", read(name)));
        }
    }
    let mut where_ = span_where(params, span, &spec.time_column, None);
    let env = FilterEnv {
        named_sets: request.named_sets,
        resolver: &resolver,
        semijoins: None,
        parser: request.parser,
    };
    where_.push(filter_sql(q.filter.as_deref(), q.signal, params, &env)?);
    let mut sql = format!(
        "SELECT {} FROM {} WHERE {}",
        selects.join(", "),
        spec.view,
        where_.join(" AND ")
    );
    if !groups.is_empty() {
        sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
    }
    Ok(format!("{sql} HAVING {} > 0", read("count")))
}

/// `planner.monitor_span`: a monitor query's window at `eval_time`, `(t - s - w, t - s]`.
pub fn monitor_span(
    doc: &crate::contract::Monitor,
    query: &Query,
    eval_time: Timestamp,
) -> Result<Span, Fail> {
    let Some(window) = query.window.as_ref().or(doc.window.as_ref()) else {
        return Err(ConditionError::at(
            "window",
            "no window",
            "set \"window\" on the monitor or the query",
        )
        .into());
    };
    let shift = query.shift.as_ref().map_or(0, |s| s.seconds());
    let out_of_range = || {
        Fail::Refused(crate::errors::Refusal::invalid(
            "the window leaves the representable times",
        ))
    };
    let end = eval_time.minus_seconds(shift).ok_or_else(out_of_range)?;
    let start = end
        .minus_seconds(window.seconds())
        .ok_or_else(out_of_range)?;
    Ok(Span {
        start,
        end,
        lo_inc: false,
        hi_inc: true,
    })
}

/// `planner.route_monitor`: every query's route at `eval_time` (the D-10 check and plan reports; a
/// check plans each read itself), with its reasons in `words`. `now` defaults to `eval_time`. A
/// document with trace operators is refused: planning their operands isn't ported.
pub fn route_monitor_in(
    doc: &crate::contract::Monitor,
    eval_time: Timestamp,
    catalog: Option<&[RollupSpec]>,
    now: Option<Timestamp>,
    parser: &dyn Parser,
    words: &Words,
) -> Result<Vec<Route>, Fail> {
    if !doc.trace_operators.is_empty() {
        return Err(crate::errors::Refusal::unsupported(
            "trace operators (their operands read raw spans)",
        )
        .into());
    }
    let now = now.unwrap_or(eval_time);
    let mut routes = Vec::with_capacity(doc.queries.len());
    for q in &doc.queries {
        let span = monitor_span(doc, q, eval_time)?;
        if doc.mode == "each_new_row" {
            routes.push(raw(q, span, "each-new-row monitors read individual rows"));
        } else {
            routes.push(route_query(q, span, catalog, now, None, parser, words)?);
        }
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_static_catalog_matches_python_s_shape() {
        let specs = rollups();
        let names: Vec<(&str, Signal)> =
            specs.iter().map(|s| (s.name.as_str(), s.signal)).collect();
        assert_eq!(
            names,
            vec![
                ("R1", Signal::Traces),
                ("R3", Signal::Traces),
                ("R2", Signal::Logs),
                ("R3", Signal::Logs),
                ("R3m", Signal::Metrics)
            ]
        );
        assert_eq!(
            specs[0].dimension_for("SpanAttributes['http.route']"),
            Some("http.route")
        );
        assert_eq!(duration_text(90), "90s");
        assert_eq!(grain_text(60), "1m");
    }

    fn names(texts: &[&str]) -> BTreeSet<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    /// The static catalog without the dimension the cap collapsed: `http.route` of the span rollups.
    fn capped(catalog: &[RollupSpec]) -> Vec<RollupSpec> {
        let records = BTreeSet::from([("span_metrics".to_string(), "http.route".to_string())]);
        catalog.iter().map(|s| s.for_owner(&records)).collect()
    }

    /// The static catalog with every refresh computed far past any check here, as the planner's
    /// tests read it.
    fn covered() -> Vec<RollupSpec> {
        let at = Timestamp::parse_iso("2100-01-01T00:00:00Z");
        rollups()
            .into_iter()
            .map(|s| RollupSpec {
                covered_until: at,
                ..s
            })
            .collect()
    }

    /// The one route of a 15-minute monitor over `query` at 2026-10-29T22:05:00Z.
    fn route_of(query: &str, catalog: &[RollupSpec]) -> Route {
        let text = format!(
            r#"{{"kind": "monitor", "queries": [{query}], "window": "15m", "cadence": "5m",
                "detect": {{"kind": "threshold", "on": "A", "op": ">", "value": 0}}}}"#
        );
        let doc = crate::Monitor::from_json(&crate::Json::parse(&text).unwrap()).unwrap();
        let at = Timestamp::parse_iso("2026-10-29T22:05:00Z").unwrap();
        let parser = crate::TextParser::new();
        let mut routes = route_monitor_in(
            &doc,
            at,
            Some(catalog),
            None,
            &parser,
            &Words::installation(),
        )
        .unwrap();
        assert_eq!(routes.len(), 1);
        routes.remove(0)
    }

    /// The route of a query document's one query, `query`, with the derived fields `derived`
    /// declares, over the hour to 2026-10-29T22:05:00Z.
    fn query_route(query: &str, derived: &str, catalog: &[RollupSpec]) -> Route {
        let text = format!(
            r#"{{"version": "struct-condition/1", "kind": "query", "range": {{"last": "1h"}},
                "result": "scalar", "queries": [{query}], "derived": [{derived}]}}"#
        );
        let doc =
            crate::contract::QueryDoc::from_json(&crate::Json::parse(&text).unwrap()).unwrap();
        let at = Timestamp::parse_iso("2026-10-29T22:05:00Z").unwrap();
        let span = Span::window(at, 3600).unwrap();
        let parser = crate::TextParser::new();
        let words = Words::installation();
        route_query(
            &doc.queries[0],
            span,
            Some(catalog),
            at,
            None,
            &parser,
            &words,
        )
        .unwrap()
    }

    #[test]
    fn a_derived_field_reads_raw_rows_before_the_catalog_is_read() {
        let shape =
            r##"{"name": "#shape", "kind": "template", "signal": "logs", "field": "body"}"##;
        let code = r##"{"name": "#code", "kind": "extract", "signal": "logs", "field": "body",
                        "pattern": "code=(E[0-9]+)"}"##;
        let grouped =
            r##"{"name": "A", "signal": "logs", "aggregation": "count()", "groupBy": ["#shape"]}"##;
        let because = |name: &str| {
            format!("derived field {name} is computed from each raw row, which rollups don't keep")
        };
        // With the logs rollups and with none, `planner.route_query` names the derived field before
        // it reads the catalog for the query's signal.
        let traces: Vec<RollupSpec> = covered()
            .into_iter()
            .filter(|s| s.signal == Signal::Traces)
            .collect();
        for catalog in [covered(), traces.clone()] {
            let route = query_route(grouped, shape, &catalog);
            assert_eq!(route.source, RAW);
            assert_eq!(route.reason, Some(because("#shape")));
        }
        // The first it names (`derived.used_names`, whose answers here Python gave): the filter's
        // fields, then the aggregation's, then the group keys. A `having` that doesn't parse names
        // none (Python's grammar takes no derived name there), and the group keys still count.
        let named = |query: &str| query_route(query, &format!("{shape}, {code}"), &traces).reason;
        assert_eq!(
            named(
                r##"{"name": "A", "signal": "logs", "aggregation": "count_distinct(#shape)",
                     "filter": "#code = 'E1'", "groupBy": ["#shape"]}"##
            ),
            Some(because("#code"))
        );
        assert_eq!(
            named(
                r##"{"name": "A", "signal": "logs", "aggregation": "count_distinct(#code)",
                     "groupBy": ["#shape"]}"##
            ),
            Some(because("#code"))
        );
        assert_eq!(
            named(
                r##"{"name": "A", "signal": "logs", "aggregation": "count()",
                     "having": "count_distinct(#code) > 1", "groupBy": ["#shape"]}"##
            ),
            Some(because("#shape"))
        );
        // A name declared for another signal isn't the query's, and a query without one reads
        // the catalog.
        let for_traces = r##"{"name": "#shape", "kind": "template", "signal": "traces",
                              "field": "span.name"}"##;
        let no_rollup = Some("no rollup holds logs".to_string());
        assert_eq!(query_route(grouped, for_traces, &traces).reason, no_rollup);
        let plain = r#"{"name": "A", "signal": "logs", "aggregation": "count()"}"#;
        assert_eq!(query_route(plain, shape, &traces).reason, no_rollup);
    }

    #[test]
    fn rollup_fields_match_a_name_by_what_it_resolves_to() {
        // A standard field, an attribute and every other name of a kept expression; not a field no
        // rollup keeps, an attribute that only shares a standard field's name, nor a duration.
        let traces = [
            "service.name",
            "duration",
            "http.route",
            "attributes.http.route",
            "http.status_code",
            "resource.deployment.environment.name",
            "payment.id",
            "attributes.kind",
            "resource.service.name",
        ];
        assert_eq!(
            rollup_fields(Signal::Traces, traces, &rollups()),
            names(&[
                "service.name",
                "http.route",
                "attributes.http.route",
                "http.status_code",
                "resource.deployment.environment.name"
            ])
        );
        let logs = [
            "service.name",
            "severity_number",
            "scope.name",
            "log.event_name",
            "body",
            "job.name",
        ];
        assert_eq!(
            rollup_fields(Signal::Logs, logs, &rollups()),
            names(&[
                "service.name",
                "severity_number",
                "scope.name",
                "log.event_name"
            ])
        );
        // A search of log bodies filters on `body`, which no rollup keeps.
        assert!(rollup_fields(Signal::Logs, ["body"], &rollups()).is_empty());
        // A catalog without a rollup of the signal keeps nothing of it.
        assert!(rollup_fields(Signal::Traces, traces, &[]).is_empty());
        let logs_only: Vec<RollupSpec> = rollups()
            .into_iter()
            .filter(|s| s.signal == Signal::Logs)
            .collect();
        assert!(rollup_fields(Signal::Traces, traces, &logs_only).is_empty());
        // The hourly metric rollup keeps its one dimension, as Python's does; no describe answer of
        // metrics asks.
        assert_eq!(
            rollup_fields(Signal::Metrics, ["service.name", "host.name"], &rollups()),
            names(&["service.name"])
        );
    }

    #[test]
    fn a_dimension_the_cap_collapsed_is_not_kept() {
        let listed = [
            "service.name",
            "duration",
            "http.route",
            "attributes.http.route",
            "http.response.status_code",
        ];
        assert_eq!(
            rollup_fields(Signal::Traces, listed, &capped(&rollups())),
            names(&["service.name", "http.response.status_code"])
        );
        // `http.status_code` is `http.response.status_code`'s expression: kept with it.
        assert_eq!(
            rollup_fields(
                Signal::Traces,
                ["http.status_code", "http.route"],
                &capped(&rollups())
            ),
            names(&["http.status_code"])
        );
    }

    #[test]
    fn rollup_aggregations_are_the_exact_ones_the_signal_s_measures_answer() {
        assert_eq!(
            rollup_aggregations(Signal::Traces, &rollups()).unwrap(),
            [
                "count()",
                "rate()",
                "sum(duration)",
                "avg(duration)",
                "min(duration)",
                "max(duration)"
            ]
        );
        assert_eq!(
            rollup_aggregations(Signal::Logs, &rollups()).unwrap(),
            ["count()", "rate()"]
        );
        // The metric rollup keeps no `count` measure, and no catalog keeps none at all.
        assert!(rollup_aggregations(Signal::Metrics, &rollups())
            .unwrap()
            .is_empty());
        assert!(rollup_aggregations(Signal::Traces, &[]).unwrap().is_empty());
        // A rollup without the duration measures answers what its count does.
        let counts_only: Vec<RollupSpec> = rollups()
            .into_iter()
            .map(|s| RollupSpec {
                measures: s
                    .measures
                    .into_iter()
                    .filter(|m| m.name == "count")
                    .collect(),
                ..s
            })
            .collect();
        assert_eq!(
            rollup_aggregations(Signal::Traces, &counts_only).unwrap(),
            ["count()", "rate()"]
        );
        for (func, arg) in EXACT_AGGREGATIONS {
            assert!(exact_measures(func, arg).is_some(), "{func}({arg:?})");
        }
    }

    /// `EXACT_AGGREGATIONS` and `exact_measures` are one list in Python (`_EXACT_MEASURES`): an
    /// aggregation routing answers from a rollup and one describe doesn't name, or the other way
    /// round, fails here.
    #[test]
    fn the_aggregations_describe_names_are_exactly_the_ones_routing_answers() {
        for func in crate::parse::AGG_FUNCS {
            for arg in [None, Some("duration"), Some("http.route")] {
                assert_eq!(
                    exact_measures(func, arg).is_some(),
                    EXACT_AGGREGATIONS.contains(&(func, arg)),
                    "{func}({arg:?})"
                );
            }
        }
    }

    #[test]
    fn the_exceptions_and_time_gaps_are_python_s() {
        assert_eq!(
            rollup_exceptions(Signal::Traces),
            Some(
                &[
                    "EXISTS on an attribute",
                    "an IN query(...) filter",
                    "perEntity",
                    "a having on another aggregation",
                    "a time-series step that isn't whole minutes"
                ][..]
            )
        );
        assert_eq!(
            rollup_exceptions(Signal::Logs),
            Some(
                &[
                    "full-text search of log bodies",
                    "an IN query(...) filter",
                    "perEntity",
                    "a having on another aggregation",
                    "a time-series step that isn't whole minutes"
                ][..]
            )
        );
        assert_eq!(rollup_exceptions(Signal::Metrics), None);
        assert_eq!(
            ROLLUP_TIME_GAPS,
            "time outside the whole buckets a rollup has computed and still keeps (the latest minute \
             or two, partial minutes at a range's edges, data past its retention)"
        );
    }

    /// A query grouped by a field [`rollup_fields`] keeps, or with an aggregation
    /// [`rollup_aggregations`] names, reads a rollup; any other reads raw rows, with the cap's
    /// records too.
    #[test]
    fn the_fields_and_aggregations_said_to_read_rollups_are_exactly_those_that_route_to_one() {
        let listed = [
            (
                Signal::Traces,
                &[
                    "service.name",
                    "span.name",
                    "kind",
                    "status",
                    "duration",
                    "scope.name",
                    "trace_id",
                    "http.route",
                    "attributes.http.route",
                    "http.status_code",
                    "http.response.status_code",
                    "attributes.kind",
                    "resource.deployment.environment.name",
                    "resource.service.name",
                    "user.id",
                ][..],
            ),
            (
                Signal::Logs,
                &[
                    "service.name",
                    "severity_text",
                    "severity_number",
                    "scope.name",
                    "log.event_name",
                    "body",
                    "job.name",
                ][..],
            ),
        ];
        let covered = covered();
        for catalog in [covered.clone(), capped(&covered)] {
            for (signal, listed_names) in listed {
                let kept = rollup_fields(signal, listed_names.iter().copied(), &catalog);
                for name in listed_names {
                    let query = format!(
                        r#"{{"name": "A", "signal": "{}", "aggregation": "count()", "groupBy": ["{name}"]}}"#,
                        signal.as_str()
                    );
                    let route = route_of(&query, &catalog);
                    assert_eq!(
                        route.source != RAW,
                        kept.contains(*name),
                        "{signal:?} {name}: {:?}",
                        route.reason
                    );
                }
            }
        }
        let traces = listed[0].1.iter().copied();
        let all = rollup_fields(Signal::Traces, traces.clone(), &covered);
        assert!(all.contains("http.route"));
        assert!(!rollup_fields(Signal::Traces, traces, &capped(&covered)).contains("http.route"));
        let tried = [
            (
                Signal::Traces,
                &[
                    "p95(duration)",
                    "count_distinct(trace_id)",
                    "sum(http.response.status_code)",
                    "max(timestamp)",
                ][..],
            ),
            (
                Signal::Logs,
                &["avg(severity_number)", "count_distinct(service.name)"][..],
            ),
        ];
        for (signal, others) in tried {
            let aggregations = rollup_aggregations(signal, &covered).unwrap();
            let texts = aggregations
                .iter()
                .map(String::as_str)
                .chain(others.iter().copied());
            for text in texts {
                let query = format!(
                    r#"{{"name": "A", "signal": "{}", "aggregation": "{text}"}}"#,
                    signal.as_str()
                );
                let route = route_of(&query, &covered);
                assert_eq!(
                    route.source != RAW,
                    aggregations.iter().any(|a| a == text),
                    "{signal:?} {text}: {:?}",
                    route.reason
                );
            }
        }
    }

    /// The one query of a monitor over `query`, as Python's `_monitor(...).queries[0]`.
    fn monitor_query(query: &str) -> Query {
        let text = format!(
            r#"{{"kind": "monitor", "queries": [{query}], "window": "15m", "cadence": "5m",
                "detect": {{"kind": "threshold", "on": "A", "op": ">", "value": 0}}}}"#
        );
        let doc = crate::Monitor::from_json(&crate::Json::parse(&text).unwrap()).unwrap();
        doc.queries[0].clone()
    }

    /// `test_rollups_hold_a_query_from_the_earliest_bucket_they_reach_without_a_gap`.
    #[test]
    fn rollups_hold_a_query_from_the_earliest_bucket_they_reach_without_a_gap() {
        let t = Timestamp::parse_iso("2026-10-29T22:05:00Z").unwrap();
        let ago = |seconds: i64| Timestamp::from_unix_micros(t.unix_micros() - seconds * SECOND_US);
        let held = |query: &Query, catalog: &[RollupSpec]| {
            let parser = crate::TextParser::new();
            rollups_from(query, catalog, t, &parser, &Words::installation())
                .unwrap()
                .map(Timestamp::iso)
        };
        let by_route = monitor_query(
            r#"{"name": "A", "signal": "traces", "aggregation": "count()", "groupBy": ["http.route"]}"#,
        );
        let everything =
            monitor_query(r#"{"name": "A", "signal": "traces", "aggregation": "count()"}"#);
        let catalog = covered();
        let r1 = catalog[0].clone();
        let r3 = catalog
            .iter()
            .find(|s| s.name == "R3" && s.signal == Signal::Traces)
            .unwrap()
            .clone();
        let traces = vec![r1.clone(), r3.clone()];
        // Held since the rollups were made: R3 keeps 365 days, from its first whole hour.
        let since_made = Some("2025-10-29T23:00:00Z".to_string());
        assert_eq!(held(&by_route, &traces), since_made);
        // A dimension added 2 days ago: from its first whole minute, whatever the rollups'
        // retention.
        let added = ago(2 * 86_400 + 30).unwrap();
        let with_added = |spec: &RollupSpec| RollupSpec {
            dimension_added_at: vec![("http.route".into(), added)],
            ..spec.clone()
        };
        let recent: Vec<RollupSpec> = traces.iter().map(with_added).collect();
        let since_added = Some("2026-10-27T22:05:00Z".to_string());
        assert_eq!(held(&by_route, &recent), since_added);
        assert_eq!(held(&everything, &recent), since_made);
        // The span-completion cutover bounds every span aggregate the same way.
        let cutover: Vec<RollupSpec> = traces
            .iter()
            .map(|spec| RollupSpec {
                available_from: ago(86_400),
                ..spec.clone()
            })
            .collect();
        assert_eq!(
            held(&by_route, &cutover),
            Some("2026-10-28T22:05:00Z".to_string())
        );
        // R3 holds the field for a year but its refresh stopped 3 days ago, and R1 holds it only
        // for 2: the days between would read raw rows, so the rollups hold it only from R1's first
        // minute.
        let gap = vec![
            with_added(&r1),
            RollupSpec {
                covered_until: ago(3 * 86_400),
                ..r3
            },
        ];
        assert_eq!(held(&by_route, &gap), since_added);
        // No rollup serves a field none of them keeps, nor another signal's query.
        let by_customer = monitor_query(
            r#"{"name": "A", "signal": "traces", "aggregation": "count()", "groupBy": ["attributes.customer"]}"#,
        );
        assert_eq!(held(&by_customer, &traces), None);
        let logs = monitor_query(r#"{"name": "A", "signal": "logs", "aggregation": "count()"}"#);
        assert_eq!(held(&logs, &traces), None);
    }
}
