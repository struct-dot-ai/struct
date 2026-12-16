//! The card of a monitor made of several conditions (family G, "several signals"): `all`, `any`
//! and an SLO's burn rates.
//!
//! - **Sentence.** An SLO's burn (`all` of thresholds on burn-rate formulas sharing one limit,
//!   [`is_slo_burn`]): `api is burning its error budget 22× faster than it can sustain`. Another
//!   `all`: its legs' sentences joined with `and`; an `any`: the legs that are met, else the first.
//! - **Small line.** The rule (`fires when both windows are over 14.4×`), an `any`'s count of
//!   conditions met, an SLO's objective (`99.9% objective`) and, but for an SLO, the window.
//! - **Checklist under the chart.** One line per leg, `✓` met or `✗` not, each with its own value
//!   against its own limit ([`checklist`]).
//! - **Chart.** The legs on one chart when they are all thresholds in one unit, else one small chart
//!   per leg, each with its own limit ([`legs_chart`]).
//!
//! Each threshold leg reads as its own monitor would: [`wording::condition_wording`] applied to that
//! leg alone. An anomaly, forecast or outlier leg has words of its own ([`legs_of`]).
//!
//! What stays with the host is the reading: the legs' past values (the cards' reader's leaf series,
//! ending at the latest check), which [`legs_evidence`] writes as the card stores them, and drawing
//! and stacking the charts. A function here returns `None` where Python raises, and where this
//! crate can't tell what Python answers (a text Struct QL's parser gives no answer for).

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::str::Chars;

use chrono::{DateTime, Utc};
use struct_ql::contract::{Comparator, CompoundKind, Detect, Duration, Leaf, Monitor};
use struct_ql::json::{object, Json};
use struct_ql::parser::Parser;

use crate::chart_layout::{ChartSpec, Measure, Rgba};
use crate::chart_lines::{self, Line, Lines};
use crate::lines::Part;
use crate::render::{self, CardView};
use crate::seams::{self, MetricDisplay, Presentation};
use crate::shared::{self, MonitorSource};
use crate::wording::{self, Slots, Wording, WordingInput};
use crate::{format, mrkdwn, py, units};

/// Where the checklist's text is cut, in characters (Slack's limit on a section's text, less a
/// margin).
const CHECKLIST_LIMIT: i64 = 2900;
/// The multiplication sign a burn rate is written with (`22×`).
const TIMES_SIGN: &str = "\u{d7}";

/// One condition of the compound, as the card words it (Python's `Leg`).
#[derive(Clone, Debug, PartialEq)]
pub struct Leg {
    /// Its place among the conditions, from 0. The checklist names an SLO leg without a window
    /// `leg <index + 1>`.
    pub index: i64,
    /// The condition; `None` for a leg made only to be listed, as Python's checklist allows.
    pub leaf: Option<Leaf>,
    /// Its sentence, as escaped mrkdwn.
    pub sentence: String,
    /// Its value at this check, from the firing's facts.
    pub value: Option<f64>,
    /// The unit its value is written in, in the condition language's spelling.
    pub unit: Option<String>,
    /// Its limit as the small line writes it (`limit 5 s`), or an anomaly's usual range.
    pub limit_text: Option<String>,
    /// Whether it is met at this check.
    pub met: bool,
    /// The window of the queries it reads, when they share one (`last 5 min`).
    pub window_text: Option<String>,
    /// A share's parts (`72 of 1,240 spans`), or an SLO leg's counts (`41 bad of 1,860`).
    pub parts_text: Option<String>,
    /// Whether its sentence starts with the monitor's title (the catch-all sentence).
    pub uses_title: bool,
    /// Its sentence without the title (`F1 is 1.2 d`), for a card that names the title once; empty
    /// for a leg made only to be listed.
    pub plain_sentence: String,
}

/// What [`legs_of`] and [`legs_wording`] are told besides the monitor's document.
#[derive(Clone, Copy, Debug)]
pub struct LegsInput<'a> {
    /// The firing's facts (`evaluation_details.facts`): each leg's `leaves[i]` (its `value`,
    /// `fires`, an anomaly's `low` and `high`, a forecast's `crossing_at`) and the `operands` by
    /// name. Read as Python reads a mapping: no facts, or facts that are empty, `0`, `false` or
    /// empty text, are an empty mapping; other facts that aren't an object make the words `None`,
    /// as Python raises. A number is an integer or a float, and `true` and `false` count as 1 and 0.
    pub facts: Option<&'a Json>,
    /// The monitor's evaluation window, in seconds: the small line's window.
    pub window_seconds: i64,
    /// The firing's group: its keys and values, each key once, in the group's order.
    pub group: &'a [(String, Json)],
    /// What the metric catalog says of the metrics the legs read.
    pub metric_display: &'a MetricDisplay,
    /// What the card already says above the sentence: the monitor's name, or empty text.
    pub heading: &'a str,
    /// Nouns for group keys of the host's own, as [`crate::groups::group_noun`] takes them.
    pub extra_nouns: &'a BTreeMap<String, String>,
}

/// What the card reads of the monitor and the firing it is drawn for: the fields of Python's
/// dispatch context the words use.
#[derive(Clone, Copy, Debug)]
pub struct LegsFiring<'a> {
    /// How the monitor is stored: its condition document is read from it.
    pub source: &'a MonitorSource,
    /// The monitor's name, raw.
    pub name: &'a str,
    /// The monitor's severity, which colours the chart's worst line.
    pub severity: &'a str,
    /// The monitor's evaluation window in seconds; 0 reads 300, as Python's `or 300` reads it.
    pub evaluation_window_seconds: i64,
    /// The firing's `evaluation_details`, as the column holds them: its `facts` are read.
    pub evaluation_details: &'a Json,
    /// The firing's group: its keys and values, in the order stored.
    pub group: &'a [(String, Json)],
    /// When the firing started: the chart's marker.
    pub started_at: DateTime<Utc>,
}

/// The chart of a several-signals card: what Python draws, as specs.
#[derive(Clone, Debug, PartialEq)]
pub enum LegsChart {
    /// The legs on one chart, against their shared limit.
    One(ChartSpec),
    /// One chart per leg, each against its own limit, for the host to stack top to bottom: the legs
    /// whose chart draws, in order (Python's `stack_pngs` leaves out the others).
    Stacked(Vec<ChartSpec>),
}

