//! What every card chart shares: the chart spec a drawer draws, the alert chart's layout and palette,
//! and the decisions the charts all make alike.
//!
//! [`crate::chart_lines`], [`crate::columns`], [`crate::chart_band`] and
//! [`crate::chart_projection`] return a [`ChartSpec`] describing the canvas and
//! the ordered drawing calls with their arguments. The renderer follows Pillow's
//! drawing order and produces the PNG.
//!
//! Two things stay the drawer's.
//!
//! - **Measuring text.** Where a label goes depends on the size of its text: a chart measures a text
//!   before it places it, shortens a title or a name, or leaves a label out. A font measures text,
//!   so every function here that needs a measure takes a [`Measure`], and the crate measures nothing.
//!   Given a measure that answers as Pillow's `ImageDraw.textbbox` does with the drawer's font, the
//!   spec puts every label where Python's chart puts it.
//! - **Painting.** A mark is one Pillow call on an RGBA canvas [`AA`] times the layout's size (see
//!   [`Mark`]). A translucent mark replaces the pixels under it rather than blending with them, as
//!   Pillow's RGBA drawing does. The finished canvas is blended onto [`Canvas::background`] and
//!   downsampled (Lanczos) to [`Canvas::output`] pixels: the PNG.
//!
//! Where Pillow refuses a call, Python's chart is not drawn, and the port answers `None`: a rectangle
//! or an ellipse whose corners are the wrong way round, a curve joint beside a point that is not a
//! number, a polygon of fewer than two points, text at a position that is not a number.

use std::hint::black_box;

use chrono::{DateTime, NaiveDateTime, TimeDelta, Timelike, Utc};
use struct_ql::json::{object, Json};

use crate::py;
use crate::zone::Zone;

// The layout, in layout pixels: the PNG has `OUTPUT_SCALE` times as many, the canvas `AA` times.

/// The chart's width.
pub const WIDTH: f64 = 720.0;
/// The plot's top; the band above it holds the title.
pub const PLOT_TOP: f64 = 28.0;
/// The plot's bottom: the time axis.
pub const PLOT_BOTTOM: f64 = 168.0;
/// The room below the plot for the time axis: a tick, a gap and a line of labels.
pub const X_LABEL_BAND: f64 = 26.0;
/// The chart's height.
pub const HEIGHT: f64 = PLOT_BOTTOM + X_LABEL_BAND;
/// The margins left and right of the plot; the y-axis numbers sit in the left one.
pub const PAD_X: f64 = 48.0;
/// The PNG's pixels per layout pixel: two, so the chart stays sharp on high-density screens.
pub const OUTPUT_SCALE: u32 = 2;
/// The canvas's pixels per layout pixel: twice the PNG's, downsampled when the chart is finished.
pub const AA: f64 = 4.0;
/// The clear space a label keeps from another label.
pub const LABEL_GAP: f64 = 10.0;
/// The clear space a marker's label keeps from a line it is not on.
pub const LINE_GAP: f64 = 6.0;
/// The share of the value range left free above the highest value.
pub const TOP_PAD: f64 = 0.12;
/// The font size of the chart's title, axis numbers, time labels and line names, in canvas pixels
/// (11 layout pixels).
pub const LABEL_SIZE: u32 = 44;
/// The font size of a caption on the plot (a peak, a crossing), in canvas pixels (14 layout pixels).
pub const CAPTION_SIZE: u32 = 56;
/// What a shortened text ends with.
pub const ELLIPSIS: &str = "\u{2026}";

/// [`AA`] as a line width: the thinnest line a chart draws.
pub(crate) const STROKE: u32 = 4;

// The palette.

/// The chart's background.
pub const BG: Rgba = [26, 29, 33, 255];
/// A series' line, unless the card gives it a colour.
pub const ORANGE: Rgba = [235, 113, 31, 255];
/// The shade under a series, unless the card gives the series a colour.
pub const FILL: Rgba = [235, 113, 31, 28];
/// The peak's caption, unless the card gives the series a colour.
pub const PEAK: Rgba = [235, 168, 96, 255];
/// The threshold's number on the axis.
pub const THRESHOLD_INK: Rgba = [210, 150, 88, 255];
/// The title, the axis numbers and the time labels.
pub const MONITOR_INK: Rgba = [168, 166, 162, 255];
/// The threshold's dashes.
pub const DOTTED: Rgba = [235, 150, 80, 200];
/// The axes and their ticks.
pub const AXIS: Rgba = [96, 99, 103, 255];
/// The firing's dashed marker and its label.
pub const FIRING_MARKER: Rgba = [214, 216, 219, 200];

/// The folders of Python's zone database (tzdata 2024a). `ZoneInfo` of one raises
/// `IsADirectoryError`, which the alert chart's zone reader does not catch.
const ZONE_FOLDERS: [&str; 20] = [
    "Africa",
    "America",
    "America/Argentina",
    "America/Indiana",
    "America/Kentucky",
    "America/North_Dakota",
    "Antarctica",
    "Arctic",
    "Asia",
    "Atlantic",
    "Australia",
    "Brazil",
    "Canada",
    "Chile",
    "Etc",
    "Europe",
    "Indian",
    "Mexico",
    "Pacific",
    "US",
];

/// The most steps [`smooth_path`] takes along one curve, every gap between its anchors together
/// ([`curve_steps`]); each step is one point of the curve. Python would go on for minutes and
/// gigabytes past this; no chart comes near it (a plot is under 3,000 canvas pixels wide, so a curve
/// across it takes under 750 steps).
const MOST_STEPS: f64 = 16_777_216.0;

// ------------------------------------------------------------------------------------------ the spec

/// A colour: red, green, blue and alpha, 0 to 255.
pub type Rgba = [u8; 4];

/// A point on the canvas, in canvas pixels: `(x, y)`, with y growing down.
pub type Point = (f64, f64);

/// A box on the canvas, in canvas pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl Rect {
    pub fn new(left: f64, top: f64, right: f64, bottom: f64) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Where `ink` is when its text is drawn at `(x, y)`.
    pub fn placed(x: f64, y: f64, ink: Ink) -> Rect {
        Rect::new(x + ink.left, y + ink.top, x + ink.right, y + ink.bottom)
    }

    /// `[left, top, right, bottom]`.
    pub fn to_json(&self) -> Json {
        Json::Array(vec![
            number(self.left),
            number(self.top),
            number(self.right),
            number(self.bottom),
        ])
    }
}

/// A text's ink, as Pillow's `ImageDraw.textbbox((0, 0), text, font=font)` gives it: its left, top,
/// right and bottom edges from the point the text is drawn at, in canvas pixels. Empty text has
/// none: all four are 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ink {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl Ink {
    pub fn width(&self) -> f64 {
        self.right - self.left
    }

    pub fn height(&self) -> f64 {
        self.bottom - self.top
    }
}

/// How the drawer's font measures text: the one thing a chart's layout reads that the crate does not
/// decide.
///
/// A measure answers for a text at one size as Pillow's `textbbox` answers with the drawer's font at
/// that size (for a text with line breaks, the box of all its lines). Its boxes are finite, with
/// `right` not left of `left` and `bottom` not above `top`; a layout given others may answer `None`.
pub trait Measure {
    /// `text`'s ink at `size` pixels ([`LABEL_SIZE`] or [`CAPTION_SIZE`]).
    fn ink(&self, text: &str, size: u32) -> Ink;
}

/// The points of a line or a polygon.
#[derive(Clone, Debug, PartialEq)]
pub enum Path {
    /// These points, in order.
    Points(Vec<Point>),
    /// The smooth curve through `anchors` ([`smooth_path`]) from its point `from` to its end, then
    /// the points `then`. A chart's series is drawn this way: the anchors are its samples.
    Smooth {
        anchors: Vec<Point>,
        from: usize,
        then: Vec<Point>,
    },
}

impl Path {
    /// The smooth curve through `anchors`, whole.
    pub fn smooth(anchors: Vec<Point>) -> Path {
        Path::Smooth {
            anchors,
            from: 0,
            then: Vec::new(),
        }
    }

    /// Every point, in order. `None` where [`smooth_path`] refuses the anchors, which a path a chart
    /// built never holds.
    pub fn points(&self) -> Option<Vec<Point>> {
        match self {
            Path::Points(points) => Some(points.clone()),
            Path::Smooth {
                anchors,
                from,
                then,
            } => {
                let mut points: Vec<Point> =
                    smooth_path(anchors)?.into_iter().skip(*from).collect();
                points.extend_from_slice(then);
                Some(points)
            }
        }
    }

    /// This path with `more` points after it.
    pub fn then(&self, more: &[Point]) -> Path {
        match self {
            Path::Points(points) => Path::Points([points.as_slice(), more].concat()),
            Path::Smooth {
                anchors,
                from,
                then,
            } => Path::Smooth {
                anchors: anchors.clone(),
                from: *from,
                then: [then.as_slice(), more].concat(),
            },
        }
    }

    /// `[[x, y], ...]`, or `{"smooth": anchors, "from": n, "then": [[x, y], ...]}`.
    pub fn to_json(&self) -> Json {
        match self {
            Path::Points(points) => points_json(points),
            Path::Smooth {
                anchors,
                from,
                then,
            } => object(vec![
                ("smooth", points_json(anchors)),
                ("from", Json::Int(*from as i128)),
                ("then", points_json(then)),
            ]),
        }
    }
}

/// One drawing call, with the arguments Pillow's `ImageDraw` receives. Coordinates are canvas pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    /// `line(xy, fill, width, joint)`: straight segments through the points, `width` pixels wide,
    /// and with `curve` Pillow's rounded joints (`joint="curve"`).
    Line {
        xy: Path,
        fill: Rgba,
        width: u32,
        curve: bool,
    },
    /// `polygon(xy, fill)`: the shape the points enclose, filled, with no outline.
    Polygon { xy: Path, fill: Rgba },
    /// `rectangle(xy, fill)`: filled, with no outline; both edges are inside it.
    Rectangle { xy: Rect, fill: Rgba },
    /// `ellipse(xy, fill, outline, width)`: the ellipse inside the box, filled and outlined
    /// `width` pixels wide where it has those.
    Ellipse {
        xy: Rect,
        fill: Option<Rgba>,
        outline: Option<Rgba>,
        width: u32,
    },
    /// `text(xy, text, fill, font)`: the text drawn from `xy` as Pillow draws it (anchor `la`: its
    /// left edge, at the font's ascender; a line break starts a new line), in the chart's font at
    /// `size` pixels.
    Text {
        xy: Point,
        text: String,
        fill: Rgba,
        size: u32,
    },
    /// `marks` drawn on a transparent canvas of their own, kept only inside `clip` (both edges in),
    /// and that composited over the chart: columns' stripes for a quiet stretch.
    Layer { clip: Rect, marks: Vec<Mark> },
}

