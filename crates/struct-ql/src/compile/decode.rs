//! Turn compiled queries' rows into per-group values.
//!
//! Group keys are `"k1=v1|k2=v2"`, sorted by key, using surface field names and surface enum values
//! (`kind=server`, `status=error`); an ungrouped result uses `""`.

use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{KIND_VALUES, STATUS_VALUES};
use crate::json::{object, Json};
use crate::omap::OMap;
use crate::parse::percentile_level;
use crate::time::Timestamp;
use crate::value::{Row, RowValue};

/// Labels of one group: name -> value, in Python's insertion order.
pub type Labels = Vec<(String, String)>;

/// `decode.Operand`: a query's (or formula's) value per group.
///
/// `keys` is the `groupBy` (empty when ungrouped: the single group `""`, which broadcasts).
/// `zero_when_missing` says a group missing from `values` reads 0 rather than null.
#[derive(Clone, Debug, PartialEq)]
pub struct Operand {
    pub values: OMap<String, Option<f64>>,
    pub keys: Vec<String>,
    pub zero_when_missing: bool,
    pub labels: OMap<String, Labels>,
}

fn invalid(problem: impl Into<String>) -> Fail {
    Fail::Refused(Refusal::invalid(problem))
}

/// `decode.surface`: a stored value as authors write it (`Server` -> `server`).
pub fn surface(key: &str, value: &RowValue) -> Result<String, Fail> {
    let back: &[(&str, &str)] = match key {
        "kind" => &KIND_VALUES,
        "status" => &STATUS_VALUES,
        _ => &[],
    };
    if let RowValue::Str(s) = value {
        if let Some((surface, _)) = back.iter().find(|(_, stored)| stored == s) {
            return Ok((*surface).to_string());
        }
    }
    value.py_str().map_err(|e| invalid(e.0))
}

/// `decode._escape`.
pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('=', "\\=")
}

/// `decode.group_key`: `("k1=v1|k2=v2", {"k1": "v1", "k2": "v2"})` for one row's group values.
pub fn group_key(keys: &[String], values: &[&RowValue]) -> Result<(String, Labels), Fail> {
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(keys.len());
    for (k, v) in keys.iter().zip(values) {
        let text = if matches!(v, RowValue::Null) {
            String::new()
        } else {
            surface(k, v)?
        };
        pairs.push((k.clone(), text));
    }
    pairs.sort();
    let key = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", escape(k), escape(v)))
        .collect::<Vec<_>>()
        .join("|");
    // dict(pairs): a repeated name keeps its first place and its last value.
    let labels: OMap<String, String> = pairs.into_iter().collect();
    Ok((key, labels.into_vec()))
}

/// `decode.parse_group_key`: the labels a `group_key` key was made from.
pub fn parse_group_key(key: &str) -> Labels {
    let mut labels: OMap<String, String> = OMap::new();
    if key.is_empty() {
        return Vec::new();
    }
    let mut parts: Vec<String> = vec![String::new()];
    let mut escaped = false;
    for ch in key.chars() {
        let last = parts.len().saturating_sub(1);
        if escaped {
            if let Some(p) = parts.get_mut(last) {
                p.push(ch);
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            parts.push(String::new());
        } else if let Some(p) = parts.get_mut(last) {
            p.push(if ch == '=' { '\0' } else { ch });
        }
    }
    for part in parts {
        let (name, value) = part.split_once('\0').unwrap_or((part.as_str(), ""));
        labels.insert(name.to_string(), value.to_string());
    }
    labels.into_vec()
}

/// `decode.number`: a result value as a float; NULL, NaN and infinities are no value.
pub fn number(value: &RowValue) -> Result<Option<f64>, Fail> {
    if matches!(value, RowValue::Null | RowValue::Bool(_)) {
        return Ok(None);
    }
    let v = value.py_float().map_err(|e| invalid(e.0))?;
    Ok(if v.is_finite() { Some(v) } else { None })
}

/// `decode.as_datetime` of ClickHouse text: `YYYY-MM-DD HH:MM:SS` (its first 19 characters), or with
/// a fraction (`.ffffff`, its first 26 characters), read as UTC. None where `strptime` raises.
pub fn as_datetime_text(text: &str) -> Option<Timestamp> {
    let (cut, fraction) = if text.contains('.') {
        (26, true)
    } else {
        (19, false)
    };
    let head: String = text.chars().take(cut).collect();
    let (main, micro) = if fraction {
        let (main, frac) = head.split_once('.')?;
        if frac.is_empty() || frac.len() > 6 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (main.to_string(), format!("{frac:0<6}").parse::<u32>().ok()?)
    } else {
        (head, 0)
    };
    let b = main.as_bytes();
    if b.len() != 19
        || b.get(4) != Some(&b'-')
        || b.get(7) != Some(&b'-')
        || b.get(10) != Some(&b' ')
        || b.get(13) != Some(&b':')
        || b.get(16) != Some(&b':')
    {
        return None;
    }
    let field = |from: usize, len: usize| -> Option<u32> {
        let part = main.get(from..from + len)?;
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    Timestamp::from_civil(
        i64::from(field(0, 4)?),
        field(5, 2)?,
        field(8, 2)?,
        field(11, 2)?,
        field(14, 2)?,
        field(17, 2)?,
        micro,
    )
}

/// `decode.as_datetime`: a DateTime/DateTime64 result (typed, or ClickHouse text) as UTC. None where
/// Python's `strptime` raises.
pub fn as_datetime(value: &RowValue) -> Option<Timestamp> {
    match value {
        RowValue::DateTime(t) => Some(*t),
        other => as_datetime_text(&other.py_str().ok()?),
    }
}

/// `number()` of a float.
pub fn finite(v: f64) -> Option<f64> {
    if v.is_finite() {
        Some(v)
    } else {
        None
    }
}

fn column<'r>(row: &'r Row, name: &str) -> Result<&'r RowValue, Fail> {
    row.get(name).ok_or_else(|| {
        invalid(format!(
            "a result row has no column {name:?} (Python raises KeyError)"
        ))
    })
}

