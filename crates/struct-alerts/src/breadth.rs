//! The breadth card (family B): a threshold with `minShareOfGroups` fires once for the monitor when
//! enough of its groups are past the line. Its single card leads with the share against the rule.
//!
//! ```text
//! 35% of checkout hosts are over 90% (14 of 40)
//! since 3:15 PM · fires at 25% of hosts · worst checkout-7 98.1% · limit 90% per host · last 5 min
//! [chart: the share of hosts over the line, against the rule's 25%]
//! ```
//!
//! "Worse" doesn't apply: the rule's share is not the per-group limit the shared "worse" measures
//! against.
//!
//! What stays with the host is the reading: the share's past values (the cards' reader's group
//! series, ending at the latest check), which [`breadth_evidence`] writes as the card stores them,
//! and drawing the trend chart, whose arguments [`breadth_chart`] gives. A function here returns
//! `None` where Python raises, and where this crate can't tell what Python answers (a text Struct
//! QL's parser gives no answer for).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use struct_ql::contract::{Comparator, Detect, Monitor};
use struct_ql::json::{object, Json};
use struct_ql::parser::Parser;

use crate::chart_layout::Rgba;
use crate::legs::{
    elapsed, field, item_float, item_time, mapping, mute_ended, number, severity_color, since,
    walk, window_or_default, Item,
};
use crate::lines::Part;
use crate::render::CardView;
use crate::seams::{self, MetricDisplay, Presentation};
use crate::shared::{self, MonitorSource};
use crate::wording::{self, Slots, Wording};
use crate::{format, groups, mrkdwn, py, units};

/// The unit of a share of groups: the sentence and the rule write it as a percentage.
pub const SHARE_UNIT: &str = "1";

/// What [`breadth_wording`] is told besides the monitor's document.
#[derive(Clone, Copy, Debug)]
pub struct BreadthInput<'a> {
    /// The firing's facts (`evaluation_details.facts`): `current`, the share of groups past the
    /// line, and `breadth`, with `breaching` and `considered` (how many groups are past the line, of
    /// how many) and `worst` (the groups furthest past it, the first as `{"group": "key=value|...",
    /// "value": ...}`). Read as Python reads a mapping: no facts, or facts that are empty, `0`,
    /// `false` or empty text, are an empty mapping; other facts that aren't an object make the
    /// words `None`, as Python raises.
    pub facts: Option<&'a Json>,
    /// The share when the facts hold no number for it: the firing's own value.
    pub fallback_value: Option<f64>,
    /// The monitor's evaluation window, in seconds: the small line's window.
    pub window_seconds: i64,
    /// The unit of the value each group is compared in, in the condition language's spelling.
    pub unit: Option<&'a str>,
    /// The monitor's presentation block, if it has one.
    pub presentation: Option<&'a Presentation>,
    /// What the metric catalog says of the metrics the monitor reads, for the presentation's slots.
    pub metric_display: &'a MetricDisplay,
    /// Nouns for group keys of the host's own, as [`groups::group_noun`] takes them.
    pub extra_nouns: &'a BTreeMap<String, String>,
}

/// What the card reads of the monitor and the firing it is drawn for: the fields of Python's
/// dispatch context the words use.
#[derive(Clone, Copy, Debug)]
pub struct BreadthFiring<'a> {
    /// How the monitor is stored: its condition document is read from it.
    pub source: &'a MonitorSource,
    /// The monitor's name, raw.
    pub name: &'a str,
    /// The monitor's severity, which colours the chart's line.
    pub severity: &'a str,
    /// The monitor's evaluation window in seconds; 0 reads 300, as Python's `or 300` reads it.
    pub evaluation_window_seconds: i64,
    /// The firing's `evaluation_details`, as the column holds them: its `facts` are read.
    pub evaluation_details: &'a Json,
    /// The firing's own value: the share when the facts hold none.
    pub query_value: Option<f64>,
    /// When the firing started: the chart's firing marker.
    pub started_at: DateTime<Utc>,
    /// When the firing ended, if it has.
    pub ended_at: Option<DateTime<Utc>>,
}

