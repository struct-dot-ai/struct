//! Linear forecasts (SEMANTICS §5, "time until full").
//!
//! A forecast fits ordinary least squares to the `on` values computed at steps across the
//! monitor's window (each step every query over its own window ending at that step, rolled from
//! one bucketed read) and projects the line to `t + horizon`.
//!
//! Python rolls the buckets with numpy. Its float sums are numpy's: `0.0` plus a pairwise sum
//! ([`np_sum`]), not left to right, so the rolled values and the fit match to the bit. Ported:
//! `ForecastDecision`, `fit_window`, `forecast_step`, `check_forecasts` and the refusals of
//! `_plan` and `_check_rolls`, `_read`, `_Read.at`, the rolls, `_samples`, the fit (`_fit`,
//! `project`, `_line`) and `forecast_decisions`. Not ported: `forecast_points` (the chart's).

use std::sync::Arc;

use crate::compile::decode::{as_datetime, number, row_group, Labels, Operand};
use crate::compile::formulas::{compare, eval_formula};
use crate::compile::runner::{without_empty_groups, zero_when_missing, Runner};
use crate::compile::series::{dependencies, empty_bucket_value, query_buckets, MAX_DENSE_BUCKETS};
use crate::compile::spans::Span;
use crate::contract::{Forecast, Formula, Monitor, Query, Signal};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{standard, FieldKind};
use crate::omap::OMap;
use crate::parse::{percentile_level, Agg, FilterNode, FormulaNode, HavingNode};
use crate::parser::{call, Parsed, Parser};
use crate::pyfmt::{py_max, py_min, py_square, py_sum, str_repr};
use crate::time::Timestamp;

/// `forecast.MIN_POINTS`: fewer points than this never fire.
pub const MIN_POINTS: usize = 5;
/// `forecast._ROUND_MINUTES`: steps a refusal suggests, in minutes.
const ROUND_MINUTES: [i64; 19] = [
    1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60, 120, 180, 240, 360, 480, 720, 1440,
];
/// `forecast._MAX_CROSSING`: a decision names a crossing at most 366 days after the check.
const MAX_CROSSING_SECONDS: f64 = 366.0 * 86_400.0;

/// `forecast.ForecastDecision`: one group's projection at `t + horizon` and whether it fires, with
/// the fitted line when there are enough points.
#[derive(Clone, Debug, PartialEq)]
pub struct ForecastDecision {
    pub fires: bool,
    pub value: Option<f64>,
    pub points: i64,
    pub slope_per_hour: Option<f64>,
    pub fitted_now: Option<f64>,
    pub crossing_at: Option<Timestamp>,
}

/// numpy's `ndarray.sum()` of a float64 array: `0.0` plus numpy's pairwise sum (blocks of 8 up to 128
/// elements, halves above), so a rolled value is the bits Python's is.
pub fn np_sum(xs: &[f64]) -> f64 {
    0.0 + pairwise(xs)
}

fn pairwise(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut res = -0.0f64; // numpy starts at -0.0 so that a sum of -0.0 stays -0.0
        for x in a {
            res += x;
        }
        return res;
    }
    if n <= 128 {
        let mut r = [0.0f64; 8];
        r.copy_from_slice(a.get(..8).unwrap_or(&[0.0; 8]));
        let mut i = 8;
        let whole = n - n % 8;
        while i < whole {
            for (j, slot) in r.iter_mut().enumerate() {
                *slot += a.get(i + j).copied().unwrap_or(0.0);
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a.get(i).copied().unwrap_or(0.0);
            i += 1;
        }
        return res;
    }
    let mut n2 = n / 2;
    n2 -= n2 % 8;
    pairwise(a.get(..n2).unwrap_or(&[])) + pairwise(a.get(n2..).unwrap_or(&[]))
}

/// numpy's `min()`/`max()` of a non-empty array without NaN.
fn np_extreme(xs: &[f64], max: bool) -> f64 {
    let mut it = xs.iter();
    let mut best = it.next().copied().unwrap_or(f64::NAN);
    for &x in it {
        if (max && x > best) || (!max && x < best) {
            best = x;
        }
    }
    best
}

