//! Bucketed series: every query and formula per time
//! bucket `[b, b + step)`, each bucket its own window. An anomaly's per-minute points and a
//! forecast's input read it.
//!
//! Ported: `dependencies`, `empty_bucket_value`, `BucketReads`, `query_buckets` (with a query
//! document's ranked `top`: `ranked_sql`, `rank_groups`, `_keep_top`; and a histogram metric's one
//! statement, pooled per bucket and read again in halves past the read's own size limits:
//! `_histogram_pieces`, `_read_in_halves`, `_by_bucket`, `_halves`), `read_buckets`, `assemble` and
//! `bucket_series`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::compile::backend::{compile_query, CompiledQuery, RowShape};
use crate::compile::decode::{as_datetime, number, parse_group_key, row_group, Labels, Operand};
use crate::compile::formulas::eval_formula;
use crate::compile::raw::counts_samples;
use crate::compile::runner::{query_error, without_empty_groups, zero_when_missing, Runner};
use crate::compile::spans::{bucket_count, first_bucket, Span};
use crate::compile::sql::EMPTY_WINDOW_ZERO;
use crate::contract::{Formula, Query, Signal};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::interfaces::{EmptyCount, MetricType};
use crate::omap::OMap;
use crate::parse::{formula_refs, semijoin_targets};
use crate::parser::{call, Parser};
use crate::pyfmt::str_repr;
use crate::sansio::ReadError;
use crate::time::Timestamp;

/// `series.MAX_DENSE_BUCKETS`: a dense series is refused past this many buckets, before any read.
pub const MAX_DENSE_BUCKETS: i64 = 1500;
/// `series.OTHER_GROUP`: a ranked series' group for the groups past its `top.limit`.
pub const OTHER_GROUP: &str = "other";

/// Each bucket with its queries' and formulas' operands, by name.
pub type Assembled = Vec<(Timestamp, OMap<String, Operand>)>;

/// Values by bucket start, then group.
pub type Buckets = OMap<Timestamp, OMap<String, Option<f64>>>;

/// `series.BucketReads`: each query's value per bucket start and group (a bucket without rows is
/// absent), and the groups' labels.
#[derive(Clone, Debug, Default)]
pub struct BucketReads {
    pub values: OMap<String, Buckets>,
    pub labels: OMap<String, Labels>,
    /// A ranked query's groups folded into [`OTHER_GROUP`], by query name.
    pub other_groups: OMap<String, i64>,
}

impl BucketReads {
    /// `BucketReads.with_rows`: the buckets where some query had a row.
    pub fn with_rows(&self) -> BTreeSet<Timestamp> {
        self.values
            .iter()
            .flat_map(|(_, buckets)| buckets.keys().copied())
            .collect()
    }

    /// `BucketReads.seen`: every group some query returned in some bucket.
    pub fn seen(&self) -> BTreeSet<String> {
        self.values
            .iter()
            .flat_map(|(_, buckets)| {
                buckets
                    .iter()
                    .flat_map(|(_, groups)| groups.keys().cloned())
            })
            .collect()
    }
}

/// `series.dependencies`: the queries and formulas `names` read, themselves included, directly,
/// through formulas or (with `follow_semijoins`) through a filter's `IN query('Q')`, in document order.
pub fn dependencies(
    queries: &[Query],
    formulas: &[Formula],
    names: &[&str],
    follow_semijoins: bool,
    parser: &dyn Parser,
) -> Result<(Vec<Query>, Vec<Formula>), Fail> {
    let mut found: HashSet<String> = HashSet::new();
    let mut todo: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
    while let Some(n) = todo.pop() {
        if !found.insert(n.clone()) {
            continue;
        }
        if let Some(f) = formulas.iter().find(|f| f.name == n) {
            todo.extend(formula_refs(&call::formula(parser, &f.expression)?));
        } else if follow_semijoins {
            if let Some(text) = queries
                .iter()
                .find(|q| q.name == n)
                .and_then(Query::filter_text)
            {
                todo.extend(semijoin_targets(&call::filter(parser, text)?));
            }
        }
    }
    Ok((
        queries
            .iter()
            .filter(|q| found.contains(&q.name))
            .cloned()
            .collect(),
        formulas
            .iter()
            .filter(|f| found.contains(&f.name))
            .cloned()
            .collect(),
    ))
}

/// `series.empty_bucket_value`: an ungrouped query's value in a bucket where it matched nothing.
pub fn empty_bucket_value(
    q: &Query,
    empty_count: EmptyCount,
    parser: &dyn Parser,
) -> Result<Option<f64>, Fail> {
    if empty_count != EmptyCount::Zero || q.signal == Signal::Metrics {
        return Ok(None);
    }
    let agg = call::aggregation(parser, q.aggregation_or("count()"))?;
    Ok(if EMPTY_WINDOW_ZERO.contains(&agg.func.as_str()) {
        Some(0.0)
    } else {
        None
    })
}

