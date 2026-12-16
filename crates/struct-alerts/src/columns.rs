//! Column charts for the "went quiet" and "it happened" cards: rows per bucket as columns.
//!
//! [`render_columns`] returns a [`ChartSpec`] with the drawing operations in Pillow order.
//! See [`crate::chart_layout`] for the responsibilities of the renderer.
//!
//! - **Went quiet:** the last hour in 2-minute columns; the stretch with nothing in it is red
//!   diagonal stripes, or grey ones when the card can't tell whether things are fine, with
//!   `nothing for 14 min` above it, right-aligned.
//! - **It happened:** 5-minute columns over 2 hours, stacked and coloured by the attribute the
//!   matches split on, with a legend in the header ([`legend_labels`]); or one colour; or the
//!   normal range for this time shaded behind the columns, labelled at its right end.
//!
//! The time axis is in the card's zone (UTC without one), the last tick naming it ([`time_ticks`]).

use chrono::{DateTime, NaiveDateTime, TimeDelta, Timelike, Utc};

use crate::chart_layout::{
    self as layout, in_range, least, most, seconds, Canvas, ChartSpec, Marks, Measure, Path, Rect,
    Rgba, AA, AXIS, BG, ELLIPSIS, HEIGHT, LABEL_GAP, LABEL_SIZE, MONITOR_INK, ORANGE, OUTPUT_SCALE,
    PAD_X, PLOT_BOTTOM, PLOT_TOP, WIDTH,
};
use crate::py;
use crate::zone::Zone;

/// The stacked series' colours, in order; a seventh series and later are [`OTHERS_COLOR`].
pub const STACK_COLORS: [Rgba; 6] = [
    [235, 113, 31, 255],
    [86, 182, 194, 255],
    [180, 142, 230, 255],
    [220, 200, 90, 255],
    [120, 200, 120, 255],
    [230, 120, 160, 255],
];
pub const OTHERS_COLOR: Rgba = [110, 114, 120, 255];
/// The quiet stretch's stripes when it is a problem.
pub const QUIET_RED: Rgba = [224, 30, 90, 170];
/// Their label.
pub const QUIET_RED_INK: Rgba = [224, 90, 120, 255];
/// The quiet stretch's stripes when the card can't tell whether things are fine.
pub const QUIET_GREY: Rgba = [140, 144, 150, 120];
/// Their label.
pub const QUIET_GREY_INK: Rgba = [168, 166, 162, 255];
/// The normal range's shade.
pub const NORMAL_FILL: Rgba = [120, 160, 220, 46];
/// The normal range's top edge.
pub const NORMAL_EDGE: Rgba = [150, 185, 235, 200];
/// The normal range's label.
pub const NORMAL_INK: Rgba = [150, 185, 235, 255];
/// The share of the plot's width the legend may take; the title keeps the rest.
pub const LEGEND_SHARE: f64 = 0.62;

/// `_zone(name)`: the zone the axis is in; anything that is not a zone name (none, empty, unknown,
/// a folder of the zone database) is UTC, `None` here. This reader catches every error, unlike the
/// alert chart's ([`layout::axis_zone`]).
fn zone(name: Option<&str>) -> Option<Zone> {
    name.filter(|name| !name.is_empty()).and_then(Zone::named)
}

/// `wall + step` as Python adds a `timedelta` to an aware datetime: on the wall clock, whatever the
/// zone's offset does. `None` past Python's years 1 to 9999 (`OverflowError`). Defined here until
/// `py` holds `timedelta` arithmetic.
fn wall_later(wall: NaiveDateTime, step: TimeDelta) -> Option<NaiveDateTime> {
    let moved = wall.checked_add_signed(step)?;
    in_range(moved.and_utc()).map(|at| at.naive_utc())
}