impl Mark {
    /// The mark as JSON, keyed by `draw`: the call's name, then its arguments by Pillow's names.
    pub fn to_json(&self) -> Json {
        match self {
            Mark::Line {
                xy,
                fill,
                width,
                curve,
            } => object(vec![
                ("draw", Json::Str("line".to_string())),
                ("xy", xy.to_json()),
                ("fill", color_json(*fill)),
                ("width", Json::Int(i128::from(*width))),
                (
                    "joint",
                    if *curve {
                        Json::Str("curve".to_string())
                    } else {
                        Json::Null
                    },
                ),
            ]),
            Mark::Polygon { xy, fill } => object(vec![
                ("draw", Json::Str("polygon".to_string())),
                ("xy", xy.to_json()),
                ("fill", color_json(*fill)),
            ]),
            Mark::Rectangle { xy, fill } => object(vec![
                ("draw", Json::Str("rectangle".to_string())),
                ("xy", xy.to_json()),
                ("fill", color_json(*fill)),
            ]),
            Mark::Ellipse {
                xy,
                fill,
                outline,
                width,
            } => object(vec![
                ("draw", Json::Str("ellipse".to_string())),
                ("xy", xy.to_json()),
                ("fill", fill.map_or(Json::Null, color_json)),
                ("outline", outline.map_or(Json::Null, color_json)),
                ("width", Json::Int(i128::from(*width))),
            ]),
            Mark::Text {
                xy,
                text,
                fill,
                size,
            } => object(vec![
                ("draw", Json::Str("text".to_string())),
                ("xy", point_json(*xy)),
                ("text", Json::Str(text.clone())),
                ("fill", color_json(*fill)),
                ("size", Json::Int(i128::from(*size))),
            ]),
            Mark::Layer { clip, marks } => object(vec![
                ("draw", Json::Str("layer".to_string())),
                ("clip", clip.to_json()),
                (
                    "marks",
                    Json::Array(marks.iter().map(Mark::to_json).collect()),
                ),
            ]),
        }
    }
}

/// The canvas a chart is drawn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Canvas {
    /// Its width and height, in canvas pixels.
    pub size: [u32; 2],
    /// Its colour before the first mark, and what the finished canvas is blended onto.
    pub background: Rgba,
    /// The PNG's width and height, in pixels.
    pub output: [u32; 2],
}

/// A chart, as data: what to draw and in which order, with every decision made.
#[derive(Clone, Debug, PartialEq)]
pub struct ChartSpec {
    pub canvas: Canvas,
    pub marks: Vec<Mark>,
}

impl ChartSpec {
    /// `{"canvas": {"size", "background", "output"}, "marks": [...]}`.
    pub fn to_json(&self) -> Json {
        let pair = |[a, b]: [u32; 2]| Json::Array(vec![Json::Int(a.into()), Json::Int(b.into())]);
        object(vec![
            (
                "canvas",
                object(vec![
                    ("size", pair(self.canvas.size)),
                    ("background", color_json(self.canvas.background)),
                    ("output", pair(self.canvas.output)),
                ]),
            ),
            (
                "marks",
                Json::Array(self.marks.iter().map(Mark::to_json).collect()),
            ),
        ])
    }

    /// [`ChartSpec::to_json`] written the same way every time: sorted keys, no spaces, every
    /// character past ASCII escaped, NaN and the infinities as Python spells them.
    pub fn to_text(&self) -> String {
        py::json_dumps(&self.to_json(), true, (",", ":"))
    }
}

/// A float as the spec writes one: NaN and the infinities as Python spells them.
fn number(value: f64) -> Json {
    if value.is_nan() {
        Json::Str("NaN".to_string())
    } else if value == f64::INFINITY {
        Json::Str("Infinity".to_string())
    } else if value == f64::NEG_INFINITY {
        Json::Str("-Infinity".to_string())
    } else {
        Json::Float(value)
    }
}

fn point_json(point: Point) -> Json {
    Json::Array(vec![number(point.0), number(point.1)])
}

fn points_json(points: &[Point]) -> Json {
    Json::Array(points.iter().copied().map(point_json).collect())
}

fn color_json(color: Rgba) -> Json {
    Json::Array(color.iter().map(|c| Json::Int(i128::from(*c))).collect())
}

/// A chart's marks as it draws them, refusing what Pillow refuses: each method answers `None` where
/// Pillow's call raises, and then the chart is not drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Marks(Vec<Mark>);

impl Marks {
    pub fn new() -> Marks {
        Marks(Vec::new())
    }

    /// The marks drawn so far, in order.
    pub fn as_slice(&self) -> &[Mark] {
        &self.0
    }

    pub fn into_marks(self) -> Vec<Mark> {
        self.0
    }

    /// [`Mark::Line`]. Pillow refuses curve joints wider than 4 pixels on no points, and wider than 8
    /// beside a point whose direction is not a number (`ValueError` from `math.ceil`).
    pub fn line(&mut self, xy: Path, fill: Rgba, width: u32, curve: bool) -> Option<()> {
        if curve && width > 4 {
            let points = xy.points()?;
            if points.is_empty() {
                return None;
            }
            if width > 8 {
                let aimless = |a: &Point, b: &Point| (b.0 - a.0).is_nan() || (a.1 - b.1).is_nan();
                for three in points.windows(3) {
                    if let [a, b, c] = three {
                        if aimless(a, b) || aimless(b, c) {
                            return None;
                        }
                    }
                }
            }
        }
        self.0.push(Mark::Line {
            xy,
            fill,
            width,
            curve,
        });
        Some(())
    }

    /// [`Mark::Polygon`]. Pillow refuses fewer than two points (`TypeError`).
    pub fn polygon(&mut self, xy: Path, fill: Rgba) -> Option<()> {
        if xy.points()?.len() < 2 {
            return None;
        }
        self.0.push(Mark::Polygon { xy, fill });
        Some(())
    }

    /// [`Mark::Rectangle`]. Pillow refuses a right edge left of the left one, or a bottom above the
    /// top (`ValueError`).
    pub fn rectangle(&mut self, xy: Rect, fill: Rgba) -> Option<()> {
        upright(xy)?;
        self.0.push(Mark::Rectangle { xy, fill });
        Some(())
    }

    /// [`Mark::Ellipse`], refused as [`Marks::rectangle`] is.
    pub fn ellipse(
        &mut self,
        xy: Rect,
        fill: Option<Rgba>,
        outline: Option<Rgba>,
        width: u32,
    ) -> Option<()> {
        upright(xy)?;
        self.0.push(Mark::Ellipse {
            xy,
            fill,
            outline,
            width,
        });
        Some(())
    }

    /// [`Mark::Text`]. Pillow takes the position as whole pixels first: it refuses NaN (`ValueError`),
    /// the infinities (`OverflowError`), and a position past a 64-bit integer (`SystemError`).
    pub fn text(&mut self, xy: Point, text: &str, fill: Rgba, size: u32) -> Option<()> {
        let whole = |c: f64| c.is_finite() && c.abs() < 9.223_372_036_854_776e18; // 2^63
        if !whole(xy.0) || !whole(xy.1) {
            return None;
        }
        self.0.push(Mark::Text {
            xy,
            text: text.to_string(),
            fill,
            size,
        });
        Some(())
    }

    /// [`Mark::Layer`]: `marks` kept inside `clip`, refused as [`Marks::rectangle`] is (the clip is a
    /// rectangle drawn on a mask).
    pub fn layer(&mut self, clip: Rect, marks: Marks) -> Option<()> {
        upright(clip)?;
        self.0.push(Mark::Layer {
            clip,
            marks: marks.0,
        });
        Some(())
    }
}

/// `Some` when Pillow takes `xy` as a box: no edge the wrong way round (NaN compares as not).
fn upright(xy: Rect) -> Option<()> {
    (!(xy.right < xy.left || xy.bottom < xy.top)).then_some(())
}

// -------------------------------------------------------------------------- Python's arithmetic
//
// Python-compatible chart calculations: `min`,
// `max` and division of two floats, `timedelta.total_seconds()`, an aware datetime plus a
// `timedelta`, a `timedelta` times a float, and a float to a whole power.

/// Python's `min(a, b)` for two floats: `a`, unless `b` compares less (so a NaN `a` stays, and a NaN
/// `b` loses), as [`py::min`] does for a list.
pub(crate) fn least(a: f64, b: f64) -> f64 {
    if b < a {
        b
    } else {
        a
    }
}

