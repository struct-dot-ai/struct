//! The alert trend chart: a monitor's value over the window an alert card shows, with its
//! threshold, the firings it marks and its highest point captioned (Python's `render_trend_png`).
//!
//! [`render_trend`] returns a [`ChartSpec`] with the drawing operations in Pillow order. See
//! [`crate::chart_layout`] for the responsibilities of the renderer, with one difference: this chart
//! is not blended onto its background before it is downsampled. Its canvas is kept as it is
//! (RGBA), so where a translucent mark replaced the background, the PNG is translucent too
//! ([`TREND_KEEPS_ALPHA`]).
//!
//! The plot's axes come first, then the title in the band above the plot, the caption of the highest
//! point (or of the sample nearest the time the card names), the shade under the series, a dashed
//! line for each firing in the window (the latest labelled "fired"), the threshold's dashes, the
//! series' smooth line, a dot on each sample of a series of at most [`SPARSE_MARKER_LIMIT`] samples,
//! and the caption last.

use chrono::{DateTime, Utc};

use crate::breadth::BreadthTrend;
use crate::cards::TrendArgs;
use crate::chart_layout::{
    self as layout, div, seconds, Axes, Canvas, ChartSpec, Marks, Measure, Path, Point, Rect, Rgba,
    TimeMarker, AA, BG, CAPTION_SIZE, FIRING_MARKER, HEIGHT, ORANGE, OUTPUT_SCALE, PAD_X,
    PLOT_BOTTOM, PLOT_TOP, WIDTH,
};
use crate::py;

/// The most samples of a series that each get a dot: a handful of readings is not a shape.
pub const SPARSE_MARKER_LIMIT: usize = 8;

/// Whether the trend chart's PNG keeps its canvas's alpha, as Python saves it (`hi.resize(...)` with
/// no blend onto the background). The family charts are blended onto [`BG`] first.
pub const TREND_KEEPS_ALPHA: bool = true;

/// What [`render_trend`] draws: the arguments a card gives `render_trend_png`.
#[derive(Clone, Debug, PartialEq)]
pub struct TrendChart<'a> {
    /// The series; `None` is a gap, left out of the line.
    pub values: &'a [Option<f64>],
    pub threshold: Option<f64>,
    /// The caption of the highest point; `None` captions the series' highest value.
    pub peak_label: Option<&'a str>,
    /// Each value's time. A sample is placed at its time only when every value has one and there is
    /// no gap; otherwise the samples are spaced evenly.
    pub times: Option<&'a [DateTime<Utc>]>,
    pub window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub monitor_name: &'a str,
    pub firings: &'a [DateTime<Utc>],
    /// The zone the time axis is labelled in; `None` is UTC.
    pub time_zone: Option<&'a str>,
    /// The time whose sample the caption goes on, instead of the highest one.
    pub peak_at: Option<DateTime<Utc>>,
    /// The series' colour; `None` is [`ORANGE`].
    pub line_color: Option<Rgba>,
}