/// `time_ticks(start, end, zone)`: ticks on the zone's whole hours from `start` to `end` (half hours
/// when the window is two hours or less), each `(instant, "16:00")`, the last naming the zone
/// (`16:00 PDT`; `UTC` without one). Past six ticks, every few are kept so six or fewer remain.
///
/// As in Python, the ticks step on the zone's wall clock and are read back with the offset Python's
/// `zoneinfo` gives each wall time: across a clock change two ticks can name one instant (02:00 and
/// 03:00 on the morning clocks go forward) and the repeated hour has one tick. `None` where Python
/// raises: a time outside the years 1 to 9999 (`OverflowError`).
pub fn time_ticks(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    zone_name: Option<&str>,
) -> Option<Vec<(DateTime<Utc>, String)>> {
    let tz = zone(zone_name);
    let (start, end) = (in_range(start)?, in_range(end)?);
    let step = if seconds(end.signed_duration_since(start)) <= 2.0 * 3600.0 {
        TimeDelta::minutes(30)
    } else {
        TimeDelta::hours(1)
    };
    // `start.astimezone(tz)`: the wall clock and its fold.
    let (local, fold) = match &tz {
        Some(tz) => {
            let local = tz.local(start)?;
            (local.wall, local.fold)
        }
        None => (start.naive_utc(), false),
    };
    let to_utc = |wall: NaiveDateTime, fold: bool| -> Option<DateTime<Utc>> {
        match &tz {
            Some(tz) => tz.instant(wall, fold),
            None => in_range(wall.and_utc()),
        }
    };
    // `replace` keeps the fold; a `timedelta` added clears it. Two datetimes in one zone compare by
    // their wall clocks.
    let (mut tick, mut tick_fold) = (
        local.with_minute(0)?.with_second(0)?.with_nanosecond(0)?,
        fold,
    );
    while tick < local {
        (tick, tick_fold) = (wall_later(tick, step)?, false);
    }
    let mut ticks = Vec::new();
    loop {
        let at = to_utc(tick, tick_fold)?;
        if at > end {
            break;
        }
        ticks.push((at, py::strftime(tick, "%H:%M")?));
        (tick, tick_fold) = (wall_later(tick, step)?, false);
    }
    if ticks.len() > 6 {
        let every = ticks.len().div_ceil(6);
        ticks = ticks.into_iter().step_by(every).collect();
    }
    if let Some((at, text)) = ticks.last_mut() {
        let name = match &tz {
            None => "UTC".to_string(),
            Some(tz) => tz.local(*at)?.abbreviation,
        };
        *text = py::rstrip(&format!("{text} {name}")).to_string();
    }
    Some(ticks)
}

/// `_short(name, limit)`: `name` with its runs of whitespace made single spaces, and past `limit`
/// characters, `…` and its last `limit - 1` (`limit` is 20 or 8).
// Cannot overflow: `keep` is taken as at most i64::MAX, so `-keep` fits.
#[allow(clippy::arithmetic_side_effects)]
fn short(name: &str, limit: usize) -> String {
    let name = py::split(name).join(" ");
    if py::len(&name) <= limit {
        return name;
    }
    let keep = i64::try_from(limit.saturating_sub(1)).unwrap_or(i64::MAX);
    format!("{ELLIPSIS}{}", py::slice(&name, Some(-keep), None))
}

/// `_legend_width(labels)`: the legend's width in layout pixels: each label, its colour square and
/// the gaps between.
fn legend_width(labels: &[String], measure: &dyn Measure) -> f64 {
    let mut total = 0.0;
    for label in labels {
        total += measure.ink(label, LABEL_SIZE).width() + 24.0 * AA;
    }
    total / AA
}

/// `legend_labels(names)`: the legend's labels, fitted to [`LEGEND_SHARE`] of the plot's width: the
/// names (each at most 20 characters), else numbered short names (`1 …uffic`), else the numbers
/// alone. The card lists the full names by number whenever the labels aren't the names themselves.
pub fn legend_labels(names: &[String], measure: &dyn Measure) -> Vec<String> {
    let budget = (WIDTH - 2.0 * PAD_X) * LEGEND_SHARE;
    let full: Vec<String> = names.iter().map(|name| short(name, 20)).collect();
    if legend_width(&full, measure) <= budget {
        return full;
    }
    // Cannot overflow: `i` numbers the names.
    #[allow(clippy::arithmetic_side_effects)]
    let numbered: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, name)| format!("{} {}", i + 1, short(name, 8)))
        .collect();
    if legend_width(&numbered, measure) <= budget {
        return numbered;
    }
    (1..=names.len()).map(|i| i.to_string()).collect()
}

/// What [`render_columns`] draws: `render_columns_png`'s arguments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Columns<'a> {
    /// The chart's title.
    pub title: &'a str,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// `(name, values)`: one value per bucket, oldest first, the first series setting the number of
    /// buckets. Series stack in order; a value of 0 or less draws no column.
    pub series: &'a [(String, Vec<f64>)],
    /// Stripes from here to `quiet_until`, else to the end.
    pub quiet_from: Option<DateTime<Utc>>,
    pub quiet_until: Option<DateTime<Utc>>,
    /// The quiet stretch's label, above the plot at the right.
    pub quiet_label: Option<&'a str>,
    /// `red`, else grey.
    pub quiet_tone: &'a str,
    /// `(low, high)`: the normal range, shaded.
    pub normal: Option<(f64, f64)>,
    pub normal_label: &'a str,
    /// Whether the header names each series (with more than one, and no quiet label).
    pub legend: bool,
    /// The legend's labels; [`legend_labels`] of the series' names without them.
    pub legend_names: Option<&'a [String]>,
    /// The zone the time axis is labelled in.
    pub time_zone: Option<&'a str>,
}