/// Python's `max(a, b)` for two floats; see [`least`].
pub(crate) fn most(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// Python's `a / b` for floats: `None` where Python raises `ZeroDivisionError`, for any `a`.
pub(crate) fn div(a: f64, b: f64) -> Option<f64> {
    (b != 0.0).then(|| a / b)
}

/// `delta.total_seconds()`: its microseconds over a million, as Python divides two integers: the
/// float nearest the exact quotient, ties to even.
pub(crate) fn seconds(delta: TimeDelta) -> f64 {
    // Cannot overflow: a TimeDelta's whole seconds fit an i64, so its microseconds fit an i128.
    #[allow(clippy::arithmetic_side_effects)]
    let micros = i128::from(delta.num_seconds()) * 1_000_000 + i128::from(delta.subsec_micros());
    let rough = micros as f64 / 1e6;
    if micros.unsigned_abs() <= 1 << 53 {
        return rough; // the microseconds are exact as a float, so the division rounds once
    }
    nearest_quotient(micros.unsigned_abs(), 1_000_000, rough.abs()).map_or(rough, |q| {
        if micros < 0 {
            -q
        } else {
            q
        }
    })
}

/// The float nearest `n / d`, ties to even, given `rough`, a float within a few units in the last
/// place of it: the candidates around `rough` compared exactly. `None` where the comparison would
/// not fit 128 bits, which no span between Python's datetimes comes near.
// Cannot overflow: a float's binary exponent is within -1074..=972, and `scale` is below 120.
#[allow(clippy::arithmetic_side_effects)]
fn nearest_quotient(n: u128, d: u128, rough: f64) -> Option<f64> {
    let (mut low, mut high) = (rough, rough);
    for _ in 0..3 {
        (low, high) = (low.next_down(), high.next_up());
    }
    let mut candidates = Vec::new();
    let mut candidate = low;
    while candidate <= high {
        let bits = candidate.to_bits();
        let field = ((bits >> 52) & 0x7ff) as i32;
        let fraction = u128::from(bits & ((1 << 52) - 1));
        candidates.push(match field {
            0 => (candidate, fraction, -1074),
            _ => (candidate, fraction | (1 << 52), field - 1075),
        });
        candidate = candidate.next_up();
    }
    // Each candidate is m × 2^e: compare m × 2^(e + scale) × d with n × 2^scale.
    let scale = candidates.iter().map(|c| (-c.2).max(0)).max()?;
    if scale >= 120 {
        return None;
    }
    let target = n.checked_mul(1 << scale)?;
    let mut best: Option<(f64, u128, u128)> = None;
    for (candidate, m, exponent) in candidates {
        let shift = u32::try_from(exponent + scale).ok().filter(|s| *s < 120)?;
        let error = m.checked_mul(1 << shift)?.checked_mul(d)?.abs_diff(target);
        let better = match best {
            None => true,
            Some((_, least, kept)) => {
                error < least || (error == least && m % 2 == 0 && kept % 2 == 1)
            }
        };
        if better {
            best = Some((candidate, error, m));
        }
    }
    best.map(|b| b.0)
}

/// `at + delta` for an aware datetime: `None` outside Python's years 1 to 9999 (`OverflowError`).
pub(crate) fn later(at: DateTime<Utc>, delta: TimeDelta) -> Option<DateTime<Utc>> {
    let moved = at.checked_add_signed(delta)?;
    py::PyDateTime::from_utc(moved).utc()
}

/// `at.astimezone(timezone.utc)`, as the charts read every time they are given: `None` outside
/// Python's years 1 to 9999 (`OverflowError`).
pub(crate) fn in_range(at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    py::PyDateTime::from_utc(at).utc()
}

/// `delta * ratio` for a float ratio, as Python multiplies a `timedelta`: its microseconds times the
/// ratio's exact fraction (`ratio.as_integer_ratio()`), rounded half to even. `None` for a ratio
/// that is not a number or past 2^64, and past what chrono holds.
// Cannot overflow: a TimeDelta's microseconds fit an i128, a finite float's binary exponent is
// within -1074..=971, and its mantissa is below 2^53. The product and the shift are checked.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn scaled(delta: TimeDelta, ratio: f64) -> Option<TimeDelta> {
    if !ratio.is_finite() || ratio.abs() >= 18_446_744_073_709_551_616.0 {
        return None;
    }
    let micros = i128::from(delta.num_seconds()) * 1_000_000 + i128::from(delta.subsec_micros());
    let bits = ratio.to_bits();
    let field = ((bits >> 52) & 0x7ff) as i32;
    let fraction = i128::from(bits & ((1 << 52) - 1));
    let (mantissa, exponent) = match field {
        0 => (fraction, -1074),
        _ => (fraction | (1 << 52), field - 1075),
    };
    let mantissa = if ratio < 0.0 { -mantissa } else { mantissa };
    let product = micros.checked_mul(mantissa)?;
    let quotient = if exponent >= 0 {
        product.checked_mul(1 << u32::try_from(exponent).ok()?)?
    } else {
        let shift = u32::try_from(-exponent).ok()?;
        if shift >= 127 {
            // The divisor is past any product: the quotient rounds to zero (a tie needs a product
            // of half the divisor, which 2^126 is past).
            0
        } else {
            nearest_whole(product, 1 << shift)
        }
    };
    Some(TimeDelta::microseconds(i64::try_from(quotient).ok()?))
}

/// `n / d` rounded to a whole number, ties to even, for `d` > 0: Python's `divide_nearest`.
// Cannot overflow: `d` is 2^1 to 2^126 (`scaled`'s divisor), so `2 * r` < 2^127 and |q| ≤ 2^126.
#[allow(clippy::arithmetic_side_effects)]
fn nearest_whole(n: i128, d: i128) -> i128 {
    let (q, r) = (n.div_euclid(d), n.rem_euclid(d));
    match (2 * r).cmp(&d) {
        std::cmp::Ordering::Greater => q + 1,
        std::cmp::Ordering::Equal => q + q.rem_euclid(2),
        std::cmp::Ordering::Less => q,
    }
}

/// `t ** n` for a float and a whole power, as Python computes it: C's `pow`. The exponent is hidden
/// from the compiler, which would otherwise write `t ** 2` as `t * t`, and `pow` differs from that in
/// the last digit for about one `t` in a thousand.
fn power(t: f64, exponent: f64) -> f64 {
    t.powf(black_box(exponent))
}

// -------------------------------------------------------------------------------- Python's sort
//
// Stable sorting with Python's ordering rules.

/// Python's `sorted(items, key=...)`, where `lt(a, b)` is `key(a) < key(b)`: CPython 3.12's sort
/// (natural runs, binary insertion, galloping merges in powersort's order), making the same
/// comparisons in the same order. Stable. Where `<` is not a consistent order, as among float keys
/// with a NaN, any other sort would order them differently; this one orders them as Python does.
pub(crate) fn sorted_by<T>(items: Vec<T>, lt: impl Fn(&T, &T) -> bool) -> Vec<T> {
    let less = |a: usize, b: usize| match (items.get(a), items.get(b)) {
        (Some(a), Some(b)) => lt(a, b),
        _ => false,
    };
    let mut order: Vec<usize> = (0..items.len()).collect();
    if timsort(&mut order, &less).is_none() {
        order = (0..items.len()).collect(); // never: every index the sort reads is in range
    }
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| slots.get_mut(i).and_then(Option::take))
        .collect()
}

/// Galloping starts after this many wins in a row (`MIN_GALLOP`).
const MIN_GALLOP: usize = 7;

/// A run waiting to be merged: where it starts, how long it is, and its power.
#[derive(Clone, Copy)]
struct Run {
    start: usize,
    len: usize,
    power: u32,
}

fn at(keys: &[usize], i: usize) -> Option<usize> {
    keys.get(i).copied()
}

/// `list.sort()` on `keys` (`listsort` in `Objects/listobject.c`).
// Cannot overflow: positions and lengths stay within `keys` (a run is at most what remains), and
// two are taken from `pending.len()` or one from `i` only where it holds more.
#[allow(clippy::arithmetic_side_effects)]
fn timsort(keys: &mut [usize], lt: &dyn Fn(usize, usize) -> bool) -> Option<()> {
    let n = keys.len();
    if n < 2 {
        return Some(());
    }
    let minrun = {
        let (mut m, mut r) = (n, 0);
        while m >= 64 {
            r |= m & 1;
            m >>= 1;
        }
        m + r
    };
    let mut min_gallop = MIN_GALLOP;
    let mut pending: Vec<Run> = Vec::new();
    let (mut lo, mut remaining) = (0, n);
    while remaining > 0 {
        let (mut run, descending) = count_run(keys, lo, lo + remaining, lt)?;
        if descending {
            keys.get_mut(lo..lo + run)?.reverse();
        }
        if run < minrun {
            let force = remaining.min(minrun);
            binary_insertion(keys, lo, lo + force, lo + run, lt)?;
            run = force;
        }
        if let Some(top) = pending.last() {
            let power = power_of(top.start, top.len, run, n);
            while pending.len() > 1 && pending.get(pending.len() - 2)?.power > power {
                let below = pending.len() - 2;
                merge_at(keys, &mut pending, below, &mut min_gallop, lt)?;
            }
            pending.last_mut()?.power = power;
        }
        pending.push(Run {
            start: lo,
            len: run,
            power: 0,
        });
        lo += run;
        remaining -= run;
    }
    while pending.len() > 1 {
        let mut i = pending.len() - 2;
        if i > 0 && pending.get(i - 1)?.len < pending.get(i + 1)?.len {
            i -= 1;
        }
        merge_at(keys, &mut pending, i, &mut min_gallop, lt)?;
    }
    Some(())
}

