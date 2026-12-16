//! The trend cards' views and charts: a value unusual against its own history (family C,
//! [`TrendCard::Unusual`]) and a value forecast to cross its limit (family D,
//! [`TrendCard::Projection`]).
//!
//! A trend card is for a monitor whose detect is one of its kind, `anomaly` or `forecast`, in
//! aggregate mode ([`TrendCard::own`]); a monitor edited into another kind keeps the threshold
//! card's view. Its view is the standard card's with the family's words
//! ([`crate::unusual::anomaly_words`], [`crate::projection::forecast_words`]) and small line:
//! `since 3:15 PM`, the monitor's own detail, the family's parts and a formula's expression. Its
//! chart is drawn from evidence the host has read: the series and the learned band over the chart's
//! window for C ([`crate::chart_band::render_band`]), the series and the fitted line's moment for D
//! ([`crate::chart_projection::render_projection`]).
//!
//! The caller reads the evidence and passes it as JSON. Its shape depends on the family:
//! For C, `{"window": [start, end], "bands": [[slot, center, spread], ...], "series": {...},
//! "model": ...}`, a slot being an hour of the week (0 is Monday 00:00 UTC); for D, `{"as_of": ...,
//! "series": {...}, "fit_start": ...}`; a series is `{"start", "step", "values"}`, a value every
//! `step` seconds from `start`. The monitor and the firing come as a [`TrendFiring`], and the clock
//! is an argument. Reading the evidence, and the time a card reads it for, stay with the host.
//!
//! A function returns `None` where Python raises (it does not catch): a firing's details or facts
//! of the wrong type, evidence it can't read, a time outside the years 1 to 9999, and what the
//! words and charts it calls refuse.

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};
use struct_ql::compile::formulas::compare;
use struct_ql::contract::{Anomaly, Detect, Forecast, Monitor};
use struct_ql::json::Json;
use struct_ql::parser::Parser;

use crate::chart_band::{render_band, Band, Slots};
use crate::chart_layout::{later, ChartSpec, Measure, Rgba};
use crate::chart_projection::{render_projection, Projection};
use crate::family::Family;
use crate::format;
use crate::lines::Part;
use crate::projection::forecast_words;
use crate::py;
use crate::render::{bar_color_rgba, CardView};
use crate::seams::stored_presentation;
use crate::shared::{condition_of, parse_time, MonitorSource};
use crate::units::output_unit;
use crate::unusual::{anomaly_words, leaf_facts, never_negative};
use crate::wording::WordingInput;

/// The most whole seconds a Python `timedelta` holds: 999,999,999 days and a day less a second.
/// `chart_projection` uses the same limit.
const MOST_TIMEDELTA_SECONDS: i128 = 86_399_999_999_999;

/// What a trend card reads of the monitor and of the firing it is for.
#[derive(Clone, Copy, Debug)]
pub struct TrendFiring<'a> {
    /// How the monitor's source is stored: the card reads its condition document and presentation.
    pub monitor: &'a MonitorSource,
    /// The monitor's name, raw, or empty text: the heading its sentence doesn't repeat, and the
    /// chart's title.
    pub name: &'a str,
    /// The monitor's severity: the chart line's colour ([`bar_color_rgba`]).
    pub severity: &'a str,
    /// The monitor's evaluation window, in seconds; 0 reads as 900, as Python's `or 900` reads it.
    pub evaluation_window_seconds: i64,
    /// The firing's `evaluation_details`, as stored, any JSON: the words read its `facts`.
    pub evaluation_details: &'a Json,
    /// The firing's own value: an anomaly's words name it when the facts hold none.
    pub query_value: Option<f64>,
    /// The firing's group: each key once, in its order.
    pub group: &'a [(String, Json)],
    /// When the firing opened: the band chart marks it `fired`, as does the projection's.
    pub started_at: DateTime<Utc>,
}

/// One of the two trend cards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrendCard {
    /// Family C, "unusual for this time": an anomaly against its learned band.
    Unusual,
    /// Family D, "heading for a line": a forecast's fitted line and where it reaches the limit.
    Projection,
}

