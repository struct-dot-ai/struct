//! Anomaly detection: bands (`fit_bands`), per-minute points
//! (`series_with_runner`, `series_with_runner_for_groups`, `AnomalySeriesRun`), live detection
//! (`detect_anomaly`, `detect_leaf`) and walk-forward replay (`replay_anomaly`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use crate::compile::decode::{parse_group_key, Labels, Operand};
use crate::compile::runner::{zero_when_missing, Fits, LookedUpType, NamedSets, Runner};
use crate::compile::series::{assemble, dependencies, read_buckets, BucketReads};
use crate::compile::spans::Span;
use crate::contract::{Anomaly, Detect, Leaf, Monitor, Query};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::evaluate::{check_condition, monitor_history_settings, monitor_spans, Observations};
use crate::fields::{resolve, FieldKind};
use crate::interfaces::{EmptyCount, MetricType};
use crate::json::{object, Json};
use crate::omap::OMap;
use crate::parse::{print_filter, FilterNode, Value};
use crate::parser::{call, Parser};
use crate::pyfmt::str_repr;
use crate::sansio::{Io, ReadOutcome, ReadRequest};
use crate::scope::ReadScope;
use crate::time::{Timestamp, TimestampOverflow};

const MICROS_PER_SECOND: i64 = 1_000_000;
const DAY_MICROS: i64 = 86_400 * MICROS_PER_SECOND;

/// `anomaly.SLOTS`: hours in a week (UTC, Monday 00:00 is 0).
pub const SLOTS: usize = 168;
/// `anomaly.SEASONAL_SPAN`: the points must span at least 21 days for the seasonal model.
pub const SEASONAL_SPAN_SECONDS: i64 = 21 * 86_400;
/// `anomaly.SPAN_SLACK`: within an hour (3 weeks of per-minute points span 3 weeks less a minute).
pub const SPAN_SLACK_SECONDS: i64 = 3600;
/// `anomaly.SLOT_MIN_SAMPLES`: below this, a seasonal slot pools its neighbors.
pub const SLOT_MIN_SAMPLES: usize = 30;
/// `anomaly.MAX_POOL_HOURS`: pool at most this many slots on each side.
pub const MAX_POOL_HOURS: usize = 3;
/// `anomaly.RECENT_HOURS`: the recent model reads the points of the last 24 hours.
pub const RECENT_HOURS: i64 = 24;
/// `anomaly.MIN_HISTORY`: no band until the points cover 24 hours.
pub const MIN_HISTORY_SECONDS: i64 = RECENT_HOURS * 3600;
/// `anomaly.MAD_SCALE`: MAD x this estimates the standard deviation of normal data.
pub const MAD_SCALE: f64 = 1.4826;
/// `anomaly.IQR_SCALE`: the interquartile range of normal data, in standard deviations.
pub const IQR_SCALE: f64 = 1.349;
/// `anomaly.MIN_SPREAD_FRACTION`: a zero spread widens to 1% of |center|.
pub const MIN_SPREAD_FRACTION: f64 = 0.01;
/// `anomaly.MIN_SPREAD`: spread is always positive, so a constant zero series has a band too.
pub const MIN_SPREAD: f64 = 1e-9;

/// `anomaly.STALE_AFTER`: a band older than 48 hours doesn't fire.
pub const STALE_AFTER_SECONDS: i64 = 48 * 3600;
const STALE_AFTER_MICROS: i64 = STALE_AFTER_SECONDS * MICROS_PER_SECOND;
/// `anomaly.MIN_CHANGE`: a point counts as outside only if it differs from the center by 10% of |center|.
pub const MIN_CHANGE: f64 = 0.1;
/// `anomaly.MIN_POINTS`: a trigger window needs this many points with a value and a band.
pub const MIN_POINTS: usize = 5;
/// `anomaly.MIN_VOLUME`: and, when `on` is built from counts, this many events over the window.
pub const MIN_VOLUME: f64 = 30.0;
/// `anomaly.MAX_WITHIN`: the longest trigger window, 24 hours.
pub const MAX_WITHIN_SECONDS: i64 = 24 * 3600;
/// `anomaly.APPROVAL_FIRES_PER_WEEK`: a replay approves a sensitivity that fires at most this often.
pub const APPROVAL_FIRES_PER_WEEK: f64 = 2.0;
/// `monitor_conditions.ANOMALY_REPLAY_DAYS`: default days replayed walk-forward.
pub const ANOMALY_REPLAY_DAYS: i64 = 30;
/// Maximum number of replayed days accepted by [`replay_anomaly`] (one leap year).
pub const MAX_REPLAY_DAYS: i64 = 366;
/// `monitor_conditions.ANOMALY_REPLAY_TRAINING_DAYS`: extra history days read before the replay
/// window so each replayed day can fit a seasonal band on the weeks before it.
pub const ANOMALY_REPLAY_TRAINING_DAYS: i64 = 21;
/// `anomaly.POINT_SECONDS`: anomaly points are per minute.
pub const POINT_SECONDS: i64 = 60;
/// `anomaly.HISTORY_CHUNK`: a long read of points runs in 12-hour pieces.
const HISTORY_CHUNK_SECONDS: i64 = 12 * 3600;

const LEARNING_NOTE: &str =
    "No band yet for this group, so anomaly detection is still learning and doesn't fire.";

// --------------------------------------------------------------------------- bands

/// `anomaly.SlotBand`: one group's fitted band for one hour of the week (`slot` 0–167, UTC,
/// Monday 00:00 = 0).
#[derive(Clone, Debug, PartialEq)]
pub struct SlotBand {
    pub slot: i64,
    pub center: f64,
    pub spread: f64,
    /// `"seasonal"` or `"recent"`.
    pub model: &'static str,
    pub samples: i64,
}

/// `anomaly.hour_of_week`: hours since Monday 00:00 UTC (0–167).
pub fn hour_of_week(t: Timestamp) -> i64 {
    let days = t.unix_micros().div_euclid(86_400_000_000);
    let weekday = (days + 3).rem_euclid(7); // 1970-01-01 was a Thursday; Monday is 0
    let hour = t.unix_micros().rem_euclid(86_400_000_000) / 3_600_000_000;
    weekday * 24 + hour
}

