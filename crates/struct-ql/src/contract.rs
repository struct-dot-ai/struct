//! The monitor document: the Pydantic models, read from JSON
//! with Pydantic's defaults and its lax conversions, and dumped as `dump_document` dumps them.
//!
//! Only `kind: monitor` is modelled. Every detect kind and every query option deserializes, so a
//! document outside what [`crate::evaluate`] runs is refused when it is evaluated, not here.
//!
//! What reading checks: the JSON types and Pydantic's lax conversions (a number from an integer, a
//! boolean or numeric text), literals, name and duration patterns, bounds, unknown keys, and the
//! model validators that need no parser (`Query._signal_shape`, and `Monitor._names` without the
//! formula group checks). What it doesn't: anything `validate_condition` checks beyond the models,
//! and the formula group checks of `_check_formula_groups` and `_check_leaf_groups`, which parse
//! formulas. A stored document passed both when it was saved. Errors name the path and the problem;
//! their text isn't Pydantic's.

use crate::errors::ConditionError;
use crate::json::{object, Json};
use crate::parse::percentile_level;
use crate::pyfmt;

/// `contract.VERSION_0` and `VERSION_1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    V0,
    V1,
}

impl Version {
    pub fn as_str(self) -> &'static str {
        match self {
            Version::V0 => "struct-condition/0",
            Version::V1 => "struct-condition/1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Signal {
    Traces,
    Logs,
    Metrics,
}

impl Signal {
    pub fn as_str(self) -> &'static str {
        match self {
            Signal::Traces => "traces",
            Signal::Logs => "logs",
            Signal::Metrics => "metrics",
        }
    }

    pub fn parse(text: &str) -> Option<Signal> {
        match text {
            "traces" => Some(Signal::Traces),
            "logs" => Some(Signal::Logs),
            "metrics" => Some(Signal::Metrics),
            _ => None,
        }
    }
}

/// `contract.Comparator`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparator {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
}

impl Comparator {
    pub fn as_str(self) -> &'static str {
        match self {
            Comparator::Gt => ">",
            Comparator::Ge => ">=",
            Comparator::Lt => "<",
            Comparator::Le => "<=",
            Comparator::Eq => "==",
            Comparator::Ne => "!=",
        }
    }

    fn parse(text: &str) -> Option<Comparator> {
        Some(match text {
            ">" => Comparator::Gt,
            ">=" => Comparator::Ge,
            "<" => Comparator::Lt,
            "<=" => Comparator::Le,
            "==" => Comparator::Eq,
            "!=" => Comparator::Ne,
            _ => return None,
        })
    }
}

/// `contract.MAX_DURATION_SECONDS`: 366 days.
pub const MAX_DURATION_SECONDS: i64 = 366 * 86_400;

/// `contract.Duration`: `^[1-9][0-9]*(s|m|h|d)$`, at most 366 days.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Duration {
    text: String,
    seconds: i64,
}

impl Duration {
    pub fn parse(text: &str) -> Result<Duration, String> {
        let bytes = text.as_bytes();
        let unit = match bytes.last() {
            Some(b's') => 1,
            Some(b'm') => 60,
            Some(b'h') => 3600,
            Some(b'd') => 86_400,
            _ => 0,
        };
        let digits = text.get(..text.len().saturating_sub(1)).unwrap_or("");
        let pattern_ok = unit != 0
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && !digits.starts_with('0');
        if !pattern_ok {
            return Err(format!(
                "{} isn't a duration; write a duration such as 30s, 5m, 1h or 1d",
                pyfmt::str_repr(text)
            ));
        }
        // 366d is 31,622,400s, so no valid duration has more than 8 digits (`_bounded_duration`).
        let too_long = || {
            let shown: String = text.chars().take(20).collect();
            format!(
                "duration {} is longer than 366 days; use at most 366d (8784h)",
                pyfmt::str_repr(&shown)
            )
        };
        if text.len() > 9 {
            return Err(too_long());
        }
        let count: i64 = digits.parse().map_err(|_| too_long())?;
        let seconds = count.checked_mul(unit).ok_or_else(too_long)?;
        if seconds > MAX_DURATION_SECONDS {
            return Err(too_long());
        }
        Ok(Duration {
            text: text.to_string(),
            seconds,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// `contract.duration_seconds`.
    pub fn seconds(&self) -> i64 {
        self.seconds
    }
}

/// `MetricAggregation.time`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricTime {
    Latest,
    Avg,
    Min,
    Max,
    Sum,
    Count,
    Increase,
    Rate,
}

impl MetricTime {
    pub fn as_str(self) -> &'static str {
        match self {
            MetricTime::Latest => "latest",
            MetricTime::Avg => "avg",
            MetricTime::Min => "min",
            MetricTime::Max => "max",
            MetricTime::Sum => "sum",
            MetricTime::Count => "count",
            MetricTime::Increase => "increase",
            MetricTime::Rate => "rate",
        }
    }

    fn parse(text: &str) -> Option<MetricTime> {
        Some(match text {
            "latest" => MetricTime::Latest,
            "avg" => MetricTime::Avg,
            "min" => MetricTime::Min,
            "max" => MetricTime::Max,
            "sum" => MetricTime::Sum,
            "count" => MetricTime::Count,
            "increase" => MetricTime::Increase,
            "rate" => MetricTime::Rate,
            _ => return None,
        })
    }
}

/// `contract.MetricAggregation`: per original series over the window (time), then across series (space).
#[derive(Clone, Debug, PartialEq)]
pub struct MetricAggregation {
    pub metric: String,
    pub time: Option<MetricTime>,
    /// sum, avg, min, max or a percentile (`p95`, `p99.9`).
    pub space: String,
}

/// `contract.PerEntity`.
#[derive(Clone, Debug, PartialEq)]
pub struct PerEntity {
    pub by: Vec<String>,
    pub aggregation: String,
}

/// `contract.SeriesTop` (query documents only; a monitor refuses it).
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesTop {
    pub limit: i64,
    pub by: String,
    pub other: bool,
}

/// `contract.OrderBy`.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderBy {
    pub by: String,
    pub direction: String,
}

/// `contract.Query`.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub name: String,
    pub signal: Signal,
    pub filter: Option<String>,
    pub aggregation: Option<String>,
    pub metric: Option<MetricAggregation>,
    pub per_entity: Option<PerEntity>,
    pub group_by: Vec<String>,
    pub having: Option<String>,
    pub window: Option<Duration>,
    pub shift: Option<Duration>,
    pub select: Option<Vec<String>>,
    pub order: Option<Vec<OrderBy>>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub top: Option<SeriesTop>,
    /// `Query.derived`: the derived fields its query document declares (any signal), by name; set by
    /// [`QueryDoc::from_json`], empty in a monitor. Every compile path reads them from the query.
    pub derived: std::sync::Arc<Vec<Derived>>,
}

impl Query {
    /// Read one query (`Query.model_validate`).
    pub fn from_json(value: &Json) -> Result<Query, DocumentError> {
        query(value, "")
    }

    /// `q.aggregation or default`: an empty aggregation is none, as Python's truthiness reads it.
    pub fn aggregation_or<'a>(&'a self, default: &'a str) -> &'a str {
        self.aggregation
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or(default)
    }

    /// `q.having` when it's truthy (set and not empty).
    pub fn having_text(&self) -> Option<&str> {
        self.having.as_deref().filter(|h| !h.is_empty())
    }

    /// `q.filter` when it's truthy (set and not empty).
    pub fn filter_text(&self) -> Option<&str> {
        self.filter.as_deref().filter(|f| !f.is_empty())
    }
}

/// `contract.TraceOperator` (validates; nothing runs it).
#[derive(Clone, Debug, PartialEq)]
pub struct TraceOperator {
    pub name: String,
    pub expression: String,
    pub aggregation: String,
    pub group_by: Vec<String>,
}

/// `contract.Formula`.
#[derive(Clone, Debug, PartialEq)]
pub struct Formula {
    pub name: String,
    pub expression: String,
    pub unit: String,
}

/// `contract.Threshold`.
#[derive(Clone, Debug, PartialEq)]
pub struct Threshold {
    pub on: String,
    pub op: Comparator,
    pub value: f64,
    pub min_share_of_groups: Option<f64>,
}

/// `contract.AnomalyTrigger`.
#[derive(Clone, Debug, PartialEq)]
pub struct AnomalyTrigger {
    pub share: f64,
    pub within: Duration,
}

/// `contract.Anomaly`.
#[derive(Clone, Debug, PartialEq)]
pub struct Anomaly {
    pub on: String,
    pub direction: String,
    pub sensitivity: f64,
    pub trigger: AnomalyTrigger,
}

/// `contract.Forecast`.
#[derive(Clone, Debug, PartialEq)]
pub struct Forecast {
    pub on: String,
    pub method: String,
    pub horizon: Duration,
    pub op: Comparator,
    pub value: f64,
}

/// `contract.Outlier`.
#[derive(Clone, Debug, PartialEq)]
pub struct Outlier {
    pub on: String,
    pub method: String,
    pub tolerance: f64,
}

/// `contract.Leaf`: a leaf of `all`/`any`.
#[derive(Clone, Debug, PartialEq)]
pub enum Leaf {
    Threshold(Threshold),
    Anomaly(Anomaly),
    Forecast(Forecast),
    Outlier(Outlier),
}

impl Leaf {
    pub fn on(&self) -> &str {
        match self {
            Leaf::Threshold(l) => &l.on,
            Leaf::Anomaly(l) => &l.on,
            Leaf::Forecast(l) => &l.on,
            Leaf::Outlier(l) => &l.on,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Leaf::Threshold(_) => "threshold",
            Leaf::Anomaly(_) => "anomaly",
            Leaf::Forecast(_) => "forecast",
            Leaf::Outlier(_) => "outlier",
        }
    }
}

/// `all` or `any`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompoundKind {
    All,
    Any,
}

impl CompoundKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CompoundKind::All => "all",
            CompoundKind::Any => "any",
        }
    }
}

/// `contract.Compound`.
#[derive(Clone, Debug, PartialEq)]
pub struct Compound {
    pub kind: CompoundKind,
    pub conditions: Vec<Leaf>,
}

/// `contract.Detect`.
#[derive(Clone, Debug, PartialEq)]
pub enum Detect {
    Threshold(Threshold),
    Anomaly(Anomaly),
    Forecast(Forecast),
    Outlier(Outlier),
    Composite { expression: String },
    Compound(Compound),
}

impl Detect {
    pub fn kind(&self) -> &'static str {
        match self {
            Detect::Threshold(_) => "threshold",
            Detect::Anomaly(_) => "anomaly",
            Detect::Forecast(_) => "forecast",
            Detect::Outlier(_) => "outlier",
            Detect::Composite { .. } => "composite",
            Detect::Compound(c) => c.kind.as_str(),
        }
    }
}

/// `contract.Policy`: lifecycle wishes, never evaluated.
#[derive(Clone, Debug, PartialEq)]
pub enum Policy {
    Object(Vec<(String, Json)>),
    Text(String),
}

/// `contract.PresentationLink`: an external link on an alert card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentationLink {
    pub label: String,
    pub url: String,
}

/// `contract.Presentation`: how the alert reads, never evaluated.
#[derive(Clone, Debug, PartialEq)]
pub struct Presentation {
    pub headline: Option<String>,
    pub headlines: Option<Vec<(String, String)>>,
    pub resolved_headline: Option<String>,
    pub detail: Option<String>,
    pub note: Option<String>,
    pub links: Option<Vec<PresentationLink>>,
    pub group_noun: Option<String>,
    pub subject: Option<String>,
}

/// `contract.Monitor`.
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub version: Version,
    pub queries: Vec<Query>,
    pub trace_operators: Vec<TraceOperator>,
    pub formulas: Vec<Formula>,
    pub window: Option<Duration>,
    pub cadence: String,
    /// `aggregate` or `each_new_row`.
    pub mode: String,
    pub detect: Detect,
    pub policy: Option<Policy>,
    pub presentation: Option<Presentation>,
}

/// A document that doesn't read as a monitor: where, and what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentError {
    pub path: String,
    pub problem: String,
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.is_empty() {
            f.write_str(&self.problem)
        } else {
            write!(f, "{}: {}", self.path, self.problem)
        }
    }
}

impl std::error::Error for DocumentError {}

/// `units.Unit`.
pub const UNITS: [&str; 16] = [
    "%",
    "1",
    "ns",
    "us",
    "ms",
    "s",
    "min",
    "h",
    "By",
    "KiBy",
    "MiBy",
    "GiBy",
    "{count}",
    "{count}/s",
    "{count}/min",
    "USD",
];
const CADENCES: [&str; 6] = ["1m", "5m", "15m", "1h", "2h", "6h"];
const MAX_POLICY_DEPTH: usize = 8;
const MAX_CURSOR_CHARS: usize = 16_384;
const MAX_TOP_GROUPS: i64 = 100;
use crate::presentation::{
    DETAIL_MAX, GROUP_NOUN_MAX, HEADLINE_MAX, LINK_LABEL_MAX, LINK_URL_MAX, MAX_LINKS, NOTE_MAX,
    SUBJECT_MAX,
};

// --------------------------------------------------------------------------- reading

fn err<T>(path: &str, problem: impl Into<String>) -> Result<T, DocumentError> {
    Err(DocumentError {
        path: path.to_string(),
        problem: problem.into(),
    })
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// An object's fields, checked against the model's keys (`extra="forbid"`).
struct Fields<'a> {
    path: String,
    items: &'a [(String, Json)],
}

