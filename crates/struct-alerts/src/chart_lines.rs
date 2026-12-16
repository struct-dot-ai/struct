//! The chart on a card that lists groups or legs: several series on one axis.
//!
//! [`render_lines`] returns a [`ChartSpec`] with the drawing operations in Pillow order.
//! See [`crate::chart_layout`] for the responsibilities of the renderer.
//!
//! Each series is its own line, smooth through its samples, named at its right end with its last
//! value. Past `highlight` series only the worst get a colour and a name; the rest are thin grey
//! lines summed up as `+N others`. A gap in a series (a `None`) breaks its line, and a lone sample
//! between gaps is a dot. The limit is a dashed line, the firing a dashed vertical marker, and the
//! time axis is in the card's zone.
//!
//! Cards that stack multiple PNGs provide one spec per chart.

use chrono::{DateTime, Utc};

use crate::chart_layout::{
    self as layout, in_range, least, most, seconds, Canvas, ChartSpec, Marks, Measure, Path, Point,
    Rect, Rgba, AA, AXIS, BG, DOTTED, ELLIPSIS, FIRING_MARKER, HEIGHT, LABEL_SIZE, MONITOR_INK,
    OUTPUT_SCALE, PAD_X, PLOT_BOTTOM, PLOT_TOP, THRESHOLD_INK, WIDTH,
};
use crate::py;

/// The room right of the plot for the lines' names, in layout pixels.
pub const LABEL_MARGIN: f64 = 190.0;
/// The highlighted lines' colours, worst first, when the card gives none.
pub const LINE_COLORS: [Rgba; 4] = [
    [235, 113, 31, 255],
    [86, 182, 194, 255],
    [180, 142, 230, 255],
    [220, 200, 90, 255],
];
/// The lines past the highlighted ones, and their `+N others`.
pub const OTHERS: Rgba = [110, 114, 120, 255];
/// How many lines get a colour and a name, unless the card says otherwise.
pub const HIGHLIGHT: i64 = 4;

/// The colours after the card's own, in order: [`LINE_COLORS`] from the second, then the first, then
/// a green.
const SECONDARY_COLORS: [Rgba; 5] = [
    [86, 182, 194, 255],
    [180, 142, 230, 255],
    [220, 200, 90, 255],
    [235, 113, 31, 255],
    [120, 200, 120, 255],
];
/// How far apart two colours must be (squared distance in red, green and blue) to tell apart.
const MIN_COLOR_DISTANCE_SQ: i64 = 95 * 95;

/// `_line_colors(primary)`: the highlighted lines' colours, worst first. Without a card colour,
/// [`LINE_COLORS`]. With one: it first, then the secondary colours far enough from it, in order,
/// then those too close, farthest first; four in all.
pub fn line_colors(primary: Option<Rgba>) -> Vec<Rgba> {
    let Some(primary) = primary else {
        return LINE_COLORS.to_vec();
    };
    let [pr, pg, pb, _] = primary;
    // Cannot overflow: channels are u8, so each difference is within ±255 and the sum below 2^18.
    #[allow(clippy::arithmetic_side_effects)]
    let distance = |&[r, g, b, _]: &Rgba| -> i64 {
        let d = |c: u8, p: u8| (i64::from(c) - i64::from(p)).pow(2);
        d(r, pr) + d(g, pg) + d(b, pb)
    };
    let far = SECONDARY_COLORS
        .iter()
        .filter(|c| distance(c) >= MIN_COLOR_DISTANCE_SQ);
    let mut near: Vec<&Rgba> = SECONDARY_COLORS
        .iter()
        .filter(|c| distance(c) < MIN_COLOR_DISTANCE_SQ)
        .collect();
    // Stable, as Python's `sorted(..., reverse=True)` is: equally near colours keep their order.
    near.sort_by_key(|c| std::cmp::Reverse(distance(c)));
    std::iter::once(&primary)
        .chain(far)
        .chain(near)
        .take(LINE_COLORS.len())
        .copied()
        .collect()
}