/// `decode.row_group`.
pub fn row_group(row: &Row, keys: &[String]) -> Result<(String, Labels), Fail> {
    let mut values = Vec::with_capacity(keys.len());
    for i in 0..keys.len() {
        values.push(column(row, &format!("g{i}"))?);
    }
    group_key(keys, &values)
}

/// Values and labels by group key.
pub type Decoded = (OMap<String, Option<f64>>, OMap<String, Labels>);

/// `decode.decode_values`: `"value"`-shaped rows (one per group) -> values and labels by group key.
pub fn decode_values(rows: &[Row], keys: &[String]) -> Result<Decoded, Fail> {
    let mut values = OMap::new();
    let mut labels = OMap::new();
    for row in rows {
        let (key, lab) = row_group(row, keys)?;
        values.insert(key.clone(), number(column(row, "value")?)?);
        labels.insert(key, lab);
    }
    Ok((values, labels))
}

const HISTOGRAM_NOTE: &str = "{excluded} series use a different bucket layout and are left out; the value pools the {kept} series that \
share the common layout. This is expected and the condition is still valid: do not change or refuse it because of this note.";
const HISTOGRAM_CHANGED_NOTE: &str = "{excluded} series changed their bucket layout inside the window, so their counts can't be compared and are \
left out of this check. The condition is still valid: do not change or refuse it because of this note.";

fn int_or(row: &Row, name: &str, default: i128) -> Result<i128, Fail> {
    // int(row.get(name) or default)
    match row.get(name) {
        Some(v) if v.truthy() => v.py_int().map_err(|e| invalid(e.0)),
        _ => Ok(default),
    }
}

fn float_of(v: &RowValue) -> Result<f64, Fail> {
    v.py_float().map_err(|e| invalid(e.0))
}

fn array<'r>(v: &'r RowValue, name: &str) -> Result<&'r [RowValue], Fail> {
    match v {
        RowValue::Array(items) => Ok(items),
        other => Err(invalid(format!("column {name:?} isn't a list: {other:?}"))),
    }
}

/// `decode._bounds`.
fn bounds(series: &Row) -> Result<Vec<f64>, Fail> {
    array(column(series, "bounds")?, "bounds")?
        .iter()
        .map(float_of)
        .collect()
}

/// Python's tuple order for float tuples (lexicographic; incomparable elements count as equal).
fn cmp_floats(a: &[f64], b: &[f64]) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal);
        }
    }
    a.len().cmp(&b.len())
}

fn floats_json(b: &[f64]) -> Json {
    Json::Array(b.iter().map(|f| Json::Float(*f)).collect())
}

/// `decode._series`: how many series a `"histogram"` row stands for: its `series`, or 1 (a row per
/// series).
fn series_of(row: &Row) -> Result<i128, Fail> {
    int_or(row, "series", 1)
}

