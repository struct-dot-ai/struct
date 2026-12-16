//! The compile entry point and its request and result types.
//!
//! A request with no segments (or one raw segment) is the exact raw compile. Otherwise every
//! planned segment's backend (raw rows, or the rollups R1, R2 and R3) compiles a partial
//! `SELECT` over its span, and [`compile_query`] merges them with `UNION ALL` into the `value`
//! shape (`_merge_segments`), applying `having` and the empty-window rules to the merged values.

use std::collections::{BTreeSet, HashMap};

use crate::compile::raw;
use crate::compile::spans::Span;
use crate::compile::sql::{having_sql, NamedSetLookup, Params, EMPTY_WINDOW_ZERO};
use crate::contract::{Query, Signal};
use crate::errors::{ConditionError, Fail};
use crate::interfaces::{EmptyCount, HistogramSource, MetricType};
use crate::parse::{having_aggregations, semijoin_targets, Operands};
use crate::parser::call;
use crate::parser::Parser;
use crate::pyfmt::{float_repr, str_repr};
use crate::value::{ParamValue, SettingValue};

/// `backend.RAW`.
pub const RAW: &str = "raw";

/// `backend.MEASURE_COLUMNS`: each measure and the partial column that carries it, in merge order.
pub const MEASURE_COLUMNS: [(&str, &str); 4] = [
    ("count", "m_count"),
    ("duration_sum", "m_duration_sum"),
    ("duration_min", "m_duration_min"),
    ("duration_max", "m_duration_max"),
];

/// The sources with a compile backend (`backend_sources()` once the rollup backends are
/// registered): raw rows and the rollups R1, R2 and R3. R3m has none.
pub const BACKEND_SOURCES: [&str; 4] = ["R1", "R2", "R3", RAW];

/// `backend.Segment`: one part of a query's span and the source that reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub source: String,
    pub span: Span,
}

/// `backend.RowShape`: the columns a compiled read's rows have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowShape {
    /// One row per group: `g0 … g{n-1}` and `value`.
    Value,
    /// One row per series: `bounds`, `counts`, `total`, `total_sum` (or a histogram's extremes).
    Histogram,
    /// One row per series of a base-2 exponential histogram.
    ExponentialHistogram,
    /// Each series' value per bucket before the space combine (`per_series`): `b`, `g…`, `sid`, `v`, `n`.
    Series,
}

impl RowShape {
    pub fn as_str(self) -> &'static str {
        match self {
            RowShape::Value => "value",
            RowShape::Histogram => "histogram",
            RowShape::ExponentialHistogram => "exponential_histogram",
            RowShape::Series => "series",
        }
    }
}

/// `backend.TopGroups`: the first `limit` groups of a table in `order`: (`"value"` or `"g<i>"`,
/// `"asc"`/`"desc"`) terms. `after` starts them after a page's last group (a cursor): that group's
/// value for each `order` term, then its group key.
#[derive(Clone, Debug, PartialEq)]
pub struct TopGroups {
    pub order: Vec<(String, String)>,
    pub limit: i64,
    pub after: Option<(Vec<crate::paging::Key>, String)>,
}

/// `backend.CompileRequest`: one query of a condition to compile, over one span.
pub struct CompileRequest<'a> {
    pub query: &'a Query,
    pub span: Span,
    pub named_sets: NamedSetLookup<'a>,
    /// One value per bucket `[b, b + step)` (seconds), aligned to the epoch and clipped to the span;
    /// None for one value per group over the whole span.
    pub step: Option<i64>,
    /// With a step, for a gauge or counter: each series' value per bucket (a forecast's input).
    pub per_series: bool,
    pub metric_type: Option<MetricType>,
    pub histogram_source: HistogramSource,
    pub empty_count: EmptyCount,
    /// Query name -> its group values, for `IN query('Q')`.
    pub semijoins: &'a HashMap<String, Vec<String>>,
    pub parser: &'a dyn Parser,
    /// The Observation encodings at this check; None without an encoding source.
    pub observations: Option<&'a crate::compile::observation::ObservationCatalog>,
    /// The plan's parts of `span`; empty means the whole span from one source.
    pub segments: &'a [Segment],
    /// A table's first groups (query documents only): the exact raw compile of a grouped, unbucketed
    /// traces or logs query reads only them; any other compile ignores it.
    pub top: Option<&'a TopGroups>,
}

