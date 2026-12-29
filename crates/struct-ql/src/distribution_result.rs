//! A query document's `distribution` result (`results`: `_distribution`,
//! `_log_duration_buckets`, `_metric_distribution`, and the heatmap's `heatmap_step`,
//! `_heatmap_step` and `_check_heatmap_shift`).
//!
//! A traces or logs field's values are counted in ClickHouse: `buckets` equal-width buckets between
//! the minimum and the maximum, or with `scale: "log"` powers of two of a duration in milliseconds
//! (exact zero apart); `count: "traces"` buckets each matching trace's duration. With `step` the same
//! statement also counts each bucket per epoch-aligned step (a heatmap), the step widened until the
//! range fits `MAX_HEATMAP_STEPS` steps and `MAX_HEATMAP_CELLS` cells. A histogram metric's
//! distribution counts its own buckets: those of the bounds most of its series carry, the other
//! series counted in `skippedSeries`, with percentiles interpolated in the summed buckets; a heatmap
//! of it reads the bounds first, then the counts per step (at most three reads).

use crate::compile::backend::CompileRequest;
use crate::compile::decode::{finite, histogram_value};
use crate::compile::observation::{check_capture_metadata_of, TypedRead};
use crate::compile::raw::{histogram_distribution_sql, observation_side};
use crate::compile::runner::{query_error, Runner};
use crate::compile::spans::{bucket_count, bucket_spans, Span};
use crate::compile::sql::{default_resolver, scalar, Params};
use crate::contract::{Duration, Query, QueryDoc, Signal, MAX_HEATMAP_CELLS, MAX_HEATMAP_STEPS};
use crate::derived::DerivedResolver;
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::view;
use crate::fields_result::{base_where, row_settings};
use crate::interfaces::MetricType;
use crate::omap::OMap;
use crate::pyfmt::str_repr;
use crate::results::{obj, shifted};
use crate::row_results::{column, every_trace_span, int, matched_trace_spans, MATCHED};
use crate::value::{Row, RowValue, SettingValue};

/// `results._HISTOGRAM_LAYOUT_READS`: a histogram heatmap's reads at most; its bounds come with each
/// read, and a wider step reads them again.
const HISTOGRAM_LAYOUT_READS: usize = 3;

/// `results._HEATMAP_STEPS`: the steps a heatmap widens to, finest first; past the last, whole days. A
/// dashboard's time series widens to the same ladder ([`crate::results::series_step`]).
const HEATMAP_STEPS: [(&str, i64); 18] = [
    ("1s", 1),
    ("2s", 2),
    ("5s", 5),
    ("10s", 10),
    ("15s", 15),
    ("30s", 30),
    ("1m", 60),
    ("2m", 120),
    ("5m", 300),
    ("10m", 600),
    ("15m", 900),
    ("30m", 1800),
    ("1h", 3600),
    ("2h", 7200),
    ("3h", 10_800),
    ("6h", 21_600),
    ("12h", 43_200),
    ("1d", 86_400),
];

/// `results._MAX_DAY_STEPS`: the whole-day widths `_finest_step` tries past [`HEATMAP_STEPS`].
const MAX_DAY_STEPS: i64 = 10_000;

const DAY: i64 = 86_400;

/// `results._trace_duration_settings`: a trace distribution groups every span in the range by its
/// trace, so past 200 MB of the statement's memory the grouping spills to disk. The groups are read
/// back from every spilled file at once, a block of each, so the blocks are 64 KiB, not 1 MiB.
/// ClickHouse's share of the memory limit and its sizes from an earlier run are off: either can move
/// the point where the grouping spills. The statement runs on two threads: each holds groups and
/// buffers of its own, and more would take a small server's CPUs from its other reads.
fn trace_duration_settings() -> [(String, SettingValue); 5] {
    [
        (
            "max_bytes_before_external_group_by",
            SettingValue::Int(200_000_000),
        ),
        (
            "max_bytes_ratio_before_external_group_by",
            SettingValue::Int(0),
        ),
        (
            "collect_hash_table_stats_during_aggregation",
            SettingValue::Int(0),
        ),
        ("temporary_files_buffer_size", SettingValue::Int(65_536)),
        ("max_threads", SettingValue::Int(2)),
    ]
    .map(|(name, value)| (name.to_string(), value))
}

/// `results._MAX_MATCHED_TRACES`: the most trace IDs a filtered trace distribution holds in memory;
/// ClickHouse can't spill them, and past 524,288 the table that holds them doubles.
const MAX_MATCHED_TRACES: i64 = 500_000;

/// `results._WHOLE_SET`: refuses a statement whose sets would stop at their limit without an error,
/// and hold some of the traces. It asks for `throw`, but a reader's own setting takes that place.
const WHOLE_SET: &str = " WHERE throwIf(getSetting('set_overflow_mode') != 'throw') = 0";

/// `results._SET_NOT_HELD`: a set stopped at `max_rows_in_set`, and [`WHOLE_SET`]'s refusal.
const SET_NOT_HELD: [Option<u64>; 2] = [Some(191), Some(395)];

/// A heatmap's or a dashboard series' step: its text (the document's, one of [`HEATMAP_STEPS`], or
/// whole days such as `12d`, past the longest duration a document may write) and its seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) text: String,
    pub(crate) seconds: i64,
}

impl Step {
    pub(crate) fn of(step: &Duration) -> Step {
        Step {
            text: step.text().to_string(),
            seconds: step.seconds(),
        }
    }

    /// `duration_seconds(step) * 1_000_000_000`.
    fn nanos(&self) -> i128 {
        i128::from(self.seconds) * 1_000_000_000
    }
}