/// `legs_rank`: how bad the moment is, for the sentence the card keeps: the most any leg is past
/// its limit, as a multiple of it in the direction that breaches (an SLO's highest burn rate). A leg
/// counts when it has a value and a threshold's or forecast's limit that isn't 0: over a `>` or
/// `>=` limit by `value / limit`, under a `<` or `<=` one by `limit / value` when the value is above
/// 0. The highest as Python's `max` finds it (a NaN first stays); `None` when no leg counts.
pub fn legs_rank(legs: &[Leg]) -> Option<f64> {
    let mut ratios = Vec::new();
    for leg in legs {
        let (Some(value), Some((op, limit))) =
            (leg.value, leg.leaf.as_ref().and_then(op_and_limit))
        else {
            continue;
        };
        if limit == 0.0 {
            continue;
        }
        match op {
            Comparator::Gt | Comparator::Ge => ratios.push(value / limit),
            Comparator::Lt | Comparator::Le if value > 0.0 => ratios.push(limit / value),
            _ => {}
        }
    }
    py::max(&ratios)
}

/// `legs_doc`: the monitor's condition document when it is a several-signals monitor (`all` or
/// `any`, evaluated in aggregate); `Some(None)` for any other monitor and for a source that doesn't
/// decode. `None` where this crate can't tell whether it decodes.
pub fn legs_doc(source: &MonitorSource, parser: &dyn Parser) -> Option<Option<Monitor>> {
    let doc = shared::condition_of(source, parser)?;
    Some(doc.filter(|doc| doc.mode == "aggregate" && matches!(doc.detect, Detect::Compound(_))))
}

/// `is_slo_burn`: an `all` of thresholds, each on a formula whose name or expression says `burn`
/// (in any case, as `str.lower` reads it), all with one comparison and one limit (`0` and `-0` are
/// one limit). A formula's name read twice is its last formula, as Python's dict keeps it.
pub fn is_slo_burn(doc: &Monitor) -> bool {
    let Detect::Compound(compound) = &doc.detect else {
        return false;
    };
    if compound.kind != CompoundKind::All {
        return false;
    }
    let mut thresholds = Vec::with_capacity(compound.conditions.len());
    for leaf in &compound.conditions {
        let Leaf::Threshold(threshold) = leaf else {
            return false;
        };
        thresholds.push(threshold);
    }
    let burns = thresholds.iter().all(|threshold| {
        doc.formulas
            .iter()
            .rev()
            .find(|formula| formula.name == threshold.on)
            .is_some_and(|formula| {
                py::lower(&format!("{} {}", threshold.on, formula.expression)).contains("burn")
            })
    });
    if !burns {
        return false;
    }
    let mut limits: Vec<(Comparator, f64)> = Vec::new();
    for threshold in &thresholds {
        if !limits
            .iter()
            .any(|(op, value)| *op == threshold.op && *value == threshold.value)
        {
            limits.push((threshold.op, threshold.value));
        }
    }
    limits.len() == 1
}

/// `legs_of`: each condition of the compound as a [`Leg`], in order. A leg's facts are the facts'
/// `leaves[i]` when it is an object; its value their `value` when it is a number, and it is met
/// when their `fires` is true as Python reads it.
///
/// - A threshold leg reads as its own monitor would ([`wording::condition_wording`] on the document
///   with that leg as its detect, the leg's value as `current` and the facts' `operands`). An SLO
///   leg's parts are the bad and total counts its burn formula divides (`41 bad of 1,860`).
/// - Another leg names its metric (the catalog's display name, else the metric's name, its unit
///   when the leg's own is unknown) or its query or formula: an anomaly's value against its usual
///   range (`usual 0.1–0.3`, from the facts' `low` and `high`), a forecast's line and when it
///   crosses it (the facts' `crossing_at`), an outlier's value in the catch-all sentence.
///
/// `None` for a detect that is not `all` or `any`, and where Python raises or the parser gives no
/// answer.
pub fn legs_of(doc: &Monitor, input: &LegsInput<'_>, parser: &dyn Parser) -> Option<Vec<Leg>> {
    let Detect::Compound(compound) = &doc.detect else {
        return None;
    };
    let slo = is_slo_burn(doc);
    let no_metric_units = BTreeMap::new();
    let mut legs = Vec::with_capacity(compound.conditions.len());
    for (place, leaf) in compound.conditions.iter().enumerate() {
        let facts = leaf_facts(input.facts, place)?;
        let value = field(facts, "value").and_then(number);
        let met = field(facts, "fires").is_some_and(Json::truthy);
        let on = leaf.on();
        let mut unit = units::output_unit(doc, on, &no_metric_units);
        let window_text = query_window(doc, on);
        let index = i64::try_from(place).ok()?;
        if let Leaf::Threshold(threshold) = leaf {
            let mut alone = doc.clone();
            alone.detect = Detect::Threshold(threshold.clone());
            let facts = object(vec![
                ("current", value.map_or(Json::Null, Json::Float)),
                ("operands", operands(input.facts)?),
            ]);
            let words = wording::condition_wording(
                &alone,
                &WordingInput {
                    facts: Some(&facts),
                    fallback_value: value,
                    window_seconds: input.window_seconds,
                    unit: unit.as_deref(),
                    group: input.group,
                    presentation: None,
                    metric_display: input.metric_display,
                    heading: input.heading,
                    extra_nouns: input.extra_nouns,
                },
                parser,
            )?;
            let parts_text = if slo {
                ratio_parts(doc, on, input.facts)?
            } else {
                words.parts_text.clone()
            };
            let plain_sentence = if words.uses_monitor_title {
                let shown = format::with_unit(value, words.unit.as_deref())?;
                format!("{} is {shown}", mrkdwn::escape(on))
            } else {
                words.sentence.clone()
            };
            legs.push(Leg {
                index,
                leaf: Some(leaf.clone()),
                sentence: words.sentence,
                value,
                unit: words.unit,
                limit_text: words.limit_text,
                met,
                window_text,
                parts_text,
                uses_title: words.uses_monitor_title,
                plain_sentence,
            });
            continue;
        }
        let metric = doc
            .queries
            .iter()
            .find(|query| query.name == on)
            .and_then(|query| query.metric.as_ref());
        let name = match metric {
            Some(metric) => {
                let label = input.metric_display.label(&metric.metric);
                if unit.as_deref().is_none_or(str::is_empty) {
                    if let Some(label_unit) = label
                        .and_then(|label| label.unit.as_deref())
                        .filter(|label_unit| !label_unit.is_empty())
                    {
                        unit = Some(label_unit.to_string());
                    }
                }
                let shown_name = label
                    .and_then(|label| label.display_name.as_deref())
                    .filter(|display_name| !display_name.is_empty())
                    .unwrap_or(&metric.metric);
                mrkdwn::escape(shown_name)
            }
            None => mrkdwn::escape(on),
        };
        let shown = format::with_unit(value, unit.as_deref())?;
        let mut leg = Leg {
            index,
            leaf: Some(leaf.clone()),
            sentence: String::new(),
            value,
            unit: None,
            limit_text: None,
            met,
            window_text,
            parts_text: None,
            uses_title: false,
            plain_sentence: String::new(),
        };
        match leaf {
            Leaf::Anomaly(_) => {
                let band = (
                    field(facts, "low").and_then(number),
                    field(facts, "high").and_then(number),
                );
                let usual = match band {
                    (Some(low), Some(high)) => format!(
                        "usual {}\u{2013}{}",
                        format::with_unit(Some(low), unit.as_deref())?,
                        format::with_unit(Some(high), unit.as_deref())?
                    ),
                    _ => "its usual range".to_string(),
                };
                leg.sentence = if met {
                    format!("{name} is {shown}, outside {usual}")
                } else {
                    format!("{name} is {shown}")
                };
                leg.plain_sentence = leg.sentence.clone();
                leg.limit_text = Some(usual);
            }
            Leaf::Forecast(forecast) => {
                let crossing =
                    shared::parse_time(field(facts, "crossing_at").unwrap_or(&Json::Null))?;
                let when =
                    crossing.map_or(String::new(), |at| format!(" by {}", format::clock(at)));
                let heading_for = format::with_unit(Some(forecast.value), unit.as_deref())?;
                leg.sentence = format!("{name} is heading for {heading_for}{when}");
                leg.plain_sentence = leg.sentence.clone();
                leg.limit_text = wording::limit_text(
                    Some(forecast.op.as_str()),
                    Some(forecast.value),
                    unit.as_deref(),
                )?;
            }
            _ => {
                let (sentence, uses_title) = wording::fallback_sentence(input.heading, on, &shown);
                leg.sentence = sentence;
                leg.uses_title = uses_title;
                leg.plain_sentence = format!("{} is {shown}", mrkdwn::escape(on));
            }
        }
        leg.unit = unit;
        legs.push(leg);
    }
    Some(legs)
}

