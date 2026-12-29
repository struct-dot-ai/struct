//! The card's view, as `StandardCards._view` assembles it: the A card's words for the firing, a
//! family's own words on them, the sentence the card keeps (its worst moment), the presentation's
//! note and resolved headline, and the small line's value now. And the family's own card, asked
//! for its words, chart and replies.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use struct_ql::contract::Detect;
use struct_ql::json::{object, Json};

use super::{
    card_source, evidence_of, field, is_episode, mapping_or_empty, merged, mute_of, number,
    number_or_bool, parse_at, put, resolved_reason, rollup_monitor, Card, CardFiring, CardMonitor,
    CardSource, ChartImage, CLOSED_WITH_MONITOR,
};
use crate::cards_bgh::{self, BCard};
use crate::families::{self, FamilyCard};
use crate::family::Family;
use crate::legs::{self, LegsChart, LegsFiring};
use crate::render::CardView;
use crate::rollup::{self, MemberFiring};
use crate::seams::{self, MetricDisplay, Presentation};
use crate::trend_cards::{TrendCard, TrendFiring};
use crate::wording::{self, Slots, Wording, WordingInput};
use crate::{breadth, format, mrkdwn, presentation, py, quiet, rows, shared};

/// `_facts`: the firing's `evaluation_details.facts` when it is an object. `None` for details that
/// are neither an object nor empty, where Python raises.
pub(super) fn facts_of(details: &Json) -> Option<Option<&Json>> {
    let details = mapping_or_empty(details)?;
    Some(field(details, "facts").filter(|facts| matches!(facts, Json::Object(_))))
}

/// `(view.hero or {}).get(key)`.
pub(super) fn hero_field<'v>(view: &'v CardView, key: &str) -> Option<&'v Json> {
    field(view.hero.as_deref()?, key)
}