/// `anomaly.fit_bands`: bands for one group from its points, as of `now`; ordered by slot.
///
/// Points after `now` and non-finite values are ignored. No band (the group is still learning)
/// until the usable points cover [`MIN_HISTORY_SECONDS`], from the first point to the end of the
/// last one's minute. Returns [`TimestampOverflow`] if `last + 60s` exceeds year 9999 or
/// `now - RECENT_HOURS` underflows year 1, matching Python's `OverflowError`.
pub fn fit_bands(
    points: &[(Timestamp, f64)],
    now: Timestamp,
) -> Result<Vec<SlotBand>, TimestampOverflow> {
    let usable: Vec<(Timestamp, f64)> = points
        .iter()
        .copied()
        .filter(|(t, v)| v.is_finite() && *t <= now)
        .collect();
    let Some((first, last)) = usable.iter().fold(None, |acc, (t, _)| match acc {
        None => Some((*t, *t)),
        Some((lo, hi)) => Some((lo.min(*t), hi.max(*t))),
    }) else {
        return Ok(Vec::new());
    };
    let last_end = last
        .plus_micros(POINT_SECONDS * MICROS_PER_SECOND)
        .ok_or(TimestampOverflow)?;
    let covered_micros = i128::from(last_end.unix_micros()) - i128::from(first.unix_micros());
    if covered_micros < i128::from(MIN_HISTORY_SECONDS) * i128::from(MICROS_PER_SECOND) {
        return Ok(Vec::new());
    }
    let span_micros = i128::from(last.unix_micros()) - i128::from(first.unix_micros());
    if span_micros
        >= i128::from(SEASONAL_SPAN_SECONDS - SPAN_SLACK_SECONDS) * i128::from(MICROS_PER_SECOND)
    {
        return Ok(seasonal(&usable));
    }
    recent(&usable, now)
}

/// `anomaly._seasonal`: per hour-of-week slot, median and `MAD_SCALE * MAD`, pooling neighbor
/// slots up to [`MAX_POOL_HOURS`] on each side when a slot has fewer than [`SLOT_MIN_SAMPLES`].
fn seasonal(points: &[(Timestamp, f64)]) -> Vec<SlotBand> {
    let mut by_slot: Vec<Vec<f64>> = vec![Vec::new(); SLOTS];
    for (t, v) in points {
        if let Some(bucket) = usize::try_from(hour_of_week(*t))
            .ok()
            .and_then(|idx| by_slot.get_mut(idx))
        {
            bucket.push(*v);
        }
    }
    let mut bands = Vec::new();
    for slot in 0..SLOTS {
        let mut values = by_slot.get(slot).cloned().unwrap_or_default();
        let mut reach = 0usize;
        while values.len() < SLOT_MIN_SAMPLES && reach < MAX_POOL_HOURS {
            reach += 1;
            if let Some(prev) = by_slot.get((slot + SLOTS - reach) % SLOTS) {
                values.extend_from_slice(prev);
            }
            if let Some(next) = by_slot.get((slot + reach) % SLOTS) {
                values.extend_from_slice(next);
            }
        }
        if values.is_empty() {
            continue;
        }
        let samples = i64::try_from(values.len()).unwrap_or(i64::MAX);
        let center = median(&mut values);
        // A deviation past the float limit is +inf: it sorts last under `f64::total_cmp`, as NumPy does.
        for x in &mut values {
            *x = (*x - center).abs();
        }
        let spread = floored(MAD_SCALE * median(&mut values), center);
        if center.is_finite() && spread.is_finite() {
            bands.push(SlotBand {
                slot: i64::try_from(slot).unwrap_or(0),
                center,
                spread,
                model: "seasonal",
                samples,
            });
        }
    }
    bands
}

/// `anomaly._recent`: one band from the quantiles of the last [`RECENT_HOURS`] hours before `now`,
/// repeated for every slot.
fn recent(points: &[(Timestamp, f64)], now: Timestamp) -> Result<Vec<SlotBand>, TimestampOverflow> {
    let since = now
        .minus_seconds(RECENT_HOURS * 3600)
        .ok_or(TimestampOverflow)?;
    let mut values: Vec<f64> = points
        .iter()
        .filter(|(t, _)| *t > since)
        .map(|(_, v)| *v)
        .collect();
    if values.is_empty() {
        return Ok(Vec::new());
    }
    values.sort_by(f64::total_cmp);
    let q25 = quantile(&values, 0.25);
    let center = quantile(&values, 0.5);
    let q75 = quantile(&values, 0.75);
    // Scale before subtracting to avoid overflow when the scaled IQR is representable.
    let spread = floored(q75 / IQR_SCALE - q25 / IQR_SCALE, center);
    if !(center.is_finite() && spread.is_finite()) {
        return Ok(Vec::new());
    }
    let samples = i64::try_from(values.len()).unwrap_or(i64::MAX);
    Ok((0..SLOTS)
        .map(|slot| SlotBand {
            slot: i64::try_from(slot).unwrap_or(0),
            center,
            spread,
            model: "recent",
            samples,
        })
        .collect())
}

/// `anomaly._median`: median as `a/2 + b/2` for an even count so values near the float limits
/// can't overflow it; `+inf` sorts last as in NumPy.
fn median(values: &mut [f64]) -> f64 {
    let n = values.len();
    if n == 0 {
        return f64::NAN;
    }
    let k = n / 2;
    if !n.is_multiple_of(2) {
        let (_, mid, _) = values.select_nth_unstable_by(k, f64::total_cmp);
        return *mid;
    }
    let (left, hi, _) = values.select_nth_unstable_by(k, f64::total_cmp);
    let hi = *hi;
    let Some(lo) = left.iter().copied().max_by(f64::total_cmp) else {
        return f64::NAN;
    };
    lo / 2.0 + hi / 2.0
}

/// `anomaly._quantile`: NumPy's default (linear) quantile of a sorted slice, as `a * (1 - f) + b * f`
/// so it can't overflow.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return f64::NAN;
    }
    let pos = q * (n - 1) as f64;
    let lo_f = pos.floor();
    let lo = (lo_f as usize).min(n - 1);
    let hi = (lo + 1).min(n - 1);
    let f = pos - lo_f;
    let a = sorted.get(lo).copied().unwrap_or(f64::NAN);
    let b = sorted.get(hi).copied().unwrap_or(f64::NAN);
    a * (1.0 - f) + b * f
}

/// `anomaly._floored`: a zero (or tiny) spread falls back to a minimum width.
fn floored(spread: f64, center: f64) -> f64 {
    let mut out = spread;
    let frac = MIN_SPREAD_FRACTION * center.abs();
    if frac > out {
        out = frac;
    }
    if MIN_SPREAD > out {
        out = MIN_SPREAD;
    }
    out
}

// --------------------------------------------------------------------------- detect

/// `anomaly.AnomalyBand`: one stored band, a row of `monitor_anomaly_bands`.
#[derive(Clone, Debug, PartialEq)]
pub struct AnomalyBand {
    pub group_key: String,
    /// The hour of the week, 0–167 (UTC, Monday 00:00 is 0).
    pub slot: i64,
    pub center: f64,
    pub spread: f64,
    /// `seasonal` or `recent`.
    pub model: String,
    pub samples: i64,
    pub trained_at: Timestamp,
}

/// `anomaly.AnomalyDecision`: one group's anomaly decision at a check.
#[derive(Clone, Debug, PartialEq)]
pub struct AnomalyDecision {
    pub fires: bool,
    pub value: Option<f64>,
    /// `ready`, `learning` or `stale`.
    pub state: &'static str,
    pub outside: i64,
    pub counted: i64,
    pub volume: Option<f64>,
    pub center: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub left: Option<&'static str>,
}