/// `forecast.fit_window`: the monitor's window, else the longest query window, in seconds; None
/// when neither has one (Python's `max()` raises).
pub fn fit_window(doc: &Monitor) -> Option<i64> {
    match &doc.window {
        Some(w) => Some(w.seconds()),
        None => doc
            .queries
            .iter()
            .filter_map(|q| q.window.as_ref().map(|w| w.seconds()))
            .max(),
    }
}

/// The longest read [`forecast_step`] sizes, in seconds (the fit window plus the longest query
/// window): 2^53. Up to it, both of Python's operands are exact doubles, so its rounded quotient
/// is this one; past it no step is offered (Python's reads end at year 9999, long before).
const MAX_READ_SECONDS: u128 = 1 << 53;

/// `forecast._least_minutes`: `max(1, ceil((window + longest) / (60 * MAX_DENSE_BUCKETS)))`. None
/// for a read longer than [`MAX_READ_SECONDS`].
fn least_minutes(window: i64, query_windows: &[i64]) -> Option<i64> {
    let longest = query_windows.iter().copied().max().unwrap_or(window);
    let read = i128::from(window) + i128::from(longest);
    if read.unsigned_abs() > MAX_READ_SECONDS {
        return None;
    }
    // Both exact as doubles: the division rounds once, as Python's int true division does, and
    // the quotient (below 2^38) is a whole number of minutes once rounded up.
    let least = ((read as f64) / (60.0 * MAX_DENSE_BUCKETS as f64)).ceil();
    Some((least as i64).max(1))
}

/// `math.gcd` of magnitudes (an `i64`'s fits 64 unsigned bits, `i64::MIN`'s included).
fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// `forecast.forecast_step`: the smallest whole minute dividing the fit window, every query window
/// and every shift (of either sign) that keeps the read within the bucket cap; None when no whole
/// minute does, and for a read longer than 2^53 seconds, which this port doesn't size.
pub fn forecast_step(window: i64, query_windows: &[i64], shifts: &[i64]) -> Option<i64> {
    let common = std::iter::once(window)
        .chain(query_windows.iter().copied())
        .chain(shifts.iter().copied())
        .fold(0, |a, s| gcd(a, s.unsigned_abs()));
    if common % 60 != 0 {
        return None;
    }
    let least = u64::try_from(least_minutes(window, query_windows)?).ok()?;
    let minutes = common / 60;
    // Python's min() of the divisors at least `least`: going up, the first such divisor no larger
    // than the square root is the smallest of all; else the last co-divisor seen that is. The walk
    // is short: `least` is 1 for a read of no length or less, and otherwise `common` divides the
    // read, so `minutes` is at most 2^53 / 60.
    let mut best = None;
    let mut i: u64 = 1;
    while i <= minutes / i {
        if minutes % i == 0 {
            if i >= least {
                best = Some(i);
                break;
            }
            if minutes / i >= least {
                best = Some(minutes / i);
            }
        }
        i += 1;
    }
    i64::try_from(best?.checked_mul(60)?).ok()
}

fn query_window(doc: &Monitor, q: &Query) -> i64 {
    q.window
        .as_ref()
        .or(doc.window.as_ref())
        .map_or(0, |w| w.seconds())
}

/// `forecast._duration`.
fn duration_text(seconds: i64) -> String {
    for (unit, size) in [("d", 86_400), ("h", 3600), ("m", 60)] {
        if seconds != 0 && seconds % size == 0 {
            return format!("{}{unit}", seconds / size);
        }
    }
    format!("{seconds}s")
}

fn refuse(q: &Query, what: &str, why: &str, fix: &str) -> Fail {
    ConditionError::new(
        format!(
            "query {}: a forecast on {what} isn't supported yet: {why}",
            str_repr(&q.name)
        ),
        fix,
    )
    .into()
}