impl TrendCard {
    /// The detect kind the card is for: `anomaly` or `forecast`.
    pub fn kind(self) -> &'static str {
        match self {
            TrendCard::Unusual => "anomaly",
            TrendCard::Projection => "forecast",
        }
    }

    /// The card's family letter: `C` or `D`.
    pub fn letter(self) -> &'static str {
        match self {
            TrendCard::Unusual => "C",
            TrendCard::Projection => "D",
        }
    }

    /// `_own(ctx)`: the monitor's condition document while its detect is still this card's kind,
    /// in aggregate mode; `Some(None)` for a monitor edited into another kind or mode, a template
    /// monitor and a source that doesn't decode. `None` where [`condition_of`] can't tell.
    pub fn own(self, monitor: &MonitorSource, parser: &dyn Parser) -> Option<Option<Monitor>> {
        let doc = condition_of(monitor, parser)?;
        Some(doc.filter(|doc| doc.mode == "aggregate" && doc.detect.kind() == self.kind()))
    }

    /// `supports(ctx, family)`: whether the card takes a firing of `family`: the family's letter
    /// is the card's and the card owns the monitor ([`TrendCard::own`]). The letter is read first,
    /// so another family's monitor is not decoded. `None` where [`TrendCard::own`] is.
    pub fn supports(
        self,
        monitor: &MonitorSource,
        family: &Family,
        parser: &dyn Parser,
    ) -> Option<bool> {
        if family.letter != self.letter() {
            return Some(false);
        }
        Some(self.own(monitor, parser)?.is_some())
    }

    /// `view(ctx, family, base, evidence, now, zone)`: the card's view, built on `base`, the
    /// threshold card's view of the firing; `base` itself for a monitor the card doesn't own.
    ///
    /// The words are the family's, from the firing's facts, with the base view's presentation (else
    /// the monitor's stored one) and metric catalog, the monitor's name as their heading, the unit
    /// of the value the detect compares and `extra_nouns` for group keys of the host's own (Python
    /// has none: an empty map words as it does); C names the firing's own value when the facts hold
    /// none, and D tells a crossing from `now`. The view takes the words' wording and current value
    /// (else the base's), the base's peak only where the family shows one, and the small line
    /// `since 3:15 PM` (rank 0), the presentation's detail (rank 0), the family's parts and a
    /// formula's expression (rank 5). Every other field is the base's. Neither the family nor the
    /// evidence is read, as in Python.
    ///
    /// `None` for details that are neither an object nor false, and where the words are `None`.
    pub fn view(
        self,
        firing: &TrendFiring<'_>,
        base: &CardView,
        now: DateTime<Utc>,
        extra_nouns: &BTreeMap<String, String>,
        parser: &dyn Parser,
    ) -> Option<CardView> {
        let Some(doc) = self.own(firing.monitor, parser)? else {
            // Edited into another kind: the threshold card's view of this firing.
            return Some(base.clone());
        };
        let presentation = match &base.presentation {
            Some(presentation) => Some(presentation.clone()),
            None => stored_presentation(firing.monitor)?,
        };
        let unit = unit_of(&doc);
        let window_seconds = match firing.evaluation_window_seconds {
            0 => 900,
            seconds => seconds,
        };
        let input = WordingInput {
            facts: facts_of(firing.evaluation_details)?,
            fallback_value: firing.query_value,
            window_seconds,
            unit: unit.as_deref(),
            group: firing.group,
            presentation: presentation.as_ref(),
            metric_display: &base.metric_display,
            heading: firing.name,
            extra_nouns,
        };
        let words = match self {
            TrendCard::Unusual => anomaly_words(&doc, &input, parser)?,
            TrendCard::Projection => forecast_words(&doc, &input, now, parser)?,
        };
        let since = Part::shown_as(
            format!("since{}{}", format::NBSP, format::clock(base.started_at)),
            0,
            format!("since {}", format::clock_text(base.started_at)),
        );
        let custom_detail = words.wording.custom_detail.clone().unwrap_or_default();
        let detail = words.wording.detail_text.clone().unwrap_or_default();
        let mut small_parts = vec![Some(since), Some(Part::new(custom_detail, 0))];
        small_parts.extend(words.parts);
        small_parts.push(Some(Part::new(detail, 5)));
        let mut view = base.clone();
        view.wording = words.wording;
        view.current = words.current.or(base.current);
        view.peak = if words.peak { base.peak } else { None };
        view.small_parts = Some(small_parts);
        Some(view)
    }

    /// `chart(ctx, family, evidence, now, zone)`: the card's chart from the evidence the host read,
    /// its time axis labelled in `zone`, text measured with `measure`; `Some(None)` for a monitor
    /// the card doesn't own, evidence that is empty, and where the chart draws none.
    ///
    /// C draws the series against the learned band over the evidence's `window`: `Some(None)`
    /// without a window of two readable times. Its slots are read as Python's `int()` and
    /// `float()` read them, so `"14"` and `14.9` are slot 14 and a later slot replaces an earlier
    /// one; its model is the evidence's (`recent` when false), written as Python's `str()` writes
    /// it; the low edge stops at 0 for a value that can't be negative
    /// ([`crate::unusual::never_negative`]). D draws the series and the fitted line from the
    /// evidence's `as_of`: `Some(None)` without a readable one, or without a leaf whose
    /// `fitted_now` and `slope_per_hour` are numbers (`true` and `false` count, as in Python). Its
    /// horizon is the leaf's, read by `int()`, an hour when false or 0; its caption's limit is in
    /// the value's unit without a trailing `.00`. Both scale a value whose unit is `1` by 100, mark
    /// the firing's start and colour the line by the monitor's severity.
    ///
    /// `None` where Python raises: evidence, details or facts of the wrong type, a slot, an edge or
    /// a horizon that `int()` or `float()` refuses, a time outside the years 1 to 9999, a series
    /// point past what a `timedelta` holds, and what the chart refuses.
    pub fn chart(
        self,
        firing: &TrendFiring<'_>,
        evidence: &Json,
        zone: Option<&str>,
        measure: &dyn Measure,
        parser: &dyn Parser,
    ) -> Option<Option<ChartSpec>> {
        let Some(doc) = self.own(firing.monitor, parser)? else {
            return Some(None);
        };
        if !evidence.truthy() {
            return Some(None);
        }
        match &doc.detect {
            Detect::Anomaly(detect) => band_chart(firing, &doc, detect, evidence, zone, measure),
            Detect::Forecast(detect) => {
                projection_chart(firing, &doc, detect, evidence, zone, measure)
            }
            // The card owns only a monitor of its own kind.
            _ => Some(None),
        }
    }

    /// `reminder(view, evidence, now)`: what the card adds to a reminder; nothing, so the shared
    /// reminder reads the view's current value.
    pub fn reminder(
        self,
        _view: &CardView,
        _evidence: &Json,
        _now: DateTime<Utc>,
    ) -> Option<String> {
        None
    }

    /// `mute_ended(view, evidence, now)`: what the card adds to a reply when a mute ends; nothing.
    pub fn mute_ended(
        self,
        _view: &CardView,
        _evidence: &Json,
        _now: DateTime<Utc>,
    ) -> Option<String> {
        None
    }

    /// `worse(family)`: whether the card replies when the firing gets worse; never, as a reply
    /// needs a limit the value moves away from, and a band moves every hour and a projection every
    /// check.
    pub fn worse(self, _family: &Family) -> bool {
        false
    }
}