/// `f"{n:,}"`.
pub(crate) fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `math.ldexp(1.0, i)` for a normal binary exponent.
fn ldexp_one(i: i64) -> Option<f64> {
    (-1022..=1023)
        .contains(&i)
        .then(|| f64::from_bits(u64::try_from(i + 1023).unwrap_or(0) << 52))
}

/// `results.heatmap_max_steps`: the most steps a heatmap of `buckets` buckets has.
pub(crate) fn heatmap_max_steps(buckets: i64) -> i64 {
    MAX_HEATMAP_STEPS.min(MAX_HEATMAP_CELLS.div_euclid(buckets.max(1)))
}

/// Python's `OverflowError` out of a bucket count: a step edge past `datetime`'s range.
pub(crate) struct Overflow;

/// `_finest_step`'s `fits`: whether `width`-second epoch-aligned buckets over every span number at
/// most `most`, asked in order (`all` stops at the first that doesn't fit).
fn fits(spans: &[Span], width: i64, most: i64) -> Result<bool, Overflow> {
    for s in spans {
        match bucket_count(s, width) {
            None => return Err(Overflow),
            Some(n) if n > most => return Ok(false),
            Some(_) => {}
        }
    }
    Ok(true)
}

fn overflow() -> Fail {
    Refusal::invalid(
        "a heatmap step's buckets leave the times Python can represent (Python raises OverflowError)",
    )
    .into()
}

/// `_finest_step`'s first two tries: `step` when its epoch-aligned buckets over every span number at
/// most `most`; else the finest step of [`HEATMAP_STEPS`] wider than it that fits; None when none
/// does. Err where a bucket count leaves `datetime`'s range (Python raises `OverflowError`).
pub(crate) fn finest_rung(
    spans: &[Span],
    step: &Step,
    most: i64,
) -> Result<Option<Step>, Overflow> {
    if fits(spans, step.seconds, most)? {
        return Ok(Some(step.clone()));
    }
    for (text, width) in HEATMAP_STEPS {
        if width > step.seconds && fits(spans, width, most)? {
            return Ok(Some(Step {
                text: text.to_string(),
                seconds: width,
            }));
        }
    }
    Ok(None)
}

/// `results._first_day`: the narrowest whole-day width that could hold `span` in `most` buckets and
/// is wider than `seconds` (no narrower one fits, so the whole-day search starts there). Err (what
/// the caller's refusal says of the range) for a range past 64 bits of seconds, and for `most` 0,
/// which its callers refuse first (Python raises `ZeroDivisionError`). `int(total_seconds())`
/// truncates the correctly rounded seconds. A day times `most` is taken in 128 bits, as Python's
/// integers never overflow, so any `most` but 0 has a start. For a `most` below 0 the range's term is
/// never positive, in Rust's Euclidean division as in Python's floor division, so the start is
/// Python's too.
pub(crate) fn first_day(span: &Span, seconds: i64, most: i64) -> Result<i64, &'static str> {
    let total = span.seconds().trunc();
    let total = if total.is_finite() && total.abs() < 9.0e18 {
        total as i64
    } else {
        return Err("past 64 bits of seconds");
    };
    let per = i128::from(DAY) * i128::from(most);
    if per == 0 {
        return Err("in no bucket (Python raises ZeroDivisionError)");
    }
    // Its size is at most the range's days and one, below or above 0: it fits 64 bits.
    let term = i64::try_from(-((-i128::from(total)).div_euclid(per)))
        .map_err(|_| "past 64 bits of seconds")?;
    Ok(2.max(seconds / DAY + 1).max(term))
}

/// `_finest_step`'s last try: the finest whole number of days from `first` whose epoch-aligned
/// buckets over every span number at most `most`, of [`MAX_DAY_STEPS`] tried; None when none of those
/// fits, or a step edge passes `datetime`'s year 9999 (no wider step fits either).
pub(crate) fn finest_days(spans: &[Span], first: i64, most: i64) -> Option<Step> {
    for days in first..first.saturating_add(MAX_DAY_STEPS) {
        let width = days.checked_mul(DAY)?;
        match fits(spans, width, most) {
            Ok(true) => {
                return Some(Step {
                    text: format!("{days}d"),
                    seconds: width,
                })
            }
            Ok(false) => {}
            Err(Overflow) => break,
        }
    }
    None
}

/// `results.heatmap_step`: `step`, or the finest wider step whose epoch-aligned buckets over `span`,
/// and over the shifted `read` span when given, number at most [`heatmap_max_steps`].
pub(crate) fn heatmap_step(
    span: Span,
    step: &Step,
    buckets: i64,
    read: Option<Span>,
) -> Result<Step, Fail> {
    if buckets < 1 {
        return Err(Refusal::invalid(format!(
            "a heatmap of {buckets} buckets (Python raises ZeroDivisionError)"
        ))
        .into());
    }
    let (seconds, most) = (step.seconds, heatmap_max_steps(buckets));
    let spans: Vec<Span> = std::iter::once(span).chain(read).collect();
    if most < 1 {
        // no step fits, however wide: refuse rather than search for one
        return Err(ConditionError::new(
            format!(
                "{} buckets don't fit one heatmap step: a heatmap holds at most {} cells",
                thousands(buckets),
                thousands(MAX_HEATMAP_CELLS)
            ),
            "leave out `step` to read the distribution without steps",
        )
        .into());
    }
    if let Some(found) = finest_rung(&spans, step, most).map_err(|_| overflow())? {
        return Ok(found);
    }
    if most == 1
        && spans
            .iter()
            .any(|s| s.start.timestamp() < 0.0 && 0.0 < s.end.timestamp())
    {
        // every epoch-aligned step ends at 1970-01-01
        return Err(ConditionError::new(
            format!(
                "{} buckets fit one heatmap step of {} cells, and no epoch-aligned step holds a range that crosses 1970-01-01 in one",
                thousands(buckets),
                thousands(MAX_HEATMAP_CELLS)
            ),
            "start the range after 1970-01-01, or leave out `step` to read the distribution without steps",
        )
        .into());
    }
    // No step narrower than the range divided by `most` fits, so the search starts there and tries a
    // bounded number of days.
    let first = first_day(&span, seconds, most)
        .map_err(|problem| Refusal::invalid(format!("a heatmap range {problem}")))?;
    if let Some(found) = finest_days(&spans, first, most) {
        return Ok(found);
    }
    Err(ConditionError::new(
        format!(
            "no epoch-aligned step from {} to {} days holds this range in {} steps of {} buckets",
            thousands(first),
            thousands(first + MAX_DAY_STEPS - 1),
            thousands(most),
            thousands(buckets)
        ),
        "use a shorter range, or leave out `step` to read the distribution without steps",
    )
    .into())
}

