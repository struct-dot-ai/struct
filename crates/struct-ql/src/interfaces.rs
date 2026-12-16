//! The types between the evaluation and its callers:
//! metric types, plans, and the result of a check.

use crate::json::Json;
use crate::time::Timestamp;
use crate::value::RowValue;

/// `interfaces.MetricType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricType {
    Gauge,
    Counter,
    UpdownCounter,
    Histogram,
}

impl MetricType {
    pub fn as_str(self) -> &'static str {
        match self {
            MetricType::Gauge => "gauge",
            MetricType::Counter => "counter",
            MetricType::UpdownCounter => "updown_counter",
            MetricType::Histogram => "histogram",
        }
    }

    pub fn parse(text: &str) -> Option<MetricType> {
        Some(match text {
            "gauge" => MetricType::Gauge,
            "counter" => MetricType::Counter,
            "updown_counter" => MetricType::UpdownCounter,
            "histogram" => MetricType::Histogram,
            _ => return None,
        })
    }
}

/// What exists in the telemetry, as validation checks names against it
/// (`interfaces.TelemetryCatalog`): each signal's keys, and the metrics with their types.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TelemetryCatalog {
    /// The signals whose keys are known; a signal left out is unknown, not empty.
    pub fields: std::collections::BTreeMap<crate::contract::Signal, crate::fields::KnownFields>,
    /// Each metric's type; `None`: the metric types are unknown (not asked for, or unread).
    pub metric_types: Option<std::collections::BTreeMap<String, MetricType>>,
    /// Metric names whose lookup didn't answer: accepted without their shape checks.
    pub unchecked_metrics: std::collections::BTreeSet<String>,
}

/// `interfaces.HistogramSource`: which table a histogram metric's samples are read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistogramSource {
    Explicit,
    Exponential,
}

/// `interfaces.EmptyCount`: what an ungrouped count, distinct count, sum or rate reads over no rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyCount {
    /// 0 (Decision 6, D-0 A).
    Zero,
    /// No value (today's template behavior).
    Null,
}

/// `interfaces.QueryPlan`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryPlan {
    pub query: String,
    pub source: String,
    pub estimated_rows: Option<i64>,
    pub reason: Option<String>,
}

/// `interfaces.LeafEvidence`: what one `detect` leaf saw for a group. A threshold and a forecast carry
/// their comparison (`op`, `limit`); an anomaly its band at the latest point's hour (`center`, `low`,
/// `high`), the side the latest point left it on, its trigger window's points `outside` of those
/// `counted`, and the band's `state`; a forecast its horizon, slope per hour, value at the check,
/// crossing time and the points fitted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LeafEvidence {
    pub kind: String,
    pub on: String,
    pub value: Option<f64>,
    pub fires: bool,
    pub op: Option<String>,
    pub limit: Option<f64>,
    pub center: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub left: Option<String>,
    pub outside: Option<i64>,
    pub counted: Option<i64>,
    pub state: Option<String>,
    pub horizon_seconds: Option<i64>,
    pub slope_per_hour: Option<f64>,
    pub fitted_now: Option<f64>,
    pub crossing_at: Option<Timestamp>,
    pub points: Option<i64>,
}

/// `interfaces.GroupEvidence`: why a group decided what it did.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupEvidence {
    pub leaves: Vec<LeafEvidence>,
    /// Every query's and formula's value for the group, by name, in evaluation order.
    pub operands: Vec<(String, Option<f64>)>,
    pub breaching: Option<i64>,
    pub considered: Option<i64>,
    pub min_share: Option<f64>,
    /// Up to 10 breaching groups with their values, worst first.
    pub worst: Vec<(String, f64)>,
}

/// `interfaces.GroupResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupResult {
    /// `"k1=v1|k2=v2"`, sorted by key; `""` when ungrouped.
    pub key: String,
    /// Labels by name, in Python's insertion order.
    pub labels: Vec<(String, String)>,
    /// The value of `detect.on`; None is no value.
    pub value: Option<f64>,
    pub breach: bool,
    pub missing: bool,
    /// Per-leaf decisions for `all`/`any`.
    pub leaves: Option<Vec<bool>>,
    pub evidence: Option<GroupEvidence>,
}

/// `interfaces.ConditionResult`: one check.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionResult {
    pub eval_time: Timestamp,
    pub groups: Vec<GroupResult>,
    /// Python's note dicts (`histogram_series_excluded`), as JSON objects.
    pub notes: Vec<Json>,
    pub plans: Vec<QueryPlan>,
    /// Any failed query makes the whole check an evaluation error.
    pub error: Option<String>,
    /// Each ungrouped query's and formula's value (its group `""`), by name.
    pub ungrouped: Vec<(String, Option<f64>)>,
    /// An each-new-row check's rows and next cursor (`evaluate.RowsResult`); None in aggregate mode.
    pub new_rows: Option<NewRows>,
}

/// `evaluate.RowCursor`: where an each-new-row monitor's next check starts. Rows are read in
/// (ingestion microsecond, row hash) order, and every row at or before `(ingested_at, row_hash)`
/// was read; `row_hash` None means every row ingested at or before `ingested_at` was. A bare hash
/// is the frozen V1 algorithm's; `v2:` prefixes one that includes `EventName`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowCursor {
    pub ingested_at: Timestamp,
    pub row_hash: Option<String>,
}

/// `interfaces.RawRow`: one emitted log row: its id (the row hash) and its fields by name
/// (`timestamp`, `ingested_at`, `service.name`, `severity_text`, `body`, `trace_id`, `span_id`,
/// `attributes`), each as Python holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct RawRow {
    pub id: String,
    pub fields: Vec<(String, RowValue)>,
}

/// `evaluate.RowsResult`'s own fields: the rows a check emits, oldest first, and the cursor to pass
/// back next time (None when a first check failed).
#[derive(Clone, Debug, PartialEq)]
pub struct NewRows {
    pub rows: Vec<RawRow>,
    pub cursor: Option<RowCursor>,
}