/// `StandardCards._view`: the card for the firing as stored in `state` (`None` before it is
/// posted), recovered or not, showing `chart_file_id`. `family` and `evidence` are the opening
/// card's; a later one reads them from `state`. `None` where Python raises.
pub(super) fn card_view(
    card: &Card<'_>,
    state: Option<&Json>,
    recovered: bool,
    chart_file_id: Option<&str>,
    family: Option<&Family>,
    evidence: Option<&Json>,
) -> Option<CardView> {
    let monitor = &card.facts.monitor;
    let firing = card.firing;
    let parser = card.parser();
    let source = card_source(monitor, parser)?;
    let facts = facts_of(&firing.evaluation_details)?;
    let fact = |key: &str| facts.and_then(|facts| facts.get(key));
    let peak_number = fact("peak").and_then(number);
    let current_number = fact("current").and_then(number);
    let mut named = peak_number.or(current_number).or(firing.query_value);
    let presentation = seams::stored_presentation(&monitor.source)?;
    let display = &card.facts.metric_display;
    let peak_words;
    let mut words = facts;
    let mut by_peak = false;
    if let (Some(all), Some(peak)) = (facts, peak_number) {
        if Some(peak) != current_number {
            let changed = object(vec![
                ("current", Json::Float(peak)),
                ("operands", Json::Object(Vec::new())),
            ]);
            peak_words = merged(all, &changed);
            words = Some(&peak_words);
            by_peak = true;
        }
    }
    let mut wording = card_wording(card, source.as_ref(), words, display, presentation.as_ref())?;
    let mut used_current_fallback = false;
    if let (true, Some(_), Some(shown), Some(CardSource::Condition { doc, .. })) =
        (by_peak, facts, presentation.as_ref(), source.as_ref())
    {
        let on = quiet::detect_on(&doc.detect);
        if let Some(template) = shown.headline_for(on).filter(|text| !text.is_empty()) {
            let slots = Slots {
                doc,
                current: peak_number,
                on: on.unwrap_or(""),
                shown_unit: wording.unit.as_deref(),
                facts: words,
                group: &firing.group,
                metric_display: display,
            };
            if wording::fill_presentation_text(template, &slots)?.is_none() {
                let alt =
                    card_wording(card, source.as_ref(), facts, display, presentation.as_ref())?;
                let slots = Slots {
                    doc,
                    current: current_number,
                    on: on.unwrap_or(""),
                    shown_unit: alt.unit.as_deref(),
                    facts,
                    group: &firing.group,
                    metric_display: display,
                };
                if wording::fill_presentation_text(template, &slots)?.is_some() {
                    wording = alt;
                    named = current_number;
                    used_current_fallback = true;
                }
            }
        }
    }
    let truthy_facts = facts.filter(|facts| facts.truthy());
    let raw_current = truthy_facts
        .and_then(|facts| facts.get("current"))
        .filter(|value| number_or_bool(value).is_some());
    let current = match raw_current {
        Some(value) => number_or_bool(value),
        None => firing.query_value,
    };
    let peak = truthy_facts
        .and_then(|facts| facts.get("peak"))
        .and_then(number_or_bool);
    let (mut until, recovers) = mute_of(state);
    if until.is_some_and(|until| until <= card.now) {
        until = None;
    }
    let deprecation = deprecation_line(&card.facts.deprecation)?;
    let links = presentation
        .as_ref()
        .map(|shown| {
            shown
                .links
                .iter()
                .map(|link| (link.label.clone(), link.url.clone()))
                .collect()
        })
        .unwrap_or_default();
    let stored = families::stored_family(state.unwrap_or(&Json::Null))?;
    let family = family.cloned().or(stored);
    let own = family
        .as_ref()
        .filter(|family| family.letter != "A")
        .and_then(|family| families::family_card(Some(family)));
    let effective_evidence = evidence.cloned().unwrap_or_else(|| evidence_of(state));
    let (closed_without_clear, qualifying_recovery) =
        closure_state(card, state, family.as_ref(), &effective_evidence, recovered)?;
    let mut view = CardView::new(
        firing.id.clone(),
        monitor_url(card.ctx.site, &monitor.id),
        monitor.severity.clone(),
        monitor.name.clone(),
        firing.group.clone(),
        wording,
        recovered,
        firing.started_at,
    );
    view.ended_at = if recovered { firing.ended_at } else { None };
    view.resolved_by_hand = resolved_reason(&firing.evaluation_details)? == Some("manual");
    view.closed_without_clear = closed_without_clear;
    view.current = current;
    view.peak = peak;
    view.peak_at = truthy_facts
        .and_then(|facts| facts.get("peak_at"))
        .and_then(parse_at);
    view.mute_until = if recovered { None } else { until };
    view.mute_until_recovers = !recovered && recovers;
    view.deprecation = deprecation;
    view.links = links;
    view.chart_file_id = chart_file_id.map(str::to_string);
    view.chart_alt = format!(
        "{}: the monitored value over time against its limit",
        monitor.name
    );
    view.presentation = presentation.clone();
    view.metric_display = display.clone();
    if let (Some(own), Some(family)) = (own, &family) {
        view = own_view(card, own, family, &view, &effective_evidence)?;
    }
    let a_like = match (own, &family) {
        (Some(own), Some(family)) => !own_supports(card, own, family)?,
        _ => true,
    };
    let hold_facts_owned;
    let hold_facts = if used_current_fallback && a_like {
        let current_json = match raw_current {
            Some(value) => value.clone(),
            None => firing.query_value.map_or(Json::Null, Json::Float),
        };
        hold_facts_owned = object(vec![
            ("current", current_json),
            ("worse", fact("worse").cloned().unwrap_or(Json::Null)),
        ]);
        Some(&hold_facts_owned)
    } else {
        facts
    };
    let kind = family.as_ref().map_or("A", |family| family.letter.as_str());
    let hold_named = if a_like {
        named
    } else if view.rank.is_none() {
        view.current
    } else {
        None
    };
    view = hold(view, state, hold_facts, kind, hold_named);
    let (slot_current, slot_facts) = if view.presentation_override {
        let operands = operands_json(view.presentation_operands.as_deref().unwrap_or(&[]));
        (
            view.presentation_current,
            Some(object(vec![("operands", operands)])),
        )
    } else {
        let current = view.presentation_current.or(view.current);
        match view
            .presentation_operands
            .as_deref()
            .filter(|ops| !ops.is_empty())
        {
            Some(extra) => {
                let mut operands = match facts.and_then(|facts| facts.get("operands")) {
                    Some(Json::Object(found)) => found.clone(),
                    _ => Vec::new(),
                };
                for (name, value) in extra {
                    put(&mut operands, name, Json::Float(*value));
                }
                let base = facts.cloned().unwrap_or(Json::Object(Vec::new()));
                let with = object(vec![("operands", Json::Object(operands))]);
                (current, Some(merged(&base, &with)))
            }
            None => (current, facts.cloned()),
        }
    };
    let unit = view.wording.unit.clone();
    let group = view.group.clone();
    if let Some(shown) = presentation.as_ref() {
        if let Some(note) = shown.note.as_deref().filter(|note| !note.is_empty()) {
            let filled = slot_text(
                card,
                note,
                slot_facts.as_ref(),
                slot_current,
                unit.as_deref(),
                display,
                &group,
            )?;
            if let Some(filled) = filled {
                view.note = Some(filled);
            }
        }
        if qualifying_recovery {
            if let Some(template) = shown
                .resolved_headline
                .as_deref()
                .filter(|text| !text.is_empty())
            {
                let filled = slot_text(
                    card,
                    template,
                    slot_facts.as_ref(),
                    slot_current,
                    unit.as_deref(),
                    display,
                    &group,
                )?;
                if let Some(resolved) = filled.filter(|text| !text.is_empty()) {
                    view.wording.sentence = resolved;
                    view.wording.uses_monitor_title = false;
                }
            }
        }
    }
    view.now_text = now_text(&view, if a_like { named } else { None })?;
    Some(view)
}

