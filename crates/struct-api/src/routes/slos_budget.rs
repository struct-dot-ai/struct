//! An SLO's numbers, from the two counts per step its reads return: what it counts (`total`) and
//! the bad ones (`bad`). A step without a counted request reads 0.
//!
//! For a target T and a window W ending `asOf`:
//!
//! - allowed share `a = 1 - T / 100`; the budget `allowedBad = a x total`;
//! - attained `100 x (1 - bad / total)`; budget left `100 x (1 - bad / allowedBad)`;
//! - burn over a span `(bad / total) / a`: 1 uses exactly the budget over the window;
//! - the budget series: after each step, the budget left of the whole window's budget, counting
//!   the bad requests up to that step's end (none before the first counted request).
//!
//! Raw spans are kept 30 days; only the hourly span rollup keeps older ones. So a 90-day window
//! starts on the hour ([`window_start`]).

use chrono::{DateTime, TimeDelta, Utc};
use struct_ql::pyfmt::py_round;

use super::slos_burn::{BurnAlert, Indicator, FAST, SLOW};

/// How long raw spans are kept.
pub(crate) const RAW_RETENTION_DAYS: i64 = 30;
/// The longest a whole read of an SLO's counts may take.
pub(crate) const READ_SECONDS: f64 = 20.0;
/// The longest the rollup catalog's read may take before a read goes on without rollups.
pub(crate) const CATALOG_SECONDS: f64 = 5.0;
/// How far back a preview reads.
pub(crate) const PREVIEW_DAYS: i64 = 7;
/// The width of a preview's chart points.
pub(crate) const PREVIEW_POINT_SECONDS: i64 = 2 * 3600;
/// The burn's step.
pub(crate) const BURN_STEP: (&str, i64) = ("5m", 300);
/// Why a read that would take old time from raw spans is not answered.
pub(crate) const OLDER_UNREAD: &str =
    "The requests older than 30 days could not be read: only the \
     hourly span rollup keeps them, and it could not serve this window.";

/// `(step start, total, bad)`.
pub(crate) type Step = (DateTime<Utc>, i64, i64);

/// The window's steps: 84 or 90 points, each a whole number of the hourly rollup's buckets.
pub(crate) fn window_step(window_days: i64) -> (&'static str, i64) {
    match window_days {
        7 => ("2h", 2 * 3600),
        90 => ("1d", 86400),
        _ => ("8h", 8 * 3600),
    }
}

/// `at` down to a whole `seconds` since the epoch, its fraction of a second dropped.
pub(crate) fn floor_to(at: DateTime<Utc>, seconds: i64) -> DateTime<Utc> {
    let stamp = at.timestamp();
    DateTime::from_timestamp(stamp - stamp.rem_euclid(seconds), 0).unwrap_or(at)
}

/// Where a window of `window_days` ending at `end` starts. Past raw retention only the hourly
/// rollup keeps spans, so a longer window starts at its first whole hour: the part hour before it is
/// kept nowhere.
pub(crate) fn window_start(end: DateTime<Utc>, window_days: i64) -> DateTime<Utc> {
    let start = end - TimeDelta::days(window_days);
    if window_days > RAW_RETENTION_DAYS && floor_to(start, 3600) != start {
        return floor_to(start, 3600) + TimeDelta::hours(1);
    }
    start
}

/// `(bad / total) / allowed_share`; none when nothing was counted.
pub(crate) fn burn(bad: i64, total: i64, allowed_share: f64) -> Option<f64> {
    if total <= 0 || allowed_share <= 0.0 {
        return None;
    }
    Some((bad as f64 / total as f64) / allowed_share)
}

/// The window's numbers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Numbers {
    pub total: i64,
    pub bad: i64,
    pub allowed_bad: f64,
    pub attained_percent: Option<f64>,
    pub budget_left_percent: Option<f64>,
}

pub(crate) fn numbers(total: i64, bad: i64, allowed_share: f64) -> Numbers {
    let allowed = allowed_share * total as f64;
    Numbers {
        total,
        bad,
        allowed_bad: allowed,
        attained_percent: (total > 0).then(|| 100.0 * (1.0 - bad as f64 / total as f64)),
        budget_left_percent: (allowed > 0.0).then(|| 100.0 * (1.0 - bad as f64 / allowed)),
    }
}