/// `count_run`: the length of the run from `lo` (`hi` > `lo`), and whether it strictly descends.
// Cannot overflow: `lo` < `hi` ≤ `keys.len()`, and `i` runs from `lo + 2` up to `hi`.
#[allow(clippy::arithmetic_side_effects)]
fn count_run(
    keys: &[usize],
    lo: usize,
    hi: usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<(usize, bool)> {
    if lo + 1 == hi {
        return Some((1, false));
    }
    let descending = lt(at(keys, lo + 1)?, at(keys, lo)?);
    let mut i = lo + 2;
    while i < hi && lt(at(keys, i)?, at(keys, i - 1)?) == descending {
        i += 1;
    }
    Some((i - lo, descending))
}

/// `binarysort`: `keys[lo..hi]` sorted, given `keys[lo..start]` sorted.
// Cannot overflow: positions stay within `lo..=hi` (`hi` ≤ `keys.len()`), and the search keeps
// `l` ≤ `p` < `r`.
#[allow(clippy::arithmetic_side_effects)]
fn binary_insertion(
    keys: &mut [usize],
    lo: usize,
    hi: usize,
    start: usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<()> {
    let mut start = if lo == start { start + 1 } else { start };
    while start < hi {
        let pivot = at(keys, start)?;
        let (mut l, mut r) = (lo, start);
        while l < r {
            let p = l + ((r - l) >> 1);
            if lt(pivot, at(keys, p)?) {
                r = p;
            } else {
                l = p + 1;
            }
        }
        keys.get_mut(l..=start)?.rotate_right(1);
        start += 1;
    }
    Some(())
}

/// `powerloop`: the depth in powersort's merge tree of the boundary between the run from `s1` of
/// length `n1` and the next run, of length `n2`, in a list of `n`.
// Cannot overflow: `s1 + n1 + n2` ≤ `n` ≤ isize::MAX / size_of::<usize>() (a slice of usize), so
// `a` ≤ `b` < 2n, `n` is taken off only from `a` ≥ `n`, and `result` counts at most the 64 bits
// of a quotient.
#[allow(clippy::arithmetic_side_effects)]
fn power_of(s1: usize, n1: usize, n2: usize, n: usize) -> u32 {
    let mut result = 0;
    let mut a = 2 * s1 + n1;
    let mut b = a + n1 + n2;
    loop {
        result += 1;
        if a >= n {
            a -= n;
            b -= n;
        } else if b >= n {
            break;
        }
        a <<= 1;
        b <<= 1;
    }
    result
}

/// `merge_at`: merges the runs at `i` and `i + 1` of `pending`.
// Cannot overflow: `i + 1` is a run of `pending`, the two runs lie side by side within `keys`, a
// run is never empty, and `k` is at most `na` (`gallop_right` answers within the run).
#[allow(clippy::arithmetic_side_effects)]
fn merge_at(
    keys: &mut [usize],
    pending: &mut Vec<Run>,
    i: usize,
    min_gallop: &mut usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<()> {
    let (first, second) = (*pending.get(i)?, *pending.get(i + 1)?);
    pending.get_mut(i)?.len = first.len + second.len;
    if i + 3 == pending.len() {
        let third = *pending.get(i + 2)?;
        *pending.get_mut(i + 1)? = third;
    }
    pending.pop();
    let (mut a, mut na, b, nb) = (first.start, first.len, second.start, second.len);
    // Where the second run's first item goes in the first: what is before stays.
    let k = gallop_right(keys, at(keys, b)?, a, na, 0, lt)?;
    a += k;
    na -= k;
    if na == 0 {
        return Some(());
    }
    // Where the first run's last item goes in the second: what is after stays.
    let nb = gallop_left(keys, at(keys, a + na - 1)?, b, nb, nb - 1, lt)?;
    if nb == 0 {
        return Some(());
    }
    if na <= nb {
        merge_lo(keys, a, na, b, nb, min_gallop, lt)
    } else {
        merge_hi(keys, a, na, b, nb, min_gallop, lt)
    }
}

/// `gallop_left`: where `key` goes in the sorted `keys[base..base + n]`, before any equal item,
/// searching out from `hint`.
// Cannot overflow: `n` ≤ isize::MAX / size_of::<usize>() (a slice of usize) and 0 ≤ `hint` < `n`.
// An offset is used to read only while below `n - hint` or `hint + 1`; doubled past that it stays
// below 2n until it is cut back to that bound, so every position is within -1..=`n`.
#[allow(clippy::arithmetic_side_effects)]
fn gallop_left(
    keys: &[usize],
    key: usize,
    base: usize,
    n: usize,
    hint: usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<usize> {
    let get = |j: isize| -> Option<usize> { at(keys, base.checked_add_signed(j)?) };
    let (n, hint) = (n as isize, hint as isize);
    let (mut last, mut ofs): (isize, isize) = (0, 1);
    if lt(get(hint)?, key) {
        let most = n - hint;
        while ofs < most {
            if !lt(get(hint + ofs)?, key) {
                break;
            }
            last = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(most);
        last += hint;
        ofs += hint;
    } else {
        let most = hint + 1;
        while ofs < most {
            if lt(get(hint - ofs)?, key) {
                break;
            }
            last = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(most);
        (last, ofs) = (hint - ofs, hint - last);
    }
    last += 1;
    while last < ofs {
        let m = last + ((ofs - last) >> 1);
        if lt(get(m)?, key) {
            last = m + 1;
        } else {
            ofs = m;
        }
    }
    usize::try_from(ofs).ok()
}

/// `gallop_right`: [`gallop_left`], after any equal item.
// Cannot overflow: as in `gallop_left`, every position is within -1..=`n`.
#[allow(clippy::arithmetic_side_effects)]
fn gallop_right(
    keys: &[usize],
    key: usize,
    base: usize,
    n: usize,
    hint: usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<usize> {
    let get = |j: isize| -> Option<usize> { at(keys, base.checked_add_signed(j)?) };
    let (n, hint) = (n as isize, hint as isize);
    let (mut last, mut ofs): (isize, isize) = (0, 1);
    if lt(key, get(hint)?) {
        let most = hint + 1;
        while ofs < most {
            if !lt(key, get(hint - ofs)?) {
                break;
            }
            last = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(most);
        (last, ofs) = (hint - ofs, hint - last);
    } else {
        let most = n - hint;
        while ofs < most {
            if lt(key, get(hint + ofs)?) {
                break;
            }
            last = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(most);
        last += hint;
        ofs += hint;
    }
    last += 1;
    while last < ofs {
        let m = last + ((ofs - last) >> 1);
        if lt(key, get(m)?) {
            ofs = m;
        } else {
            last = m + 1;
        }
    }
    usize::try_from(ofs).ok()
}

/// Copies `from` into `keys` at `to`.
fn put(keys: &mut [usize], to: usize, from: &[usize]) -> Option<()> {
    let end = to.checked_add(from.len())?;
    for (slot, key) in keys.get_mut(to..end)?.iter_mut().zip(from) {
        *slot = *key;
    }
    Some(())
}

/// Moves `count` keys from `from` to `to` within `keys`, as `memmove` does.
// Cannot overflow: `from + count` is checked on the line above.
#[allow(clippy::arithmetic_side_effects)]
fn shift(keys: &mut [usize], from: usize, count: usize, to: usize) -> Option<()> {
    if from.checked_add(count)? > keys.len() || to.checked_add(count)? > keys.len() {
        return None;
    }
    keys.copy_within(from..from + count, to);
    Some(())
}

fn set(keys: &mut [usize], i: usize, key: usize) -> Option<()> {
    *keys.get_mut(i)? = key;
    Some(())
}

/// How a merge ends.
enum Merged {
    Done,
    /// One item of the run held aside is left, and it goes after (`merge_lo`) or before
    /// (`merge_hi`) everything left of the other run.
    LastOne,
}

/// `merge_lo`: merges the runs `keys[a..a + na]` and `keys[b..b + nb]` (`b` = `a + na`, `na` ≤
/// `nb`), holding the first aside.
// Its position arithmetic is checked, as its reads are: CPython's invariants keep every position
// within `keys`, so none fails; one that did would answer `None`, and `sorted_by` keeps the order.
fn merge_lo(
    keys: &mut [usize],
    a: usize,
    mut na: usize,
    b: usize,
    mut nb: usize,
    min_gallop: &mut usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<()> {
    let held: Vec<usize> = keys.get(a..a.checked_add(na)?)?.to_vec();
    let (mut ia, mut ib, mut dest) = (0, b, a);
    let moved = at(keys, ib)?;
    set(keys, dest, moved)?;
    (dest, ib, nb) = (dest.checked_add(1)?, ib.checked_add(1)?, nb.checked_sub(1)?);
    let end = 'merge: {
        if nb == 0 {
            break 'merge Merged::Done;
        }
        if na == 1 {
            break 'merge Merged::LastOne;
        }
        let mut gallop = *min_gallop;
        loop {
            let (mut acount, mut bcount): (usize, usize) = (0, 0);
            loop {
                if lt(at(keys, ib)?, at(&held, ia)?) {
                    let moved = at(keys, ib)?;
                    set(keys, dest, moved)?;
                    (dest, ib, nb) = (dest.checked_add(1)?, ib.checked_add(1)?, nb.checked_sub(1)?);
                    (bcount, acount) = (bcount.checked_add(1)?, 0);
                    if nb == 0 {
                        break 'merge Merged::Done;
                    }
                    if bcount >= gallop {
                        break;
                    }
                } else {
                    set(keys, dest, at(&held, ia)?)?;
                    (dest, ia, na) = (dest.checked_add(1)?, ia.checked_add(1)?, na.checked_sub(1)?);
                    (acount, bcount) = (acount.checked_add(1)?, 0);
                    if na == 1 {
                        break 'merge Merged::LastOne;
                    }
                    if acount >= gallop {
                        break;
                    }
                }
            }
            gallop = gallop.checked_add(1)?;
            loop {
                gallop = gallop.checked_sub(usize::from(gallop > 1))?;
                *min_gallop = gallop;
                let k = gallop_right(&held, at(keys, ib)?, ia, na, 0, lt)?;
                acount = k;
                if k > 0 {
                    put(keys, dest, held.get(ia..ia.checked_add(k)?)?)?;
                    (dest, ia, na) = (dest.checked_add(k)?, ia.checked_add(k)?, na.checked_sub(k)?);
                    if na == 1 {
                        break 'merge Merged::LastOne;
                    }
                    if na == 0 {
                        break 'merge Merged::Done;
                    }
                }
                let moved = at(keys, ib)?;
                set(keys, dest, moved)?;
                (dest, ib, nb) = (dest.checked_add(1)?, ib.checked_add(1)?, nb.checked_sub(1)?);
                if nb == 0 {
                    break 'merge Merged::Done;
                }
                let k = gallop_left(keys, at(&held, ia)?, ib, nb, 0, lt)?;
                bcount = k;
                if k > 0 {
                    shift(keys, ib, k, dest)?;
                    (dest, ib, nb) = (dest.checked_add(k)?, ib.checked_add(k)?, nb.checked_sub(k)?);
                    if nb == 0 {
                        break 'merge Merged::Done;
                    }
                }
                set(keys, dest, at(&held, ia)?)?;
                (dest, ia, na) = (dest.checked_add(1)?, ia.checked_add(1)?, na.checked_sub(1)?);
                if na == 1 {
                    break 'merge Merged::LastOne;
                }
                if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                    break;
                }
            }
            gallop = gallop.checked_add(1)?;
            *min_gallop = gallop;
        }
    };
    match end {
        Merged::Done => put(keys, dest, held.get(ia..ia.checked_add(na)?)?),
        Merged::LastOne => {
            shift(keys, ib, nb, dest)?;
            set(keys, dest.checked_add(nb)?, at(&held, ia)?)
        }
    }
}

/// `merge_hi`: merges the runs `keys[a..a + na]` and `keys[b..b + nb]` (`b` = `a + na`, `na` >
/// `nb`) from their ends, holding the second aside.
// Checked as `merge_lo` is.
fn merge_hi(
    keys: &mut [usize],
    a: usize,
    mut na: usize,
    b: usize,
    mut nb: usize,
    min_gallop: &mut usize,
    lt: &dyn Fn(usize, usize) -> bool,
) -> Option<()> {
    let held: Vec<usize> = keys.get(b..b.checked_add(nb)?)?.to_vec();
    // Positions of the last item left in each run, and of the last free slot: signed, as they reach
    // one before a run's start.
    let index = |i: isize| usize::try_from(i).ok();
    let (base, mut ia, mut ib, mut dest) = (
        a as isize,
        (a.checked_add(na)? as isize).checked_sub(1)?,
        (nb as isize).checked_sub(1)?,
        (b.checked_add(nb)? as isize).checked_sub(1)?,
    );
    let key = |keys: &[usize], i: isize| at(keys, index(i)?);
    let moved = key(keys, ia)?;
    set(keys, index(dest)?, moved)?;
    (dest, ia, na) = (dest.checked_sub(1)?, ia.checked_sub(1)?, na.checked_sub(1)?);
    let end = 'merge: {
        if na == 0 {
            break 'merge Merged::Done;
        }
        if nb == 1 {
            break 'merge Merged::LastOne;
        }
        let mut gallop = *min_gallop;
        loop {
            let (mut acount, mut bcount): (usize, usize) = (0, 0);
            loop {
                if lt(key(&held, ib)?, key(keys, ia)?) {
                    let moved = key(keys, ia)?;
                    set(keys, index(dest)?, moved)?;
                    (dest, ia, na) = (dest.checked_sub(1)?, ia.checked_sub(1)?, na.checked_sub(1)?);
                    (acount, bcount) = (acount.checked_add(1)?, 0);
                    if na == 0 {
                        break 'merge Merged::Done;
                    }
                    if acount >= gallop {
                        break;
                    }
                } else {
                    set(keys, index(dest)?, key(&held, ib)?)?;
                    (dest, ib, nb) = (dest.checked_sub(1)?, ib.checked_sub(1)?, nb.checked_sub(1)?);
                    (bcount, acount) = (bcount.checked_add(1)?, 0);
                    if nb == 1 {
                        break 'merge Merged::LastOne;
                    }
                    if bcount >= gallop {
                        break;
                    }
                }
            }
            gallop = gallop.checked_add(1)?;
            loop {
                gallop = gallop.checked_sub(usize::from(gallop > 1))?;
                *min_gallop = gallop;
                let k = na.checked_sub(gallop_right(
                    keys,
                    key(&held, ib)?,
                    index(base)?,
                    na,
                    na.checked_sub(1)?,
                    lt,
                )?)?;
                acount = k;
                if k > 0 {
                    let k_signed = k as isize;
                    (dest, ia) = (dest.checked_sub(k_signed)?, ia.checked_sub(k_signed)?);
                    shift(
                        keys,
                        index(ia.checked_add(1)?)?,
                        k,
                        index(dest.checked_add(1)?)?,
                    )?;
                    na = na.checked_sub(k)?;
                    if na == 0 {
                        break 'merge Merged::Done;
                    }
                }
                set(keys, index(dest)?, key(&held, ib)?)?;
                (dest, ib, nb) = (dest.checked_sub(1)?, ib.checked_sub(1)?, nb.checked_sub(1)?);
                if nb == 1 {
                    break 'merge Merged::LastOne;
                }
                let k = nb.checked_sub(gallop_left(
                    &held,
                    key(keys, ia)?,
                    0,
                    nb,
                    nb.checked_sub(1)?,
                    lt,
                )?)?;
                bcount = k;
                if k > 0 {
                    let k_signed = k as isize;
                    (dest, ib) = (dest.checked_sub(k_signed)?, ib.checked_sub(k_signed)?);
                    let from = index(ib.checked_add(1)?)?;
                    put(
                        keys,
                        index(dest.checked_add(1)?)?,
                        held.get(from..from.checked_add(k)?)?,
                    )?;
                    nb = nb.checked_sub(k)?;
                    if nb == 1 {
                        break 'merge Merged::LastOne;
                    }
                    if nb == 0 {
                        break 'merge Merged::Done;
                    }
                }
                let moved = key(keys, ia)?;
                set(keys, index(dest)?, moved)?;
                (dest, ia, na) = (dest.checked_sub(1)?, ia.checked_sub(1)?, na.checked_sub(1)?);
                if na == 0 {
                    break 'merge Merged::Done;
                }
                if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                    break;
                }
            }
            gallop = gallop.checked_add(1)?;
            *min_gallop = gallop;
        }
    };
    match end {
        Merged::Done => {
            if nb == 0 {
                return Some(());
            }
            let to = index(dest.checked_sub((nb as isize).checked_sub(1)?)?)?;
            put(keys, to, held.get(..nb)?)
        }
        Merged::LastOne => {
            let na_signed = na as isize;
            shift(
                keys,
                index(ia.checked_add(1)?.checked_sub(na_signed)?)?,
                na,
                index(dest.checked_add(1)?.checked_sub(na_signed)?)?,
            )?;
            set(keys, index(dest.checked_sub(na_signed)?)?, at(&held, 0)?)
        }
    }
}

// --------------------------------------------------------------------------------------- numbers

/// `format_plot_number(value)`: the number for an axis or a peak. Whole numbers, and any from 100
/// up, rounded half to even with thousands separators (`1,840`); others to three significant figures
/// without trailing zeros (`29.7`, `0.000123`), never in scientific notation. `None` for NaN
/// (`ValueError`) and the infinities (`OverflowError`).
pub fn format_plot_number(value: f64) -> Option<String> {
    if (value.is_finite() && value.fract() == 0.0) || value.abs() >= 100.0 {
        return py::int_grouped(py::round_whole(value)?);
    }
    let decimals = most(0.0, 2.0 - py::floor(value.abs().log10())?);
    let text = py::fixed(value, decimals as usize)?;
    let text = text.trim_end_matches('0').trim_end_matches('.');
    Some(if matches!(text, "" | "-" | "-0") {
        "0".to_string()
    } else {
        text.to_string()
    })
}

/// `compact_plot_number(value)`: from a thousand up, three significant figures and `k`, `M`, `B` or
/// `T` (`100k`, `1.23M`); below that [`format_plot_number`]. A number that rounds up to the next
/// scale keeps its suffix: 999,950 is `1,000k`.
pub fn compact_plot_number(value: f64) -> Option<String> {
    for (scale, suffix) in [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e3, "k")] {
        if value.abs() >= scale {
            let shown = py::parse_float(&py::general(value / scale, 3)?)?;
            return Some(format!("{}{suffix}", format_plot_number(shown)?));
        }
    }
    format_plot_number(value)
}

/// `_axis_number(draw, value, font, max_width=max_width)`: the axis's number for `value` that fits
/// `max_width` canvas pixels from its origin: the full number, else the compact one (which may not).
pub fn axis_number(value: f64, max_width: f64, measure: &dyn Measure) -> Option<String> {
    let text = format_plot_number(value)?;
    if measure.ink(&text, LABEL_SIZE).right <= max_width {
        return Some(text);
    }
    compact_plot_number(value)
}

// -------------------------------------------------------------------------------------- the scale

/// `_value_bounds(series, threshold)`: the value range a plot shows, `(floor, ceiling)`. The floor is
/// 0, or the lowest value when that is below; the ceiling is 12% above the highest value, the
/// threshold included. `(0, 1)` with no value at all.
pub fn value_bounds(series: &[f64], threshold: Option<f64>) -> (f64, f64) {
    let mut values = series.to_vec();
    values.extend(threshold);
    let (Some(low), Some(high)) = (py::min(&values), py::max(&values)) else {
        return (0.0, 1.0);
    };
    let floor = least(0.0, low);
    let high = if high <= floor { floor + 1.0 } else { high };
    (floor, high + (high - floor) * TOP_PAD)
}

/// `_y_for(value, floor=..., ceiling=..., plot_top=..., plot_bottom=...)`: the canvas y of `value`
/// on a plot from `plot_top` to `plot_bottom` (layout pixels). `None` when the range is empty
/// (`ZeroDivisionError`).
pub fn y_for(value: f64, floor: f64, ceiling: f64, plot_top: f64, plot_bottom: f64) -> Option<f64> {
    let inner = (plot_bottom - plot_top) * AA;
    Some(plot_bottom * AA - div(value - floor, ceiling - floor)? * inner)
}

/// `axis_value_labels(...)`: the y-axis numbers to print, as `(value, is_threshold)`: the threshold,
/// then the series' highest value, then the floor, each skipped when it repeats one already chosen
/// or would sit within `min_gap` canvas pixels of one.
pub fn axis_value_labels(
    floor: f64,
    ceiling: f64,
    series_max: f64,
    threshold: Option<f64>,
    plot_top: f64,
    plot_bottom: f64,
    min_gap: f64,
) -> Option<Vec<(f64, bool)>> {
    let mut wanted: Vec<(f64, bool)> = threshold.map(|t| (t, true)).into_iter().collect();
    wanted.push((series_max, false));
    wanted.push((floor, false));
    let mut chosen: Vec<(f64, bool)> = Vec::new();
    let mut chosen_y: Vec<f64> = Vec::new();
    for (value, is_threshold) in wanted {
        let y = y_for(value, floor, ceiling, plot_top, plot_bottom)?;
        if chosen.iter().any(|(kept, _)| value == *kept)
            || chosen_y.iter().any(|other| (y - other).abs() < min_gap)
        {
            continue;
        }
        chosen.push((value, is_threshold));
        chosen_y.push(y);
    }
    Some(chosen)
}

// ------------------------------------------------------------------------------- boxes and lines

/// `_boxes_overlap(a, b, pad)`: whether two boxes come within `pad` of each other.
pub fn boxes_overlap(a: Rect, b: Rect, pad: f64) -> bool {
    !(a.right + pad <= b.left
        || b.right + pad <= a.left
        || a.bottom + pad <= b.top
        || b.bottom + pad <= a.top)
}

/// `_line_crosses_box(points, box, pad)`: whether the line through `points` (in x order) passes
/// within `pad` of `area`.
pub fn line_crosses_box(points: &[Point], area: Rect, pad: f64) -> bool {
    let (left, top, right, bottom) = (
        area.left - pad,
        area.top - pad,
        area.right + pad,
        area.bottom + pad,
    );
    for pair in points.windows(2) {
        let [(x1, y1), (x2, y2)] = pair else {
            continue;
        };
        if *x2 < left || *x1 > right {
            continue;
        }
        let ys = if x2 == x1 {
            (*y1, *y2)
        } else {
            let (xa, xb) = (most(*x1, left), least(*x2, right));
            (
                y1 + (y2 - y1) * (xa - x1) / (x2 - x1),
                y1 + (y2 - y1) * (xb - x1) / (x2 - x1),
            )
        };
        if least(ys.0, ys.1) <= bottom && most(ys.0, ys.1) >= top {
            return true;
        }
    }
    false
}

/// `_smooth_path(points)`: the smooth curve through `points` (in x order), sampled about one layout
/// pixel ([`AA`] canvas pixels) apart, and at least twice between two points. Monotone cubic
/// interpolation (Fritsch and Butland's tangents): between two samples the
/// curve stays between their values, and a local high or low is flat. Fewer than three points are
/// the curve as they are. `None` where Python raises: a tangent divided by zero or a gap that is not
/// a number; and, before any point is made, a curve of more than 2^24 steps (`MOST_STEPS`), which
/// Python would compute for minutes.
pub fn smooth_path(points: &[Point]) -> Option<Vec<Point>> {
    if points.len() < 3 {
        return Some(points.to_vec());
    }
    if curve_steps(points)? > MOST_STEPS {
        return None;
    }
    let slopes: Vec<f64> = points
        .windows(2)
        .map(|pair| match pair {
            [(x0, y0), (x1, y1)] if x1 != x0 => (y1 - y0) / (x1 - x0),
            _ => 0.0,
        })
        .collect();
    let mut tangents = vec![*slopes.first()?];
    for (i, three) in points.windows(3).enumerate() {
        let [(x0, _), (x1, _), (x2, _)] = three else {
            return None;
        };
        // Cannot overflow: `i` numbers the windows of `points`.
        #[allow(clippy::arithmetic_side_effects)]
        let (before, after) = (*slopes.get(i)?, *slopes.get(i + 1)?);
        if before * after <= 0.0 {
            tangents.push(0.0);
            continue;
        }
        let (h0, h1) = (x1 - x0, x2 - x1);
        let (w0, w1) = (2.0 * h1 + h0, h1 + 2.0 * h0);
        tangents.push(div(w0 + w1, div(w0, before)? + div(w1, after)?)?);
    }
    tangents.push(*slopes.last()?);
    let mut path = vec![*points.first()?];
    for (i, pair) in points.windows(2).enumerate() {
        let [(x0, y0), (x1, y1)] = pair else {
            return None;
        };
        let h = x1 - x0;
        if h <= 0.0 {
            path.push((*x1, *y1));
            continue;
        }
        let (low, high) = (least(*y0, *y1), most(*y0, *y1));
        let steps = most(2.0, py::trunc(h / AA)?);
        // Cannot overflow: `i` numbers the windows of `points`.
        #[allow(clippy::arithmetic_side_effects)]
        let (t0, t1) = (*tangents.get(i)?, *tangents.get(i + 1)?);
        for step in 1..=(steps as u64) {
            let t = step as f64 / steps;
            let (t2, t3) = (power(t, 2.0), power(t, 3.0));
            let y = (2.0 * t3 - 3.0 * t2 + 1.0) * y0
                + (t3 - 2.0 * t2 + t) * h * t0
                + (-2.0 * t3 + 3.0 * t2) * y1
                + (t3 - t2) * h * t1;
            path.push((x0 + t * h, least(most(y, low), high)));
        }
    }
    Some(path)
}

/// The steps [`smooth_path`] takes along `points`: for each gap of `h` canvas pixels to the right,
/// `max(2, trunc(h / AA))`, one point each; a gap that is not to the right takes none (its point is
/// kept as it is). `None` for a gap that is not a number, where Python raises. Counted before any
/// point is made, so a curve over `MOST_STEPS` costs nothing.
fn curve_steps(points: &[Point]) -> Option<f64> {
    let mut steps = 0.0;
    for pair in points.windows(2) {
        let [(x0, _), (x1, _)] = pair else {
            return None;
        };
        let h = x1 - x0;
        if h <= 0.0 {
            continue;
        }
        steps += most(2.0, py::trunc(h / AA)?);
    }
    Some(steps)
}

// ---------------------------------------------------------------------------------------- colours

/// `_fill_color(color)`: the shade under a series of `color`, or [`FILL`].
pub fn fill_color(color: Option<Rgba>) -> Rgba {
    match color {
        None => FILL,
        Some([r, g, b, _]) => [r, g, b, FILL[3]],
    }
}

/// `_peak_color(color)`: a lighter tint of `color` for its peak's caption, or [`PEAK`].
pub fn peak_color(color: Option<Rgba>) -> Rgba {
    // Cannot overflow: `c` is a u8, so `255 - c` is 0 to 255.
    #[allow(clippy::arithmetic_side_effects)]
    let tint = |c: u8| (f64::from(c) + f64::from(255 - c) * 0.35) as u8;
    match color {
        None => PEAK,
        Some([r, g, b, _]) => [tint(r), tint(g), tint(b), 255],
    }
}

// ------------------------------------------------------------------------------------ the time axis

/// The alert chart's zone reader, `alert_trend_image._zone(name)`: the zone the time axis is
/// labelled in, `Some(None)` for UTC (no name, or one that is not a zone). `None` where Python
/// raises, which it does for a folder of the zone database (`America`) and a name longer than a file
/// name may be: it catches only `ZoneInfoNotFoundError` and `ValueError`.
pub fn axis_zone(name: Option<&str>) -> Option<Option<Zone>> {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Some(None);
    };
    if let Some(zone) = Zone::named(name) {
        return Some(Some(zone));
    }
    // `ZoneInfo` first refuses a name that is not a normalised path inside the database
    // (`ValueError`), then opens the file in its folder: a folder, or a file name longer than 255
    // bytes, raises `OSError`.
    let normal = name
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..");
    let (folder, file) = name.rsplit_once('/').unwrap_or(("", name));
    let in_database = folder.is_empty() || ZONE_FOLDERS.contains(&folder);
    let opened_raises = ZONE_FOLDERS.contains(&name) || (file.len() > 255 && !name.contains('\0'));
    if normal && in_database && opened_raises {
        return None;
    }
    Some(None)
}

/// `_quarter_hours(start, end)`: every UTC quarter hour from `start` to `end`, both included.
pub fn quarter_hours(start: DateTime<Utc>, end: DateTime<Utc>) -> Option<Vec<DateTime<Utc>>> {
    // Cannot overflow: a minute is below 60.
    #[allow(clippy::arithmetic_side_effects)]
    let first = start
        .with_minute(start.minute() / 15 * 15)?
        .with_second(0)?
        .with_nanosecond(0)?;
    stepped(first, start, end, TimeDelta::minutes(15))
}

/// From `first` (moved one step on when it is before `start`) to `end`, a step apart.
fn stepped(
    first: DateTime<Utc>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: TimeDelta,
) -> Option<Vec<DateTime<Utc>>> {
    let mut tick = if first < start {
        later(first, step)?
    } else {
        first
    };
    let mut ticks = Vec::new();
    while tick <= end {
        ticks.push(tick);
        tick = later(tick, step)?;
    }
    Some(ticks)
}

/// `_hour_ticks(start, end, zone)`: the instants from `start` to `end` where the clock (UTC, or
/// `zone`'s) shows a round hour. In a zone they step in real time, so a clock change repeats or skips
/// an hour, as the clock does.
pub fn hour_ticks(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    zone: Option<Zone>,
) -> Option<Vec<DateTime<Utc>>> {
    let Some(zone) = zone else {
        let first = start.with_minute(0)?.with_second(0)?.with_nanosecond(0)?;
        return stepped(first, start, end, TimeDelta::hours(1));
    };
    let mut ticks = Vec::new();
    for tick in quarter_hours(start, end)? {
        if zone.local(tick)?.wall.minute() == 0 {
            ticks.push(tick);
        }
    }
    Some(ticks)
}

/// `_day_ticks(start, end, zone)`: the midnights (UTC, or `zone`'s) from `start` to `end`.
pub fn day_ticks(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    zone: Option<Zone>,
) -> Option<Vec<DateTime<Utc>>> {
    let Some(zone) = zone else {
        let first = start
            .with_hour(0)?
            .with_minute(0)?
            .with_second(0)?
            .with_nanosecond(0)?;
        return stepped(first, start, end, TimeDelta::days(1));
    };
    let mut ticks = Vec::new();
    for tick in quarter_hours(start, end)? {
        let wall = zone.local(tick)?.wall;
        if wall.hour() == 0 && wall.minute() == 0 {
            ticks.push(tick);
        }
    }
    Some(ticks)
}

/// `time_axis_ticks(start, end, time_zone)`: the time axis's ticks and their labels. A window of a
/// day or less has a tick per round hour (every few hours past eight ticks) labelled `16:00`; a
/// longer one a tick per midnight labelled `Mar 09`. In `time_zone`'s clock when it is a zone, else
/// UTC's; `None` where [`axis_zone`] raises.
pub fn time_axis_ticks(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    time_zone: Option<&str>,
) -> Option<Vec<(DateTime<Utc>, String)>> {
    let zone = axis_zone(time_zone)?;
    let wall = |tick: DateTime<Utc>| -> Option<NaiveDateTime> {
        match zone {
            Some(zone) => Some(zone.local(tick)?.wall),
            None => Some(tick.naive_utc()),
        }
    };
    let (ticks, format) = if seconds(end.signed_duration_since(start)) <= 24.0 * 3600.0 {
        let ticks = hour_ticks(start, end, zone)?;
        let ticks = if ticks.len() > 8 {
            let step = ticks.len().div_ceil(6).max(1);
            ticks.into_iter().step_by(step).collect()
        } else {
            ticks
        };
        (ticks, "%H:%M")
    } else {
        (day_ticks(start, end, zone)?, "%b %d")
    };
    ticks
        .into_iter()
        .map(|tick| Some((tick, py::strftime(wall(tick)?, format)?)))
        .collect()
}

/// `time_axis_zone_name(tick, time_zone)`: what the last time label ends with, the zone's
/// abbreviation at `tick` (`PST`, or digits such as `+0545` where the zone has none), else `UTC`.
pub fn time_axis_zone_name(tick: DateTime<Utc>, time_zone: Option<&str>) -> Option<String> {
    let Some(zone) = axis_zone(time_zone)? else {
        return Some("UTC".to_string());
    };
    let name = zone.local(tick)?.abbreviation;
    Some(if name.is_empty() {
        "UTC".to_string()
    } else {
        name
    })
}

// ----------------------------------------------------------------------------------------- labels

/// `_fit_text(draw, text, font, max_width)`: `text` when it ends within `max_width` canvas pixels
/// of its origin, else its longest beginning that does with `…` after it, else nothing.
// Cannot overflow: `lo` < `hi` ≤ the text's length, at most isize::MAX, so `lo + hi` fits and the
// `mid` taken one from is at least 1.
#[allow(clippy::arithmetic_side_effects)]
pub fn fit_text(text: &str, max_width: f64, size: u32, measure: &dyn Measure) -> String {
    if measure.ink(text, size).right <= max_width {
        return text.to_string();
    }
    let cut = |count: usize| {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        format!("{}{ELLIPSIS}", py::slice(text, None, Some(count)))
    };
    let (mut lo, mut hi) = (0, py::len(text));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure.ink(&cut(mid), size).right <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo > 0 {
        cut(lo)
    } else {
        String::new()
    }
}

/// `chart_layout.place_label(draw, text, font, candidates, taken, plot_bottom=...)`: `text` at the
/// first candidate spot (its origin) that is free, as `(x, y, box)`, else `None`. A spot is moved
/// left or right to stay on the canvas; it must keep below the canvas's top and above the time axis,
/// and [`LABEL_GAP`] from every box in `taken`. The chosen box joins `taken`.
pub fn place_label(
    text: &str,
    size: u32,
    candidates: &[Point],
    taken: &mut Vec<Rect>,
    plot_bottom: f64,
    measure: &dyn Measure,
) -> Option<(f64, f64, Rect)> {
    let ink = measure.ink(text, size);
    let right_edge = (WIDTH - 4.0) * AA;
    let floor = plot_bottom * AA - 2.0 * AA;
    for &(x, y) in candidates {
        let x = least(most(x, 4.0 * AA), right_edge - ink.width());
        let area = Rect::placed(x, y, ink);
        if area.top < 2.0 * AA || area.bottom > floor {
            continue;
        }
        if taken
            .iter()
            .any(|other| boxes_overlap(area, *other, LABEL_GAP * AA))
        {
            continue;
        }
        taken.push(area);
        return Some((x, y, area));
    }
    None
}

/// Where a peak's caption goes, as [`peak_label_layout`] decides it.
#[derive(Clone, Debug, PartialEq)]
pub struct PeakLabel {
    pub text: String,
    /// Its origin.
    pub x: f64,
    pub y: f64,
    /// Its ink.
    pub area: Rect,
}

/// `_peak_label_layout(draw, anchors, label, plot_top=..., avoid=...)`: the caption for the highest
/// anchor (the first, of equals), centred above it at [`CAPTION_SIZE`], kept inside the plot's width
/// and no higher than the title's band. When it comes within [`LABEL_GAP`] of a box in `avoid`, it
/// moves right of that box, else below the point, else stays. `None` for an empty label or no
/// anchor.
pub fn peak_label_layout(
    anchors: &[Point],
    label: &str,
    plot_top: f64,
    avoid: &[Rect],
    measure: &dyn Measure,
) -> Option<PeakLabel> {
    let text = py::strip(label);
    let (first, rest) = anchors.split_first()?;
    if text.is_empty() {
        return None;
    }
    let (x, y) = rest
        .iter()
        .fold(*first, |best, p| if p.1 < best.1 { *p } else { best });
    let ink = measure.ink(text, CAPTION_SIZE);
    let (width, height) = (ink.width(), ink.height());
    let pad = PAD_X * AA;
    let mut tx = x - width / 2.0;
    let mut ty = y - height - 8.0 * AA;
    if tx < pad {
        tx = pad;
    }
    if tx + width > WIDTH * AA - pad {
        tx = WIDTH * AA - pad - width;
    }
    let top_limit = plot_top * AA - 20.0 * AA;
    if ty < top_limit {
        ty = top_limit;
    }
    if ty < 2.0 * AA {
        ty = 2.0 * AA;
    }
    let clear = |at_x: f64, at_y: f64| {
        let area = Rect::placed(at_x, at_y, ink);
        !avoid
            .iter()
            .any(|other| boxes_overlap(area, *other, LABEL_GAP * AA))
    };
    let label = |at_x: f64, at_y: f64| PeakLabel {
        text: text.to_string(),
        x: at_x,
        y: at_y,
        area: Rect::placed(at_x, at_y, ink),
    };
    if clear(tx, ty) {
        return Some(label(tx, ty));
    }
    for blocker in avoid {
        let shifted = blocker.right + LABEL_GAP * AA - ink.left;
        if shifted + width <= WIDTH * AA - pad && clear(shifted, ty) {
            return Some(label(shifted, ty));
        }
    }
    let below = y + 8.0 * AA;
    if clear(tx, below) {
        return Some(label(tx, below));
    }
    Some(label(tx, ty))
}

// -------------------------------------------------------------------------------------- drawing

/// What [`draw_axes`] draws: `_draw_axes`'s arguments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Axes<'a> {
    pub floor: f64,
    pub ceiling: f64,
    pub series_max: f64,
    /// `(window_start, window_end)`: without one, the axis has no time ticks.
    pub window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub plot_top: f64,
    pub plot_bottom: f64,
    pub time_labels: bool,
    pub threshold: Option<f64>,
    pub time_zone: Option<&'a str>,
}

/// `_draw_axes(draw, ...)`: the plot's left and bottom edges; a tick and a number for each of
/// [`axis_value_labels`] (compact where the full number doesn't fit the margin), the threshold's in
/// [`THRESHOLD_INK`]; and a tick for each of [`time_axis_ticks`], labelled with `time_labels`, the
/// last label naming the zone, each label kept between the plot's edges.
pub fn draw_axes(marks: &mut Marks, axes: &Axes<'_>, measure: &dyn Measure) -> Option<()> {
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X) * AA);
    let (top, bottom) = (axes.plot_top * AA, axes.plot_bottom * AA);
    marks.line(
        Path::Points(vec![(left, top), (left, bottom)]),
        AXIS,
        STROKE,
        false,
    )?;
    marks.line(
        Path::Points(vec![(left, bottom), (right, bottom)]),
        AXIS,
        STROKE,
        false,
    )?;
    let sample = measure.ink("0123456789", LABEL_SIZE);
    let labels = axis_value_labels(
        axes.floor,
        axes.ceiling,
        axes.series_max,
        axes.threshold,
        axes.plot_top,
        axes.plot_bottom,
        sample.height() + 2.0 * AA,
    )?;
    for (value, is_threshold) in labels {
        let y = y_for(
            value,
            axes.floor,
            axes.ceiling,
            axes.plot_top,
            axes.plot_bottom,
        )?;
        let ink = if is_threshold {
            THRESHOLD_INK
        } else {
            MONITOR_INK
        };
        marks.line(
            Path::Points(vec![(left - 4.0 * AA, y), (left, y)]),
            AXIS,
            STROKE,
            false,
        )?;
        let text = axis_number(value, left - 9.0 * AA, measure)?;
        let bbox = measure.ink(&text, LABEL_SIZE);
        let xy = (
            most(2.0 * AA, left - 7.0 * AA - bbox.width()),
            y - bbox.height() / 2.0 - bbox.top,
        );
        marks.text(xy, &text, ink, LABEL_SIZE)?;
    }
    let Some((start, end)) = axes.window else {
        return Some(());
    };
    let span = seconds(end.signed_duration_since(start));
    if span <= 0.0 {
        return Some(());
    }
    let ticks = time_axis_ticks(start, end, axes.time_zone)?;
    let count = ticks.len();
    for (index, (tick, text)) in ticks.into_iter().enumerate() {
        let x = left + (seconds(tick.signed_duration_since(start)) / span) * (right - left);
        marks.line(
            Path::Points(vec![(x, bottom), (x, bottom + 4.0 * AA)]),
            AXIS,
            STROKE,
            false,
        )?;
        if !axes.time_labels {
            continue;
        }
        // Cannot overflow: `index` numbers the ticks, fewer than `count`.
        #[allow(clippy::arithmetic_side_effects)]
        let text = if index + 1 == count {
            format!("{text} {}", time_axis_zone_name(tick, axes.time_zone)?)
        } else {
            text
        };
        let bbox = measure.ink(&text, LABEL_SIZE);
        let tx = least(most(x - bbox.width() / 2.0, left), right - bbox.width());
        marks.text((tx, bottom + 7.0 * AA), &text, MONITOR_INK, LABEL_SIZE)?;
    }
    Some(())
}

/// What [`draw_time_marker`] marks: `_draw_time_marker`'s arguments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeMarker<'a> {
    pub at: Option<DateTime<Utc>>,
    pub label: &'a str,
    pub ink: Rgba,
    /// `(window_start, window_end)`: without one, nothing is marked.
    pub window: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub plot_top: f64,
    pub plot_bottom: f64,
}