/// `_facts(ctx)`: the firing's `facts` when they are an object, else `Some(None)`. `None` for
/// details that are neither an object nor false, where Python raises.
fn facts_of(details: &Json) -> Option<Option<&Json>> {
    if !details.truthy() {
        return Some(None);
    }
    details.as_object()?;
    Some(
        details
            .get("facts")
            .filter(|facts| facts.as_object().is_some()),
    )
}

/// `_unit(doc)`: the unit of the value the detect compares ([`output_unit`], with no metric
/// units), `None` when unknown.
fn unit_of(doc: &Monitor) -> Option<String> {
    let on = match &doc.detect {
        Detect::Anomaly(detect) => &detect.on,
        Detect::Forecast(detect) => &detect.on,
        // The cards own only these kinds.
        _ => return None,
    };
    output_unit(doc, on, &BTreeMap::new())
}

/// What a chart multiplies every value by: 100 for a value whose unit is `1`, shown in percent.
fn scale_of(unit: Option<&str>) -> f64 {
    if unit == Some("1") {
        100.0
    } else {
        1.0
    }
}

/// `bar_color_rgba(severity)`: the chart line's colour, the monitor's severity's. Without an
/// override the colour is one of a fixed table's, so every channel fits a byte.
fn line_color(severity: &str) -> Option<Rgba> {
    let (red, green, blue, alpha) = bar_color_rgba(Some(severity), None)?;
    let channel = |value: i64| u8::try_from(value).ok();
    Some([
        channel(red)?,
        channel(green)?,
        channel(blue)?,
        channel(alpha)?,
    ])
}