impl<'a> Fields<'a> {
    fn new(value: &'a Json, path: &str, known: &[&str]) -> Result<Fields<'a>, DocumentError> {
        let Json::Object(items) = value else {
            return err(
                path,
                format!("expected an object, found {}", value.type_name()),
            );
        };
        if let Some((key, _)) = items.iter().find(|(k, _)| !known.contains(&k.as_str())) {
            return err(&join(path, key), "Extra inputs are not permitted; remove it, or check the key's spelling (keys are camelCase, e.g. groupBy, perEntity)");
        }
        Ok(Fields {
            path: path.to_string(),
            items,
        })
    }

    /// The field's value, when present and not null.
    fn get(&self, key: &str) -> Option<&'a Json> {
        self.items
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .filter(|v| !matches!(v, Json::Null))
    }

    /// The field's value, present or null.
    fn raw(&self, key: &str) -> Option<&'a Json> {
        self.items.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn path(&self, key: &str) -> String {
        join(&self.path, key)
    }

    fn required(&self, key: &str) -> Result<&'a Json, DocumentError> {
        match self.raw(key) {
            Some(v) => Ok(v),
            None => err(&self.path(key), "Field required; add it"),
        }
    }

    fn string(&self, key: &str) -> Result<String, DocumentError> {
        let v = self.required(key)?;
        string(v, &self.path(key))
    }

    fn optional_string(&self, key: &str) -> Result<Option<String>, DocumentError> {
        match self.raw(key) {
            None | Some(Json::Null) => Ok(None),
            Some(v) => string(v, &self.path(key)).map(Some),
        }
    }

    fn optional_duration(&self, key: &str) -> Result<Option<Duration>, DocumentError> {
        match self.optional_string(key)? {
            None => Ok(None),
            Some(text) => Duration::parse(&text)
                .map(Some)
                .map_err(|problem| DocumentError {
                    path: self.path(key),
                    problem,
                }),
        }
    }

    fn string_list(
        &self,
        key: &str,
        min: usize,
        max: usize,
    ) -> Result<Option<Vec<String>>, DocumentError> {
        let Some(v) = self.raw(key) else {
            return Ok(None);
        };
        let path = self.path(key);
        let Json::Array(items) = v else {
            return err(
                &path,
                format!(
                    "expected a list, found {}; write it as a JSON list",
                    v.type_name()
                ),
            );
        };
        if items.len() < min {
            return err(
                &path,
                format!("List should have at least {min} items; add items to reach the minimum"),
            );
        }
        if items.len() > max {
            return err(
                &path,
                format!(
                    "List should have at most {max} items; remove items to stay within the limit"
                ),
            );
        }
        items
            .iter()
            .enumerate()
            .map(|(i, item)| string(item, &format!("{path}.{i}")))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    fn literal(
        &self,
        key: &str,
        allowed: &[&str],
        default: Option<&str>,
    ) -> Result<String, DocumentError> {
        let text = match (self.raw(key), default) {
            (None, Some(d)) => return Ok(d.to_string()),
            (None, None) => return err(&self.path(key), "Field required; add it"),
            (Some(v), _) => string(v, &self.path(key))?,
        };
        if allowed.contains(&text.as_str()) {
            Ok(text)
        } else {
            err(
                &self.path(key),
                format!(
                    "Input should be one of {}; use one of the values listed",
                    allowed.join(", ")
                ),
            )
        }
    }

    fn name(&self, key: &str) -> Result<String, DocumentError> {
        let text = self.string(key)?;
        if is_name(&text) {
            Ok(text)
        } else {
            err(
                &self.path(key),
                "start with a letter and use only letters, digits and _ (at most 32 characters)",
            )
        }
    }

    fn float(&self, key: &str, default: Option<f64>) -> Result<f64, DocumentError> {
        match (self.raw(key), default) {
            (None, Some(d)) => Ok(d),
            (None, None) => err(&self.path(key), "Field required; add it"),
            (Some(v), _) => lax_float(v, &self.path(key)),
        }
    }

    fn optional_float(&self, key: &str) -> Result<Option<f64>, DocumentError> {
        match self.raw(key) {
            None | Some(Json::Null) => Ok(None),
            Some(v) => lax_float(v, &self.path(key)).map(Some),
        }
    }

    fn reject_unknown_none(&self, key: &str) -> Result<(), DocumentError> {
        // A field that isn't Optional refuses null, as Pydantic does.
        if matches!(self.raw(key), Some(Json::Null)) {
            return err(
                &self.path(key),
                "Input should not be null; write a value or leave the key out",
            );
        }
        Ok(())
    }
}

fn string(v: &Json, path: &str) -> Result<String, DocumentError> {
    match v {
        Json::Str(s) => Ok(s.clone()),
        other => err(
            path,
            format!(
                "Input should be a valid string, found {}; write it as a JSON string",
                other.type_name()
            ),
        ),
    }
}

/// `Name`: `^[A-Za-z][A-Za-z0-9_]{0,31}$`.
pub fn is_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_alphabetic())
        && bytes.len() <= 32
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Pydantic's lax `float` from JSON: a number, a boolean or numeric text; finite (`allow_inf_nan=False`).
fn lax_float(v: &Json, path: &str) -> Result<f64, DocumentError> {
    let value = match v {
        Json::Int(i) => *i as f64,
        Json::Float(f) => *f,
        Json::Bool(b) => f64::from(u8::from(*b)),
        Json::Str(s) => match pyfmt::parse_float(s) {
            Some(f) => f,
            None => return err(path, "Input should be a valid number, unable to parse string as a number; write a number"),
        },
        other => return err(path, format!("Input should be a valid number, found {}; write a number", other.type_name())),
    };
    if !value.is_finite() {
        return err(
            path,
            "Input should be a finite number; write a finite number (not NaN or Infinity)",
        );
    }
    Ok(value)
}

/// Pydantic's lax `int` from JSON: an integer, a float without a fraction, a boolean or integer text.
fn lax_int(v: &Json, path: &str) -> Result<i64, DocumentError> {
    let whole = |f: f64| -> Result<i64, DocumentError> {
        if !f.is_finite() || f.fract() != 0.0 {
            return err(path, "Input should be a valid integer, got a number with a fractional part; write a whole number");
        }
        if f.abs() > 9.0e18 {
            return err(
                path,
                "Input should be a valid integer; write a whole number",
            );
        }
        Ok(f as i64)
    };
    match v {
        Json::Int(i) => i64::try_from(*i).or_else(|_| {
            err(
                path,
                "Input should be a valid integer; write a whole number",
            )
        }),
        Json::Float(f) => whole(*f),
        Json::Bool(b) => Ok(i64::from(*b)),
        Json::Str(s) => {
            let t = pyfmt::strip(s).replace('_', "");
            t.parse::<i64>().or_else(|_| err(path, "Input should be a valid integer, unable to parse string as an integer; write a whole number"))
        }
        other => err(
            path,
            format!(
                "Input should be a valid integer, found {}; write a whole number",
                other.type_name()
            ),
        ),
    }
}

/// Pydantic's lax `bool` from JSON.
fn lax_bool(v: &Json, path: &str) -> Result<bool, DocumentError> {
    match v {
        Json::Bool(b) => Ok(*b),
        Json::Int(0) => Ok(false),
        Json::Int(1) => Ok(true),
        Json::Float(f) if *f == 0.0 => Ok(false),
        Json::Float(f) if *f == 1.0 => Ok(true),
        Json::Str(s) => match s.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => err(
                path,
                "Input should be a valid boolean, unable to interpret input; write true or false",
            ),
        },
        _ => err(path, "Input should be a valid boolean; write true or false"),
    }
}

fn chars_between(text: &str, min: usize, max: usize, path: &str) -> Result<(), DocumentError> {
    let n = text.chars().count();
    if n < min {
        return err(
            path,
            format!("String should have at least {min} characters; write a longer value"),
        );
    }
    if n > max {
        return err(
            path,
            format!("String should have at most {max} characters; write a shorter value"),
        );
    }
    Ok(())
}

/// `contract._metric_space`.
fn metric_space(text: &str, path: &str) -> Result<String, DocumentError> {
    if ["sum", "avg", "min", "max"].contains(&text) || percentile_level(text).is_some() {
        return Ok(text.to_string());
    }
    err(
        path,
        format!(
            "unknown space {}; use sum, avg, min, max, or a percentile",
            pyfmt::str_repr(text)
        ),
    )
}

/// `contract._OUTER.match`: perEntity's across-entity reduction, `max()` or `p95()`. Python's `$`
/// also matches before one final newline.
fn outer_reduction(text: &str) -> bool {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let Some(func) = text.strip_suffix("()") else {
        return false;
    };
    ["max", "min", "avg", "sum", "count"].contains(&func) || percentile_level(func).is_some()
}

impl Monitor {
    /// Read a monitor document from JSON text.
    pub fn from_text(text: &str) -> Result<Monitor, DocumentError> {
        let value = Json::parse(text).map_err(|problem| DocumentError {
            path: String::new(),
            problem,
        })?;
        Monitor::from_json(&value)
    }

    /// Read a monitor document (`parse_document` for `kind: monitor`).
    pub fn from_json(value: &Json) -> Result<Monitor, DocumentError> {
        match value.get("kind") {
            Some(Json::Str(k)) if k == "monitor" => {}
            Some(Json::Str(k)) if k == "query" => return err("kind", "a query document isn't a monitor; this crate reads monitors only"),
            Some(_) => return err("kind", "Input tag doesn't match any of the expected tags 'monitor', 'query'; use one of the values listed"),
            None => return err("kind", "Unable to extract tag using discriminator 'kind'; add it"),
        }
        let f = Fields::new(
            value,
            "",
            &[
                "version",
                "kind",
                "queries",
                "traceOperators",
                "formulas",
                "window",
                "cadence",
                "mode",
                "detect",
                "policy",
                "presentation",
            ],
        )?;
        let version = match f
            .literal(
                "version",
                &["struct-condition/0", "struct-condition/1"],
                Some("struct-condition/1"),
            )?
            .as_str()
        {
            "struct-condition/0" => Version::V0,
            _ => Version::V1,
        };
        let queries = list(&f, "queries", 6, query)?;
        let trace_operators = list(&f, "traceOperators", 2, trace_operator)?;
        let formulas = list(&f, "formulas", 6, formula)?;
        let window = f.optional_duration("window")?;
        let cadence = f.literal("cadence", &CADENCES, Some("5m"))?;
        let mode = f.literal("mode", &["aggregate", "each_new_row"], Some("aggregate"))?;
        let detect = detect(f.required("detect")?, "detect")?;
        let policy = match f.raw("policy") {
            None | Some(Json::Null) => None,
            Some(Json::Str(s)) => Some(Policy::Text(s.clone())),
            Some(v @ Json::Object(items)) => {
                bounded_policy(v)?;
                Some(Policy::Object(items.clone()))
            }
            Some(other) => {
                return err(
                    "policy",
                    format!(
                        "expected an object or a string, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let presentation = match f.get("presentation") {
            None => None,
            Some(v) => Some(presentation(v, "presentation")?),
        };
        let monitor = Monitor {
            version,
            queries,
            trace_operators,
            formulas,
            window,
            cadence,
            mode,
            detect,
            policy,
            presentation,
        };
        monitor.check_names()?;
        Ok(monitor)
    }

    /// `Monitor._names`, without `_check_formula_groups` and `_check_leaf_groups` (they parse formulas).
    fn check_names(&self) -> Result<(), DocumentError> {
        let model = |e: ConditionError| DocumentError {
            path: e.path.clone(),
            problem: e.text().to_string(),
        };
        let names = self.names();
        let mut duplicates: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| names.iter().filter(|m| *m == n).count() > 1)
            .collect();
        duplicates.sort_unstable();
        duplicates.dedup();
        if !duplicates.is_empty() {
            let listed: Vec<String> = duplicates.iter().map(|n| pyfmt::str_repr(n)).collect();
            return Err(model(ConditionError::new(
                format!(
                    "names must be unique across queries, trace operators and formulas; {} repeats",
                    listed.join(", ")
                ),
                "rename one of them",
            )));
        }
        if let Some(q) = self.queries.iter().find(|q| q.top.is_some()) {
            return Err(model(ConditionError::at(
                format!("queries[{}].top", q.name),
                "a monitor checks every group, so its queries take no `top`",
                "remove `top`; it ranks the groups of a query document's time series",
            )));
        }
        if let Some(q) = self.queries.iter().find(|q| q.cursor.is_some()) {
            return Err(model(ConditionError::at(
                format!("queries[{}].cursor", q.name),
                "a monitor checks its whole window every time, so its queries take no `cursor`",
                "remove `cursor`; it continues a query document's raw or table result",
            )));
        }
        if matches!(self.detect, Detect::Composite { .. }) {
            return Ok(());
        }
        if self.queries.is_empty() {
            return Err(model(ConditionError::at(
                "queries",
                "a monitor needs at least one query",
                "add a query under `queries`",
            )));
        }
        for on in self.leaf_ons() {
            if !names.contains(&on) {
                return Err(model(ConditionError::at(
                    "detect.on",
                    format!(
                        "{} is not a query, trace operator or formula name",
                        pyfmt::str_repr(on)
                    ),
                    "set `on` to the name whose value is compared",
                )));
            }
        }
        if self.window.is_none() && self.queries.iter().any(|q| q.window.is_none()) {
            return Err(model(ConditionError::at(
                "window",
                "no window: the monitor has no `window` and some queries have none",
                "set \"window\" (e.g. \"15m\") on the monitor, or a `window` on every query",
            )));
        }
        let one_logs_query = self.queries.len() == 1
            && self
                .queries
                .first()
                .is_some_and(|q| q.signal == Signal::Logs);
        if self.mode == "each_new_row" && !one_logs_query {
            return Err(model(ConditionError::at(
                "mode",
                "each_new_row needs exactly one logs query",
                "use a single logs query with aggregation count(), or set mode to aggregate",
            )));
        }
        Ok(())
    }

    /// Every query, trace operator and formula name, in that order.
    pub fn names(&self) -> Vec<&str> {
        self.queries
            .iter()
            .map(|q| q.name.as_str())
            .chain(self.trace_operators.iter().map(|t| t.name.as_str()))
            .chain(self.formulas.iter().map(|f| f.name.as_str()))
            .collect()
    }

    /// The metric names the document's metrics queries read, in document order, each once. A
    /// cloud metric poll holds a check that reads a polled metric; Python
    /// matches the stored definition's text instead (`poll_progress.polled_pattern`), which also
    /// matches a polled name written as a quoted literal anywhere in the document.
    pub fn metric_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for m in self.queries.iter().filter_map(|q| q.metric.as_ref()) {
            if !names.contains(&m.metric) {
                names.push(m.metric.clone());
            }
        }
        names
    }

    /// The `on` of the detect, or of each leaf of `all`/`any` (none for a composite).
    pub fn leaf_ons(&self) -> Vec<&str> {
        match &self.detect {
            Detect::Threshold(l) => vec![&l.on],
            Detect::Anomaly(l) => vec![&l.on],
            Detect::Forecast(l) => vec![&l.on],
            Detect::Outlier(l) => vec![&l.on],
            Detect::Composite { .. } => vec![],
            Detect::Compound(c) => c.conditions.iter().map(Leaf::on).collect(),
        }
    }

    /// `dump_document`: defaults filled in, unset optional fields left out, Pydantic's key order.
    pub fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = vec![
            ("version", Json::Str(self.version.as_str().into())),
            ("kind", Json::Str("monitor".into())),
            (
                "queries",
                Json::Array(self.queries.iter().map(Query::dump).collect()),
            ),
            (
                "traceOperators",
                Json::Array(
                    self.trace_operators
                        .iter()
                        .map(TraceOperator::dump)
                        .collect(),
                ),
            ),
            (
                "formulas",
                Json::Array(self.formulas.iter().map(Formula::dump).collect()),
            ),
        ];
        if let Some(w) = &self.window {
            items.push(("window", Json::Str(w.text().into())));
        }
        items.push(("cadence", Json::Str(self.cadence.clone())));
        items.push(("mode", Json::Str(self.mode.clone())));
        items.push(("detect", self.detect.dump()));
        match &self.policy {
            Some(Policy::Object(o)) => items.push(("policy", Json::Object(o.clone()))),
            Some(Policy::Text(t)) => items.push(("policy", Json::Str(t.clone()))),
            None => {}
        }
        if let Some(p) = &self.presentation {
            items.push(("presentation", p.dump()));
        }
        object(items)
    }
}