/// `checklist`: the block under the chart, one line per leg, `✓` met or `✗` not.
///
/// - An SLO leg: its window (else `leg <index + 1>`), its burn rate (`22.1×`, or `no value`) and
///   its counts in brackets: `✓ last 5 min: 22.1× (41 bad of 1,860)`.
/// - Another leg: its sentence (its plain sentence when more than one leg names the monitor's
///   title and it is one of them), its limit, and `no value` when it is not met and has none.
///
/// A Slack section of mrkdwn, its text cut at 2,900 characters. `None` where a rate's text
/// overflows, as Python raises.
pub fn checklist(legs: &[Leg], slo: bool) -> Option<Json> {
    let several_titles = legs.iter().filter(|leg| leg.uses_title).count() > 1;
    let mut lines = Vec::with_capacity(legs.len());
    for leg in legs {
        let mark = if leg.met { "\u{2713}" } else { "\u{2717}" };
        let text = if slo {
            let label = match leg
                .window_text
                .as_deref()
                .filter(|window| !window.is_empty())
            {
                Some(window) => window.to_string(),
                // Widened from `i64`, one more never saturates: Python's int writes the same.
                None => format!("leg {}", i128::from(leg.index).saturating_add(1)),
            };
            let rate = match leg.value {
                Some(value) => format!("{}{TIMES_SIGN}", format::number(value)?),
                None => "no value".to_string(),
            };
            let mut text = format!("{mark} {label}: {rate}");
            if let Some(parts) = leg.parts_text.as_deref().filter(|parts| !parts.is_empty()) {
                text.push_str(&format!(" ({parts})"));
            }
            text
        } else {
            let shown = if several_titles && leg.uses_title && !leg.plain_sentence.is_empty() {
                &leg.plain_sentence
            } else {
                &leg.sentence
            };
            let mut text = format!("{mark} {shown}");
            if let Some(limit) = leg.limit_text.as_deref().filter(|limit| !limit.is_empty()) {
                text.push_str(&format!(" \u{b7} {limit}"));
            }
            if !leg.met && leg.value.is_none() {
                text.push_str(" \u{b7} no value");
            }
            text
        };
        lines.push(text);
    }
    let text = py::slice(&lines.join("\n"), None, Some(CHECKLIST_LIMIT));
    Some(object(vec![
        ("type", Json::Str("section".to_string())),
        (
            "text",
            object(vec![
                ("type", Json::Str("mrkdwn".to_string())),
                ("text", Json::Str(text)),
            ]),
        ),
    ]))
}

