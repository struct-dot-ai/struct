use chrono::{TimeZone, Utc};
use struct_alerts::cards::{ChartImage, TrendArgs};
use struct_alerts::chart_layout::{Canvas, ChartSpec, Mark, Path, Rect};

use super::*;

const BG: Rgba = [26, 29, 33, 255];
const INK: Rgba = [235, 113, 31, 255];

/// The chart font where the image installs it, or `STRUCT_SLACK_CHART_FONT`'s; `None` (and the test
/// says it measured nothing) on a machine without it.
fn font() -> Option<Font> {
    let path = std::env::var("STRUCT_SLACK_CHART_FONT").unwrap_or(DEFAULT_FONT_PATH.to_string());
    match Font::load(FilePath::new(&path)) {
        Ok(font) => Some(font),
        Err(error) => {
            eprintln!("skipped: no chart font ({error})");
            None
        }
    }
}

fn spec(marks: Vec<Mark>) -> ChartSpec {
    ChartSpec {
        canvas: Canvas {
            size: [40, 20],
            background: BG,
            output: [20, 10],
        },
        marks,
    }
}

fn pixel(image: &Image, x: usize, y: usize) -> Rgba {
    image.get(x, y).unwrap()
}

#[test]
fn shapes_replace_the_pixels_under_them_and_the_chart_is_downsampled_to_its_output() {
    let marks = vec![
        Mark::Rectangle {
            xy: Rect::new(0.0, 0.0, 19.0, 19.0),
            fill: INK,
        },
        Mark::Polygon {
            xy: Path::Points(vec![(24.0, 0.0), (39.0, 0.0), (39.0, 19.0), (24.0, 19.0)]),
            fill: [10, 200, 10, 28],
        },
    ];
    let image = finished(&spec(marks), Finish::KeepAlpha, None).unwrap();
    assert_eq!((image.width, image.height), (20, 10));
    assert_eq!(pixel(&image, 4, 5), INK);
    // A translucent mark replaced the background: the chart keeps its alpha there.
    assert_eq!(pixel(&image, 16, 5)[3], 28);
    assert_eq!(pixel(&image, 16, 5)[1], 200);
    let flat = finished(&spec(vec![]), Finish::Flatten, None).unwrap();
    assert!(flat.pixels.iter().all(|p| *p == BG));
    assert!(!flat.alpha);
}

#[test]
fn flattening_composites_a_translucent_mark_onto_the_background() {
    let marks = vec![Mark::Rectangle {
        xy: Rect::new(0.0, 0.0, 39.0, 19.0),
        fill: [255, 255, 255, 128],
    }];
    let image = finished(&spec(marks), Finish::Flatten, None).unwrap();
    let p = pixel(&image, 10, 5);
    assert_eq!(p[3], 255);
    // Halfway between the background and white.
    assert!((140..=142).contains(&p[0]), "{p:?}");
}

#[test]
fn a_wide_line_and_an_ellipse_cover_what_they_should() {
    let mut canvas = Image::filled(100, 100, BG).unwrap();
    canvas.line(&[(10.0, 50.0), (90.0, 50.0)], INK, 12, false);
    assert_eq!(canvas.get(50, 50).unwrap(), INK);
    assert_eq!(canvas.get(50, 45).unwrap(), INK);
    assert_eq!(canvas.get(50, 55).unwrap(), INK);
    assert_eq!(canvas.get(50, 57).unwrap(), BG);
    assert_eq!(canvas.get(50, 43).unwrap(), BG);
    let mut canvas = Image::filled(100, 100, BG).unwrap();
    canvas.ellipse(Rect::new(10.0, 10.0, 29.0, 29.0), INK, None);
    assert_eq!(canvas.get(20, 20).unwrap(), INK);
    assert_eq!(canvas.get(10, 10).unwrap(), BG);
    canvas.ellipse(Rect::new(10.0, 10.0, 29.0, 29.0), [1, 2, 3, 255], Some(2));
    assert_eq!(canvas.get(20, 20).unwrap(), INK);
    assert_eq!(canvas.get(10, 20).unwrap(), [1, 2, 3, 255]);
}