/// `render_columns_png(...)`: the chart, or `None` when Python draws none: no series or no buckets,
/// an end not after the start, or anything that raises (Python catches every exception and sends the
/// card without a chart): a time outside the years 1 to 9999, a later series with fewer buckets, a
/// number a label can't print, and what [`layout::Marks`] refuses.
pub fn render_columns(chart: &Columns<'_>, measure: &dyn Measure) -> Option<ChartSpec> {
    let (_, first) = chart.series.first()?;
    if first.is_empty() {
        return None;
    }
    let n = first.len();
    let (start, end) = (in_range(chart.start)?, in_range(chart.end)?);
    if end <= start {
        return None;
    }
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X) * AA);
    let (top, bottom) = (PLOT_TOP * AA, PLOT_BOTTOM * AA);
    // `float(values[i] or 0)`: a later series too short raises `IndexError`.
    let value = |values: &[f64], i: usize| -> Option<f64> {
        let value = *values.get(i)?;
        Some(if value == 0.0 { 0.0 } else { value })
    };
    let mut totals = Vec::with_capacity(n);
    for i in 0..n {
        let bucket: Vec<f64> = chart
            .series
            .iter()
            .map(|(_, values)| value(values, i))
            .collect::<Option<_>>()?;
        totals.push(py::sum(&bucket));
    }
    let peak = py::max(&totals)?;
    let normal_high = chart.normal.map_or(0.0, |(_, high)| high);
    let ceiling = most(most(peak, normal_high), 1.0) * 1.3;
    let window = seconds(end.signed_duration_since(start));
    let x = |at: DateTime<Utc>| -> Option<f64> {
        Some(left + seconds(in_range(at)?.signed_duration_since(start)) / window * (right - left))
    };
    let y = |value: f64| bottom - value / ceiling * (bottom - top);

    // The axes: the floor and the peak on the left; the time ticks along the bottom.
    let mut marks = Marks::new();
    for xy in [
        [(left, top), (left, bottom)],
        [(left, bottom), (right, bottom)],
    ] {
        marks.line(Path::Points(xy.to_vec()), AXIS, layout::STROKE, false)?;
    }
    // `sorted({0.0, peak})`: one level when the peak is 0, and a NaN peak after 0.
    let levels = if peak == 0.0 {
        vec![0.0]
    } else if peak < 0.0 {
        vec![peak, 0.0]
    } else {
        vec![0.0, peak]
    };
    for level in levels {
        let yy = y(level);
        let tick = vec![(left - 4.0 * AA, yy), (left, yy)];
        marks.line(Path::Points(tick), AXIS, layout::STROKE, false)?;
        let text = layout::format_plot_number(level)?;
        let ink = measure.ink(&text, LABEL_SIZE);
        let xy = (
            left - 7.0 * AA - ink.width(),
            yy - ink.height() / 2.0 - ink.top,
        );
        marks.text(xy, &text, MONITOR_INK, LABEL_SIZE)?;
    }
    let mut last_right = -1e9;
    for (at, text) in time_ticks(start, end, chart.time_zone)? {
        let xx = x(at)?;
        let tick = vec![(xx, bottom), (xx, bottom + 4.0 * AA)];
        marks.line(Path::Points(tick), AXIS, layout::STROKE, false)?;
        let w = measure.ink(&text, LABEL_SIZE).width();
        let tx = least(most(xx - w / 2.0, left), right - w);
        if tx < last_right + LABEL_GAP * AA {
            continue;
        }
        marks.text((tx, bottom + 7.0 * AA), &text, MONITOR_INK, LABEL_SIZE)?;
        last_right = tx + w;
    }

    if let Some((low, high)) = chart.normal {
        let (low, high) = (most(0.0, low), most(0.0, high));
        marks.rectangle(Rect::new(left, y(high), right, y(low)), NORMAL_FILL)?;
        let edge = vec![(left, y(high)), (right, y(high))];
        marks.line(Path::Points(edge), NORMAL_EDGE, layout::STROKE, false)?;
    }

    let quiet_label = chart.quiet_label.filter(|label| !label.is_empty());
    if let Some(quiet_from) = chart.quiet_from {
        let qx = most(left, least(right, x(quiet_from)?));
        let qr = match chart.quiet_until {
            None => right,
            Some(until) => most(qx, least(right, x(until)?)),
        };
        let red = chart.quiet_tone == "red";
        let (tone, ink) = if red {
            (QUIET_RED, QUIET_RED_INK)
        } else {
            (QUIET_GREY, QUIET_GREY_INK)
        };
        // Diagonal stripes on a layer of their own, kept only inside the quiet stretch.
        let span = (bottom - top).trunc();
        let stop = py::trunc(qr - qx)? + span;
        let mut stripes = Marks::new();
        let mut k = -span;
        while k < stop {
            let stripe = vec![(qx + k, bottom), (qx + k + span, top)];
            let width = if red {
                2 * layout::STROKE
            } else {
                layout::STROKE
            };
            stripes.line(Path::Points(stripe), tone, width, false)?;
            k += 10.0 * AA;
        }
        marks.layer(Rect::new(qx, top, qr, bottom), stripes)?;
        if let Some(label) = quiet_label {
            let bb = measure.ink(label, LABEL_SIZE);
            let xy = (right - bb.width(), top - bb.height() - 4.0 * AA - bb.top);
            marks.text(xy, label, ink, LABEL_SIZE)?;
        }
    }

    let bucket = (right - left) / n as f64;
    let stacked = chart.series.len() > 1;
    for i in 0..n {
        let mut floor = 0.0;
        for (gi, (_, values)) in chart.series.iter().enumerate() {
            let c = value(values, i)?;
            if c <= 0.0 {
                continue;
            }
            let color = if stacked {
                STACK_COLORS.get(gi).copied().unwrap_or(OTHERS_COLOR)
            } else {
                ORANGE
            };
            let x0 = left + i as f64 * bucket + 2.0 * AA;
            // Cannot overflow: `i` is below `n`.
            #[allow(clippy::arithmetic_side_effects)]
            let x1 = left + (i + 1) as f64 * bucket - 2.0 * AA;
            let column = Rect::new(x0, y(floor + c), most(x0 + AA, x1), y(floor));
            marks.rectangle(column, color)?;
            floor += c;
        }
    }

    let mut header_right = right;
    if let Some((_, high)) = chart.normal {
        // In the right margin, level with the range's top edge, so no column can cover it.
        let bb = measure.ink(chart.normal_label, LABEL_SIZE);
        let ly = y(most(0.0, high)) - bb.height() / 2.0 - bb.top;
        let xy = (right + 4.0 * AA, least(bottom - bb.height(), most(top, ly)));
        marks.text(xy, chart.normal_label, NORMAL_INK, LABEL_SIZE)?;
    }
    if chart.legend && chart.series.len() > 1 && quiet_label.is_none() {
        let mut cursor = right;
        let labels = match chart.legend_names {
            Some(names) => names.to_vec(),
            None => {
                let names: Vec<String> =
                    chart.series.iter().map(|(name, _)| name.clone()).collect();
                legend_labels(&names, measure)
            }
        };
        for gi in (0..chart.series.len()).rev() {
            // Cannot overflow: `gi` is below the number of series.
            #[allow(clippy::arithmetic_side_effects)]
            let name = labels
                .get(gi)
                .cloned()
                .unwrap_or_else(|| (gi + 1).to_string());
            let bb = measure.ink(&name, LABEL_SIZE);
            cursor -= bb.width();
            let ty = top - bb.height() - 4.0 * AA - bb.top;
            let color = STACK_COLORS.get(gi).copied().unwrap_or(OTHERS_COLOR);
            marks.text((cursor, ty), &name, color, LABEL_SIZE)?;
            cursor -= 10.0 * AA;
            let square = Rect::new(
                cursor,
                ty + bb.top + 2.0 * AA,
                cursor + 7.0 * AA,
                ty + bb.top + 9.0 * AA,
            );
            marks.rectangle(square, color)?;
            cursor -= 14.0 * AA;
        }
        header_right = cursor;
    } else if let Some(label) = quiet_label {
        header_right = right - measure.ink(label, LABEL_SIZE).width() - 14.0 * AA;
    }
    title(
        &mut marks,
        chart.title,
        header_right - left - LABEL_GAP * AA,
        measure,
    )?;
    Some(ChartSpec {
        canvas: Canvas {
            size: [(WIDTH * AA) as u32, (HEIGHT * AA) as u32],
            background: BG,
            output: const { [WIDTH as u32 * OUTPUT_SCALE, HEIGHT as u32 * OUTPUT_SCALE] },
        },
        marks: marks.into_marks(),
    })
}

/// `_title(draw, text, font, max_width=...)`: the title, its runs of whitespace made single spaces
/// and shortened to `max_width` canvas pixels, in the band above the plot; nothing when no room.
fn title(marks: &mut Marks, text: &str, max_width: f64, measure: &dyn Measure) -> Option<()> {
    let text = py::split(text).join(" ");
    if text.is_empty() || max_width <= 0.0 {
        return Some(());
    }
    let text = layout::fit_text(&text, max_width, LABEL_SIZE, measure);
    if text.is_empty() {
        return Some(());
    }
    let bb = measure.ink(&text, LABEL_SIZE);
    let ty = most(2.0 * AA, PLOT_TOP * AA - bb.height() - 4.0 * AA - bb.top);
    marks.text((PAD_X * AA, ty), &text, MONITOR_INK, LABEL_SIZE)
}