/// `forecast._check_rolls`: refuse a query whose window value can't be built from per-bucket values.
fn check_rolls(q: &Query, parser: &dyn Parser) -> Result<(), Fail> {
    if q.per_entity.is_some() {
        return Err(refuse(
            q,
            "a per-entity aggregation",
            "it decides per window, not per bucket",
            "aggregate the query directly",
        ));
    }
    if q.having_text().is_some() {
        return Err(refuse(
            q,
            "a query with having",
            "having decides per window, not per bucket",
            "remove the having",
        ));
    }
    if q.signal == Signal::Metrics {
        if let Some(m) = &q.metric {
            if percentile_level(&m.space).is_some() {
                return Err(refuse(
                    q,
                    &format!("space {}", m.space),
                    "a quantile (across series, or of a histogram's buckets) isn't rolled from per-bucket values",
                    "use space sum, avg, min or max on a gauge or counter",
                ));
            }
        }
        return Ok(());
    }
    let agg = call::aggregation(parser, q.aggregation_or("count()"))?;
    let arg = agg.arg.clone().unwrap_or_else(|| "None".into());
    if agg.func == "count_distinct" {
        return Err(refuse(
            q,
            "count_distinct",
            "distinct values can't be added up across buckets",
            "use count()",
        ));
    }
    if agg.func == "max_by" {
        return Err(refuse(
            q,
            "max_by",
            "per-bucket values don't retain their ordering fields",
            "use a threshold on max_by, or forecast min, max or avg",
        ));
    }
    if percentile_level(&agg.func).is_some() {
        return Err(refuse(
            q,
            &format!("{}({arg})", agg.func),
            "a quantile of raw values can't be built from per-bucket values",
            "use avg, min or max",
        ));
    }
    if agg.func == "avg" && !standard_number(q.signal, agg.arg.as_deref()) {
        return Err(refuse(
            q,
            &format!("avg({arg})"),
            "only the average of a field every row has (duration, severity_number) rolls",
            "use sum, min or max",
        ));
    }
    Ok(())
}

/// `arg in STANDARD[signal] and STANDARD[signal][arg].kind == "number"`.
fn standard_number(signal: Signal, arg: Option<&str>) -> bool {
    arg.and_then(|a| standard(signal, a))
        .is_some_and(|f| f.kind == FieldKind::Number)
}

/// `forecast._plan`: the queries and formulas the forecast leaves read, the fit window and the step.
fn plan(
    doc: &Monitor,
    leaves: &[&Forecast],
    parser: &dyn Parser,
) -> Result<(Vec<Query>, Vec<Formula>, i64, i64), Fail> {
    for leaf in leaves {
        if leaf.method != "linear" {
            return Err(ConditionError::new(
                format!(
                    "forecast method {} isn't supported yet",
                    str_repr(&leaf.method)
                ),
                "use method \"linear\"",
            )
            .into());
        }
    }
    let names: Vec<&str> = leaves.iter().map(|l| l.on.as_str()).collect();
    let (queries, formulas) = dependencies(&doc.queries, &doc.formulas, &names, false, parser)?;
    for q in &queries {
        check_rolls(q, parser)?;
    }
    let window = fit_window(doc).ok_or_else(|| {
        Refusal::invalid("a forecast without a window anywhere (Python's max() raises)")
    })?;
    let windows: Vec<i64> = queries.iter().map(|q| query_window(doc, q)).collect();
    let shifts: Vec<i64> = queries
        .iter()
        .filter_map(|q| q.shift.as_ref().map(|s| s.seconds()))
        .collect();
    let Some(step) = forecast_step(window, &windows, &shifts) else {
        // A document's windows are at most 366 days: never past the sized reads.
        let least = least_minutes(window, &windows)
            .ok_or_else(|| Refusal::unsupported("a forecast reading more than 2^53 seconds"))?;
        let fix = ROUND_MINUTES
            .iter()
            .copied()
            .find(|m| *m >= least)
            .unwrap_or_else(|| 1440 * ((least as f64) / 1440.0).ceil() as i64);
        let mut all: Vec<i64> = std::iter::once(window)
            .chain(windows.iter().copied())
            .chain(shifts.iter().copied())
            .collect();
        all.sort_unstable();
        all.dedup();
        let durations: Vec<String> = all.iter().map(|s| duration_text(*s)).collect();
        return Err(ConditionError::new(
            format!(
                "a forecast over windows and shifts of {} isn't supported yet: its step must be a whole number of minutes that divides them all, \
and at least {} to keep the read within 1,500 buckets",
                durations.join(", "),
                duration_text(60 * least)
            ),
            format!("use a window, query windows and shifts that are multiples of {}", duration_text(60 * fix)),
        )
        .into());
    };
    Ok((queries, formulas, window, step))
}