/// `results._heatmap_step`: a heatmap's step over the unshifted `span`, or None for a distribution
/// without `step` or of a histogram metric (its bucket count comes with its read). Its output
/// query's shift must be a whole number of the step used.
pub(crate) fn heatmap_step_of(doc: &QueryDoc, span: Span) -> Result<Option<Step>, Fail> {
    let Some(requested) = &doc.step else {
        return Ok(None);
    };
    if doc.reads_histogram_metric() {
        return Ok(None);
    }
    let Some(buckets) = doc.buckets else {
        return Err(Refusal::invalid("a heatmap without `buckets` (Python's assert fails)").into());
    };
    let step = heatmap_step(span, &Step::of(requested), buckets, None)?;
    let outputs = doc.resolved_outputs();
    let first = outputs
        .first()
        .ok_or_else(|| Refusal::invalid("a document without outputs (Python raises IndexError)"))?;
    if let Some(q) = doc.queries.iter().find(|q| &q.name == first) {
        check_heatmap_shift(doc, q, &step, buckets)?;
    }
    Ok(Some(step))
}

/// `results._check_heatmap_shift`: a shifted heatmap's labels line up only when the shift is a whole
/// number of the step used.
fn check_heatmap_shift(doc: &QueryDoc, q: &Query, step: &Step, buckets: i64) -> Result<(), Fail> {
    let Some(shift) = &q.shift else {
        return Ok(());
    };
    if shift.seconds().rem_euclid(step.seconds) == 0 {
        return Ok(());
    }
    let requested = doc.step.as_ref().map(Duration::text);
    let widened = if requested == Some(step.text.as_str()) {
        String::new()
    } else {
        format!(
            " (Struct widened {} to {} to fit {} steps of {buckets} buckets)",
            requested.unwrap_or("None"),
            step.text,
            thousands(heatmap_max_steps(buckets))
        )
    };
    Err(ConditionError::new(
        format!(
            "query {}: shift {} isn't a whole number of {} steps{widened}, so its steps wouldn't line up",
            str_repr(&q.name),
            shift.text(),
            step.text
        ),
        "use a shift that is a multiple of the step, a step that divides the shift, or a shorter range",
    )
    .into())
}

/// `results._check_histogram_distribution`: a metric's distribution counts an explicit-bucket
/// histogram's buckets; any other metric is refused, before any data is read.
pub(crate) fn check_histogram_distribution(runner: &Runner, doc: &QueryDoc) -> Result<(), Fail> {
    let outputs = doc.resolved_outputs();
    let q = outputs
        .first()
        .and_then(|first| doc.queries.iter().find(|q| &q.name == first))
        .ok_or_else(|| Refusal::invalid("no output query (Python raises StopIteration)"))?;
    let Some(m) = &q.metric else {
        return Err(
            Refusal::invalid("a metrics query without a metric (Python's assert fails)").into(),
        );
    };
    let name = &m.metric;
    let mtype = runner.metric_type(name)?;
    if mtype != MetricType::Histogram {
        let t = mtype.as_str();
        return Err(ConditionError::new(
            format!("{name} is a {t}, and a distribution counts a histogram metric's buckets"),
            format!("use a histogram metric, or result time_series or table for a {t}"),
        )
        .into());
    }
    if runner.exponential_histograms.contains(name) {
        return Err(ConditionError::new(
            format!("{name} is an exponential histogram, which has no explicit bucket bounds to count"),
            "read its percentiles with result time_series or table (a percentile space such as p50 or p99.9), or use a histogram with explicit buckets",
        )
        .into());
    }
    Ok(())
}

/// `float(value)` of a column.
fn float(value: &RowValue, name: &str) -> Result<f64, Fail> {
    value
        .py_float()
        .map_err(|e| Refusal::invalid(format!("column {name}: {} (Python raises)", e.0)).into())
}

/// `int(value)` of any value Python's `int()` reads.
fn whole(value: &RowValue, name: &str) -> Result<i128, Fail> {
    value
        .py_int()
        .map_err(|e| Refusal::invalid(format!("column {name}: {} (Python raises)", e.0)).into())
}

/// Python's unbounded integer sum, here within 128 bits.
fn add(a: i128, b: i128) -> Result<i128, Fail> {
    a.checked_add(b).ok_or_else(|| {
        Refusal::unsupported(
            "a distribution count past 128 bits (Python's integers don't overflow)",
        )
        .into()
    })
}

/// A list of counts as JSON.
fn ints(values: &[i128]) -> RowValue {
    RowValue::Array(values.iter().map(|n| RowValue::Int(*n)).collect())
}

