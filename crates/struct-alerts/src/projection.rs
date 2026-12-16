//! The words on a card for a value forecast to cross its limit (family D, a forecast monitor).
//!
//! The bold sentence says where the value is and how fast it moves: `used is 78% and rising about
//! 6% an hour`, `balance is $340.00 and falling about $60 an hour`. Where it is is the fitted
//! line's value at the check (`fitted_now`), where the projection starts; a forecast's own value is
//! the projection, which the card never calls current. A line that hardly moves reads `and holding
//! steady` ([`steady`]). The small line holds the limit, when the line reaches it and the window it
//! is fitted across: `limit 90% · reaches it around 5:04 PM · trend over the last 15 min`, a
//! crossing more than 20 hours off with its date ([`crossing_part`]). A value already past the
//! limit reads like a threshold card: `used is 92% and still rising about 6% an hour`, with
//! `limit 90% · already past it`. The card shows no peak: the facts' peak is the worst projection,
//! not a value the series reached.
//!
//! Everything comes from the firing's facts as the evaluator records them: the first forecast leaf's
//! `fitted_now`, `slope_per_hour`, `horizon_seconds` and `crossing_at`. Returns `None` on a
//! calculation error or when [`wording::condition_wording`] gives no wording.

use chrono::{DateTime, TimeDelta, Utc};
use struct_ql::compile::formulas::compare;
use struct_ql::contract::{Comparator, Detect, Monitor, Threshold};
use struct_ql::forecast::fit_window;
use struct_ql::json::Json;
use struct_ql::parser::Parser;

use crate::format;
use crate::lines::Part;
use crate::py;
use crate::unusual::{leaf_facts, num, with_current, Words};
use crate::wording::{self, Wording, WordingInput};

/// `DATED_AFTER`: a crossing further off than this carries its date.
pub const DATED_AFTER: TimeDelta = TimeDelta::hours(20);

/// `STEADY_SHARE`: a slope that moves the value less than this share of its size over the horizon
/// reads `holding steady`.
pub const STEADY_SHARE: f64 = 0.02;

/// `_parse(value)`: `datetime.fromisoformat` of non-empty text, every `Z` read as `+00:00` first,
/// with its offset kept (a naive time is UTC); `None` for anything else. Its instant is taken only
/// where it is used, so a crossing outside the years 1 to 9999 raises only there, as in Python.
fn parse_time(value: Option<&Json>) -> Option<py::PyDateTime> {
    let Some(Json::Str(text)) = value else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    py::fromisoformat(&text.replace('Z', "+00:00"))
}

/// `crossing_part(at, now)`: `reaches it around 3:55 PM`, or, when `at` is more than
/// [`DATED_AFTER`] after `now`, `reaches it Nov 8, 3:55 PM`: each a Slack date token, so every
/// reader sees their own zone, UTC in the fallback. Rank 1, with what a reader sees. `None` for an
/// `at` outside the years 1 to 9999, where Python raises.
pub fn crossing_part(at: DateTime<Utc>, now: DateTime<Utc>) -> Option<Part> {
    let at = py::PyDateTime::from_utc(at).utc()?;
    if at.signed_duration_since(now) <= DATED_AFTER {
        return Some(Part::shown_as(
            format!("reaches it around {}", format::clock(at)),
            1,
            format!("reaches it around {}", format::clock_text(at)),
        ));
    }
    let wall = at.naive_utc();
    let token = format!(
        "<!date^{}^{{date_short}}, {{time}}|{}>",
        format::unix_seconds(at),
        py::strftime(wall, "%b %-d, %-I:%M %p UTC")?
    );
    Some(Part::shown_as(
        format!("reaches it {token}"),
        1,
        format!("reaches it {}", py::strftime(wall, "%b %-d, %-I:%M %p")?),
    ))
}

/// `rate_text(slope_per_hour, unit)`: how fast the line moves, its size to two significant figures
/// in the value's unit: `6% an hour`, `12,000 an hour`; in dollars whole from $10 and to the cent
/// below (`$62 an hour`, `$6.20 an hour`). As in Python, a size that is infinite or not a number
/// reads `no value an hour`, and in dollars `$inf an hour` or `$nan an hour`; a size that rounds
/// past the largest float is infinite. `None` where [`format::with_unit`] raises.
pub fn rate_text(slope_per_hour: f64, unit: Option<&str>) -> Option<String> {
    let size = py::parse_float(&py::general(slope_per_hour.abs(), 2)?)?;
    if unit == Some("USD") {
        let places = if size >= 10.0 { 0 } else { 2 };
        return Some(format!("${} an hour", py::fixed_grouped(size, places)?));
    }
    Some(format!("{} an hour", format::with_unit(Some(size), unit)?))
}