/// `_draw_time_marker(draw, ...)`: a dashed vertical line at `at` when the window holds it, starting
/// below any box in `taken` across it, and its label beside it. The label takes the first free spot
/// scanning rows down the plot, right of the line before left, inside the plot (it may run into the
/// right margin) and [`LABEL_GAP`] from every box in `taken`; the first such spot that no line in
/// `lines` crosses, else the first, else none. Its box joins `taken`.
pub fn draw_time_marker(
    marks: &mut Marks,
    marker: &TimeMarker<'_>,
    taken: &mut Vec<Rect>,
    lines: &[&[Point]],
    measure: &dyn Measure,
) -> Option<()> {
    let (Some(at), Some((start, end))) = (marker.at, marker.window) else {
        return Some(());
    };
    let span = seconds(end.signed_duration_since(start));
    if span <= 0.0 || at < start || at > end {
        return Some(());
    }
    let inner_w = WIDTH - PAD_X * 2.0;
    let x = py::trunc((PAD_X + (seconds(at.signed_duration_since(start)) / span) * inner_w) * AA)?;
    let (top, bottom) = (marker.plot_top * AA, marker.plot_bottom * AA);
    let mut y = top;
    for area in taken.iter() {
        if area.left - 2.0 * AA <= x && x <= area.right + 2.0 * AA && area.top < bottom {
            y = most(y, area.bottom + 3.0 * AA);
        }
    }
    while y < bottom {
        let segment_end = least(y + 6.0 * AA, bottom);
        marks.line(
            Path::Points(vec![(x, y), (x, segment_end)]),
            marker.ink,
            2 * STROKE,
            false,
        )?;
        y = segment_end + 4.0 * AA;
    }
    if marker.label.is_empty() {
        return Some(());
    }
    let ink = measure.ink(marker.label, LABEL_SIZE);
    let top_y = top + 2.0 * AA;
    let bottom_y = bottom - ink.height() - 4.0 * AA - ink.top;
    let row_step = ink.height() + 4.0 * AA;
    if !(row_step > 0.0 && bottom_y.is_finite()) {
        return None; // a measure no font gives: Python would scan rows forever
    }
    let mut rows = Vec::new();
    let mut row = top_y;
    while row < bottom_y {
        rows.push(row);
        row += row_step;
    }
    rows.push(bottom_y);
    let mut fits: Vec<(f64, f64, Rect)> = Vec::new();
    for ty in rows {
        for tx in [x + 4.0 * AA, x - 4.0 * AA - ink.width()] {
            let area = Rect::placed(tx, ty, ink);
            if area.left < PAD_X * AA || area.right > (WIDTH - 8.0) * AA {
                continue;
            }
            if taken
                .iter()
                .any(|other| boxes_overlap(area, *other, LABEL_GAP * AA))
            {
                continue;
            }
            fits.push((tx, ty, area));
        }
    }
    let crossed = |area: Rect| {
        lines
            .iter()
            .any(|line| line_crosses_box(line, area, LINE_GAP * AA))
    };
    let chosen = fits
        .iter()
        .find(|fit| !crossed(fit.2))
        .or(fits.first())
        .copied();
    if let Some((tx, ty, area)) = chosen {
        marks.text((tx, ty), marker.label, marker.ink, LABEL_SIZE)?;
        taken.push(area);
    }
    Some(())
}