/// `results._with_steps`: `step`, `steps`, and `requestedStep` when the step was widened.
fn with_steps(
    mut items: Vec<(&str, RowValue)>,
    doc: &QueryDoc,
    step: &Step,
    steps: Vec<RowValue>,
) -> RowValue {
    items.push(("step", RowValue::Str(step.text.clone())));
    items.push(("steps", RowValue::Array(steps)));
    let requested = doc.step.as_ref().map(Duration::text);
    if requested != Some(step.text.as_str()) {
        items.push((
            "requestedStep",
            RowValue::Str(requested.unwrap_or("").to_string()),
        ));
    }
    obj(items)
}

/// The heatmap's steps: every epoch-aligned step overlapping `labels` (the unshifted range), each with
/// the counts the shifted read filed under it (`(b - shift) // seconds`), or zeros.
fn heatmap_steps(
    labels: Span,
    step: &Step,
    shift: i64,
    per_step: &OMap<i128, Vec<i128>>,
    size: usize,
) -> Result<Vec<RowValue>, Fail> {
    let buckets = bucket_spans(&labels, step.seconds).ok_or_else(overflow)?;
    let mut out = Vec::with_capacity(buckets.len());
    for (b, _) in buckets {
        let at = b.timestamp().trunc();
        if !at.is_finite() || at.abs() >= 9.0e18 {
            return Err(overflow());
        }
        let k = i128::from((at as i64 - shift).div_euclid(step.seconds));
        let counts = match per_step.get(&k) {
            Some(counts) => ints(counts),
            None => ints(&vec![0; size]),
        };
        out.push(obj(vec![
            ("bucket", RowValue::Str(b.iso())),
            ("counts", counts),
        ]));
    }
    Ok(out)
}

/// `_distribution`'s `values`: one source's numeric values of the field (and their step), the field
/// read first, through a resolver of its own source, then the rows' bounds.
fn values(
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
    field: &str,
    at: &str,
) -> Result<String, Fail> {
    let q = request.query;
    let base = |s: Signal, n: &str| match typed {
        Some(t) => t.resolve(s, n),
        None => default_resolver(s, n),
    };
    let derived = DerivedResolver::new(&q.derived, &base, params);
    // numeric, whatever the field's kind; non-numbers are NULL and left out
    let expr = scalar(derived.resolve(q.signal, field)?, field, "a distribution")?.num_sql;
    let table = match typed {
        Some(_) => TypedRead::RELATION,
        None => view(q.signal),
    };
    let mut where_ = base_where(request, params, typed)?;
    where_.push(format!("isNotNull({expr})"));
    let sql = format!(
        "SELECT {expr} AS v{at} FROM {table} WHERE {}",
        where_.join(" AND ")
    );
    match typed {
        None => Ok(sql),
        Some(typed) => typed.bind(&sql, params),
    }
}

/// `results._distribution`: the field's values counted in ClickHouse: equal-width buckets between
/// the minimum and the maximum (every bucket listed, the last holding the maximum), or log duration
/// buckets; with `step`, per epoch-aligned step too. `span` is the unshifted range: the query's
/// shift moves the read, and the steps keep the unshifted labels.
pub(crate) async fn distribution(
    runner: &mut Runner,
    doc: &QueryDoc,
    q: &Query,
    span: Span,
    step: Option<Step>,
) -> Result<RowValue, Fail> {
    let Some(field) = doc.field.as_deref() else {
        return Err(
            Refusal::invalid("a distribution without `field` (Python's assert fails)").into(),
        );
    };
    let params = Params::new();
    let parser = runner.parser.clone();
    check_capture_metadata_of(
        q,
        runner.observations.as_deref(),
        &*parser,
        Some(field),
        &[],
    )?;
    let shift = q.shift.as_ref().map_or(0, Duration::seconds);
    let labels = span;
    let span = shifted(span, q)?;
    let step_ns = step.as_ref().map(Step::nanos);
    let k = if step_ns.is_some() { ", k" } else { "" };
    let log = doc.scale.as_deref() == Some("log");
    if !log && doc.buckets.is_none() {
        return Err(
            Refusal::invalid("a distribution without `buckets` (Python's assert fails)").into(),
        );
    }
    let n = doc.buckets.unwrap_or(0);
    let counted = |source: &str| {
        if log {
            return log_buckets_sql(source);
        }
        format!(
            "WITH (SELECT tuple(min(v), max(v)) FROM ({source})) AS lohi SELECT if(lohi.2 = lohi.1, 0, least(toUInt64(floor((v - lohi.1) / ((lohi.2 - lohi.1) / {n}))), {})) AS i{k}, count() AS c, any(lohi.1) AS lo, any(lohi.2) AS hi FROM ({source}) GROUP BY i{k}",
            i128::from(n) - 1
        )
    };
    let rows = if doc.count.as_deref() == Some("traces") {
        let at = step_ns.map_or_else(String::new, |ns| format!(", intDiv(min(ts), {ns}) AS k"));
        trace_durations(runner, q, span, &at, &counted).await?
    } else {
        let at = step_ns.map_or_else(String::new, |ns| {
            format!(", intDiv(toUnixTimestamp64Nano(Timestamp), {ns}) AS k")
        });
        // One statement over both sources: the bounds are shared, so each value is bucketed once.
        let source = runner.with_request(q, span, |request| {
            let typed = observation_side(request, &params, None)?;
            let today = values(request, &params, None, field, &at)?;
            match typed {
                None => Ok(today),
                Some(typed) => Ok(format!(
                    "{today} UNION ALL {}",
                    values(request, &params, Some(&typed), field, &at)?
                )),
            }
        })?;
        runner
            .execute(counted(&source), params.into_values(), &[])
            .await?
    };
    if log {
        return log_duration_buckets(&rows);
    }
    let Some(first) = rows.first() else {
        let empty = vec![("buckets", RowValue::Array(Vec::new()))];
        return Ok(match &step {
            Some(step) => with_steps(empty, doc, step, Vec::new()),
            None => obj(empty),
        });
    };
    let (lo, hi) = (
        float(column(first, "lo")?, "lo")?,
        float(column(first, "hi")?, "hi")?,
    );
    let mut counts: OMap<i128, i128> = OMap::new();
    for r in &rows {
        let i = whole(column(r, "i")?, "i")?;
        let before = counts.get(&i).copied().unwrap_or(0);
        counts.insert(i, add(before, int(r, "c")?)?);
    }
    let width = (hi - lo) / n as f64;
    let size = usize::try_from(n).unwrap_or(0);
    let mut buckets = Vec::with_capacity(size);
    for i in 0..n {
        let upper = if i < n - 1 {
            lo + (i + 1) as f64 * width
        } else {
            hi
        };
        buckets.push(obj(vec![
            ("lower", RowValue::Float(lo + i as f64 * width)),
            ("upper", RowValue::Float(upper)),
            (
                "count",
                RowValue::Int(counts.get(&i128::from(i)).copied().unwrap_or(0)),
            ),
        ]));
    }
    let items = vec![("buckets", RowValue::Array(buckets))];
    let Some(step) = &step else {
        return Ok(obj(items));
    };
    let mut per_step: OMap<i128, Vec<i128>> = OMap::new();
    for r in &rows {
        let k = whole(column(r, "k")?, "k")?;
        per_step.setdefault(k, vec![0; size]);
        let i = whole(column(r, "i")?, "i")?;
        let c = int(r, "c")?;
        // `cells[i]`: a negative index counts from the end, as in Python.
        let at = if i < 0 { i + i128::from(n) } else { i };
        let cell = per_step
            .get_mut(&k)
            .and_then(|cells| usize::try_from(at).ok().and_then(|at| cells.get_mut(at)))
            .ok_or_else(|| {
                Refusal::invalid(format!(
                    "bucket {i} of a {n}-bucket heatmap (Python raises IndexError)"
                ))
            })?;
        *cell = add(*cell, c)?;
    }
    let steps = heatmap_steps(labels, step, shift, &per_step, size)?;
    Ok(with_steps(items, doc, step, steps))
}