/// Series counts added (or taken away) as Python's unbounded ints are; a count past 128 bits, which
/// no ClickHouse `count()` gives, is refused.
fn count_op(sum: Option<i128>) -> Result<i128, Fail> {
    sum.ok_or_else(|| invalid("a histogram row's series count is past 128 bits"))
}

/// `decode.pool_histograms`: `"histogram"`-shaped rows (one per series) -> a pooled quantile or mean
/// per group. Series that share the group's most common bucket bounds are pooled (ties go to more
/// buckets, then to smaller bounds); the others are left out, and a `histogram_series_excluded` note says so.
///
/// A row with `series` stands for that many series of its group: ones that share its bounds, their
/// counts, `total` and `total_sum` already added, or with `layouts` > 1, ones whose bounds changed (a
/// time series' bucket rows, `raw._explicit_histogram_series_sql`). They count as those series
/// would, one by one.
pub fn pool_histograms(
    rows: &[Row],
    keys: &[String],
    space: &str,
    notes: &mut Vec<Json>,
    metric: &str,
) -> Result<Decoded, Fail> {
    if space == "max" || space == "min" {
        return pool_extremes(rows, keys, space, metric);
    }
    let mut by_group: OMap<String, Vec<&Row>> = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    let mut changed: OMap<String, i128> = OMap::new();
    for row in rows {
        let (key, lab) = row_group(row, keys)?;
        labels.insert(key.clone(), lab);
        if int_or(row, "layouts", 1)? > 1 {
            let n = changed.get(&key).copied().unwrap_or(0);
            changed.insert(key, count_op(n.checked_add(series_of(row)?))?);
            continue;
        }
        by_group.setdefault(key.clone(), Vec::new());
        if let Some(series) = by_group.get_mut(&key) {
            series.push(row);
        }
    }
    for (g, n) in changed.iter() {
        let mut kept: i128 = 0;
        for s in by_group.get(g).map(Vec::as_slice).unwrap_or(&[]) {
            kept = count_op(kept.checked_add(series_of(s)?))?;
        }
        notes.push(object(vec![
            ("kind", Json::Str("histogram_series_excluded".into())),
            ("group", Json::Str(g.clone())),
            ("excluded", Json::Int(*n)),
            ("kept", Json::Int(kept)),
            ("reason", Json::Str("bucket_layout_changed".into())),
            (
                "message",
                Json::Str(HISTOGRAM_CHANGED_NOTE.replace("{excluded}", &n.to_string())),
            ),
        ]));
    }
    let mut values: OMap<String, Option<f64>> = changed.keys().map(|g| (g.clone(), None)).collect();
    for (g, series) in by_group.iter() {
        // A Counter of _bounds(s), each adding _series(s), in first-seen order
        let mut layouts: Vec<(Vec<f64>, i128)> = Vec::new();
        let mut series_bounds: Vec<Vec<f64>> = Vec::with_capacity(series.len());
        for s in series {
            let b = bounds(s)?;
            let n = series_of(s)?;
            match layouts.iter_mut().find(|(l, _)| *l == b) {
                Some(entry) => entry.1 = count_op(entry.1.checked_add(n))?,
                None => layouts.push((b.clone(), n)),
            }
            series_bounds.push(b);
        }
        let mut ranked: Vec<&(Vec<f64>, i128)> = layouts.iter().collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(b.0.len().cmp(&a.0.len()))
                .then(cmp_floats(&a.0, &b.0))
        });
        let Some((common, pooled)) = ranked.first().map(|e| (*e).clone()) else {
            continue;
        };
        let kept: Vec<&Row> = series
            .iter()
            .zip(&series_bounds)
            .filter(|(_, b)| **b == common)
            .map(|(s, _)| *s)
            .collect();
        // Counter.total()
        let mut all: i128 = 0;
        for (_, n) in &layouts {
            all = count_op(all.checked_add(*n))?;
        }
        if pooled < all {
            let excluded = count_op(all.checked_sub(pooled))?;
            let mut others: Vec<&Vec<f64>> = layouts
                .iter()
                .map(|(l, _)| l)
                .filter(|l| **l != common)
                .collect();
            others.sort_by(|a, b| cmp_floats(a, b));
            others.dedup();
            notes.push(object(vec![
                ("kind", Json::Str("histogram_series_excluded".into())),
                ("group", Json::Str(g.clone())),
                ("excluded", Json::Int(excluded)),
                ("kept", Json::Int(pooled)),
                ("bounds_used", floats_json(&common)),
                (
                    "message",
                    Json::Str(
                        HISTOGRAM_NOTE
                            .replace("{excluded}", &excluded.to_string())
                            .replace("{kept}", &pooled.to_string()),
                    ),
                ),
                (
                    "excluded_bounds",
                    Json::Array(others.iter().map(|b| floats_json(b)).collect()),
                ),
            ]));
        }
        let mut counts = vec![0.0f64; common.len().saturating_add(1)];
        let mut total = 0.0f64;
        let mut total_sum = 0.0f64;
        for s in &kept {
            for (i, c) in array(column(s, "counts")?, "counts")?.iter().enumerate() {
                if let Some(slot) = counts.get_mut(i) {
                    *slot += float_of(c)?;
                }
            }
            total += float_of(column(s, "total")?)?;
            total_sum += float_of(column(s, "total_sum")?)?;
        }
        values.insert(
            g.clone(),
            histogram_value(&counts, &common, total, total_sum, space)?.and_then(finite),
        );
    }
    Ok((values, labels))
}