/// `_wording`: the A card's words for the firing: a condition's ([`wording::condition_wording`]),
/// else a template's, named by the template, else by the monitor.
fn card_wording(
    card: &Card<'_>,
    source: Option<&CardSource>,
    facts: Option<&Json>,
    display: &MetricDisplay,
    shown: Option<&Presentation>,
) -> Option<Wording> {
    let monitor = &card.facts.monitor;
    let window = if monitor.evaluation_window_seconds == 0 {
        300
    } else {
        monitor.evaluation_window_seconds
    };
    if let Some(CardSource::Condition { doc, unit }) = source {
        let input = WordingInput {
            facts,
            fallback_value: card.firing.query_value,
            window_seconds: window,
            unit: unit.as_deref(),
            group: &card.firing.group,
            presentation: shown,
            metric_display: display,
            heading: &monitor.name,
            extra_nouns: card.ctx.extra_nouns,
        };
        return wording::condition_wording(doc, &input, card.parser());
    }
    let name = match source {
        Some(CardSource::Template { name }) if !name.is_empty() => name.as_str(),
        _ if !monitor.name.is_empty() => monitor.name.as_str(),
        _ => "Value",
    };
    wording::template_wording(
        name,
        card.firing.query_value,
        None,
        Some(&monitor.threshold),
        window,
        shown,
    )
}

/// `_closure_state`: for a closed card, whether it closed without a clear value (`stopped
/// reporting` or `no data`) and whether a real recovery was seen, which the presentation's
/// resolved headline needs. An episode's card reads its members' closes. `None` where Python
/// raises.
fn closure_state(
    card: &Card<'_>,
    state: Option<&Json>,
    family: Option<&Family>,
    evidence: &Json,
    recovered: bool,
) -> Option<(Option<String>, bool)> {
    if !recovered {
        return Some((None, false));
    }
    let firing = card.firing;
    let details = mapping_or_empty(&firing.evaluation_details)?;
    let no_data = field(details, "no_data_alert").is_some_and(Json::truthy);
    let quiet_without_clear = family.is_some_and(|family| {
        family.letter == "E"
            && ["no data", "unreadable", "every group went quiet"].contains(&family.detail.as_str())
    });
    if no_data || quiet_without_clear {
        return Some((None, false));
    }
    let members: Vec<&[(String, Json)]> = match evidence.get("members") {
        Some(Json::Array(items)) => items.iter().filter_map(Json::as_object).collect(),
        _ => Vec::new(),
    };
    if !members.is_empty() && state.is_some_and(is_episode) {
        fn closed_as<'m>(member: &&'m [(String, Json)]) -> Option<&'m str> {
            field(member, "closed_as").and_then(Json::as_str)
        }
        let without_clear = members.iter().all(|member| {
            matches!(
                closed_as(member),
                Some("stopped reporting" | "no data" | "closed")
            )
        });
        if without_clear {
            let stopped = members
                .iter()
                .any(|member| closed_as(member) == Some("stopped reporting"));
            let label = if stopped {
                "stopped reporting"
            } else {
                "no data"
            };
            return Some((Some(label.to_string()), false));
        }
        let any_recovered = members
            .iter()
            .any(|member| closed_as(member) == Some("recovered"));
        return Some((None, any_recovered));
    }
    let reason = resolved_reason(&firing.evaluation_details)?;
    if firing.state == "expired" {
        return Some((Some("stopped reporting".to_string()), false));
    }
    if reason == Some("no_data_timeout") {
        return Some((Some("no data".to_string()), false));
    }
    if reason.is_some_and(|reason| CLOSED_WITH_MONITOR.contains(&reason) || reason == "manual") {
        return Some((None, false));
    }
    Some((None, true))
}