/// `results._trace_durations`: `counted`'s rows over each matching trace's duration `v` in
/// milliseconds, as `trace_summary` measures it (and `at`, its step).
///
/// The IDs of the traces a filter matches are held in memory, which reads little for a filter that
/// matches few. One that matches more than [`MAX_MATCHED_TRACES`] stops there, and its traces are
/// found in the grouping instead: every trace in the range is grouped, which can spill, and those
/// without a matching span are left out. With no filter every trace matches.
///
/// ClickHouse 26.8 has a new way of grouping (`enable_adaptive_aggregator`) that is slower here once
/// it spills. Older versions refuse that setting's name, but it doesn't group by a nullable key.
async fn trace_durations(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    at: &str,
    counted: &(dyn Fn(&str) -> String + Sync),
) -> Result<Vec<Row>, Fail> {
    let durations = |spans: &str, where_: &str, having: &str| {
        counted(&format!(
            "SELECT (max(finish) - min(ts)) / 1000000 AS v{at} FROM ({spans}){where_} GROUP BY toNullable(trace){having}"
        ))
    };
    let settings = trace_duration_settings();
    let mut having = "";
    if q.filter.is_some() {
        let params = Params::new();
        let spans = matched_trace_spans(runner, q, span, &params)?;
        let sql = durations(&spans, WHOLE_SET, "");
        let mut held = settings.to_vec();
        held.extend(
            [
                ("max_rows_in_set", SettingValue::Int(MAX_MATCHED_TRACES)),
                ("set_overflow_mode", SettingValue::Str("throw".into())),
            ]
            .map(|(name, value)| (name.to_string(), value)),
        );
        let read = runner.execute_or_cause(sql, params.into_values(), &held);
        match read.await? {
            Ok(rows) => return Ok(rows),
            Err(cause) if SET_NOT_HELD.contains(&cause.server_error_code()?) => {}
            Err(cause) => return Err(Fail::QueryFailed(query_error(&cause))),
        }
        having = MATCHED;
    }
    let params = Params::new();
    let sql = durations(&every_trace_span(runner, q, span, &params)?, "", having);
    runner.execute(sql, params.into_values(), &settings).await
}

/// `results._ZERO_INDEX`: the log bucket of exact zero, outside the Float64 exponent range.
const ZERO_INDEX: i128 = -1024;

/// `results._log_buckets_sql`: counts by the Float64 exponent, which gives exact edges even just
/// below a power of two.
fn log_buckets_sql(source: &str) -> String {
    format!("SELECT if(v = 0, {ZERO_INDEX}, toInt32(bitShiftRight(reinterpretAsUInt64(v), 52)) - 1023) AS i, count() AS c FROM ({source}) GROUP BY i")
}

/// `results._log_duration_buckets`: the buckets of [`log_buckets_sql`]'s rows.
fn log_duration_buckets(rows: &[Row]) -> Result<RowValue, Fail> {
    let mut counts: OMap<i128, i128> = OMap::new();
    for row in rows {
        let i = whole(column(row, "i")?, "i")?;
        counts.insert(i, int(row, "c")?);
    }
    let mut buckets = Vec::new();
    let zero = counts.get(&ZERO_INDEX).copied().unwrap_or(0);
    if zero != 0 {
        buckets.push(obj(vec![
            ("lower", RowValue::Float(0.0)),
            ("upper", RowValue::Float(0.0)),
            ("count", RowValue::Int(zero)),
        ]));
    }
    let indexes: Vec<i128> = counts
        .keys()
        .copied()
        .filter(|i| *i != ZERO_INDEX)
        .collect();
    if let (Some(lo), Some(hi)) = (indexes.iter().min(), indexes.iter().max()) {
        if *lo < -20 || *hi > 44 {
            return Err(ConditionError::new(
                "log duration distribution found an invalid duration",
                "check that matching durations are nonnegative nanosecond values",
            )
            .into());
        }
        for i in *lo..=*hi {
            let exponent = i64::try_from(i).unwrap_or(0);
            let (Some(lower), Some(upper)) = (ldexp_one(exponent), ldexp_one(exponent + 1)) else {
                return Err(Refusal::invalid("a log bucket past the binary exponents").into());
            };
            buckets.push(obj(vec![
                ("lower", RowValue::Float(lower)),
                ("upper", RowValue::Float(upper)),
                ("count", RowValue::Int(counts.get(&i).copied().unwrap_or(0))),
            ]));
        }
    }
    Ok(obj(vec![("buckets", RowValue::Array(buckets))]))
}