/// `legs_wording`: the card's wording and its legs ([`legs_of`]).
///
/// - The sentence: an SLO's burn, at its highest rate (a whole number from 10, every digit, as
///   Python's `round` gives an `int`; three significant figures below), naming the presentation's
///   subject or the first service a query's filter names. Otherwise the sentences of the legs shown
///   (every leg of an `all`; the met legs of an `any`, else its first) joined with `and`; when more
///   than one of them names the monitor's title and the heading has text, the title once, then each
///   such leg's plain sentence.
/// - The presentation's headline replaces it when every slot fills: one headline per leg shown
///   keyed by its `on` when the block names any of them (the monitor's headline for the others, if
///   it has one, else none is used), else the monitor's headline filled from the first leg.
/// - The small line: the rule, an SLO's objective (the budget its formulas divide by last, as
///   `99.9% objective`), the presentation's detail filled from the first leg, an `any`'s count of
///   conditions met and, but for an SLO, the window.
///
/// `None` for a detect that is not `all` or `any`, and where Python raises or the parser gives no
/// answer.
pub fn legs_wording(
    doc: &Monitor,
    input: &LegsInput<'_>,
    presentation: Option<&Presentation>,
    parser: &dyn Parser,
) -> Option<(Wording, Vec<Leg>)> {
    let Detect::Compound(compound) = &doc.detect else {
        return None;
    };
    let legs = legs_of(doc, input, parser)?;
    let slo = is_slo_burn(doc);
    let met: Vec<&Leg> = legs.iter().filter(|leg| leg.met).collect();
    let (mut sentence, mut uses_title) = if slo {
        let values: Vec<f64> = legs.iter().filter_map(|leg| leg.value).collect();
        let top = if values.is_empty() {
            None
        } else {
            py::max(&values)
        };
        let subject = match presentation
            .and_then(|presentation| presentation.subject.as_deref())
            .filter(|subject| !subject.is_empty())
        {
            Some(subject) => Some(subject.to_string()),
            None => first_service(doc, parser)?,
        };
        let rate = match top {
            None => String::new(),
            Some(top) if top >= 10.0 => format!("{}{TIMES_SIGN}", whole_number(top)?),
            Some(top) => format!("{}{TIMES_SIGN}", format::number(top)?),
        };
        let sentence = match subject.filter(|subject| !subject.is_empty()) {
            Some(subject) => format!(
                "{} is burning its error budget {rate} faster than it can sustain",
                mrkdwn::escape(&subject)
            ),
            None => format!("The error budget is burning {rate} faster than it can sustain"),
        };
        (sentence, false)
    } else {
        let shown = shown_legs(compound.kind, &legs, &met);
        let titled = shown.iter().filter(|leg| leg.uses_title).count();
        let heading = py::strip(input.heading);
        if titled > 1 && !heading.is_empty() {
            let body: Vec<&str> = shown
                .iter()
                .map(|leg| {
                    if leg.uses_title && !leg.plain_sentence.is_empty() {
                        leg.plain_sentence.as_str()
                    } else {
                        leg.sentence.as_str()
                    }
                })
                .collect();
            let sentence = format!(
                "{} \u{2014} {}",
                mrkdwn::escape(heading),
                body.join(" and ")
            );
            (sentence, true)
        } else {
            let body: Vec<&str> = shown.iter().map(|leg| leg.sentence.as_str()).collect();
            (body.join(" and "), titled == 1)
        }
    };
    if let (Some(presentation), Some(first)) = (presentation, legs.first()) {
        let shown = shown_legs(compound.kind, &legs, &met);
        let headline_of = |on: &str| {
            presentation
                .headlines
                .iter()
                .find(|(key, _)| key == on)
                .map(|(_, headline)| headline.as_str())
        };
        let headline = presentation
            .headline
            .as_deref()
            .filter(|headline| !headline.is_empty());
        let mut filled: Vec<Option<String>> = Vec::new();
        if shown.iter().any(|leg| headline_of(leaf_on(leg)).is_some()) {
            if shown.iter().all(|leg| headline_of(leaf_on(leg)).is_some()) {
                for leg in &shown {
                    let text = headline_of(leaf_on(leg)).unwrap_or_default();
                    filled.push(fill(doc, text, leg, input)?);
                }
            } else if let Some(headline) = headline {
                for leg in &shown {
                    let own = headline_of(leaf_on(leg)).filter(|own| !own.is_empty());
                    filled.push(fill(doc, own.unwrap_or(headline), leg, input)?);
                }
            }
        } else if let Some(headline) = headline {
            filled.push(fill(doc, headline, first, input)?);
        }
        let every = filled
            .iter()
            .all(|text| text.as_deref().is_some_and(|text| !text.is_empty()));
        if !filled.is_empty() && every {
            sentence = filled
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" and ");
            uses_title = false;
        }
    }
    let mut shared_limit = match legs.first() {
        Some(first) if legs.iter().all(|leg| leg.limit_text == first.limit_text) => {
            first.limit_text.clone()
        }
        _ => None,
    };
    if slo {
        if let Some(limit) = shared_limit.as_deref().filter(|limit| !limit.is_empty()) {
            let word = limit.split_once(' ').map_or(limit, |(word, _)| word);
            let value = compound.conditions.first().and_then(op_and_limit)?.1;
            shared_limit = Some(format!("{word} {}", format::number(value)?));
        }
    }
    let detail_text = if slo { objective(doc)? } else { None };
    let mut custom_detail = None;
    let detail = presentation
        .and_then(|presentation| presentation.detail.as_deref())
        .filter(|detail| !detail.is_empty());
    if let (Some(detail), Some(first)) = (detail, legs.first()) {
        custom_detail = fill(doc, detail, first, input)?.filter(|text| !text.is_empty());
    }
    let mut words = Wording::new(
        sentence,
        legs.first().and_then(|first| first.unit.clone()),
        Some(rule(
            compound.kind,
            legs.len(),
            slo,
            shared_limit.as_deref(),
        )),
        (!slo).then(|| format::window(input.window_seconds)),
        (compound.kind == CompoundKind::Any)
            .then(|| format!("{} of {} conditions met", met.len(), legs.len())),
    );
    words.detail_text = detail_text;
    words.custom_detail = custom_detail;
    words.uses_monitor_title = uses_title;
    Some((words, legs))
}

/// `leg_label`: a leg's name on its chart: its query's aggregation (else the metric it reads, else
/// `count()`), its formula as `F = A / B`, or its name, with its unit after a `·` when the unit is
/// known and is not `1` (`p95(duration) · ms`).
pub fn leg_label(doc: &Monitor, leaf: &Leaf) -> String {
    let on = leaf.on();
    let unit = units::output_unit(doc, on, &BTreeMap::new());
    let text = if let Some(query) = doc.queries.iter().find(|query| query.name == on) {
        match query
            .aggregation
            .as_deref()
            .filter(|aggregation| !aggregation.is_empty())
        {
            Some(aggregation) => aggregation.to_string(),
            None => query
                .metric
                .as_ref()
                .map_or_else(|| "count()".to_string(), |metric| metric.metric.clone()),
        }
    } else if let Some(formula) = doc.formulas.iter().find(|formula| formula.name == on) {
        format!("{} = {}", formula.name, formula.expression)
    } else {
        on.to_string()
    };
    match unit.as_deref() {
        Some(unit) if !unit.is_empty() && unit != "1" => format!("{text} \u{b7} {unit}"),
        _ => text,
    }
}

/// `LegsCard.supports`: whether the card is the monitor's ([`legs_doc`] finds a document). `None`
/// where this crate can't tell.
pub fn legs_supports(source: &MonitorSource, parser: &dyn Parser) -> Option<bool> {
    Some(legs_doc(source, parser)?.is_some())
}

/// What `LegsCard.gather` stores once the cards' reader has read the legs' series: `times`, each as
/// [`shared::iso`] writes it, and each leg's values at those times; nothing when there are no times.
pub fn legs_evidence(times: &[DateTime<Utc>], legs: &[Vec<Option<f64>>]) -> Json {
    if times.is_empty() {
        return Json::Object(Vec::new());
    }
    object(vec![
        (
            "times",
            Json::Array(times.iter().map(|at| Json::Str(shared::iso(*at))).collect()),
        ),
        (
            "legs",
            Json::Array(
                legs.iter()
                    .map(|values| {
                        Json::Array(
                            values
                                .iter()
                                .map(|value| value.map_or(Json::Null, Json::Float))
                                .collect(),
                        )
                    })
                    .collect(),
            ),
        ),
    ])
}

/// What `LegsCard.redraw` stores: the evidence gathered again ([`legs_evidence`]), or nothing to
/// change when it is empty.
pub fn legs_redraw(fresh: Json) -> Option<Json> {
    fresh.truthy().then_some(fresh)
}