/// `anomaly.is_outside`: `value` beyond `center ± sensitivity × spread` in `direction`, and past the minimum change.
pub fn is_outside(
    value: f64,
    center: f64,
    spread: f64,
    direction: &str,
    sensitivity: f64,
    min_change: f64,
) -> bool {
    let above = value > center + sensitivity * spread;
    let below = value < center - sensitivity * spread;
    let hit = ((direction == "above" || direction == "both") && above)
        || ((direction == "below" || direction == "both") && below);
    hit && (value - center).abs() >= min_change * center.abs()
}

/// A group's bands by slot, as `{slot: (center, spread)}` (the last row of a slot wins).
type Slots = OMap<i64, (f64, f64)>;

/// `anomaly.decide`: `(fires, outside, counted)` for one group's trigger-window points.
#[allow(clippy::too_many_arguments)]
fn decide(
    points: &[(Timestamp, f64)],
    slots: &Slots,
    direction: &str,
    sensitivity: f64,
    share: f64,
    volume: Option<f64>,
) -> (bool, i64, i64) {
    let (mut counted, mut outside) = (0i64, 0i64);
    for (t, v) in points {
        let Some((center, spread)) = slots.get(&hour_of_week(*t)) else {
            continue;
        };
        counted += 1;
        outside += i64::from(is_outside(
            *v,
            *center,
            *spread,
            direction,
            sensitivity,
            MIN_CHANGE,
        ));
    }
    let enough = counted >= MIN_POINTS as i64 && volume.is_none_or(|v| v >= MIN_VOLUME);
    (
        enough && outside as f64 >= share * counted as f64,
        outside,
        counted,
    )
}

/// `anomaly._latest_band`: `(center, low, high, left)` of the band at the latest point's hour.
fn latest_band(
    points: &[(Timestamp, f64)],
    slots: &Slots,
    sensitivity: f64,
) -> (Option<f64>, Option<f64>, Option<f64>, Option<&'static str>) {
    let Some((t, v)) = points.last() else {
        return (None, None, None, None);
    };
    let Some((center, spread)) = slots.get(&hour_of_week(*t)) else {
        return (None, None, None, None);
    };
    let left = if is_outside(*v, *center, *spread, "above", sensitivity, MIN_CHANGE) {
        Some("above")
    } else if is_outside(*v, *center, *spread, "below", sensitivity, MIN_CHANGE) {
        Some("below")
    } else {
        None
    };
    (
        Some(*center),
        Some(center - sensitivity * spread),
        Some(center + sensitivity * spread),
        left,
    )
}

/// `anomaly.detect_anomaly`: each group's decision from its trigger-window points and stored bands,
/// and the notes (`band_learning`, `band_stale`).
#[allow(clippy::too_many_arguments)]
pub fn detect_anomaly(
    points: &OMap<String, Vec<(Timestamp, f64)>>,
    bands: Option<&[AnomalyBand]>,
    direction: &str,
    sensitivity: f64,
    share: f64,
    now: Timestamp,
    volumes: Option<&OMap<String, f64>>,
    expected_scale: Option<f64>,
) -> (OMap<String, AnomalyDecision>, Vec<Json>) {
    let mut by_group: OMap<String, Vec<&AnomalyBand>> = OMap::new();
    for band in bands.unwrap_or(&[]) {
        by_group.setdefault(band.group_key.clone(), Vec::new());
        if let Some(rows) = by_group.get_mut(&band.group_key) {
            rows.push(band);
        }
    }
    let groups: BTreeSet<String> = points.keys().chain(by_group.keys()).cloned().collect();
    let mut decisions: OMap<String, AnomalyDecision> = OMap::new();
    let mut notes: Vec<Json> = Vec::new();
    for g in groups {
        let mut pts: Vec<(Timestamp, f64)> = points.get(&g).cloned().unwrap_or_default();
        pts.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        let value = pts.last().map(|(_, v)| *v);
        let volume = volumes.and_then(|v| v.get(&g)).copied();
        let rows = by_group.get(&g).filter(|r| !r.is_empty());
        let Some(rows) = rows else {
            notes.push(object(vec![
                ("kind", Json::Str("band_learning".into())),
                ("group", Json::Str(g.clone())),
                ("message", Json::Str(LEARNING_NOTE.into())),
            ]));
            decisions.insert(
                g,
                decision(
                    false,
                    value,
                    "learning",
                    0,
                    0,
                    volume,
                    (None, None, None, None),
                ),
            );
            continue;
        };
        let trained = rows.iter().map(|r| r.trained_at).max().unwrap_or(now);
        if now.unix_micros() - trained.unix_micros() > STALE_AFTER_MICROS {
            let trained_at = trained.iso();
            let message = format!("This group's band was last trained at {trained_at}, more than 48 hours ago, so it doesn't fire until it is retrained.");
            notes.push(object(vec![
                ("kind", Json::Str("band_stale".into())),
                ("group", Json::Str(g.clone())),
                ("trained_at", Json::Str(trained_at)),
                ("message", Json::Str(message)),
            ]));
            decisions.insert(
                g,
                decision(
                    false,
                    value,
                    "stale",
                    0,
                    0,
                    volume,
                    (None, None, None, None),
                ),
            );
            continue;
        }
        let slots: Slots = rows
            .iter()
            .map(|r| (r.slot, (r.center, r.spread)))
            .collect();
        let mut guard = volume;
        if let Some(scale) = expected_scale {
            if direction == "below" || direction == "both" {
                let expected =
                    crate::pyfmt::py_sum(pts.iter().filter_map(|(t, _)| {
                        slots.get(&hour_of_week(*t)).map(|(center, _)| *center)
                    })) * scale;
                let seen = volume.unwrap_or(0.0);
                guard = Some(if expected > seen { expected } else { seen });
            }
        }
        let (fires, outside, counted) = decide(&pts, &slots, direction, sensitivity, share, guard);
        let latest = latest_band(&pts, &slots, sensitivity);
        decisions.insert(
            g,
            decision(fires, value, "ready", outside, counted, volume, latest),
        );
    }
    (decisions, notes)
}

fn decision(
    fires: bool,
    value: Option<f64>,
    state: &'static str,
    outside: i64,
    counted: i64,
    volume: Option<f64>,
    latest: (Option<f64>, Option<f64>, Option<f64>, Option<&'static str>),
) -> AnomalyDecision {
    let (center, low, high, left) = latest;
    AnomalyDecision {
        fires,
        value,
        state,
        outside,
        counted,
        volume,
        center,
        low,
        high,
        left,
    }
}

// --------------------------------------------------------------------------- replay

/// `anomaly.ReplayReport`: a walk-forward replay — how often an anomaly monitor would have fired.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplayReport {
    pub days: i64,
    pub sensitivity: f64,
    pub evaluations: i64,
    pub episodes: i64,
    pub fires_per_week: f64,
    pub approved: bool,
    pub suggested_sensitivity: Option<f64>,
    pub episodes_by_group: OMap<String, i64>,
}

