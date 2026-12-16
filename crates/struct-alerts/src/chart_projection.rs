//! The chart on a "heading for a line" card: the series, the fitted line's projection to where it
//! reaches the limit, and that crossing circled and captioned (`reaches 90% in ~2 h`).
//!
//! [`render_projection`] returns a [`ChartSpec`] with the drawing operations in Pillow order.
//! See [`crate::chart_layout`] for the responsibilities of the renderer.
//!
//! The chart shows the series smooth and shaded up to a dashed "now" marker, bright over the window
//! the line is fitted across and dimmer for the earlier context (`fit_start`); the limit as the dotted
//! threshold, its value on the axis; a dashed straight projection from the fitted line's value now,
//! at its slope, to where it crosses the limit, or to the end of the horizon. The crossing is circled
//! and captioned only within twice the horizon and while the value is not already past the limit
//! ([`crossing_to_mark`]). The caption sits above the crossing for a rise and below it for a fall,
//! else on the other side, else left of the crossing; with no free spot it is left out.

use chrono::{DateTime, TimeDelta, Utc};

use crate::chart_layout::{
    self as layout, in_range, later, most, seconds, Axes, Canvas, ChartSpec, Marks, Measure, Path,
    Point, Rect, Rgba, TimeMarker, AA, BG, CAPTION_SIZE, FIRING_MARKER, HEIGHT, OUTPUT_SCALE,
    PAD_X, PLOT_BOTTOM, PLOT_TOP, WIDTH,
};
use crate::py;

/// The projection's dashes, unless the card gives the series a colour (then that colour, as
/// translucent as this).
pub const PROJECTION_INK: Rgba = [235, 113, 31, 210];
/// The "now" marker and its label.
pub const NOW_INK: Rgba = [214, 216, 219, 150];
/// The series before the fitted window: [`layout::ORANGE`], dimmed toward the background.
pub const CONTEXT_INK: Rgba = [150, 92, 48, 255];

/// The most steps the dashed projection is drawn in ([`dash_steps`]): it draws one dash for every
/// two steps. Python would draw on for hours past this; a projection across the plot takes under a
/// hundred.
const MOST_STEPS: f64 = 16_777_216.0;

/// The largest number of seconds a Python `timedelta` holds (999,999,999 days and 86,399 seconds).
const MOST_TIMEDELTA_SECONDS: i64 = 86_399_999_999_999;

/// `eta(seconds)`: how long until the crossing, as the caption says it: rounded half up to 10
/// minutes (at least 10), as `40 min`; from an hour, `2 h` or `2 h 10 min`; from two days, whole
/// days rounded half to even, as `3 d`. `None` for NaN (`ValueError`) and the infinities
/// (`OverflowError`).
pub fn eta(seconds: f64) -> Option<String> {
    // Python counts in tens of minutes as a whole number: int(seconds / 600 + 0.5), at least 1.
    let tens = py::trunc(seconds / 600.0 + 0.5)?;
    let tens = if tens > 1.0 { tens } else { 1.0 };
    if tens < 288.0 {
        // Cannot overflow: `tens` is 1 to 287 here.
        #[allow(clippy::arithmetic_side_effects)]
        let minutes = tens as i64 * 10;
        if minutes < 60 {
            return Some(format!("{minutes} min"));
        }
        let (hours, rest) = (minutes / 60, minutes % 60);
        return Some(if rest == 0 {
            format!("{hours} h")
        } else {
            format!("{hours} h {rest} min")
        });
    }
    // round(minutes / 1440): Python divides the two whole numbers exactly and rounds once, which
    // tens / 144 (both exact as floats) does too.
    Some(format!(
        "{} d",
        py::int_text(py::round_whole(tens / 144.0)?)?
    ))
}

/// The `timedelta(seconds=max(60, horizon_seconds))` the chart projects across. `None` past what a
/// `timedelta` holds (`OverflowError`).
fn horizon(horizon_seconds: i64) -> Option<TimeDelta> {
    let horizon = horizon_seconds.max(60);
    if horizon > MOST_TIMEDELTA_SECONDS {
        return None;
    }
    TimeDelta::try_seconds(horizon)
}

/// `max(4, int((tx - nx) / (14 * _AA)) * 2)`: the steps the projection from `nx` to `tx` is drawn
/// in, each about 7 layout pixels long, with a dash on every other one. `None` for a length that is
/// not a number, where Python raises. Counted before a dash is made.
fn dash_steps(nx: f64, tx: f64) -> Option<f64> {
    Some(most(4.0, py::trunc((tx - nx) / (14.0 * AA))? * 2.0))
}