/// `decode.pool_extremes`: the largest Max (`max`) or smallest Min (`min`) of the group's series.
pub fn pool_extremes(
    rows: &[Row],
    keys: &[String],
    space: &str,
    metric: &str,
) -> Result<Decoded, Fail> {
    let mut values: OMap<String, Option<f64>> = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    for row in rows {
        if int_or(row, "cumulative", 0)? != 0 {
            return Err(ConditionError::new(
                format!("{metric} is a cumulative histogram: its min and max cover the series' whole life, not the window"),
                "use a percentile space (p50, p99.9, …) or avg, or export the histogram with delta temporality",
            )
            .into());
        }
        if int_or(row, "unrecorded", 0)? != 0 {
            return Err(ConditionError::new(
                format!("{metric} has samples without a recorded min and max (or with negative values), so its {space} can't be read"),
                "use a percentile space (p50, p99.9, …) or avg",
            )
            .into());
        }
        let (key, lab) = row_group(row, keys)?;
        labels.insert(key.clone(), lab);
        if int_or(row, "observed", 0)? == 0 {
            values.setdefault(key, None);
            continue;
        }
        let value = number(column(
            row,
            if space == "max" {
                "extreme_max"
            } else {
                "extreme_min"
            },
        )?)?;
        let current = values.get(&key).copied().flatten();
        match (value, current) {
            (None, _) => values.setdefault(key, None),
            (Some(v), None) => values.insert(key, Some(v)),
            (Some(v), Some(c)) => {
                let pick = if space == "max" {
                    if v > c {
                        v
                    } else {
                        c
                    }
                } else if v < c {
                    v
                } else {
                    c
                };
                values.insert(key, Some(pick));
            }
        }
    }
    Ok((values, labels))
}

/// `decode._level`.
fn level(space: &str) -> Result<f64, Fail> {
    percentile_level(space).ok_or_else(|| {
        invalid(format!(
            "space {space:?} isn't a percentile (Python raises ValueError)"
        ))
    })
}

/// `decode.histogram_value`: a pooled histogram's mean (`avg`) or quantile.
pub fn histogram_value(
    counts: &[f64],
    bounds: &[f64],
    total: f64,
    total_sum: f64,
    space: &str,
) -> Result<Option<f64>, Fail> {
    if total <= 0.0 {
        return Ok(None);
    }
    if space == "avg" {
        return Ok(Some(total_sum / total));
    }
    let rank = level(space)? * total;
    let mut cum = 0.0f64;
    for (i, &c) in counts.iter().enumerate() {
        let before = cum;
        cum += c;
        if cum >= rank && c > 0.0 {
            if i >= bounds.len() {
                return Ok(bounds.last().copied());
            }
            let lower = if i == 0 {
                0.0
            } else {
                bounds.get(i - 1).copied().unwrap_or(0.0)
            };
            let upper = bounds.get(i).copied().unwrap_or(0.0);
            return Ok(Some(lower + (upper - lower) * (rank - before) / c));
        }
    }
    Ok(bounds.last().copied())
}

/// An exponential histogram's buckets on one side: bucket index -> count, in insertion order.
type Buckets = OMap<i64, f64>;