fn list<T>(
    f: &Fields,
    key: &str,
    max: usize,
    read: fn(&Json, &str) -> Result<T, DocumentError>,
) -> Result<Vec<T>, DocumentError> {
    f.reject_unknown_none(key)?;
    let Some(v) = f.raw(key) else {
        return Ok(Vec::new());
    };
    let path = f.path(key);
    let Json::Array(items) = v else {
        return err(
            &path,
            format!(
                "expected a list, found {}; write it as a JSON list",
                v.type_name()
            ),
        );
    };
    if items.len() > max {
        return err(
            &path,
            format!("List should have at most {max} items; remove items to stay within the limit"),
        );
    }
    items
        .iter()
        .enumerate()
        .map(|(i, item)| read(item, &format!("{path}.{i}")))
        .collect()
}

fn query(v: &Json, path: &str) -> Result<Query, DocumentError> {
    let f = Fields::new(
        v,
        path,
        &[
            "name",
            "signal",
            "filter",
            "aggregation",
            "metric",
            "perEntity",
            "groupBy",
            "having",
            "window",
            "shift",
            "select",
            "order",
            "limit",
            "cursor",
            "top",
        ],
    )?;
    let name = f.name("name")?;
    let signal = match Signal::parse(&f.literal("signal", &["traces", "logs", "metrics"], None)?) {
        Some(s) => s,
        None => return err(&f.path("signal"), "use one of the values listed"),
    };
    let filter = f.optional_string("filter")?;
    let aggregation = f.optional_string("aggregation")?;
    let metric = match f.get("metric") {
        None => None,
        Some(m) => Some(metric_aggregation(m, &f.path("metric"))?),
    };
    let per_entity = match f.get("perEntity") {
        None => None,
        Some(p) => {
            let pf = Fields::new(p, &f.path("perEntity"), &["by", "aggregation"])?;
            let by = match pf.string_list("by", 1, 2)? {
                Some(by) => by,
                None => return err(&pf.path("by"), "Field required; add it"),
            };
            Some(PerEntity {
                by,
                aggregation: pf.string("aggregation")?,
            })
        }
    };
    f.reject_unknown_none("groupBy")?;
    let group_by = f.string_list("groupBy", 0, 4)?.unwrap_or_default();
    let having = f.optional_string("having")?;
    let window = f.optional_duration("window")?;
    let shift = f.optional_duration("shift")?;
    let select = match f.raw("select") {
        None | Some(Json::Null) => None,
        Some(_) => f.string_list("select", 0, usize::MAX)?,
    };
    let order = match f.get("order") {
        None => None,
        Some(Json::Array(items)) => Some(
            items
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    let of =
                        Fields::new(o, &format!("{}.{i}", f.path("order")), &["by", "direction"])?;
                    Ok(OrderBy {
                        by: of.string("by")?,
                        direction: of.literal("direction", &["asc", "desc"], Some("desc"))?,
                    })
                })
                .collect::<Result<Vec<_>, DocumentError>>()?,
        ),
        Some(other) => {
            return err(
                &f.path("order"),
                format!("expected a list, found {}", other.type_name()),
            )
        }
    };
    let limit = match f.get("limit") {
        None => None,
        Some(v) => {
            let n = lax_int(v, &f.path("limit"))?;
            if !(1..=1000).contains(&n) {
                return err(&f.path("limit"), "Input should be from 1 to 1000");
            }
            Some(n)
        }
    };
    let cursor = f.optional_string("cursor")?;
    if let Some(c) = &cursor {
        chars_between(c, 1, MAX_CURSOR_CHARS, &f.path("cursor"))?;
    }
    let top = match f.get("top") {
        None => None,
        Some(t) => {
            let tf = Fields::new(t, &f.path("top"), &["limit", "by", "other"])?;
            let limit = lax_int(tf.required("limit")?, &tf.path("limit"))?;
            if !(1..=MAX_TOP_GROUPS).contains(&limit) {
                return err(&tf.path("limit"), "Input should be from 1 to 100");
            }
            let by = tf.literal("by", &["avg", "max", "last"], None)?;
            let other = match tf.raw("other") {
                None => false,
                Some(v) => lax_bool(v, &tf.path("other"))?,
            };
            Some(SeriesTop { limit, by, other })
        }
    };
    let q = Query {
        name,
        signal,
        filter,
        aggregation,
        metric,
        per_entity,
        group_by,
        having,
        window,
        shift,
        select,
        order,
        limit,
        cursor,
        top,
        derived: std::sync::Arc::new(Vec::new()),
    };
    signal_shape(&q, path)?;
    Ok(q)
}

/// `Query._signal_shape`.
fn signal_shape(q: &Query, path: &str) -> Result<(), DocumentError> {
    let model = |e: ConditionError| DocumentError {
        path: path.to_string(),
        problem: e.text().to_string(),
    };
    if q.signal == Signal::Metrics {
        if q.metric.is_none() || q.aggregation.is_some() || q.per_entity.is_some() {
            return Err(model(ConditionError::new(
                "metrics queries use `metric`, not `aggregation` or `perEntity`",
                "write {\"metric\": {\"metric\": \"<name>\", \"time\": \"latest\", \"space\": \"max\"}} and remove aggregation/perEntity",
            )));
        }
    } else if q.metric.is_some() {
        return Err(model(ConditionError::new(
            "`metric` is only for signal metrics",
            "remove `metric` and use `aggregation` such as count(), or set signal to metrics",
        )));
    }
    if q.per_entity.is_some() && !q.aggregation.as_deref().is_some_and(outer_reduction) {
        return Err(model(ConditionError::new(
            "with perEntity, `aggregation` reduces across entities and takes no field",
            "use max(), min(), avg(), sum(), count() or a percentile such as p95() or p99.9()",
        )));
    }
    Ok(())
}

fn metric_aggregation(v: &Json, path: &str) -> Result<MetricAggregation, DocumentError> {
    let f = Fields::new(v, path, &["metric", "time", "space"])?;
    let metric = f.string("metric")?;
    let time = match f.raw("time") {
        None | Some(Json::Null) => None,
        Some(_) => MetricTime::parse(&f.literal(
            "time",
            &[
                "latest", "avg", "min", "max", "sum", "count", "increase", "rate",
            ],
            None,
        )?),
    };
    let space = metric_space(&f.string("space")?, &f.path("space"))?;
    Ok(MetricAggregation {
        metric,
        time,
        space,
    })
}

fn trace_operator(v: &Json, path: &str) -> Result<TraceOperator, DocumentError> {
    let f = Fields::new(v, path, &["name", "expression", "aggregation", "groupBy"])?;
    f.reject_unknown_none("groupBy")?;
    Ok(TraceOperator {
        name: f.name("name")?,
        expression: f.string("expression")?,
        aggregation: f.literal("aggregation", &["count()"], Some("count()"))?,
        group_by: f.string_list("groupBy", 0, 4)?.unwrap_or_default(),
    })
}

fn formula(v: &Json, path: &str) -> Result<Formula, DocumentError> {
    let f = Fields::new(v, path, &["name", "expression", "unit"])?;
    Ok(Formula {
        name: f.name("name")?,
        expression: f.string("expression")?,
        unit: f.literal("unit", &UNITS, None)?,
    })
}

fn kind_of(v: &Json, path: &str, allowed: &[&str]) -> Result<String, DocumentError> {
    match v.get("kind") {
        None => err(
            &join(path, "kind"),
            "`kind` is missing; add it: one of the kinds in the guide",
        ),
        Some(Json::Str(k)) if allowed.contains(&k.as_str()) => Ok(k.clone()),
        Some(_) => err(
            &join(path, "kind"),
            format!(
                "Input tag doesn't match any of the expected tags {}; use one of the values listed",
                allowed.join(", ")
            ),
        ),
    }
}

fn detect(v: &Json, path: &str) -> Result<Detect, DocumentError> {
    let kind = kind_of(
        v,
        path,
        &[
            "threshold",
            "anomaly",
            "forecast",
            "outlier",
            "composite",
            "all",
            "any",
        ],
    )?;
    Ok(match kind.as_str() {
        "composite" => {
            let f = Fields::new(v, path, &["kind", "expression"])?;
            Detect::Composite {
                expression: f.string("expression")?,
            }
        }
        "all" | "any" => {
            let f = Fields::new(v, path, &["kind", "conditions"])?;
            let p = f.path("conditions");
            let Json::Array(items) = f.required("conditions")? else {
                return err(&p, "expected a list; write it as a JSON list");
            };
            if items.len() < 2 {
                return err(
                    &p,
                    "List should have at least 2 items; add items to reach the minimum",
                );
            }
            if items.len() > 4 {
                return err(
                    &p,
                    "List should have at most 4 items; remove items to stay within the limit",
                );
            }
            let conditions = items
                .iter()
                .enumerate()
                .map(|(i, l)| leaf(l, &format!("{p}.{i}")))
                .collect::<Result<Vec<_>, _>>()?;
            Detect::Compound(Compound {
                kind: if kind == "all" {
                    CompoundKind::All
                } else {
                    CompoundKind::Any
                },
                conditions,
            })
        }
        _ => match leaf(v, path)? {
            Leaf::Threshold(l) => Detect::Threshold(l),
            Leaf::Anomaly(l) => Detect::Anomaly(l),
            Leaf::Forecast(l) => Detect::Forecast(l),
            Leaf::Outlier(l) => Detect::Outlier(l),
        },
    })
}

