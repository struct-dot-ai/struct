//! The chart on an "unusual for this time" card: the value against its learned band.
//!
//! [`render_band`] returns a [`ChartSpec`] with the drawing operations in Pillow order.
//! See [`crate::chart_layout`] for the responsibilities of the renderer.
//!
//! The band is shaded first: the stored band at the monitor's sensitivity (`center ± k × spread`)
//! for each hour-of-week slot, flat within an hour and eased into the next hour's band over the 20
//! minutes around the hour ([`band_at`]). Its label ("normal for this time of week", or "normal over
//! the last day" for a young monitor) sits above the band, else below it, else at the top of the
//! plot, else is left out. Its current edges are printed at its right end ([`edge_label_ys`]). The
//! value's line is drawn smooth over it, the firing is marked "fired", and unless the monitor fires
//! below its band, the highest point is captioned.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};

use crate::chart_layout::{
    self as layout, in_range, later, most, seconds, Axes, Canvas, ChartSpec, Marks, Measure, Path,
    Point, Rect, Rgba, TimeMarker, AA, BG, CAPTION_SIZE, FIRING_MARKER, HEIGHT, LABEL_GAP,
    LABEL_SIZE, OUTPUT_SCALE, PAD_X, PLOT_BOTTOM, PLOT_TOP, WIDTH,
};
use crate::py;

/// The band's shade.
pub const BAND_FILL: Rgba = [44, 58, 78, 255];
/// The band's label and its edges' numbers.
pub const BAND_EDGE: Rgba = [122, 148, 184, 255];
/// The band's edges.
pub const BAND_EDGE_SOFT: Rgba = [84, 104, 132, 255];
/// The minutes either side of an hour over which one hour's band eases into the next.
pub const EASE_MINUTES: f64 = 10.0;

/// The most samples a band is computed at: one a minute across the window, both ends included
/// ([`band_samples`]). Python would go on for minutes and gigabytes past this (32 years of minutes);
/// a card's window is hours.
const MOST_SAMPLES: i64 = 16_777_216;

/// A monitor's learned bands: an hour-of-week slot (hours since Monday 00:00 UTC, 0 to 167) to its
/// `(center, spread)`.
pub type Slots = BTreeMap<i64, (f64, f64)>;

/// The samples [`render_band`] takes between `start` and `end`: one a minute from `start` while not
/// past `end`, so a window of `w` minutes takes `trunc(w) + 1`, and one that ends before it starts
/// takes none. Counted before the band is sampled.
// Cannot overflow: chrono's dates span about 5.2 × 10^5 years, under 2^39 minutes.
#[allow(clippy::arithmetic_side_effects)]
fn band_samples(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    if end < start {
        return 0;
    }
    end.signed_duration_since(start).num_minutes() + 1
}

/// `hour_of_week(t)`: the slot of `t`.
// Cannot overflow: a weekday is below 7 and an hour below 24.
#[allow(clippy::arithmetic_side_effects)]
fn hour_of_week(t: DateTime<Utc>) -> i64 {
    i64::from(t.weekday().num_days_from_monday()) * 24 + i64::from(t.hour())
}

/// `band_at(t, slots, sensitivity)`: the band at `t`, `(low, high)`: its hour's
/// `center ∓ sensitivity × spread`, and within [`EASE_MINUTES`] of an hour, that hour's band eased
/// into the band of the hour before it (smoothstep), when both have one. `Some(None)` when `t`'s hour
/// has no band. `None` where Python raises: an hour or a minute past the years 1 to 9999
/// (`OverflowError`).
///
/// `t` is an instant, and its hour is UTC's: the chart passes UTC times. (Python floors the hour on
/// the clock of the datetime it is given.)
pub fn band_at(t: DateTime<Utc>, slots: &Slots, sensitivity: f64) -> Option<Option<(f64, f64)>> {
    let edges = |at: DateTime<Utc>| {
        slots
            .get(&hour_of_week(at))
            .map(|&(center, spread)| (center - sensitivity * spread, center + sensitivity * spread))
    };
    let here = edges(t);
    let hour = t.with_minute(0)?.with_second(0)?.with_nanosecond(0)?;
    let next = later(hour, TimeDelta::hours(1))?;
    for boundary in [hour, next] {
        let gap = seconds(t.signed_duration_since(boundary)) / 60.0;
        if (-EASE_MINUTES..=EASE_MINUTES).contains(&gap) {
            let before = edges(later(boundary, TimeDelta::minutes(-1))?);
            let after = edges(boundary);
            let (Some(before), Some(after)) = (before, after) else {
                return Some(here);
            };
            let u = (gap + EASE_MINUTES) / (2.0 * EASE_MINUTES);
            let s = u * u * (3.0 - 2.0 * u);
            return Some(Some((
                before.0 + (after.0 - before.0) * s,
                before.1 + (after.1 - before.1) * s,
            )));
        }
    }
    Some(here)
}