impl<'a> CompileRequest<'a> {
    /// `CompileRequest.with_span`: the same request over `span`, unsplit (a segment's own request).
    pub fn with_span(&self, span: Span) -> CompileRequest<'a> {
        CompileRequest {
            query: self.query,
            span,
            named_sets: self.named_sets,
            step: self.step,
            per_series: self.per_series,
            metric_type: self.metric_type,
            histogram_source: self.histogram_source,
            empty_count: self.empty_count,
            semijoins: self.semijoins,
            parser: self.parser,
            observations: self.observations,
            segments: &[],
            top: self.top,
        }
    }
}

/// `backend.CompiledQuery`: one SQL statement, its parameters, and the shape of its rows.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledQuery {
    pub sql: String,
    pub parameters: Vec<(String, ParamValue)>,
    pub shape: RowShape,
    pub source: String,
    /// The query's name.
    pub query: String,
    /// Statements whose rows ClickHouse also reads to build the statement's `IN` sets.
    pub set_reads: Vec<String>,
    /// Settings the statement runs with beyond the runner's.
    pub settings: Vec<(String, SettingValue)>,
}

/// `backend.compile_query`: no segments (or one raw segment) and a raw source is the exact raw
/// compile; anything else every segment's partial aggregate, merged into the `value` shape.
pub fn compile_query(request: &CompileRequest, source: &str) -> Result<CompiledQuery, Fail> {
    let whole = [Segment {
        source: source.to_string(),
        span: request.span,
    }];
    let segments: &[Segment] = if request.segments.is_empty() {
        &whole
    } else {
        request.segments
    };
    if let [only] = segments {
        if only.source == RAW {
            return raw::compile(&request.with_span(only.span));
        }
    }
    merge_segments(request, segments, source)
}

/// `backend.MERGEABLE`: the measures an aggregation that merges exactly across segments needs.
fn mergeable(func: &str, arg: Option<&str>) -> Option<&'static [&'static str]> {
    Some(match (func, arg) {
        ("count", None) | ("rate", None) => &["count"],
        ("sum", Some("duration")) | ("avg", Some("duration")) => &["count", "duration_sum"],
        ("min", Some("duration")) => &["count", "duration_min"],
        ("max", Some("duration")) => &["count", "duration_max"],
        _ => return None,
    })
}

fn used_aggregations(
    query: &Query,
    parser: &dyn crate::parser::Parser,
) -> Result<Vec<(String, Option<String>)>, Fail> {
    let agg = call::aggregation(parser, query.aggregation_or("count()"))?;
    let mut used = vec![(agg.func, agg.arg)];
    if let Some(text) = query.having_text() {
        // `backend._having_aggregations`: left operands first.
        let having = call::having(parser, text)?;
        used.extend(
            having_aggregations(&having, Operands::LeftFirst)
                .into_iter()
                .map(|agg| (agg.func.clone(), agg.arg.clone())),
        );
    }
    Ok(used)
}

/// `backend.merge_problem`: why `query` can't be split across segments, or None.
pub fn merge_problem(
    query: &Query,
    parser: &dyn crate::parser::Parser,
) -> Result<Option<String>, Fail> {
    if query.signal == Signal::Metrics {
        return Ok(Some("metric queries read one source".into()));
    }
    if query.per_entity.is_some() {
        return Ok(Some("per-entity aggregations read one source".into()));
    }
    if let Some(text) = query.filter_text() {
        if !semijoin_targets(&call::filter(parser, text)?).is_empty() {
            return Ok(Some("an IN query(...) filter reads raw rows".into()));
        }
    }
    for (func, arg) in used_aggregations(query, parser)? {
        if mergeable(&func, arg.as_deref()).is_none()
            || (arg.is_some() && query.signal != Signal::Traces)
        {
            return Ok(Some(format!(
                "{func}({}) doesn't merge exactly across segments",
                arg.unwrap_or_default()
            )));
        }
    }
    Ok(None)
}

/// `backend.tiling_problem`: why `segments` don't cover `span` exactly once, or None.
pub fn tiling_problem(segments: &[Segment], span: &Span) -> Option<&'static str> {
    let mut parts: Vec<&Span> = segments.iter().map(|s| &s.span).collect();
    parts.sort_by_key(|p| (p.start, !p.lo_inc));
    for p in &parts {
        if p.start > p.end || (p.start == p.end && !(p.lo_inc && p.hi_inc)) {
            return Some("include an empty segment");
        }
    }
    let (first, last) = (parts.first()?, parts.last()?);
    if (first.start, first.lo_inc) != (span.start, span.lo_inc) {
        return Some("don't start where the window starts");
    }
    if (last.end, last.hi_inc) != (span.end, span.hi_inc) {
        return Some("don't end where the window ends");
    }
    for pair in parts.windows(2) {
        let [a, b] = pair else { continue };
        if a.end > b.start || (a.end == b.start && a.hi_inc && b.lo_inc) {
            return Some("overlap");
        }
        if a.end < b.start || !(a.hi_inc || b.lo_inc) {
            return Some("leave a gap");
        }
    }
    None
}