/// The trend chart of the share over time: the arguments `BreadthCard.chart` gives the alert trend
/// chart (`render_trend_png`), which [`crate::trend::render_breadth_trend`] lays out.
#[derive(Clone, Debug, PartialEq)]
pub struct BreadthTrend {
    /// The share at each time, in percent; `None` is a gap.
    pub values: Vec<Option<f64>>,
    /// The rule's share, in percent.
    pub threshold: Option<f64>,
    /// The times, oldest first.
    pub times: Vec<DateTime<Utc>>,
    /// Where the chart's window starts: the first time.
    pub window_start: DateTime<Utc>,
    /// Where it ends: the last time, or now while the firing is open and now is later.
    pub window_end: DateTime<Utc>,
    /// The chart's title: `<monitor>: share of hosts over the line (%)`.
    pub monitor_name: String,
    /// The firings marked on it: this one's start.
    pub firings: Vec<DateTime<Utc>>,
    /// The zone its time axis is labelled in.
    pub time_zone: Option<String>,
    /// The line's colour: the severity's.
    pub line_color: Rgba,
}

/// `breadth_doc`: the monitor's condition document when it is a breadth monitor (a threshold with
/// `minShareOfGroups`, evaluated in aggregate); `Some(None)` for any other monitor and for a source
/// that doesn't decode. `None` where this crate can't tell whether it decodes.
pub fn breadth_doc(source: &MonitorSource, parser: &dyn Parser) -> Option<Option<Monitor>> {
    let doc = shared::condition_of(source, parser)?;
    Some(doc.filter(|doc| {
        doc.mode == "aggregate"
            && matches!(&doc.detect, Detect::Threshold(threshold) if threshold.min_share_of_groups.is_some())
    }))
}

/// `group_keys`: the `groupBy` of what the rule compares: its query's, else the first query with a
/// `groupBy` whose name is part of the formula's expression (any part, not only a whole word), else
/// none. `None` for a detect that compares nothing by name (`all`, `any`, `composite`), where Python
/// raises.
pub fn group_keys(doc: &Monitor) -> Option<Vec<String>> {
    let on = detect_on(&doc.detect)?;
    if let Some(query) = doc.queries.iter().find(|query| query.name == on) {
        return Some(query.group_by.clone());
    }
    if let Some(formula) = doc.formulas.iter().find(|formula| formula.name == on) {
        for query in &doc.queries {
            if formula.expression.contains(query.name.as_str()) && !query.group_by.is_empty() {
                return Some(query.group_by.clone());
            }
        }
    }
    Some(Vec::new())
}

/// `side`: how a breaching group stands against the per-group line: `over` (`>`, `>=`), `under`
/// (`<`, `<=`), `at` (`==`) or `not at` (`!=`). `None` for a detect without a comparison, where
/// Python raises.
pub fn side(doc: &Monitor) -> Option<&'static str> {
    let op = match &doc.detect {
        Detect::Threshold(threshold) => threshold.op,
        Detect::Forecast(forecast) => forecast.op,
        _ => return None,
    };
    Some(match op {
        Comparator::Gt | Comparator::Ge => "over",
        Comparator::Lt | Comparator::Le => "under",
        Comparator::Eq => "at",
        Comparator::Ne => "not at",
    })
}