/// `float(value)` of a JSON value: `true` and `false` are 1 and 0, and text is read by
/// [`py::parse_float`]. `None` where Python raises: `null`, a list, an object, and text that isn't
/// a float.
fn float_of(value: &Json) -> Option<f64> {
    match value {
        Json::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Json::Int(number) => Some(*number as f64),
        Json::Float(number) => Some(*number),
        Json::Str(text) => py::parse_float(text),
        Json::Null | Json::Array(_) | Json::Object(_) => None,
    }
}

/// A value Python's `isinstance(value, (int, float))` takes, as `float(value)`: `true` and
/// `false` included, as 1 and 0.
fn number_of(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Json::Int(number) => Some(*number as f64),
        Json::Float(number) => Some(*number),
        _ => None,
    }
}

/// `int(value)` of a JSON value, past an `i64` held at its end of that sign: a band's slot is only
/// looked up as an hour of the week (0 to 167), and the projection reads a horizon as at least a
/// minute and raises past what a `timedelta` holds, so a larger magnitude reads as the same. `None`
/// where Python raises: `null`, a list, an object, a float that is not finite, and text that isn't
/// an integer.
fn int_of(value: &Json) -> Option<i64> {
    match value {
        Json::Bool(flag) => Some(i64::from(*flag)),
        Json::Int(number) => {
            Some(i64::try_from(*number).unwrap_or(if *number < 0 { i64::MIN } else { i64::MAX }))
        }
        // `as` holds a float past an i64 at its end, as above.
        Json::Float(number) => Some(py::trunc(*number)? as i64),
        Json::Str(text) => int_text(text),
        Json::Null | Json::Array(_) | Json::Object(_) => None,
    }
}

/// `int(text)`, past an `i64` held at its end as [`int_of`] says. [`py::parse_int`] reads text
/// within an `i64`; text past one is an integer when it reads as one with every digit written as
/// `0` (the same syntax and the same number of digits, within Python's limit of 4,300), and its
/// sign says which end.
fn int_text(text: &str) -> Option<i64> {
    if let Some(number) = py::parse_int(text) {
        return Some(number);
    }
    let zeros: String = text
        .chars()
        .map(|c| if py::is_decimal(c) { '0' } else { c })
        .collect();
    py::parse_int(&zeros)?;
    Some(if py::strip(text).starts_with('-') {
        i64::MIN
    } else {
        i64::MAX
    })
}

/// `series.decode(series)`: a series' points, as the host stores a series (`{"start", "step",
/// "values"}`). Empty for a series that is missing or false, or without a readable `start`, a
/// positive integer `step` (`true` is 1, as in Python) and a list of `values`; a value that isn't a
/// number (`true` and `false` included) is left out. `None` where Python raises: a series that is
/// neither an object nor false, a `start` whose instant is outside the years 1 to 9999, and a
/// point past the range of a `timedelta` or the year 9999.
fn decode(series: Option<&Json>) -> Option<Vec<(DateTime<Utc>, f64)>> {
    let Some(series) = series.filter(|series| series.truthy()) else {
        return Some(Vec::new());
    };
    series.as_object()?;
    let start = parse_time(series.get("start").unwrap_or(&Json::Null))?;
    let step = match series.get("step") {
        Some(Json::Int(step)) => Some(*step),
        Some(Json::Bool(step)) => Some(i128::from(*step)),
        _ => None,
    };
    let values = series.get("values").and_then(Json::as_array);
    let (Some(start), Some(step), Some(values)) = (start, step.filter(|step| *step > 0), values)
    else {
        return Some(Vec::new());
    };
    let mut points = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let value = match value {
            Json::Int(number) => *number as f64,
            Json::Float(number) => *number,
            _ => continue,
        };
        let seconds = i128::try_from(index)
            .ok()?
            .checked_mul(step)
            .filter(|seconds| *seconds <= MOST_TIMEDELTA_SECONDS)?;
        let at = later(start, TimeDelta::try_seconds(i64::try_from(seconds).ok()?)?)?;
        points.push((at, value));
    }
    Some(points)
}