/// `LegsCard.chart`: the chart of the legs' values at each past check, from the stored evidence
/// (`times` and each leg's values, walked as Python walks them: a text's characters, an object's
/// keys).
///
/// - When the legs are all thresholds in one unit: one chart of every leg, each line named by its
///   window for an SLO (else [`leg_label`]), against their limit when they share one, the values
///   written as burn rates (`22.1×`) for an SLO, else in the unit; titled with the monitor's name.
/// - Otherwise one chart per leg, titled with its label, against its threshold's or forecast's
///   limit, the values in its unit: the legs whose chart draws, in order.
///
/// The firing's start is marked, and the worst line takes the severity's colour. `Some(None)` when
/// there is nothing to draw: a monitor that isn't the card's, fewer than two times or one that
/// doesn't read, legs that don't match the conditions or the times, a value `float()` refuses in a
/// line that would be drawn, and whatever [`chart_lines::render_lines`] doesn't draw. `None` where
/// Python raises: evidence that isn't an object, times or legs that can't be walked, or a leg's
/// values that have no length.
pub fn legs_chart(
    firing: &LegsFiring<'_>,
    evidence: &Json,
    zone: Option<&str>,
    parser: &dyn Parser,
    measure: &dyn Measure,
) -> Option<Option<LegsChart>> {
    let doc = legs_doc(firing.source, parser)?;
    let Json::Object(_) = evidence else {
        return None;
    };
    let mut times = Vec::new();
    for item in walk(evidence.get("times"))? {
        times.push(item_time(&item)?);
    }
    let per_leg = walk(evidence.get("legs"))?;
    let Some(doc) = doc else {
        return Some(None);
    };
    let Some(times) = times.into_iter().collect::<Option<Vec<DateTime<Utc>>>>() else {
        return Some(None);
    };
    let Detect::Compound(compound) = &doc.detect else {
        return Some(None);
    };
    if times.len() < 2 || per_leg.len() != compound.conditions.len() {
        return Some(None);
    }
    for values in &per_leg {
        if item_len(values)? != times.len() {
            return Some(None);
        }
    }
    let slo = is_slo_burn(&doc);
    let labels: Vec<String> = compound
        .conditions
        .iter()
        .map(|leaf| {
            let window = if slo {
                query_window(&doc, leaf.on())
            } else {
                None
            };
            window.unwrap_or_else(|| leg_label(&doc, leaf))
        })
        .collect();
    let no_metric_units = BTreeMap::new();
    let leg_units: Vec<Option<String>> = compound
        .conditions
        .iter()
        .map(|leaf| units::output_unit(&doc, leaf.on(), &no_metric_units))
        .collect();
    let line_color = Some(severity_color(firing.severity)?);
    let one_unit =
        !leg_units.is_empty() && leg_units.iter().all(|unit| leg_units.first() == Some(unit));
    let thresholds = compound
        .conditions
        .iter()
        .all(|leaf| matches!(leaf, Leaf::Threshold(_)));
    if one_unit && thresholds {
        let unit = leg_units.first().cloned().flatten();
        let mut limits: Vec<f64> = Vec::new();
        for limit in compound.conditions.iter().filter_map(leaf_limit) {
            if !limits.contains(&limit) {
                limits.push(limit);
            }
        }
        let limit = match limits.as_slice() {
            [limit] => Some(*limit),
            _ => None,
        };
        let mut lines = Vec::with_capacity(per_leg.len());
        for (label, values) in labels.iter().zip(&per_leg) {
            let Some(line) = leg_line(label, values, times.len())? else {
                return Some(None);
            };
            lines.push(line);
        }
        let value_text = |value: f64| -> Option<String> {
            if slo {
                Some(format!("{}{TIMES_SIGN}", format::number(value)?))
            } else {
                format::with_unit(Some(value), unit.as_deref())
            }
        };
        let chart = Lines {
            lines: &lines,
            times: &times,
            limit,
            fired_at: Some(firing.started_at),
            title: firing.name,
            value_text: &value_text,
            highlight: chart_lines::HIGHLIGHT,
            higher_is_worse: true,
            time_zone: zone,
            line_color,
        };
        return Some(chart_lines::render_lines(&chart, measure).map(LegsChart::One));
    }
    let mut drawn = Vec::new();
    for ((label, values), (leaf, unit)) in labels
        .iter()
        .zip(&per_leg)
        .zip(compound.conditions.iter().zip(&leg_units))
    {
        let Some(line) = leg_line("", values, times.len())? else {
            continue;
        };
        let value_text = |value: f64| format::with_unit(Some(value), unit.as_deref());
        let chart = Lines {
            lines: std::slice::from_ref(&line),
            times: &times,
            limit: leaf_limit(leaf),
            fired_at: Some(firing.started_at),
            title: label,
            value_text: &value_text,
            highlight: chart_lines::HIGHLIGHT,
            higher_is_worse: true,
            time_zone: zone,
            line_color,
        };
        if let Some(spec) = chart_lines::render_lines(&chart, measure) {
            drawn.push(spec);
        }
    }
    Some((!drawn.is_empty()).then_some(LegsChart::Stacked(drawn)))
}

/// `LegsCard.view`: `base` with the card's words ([`legs_wording`], with the base's presentation,
/// else the monitor's stored one), its small line (since when, the presentation's detail, the rule,
/// an `any`'s count, an SLO's objective, the window), the [`checklist`] under the chart, no peak,
/// [`legs_rank`] as its rank and its chart's description. `base` itself for a monitor that isn't
/// the card's. `None` where Python raises or the parser gives no answer.
pub fn legs_view(
    firing: &LegsFiring<'_>,
    base: &CardView,
    extra_nouns: &BTreeMap<String, String>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let Some(doc) = legs_doc(firing.source, parser)? else {
        return Some(base.clone());
    };
    let facts = field(mapping(Some(firing.evaluation_details))?, "facts")
        .filter(|facts| matches!(facts, Json::Object(_)));
    let stored;
    let presentation = match &base.presentation {
        Some(presentation) => Some(presentation),
        None => {
            stored = seams::stored_presentation(firing.source)?;
            stored.as_ref()
        }
    };
    let input = LegsInput {
        facts,
        window_seconds: window_or_default(firing.evaluation_window_seconds),
        group: firing.group,
        metric_display: &base.metric_display,
        heading: firing.name,
        extra_nouns,
    };
    let (words, legs) = legs_wording(&doc, &input, presentation, parser)?;
    let part = |text: Option<&str>, rank: u32| Some(Part::new(text.unwrap_or(""), rank));
    let small_parts = vec![
        Some(since(base.started_at)),
        part(words.custom_detail.as_deref(), 0),
        part(words.limit_text.as_deref(), 1),
        part(words.parts_text.as_deref(), 1),
        part(words.detail_text.as_deref(), 2),
        part(words.window_text.as_deref(), 3),
    ];
    let after_chart = checklist(&legs, is_slo_burn(&doc))?;
    let mut view = base.clone();
    view.wording = words;
    view.small_parts = Some(small_parts);
    view.after_chart = vec![after_chart];
    view.peak = None;
    view.peak_at = None;
    view.rank = legs_rank(&legs);
    view.chart_alt = format!(
        "{}: each condition over time against its limit",
        firing.name
    );
    Some(view)
}