/// `backend._merged`: a mergeable aggregation over the union of partial rows; null with no rows.
fn merged(func: &str, _arg: Option<&str>, window_seconds: f64) -> String {
    match func {
        "count" => "sum(m_count)".into(),
        "rate" => format!("sum(m_count) / {}", float_repr(window_seconds)),
        other => {
            let expr = match other {
                "sum" => "sum(m_duration_sum)",
                "avg" => "sum(m_duration_sum) / sum(m_count)",
                "min" => "min(m_duration_min)",
                _ => "max(m_duration_max)",
            };
            format!("if(sum(m_count) = 0, NULL, {expr})")
        }
    }
}

fn merge_segments(
    request: &CompileRequest,
    segments: &[Segment],
    source: &str,
) -> Result<CompiledQuery, Fail> {
    let q = request.query;
    if let Some(problem) = merge_problem(q, request.parser)? {
        return Err(ConditionError::new(
            format!(
                "query {} can't be split across segments: {problem}",
                str_repr(&q.name)
            ),
            "plan it on raw rows",
        )
        .into());
    }
    let mut measures: BTreeSet<&'static str> = BTreeSet::new();
    for (func, arg) in used_aggregations(q, request.parser)? {
        measures.extend(
            mergeable(&func, arg.as_deref())
                .unwrap_or(&[])
                .iter()
                .copied(),
        );
    }
    let mut columns: Vec<String> = Vec::new();
    let mut projected: Vec<String> = Vec::new();
    if request.step.is_some() {
        columns.push("b".into());
        projected.push("toDateTime64(b, 9, 'UTC') AS b".into());
    }
    for i in 0..q.group_by.len() {
        columns.push(format!("g{i}"));
        projected.push(format!("toString(g{i}) AS g{i}"));
    }
    for (name, column) in MEASURE_COLUMNS {
        if measures.contains(name) {
            let cast = if name == "count" {
                "toUInt64"
            } else {
                "toFloat64"
            };
            projected.push(format!("{cast}({column}) AS {column}"));
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut parameters: Vec<(String, ParamValue)> = Vec::new();
    for (i, segment) in segments.iter().enumerate() {
        if !BACKEND_SOURCES.contains(&segment.source.as_str()) {
            return Err(ConditionError::new(
                format!(
                    "no compile backend is registered for source {}",
                    str_repr(&segment.source)
                ),
                format!("plan the query on one of: {}", BACKEND_SOURCES.join(", ")),
            )
            .into());
        }
        let params = Params::with_prefix(&format!("s{i}p"));
        let part_request = request.with_span(segment.span);
        let partial = if segment.source == RAW {
            raw::compile_partial(&part_request, &measures, &params)?
        } else {
            crate::rollups::compile_partial(&segment.source, &part_request, &measures, &params)?
        };
        parts.push(format!("SELECT {} FROM ({partial})", projected.join(", ")));
        parameters.extend(params.into_values());
    }
    let window = match request.step {
        Some(step) => step as f64,
        None => request.span.seconds(),
    };
    let agg = call::aggregation(request.parser, q.aggregation_or("count()"))?;
    let mut value = merged(&agg.func, agg.arg.as_deref(), window);
    if request.empty_count == EmptyCount::Zero && columns.is_empty() && agg.func == "sum" {
        value = format!("if(sum(m_count) = 0, 0., {value})");
    }
    let mut selected = columns.clone();
    selected.push(format!("{value} AS value"));
    let mut sql = format!(
        "SELECT {} FROM ({})",
        selected.join(", "),
        parts.join(" UNION ALL ")
    );
    if !columns.is_empty() {
        sql.push_str(&format!(" GROUP BY {}", columns.join(", ")));
    }
    let mut having: Vec<String> = Vec::new();
    if let Some(text) = q.having_text() {
        having.push(having_sql(
            text,
            q.signal,
            window,
            false,
            &crate::compile::sql::default_resolver,
            request.parser,
            Some(&merged),
        )?);
    }
    if request.empty_count == EmptyCount::Null
        && columns.is_empty()
        && EMPTY_WINDOW_ZERO.contains(&agg.func.as_str())
    {
        having.push("sum(m_count) > 0".into());
    }
    if !having.is_empty() {
        sql.push_str(&format!(" HAVING {}", having.join(" AND ")));
    }
    Ok(CompiledQuery {
        sql,
        parameters,
        shape: RowShape::Value,
        source: source.to_string(),
        query: q.name.clone(),
        set_reads: Vec::new(),
        settings: Vec::new(),
    })
}