/// `edge_label_ys(high_y, low_y, height, top=..., bottom=...)`: the vertical centres of the band's
/// high and low edge numbers: on their edges, pushed apart to `height` and the label gap when closer,
/// then kept below `top` and above `bottom`.
pub fn edge_label_ys(high_y: f64, low_y: f64, height: f64, top: f64, bottom: f64) -> (f64, f64) {
    let need = height + LABEL_GAP * AA;
    let (mut high_y, mut low_y) = (high_y, low_y);
    if low_y - high_y < need {
        let middle = (high_y + low_y) / 2.0;
        (high_y, low_y) = (middle - need / 2.0, middle + need / 2.0);
    }
    let half = height / 2.0;
    if high_y - half < top {
        (high_y, low_y) = (top + half, top + half + most(need, low_y - high_y));
    }
    if low_y + half > bottom {
        (low_y, high_y) = (bottom - half, bottom - half - most(need, low_y - high_y));
    }
    (high_y, low_y)
}

/// What [`render_band`] draws: `render_band_png`'s arguments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band<'a> {
    /// The series' samples, `(time, value)`, in any order; those outside the window are left out.
    pub points: &'a [(DateTime<Utc>, f64)],
    pub slots: &'a Slots,
    /// How many spreads from the center the band reaches.
    pub sensitivity: f64,
    /// `seasonal`, or another model (a young monitor's): only what the band's label says.
    pub model: &'a str,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// When the monitor fired: marked "fired".
    pub fired_at: Option<DateTime<Utc>>,
    /// The chart's title.
    pub monitor_name: &'a str,
    /// Which way the monitor fires: `below` leaves the highest point uncaptioned.
    pub direction: &'a str,
    /// Whether the band's low edge stops at 0 (a quantity that can't be negative).
    pub clamp_low: bool,
    /// What every value is multiplied by (100 for a ratio shown as a percentage).
    pub scale: f64,
    /// The zone the time axis is labelled in.
    pub time_zone: Option<&'a str>,
    /// The series' colour (the monitor's severity), else [`layout::ORANGE`].
    pub line_color: Option<Rgba>,
}