/// Optional parameters of [`replay_anomaly`], matching Python's defaults (`days=30`,
/// `cadence=timedelta(minutes=1)`, `min_change=MIN_CHANGE`, `min_points=MIN_POINTS`,
/// `min_volume=MIN_VOLUME`).
#[derive(Clone, Debug, PartialEq)]
pub struct ReplayOptions {
    pub days: i64,
    pub cadence_seconds: i64,
    pub min_change: f64,
    pub min_points: usize,
    pub min_volume: f64,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            days: ANOMALY_REPLAY_DAYS,
            cadence_seconds: POINT_SECONDS,
            min_change: MIN_CHANGE,
            min_points: MIN_POINTS,
            min_volume: MIN_VOLUME,
        }
    }
}

/// Why [`replay_anomaly`] refused to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayError {
    /// An argument was outside its valid domain (e.g. `days` outside `1..=MAX_REPLAY_DAYS`,
    /// `cadence_seconds` outside `1..=86_400`, `within_seconds` outside `1..=MAX_WITHIN_SECONDS`,
    /// `sensitivity` outside `1.0..=6.0`, `share` outside `(0.0, 1.0]`, invalid `direction`, or
    /// non-finite/negative thresholds).
    InvalidArgument(&'static str),
    /// Timestamp arithmetic left Python `datetime`'s representable range (years 1 to 9999),
    /// matching Python's `OverflowError`.
    Overflow,
    /// A day's running sum of the count volumes, or of the expected events the `below` and `both`
    /// guard reads, passed the largest float. A window between two infinite running sums reads
    /// NaN, which no guard passes, where the live check sums the window itself and can fire: the
    /// replay refuses rather than answer differently. Python's replay reads the NaN and counts no
    /// episode (the README's table of ported functions says so); count volumes never come near
    /// the limit.
    SumOverflow,
    /// [`replay_anomaly_until`]'s `keep_going` answered false before the replay finished.
    Stopped,
}

impl From<TimestampOverflow> for ReplayError {
    fn from(_: TimestampOverflow) -> Self {
        ReplayError::Overflow
    }
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplayError::InvalidArgument(msg) => f.write_str(msg),
            ReplayError::Overflow => TimestampOverflow.fmt(f),
            ReplayError::SumOverflow => f.write_str(
                "a day's count volumes or expected events add up past the largest float, so its \
                 trigger windows can't be judged as a check judges them",
            ),
            ReplayError::Stopped => f.write_str("the replay was stopped before it finished"),
        }
    }
}

impl std::error::Error for ReplayError {}

/// `anomaly.replay_anomaly`: replay the last `options.days` days walk-forward, each day's bands
/// fitted only on the points before it.
///
/// Validates all arguments before allocating or evaluating (`days` in `1..=MAX_REPLAY_DAYS`,
/// `cadence_seconds` in `1..=86_400`, `within_seconds` in `1..=MAX_WITHIN_SECONDS`, finite
/// `sensitivity` in `1.0..=6.0`, finite `share` in `(0.0, 1.0]`, finite non-negative `min_change`
/// and `min_volume`, and `direction` in `"above" | "below" | "both"`), and propagates timestamp
/// overflow as [`ReplayError::Overflow`].
pub fn replay_anomaly(
    series: &AnomalySeries,
    direction: &str,
    sensitivity: f64,
    share: f64,
    within_seconds: i64,
    now: Timestamp,
    options: &ReplayOptions,
) -> Result<ReplayReport, ReplayError> {
    replay_anomaly_until(
        series,
        direction,
        sensitivity,
        share,
        within_seconds,
        now,
        options,
        &|| true,
    )
}