/// The band's slots from the evidence's `bands`, as Python's `{int(b[0]): (float(b[1]),
/// float(b[2])) for b in bands or [] if isinstance(b, list) and len(b) == 3}` reads them: an item
/// that isn't a list of three is passed over, and text and an object hold no list (Python walks
/// their characters and keys). `None` for `bands` that are a number or `true`, and for a slot or an
/// edge [`int_of`] or [`float_of`] refuses, where Python raises.
fn slots(bands: Option<&Json>) -> Option<Slots> {
    let mut slots = Slots::new();
    let items = match bands {
        Some(Json::Array(items)) => items,
        Some(Json::Str(_) | Json::Object(_)) | None => return Some(slots),
        Some(bands) if !bands.truthy() => return Some(slots),
        Some(_) => return None,
    };
    for band in items {
        let Some([slot, center, spread]) = band.as_array() else {
            continue;
        };
        let slot = int_of(slot)?;
        slots.insert(slot, (float_of(center)?, float_of(spread)?));
    }
    Some(slots)
}

/// The C card's chart (`UnusualCard._draw`).
fn band_chart(
    firing: &TrendFiring<'_>,
    doc: &Monitor,
    detect: &Anomaly,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    evidence.as_object()?;
    let Some(Json::Array(window)) = evidence.get("window") else {
        return Some(None);
    };
    let [start, end] = window.as_slice() else {
        return Some(None);
    };
    let (start, end) = (parse_time(start)?, parse_time(end)?);
    let (Some(window_start), Some(window_end)) = (start, end) else {
        return Some(None);
    };
    let unit = unit_of(doc);
    let slots = slots(evidence.get("bands"))?;
    let points = decode(evidence.get("series"))?;
    let model = match evidence.get("model") {
        Some(model) if model.truthy() => py::str_of(model),
        _ => "recent".to_string(),
    };
    let chart = Band {
        points: &points,
        slots: &slots,
        sensitivity: detect.sensitivity,
        model: &model,
        window_start,
        window_end,
        fired_at: Some(firing.started_at),
        monitor_name: firing.name,
        direction: &detect.direction,
        clamp_low: never_negative(doc, &detect.on),
        scale: scale_of(unit.as_deref()),
        time_zone: zone,
        line_color: Some(line_color(firing.severity)?),
    };
    render_band(&chart, measure)
}

/// The D card's chart (`ProjectionCard._draw`).
fn projection_chart(
    firing: &TrendFiring<'_>,
    doc: &Monitor,
    detect: &Forecast,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    let leaf = leaf_facts(facts_of(firing.evaluation_details)?, "forecast")?;
    let field = |key: &str| leaf.and_then(|leaf| leaf.get(key));
    evidence.as_object()?;
    let at = parse_time(evidence.get("as_of").unwrap_or(&Json::Null))?;
    let (Some(now), Some(fitted_now), Some(slope_per_hour)) = (
        at,
        number_of(field("fitted_now")),
        number_of(field("slope_per_hour")),
    ) else {
        return Some(None);
    };
    let unit = unit_of(doc);
    let scale = scale_of(unit.as_deref());
    let limit = detect.value;
    let points = decode(evidence.get("series"))?;
    let horizon_seconds = match field("horizon_seconds") {
        Some(seconds) if seconds.truthy() => int_of(seconds)?,
        _ => 0,
    };
    let crossing_at = parse_time(field("crossing_at").unwrap_or(&Json::Null))?;
    let shown_unit = if unit.as_deref() == Some("1") {
        Some("%")
    } else {
        unit.as_deref()
    };
    let limit_text = format::with_unit(Some(limit * scale), shown_unit)?;
    let fit_start = parse_time(evidence.get("fit_start").unwrap_or(&Json::Null))?;
    let chart = Projection {
        points: &points,
        now,
        fitted_now,
        slope_per_hour,
        limit,
        limit_text: limit_text.strip_suffix(".00").unwrap_or(&limit_text),
        horizon_seconds: if horizon_seconds == 0 {
            3600
        } else {
            horizon_seconds
        },
        crossing_at,
        past: compare(Some(fitted_now), detect.op, limit),
        fired_at: Some(firing.started_at),
        fit_start,
        monitor_name: firing.name,
        scale,
        time_zone: zone,
        line_color: Some(line_color(firing.severity)?),
    };
    render_projection(&chart, measure)
}