/// `LegsCard.reminder`: `⏰ Still firing after 47 min · <the rule>`, `None` written as Python writes
/// it when there is no rule. `None` where Python raises (a time span `int()` refuses).
pub fn legs_reminder(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    let rule = view.wording.limit_text.as_deref().unwrap_or("None");
    Some(format!(
        "\u{23f0} Still firing after {} \u{b7} {rule}",
        elapsed(view, now)?
    ))
}

/// `LegsCard.mute_ended`: `🔔 Mute ended, still firing: <sentence> · <now as a Slack time>`.
pub fn legs_mute_ended(view: &CardView, now: DateTime<Utc>) -> String {
    mute_ended(view, now)
}

/// `LegsCard.worse`: never; there is no one limit to be worse against.
pub fn legs_worse() -> bool {
    false
}

/// The comparison and limit of a threshold or forecast leaf; `None` for an anomaly or outlier,
/// which have none (`getattr(leaf, "op", None)`).
fn op_and_limit(leaf: &Leaf) -> Option<(Comparator, f64)> {
    match leaf {
        Leaf::Threshold(threshold) => Some((threshold.op, threshold.value)),
        Leaf::Forecast(forecast) => Some((forecast.op, forecast.value)),
        _ => None,
    }
}

/// `_leaf_limit`: a threshold's or forecast's limit.
fn leaf_limit(leaf: &Leaf) -> Option<f64> {
    op_and_limit(leaf).map(|(_, limit)| limit)
}

/// `str(getattr(leg.leaf, "on", ""))`.
fn leaf_on(leg: &Leg) -> &str {
    leg.leaf.as_ref().map_or("", Leaf::on)
}