/// One series: `Line(name, values, rank_value)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// What its end label says, already shortened or numbered by the card.
    pub name: String,
    /// One value per time; `None` is a gap.
    pub values: Vec<Option<f64>>,
    /// What ranks it among the worst, else its last value.
    pub rank_value: Option<f64>,
}

/// `_segments(points)`: the runs of points between gaps (`None`), none of them empty.
pub fn segments(points: &[Option<Point>]) -> Vec<Vec<Point>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    for point in points {
        match point {
            None => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            Some(point) => current.push(*point),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `_last(values)`: the last value that is not a gap.
pub fn last(values: &[Option<f64>]) -> Option<f64> {
    values.iter().rev().find_map(|value| *value)
}

/// What [`render_lines`] draws: `render_lines_png`'s arguments.
#[derive(Clone, Copy)]
pub struct Lines<'a> {
    pub lines: &'a [Line],
    /// The samples' times, oldest first; a line with another number of values is left out.
    pub times: &'a [DateTime<Utc>],
    /// The limit, dashed across the plot and printed on the axis.
    pub limit: Option<f64>,
    /// When the monitor fired: a dashed vertical marker when the times reach it.
    pub fired_at: Option<DateTime<Utc>>,
    /// The chart's title.
    pub title: &'a str,
    /// How a line's last value is written after its name (Python's default is
    /// [`layout::format_plot_number`]); `None` where the card's function raises.
    pub value_text: &'a dyn Fn(f64) -> Option<String>,
    /// How many of the worst lines get a colour and a name ([`HIGHLIGHT`]), as Python slices a list
    /// (a negative count leaves that many out). Only four colours exist: a highlighted line past the
    /// fourth is not drawn at all, as in Python.
    pub highlight: i64,
    /// Whether a higher value is worse (it ranks the lines).
    pub higher_is_worse: bool,
    /// The zone the time axis is labelled in.
    pub time_zone: Option<&'a str>,
    /// The worst line's colour (the monitor's severity), else [`LINE_COLORS`].
    pub line_color: Option<Rgba>,
}

/// `render_lines_png(lines, ...)`: the chart, or `None` when Python draws none: no line with two
/// values to draw, fewer than two times, or anything that raises (Python catches every exception and
/// sends the card without a chart): a time outside the years 1 to 9999, a value range that
/// collapses, a number a label can't print, a zone the alert chart's reader refuses, and what
/// [`layout::Marks`] refuses.
pub fn render_lines(chart: &Lines<'_>, measure: &dyn Measure) -> Option<ChartSpec> {
    let times = chart.times;
    let drawable: Vec<&Line> = chart
        .lines
        .iter()
        .filter(|line| {
            line.values.len() == times.len() && line.values.iter().flatten().count() >= 2
        })
        .collect();
    if drawable.is_empty() || times.len() < 2 {
        return None;
    }
    let width = WIDTH + LABEL_MARGIN;
    let height = HEIGHT;
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X / 2.0) * AA);
    let (top, bottom) = (PLOT_TOP * AA, PLOT_BOTTOM * AA);
    let start = in_range(*times.first()?)?;
    let end = in_range(*times.last()?)?;
    let span = most(seconds(end.signed_duration_since(start)), 1.0);
    let x = |at: DateTime<Utc>| -> Option<f64> {
        Some(left + seconds(in_range(at)?.signed_duration_since(start)) / span * (right - left))
    };
    let values: Vec<f64> = drawable
        .iter()
        .flat_map(|line| line.values.iter().flatten().copied())
        .collect();
    let (floor, ceiling) = layout::value_bounds(&values, chart.limit);
    let y = |value: f64| layout::y_for(value, floor, ceiling, PLOT_TOP, PLOT_BOTTOM);

    let mut marks = Marks::new();
    if !chart.title.is_empty() {
        let title = py::slice(&py::split(chart.title).join(" "), None, Some(90));
        marks.text((left, 6.0 * AA), &title, MONITOR_INK, LABEL_SIZE)?;
    }
    for xy in [
        [(left, top), (left, bottom)],
        [(left, bottom), (right, bottom)],
    ] {
        marks.line(Path::Points(xy.to_vec()), AXIS, layout::STROKE, false)?;
    }
    // The y-axis numbers: the limit, the highest value and the floor, as the alert chart prints them.
    let sample = measure.ink("0123456789", LABEL_SIZE);
    let labels = layout::axis_value_labels(
        floor,
        ceiling,
        py::max(&values)?,
        chart.limit,
        PLOT_TOP,
        PLOT_BOTTOM,
        sample.height() + 2.0 * AA,
    )?;
    for (value, is_limit) in labels {
        let text = layout::compact_plot_number(value)?;
        let ink = measure.ink(&text, LABEL_SIZE);
        let xy = (
            left - 7.0 * AA - ink.width(),
            y(value)? - ink.height() / 2.0 - ink.top,
        );
        let fill = if is_limit { THRESHOLD_INK } else { MONITOR_INK };
        marks.text(xy, &text, fill, LABEL_SIZE)?;
    }
    if let Some(limit) = chart.limit {
        let ly = y(limit)?;
        let mut xx = left;
        while xx < right {
            let dash = vec![(xx, ly), (least(xx + 7.0 * AA, right), ly)];
            marks.line(Path::Points(dash), DOTTED, 2 * layout::STROKE, false)?;
            xx += 12.0 * AA;
        }
    }
    if let Some(fired_at) = chart.fired_at {
        let fired = in_range(fired_at)?;
        if start <= fired && fired <= end {
            let fx = x(fired)?;
            let mut yy = top;
            while yy < bottom {
                let dash = vec![(fx, yy), (fx, least(yy + 6.0 * AA, bottom))];
                marks.line(Path::Points(dash), FIRING_MARKER, 2 * layout::STROKE, false)?;
                yy += 10.0 * AA;
            }
        }
    }

    // The worst first: by rank (or last value), highest first when higher is worse.
    let worst_key = |line: &Line| -> f64 {
        let missing = if chart.higher_is_worse {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
        let value = line
            .rank_value
            .or_else(|| last(&line.values))
            .unwrap_or(missing);
        if chart.higher_is_worse {
            -value
        } else {
            value
        }
    };
    let keyed: Vec<(f64, &Line)> = drawable
        .iter()
        .map(|line| (worst_key(line), *line))
        .collect();
    let ranked: Vec<&Line> = layout::sorted_by(keyed, |a, b| a.0 < b.0)
        .into_iter()
        .map(|(_, line)| line)
        .collect();
    let split = slice_index(chart.highlight, ranked.len());
    let keep: Vec<&Line> = ranked.iter().take(split).copied().collect();
    let rest: Vec<&Line> = ranked.iter().skip(split).copied().collect();
    let points = |line: &Line| -> Option<Vec<Option<Point>>> {
        times
            .iter()
            .zip(&line.values)
            .map(|(at, value)| match value {
                None => Some(None),
                Some(value) => Some(Some((x(*at)?, y(*value)?))),
            })
            .collect()
    };
    for line in &rest {
        for seg in segments(&points(line)?) {
            if seg.len() >= 2 {
                layout::smooth_path(&seg)?; // Python makes the curve, and it may raise
                marks.line(Path::smooth(seg), OTHERS, layout::STROKE, true)?;
            }
        }
    }
    let mut ends: Vec<(f64, String, Rgba)> = Vec::new();
    let colored: Vec<(&Line, Rgba)> = keep
        .iter()
        .copied()
        .zip(line_colors(chart.line_color))
        .collect();
    for (line, color) in colored.into_iter().rev() {
        let segs = segments(&points(line)?);
        for seg in &segs {
            if seg.len() >= 2 {
                marks.line(Path::smooth(seg.clone()), color, 3 * layout::STROKE, true)?;
            } else if let Some(&(cx, cy)) = seg.first() {
                let dot = Rect::new(cx - 3.0 * AA, cy - 3.0 * AA, cx + 3.0 * AA, cy + 3.0 * AA);
                marks.ellipse(dot, Some(color), None, 1)?;
            }
        }
        let value = match last(&line.values) {
            Some(value) => (chart.value_text)(value)?,
            None => String::new(),
        };
        let end_y = segs
            .last()
            .and_then(|seg| seg.last())
            .map_or(bottom, |p| p.1);
        let text = py::rstrip(&format!("{}  {value}", line.name)).to_string();
        ends.push((end_y, text, color));
    }
    if !rest.is_empty() {
        let mut ys = Vec::new();
        for line in &rest {
            if let Some(&(_, y)) = segments(&points(line)?).last().and_then(|seg| seg.last()) {
                ys.push(y);
            }
        }
        let rest_y = py::min(&ys).unwrap_or(bottom);
        let count = rest.len();
        let plural = if count > 1 { "s" } else { "" };
        ends.push((rest_y, format!("+{count} other{plural}"), OTHERS));
    }

    // The names at the lines' ends: in order down the plot, nudged apart so none overlap, then the
    // whole column moved up when its last row would run off the canvas.
    let ends = layout::sorted_by(ends, |a, b| a.0 < b.0);
    let row = measure.ink("Ag", LABEL_SIZE).height() + 4.0 * AA;
    let mut placed: Vec<f64> = Vec::new();
    for (end_y, _, _) in &ends {
        let mut ty = most(top - row / 2.0, end_y - row / 2.0);
        if let Some(&previous) = placed.last() {
            if ty < previous + row {
                ty = previous + row;
            }
        }
        placed.push(ty);
    }
    let overflow = placed
        .last()
        .map_or(0.0, |last| (last + row) - (height * AA - 2.0 * AA));
    if overflow > 0.0 {
        let mut previous: Option<f64> = None;
        for ty in placed.iter_mut() {
            *ty = most(2.0 * AA, *ty - overflow);
            if let Some(previous) = previous {
                *ty = most(*ty, previous + row);
            }
            previous = Some(*ty);
        }
    }
    let room = width * AA - right - 10.0 * AA;
    for ((_, text, color), ty) in ends.iter().zip(&placed) {
        let mut label = text.clone();
        while measure.ink(&label, LABEL_SIZE).right > room && py::len(&label) > 4 {
            label = format!("{}{ELLIPSIS}", py::slice(&label, None, Some(-2)));
        }
        marks.text((right + 8.0 * AA, *ty), &label, *color, LABEL_SIZE)?;
    }

    // The time axis in the card's zone, the last label naming it, as the alert chart does.
    let ticks = layout::time_axis_ticks(start, end, chart.time_zone)?;
    let count = ticks.len();
    for (index, (tick, text)) in ticks.into_iter().enumerate() {
        // Cannot overflow: `index` numbers the ticks, fewer than `count`.
        #[allow(clippy::arithmetic_side_effects)]
        let text = if index + 1 == count {
            format!(
                "{text} {}",
                layout::time_axis_zone_name(tick, chart.time_zone)?
            )
        } else {
            text
        };
        let tx = x(tick)?;
        if left <= tx && tx <= right {
            let ink = measure.ink(&text, LABEL_SIZE);
            let tick_line = vec![(tx, bottom), (tx, bottom + 4.0 * AA)];
            marks.line(Path::Points(tick_line), AXIS, layout::STROKE, false)?;
            let xy = (tx - ink.width() / 2.0, bottom + 7.0 * AA);
            marks.text(xy, &text, MONITOR_INK, LABEL_SIZE)?;
        }
    }
    // Cannot overflow: the canvas is `WIDTH + LABEL_MARGIN` by `HEIGHT`, each under 1,000.
    #[allow(clippy::arithmetic_side_effects)]
    let output = [width as u32 * OUTPUT_SCALE, height as u32 * OUTPUT_SCALE];
    Some(ChartSpec {
        canvas: Canvas {
            size: [(width * AA) as u32, (height * AA) as u32],
            background: BG,
            output,
        },
        marks: marks.into_marks(),
    })
}

/// Where Python's `items[:count]` ends in a list of `len` items: a negative count from the end.
/// Defined here until `py` slices a list as [`py::slice`] slices a text.
fn slice_index(count: i64, len: usize) -> usize {
    let len_i = i64::try_from(len).unwrap_or(i64::MAX);
    let index = if count < 0 {
        count.saturating_add(len_i).max(0)
    } else {
        count.min(len_i)
    };
    usize::try_from(index).unwrap_or(0)
}