/// `breadth_wording`: the card's wording.
///
/// - The sentence: the share (the facts' `current` when it is a number, else the fallback) of the
///   groups (the presentation's subject or the service the compared query's filter names, then the
///   group noun in the plural) past the line, and how many of how many when the facts say:
///   `35% of checkout hosts are over 90% (14 of 40)`. The presentation's headline replaces it when
///   every slot fills, `{value}` being the share.
/// - The small line: the rule (`fires at 25% of hosts`), the worst group's values and value
///   (`worst checkout-7 98.1%`), the per-group limit (`limit 90% per host`), the presentation's
///   detail and the window.
///
/// The group noun is the presentation's, else the key's ([`groups::group_noun`]); it is written as
/// it is, not escaped, as Python writes it. `None` for a detect that is not a threshold with
/// `minShareOfGroups`, and where Python raises or the parser gives no answer.
pub fn breadth_wording(
    doc: &Monitor,
    input: &BreadthInput<'_>,
    parser: &dyn Parser,
) -> Option<Wording> {
    let Detect::Threshold(detect) = &doc.detect else {
        return None;
    };
    let min_share = detect.min_share_of_groups?;
    let facts = mapping(input.facts)?;
    let breadth: &[(String, Json)] = match field(facts, "breadth") {
        Some(Json::Object(items)) => items,
        _ => &[],
    };
    let share = field(facts, "current")
        .and_then(number)
        .or(input.fallback_value);
    let count = |key: &str| {
        field(breadth, key).filter(|value| matches!(value, Json::Int(_) | Json::Bool(_)))
    };
    let (breaching, considered) = (count("breaching"), count("considered"));
    let presentation = input.presentation;
    let noun = groups::group_noun(
        &group_keys(doc)?,
        presentation.and_then(|presentation| presentation.group_noun.as_deref()),
        input.extra_nouns,
    );
    let subject = match presentation
        .and_then(|presentation| presentation.subject.as_deref())
        .filter(|subject| !subject.is_empty())
    {
        Some(subject) => Some(subject.to_string()),
        None => service(doc, parser)?,
    };
    let nouns = groups::plural(&noun, 2);
    let what = match subject.as_deref().filter(|subject| !subject.is_empty()) {
        Some(subject) => format!("{} {nouns}", mrkdwn::escape(subject)),
        None => nouns.clone(),
    };
    let limit = format::with_unit(Some(detect.value), input.unit)?;
    let shown_share = format::with_unit(share, Some(SHARE_UNIT))?;
    let counts = match (breaching, considered) {
        (Some(breaching), Some(considered)) if considered.truthy() => {
            format!(" ({} of {})", py::str_of(breaching), py::str_of(considered))
        }
        _ => String::new(),
    };
    let mut sentence = format!("{shown_share} of {what} are {} {limit}{counts}", side(doc)?);
    let slots = Slots {
        doc,
        current: share,
        on: "value",
        shown_unit: Some(SHARE_UNIT),
        facts: input.facts,
        group: &[],
        metric_display: input.metric_display,
    };
    let headline = presentation
        .and_then(|presentation| presentation.headline.as_deref())
        .filter(|headline| !headline.is_empty());
    if let Some(headline) = headline {
        if let Some(filled) =
            wording::fill_presentation_text(headline, &slots)?.filter(|filled| !filled.is_empty())
        {
            sentence = filled;
        }
    }
    let worst = match field(breadth, "worst") {
        Some(Json::Array(items)) => items.first(),
        _ => None,
    };
    let mut worst_text = None;
    if let Some(Json::Object(first)) = worst {
        if let Some(value) = field(first, "value").and_then(number) {
            let name = match field(first, "group") {
                Some(group) if group.truthy() => py::str_of(group),
                _ => String::new(),
            };
            let values: Vec<&str> = if name.is_empty() {
                Vec::new()
            } else {
                name.split('|')
                    .map(|part| part.split_once('=').map_or(part, |(_, value)| value))
                    .collect()
            };
            let label = groups::short_label(&values.join(" \u{b7} "), groups::LABEL_LIMIT);
            worst_text = Some(format!(
                "worst {} {}",
                mrkdwn::escape(&label),
                format::with_unit(Some(value), input.unit)?
            ));
        }
    }
    let detail = presentation
        .and_then(|presentation| presentation.detail.as_deref())
        .filter(|detail| !detail.is_empty());
    let custom_detail = match detail {
        Some(detail) => {
            wording::fill_presentation_text(detail, &slots)?.filter(|filled| !filled.is_empty())
        }
        None => None,
    };
    let rule = format::with_unit(Some(min_share), Some(SHARE_UNIT))?;
    let mut words = Wording::new(
        sentence,
        Some(SHARE_UNIT.to_string()),
        Some(format!("fires at {rule} of {nouns}")),
        Some(format::window(input.window_seconds)),
        worst_text,
    );
    words.detail_text = Some(format!("limit {limit} per {noun}"));
    words.custom_detail = custom_detail;
    Some(words)
}