/// A bound set, compared as Python compares tuples of floats (`==` on each; NaN is refused, since a
/// NaN key never equals another in Python's dicts).
type Bounds = Vec<f64>;

fn same_bounds(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x == y)
}

/// Python's `<` between the keys `(-n, -len(b), b)` of `_metric_distribution`'s `min`.
fn ranks_before(a: (i128, &[f64]), b: (i128, &[f64])) -> bool {
    if a.0 != b.0 {
        return a.0 > b.0;
    }
    if a.1.len() != b.1.len() {
        return a.1.len() > b.1.len();
    }
    for (x, y) in a.1.iter().zip(b.1) {
        if x != y {
            return x < y;
        }
    }
    false
}

/// A row's `bounds`: `tuple(float(b) for b in r["bounds"])`.
fn row_bounds(row: &Row) -> Result<Bounds, Fail> {
    let RowValue::Array(items) = column(row, "bounds")? else {
        return Err(Refusal::unsupported("histogram bounds read as other than an array").into());
    };
    let bounds = items
        .iter()
        .map(|b| float(b, "bounds"))
        .collect::<Result<Bounds, Fail>>()?;
    if bounds.iter().any(|b| b.is_nan()) {
        return Err(Refusal::unsupported(
            "a NaN histogram bound (Python's dict keys of NaN bounds never match)",
        )
        .into());
    }
    Ok(bounds)
}

/// `_metric_distribution`'s `layout`: the bound set most series carry (None when no series is
/// filed under one; empty for a one-bucket histogram), its `layout` id (0 when the rows carry
/// none), and the series left out (on other bounds, or bounds that changed). A kept row's bounds
/// are `keep`.
struct Layout {
    common: Option<Bounds>,
    id: i128,
    skipped: i128,
}

/// A bound set's dict key: each bound's bits, `-0.0` read as `0.0`, so two keys are equal exactly when
/// Python's tuples of those floats are (`==` on each; a NaN bound is refused before it gets a key).
fn bounds_key(bounds: &[f64]) -> Vec<u64> {
    bounds
        .iter()
        .map(|b| if *b == 0.0 { 0.0f64 } else { *b }.to_bits())
        .collect()
}

/// One bound set of `layout`'s dicts: its first form, its series count and its `layout` id.
struct BoundSet {
    bounds: Bounds,
    series: i128,
    id: i128,
}

fn layout(found: &[Row], keep: &[f64]) -> Result<Layout, Fail> {
    // `series` and `ids`, two dicts with the same keys, as one indexed by `bounds_key`: a bound set keeps
    // its first place and its first form, and takes each later row's series count and id.
    let mut sets: OMap<Vec<u64>, BoundSet> = OMap::new();
    let mut changed: i128 = 0;
    for r in found {
        let bounds = if r.get("kept").is_some_and(RowValue::truthy) {
            keep.to_vec()
        } else {
            row_bounds(r)?
        };
        let series = whole(column(r, "series")?, "series")?;
        let id = match r.get("layout") {
            Some(v) if v.truthy() => whole(v, "layout")?,
            _ => 0,
        };
        let key = bounds_key(&bounds);
        match sets.get_mut(&key) {
            Some(set) => {
                set.series = series;
                set.id = id;
            }
            None => sets.insert(key, BoundSet { bounds, series, id }),
        }
        changed = whole(column(r, "changed")?, "changed")?;
    }
    // `min(filed, key=lambda b: (-filed[b], -len(b), b))`: the first of the filed sets that ranks first.
    let mut common: Option<(&Vec<u64>, &BoundSet)> = None;
    for (key, set) in sets.iter().filter(|(_, set)| set.series > 0) {
        if common
            .is_none_or(|(_, c)| ranks_before((set.series, &set.bounds), (c.series, &c.bounds)))
        {
            common = Some((key, set));
        }
    }
    let mut skipped = changed;
    let Some((common_key, common)) = common else {
        for (_, set) in sets.iter() {
            skipped = add(skipped, set.series)?;
        }
        return Ok(Layout {
            common: None,
            id: 0,
            skipped,
        });
    };
    for (key, set) in sets.iter() {
        if set.series > 0 && key != common_key {
            skipped = add(skipped, set.series)?;
        }
    }
    Ok(Layout {
        common: Some(common.bounds.clone()),
        id: common.id,
        skipped,
    })
}

