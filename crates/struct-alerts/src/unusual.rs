//! The words on a card for a value unusual against its own history (family C, an anomaly monitor),
//! and the [`Words`] a trend card's view takes, which the forecast card's words
//! ([`crate::projection`]) give too.
//!
//! The bold sentence is a threshold's ([`wording::condition_wording`]: what is checked and its
//! value), then how far the value is from normal: `checkout-api had 1,840 server spans in the last
//! minute, about 2.5× normal`. A count or a sum says `in the last minute`, as the anomaly checks
//! each minute's amount, unless the monitor's headline or its title words the sentence. The band and
//! the minutes outside it go to the small line: `normal now 640–940 · outside 13 of 15 min`.
//!
//! Everything comes from the firing's facts as the evaluator records them: the first anomaly leaf's
//! `value`, its band's `center` and `low` and `high` edges, and how many of the minutes it `counted`
//! fell `outside` the band ([`leaf_facts`]). Returns `None` for a failed assertion, invalid facts,
//! a ratio too big to round or missing wording from [`wording::condition_wording`].

use struct_ql::contract::{Comparator, Detect, MetricTime, Monitor, Query, Threshold};
use struct_ql::json::Json;
use struct_ql::parser::Parser;

use crate::format;
use crate::lines::Part;
use crate::py;
use crate::wording::{self, Wording, WordingInput};

/// A C or D card's words: the A card's wording with this family's sentence and limit, the small
/// line's parts between `since` and the peak, the value the card calls current, and whether the
/// card shows a peak.
#[derive(Clone, Debug, PartialEq)]
pub struct Words {
    /// The family's wording. It carries no extras: these cards leave out what the filter excludes.
    pub wording: Wording,
    /// The small line's parts between `since` and the peak; `None` is a part left out.
    pub parts: Vec<Option<Part>>,
    /// The value the card calls current, when the facts or the firing hold one.
    pub current: Option<f64>,
    /// Whether the card shows the firing's peak.
    pub peak: bool,
}

/// `_PER_MINUTE`: the reducers whose point is an amount in that minute (`in the last minute`).
const PER_MINUTE: [&str; 4] = ["count", "count_distinct", "countdistinct", "sum"];
/// `_PER_MINUTE_METRIC_TIME`: a metric's time reducers whose point is an amount in that minute.
const PER_MINUTE_METRIC_TIME: [MetricTime; 3] =
    [MetricTime::Count, MetricTime::Increase, MetricTime::Sum];
/// The reducers of a query that counts, which can't be negative ([`never_negative`]).
const COUNTING: [&str; 4] = ["count", "count_distinct", "countdistinct", "rate"];
/// A metric's time reducers that count, which can't be negative.
const COUNTING_METRIC_TIME: [MetricTime; 3] =
    [MetricTime::Count, MetricTime::Increase, MetricTime::Rate];

/// `leaf_facts(facts, kind)`: the first leaf of `kind` in a firing's facts (`facts["leaves"]`), and
/// `Some(None)` when there is none. Read as Python reads them: facts or leaves that Python reads as
/// false hold no leaf, a leaf that isn't an object is passed over, and leaves written as text or as
/// an object hold none (Python walks their characters or keys). `None` for facts that are neither
/// an object nor false, and for leaves that are a number or `true`, where Python raises.
pub fn leaf_facts<'a>(facts: Option<&'a Json>, kind: &str) -> Option<Option<&'a Json>> {
    let Some(facts) = facts.filter(|facts| facts.truthy()) else {
        return Some(None);
    };
    facts.as_object()?;
    let leaves = match facts.get("leaves") {
        Some(leaves) if leaves.truthy() => leaves,
        _ => return Some(None),
    };
    match leaves {
        Json::Array(items) => Some(items.iter().find(|leaf| {
            leaf.as_object().is_some() && leaf.get("kind").and_then(Json::as_str) == Some(kind)
        })),
        Json::Str(_) | Json::Object(_) => Some(None),
        _ => None,
    }
}

/// `_num(value)`: an integer or a finite float, as a float; `None` for anything else, `true` and
/// `false` included.
pub(crate) fn num(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Int(number) => Some(*number as f64),
        Json::Float(number) if number.is_finite() => Some(*number),
        _ => None,
    }
}

/// `_multiple(ratio)`: `2.5`, `3`, `12`: one decimal under ten, whole numbers from ten, in groups of
/// three. `None` for an infinite ratio, which Python's `round` refuses.
fn multiple(ratio: f64) -> Option<String> {
    if ratio >= 10.0 {
        return py::int_grouped(py::round_whole(ratio)?);
    }
    py::general(py::round(ratio, 1)?, 6)
}

/// `max(1, round(fraction * 100))`: a fraction in whole percent, at least 1.
fn percent(fraction: f64) -> Option<String> {
    let whole = py::round_whole(fraction * 100.0)?;
    py::int_text(if whole > 1.0 { whole } else { 1.0 })
}