/// At the last hour's burn, how long until the budget left is used; none when it would not run
/// out. A pace, not a forecast: it takes the requests to keep coming at the window's average rate
/// (a burn of 1 uses the whole budget in exactly one window) and the bad share to stay at the last
/// hour's, and leaves out the budget that comes back as old requests leave the rolling window.
pub(crate) fn exhausted_in(
    budget_left_percent: Option<f64>,
    burn_1h: Option<f64>,
    window_days: i64,
) -> Option<i64> {
    let (left, burn) = (budget_left_percent?, burn_1h?);
    if left <= 0.0 || burn <= 1.0 {
        return None;
    }
    Some((left / 100.0 * window_days as f64 * 86400.0 / burn) as i64)
}

/// After each step, the budget left of the window's budget (none before the first counted
/// request), at the step's end or the window's, whichever is first.
pub(crate) fn budget_series(
    steps: &[Step],
    width_seconds: i64,
    end: DateTime<Utc>,
    allowed_bad: f64,
) -> Vec<(DateTime<Utc>, Option<f64>)> {
    let mut seen = false;
    let mut bad_so_far = 0i64;
    steps
        .iter()
        .map(|(at, total, bad)| {
            seen = seen || *total > 0;
            bad_so_far += bad;
            let value = (seen && allowed_bad > 0.0)
                .then(|| 100.0 * (1.0 - bad_so_far as f64 / allowed_bad));
            ((*at + TimeDelta::seconds(width_seconds)).min(end), value)
        })
        .collect()
}

/// Where the first step with a counted request starts.
pub(crate) fn first_counted(steps: &[Step]) -> Option<DateTime<Utc>> {
    steps
        .iter()
        .find(|(_, total, _)| *total > 0)
        .map(|(at, _, _)| *at)
}

/// `(total, bad)` of the `size` steps ending at `index`.
pub(crate) fn rolling(steps: &[Step], index: usize, size: usize) -> (i64, i64) {
    let low = (index + 1).saturating_sub(size);
    steps[low..=index]
        .iter()
        .fold((0, 0), |(total, bad), step| (total + step.1, bad + step.2))
}

/// The 1 h and 6 h burn at the end of the 5-minute step `index`.
pub(crate) fn burns_at(
    steps: &[Step],
    index: usize,
    allowed_share: f64,
) -> (Option<f64>, Option<f64>) {
    let hour = rolling(steps, index, (FAST.long_seconds / 300) as usize);
    let six = rolling(steps, index, (SLOW.long_seconds / 300) as usize);
    (
        burn(hour.1, hour.0, allowed_share),
        burn(six.1, six.0, allowed_share),
    )
}

/// One point of a burn chart.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BurnPoint {
    pub at: DateTime<Utc>,
    pub burn_1h: Option<f64>,
    pub burn_6h: Option<f64>,
}

/// The last 72 points of 5-minute steps: the 1 h and 6 h burn at the end of each.
pub(crate) fn burn_series(steps: &[Step], allowed_share: f64) -> Vec<BurnPoint> {
    (steps.len().saturating_sub(72)..steps.len())
        .map(|index| {
            let (burn_1h, burn_6h) = burns_at(steps, index, allowed_share);
            BurnPoint {
                at: steps[index].0 + TimeDelta::seconds(BURN_STEP.1),
                burn_1h,
                burn_6h,
            }
        })
        .collect()
}

/// When an alert would have fired.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Firing {
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub peak_burn: f64,
}

/// One alert checked from step `first` as often as its monitor checks: at the end of every
/// 5-minute step, or every whole hour for a latency SLO's slow alert, its two windows ending there.
/// The steps are `[b, b + 5 min)`, so the check at `t` counts `[t - w, t)` of each window `w`.
fn alert_firings(
    steps: &[Step],
    first: usize,
    allowed_share: f64,
    indicator: Indicator,
    alert: &BurnAlert,
) -> Vec<Firing> {
    let long_size = (alert.long_seconds / 300) as usize;
    let short_size = (alert.short_seconds / 300) as usize;
    let cadence = alert.cadence_seconds(indicator);
    let mut found = Vec::new();
    let mut started: Option<DateTime<Utc>> = None;
    let mut peak = 0.0f64;
    let round = |peak: f64| py_round(peak, 3).unwrap_or(peak);
    for index in first..steps.len() {
        let at = steps[index].0 + TimeDelta::seconds(300);
        if at.timestamp().rem_euclid(cadence) != 0 {
            continue;
        }
        let short = rolling(steps, index, short_size);
        let long = rolling(steps, index, long_size);
        let short = burn(short.1, short.0, allowed_share);
        let long = burn(long.1, long.0, allowed_share);
        let on = matches!((short, long), (Some(s), Some(l)) if s > alert.rate && l > alert.rate);
        if on {
            if started.is_none() {
                started = Some(at);
                peak = 0.0;
            }
            let value = long.unwrap_or(0.0);
            if value > peak {
                peak = value;
            }
        } else if let Some(start) = started.take() {
            found.push(Firing {
                started_at: start,
                ended_at: Some(at),
                peak_burn: round(peak),
            });
        }
    }
    if let Some(start) = started {
        found.push(Firing {
            started_at: start,
            ended_at: None,
            peak_burn: round(peak),
        });
    }
    found
}