/// Whether `q` pools a histogram's values; a count of its samples is read like any other metric's.
fn is_histogram(runner: &Runner, q: &Query) -> Result<bool, Fail> {
    match &q.metric {
        Some(m) if q.signal == Signal::Metrics && !counts_samples(m) => {
            Ok(runner.metric_type(&m.metric)? == MetricType::Histogram)
        }
        _ => Ok(false),
    }
}

/// A step Python can't bucket a read by: zero (it divides by it), less (its buckets never end),
/// or past `timedelta`, or buckets past `datetime`'s range.
fn unbucketed(step: i64) -> Fail {
    Refusal::unsupported(format!("time buckets of {step} s over this read")).into()
}

/// `series.query_buckets`: `q`'s value per bucket start and group over `span`, and the groups'
/// labels (a monitor's queries have no `top`).
pub async fn query_buckets(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    step: i64,
) -> Result<(Buckets, OMap<String, Labels>), Fail> {
    query_buckets_ranked(runner, q, span, step)
        .await
        .map(|(values, labels, _)| (values, labels))
}

/// `series.query_buckets`: `q`'s value per bucket start and group over `span`, the groups' labels,
/// and, when `q.top` folds the groups past its first ones into [`OTHER_GROUP`], how many it folded.
/// With `q.top`, only its first groups ([`ranked_sql`]); a logs or metrics query grouped by `kind` or
/// `status` is ranked here ([`rank_groups`]: distinct stored groups can be one displayed group).
///
/// A histogram metric's values are pooled here, bucket by bucket in time order, as a read of each
/// bucket alone pools its series (`histogram_buckets`). Monitors never get there: anomaly
/// detection and forecasts refuse histograms first.
pub async fn query_buckets_ranked(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    step: i64,
) -> Result<(Buckets, OMap<String, Labels>, Option<i64>), Fail> {
    let mut out: Buckets = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    if step <= 0 {
        return Err(unbucketed(step));
    }
    if is_histogram(runner, q)? {
        return histogram_buckets(runner, q, span, step).await;
    }
    let mut compiled = runner.compile(q, span, Some(step), false)?;
    if compiled.shape != RowShape::Value {
        return Err(Refusal::invalid(format!(
            "a bucketed read of {} has shape {}",
            q.name,
            compiled.shape.as_str()
        ))
        .into());
    }
    let top = if q.group_by.is_empty() {
        None
    } else {
        q.top.as_ref()
    };
    let ranked_here =
        q.signal != Signal::Traces && q.group_by.iter().any(|k| k == "kind" || k == "status");
    if let (Some(top), true) = (top, ranked_here) {
        let rows = runner.execute_compiled(compiled).await?;
        for r in without_empty_groups(rows, q.group_by.len()) {
            let b = bucket_of(&r)?;
            let (key, lab) = row_group(&r, &q.group_by)?;
            labels.insert(key.clone(), lab);
            out.setdefault(b, OMap::new());
            if let Some(groups) = out.get_mut(&b) {
                groups.insert(key, row_number(&r)?);
            }
        }
        return Ok(keep_top(out, labels, top, top.other));
    }
    if let Some(top) = top {
        let params = crate::compile::sql::Params::with_prefix("top");
        compiled.sql = ranked_sql(&compiled.sql, q, top, &params)?;
        compiled.parameters.extend(params.into_values());
    }
    let mut other: Option<i64> = match top {
        Some(t) if t.other => Some(0),
        _ => None,
    };
    let rows = runner.execute_compiled(compiled).await?;
    for r in without_empty_groups(rows, q.group_by.len()) {
        let b = bucket_of(&r)?;
        if let (Some(_), Some(top)) = (other, top) {
            let total = r
                .get("total")
                .ok_or_else(|| {
                    Refusal::invalid("a ranked row has no total (Python raises KeyError)")
                })?
                .py_int()
                .map_err(|e| Refusal::invalid(e.0))?;
            other = Some(i64::try_from((total - i128::from(top.limit)).max(0)).unwrap_or(i64::MAX));
            let kept = r.get("kept").ok_or_else(|| {
                Refusal::invalid("a ranked row has no kept (Python raises KeyError)")
            })?;
            if !kept.truthy() {
                labels.insert(OTHER_GROUP.to_string(), Vec::new());
                out.setdefault(b, OMap::new());
                if let Some(groups) = out.get_mut(&b) {
                    groups.insert(OTHER_GROUP.to_string(), row_number(&r)?);
                }
                continue;
            }
        }
        let (key, lab) = row_group(&r, &q.group_by)?;
        labels.insert(key.clone(), lab);
        out.setdefault(b, OMap::new());
        if let Some(groups) = out.get_mut(&b) {
            groups.insert(key, row_number(&r)?);
        }
    }
    Ok((out, labels, other))
}