/// `x_positions(count, times=..., window_start=..., window_end=...)`: each sample's x in layout
/// pixels. With a window and a time for every sample, each sits at its time; otherwise the samples
/// are spaced evenly across the plot.
pub fn x_positions(
    count: usize,
    times: Option<&[DateTime<Utc>]>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<f64> {
    let inner_w = WIDTH - PAD_X * 2.0;
    if let (Some(times), Some((start, end))) = (times, window) {
        if times.len() == count && count > 0 {
            let span = seconds(end.signed_duration_since(start));
            let span = if span <= 0.0 { 1.0 } else { span };
            return times
                .iter()
                .map(|at| PAD_X + (seconds(at.signed_duration_since(start)) / span) * inner_w)
                .collect();
        }
    }
    let last = count.saturating_sub(1).max(1) as f64;
    (0..count)
        .map(|index| PAD_X + (index as f64 / last) * inner_w)
        .collect()
}

/// `_plot_points(series, ...)`: each sample's point on the canvas. `None` where the value range is
/// empty (`ZeroDivisionError`).
fn plot_points(
    series: &[f64],
    floor: f64,
    ceiling: f64,
    times: Option<&[DateTime<Utc>]>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Option<Vec<Point>> {
    let xs = x_positions(series.len(), times, window);
    let inner_h = (PLOT_BOTTOM - PLOT_TOP) * AA;
    xs.iter()
        .zip(series)
        .map(|(x, value)| {
            let y = PLOT_BOTTOM * AA - div(value - floor, ceiling - floor)? * inner_h;
            Some((x * AA, y))
        })
        .collect()
}

/// The index of the time nearest `target`, the first of equals (Python's `min` with a key).
fn nearest(times: &[DateTime<Utc>], target: DateTime<Utc>) -> Option<usize> {
    let distance = |at: &DateTime<Utc>| seconds(at.signed_duration_since(target)).abs();
    let mut best: Option<(usize, f64)> = None;
    for (index, at) in times.iter().enumerate() {
        let d = distance(at);
        match best {
            Some((_, kept)) if d >= kept => {}
            _ => best = Some((index, d)),
        }
    }
    best.map(|(index, _)| index)
}

/// `render_trend_png(values, ...)` up to the PNG: the chart's spec, or `None` where Python draws
/// nothing (nothing known: no value, no threshold and no window) or raises.
pub fn render_trend(chart: &TrendChart<'_>, measure: &dyn Measure) -> Option<ChartSpec> {
    let series: Vec<f64> = chart.values.iter().flatten().copied().collect();
    if series.is_empty() && chart.threshold.is_none() && chart.window.is_none() {
        return None;
    }
    let (floor, ceiling) = layout::value_bounds(&series, chart.threshold);
    let series_max = if series.is_empty() {
        floor
    } else {
        py::max(&series)?
    };
    // A time per value, or none: a gap leaves fewer samples than times.
    let anchors = plot_points(&series, floor, ceiling, chart.times, chart.window)?;
    let mut marks = Marks::new();
    layout::draw_axes(
        &mut marks,
        &Axes {
            floor,
            ceiling,
            series_max,
            window: chart.window,
            plot_top: PLOT_TOP,
            plot_bottom: PLOT_BOTTOM,
            time_labels: true,
            threshold: chart.threshold,
            time_zone: chart.time_zone,
        },
        measure,
    )?;
    let mut header: Vec<Rect> = Vec::new();
    if let Some(title) =
        layout::draw_monitor_label(&mut marks, chart.monitor_name, PLOT_TOP, measure)?
    {
        header.push(title);
    }
    let mut captioned: &[Point] = &anchors;
    if let (Some(peak_at), Some(times)) = (chart.peak_at, chart.times) {
        if times.len() == anchors.len() && !anchors.is_empty() {
            let index = nearest(times, peak_at)?;
            captioned = anchors.get(index..=index)?;
        }
    }
    let peak = if anchors.is_empty() {
        None
    } else {
        let label = match chart.peak_label {
            Some(label) => label.to_string(),
            None => peak_label_text(&series)?,
        };
        layout::peak_label_layout(captioned, &label, PLOT_TOP, &header, measure)
    };
    let mut taken = header;
    if let Some(peak) = &peak {
        taken.push(peak.area);
    }
    let curve = if anchors.len() >= 2 {
        layout::smooth_path(&anchors)?
    } else {
        Vec::new()
    };
    let threshold_line = match chart.threshold {
        Some(threshold) => {
            let y = layout::y_for(threshold, floor, ceiling, PLOT_TOP, PLOT_BOTTOM)?;
            vec![(PAD_X * AA, y), ((WIDTH - PAD_X) * AA, y)]
        }
        None => Vec::new(),
    };
    let mut lines: Vec<&[Point]> = vec![&curve];
    if chart.threshold.is_some() {
        lines.push(&threshold_line);
    }
    if !curve.is_empty() {
        layout::draw_fill(
            &mut marks,
            &Path::smooth(anchors.clone()),
            PLOT_BOTTOM,
            chart.line_color,
        )?;
    }
    let ordered = layout::sorted_by(chart.firings.to_vec(), |a, b| a < b);
    let count = ordered.len();
    for (index, at) in ordered.into_iter().enumerate() {
        let label = if index.saturating_add(1) == count {
            "fired"
        } else {
            ""
        };
        layout::draw_time_marker(
            &mut marks,
            &TimeMarker {
                at: Some(at),
                label,
                ink: FIRING_MARKER,
                window: chart.window,
                plot_top: PLOT_TOP,
                plot_bottom: PLOT_BOTTOM,
            },
            &mut taken,
            &lines,
            measure,
        )?;
    }
    layout::draw_threshold(
        &mut marks,
        floor,
        ceiling,
        chart.threshold,
        PLOT_TOP,
        PLOT_BOTTOM,
    )?;
    if !curve.is_empty() {
        layout::draw_line(&mut marks, Path::smooth(anchors.clone()), chart.line_color)?;
    }
    if !anchors.is_empty() && anchors.len() <= SPARSE_MARKER_LIMIT {
        let r = 4.0 * AA;
        for &(x, y) in &anchors {
            marks.ellipse(
                Rect::new(x - r, y - r, x + r, y + r),
                Some(chart.line_color.unwrap_or(ORANGE)),
                None,
                1,
            )?;
        }
    }
    if let Some(peak) = peak {
        marks.text(
            (peak.x, peak.y),
            &peak.text,
            layout::peak_color(chart.line_color),
            CAPTION_SIZE,
        )?;
    }
    Some(ChartSpec {
        canvas: Canvas {
            size: [(WIDTH * AA) as u32, (HEIGHT * AA) as u32],
            background: BG,
            output: const { [WIDTH as u32 * OUTPUT_SCALE, HEIGHT as u32 * OUTPUT_SCALE] },
        },
        marks: marks.into_marks(),
    })
}

/// `peak_label_text(values)`: the series' highest value as the plot prints it; empty for none.
pub fn peak_label_text(series: &[f64]) -> Option<String> {
    if series.is_empty() {
        return Some(String::new());
    }
    layout::format_plot_number(py::max(series)?)
}

/// A colour a card gives as four integers, as Pillow reads one: `None` when a part is outside 0 to
/// 255, which no card gives.
pub fn rgba(color: (i64, i64, i64, i64)) -> Option<Rgba> {
    let part = |c: i64| u8::try_from(c).ok();
    Some([
        part(color.0)?,
        part(color.1)?,
        part(color.2)?,
        part(color.3)?,
    ])
}

/// An A card's chart (`ChartImage::Trend`): its spec, or `None` where Python draws nothing.
pub fn render_card_trend(args: &TrendArgs, measure: &dyn Measure) -> Option<ChartSpec> {
    let values: Vec<Option<f64>> = args.values.iter().copied().map(Some).collect();
    render_trend(
        &TrendChart {
            values: &values,
            threshold: args.threshold,
            peak_label: args.peak_label.as_deref(),
            times: Some(&args.times),
            window: Some((args.window_start, args.window_end)),
            monitor_name: &args.monitor_name,
            firings: &args.firings,
            time_zone: args.time_zone.as_deref(),
            peak_at: args.peak_at,
            line_color: Some(rgba(args.line_color)?),
        },
        measure,
    )
}

/// Family B's breadth chart (`ChartImage::Breadth`): the same chart, as [`crate::breadth`] gives its
/// arguments.
pub fn render_breadth_trend(trend: &BreadthTrend, measure: &dyn Measure) -> Option<ChartSpec> {
    render_trend(
        &TrendChart {
            values: &trend.values,
            threshold: trend.threshold,
            peak_label: None,
            times: Some(&trend.times),
            window: Some((trend.window_start, trend.window_end)),
            monitor_name: &trend.monitor_name,
            firings: &trend.firings,
            time_zone: trend.time_zone.as_deref(),
            peak_at: None,
            line_color: Some(trend.line_color),
        },
        measure,
    )
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::chart_layout::{Mark, Monospace};

    fn at(minute: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 9, 15, 0, 0).unwrap() + chrono::TimeDelta::minutes(minute)
    }

    fn chart<'a>(values: &'a [Option<f64>], times: &'a [DateTime<Utc>]) -> TrendChart<'a> {
        TrendChart {
            values,
            threshold: Some(10.0),
            peak_label: None,
            times: Some(times),
            window: Some((at(0), at(60))),
            monitor_name: "checkout-api 5xx rate",
            firings: &[],
            time_zone: None,
            peak_at: None,
            line_color: None,
        }
    }

    fn texts(spec: &ChartSpec) -> Vec<String> {
        spec.marks
            .iter()
            .filter_map(|mark| match mark {
                Mark::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn samples_sit_at_their_times_unless_a_gap_leaves_them_evenly_spaced() {
        let window = Some((at(0), at(60)));
        let times = [at(0), at(30), at(60)];
        assert_eq!(
            x_positions(3, Some(&times), window),
            vec![PAD_X, WIDTH / 2.0, WIDTH - PAD_X]
        );
        let uneven = [at(0), at(15), at(60)];
        assert_eq!(x_positions(3, Some(&uneven), window)[1], PAD_X + 156.0);
        assert_eq!(
            x_positions(2, Some(&uneven), window),
            vec![PAD_X, WIDTH - PAD_X]
        );
        assert_eq!(x_positions(1, None, None), vec![PAD_X]);
    }

    #[test]
    fn the_chart_is_titled_captioned_and_marks_its_latest_firing() {
        let times: Vec<_> = (0..13).map(|i| at(i * 5)).collect();
        let values: Vec<Option<f64>> = [1, 2, 3, 2, 4, 8, 12, 11, 9, 14, 13, 12, 11]
            .iter()
            .map(|v| Some(f64::from(*v)))
            .collect();
        let firings = [at(30), at(10)];
        let spec = render_trend(
            &TrendChart {
                firings: &firings,
                ..chart(&values, &times)
            },
            &Monospace,
        )
        .unwrap();
        assert_eq!(spec.canvas.size, [2880, 776]);
        assert_eq!(spec.canvas.output, [1440, 388]);
        let texts = texts(&spec);
        assert!(texts.contains(&"checkout-api 5xx rate".to_string()));
        assert_eq!(texts.iter().filter(|t| *t == "fired").count(), 1);
        assert_eq!(texts.last().map(String::as_str), Some("14"));
        // Thirteen samples are a shape: no dot on each.
        assert!(!spec
            .marks
            .iter()
            .any(|mark| matches!(mark, Mark::Ellipse { .. })));
    }

    #[test]
    fn a_handful_of_samples_gets_a_dot_each_and_the_named_value_its_caption() {
        let times = [at(0), at(20), at(40)];
        let values = [Some(3.0), Some(9.0), Some(5.0)];
        let spec = render_trend(
            &TrendChart {
                peak_label: Some("5 ms"),
                peak_at: Some(at(41)),
                line_color: Some([224, 30, 90, 255]),
                ..chart(&values, &times)
            },
            &Monospace,
        )
        .unwrap();
        let dots: Vec<_> = spec
            .marks
            .iter()
            .filter_map(|mark| match mark {
                Mark::Ellipse { fill, .. } => *fill,
                _ => None,
            })
            .collect();
        assert_eq!(dots, vec![[224, 30, 90, 255]; 3]);
        assert_eq!(texts(&spec).last().map(String::as_str), Some("5 ms"));
    }

    #[test]
    fn nothing_known_draws_nothing_and_a_color_out_of_range_is_refused() {
        let empty = TrendChart {
            threshold: None,
            window: None,
            ..chart(&[], &[])
        };
        assert_eq!(render_trend(&empty, &Monospace), None);
        assert_eq!(rgba((1, 2, 3, 255)), Some([1, 2, 3, 255]));
        assert_eq!(rgba((256, 2, 3, 255)), None);
        assert_eq!(rgba((-1, 2, 3, 255)), None);
    }
}