/// `forecast.check_forecasts`: the save-time check of a monitor's forecast leaves.
pub fn check_forecasts(
    doc: &Monitor,
    leaves: &[&Forecast],
    parser: &dyn Parser,
) -> Result<(), Fail> {
    if !leaves.is_empty() {
        plan(doc, leaves, parser)?;
    }
    Ok(())
}

/// `_fit`: `(mean x, mean y, slope)` of the least-squares line; None below [`MIN_POINTS`].
fn fit(points: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    if points.len() < MIN_POINTS {
        return None;
    }
    let n = points.len() as f64;
    let mx = py_sum(points.iter().map(|(x, _)| *x)) / n;
    let my = py_sum(points.iter().map(|(_, y)| *y)) / n;
    // `(x - mx) ** 2` is the C library's pow; x is seconds within the window, so it can't overflow.
    let sxx = py_sum(points.iter().map(|(x, _)| py_square(x - mx)));
    let slope = if sxx != 0.0 {
        py_sum(points.iter().map(|(x, y)| (x - mx) * (y - my))) / sxx
    } else {
        0.0
    };
    Some((mx, my, slope))
}

/// `forecast.project`: the least-squares line evaluated at `x = at`; None below the minimum.
pub fn project(points: &[(f64, f64)], at: f64) -> Option<f64> {
    let (mx, my, slope) = fit(points)?;
    let value = my + slope * (at - mx);
    value.is_finite().then_some(value)
}

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

/// `datetime.timedelta(seconds=x)` in microseconds: whole seconds, then whole microseconds of the
/// fraction, then the leftover rounded half to even (CPython's `delta_new`).
fn timedelta_micros(seconds: f64) -> Option<i64> {
    let int_part = seconds.trunc();
    let frac = seconds - int_part;
    let mut total = (int_part as i128).checked_mul(1_000_000)?;
    if frac != 0.0 {
        let d = 1e6 * frac;
        let whole = d.trunc();
        total = total.checked_add(whole as i128)?;
        let leftover = d - whole;
        if leftover != 0.0 {
            let mut rounded = leftover.round();
            if (rounded - leftover).abs() == 0.5 {
                let odd = total.rem_euclid(2) as f64;
                rounded = 2.0 * ((leftover + odd) * 0.5).round() - odd;
            }
            total = total.checked_add(rounded as i128)?;
        }
    }
    i64::try_from(total).ok()
}

/// The fitted line's slope per hour, value at `x = 0` and crossing time.
type Line = (Option<f64>, Option<f64>, Option<Timestamp>);

/// `forecast._line`: `(slope per hour, value at x = 0, crossing time)` of the fitted line.
fn line(points: &[(f64, f64)], t: Timestamp, limit: f64) -> Result<Line, Fail> {
    let Some((mx, my, slope)) = fit(points) else {
        return Ok((None, None, None));
    };
    let now = my - slope * mx;
    let mut crossing = None;
    if slope != 0.0 && slope.is_finite() {
        let x = mx + (limit - my) / slope;
        if x.is_finite() && 0.0 < x && x <= MAX_CROSSING_SECONDS {
            let at = timedelta_micros(x).and_then(|us| t.plus_micros(us));
            // Python raises OverflowError past year 9999.
            crossing = Some(at.ok_or_else(|| {
                Refusal::invalid("the forecast's crossing leaves the representable times")
            })?);
        }
    }
    Ok((finite(slope * 3600.0), finite(now), crossing))
}

/// A parser that answers one aggregation text with a given tree (Python reparses `sum(<field>)` and
/// `count()`, texts it writes itself, for an average's per-bucket reads).
struct AuxAggregation {
    inner: Arc<dyn Parser>,
    text: String,
    agg: Agg,
}

impl Parser for AuxAggregation {
    fn filter(&self, text: &str) -> Parsed<FilterNode> {
        self.inner.filter(text)
    }
    fn having(&self, text: &str) -> Parsed<HavingNode> {
        self.inner.having(text)
    }
    fn aggregation(&self, text: &str) -> Parsed<Agg> {
        if text == self.text {
            Ok(self.agg.clone())
        } else {
            self.inner.aggregation(text)
        }
    }
    fn formula(&self, text: &str) -> Parsed<FormulaNode> {
        self.inner.formula(text)
    }
}