/// `render_band_png(...)`: the chart, `Some(None)` for fewer than two points in the window (Python
/// returns `None`), and `None` where Python raises (it does not catch): a time outside the years 1 to
/// 9999, a value range that collapses, a value or an edge that is not a number where a label prints
/// it, and what [`layout::Marks`] refuses. Also `None`, before the band is sampled, for a window of
/// more than 2^24 samples (`MOST_SAMPLES`: 2^24 minutes or longer), which Python would compute for
/// minutes.
pub fn render_band(chart: &Band<'_>, measure: &dyn Measure) -> Option<Option<ChartSpec>> {
    let scale = chart.scale;
    let mut points = Vec::new();
    for &(at, value) in chart.points {
        if chart.window_start <= at && at <= chart.window_end {
            points.push((in_range(at)?, value * scale));
        }
    }
    // sorted() of (time, value) pairs: by time, then by value.
    let points = layout::sorted_by(
        points,
        |a, b| {
            if a.0 != b.0 {
                a.0 < b.0
            } else {
                a.1 < b.1
            }
        },
    );
    if points.len() < 2 {
        return Some(None);
    }
    let (start, end) = (in_range(chart.window_start)?, in_range(chart.window_end)?);
    if band_samples(start, end) > MOST_SAMPLES {
        return None;
    }
    let scaled: Slots = chart
        .slots
        .iter()
        .map(|(&slot, &(center, spread))| (slot, (center * scale, spread * scale)))
        .collect();
    let mut bands: Vec<(DateTime<Utc>, f64, f64)> = Vec::new();
    let mut t = start;
    while t <= end {
        if let Some((low, high)) = band_at(t, &scaled, chart.sensitivity)? {
            let low = if chart.clamp_low { most(0.0, low) } else { low };
            bands.push((t, low, high));
        }
        t = later(t, TimeDelta::minutes(1))?;
    }
    let values: Vec<f64> = points.iter().map(|p| p.1).collect();
    let mut bounded = values.clone();
    for &(_, low, high) in &bands {
        bounded.extend([low, high]);
    }
    let (floor, ceiling) = layout::value_bounds(&bounded, None);
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X) * AA);
    let span = seconds(end.signed_duration_since(start));
    let span = if span == 0.0 { 1.0 } else { span }; // `or 1.0`
    let x =
        |at: DateTime<Utc>| left + seconds(at.signed_duration_since(start)) / span * (right - left);
    let y = |value: f64| layout::y_for(value, floor, ceiling, PLOT_TOP, PLOT_BOTTOM);

    let mut marks = Marks::new();
    let mut taken: Vec<Rect> = Vec::new();
    // The band goes down first: on this canvas a mark replaces what is under it.
    let upper = bands
        .iter()
        .map(|&(at, _, high)| Some((x(at), y(high)?)))
        .collect::<Option<Vec<Point>>>()?;
    let lower = bands
        .iter()
        .map(|&(at, low, _)| Some((x(at), y(low)?)))
        .collect::<Option<Vec<Point>>>()?;
    if upper.len() >= 2 {
        let outline: Vec<Point> = upper.iter().chain(lower.iter().rev()).copied().collect();
        marks.polygon(Path::Points(outline), BAND_FILL)?;
        for edge in [&upper, &lower] {
            marks.line(
                Path::Points(edge.clone()),
                BAND_EDGE_SOFT,
                layout::STROKE,
                true,
            )?;
        }
    }
    layout::draw_axes(
        &mut marks,
        &Axes {
            floor,
            ceiling,
            series_max: py::max(&values)?,
            window: Some((start, end)),
            plot_top: PLOT_TOP,
            plot_bottom: PLOT_BOTTOM,
            time_labels: true,
            threshold: None,
            time_zone: chart.time_zone,
        },
        measure,
    )?;
    if let Some(title) =
        layout::draw_monitor_label(&mut marks, chart.monitor_name, PLOT_TOP, measure)?
    {
        taken.push(title);
    }
    if let (Some(&upper_end), Some(&lower_end), Some(&(_, low, high)), Some(&(lx, _))) =
        (upper.last(), lower.last(), bands.last(), upper.first())
    {
        if upper.len() >= 2 {
            edge_labels(
                &mut marks,
                upper_end,
                lower_end,
                (high, low),
                &mut taken,
                measure,
            )?;
            let label = if chart.model == "seasonal" {
                "normal for this time of week"
            } else {
                "normal over the last day"
            };
            let ink = measure.ink(label, LABEL_SIZE);
            let height = ink.height();
            // The label spans about the first quarter of the band.
            let reach = (upper.len() / 4).max(1);
            let highest = py::min(&upper.iter().take(reach).map(|p| p.1).collect::<Vec<f64>>())?;
            let lowest = py::max(&lower.iter().take(reach).map(|p| p.1).collect::<Vec<f64>>())?;
            let lx = lx + 6.0 * AA;
            let spot = layout::place_label(
                label,
                LABEL_SIZE,
                &[
                    (lx, highest - height - 5.0 * AA - ink.top),
                    (lx, lowest + 5.0 * AA - ink.top),
                    (lx, PLOT_TOP * AA + 20.0 * AA - ink.top),
                ],
                &mut taken,
                PLOT_BOTTOM,
                measure,
            );
            if let Some((sx, sy, _)) = spot {
                marks.text((sx, sy), label, BAND_EDGE, LABEL_SIZE)?;
            }
        }
    }
    let anchors = points
        .iter()
        .map(|&(at, value)| Some((x(at), y(value)?)))
        .collect::<Option<Vec<Point>>>()?;
    let curve = layout::smooth_path(&anchors)?;
    let mut peak = None;
    if chart.direction != "below" {
        let label = layout::format_plot_number(py::max(&values)?)?;
        peak = layout::peak_label_layout(&anchors, &label, PLOT_TOP, &taken, measure);
        if let Some(peak) = &peak {
            taken.push(peak.area);
        }
    }
    if chart.fired_at.is_some() {
        let lines: [&[Point]; 1] = [&curve];
        layout::draw_time_marker(
            &mut marks,
            &TimeMarker {
                at: chart.fired_at,
                label: "fired",
                ink: FIRING_MARKER,
                window: Some((start, end)),
                plot_top: PLOT_TOP,
                plot_bottom: PLOT_BOTTOM,
            },
            &mut taken,
            &lines,
            measure,
        )?;
    }
    layout::draw_line(&mut marks, Path::smooth(anchors), chart.line_color)?;
    if let Some(peak) = peak {
        marks.text(
            (peak.x, peak.y),
            &peak.text,
            layout::peak_color(chart.line_color),
            CAPTION_SIZE,
        )?;
    }
    Some(Some(ChartSpec {
        canvas: Canvas {
            size: [(WIDTH * AA) as u32, (HEIGHT * AA) as u32],
            background: BG,
            output: const { [WIDTH as u32 * OUTPUT_SCALE, HEIGHT as u32 * OUTPUT_SCALE] },
        },
        marks: marks.into_marks(),
    }))
}