/// The histogram branch of `series.query_buckets`: one statement over `span` (`raw.metric_sql` with a
/// step), its rows pooled bucket by bucket in time order (`Runner.decode`, as a read of each bucket
/// alone pools its series, with the same notes). A statement ClickHouse stops at one of the read's
/// own size limits is read again in halves, cut at a bucket boundary, each piece pooled before the
/// next is read, in the same planned read (`_histogram_pieces`). Its groups are ranked here, over
/// every bucket's pooled values ([`rank_groups`]); its values never add up, so it has no other.
async fn histogram_buckets(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    step: i64,
) -> Result<(Buckets, OMap<String, Labels>, Option<i64>), Fail> {
    let mut out: Buckets = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    if bucket_count(&span, step).ok_or_else(|| unbucketed(step))? == 0 {
        return Ok((out, labels, None)); // an empty span has no bucket to read
    }
    let compiled = runner.compile(q, span, Some(step), false)?;
    let (shape, source) = (compiled.shape, compiled.source.clone());
    // `_histogram_pieces`, depth first: the spans left to read, the next one last. A span is read with
    // its own statement, compiled when its turn comes (the whole span's is compiled above).
    let mut pending: Vec<(Span, Option<CompiledQuery>)> = vec![(span, Some(compiled))];
    while let Some((piece, compiled)) = pending.pop() {
        let compiled = match compiled {
            Some(compiled) => compiled,
            None => runner.with_step_request(q, piece, Some(step), |request| {
                compile_query(request, &source)
            })?,
        };
        let rows = match runner.execute_compiled_or_cause(compiled).await? {
            Ok(rows) => rows,
            Err(cause) => {
                if !read_in_halves(&cause, &piece, step)? {
                    return Err(Fail::QueryFailed(query_error(&cause)));
                }
                let (first, second) = halves(&piece, step)?;
                pending.push((second, None));
                pending.push((first, None));
                continue;
            }
        };
        // In time order; a bucket is never cut, so it is whole in one piece.
        for (b, rows) in by_bucket(rows, q.group_by.len())? {
            let (values, bucket_labels) = runner.decode(q, shape, &rows)?;
            for (g, lab) in bucket_labels.into_vec() {
                labels.insert(g, lab);
            }
            for (g, v) in values.into_vec() {
                if v.is_some() {
                    out.setdefault(b, OMap::new());
                    if let Some(groups) = out.get_mut(&b) {
                        groups.insert(g, v);
                    }
                }
            }
        }
    }
    if q.group_by.is_empty() {
        // An ungrouped query's one group, named by every bucket's read.
        labels.insert(String::new(), Vec::new());
    }
    Ok(match &q.top {
        None => (out, labels, None),
        Some(top) => {
            let (out, labels, _) = keep_top(out, labels, top, false);
            (out, labels, None)
        }
    })
}

/// `series._TIMEOUT_EXCEEDED`: a statement stopped at its time limit. The check's time is shared, so
/// halves can't help.
const TIMEOUT_EXCEEDED: u64 = 159;

/// `series._read_in_halves`: whether a histogram series' failed statement is read again in halves:
/// ClickHouse stopped it at one of the read's own limits other than its time
/// (`clickhouse_client.stopped_at_limit`, on the read's error: the `QueryFailed`'s cause), and its
/// span holds two buckets or more.
fn read_in_halves(cause: &ReadError, span: &Span, step: i64) -> Result<bool, Fail> {
    if !cause.stopped_at_limit()? || cause.server_error_code()? == Some(TIMEOUT_EXCEEDED) {
        return Ok(false);
    }
    Ok(bucket_count(span, step).ok_or_else(|| unbucketed(step))? >= 2)
}

/// `series._by_bucket`: a histogram piece's rows by bucket start, in time order, rows with an empty
/// group value left out (`without_empty_groups`).
fn by_bucket(
    piece: Vec<crate::value::Row>,
    keys: usize,
) -> Result<Vec<(Timestamp, Vec<crate::value::Row>)>, Fail> {
    let mut out: BTreeMap<Timestamp, Vec<crate::value::Row>> = BTreeMap::new();
    for r in without_empty_groups(piece, keys) {
        out.entry(bucket_of(&r)?).or_default().push(r);
    }
    Ok(out.into_iter().collect())
}

/// `series._halves`: `span` cut at the start of its middle bucket (it has two or more), so each
/// bucket falls whole in one half. The buckets are aligned as `bucket_spans` aligns them.
fn halves(span: &Span, step: i64) -> Result<(Span, Span), Fail> {
    let count = bucket_count(span, step).ok_or_else(|| unbucketed(step))?;
    let cut = first_bucket(span, step)
        .and_then(|first| {
            let seconds = step.checked_mul(count / 2)?;
            first.plus_micros(seconds.checked_mul(1_000_000)?)
        })
        .ok_or_else(|| unbucketed(step))?;
    Ok((
        Span {
            start: span.start,
            end: cut,
            lo_inc: span.lo_inc,
            hi_inc: false,
        },
        Span {
            start: cut,
            end: span.end,
            lo_inc: true,
            hi_inc: span.hi_inc,
        },
    ))
}