/// `forecast._Read`: one query's per-bucket values on the read's bucket grid.
struct Read {
    query: Query,
    func: String,
    window: usize,
    seconds: f64,
    empty: Option<f64>,
    zero: bool,
    values: OMap<String, Vec<f64>>,
    counts: OMap<String, Vec<f64>>,
    /// sid -> (group, values, counts)
    series: OMap<String, (String, Vec<f64>, Vec<f64>)>,
    labels: OMap<String, Labels>,
}

impl Read {
    /// `_Read.at`: every group's window value for the step whose window ends at bucket `end` (exclusive).
    fn at(&self, end: usize) -> Operand {
        let lo = end.saturating_sub(self.window);
        let mut out: OMap<String, Option<f64>> = OMap::new();
        if self.query.signal == Signal::Metrics {
            let mut per_group: OMap<String, Vec<f64>> = OMap::new();
            for (_, (group, v, n)) in self.series.iter() {
                let value = roll_series(
                    &self.func,
                    v.get(lo..end).unwrap_or(&[]),
                    n.get(lo..end).unwrap_or(&[]),
                    self.seconds,
                );
                if let Some(value) = value {
                    per_group.setdefault(group.clone(), Vec::new());
                    if let Some(vs) = per_group.get_mut(group) {
                        vs.push(value);
                    }
                }
            }
            let space = self.query.metric.as_ref().map_or("", |m| m.space.as_str());
            for (g, vs) in per_group.iter() {
                out.insert(g.clone(), space_of(space, vs));
            }
        } else {
            for (g, v) in self.values.iter() {
                let window = v.get(lo..end).unwrap_or(&[]);
                if window.iter().all(|x| x.is_nan()) {
                    continue;
                }
                let counts = self
                    .counts
                    .get(g)
                    .and_then(|c| c.get(lo..end))
                    .unwrap_or(&[]);
                out.insert(
                    g.clone(),
                    roll_events(&self.func, window, counts, self.seconds),
                );
            }
        }
        let empty = String::new();
        if self.query.group_by.is_empty() && !out.contains_key(&empty) {
            out.insert(empty, self.empty);
        }
        let labels = out
            .keys()
            .map(|g| (g.clone(), self.labels.get(g).cloned().unwrap_or_default()))
            .collect();
        Operand {
            values: out,
            keys: self.query.group_by.clone(),
            zero_when_missing: self.zero,
            labels,
        }
    }
}

/// `forecast._roll_events`.
fn roll_events(func: &str, window: &[f64], counts: &[f64], seconds: f64) -> Option<f64> {
    let present: Vec<f64> = window.iter().copied().filter(|x| !x.is_nan()).collect();
    match func {
        "count" | "sum" => Some(np_sum(&present)),
        "rate" => Some(np_sum(&present) / seconds),
        "min" => Some(np_extreme(&present, false)),
        "max" => Some(np_extreme(&present, true)),
        _ => {
            // avg: np.nansum of the window's counts
            let nans_zeroed: Vec<f64> = counts
                .iter()
                .map(|c| if c.is_nan() { 0.0 } else { *c })
                .collect();
            let n = np_sum(&nans_zeroed);
            if n != 0.0 {
                Some(np_sum(&present) / n)
            } else {
                None
            }
        }
    }
}

/// `forecast._roll_series`: one series' window value (NaN: no sample in the bucket).
fn roll_series(func: &str, v: &[f64], n: &[f64], seconds: f64) -> Option<f64> {
    let have: Vec<usize> = (0..v.len())
        .filter(|i| v.get(*i).is_some_and(|x| !x.is_nan()))
        .collect();
    let last = *have.last()?;
    let values: Vec<f64> = have.iter().filter_map(|i| v.get(*i).copied()).collect();
    match func {
        "latest" => v.get(last).copied(),
        "min" => Some(np_extreme(&values, false)),
        "max" => Some(np_extreme(&values, true)),
        "avg" => {
            let samples: Vec<f64> = have.iter().filter_map(|i| n.get(*i).copied()).collect();
            let samples = np_sum(&samples);
            if samples != 0.0 {
                Some(np_sum(&values) / samples)
            } else {
                None
            }
        }
        "rate" => Some(np_sum(&values) / seconds),
        _ => Some(np_sum(&values)),
    }
}