/// The legs a sentence shows: every leg of an `all`; the met legs of an `any`, else its first.
fn shown_legs<'a>(kind: CompoundKind, legs: &'a [Leg], met: &[&'a Leg]) -> Vec<&'a Leg> {
    if kind == CompoundKind::All {
        return legs.iter().collect();
    }
    if met.is_empty() {
        return legs.iter().take(1).collect();
    }
    met.to_vec()
}

/// `_headline(doc, text, current=leg.value, on=leg's on, shown_unit=leg.unit, ...)`: a presentation
/// text filled for one leg ([`wording::fill_presentation_text`]).
fn fill(doc: &Monitor, text: &str, leg: &Leg, input: &LegsInput<'_>) -> Option<Option<String>> {
    let slots = Slots {
        doc,
        current: leg.value,
        on: leaf_on(leg),
        shown_unit: leg.unit.as_deref(),
        facts: input.facts,
        group: input.group,
        metric_display: input.metric_display,
    };
    wording::fill_presentation_text(text, &slots)
}

/// `_rule`: the small line's rule. An SLO with a shared limit: `fires when both windows are over
/// 14.4×` (what follows the limit's first space, whatever the comparison); else `fires when both
/// are met` for an `all`, and `fires when either is met` or `fires when any of 3 is met` for an
/// `any`.
fn rule(kind: CompoundKind, count: usize, slo: bool, limit: Option<&str>) -> String {
    let counted = match count {
        2 => "both".to_string(),
        3 => "all 3".to_string(),
        4 => "all 4".to_string(),
        count => format!("all {count}"),
    };
    if let Some(limit) = limit.filter(|limit| slo && !limit.is_empty()) {
        let value = limit.split_once(' ').map_or(limit, |(_, value)| value);
        return format!("fires when {counted} windows are over {value}{TIMES_SIGN}");
    }
    if kind == CompoundKind::All {
        return format!("fires when {counted} are met");
    }
    if count == 2 {
        "fires when either is met".to_string()
    } else {
        format!("fires when any of {count} is met")
    }
}

/// `_service`: the first service a query's filter names, raw; `None` where the parser gives no
/// answer.
fn first_service(doc: &Monitor, parser: &dyn Parser) -> Option<Option<String>> {
    for query in &doc.queries {
        let conditions = wording::conditions(query.filter.as_deref(), parser)?;
        if let (Some(subject), _) = wording::subject(&conditions) {
            if !subject.is_empty() {
                return Some(Some(subject));
            }
        }
    }
    Some(None)
}

/// `_objective`: `99.9% objective` from the first formula that divides last by an error budget
/// between 0 and 1 ([`divisor`]): the target to three places, written as `:g` writes it.
fn objective(doc: &Monitor) -> Option<Option<String>> {
    for formula in &doc.formulas {
        let Some(text) = divisor(&formula.expression) else {
            continue;
        };
        let budget = py::parse_float(&text)?;
        if 0.0 < budget && budget < 1.0 {
            let target = py::round((1.0 - budget) * 100.0, 3)?;
            return Some(Some(format!("{}% objective", py::general(target, 6)?)));
        }
    }
    Some(None)
}

/// `_DIVISOR.search(expression).group(1)`, `/\s*\(?\s*(0?\.\d+)\s*\)?\s*$`: the budget a formula
/// divides by last (`/ 0.001`, `/ (.001)`). After the last `/`: whitespace, an optional `(`,
/// whitespace, an optional `0`, a point and decimal digits of any script, then only whitespace and
/// an optional `)`. No earlier `/` can start a match, since nothing the pattern takes after one is
/// a `/`.
fn divisor(expression: &str) -> Option<String> {
    fn skip_space(chars: &mut Peekable<Chars<'_>>) {
        while chars.next_if(|c| py::is_space(*c)).is_some() {}
    }
    let (_, rest) = expression.rsplit_once('/')?;
    let mut chars = rest.chars().peekable();
    skip_space(&mut chars);
    chars.next_if_eq(&'(');
    skip_space(&mut chars);
    let mut number = String::new();
    if let Some(zero) = chars.next_if_eq(&'0') {
        number.push(zero);
    }
    number.push(chars.next_if_eq(&'.')?);
    let mut any_digit = false;
    while let Some(digit) = chars.next_if(|c| py::is_decimal(*c)) {
        number.push(digit);
        any_digit = true;
    }
    if !any_digit {
        return None;
    }
    skip_space(&mut chars);
    chars.next_if_eq(&')');
    skip_space(&mut chars);
    chars.next().is_none().then_some(number)
}

/// `_ratio_parts`: `41 bad of 1,860` for the formula `name` over exactly two queries (those it
/// mentions as whole words), each operand a number, the one written first (by where its name first
/// appears in the expression, a longer name containing it included) first. `Some(None)` otherwise;
/// `None` where Python raises: facts or (for two queries) operands that are neither an object nor
/// empty, and a number whose text overflows.
fn ratio_parts(doc: &Monitor, name: &str, facts: Option<&Json>) -> Option<Option<String>> {
    let Some(formula) = doc.formulas.iter().find(|formula| formula.name == name) else {
        return Some(None);
    };
    let refs: Vec<&str> = doc
        .queries
        .iter()
        .filter(|query| mentions(&formula.expression, &query.name))
        .map(|query| query.name.as_str())
        .collect();
    let found = field(mapping(facts)?, "operands");
    if refs.len() != 2 {
        return Some(None);
    }
    let operands: &[(String, Json)] = match found {
        Some(Json::Object(items)) => items,
        Some(other) if other.truthy() => return None,
        _ => &[],
    };
    let mut counts = Vec::with_capacity(2);
    for name in refs {
        let Some(count) = field(operands, name).and_then(number) else {
            return Some(None);
        };
        counts.push((name, count));
    }
    counts.sort_by_key(|(name, _)| py::find(&formula.expression, name));
    let [(_, bad), (_, total)] = counts.as_slice() else {
        return Some(None);
    };
    Some(Some(format!(
        "{} bad of {}",
        format::number(*bad)?,
        format::number(*total)?
    )))
}

/// `_query_window`: the window of the queries `name` reads (the query of that name, and each query
/// the formula of that name mentions as a whole word), when they share one: `last 5 min`. A query's
/// own window, else the monitor's; windows are compared as written.
fn query_window(doc: &Monitor, name: &str) -> Option<String> {
    let formula = doc.formulas.iter().find(|formula| formula.name == name);
    let mut windows: Vec<Option<&Duration>> = Vec::new();
    for query in &doc.queries {
        let read = query.name == name
            || formula.is_some_and(|formula| mentions(&formula.expression, &query.name));
        if !read {
            continue;
        }
        let window = query.window.as_ref().or(doc.window.as_ref());
        if !windows.contains(&window) {
            windows.push(window);
        }
    }
    match windows.as_slice() {
        [Some(window)] => Some(format::window(window.seconds())),
        _ => None,
    }
}

/// `re.search(rf"\b{re.escape(name)}\b", text)`: whether `text` holds `name` as a whole word, a word
/// character being what Python's `\w` matches ([`py::is_word`]).
fn mentions(text: &str, name: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(py::is_word);
    let first = name.chars().next();
    let last = name.chars().next_back();
    (0..=text.len())
        .filter(|at| text.is_char_boundary(*at))
        .any(|at| {
            let (Some(before), Some(rest)) = (text.get(..at), text.get(at..)) else {
                return false;
            };
            let Some(after) = rest.strip_prefix(name) else {
                return false;
            };
            let before = before.chars().next_back();
            let after = after.chars().next();
            if name.is_empty() {
                return word(before) != word(after);
            }
            word(before) != word(first) && word(last) != word(after)
        })
}

/// `_leaf_facts`: the facts' `leaves[place]` when it is an object, else an empty mapping; `None`
/// where Python raises (facts that are neither an object nor empty).
fn leaf_facts(facts: Option<&Json>, place: usize) -> Option<&[(String, Json)]> {
    let leaves = field(mapping(facts)?, "leaves");
    Some(
        match leaves
            .and_then(Json::as_array)
            .and_then(|leaves| leaves.get(place))
        {
            Some(Json::Object(items)) => items,
            _ => &[],
        },
    )
}

/// `(facts or {}).get("operands") or {}`, as JSON; `None` where Python raises.
fn operands(facts: Option<&Json>) -> Option<Json> {
    Some(match field(mapping(facts)?, "operands") {
        Some(value) if value.truthy() => value.clone(),
        _ => Json::Object(Vec::new()),
    })
}

/// `fmt.number(round(value))` for a value of at least 10. Python's `round` gives an `int`, which
/// `number` writes exactly: every digit below 10^15, and from there three significant figures
/// rounded half to even exactly, where [`format::number`] rounds the float (from about 10^22 the two
/// differ: `12,300,000,000,000,000,000,000` here).
fn whole_number(value: f64) -> Option<String> {
    let whole = py::round_whole(value)?;
    if whole.abs() < 1e15 {
        return py::int_grouped(whole);
    }
    // Python takes the magnitude from the C library's log10 of the int as a float, as this does.
    let magnitude = py::floor(whole.abs().log10())?;
    let places = usize::try_from((magnitude as i64).checked_sub(2)?).ok()?;
    let digits = py::int_text(whole.abs())?;
    Some(group_digits(&round_digits(&digits, places)))
}

/// `round(n, -places)` for the whole number written `digits` (no sign, no leading zero), as Python
/// rounds an `int`: to a multiple of 10^places, half to even, exactly. The result's digits.
fn round_digits(digits: &str, places: usize) -> String {
    if places == 0 {
        return digits.to_string();
    }
    let cut = digits.len().saturating_sub(places);
    let kept = digits.get(..cut).unwrap_or("");
    let rest = digits.get(cut..).unwrap_or("");
    // `places` is at least 1 here, so this never saturates.
    let half = format!("5{}", "0".repeat(places.saturating_sub(1)));
    let up = rest.len() == places
        && match rest.cmp(half.as_str()) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => kept
                .chars()
                .next_back()
                .and_then(|digit| digit.to_digit(10))
                .is_some_and(|digit| digit % 2 == 1),
        };
    let kept = if up {
        increment(kept)
    } else {
        kept.to_string()
    };
    if kept.chars().all(|digit| digit == '0') {
        return "0".to_string();
    }
    format!("{kept}{}", "0".repeat(places))
}

/// The whole number written `digits` plus one, as digits (`""` reads as 0).
fn increment(digits: &str) -> String {
    let mut bytes = digits.as_bytes().to_vec();
    for byte in bytes.iter_mut().rev() {
        if *byte == b'9' {
            *byte = b'0';
        } else {
            // An ASCII digit below 9 (the digits `py::int_text` writes): never saturates.
            *byte = byte.saturating_add(1);
            return String::from_utf8_lossy(&bytes).into_owned();
        }
    }
    format!("1{}", String::from_utf8_lossy(&bytes))
}