/// [`replay_anomaly`], asking `keep_going` before it starts, before it fits each group's bands for
/// each replayed day, and before it judges each group's day at each sensitivity; the first `false`
/// ends it with [`ReplayError::Stopped`]. A caller that runs the replay on a worker thread stops it
/// this way when its deadline passes or its request is gone, so the work and the series it holds
/// don't outlive the caller (Python's worker thread can't be stopped, and keeps fitting).
#[allow(clippy::too_many_arguments)]
pub fn replay_anomaly_until(
    series: &AnomalySeries,
    direction: &str,
    sensitivity: f64,
    share: f64,
    within_seconds: i64,
    now: Timestamp,
    options: &ReplayOptions,
    keep_going: &dyn Fn() -> bool,
) -> Result<ReplayReport, ReplayError> {
    if !matches!(direction, "above" | "below" | "both") {
        return Err(ReplayError::InvalidArgument(
            "direction must be \"above\", \"below\", or \"both\"",
        ));
    }
    if !(1.0..=6.0).contains(&sensitivity) {
        return Err(ReplayError::InvalidArgument(
            "sensitivity must be finite and between 1 and 6",
        ));
    }
    if !(share > 0.0 && share <= 1.0) {
        return Err(ReplayError::InvalidArgument(
            "share must be finite, greater than 0, and at most 1",
        ));
    }
    if !(1..=MAX_WITHIN_SECONDS).contains(&within_seconds) {
        return Err(ReplayError::InvalidArgument(
            "within_seconds must be between 1 and MAX_WITHIN_SECONDS",
        ));
    }
    let days = options.days;
    if !(1..=MAX_REPLAY_DAYS).contains(&days) {
        return Err(ReplayError::InvalidArgument(
            "days must be between 1 and MAX_REPLAY_DAYS",
        ));
    }
    if !(1..=86_400).contains(&options.cadence_seconds) {
        return Err(ReplayError::InvalidArgument(
            "cadence_seconds must be between 1 and 86400",
        ));
    }
    if !(options.min_change.is_finite() && options.min_change >= 0.0) {
        return Err(ReplayError::InvalidArgument(
            "min_change must be finite and non-negative",
        ));
    }
    if !(options.min_volume.is_finite() && options.min_volume >= 0.0) {
        return Err(ReplayError::InvalidArgument(
            "min_volume must be finite and non-negative",
        ));
    }
    if !keep_going() {
        return Err(ReplayError::Stopped);
    }

    let cadence_micros = options
        .cadence_seconds
        .checked_mul(MICROS_PER_SECOND)
        .ok_or(ReplayError::Overflow)?;
    let start = now
        .minus_seconds(days * 86_400)
        .ok_or(ReplayError::Overflow)?;
    let mut day_starts: Vec<Timestamp> = Vec::with_capacity(usize::try_from(days).unwrap_or(0));
    for i in 0..days {
        let d = start
            .plus_micros(i * DAY_MICROS)
            .ok_or(ReplayError::Overflow)?;
        day_starts.push(d);
    }

    let has_volumes = series.volumes.is_some();
    let expected_scale = series.expected_scale;
    let mut points: OMap<String, Vec<(Timestamp, f64)>> = OMap::new();
    for (g, pts) in series.points.iter() {
        let mut clean: Vec<(Timestamp, f64)> = pts
            .iter()
            .copied()
            .filter(|(t, v)| v.is_finite() && *t < now)
            .collect();
        clean.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        points.insert(g.clone(), clean);
    }
    let mut volume_series: OMap<String, Vec<(Timestamp, f64)>> = OMap::new();
    for g in points.keys() {
        let mut vols: Vec<(Timestamp, f64)> = series
            .volumes
            .as_ref()
            .and_then(|vs| vs.get(g))
            .map(|vs| {
                vs.iter()
                    .copied()
                    .filter(|(t, v)| v.is_finite() && *t < now)
                    .collect()
            })
            .unwrap_or_default();
        vols.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        volume_series.insert(g.clone(), vols);
    }

    type DayBands = [Option<(f64, f64)>; SLOTS];

    let mut day_bands: Vec<Vec<DayBands>> = Vec::with_capacity(points.len());
    for (_, pts) in points.iter() {
        let mut group_days = Vec::with_capacity(day_starts.len());
        for &d in &day_starts {
            if !keep_going() {
                return Err(ReplayError::Stopped);
            }
            let n = pts.partition_point(|(t, _)| *t < d);
            let mut slots = [None; SLOTS];
            for b in fit_bands(pts.get(..n).unwrap_or(&[]), d)? {
                if let Some(cell) = usize::try_from(b.slot)
                    .ok()
                    .and_then(|idx| slots.get_mut(idx))
                {
                    *cell = Some((b.center, b.spread));
                }
            }
            group_days.push(slots);
        }
        day_bands.push(group_days);
    }

    let min_points_i64 = i64::try_from(options.min_points).unwrap_or(i64::MAX);
    let run = |k: f64| -> Result<(i64, OMap<String, i64>, i64), ReplayError> {
        let mut by_group: OMap<String, i64> = OMap::new();
        let mut total_episodes = 0i64;
        let mut evaluations = 0i64;
        for (gi, (g, pts)) in points.iter().enumerate() {
            let vols = volume_series.get(g).map(Vec::as_slice).unwrap_or(&[]);
            let mut episodes = 0i64;
            let mut firing = false;
            for (di, &d) in day_starts.iter().enumerate() {
                if !keep_going() {
                    return Err(ReplayError::Stopped);
                }
                let slots = day_bands.get(gi).and_then(|gd| gd.get(di));
                let end = d.plus_micros(DAY_MICROS).ok_or(ReplayError::Overflow)?;
                let day_lo = d
                    .minus_seconds(within_seconds)
                    .ok_or(ReplayError::Overflow)?;
                let lo = pts.partition_point(|(t, _)| *t < day_lo);
                let hi = pts.partition_point(|(t, _)| *t < end);
                let day_pts = pts.get(lo..hi).unwrap_or(&[]);
                let mut counted_sum = Vec::with_capacity(day_pts.len() + 1);
                let mut outside_sum = Vec::with_capacity(day_pts.len() + 1);
                let mut expected_sum = Vec::with_capacity(day_pts.len() + 1);
                counted_sum.push(0i64);
                outside_sum.push(0i64);
                expected_sum.push(0.0f64);
                let (mut c_acc, mut o_acc, mut e_acc) = (0i64, 0i64, 0.0f64);
                for &(t, v) in day_pts {
                    let band = slots.and_then(|s| {
                        usize::try_from(hour_of_week(t))
                            .ok()
                            .and_then(|idx| s.get(idx).copied().flatten())
                    });
                    if let Some((center, spread)) = band {
                        c_acc += 1;
                        if is_outside(v, center, spread, direction, k, options.min_change) {
                            o_acc += 1;
                        }
                        e_acc += center;
                    } else {
                        e_acc += 0.0;
                    }
                    counted_sum.push(c_acc);
                    outside_sum.push(o_acc);
                    expected_sum.push(e_acc);
                }

                let vlo = vols.partition_point(|(t, _)| *t < day_lo);
                let vhi = vols.partition_point(|(t, _)| *t < end);
                let day_vols = vols.get(vlo..vhi).unwrap_or(&[]);
                let mut volume_sum = Vec::with_capacity(day_vols.len() + 1);
                volume_sum.push(0.0f64);
                let mut v_acc = 0.0f64;
                for &(_, v) in day_vols {
                    v_acc += v;
                    volume_sum.push(v_acc);
                }
                // The running sums answer each window as Python's do. Once one passes the largest
                // float, a window between two infinite sums reads NaN and never fires, where the
                // live check sums that window itself: refuse instead (`ReplayError::SumOverflow`).
                let guards_expected =
                    expected_scale.is_some() && matches!(direction, "below" | "both");
                if (has_volumes && !v_acc.is_finite()) || (guards_expected && !e_acc.is_finite()) {
                    return Err(ReplayError::SumOverflow);
                }

                let mut e = d.plus_micros(cadence_micros).ok_or(ReplayError::Overflow)?;
                while e <= end {
                    evaluations += 1;
                    let last = e
                        .minus_seconds(POINT_SECONDS)
                        .ok_or(ReplayError::Overflow)?;
                    let e_lo = e
                        .minus_seconds(within_seconds)
                        .ok_or(ReplayError::Overflow)?;
                    let a = day_pts.partition_point(|(t, _)| *t < e_lo);
                    let b = day_pts.partition_point(|(t, _)| *t <= last);
                    let counted = counted_sum.get(b).copied().unwrap_or(0)
                        - counted_sum.get(a).copied().unwrap_or(0);
                    let outside = outside_sum.get(b).copied().unwrap_or(0)
                        - outside_sum.get(a).copied().unwrap_or(0);
                    let mut volume = if has_volumes {
                        let va = day_vols.partition_point(|(t, _)| *t < e_lo);
                        let vb = day_vols.partition_point(|(t, _)| *t <= last);
                        Some(
                            volume_sum.get(vb).copied().unwrap_or(0.0)
                                - volume_sum.get(va).copied().unwrap_or(0.0),
                        )
                    } else {
                        None
                    };
                    if let Some(scale) = expected_scale {
                        if direction == "below" || direction == "both" {
                            let exp = (expected_sum.get(b).copied().unwrap_or(0.0)
                                - expected_sum.get(a).copied().unwrap_or(0.0))
                                * scale;
                            let seen = volume.unwrap_or(0.0);
                            volume = Some(if exp > seen { exp } else { seen });
                        }
                    }
                    let fires = counted >= min_points_i64
                        && (outside as f64) >= share * (counted as f64)
                        && volume.is_none_or(|v| v >= options.min_volume);
                    if fires && !firing {
                        episodes += 1;
                    }
                    firing = fires;
                    e = e.plus_micros(cadence_micros).ok_or(ReplayError::Overflow)?;
                }
            }
            by_group.insert(g.clone(), episodes);
            total_episodes += episodes;
        }
        Ok((total_episodes, by_group, evaluations))
    };

    let weeks = days as f64 / 7.0;
    let (episodes, episodes_by_group, evaluations) = run(sensitivity)?;
    let fires_per_week = episodes as f64 / weeks;
    let mut suggested_sensitivity = None;
    if fires_per_week > APPROVAL_FIRES_PER_WEEK {
        let mut k = sensitivity + 0.5;
        while k <= 6.0 && suggested_sensitivity.is_none() {
            if (run(k)?.0 as f64) / weeks <= APPROVAL_FIRES_PER_WEEK {
                suggested_sensitivity = Some(k);
            }
            k += 0.5;
        }
    }
    Ok(ReplayReport {
        days,
        sensitivity,
        evaluations,
        episodes,
        fires_per_week,
        approved: fires_per_week <= APPROVAL_FIRES_PER_WEEK,
        suggested_sensitivity,
        episodes_by_group,
    })
}