/// `forecast._space`.
fn space_of(space: &str, values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    match space {
        "sum" => Some(py_sum(values.iter().copied())),
        "avg" => Some(py_sum(values.iter().copied()) / values.len() as f64),
        "min" => py_min(values),
        _ => py_max(values),
    }
}

/// `forecast._read`: `q`'s per-bucket values over `[start, start + buckets·step)`, a shifted query's
/// relabelled to these buckets.
async fn read(
    runner: &mut Runner,
    doc: &Monitor,
    q: &Query,
    start: Timestamp,
    buckets: usize,
    step: i64,
) -> Result<Read, Fail> {
    let shift = q.shift.as_ref().map_or(0, |s| s.seconds());
    let width = step.saturating_mul(1_000_000);
    let out_of_range = || {
        Fail::Refused(Refusal::invalid(
            "the forecast's read leaves the representable times",
        ))
    };
    let span_start = start.minus_seconds(shift).ok_or_else(out_of_range)?;
    let span_end = span_start
        .plus_micros((buckets as i64).saturating_mul(width))
        .ok_or_else(out_of_range)?;
    let span = Span {
        start: span_start,
        end: span_end,
        lo_inc: true,
        hi_inc: false,
    };
    let index = |b: Timestamp| -> i64 {
        (b.unix_micros() + shift * 1_000_000 - start.unix_micros()).div_euclid(width)
    };
    let seconds = query_window(doc, q) as f64;
    let parser = runner.parser.clone();
    let mut read = Read {
        query: q.clone(),
        func: String::new(),
        window: (seconds / step as f64).round() as usize,
        seconds,
        empty: None,
        zero: zero_when_missing(q, &*parser)?,
        values: OMap::new(),
        counts: OMap::new(),
        series: OMap::new(),
        labels: OMap::new(),
    };
    if q.signal == Signal::Metrics {
        let compiled = runner.compile(q, span, Some(step), true).await?;
        let rows = runner.execute_compiled(compiled).await?;
        read.func = q
            .metric
            .as_ref()
            .and_then(|m| m.time)
            .map_or("latest", |t| t.as_str())
            .to_string();
        for r in without_empty_groups(rows, q.group_by.len()) {
            let (key, lab) = row_group(&r, &q.group_by)?;
            read.labels.insert(key.clone(), lab);
            let sid = r
                .get("sid")
                .ok_or_else(|| Refusal::invalid("a series row has no sid"))?
                .py_str()
                .map_err(|e| Refusal::invalid(e.0))?;
            if !read.series.contains_key(&sid) {
                read.series.insert(
                    sid.clone(),
                    (key, vec![f64::NAN; buckets], vec![0.0; buckets]),
                );
            }
            let b = r
                .get("b")
                .and_then(as_datetime)
                .ok_or_else(|| Refusal::invalid("a series row's b isn't a time"))?;
            let i = index(b);
            if (0..buckets as i64).contains(&i) {
                if let Some(v) = number(
                    r.get("v")
                        .ok_or_else(|| Refusal::invalid("a series row has no v"))?,
                )? {
                    let n = r
                        .get("n")
                        .ok_or_else(|| Refusal::invalid("a series row has no n"))?
                        .py_float()
                        .map_err(|e| Refusal::invalid(e.0))?;
                    if let Some((_, vs, ns)) = read.series.get_mut(&sid) {
                        if let (Some(slot), Some(count)) =
                            (vs.get_mut(i as usize), ns.get_mut(i as usize))
                        {
                            *slot = v;
                            *count = n;
                        }
                    }
                }
            }
        }
        return Ok(read);
    }
    let agg = call::aggregation(&*parser, q.aggregation_or("count()"))?;
    read.func = agg.func.clone();
    read.empty = empty_bucket_value(q, runner.empty_count, &*parser)?;
    let (values, labels) = match agg.func.as_str() {
        "count" | "rate" => {
            aux_read(
                runner,
                q,
                span,
                step,
                "count()",
                Agg {
                    func: "count".into(),
                    arg: None,
                    order_by: None,
                },
            )
            .await?
        }
        "avg" => {
            let arg = agg.arg.clone().unwrap_or_else(|| "None".into());
            aux_read(
                runner,
                q,
                span,
                step,
                &format!("sum({arg})"),
                Agg {
                    func: "sum".into(),
                    arg: agg.arg.clone(),
                    order_by: None,
                },
            )
            .await?
        }
        _ => query_buckets(runner, q, span, step).await?,
    };
    read.labels = labels;
    let min_max = agg.func == "min" || agg.func == "max";
    for (b, groups) in values.iter() {
        let i = index(*b);
        for (g, v) in groups.iter() {
            read.values.setdefault(g.clone(), vec![f64::NAN; buckets]);
            if (0..buckets as i64).contains(&i) {
                if let Some(slot) = read
                    .values
                    .get_mut(g)
                    .and_then(|arr| arr.get_mut(i as usize))
                {
                    *slot = match v {
                        None if min_max => f64::NAN,
                        None => 0.0,
                        Some(x) if *x == 0.0 => 0.0,
                        Some(x) => *x,
                    };
                }
            }
        }
    }
    if agg.func == "avg" {
        let (counts, _) = aux_read(
            runner,
            q,
            span,
            step,
            "count()",
            Agg {
                func: "count".into(),
                arg: None,
                order_by: None,
            },
        )
        .await?;
        for (b, groups) in counts.iter() {
            let i = index(*b);
            for (g, v) in groups.iter() {
                if (0..buckets as i64).contains(&i) {
                    read.counts.setdefault(g.clone(), vec![0.0; buckets]);
                    if let Some(slot) = read
                        .counts
                        .get_mut(g)
                        .and_then(|arr| arr.get_mut(i as usize))
                    {
                        *slot = match v {
                            Some(x) if *x != 0.0 => *x,
                            _ => 0.0,
                        };
                    }
                }
            }
        }
        let groups: Vec<String> = read.values.keys().cloned().collect();
        for g in groups {
            read.counts.setdefault(g, vec![0.0; buckets]);
        }
    }
    Ok(read)
}