/// `steady(slope_per_hour, horizon_seconds, scale)`: whether the line moves the value less than
/// [`STEADY_SHARE`] of `scale` over the horizon, which counts as an hour when shorter.
pub fn steady(slope_per_hour: f64, horizon_seconds: i128, scale: f64) -> bool {
    slope_per_hour.abs() * (horizon_seconds.max(3600) as f64) / 3600.0 < STEADY_SHARE * scale.abs()
}

/// `max(a, b)` as Python picks: `b` only when it is greater.
fn larger(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// `forecast_words(doc, ..., now=now)`: the words for a monitor whose detect is one forecast
/// (family D), at `now`, the moment a crossing is told from.
///
/// The value the sentence names is the leaf's `fitted_now`: the sentence is
/// [`wording::condition_wording`]'s for a threshold at the forecast's own comparison and limit, with
/// the facts' `current` set to that value, then `and holding steady` when the line moves it less
/// than 2% of the larger of it and the limit over the leaf's horizon (an integer, `true` and
/// `false` included as in Python; an hour otherwise), else `and rising` or `and falling` with
/// [`rate_text`], `still` when it is past the limit and moving further. The small line's parts are
/// the limit, rank 1; `already past it` when the value is past the limit, else when the line
/// reaches it ([`crossing_part`]); and the window the line is fitted across, rank 3 (the monitor's
/// window, else its longest query window, else `input.window_seconds`). `input.fallback_value` is
/// not read: the fitted value is the only one the card names.
///
/// `None` for another detect (Python's `assert`), for facts or leaves Python can't read
/// ([`crate::unusual::leaf_facts`]), for a crossing it tells that falls outside the years 1 to
/// 9999, where [`rate_text`] raises, and where the wording gives none.
pub fn forecast_words(
    doc: &Monitor,
    input: &WordingInput<'_>,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Option<Words> {
    let Detect::Forecast(detect) = &doc.detect else {
        return None;
    };
    let leaf = leaf_facts(input.facts, "forecast")?;
    let field = |key: &str| leaf.and_then(|leaf| leaf.get(key));
    let at_now = num(field("fitted_now"));
    let slope = num(field("slope_per_hour"));
    let crossing = parse_time(field("crossing_at"));
    let (op, limit) = (detect.op, detect.value);
    let mut threshold = doc.clone();
    threshold.detect = Detect::Threshold(Threshold {
        on: detect.on.clone(),
        op,
        value: limit,
        min_share_of_groups: None,
    });
    let facts = with_current(input.facts.filter(|facts| facts.truthy()), at_now);
    let base = wording::condition_wording(
        &threshold,
        &WordingInput {
            facts: Some(&facts),
            fallback_value: at_now,
            ..*input
        },
        parser,
    )?;
    let past = compare(at_now, op, limit);
    let horizon = match field("horizon_seconds") {
        Some(Json::Int(seconds)) => *seconds,
        Some(Json::Bool(seconds)) => i128::from(*seconds),
        _ => 3600,
    };
    let mut sentence = base.sentence;
    match (slope, at_now) {
        (Some(slope), Some(at_now))
            if steady(slope, horizon, larger(at_now.abs(), limit.abs())) =>
        {
            sentence.push_str(" and holding steady");
        }
        (Some(slope), _) if slope != 0.0 => {
            let moving = if slope > 0.0 { "rising" } else { "falling" };
            // Moving further past (or toward) the limit.
            let toward = (slope > 0.0) == matches!(op, Comparator::Gt | Comparator::Ge);
            let still = if past && toward { "still " } else { "" };
            let rate = rate_text(slope, base.unit.as_deref())?;
            sentence.push_str(&format!(" and {still}{moving} about {rate}"));
        }
        _ => {}
    }
    let reaches = if past {
        Some(Part::new("already past it", 1))
    } else {
        match crossing {
            Some(crossing) => Some(crossing_part(crossing.utc()?, now)?),
            None => None,
        }
    };
    let fitted_over = fit_window(doc).unwrap_or(input.window_seconds);
    let trend = format!("trend over the {}", format::window(fitted_over));
    let parts = vec![
        Some(Part::new(base.limit_text.clone().unwrap_or_default(), 1)),
        reaches,
        Some(Part::new(trend.clone(), 3)),
    ];
    let wording = Wording {
        sentence,
        unit: base.unit,
        limit_text: base.limit_text,
        window_text: Some(trend),
        parts_text: None,
        detail_text: base.detail_text,
        custom_detail: base.custom_detail,
        extras: Vec::new(),
        uses_monitor_title: base.uses_monitor_title,
    };
    Some(Words {
        wording,
        parts,
        current: at_now,
        peak: false,
    })
}