/// `format(n, ",")`'s grouping of a whole number's digits: commas between groups of three from the
/// right.
fn group_digits(digits: &str) -> String {
    // At most 309 digits (a finite float's whole part), and `place` is below `count`: neither
    // saturates.
    let count = digits.chars().count();
    let mut out = String::with_capacity(count.saturating_add(count / 3));
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && count.saturating_sub(place).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A leg's line on a chart, from its values walked as Python walks them, or `Some(None)` when
/// `render_lines_png` would raise on it: a value `float()` refuses in a line it draws (one with a
/// value for each time and at least two that aren't gaps). A refused value in a line it leaves out
/// is never read; a stand-in keeps its count. `None` where the values have no length.
fn leg_line(name: &str, values: &Item<'_>, times: usize) -> Option<Option<Line>> {
    let mut refused = false;
    let mut read = Vec::new();
    for item in elements(values)? {
        match item_float(&item) {
            Some(value) => read.push(value),
            None => {
                refused = true;
                read.push(Some(0.0));
            }
        }
    }
    let drawn = read.len() == times && read.iter().filter(|value| value.is_some()).count() >= 2;
    if refused && drawn {
        return Some(None);
    }
    Some(Some(Line {
        name: name.to_string(),
        values: read,
        rank_value: None,
    }))
}

/// One thing Python's `for` gives when it walks a JSON value: an element of a list, or a character
/// of a text or a key of an object, each a text.
#[derive(Clone, Debug)]
pub(crate) enum Item<'a> {
    Value(&'a Json),
    Text(String),
}

/// `list(value or [])`: a list's elements, a text's characters, an object's keys, and nothing for
/// a missing or falsy value. `None` for a true number or `true`, which Python can't walk.
pub(crate) fn walk(value: Option<&Json>) -> Option<Vec<Item<'_>>> {
    match value {
        None => Some(Vec::new()),
        Some(value) if !value.truthy() => Some(Vec::new()),
        Some(value) => elements(&Item::Value(value)),
    }
}

/// `list(item)`: a list's elements, a text's characters, an object's keys; `None` for anything
/// else, which Python can't walk.
fn elements<'a>(item: &Item<'a>) -> Option<Vec<Item<'a>>> {
    let characters = |text: &str| text.chars().map(|c| Item::Text(c.to_string())).collect();
    match item {
        Item::Value(Json::Array(items)) => Some(items.iter().map(Item::Value).collect()),
        Item::Value(Json::Str(text)) => Some(characters(text)),
        Item::Value(Json::Object(items)) => Some(
            items
                .iter()
                .map(|(key, _)| Item::Text(key.clone()))
                .collect(),
        ),
        Item::Value(_) => None,
        Item::Text(text) => Some(characters(text)),
    }
}

/// `len(item)`: a list's or an object's entries, a text's characters; `None` for anything else.
fn item_len(item: &Item<'_>) -> Option<usize> {
    match item {
        Item::Value(Json::Array(items)) => Some(items.len()),
        Item::Value(Json::Object(items)) => Some(items.len()),
        Item::Value(Json::Str(text)) => Some(py::len(text)),
        Item::Value(_) => None,
        Item::Text(text) => Some(py::len(text)),
    }
}

/// `readers.parse(item)`: a stored time as an instant ([`shared::parse_time`]); `Some(None)` for one
/// that isn't such text, `None` where Python raises.
pub(crate) fn item_time(item: &Item<'_>) -> Option<Option<DateTime<Utc>>> {
    match item {
        Item::Value(value) => shared::parse_time(value),
        Item::Text(text) => shared::parse_time(&Json::Str(text.clone())),
    }
}

/// `None if v is None else float(v)`: a number, `true` and `false` as 1 and 0, a text as Python
/// reads it, `Some(None)` for `null`. `None` where `float()` raises (a list, an object, a text that
/// isn't a number).
pub(crate) fn item_float(item: &Item<'_>) -> Option<Option<f64>> {
    match item {
        Item::Value(Json::Null) => Some(None),
        Item::Value(Json::Str(text)) | Item::Text(text) => py::parse_float(text).map(Some),
        Item::Value(value) => number(value).map(Some),
    }
}

/// `(value or {})` read as a mapping: its entries, none for a missing or falsy value; `None` for any
/// other value that isn't an object, whose `.get` Python can't call.
pub(crate) fn mapping(value: Option<&Json>) -> Option<&[(String, Json)]> {
    match value {
        None => Some(&[]),
        Some(Json::Object(items)) => Some(items),
        Some(other) if !other.truthy() => Some(&[]),
        Some(_) => None,
    }
}

/// `mapping.get(key)`.
pub(crate) fn field<'a>(items: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    items
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// `float(v) if isinstance(v, (int, float)) else None`: an integer or a float, and `true` and
/// `false` as 1 and 0. An integer is the float nearest it, as Python's `float()` rounds it.
pub(crate) fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Bool(true) => Some(1.0),
        Json::Bool(false) => Some(0.0),
        Json::Int(number) => Some(*number as f64),
        Json::Float(number) => Some(*number),
        _ => None,
    }
}

/// `int(evaluation_window_seconds or 300)`.
pub(crate) fn window_or_default(seconds: i64) -> i64 {
    if seconds == 0 {
        300
    } else {
        seconds
    }
}

/// The small line's first part: `since <a Slack time>`, which a reader sees as `since 3:15 PM`.
pub(crate) fn since(started_at: DateTime<Utc>) -> Part {
    Part::shown_as(
        format!("since{}{}", format::NBSP, format::clock(started_at)),
        0,
        format!("since {}", format::clock_text(started_at)),
    )
}

/// `fmt.duration((now - view.started_at).total_seconds())`.
pub(crate) fn elapsed(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    // What `-` calls; the dates' range lies far inside a time span's.
    format::duration(shared::total_seconds(
        now.signed_duration_since(view.started_at)
            .num_microseconds()?,
    )?)
}

/// `🔔 Mute ended, still firing: <sentence> · <now as a Slack time>`.
pub(crate) fn mute_ended(view: &CardView, now: DateTime<Utc>) -> String {
    format!(
        "\u{1f514} Mute ended, still firing: {} \u{b7} {}",
        view.wording.sentence,
        format::clock(now)
    )
}

/// `bar_color_rgba(severity)`: the colour of the card's bar for a level, which always reads; `None`
/// where Python raises.
pub(crate) fn severity_color(severity: &str) -> Option<Rgba> {
    let (red, green, blue, alpha) = render::bar_color_rgba(Some(severity), None)?;
    let channel = |value: i64| u8::try_from(value).ok();
    Some([
        channel(red)?,
        channel(green)?,
        channel(blue)?,
        channel(alpha)?,
    ])
}
