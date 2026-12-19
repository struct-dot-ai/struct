//! The drawer of Struct's alert charts: a [`ChartSpec`] from `struct-alerts` painted on its canvas,
//! downsampled and saved as a PNG, with the chart font measuring and drawing its text.
//!
//! `struct-alerts` decides everything a chart shows and where ([`struct_alerts::chart_layout`]):
//! every mark, in order, in canvas pixels. What it leaves to the drawer is done here as Pillow
//! does it for Python's charts:
//!
//! - **Measuring text** ([`Font`] is a [`Measure`]): a text's box as Pillow's
//!   `ImageDraw.textbbox((0, 0), text, font=font)` gives it with the same font. The pen moves by
//!   each glyph's advance, rounded to 1/64 pixel as HarfBuzz rounds it; the box holds the pen's line
//!   from 0 to its end and every glyph's outline, in whole pixels, from the font's ascender. The left
//!   and right edges are Pillow's. Pillow loads the font hinted and this crate does not, so a top or
//!   a bottom edge can differ from Pillow's by a pixel of the canvas: a quarter of a layout pixel.
//! - **Painting**: a line, a polygon, a rectangle and an ellipse replace the pixels under them,
//!   translucent or not, as Pillow's drawing on an RGBA canvas does; text is blended into them by
//!   its coverage; a layer is drawn on a transparent canvas of its own, cut to its rectangle and
//!   composited over the chart.
//! - **Finishing**: a family chart is composited onto its background and downsampled to an RGB PNG
//!   ([`Finish::Flatten`]); the alert trend chart is downsampled as it is, alpha and all
//!   ([`Finish::KeepAlpha`]), as Python saves it. Downsampling is Lanczos, as Pillow's.
//!
//! The pixels are not Pillow's to the bit: shapes are filled by their pixels' centres and glyphs
//! rasterised without hinting. What a chart shows, and where, is the spec's.

#![forbid(unsafe_code)]

use std::f64::consts::PI;
use std::path::Path as FilePath;

use ab_glyph::{point, Font as _, FontVec, Glyph, GlyphId, PxScale};
use struct_alerts::cards::ChartImage;
use struct_alerts::chart_layout::{ChartSpec, Ink, Mark, Measure, Point, Rect, Rgba};
use struct_alerts::trend;

/// Where the image puts the chart font: DejaVu Sans Mono, from Debian's `fonts-dejavu-core`.
pub const DEFAULT_FONT_PATH: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf";

/// Pillow's line spacing between the lines of a text with line breaks, below the height of "A".
const LINE_SPACING: f64 = 4.0;

/// The chart font: what measures and draws a chart's text.
pub struct Font {
    font: FontVec,
    units_per_em: f64,
    ascender: f64,
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font")
            .field("units_per_em", &self.units_per_em)
            .finish_non_exhaustive()
    }
}