// --------------------------------------------------------------------------- points

/// `anomaly.AnomalySeries`: each group's per-minute points of the anomaly's `on`, oldest first, and
/// their count volumes (only when `on` is built from count queries).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnomalySeries {
    pub points: OMap<String, Vec<(Timestamp, f64)>>,
    pub volumes: Option<OMap<String, Vec<(Timestamp, f64)>>>,
    pub labels: OMap<String, Labels>,
    pub expected_scale: Option<f64>,
}

/// `anomaly.anomaly_leaf`: the monitor's anomaly detect, or its first anomaly leaf.
pub fn anomaly_leaf(doc: &Monitor) -> Option<&Anomaly> {
    match &doc.detect {
        Detect::Anomaly(a) => Some(a),
        Detect::Compound(c) => c.conditions.iter().find_map(|l| match l {
            Leaf::Anomaly(a) => Some(a),
            _ => None,
        }),
        _ => None,
    }
}

/// `anomaly._minute_span`: the complete minutes `[b, b + 1m)` inside `(start, end]`, as `[first, last)`.
pub fn minute_span(start: Timestamp, end: Timestamp) -> Option<Span> {
    let first = (start.timestamp() / POINT_SECONDS as f64).ceil() as i64 * POINT_SECONDS;
    let last = (end.timestamp() / POINT_SECONDS as f64).floor() as i64 * POINT_SECONDS;
    let first = Timestamp::from_unix_micros(first.checked_mul(MICROS_PER_SECOND)?)?;
    let last = Timestamp::from_unix_micros(last.checked_mul(MICROS_PER_SECOND)?)?;
    (first < last).then_some(Span {
        start: first,
        end: last,
        lo_inc: true,
        hi_inc: false,
    })
}

/// `anomaly._count_scales`: the count, distinct count and rate queries, each with what turns its
/// point into events (a rate is per second, so 60 times its value).
fn count_scales(queries: &[Query], runner: &Runner) -> Result<Vec<(String, f64)>, Fail> {
    let mut out = Vec::new();
    for q in queries {
        if zero_when_missing(q, &*runner.parser)? {
            let rate =
                call::aggregation(&*runner.parser, q.aggregation_or("count()"))?.func == "rate";
            out.push((
                q.name.clone(),
                if rate { POINT_SECONDS as f64 } else { 1.0 },
            ));
        }
    }
    Ok(out)
}

/// `anomaly._events`: a count-like operand's value for group `g`, 0 when it has none.
fn events(operand: &Operand, g: &str) -> f64 {
    let v = if operand.keys.is_empty() {
        operand.values.get(&String::new())
    } else {
        operand.values.get(&g.to_string())
    };
    match v.copied().flatten() {
        Some(x) if x != 0.0 => x,
        _ => 0.0,
    }
}

/// Field kinds a filter can match a group's label against exactly (`anomaly._LABEL_MATCH_KINDS`).
fn label_match_kind(kind: FieldKind) -> bool {
    matches!(
        kind,
        FieldKind::String | FieldKind::Kind | FieldKind::Status | FieldKind::Attribute
    )
}

/// `anomaly._read_only`: `q` with its filter narrowed to the values the requested groups (`labels`)
/// give its `groupBy` fields.
fn read_only(q: &Query, labels: &[Labels], parser: &dyn Parser) -> Result<Query, Fail> {
    if q.group_by.is_empty()
        || labels.is_empty()
        || labels.iter().any(|lab| {
            q.group_by
                .iter()
                .any(|k| !lab.iter().any(|(lk, _)| lk == k))
        })
    {
        return Ok(q.clone());
    }
    let mut parts: Vec<String> = Vec::new();
    for key in &q.group_by {
        let Ok(field) = resolve(q.signal, key) else {
            continue;
        };
        if label_match_kind(field.kind) {
            let values: BTreeSet<String> = labels
                .iter()
                .filter_map(|lab| lab.iter().find(|(lk, _)| lk == key).map(|(_, v)| v.clone()))
                .collect();
            let node = FilterNode::In {
                key: key.clone(),
                values: values.into_iter().map(Value::Str).collect(),
                negated: false,
            };
            parts.push(print_filter(&node));
        }
    }
    if parts.is_empty() {
        return Ok(q.clone());
    }
    let mut clauses = Vec::with_capacity(parts.len() + 1);
    if let Some(existing) = q.filter_text() {
        clauses.push(format!("({existing})"));
    }
    for p in parts {
        clauses.push(format!("({p})"));
    }
    let text = clauses.join(" AND ");
    match call::filter(parser, &text) {
        Ok(_) => {
            let mut narrowed = q.clone();
            narrowed.filter = Some(text);
            Ok(narrowed)
        }
        Err(Fail::Condition(_)) => Ok(q.clone()),
        Err(other) => Err(other),
    }
}

/// `anomaly.series_with_runner`: the anomaly's per-minute points over the complete minutes in
/// `(start, end]`, reading only what its `on` reads. `groups` are groups known to exist (banded):
/// they read 0 in quiet minutes across the range, as an ungrouped series does; any other group has
/// points from its first row on.
pub async fn series_with_runner(
    runner: &mut Runner,
    doc: &Monitor,
    start: Timestamp,
    end: Timestamp,
    groups: &BTreeSet<String>,
) -> Result<AnomalySeries, Fail> {
    series_with_runner_for_groups(runner, doc, start, end, groups, None).await
}