fn leaf(v: &Json, path: &str) -> Result<Leaf, DocumentError> {
    let kind = kind_of(v, path, &["threshold", "anomaly", "forecast", "outlier"])?;
    Ok(match kind.as_str() {
        "threshold" => {
            let f = Fields::new(v, path, &["kind", "on", "op", "value", "minShareOfGroups"])?;
            let op =
                Comparator::parse(&f.literal("op", &[">", ">=", "<", "<=", "==", "!="], None)?);
            let min_share_of_groups = f.optional_float("minShareOfGroups")?;
            if let Some(m) = min_share_of_groups {
                if !(m > 0.0 && m <= 1.0) {
                    return err(
                        &f.path("minShareOfGroups"),
                        "Input should be greater than 0 and at most 1",
                    );
                }
            }
            Leaf::Threshold(Threshold {
                on: f.name("on")?,
                op: op.unwrap_or(Comparator::Gt),
                value: f.float("value", None)?,
                min_share_of_groups,
            })
        }
        "anomaly" => {
            let f = Fields::new(
                v,
                path,
                &["kind", "on", "direction", "sensitivity", "trigger"],
            )?;
            let on = f.name("on")?;
            let direction = f.literal("direction", &["above", "below", "both"], None)?;
            let sensitivity = f.float("sensitivity", Some(3.0))?;
            if !(1.0..=6.0).contains(&sensitivity) {
                return err(&f.path("sensitivity"), "Input should be from 1 to 6");
            }
            let trigger = match f.raw("trigger") {
                None => AnomalyTrigger {
                    share: 0.8,
                    within: Duration {
                        text: "15m".into(),
                        seconds: 900,
                    },
                },
                Some(t) => {
                    let tf = Fields::new(t, &f.path("trigger"), &["share", "within"])?;
                    let share = tf.float("share", Some(0.8))?;
                    if !(share > 0.0 && share <= 1.0) {
                        return err(
                            &tf.path("share"),
                            "Input should be greater than 0 and at most 1",
                        );
                    }
                    let within =
                        match tf.raw("within") {
                            None => Duration {
                                text: "15m".into(),
                                seconds: 900,
                            },
                            Some(w) => Duration::parse(&string(w, &tf.path("within"))?).map_err(
                                |problem| DocumentError {
                                    path: tf.path("within"),
                                    problem,
                                },
                            )?,
                        };
                    AnomalyTrigger { share, within }
                }
            };
            Leaf::Anomaly(Anomaly {
                on,
                direction,
                sensitivity,
                trigger,
            })
        }
        "forecast" => {
            let f = Fields::new(v, path, &["kind", "on", "method", "horizon", "op", "value"])?;
            let on = f.name("on")?;
            let method = f.literal("method", &["linear", "seasonal"], None)?;
            let horizon =
                Duration::parse(&f.string("horizon")?).map_err(|problem| DocumentError {
                    path: f.path("horizon"),
                    problem,
                })?;
            let op =
                Comparator::parse(&f.literal("op", &[">", ">=", "<", "<=", "==", "!="], None)?)
                    .unwrap_or(Comparator::Gt);
            Leaf::Forecast(Forecast {
                on,
                method,
                horizon,
                op,
                value: f.float("value", None)?,
            })
        }
        _ => {
            let f = Fields::new(v, path, &["kind", "on", "method", "tolerance"])?;
            let on = f.name("on")?;
            let method = f.literal("method", &["mad", "dbscan"], Some("mad"))?;
            let tolerance = f.float("tolerance", None)?;
            if tolerance <= 0.0 {
                return err(&f.path("tolerance"), "Input should be greater than 0");
            }
            Leaf::Outlier(Outlier {
                on,
                method,
                tolerance,
            })
        }
    })
}

/// `contract._bounded_policy`: at most `MAX_POLICY_DEPTH` levels, numbers finite.
fn bounded_policy(v: &Json) -> Result<(), DocumentError> {
    let mut stack: Vec<(&Json, usize)> = vec![(v, 1)];
    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_POLICY_DEPTH {
            return err(
                "policy",
                format!("policy is nested more than {MAX_POLICY_DEPTH} levels deep; write lifecycle wishes as text, e.g. \"wait 5 minutes before firing\""),
            );
        }
        let children: Vec<&Json> = match current {
            Json::Object(items) => items.iter().map(|(_, c)| c).collect(),
            Json::Array(items) => items.iter().collect(),
            _ => Vec::new(),
        };
        for child in children {
            if let Json::Float(x) = child {
                if !x.is_finite() {
                    return err("policy", "policy holds a number that isn't finite; write a finite number (not NaN or Infinity)");
                }
            }
            if matches!(child, Json::Object(_) | Json::Array(_)) {
                stack.push((child, depth.saturating_add(1)));
            }
        }
    }
    Ok(())
}

fn presentation(v: &Json, path: &str) -> Result<Presentation, DocumentError> {
    let f = Fields::new(
        v,
        path,
        &[
            "headline",
            "headlines",
            "resolvedHeadline",
            "detail",
            "note",
            "links",
            "groupNoun",
            "subject",
        ],
    )?;
    let bounded = |key: &str, max: usize| -> Result<Option<String>, DocumentError> {
        let s = f.optional_string(key)?;
        if let Some(text) = &s {
            chars_between(text, 1, max, &f.path(key))?;
        }
        Ok(s)
    };
    let headline = bounded("headline", HEADLINE_MAX)?;
    let headlines = match f.get("headlines") {
        None => None,
        Some(Json::Object(items)) => {
            if items.len() > 4 {
                return err(
                    &f.path("headlines"),
                    "Dictionary should have at most 4 items; remove items to stay within the limit",
                );
            }
            let mut out = Vec::new();
            for (k, h) in items {
                let p = format!("{}.{k}", f.path("headlines"));
                if !is_name(k) {
                    return err(&p, "start with a letter and use only letters, digits and _ (at most 32 characters)");
                }
                let text = string(h, &p)?;
                chars_between(&text, 1, HEADLINE_MAX, &p)?;
                out.push((k.clone(), text));
            }
            Some(out)
        }
        Some(other) => {
            return err(
                &f.path("headlines"),
                format!("expected an object, found {}", other.type_name()),
            )
        }
    };
    let resolved_headline = bounded("resolvedHeadline", HEADLINE_MAX)?;
    let detail = bounded("detail", DETAIL_MAX)?;
    let note = bounded("note", NOTE_MAX)?;
    let links = match f.get("links") {
        None => None,
        Some(Json::Array(items)) => {
            if items.len() > MAX_LINKS {
                return err(
                    &f.path("links"),
                    format!("List should have at most {MAX_LINKS} items; remove items to stay within the limit"),
                );
            }
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let lp = format!("{}.{idx}", f.path("links"));
                let lf = Fields::new(item, &lp, &["label", "url"])?;
                let label = lf.string("label")?;
                chars_between(&label, 1, LINK_LABEL_MAX, &lf.path("label"))?;
                let url = lf.string("url")?;
                chars_between(&url, 1, LINK_URL_MAX, &lf.path("url"))?;
                out.push(PresentationLink { label, url });
            }
            Some(out)
        }
        Some(other) => {
            return err(
                &f.path("links"),
                format!(
                    "expected a list, found {}; write it as a JSON list",
                    other.type_name()
                ),
            )
        }
    };
    Ok(Presentation {
        headline,
        headlines,
        resolved_headline,
        detail,
        note,
        links,
        group_noun: bounded("groupNoun", GROUP_NOUN_MAX)?,
        subject: bounded("subject", SUBJECT_MAX)?,
    })
}

// --------------------------------------------------------------------------- dumping

fn strings(items: &[String]) -> Json {
    Json::Array(items.iter().map(|s| Json::Str(s.clone())).collect())
}

impl Query {
    pub fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = vec![
            ("name", Json::Str(self.name.clone())),
            ("signal", Json::Str(self.signal.as_str().into())),
        ];
        if let Some(v) = &self.filter {
            items.push(("filter", Json::Str(v.clone())));
        }
        if let Some(v) = &self.aggregation {
            items.push(("aggregation", Json::Str(v.clone())));
        }
        if let Some(m) = &self.metric {
            let mut mi: Vec<(&str, Json)> = vec![("metric", Json::Str(m.metric.clone()))];
            if let Some(t) = m.time {
                mi.push(("time", Json::Str(t.as_str().into())));
            }
            mi.push(("space", Json::Str(m.space.clone())));
            items.push(("metric", object(mi)));
        }
        if let Some(p) = &self.per_entity {
            items.push((
                "perEntity",
                object(vec![
                    ("by", strings(&p.by)),
                    ("aggregation", Json::Str(p.aggregation.clone())),
                ]),
            ));
        }
        items.push(("groupBy", strings(&self.group_by)));
        if let Some(v) = &self.having {
            items.push(("having", Json::Str(v.clone())));
        }
        if let Some(v) = &self.window {
            items.push(("window", Json::Str(v.text().into())));
        }
        if let Some(v) = &self.shift {
            items.push(("shift", Json::Str(v.text().into())));
        }
        if let Some(v) = &self.select {
            items.push(("select", strings(v)));
        }
        if let Some(v) = &self.order {
            items.push((
                "order",
                Json::Array(
                    v.iter()
                        .map(|o| {
                            object(vec![
                                ("by", Json::Str(o.by.clone())),
                                ("direction", Json::Str(o.direction.clone())),
                            ])
                        })
                        .collect(),
                ),
            ));
        }
        if let Some(v) = self.limit {
            items.push(("limit", Json::Int(i128::from(v))));
        }
        if let Some(v) = &self.cursor {
            items.push(("cursor", Json::Str(v.clone())));
        }
        if let Some(t) = &self.top {
            items.push((
                "top",
                object(vec![
                    ("limit", Json::Int(i128::from(t.limit))),
                    ("by", Json::Str(t.by.clone())),
                    ("other", Json::Bool(t.other)),
                ]),
            ));
        }
        object(items)
    }
}

impl TraceOperator {
    fn dump(&self) -> Json {
        object(vec![
            ("name", Json::Str(self.name.clone())),
            ("expression", Json::Str(self.expression.clone())),
            ("aggregation", Json::Str(self.aggregation.clone())),
            ("groupBy", strings(&self.group_by)),
        ])
    }
}

impl Formula {
    fn dump(&self) -> Json {
        object(vec![
            ("name", Json::Str(self.name.clone())),
            ("expression", Json::Str(self.expression.clone())),
            ("unit", Json::Str(self.unit.clone())),
        ])
    }
}

impl Leaf {
    fn dump(&self) -> Json {
        match self {
            Leaf::Threshold(l) => {
                let mut items: Vec<(&str, Json)> = vec![
                    ("kind", Json::Str("threshold".into())),
                    ("on", Json::Str(l.on.clone())),
                    ("op", Json::Str(l.op.as_str().into())),
                    ("value", Json::Float(l.value)),
                ];
                if let Some(m) = l.min_share_of_groups {
                    items.push(("minShareOfGroups", Json::Float(m)));
                }
                object(items)
            }
            Leaf::Anomaly(l) => object(vec![
                ("kind", Json::Str("anomaly".into())),
                ("on", Json::Str(l.on.clone())),
                ("direction", Json::Str(l.direction.clone())),
                ("sensitivity", Json::Float(l.sensitivity)),
                (
                    "trigger",
                    object(vec![
                        ("share", Json::Float(l.trigger.share)),
                        ("within", Json::Str(l.trigger.within.text().into())),
                    ]),
                ),
            ]),
            Leaf::Forecast(l) => object(vec![
                ("kind", Json::Str("forecast".into())),
                ("on", Json::Str(l.on.clone())),
                ("method", Json::Str(l.method.clone())),
                ("horizon", Json::Str(l.horizon.text().into())),
                ("op", Json::Str(l.op.as_str().into())),
                ("value", Json::Float(l.value)),
            ]),
            Leaf::Outlier(l) => object(vec![
                ("kind", Json::Str("outlier".into())),
                ("on", Json::Str(l.on.clone())),
                ("method", Json::Str(l.method.clone())),
                ("tolerance", Json::Float(l.tolerance)),
            ]),
        }
    }
}

impl Detect {
    fn dump(&self) -> Json {
        match self {
            Detect::Threshold(l) => Leaf::Threshold(l.clone()).dump(),
            Detect::Anomaly(l) => Leaf::Anomaly(l.clone()).dump(),
            Detect::Forecast(l) => Leaf::Forecast(l.clone()).dump(),
            Detect::Outlier(l) => Leaf::Outlier(l.clone()).dump(),
            Detect::Composite { expression } => object(vec![
                ("kind", Json::Str("composite".into())),
                ("expression", Json::Str(expression.clone())),
            ]),
            Detect::Compound(c) => object(vec![
                ("kind", Json::Str(c.kind.as_str().into())),
                (
                    "conditions",
                    Json::Array(c.conditions.iter().map(Leaf::dump).collect()),
                ),
            ]),
        }
    }
}

impl Presentation {
    fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = Vec::new();
        if let Some(h) = &self.headline {
            items.push(("headline", Json::Str(h.clone())));
        }
        if let Some(hs) = &self.headlines {
            items.push((
                "headlines",
                Json::Object(
                    hs.iter()
                        .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                        .collect(),
                ),
            ));
        }
        if let Some(r) = &self.resolved_headline {
            items.push(("resolvedHeadline", Json::Str(r.clone())));
        }
        if let Some(d) = &self.detail {
            items.push(("detail", Json::Str(d.clone())));
        }
        if let Some(n) = &self.note {
            items.push(("note", Json::Str(n.clone())));
        }
        if let Some(ls) = &self.links {
            items.push((
                "links",
                Json::Array(
                    ls.iter()
                        .map(|l| {
                            object(vec![
                                ("label", Json::Str(l.label.clone())),
                                ("url", Json::Str(l.url.clone())),
                            ])
                        })
                        .collect(),
                ),
            ));
        }
        if let Some(g) = &self.group_noun {
            items.push(("groupNoun", Json::Str(g.clone())));
        }
        if let Some(s) = &self.subject {
            items.push(("subject", Json::Str(s.clone())));
        }
        object(items)
    }
}