impl Font {
    /// The font in `bytes` (a TrueType or OpenType file), or why it can't be read.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Font, String> {
        let font = FontVec::try_from_vec(bytes).map_err(|_| "not a font file".to_string())?;
        let units_per_em = font
            .units_per_em()
            .map(f64::from)
            .filter(|units| *units > 0.0)
            .ok_or_else(|| "the font has no units per em".to_string())?;
        let ascender = f64::from(font.ascent_unscaled());
        Ok(Font {
            font,
            units_per_em,
            ascender,
        })
    }

    /// The font file at `path`, or why it can't be read.
    pub fn load(path: &FilePath) -> Result<Font, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Font::from_bytes(bytes).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn scale(&self, size: u32) -> f64 {
        f64::from(size) / self.units_per_em
    }

    /// The ascender at `size` pixels, in whole pixels as FreeType sizes it (rounded up).
    fn ascender_px(&self, size: u32) -> f64 {
        (self.ascender * self.scale(size)).ceil()
    }

    /// Each glyph of `line` with its pen position, in pixels from the line's start, as HarfBuzz
    /// places it (advances rounded to 1/64 pixel), and the pen's end.
    fn layout(&self, line: &str, size: u32) -> (Vec<(GlyphId, f64)>, f64) {
        let scale = self.scale(size);
        let mut pen = 0i64;
        let mut glyphs = Vec::new();
        for c in line.chars() {
            let id = self.font.glyph_id(c);
            glyphs.push((id, pen as f64 / 64.0));
            let advance = f64::from(self.font.h_advance_unscaled(id)) * scale * 64.0;
            pen = pen.saturating_add(advance.round() as i64);
        }
        (glyphs, pen as f64 / 64.0)
    }

    /// One line's box as Pillow's `getbbox` gives it, drawn from `(0, 0)` with anchor `la`.
    fn line_ink(&self, line: &str, size: u32) -> Ink {
        if line.is_empty() {
            return Ink {
                left: 0.0,
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
            };
        }
        let scale = self.scale(size);
        let (glyphs, end) = self.layout(line, size);
        let (mut x_min, mut x_max) = (0.0f64, round_half_up(end));
        let (mut y_min, mut y_max) = (0.0f64, 0.0f64);
        for (id, pen) in glyphs {
            let px = round_half_up(pen);
            if let Some(outline) = self.font.outline(id) {
                // The outline's box in font units, y up (ab_glyph keeps the top in `min.y`).
                let b = outline.bounds;
                let (left, right) = (b.min.x.min(b.max.x), b.min.x.max(b.max.x));
                let (low, high) = (b.min.y.min(b.max.y), b.min.y.max(b.max.y));
                x_min = x_min.min(px + (f64::from(left) * scale).floor());
                x_max = x_max.max(px + (f64::from(right) * scale).ceil());
                // Rounded rather than rounded out: hinting moves these edges to whole pixels.
                y_min = y_min.min((f64::from(low) * scale).round());
                y_max = y_max.max((f64::from(high) * scale).round());
            }
        }
        let anchor = self.ascender_px(size);
        Ink {
            left: x_min,
            top: anchor - y_max,
            right: x_max,
            bottom: anchor - y_min,
        }
    }

    /// The distance between two lines of a text with line breaks, as Pillow spaces them.
    fn line_step(&self, size: u32) -> f64 {
        self.line_ink("A", size).bottom + LINE_SPACING
    }
}

impl Measure for Font {
    fn ink(&self, text: &str, size: u32) -> Ink {
        if !text.contains('\n') {
            return self.line_ink(text, size);
        }
        let step = self.line_step(size);
        let mut lines = text.split('\n').enumerate().map(|(index, line)| {
            let ink = self.line_ink(line, size);
            let top = index as f64 * step;
            Ink {
                left: ink.left,
                top: ink.top + top,
                right: ink.right,
                bottom: ink.bottom + top,
            }
        });
        let Some(first) = lines.next() else {
            return self.line_ink("", size);
        };
        lines.fold(first, |a, b| Ink {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        })
    }
}

/// C's rounding of a 26.6 position to whole pixels (`(x + 32) >> 6`): halves go up.
fn round_half_up(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// How a finished canvas becomes the PNG.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// Composited onto the canvas's background, downsampled, and saved as RGB: the family charts.
    Flatten,
    /// Downsampled as it is and saved as RGBA: the alert trend chart.
    KeepAlpha,
}

/// The chart `image` asks for, drawn: its PNG, or `None` when it has nothing to draw.
pub fn draw_image(image: &ChartImage, font: &Font) -> Option<Vec<u8>> {
    match image {
        ChartImage::Spec(spec) => draw(spec, Finish::Flatten, font),
        ChartImage::Stacked(specs) => draw_stacked(specs, font),
        ChartImage::Trend(args) => {
            let spec = trend::render_card_trend(args, font)?;
            draw(&spec, trend_finish(), font)
        }
        ChartImage::Breadth(args) => {
            let spec = trend::render_breadth_trend(args, font)?;
            draw(&spec, trend_finish(), font)
        }
    }
}

fn trend_finish() -> Finish {
    if trend::TREND_KEEPS_ALPHA {
        Finish::KeepAlpha
    } else {
        Finish::Flatten
    }
}

/// `spec` painted, finished as `finish` says, and saved as a PNG; `None` for a canvas or an output
/// with no pixels, or one too large to hold.
pub fn draw(spec: &ChartSpec, finish: Finish, font: &Font) -> Option<Vec<u8>> {
    let image = finished(spec, finish, Some(font))?;
    encode(&image)
}