/// `anomaly.series_with_runner(..., only_groups=only_groups)`: [`series_with_runner`] with optional
/// `only_groups` filtering. When `only_groups` is `Some`, each grouped query's read is narrowed to
/// those groups' values (where the filter language matches labels exactly) and only those groups
/// are returned; `Some(&[])` returns an empty [`AnomalySeries`] without reading ClickHouse.
pub async fn series_with_runner_for_groups(
    runner: &mut Runner,
    doc: &Monitor,
    start: Timestamp,
    end: Timestamp,
    groups: &BTreeSet<String>,
    only_groups: Option<&[String]>,
) -> Result<AnomalySeries, Fail> {
    let Some(leaf) = anomaly_leaf(doc) else {
        return Err(ConditionError::new(
            "the monitor has no anomaly detect",
            "use detect kind \"anomaly\"",
        )
        .into());
    };
    let parser = runner.parser.clone();
    let (queries, formulas) = dependencies(
        &doc.queries,
        &doc.formulas,
        &[leaf.on.as_str()],
        true,
        &*parser,
    )?;
    for q in &queries {
        if let Some(m) = &q.metric {
            if runner.metric_type(&m.metric)? == MetricType::Histogram {
                return Err(ConditionError::new(
                    format!(
                        "query {}: anomaly detection on a histogram metric isn't supported yet",
                        str_repr(&q.name)
                    ),
                    "use a gauge or counter metric, or a traces query with a percentile",
                )
                .into());
            }
        }
    }
    let counts = count_scales(&queries, runner)?;
    let mut out = AnomalySeries {
        points: OMap::new(),
        volumes: if counts.is_empty() {
            None
        } else {
            Some(OMap::new())
        },
        labels: OMap::new(),
        expected_scale: counts
            .iter()
            .find(|(name, _)| *name == leaf.on)
            .map(|(_, scale)| *scale),
    };
    let Some(whole) = minute_span(start, end) else {
        return Ok(out);
    };
    let requested: Option<BTreeSet<String>> = only_groups.map(|gs| gs.iter().cloned().collect());
    if requested.as_ref().is_some_and(BTreeSet::is_empty) {
        return Ok(out);
    }
    let queries = if let Some(req) = &requested {
        let wanted: Vec<Labels> = req.iter().map(|g| parse_group_key(g)).collect();
        let mut narrowed = Vec::with_capacity(queries.len());
        for q in &queries {
            narrowed.push(read_only(q, &wanted, &*parser)?);
        }
        narrowed
    } else {
        queries
    };
    // An IN query('Q') reads Q's group values once, over Q's own monitor window at the range's end.
    let spans = monitor_spans(doc, end)?;
    runner.resolve_semijoins(&doc.queries, &spans).await?;
    let mut reads = BucketReads::default();
    let mut piece_start = whole.start;
    while piece_start < whole.end {
        let piece_end = piece_start
            .plus_micros(HISTORY_CHUNK_SECONDS * MICROS_PER_SECOND)
            .map_or(whole.end, |e| e.min(whole.end));
        let piece = Span {
            start: piece_start,
            end: piece_end,
            lo_inc: true,
            hi_inc: false,
        };
        read_buckets(runner, &queries, piece, POINT_SECONDS, &mut reads).await?;
        piece_start = piece.end;
    }
    for (g, lab) in reads.labels.iter() {
        if requested.as_ref().is_none_or(|req| req.contains(g)) {
            out.labels.insert(g.clone(), lab.clone());
        }
    }
    // An ungrouped series exists from the range's start; grouping ignores an IN query('Q') target's groupBy.
    let (own_queries, _) = dependencies(
        &doc.queries,
        &doc.formulas,
        &[leaf.on.as_str()],
        false,
        &*parser,
    )?;
    let ungrouped = !own_queries.iter().any(|q| !q.group_by.is_empty());
    let mut known: BTreeSet<String> = groups.clone();
    if ungrouped {
        known.insert(String::new());
    }
    let mut first_row: OMap<String, Timestamp> = OMap::new();
    for (_, buckets) in reads.values.iter() {
        for (b, row_groups) in buckets.iter() {
            for g in row_groups.keys() {
                match first_row.get(g) {
                    Some(first) if *first <= *b => {}
                    _ => first_row.insert(g.clone(), *b),
                }
            }
        }
    }
    let count =
        (whole.end.unix_micros() - whole.start.unix_micros()) / (POINT_SECONDS * MICROS_PER_SECOND);
    let mut minutes = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for i in 0..count {
        if let Some(t) = whole
            .start
            .plus_micros(i * POINT_SECONDS * MICROS_PER_SECOND)
        {
            minutes.push(t);
        }
    }
    let quiet: BTreeSet<String> = known.iter().cloned().chain(reads.seen()).collect();
    for (b, operands) in assemble(runner, &queries, &formulas, &reads, &minutes, end, &quiet)? {
        let Some(on) = operands.get(&leaf.on) else {
            return Err(Refusal::invalid(format!("{} wasn't computed", leaf.on)).into());
        };
        let values: Vec<(String, Option<f64>)> = on
            .values
            .iter()
            .filter(|(g, _)| {
                requested.as_ref().is_none_or(|req| req.contains(*g))
                    && (known.contains(*g) || first_row.get(*g).is_some_and(|first| *first <= b))
            })
            .map(|(g, v)| (g.clone(), *v))
            .collect();
        for (g, v) in &values {
            if let Some(v) = v {
                out.points.setdefault(g.clone(), Vec::new());
                if let Some(pts) = out.points.get_mut(g) {
                    pts.push((b, *v));
                }
            }
        }
        if let Some(volumes) = out.volumes.as_mut() {
            for (g, _) in &values {
                let mut best: Option<f64> = None;
                for (c, scale) in &counts {
                    let operand = operands
                        .get(c)
                        .ok_or_else(|| Refusal::invalid(format!("{c} wasn't computed")))?;
                    let x = events(operand, g) * scale;
                    best = Some(match best {
                        Some(m) if x > m => x,
                        Some(m) => m,
                        None => x,
                    });
                }
                volumes.setdefault(g.clone(), Vec::new());
                if let (Some(vols), Some(x)) = (volumes.get_mut(g), best) {
                    vols.push((b, x));
                }
            }
        }
    }
    Ok(out)
}

/// `anomaly.detect_leaf`: one anomaly leaf's decisions and notes from `series`, counting only the
/// points and volumes of the complete minutes in the leaf's last `trigger.within`.
pub fn detect_leaf(
    series: &AnomalySeries,
    leaf: &Anomaly,
    bands: Option<&[AnomalyBand]>,
    now: Timestamp,
) -> (OMap<String, AnomalyDecision>, Vec<Json>) {
    let first = now
        .minus_seconds(leaf.trigger.within.seconds())
        .and_then(|from| minute_span(from, now))
        .map_or(now, |span| span.start);
    let mut points: OMap<String, Vec<(Timestamp, f64)>> = OMap::new();
    for (g, pts) in series.points.iter() {
        let kept: Vec<(Timestamp, f64)> =
            pts.iter().filter(|(b, _)| *b >= first).copied().collect();
        if !kept.is_empty() {
            points.insert(g.clone(), kept);
        }
    }
    let volumes: Option<OMap<String, f64>> = series.volumes.as_ref().map(|vols| {
        vols.iter()
            .map(|(g, v)| {
                let total =
                    crate::pyfmt::py_sum(v.iter().filter(|(b, _)| *b >= first).map(|(_, x)| *x));
                (g.clone(), total)
            })
            .collect()
    });
    detect_anomaly(
        &points,
        bands,
        &leaf.direction,
        leaf.sensitivity,
        leaf.trigger.share,
        now,
        volumes.as_ref(),
        series.expected_scale,
    )
}

// --------------------------------------------------------------------------- sans-IO series runner

/// Options for [`AnomalySeriesRun`], matching `anomaly.anomaly_series`.
#[derive(Clone, Debug)]
pub struct AnomalySeriesOptions {
    pub groups: BTreeSet<String>,
    pub only_groups: Option<Vec<String>>,
    pub empty_count: EmptyCount,
    pub metric_types: Vec<(String, MetricType)>,
    pub cached_metric_types: Option<Vec<(String, LookedUpType)>>,
    pub named_sets: HashMap<String, Vec<String>>,
    pub rollups: Option<crate::rollups::Routing>,
    pub observations: Observations,
}

impl Default for AnomalySeriesOptions {
    fn default() -> Self {
        Self {
            groups: BTreeSet::new(),
            only_groups: None,
            empty_count: EmptyCount::Zero,
            metric_types: Vec::new(),
            cached_metric_types: None,
            named_sets: HashMap::new(),
            rollups: None,
            observations: Observations::default(),
        }
    }
}