/// `_draw_monitor_label(draw, name, plot_top=...)`: the title, its runs of whitespace made single
/// spaces, shortened to the plot's width, left-aligned in the band above the plot. Its box, or
/// `Some(None)` when there is no title to draw.
pub fn draw_monitor_label(
    marks: &mut Marks,
    name: &str,
    plot_top: f64,
    measure: &dyn Measure,
) -> Option<Option<Rect>> {
    let text = py::split(name).join(" ");
    if text.is_empty() {
        return Some(None);
    }
    let text = fit_text(&text, (WIDTH - PAD_X * 2.0) * AA, LABEL_SIZE, measure);
    if text.is_empty() {
        return Some(None);
    }
    let ink = measure.ink(&text, LABEL_SIZE);
    let tx = PAD_X * AA;
    let ty = plot_top * AA - ink.height() - 4.0 * AA;
    let ty = if ty < 2.0 * AA { 2.0 * AA } else { ty };
    marks.text((tx, ty), &text, MONITOR_INK, LABEL_SIZE)?;
    Some(Some(Rect::placed(tx, ty, ink)))
}

/// `_draw_fill(draw, points, plot_bottom=..., color=...)`: the shade under the line through `xy`,
/// down to the plot's bottom, in [`fill_color`]; nothing for fewer than two points.
pub fn draw_fill(
    marks: &mut Marks,
    xy: &Path,
    plot_bottom: f64,
    color: Option<Rgba>,
) -> Option<()> {
    let points = xy.points()?;
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return Some(());
    };
    if points.len() < 2 {
        return Some(());
    }
    let floor_y = plot_bottom * AA;
    marks.polygon(
        xy.then(&[(last.0, floor_y), (first.0, floor_y)]),
        fill_color(color),
    )
}