/// Several family charts, each finished, one above the other on the background (the legs card).
fn draw_stacked(specs: &[ChartSpec], font: &Font) -> Option<Vec<u8>> {
    let drawn: Vec<Image> = specs
        .iter()
        .map(|spec| finished(spec, Finish::Flatten, Some(font)))
        .collect::<Option<_>>()?;
    let width = drawn.first()?.width;
    let height = drawn.iter().map(|image| image.height).sum::<usize>();
    let background = specs.first()?.canvas.background;
    let mut out = Image::filled(
        width,
        height,
        [background[0], background[1], background[2], 255],
    )?;
    out.alpha = false;
    let mut top = 0;
    for image in &drawn {
        for y in 0..image.height {
            for x in 0..image.width.min(width) {
                if let (Some(pixel), Some(slot)) = (image.get(x, y), out.at(x, top + y)) {
                    *slot = pixel;
                }
            }
        }
        top += image.height;
    }
    encode(&out)
}

/// The canvas painted and finished, at the output's size.
fn finished(spec: &ChartSpec, finish: Finish, font: Option<&Font>) -> Option<Image> {
    let [width, height] = spec.canvas.size;
    let [out_width, out_height] = spec.canvas.output;
    let mut canvas = Image::filled(width as usize, height as usize, spec.canvas.background)?;
    paint(&mut canvas, &spec.marks, font)?;
    match finish {
        Finish::Flatten => {
            let mut base = Image::filled(canvas.width, canvas.height, spec.canvas.background)?;
            base.composite_over(&canvas);
            for pixel in &mut base.pixels {
                pixel[3] = 255;
            }
            let mut out = base.resize(out_width as usize, out_height as usize)?;
            out.alpha = false;
            Some(out)
        }
        Finish::KeepAlpha => canvas.resize_premultiplied(out_width as usize, out_height as usize),
    }
}

/// Paints `marks` on `canvas` in order.
fn paint(canvas: &mut Image, marks: &[Mark], font: Option<&Font>) -> Option<()> {
    for mark in marks {
        match mark {
            Mark::Line {
                xy,
                fill,
                width,
                curve,
            } => {
                let points = xy.points()?;
                canvas.line(&points, *fill, *width, *curve);
            }
            Mark::Polygon { xy, fill } => {
                let centres: Vec<Point> = xy
                    .points()?
                    .iter()
                    .map(|(x, y)| (x + 0.5, y + 0.5))
                    .collect();
                canvas.fill_polygon(&centres, *fill);
            }
            Mark::Rectangle { xy, fill } => canvas.rectangle(*xy, *fill),
            Mark::Ellipse {
                xy,
                fill,
                outline,
                width,
            } => {
                if let Some(fill) = fill {
                    canvas.ellipse(*xy, *fill, None);
                }
                if let Some(outline) = outline {
                    if fill.as_ref() != Some(outline) && *width != 0 {
                        canvas.ellipse(*xy, *outline, Some(*width));
                    }
                }
            }
            Mark::Text {
                xy,
                text,
                fill,
                size,
            } => canvas.text(*xy, text, *fill, *size, font?),
            Mark::Layer { clip, marks } => {
                let mut layer = Image::filled(canvas.width, canvas.height, [0, 0, 0, 0])?;
                paint(&mut layer, marks, font)?;
                layer.keep_inside(*clip);
                canvas.composite_over(&layer);
            }
        }
    }
    Some(())
}

/// Encodes `image` as a PNG.
fn encode(image: &Image) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(
            &mut bytes,
            u32::try_from(image.width).ok()?,
            u32::try_from(image.height).ok()?,
        );
        encoder.set_color(if image.alpha {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        let mut writer = encoder.write_header().ok()?;
        let data: Vec<u8> = if image.alpha {
            image.pixels.iter().flatten().copied().collect()
        } else {
            image
                .pixels
                .iter()
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect()
        };
        writer.write_image_data(&data).ok()?;
        writer.finish().ok()?;
    }
    Some(bytes)
}