// --------------------------------------------------------------------------- query documents

/// `contract.DEPLOYMENT_ID_PATTERN`'s length: a UUID's 36 characters.
pub const DEPLOYMENT_ID_LEN: usize = 36;
/// `contract.MAX_DEPLOYMENT_NTH`.
pub const MAX_DEPLOYMENT_NTH: i64 = 100;
/// `contract.MIN_DISTRIBUTION_BUCKETS`.
pub const MIN_DISTRIBUTION_BUCKETS: i64 = 2;
/// `contract.MAX_DISTRIBUTION_BUCKETS`.
pub const MAX_DISTRIBUTION_BUCKETS: i64 = 100;
/// `contract.MAX_HEATMAP_STEPS`.
pub const MAX_HEATMAP_STEPS: i64 = 1500;
/// `contract.MAX_HEATMAP_CELLS`.
pub const MAX_HEATMAP_CELLS: i64 = 60_000;
/// `contract.DEFAULT_FIELDS_VALUES`.
pub const DEFAULT_FIELDS_VALUES: i64 = 10;
/// `contract.MAX_TRACE_ID_CHARS`.
pub const MAX_TRACE_ID_CHARS: usize = 128;
/// `derived.MAX_DERIVED`, `MAX_PATTERN_CHARS`, `MAX_MAP_ENTRIES`, `MAX_MAP_TEXT`, `TEMPLATE_VERSION`.
pub const MAX_DERIVED: usize = 8;
const MAX_PATTERN_CHARS: usize = 256;
const MAX_MAP_ENTRIES: usize = 200;
const MAX_MAP_TEXT: usize = 128;
pub const TEMPLATE_VERSION: i64 = 1;

/// `QueryDoc.result`: the result shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultKind {
    Scalar,
    TimeSeries,
    Table,
    Raw,
    Trace,
    TraceSummary,
    Distribution,
    Fields,
}

impl ResultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultKind::Scalar => "scalar",
            ResultKind::TimeSeries => "time_series",
            ResultKind::Table => "table",
            ResultKind::Raw => "raw",
            ResultKind::Trace => "trace",
            ResultKind::TraceSummary => "trace_summary",
            ResultKind::Distribution => "distribution",
            ResultKind::Fields => "fields",
        }
    }

    fn parse(text: &str) -> Option<ResultKind> {
        Some(match text {
            "scalar" => ResultKind::Scalar,
            "time_series" => ResultKind::TimeSeries,
            "table" => ResultKind::Table,
            "raw" => ResultKind::Raw,
            "trace" => ResultKind::Trace,
            "trace_summary" => ResultKind::TraceSummary,
            "distribution" => ResultKind::Distribution,
            "fields" => ResultKind::Fields,
            _ => return None,
        })
    }
}

/// An aware time of a document (`AwareDatetime`): the instant, and the UTC offset it was written
/// with, which Pydantic's dump keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AwareTime {
    pub instant: crate::time::Timestamp,
    /// Seconds east of UTC.
    pub offset_seconds: i32,
}

/// speedate's `MS_WATERSHED`: a Unix timestamp past this size counts milliseconds.
const MS_WATERSHED: i64 = 20_000_000_000;
/// speedate's `UNIX_0000` and `UNIX_9999`: the seconds of 0000-01-01T00:00:00 and of
/// 9999-12-31T23:59:59.
const UNIX_0000: i64 = -62_167_219_200;
const UNIX_9999: i64 = 253_402_300_799;
/// The seconds of 0001-01-01T00:00:00, the first time Python's `datetime` holds.
const UNIX_0001: i64 = -62_135_596_800;

/// speedate 0.17's `DateTime::from_timestamp_with_config` with the `Infer` unit, as pydantic-core
/// 2.46's `int_as_datetime` calls it: `timestamp` counts seconds, or milliseconds past
/// [`MS_WATERSHED`] either way from 0, plus `micros`; then Python's `datetime`, which has no year 0.
/// The instant in microseconds, or the error's words (speedate's own, or Python's).
fn unix_micros(timestamp: i64, micros: u32) -> Result<i64, &'static str> {
    const TOO_SMALL: &str = "dates before 0000 are not supported as unix timestamps";
    const TOO_LARGE: &str = "dates after 9999 are not supported as unix timestamps";
    const TIME_TOO_LARGE: &str = "numeric times may not exceed 86,399 seconds";
    // `timestamp_watershed`.
    let size = timestamp.checked_abs().ok_or(TOO_SMALL)?;
    let (mut second, extra) = if size <= MS_WATERSHED {
        (timestamp, 0)
    } else {
        let (mut second, mut extra) = (timestamp / 1_000, (timestamp % 1_000) * 1_000);
        if extra < 0 {
            second -= 1;
            extra += 1_000_000;
        }
        (second, u32::try_from(extra).map_err(|_| TIME_TOO_LARGE)?)
    };
    let mut total = micros.checked_add(extra).ok_or(TIME_TOO_LARGE)?;
    if total >= 1_000_000 {
        second = second
            .checked_add(i64::from(total / 1_000_000))
            .ok_or(TIME_TOO_LARGE)?;
        total %= 1_000_000;
    }
    // `Date::from_timestamp_calc`.
    if second < UNIX_0000 {
        return Err(TOO_SMALL);
    }
    if second > UNIX_9999 {
        return Err(TOO_LARGE);
    }
    // Python's `datetime(0, ...)`, which pydantic-core raises as the datetime's parsing error.
    if second < UNIX_0001 {
        return Err("year 0 is out of range");
    }
    Ok(second * 1_000_000 + i64::from(total))
}

/// speedate's `DateTime::from_float_with_config` with the `Infer` unit, as pydantic-core's
/// `float_as_datetime` calls it: the fraction's size in microseconds (thousandths of a millisecond
/// past [`MS_WATERSHED`]), rounded, added to the floor.
fn float_unix_micros(timestamp: f64) -> Result<i64, &'static str> {
    if timestamp.is_nan() {
        return Err("NaN values not permitted");
    }
    let fraction = if timestamp.abs() <= MS_WATERSHED as f64 {
        timestamp.fract().abs() * 1_000_000.0
    } else {
        timestamp.fract().abs() * 1_000.0
    };
    // Rust's casts, as speedate's: a float past `i64` saturates.
    unix_micros(timestamp.floor() as i64, fraction.round() as u32)
}

impl AwareTime {
    /// A Unix timestamp as Pydantic reads one into an `AwareDatetime` (pydantic-core's
    /// `validate_datetime` in lax mode): a whole number that fits `i64` with `int_as_datetime`, any
    /// other number as Python's `float()` of it with `float_as_datetime`, in UTC. `None` for a value
    /// that isn't a number; `Err` with the words Pydantic gives after "Input should be a valid
    /// datetime, ".
    pub fn from_unix(v: &Json) -> Option<Result<AwareTime, &'static str>> {
        let micros = match v {
            Json::Int(i) => match i64::try_from(*i) {
                Ok(whole) => unix_micros(whole, 0),
                // Past `i64`, `float()` of it, which no time reaches.
                Err(_) => float_unix_micros(*i as f64),
            },
            Json::Float(f) => float_unix_micros(*f),
            _ => return None,
        };
        // Every instant `unix_micros` gives is one `datetime` holds, as `Timestamp` does.
        Some(micros.and_then(|micros| {
            crate::time::Timestamp::from_unix_micros(micros)
                .map(|instant| AwareTime {
                    instant,
                    offset_seconds: 0,
                })
                .ok_or("dates after 9999 are not supported as unix timestamps")
        }))
    }

    /// Read ISO 8601 text with a UTC offset, as Pydantic reads it: a `T`, `t` or space between date
    /// and time, minutes with or without seconds, a fraction after `.` or `,` (cut to microseconds),
    /// and `Z`, `z`, `±HH:MM` or `±HHMM`. A naive time is refused (as Pydantic's "should have timezone
    /// info"). A Unix timestamp (a JSON number) is read as Pydantic reads one ([`AwareTime::from_unix`]).
    fn parse(v: &Json, path: &str) -> Result<AwareTime, DocumentError> {
        if let Some(read) = AwareTime::from_unix(v) {
            return read.or_else(|error| {
                err(
                    path,
                    format!("Input should be a valid datetime, {error}; write an ISO-8601 time such as 2026-10-28T10:00:00Z"),
                )
            });
        }
        let text = match v {
            Json::Str(s) => s.as_str(),
            other => {
                return err(
                    path,
                    format!(
                        "Input should be a valid datetime, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let bad = || {
            DocumentError {
            path: path.to_string(),
            problem: "Input should be a valid datetime; write an ISO-8601 time such as 2026-10-28T10:00:00Z".into(),
        }
        };
        let chars: Vec<char> = text.chars().collect();
        let digits = |from: usize, len: usize| -> Option<u32> {
            let part = chars.get(from..from + len)?;
            part.iter()
                .try_fold(0u32, |n, c| Some(n * 10 + c.to_digit(10)?))
        };
        let year = digits(0, 4).ok_or_else(bad)?;
        if chars.get(4) != Some(&'-') || chars.get(7) != Some(&'-') {
            return Err(bad());
        }
        let month = digits(5, 2).ok_or_else(bad)?;
        let day = digits(8, 2).ok_or_else(bad)?;
        if chars.len() == 10 {
            return err(
                path,
                "Input should have timezone info; add Z or an offset such as +02:00",
            );
        }
        if !matches!(chars.get(10), Some('T' | 't' | ' ')) || chars.get(13) != Some(&':') {
            return Err(bad());
        }
        let hour = digits(11, 2).ok_or_else(bad)?;
        let minute = digits(14, 2).ok_or_else(bad)?;
        let mut i = 16;
        let mut second = 0;
        let mut micro = 0u32;
        if chars.get(i) == Some(&':') {
            second = digits(17, 2).ok_or_else(bad)?;
            i = 19;
            if matches!(chars.get(i), Some('.' | ',')) {
                i += 1;
                let start = i;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                if i == start {
                    return Err(bad());
                }
                let mut fraction: String =
                    chars.get(start..i).unwrap_or(&[]).iter().take(6).collect();
                while fraction.len() < 6 {
                    fraction.push('0');
                }
                micro = fraction.parse().map_err(|_| bad())?;
            }
        }
        let offset_seconds: i32 = match chars.get(i..).unwrap_or(&[]) {
            [] => {
                return err(
                    path,
                    "Input should have timezone info; add Z or an offset such as +02:00",
                )
            }
            ['Z' | 'z'] => 0,
            [sign @ ('+' | '-'), rest @ ..] => {
                let (h, m) = match rest {
                    [a, b, ':', c, d] | [a, b, c, d] => (
                        a.to_digit(10).zip(b.to_digit(10)).map(|(a, b)| a * 10 + b),
                        c.to_digit(10).zip(d.to_digit(10)).map(|(c, d)| c * 10 + d),
                    ),
                    _ => (None, None),
                };
                let (Some(h), Some(m)) = (h, m) else {
                    return Err(bad());
                };
                if h > 23 || m > 59 {
                    return Err(bad());
                }
                let seconds = i32::try_from(h * 3600 + m * 60).map_err(|_| bad())?;
                if *sign == '-' {
                    -seconds
                } else {
                    seconds
                }
            }
            _ => return Err(bad()),
        };
        let local = crate::time::Timestamp::from_civil(
            i64::from(year),
            month,
            day,
            hour,
            minute,
            second,
            micro,
        )
        .ok_or_else(bad)?;
        let instant = local
            .minus_seconds(i64::from(offset_seconds))
            .ok_or_else(bad)?;
        Ok(AwareTime {
            instant,
            offset_seconds,
        })
    }

    /// Pydantic's JSON form: the local time, `.ffffff` when its microsecond isn't 0, then `Z` for UTC
    /// or `±HH:MM`.
    pub fn dump(&self) -> String {
        let local = self
            .instant
            .plus_micros(i64::from(self.offset_seconds) * 1_000_000)
            .unwrap_or(self.instant);
        let (y, mo, d, h, mi, s, us) = local.civil();
        let fraction = if us == 0 {
            String::new()
        } else {
            format!(".{us:06}")
        };
        let zone = if self.offset_seconds == 0 {
            "Z".to_string()
        } else {
            let sign = if self.offset_seconds < 0 { '-' } else { '+' };
            let a = self.offset_seconds.unsigned_abs();
            format!("{sign}{:02}:{:02}", a / 3600, a / 60 % 60)
        };
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}{fraction}{zone}")
    }
}

/// `contract.DeploymentRef`: one of the recorded deployments, by `id`, or the `nth` most recent
/// successful one of `repository` to `environment`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeploymentRef {
    pub id: Option<String>,
    pub repository: Option<String>,
    pub environment: Option<String>,
    pub nth: Option<i64>,
}

impl DeploymentRef {
    fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = Vec::new();
        for (key, value) in [
            ("id", &self.id),
            ("repository", &self.repository),
            ("environment", &self.environment),
        ] {
            if let Some(v) = value {
                items.push((key, Json::Str(v.clone())));
            }
        }
        if let Some(n) = self.nth {
            items.push(("nth", Json::Int(i128::from(n))));
        }
        object(items)
    }
}