/// `query_buckets(runner, q.model_copy(update={"aggregation": text}), ...)`, `text` read as `agg`.
async fn aux_read(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    step: i64,
    text: &str,
    agg: Agg,
) -> Result<(crate::compile::series::Buckets, OMap<String, Labels>), Fail> {
    let copy = Query {
        aggregation: Some(text.to_string()),
        ..q.clone()
    };
    let inner = runner.parser.clone();
    let saved = std::mem::replace(
        &mut runner.parser,
        Arc::new(AuxAggregation {
            inner,
            text: text.to_string(),
            agg,
        }),
    );
    let out = query_buckets(runner, &copy, span, step).await;
    runner.parser = saved;
    out
}

/// Each leaf's per-group `(x, value)` points (x seconds from `t`), by leaf index.
type Samples = OMap<usize, OMap<String, Vec<(f64, f64)>>>;

/// `forecast._samples`: each forecast leaf's per-group points at `t`, from one shared read. The
/// caller resolves `IN query('Q')` targets first.
async fn samples(
    runner: &mut Runner,
    doc: &Monitor,
    leaves: &[(usize, &Forecast)],
    t: Timestamp,
) -> Result<Samples, Fail> {
    let parser = runner.parser.clone();
    let only: Vec<&Forecast> = leaves.iter().map(|(_, l)| *l).collect();
    let (queries, formulas, window, step) = plan(doc, &only, &*parser)?;
    for q in &queries {
        if let Some(m) = &q.metric {
            if runner.metric_type(&m.metric)? == crate::interfaces::MetricType::Histogram {
                return Err(ConditionError::new(
                    format!("query {}: a forecast on a histogram metric isn't supported yet: each bucket would be its own read", str_repr(&q.name)),
                    "use a gauge or counter metric, or a traces query on duration",
                )
                .into());
            }
        }
    }
    // An IN query('Q') reads Q over its own window at t (a target already read keeps its values).
    let spans = crate::evaluate::monitor_spans(doc, t)?;
    runner.resolve_semijoins(&doc.queries, &spans).await?;
    let width = step * 1_000_000;
    let last = t.unix_micros().div_euclid(width) * width; // the last step boundary at or before t
    let steps = window / step;
    let longest = queries
        .iter()
        .map(|q| query_window(doc, q))
        .max()
        .ok_or_else(|| {
            Refusal::invalid("a forecast whose `on` reads no query (Python's max() raises)")
        })?
        / step;
    let start = Timestamp::from_unix_micros(last - (steps - 1 + longest) * width)
        .ok_or_else(|| Refusal::invalid("the forecast's read leaves the representable times"))?;
    let buckets = usize::try_from(steps - 1 + longest)
        .map_err(|_| Refusal::invalid("a forecast read of no buckets (numpy raises)"))?;
    let mut reads: OMap<String, Read> = OMap::new();
    for q in &queries {
        let r = read(runner, doc, q, start, buckets, step).await?;
        reads.insert(q.name.clone(), r);
    }
    let mut parsed = Vec::with_capacity(formulas.len());
    for f in &formulas {
        parsed.push((f.name.clone(), call::formula(&*parser, &f.expression)?));
    }
    let mut out: Samples = leaves.iter().map(|(i, _)| (*i, OMap::new())).collect();
    for k in 0..steps.max(0) {
        let end = longest + k;
        let tk = Timestamp::from_unix_micros(start.unix_micros() + end * width)
            .ok_or_else(|| Refusal::invalid("a forecast step leaves the representable times"))?;
        let mut results: OMap<String, Operand> = OMap::new();
        for (name, r) in reads.iter() {
            results.insert(name.clone(), r.at(usize::try_from(end).unwrap_or(0)));
        }
        for (name, expr) in &parsed {
            let operand = eval_formula(expr, &results, tk)?;
            results.insert(name.clone(), operand);
        }
        let x = crate::time::micros_to_seconds(tk.unix_micros() - t.unix_micros());
        for (i, leaf) in leaves {
            let on = results.get(&leaf.on).ok_or_else(|| {
                Refusal::invalid(format!(
                    "the forecast's on {} names no query or formula",
                    leaf.on
                ))
            })?;
            for (g, v) in on.values.iter() {
                if let Some(v) = v {
                    if let Some(per_group) = out.get_mut(i) {
                        per_group.setdefault(g.clone(), Vec::new());
                        if let Some(pts) = per_group.get_mut(g) {
                            pts.push((x, *v));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

/// `forecast.forecast_decisions`: each forecast leaf's per-group decisions at `t`, by leaf index.
pub async fn forecast_decisions(
    runner: &mut Runner,
    doc: &Monitor,
    leaves: &[(usize, &Forecast)],
    t: Timestamp,
) -> Result<OMap<usize, OMap<String, ForecastDecision>>, Fail> {
    let samples = samples(runner, doc, leaves, t).await?;
    let mut out = OMap::new();
    for (i, leaf) in leaves {
        let horizon = leaf.horizon.seconds() as f64;
        let mut groups: Vec<(&String, &Vec<(f64, f64)>)> = samples
            .get(i)
            .map(|s| s.iter().collect())
            .unwrap_or_default();
        groups.sort_by(|a, b| a.0.cmp(b.0));
        let mut decisions = OMap::new();
        for (g, pts) in groups {
            let value = project(pts, horizon);
            let (slope_per_hour, fitted_now, crossing_at) = line(pts, t, leaf.value)?;
            decisions.insert(
                g.clone(),
                ForecastDecision {
                    fires: compare(value, leaf.op, leaf.value),
                    value,
                    points: pts.len() as i64,
                    slope_per_hour,
                    fitted_now,
                    crossing_at,
                },
            );
        }
        out.insert(*i, decisions);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_and_sums_follow_python() {
        assert_eq!(forecast_step(3600, &[3600], &[]), Some(60));
        assert_eq!(forecast_step(86_400, &[86_400], &[]), Some(120));
        assert_eq!(forecast_step(900, &[900], &[90]), None);
        assert_eq!(duration_text(0), "0s");
        // numpy: 0.0 + pairwise; differs from left to right for these
        let xs: Vec<f64> = (0..20)
            .map(|i| 0.1 * f64::from(i) + 1e-9 * f64::from(i * i))
            .collect();
        let mut naive = 0.0;
        for x in &xs {
            naive += x;
        }
        assert!((np_sum(&xs) - naive).abs() < 1e-12);
        assert_eq!(timedelta_micros(1.5), Some(1_500_000));
        assert_eq!(timedelta_micros(0.0000005), Some(0));
        assert_eq!(timedelta_micros(0.0000015), Some(2));
    }
}