/// `_fill_presentation_slot_text`: a presentation text (a note, a resolved headline) filled from
/// the card's facts and value: a condition's slots by [`wording::fill_presentation_text`], with a
/// compound's leaves' values and a forecast's fitted value as operands, `{value}` the share of a
/// breadth threshold; a template's `{value}` alone. `Some(None)` when a slot has no value; `None`
/// where Python raises.
fn slot_text(
    card: &Card<'_>,
    template: &str,
    facts: Option<&Json>,
    current: Option<f64>,
    unit: Option<&str>,
    display: &MetricDisplay,
    group: &[(String, Json)],
) -> Option<Option<String>> {
    let Some(doc) = shared::condition_of(&card.facts.monitor.source, card.parser())? else {
        let no_values = BTreeMap::new();
        let no_labels = BTreeMap::new();
        let format_value = |_: &str, number: f64| format::with_unit(Some(number), unit);
        let unit_of = |_: &str| unit.map(str::to_string);
        let filled = presentation::fill_headline(
            template,
            &no_values,
            current,
            &no_labels,
            &format_value,
            Some(&unit_of),
            Some(&format::number),
        )?;
        return Some(
            filled
                .filter(|text| !text.is_empty())
                .map(|text| mrkdwn::escape(&text)),
        );
    };
    let mut fill_facts: Vec<(String, Json)> = facts
        .and_then(Json::as_object)
        .map(<[_]>::to_vec)
        .unwrap_or_default();
    let mut operands: Vec<(String, Json)> = match field(&fill_facts, "operands") {
        Some(Json::Object(found)) => found.clone(),
        _ => Vec::new(),
    };
    let set_default = |operands: &mut Vec<(String, Json)>, name: &str, value: f64| {
        if field(operands, name).is_none() {
            operands.push((name.to_string(), Json::Float(value)));
        }
    };
    let on = match &doc.detect {
        Detect::Compound(compound) => {
            if let Some(Json::Array(leaves)) = field(&fill_facts, "leaves") {
                for (leaf, raw) in compound.conditions.iter().zip(leaves.iter()) {
                    if let Some(value) = raw
                        .as_object()
                        .and_then(|raw| field(raw, "value"))
                        .and_then(number)
                    {
                        set_default(&mut operands, leaf.on(), value);
                    }
                }
            }
            "value".to_string()
        }
        Detect::Threshold(threshold) if threshold.min_share_of_groups.is_some() => {
            "value".to_string()
        }
        Detect::Forecast(forecast) => {
            if let Some(current) = current {
                set_default(&mut operands, &forecast.on, current);
            }
            "value".to_string()
        }
        other => match quiet::detect_on(other) {
            Some(on) if !on.is_empty() => on.to_string(),
            _ => "value".to_string(),
        },
    };
    put(&mut fill_facts, "operands", Json::Object(operands));
    let fill_facts = Json::Object(fill_facts);
    let slots = Slots {
        doc: &doc,
        current,
        on: &on,
        shown_unit: unit,
        facts: Some(&fill_facts),
        group,
        metric_display: display,
    };
    wording::fill_presentation_text(template, &slots)
}

/// `_rank`: how bad the moment the view's sentence describes is: the family's own rank, else the
/// value its sentence names in the direction that breaches (an A card's worst value, another
/// family's current one); `None` when nothing says.
fn rank(view: &CardView, facts: Option<&Json>, kind: &str) -> Option<f64> {
    if view.rank.is_some() {
        return view.rank;
    }
    let get = |key: &str| facts.and_then(|facts| facts.get(key));
    let lower = matches!(get("worse"), Some(Json::Str(worse)) if worse == "lower");
    let keys: &[&str] = if kind == "A" {
        &["peak", "current"]
    } else {
        &["current"]
    };
    let values: Vec<f64> = keys
        .iter()
        .filter_map(|key| get(key).and_then(number))
        .map(|value| if lower { -value } else { value })
        .collect();
    py::max(&values)
}