/// `_draw_line(draw, points, color=...)`: the series' line through `xy`, 3 layout pixels wide with
/// curve joints, in `color` or [`ORANGE`]; nothing for fewer than two points.
pub fn draw_line(marks: &mut Marks, xy: Path, color: Option<Rgba>) -> Option<()> {
    if xy.points()?.len() < 2 {
        return Some(());
    }
    marks.line(xy, color.unwrap_or(ORANGE), 3 * STROKE, true)
}

/// `_draw_threshold(draw, ...)`: the threshold as a dashed line across the plot, in [`DOTTED`].
pub fn draw_threshold(
    marks: &mut Marks,
    floor: f64,
    ceiling: f64,
    threshold: Option<f64>,
    plot_top: f64,
    plot_bottom: f64,
) -> Option<()> {
    let Some(threshold) = threshold else {
        return Some(());
    };
    let y = y_for(threshold, floor, ceiling, plot_top, plot_bottom)?;
    let (left, right) = (PAD_X * AA, (WIDTH - PAD_X) * AA);
    let mut x = left;
    while x < right {
        let x2 = least(x + 7.0 * AA, right);
        marks.line(
            Path::Points(vec![(x, y), (x2, y)]),
            DOTTED,
            2 * STROKE,
            false,
        )?;
        x += 12.0 * AA;
    }
    Some(())
}