/// `crossing_to_mark(now, crossing, horizon_seconds, past=past)`: the crossing the chart circles:
/// none when there is none or the value is already past the limit (a line moving back toward it
/// crosses on its way to recovering), none unless it is after `now` and within twice the horizon
/// (at least a minute), else `crossing`. `None` where Python raises: a horizon past what a
/// `timedelta` holds, twice it, or the end of twice it past the year 9999 (`OverflowError`).
// Cannot overflow: `horizon` refuses one past `MOST_TIMEDELTA_SECONDS`, under 2^47, so twice it
// fits.
#[allow(clippy::arithmetic_side_effects)]
pub fn crossing_to_mark(
    now: DateTime<Utc>,
    crossing: Option<DateTime<Utc>>,
    horizon_seconds: i64,
    past: bool,
) -> Option<Option<DateTime<Utc>>> {
    let Some(crossing) = crossing.filter(|_| !past) else {
        return Some(None);
    };
    let horizon = horizon(horizon_seconds)?;
    if now >= crossing {
        return Some(None); // Python's chained comparison stops here, before it adds the horizon
    }
    if horizon.num_seconds() * 2 > MOST_TIMEDELTA_SECONDS {
        return None;
    }
    let until = later(now, horizon.checked_mul(2)?)?;
    Some((crossing <= until).then_some(crossing))
}

/// What [`render_projection`] draws: `render_projection_png`'s arguments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Projection<'a> {
    /// The series' samples, `(time, value)`, in any order.
    pub points: &'a [(DateTime<Utc>, f64)],
    /// The forecast's moment: where the projection starts and the "now" marker.
    pub now: DateTime<Utc>,
    /// The fitted line's value at `now`, and its slope per hour.
    pub fitted_now: f64,
    pub slope_per_hour: f64,
    /// The limit, and how the caption says it (`90%`).
    pub limit: f64,
    pub limit_text: &'a str,
    /// How far ahead the forecast looks; under a minute counts as a minute.
    pub horizon_seconds: i64,
    /// When the fitted line reaches the limit, if it does.
    pub crossing_at: Option<DateTime<Utc>>,
    /// Whether the value is already past the limit: then no crossing is circled.
    pub past: bool,
    /// When the monitor fired: marked "fired" when more than a minute from `now`.
    pub fired_at: Option<DateTime<Utc>>,
    /// Where the fitted window starts: the series before it is context, drawn dimmer.
    pub fit_start: Option<DateTime<Utc>>,
    /// The chart's title.
    pub monitor_name: &'a str,
    /// What every value is multiplied by (100 for a ratio shown as a percentage).
    pub scale: f64,
    /// The zone the time axis is labelled in.
    pub time_zone: Option<&'a str>,
    /// The series' colour (the monitor's severity), else [`layout::ORANGE`].
    pub line_color: Option<Rgba>,
}