/// `_hold`: the sentence the card keeps: the stored one (`hero`) unless this moment is worse. A
/// card whose family can't rank its moment keeps its sentence following the checks.
fn hold(
    mut view: CardView,
    state: Option<&Json>,
    facts: Option<&Json>,
    kind: &str,
    named: Option<f64>,
) -> CardView {
    let Some(rank) = rank(&view, facts, kind) else {
        return view;
    };
    let kept = match state.and_then(|state| state.get("hero")) {
        Some(Json::Object(fields)) if matches!(field(fields, "sentence"), Some(Json::Str(_))) => {
            Some(fields.as_slice())
        }
        _ => None,
    };
    let kept = kept.filter(|fields| match field(fields, "kind") {
        None => kind == "A",
        Some(Json::Str(stored)) => stored == kind,
        Some(_) => false,
    });
    let kept_rank = kept
        .and_then(|fields| field(fields, "rank"))
        .and_then(number);
    if let (Some(fields), Some(kept_rank)) = (kept, kept_rank) {
        if rank <= kept_rank {
            let text = |key: &str| match field(fields, key) {
                Some(Json::Str(text)) => Some(text.clone()),
                _ => None,
            };
            let live = std::mem::take(&mut view.wording.sentence);
            view.wording.sentence = text("sentence").unwrap_or_default();
            view.wording.parts_text = text("parts");
            view.wording.custom_detail = text("custom_detail");
            view.wording.uses_monitor_title =
                field(fields, "uses_monitor_title").is_some_and(Json::truthy);
            view.hero = Some(fields.to_vec());
            view.live_sentence = Some(live);
            return view;
        }
    }
    let mut new = vec![
        (
            "sentence".to_string(),
            Json::Str(view.wording.sentence.clone()),
        ),
        (
            "parts".to_string(),
            view.wording
                .parts_text
                .clone()
                .map_or(Json::Null, Json::Str),
        ),
        ("rank".to_string(), Json::Float(rank)),
        ("kind".to_string(), Json::Str(kind.to_string())),
        ("value".to_string(), named.map_or(Json::Null, Json::Float)),
    ];
    if let Some(detail) = view
        .wording
        .custom_detail
        .clone()
        .filter(|detail| !detail.is_empty())
    {
        new.push(("custom_detail".to_string(), Json::Str(detail)));
    }
    if view.wording.uses_monitor_title {
        new.push(("uses_monitor_title".to_string(), Json::Bool(true)));
    }
    view.hero_changed = match kept {
        Some(fields) => !py_equal(&Json::Object(new.clone()), &Json::Object(fields.to_vec())),
        None => true,
    };
    view.hero = Some(new);
    view
}

/// `_now_text`: the small line's value now (`now 72%`) when the sentence names another value; a
/// family whose sentence isn't one value offers its own, shown while the card keeps an older
/// sentence. `None` where Python raises.
fn now_text(view: &CardView, named_fallback: Option<f64>) -> Option<Option<String>> {
    let held = view
        .live_sentence
        .as_ref()
        .is_some_and(|live| *live != view.wording.sentence);
    if view.rank.is_some() {
        return Some(if held { view.now_text.clone() } else { None });
    }
    let unit = view.wording.unit.as_deref();
    let Some(current) = view.current else {
        return Some(None);
    };
    let shown = format::with_unit(Some(current), unit)?;
    let now = format!("now {shown}");
    let heading = hero_field(view, "value")
        .and_then(number)
        .or(named_fallback);
    let Some(heading) = heading else {
        return Some(held.then_some(now));
    };
    Some((shown != format::with_unit(Some(heading), unit)?).then_some(now))
}