fn bucket_of(r: &crate::value::Row) -> Result<Timestamp, Fail> {
    r.get("b")
        .and_then(as_datetime)
        .ok_or_else(|| Refusal::invalid("a bucketed row's b isn't a time (Python raises)").into())
}

fn row_number(r: &crate::value::Row) -> Result<Option<f64>, Fail> {
    number(
        r.get("value").ok_or_else(|| {
            Refusal::invalid("a bucketed row has no value (Python raises KeyError)")
        })?,
    )
}

/// `series._RANK_BY`: how a ranked series scores a group by its finite bucket values.
fn rank_by(by: &str) -> &'static str {
    match by {
        "avg" => "avg(v)",
        "max" => "max(v)",
        _ => "argMaxIf(v, b, isNotNull(v))",
    }
}

/// `series.ranked_sql`: a bucketed read of `q` (`sql`: rows `b, g0..., value`) cut to its first
/// `top.limit` groups in ClickHouse; with `top.other`, each bucket also has a row with `kept` 0 summing
/// the other groups' values, and every row carries `total`, the number of groups ranked.
pub fn ranked_sql(
    sql: &str,
    q: &Query,
    top: &crate::contract::SeriesTop,
    params: &crate::compile::sql::Params,
) -> Result<String, Fail> {
    let gcols: Vec<String> = (0..q.group_by.len()).map(|i| format!("g{i}")).collect();
    let groups = gcols.join(", ");
    let nonempty: Vec<String> = gcols.iter().map(|g| format!("{g} != ''")).collect();
    let key = crate::compile::raw::group_key_sql(&q.group_by, params)?;
    let ranked = format!(
        "WITH s AS (\n            SELECT b, {groups}, if(isFinite(toFloat64(value)), toFloat64(value), NULL) AS v\n            FROM ({sql}) WHERE {}\n        ), scored AS (\n            SELECT *, {key} AS k, {} OVER (PARTITION BY {groups}) AS rv FROM s\n        ), ranks AS (\n            SELECT *, dense_rank() OVER (ORDER BY rv DESC NULLS LAST, k ASC) AS r FROM scored\n        )",
        nonempty.join(" AND "),
        rank_by(&top.by)
    );
    let limit = top.limit;
    if !top.other {
        return Ok(format!(
            "{ranked} SELECT b, {groups}, v AS value FROM ranks WHERE r <= {limit}"
        ));
    }
    let picked: Vec<String> = gcols.iter().map(|g| format!("any({g}) AS {g}")).collect();
    Ok(format!(
        "{ranked}, counted AS (SELECT *, max(r) OVER () AS total FROM ranks)\n        SELECT b, r <= {limit} AS kept, {}, if(kept, min(v), sum(v)) AS value, any(total) AS total\n        FROM counted GROUP BY b, kept, if(kept, r, 0)",
        picked.join(", ")
    ))
}

/// `series._keep_top`: `values` cut to the groups [`rank_groups`] keeps; with `other`, each bucket's
/// other groups summed into [`OTHER_GROUP`] and the count of groups folded.
fn keep_top(
    values: Buckets,
    labels: OMap<String, Labels>,
    top: &crate::contract::SeriesTop,
    other: bool,
) -> (Buckets, OMap<String, Labels>, Option<i64>) {
    let kept: BTreeSet<String> = rank_groups(&values, top).into_iter().collect();
    let mut out: Buckets = OMap::new();
    let mut all: BTreeSet<String> = BTreeSet::new();
    for (b, groups) in values.iter() {
        let mut row: OMap<String, Option<f64>> = OMap::new();
        let mut rest: Vec<f64> = Vec::new();
        for (g, v) in groups.iter() {
            all.insert(g.clone());
            if kept.contains(g) {
                row.insert(g.clone(), *v);
            } else if let Some(v) = v {
                rest.push(*v);
            }
        }
        if other && !rest.is_empty() {
            row.insert(OTHER_GROUP.to_string(), Some(crate::pyfmt::py_sum(rest)));
        }
        if !row.is_empty() {
            out.insert(*b, row);
        }
    }
    let mut labels: OMap<String, Labels> = labels
        .into_vec()
        .into_iter()
        .filter(|(g, _)| kept.contains(g))
        .collect();
    if !other {
        return (out, labels, None);
    }
    if out
        .iter()
        .any(|(_, row)| row.contains_key(&OTHER_GROUP.to_string()))
    {
        labels.insert(OTHER_GROUP.to_string(), Vec::new());
    }
    let folded = all.iter().filter(|g| !kept.contains(*g)).count();
    (out, labels, Some(i64::try_from(folded).unwrap_or(i64::MAX)))
}