/// `decode._buckets`: a pair of arrays (indexes, counts), or a mapping.
fn buckets(value: Option<&RowValue>) -> Result<Buckets, Fail> {
    let mut out: Buckets = OMap::new();
    let Some(value) = value.filter(|v| v.truthy()) else {
        return Ok(out);
    };
    let keys: Vec<RowValue>;
    let pairs: Vec<(&RowValue, &RowValue)> = match value {
        // A mapping index -> count (`dict.items()`); its keys reach Python as ints, and here as text,
        // which `int()` reads the same.
        RowValue::Map(items) => {
            keys = items
                .iter()
                .map(|(k, _)| RowValue::Str(k.clone()))
                .collect();
            keys.iter().zip(items.iter().map(|(_, v)| v)).collect()
        }
        RowValue::Array(parts) => match parts.as_slice() {
            [RowValue::Array(indexes), RowValue::Array(counts)] => {
                indexes.iter().zip(counts.iter()).collect()
            }
            _ => {
                return Err(invalid(
                    "an exponential histogram's buckets aren't (indexes, counts)",
                ))
            }
        },
        other => {
            return Err(invalid(format!(
                "an exponential histogram's buckets aren't (indexes, counts): {other:?}"
            )))
        }
    };
    for (index, count) in pairs {
        let i = i64::try_from(index.py_int().map_err(|e| invalid(e.0))?)
            .map_err(|_| invalid("a bucket index is out of range"))?;
        let c = float_of(count)?;
        let now = out.get(&i).copied().unwrap_or(0.0);
        out.insert(i, now + c);
    }
    Ok(out)
}

/// `decode.downscale`: `buckets` `by` scales lower; bucket `i` becomes `floor(i / 2^by)`.
fn downscale(buckets: &Buckets, by: i64) -> Buckets {
    if by <= 0 {
        return buckets.clone();
    }
    let shift = u32::try_from(by.min(63)).unwrap_or(63);
    let mut out: Buckets = OMap::new();
    for (index, count) in buckets.iter() {
        let k = index >> shift;
        let now = out.get(&k).copied().unwrap_or(0.0);
        out.insert(k, now + count);
    }
    out
}

/// `decode.pool_exponential_histograms`: every series of a group brought to the group's lowest
/// scale and pooled.
pub fn pool_exponential_histograms(
    rows: &[Row],
    keys: &[String],
    space: &str,
    metric: &str,
) -> Result<Decoded, Fail> {
    if space == "max" || space == "min" {
        return pool_extremes(rows, keys, space, metric);
    }
    let mut by_group: OMap<String, Vec<&Row>> = OMap::new();
    let mut labels: OMap<String, Labels> = OMap::new();
    for row in rows {
        let (key, lab) = row_group(row, keys)?;
        labels.insert(key.clone(), lab);
        by_group.setdefault(key.clone(), Vec::new());
        if let Some(series) = by_group.get_mut(&key) {
            series.push(row);
        }
    }
    let mut values: OMap<String, Option<f64>> = OMap::new();
    for (g, series) in by_group.iter() {
        let mut scales = Vec::with_capacity(series.len());
        for s in series {
            scales.push(
                i64::try_from(column(s, "scale")?.py_int().map_err(|e| invalid(e.0))?)
                    .map_err(|_| invalid("a scale is out of range"))?,
            );
        }
        let Some(&scale) = scales.iter().min() else {
            continue;
        };
        let mut positive: Buckets = OMap::new();
        let mut negative: Buckets = OMap::new();
        let (mut zero, mut total, mut total_sum) = (0.0f64, 0.0f64, 0.0f64);
        for (s, &own) in series.iter().zip(&scales) {
            let by = own.saturating_sub(scale);
            for (pooled, name) in [(&mut positive, "positive"), (&mut negative, "negative")] {
                for (index, count) in downscale(&buckets(s.get(name))?, by).iter() {
                    let now = pooled.get(index).copied().unwrap_or(0.0);
                    pooled.insert(*index, now + count);
                }
            }
            zero += match s.get("zero_count") {
                Some(v) if v.truthy() => float_of(v)?,
                _ => 0.0,
            };
            total += float_of(column(s, "total")?)?;
            total_sum += float_of(column(s, "total_sum")?)?;
        }
        values.insert(
            g.clone(),
            exponential_histogram_value(
                scale, &positive, &negative, zero, total, total_sum, space,
            )?
            .and_then(finite),
        );
    }
    Ok((values, labels))
}

/// `decode._power`: `2^(index * base_exponent)`; past the float range, infinity.
fn power(base_exponent: f64, index: i64) -> f64 {
    crate::pyfmt::libm_pow(2.0, index as f64 * base_exponent)
}