/// Two values equal as Python compares what `json.loads` makes of them: numbers by value (`1`,
/// `1.0` and `true` are equal), objects as dicts, whatever the order of their keys.
fn py_equal(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Null, Json::Null) => true,
        (Json::Str(a), Json::Str(b)) => a == b,
        (Json::Array(a), Json::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| py_equal(a, b))
        }
        (Json::Object(a), Json::Object(b)) => {
            let keys = |fields: &[(String, Json)]| -> BTreeMap<String, Json> {
                fields.iter().cloned().collect()
            };
            let (a, b) = (keys(a), keys(b));
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| py_equal(value, other)))
        }
        (a, b) => match (number_or_bool(a), number_or_bool(b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

/// The presentation's operands, by name.
fn operands_json(operands: &[(String, f64)]) -> Json {
    let mut out = Vec::new();
    for (name, value) in operands {
        put(&mut out, name, Json::Float(*value));
    }
    Json::Object(out)
}

/// `payload.monitor_url`: the monitor's page.
fn monitor_url(site: &str, monitor_id: &str) -> String {
    format!("{}/monitors/{monitor_id}", site.trim_end_matches('/'))
}

/// The card's deprecation line, from what the model catalog says (`payload.deprecation_retirement`
/// and its caller): `Deprecated model `x` · retires 2026-10-23 (openai) · use `y``. `Some(None)`
/// when it says nothing; `None` without the model or its end-of-life date, where Python raises.
fn deprecation_line(dep: &[(String, String)]) -> Option<Option<String>> {
    if dep.is_empty() {
        return Some(None);
    }
    let get = |key: &str| {
        dep.iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let given = |key: &str| get(key).filter(|value| !value.is_empty());
    let model = get("deprecated_model")?;
    let clause = match given("eol_by_provider") {
        Some(by_provider) => format!("retiring ({by_provider})"),
        None => {
            let suffix =
                given("provider").map_or_else(String::new, |provider| format!(" ({provider})"));
            format!("retires {}{suffix}", get("eol_at")?)
        }
    };
    let retirement = match given("still_current_on") {
        Some(current) => format!("{clause}; still current on {current}"),
        None => clause,
    };
    let mut line = format!(
        "Deprecated model `{}` \u{b7} {}",
        mrkdwn::escape(model),
        mrkdwn::escape(&retirement)
    );
    if let Some(replacement) = given("replacement") {
        line.push_str(&format!(" \u{b7} use `{}`", mrkdwn::escape(replacement)));
    }
    Some(Some(line))
}

// --------------------------------------------------------------------------- a family's own card

/// The firing as the went-quiet card reads it.
pub(super) fn quiet_context<'a>(
    monitor: &'a CardMonitor,
    firing: &'a CardFiring,
) -> quiet::Context<'a> {
    quiet::Context {
        monitor: &monitor.source,
        name: &monitor.name,
        evaluation_window_seconds: monitor.evaluation_window_seconds,
        for_seconds: monitor.for_seconds,
        no_data_threshold_seconds: monitor.no_data_threshold_seconds,
        threshold: &monitor.threshold,
        state: &firing.state,
        evaluation_details: &firing.evaluation_details,
        started_at: firing.started_at,
        ended_at: firing.ended_at,
        group: &firing.group,
    }
}

/// The firing as the new-rows card reads it.
fn rows_context<'a>(card: &Card<'a>) -> rows::Context<'a> {
    let monitor = &card.facts.monitor;
    let firing = card.firing;
    rows::Context {
        monitor: &monitor.source,
        name: &monitor.name,
        evaluation_details: &firing.evaluation_details,
        started_at: firing.started_at,
        group: &firing.group,
    }
}

/// The firing as the trend cards read it.
fn trend_firing<'a>(card: &Card<'a>) -> TrendFiring<'a> {
    let monitor = &card.facts.monitor;
    let firing = card.firing;
    TrendFiring {
        monitor: &monitor.source,
        name: &monitor.name,
        severity: &monitor.severity,
        evaluation_window_seconds: monitor.evaluation_window_seconds,
        evaluation_details: &firing.evaluation_details,
        query_value: firing.query_value,
        group: &firing.group,
        started_at: firing.started_at,
    }
}

/// The firing as the legs card reads it.
fn legs_firing<'a>(card: &Card<'a>) -> LegsFiring<'a> {
    let monitor = &card.facts.monitor;
    let firing = card.firing;
    LegsFiring {
        source: &monitor.source,
        name: &monitor.name,
        severity: &monitor.severity,
        evaluation_window_seconds: monitor.evaluation_window_seconds,
        evaluation_details: &firing.evaluation_details,
        group: &firing.group,
        started_at: firing.started_at,
    }
}