/// `_metric_distribution`'s `counts`: each step's counts of the rows of `bounds` (or the kept rows),
/// per bucket, cut to the bound set's buckets.
fn step_counts(found: &[Row], bounds: &[f64], kept: bool) -> Result<OMap<i128, Vec<i128>>, Fail> {
    let mut per_step: OMap<i128, Vec<i128>> = OMap::new();
    for r in found {
        let matches = if kept {
            r.get("kept").is_some_and(RowValue::truthy)
        } else {
            same_bounds(&row_bounds(r)?, bounds)
        };
        if !matches {
            continue;
        }
        let counts = column(r, "counts")?;
        if !counts.truthy() {
            continue;
        }
        let RowValue::Array(counts) = counts else {
            return Err(
                Refusal::unsupported("histogram counts read as other than an array").into(),
            );
        };
        let key = whole(column(r, if kept { "step_k" } else { "k" })?, "k")?;
        per_step.setdefault(key, vec![0; bounds.len() + 1]);
        let Some(cells) = per_step.get_mut(&key) else {
            continue;
        };
        for (cell, n) in cells.iter_mut().zip(counts) {
            *cell = add(*cell, whole(n, "counts")?)?;
        }
    }
    Ok(per_step)
}

/// One read of `histogram_distribution_sql` over the shifted range, with the metric read's settings.
async fn histogram_rows(
    runner: &mut Runner,
    q: &Query,
    read_span: Span,
    settings: &[(String, SettingValue)],
    step: Option<&Step>,
    layout_only: bool,
    keep: Option<i128>,
) -> Result<Vec<Row>, Fail> {
    let params = Params::new();
    let step_ns = step.map(Step::nanos);
    let sql = runner.with_request(q, read_span, |request| {
        histogram_distribution_sql(request, &params, step_ns, layout_only, keep)
    })?;
    runner.execute(sql, params.into_values(), settings).await
}