/// The largest canvas drawn: a chart's is under three million pixels.
const MOST_PIXELS: usize = 64 * 1024 * 1024;

/// An RGBA picture, row by row.
#[derive(Clone, Debug)]
struct Image {
    width: usize,
    height: usize,
    pixels: Vec<Rgba>,
    /// Whether the PNG keeps the alpha.
    alpha: bool,
}

impl Image {
    fn filled(width: usize, height: usize, color: Rgba) -> Option<Image> {
        let count = width.checked_mul(height)?;
        if count == 0 || count > MOST_PIXELS {
            return None;
        }
        Some(Image {
            width,
            height,
            pixels: vec![color; count],
            alpha: true,
        })
    }

    fn index(&self, x: i64, y: i64) -> Option<usize> {
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        (x < self.width && y < self.height).then(|| y * self.width + x)
    }

    fn get(&self, x: usize, y: usize) -> Option<Rgba> {
        if x < self.width && y < self.height {
            self.pixels.get(y * self.width + x).copied()
        } else {
            None
        }
    }

    fn at(&mut self, x: usize, y: usize) -> Option<&mut Rgba> {
        if x < self.width && y < self.height {
            self.pixels.get_mut(y * self.width + x)
        } else {
            None
        }
    }

    fn set(&mut self, x: i64, y: i64, color: Rgba) {
        if let Some(index) = self.index(x, y) {
            if let Some(pixel) = self.pixels.get_mut(index) {
                *pixel = color;
            }
        }
    }

    /// Every pixel in row `y` from `x0` to `x1`, both in, set to `color`.
    fn span(&mut self, y: i64, x0: i64, x1: i64, color: Rgba) {
        if y < 0 || y >= self.height as i64 {
            return;
        }
        let (x0, x1) = (x0.max(0), x1.min(self.width as i64 - 1));
        for x in x0..=x1 {
            self.set(x, y, color);
        }
    }