/// What an [`AnomalySeriesRun`] wants next, or how it ended.
#[derive(Clone, Debug, PartialEq)]
pub enum AnomalySeriesStep {
    /// Run this ClickHouse read and call [`AnomalySeriesRun::resume`] with its answer.
    NeedRead(ReadRequest),
    /// The completed per-minute [`AnomalySeries`].
    Done(AnomalySeries),
    /// A ClickHouse read failed (`QueryFailed`).
    Failed(String),
    /// Refused before or during the read (`ConditionError`, `Unsupported`, `NoTree`, `Invalid`).
    Refused(Refusal),
}

enum SeriesOutcome {
    Done(AnomalySeries),
    Failed(String),
    Refused(Refusal),
}

type SeriesTask =
    Pin<Box<dyn Future<Output = (SeriesOutcome, Vec<(String, LookedUpType)>)> + Send>>;

/// `anomaly.anomaly_series`, as a sans-IO state machine: [`AnomalySeriesRun::start`], then
/// [`AnomalySeriesRun::resume`] with each ClickHouse read's answer until it finishes.
pub struct AnomalySeriesRun {
    task: Option<SeriesTask>,
    io: Io,
    awaiting: bool,
    looked_up: Vec<(String, LookedUpType)>,
}

impl AnomalySeriesRun {
    pub fn new(
        doc: Monitor,
        start: Timestamp,
        end: Timestamp,
        scope: ReadScope,
        options: AnomalySeriesOptions,
        parser: Arc<dyn Parser>,
    ) -> AnomalySeriesRun {
        let io = Io::default();
        let task: SeriesTask = Box::pin(run_series(
            doc,
            start,
            end,
            scope,
            options,
            parser,
            io.clone(),
        ));
        AnomalySeriesRun {
            task: Some(task),
            io,
            awaiting: false,
            looked_up: Vec::new(),
        }
    }

    pub fn start(&mut self) -> AnomalySeriesStep {
        if self.awaiting {
            return AnomalySeriesStep::Refused(Refusal::invalid(
                "the anomaly series read is waiting for a read's answer: call resume",
            ));
        }
        self.poll()
    }

    pub fn resume(&mut self, outcome: ReadOutcome) -> AnomalySeriesStep {
        if !self.awaiting {
            return AnomalySeriesStep::Refused(Refusal::invalid(
                "no read is waiting for an answer",
            ));
        }
        match self.io.slot.lock() {
            Ok(mut slot) => slot.answer = Some(outcome),
            Err(_) => {
                return AnomalySeriesStep::Refused(Refusal::invalid("the read slot was poisoned"))
            }
        }
        self.awaiting = false;
        self.poll()
    }

    pub fn looked_up_metric_types(&self) -> &[(String, LookedUpType)] {
        &self.looked_up
    }

    fn poll(&mut self) -> AnomalySeriesStep {
        let Some(task) = self.task.as_mut() else {
            return AnomalySeriesStep::Refused(Refusal::invalid(
                "the anomaly series read has finished",
            ));
        };
        let mut cx = Context::from_waker(Waker::noop());
        match task.as_mut().poll(&mut cx) {
            Poll::Ready((outcome, looked_up)) => {
                self.task = None;
                self.looked_up = looked_up;
                match outcome {
                    SeriesOutcome::Done(series) => AnomalySeriesStep::Done(series),
                    SeriesOutcome::Failed(message) => AnomalySeriesStep::Failed(message),
                    SeriesOutcome::Refused(refusal) => AnomalySeriesStep::Refused(refusal),
                }
            }
            Poll::Pending => {
                let pending = match self.io.slot.lock() {
                    Ok(mut slot) => slot.pending.take(),
                    Err(_) => None,
                };
                match pending {
                    Some(request) => {
                        self.awaiting = true;
                        AnomalySeriesStep::NeedRead(request)
                    }
                    None => {
                        self.task = None;
                        AnomalySeriesStep::Refused(Refusal::invalid(
                            "the anomaly series read stopped without asking for a read",
                        ))
                    }
                }
            }
        }
    }
}

fn outcome_of(fail: Fail) -> SeriesOutcome {
    match fail {
        Fail::Condition(e) => SeriesOutcome::Refused(Refusal::Condition(e)),
        Fail::Refused(r) => SeriesOutcome::Refused(r),
        Fail::QueryFailed(message) => SeriesOutcome::Failed(message),
    }
}

async fn run_series(
    doc: Monitor,
    start: Timestamp,
    end: Timestamp,
    scope: ReadScope,
    options: AnomalySeriesOptions,
    parser: Arc<dyn Parser>,
    io: Io,
) -> (SeriesOutcome, Vec<(String, LookedUpType)>) {
    match crate::validate::decode_problems(&doc, &*parser) {
        Ok(problems) if !problems.is_empty() => {
            return (
                SeriesOutcome::Refused(Refusal::Condition(crate::validate::decode_error(
                    &problems,
                ))),
                Vec::new(),
            );
        }
        Ok(_) => {}
        Err(fail) => return (outcome_of(fail), Vec::new()),
    }
    if let Err(fail) = check_condition(&doc, &*parser) {
        return (outcome_of(fail), Vec::new());
    }
    let cached = options
        .cached_metric_types
        .as_ref()
        .map(|c| c.iter().cloned().collect::<HashMap<_, _>>());
    let mut runner = Runner::new(
        scope,
        io,
        &monitor_history_settings(),
        NamedSets {
            members: options.named_sets.clone(),
        },
        options.empty_count,
        &options.metric_types,
        cached,
        parser.clone(),
    );
    if let Observations::Catalog(catalog) = &options.observations {
        runner.set_observations(Some(catalog.clone()));
    }
    runner.routing = options.rollups.clone();

    let names: Vec<String> = doc
        .queries
        .iter()
        .filter_map(|q| q.metric.as_ref().map(|m| m.metric.clone()))
        .collect();
    let mut series_metrics = HashSet::new();
    if let Some(leaf) = anomaly_leaf(&doc) {
        if let Ok((dep_queries, _)) = dependencies(
            &doc.queries,
            &doc.formulas,
            &[leaf.on.as_str()],
            true,
            &*parser,
        ) {
            series_metrics.extend(
                dep_queries
                    .iter()
                    .filter_map(|q| q.metric.as_ref().map(|m| m.metric.clone())),
            );
        }
    }
    let fits = Fits {
        metrics: doc
            .queries
            .iter()
            .filter_map(|q| q.metric.clone())
            .collect(),
        series: series_metrics,
    };
    if let Err(fail) = runner.resolve_metric_types(&names, &fits).await {
        return (outcome_of(fail), runner.looked_up);
    }
    let outcome = match series_with_runner_for_groups(
        &mut runner,
        &doc,
        start,
        end,
        &options.groups,
        options.only_groups.as_deref(),
    )
    .await
    {
        Ok(series) => SeriesOutcome::Done(series),
        Err(fail) => outcome_of(fail),
    };
    (outcome, runner.looked_up)
}