/// `contract.Range`: `last`; `start` and `end`; or `deployment` with `before`, `after` or both.
#[derive(Clone, Debug, PartialEq)]
pub struct Range {
    pub last: Option<Duration>,
    pub start: Option<AwareTime>,
    pub end: Option<AwareTime>,
    pub deployment: Option<DeploymentRef>,
    pub before: Option<Duration>,
    pub after: Option<Duration>,
}

impl Range {
    fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = Vec::new();
        if let Some(v) = &self.last {
            items.push(("last", Json::Str(v.text().into())));
        }
        if let Some(v) = &self.start {
            items.push(("start", Json::Str(v.dump())));
        }
        if let Some(v) = &self.end {
            items.push(("end", Json::Str(v.dump())));
        }
        if let Some(v) = &self.deployment {
            items.push(("deployment", v.dump()));
        }
        if let Some(v) = &self.before {
            items.push(("before", Json::Str(v.text().into())));
        }
        if let Some(v) = &self.after {
            items.push(("after", Json::Str(v.text().into())));
        }
        object(items)
    }
}

/// A derived field's function (`contract.Extract`, `Lookup`, `Template`).
#[derive(Clone, Debug, PartialEq)]
pub enum DerivedKind {
    /// The text of the pattern's one capture group in the field's first match.
    Extract { pattern: String },
    /// The field's text looked up in `values`; anything else reads `default`, or itself.
    Map {
        values: Vec<(String, String)>,
        default: Option<String>,
    },
    /// The field's text with its variable parts masked by `derived.TEMPLATE_RULES[version]`.
    Template { version: i64 },
}

/// A derived field a query document declares (`derived`): text computed from one field
/// of each row, named `#name`.
#[derive(Clone, Debug, PartialEq)]
pub struct Derived {
    pub name: String,
    pub signal: Signal,
    pub field: String,
    pub kind: DerivedKind,
}

impl Derived {
    fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = vec![
            ("name", Json::Str(self.name.clone())),
            ("signal", Json::Str(self.signal.as_str().into())),
            ("field", Json::Str(self.field.clone())),
        ];
        match &self.kind {
            DerivedKind::Extract { pattern } => {
                items.push(("kind", Json::Str("extract".into())));
                items.push(("pattern", Json::Str(pattern.clone())));
            }
            DerivedKind::Map { values, default } => {
                items.push(("kind", Json::Str("map".into())));
                items.push((
                    "values",
                    Json::Object(
                        values
                            .iter()
                            .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                            .collect(),
                    ),
                ));
                if let Some(d) = default {
                    items.push(("default", Json::Str(d.clone())));
                }
            }
            DerivedKind::Template { version } => {
                items.push(("kind", Json::Str("template".into())));
                items.push(("version", Json::Int(i128::from(*version))));
            }
        }
        object(items)
    }
}

/// `QueryDoc.output`: one name or several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    One(String),
    Many(Vec<String>),
}

/// `contract.QueryDoc`: the same core as a monitor, over a time range, returning one result shape.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryDoc {
    pub version: Version,
    pub queries: Vec<Query>,
    pub trace_operators: Vec<TraceOperator>,
    pub formulas: Vec<Formula>,
    pub derived: Vec<Derived>,
    pub range: Range,
    pub result: ResultKind,
    pub output: Option<Output>,
    pub step: Option<Duration>,
    pub trace_id: Option<String>,
    pub field: Option<String>,
    pub buckets: Option<i64>,
    /// `"log"` or none.
    pub scale: Option<String>,
    /// `"traces"` or none.
    pub count: Option<String>,
}

impl QueryDoc {
    /// Read a query document from JSON text.
    pub fn from_text(text: &str) -> Result<QueryDoc, DocumentError> {
        let value = Json::parse(text).map_err(|problem| DocumentError {
            path: String::new(),
            problem,
        })?;
        QueryDoc::from_json(&value)
    }

    /// Read a query document (`parse_document` for `kind: query`): the JSON types, literals, bounds and
    /// unknown keys as Pydantic checks them, and the model validators that need no parser
    /// (`QueryDoc._shape` without `_check_formula_groups`, `Range`, `DeploymentRef`, the derived
    /// fields' declarations without `derived.check_pattern`). What `validate_condition` checks beyond
    /// the models is the caller's (the API validates documents before running them).
    pub fn from_json(value: &Json) -> Result<QueryDoc, DocumentError> {
        let doc = QueryDoc::from_json_fields(value)?;
        doc.shape().map_err(|e| DocumentError {
            path: e.path.clone(),
            problem: e.text().to_string(),
        })?;
        Ok(doc)
    }