    /// The pixels whose centres the polygon through `points` holds (even-odd), set to `color`.
    fn fill_polygon(&mut self, points: &[Point], color: Rgba) {
        if points.len() < 2 || points.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
            return;
        }
        let (mut top, mut bottom) = (f64::INFINITY, f64::NEG_INFINITY);
        for (_, y) in points {
            top = top.min(*y);
            bottom = bottom.max(*y);
        }
        let first_row = (top - 0.5).ceil().max(0.0) as i64;
        let last_row = (bottom - 0.5).floor().min(self.height as f64 - 1.0) as i64;
        let mut crossings: Vec<f64> = Vec::new();
        for row in first_row..=last_row {
            let yc = row as f64 + 0.5;
            crossings.clear();
            for (index, &(x0, y0)) in points.iter().enumerate() {
                let Some(&(x1, y1)) = points.get((index + 1) % points.len()) else {
                    continue;
                };
                if (y0 <= yc && yc < y1) || (y1 <= yc && yc < y0) {
                    crossings.push(x0 + (yc - y0) * (x1 - x0) / (y1 - y0));
                }
            }
            crossings.sort_by(f64::total_cmp);
            for pair in crossings.chunks(2) {
                if let [a, b] = pair {
                    self.span(
                        row,
                        (a - 0.5).ceil() as i64,
                        (b - 0.5).floor() as i64,
                        color,
                    );
                }
            }
        }
    }

    /// Pillow's `line`: segments between the points, truncated to whole pixels, `width` wide; with
    /// `curve`, a round joint at each bend of a line wider than 4 pixels.
    fn line(&mut self, points: &[Point], color: Rgba, width: u32, curve: bool) {
        let whole: Vec<Point> = points.iter().map(|(x, y)| (x.trunc(), y.trunc())).collect();
        for pair in whole.windows(2) {
            if let [a, b] = pair {
                self.segment(*a, *b, color, width);
            }
        }
        if curve && width > 4 {
            let radius = f64::from(width) / 2.0 - 0.5;
            let heading = |p: &Point, q: &Point| (q.0 - p.0).atan2(p.1 - q.1);
            for three in points.windows(3) {
                if let [a, b, c] = three {
                    if heading(a, b) != heading(b, c) {
                        self.disc((b.0 + 0.5, b.1 + 0.5), radius, color);
                    }
                }
            }
        }
    }

    /// One straight segment between pixel centres, `width` pixels wide.
    fn segment(&mut self, a: Point, b: Point, color: Rgba, width: u32) {
        let (a, b) = ((a.0 + 0.5, a.1 + 0.5), (b.0 + 0.5, b.1 + 0.5));
        if width <= 1 {
            let steps = (b.0 - a.0).abs().max((b.1 - a.1).abs()).ceil().max(1.0) as i64;
            for step in 0..=steps {
                let t = step as f64 / steps as f64;
                let x = (a.0 + (b.0 - a.0) * t).floor() as i64;
                let y = (a.1 + (b.1 - a.1) * t).floor() as i64;
                self.set(x, y, color);
            }
            return;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx.hypot(dy);
        let half = f64::from(width) / 2.0;
        if length == 0.0 {
            self.set(a.0.floor() as i64, a.1.floor() as i64, color);
            return;
        }
        let (nx, ny) = (-dy / length * half, dx / length * half);
        let quad = [
            (a.0 + nx, a.1 + ny),
            (b.0 + nx, b.1 + ny),
            (b.0 - nx, b.1 - ny),
            (a.0 - nx, a.1 - ny),
        ];
        self.fill_polygon(&quad, color);
    }

    /// The pixels whose centres are within `radius` of `centre`.
    fn disc(&mut self, centre: Point, radius: f64, color: Rgba) {
        if !(radius > 0.0 && centre.0.is_finite() && centre.1.is_finite()) {
            return;
        }
        let first = (centre.1 - radius - 0.5).ceil() as i64;
        let last = (centre.1 + radius - 0.5).floor() as i64;
        for row in first..=last {
            let dy = row as f64 + 0.5 - centre.1;
            let reach = (radius * radius - dy * dy).max(0.0).sqrt();
            self.span(
                row,
                (centre.0 - reach - 0.5).ceil() as i64,
                (centre.0 + reach - 0.5).floor() as i64,
                color,
            );
        }
    }

    /// Pillow's filled `rectangle`: whole pixels, both edges in.
    fn rectangle(&mut self, area: Rect, color: Rgba) {
        if !finite(area) {
            return;
        }
        let (x0, x1) = (area.left.trunc() as i64, area.right.trunc() as i64);
        for row in (area.top.trunc() as i64)..=(area.bottom.trunc() as i64) {
            self.span(row, x0, x1, color);
        }
    }

    /// Pillow's `ellipse` inside the whole-pixel box `area` (both edges in): filled, or with
    /// `outline`, a ring that many pixels wide.
    fn ellipse(&mut self, area: Rect, color: Rgba, outline: Option<u32>) {
        if !finite(area) {
            return;
        }
        let (x0, y0) = (area.left.trunc(), area.top.trunc());
        let (x1, y1) = (area.right.trunc() + 1.0, area.bottom.trunc() + 1.0);
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (a, b) = ((x1 - x0) / 2.0, (y1 - y0) / 2.0);
        if a <= 0.0 || b <= 0.0 {
            return;
        }
        let inner = outline.map(|w| (a - f64::from(w), b - f64::from(w)));
        let inside = |x: f64, y: f64, a: f64, b: f64| {
            a > 0.0 && b > 0.0 && ((x - cx) / a).powi(2) + ((y - cy) / b).powi(2) <= 1.0
        };
        for row in (y0 as i64)..(y1 as i64) {
            for column in (x0 as i64)..(x1 as i64) {
                let (x, y) = (column as f64 + 0.5, row as f64 + 0.5);
                if !inside(x, y, a, b) {
                    continue;
                }
                if let Some((ia, ib)) = inner {
                    if inside(x, y, ia, ib) {
                        continue;
                    }
                }
                self.set(column, row, color);
            }
        }
    }

    /// Pillow's `text` with anchor `la`: each line from `xy`, its glyphs blended into the canvas by
    /// their coverage.
    fn text(&mut self, xy: Point, text: &str, color: Rgba, size: u32, font: &Font) {
        if !(xy.0.is_finite() && xy.1.is_finite()) {
            return;
        }
        let scale =
            PxScale::from((f64::from(font.font.height_unscaled()) * font.scale(size)) as f32);
        let step = font.line_step(size);
        for (index, line) in text.split('\n').enumerate() {
            let baseline = xy.1 + index as f64 * step + font.ascender_px(size);
            let (glyphs, _) = font.layout(line, size);
            for (id, pen) in glyphs {
                let glyph = Glyph {
                    id,
                    scale,
                    position: point((xy.0 + pen) as f32, baseline as f32),
                };
                let Some(outlined) = font.font.outline_glyph(glyph) else {
                    continue;
                };
                let bounds = outlined.px_bounds();
                let (left, top) = (bounds.min.x as i64, bounds.min.y as i64);
                outlined.draw(|gx, gy, coverage| {
                    let mask = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
                    if mask == 0 {
                        return;
                    }
                    if let Some(index) = self.index(left + i64::from(gx), top + i64::from(gy)) {
                        if let Some(pixel) = self.pixels.get_mut(index) {
                            *pixel = blend_mask(*pixel, color, mask);
                        }
                    }
                });
            }
        }
    }

    /// Every pixel outside `clip` (both edges in) made transparent: `Image.composite` with a
    /// rectangle mask.
    fn keep_inside(&mut self, clip: Rect) {
        let (x0, y0) = (clip.left.trunc() as i64, clip.top.trunc() as i64);
        let (x1, y1) = (clip.right.trunc() as i64, clip.bottom.trunc() as i64);
        let width = self.width;
        for (index, pixel) in self.pixels.iter_mut().enumerate() {
            let (x, y) = ((index % width) as i64, (index / width) as i64);
            if !(x0 <= x && x <= x1 && y0 <= y && y <= y1) {
                *pixel = [0, 0, 0, 0];
            }
        }
    }

    /// `alpha_composite(src)`: `src` over this picture, as Pillow computes it.
    fn composite_over(&mut self, src: &Image) {
        for (dst, src) in self.pixels.iter_mut().zip(&src.pixels) {
            *dst = over(*dst, *src);
        }
    }

    /// Lanczos to `width` by `height`, rows first, as Pillow resizes an RGB picture.
    fn resize(&self, width: usize, height: usize) -> Option<Image> {
        let rows = resample(self, width, height, true)?;
        resample(&rows, width, height, false)
    }

    /// Lanczos with the colours premultiplied by their alpha, as Pillow resizes an RGBA picture.
    fn resize_premultiplied(&self, width: usize, height: usize) -> Option<Image> {
        let mut premultiplied = self.clone();
        for pixel in &mut premultiplied.pixels {
            let alpha = u32::from(pixel[3]);
            for channel in pixel.iter_mut().take(3) {
                *channel = mul_div_255(u32::from(*channel), alpha);
            }
        }
        let mut out = premultiplied.resize(width, height)?;
        for pixel in &mut out.pixels {
            let alpha = u32::from(pixel[3]);
            if alpha != 0 && alpha != 255 {
                for channel in pixel.iter_mut().take(3) {
                    *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
                }
            }
        }
        out.alpha = true;
        Some(out)
    }
}