/// `series.rank_groups`: the first `top.limit` groups of a series pooled per bucket here (a
/// histogram's), ranked as [`ranked_sql`] ranks them (largest score first, a group without one last,
/// ties by group key).
pub fn rank_groups(values: &Buckets, top: &crate::contract::SeriesTop) -> Vec<String> {
    let mut found: OMap<String, Vec<f64>> = OMap::new();
    let mut buckets: Vec<&Timestamp> = values.keys().collect();
    buckets.sort();
    for b in buckets {
        let Some(groups) = values.get(b) else {
            continue;
        };
        for (g, v) in groups.iter() {
            found.setdefault(g.clone(), Vec::new());
            if let (Some(v), Some(points)) = (v, found.get_mut(g)) {
                if v.is_finite() {
                    points.push(*v);
                }
            }
        }
    }
    let score = |points: &[f64]| -> Option<f64> {
        if points.is_empty() {
            return None;
        }
        Some(match top.by.as_str() {
            "avg" => crate::pyfmt::py_sum(points.iter().copied()) / points.len() as f64,
            "max" => crate::pyfmt::py_max(points).unwrap_or(0.0),
            _ => points.last().copied().unwrap_or(0.0),
        })
    };
    let mut scored: Vec<(String, Option<f64>)> =
        found.iter().map(|(g, p)| (g.clone(), score(p))).collect();
    scored.sort_by(|a, b| {
        let key = |s: &Option<f64>| (s.is_none(), -(s.unwrap_or(0.0)));
        let (na, va) = key(&a.1);
        let (nb, vb) = key(&b.1);
        na.cmp(&nb)
            .then(va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.0.cmp(&b.0))
    });
    scored
        .into_iter()
        .take(usize::try_from(top.limit).unwrap_or(0))
        .map(|(g, _)| g)
        .collect()
}

/// `series.read_buckets`: every query's values per bucket over `span`, added to `into`. Refuses,
/// before any read, a shift that isn't a whole number of steps.
pub async fn read_buckets(
    runner: &mut Runner,
    queries: &[Query],
    span: Span,
    step: i64,
    into: &mut BucketReads,
) -> Result<(), Fail> {
    if step <= 0 {
        return Err(unbucketed(step));
    }
    for q in queries {
        if let Some(shift) = &q.shift {
            if shift.seconds() % step != 0 {
                return Err(ConditionError::new(
                    format!("query {}: shift {} isn't a whole number of {step} s steps, so its buckets wouldn't line up", str_repr(&q.name), shift.text()),
                    "use a shift that is a multiple of the step",
                )
                .into());
            }
        }
    }
    // An IN query('Q') reads Q's group values once per check (a monitor resolves them first).
    let mut spans: OMap<String, Span> = OMap::new();
    for q in queries {
        let s = match &q.shift {
            Some(shift) => span
                .shifted(shift.seconds())
                .ok_or_else(|| Refusal::invalid("a shifted span leaves the representable times"))?,
            None => span,
        };
        spans.insert(q.name.clone(), s);
    }
    runner.resolve_semijoins(queries, &spans).await?;
    for q in queries {
        let shift = q.shift.as_ref().map_or(0, |s| s.seconds());
        let read_span = if shift != 0 {
            span.shifted(shift)
                .ok_or_else(|| Refusal::invalid("a shifted span leaves the representable times"))?
        } else {
            span
        };
        let (values, labels, other) = query_buckets_ranked(runner, q, read_span, step).await?;
        if let Some(other) = other {
            let before = into.other_groups.get(&q.name).copied().unwrap_or(0);
            into.other_groups.insert(q.name.clone(), before + other);
        }
        into.values.setdefault(q.name.clone(), OMap::new());
        if let Some(target) = into.values.get_mut(&q.name) {
            for (b, groups) in values.into_vec() {
                let b = if shift != 0 {
                    b.plus_micros(shift.saturating_mul(1_000_000))
                        .ok_or_else(|| {
                            Refusal::invalid("a shifted bucket leaves the representable times")
                        })?
                } else {
                    b
                };
                target.insert(b, groups);
            }
        }
        for (g, lab) in labels.into_vec() {
            into.labels.insert(g, lab);
        }
    }
    Ok(())
}