/// What a preview answers from its 5-minute steps.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PreviewNumbers {
    pub total: i64,
    pub bad: i64,
    pub attained_percent: Option<f64>,
    pub points: Vec<BurnPoint>,
    pub fast_firings: Vec<Firing>,
    pub slow_firings: Vec<Firing>,
}

/// Both alerts run over the steps from `first` (the steps before it are the slow alert's long
/// window), with 2-hour chart points of the highest 1 h and 6 h burn in each.
pub(crate) fn preview_numbers(
    steps: &[Step],
    first: usize,
    allowed_share: f64,
    indicator: Indicator,
) -> PreviewNumbers {
    let counted = &steps[first.min(steps.len())..];
    let total: i64 = counted.iter().map(|s| s.1).sum();
    let bad: i64 = counted.iter().map(|s| s.2).sum();
    let per_point = (PREVIEW_POINT_SECONDS / BURN_STEP.1) as usize;
    let mut points = Vec::new();
    let mut start = first;
    while start < steps.len() {
        let stop = (start + per_point).min(steps.len());
        let mut ones: Vec<f64> = Vec::new();
        let mut sixes: Vec<f64> = Vec::new();
        for index in start..stop {
            let (one_hour, six_hours) = burns_at(steps, index, allowed_share);
            ones.extend(one_hour);
            sixes.extend(six_hours);
        }
        let highest = |values: &[f64]| {
            values
                .iter()
                .copied()
                .reduce(|a, b| if b > a { b } else { a })
        };
        points.push(BurnPoint {
            at: steps[stop - 1].0 + TimeDelta::seconds(BURN_STEP.1),
            burn_1h: highest(&ones),
            burn_6h: highest(&sixes),
        });
        start += per_point;
    }
    PreviewNumbers {
        total,
        bad,
        attained_percent: numbers(total, bad, allowed_share).attained_percent,
        points,
        fast_firings: alert_firings(steps, first, allowed_share, indicator, &FAST),
        slow_firings: alert_firings(steps, first, allowed_share, indicator, &SLOW),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        at("2026-12-08T12:00:00Z")
    }

    fn five() -> TimeDelta {
        TimeDelta::minutes(5)
    }

    /// `(total, bad)` per 5-minute bucket from `counts(bucket start)`, summed into steps of
    /// `width` over `[start, end)`: what the rollups answer for the SLO's two counts.
    fn steps_of(
        counts: &dyn Fn(DateTime<Utc>) -> (i64, i64),
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        width: i64,
    ) -> Vec<Step> {
        let mut out = Vec::new();
        let mut step = floor_to(start, width);
        while step < end {
            let (mut total, mut bad) = (0, 0);
            let mut bucket = step.max(start);
            while bucket < (step + TimeDelta::seconds(width)).min(end) {
                let (t, b) = counts(bucket);
                total += t;
                bad += b;
                bucket += five();
            }
            out.push((step, total, bad));
            step += TimeDelta::seconds(width);
        }
        out
    }

    fn approx(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() <= 1e-6 * expected.abs().max(1e-12)
    }

    #[test]
    fn budget_and_burn_are_the_hand_computed_values() {
        // 100 requests every 5 minutes for 30 days; 2 bad in every 5 minutes of the window's day 10
        // and 30 bad in every 5 minutes of its last hour. Target 99.9%: 864,000 counted, 576 + 360 =
        // 936 bad, 864 allowed.
        let start = now() - TimeDelta::days(30);
        let day_ten = (start + TimeDelta::days(10), start + TimeDelta::days(11));
        let counts = |at: DateTime<Utc>| {
            if at >= now() - TimeDelta::hours(1) {
                (100, 30)
            } else if day_ten.0 <= at && at < day_ten.1 {
                (100, 2)
            } else {
                (100, 0)
            }
        };
        assert_eq!(window_start(now(), 30), start);
        let (_, width) = window_step(30);
        let steps = steps_of(&counts, start, now(), width);
        let total: i64 = steps.iter().map(|s| s.1).sum();
        let bad: i64 = steps.iter().map(|s| s.2).sum();
        let counted = numbers(total, bad, 0.001);
        assert_eq!((counted.total, counted.bad), (864_000, 936));
        assert!(approx(counted.allowed_bad, 864.0));
        assert!(approx(
            counted.attained_percent.unwrap(),
            100.0 * (1.0 - 936.0 / 864_000.0)
        ));
        let left = counted.budget_left_percent.unwrap();
        assert!(approx(left, 100.0 * (1.0 - 936.0 / 864.0)));
        let burn_end = floor_to(now(), BURN_STEP.1);
        let burn_steps = steps_of(
            &counts,
            burn_end - TimeDelta::hours(12),
            burn_end,
            BURN_STEP.1,
        );
        let (one_hour, six_hours) = burns_at(&burn_steps, burn_steps.len() - 1, 0.001);
        assert!(approx(one_hour.unwrap(), (360.0 / 1_200.0) / 0.001));
        assert!(approx(six_hours.unwrap(), (360.0 / 7_200.0) / 0.001));
        assert_eq!(exhausted_in(Some(left), one_hour, 30), None);
        // 8-hour steps, a part step at each end: 91 points. The budget falls on day 10 and again in
        // the last hour.
        let series = budget_series(&steps, width, now(), counted.allowed_bad);
        assert_eq!(series.len(), 91);
        assert_eq!(
            (series[0].0, series[90].0),
            (start + TimeDelta::hours(4), now())
        );
        assert!(approx(series[29].1.unwrap(), 100.0));
        let after_day_ten = 100.0 * (1.0 - 576.0 / 864.0);
        assert!(
            approx(series[33].1.unwrap(), after_day_ten)
                && approx(series[89].1.unwrap(), after_day_ten)
        );
        assert!(approx(series[90].1.unwrap(), left));
        assert_eq!(
            first_counted(&steps).map(|first| first.max(start)),
            Some(start)
        );
        let burns = burn_series(&burn_steps, 0.001);
        assert_eq!((burns.len(), burns[71].at), (72, now()));
        assert!(
            approx(burns[71].burn_1h.unwrap(), 300.0) && approx(burns[71].burn_6h.unwrap(), 50.0)
        );
    }

    #[test]
    fn with_budget_left_the_last_hour_s_burn_says_when_it_would_run_out() {
        // 1,000 requests every 5 minutes for 7 days; 1 bad in every 5 minutes of the last hour.
        let counts = |at: DateTime<Utc>| (1000, i64::from(at >= now() - TimeDelta::hours(1)));
        let start = window_start(now(), 7);
        let steps = steps_of(&counts, start, now(), window_step(7).1);
        let total: i64 = steps.iter().map(|s| s.1).sum();
        let bad: i64 = steps.iter().map(|s| s.2).sum();
        let counted = numbers(total, bad, 0.01);
        let allowed = 0.01 * 7.0 * 288.0 * 1000.0;
        assert!(approx(
            counted.budget_left_percent.unwrap(),
            100.0 * (1.0 - 12.0 / allowed)
        ));
        let burn_end = floor_to(now(), BURN_STEP.1);
        let burn_steps = steps_of(
            &counts,
            burn_end - TimeDelta::hours(6),
            burn_end,
            BURN_STEP.1,
        );
        let (one_hour, _) = burns_at(&burn_steps, burn_steps.len() - 1, 0.01);
        // 0.1x: slower than the budget allows, so it never runs out.
        assert!(approx(one_hour.unwrap(), (12.0 / 12_000.0) / 0.01));
        assert_eq!(exhausted_in(counted.budget_left_percent, one_hour, 7), None);
        assert!((FAST.budget_percent(7) - 14.4 * 3600.0 / (7.0 * 86400.0) * 100.0).abs() <= 0.001);
        // Burning 10x with half left: half the window, ten times as fast.
        assert_eq!(
            exhausted_in(Some(50.0), Some(10.0), 7),
            Some((0.5 * 7.0 * 86400.0 / 10.0) as i64)
        );
    }

    #[test]
    fn a_preview_runs_both_alerts_over_the_last_seven_days_of_a_draft() {
        // 100 requests every 5 minutes; 50 of them bad in every 5 minutes from 30 h to 28 h ago.
        let burst = (now() - TimeDelta::hours(30), now() - TimeDelta::hours(28));
        let counts = |at: DateTime<Utc>| (100, if burst.0 <= at && at < burst.1 { 50 } else { 0 });
        let until = floor_to(now(), BURN_STEP.1);
        let since = until - TimeDelta::days(PREVIEW_DAYS);
        let lookback = SLOW.long_seconds;
        let steps = steps_of(
            &counts,
            since - TimeDelta::seconds(lookback),
            until,
            BURN_STEP.1,
        );
        let first = (lookback / BURN_STEP.1) as usize;
        let preview = preview_numbers(&steps, first, 0.001, Indicator::Availability);
        assert_eq!((preview.total, preview.bad), (201_600, 1_200));
        assert!(approx(
            preview.attained_percent.unwrap(),
            100.0 * (1.0 - 1_200.0 / 201_600.0)
        ));
        let highest = preview
            .points
            .iter()
            .filter_map(|p| p.burn_1h)
            .fold(0.0, f64::max);
        assert_eq!(preview.points.len(), 84);
        assert!(approx(highest, 500.0));
        // Fast: from the first bad 5 minutes (500x over 5 min, 41.7x over 1 h) until a clean 5 minutes.
        assert_eq!(
            preview.fast_firings,
            [Firing {
                started_at: burst.0 + five(),
                ended_at: Some(burst.1 + five()),
                peak_burn: 500.0
            }]
        );
        // Slow: 6 h passes 6x at once (50 of 7,200: 6.9x); it ends when the last 30 minutes are clean.
        let slow: Vec<_> = preview
            .slow_firings
            .iter()
            .map(|f| (f.started_at, f.ended_at))
            .collect();
        assert_eq!(
            slow,
            [(burst.0 + five(), Some(burst.1 + TimeDelta::minutes(30)))]
        );
    }

    #[test]
    fn a_latency_slo_s_slow_alert_is_previewed_every_whole_hour_as_its_monitor_checks() {
        // 50 of 100 requests bad in every 5 minutes from 10:05 to 10:25, then none: by the 11:00
        // check the slow alert's last 30 minutes are clean, so checked every hour it never fires;
        // checked every 5 minutes, an availability SLO's fires from 10:10 to 10:55.
        let burst = (
            now() - TimeDelta::hours(26) + five(),
            now() - TimeDelta::hours(26) + five() * 5,
        );
        let counts = |at: DateTime<Utc>| (100, if burst.0 <= at && at < burst.1 { 50 } else { 0 });
        let until = floor_to(now(), BURN_STEP.1);
        let since = until - TimeDelta::days(PREVIEW_DAYS);
        let steps = steps_of(
            &counts,
            since - TimeDelta::seconds(SLOW.long_seconds),
            until,
            BURN_STEP.1,
        );
        let first = (SLOW.long_seconds / BURN_STEP.1) as usize;
        let latency = preview_numbers(&steps, first, 0.001, Indicator::Latency);
        let plain = preview_numbers(&steps, first, 0.001, Indicator::Availability);
        assert_eq!(latency.slow_firings, []);
        let spans = |firings: &[Firing]| -> Vec<_> {
            firings.iter().map(|f| (f.started_at, f.ended_at)).collect()
        };
        assert_eq!(
            spans(&plain.slow_firings),
            [(burst.0 + five(), Some(burst.1 + TimeDelta::minutes(30)))]
        );
        assert_eq!(spans(&latency.fast_firings), spans(&plain.fast_firings));
        assert_eq!(
            spans(&plain.fast_firings),
            [(burst.0 + five(), Some(burst.1 + five()))]
        );
        assert_eq!(latency.points, plain.points);
    }

    #[test]
    fn a_90_day_window_starts_at_its_first_whole_hour() {
        let end = now() + TimeDelta::minutes(7);
        assert_eq!(
            window_start(end, 90),
            now() - TimeDelta::days(90) + TimeDelta::hours(1)
        );
        assert_eq!(window_start(end, 30), end - TimeDelta::days(30));
        assert_eq!(window_start(now(), 90), now() - TimeDelta::days(90));
        assert_eq!(
            floor_to(at("2026-12-08T12:07:59.9Z"), 60),
            at("2026-12-08T12:07:00Z")
        );
    }

    #[test]
    fn nothing_counted_reads_no_numbers() {
        let none = numbers(0, 0, 0.001);
        assert_eq!(
            (none.attained_percent, none.budget_left_percent),
            (None, None)
        );
        assert_eq!(burn(0, 0, 0.001), None);
        assert_eq!(exhausted_in(Some(-1.0), Some(5.0), 30), None);
        assert_eq!(exhausted_in(None, Some(5.0), 30), None);
        let steps = [(now(), 0, 0), (now() + five(), 10, 1)];
        assert_eq!(
            budget_series(&steps, 300, now() + five() * 2, 0.01)[0].1,
            None
        );
        assert_eq!(first_counted(&steps), Some(now() + five()));
    }
}