fn finite(area: Rect) -> bool {
    [area.left, area.top, area.right, area.bottom]
        .iter()
        .all(|v| v.is_finite())
}

/// Pillow's `MULDIV255`.
fn mul_div_255(a: u32, b: u32) -> u8 {
    let t = a * b + 128;
    (((t >> 8) + t) >> 8).min(255) as u8
}

/// Pillow's `BLEND`: `a` towards `b` by `mask` of 255.
fn blend(mask: u8, a: u8, b: u8) -> u8 {
    let t = (i32::from(b) - i32::from(a)) * i32::from(mask) + i32::from(a) * 255 + 128;
    (((t >> 8) + t) >> 8).clamp(0, 255) as u8
}

/// A glyph's pixel with coverage `mask`, as Pillow's text drawing fills it: each channel blended
/// towards the ink, a colour on a transparent pixel taken whole.
fn blend_mask(out: Rgba, ink: Rgba, mask: u8) -> Rgba {
    let mut pixel = out;
    for (channel, (slot, ink)) in pixel.iter_mut().zip(ink).enumerate() {
        let m = if channel != 3 && out[3] == 0 {
            255
        } else {
            mask
        };
        *slot = blend(m, *slot, ink);
    }
    pixel
}

/// Pillow's `ImagingAlphaComposite` for one pixel: `src` over `dst`.
fn over(dst: Rgba, src: Rgba) -> Rgba {
    const BITS: u32 = 7;
    let shift = |a: u32| ((a >> 8) + a) >> 8;
    let (sa, da) = (u32::from(src[3]), u32::from(dst[3]));
    if sa == 0 {
        return dst;
    }
    let outa255 = sa * 255 + da * (255 - sa);
    let coef1 = (u64::from(sa) * 255 * 255 * (1 << BITS) / u64::from(outa255)) as u32;
    let coef2 = 255 * (1 << BITS) - coef1;
    let mut out = [0u8; 4];
    for (index, slot) in out.iter_mut().take(3).enumerate() {
        let (s, d) = (u32::from(src[index]), u32::from(dst[index]));
        let t = s * coef1 + d * coef2;
        *slot = (shift(t + (0x80 << BITS)) >> BITS).min(255) as u8;
    }
    out[3] = shift(outa255 + 0x80).min(255) as u8;
    out
}