/// `series.assemble`: each bucket's queries and formulas, in the order of `buckets`. An ungrouped
/// query that matched nothing in a bucket reads [`empty_bucket_value`]; `quiet` groups read 0 where
/// a count-like query with the same `groupBy` (and no `having`) has no row for them.
pub fn assemble(
    runner: &Runner,
    queries: &[Query],
    formulas: &[Formula],
    reads: &BucketReads,
    buckets: &[Timestamp],
    now: Timestamp,
    quiet: &BTreeSet<String>,
) -> Result<Assembled, Fail> {
    let parser = &*runner.parser;
    let keys: Vec<(String, BTreeSet<String>)> = quiet
        .iter()
        .map(|g| {
            (
                g.clone(),
                parse_group_key(g).into_iter().map(|(k, _)| k).collect(),
            )
        })
        .collect();
    let mut zero: OMap<String, bool> = OMap::new();
    for q in queries {
        zero.insert(q.name.clone(), zero_when_missing(q, parser)?);
    }
    let mut fills: OMap<String, Vec<String>> = OMap::new();
    for q in queries {
        if !q.group_by.is_empty()
            && zero.get(&q.name).copied().unwrap_or(false)
            && q.having_text().is_none()
        {
            let own: BTreeSet<String> = q.group_by.iter().cloned().collect();
            fills.insert(
                q.name.clone(),
                keys.iter()
                    .filter(|(_, k)| *k == own)
                    .map(|(g, _)| g.clone())
                    .collect(),
            );
        }
    }
    let mut parsed = Vec::with_capacity(formulas.len());
    for f in formulas {
        parsed.push((f.name.clone(), call::formula(parser, &f.expression)?));
    }
    let mut empty_values: OMap<String, Option<f64>> = OMap::new();
    for q in queries {
        empty_values.insert(
            q.name.clone(),
            empty_bucket_value(q, runner.empty_count, parser)?,
        );
    }
    let mut out = Vec::with_capacity(buckets.len());
    for b in buckets {
        let mut results: OMap<String, Operand> = OMap::new();
        for q in queries {
            let mut vals: OMap<String, Option<f64>> = reads
                .values
                .get(&q.name)
                .and_then(|bs| bs.get(b))
                .cloned()
                .unwrap_or_default();
            let empty = String::new();
            if q.group_by.is_empty() && !vals.contains_key(&empty) && q.having_text().is_none() {
                vals.insert(empty, empty_values.get(&q.name).copied().flatten());
            }
            for g in fills.get(&q.name).map(Vec::as_slice).unwrap_or(&[]) {
                vals.setdefault(g.clone(), Some(0.0));
            }
            let labels: OMap<String, Labels> = vals
                .keys()
                .map(|g| {
                    (
                        g.clone(),
                        reads
                            .labels
                            .get(g)
                            .cloned()
                            .unwrap_or_else(|| parse_group_key(g)),
                    )
                })
                .collect();
            let zero_q = zero.get(&q.name).copied().unwrap_or(false);
            results.insert(
                q.name.clone(),
                Operand {
                    values: vals,
                    keys: q.group_by.clone(),
                    zero_when_missing: zero_q,
                    labels,
                },
            );
        }
        for (name, expr) in &parsed {
            let operand = eval_formula(expr, &results, now)?;
            results.insert(name.clone(), operand);
        }
        out.push((*b, results));
    }
    Ok(out)
}

/// `series.BucketSeries`: the assembled buckets (sorted), each bucket's operands, each group's labels,
/// and the groups a ranked query folded into [`OTHER_GROUP`].
pub struct BucketSeries {
    pub buckets: Vec<Timestamp>,
    pub operands: Assembled,
    pub labels: OMap<String, Labels>,
    pub other_groups: OMap<String, i64>,
}