/// A measure for the chart modules' own tests: every character `size * 3 / 5` wide.
#[cfg(test)]
pub(crate) struct Monospace;

#[cfg(test)]
impl Measure for Monospace {
    fn ink(&self, text: &str, size: u32) -> Ink {
        let size = f64::from(size);
        Ink {
            left: 0.0,
            top: 0.0,
            right: text.chars().count() as f64 * size * 0.6,
            bottom: size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2^24: the limit as the documentation states it.
    const LIMIT: f64 = 16_777_216.0;

    #[test]
    fn a_curve_takes_a_step_per_layout_pixel_and_two_at_least_per_gap() {
        assert_eq!(MOST_STEPS, LIMIT);
        assert_eq!(
            curve_steps(&[(0.0, 0.0), (7.9, 1.0), (7.9, 2.0)]),
            Some(2.0)
        );
        assert_eq!(curve_steps(&[(0.0, 0.0), (2496.0, 1.0)]), Some(624.0));
        assert_eq!(curve_steps(&[(5.0, 0.0), (1.0, 1.0)]), Some(0.0));
        assert_eq!(curve_steps(&[(0.0, 0.0), (f64::NAN, 1.0)]), None);
    }

    #[test]
    fn a_curve_of_2_24_steps_is_drawn_and_one_of_2_24_and_1_is_refused() {
        // Counted, not drawn: drawing the one at the limit would make 2^24 points.
        let at_the_limit = curve_steps(&[(0.0, 0.0), (4.0 * LIMIT + 3.0, 1.0)]).unwrap();
        assert_eq!(at_the_limit, LIMIT);
        assert!(at_the_limit <= MOST_STEPS);
        let one_more = curve_steps(&[(0.0, 0.0), (4.0 * LIMIT + 4.0, 1.0)]).unwrap();
        assert_eq!(one_more, LIMIT + 1.0);
        assert!(one_more > MOST_STEPS);
    }

    #[test]
    fn a_first_gap_past_2_24_steps_is_refused_before_a_point_is_made() {
        // Three finite anchors; the first gap alone takes 2^24 + 1 steps.
        let gap = 4.0 * (LIMIT + 1.0);
        assert_eq!(
            smooth_path(&[(0.0, 0.0), (gap, 1.0), (gap + 8.0, 0.0)]),
            None
        );
    }

    #[test]
    fn gaps_each_under_the_limit_are_refused_when_together_past_it() {
        // Two gaps of 2^23 + 1 steps each: neither is past 2^24, the curve is.
        let gap = 4.0 * (LIMIT / 2.0 + 1.0);
        let anchors = [(0.0, 0.0), (gap, 1.0), (2.0 * gap, 0.0)];
        assert_eq!(curve_steps(&anchors), Some(LIMIT + 2.0));
        assert_eq!(smooth_path(&anchors), None);
    }

    #[test]
    fn the_sort_orders_as_a_stable_sort_does() {
        // Noise, ties, runs both ways and interleaved blocks, long enough to merge from either end
        // and to gallop: the merges' checked position arithmetic never refuses.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        for size in [0, 1, 2, 63, 64, 65, 127, 300, 701, 2048] {
            for shape in 0..6 {
                let keys: Vec<u64> = (0..size)
                    .map(|i: u64| match shape {
                        0 => next(1 << 20),
                        1 => next(8),
                        2 => size - i,
                        3 => (i % 97) * 5 + next(3),
                        4 if (i / 50).is_multiple_of(2) => i,
                        4 => 10_000 - i,
                        _ => i / (1 + next(200)) * 1000 + next(1000),
                    })
                    .collect();
                let items: Vec<(u64, usize)> = keys.into_iter().zip(0..).collect();
                let mut stable = items.clone();
                stable.sort_by_key(|item| item.0);
                let sorted = sorted_by(items, |a, b| a.0 < b.0);
                assert_eq!(sorted, stable, "{size} keys of shape {shape}");
            }
        }
    }
}