/// `how_unusual(value, center, unit)`: `about 2.5× normal`, `about 30% above normal`, `about 70%
/// below normal` or `right at normal`; for a center of zero or below, which side of it the value is
/// on (`above a normal of about 0`), and for a value of zero or below against a positive center,
/// `against a normal of about 736`. `Some(None)` without a value or a center, and for a value equal
/// to a center of zero or below. As in Python, a ratio that is not a number reads `right at normal`.
/// `None` where Python raises: a ratio so large it is infinite, and a center [`format::with_unit`]
/// refuses.
pub fn how_unusual(
    value: Option<f64>,
    center: Option<f64>,
    unit: Option<&str>,
) -> Option<Option<String>> {
    let (Some(value), Some(center)) = (value, center) else {
        return Some(None);
    };
    if center <= 0.0 {
        // A ratio to a center of zero (or below) means nothing; say which side it is on.
        let side = if value > center {
            "above"
        } else if value < center {
            "below"
        } else {
            return Some(None);
        };
        let normal = format::with_unit(Some(center), unit)?;
        return Some(Some(format!("{side} a normal of about {normal}")));
    }
    let ratio = value / center;
    let words = if value <= 0.0 {
        format!(
            "against a normal of about {}",
            format::with_unit(Some(center), unit)?
        )
    } else if ratio >= 1.5 {
        format!("about {}\u{d7} normal", multiple(ratio)?)
    } else if ratio > 1.0 {
        format!("about {}% above normal", percent(ratio - 1.0)?)
    } else if ratio < 1.0 {
        format!("about {}% below normal", percent(1.0 - ratio)?)
    } else {
        "right at normal".to_string()
    };
    Some(Some(words))
}

/// The query named `on` and its reducer, when it is one value per minute: `None` for a formula and
/// for a query with `perEntity`.
fn reduced<'a>(doc: &'a Monitor, on: &str) -> Option<&'a Query> {
    doc.queries
        .iter()
        .find(|query| query.name == on)
        .filter(|query| query.per_entity.is_none())
}

/// `_reducer(query)`: the aggregation's function name, trimmed and in lower case (`count` for
/// `COUNT(*)`); `count` for none.
fn reducer(query: &Query) -> String {
    let aggregation = query.aggregation_or("count()");
    let name = aggregation.split('(').next().unwrap_or(aggregation);
    py::lower(py::strip(name))
}

/// `_per_minute(doc, on)`: whether `on` is a query whose point each minute is an amount in that
/// minute: a count, a distinct count or a sum of rows, or a metric's count, increase or sum.
pub fn per_minute(doc: &Monitor, on: &str) -> bool {
    match reduced(doc, on) {
        None => false,
        Some(query) => match &query.metric {
            Some(metric) => metric
                .time
                .is_some_and(|time| PER_MINUTE_METRIC_TIME.contains(&time)),
            None => PER_MINUTE.contains(&reducer(query).as_str()),
        },
    }
}

/// `never_negative(doc, on)`: whether `on` can't be negative by what it measures: a query that
/// counts (a count, a distinct count or a rate of rows, or a metric's count, increase or rate). Any
/// other value, a formula's included, may be.
pub fn never_negative(doc: &Monitor, on: &str) -> bool {
    match reduced(doc, on) {
        None => false,
        Some(query) => match &query.metric {
            Some(metric) => metric
                .time
                .is_some_and(|time| COUNTING_METRIC_TIME.contains(&time)),
            None => COUNTING.contains(&reducer(query).as_str()),
        },
    }
}

/// `band_range(low, high, unit, clamp_low=...)`: the band's edges, `640–940`; with `clamp_low` (a
/// value that can't be negative) a low edge below 0 reads 0. `Some(None)` without both edges.
/// `None` for an edge [`format::with_unit`] refuses, where Python raises.
pub fn band_range(
    low: Option<f64>,
    high: Option<f64>,
    unit: Option<&str>,
    clamp_low: bool,
) -> Option<Option<String>> {
    let (Some(low), Some(high)) = (low, high) else {
        return Some(None);
    };
    let low = if clamp_low && low < 0.0 { 0.0 } else { low };
    let low = format::with_unit(Some(low), unit)?;
    let high = format::with_unit(Some(high), unit)?;
    Some(Some(format!("{low}\u{2013}{high}")))
}

/// `{**(facts or {}), "current": value}`: the facts, an object or none, with `current` set to the
/// value the card names, in its place or last.
pub(crate) fn with_current(facts: Option<&Json>, value: Option<f64>) -> Json {
    let current = value.map_or(Json::Null, Json::Float);
    let mut items = facts
        .and_then(Json::as_object)
        .map(<[(String, Json)]>::to_vec)
        .unwrap_or_default();
    match items.iter_mut().find(|(key, _)| key == "current") {
        Some((_, slot)) => *slot = current,
        None => items.push(("current".to_string(), current)),
    }
    Json::Object(items)
}