/// `results._metric_distribution`: an explicit-bucket histogram metric's counts per bucket of its
/// most common bounds (ties: more buckets, then smaller bounds), the series on other bounds or
/// whose bounds change in the range counted in `skippedSeries`; `percentiles` interpolate within
/// the summed buckets. With `step` the counts are read per epoch-aligned step under the heatmap's
/// caps: the bounds first, then the counts of those bounds, read again (at most
/// [`HISTOGRAM_LAYOUT_READS`] reads in all) while new data changes the common bounds. `span` is the
/// unshifted range.
pub(crate) async fn metric_distribution(
    runner: &mut Runner,
    doc: &QueryDoc,
    q: &Query,
    span: Span,
) -> Result<RowValue, Fail> {
    let shift = q.shift.as_ref().map_or(0, Duration::seconds);
    let read_span = shifted(span, q)?;
    let settings = row_settings(runner, q, read_span)?;
    let mut step: Option<Step> = None;
    let bounds: Bounds;
    let per_step: OMap<i128, Vec<i128>>;
    let skipped: i128;
    match &doc.step {
        None => {
            let found = histogram_rows(runner, q, read_span, &settings, None, false, None).await?;
            let l = layout(&found, &[])?;
            skipped = l.skipped;
            bounds = l.common.clone().unwrap_or_default();
            per_step = match &l.common {
                Some(common) => step_counts(&found, common, false)?,
                None => OMap::new(),
            };
        }
        Some(requested) => {
            // The bucket count first (a layout read), so the step is chosen before any per-step
            // row is read; each counts read keeps only that layout's counts, and says whether the
            // layout is still the common one.
            let requested = Step::of(requested);
            let found = histogram_rows(runner, q, read_span, &settings, None, true, None).await?;
            let mut l = layout(&found, &[])?;
            let mut reads = 1;
            let mut counted = OMap::new();
            let mut b = l.common.clone().unwrap_or_default();
            let cells = |b: &Bounds| i64::try_from(b.len()).unwrap_or(i64::MAX - 1) + 1;
            let mut chosen = heatmap_step(span, &requested, cells(&b), Some(read_span))?;
            while l.common.is_some() {
                let found = histogram_rows(
                    runner,
                    q,
                    read_span,
                    &settings,
                    Some(&chosen),
                    false,
                    Some(l.id),
                )
                .await?;
                reads += 1;
                l = layout(&found, &b)?;
                if l.common.as_deref().is_some_and(|c| same_bounds(c, &b)) {
                    counted = step_counts(&found, &b, true)?;
                    break;
                }
                if reads == HISTOGRAM_LAYOUT_READS {
                    let name = q.metric.as_ref().map_or(&q.name, |m| &m.metric);
                    return Err(ConditionError::new(
                        format!(
                            "{name}'s common bucket bounds changed on each of {reads} reads, so its heatmap never fit {} cells",
                            thousands(MAX_HEATMAP_CELLS)
                        ),
                        "use a wider step or a fixed range (range.start and range.end) that new data doesn't reach",
                    )
                    .into());
                }
                b = l.common.clone().unwrap_or_default();
                chosen = heatmap_step(span, &requested, cells(&b), Some(read_span))?;
            }
            check_heatmap_shift(doc, q, &chosen, cells(&b))?;
            skipped = l.skipped;
            bounds = b;
            per_step = counted;
            step = Some(chosen);
        }
    }
    let size = if per_step.is_empty() {
        0
    } else {
        bounds.len() + 1
    };
    // [sum(column) for column in zip(*per_step.values())]: every step's list has one cell per bucket.
    let mut total: Vec<i128> = Vec::new();
    if !per_step.is_empty() {
        let width = per_step.iter().map(|(_, c)| c.len()).min().unwrap_or(0);
        total = vec![0; width];
        for (_, cells) in per_step.iter() {
            for (sum, n) in total.iter_mut().zip(cells) {
                *sum = add(*sum, *n)?;
            }
        }
    }
    let mut edges: Vec<Option<f64>> = vec![None];
    edges.extend(bounds.iter().map(|b| Some(*b)));
    edges.push(None);
    let percentile = |p: &str| -> Result<Option<f64>, Fail> {
        if total.is_empty() {
            return Ok(None);
        }
        let counts: Vec<f64> = total.iter().map(|n| *n as f64).collect();
        let mut all: i128 = 0;
        for n in &total {
            all = add(all, *n)?;
        }
        Ok(histogram_value(&counts, &bounds, all as f64, 0.0, p)?.and_then(finite))
    };
    let edge = |e: Option<&Option<f64>>| -> RowValue {
        e.copied().flatten().map_or(RowValue::Null, RowValue::Float)
    };
    let mut buckets = Vec::with_capacity(size);
    for i in 0..size {
        buckets.push(obj(vec![
            ("lower", edge(edges.get(i))),
            ("upper", edge(edges.get(i + 1))),
            (
                "count",
                RowValue::Int(total.get(i).copied().ok_or_else(|| {
                    Refusal::invalid("a bucket past the counts (Python raises IndexError)")
                })?),
            ),
        ]));
    }
    let number = |v: Option<f64>| v.map_or(RowValue::Null, RowValue::Float);
    let percentiles = obj(vec![
        ("p50", number(percentile("p50")?)),
        ("p90", number(percentile("p90")?)),
        ("p95", number(percentile("p95")?)),
        ("p99", number(percentile("p99")?)),
    ]);
    let items = vec![
        ("buckets", RowValue::Array(buckets)),
        ("percentiles", percentiles),
        ("skippedSeries", RowValue::Int(skipped)),
    ];
    let Some(step) = &step else {
        return Ok(obj(items));
    };
    let steps = if size == 0 {
        Vec::new()
    } else {
        heatmap_steps(span, step, shift, &per_step, size)?
    };
    Ok(with_steps(items, doc, step, steps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Timestamp;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse_iso(text).unwrap()
    }

    fn step(text: &str) -> Step {
        Step::of(&Duration::parse(text).unwrap())
    }

    #[test]
    fn numbers_read_as_python_writes_them() {
        assert_eq!(thousands(60_000), "60,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(-1_500), "-1,500");
        assert_eq!(ldexp_one(-20), Some(1.0 / 1_048_576.0));
        assert_eq!(ldexp_one(45), Some(35_184_372_088_832.0));
        assert_eq!(heatmap_max_steps(4), 1500);
        assert_eq!(heatmap_max_steps(100), 600);
        assert_eq!(heatmap_max_steps(60_001), 0);
    }

    /// `heatmap_step`'s answer, or its `ConditionError`'s message and fix.
    fn chosen(span: Span, requested: &str, buckets: i64, read: Option<Span>) -> String {
        match heatmap_step(span, &step(requested), buckets, read) {
            Ok(s) => s.text,
            Err(Fail::Condition(e)) => format!("ERR {} | {}", e.message, e.fix),
            Err(other) => format!("{other:?}"),
        }
    }

    #[test]
    fn heatmap_steps_widen_as_python_s() {
        // Python's answers (`results.heatmap_step`).
        let absolute = |a: &str, b: &str| Span::absolute(at(a), at(b));
        let week = Span::window(at("2026-10-28T12:00:00Z"), 7 * DAY).unwrap();
        let hour = Span::window(at("2026-10-28T12:00:00Z"), 3600).unwrap();
        assert_eq!(chosen(week, "1s", 4, None), "10m");
        assert_eq!(chosen(hour, "5m", 3, None), "5m");
        let years = absolute("2000-01-01T00:00:00Z", "2020-01-01T00:00:00Z");
        assert_eq!(chosen(years, "1h", 100, None), "13d");
        let year = absolute("2026-01-01T00:00:00Z", "2026-12-31T00:00:00Z");
        assert_eq!(chosen(year, "1m", 40_000, None), "393d");
        let day = absolute("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z");
        let before = absolute("2025-12-31T00:00:00Z", "2026-01-01T00:00:00Z");
        assert_eq!(chosen(day, "7s", 100, Some(before)), "5m");
        assert_eq!(
            chosen(hour, "1m", 60_001, None),
            "ERR 60,001 buckets don't fit one heatmap step: a heatmap holds at most 60,000 cells | leave out `step` to read the distribution without steps"
        );
        let epoch = absolute("1969-06-01T00:00:00Z", "1970-06-01T00:00:00Z");
        assert_eq!(
            chosen(epoch, "1h", 60_000, None),
            "ERR 60,000 buckets fit one heatmap step of 60,000 cells, and no epoch-aligned step holds a range that crosses 1970-01-01 in one | start the range after 1970-01-01, or leave out `step` to read the distribution without steps"
        );
        let all = absolute("0001-01-01T00:00:00Z", "9999-12-31T00:00:00Z");
        assert_eq!(
            chosen(all, "1d", 2, None),
            "ERR no epoch-aligned step from 2,435 to 12,434 days holds this range in 1,500 steps of 2 buckets | use a shorter range, or leave out `step` to read the distribution without steps"
        );
    }

    #[test]
    fn the_common_bounds_rank_as_python_s_min() {
        // More series first, then more buckets, then smaller bounds.
        assert!(ranks_before((3, &[1.0]), (2, &[1.0, 2.0])));
        assert!(ranks_before((2, &[1.0, 2.0]), (2, &[1.0])));
        assert!(ranks_before((2, &[1.0, 2.0]), (2, &[1.0, 3.0])));
        assert!(!ranks_before((2, &[1.0, 2.0]), (2, &[1.0, 2.0])));
        assert!(same_bounds(&[0.0, 1.0], &[-0.0, 1.0]));
        // The dict key: equal exactly when Python's tuples are.
        assert_eq!(bounds_key(&[0.0, 1.0]), bounds_key(&[-0.0, 1.0]));
        assert_ne!(bounds_key(&[1.0]), bounds_key(&[1.0, 2.0]));
        assert_ne!(
            bounds_key(&[0.1, 1.0]),
            bounds_key(&[0.1, 1.000_000_000_000_000_2])
        );
        assert_eq!(bounds_key(&[]), Vec::<u64>::new());
    }
}