/// `_edge_labels(...)`: the band's current edges, `(high, low)`, printed right of its end in the
/// margin (compact when the full number doesn't fit), on their edges and never touching.
fn edge_labels(
    marks: &mut Marks,
    upper_end: Point,
    lower_end: Point,
    (high, low): (f64, f64),
    taken: &mut Vec<Rect>,
    measure: &dyn Measure,
) -> Option<()> {
    let margin = PAD_X * AA - 10.0 * AA;
    let high_text = layout::axis_number(high, margin, measure)?;
    let low_text = layout::axis_number(low, margin, measure)?;
    let (high_ink, low_ink) = (
        measure.ink(&high_text, LABEL_SIZE),
        measure.ink(&low_text, LABEL_SIZE),
    );
    let height = most(high_ink.height(), low_ink.height());
    let (high_y, low_y) = edge_label_ys(
        upper_end.1,
        lower_end.1,
        height,
        2.0 * AA,
        PLOT_BOTTOM * AA - 2.0 * AA,
    );
    let x = upper_end.0 + 6.0 * AA;
    for (text, ink, centre) in [(high_text, high_ink, high_y), (low_text, low_ink, low_y)] {
        let ty = centre - ink.height() / 2.0 - ink.top;
        marks.text((x, ty), &text, BAND_EDGE, LABEL_SIZE)?;
        taken.push(Rect::placed(x, ty, ink));
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart_layout::Monospace;
    use chrono::TimeZone;

    /// 2^24: the limit as the documentation states it.
    const LIMIT: i64 = 16_777_216;

    /// `minutes` after Monday 2026-03-09 00:00 UTC.
    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 9, 0, 0, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    /// Two finite points in a window of `minutes` from `at(0)`, under a finite band.
    fn band(minutes: i64) -> Option<Option<ChartSpec>> {
        let points = [(at(1), 10.0), (at(2), 12.0)];
        let slots: Slots = (0..168).map(|slot| (slot, (10.0, 1.0))).collect();
        let chart = Band {
            points: &points,
            slots: &slots,
            sensitivity: 3.0,
            model: "seasonal",
            window_start: at(0),
            window_end: at(minutes),
            fired_at: None,
            monitor_name: "checkout-api 5xx rate",
            direction: "above",
            clamp_low: false,
            scale: 1.0,
            time_zone: None,
            line_color: None,
        };
        render_band(&chart, &Monospace)
    }

    #[test]
    fn a_window_of_w_minutes_takes_trunc_w_and_one_samples() {
        assert_eq!(MOST_SAMPLES, LIMIT);
        assert_eq!(band_samples(at(0), at(0)), 1);
        assert_eq!(band_samples(at(0), at(60)), 61);
        assert_eq!(band_samples(at(0), at(60) + TimeDelta::seconds(59)), 61);
        assert_eq!(band_samples(at(1), at(0)), 0);
        // The longest window drawn: 2^24 minutes less a microsecond, 2^24 samples.
        let longest = at(LIMIT) - TimeDelta::microseconds(1);
        assert_eq!(band_samples(at(0), longest), LIMIT);
        // Exactly 2^24 minutes takes 2^24 + 1 samples: one too many.
        assert_eq!(band_samples(at(0), at(LIMIT)), LIMIT + 1);
    }

    #[test]
    fn a_window_past_2_24_samples_is_refused_before_the_band_is_sampled() {
        assert_eq!(band(LIMIT + 1), None);
        assert_eq!(band(LIMIT), None);
    }

    #[test]
    fn an_hour_window_is_drawn() {
        assert!(matches!(band(60), Some(Some(_))));
    }
}