/// `render_projection_png(...)`: the chart, `Some(None)` for fewer than two points (Python returns
/// `None`), and `None` where Python raises (it does not catch): a time outside the years 1 to 9999,
/// a horizon past what a `timedelta` holds, a value range that collapses, and what
/// [`layout::Marks`] refuses. Also `None`, before a dash is made, for a projection of more than 2^24
/// steps (`MOST_STEPS`), which Python would draw for hours.
pub fn render_projection(
    chart: &Projection<'_>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    let mut points = Vec::with_capacity(chart.points.len());
    for &(at, value) in chart.points {
        points.push((in_range(at)?, value * chart.scale));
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
    let now = in_range(chart.now)?;
    let scale = chart.scale;
    let (fitted, slope, line) = (
        chart.fitted_now * scale,
        chart.slope_per_hour * scale,
        chart.limit * scale,
    );
    let horizon = horizon(chart.horizon_seconds)?;
    let crossing_at = match chart.crossing_at {
        Some(at) => Some(in_range(at)?),
        None => None,
    };
    let crossing = crossing_to_mark(now, crossing_at, chart.horizon_seconds, chart.past)?;
    let start = points.first()?.0;
    let target = match crossing {
        Some(crossing) => crossing,
        None => later(now, horizon)?,
    };
    let end = later(
        target,
        layout::scaled(target.signed_duration_since(start), 0.12)?,
    )?;
    let value_at =
        |at: DateTime<Utc>| fitted + slope * seconds(at.signed_duration_since(now)) / 3600.0;

    let values: Vec<f64> = points.iter().map(|p| p.1).collect();
    let mut bounded = values.clone();
    bounded.push(value_at(target));
    let (floor, ceiling) = layout::value_bounds(&bounded, Some(line));
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X) * AA);
    let span = seconds(end.signed_duration_since(start));
    let span = if span == 0.0 { 1.0 } else { span }; // `or 1.0`
    let x =
        |at: DateTime<Utc>| left + seconds(at.signed_duration_since(start)) / span * (right - left);
    let y = |value: f64| layout::y_for(value, floor, ceiling, PLOT_TOP, PLOT_BOTTOM);

    let mut marks = Marks::new();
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
            threshold: Some(line),
            time_zone: chart.time_zone,
        },
        measure,
    )?;
    let mut taken: Vec<Rect> = Vec::new();
    if let Some(title) =
        layout::draw_monitor_label(&mut marks, chart.monitor_name, PLOT_TOP, measure)?
    {
        taken.push(title);
    }
    let anchors = points
        .iter()
        .map(|&(at, value)| Some((x(at), y(value)?)))
        .collect::<Option<Vec<Point>>>()?;
    let curve = layout::smooth_path(&anchors)?;
    let color = chart.line_color;
    let projection_ink = color.map_or(PROJECTION_INK, |[r, g, b, _]| [r, g, b, PROJECTION_INK[3]]);
    let peak_ink = layout::peak_color(color);
    let dim = |channel: u8, background: u8| {
        (f64::from(channel) * 0.58 + f64::from(background) * 0.42) as u8
    };
    let context_ink = color.map_or(CONTEXT_INK, |[r, g, b, _]| {
        [dim(r, BG[0]), dim(g, BG[1]), dim(b, BG[2]), 255]
    });
    // The fill goes down before the markers: on this canvas a mark replaces what is under it.
    layout::draw_fill(
        &mut marks,
        &Path::smooth(anchors.clone()),
        PLOT_BOTTOM,
        color,
    )?;
    layout::draw_threshold(
        &mut marks,
        floor,
        ceiling,
        Some(line),
        PLOT_TOP,
        PLOT_BOTTOM,
    )?;

    // The projection, dashed, from the fitted line's value now to the crossing or the horizon's end.
    let (nx, ny) = (x(now), y(fitted)?);
    let (tx, ty) = (x(target), y(value_at(target))?);
    let projection = [(nx, ny), (tx, ty)];
    let steps = dash_steps(nx, tx)?;
    if steps > MOST_STEPS {
        return None;
    }
    let mut i = 0.0;
    while i < steps {
        let (a, b) = (i / steps, (i + 1.0) / steps);
        marks.line(
            Path::Points(vec![
                (nx + (tx - nx) * a, ny + (ty - ny) * a),
                (nx + (tx - nx) * b, ny + (ty - ny) * b),
            ]),
            projection_ink,
            3 * layout::STROKE,
            false,
        )?;
        i += 2.0;
    }
    if let Some(crossing) = crossing {
        let (cx, cy) = (x(crossing), y(line)?);
        let r = 6.0 * AA;
        marks.ellipse(
            Rect::new(cx - r, cy - r, cx + r, cy + r),
            Some(BG),
            Some(peak_ink),
            2 * layout::STROKE,
        )?;
        let text = format!(
            "reaches {} in ~{}",
            chart.limit_text,
            eta(seconds(crossing.signed_duration_since(now)))?
        );
        let ink = measure.ink(&text, CAPTION_SIZE);
        let (width, height) = (ink.width(), ink.height());
        let above = cy - height - 14.0 * AA - ink.top;
        let below = cy + 12.0 * AA - ink.top;
        // First the side the projection doesn't come from.
        let (first, second) = if slope > 0.0 {
            (above, below)
        } else {
            (below, above)
        };
        let (centred, leftward) = (cx - width / 2.0, cx - width - 10.0 * AA);
        let spot = layout::place_label(
            &text,
            CAPTION_SIZE,
            &[
                (centred, first),
                (centred, second),
                (leftward, first),
                (leftward, second),
            ],
            &mut taken,
            PLOT_BOTTOM,
            measure,
        );
        if let Some((sx, sy, _)) = spot {
            marks.text((sx, sy), &text, peak_ink, CAPTION_SIZE)?;
        }
    }
    let threshold = [(left, y(line)?), (right, y(line)?)];
    let lines: [&[Point]; 3] = [&curve, &projection, &threshold];
    let marker = |at: DateTime<Utc>, label: &'static str, ink: Rgba| TimeMarker {
        at: Some(at),
        label,
        ink,
        window: Some((start, end)),
        plot_top: PLOT_TOP,
        plot_bottom: PLOT_BOTTOM,
    };
    layout::draw_time_marker(
        &mut marks,
        &marker(now, "now", NOW_INK),
        &mut taken,
        &lines,
        measure,
    )?;
    if let Some(fired) = chart.fired_at {
        let fired = in_range(fired)?;
        if seconds(fired.signed_duration_since(now)).abs() > 60.0 {
            layout::draw_time_marker(
                &mut marks,
                &marker(fired, "fired", FIRING_MARKER),
                &mut taken,
                &lines,
                measure,
            )?;
        }
    }
    let fit_x = match chart.fit_start {
        Some(fit_start) => x(in_range(fit_start)?),
        None => left,
    };
    if fit_x > curve.first()?.0 {
        marks.line(
            Path::smooth(anchors.clone()),
            context_ink,
            3 * layout::STROKE,
            true,
        )?;
        let fitted_part = fitted_part(&anchors, &curve, fit_x);
        if fitted_part.points()?.len() >= 2 {
            layout::draw_line(&mut marks, fitted_part, color)?;
        }
    } else {
        layout::draw_line(&mut marks, Path::smooth(anchors), color)?;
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

/// `[p for p in curve if p[0] >= fit_x]`: the curve from where the fitted window starts, as the
/// smooth curve from that point when the points kept are its end (they are, the curve's x never
/// falling), else as the points.
fn fitted_part(anchors: &[Point], curve: &[Point], fit_x: f64) -> Path {
    let kept: Vec<usize> = (0..curve.len())
        .filter(|&i| curve.get(i).is_some_and(|p| p.0 >= fit_x))
        .collect();
    let from = kept.first().copied().unwrap_or(curve.len());
    // Cannot overflow: `kept` holds distinct places of `curve` from `from` on, so `from` is at most
    // `curve.len()` and `from + k` is below it.
    #[allow(clippy::arithmetic_side_effects)]
    let suffix =
        kept.len() == curve.len() - from && kept.iter().enumerate().all(|(k, &i)| i == from + k);
    if suffix && from < curve.len() {
        Path::Smooth {
            anchors: anchors.to_vec(),
            from,
            then: Vec::new(),
        }
    } else {
        Path::Points(kept.iter().filter_map(|&i| curve.get(i).copied()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart_layout::Monospace;

    /// 2^24: the limit as the documentation states it.
    const LIMIT: f64 = 16_777_216.0;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_projection_takes_two_steps_per_14_layout_pixels_and_four_at_least() {
        assert_eq!(MOST_STEPS, LIMIT);
        assert_eq!(dash_steps(0.0, 0.0), Some(4.0));
        assert_eq!(dash_steps(0.0, 2496.0), Some(88.0));
        assert_eq!(dash_steps(0.0, f64::NAN), None);
        // The longest drawn: 2^24 steps, 2^23 dashes.
        let longest = dash_steps(0.0, 14.0 * AA * LIMIT / 2.0 + 55.0).unwrap();
        assert_eq!(longest, LIMIT);
        assert!(longest <= MOST_STEPS);
        let one_more = dash_steps(0.0, 14.0 * AA * (LIMIT / 2.0 + 1.0)).unwrap();
        assert_eq!(one_more, LIMIT + 2.0);
        assert!(one_more > MOST_STEPS);
    }

    /// A flat line from `first` to 16:00, projected from 15:00 across an hour: no crossing, no
    /// firing, no fit start.
    fn flat_from(first: &str) -> Option<Option<ChartSpec>> {
        let points = [(at(first), 10.0), (at("2026-03-09T16:00:00Z"), 10.0)];
        let chart = Projection {
            points: &points,
            now: at("2026-03-09T15:00:00Z"),
            fitted_now: 10.0,
            slope_per_hour: 0.0,
            limit: 20.0,
            limit_text: "20",
            horizon_seconds: 3600,
            crossing_at: None,
            past: false,
            fired_at: None,
            fit_start: None,
            monitor_name: "checkout-api 5xx rate",
            scale: 1.0,
            time_zone: None,
            line_color: None,
        };
        render_projection(&chart, &Monospace)
    }

    #[test]
    fn a_microsecond_wide_window_is_refused_before_a_dash_is_made() {
        // The window runs from the first point to the horizon's end, a microsecond, so the hour
        // from now to the first point is billions of pixels: Python would draw some 10^11 dashes.
        assert_eq!(flat_from("2026-03-09T15:59:59.999999Z"), None);
    }

    #[test]
    fn the_same_projection_over_an_hour_is_drawn() {
        assert!(matches!(flat_from("2026-03-09T15:00:00Z"), Some(Some(_))));
    }
}