/// `BreadthCard.supports`: whether the card is the monitor's ([`breadth_doc`] finds a document).
/// `None` where this crate can't tell.
pub fn breadth_supports(source: &MonitorSource, parser: &dyn Parser) -> Option<bool> {
    Some(breadth_doc(source, parser)?.is_some())
}

/// What `BreadthCard.gather` stores once the cards' reader has read the share's series: its kind,
/// each bucket's time as [`shared::iso`] writes it, and its share.
pub fn breadth_evidence(buckets: &[(DateTime<Utc>, Option<f64>)]) -> Json {
    object(vec![
        ("kind", Json::Str("breadth".to_string())),
        (
            "times",
            Json::Array(
                buckets
                    .iter()
                    .map(|(at, _)| Json::Str(shared::iso(*at)))
                    .collect(),
            ),
        ),
        (
            "share",
            Json::Array(
                buckets
                    .iter()
                    .map(|(_, share)| share.map_or(Json::Null, Json::Float))
                    .collect(),
            ),
        ),
    ])
}

/// What `BreadthCard.redraw` stores: the evidence gathered again ([`breadth_evidence`]), or nothing
/// to change when it holds no times.
pub fn breadth_redraw(fresh: Json) -> Option<Json> {
    fresh
        .get("times")
        .is_some_and(Json::truthy)
        .then_some(fresh)
}

/// `BreadthCard.chart`: the trend chart's arguments, from the stored evidence (`times` and `share`,
/// walked as Python walks them: a text's characters, an object's keys): the share in percent
/// against the rule's, from the first time to the last (or to `now`, while the firing is open and
/// `now` is later), titled `<monitor>: share of hosts over the line (%)` (the key's noun, never the
/// presentation's), the firing's start marked, in the severity's colour.
///
/// `Some(None)` when there is nothing to draw: a monitor that isn't the card's, a time that doesn't
/// read, as many shares as times not, or fewer than two shares that aren't gaps. `None` where
/// Python raises: evidence that isn't an object, times or shares that can't be walked, and a share
/// `float()` refuses.
pub fn breadth_chart(
    firing: &BreadthFiring<'_>,
    evidence: &Json,
    now: DateTime<Utc>,
    zone: Option<&str>,
    extra_nouns: &BTreeMap<String, String>,
    parser: &dyn Parser,
) -> Option<Option<BreadthTrend>> {
    let doc = breadth_doc(firing.source, parser)?;
    let Json::Object(_) = evidence else {
        return None;
    };
    let mut parsed = Vec::new();
    for item in walk(evidence.get("times"))? {
        parsed.push(item_time(&item)?);
    }
    let share = walk(evidence.get("share"))?;
    let times: Vec<DateTime<Utc>> = parsed.iter().flatten().copied().collect();
    let Some(doc) = doc else {
        return Some(None);
    };
    let present = share
        .iter()
        .filter(|item| !matches!(item, Item::Value(Json::Null)))
        .count();
    if times.len() != parsed.len() || times.len() != share.len() || present < 2 {
        return Some(None);
    }
    let Detect::Threshold(detect) = &doc.detect else {
        return Some(None);
    };
    let mut values = Vec::with_capacity(share.len());
    for item in &share {
        values.push(item_float(item)?.map(|value| value * 100.0));
    }
    // Two shares at least, as many times: the first and the last are there.
    let (Some(&first), Some(&last)) = (times.first(), times.last()) else {
        return Some(None);
    };
    let window_end = match firing.ended_at {
        None if now > last => now,
        _ => last,
    };
    let nouns = groups::plural(
        &groups::group_noun(&group_keys(&doc)?, None, extra_nouns),
        2,
    );
    let monitor_name = format!(
        "{}: share of {nouns} {} the line (%)",
        firing.name,
        side(&doc)?
    );
    Some(Some(BreadthTrend {
        values,
        threshold: detect.min_share_of_groups.map(|rule| rule * 100.0),
        times,
        window_start: first,
        window_end,
        monitor_name,
        firings: vec![firing.started_at],
        time_zone: zone.map(str::to_string),
        line_color: severity_color(firing.severity)?,
    }))
}