/// `series.bucket_series(..., dense=False)`: every query and formula per bucket `[b, b + step)` over
/// `span`, only the buckets where some query had a row (a query document's time series).
pub async fn sparse_series(
    runner: &mut Runner,
    queries: &[Query],
    formulas: &[Formula],
    span: Span,
    step: i64,
    now: Timestamp,
) -> Result<BucketSeries, Fail> {
    let mut reads = BucketReads::default();
    read_buckets(runner, queries, span, step, &mut reads).await?;
    let buckets: Vec<Timestamp> = reads.with_rows().into_iter().collect();
    let operands = assemble(
        runner,
        queries,
        formulas,
        &reads,
        &buckets,
        now,
        &BTreeSet::new(),
    )?;
    Ok(BucketSeries {
        buckets,
        operands,
        labels: reads.labels,
        other_groups: reads.other_groups,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::compile::decode::as_datetime_text;
    use crate::compile::spans::bucket_spans;
    use crate::contract::QueryDoc;
    use crate::json::Json;
    use crate::results::{QueryAnswer, QueryEnd, QueryOptions, QueryOutcome, QueryRun, QueryStep};
    use crate::sansio::{ReadOutcome, ReadRequest};
    use crate::value::{ParamValue, Row, RowValue};

    /// splitmix64: a fixed sequence of random numbers.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn chance(&mut self, p: f64) -> bool {
            ((self.next() >> 11) as f64) / ((1u64 << 53) as f64) < p
        }
    }

    fn aligned(t: Timestamp, step: i64) -> Timestamp {
        let instant = Span {
            start: t,
            end: t,
            lo_inc: true,
            hi_inc: true,
        };
        first_bucket(&instant, step).unwrap()
    }

    /// As Python's `test_a_histogram_series_cut_in_halves_keeps_every_bucket_whole`: the two halves'
    /// buckets, edge pieces included, are the span's own.
    #[test]
    fn halves_keep_every_bucket_whole() {
        let t = Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap();
        let mut rng = Rng(7912);
        let mut cut = 0;
        for _ in 0..3000 {
            let step = [1i64, 7, 60, 300, 3600, 21600][rng.below(6) as usize];
            let offset = rng.below(2 * 10u64.pow(11)) as i64 - 10i64.pow(11);
            let mut start = t.plus_micros(offset).unwrap();
            if rng.chance(0.3) {
                start = aligned(start, step);
            }
            let length = rng.below(40 * step as u64 * 1_000_000 + 1) as i64;
            let mut end = start.plus_micros(length).unwrap();
            if rng.chance(0.3) {
                end = aligned(end, step).max(start);
            }
            let span = Span {
                start,
                end,
                lo_inc: rng.chance(0.5),
                hi_inc: rng.chance(0.5),
            };
            if bucket_count(&span, step).unwrap() < 2 {
                continue;
            }
            let (first, second) = halves(&span, step).unwrap();
            let mut both = bucket_spans(&first, step).unwrap();
            both.extend(bucket_spans(&second, step).unwrap());
            assert_eq!(both, bucket_spans(&span, step).unwrap(), "{span:?} {step}");
            assert!(bucket_count(&first, step).unwrap() >= 1);
            assert!(bucket_count(&second, step).unwrap() >= 1);
            cut += 1;
        }
        assert!(cut > 1000, "{cut}");
    }

    const STOPPED: &str = "Received ClickHouse exception, code: 396, server response: Code: 396. DB::Exception: Limit for result exceeded, \
        max rows: 100.00 thousand, current rows: 125.00 thousand. (TOO_MANY_ROWS_OR_BYTES)";
    const OUT_OF_TIME: &str = "Received ClickHouse exception, code: 159, server response: Code: 159. DB::Exception: Timeout exceeded: elapsed \
        30.0 seconds, maximum: 30. (TIMEOUT_EXCEEDED)";

    /// A histogram statement's span: its start and end parameters, and their comparisons.
    fn statement_span(read: &ReadRequest) -> Span {
        let param = |at: usize| -> (bool, Timestamp) {
            let rest = &read.sql[at..];
            let inclusive = rest.starts_with(">= ") || rest.starts_with("<= ");
            let name = rest.split('{').nth(1).unwrap().split(':').next().unwrap();
            let value = read
                .parameters
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v)
                .unwrap();
            let ParamValue::Str(text) = value else {
                panic!("{value:?}")
            };
            (inclusive, as_datetime_text(text).unwrap())
        };
        let lo = read.sql.find("countIf(TimeUnix ").unwrap() + "countIf(TimeUnix ".len();
        let hi = ["TimeUnix <= {", "TimeUnix < {"]
            .iter()
            .filter_map(|p| read.sql.find(p))
            .min()
            .unwrap()
            + "TimeUnix ".len();
        let ((lo_inc, start), (hi_inc, end)) = (param(lo), param(hi));
        Span {
            start,
            end,
            lo_inc,
            hi_inc,
        }
    }

    fn row(cells: Vec<(&str, RowValue)>) -> Row {
        Row::new(cells.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// Python's `_HALVED` series over (09:00, 10:00] in 30-minute buckets, its statements answered by
    /// `answer` (an error text, or one row per bucket); returns each statement's span (start, end,
    /// whether it holds its end) and how the run ended.
    fn halved(
        answer: impl Fn(&[Timestamp]) -> Option<&'static str>,
    ) -> (Vec<(String, String, bool)>, QueryOutcome) {
        let doc = QueryDoc::from_json(
            &Json::parse(
                r#"{"version": "struct-condition/1", "kind": "query", "range": {"last": "1h"}, "result": "time_series", "step": "30m",
                    "queries": [{"name": "A", "signal": "metrics", "groupBy": ["http.route"], "metric": {"metric": "rpc.ms", "space": "p50"}}]}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let options = QueryOptions {
            named_sets: Default::default(),
            metric_types: Vec::new(),
            rollups: None,
            encodings: false,
            deployments: true,
            window_estimates: true,
            budget: None,
            series_buckets: None,
        };
        let t = Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap();
        let mut run = QueryRun::new(
            doc,
            t,
            crate::scope::ReadScope::single("default"),
            "t1",
            options,
            Arc::new(crate::parser::TextParser::new()),
        );
        let mut spans = Vec::new();
        let mut step = run.start();
        loop {
            step = match step {
                QueryStep::NeedRead(read) if read.sql.contains("AS kind") => {
                    run.resume(QueryAnswer::Read(ReadOutcome::Rows(vec![row(vec![
                        ("name", RowValue::Str("rpc.ms".into())),
                        ("kind", RowValue::Str("histogram".into())),
                        ("mono", RowValue::Bool(true)),
                    ])])))
                }
                QueryStep::NeedRead(read) => {
                    let span = statement_span(&read);
                    spans.push((
                        span.start.iso().get(11..16).unwrap().to_string(),
                        span.end.iso().get(11..16).unwrap().to_string(),
                        span.hi_inc,
                    ));
                    let buckets: Vec<Timestamp> = bucket_spans(&span, 1800)
                        .unwrap()
                        .into_iter()
                        .map(|(b, _)| b)
                        .collect();
                    run.resume(QueryAnswer::Read(match answer(&buckets) {
                        Some(error) => ReadOutcome::Failed(ReadError {
                            message: error.into(),
                            type_name: "RuntimeError".into(),
                        }),
                        None => ReadOutcome::Rows(
                            buckets
                                .iter()
                                .map(|b| {
                                    row(vec![
                                        ("b", RowValue::DateTime(*b)),
                                        ("g0", RowValue::Str("/pay".into())),
                                        ("changed", RowValue::Int(0)),
                                        ("bounds", RowValue::Array(vec![RowValue::Float(1.0)])),
                                        ("series", RowValue::Int(1)),
                                        ("layouts", RowValue::Int(1)),
                                        (
                                            "counts",
                                            RowValue::Array(vec![
                                                RowValue::Int(2),
                                                RowValue::Int(0),
                                            ]),
                                        ),
                                        ("total", RowValue::Int(2)),
                                        ("total_sum", RowValue::Float(0.0)),
                                    ])
                                })
                                .collect(),
                        ),
                    }))
                }
                QueryStep::Done(outcome) => return (spans, outcome),
                other => panic!("{other:?}"),
            };
        }
    }

    fn spans_of(expected: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
        expected
            .iter()
            .map(|(s, e, i)| (s.to_string(), e.to_string(), *i))
            .collect()
    }

    /// As Python's `test_a_histogram_statement_stopped_at_a_reads_own_limit_is_read_again_in_halves`
    /// and `test_a_bucket_too_large_on_its_own_fails_the_whole_series_after_its_siblings_answered`.
    #[test]
    fn a_statement_stopped_at_the_reads_own_limit_is_read_again_in_halves() {
        let nine_thirty = Timestamp::parse_iso("2026-10-28T09:30:00Z").unwrap();
        // The whole range fails; its halves are cut at 09:30, the start of its middle bucket, and the
        // second at 10:00. One planned read keeps the failed statements too.
        let (spans, outcome) = halved(|buckets| (buckets.len() > 1).then_some(STOPPED));
        assert_eq!(
            spans,
            spans_of(&[
                ("09:00", "10:00", true),
                ("09:00", "09:30", false),
                ("09:30", "10:00", true),
                ("09:30", "10:00", false),
                ("10:00", "10:00", true),
            ])
        );
        assert_eq!(outcome.planned.len(), 1);
        assert_eq!(outcome.planned[0].reads.len(), 5);
        assert_eq!(
            outcome.planned[0].span,
            Span::window(Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap(), 3600).unwrap()
        );
        let QueryEnd::Result { value, .. } = outcome.end else {
            panic!("{:?}", outcome.end)
        };
        let RowValue::Map(items) = value else {
            panic!("{value:?}")
        };
        let RowValue::Array(points) = &items[0].1 else {
            panic!("{items:?}")
        };
        let got: Vec<(String, RowValue)> = points
            .iter()
            .map(|p| {
                let RowValue::Map(p) = p else { panic!("{p:?}") };
                let field = |k: &str| p.iter().find(|(n, _)| n == k).unwrap().1.clone();
                let RowValue::Str(bucket) = field("bucket") else {
                    panic!("{p:?}")
                };
                (bucket, field("value"))
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("2026-10-28T09:00:00Z".to_string(), RowValue::Float(0.5)),
                ("2026-10-28T09:30:00Z".to_string(), RowValue::Float(0.5)),
                ("2026-10-28T10:00:00Z".to_string(), RowValue::Float(0.5)),
            ]
        );
        // A statement that ran out of time isn't cut: the check's time is shared.
        let (spans, outcome) = halved(|_| Some(OUT_OF_TIME));
        assert_eq!(spans.len(), 1);
        assert!(matches!(&outcome.end, QueryEnd::Failed(t) if t.contains("(TIMEOUT_EXCEEDED)")));
        // A bucket too large on its own fails the series after its siblings answered; 10:00 is never read.
        let (spans, outcome) =
            halved(|buckets| (buckets.len() > 1 || buckets == [nine_thirty]).then_some(STOPPED));
        assert_eq!(
            spans,
            spans_of(&[
                ("09:00", "10:00", true),
                ("09:00", "09:30", false),
                ("09:30", "10:00", true),
                ("09:30", "10:00", false),
            ])
        );
        assert!(
            matches!(&outcome.end, QueryEnd::Failed(t) if t.contains("(TOO_MANY_ROWS_OR_BYTES)"))
        );
    }
}