/// Lanczos's kernel (`a = 3`).
fn lanczos(x: f64) -> f64 {
    let sinc = |x: f64| {
        if x == 0.0 {
            1.0
        } else {
            (PI * x).sin() / (PI * x)
        }
    };
    if (-3.0..3.0).contains(&x) {
        sinc(x) * sinc(x / 3.0)
    } else {
        0.0
    }
}

/// Pillow's resampling coefficients from `input` samples to `output`: each output's first input and
/// its weights, in 22-bit fixed point.
fn coefficients(input: usize, output: usize) -> Option<Vec<(usize, Vec<i64>)>> {
    if input == 0 || output == 0 {
        return None;
    }
    let scale = input as f64 / output as f64;
    let filter_scale = scale.max(1.0);
    let support = 3.0 * filter_scale;
    let mut all = Vec::with_capacity(output);
    for out in 0..output {
        let centre = (out as f64 + 0.5) * scale;
        let first = ((centre - support + 0.5) as i64).max(0) as usize;
        let last = ((centre + support + 0.5) as i64).min(input as i64).max(0) as usize;
        let weights: Vec<f64> = (first..last)
            .map(|x| lanczos((x as f64 - centre + 0.5) / filter_scale))
            .collect();
        let total: f64 = weights.iter().sum();
        let fixed = weights
            .iter()
            .map(|w| {
                let w = if total != 0.0 { w / total } else { *w };
                let scaled = w * f64::from(1u32 << 22);
                if scaled < 0.0 {
                    (scaled - 0.5) as i64
                } else {
                    (scaled + 0.5) as i64
                }
            })
            .collect();
        all.push((first, fixed));
    }
    Some(all)
}

/// One pass of the resampling: along rows to `width` (`rows`), or along columns to `height`.
fn resample(image: &Image, width: usize, height: usize, rows: bool) -> Option<Image> {
    let (out_width, out_height) = if rows {
        (width, image.height)
    } else {
        (image.width, height)
    };
    let coefficients = if rows {
        coefficients(image.width, width)?
    } else {
        coefficients(image.height, height)?
    };
    let mut out = Image::filled(out_width, out_height, [0, 0, 0, 0])?;
    for y in 0..out_height {
        for x in 0..out_width {
            let (first, weights) = coefficients.get(if rows { x } else { y })?;
            let mut sums = [1i64 << 21; 4];
            for (offset, weight) in weights.iter().enumerate() {
                let pixel = if rows {
                    image.get(first + offset, y)?
                } else {
                    image.get(x, first + offset)?
                };
                for (sum, channel) in sums.iter_mut().zip(pixel) {
                    *sum += i64::from(channel) * weight;
                }
            }
            *out.at(x, y)? = sums.map(|sum| (sum >> 22).clamp(0, 255) as u8);
        }
    }
    out.alpha = image.alpha;
    Some(out)
}

#[cfg(test)]
mod tests;