/// The firing as the breadth card reads it.
fn breadth_firing<'a>(card: &Card<'a>) -> breadth::BreadthFiring<'a> {
    let monitor = &card.facts.monitor;
    let firing = card.firing;
    breadth::BreadthFiring {
        source: &monitor.source,
        name: &monitor.name,
        severity: &monitor.severity,
        evaluation_window_seconds: monitor.evaluation_window_seconds,
        evaluation_details: &firing.evaluation_details,
        query_value: firing.query_value,
        started_at: firing.started_at,
        ended_at: firing.ended_at,
    }
}

/// The firing as the roll-up's cards read their anchor.
fn member(card: &Card<'_>) -> MemberFiring {
    let firing = card.firing;
    MemberFiring {
        id: firing.id.clone(),
        state: firing.state.clone(),
        started_at: firing.started_at,
        ended_at: firing.ended_at,
        query_value: firing.query_value,
        evaluation_details: firing.evaluation_details.clone(),
        group_dimensions: firing.group.clone(),
        deprecation: card.facts.deprecation.clone(),
    }
}

/// `FamilyCard.supports`: whether the family's card takes the firing. `None` where its module
/// can't tell.
pub(super) fn own_supports(card: &Card<'_>, own: FamilyCard, family: &Family) -> Option<bool> {
    let monitor = &card.facts.monitor;
    let parser = card.parser();
    match own {
        FamilyCard::SeveralThings => {
            cards_bgh::b_supports(&rollup_monitor(monitor), family, parser)
        }
        FamilyCard::Unusual => TrendCard::Unusual.supports(&monitor.source, family, parser),
        FamilyCard::Projection => TrendCard::Projection.supports(&monitor.source, family, parser),
        FamilyCard::Quiet => quiet::supports(&quiet_context(monitor, card.firing), family, parser),
        FamilyCard::Rows => rows::supports(&rows_context(card), family, parser),
        FamilyCard::Legs => legs::legs_supports(&monitor.source, parser),
        FamilyCard::HeadsUp => rollup::heads_up_supports(&rollup_monitor(monitor), parser),
    }
}

/// `FamilyCard.view`: the family's words on `base`. `None` where its module says Python raises.
fn own_view(
    card: &Card<'_>,
    own: FamilyCard,
    family: &Family,
    base: &CardView,
    evidence: &Json,
) -> Option<CardView> {
    let monitor = &card.facts.monitor;
    let (now, zone, nouns) = (card.now, card.facts.zone.as_deref(), card.ctx.extra_nouns);
    let (parser, measure) = (card.parser(), card.ctx.measure);
    match own {
        FamilyCard::SeveralThings => match cards_bgh::b_card(family) {
            BCard::Breadth => breadth::breadth_view(&breadth_firing(card), base, nouns, parser),
            BCard::SeveralGroups => rollup::several_groups_view(
                &rollup_monitor(monitor),
                &member(card),
                base,
                evidence,
                nouns,
                parser,
            ),
        },
        FamilyCard::Unusual => {
            TrendCard::Unusual.view(&trend_firing(card), base, now, nouns, parser)
        }
        FamilyCard::Projection => {
            TrendCard::Projection.view(&trend_firing(card), base, now, nouns, parser)
        }
        FamilyCard::Quiet => {
            let quiet = quiet_context(monitor, card.firing);
            quiet::view(&quiet, family, base, evidence, now, parser)
        }
        FamilyCard::Rows => rows::view(&rows_context(card), base, evidence, zone, measure, parser),
        FamilyCard::Legs => legs::legs_view(&legs_firing(card), base, nouns, parser),
        FamilyCard::HeadsUp => rollup::heads_up_view(
            &rollup_monitor(monitor),
            &member(card),
            base,
            evidence,
            now,
            parser,
        ),
    }
}