#[test]
fn a_curved_line_fills_its_bends() {
    let mut plain = Image::filled(60, 60, BG).unwrap();
    let mut curved = Image::filled(60, 60, BG).unwrap();
    let points = [(10.0, 50.0), (30.0, 10.0), (50.0, 50.0)];
    plain.line(&points, INK, 12, false);
    curved.line(&points, INK, 12, true);
    let count = |image: &Image| image.pixels.iter().filter(|p| **p == INK).count();
    assert!(count(&curved) > count(&plain));
}

#[test]
fn compositing_and_blending_follow_pillows_arithmetic() {
    assert_eq!(over(BG, [0, 0, 0, 0]), BG);
    assert_eq!(over(BG, INK), INK);
    assert_eq!(over([0, 0, 0, 0], [200, 100, 50, 128]), [200, 100, 50, 128]);
    assert_eq!(blend_mask(BG, INK, 255), INK);
    assert_eq!(blend_mask(BG, INK, 0), BG);
    assert_eq!(blend_mask([0, 0, 0, 0], [9, 8, 7, 200], 51)[..3], [9, 8, 7]);
}

#[test]
fn lanczos_keeps_a_flat_picture_flat() {
    let image = Image::filled(64, 32, [40, 80, 120, 255]).unwrap();
    let out = image.resize(32, 16).unwrap();
    assert!(out.pixels.iter().all(|p| *p == [40, 80, 120, 255]));
}

#[test]
fn text_needs_the_font() {
    let marks = vec![Mark::Text {
        xy: (2.0, 2.0),
        text: "0".into(),
        fill: INK,
        size: 44,
    }];
    assert!(finished(&spec(marks), Finish::Flatten, None).is_none());
}

#[test]
fn the_font_measures_text_as_pillow_does() {
    let Some(font) = font() else { return };
    // Pillow 13 with DejaVu Sans Mono, `ImageDraw.textbbox((0, 0), text, font=...)`: the left and right
    // edges are Pillow's, the top and bottom within a pixel of its hinted ones.
    for (text, size, want) in [
        ("0", 44, [0.0, 8.0, 26.0, 41.0]),
        ("00", 44, [0.0, 8.0, 53.0, 41.0]),
        ("000", 44, [0.0, 8.0, 79.0, 41.0]),
        ("fired", 44, [0.0, 8.0, 132.0, 41.0]),
        ("g", 44, [0.0, 16.0, 26.0, 50.0]),
        (" ", 44, [0.0, 41.0, 26.0, 41.0]),
        ("W", 44, [0.0, 9.0, 27.0, 41.0]),
        ("", 44, [0.0, 0.0, 0.0, 0.0]),
        ("09:00 PDT", 56, [0.0, 10.0, 303.0, 53.0]),
    ] {
        let ink = font.ink(text, size);
        assert_eq!([ink.left, ink.right], [want[0], want[2]], "{text:?}");
        assert!((ink.top - want[1]).abs() <= 1.0, "{text:?}: {ink:?}");
        assert!((ink.bottom - want[3]).abs() <= 1.0, "{text:?}: {ink:?}");
    }
}

#[test]
fn an_a_cards_chart_is_drawn_as_a_png() {
    let Some(font) = font() else { return };
    let at = |minute: i64| {
        Utc.with_ymd_and_hms(2026, 3, 9, 15, 0, 0).unwrap() + chrono::TimeDelta::minutes(minute)
    };
    let times: Vec<_> = (0..12).map(|i| at(i * 5)).collect();
    let args = TrendArgs {
        values: vec![
            1.0, 2.0, 3.0, 2.5, 4.0, 8.0, 12.0, 11.0, 9.0, 14.0, 13.0, 12.0,
        ],
        threshold: Some(10.0),
        times: times.clone(),
        window_start: times[0],
        window_end: times[11],
        monitor_name: "checkout-api 5xx rate".into(),
        firings: vec![times[6]],
        time_zone: Some("America/Los_Angeles".into()),
        peak_label: None,
        peak_at: None,
        line_color: (224, 30, 90, 255),
    };
    let png = draw_image(&ChartImage::Trend(args), &font).unwrap();
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let reader = decoder.read_info().unwrap();
    let info = reader.info();
    assert_eq!((info.width, info.height), (1440, 388));
    assert_eq!(info.color_type, png::ColorType::Rgba);
}