/// `decode.exponential_histogram_value`: a pooled exponential histogram's mean (`avg`) or quantile.
fn exponential_histogram_value(
    scale: i64,
    positive: &Buckets,
    negative: &Buckets,
    zero: f64,
    total: f64,
    total_sum: f64,
    space: &str,
) -> Result<Option<f64>, Fail> {
    if total <= 0.0 {
        return Ok(None);
    }
    if space == "avg" {
        return Ok(Some(total_sum / total));
    }
    let rank = level(space)? * total;
    let step = crate::pyfmt::libm_pow(2.0, -(scale as f64));
    let mut walk: Vec<(Option<f64>, Option<f64>, f64)> = Vec::new();
    let mut neg: Vec<(i64, f64)> = negative.iter().map(|(i, c)| (*i, *c)).collect();
    neg.sort_by_key(|b| std::cmp::Reverse(b.0));
    walk.extend(neg.iter().map(|(i, c)| {
        (
            Some(-power(step, i.saturating_add(1))),
            Some(-power(step, *i)),
            *c,
        )
    }));
    walk.push((None, None, zero));
    let mut pos: Vec<(i64, f64)> = positive.iter().map(|(i, c)| (*i, *c)).collect();
    pos.sort_by_key(|b| b.0);
    walk.extend(pos.iter().map(|(i, c)| {
        (
            Some(power(step, *i)),
            Some(power(step, i.saturating_add(1))),
            *c,
        )
    }));
    let mut cum = 0.0f64;
    let mut last: Option<f64> = None;
    for (lower, upper, c) in walk {
        let before = cum;
        cum += c;
        if c > 0.0 {
            last = Some(upper.unwrap_or(0.0));
        }
        if cum >= rank && c > 0.0 {
            return Ok(Some(match (lower, upper) {
                (Some(lo), Some(hi)) => lo + (hi - lo) * (rank - before) / c,
                _ => 0.0,
            }));
        }
    }
    Ok(last)
}