/// `FamilyCard.chart`: the family's chart from its evidence; `Some(None)` when it draws none,
/// `None` where it raises.
pub(super) fn own_chart(
    card: &Card<'_>,
    own: FamilyCard,
    family: &Family,
    evidence: &Json,
) -> Option<Option<ChartImage>> {
    let monitor = &card.facts.monitor;
    let (now, zone, nouns) = (card.now, card.facts.zone.as_deref(), card.ctx.extra_nouns);
    let (parser, measure) = (card.parser(), card.ctx.measure);
    let fired_at = card.firing.started_at;
    Some(match own {
        FamilyCard::SeveralThings => match cards_bgh::b_card(family) {
            BCard::Breadth => {
                breadth::breadth_chart(&breadth_firing(card), evidence, now, zone, nouns, parser)?
                    .map(ChartImage::Breadth)
            }
            BCard::SeveralGroups => rollup::several_groups_chart(
                &rollup_monitor(monitor),
                fired_at,
                evidence,
                zone,
                measure,
            )?
            .map(ChartImage::Spec),
        },
        FamilyCard::Unusual => TrendCard::Unusual
            .chart(&trend_firing(card), evidence, zone, measure, parser)?
            .map(ChartImage::Spec),
        FamilyCard::Projection => TrendCard::Projection
            .chart(&trend_firing(card), evidence, zone, measure, parser)?
            .map(ChartImage::Spec),
        FamilyCard::Quiet => quiet::chart(
            &quiet_context(monitor, card.firing),
            family,
            evidence,
            now,
            zone,
            measure,
            parser,
        )?
        .map(ChartImage::Spec),
        FamilyCard::Rows => {
            rows::chart(&rows_context(card), evidence, zone, measure, parser)?.map(ChartImage::Spec)
        }
        FamilyCard::Legs => legs::legs_chart(&legs_firing(card), evidence, zone, parser, measure)?
            .map(|chart| match chart {
                LegsChart::One(spec) => ChartImage::Spec(spec),
                LegsChart::Stacked(specs) => ChartImage::Stacked(specs),
            }),
        FamilyCard::HeadsUp => {
            rollup::heads_up_chart(&rollup_monitor(monitor), fired_at, evidence, zone, measure)?
                .map(ChartImage::Spec)
        }
    })
}

/// `FamilyCard.reminder`: the family's reminder text, `Some(None)` for the shared one; `None`
/// where it raises.
pub(super) fn own_reminder(
    own: FamilyCard,
    view: &CardView,
    evidence: &Json,
    now: DateTime<Utc>,
) -> Option<Option<String>> {
    Some(match own {
        FamilyCard::SeveralThings => Some(cards_bgh::b_reminder(view, evidence, now)?),
        FamilyCard::Unusual => TrendCard::Unusual.reminder(view, evidence, now),
        FamilyCard::Projection => TrendCard::Projection.reminder(view, evidence, now),
        FamilyCard::Quiet => Some(quiet::reminder(view, now)?),
        FamilyCard::Rows => rows::reminder(),
        FamilyCard::Legs => Some(legs::legs_reminder(view, now)?),
        FamilyCard::HeadsUp => Some(rollup::heads_up_reminder(view, now)?),
    })
}

/// `FamilyCard.mute_ended`: the family's "mute ended" text, `Some(None)` for the shared one;
/// `None` where it raises.
pub(super) fn own_mute_ended(
    own: FamilyCard,
    view: &CardView,
    evidence: &Json,
    now: DateTime<Utc>,
) -> Option<Option<String>> {
    Some(match own {
        FamilyCard::SeveralThings => Some(cards_bgh::b_mute_ended(view, evidence, now)?),
        FamilyCard::Unusual => TrendCard::Unusual.mute_ended(view, evidence, now),
        FamilyCard::Projection => TrendCard::Projection.mute_ended(view, evidence, now),
        FamilyCard::Quiet => quiet::mute_ended(now),
        FamilyCard::Rows => rows::mute_ended(),
        FamilyCard::Legs => Some(legs::legs_mute_ended(view, now)),
        FamilyCard::HeadsUp => Some(rollup::heads_up_mute_ended(view, now)),
    })
}

/// `FamilyCard.worse`: whether the "worse" reply applies to the family's card.
pub(super) fn own_worse(own: FamilyCard, family: &Family) -> bool {
    match own {
        FamilyCard::SeveralThings => cards_bgh::b_worse(family),
        FamilyCard::Unusual => TrendCard::Unusual.worse(family),
        FamilyCard::Projection => TrendCard::Projection.worse(family),
        FamilyCard::Quiet => quiet::worse(family),
        FamilyCard::Rows => rows::worse(),
        FamilyCard::Legs => legs::legs_worse(),
        FamilyCard::HeadsUp => rollup::HEADS_UP_WORSE,
    }
}