/// Whether the monitor's own headline is set and not empty: then it words the sentence, if its
/// slots fill, and the sentence says no `in the last minute`.
fn has_headline(input: &WordingInput<'_>) -> bool {
    input
        .presentation
        .and_then(|presentation| presentation.headline.as_deref())
        .is_some_and(|headline| !headline.is_empty())
}

/// `anomaly_words(doc, ...)`: the words for a monitor whose detect is one anomaly (family C).
///
/// The value is the anomaly leaf's, else the facts' `current`, else `input.fallback_value` (the
/// firing's own). The sentence is [`wording::condition_wording`]'s for a threshold above the band's
/// high edge (0 without one), with the facts' `current` set to that value, then `in the last
/// minute` for a per-minute amount ([`per_minute`]) unless the presentation has a headline or the
/// sentence starts with the monitor's title, then `, ` and [`how_unusual`]. The band (low edge from
/// 0 for a value that can't be negative) is the limit, `normal now 640–940`, and the minutes outside
/// it the parts, `outside 13 of 15 min` (`above it 13 of 15 min` for a monitor of one side), when
/// the leaf's `outside` and `counted` are integers and `counted` is not 0. As in Python, `true` and
/// `false` count as integers there and are written `True` and `False`; the presentation's
/// `headline` keeps `in the last minute` off even when its slots don't fill and the rules word the
/// sentence, while a leaf's own headline (`headlines`), which words it, doesn't.
///
/// `None` for another detect (Python's `assert`), for facts or leaves Python can't read
/// ([`leaf_facts`]), where [`how_unusual`] or [`band_range`] raise, and where the wording gives none.
pub fn anomaly_words(
    doc: &Monitor,
    input: &WordingInput<'_>,
    parser: &dyn Parser,
) -> Option<Words> {
    let Detect::Anomaly(detect) = &doc.detect else {
        return None;
    };
    let leaf = leaf_facts(input.facts, "anomaly")?;
    let field = |key: &str| leaf.and_then(|leaf| leaf.get(key));
    let facts = input.facts.filter(|facts| facts.truthy());
    let value = num(field("value"))
        .or_else(|| num(facts.and_then(|facts| facts.get("current"))))
        .or(input.fallback_value);
    let (center, low, high) = (num(field("center")), num(field("low")), num(field("high")));
    // The rules for a plain threshold name what is checked; the band replaces the limit.
    let mut threshold = doc.clone();
    threshold.detect = Detect::Threshold(Threshold {
        on: detect.on.clone(),
        op: Comparator::Gt,
        value: high.unwrap_or(0.0),
        min_share_of_groups: None,
    });
    let facts = with_current(facts, value);
    let base = wording::condition_wording(
        &threshold,
        &WordingInput {
            facts: Some(&facts),
            fallback_value: value,
            ..*input
        },
        parser,
    )?;
    let mut sentence = base.sentence;
    if per_minute(doc, &detect.on) && !has_headline(input) && !base.uses_monitor_title {
        sentence.push_str(" in the last minute");
    }
    if let Some(unusual) = how_unusual(value, center, base.unit.as_deref())? {
        sentence.push_str(", ");
        sentence.push_str(&unusual);
    }
    let band = band_range(
        low,
        high,
        base.unit.as_deref(),
        never_negative(doc, &detect.on),
    )?;
    // The minutes outside count both sides for direction "both", so only a one-sided monitor names
    // its side.
    let side = if detect.direction == "both" {
        "outside".to_string()
    } else {
        format!("{} it", detect.direction)
    };
    let minutes = match (field("outside"), field("counted")) {
        (
            Some(outside @ (Json::Int(_) | Json::Bool(_))),
            Some(counted @ (Json::Int(_) | Json::Bool(_))),
        ) if counted.truthy() => Some(format!(
            "{side} {} of {} min",
            py::str_of(outside),
            py::str_of(counted)
        )),
        _ => None,
    };
    let normal = band.map(|band| format!("normal now {band}"));
    let parts = vec![
        Some(Part::new(normal.clone().unwrap_or_default(), 1)),
        Some(Part::new(minutes.clone().unwrap_or_default(), 2)),
    ];
    let wording = Wording {
        sentence,
        unit: base.unit,
        limit_text: normal,
        window_text: None,
        parts_text: minutes,
        detail_text: base.detail_text,
        custom_detail: base.custom_detail,
        extras: Vec::new(),
        uses_monitor_title: base.uses_monitor_title,
    };
    Some(Words {
        wording,
        parts,
        current: value,
        peak: true,
    })
}