/// `BreadthCard.view`: `base` with the card's words ([`breadth_wording`], with the base's
/// presentation, else the monitor's stored one, the firing's value as the fallback share and the
/// compared value's unit), its small line (since when, the presentation's detail, the rule, the
/// worst group, the per-group limit, the window), the facts' `current` as its current value when it
/// is a number, and its chart's description. `base` itself for a monitor that isn't the card's.
/// `None` where Python raises or the parser gives no answer.
pub fn breadth_view(
    firing: &BreadthFiring<'_>,
    base: &CardView,
    extra_nouns: &BTreeMap<String, String>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let Some(doc) = breadth_doc(firing.source, parser)? else {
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
    let metric_units = units::metric_units(&doc, &base.metric_display);
    let unit = detect_on(&doc.detect).and_then(|on| units::output_unit(&doc, on, &metric_units));
    let input = BreadthInput {
        facts,
        fallback_value: firing.query_value,
        window_seconds: window_or_default(firing.evaluation_window_seconds),
        unit: unit.as_deref(),
        presentation,
        metric_display: &base.metric_display,
        extra_nouns,
    };
    let words = breadth_wording(&doc, &input, parser)?;
    let part = |text: Option<&str>, rank: u32| Some(Part::new(text.unwrap_or(""), rank));
    let small_parts = vec![
        Some(since(base.started_at)),
        part(words.custom_detail.as_deref(), 0),
        part(words.limit_text.as_deref(), 1),
        part(words.parts_text.as_deref(), 2),
        part(words.detail_text.as_deref(), 3),
        part(words.window_text.as_deref(), 4),
    ];
    let current = facts
        .and_then(|facts| facts.get("current"))
        .and_then(number)
        .or(base.current);
    let chart_alt = format!(
        "{}: the share of groups {} the line, against the rule",
        firing.name,
        side(&doc)?
    );
    let mut view = base.clone();
    view.wording = words;
    view.small_parts = Some(small_parts);
    view.current = current;
    view.chart_alt = chart_alt;
    Some(view)
}

/// `BreadthCard.reminder`: `⏰ Still firing after 47 min · <the sentence>`. `None` where Python
/// raises (a time span `int()` refuses).
pub fn breadth_reminder(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    Some(format!(
        "\u{23f0} Still firing after {} \u{b7} {}",
        elapsed(view, now)?,
        view.wording.sentence
    ))
}

/// `BreadthCard.mute_ended`: `🔔 Mute ended, still firing: <sentence> · <now as a Slack time>`.
pub fn breadth_mute_ended(view: &CardView, now: DateTime<Utc>) -> String {
    mute_ended(view, now)
}

/// `BreadthCard.worse`: never; the rule's share is not the limit "worse" measures against.
pub fn breadth_worse() -> bool {
    false
}

/// `doc.detect.on`: the name a single condition compares; `None` for `all`, `any` and
/// `composite`, which have none.
fn detect_on(detect: &Detect) -> Option<&str> {
    match detect {
        Detect::Threshold(threshold) => Some(&threshold.on),
        Detect::Anomaly(anomaly) => Some(&anomaly.on),
        Detect::Forecast(forecast) => Some(&forecast.on),
        Detect::Outlier(outlier) => Some(&outlier.on),
        Detect::Composite { .. } | Detect::Compound(_) => None,
    }
}

/// `_service`: the service the compared query's filter names (else the first grouped query's),
/// raw and possibly empty; `None` where Python raises or the parser gives no answer.
fn service(doc: &Monitor, parser: &dyn Parser) -> Option<Option<String>> {
    let on = detect_on(&doc.detect)?;
    let query = doc
        .queries
        .iter()
        .find(|query| query.name == on)
        .or_else(|| doc.queries.iter().find(|query| !query.group_by.is_empty()));
    let Some(query) = query else {
        return Some(None);
    };
    let conditions = wording::conditions(query.filter.as_deref(), parser)?;
    Some(wording::subject(&conditions).0)
}