    /// [`QueryDoc::from_json`] without the model's own validator (`QueryDoc._shape`): what its
    /// fields' checks accept. Run [`QueryDoc::check_names`], the formulas' group check and
    /// [`QueryDoc::check_shape`] after, in that order, as the validator does.
    pub fn from_json_fields(value: &Json) -> Result<QueryDoc, DocumentError> {
        match value.get("kind") {
            Some(Json::Str(k)) if k == "query" => {}
            Some(Json::Str(k)) if k == "monitor" => return err("kind", "a monitor isn't a query document; read it with Monitor::from_json"),
            Some(_) => return err("kind", "Input tag doesn't match any of the expected tags 'monitor', 'query'; use one of the values listed"),
            None => return err("kind", "Unable to extract tag using discriminator 'kind'; add it"),
        }
        let f = Fields::new(
            value,
            "",
            &[
                "version",
                "kind",
                "queries",
                "traceOperators",
                "formulas",
                "derived",
                "range",
                "result",
                "output",
                "step",
                "traceId",
                "field",
                "buckets",
                "scale",
                "count",
            ],
        )?;
        let version = match f
            .literal(
                "version",
                &["struct-condition/0", "struct-condition/1"],
                Some("struct-condition/1"),
            )?
            .as_str()
        {
            "struct-condition/0" => Version::V0,
            _ => Version::V1,
        };
        let mut queries = list(&f, "queries", 6, query)?;
        let trace_operators = list(&f, "traceOperators", 2, trace_operator)?;
        let formulas = list(&f, "formulas", 6, formula)?;
        let derived = list(&f, "derived", MAX_DERIVED, derived_field)?;
        let range = range(f.required("range")?, "range")?;
        let result_text = f.literal(
            "result",
            &[
                "scalar",
                "time_series",
                "table",
                "raw",
                "trace",
                "trace_summary",
                "distribution",
                "fields",
            ],
            None,
        )?;
        let result = ResultKind::parse(&result_text).ok_or_else(|| DocumentError {
            path: "result".into(),
            problem: "use one of the values listed".into(),
        })?;
        let output = match f.get("output") {
            None => None,
            Some(Json::Str(name)) => {
                if !is_name(name) {
                    return err(&f.path("output"), "start with a letter and use only letters, digits and _ (at most 32 characters)");
                }
                Some(Output::One(name.clone()))
            }
            Some(Json::Array(_)) => {
                let names = f.string_list("output", 0, usize::MAX)?.unwrap_or_default();
                if let Some(bad) = names.iter().find(|n| !is_name(n)) {
                    return err(&f.path("output"), format!("{} isn't a name: start with a letter and use only letters, digits and _ (at most 32 characters)", pyfmt::str_repr(bad)));
                }
                Some(Output::Many(names))
            }
            Some(other) => {
                return err(
                    &f.path("output"),
                    format!(
                        "expected a name or a list of names, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let step = f.optional_duration("step")?;
        let trace_id = match f.get("traceId") {
            None => None,
            Some(Json::Str(s)) => {
                let ok = !s.is_empty()
                    && s.len() <= MAX_TRACE_ID_CHARS
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if !ok {
                    return err(
                        &f.path("traceId"),
                        "a trace ID is 1-128 ASCII letters, digits, _ or -",
                    );
                }
                Some(s.clone())
            }
            Some(other) => {
                return err(
                    &f.path("traceId"),
                    format!(
                        "Input should be a valid string, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let field = match f.get("field") {
            None => None,
            Some(Json::Str(s)) => {
                if pyfmt::strip(s).is_empty() || s != pyfmt::strip(s) {
                    return err(&f.path("field"), format!("`field` {} must be a field name without leading or trailing whitespace", pyfmt::str_repr(s)));
                }
                Some(s.clone())
            }
            Some(other) => {
                return err(
                    &f.path("field"),
                    format!(
                        "Input should be a valid string, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let buckets = match f.get("buckets") {
            None => None,
            Some(Json::Int(n)) => {
                let n = i64::try_from(*n).unwrap_or(i64::MAX);
                if !(MIN_DISTRIBUTION_BUCKETS..=MAX_DISTRIBUTION_BUCKETS).contains(&n) {
                    return err(&f.path("buckets"), "Input should be from 2 to 100");
                }
                Some(n)
            }
            Some(other) => {
                return err(
                    &f.path("buckets"),
                    format!(
                        "Input should be a valid integer, found {}",
                        other.type_name()
                    ),
                )
            }
        };
        let scale = match f.get("scale") {
            None => None,
            Some(_) => Some(f.literal("scale", &["log"], None)?),
        };
        let count = match f.get("count") {
            None => None,
            Some(_) => Some(f.literal("count", &["traces"], None)?),
        };
        let shared = std::sync::Arc::new(derived.clone());
        for q in &mut queries {
            q.derived = shared.clone();
        }
        Ok(QueryDoc {
            version,
            queries,
            trace_operators,
            formulas,
            derived,
            range,
            result,
            output,
            step,
            trace_id,
            field,
            buckets,
            scale,
            count,
        })
    }

    /// `_check_names`, the first check of `QueryDoc._shape`: names are unique across queries,
    /// trace operators and formulas.
    pub fn check_names(&self) -> Result<(), ConditionError> {
        let names = self.names();
        let mut duplicates: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| names.iter().filter(|m| *m == n).count() > 1)
            .collect();
        duplicates.sort_unstable();
        duplicates.dedup();
        if duplicates.is_empty() {
            return Ok(());
        }
        let listed: Vec<String> = duplicates.iter().map(|n| pyfmt::str_repr(n)).collect();
        Err(ConditionError::new(
            format!(
                "names must be unique across queries, trace operators and formulas; {} repeats",
                listed.join(", ")
            ),
            "rename one of them",
        ))
    }

    /// `QueryDoc._shape` without the formulas' group check, which parses formulas: the model's own
    /// validator, once the fields' checks passed.
    pub fn check_shape(&self) -> Result<(), ConditionError> {
        self.shape()
    }

    /// `QueryDoc.outputs`: the names listed in `output`.
    pub fn outputs(&self) -> Vec<String> {
        match &self.output {
            None => Vec::new(),
            Some(Output::One(n)) => vec![n.clone()],
            Some(Output::Many(ns)) => ns.clone(),
        }
    }

    /// `QueryDoc.resolved_outputs`: `output`, else the last formula, else the first query.
    pub fn resolved_outputs(&self) -> Vec<String> {
        let outputs = self.outputs();
        if !outputs.is_empty() {
            return outputs;
        }
        if let Some(f) = self.formulas.last() {
            return vec![f.name.clone()];
        }
        self.queries
            .first()
            .map(|q| vec![q.name.clone()])
            .unwrap_or_default()
    }

    /// `QueryDoc.reads_histogram_metric`: a `distribution` whose output query reads a metric.
    pub fn reads_histogram_metric(&self) -> bool {
        let outputs = self.resolved_outputs();
        match outputs.first() {
            Some(first) => self
                .queries
                .iter()
                .any(|q| &q.name == first && q.signal == Signal::Metrics),
            None => false,
        }
    }

    /// Every query, trace operator and formula name, in that order.
    pub fn names(&self) -> Vec<&str> {
        self.queries
            .iter()
            .map(|q| q.name.as_str())
            .chain(self.trace_operators.iter().map(|t| t.name.as_str()))
            .chain(self.formulas.iter().map(|f| f.name.as_str()))
            .collect()
    }

    /// `QueryDoc._shape`, without `_check_formula_groups` (it parses formulas).
    fn shape(&self) -> Result<(), ConditionError> {
        self.check_names()?;
        let names = self.names();
        if !self.derived.is_empty() && self.version == Version::V0 {
            return Err(ConditionError::at(
                "derived",
                "derived fields need version struct-condition/1",
                "set \"version\": \"struct-condition/1\"",
            ));
        }
        let declared: Vec<&str> = self.derived.iter().map(|d| d.name.as_str()).collect();
        let mut repeated: Vec<&str> = declared
            .iter()
            .copied()
            .filter(|n| declared.iter().filter(|m| *m == n).count() > 1)
            .collect();
        repeated.sort_unstable();
        repeated.dedup();
        if !repeated.is_empty() {
            let listed: Vec<String> = repeated.iter().map(|n| pyfmt::str_repr(n)).collect();
            return Err(ConditionError::at(
                "derived",
                format!(
                    "derived field names must be unique; {} repeats",
                    listed.join(", ")
                ),
                "rename one of them",
            ));
        }
        let windowed: Vec<&str> = self
            .queries
            .iter()
            .filter(|q| q.window.is_some())
            .map(|q| q.name.as_str())
            .collect();
        if !windowed.is_empty() {
            return Err(ConditionError::at(
                "queries",
                format!(
                    "query documents use `range`, but {} set `window`",
                    windowed.join(", ")
                ),
                "remove `window` from the queries; the range applies to all of them",
            ));
        }
        let outputs = self.outputs();
        for out in &outputs {
            if !names.contains(&out.as_str()) {
                let known: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                return Err(ConditionError::at(
                    "output",
                    format!(
                        "output {} is not a query, trace operator or formula name",
                        pyfmt::str_repr(out)
                    ),
                    crate::validate::did_you_mean(out, &known)
                        + "set `output` to the name(s) to return",
                ));
            }
        }
        if outputs.is_empty()
            && self.formulas.is_empty()
            && self.queries.len() + self.trace_operators.len() > 1
        {
            return Err(ConditionError::at(
                "output",
                "several queries and no formula, so the output is ambiguous",
                "set `output` to the name(s) to return",
            ));
        }
        let several_allowed: &[ResultKind] = match self.version {
            Version::V0 => &[ResultKind::Scalar, ResultKind::Table],
            Version::V1 => &[
                ResultKind::Scalar,
                ResultKind::Table,
                ResultKind::TimeSeries,
            ],
        };
        if outputs.len() > 1 && !several_allowed.contains(&self.result) {
            if self.result == ResultKind::TimeSeries {
                return Err(ConditionError::at(
                    "version",
                    "several outputs on a time series need version struct-condition/1",
                    "set \"version\": \"struct-condition/1\"",
                ));
            }
            let allowed: Vec<&str> = several_allowed.iter().map(|r| r.as_str()).collect();
            return Err(ConditionError::at(
                "output",
                format!(
                    "result {} returns one output, but `output` lists {}",
                    self.result.as_str(),
                    outputs.len()
                ),
                format!(
                    "use one output, or result {} for several side by side",
                    allowed.join(" or ")
                ),
            ));
        }
        if self.result == ResultKind::Raw {
            for q in &self.queries {
                let extra: Vec<&str> = [
                    ("aggregation", q.aggregation.is_some()),
                    ("perEntity", q.per_entity.is_some()),
                    ("having", q.having.is_some()),
                ]
                .iter()
                .filter(|(_, set)| *set)
                .map(|(name, _)| *name)
                .collect();
                if !extra.is_empty() {
                    return Err(ConditionError::at(
                        format!("queries[{}]", q.name),
                        format!("raw results return rows, so query {} can't use {}", pyfmt::str_repr(&q.name), extra.join(", ")),
                        "remove it and use select, order and limit (or use result table for aggregates)",
                    ));
                }
            }
        }
        if self.result == ResultKind::TraceSummary {
            for q in &self.queries {
                let mut extra: Vec<&str> = [
                    ("aggregation", q.aggregation.is_some()),
                    ("perEntity", q.per_entity.is_some()),
                    ("having", q.having.is_some()),
                    ("select", q.select.is_some()),
                    ("order", q.order.is_some()),
                    ("shift", q.shift.is_some()),
                ]
                .iter()
                .filter(|(_, set)| *set)
                .map(|(name, _)| *name)
                .collect();
                if !q.group_by.is_empty() {
                    extra.push("groupBy");
                }
                if !extra.is_empty() {
                    return Err(ConditionError::at(
                        format!("queries[{}]", q.name),
                        format!("trace_summary returns one row per trace, so query {} can't use {}", pyfmt::str_repr(&q.name), extra.join(", ")),
                        "remove it: the filter picks the traces, `limit` caps them, and rows come newest first",
                    ));
                }
            }
        }
        if self.count.is_some()
            && !matches!(self.result, ResultKind::Fields | ResultKind::Distribution)
        {
            return Err(ConditionError::at(
                "count",
                format!(
                    "count \"traces\" counts traces in fields or distribution results, not {}",
                    self.result.as_str()
                ),
                "remove \"count\", or use result fields or distribution",
            ));
        }
        if self.count.is_some()
            && self.result == ResultKind::Distribution
            && self.field.as_deref() != Some("duration")
        {
            return Err(ConditionError::at(
                "count",
                format!("a trace has one duration but no single {}, so count \"traces\" needs field duration", self.field.as_deref().unwrap_or("None")),
                "set \"field\" to \"duration\", or remove \"count\" to bucket spans",
            ));
        }
        if self.result == ResultKind::TimeSeries && self.step.is_none() {
            return Err(ConditionError::at(
                "step",
                "time_series needs `step`",
                "set top-level \"step\" (e.g. \"1m\") to the bucket width",
            ));
        }
        if self.result == ResultKind::Trace && self.trace_id.as_deref().is_none_or(str::is_empty) {
            return Err(ConditionError::at(
                "traceId",
                "trace needs `traceId`",
                "set top-level \"traceId\" to a trace ID string (1-128 letters, digits, _ or -; OpenTelemetry IDs are 32 lowercase hex characters, e.g. \"4bf92f3577b34da6a3ce929d0e0e4736\")",
            ));
        }
        if self.scale.as_deref() == Some("log") {
            self.check_log_distribution()?;
        } else if self.result == ResultKind::Distribution && self.reads_histogram_metric() {
            let given: Vec<&str> = [
                ("field", self.field.is_some()),
                ("buckets", self.buckets.is_some()),
            ]
            .iter()
            .filter(|(_, s)| *s)
            .map(|(k, _)| *k)
            .collect();
            if let Some(first) = given.first() {
                let ticked: Vec<String> = given.iter().map(|k| format!("`{k}`")).collect();
                return Err(ConditionError::at(
                    *first,
                    format!("a metric's distribution uses its histogram's own bucket bounds, so it takes no {}", ticked.join(" or ")),
                    format!("remove {}; for equal-width buckets of a field, read traces or logs", ticked.join(" and ")),
                ));
            }
        } else if self.result == ResultKind::Distribution {
            if self.field.is_none() && self.buckets.is_none() {
                return Err(ConditionError::at(
                    "field",
                    "distribution needs `field` and `buckets`",
                    "set top-level \"field\" to a numeric field name (e.g. \"duration\") and \"buckets\" to a whole number from 2 to 100 (count of equal-width linear buckets)",
                ));
            }
            if self.field.is_none() {
                return Err(ConditionError::at(
                    "field",
                    "distribution needs `field`",
                    "set top-level \"field\" to a numeric field name (e.g. \"duration\", \"severity_number\", or a numeric attribute)",
                ));
            }
            if self.buckets.is_none() {
                return Err(ConditionError::at(
                    "buckets",
                    "distribution needs `buckets`",
                    "set top-level \"buckets\" to a whole number from 2 to 100 (count of equal-width linear buckets, not explicit edges)",
                ));
            }
        }
        if self.result != ResultKind::Trace && self.queries.is_empty() {
            return Err(ConditionError::at(
                "queries",
                "a query document needs at least one query",
                "add a query under `queries`",
            ));
        }
        if self.range.deployment.is_some() && self.version == Version::V0 {
            return Err(ConditionError::at(
                "version",
                "a range anchored to a deployment needs version struct-condition/1",
                "set \"version\": \"struct-condition/1\"",
            ));
        }
        self.check_cursor()?;
        self.check_top()?;
        Ok(())
    }

    /// `QueryDoc._check_log_distribution`.
    fn check_log_distribution(&self) -> Result<(), ConditionError> {
        if self.version == Version::V0 {
            return Err(ConditionError::at(
                "scale",
                "scale \"log\" needs version struct-condition/1",
                "set \"version\": \"struct-condition/1\"",
            ));
        }
        if self.result != ResultKind::Distribution {
            return Err(ConditionError::at(
                "scale",
                "scale \"log\" applies only to distribution",
                "remove \"scale\", or use result distribution",
            ));
        }
        if self.reads_histogram_metric() {
            return Err(ConditionError::at(
                "scale",
                "a metric's distribution uses its histogram's own bucket bounds",
                "remove \"scale\"",
            ));
        }
        let out = self.resolved_outputs();
        let target = out
            .first()
            .and_then(|o| self.queries.iter().find(|q| &q.name == o));
        let Some(target) = target
            .filter(|t| t.signal == Signal::Traces && self.field.as_deref() == Some("duration"))
        else {
            return Err(ConditionError::at(
                "scale",
                "scale \"log\" needs the duration field of a traces query",
                "use field \"duration\" and a traces output, or remove \"scale\"",
            ));
        };
        for (key, given) in [
            ("buckets", self.buckets.is_some()),
            ("step", self.step.is_some()),
        ] {
            if given {
                return Err(ConditionError::at(
                    key,
                    format!("scale \"log\" takes no `{key}`"),
                    format!("remove \"{key}\", or omit \"scale\" to use linear buckets"),
                ));
            }
        }
        if !target.group_by.is_empty()
            || target.aggregation.is_some()
            || target.per_entity.is_some()
            || target.having.is_some()
        {
            return Err(ConditionError::at(
                format!("queries[{}]", target.name),
                "scale \"log\" needs an ungrouped, unaggregated traces query",
                "remove groupBy, aggregation, perEntity and having from the output query",
            ));
        }
        Ok(())
    }

    /// `QueryDoc._check_top`: `top` ranks the groups of the one output of a time series.
    fn check_top(&self) -> Result<(), ConditionError> {
        let outputs = self.resolved_outputs();
        for q in &self.queries {
            let Some(top) = &q.top else { continue };
            let path = format!("queries[{}].top", q.name);
            if self.result != ResultKind::TimeSeries {
                return Err(ConditionError::at(
                    path,
                    format!("`top` ranks a time series' groups, and this result is {}", self.result.as_str()),
                    "remove `top`, or set \"result\": \"time_series\" (a table keeps its first groups with `order` and `limit`)",
                ));
            }
            if self.version == Version::V0 {
                return Err(ConditionError::at(
                    "version",
                    "`top` needs version struct-condition/1",
                    "set \"version\": \"struct-condition/1\"",
                ));
            }
            if outputs.len() > 1 {
                return Err(ConditionError::at(
                    path,
                    format!(
                        "`top` ranks one output's groups, and `output` lists {}",
                        outputs.len()
                    ),
                    format!("set \"output\": \"{}\", or remove `top`", q.name),
                ));
            }
            if outputs != [q.name.clone()] {
                return Err(ConditionError::at(
                    path,
                    format!(
                        "`top` goes on the output query, and {} isn't the output ({} is)",
                        pyfmt::str_repr(&q.name),
                        pyfmt::str_repr(outputs.first().map_or("", String::as_str))
                    ),
                    format!(
                        "set \"output\": \"{}\", or move `top` to the output query",
                        q.name
                    ),
                ));
            }
            if q.group_by.is_empty() {
                return Err(ConditionError::at(
                    path,
                    format!(
                        "`top` ranks groups, and {} has no groupBy",
                        pyfmt::str_repr(&q.name)
                    ),
                    "add groupBy, or remove `top`",
                ));
            }
            if top.other && !additive(q) {
                let measured = match &q.metric {
                    Some(m) => format!("metric space {}", m.space),
                    None => q.aggregation.clone().unwrap_or_else(|| "its value".into()),
                };
                return Err(ConditionError::at(
                    format!("{path}.other"),
                    format!(
                        "`other` adds up the groups past the first {}, which only fits count(), sum(...) or metric space sum, and {} reads {measured}",
                        top.limit,
                        pyfmt::str_repr(&q.name)
                    ),
                    "set \"other\": false, or rank a count(), sum(...) or a metric with space sum",
                ));
            }
        }
        Ok(())
    }

    /// `QueryDoc._check_cursor`: a `cursor` continues a raw, table or trace_summary result, on one query.
    fn check_cursor(&self) -> Result<(), ConditionError> {
        let paged: Vec<&str> = self
            .queries
            .iter()
            .filter(|q| q.cursor.is_some())
            .map(|q| q.name.as_str())
            .collect();
        let Some(first) = paged.first() else {
            return Ok(());
        };
        let path = format!("queries[{first}].cursor");
        if !matches!(
            self.result,
            ResultKind::Raw | ResultKind::Table | ResultKind::TraceSummary
        ) {
            return Err(ConditionError::at(
                path,
                format!(
                    "result {} returns everything at once, so it takes no `cursor`",
                    self.result.as_str()
                ),
                "remove `cursor`; only raw, table and trace_summary results continue from one",
            ));
        }
        if paged.len() > 1 {
            return Err(ConditionError::at(
                path,
                format!(
                    "a result continues from one `cursor`, and {} each set one",
                    paged.join(" and ")
                ),
                "keep `cursor` on one query",
            ));
        }
        Ok(())
    }

    /// `dump_document`: defaults filled in, unset optional fields left out.
    pub fn dump(&self) -> Json {
        let mut items: Vec<(&str, Json)> = vec![
            ("version", Json::Str(self.version.as_str().into())),
            ("kind", Json::Str("query".into())),
            (
                "queries",
                Json::Array(self.queries.iter().map(Query::dump).collect()),
            ),
            (
                "traceOperators",
                Json::Array(
                    self.trace_operators
                        .iter()
                        .map(TraceOperator::dump)
                        .collect(),
                ),
            ),
            (
                "formulas",
                Json::Array(self.formulas.iter().map(Formula::dump).collect()),
            ),
            (
                "derived",
                Json::Array(self.derived.iter().map(Derived::dump).collect()),
            ),
            ("range", self.range.dump()),
            ("result", Json::Str(self.result.as_str().into())),
        ];
        match &self.output {
            Some(Output::One(n)) => items.push(("output", Json::Str(n.clone()))),
            Some(Output::Many(ns)) => items.push(("output", strings(ns))),
            None => {}
        }
        if let Some(v) = &self.step {
            items.push(("step", Json::Str(v.text().into())));
        }
        if let Some(v) = &self.trace_id {
            items.push(("traceId", Json::Str(v.clone())));
        }
        if let Some(v) = &self.field {
            items.push(("field", Json::Str(v.clone())));
        }
        if let Some(v) = self.buckets {
            items.push(("buckets", Json::Int(i128::from(v))));
        }
        if let Some(v) = &self.scale {
            items.push(("scale", Json::Str(v.clone())));
        }
        if let Some(v) = &self.count {
            items.push(("count", Json::Str(v.clone())));
        }
        object(items)
    }
}

/// `contract._additive`: a count(), a sum(...) or a metric with space sum.
fn additive(q: &Query) -> bool {
    if let Some(m) = &q.metric {
        return m.space == "sum";
    }
    if q.per_entity.is_some() {
        return false;
    }
    let Some(text) = q.aggregation.as_deref() else {
        return false;
    };
    // A text that doesn't parse is validation's to report: Python answers true.
    crate::parse::parse_aggregation(text).map_or(true, |a| a.func == "count" || a.func == "sum")
}

fn range(v: &Json, path: &str) -> Result<Range, DocumentError> {
    let f = Fields::new(
        v,
        path,
        &["last", "start", "end", "deployment", "before", "after"],
    )?;
    let last = f.optional_duration("last")?;
    let start = match f.get("start") {
        None => None,
        Some(v) => Some(AwareTime::parse(v, &f.path("start"))?),
    };
    let end = match f.get("end") {
        None => None,
        Some(v) => Some(AwareTime::parse(v, &f.path("end"))?),
    };
    let deployment = match f.get("deployment") {
        None => None,
        Some(v) => Some(deployment_ref(v, &f.path("deployment"))?),
    };
    let before = f.optional_duration("before")?;
    let after = f.optional_duration("after")?;
    let r = Range {
        last,
        start,
        end,
        deployment,
        before,
        after,
    };
    let model = |e: ConditionError| DocumentError {
        path: if e.path.is_empty() {
            path.to_string()
        } else {
            e.path.clone()
        },
        problem: e.text().to_string(),
    };
    // `Range._one_form`.
    let absolute = r.start.is_some() || r.end.is_some();
    let anchored = r.deployment.is_some() || r.before.is_some() || r.after.is_some();
    let forms: Vec<&str> = [
        ("`last`", r.last.is_some()),
        ("`start`/`end`", absolute),
        ("`deployment`", anchored),
    ]
    .iter()
    .filter(|(_, given)| *given)
    .map(|(name, _)| *name)
    .collect();
    if forms.len() > 1 {
        return Err(model(ConditionError::new(
            format!("the range mixes {}", forms.join(" and ")),
            "give one form: `last`; or both `start` and `end`; or `deployment` with `before`, `after` or both",
        )));
    }
    if anchored {
        if r.deployment.is_none() {
            return Err(model(ConditionError::at(
                "range.deployment",
                "`before` and `after` are measured from a deployment, and the range names none",
                "add \"deployment\": {\"repository\": \"acme/checkout\", \"environment\": \"production\"}, or use `last`, or `start` and `end`",
            )));
        }
        if r.before.is_none() && r.after.is_none() {
            return Err(model(ConditionError::at(
                "range",
                "a deployment range needs `before`, `after` or both",
                "e.g. \"before\": \"30m\", \"after\": \"30m\": how long before and after the deployment to read",
            )));
        }
        let seconds: i64 = [&r.before, &r.after]
            .iter()
            .filter_map(|d| d.as_ref().map(Duration::seconds))
            .sum();
        if seconds > MAX_DURATION_SECONDS {
            return Err(model(ConditionError::at(
                "range",
                format!(
                    "`before` ({}) and `after` ({}) together are longer than 366 days",
                    r.before.as_ref().map_or("None", Duration::text),
                    r.after.as_ref().map_or("None", Duration::text)
                ),
                "shorten them to at most 366d (8784h) in all",
            )));
        }
        return Ok(r);
    }
    if r.last.is_none() && (r.start.is_none() || r.end.is_none()) {
        return Err(model(ConditionError::new(
            "incomplete range",
            "give either `last` (e.g. \"1h\"), or both `start` and `end`, or `deployment` with `before` and/or `after`",
        )));
    }
    if let (Some(s), Some(e)) = (&r.start, &r.end) {
        if s.instant >= e.instant {
            return Err(model(ConditionError::new(
                "`start` is not before `end`",
                "swap them, or fix the times",
            )));
        }
    }
    Ok(r)
}

/// `contract.DEPLOYMENT_ID_PATTERN`, matched whole: a UUID's hex digits in any letter case.
pub(crate) fn is_deployment_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == DEPLOYMENT_ID_LEN
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn deployment_ref(v: &Json, path: &str) -> Result<DeploymentRef, DocumentError> {
    let f = Fields::new(v, path, &["id", "repository", "environment", "nth"])?;
    let strict = |key: &str| -> Result<Option<String>, DocumentError> {
        match f.get(key) {
            None => Ok(None),
            Some(Json::Str(s)) => Ok(Some(s.clone())),
            Some(other) => err(
                &f.path(key),
                format!(
                    "Input should be a valid string, found {}",
                    other.type_name()
                ),
            ),
        }
    };
    let id = strict("id")?;
    if let Some(id) = &id {
        if !is_deployment_id(id) {
            return err(
                &f.path("id"),
                "a deployment id is a UUID (8-4-4-4-12 hex digits)",
            );
        }
    }
    let repository = strict("repository")?;
    if let Some(r) = &repository {
        let parts: Vec<&str> = r.split('/').collect();
        let ok = r.chars().count() <= 255
            && parts.len() == 2
            && parts
                .iter()
                .all(|p| !p.is_empty() && !p.chars().any(char::is_whitespace));
        if !ok {
            return err(&f.path("repository"), "a repository is owner/name");
        }
    }
    let environment = strict("environment")?;
    if let Some(e) = &environment {
        let n = e.chars().count();
        if n == 0 || n > 255 {
            return err(
                &f.path("environment"),
                "an environment has 1 to 255 characters",
            );
        }
    }
    let nth = match f.get("nth") {
        None => None,
        Some(Json::Int(n)) => {
            let n = i64::try_from(*n).unwrap_or(i64::MAX);
            if !(1..=MAX_DEPLOYMENT_NTH).contains(&n) {
                return err(&f.path("nth"), "Input should be from 1 to 100");
            }
            Some(n)
        }
        Some(other) => {
            return err(
                &f.path("nth"),
                format!(
                    "Input should be a valid integer, found {}",
                    other.type_name()
                ),
            )
        }
    };
    let d = DeploymentRef {
        id,
        repository,
        environment,
        nth,
    };
    let model = |e: ConditionError| DocumentError {
        path: e.path.clone(),
        problem: e.text().to_string(),
    };
    // `DeploymentRef._one_way`.
    if d.id.is_some() {
        if d.repository.is_some() || d.environment.is_some() || d.nth.is_some() {
            return Err(model(ConditionError::at(
                "range.deployment",
                "`id` names one deployment, so it takes no `repository`, `environment` or `nth`",
                "keep `id`, or remove it and name `repository` and `environment`",
            )));
        }
        return Ok(d);
    }
    let (Some(_), Some(environment)) = (&d.repository, &d.environment) else {
        return Err(model(ConditionError::at(
            "range.deployment",
            "a deployment is named by its `id`, or by `repository` and `environment`",
            "write {\"id\": \"<an id from list_deployments>\"} or {\"repository\": \"acme/checkout\", \"environment\": \"production\"} (add \"nth\": 2 for the one before the latest)",
        )));
    };
    if environment != pyfmt::strip(environment) {
        let shown: String = environment.chars().take(40).collect();
        return Err(model(ConditionError::at(
            "range.deployment.environment",
            format!(
                "`environment` {} has leading or trailing whitespace",
                pyfmt::str_repr(&shown)
            ),
            "write the environment as deployments record it, e.g. \"production\"",
        )));
    }
    Ok(d)
}

fn derived_field(v: &Json, path: &str) -> Result<Derived, DocumentError> {
    let kind = kind_of(v, path, &["extract", "map", "template"])?;
    let keys: &[&str] = match kind.as_str() {
        "extract" => &["name", "signal", "field", "kind", "pattern"],
        "map" => &["name", "signal", "field", "kind", "values", "default"],
        _ => &["name", "signal", "field", "kind", "version"],
    };
    let f = Fields::new(v, path, keys)?;
    let name = f.string("name")?;
    let valid_name = name.starts_with('#') && is_name(name.get(1..).unwrap_or(""));
    if !valid_name {
        return err(&f.path("name"), "a derived field's name is # then a letter, then letters, digits or _ (at most 32 characters)");
    }
    let signal = match f.literal("signal", &["traces", "logs"], None)?.as_str() {
        "traces" => Signal::Traces,
        _ => Signal::Logs,
    };
    let field = match f.required("field")? {
        Json::Str(s) => s.clone(),
        other => {
            return err(
                &f.path("field"),
                format!(
                    "Input should be a valid string, found {}",
                    other.type_name()
                ),
            )
        }
    };
    chars_between(&field, 1, 256, &f.path("field"))?;
    if pyfmt::strip(&field).is_empty() || field != pyfmt::strip(&field) {
        return err(
            &f.path("field"),
            format!(
                "`field` {} must be a field name without leading or trailing whitespace",
                pyfmt::str_repr(&field)
            ),
        );
    }
    let text = |value: &Json, p: &str| -> Result<String, DocumentError> {
        match value {
            Json::Str(s) => {
                chars_between(s, 0, MAX_MAP_TEXT, p)?;
                Ok(s.clone())
            }
            other => err(
                p,
                format!(
                    "Input should be a valid string, found {}",
                    other.type_name()
                ),
            ),
        }
    };
    let kind = match kind.as_str() {
        "extract" => {
            let pattern = match f.required("pattern")? {
                Json::Str(s) => s.clone(),
                other => {
                    return err(
                        &f.path("pattern"),
                        format!(
                            "Input should be a valid string, found {}",
                            other.type_name()
                        ),
                    )
                }
            };
            chars_between(&pattern, 1, MAX_PATTERN_CHARS, &f.path("pattern"))?;
            DerivedKind::Extract { pattern }
        }
        "map" => {
            let Json::Object(items) = f.required("values")? else {
                return err(
                    &f.path("values"),
                    "expected an object of text to its replacement",
                );
            };
            if items.is_empty() || items.len() > MAX_MAP_ENTRIES {
                return err(
                    &f.path("values"),
                    format!("a map has 1 to {MAX_MAP_ENTRIES} entries"),
                );
            }
            let mut values = Vec::with_capacity(items.len());
            for (k, v) in items {
                let p = format!("{}.{k}", f.path("values"));
                chars_between(k, 0, MAX_MAP_TEXT, &p)?;
                values.push((k.clone(), text(v, &p)?));
            }
            let default = match f.get("default") {
                None => None,
                Some(v) => Some(text(v, &f.path("default"))?),
            };
            DerivedKind::Map { values, default }
        }
        _ => {
            let version = match f.get("version") {
                None => TEMPLATE_VERSION,
                Some(Json::Int(1)) => 1,
                Some(_) => return err(&f.path("version"), "Input should be 1"),
            };
            DerivedKind::Template { version }
        }
    };
    Ok(Derived {
        name,
        signal,
        field,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_follow_the_pattern_and_the_bound() {
        assert_eq!(Duration::parse("15m").unwrap().seconds(), 900);
        assert_eq!(
            Duration::parse("8784h").unwrap().seconds(),
            MAX_DURATION_SECONDS
        );
        for bad in ["0m", "15", "15m\n", "015m", "367d", "1234567890s", "m", ""] {
            assert!(Duration::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn defaults_and_lax_numbers_follow_pydantic() {
        let doc = Monitor::from_text(
            r#"{"kind":"monitor","window":"15m","queries":[{"name":"A","signal":"traces","aggregation":"count()"}],
                "detect":{"kind":"anomaly","on":"A","direction":"above"}}"#,
        )
        .unwrap();
        assert_eq!(
            doc.dump().to_text(),
            r#"{"version":"struct-condition/1","kind":"monitor","queries":[{"name":"A","signal":"traces","aggregation":"count()","groupBy":[]}],"traceOperators":[],"formulas":[],"window":"15m","cadence":"5m","mode":"aggregate","detect":{"kind":"anomaly","on":"A","direction":"above","sensitivity":3.0,"trigger":{"share":0.8,"within":"15m"}}}"#
        );
        let doc = Monitor::from_text(
            r#"{"kind":"monitor","window":"15m","queries":[{"name":"A","signal":"traces"}],
                "detect":{"kind":"threshold","on":"A","op":">","value":" 1e3 "}}"#,
        )
        .unwrap();
        assert!(
            matches!(doc.detect, Detect::Threshold(Threshold { value, .. }) if value == 1000.0)
        );
        assert!(Monitor::from_text(r#"{"kind":"monitor","window":"15m","queries":[{"name":"A","signal":"traces","foo":1}],"detect":{"kind":"threshold","on":"A","op":">","value":1}}"#).is_err());
        assert!(Monitor::from_text(r#"{"kind":"monitor","window":"15m","queries":[{"name":"A","signal":"traces"}],"detect":{"kind":"threshold","on":"B","op":">","value":1}}"#).is_err());
    }
}