/// `decode.hidden`: a field results never show, however it's written (`<key>`, `attributes.<key>`,
/// `resource.<key>`): its key starts with one of the scope's hidden prefixes (`decode.HIDDEN_KEYS`).
pub fn hidden(name: &str, scope: &crate::scope::ReadScope) -> bool {
    let name = name.strip_prefix("attributes.").unwrap_or(name);
    let name = name.strip_prefix("resource.").unwrap_or(name);
    scope.hides(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_keys_escape_and_parse_back() {
        let a = RowValue::Str("/pay|service.name=search".into());
        let b = RowValue::Str("api".into());
        let (key, labels) =
            group_key(&["http.route".into(), "service.name".into()], &[&a, &b]).unwrap();
        assert_eq!(
            key,
            "http.route=/pay\\|service.name\\=search|service.name=api"
        );
        assert_eq!(
            labels,
            vec![
                ("http.route".into(), "/pay|service.name=search".into()),
                ("service.name".into(), "api".into())
            ]
        );
        assert_eq!(parse_group_key(&key), labels);
        let (key, _) = group_key(
            &["status".into(), "kind".into()],
            &[
                &RowValue::Str("Error".into()),
                &RowValue::Str("Server".into()),
            ],
        )
        .unwrap();
        assert_eq!(key, "kind=server|status=error");
    }

    #[test]
    fn histogram_quantiles_interpolate() {
        assert_eq!(
            histogram_value(&[0.0, 10.0, 0.0], &[1.0, 2.0], 10.0, 15.0, "p50").unwrap(),
            Some(1.5)
        );
        assert_eq!(
            histogram_value(&[0.0, 0.0, 4.0], &[1.0, 2.0], 4.0, 15.0, "p99").unwrap(),
            Some(2.0)
        );
        assert_eq!(histogram_value(&[0.0], &[], 0.0, 0.0, "p99").unwrap(), None);
        assert_eq!(
            histogram_value(&[1.0], &[], 2.0, 3.0, "avg").unwrap(),
            Some(1.5)
        );
    }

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

        /// `random.randint(lo, hi)`.
        fn int(&mut self, lo: i64, hi: i64) -> i64 {
            lo + (self.next() % (hi - lo + 1) as u64) as i64
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[(self.next() % items.len() as u64) as usize]
        }
    }

    fn cell<'r>(row: &'r Row, name: &str) -> &'r RowValue {
        row.get(name).unwrap()
    }

    fn floats(v: &RowValue) -> Vec<f64> {
        let RowValue::Array(items) = v else {
            panic!("{v:?}")
        };
        items.iter().map(|x| x.py_float().unwrap()).collect()
    }

    fn float_array(values: &[f64]) -> RowValue {
        RowValue::Array(values.iter().map(|f| RowValue::Float(*f)).collect())
    }

    fn row(cells: Vec<(&str, RowValue)>) -> Row {
        Row::new(cells.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// One bucket's series rows added up as `raw._explicit_histogram_series_sql` adds them: per group
    /// and bounds, and the series whose bounds changed per group; `sumForEach` adds arrays of
    /// different lengths position by position.
    fn added_up(rows: &[Row]) -> Vec<Row> {
        // (group, bounds, series, layouts, counts, total, total_sum) per (group, changed, bounds)
        type Added = (String, Vec<f64>, i64, i64, Vec<f64>, f64, f64);
        let mut out: OMap<(String, bool, String), Added> = OMap::new();
        for r in rows {
            let g = cell(r, "g0").py_str().unwrap();
            let layouts = cell(r, "layouts").py_int().unwrap() as i64;
            let changed = layouts > 1;
            let bounds = if changed {
                Vec::new()
            } else {
                floats(cell(r, "bounds"))
            };
            let key = (g.clone(), changed, format!("{bounds:?}"));
            out.setdefault(key.clone(), (g, bounds, 0, 0, Vec::new(), 0.0, 0.0));
            let entry = out.get_mut(&key).unwrap();
            entry.2 += 1;
            entry.3 = entry.3.max(layouts);
            let counts = floats(cell(r, "counts"));
            for (i, c) in counts.iter().enumerate() {
                match entry.4.get_mut(i) {
                    Some(slot) => *slot += c,
                    None => entry.4.push(*c),
                }
            }
            entry.5 += cell(r, "total").py_float().unwrap();
            entry.6 += cell(r, "total_sum").py_float().unwrap();
        }
        out.into_vec()
            .into_iter()
            .map(
                |(_, (g, bounds, series, layouts, counts, total, total_sum))| {
                    row(vec![
                        ("g0", RowValue::Str(g)),
                        ("bounds", float_array(&bounds)),
                        ("series", RowValue::Int(i128::from(series))),
                        ("layouts", RowValue::Int(i128::from(layouts))),
                        ("counts", float_array(&counts)),
                        ("total", RowValue::Float(total)),
                        ("total_sum", RowValue::Float(total_sum)),
                    ])
                },
            )
            .collect()
    }

    /// ...and as `raw._exponential_histogram_sql` adds them: per group and scale, each side's
    /// buckets by index.
    fn exponential_added_up(rows: &[Row]) -> Vec<Row> {
        type Sides = [OMap<i64, f64>; 2];
        let mut out: OMap<(String, i64), (Sides, [f64; 3])> = OMap::new();
        for r in rows {
            let key = (
                cell(r, "g0").py_str().unwrap(),
                cell(r, "scale").py_int().unwrap() as i64,
            );
            out.setdefault(key.clone(), ([OMap::new(), OMap::new()], [0.0; 3]));
            let entry = out.get_mut(&key).unwrap();
            for (side, name) in ["positive", "negative"].iter().enumerate() {
                let RowValue::Array(pair) = cell(r, name) else {
                    panic!()
                };
                let (indexes, counts) = (floats(&pair[0]), floats(&pair[1]));
                for (i, c) in indexes.iter().zip(counts) {
                    let now = entry.0[side].get(&(*i as i64)).copied().unwrap_or(0.0);
                    entry.0[side].insert(*i as i64, now + c);
                }
            }
            for (k, name) in ["zero_count", "total", "total_sum"].iter().enumerate() {
                entry.1[k] += cell(r, name).py_float().unwrap();
            }
        }
        let side = |s: &OMap<i64, f64>| {
            let mut indexes: Vec<i64> = s.keys().copied().collect();
            indexes.sort();
            RowValue::Array(vec![
                RowValue::Array(
                    indexes
                        .iter()
                        .map(|i| RowValue::Int(i128::from(*i)))
                        .collect(),
                ),
                float_array(
                    &indexes
                        .iter()
                        .map(|i| *s.get(i).unwrap())
                        .collect::<Vec<_>>(),
                ),
            ])
        };
        out.into_vec()
            .into_iter()
            .map(|((g, scale), (sides, sums))| {
                row(vec![
                    ("g0", RowValue::Str(g)),
                    ("scale", RowValue::Int(i128::from(scale))),
                    ("zero_count", RowValue::Float(sums[0])),
                    ("total", RowValue::Float(sums[1])),
                    ("total_sum", RowValue::Float(sums[2])),
                    ("positive", side(&sides[0])),
                    ("negative", side(&sides[1])),
                ])
            })
            .collect()
    }

    /// As Python's `test_a_time_series_buckets_added_up_rows_pool_as_the_series_rows_do`: a histogram
    /// time series' statement adds up each bucket's series rows; pooled, they give every group the
    /// value and notes its series' own rows give.
    #[test]
    fn a_buckets_added_up_rows_pool_as_its_series_rows_do() {
        let keys = vec!["http.route".to_string()];
        let layouts: [&[f64]; 4] = [&[1.0, 5.0], &[1.0, 5.0, 10.0], &[2.0, 4.0, 8.0], &[]];
        let mut rng = Rng(7912);
        let mut noted = 0;
        for _ in 0..300 {
            let mut series = Vec::new();
            for sid in 0..rng.int(1, 12) {
                let bounds = *rng.pick(&layouts);
                let extra = *rng.pick(&[1usize, 1, 1, 0, 2]);
                let counts: Vec<f64> = (0..bounds.len() + extra)
                    .map(|_| rng.int(0, 9) as f64)
                    .collect();
                series.push(row(vec![
                    ("g0", RowValue::Str((*rng.pick(&["/a", "/b", "/c"])).into())),
                    ("sid", RowValue::Int(i128::from(sid))),
                    ("bounds", float_array(bounds)),
                    ("counts", float_array(&counts)),
                    ("total", RowValue::Float(counts.iter().sum())),
                    ("total_sum", RowValue::Float(rng.int(0, 500) as f64 / 4.0)),
                    (
                        "layouts",
                        RowValue::Int(i128::from(*rng.pick(&[1, 1, 1, 2, 3]))),
                    ),
                ]));
            }
            for space in ["p50", "p95", "p99.9", "avg"] {
                let (mut mine, mut theirs) = (Vec::new(), Vec::new());
                let pooled = pool_histograms(&added_up(&series), &keys, space, &mut mine, "m");
                let own = pool_histograms(&series, &keys, space, &mut theirs, "m");
                assert_eq!(pooled, own, "{space}");
                let sorted = |notes: Vec<Json>| {
                    let mut texts: Vec<String> = notes.iter().map(Json::to_text).collect();
                    texts.sort();
                    texts
                };
                noted += mine.len();
                assert_eq!(sorted(mine), sorted(theirs), "{space}");
            }
            let mut exponential = Vec::new();
            for sid in 0..rng.int(1, 8) {
                let mut sides: Vec<OMap<i64, f64>> = Vec::new();
                for _ in 0..2 {
                    let mut side = OMap::new();
                    for _ in 0..rng.int(0, 6) {
                        let index = rng.int(-20, 40);
                        side.insert(index, rng.int(0, 9) as f64);
                    }
                    sides.push(side);
                }
                let zero = rng.int(0, 3) as f64;
                let total = zero
                    + sides
                        .iter()
                        .map(|s| s.iter().map(|(_, c)| *c).sum::<f64>())
                        .sum::<f64>();
                let pair = |s: &OMap<i64, f64>| {
                    RowValue::Array(vec![
                        RowValue::Array(s.keys().map(|i| RowValue::Int(i128::from(*i))).collect()),
                        float_array(&s.iter().map(|(_, c)| *c).collect::<Vec<_>>()),
                    ])
                };
                exponential.push(row(vec![
                    ("g0", RowValue::Str((*rng.pick(&["/a", "/b"])).into())),
                    ("sid", RowValue::Int(i128::from(sid))),
                    ("scale", RowValue::Int(i128::from(rng.int(-2, 3)))),
                    ("zero_count", RowValue::Float(zero)),
                    ("total", RowValue::Float(total)),
                    (
                        "total_sum",
                        RowValue::Float(rng.int(-100, 500) as f64 / 8.0),
                    ),
                    ("positive", pair(&sides[0])),
                    ("negative", pair(&sides[1])),
                ]));
            }
            for space in ["p50", "p95", "p99.9", "avg"] {
                assert_eq!(
                    pool_exponential_histograms(
                        &exponential_added_up(&exponential),
                        &keys,
                        space,
                        "m"
                    ),
                    pool_exponential_histograms(&exponential, &keys, space, "m"),
                    "{space}"
                );
            }
        }
        assert!(noted > 100, "{noted}");
    }
}
