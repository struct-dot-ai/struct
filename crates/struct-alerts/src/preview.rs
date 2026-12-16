//! What a monitor's author sees before saving it: the alert card it would post, the presentation
//! lint and the presentation Struct suggests.
//!
//! - **The requirement** ([`has_required_presentation`]): a new condition monitor carries a
//!   `presentation` block with a headline (for `all` and `any`, a headline or one per leaf).
//! - **The lint** ([`lint_presentation`]): advisory warnings, never errors: a missing block, a unit
//!   written beside a slot that already formats with it, and a headline without a live value.
//! - **The suggestion** ([`suggest_presentation`]): a block that passes every check, worded for the
//!   monitor's family: new rows, an SLO's burn, a headline per leaf, how many groups breached, a
//!   service that stopped reporting or went stale, a share and what makes its part, a count, a
//!   latency, a metric's level. A suggestion that would fail a check falls back to `{value}`.
//! - **The card** ([`render_card_preview`]): its heading, sentence, small line, note and links as
//!   plain text, drawn by the families' own wording from what a check measured
//!   ([`preview_inputs_from_group_result`]) or from illustrative values. The card has no firing
//!   and no address: the preview names no host.
//!
//! Everything here is words: the document, the monitor's name, the samples, the time and what the
//! metric catalog says of its metrics come in as data. A function returns `None` where Python
//! raises, and where this crate can't tell what Python answers (a text Struct QL's parser gives no
//! answer for).

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use struct_ql::compile::decode::parse_group_key;
use struct_ql::compile::formulas::compare;
use struct_ql::contract::{
    Comparator, CompoundKind, Detect, Formula, Leaf, Monitor, Presentation as Block, Signal,
    Threshold,
};
use struct_ql::interfaces::{GroupResult, LeafEvidence};
use struct_ql::json::{object, Json};
use struct_ql::parse::{FilterNode, Value};
use struct_ql::parser::Parser;
use struct_ql::presentation::{
    check_presentation, escape_literal, DETAIL_MAX, GROUP_NOUN_MAX, HEADLINE_MAX, SUBJECT_MAX,
};
use struct_ql::time::Timestamp;

use crate::breadth::BreadthInput;
use crate::family::leaf_family;
use crate::legs::LegsInput;
use crate::lines::Part;
use crate::presentation::{find_redundant_units, has_live_value_slot};
use crate::quiet::Preview;
use crate::render::{self, CardView};
use crate::seams::{MetricDisplay, Presentation, PresentationLink};
use crate::wording::{Slots, Wording, WordingInput};
use crate::{
    breadth, format, groups, legs, projection, py, quiet, shared, units, unusual, wording,
};

/// The lint's one warning for a monitor without the presentation a new monitor needs.
pub const NO_PRESENTATION_WARNING: &str = "Condition has no presentation.headline; a presentation \
     block is required when saving a new monitor (see suggestedPresentation).";

/// Why a monitor fails the requirement: it has no presentation block.
const NO_BLOCK: &str = "presentation is required when creating a condition monitor";
/// Why a monitor of one condition fails it: its block has no headline.
const NO_HEADLINE: &str = "presentation.headline is required when creating a condition monitor";
/// Why an `all` or `any` fails it: neither a headline nor a headline for every leaf.
const NO_HEADLINES: &str = "presentation.headline (or presentation.headlines covering every leaf \
     of detect) is required when creating a condition monitor";

/// The longest headline and detail, as numbers a budget below can go under 0 with, as Python's do.
const HEADLINE: i64 = HEADLINE_MAX as i64;
const DETAIL: i64 = DETAIL_MAX as i64;
/// The longest noun a count's suggestion names, in characters.
const NOUN_MAX: i64 = 40;
/// The room a leaf's own slot (`{on}`) must leave in a headline, in characters.
const SLOT_ROOM: i64 = HEADLINE - 16;

/// `has_required_presentation`: whether `doc` meets the requirement a new condition monitor must,
/// and why not. A headline counts when it holds more than whitespace (as `str.strip` reads it); for
/// an `all` or `any`, so does a headline for every leaf, keyed by the leaf's `on`.
pub fn has_required_presentation(doc: &Monitor) -> (bool, Option<&'static str>) {
    required(&doc.detect, doc.presentation.as_ref())
}

/// [`has_required_presentation`] for `detect` with `block` as its presentation.
fn required(detect: &Detect, block: Option<&Block>) -> (bool, Option<&'static str>) {
    let Some(block) = block else {
        return (false, Some(NO_BLOCK));
    };
    let has_headline = block
        .headline
        .as_deref()
        .is_some_and(|headline| !py::strip(headline).is_empty());
    if let Detect::Compound(compound) = detect {
        let covered = !compound.conditions.is_empty()
            && compound.conditions.iter().all(|leaf| {
                headline_of(block, leaf.on()).is_some_and(|text| !py::strip(text).is_empty())
            });
        if has_headline || covered {
            return (true, None);
        }
        return (false, Some(NO_HEADLINES));
    }
    if has_headline {
        return (true, None);
    }
    (false, Some(NO_HEADLINE))
}

/// The block's headline for the leaf whose `on` is `on`.
fn headline_of<'b>(block: &'b Block, on: &str) -> Option<&'b str> {
    block
        .headlines
        .iter()
        .flatten()
        .find(|(key, _)| key == on)
        .map(|(_, text)| text.as_str())
}

/// `lint_presentation`: advisory warnings about the monitor's presentation, in Python's words and
/// order.
///
/// - Without what [`has_required_presentation`] asks for: [`NO_PRESENTATION_WARNING`] alone.
/// - For the headline, each leaf's headline, the resolved headline, the detail and the note, in
///   that order: each unit written beside a slot that already formats with it
///   ([`find_redundant_units`]), the unit written as Python's `repr` writes it. `{value}` is the
///   detect's value (the first leaf's for `all` and `any`, none for a composite); a slot naming a
///   query, trace operator or formula has its unit ([`units::output_unit`]), a metric's unit from
///   the catalog.
/// - A headline without a live value slot ([`has_live_value_slot`]), and each leaf's headline
///   without one, unless a static sentence reads better: a monitor of new rows, a heartbeat, a
///   threshold `> 0`, or one on a `max_by(severity_number, …)`.
///
/// `None` where the parser gives no answer.
pub fn lint_presentation(
    doc: &Monitor,
    metric_display: &MetricDisplay,
    parser: &dyn Parser,
) -> Option<Vec<String>> {
    let mut warnings = Vec::new();
    let (ok, _) = has_required_presentation(doc);
    let block = match &doc.presentation {
        Some(block) if ok => block,
        _ => {
            warnings.push(NO_PRESENTATION_WARNING.to_string());
            return Some(warnings);
        }
    };
    let metric_units = metric_units(doc, metric_display);
    let default_on = match &doc.detect {
        Detect::Compound(compound) => compound.conditions.first()?.on(),
        Detect::Threshold(leaf) => &leaf.on,
        Detect::Anomaly(leaf) => &leaf.on,
        Detect::Forecast(leaf) => &leaf.on,
        Detect::Outlier(leaf) => &leaf.on,
        Detect::Composite { .. } => "",
    };
    let mut templates: Vec<(String, &str, &str)> = Vec::new();
    if let Some(headline) = filled(&block.headline) {
        templates.push(("presentation.headline".to_string(), headline, default_on));
    }
    for (leaf_on, text) in block.headlines.iter().flatten() {
        templates.push((format!("presentation.headlines[{leaf_on}]"), text, leaf_on));
    }
    for (path, text) in [
        ("presentation.resolvedHeadline", &block.resolved_headline),
        ("presentation.detail", &block.detail),
        ("presentation.note", &block.note),
    ] {
        if let Some(text) = filled(text) {
            templates.push((path.to_string(), text, default_on));
        }
    }
    for (path, template, leaf_on) in &templates {
        let unit_of = |slot: &str| {
            let target = if slot == "value" { leaf_on } else { slot };
            units::output_unit(doc, target, &metric_units)
        };
        for (slot, suffix) in find_redundant_units(template, &unit_of) {
            let suffix = py::repr(&suffix);
            warnings.push(format!(
                "{path} writes {suffix} beside '{{{slot}}}', which already formats with its unit \
                 \u{2014} remove the extra {suffix} (rendered cards deduplicate it automatically)."
            ));
        }
    }
    if expects_live_slot(doc, parser)? {
        if filled(&block.headline).is_some_and(|headline| !has_live_value_slot(headline)) {
            warnings.push(
                "presentation.headline has no live value slot (such as {value}); add {value} so \
                 alerts show the measured peak instead of a static sentence."
                    .to_string(),
            );
        }
        for (leaf_on, text) in block.headlines.iter().flatten() {
            if !has_live_value_slot(text) {
                warnings.push(format!(
                    "presentation.headlines[{leaf_on}] has no live value slot (such as \
                     {{{leaf_on}}} or {{value}}); add one so alerts show the measured value."
                ));
            }
        }
    }
    Some(warnings)
}

/// A text field that holds text, as Python's truth test reads it.
fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// `_expects_live_slot`: whether a headline without `{value}` deserves a warning. Not for new rows,
/// and for a threshold not on a heartbeat, `> 0` (or `> -0`), or a query whose aggregation starts
/// `max_by(severity_number` (stripped and lower-cased, as Python reads it): those read better as a
/// plain statement. `None` where the parser gives no answer.
fn expects_live_slot(doc: &Monitor, parser: &dyn Parser) -> Option<bool> {
    if doc.mode == "each_new_row" {
        return Some(false);
    }
    if let Detect::Threshold(threshold) = &doc.detect {
        let family = leaf_family(doc, &Leaf::Threshold(threshold.clone()), parser)?;
        if family.letter == "E" && family.detail == "heartbeat" {
            return Some(false);
        }
        if threshold.op == Comparator::Gt && threshold.value == 0.0 {
            return Some(false);
        }
        if let Some(query) = doc.queries.iter().find(|query| query.name == threshold.on) {
            let aggregation = query.aggregation.as_deref().unwrap_or_default();
            if py::lower(py::strip(aggregation)).starts_with("max_by(severity_number") {
                return Some(false);
            }
        }
    }
    Some(true)
}

/// `_metric_units`: the unit the catalog gives each metric the queries read, when it gives one.
fn metric_units(doc: &Monitor, metric_display: &MetricDisplay) -> BTreeMap<String, String> {
    let mut units = BTreeMap::new();
    for metric in doc.queries.iter().filter_map(|query| query.metric.as_ref()) {
        let unit = metric_display
            .label(&metric.metric)
            .and_then(|label| label.unit.as_deref())
            .filter(|unit| !unit.is_empty());
        if let Some(unit) = unit {
            units.insert(metric.metric.clone(), unit.to_string());
        }
    }
    units
}

/// `suggest_presentation`: a presentation block for `doc` that passes every check a new monitor's
/// block must, as JSON with Python's keys in Python's order (`headline` or `headlines`, `detail`,
/// `groupNoun`, `subject`).
///
/// - The headline by family: new rows (`{value} new matching log lines from checkout`), an SLO's
///   burn (`api is burning its error budget at {burn_fast}×`), a headline per leaf of another
///   `all` or `any` (each leaf's own slot), how many groups breached (`{value} of checkout routes
///   breached the limit`), a service that stopped reporting or has had no new events, and else
///   the compared value's own words ([`suggest_leaf_headline`]).
/// - The service is the first a query's filter names (a `service.name = '…'`-like condition with
///   text), else `name`; it names the headline and is the `subject` (at most 80 characters).
/// - A grouped monitor's `groupNoun` is its keys' noun ([`groups::group_noun`], at most 40
///   characters); `extra_nouns` are the host's own nouns for group keys.
/// - A block that fails a check (a field's length, a slot that names nothing, a headline the
///   requirement misses) gives way to `{"headline": "{value}"}`, with the group noun when grouped.
///
/// `None` where the parser gives no answer.
pub fn suggest_presentation(
    doc: &Monitor,
    name: &str,
    metric_display: &MetricDisplay,
    extra_nouns: &BTreeMap<String, String>,
    parser: &dyn Parser,
) -> Option<Json> {
    let group_keys = doc_group_keys(doc);
    let service = first_service(doc, parser)?;
    let named = py::strip(name);
    let subject = Some(clean_space(service.as_deref().unwrap_or(named))).filter(|s| !s.is_empty());
    // `service or name.strip() or <fallback>`, as the sentences below name who it is.
    let who_or = |fallback: &str| -> String {
        let who = match service.as_deref() {
            Some(service) => service,
            None if !named.is_empty() => named,
            None => fallback,
        };
        clean_space(who)
    };
    let words = LeafWords {
        doc,
        name,
        group_keys: &group_keys,
        metric_display,
        parser,
    };
    let mut out = Suggestion::default();
    if doc.mode == "each_new_row" {
        const ROWS: &str = "{value} new matching log lines";
        out.headline = Some(if let Some(service) = &service {
            let prefix = "{value} new matching log lines from ";
            let who = escape_within(
                &clean_space(service),
                HEADLINE.saturating_sub(length(prefix)),
            );
            match py::rstrip(&who) {
                "" => ROWS.to_string(),
                who => format!("{prefix}{who}"),
            }
        } else if !named.is_empty() {
            let suffix = ": {value} new matching log lines";
            let who = escape_within(&clean_space(name), HEADLINE.saturating_sub(length(suffix)));
            match py::rstrip(&who) {
                "" => ROWS.to_string(),
                who => format!("{who}{suffix}"),
            }
        } else {
            ROWS.to_string()
        });
    } else if let Detect::Compound(compound) = &doc.detect {
        if legs::is_slo_burn(doc) {
            let on = compound.conditions.first()?.on();
            let suffix = format!(" is burning its error budget at {{{on}}}\u{d7}");
            out.headline = Some(if length(&suffix) < HEADLINE {
                let budget = HEADLINE.saturating_sub(length(&suffix));
                let who = escape_within(&who_or("Service"), budget);
                match py::rstrip(&who) {
                    "" => format!("Service{suffix}"),
                    who => format!("{who}{suffix}"),
                }
            } else {
                "Error budget burn reached {value}".to_string()
            });
        } else {
            let mut headlines: Vec<(String, String)> = Vec::new();
            for leaf in &compound.conditions {
                let family = leaf_family(doc, leaf, parser)?;
                let on = leaf.on();
                let slot = if length(on).saturating_add(2) <= SLOT_ROOM {
                    format!("{{{on}}}")
                } else {
                    "{value}".to_string()
                };
                let headline = if family.letter == "E" && family.detail == "heartbeat" {
                    let suffix = format!(" stopped reporting ({slot})");
                    let budget = HEADLINE.saturating_sub(length(&suffix));
                    let who = escape_within(&who_or(on), budget);
                    match py::rstrip(&who) {
                        "" => format!("Service{suffix}"),
                        who => format!("{who}{suffix}"),
                    }
                } else {
                    words.headline(on, &slot)?.0
                };
                // A dict keyed by `on`: a second leaf on the same name takes the first one's place.
                match headlines.iter_mut().find(|(key, _)| key == on) {
                    Some(entry) => entry.1 = headline,
                    None => headlines.push((on.to_string(), headline)),
                }
            }
            out.headlines = Some(headlines);
        }
    } else if let Detect::Threshold(threshold) = &doc.detect {
        if threshold.min_share_of_groups.is_some() {
            let keys = breadth::group_keys(doc)?;
            let noun = groups::group_noun(&keys, None, extra_nouns);
            let nouns = groups::plural(&noun, 2);
            let (prefix, suffix) = ("{value} of ", " breached the limit");
            let who_raw = match &service {
                Some(service) => format!("{service} {nouns}"),
                None => nouns,
            };
            let budget = HEADLINE
                .saturating_sub(length(prefix))
                .saturating_sub(length(suffix));
            let who = escape_within(&clean_space(&who_raw), budget);
            let who = match py::rstrip(&who) {
                "" => "groups",
                who => who,
            };
            out.headline = Some(format!("{prefix}{who}{suffix}"));
            out.group_noun = Some(py::slice(&noun, None, Some(GROUP_NOUN_MAX as i64)));
        } else {
            out.single_leaf(&words, Some(&Leaf::Threshold(threshold.clone())), &who_or)?;
        }
    } else {
        let leaf = match &doc.detect {
            Detect::Anomaly(leaf) => Some(Leaf::Anomaly(leaf.clone())),
            Detect::Forecast(leaf) => Some(Leaf::Forecast(leaf.clone())),
            Detect::Outlier(leaf) => Some(Leaf::Outlier(leaf.clone())),
            _ => None,
        };
        out.single_leaf(&words, leaf.as_ref(), &who_or)?;
    }
    if !group_keys.is_empty() && out.group_noun.is_none() {
        out.group_noun = Some(noun_for(&group_keys, extra_nouns));
    }
    if let Some(subject) = subject {
        out.subject = Some(py::slice(&subject, None, Some(SUBJECT_MAX as i64)));
    }
    Some(validated(doc, out, &group_keys, extra_nouns).to_json())
}

/// The group noun a suggestion names for `keys`, at most 40 characters.
fn noun_for(keys: &[String], extra_nouns: &BTreeMap<String, String>) -> String {
    py::slice(
        &groups::group_noun(keys, None, extra_nouns),
        None,
        Some(GROUP_NOUN_MAX as i64),
    )
}

/// A suggested block, its fields in the order Python's dict holds them.
#[derive(Clone, Debug, Default, PartialEq)]
struct Suggestion {
    headline: Option<String>,
    headlines: Option<Vec<(String, String)>>,
    detail: Option<String>,
    group_noun: Option<String>,
    subject: Option<String>,
}

impl Suggestion {
    /// The headline (and detail) of a monitor of one condition: a heartbeat's, a stale service's,
    /// the compared value's own words, or, for a composite (`leaf` none), the name and the value.
    fn single_leaf(
        &mut self,
        words: &LeafWords<'_>,
        leaf: Option<&Leaf>,
        who_or: &dyn Fn(&str) -> String,
    ) -> Option<()> {
        let Some(leaf) = leaf else {
            let literal = match py::strip(words.name) {
                "" => "Monitor",
                named => named,
            };
            self.headline = Some(assemble_prefix_slot_tail(
                &[],
                literal,
                " reached ",
                "{value}",
                "",
                HEADLINE,
            ));
            return Some(());
        };
        let family = leaf_family(words.doc, leaf, words.parser)?;
        let stale = |suffix: &str, fallback: &str| {
            let who = escape_within(&who_or("Service"), HEADLINE.saturating_sub(length(suffix)));
            match py::rstrip(&who) {
                "" => fallback.to_string(),
                who => format!("{who}{suffix}"),
            }
        };
        if family.letter == "E" && family.detail == "heartbeat" {
            self.headline = Some(stale(" stopped reporting", "Service stopped reporting"));
        } else if family.letter == "E" && family.detail == "freshness" {
            self.headline = Some(stale(
                " has had no new events for {value}",
                "No new events for {value}",
            ));
        } else {
            let (headline, detail) = words.headline(leaf.on(), "{value}")?;
            self.headline = Some(headline);
            self.detail = detail.filter(|detail| !detail.is_empty());
        }
        Some(())
    }

    /// The block as `PresentationModel` holds it, for the checks.
    fn to_block(&self) -> Block {
        Block {
            headline: self.headline.clone(),
            headlines: self.headlines.clone(),
            resolved_headline: None,
            detail: self.detail.clone(),
            note: None,
            links: None,
            group_noun: self.group_noun.clone(),
            subject: self.subject.clone(),
        }
    }

    /// The block as the suggestion's JSON.
    fn to_json(&self) -> Json {
        let mut items: Vec<(String, Json)> = Vec::new();
        if let Some(headline) = &self.headline {
            items.push(("headline".to_string(), Json::Str(headline.clone())));
        }
        if let Some(headlines) = &self.headlines {
            let headlines = headlines
                .iter()
                .map(|(on, text)| (on.clone(), Json::Str(text.clone())))
                .collect();
            items.push(("headlines".to_string(), Json::Object(headlines)));
        }
        for (key, text) in [
            ("detail", &self.detail),
            ("groupNoun", &self.group_noun),
            ("subject", &self.subject),
        ] {
            if let Some(text) = text {
                items.push((key.to_string(), Json::Str(text.clone())));
            }
        }
        Json::Object(items)
    }

    /// Whether each field is as long as `PresentationModel` lets it be: 1 to 160 characters for a
    /// headline, a leaf's headline and the detail, to 40 for the group noun and to 80 for the
    /// subject, and at most 4 leaves' headlines. (A leaf's headline is keyed by the leaf's `on`, a
    /// name the document already holds.)
    fn fits(&self) -> bool {
        let within = |text: &Option<String>, max: usize| {
            text.as_deref()
                .is_none_or(|text| (1..=max).contains(&py::len(text)))
        };
        within(&self.headline, HEADLINE_MAX)
            && within(&self.detail, DETAIL_MAX)
            && within(&self.group_noun, GROUP_NOUN_MAX)
            && within(&self.subject, SUBJECT_MAX)
            && self.headlines.as_deref().is_none_or(|headlines| {
                headlines.len() <= 4
                    && headlines
                        .iter()
                        .all(|(_, text)| (1..=HEADLINE_MAX).contains(&py::len(text)))
            })
    }
}

/// `_validate_suggestion`: `suggestion` when it is a block `PresentationModel` accepts, with no
/// problem [`check_presentation`] finds (its slots naming the document's values and group keys) and
/// meeting [`has_required_presentation`]; else `{"headline": "{value}"}`, with the group noun of
/// the queries' group keys when there are any.
fn validated(
    doc: &Monitor,
    suggestion: Suggestion,
    group_keys: &[String],
    extra_nouns: &BTreeMap<String, String>,
) -> Suggestion {
    if suggestion.fits() {
        let names: Vec<String> = doc.names().into_iter().map(str::to_string).collect();
        let leaf_names: Option<Vec<String>> = match &doc.detect {
            Detect::Compound(compound) => Some(
                compound
                    .conditions
                    .iter()
                    .map(|leaf| leaf.on().to_string())
                    .collect(),
            ),
            _ => None,
        };
        let block = suggestion.to_block();
        let problems = check_presentation(Some(&block), &names, group_keys, leaf_names.as_deref());
        let (ok, _) = required(&doc.detect, Some(&block));
        if ok && problems.is_empty() {
            return suggestion;
        }
    }
    Suggestion {
        headline: Some("{value}".to_string()),
        group_noun: (!group_keys.is_empty()).then(|| noun_for(group_keys, extra_nouns)),
        ..Suggestion::default()
    }
}

/// What [`suggest_leaf_headline`] words one value of a document with.
struct LeafWords<'a> {
    doc: &'a Monitor,
    name: &'a str,
    group_keys: &'a [String],
    metric_display: &'a MetricDisplay,
    parser: &'a dyn Parser,
}

/// `_suggest_leaf_headline`: the headline, and a share's detail, for the value named `leaf_on`, its
/// slot `slot` (`{value}` when `slot` is longer than a headline), each within its cap.
///
/// - A share whose part is made by one outcome ([`ratio_outcome_phrase`]) and that has no floor:
///   `{value} of checkout server spans returned 5xx`, the detail its parts (`{A} of {B} server
///   spans`). The outcome is kept whole or not used; the scope is cut to the room left, at least 4
///   characters. A one-key group slot goes first when it fits.
/// - Another formula, and a trace operator: the name (else the formula's) `reached {value}`.
/// - A metric: `checkout Request duration is at {value}`, the catalog's words else the metric's
///   name.
/// - A count: `checkout logged {value} error lines`, `had` for spans, the noun cut to 40
///   characters; without a service, a group slot first when it fits.
/// - A latency percentile: `checkout spans took {value} at p95`.
/// - Anything else: the name, else `Monitored value`, `reached {value}`.
///
/// A group slot (`{group.<key>} `) is written only for one key and only whole. `None` where the
/// parser gives no answer.
pub fn suggest_leaf_headline(
    doc: &Monitor,
    leaf_on: &str,
    name: &str,
    group_keys: &[String],
    metric_display: &MetricDisplay,
    slot: &str,
    parser: &dyn Parser,
) -> Option<(String, Option<String>)> {
    LeafWords {
        doc,
        name,
        group_keys,
        metric_display,
        parser,
    }
    .headline(leaf_on, slot)
}

impl LeafWords<'_> {
    fn headline(&self, leaf_on: &str, slot: &str) -> Option<(String, Option<String>)> {
        let doc = self.doc;
        let safe_slot = if length(slot) <= HEADLINE {
            slot
        } else {
            "{value}"
        };
        let reached = |label: &str| {
            assemble_prefix_slot_tail(self.group_keys, label, " reached ", safe_slot, "", HEADLINE)
        };
        if let Some(formula) = doc.formulas.iter().find(|formula| formula.name == leaf_on) {
            if let Some(share) = self.share(formula, safe_slot)? {
                return Some(share);
            }
            let label = match py::strip(self.name) {
                "" => formula.name.as_str(),
                named => named,
            };
            return Some((reached(label), None));
        }
        if let Some(query) = doc.queries.iter().find(|query| query.name == leaf_on) {
            let conditions = wording::conditions(query.filter.as_deref(), self.parser)?;
            let (subject, rest) = wording::subject(&conditions);
            let subject = subject.filter(|subject| !subject.is_empty());
            let scoped = |noun: &str| match &subject {
                Some(subject) => format!("{subject} {noun}"),
                None => noun.to_string(),
            };
            if let Some(metric) = &query.metric {
                let label = self.metric_display.label(&metric.metric);
                let metric_name = label
                    .and_then(|label| label.display_name.as_deref())
                    .filter(|words| !words.is_empty())
                    .unwrap_or(&metric.metric);
                let headline = assemble_prefix_slot_tail(
                    self.group_keys,
                    &scoped(metric_name),
                    " is at ",
                    safe_slot,
                    "",
                    HEADLINE,
                );
                return Some((headline, None));
            }
            let (noun, rest) = wording::noun(query, &rest);
            let aggregation = query
                .aggregation
                .as_deref()
                .filter(|aggregation| !aggregation.is_empty())
                .unwrap_or("count()");
            let aggregation = py::lower(py::strip(aggregation));
            let squeezed = aggregation.replace(' ', "");
            if squeezed == "count()" || squeezed.is_empty() {
                let (severity, _) = wording::severity_noun(query, &rest);
                let noun = severity.map_or(noun, str::to_string);
                let verb = if query.signal == Signal::Logs {
                    "logged"
                } else {
                    "had"
                };
                let clean_noun = escape_within(&clean_space(&noun), NOUN_MAX);
                let clean_noun = match py::rstrip(&clean_noun) {
                    "" => "events",
                    noun => noun,
                };
                if let Some(subject) = &subject {
                    let headline = assemble_prefix_slot_tail(
                        self.group_keys,
                        subject,
                        &format!(" {verb} "),
                        safe_slot,
                        &format!(" {clean_noun}"),
                        HEADLINE,
                    );
                    return Some((headline, None));
                }
                let tail = format!("{verb} {safe_slot} {clean_noun}");
                let prefix =
                    group_prefix_if_fits(self.group_keys, HEADLINE.saturating_sub(length(&tail)));
                if !prefix.is_empty() {
                    return Some((format!("{prefix}{tail}"), None));
                }
                let headline = format!("{safe_slot} {clean_noun}");
                return Some((py::slice(&headline, None, Some(HEADLINE)), None));
            }
            if aggregation.starts_with('p') && aggregation.contains("(duration)") {
                let percentile = aggregation
                    .split_once('(')
                    .map_or(aggregation.as_str(), |(head, _)| head);
                let headline = assemble_prefix_slot_tail(
                    self.group_keys,
                    &scoped(&noun),
                    " took ",
                    safe_slot,
                    &format!(" at {percentile}"),
                    HEADLINE,
                );
                return Some((headline, None));
            }
        }
        let label = match py::strip(self.name) {
            "" => "Monitored value",
            named => named,
        };
        Some((reached(label), None))
    }

    /// The headline and detail of a share (`analyze_ratio`) whose part one outcome makes, when it
    /// has no floor and they fit; `Some(None)` otherwise.
    fn share(
        &self,
        formula: &Formula,
        safe_slot: &str,
    ) -> Option<Option<(String, Option<String>)>> {
        let Some(ratio) = wording::analyze_ratio(self.doc, formula, self.parser)? else {
            return Some(None);
        };
        if ratio.floor.is_some() {
            return Some(None);
        }
        let Some(outcome) = ratio_outcome_phrase(&ratio.extra) else {
            return Some(None);
        };
        let (subject, rest) = wording::subject(&ratio.den_conds);
        let (noun_text, detail_noun) = match (&ratio.den.metric, ratio.is_metric) {
            (Some(metric), true) => {
                let label = self.metric_display.label(&metric.metric);
                let words = label
                    .and_then(|label| label.display_name.as_deref())
                    .filter(|words| !words.is_empty())
                    .unwrap_or(&metric.metric);
                (words.to_string(), None)
            }
            _ => {
                let (noun, _) = wording::noun(ratio.den, &rest);
                (noun.clone(), Some(noun))
            }
        };
        let scope_raw = match subject.filter(|subject| !subject.is_empty()) {
            Some(subject) => format!("{subject} {noun_text}"),
            None => noun_text,
        };
        let fixed_prefix = format!("{safe_slot} of ");
        let clean_outcome = clean_space(&outcome);
        let escaped_outcome = escape_literal(&clean_outcome, HEADLINE_MAX);
        // Never cut inside a literal value: the outcome is kept whole, or the share isn't worded.
        let whole = clean_outcome
            .chars()
            .map(|ch| if ch == '{' || ch == '}' { 2 } else { 1 })
            .fold(0_usize, usize::saturating_add);
        if py::len(&escaped_outcome) != whole {
            return Some(None);
        }
        let outcome_length = length(&escaped_outcome);
        let min_scope_need = outcome_length.saturating_add(5);
        let group_prefix = group_prefix_if_fits(
            self.group_keys,
            HEADLINE
                .saturating_sub(length(&fixed_prefix))
                .saturating_sub(min_scope_need),
        );
        let scope_budget = HEADLINE
            .saturating_sub(length(&fixed_prefix))
            .saturating_sub(length(&group_prefix))
            .saturating_sub(outcome_length)
            .saturating_sub(1);
        if scope_budget < 4 {
            return Some(None);
        }
        let escaped_scope = escape_within(&clean_space(&scope_raw), scope_budget);
        let escaped_scope = py::rstrip(&escaped_scope);
        if escaped_scope.is_empty() {
            return Some(None);
        }
        let headline = format!("{fixed_prefix}{group_prefix}{escaped_scope} {escaped_outcome}");
        let detail = budget_ratio_detail(&ratio.num.name, &ratio.den.name, detail_noun.as_deref());
        Some(Some((headline, detail)))
    }
}

/// `_ratio_outcome_phrase`: what makes a share's part, from every condition its part adds to its
/// whole, or `None`.
///
/// One condition that isn't negated reads as shorthand when it is exactly one of these (the number
/// an integer or a float, as Python's `float` reads it): `http.response.status_code` or
/// `http.status_code` `>= 500` or `> 499` is `returned 5xx`; `status = 'error'` in any case is
/// `failed`; `severity_number >= 17` or `> 16` is `logged errors`. Otherwise the conditions'
/// summary ([`wording::summary`]) as plain text, `matched http.route = '/pay'`; `None` when nothing
/// is named, or when the summary only counts the conditions (`2 conditions`).
pub fn ratio_outcome_phrase(extra: &[FilterNode]) -> Option<String> {
    if extra.is_empty() {
        return None;
    }
    if let [FilterNode::Cmp {
        key,
        op,
        value,
        negated: false,
    }] = extra
    {
        // The filter's parser reads at most 64 characters of a number, so `float` never overflows.
        let number = match value {
            Value::Int(number) => Some(number.to_f64()),
            Value::Float(number) => Some(*number),
            Value::Str(_) | Value::Bool(_) => None,
        };
        let either = |at_least: f64, over: f64| {
            number.is_some_and(|number| {
                (op == ">=" && number == at_least) || (op == ">" && number == over)
            })
        };
        if (key == "http.response.status_code" || key == "http.status_code") && either(500.0, 499.0)
        {
            return Some("returned 5xx".to_string());
        }
        if key == "status" && op == "=" && py::lower(&value.py_str()) == "error" {
            return Some("failed".to_string());
        }
        if key == "severity_number" && either(17.0, 16.0) {
            return Some("logged errors".to_string());
        }
    }
    let summary = wording::summary(extra, "")?;
    if wording::is_counted_summary(&summary) {
        return None;
    }
    let plain = unescape_slack(&summary);
    match py::strip(plain.trim_matches('`')) {
        "" => None,
        plain => Some(format!("matched {plain}")),
    }
}

/// Python's `html.unescape` of text [`crate::mrkdwn::escape`] wrote: each `&amp;`, `&lt;` and
/// `&gt;` back to its character. Every `&` of escaped text starts one of the three, so this is the
/// whole of what `html.unescape` does to it.
fn unescape_slack(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let (character, entity) = [("&", "&amp;"), ("<", "&lt;"), (">", "&gt;")]
            .into_iter()
            .find(|(_, entity)| from.starts_with(entity))
            .unwrap_or(("&", "&"));
        out.push_str(character);
        rest = from.get(entity.len()..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// `_budget_ratio_detail`: a share's detail, `{num} of {den}` and the noun counted, cleaned of
/// extra whitespace and cut to the 160 characters a detail holds; without the noun when none fits
/// or none is given. `None` when the two slots alone are longer than a detail.
pub fn budget_ratio_detail(num_name: &str, den_name: &str, noun: Option<&str>) -> Option<String> {
    let base = format!("{{{num_name}}} of {{{den_name}}}");
    if length(&base) > DETAIL {
        return None;
    }
    if let Some(noun) = noun.filter(|noun| !noun.is_empty()) {
        let budget = DETAIL.saturating_sub(length(&base)).saturating_sub(1);
        let clean_noun = escape_within(&clean_space(noun), budget);
        let clean_noun = py::rstrip(&clean_noun);
        if !clean_noun.is_empty() {
            return Some(format!("{base} {clean_noun}"));
        }
    }
    Some(base)
}

/// `_assemble_prefix_slot_tail`: `literal` between a one-key group slot and the fixed text around
/// the value's slot, within `limit` characters: `{value}` alone when the fixed text doesn't fit;
/// the group slot only when it fits whole; and `literal`, its whitespace cleaned and its braces
/// escaped, cut to the room left (never inside an escaped brace). Whitespace at either end is
/// stripped. A limit of 0 or less leaves room for nothing, as Python's does.
pub fn assemble_prefix_slot_tail(
    group_keys: &[String],
    literal: &str,
    before_slot: &str,
    slot: &str,
    after_slot: &str,
    limit: i64,
) -> String {
    let fixed = length(before_slot)
        .saturating_add(length(slot))
        .saturating_add(length(after_slot));
    if fixed > limit {
        return "{value}".to_string();
    }
    // `limit - fixed` can't overflow from here: `fixed` is between 0 and `limit`.
    let group_prefix = group_prefix_if_fits(group_keys, limit.saturating_sub(fixed));
    let budget = limit
        .saturating_sub(fixed)
        .saturating_sub(length(&group_prefix));
    let escaped = escape_within(&clean_space(literal), budget);
    let escaped = py::rstrip(&escaped);
    py::strip(&format!(
        "{group_prefix}{escaped}{before_slot}{slot}{after_slot}"
    ))
    .to_string()
}

/// `_group_prefix_if_fits`: `{group.<key>} ` for a single group key, when it fits in `remaining`
/// characters; else nothing.
fn group_prefix_if_fits(group_keys: &[String], remaining: i64) -> String {
    let [key] = group_keys else {
        return String::new();
    };
    let prefix = format!("{{group.{key}}} ");
    if length(&prefix) <= remaining {
        prefix
    } else {
        String::new()
    }
}

/// `_clean_space`: `text`'s words, as `str.split` finds them, joined by one space.
fn clean_space(text: &str) -> String {
    py::split(text).join(" ")
}

/// `_doc_group_keys`: every query's group keys, in order, each once.
fn doc_group_keys(doc: &Monitor) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for key in doc.queries.iter().flat_map(|query| &query.group_by) {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

/// `_first_service`: the first service a query's filter names ([`wording::subject`]) with any text;
/// `Some(None)` when none does. `None` where the parser gives no answer.
fn first_service(doc: &Monitor, parser: &dyn Parser) -> Option<Option<String>> {
    for query in &doc.queries {
        let conditions = wording::conditions(query.filter.as_deref(), parser)?;
        if let (Some(service), _) = wording::subject(&conditions) {
            if !service.is_empty() {
                return Some(Some(service));
            }
        }
    }
    Some(None)
}

/// `escape_literal(text, max_length)` for a budget that may be 0 or less, which leaves no text, as
/// Python's does.
fn escape_within(text: &str, max_length: i64) -> String {
    usize::try_from(max_length).map_or_else(|_| String::new(), |max| escape_literal(text, max))
}

/// `len(text)`, in characters, as a number a budget can go under 0 with.
fn length(text: &str) -> i64 {
    i64::try_from(py::len(text)).unwrap_or(i64::MAX)
}

// ---------------------------------------------------------------------------------------- the card

/// When a preview is drawn without a sample's time: 2026-01-01 15:15 UTC (Python's
/// `datetime(2026, 1, 1, 15, 15, tzinfo=timezone.utc)`), in seconds since the epoch.
const SAMPLE_NOW_SECONDS: i64 = 1_767_280_500;
/// How long after the preview's time an illustrative forecast reaches its limit.
const SAMPLE_CROSSING: TimeDelta = TimeDelta::hours(2);
/// The last year Python's `datetime` holds.
const LAST_YEAR: i32 = 9999;

/// A preview uses [`preview_inputs_from_group_result`] or a value and group from its points.
/// [`PreviewSample::default`] uses illustrative values when no measurement is available.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewSample {
    /// `sample_value`: the value compared.
    pub value: Option<f64>,
    /// `sample_operands`: each query's and formula's value, by name. Some, even empty, says the
    /// check measured them; a value that is none or not finite is passed over.
    pub operands: Option<Vec<(String, Option<f64>)>>,
    /// `sample_leaves`: what each leaf of the detect saw, each an object's items: its `fires` and
    /// `value`, an anomaly's band (`center`, `low`, `high`, `outside`, `counted`), a forecast's
    /// line (`fitted_now`, `slope_per_hour`, `horizon_seconds`, `crossing_at`).
    pub leaves: Option<Vec<Vec<(String, Json)>>>,
    /// `sample_breadth`: an object's items: how many groups are past the line, of how many
    /// (`breaching`, `considered`), and the worst of them (`worst`).
    pub breadth: Option<Vec<(String, Json)>>,
    /// `sample_group`: the group the card is drawn for. None, or no key, draws each of the
    /// document's group keys as `<key>`.
    pub group: Option<Vec<(String, String)>>,
    /// `now`: when the check ran, the card's `since`; none is 2026-01-01 15:15 UTC.
    pub now: Option<DateTime<Utc>>,
}

/// What [`render_card_preview`] is told besides the monitor's document.
#[derive(Clone, Copy, Debug)]
pub struct PreviewInput<'a> {
    /// The monitor's name, raw, or empty text.
    pub name: &'a str,
    /// The level the card is drawn at: `critical`, `warning` (Python's default), `info`, or
    /// another, which the card names as it is.
    pub severity: &'a str,
    /// What a check measured, if anything.
    pub sample: &'a PreviewSample,
    /// The monitor's evaluation window in seconds. None or 0 reads the document's: its window, else
    /// its longest query window, else 300.
    pub window_seconds: Option<i64>,
    /// What the metric catalog says of the metrics the monitor reads, as the host read it.
    pub metric_display: &'a MetricDisplay,
    /// Nouns for group keys of the host's own, as [`groups::group_noun`] takes them.
    pub extra_nouns: &'a BTreeMap<String, String>,
}

/// `CardPreview`: what the card says, as plain text (Slack's escapes undone as `html.unescape`
/// undoes them, a date token as its fallback text, the heading without its bold markers), with the
/// lint's warnings and, for a monitor without the presentation a new monitor needs, the block
/// Struct suggests.
#[derive(Clone, Debug, PartialEq)]
pub struct CardPreview {
    /// The level and the monitor's name: `Warning · checkout errors`.
    pub heading: String,
    /// The card's bold sentence.
    pub headline: String,
    /// The small line under the sentence.
    pub byline: String,
    /// The presentation's note, filled; none when there is none or it fills to no text.
    pub note: Option<String>,
    /// The presentation's link buttons.
    pub links: Vec<PresentationLink>,
    /// [`lint_presentation`]'s warnings.
    pub warnings: Vec<String>,
    /// [`suggest_presentation`]'s block, for a monitor that fails [`has_required_presentation`].
    pub suggested_presentation: Option<Json>,
}

impl CardPreview {
    /// `CardPreview.to_dict()`: `heading`, `headline`, `byline` and `warnings`, then `note`,
    /// `links` (each a `label` and a `url`) and `suggestedPresentation` when there are any.
    pub fn to_json(&self) -> Json {
        let mut items = vec![
            ("heading".to_string(), Json::Str(self.heading.clone())),
            ("headline".to_string(), Json::Str(self.headline.clone())),
            ("byline".to_string(), Json::Str(self.byline.clone())),
            (
                "warnings".to_string(),
                Json::Array(self.warnings.iter().cloned().map(Json::Str).collect()),
            ),
        ];
        if let Some(note) = self.note.as_ref().filter(|note| !note.is_empty()) {
            items.push(("note".to_string(), Json::Str(note.clone())));
        }
        if !self.links.is_empty() {
            let links = self.links.iter().map(|link| {
                object(vec![
                    ("label", Json::Str(link.label.clone())),
                    ("url", Json::Str(link.url.clone())),
                ])
            });
            items.push(("links".to_string(), Json::Array(links.collect())));
        }
        if let Some(block) = &self.suggested_presentation {
            items.push(("suggestedPresentation".to_string(), block.clone()));
        }
        Json::Object(items)
    }
}

/// `render_card_preview`: the alert card a monitor would post, drawn with the real wording and
/// layout rules from what a check measured, or from illustrative values where it measured nothing.
///
/// - **New rows** (`each_new_row`): the presentation's headline filled with the count (3 without a
///   sample), else `3 new log lines from checkout`, the window on the small line.
/// - **`all` and `any`**: [`legs::legs_wording`] over each leaf's sample when the sample has one
///   per leaf, else over the measured operands (a threshold leaf fires when its value passes it),
///   else over illustrative values (the first leaf fires, every leaf of an `all`).
/// - **How many groups** (`minShareOfGroups`): [`breadth::breadth_wording`]; without a sample, the
///   share just past the line and 4 of 10 groups.
/// - **An anomaly** and **a forecast**: [`unusual::anomaly_words`] and
///   [`projection::forecast_words`]; without a sample, a band of 70 to 130 left 13 of 15 minutes,
///   and a line at 85% of the limit that reaches it in two hours.
/// - **A threshold**: [`quiet::preview_wording`] for a heartbeat or freshness monitor, else
///   [`wording::condition_wording`]; without a sample, a value past the limit.
/// - **Anything else** (an outlier, a composite): the monitor's title and the value (1 without a
///   sample).
///
/// The presentation's note is filled from the same values. The card is drawn as a firing's would be
/// ([`render::heading`], [`render::small_line`]) but carries no firing and no address: nothing in
/// the preview names a host or links anywhere but the presentation's own links.
///
/// Returns `None` on a rendering error or when the parser gives no answer.
pub fn render_card_preview(
    doc: &Monitor,
    input: &PreviewInput<'_>,
    parser: &dyn Parser,
) -> Option<CardPreview> {
    let warnings = lint_presentation(doc, input.metric_display, parser)?;
    let suggested_presentation = match has_required_presentation(doc) {
        (true, _) => None,
        (false, _) => Some(suggest_presentation(
            doc,
            input.name,
            input.metric_display,
            input.extra_nouns,
            parser,
        )?),
    };
    let view = preview_card_view(doc, input, parser)?;
    let byline = unescape_html(&shown_dates(&render::small_line(&view)?));
    let heading = unescape_html(&render::heading(&view).replace('*', ""));
    Some(CardPreview {
        heading,
        headline: unescape_html(&view.wording.sentence),
        byline,
        note: view
            .note
            .as_deref()
            .filter(|note| !note.is_empty())
            .map(unescape_html),
        links: view
            .presentation
            .as_ref()
            .map(|block| block.links.clone())
            .unwrap_or_default(),
        warnings,
        suggested_presentation,
    })
}

/// The card [`render_card_preview`] describes, as [`render::render`] renders it, for a host that
/// shows the card itself. It has no firing id and no address (both empty): the preview's words
/// never read them, and a host that renders the card sets its own.
pub fn preview_card_view(
    doc: &Monitor,
    input: &PreviewInput<'_>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let sample = input.sample;
    let now = match sample.now {
        Some(now) => now,
        None => DateTime::from_timestamp(SAMPLE_NOW_SECONDS, 0)?,
    };
    let window = match input.window_seconds {
        Some(seconds) if seconds != 0 => seconds,
        _ => doc_window_seconds(doc),
    };
    let presentation = match &doc.presentation {
        Some(_) => doc
            .dump()
            .get("presentation")
            .and_then(Presentation::from_json),
        None => None,
    };
    let group: Vec<(String, Json)> =
        match sample.group.as_deref().filter(|group| !group.is_empty()) {
            Some(group) => as_dict(group),
            None => doc_group_keys(doc)
                .into_iter()
                .map(|key| {
                    let placeholder = format!("<{key}>");
                    (key, placeholder)
                })
                .collect(),
        }
        .into_iter()
        .map(|(key, value)| (key, Json::Str(value)))
        .collect();
    let metric_units = metric_units(doc, input.metric_display);
    let unit_of = |name: &str| units::output_unit(doc, name, &metric_units);
    let measured_operands = sample.operands.is_some();
    let measured = sample.value.is_some() || measured_operands || sample.leaves.is_some();
    let mut operands = Operands::default();
    if let Some(given) = &sample.operands {
        for (name, value) in given {
            if let Some(value) = value.filter(|value| value.is_finite()) {
                operands.set(name, value);
            }
        }
    } else if !measured {
        for query in &doc.queries {
            let value = if query.aggregation.as_deref() == Some("p95(duration)") {
                1500.0
            } else {
                12.0
            };
            operands.set_default(&query.name, value);
        }
        for formula in &doc.formulas {
            operands.set_default(&formula.name, 12.5);
        }
    }
    let display_name = match py::strip(input.name) {
        "" => "Monitor",
        name => name,
    };
    let since = Part::shown_as(
        format!("since{}{}", format::NBSP, format::clock(now)),
        0,
        format!("since {}", format::clock_text(now)),
    );
    let metric_display = input.metric_display;
    let block = presentation.as_ref();
    let mut small_parts: Option<Vec<Option<Part>>> = None;
    let (facts, wording, current) = if doc.mode == "each_new_row" {
        let value = sample.value.unwrap_or(3.0);
        let on = detect_on(&doc.detect)
            .filter(|on| !on.is_empty())
            .or(doc.queries.first().map(|query| query.name.as_str()))
            .unwrap_or("");
        if !on.is_empty() {
            operands.set_default(on, value);
        }
        let facts = object(vec![
            ("current", Json::Float(value)),
            ("operands", operands.to_json()),
        ]);
        let slots = Slots {
            doc,
            current: Some(value),
            on,
            shown_unit: Some("{count}"),
            facts: Some(&facts),
            group: &group,
            metric_display,
        };
        let sentence = match block.and_then(|block| filled(&block.headline)) {
            Some(headline) => match wording::fill_presentation_text(headline, &slots)? {
                Some(sentence) if !sentence.is_empty() => sentence,
                _ => format!("{} new log lines", py::int_text(value)?),
            },
            None => match first_service(doc, parser)? {
                Some(service) => format!("{} new log lines from {service}", py::int_text(value)?),
                None => format!("{} new log lines", py::int_text(value)?),
            },
        };
        let custom_detail = match block.and_then(|block| filled(&block.detail)) {
            Some(detail) => wording::fill_presentation_text(detail, &slots)?,
            None => None,
        };
        let mut wording = Wording::new(
            sentence,
            Some("{count}".to_string()),
            None,
            Some(format::window(window)),
            None,
        );
        wording.custom_detail = custom_detail;
        (facts, wording, Some(value))
    } else if let Detect::Compound(compound) = &doc.detect {
        let leaves = sample
            .leaves
            .as_ref()
            .filter(|leaves| leaves.len() == compound.conditions.len());
        let measured_legs = measured_operands
            && compound
                .conditions
                .iter()
                .any(|leaf| operands.contains(leaf.on()));
        let mut leaf_facts = Vec::new();
        let mut first: Option<Option<f64>> = None;
        for (index, leaf) in compound.conditions.iter().enumerate() {
            let on = leaf.on();
            let (facts, value) = if let Some(leaves) = leaves {
                let given = as_dict(leaves.get(index)?);
                let value = finite_number(field(&given, "value")).or_else(|| operands.get(on));
                let fires = field(&given, "fires").is_some_and(Json::truthy);
                let facts = merged(
                    given,
                    vec![
                        ("on".to_string(), Json::Str(on.to_string())),
                        ("fires".to_string(), Json::Bool(fires)),
                        ("value".to_string(), number_or_null(value)),
                    ],
                );
                if let Some(value) = value {
                    operands.set_default(on, value);
                }
                (Json::Object(facts), value)
            } else if measured_legs {
                let value = operands.get(on);
                let fires = match (leaf, value) {
                    (Leaf::Threshold(threshold), Some(_)) => {
                        compare(value, threshold.op, threshold.value)
                    }
                    _ => false,
                };
                (leg_facts(on, fires, value), value)
            } else {
                let value = match (index, sample.value) {
                    (0, Some(value)) => value,
                    _ => sample_value_for_leaf(leaf)?,
                };
                operands.set(on, value);
                let fires = index == 0 || compound.kind == CompoundKind::All;
                (leg_facts(on, fires, Some(value)), Some(value))
            };
            first.get_or_insert(value);
            leaf_facts.push(facts);
        }
        let current = first.unwrap_or(sample.value);
        let facts = object(vec![
            ("leaves", Json::Array(leaf_facts)),
            ("operands", operands.to_json()),
            ("current", number_or_null(current)),
        ]);
        let legs_input = LegsInput {
            facts: Some(&facts),
            window_seconds: window,
            group: &group,
            metric_display,
            heading: input.name,
            extra_nouns: input.extra_nouns,
        };
        let (wording, _) = legs::legs_wording(doc, &legs_input, block, parser)?;
        small_parts = Some(vec![
            Some(since),
            Some(Part::new(text_or_empty(&wording.custom_detail), 0)),
            Some(Part::new(text_or_empty(&wording.limit_text), 1)),
            Some(Part::new(text_or_empty(&wording.parts_text), 1)),
            Some(Part::new(text_or_empty(&wording.detail_text), 2)),
            Some(Part::new(text_or_empty(&wording.window_text), 3)),
        ]);
        (facts, wording, current)
    } else if let Detect::Threshold(Threshold {
        on,
        min_share_of_groups: Some(min_share),
        ..
    }) = &doc.detect
    {
        let share = match sample.value {
            Some(value) => value,
            None => {
                let share = min_share + 0.1;
                if share < 1.0 {
                    share
                } else {
                    1.0
                }
            }
        };
        let breadth_facts = match (&sample.breadth, sample.value) {
            (Some(breadth), _) => Json::Object(as_dict(breadth)),
            (None, None) => object(vec![
                ("breaching", Json::Int(4)),
                ("considered", Json::Int(10)),
                ("worst", Json::Array(Vec::new())),
            ]),
            (None, Some(_)) => Json::Object(Vec::new()),
        };
        let facts = object(vec![
            ("current", Json::Float(share)),
            ("operands", operands.to_json()),
            ("breadth", breadth_facts),
        ]);
        let unit = unit_of(on);
        let breadth_input = BreadthInput {
            facts: Some(&facts),
            fallback_value: Some(share),
            window_seconds: window,
            unit: unit.as_deref(),
            presentation: block,
            metric_display,
            extra_nouns: input.extra_nouns,
        };
        let wording = breadth::breadth_wording(doc, &breadth_input, parser)?;
        small_parts = Some(vec![
            Some(since),
            Some(Part::new(text_or_empty(&wording.custom_detail), 0)),
            Some(Part::new(text_or_empty(&wording.limit_text), 1)),
            Some(Part::new(text_or_empty(&wording.parts_text), 2)),
            Some(Part::new(text_or_empty(&wording.detail_text), 3)),
            Some(Part::new(text_or_empty(&wording.window_text), 4)),
        ]);
        (facts, wording, Some(share))
    } else if let Detect::Anomaly(anomaly) = &doc.detect {
        let first = first_leaf(sample);
        let value = finite_number(field(&first, "value"))
            .or(sample.value)
            .unwrap_or(250.0);
        if measured_operands {
            operands.set_default(&anomaly.on, value);
        } else {
            operands.set(&anomaly.on, value);
        }
        let mut leaf = vec![
            ("kind".to_string(), Json::Str("anomaly".to_string())),
            ("value".to_string(), Json::Float(value)),
        ];
        if measured {
            leaf = merged(leaf, first);
        } else {
            leaf.extend([
                ("center".to_string(), Json::Float(100.0)),
                ("low".to_string(), Json::Float(70.0)),
                ("high".to_string(), Json::Float(130.0)),
                ("outside".to_string(), Json::Int(13)),
                ("counted".to_string(), Json::Int(15)),
            ]);
        }
        let facts = object(vec![
            ("current", Json::Float(value)),
            ("operands", operands.to_json()),
            ("leaves", Json::Array(vec![Json::Object(leaf)])),
        ]);
        let unit = unit_of(&anomaly.on);
        let words_input = WordingInput {
            facts: Some(&facts),
            fallback_value: Some(value),
            window_seconds: window,
            unit: unit.as_deref(),
            group: &group,
            presentation: block,
            metric_display,
            heading: input.name,
            extra_nouns: input.extra_nouns,
        };
        let words = unusual::anomaly_words(doc, &words_input, parser)?;
        small_parts = Some(family_parts(since, &words));
        (facts, words.wording, words.current)
    } else if let Detect::Forecast(forecast) = &doc.detect {
        let first = first_leaf(sample);
        let value = if measured {
            finite_number(field(&first, "fitted_now")).or(sample.value)
        } else {
            Some(py::round(forecast.value * 0.85, 4)?)
        };
        if let Some(value) = value {
            if measured_operands {
                operands.set_default(&forecast.on, value);
            } else {
                operands.set(&forecast.on, value);
            }
        }
        let horizon = Json::Int(i128::from(forecast.horizon.seconds()));
        let leaf = if measured {
            let mut leaf = merged(
                vec![
                    ("kind".to_string(), Json::Str("forecast".to_string())),
                    ("horizon_seconds".to_string(), horizon),
                ],
                first,
            );
            if let Some(value) = value {
                if field(&leaf, "fitted_now").is_none() {
                    leaf.push(("fitted_now".to_string(), Json::Float(value)));
                }
            }
            leaf
        } else {
            let scaled = forecast.value.abs() * 0.1;
            let slope = py::round(if scaled > 1.0 { scaled } else { 1.0 }, 4)?;
            let crossing = now.checked_add_signed(SAMPLE_CROSSING)?;
            if crossing.year() > LAST_YEAR {
                return None;
            }
            vec![
                ("kind".to_string(), Json::Str("forecast".to_string())),
                ("fitted_now".to_string(), number_or_null(value)),
                ("slope_per_hour".to_string(), Json::Float(slope)),
                ("crossing_at".to_string(), Json::Str(shared::iso(crossing))),
                ("horizon_seconds".to_string(), horizon),
            ]
        };
        let facts = object(vec![
            ("current", number_or_null(sample.value.or(value))),
            ("operands", operands.to_json()),
            ("leaves", Json::Array(vec![Json::Object(leaf)])),
        ]);
        let unit = unit_of(&forecast.on);
        let words_input = WordingInput {
            facts: Some(&facts),
            fallback_value: None,
            window_seconds: window,
            unit: unit.as_deref(),
            group: &group,
            presentation: block,
            metric_display,
            heading: input.name,
            extra_nouns: input.extra_nouns,
        };
        let words = projection::forecast_words(doc, &words_input, now, parser)?;
        small_parts = Some(family_parts(since, &words));
        (facts, words.wording, words.current)
    } else if let Detect::Threshold(threshold) = &doc.detect {
        let family = leaf_family(doc, &Leaf::Threshold(threshold.clone()), parser)?;
        let mut value = sample.value;
        if value.is_none() && measured_operands {
            value = operands.get(&threshold.on);
        }
        if value.is_none() && !measured {
            value = Some(sample_value_for_leaf(&Leaf::Threshold(threshold.clone()))?);
        }
        if let Some(value) = value {
            operands.set_default(&threshold.on, value);
        }
        let facts = object(vec![
            ("current", number_or_null(value)),
            ("operands", operands.to_json()),
        ]);
        let unit = unit_of(&threshold.on);
        let wording = if family.letter == "E"
            && (family.detail == "heartbeat" || family.detail == "freshness")
        {
            let quiet_input = Preview {
                detail: &family.detail,
                current: value,
                facts: Some(&facts),
                window_seconds: window,
                unit: unit.as_deref(),
                group: &group,
                presentation: block,
                metric_display,
                heading: input.name,
                now: sample.now,
            };
            let (wording, parts) = quiet::preview_wording(doc, &quiet_input, parser)?;
            small_parts = Some(parts);
            wording
        } else {
            let words_input = WordingInput {
                facts: Some(&facts),
                fallback_value: value,
                window_seconds: window,
                unit: unit.as_deref(),
                group: &group,
                presentation: block,
                metric_display,
                heading: input.name,
                extra_nouns: input.extra_nouns,
            };
            wording::condition_wording(doc, &words_input, parser)?
        };
        (facts, wording, value)
    } else {
        let value = sample.value.unwrap_or(1.0);
        let facts = object(vec![
            ("current", Json::Float(value)),
            ("operands", operands.to_json()),
        ]);
        let mut wording = Wording::new(
            format!("{display_name} \u{2014} {}", format::number(value)?),
            None,
            None,
            Some(format::window(window)),
            None,
        );
        wording.uses_monitor_title = !py::strip(input.name).is_empty();
        (facts, wording, Some(value))
    };
    let note = match block.and_then(|block| filled(&block.note)) {
        Some(note) => {
            let whole = match &doc.detect {
                Detect::Compound(_) | Detect::Forecast(_) => true,
                Detect::Threshold(threshold) => threshold.min_share_of_groups.is_some(),
                _ => false,
            };
            let on = match detect_on(&doc.detect) {
                Some(on) if !whole && !on.is_empty() => on,
                _ => "value",
            };
            let slots = Slots {
                doc,
                current,
                on,
                shown_unit: wording.unit.as_deref(),
                facts: Some(&facts),
                group: &group,
                metric_display,
            };
            wording::fill_presentation_text(note, &slots)?
        }
        None => None,
    };
    let links: Vec<(String, String)> = block
        .map(|block| {
            let links = block.links.iter();
            links
                .map(|link| (link.label.clone(), link.url.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut view = CardView::new(
        String::new(),
        String::new(),
        input.severity,
        display_name,
        group,
        wording,
        false,
        now,
    );
    view.small_parts = small_parts;
    view.note = note;
    view.links = links;
    view.presentation = presentation;
    view.metric_display = metric_display.clone();
    Some(view)
}

/// `_doc_window_seconds`: the document's window, else its longest query window, else 300.
fn doc_window_seconds(doc: &Monitor) -> i64 {
    if let Some(window) = &doc.window {
        return window.seconds();
    }
    let windows = doc.queries.iter().filter_map(|query| query.window.as_ref());
    windows.map(|window| window.seconds()).max().unwrap_or(300)
}

/// The query or formula a detect of one leaf compares; none for `all`, `any` and a composite.
fn detect_on(detect: &Detect) -> Option<&str> {
    match detect {
        Detect::Threshold(leaf) => Some(&leaf.on),
        Detect::Anomaly(leaf) => Some(&leaf.on),
        Detect::Forecast(leaf) => Some(&leaf.on),
        Detect::Outlier(leaf) => Some(&leaf.on),
        Detect::Compound(_) | Detect::Composite { .. } => None,
    }
}

/// `_sample_value_for_leaf`: an illustrative value for a leaf without a sample: for a threshold or
/// a forecast, past its limit (half of a limit over 1 below it, 0 below a limit of 1 or less; a
/// quarter over a limit above it, 3 above a limit of 0), else 42. `None` where `round` overflows.
fn sample_value_for_leaf(leaf: &Leaf) -> Option<f64> {
    let (op, limit) = match leaf {
        Leaf::Threshold(threshold) => (threshold.op, threshold.value),
        Leaf::Forecast(forecast) => (forecast.op, forecast.value),
        Leaf::Anomaly(_) | Leaf::Outlier(_) => return Some(42.0),
    };
    if matches!(op, Comparator::Lt | Comparator::Le) {
        return if limit <= 1.0 {
            Some(0.0)
        } else {
            py::round(limit * 0.5, 4)
        };
    }
    if limit == 0.0 {
        return Some(3.0);
    }
    py::round(limit * 1.25, 4)
}

/// `_finite_number`: an integer or a float, not `true` or `false`, as a finite float.
fn finite_number(value: Option<&Json>) -> Option<f64> {
    let number = match value? {
        Json::Int(int) => *int as f64,
        Json::Float(float) => *float,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// A float, or `null` for none.
fn number_or_null(value: Option<f64>) -> Json {
    value.map_or(Json::Null, Json::Float)
}

/// `text or ""`.
fn text_or_empty(text: &Option<String>) -> String {
    text.clone().unwrap_or_default()
}

/// A leg's facts as Python writes them without a sample of the leg: its `on`, `fires` and `value`.
fn leg_facts(on: &str, fires: bool, value: Option<f64>) -> Json {
    object(vec![
        ("on", Json::Str(on.to_string())),
        ("fires", Json::Bool(fires)),
        ("value", number_or_null(value)),
    ])
}

/// `dict(sample_leaves[0]) if sample_leaves else {}`.
fn first_leaf(sample: &PreviewSample) -> Vec<(String, Json)> {
    let first = sample.leaves.as_ref().and_then(|leaves| leaves.first());
    first.map(|leaf| as_dict(leaf)).unwrap_or_default()
}

/// An anomaly's or forecast's small line: `since`, the custom detail, the family's parts, then the
/// formula's expression.
fn family_parts(since: Part, words: &unusual::Words) -> Vec<Option<Part>> {
    let mut parts = vec![
        Some(since),
        Some(Part::new(text_or_empty(&words.wording.custom_detail), 0)),
    ];
    parts.extend(words.parts.iter().cloned());
    parts.push(Some(Part::new(
        text_or_empty(&words.wording.detail_text),
        5,
    )));
    parts
}

/// The value of `key` in an object's items.
fn field<'j>(items: &'j [(String, Json)], key: &str) -> Option<&'j Json> {
    items
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// `dict(items)`: each key once, at its first place, with its last value.
fn as_dict<V: Clone>(items: &[(String, V)]) -> Vec<(String, V)> {
    merged(Vec::new(), items.to_vec())
}

/// `{**base, **over}`: `base`, each of `over`'s keys taking its value in place, and its other keys
/// after, in order.
fn merged<V>(base: Vec<(String, V)>, over: Vec<(String, V)>) -> Vec<(String, V)> {
    let mut out = base;
    for (key, value) in over {
        match out.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = value,
            None => out.push((key, value)),
        }
    }
    out
}

/// The values a card's slots read, by name, as Python's dict holds them: a name keeps its first
/// place.
#[derive(Default)]
struct Operands(Vec<(String, f64)>);

impl Operands {
    fn get(&self, name: &str) -> Option<f64> {
        self.0
            .iter()
            .find(|(each, _)| each == name)
            .map(|(_, value)| *value)
    }

    fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|(each, _)| each == name)
    }

    /// `operands[name] = value`.
    fn set(&mut self, name: &str, value: f64) {
        match self.0.iter_mut().find(|(each, _)| each == name) {
            Some(slot) => slot.1 = value,
            None => self.0.push((name.to_string(), value)),
        }
    }

    /// `operands.setdefault(name, value)`.
    fn set_default(&mut self, name: &str, value: f64) {
        if !self.contains(name) {
            self.0.push((name.to_string(), value));
        }
    }

    fn to_json(&self) -> Json {
        let items = self.0.iter();
        Json::Object(
            items
                .map(|(name, value)| (name.clone(), Json::Float(*value)))
                .collect(),
        )
    }
}

/// `preview_inputs_from_group_result(eval_time, picked)`: what a check measured for one group, as
/// [`render_card_preview`] reads it: the group's value, its operands and the check's time; each
/// leaf's evidence (its kind, `on`, `fires` and value, and the band or line it has), or for an
/// `all` or `any` without evidence each leaf's decision; the groups past the line, when the
/// evidence counts them; and the group, from its labels, else its key. The REST route, the CLI and
/// the agent tools all draw their preview from it.
pub fn preview_inputs_from_group_result(
    eval_time: Timestamp,
    picked: &GroupResult,
) -> PreviewSample {
    let group = if !picked.labels.is_empty() {
        Some(as_dict(&picked.labels))
    } else if !picked.key.is_empty() {
        Some(parse_group_key(&picked.key))
    } else {
        None
    };
    let evidence = picked.evidence.as_ref();
    let leaves = match evidence.filter(|evidence| !evidence.leaves.is_empty()) {
        Some(evidence) => Some(evidence.leaves.iter().map(evidence_facts).collect()),
        None => picked.leaves.as_ref().map(|leaves| {
            let decisions = leaves.iter();
            decisions
                .map(|fires| vec![("fires".to_string(), Json::Bool(*fires))])
                .collect()
        }),
    };
    let breadth = evidence
        .filter(|evidence| {
            evidence.breaching.is_some()
                || evidence.considered.is_some()
                || !evidence.worst.is_empty()
        })
        .map(|evidence| {
            let count =
                |count: Option<i64>| count.map_or(Json::Null, |count| Json::Int(count.into()));
            let worst = evidence.worst.iter().map(|(group, value)| {
                object(vec![
                    ("group", Json::Str(group.clone())),
                    ("value", Json::Float(*value)),
                ])
            });
            vec![
                ("breaching".to_string(), count(evidence.breaching)),
                ("considered".to_string(), count(evidence.considered)),
                ("worst".to_string(), Json::Array(worst.collect())),
            ]
        });
    PreviewSample {
        value: picked.value,
        operands: evidence.map(|evidence| evidence.operands.clone()),
        leaves,
        breadth,
        group,
        now: DateTime::from_timestamp_micros(eval_time.unix_micros()),
    }
}

/// One leaf's evidence as the preview reads it: its kind, `on`, `fires` and `value`, then each of
/// its band's and line's fields it has, a crossing as ISO 8601 with `Z`.
fn evidence_facts(leaf: &LeafEvidence) -> Vec<(String, Json)> {
    let mut items = vec![
        ("kind".to_string(), Json::Str(leaf.kind.clone())),
        ("on".to_string(), Json::Str(leaf.on.clone())),
        ("fires".to_string(), Json::Bool(leaf.fires)),
        ("value".to_string(), number_or_null(leaf.value)),
    ];
    let floats = [
        ("center", leaf.center),
        ("low", leaf.low),
        ("high", leaf.high),
    ];
    let ints = [("outside", leaf.outside), ("counted", leaf.counted)];
    let line = [
        ("fitted_now", leaf.fitted_now),
        ("slope_per_hour", leaf.slope_per_hour),
    ];
    let float = |(key, value): (&str, Option<f64>)| {
        value.map(|value| (key.to_string(), Json::Float(value)))
    };
    let int = |(key, value): (&str, Option<i64>)| {
        value.map(|value| (key.to_string(), Json::Int(value.into())))
    };
    items.extend(floats.into_iter().filter_map(float));
    items.extend(ints.into_iter().filter_map(int));
    items.extend(line.into_iter().filter_map(float));
    items.extend(int(("horizon_seconds", leaf.horizon_seconds)));
    if let Some(crossing) = leaf.crossing_at {
        let at = crossing.isoformat().replace("+00:00", "Z");
        items.push(("crossing_at".to_string(), Json::Str(at)));
    }
    items
}

// ------------------------------------------------------------------------------------- plain text

/// `re.sub(r"<!date\^\d+\^[^|]+\|([^>]+)>", r"\1", text)`: each Slack date token as its fallback
/// text. A digit is any Unicode decimal digit, as Python's `\d` reads one.
fn shown_dates(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0_usize;
    while let Some(&ch) = chars.get(at) {
        if let Some((shown, end)) = date_token(&chars, at) {
            out.extend(shown);
            at = end;
        } else {
            out.push(ch);
            at = at.saturating_add(1);
        }
    }
    out
}

/// The date token that starts at `start`, as its fallback text and where it ends.
fn date_token(chars: &[char], start: usize) -> Option<(&[char], usize)> {
    let rest = chars.get(start..)?;
    let head: Vec<char> = "<!date^".chars().collect();
    if !rest.starts_with(&head) {
        return None;
    }
    let after = |at: usize| rest.get(at..).unwrap_or_default();
    let mut at = head.len();
    let digits = after(at)
        .iter()
        .take_while(|ch| py::is_decimal(**ch))
        .count();
    at = at.saturating_add(digits);
    if digits == 0 || rest.get(at) != Some(&'^') {
        return None;
    }
    at = at.saturating_add(1);
    let format = after(at).iter().take_while(|ch| **ch != '|').count();
    at = at.saturating_add(format);
    if format == 0 || rest.get(at) != Some(&'|') {
        return None;
    }
    at = at.saturating_add(1);
    let shown = after(at).iter().take_while(|ch| **ch != '>').count();
    let shown_end = at.saturating_add(shown);
    if shown == 0 || rest.get(shown_end) != Some(&'>') {
        return None;
    }
    let text = rest.get(at..shown_end)?;
    Some((text, start.saturating_add(shown_end).saturating_add(1)))
}

/// `html.unescape`: each character reference as HTML5 reads it: a number (decimal, or hex after
/// `x`) as its character, the Windows-1252 one for 0x80 to 0x9F, U+FFFD past Unicode or for a
/// surrogate, nothing for a code point HTML forbids; a name from HTML5's list, the semicolon
/// optional for the names that may go without, else the longest name the text starts with. A text
/// without `&` is as it is.
fn unescape_html(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0_usize;
    while let Some(&ch) = chars.get(at) {
        let next = at.saturating_add(1);
        let found = if ch == '&' {
            chars.get(next..).and_then(char_reference)
        } else {
            None
        };
        match found {
            Some((replacement, used)) => {
                out.push_str(&replacement);
                at = next.saturating_add(used);
            }
            None => {
                out.push(ch);
                at = next;
            }
        }
    }
    out
}

/// What Python's `_charref` matches at the start of `rest`, just after an `&`, replaced as
/// `_replace_charref` replaces it, with how many characters it took; `None` where it matches none.
fn char_reference(rest: &[char]) -> Option<(String, usize)> {
    if rest.first() == Some(&'#') {
        let number = rest.get(1..)?;
        let decimal = number.iter().take_while(|ch| ch.is_ascii_digit()).count();
        if decimal > 0 {
            let code = code_point(number.get(..decimal)?, 10);
            let semicolon = usize::from(number.get(decimal) == Some(&';'));
            return Some((
                numbered(code),
                decimal.saturating_add(semicolon).saturating_add(1),
            ));
        }
        if !matches!(number.first(), Some('x' | 'X')) {
            return None;
        }
        let hex = number.get(1..)?;
        let digits = hex.iter().take_while(|ch| ch.is_ascii_hexdigit()).count();
        if digits == 0 {
            return None;
        }
        let code = code_point(hex.get(..digits)?, 16);
        let semicolon = usize::from(hex.get(digits) == Some(&';'));
        return Some((
            numbered(code),
            digits.saturating_add(semicolon).saturating_add(2),
        ));
    }
    let letters = rest
        .iter()
        .take(32)
        .take_while(|ch| !matches!(ch, '\t' | '\n' | '\u{c}' | ' ' | '<' | '&' | '#' | ';'))
        .count();
    if letters == 0 {
        return None;
    }
    let used = letters.saturating_add(usize::from(rest.get(letters) == Some(&';')));
    let name = rest.get(..used)?;
    let whole: String = name.iter().collect();
    if let Some(value) = entity(&whole) {
        return Some((value.to_string(), used));
    }
    for cut in (2..used).rev() {
        let prefix: String = name.get(..cut)?.iter().collect();
        if let Some(value) = entity(&prefix) {
            let tail: String = name.get(cut..)?.iter().collect();
            return Some((format!("{value}{tail}"), used));
        }
    }
    Some((format!("&{whole}"), used))
}

/// The number `digits` write in `radix`, held at 0x110000 once past Unicode.
fn code_point(digits: &[char], radix: u32) -> u32 {
    digits.iter().fold(0_u32, |code, digit| {
        let value = digit.to_digit(radix).unwrap_or(0);
        code.saturating_mul(radix)
            .saturating_add(value)
            .min(0x11_0000)
    })
}

/// A numeric character reference's replacement, as `_replace_charref` writes it.
fn numbered(code: u32) -> String {
    if let Ok(index) = INVALID_CHARREFS.binary_search_by(|(each, _)| each.cmp(&code)) {
        return INVALID_CHARREFS
            .get(index)
            .map_or_else(String::new, |(_, text)| (*text).to_string());
    }
    if (0xD800..=0xDFFF).contains(&code) || code > 0x10_FFFF {
        return "\u{fffd}".to_string();
    }
    if forbidden(code) {
        return String::new();
    }
    char::from_u32(code).map_or_else(String::new, String::from)
}

/// `_invalid_codepoints`: the code points HTML forbids a reference to: controls but tab, newline,
/// form feed and carriage return, the noncharacters U+FDD0 to U+FDEF, and the last two of each
/// plane.
fn forbidden(code: u32) -> bool {
    matches!(code, 0x1..=0x8 | 0xB | 0xE..=0x1F | 0x7F..=0x9F | 0xFDD0..=0xFDEF)
        || code & 0xFFFE == 0xFFFE
}

/// The character (or two) HTML5 names `name`, as `html.entities.html5` holds it.
fn entity(name: &str) -> Option<&'static str> {
    let index = ENTITIES
        .binary_search_by(|(each, _)| (*each).cmp(name))
        .ok()?;
    ENTITIES.get(index).map(|(_, value)| *value)
}

/// `html.entities.html5`: the names HTML5 gives characters, with and without the semicolon, as
/// Python 3.12 holds them, sorted by name (generated from it; the list has not changed since
/// Python 3.4).
#[rustfmt::skip]
static ENTITIES: [(&str, &str); 2231] = [
    ("AElig", "\u{c6}"), ("AElig;", "\u{c6}"), ("AMP", "&"), ("AMP;", "&"), ("Aacute", "\u{c1}"),
    ("Aacute;", "\u{c1}"), ("Abreve;", "\u{102}"), ("Acirc", "\u{c2}"), ("Acirc;", "\u{c2}"),
    ("Acy;", "\u{410}"), ("Afr;", "\u{1d504}"), ("Agrave", "\u{c0}"), ("Agrave;", "\u{c0}"),
    ("Alpha;", "\u{391}"), ("Amacr;", "\u{100}"), ("And;", "\u{2a53}"), ("Aogon;", "\u{104}"),
    ("Aopf;", "\u{1d538}"), ("ApplyFunction;", "\u{2061}"), ("Aring", "\u{c5}"),
    ("Aring;", "\u{c5}"), ("Ascr;", "\u{1d49c}"), ("Assign;", "\u{2254}"), ("Atilde", "\u{c3}"),
    ("Atilde;", "\u{c3}"), ("Auml", "\u{c4}"), ("Auml;", "\u{c4}"), ("Backslash;", "\u{2216}"),
    ("Barv;", "\u{2ae7}"), ("Barwed;", "\u{2306}"), ("Bcy;", "\u{411}"), ("Because;", "\u{2235}"),
    ("Bernoullis;", "\u{212c}"), ("Beta;", "\u{392}"), ("Bfr;", "\u{1d505}"),
    ("Bopf;", "\u{1d539}"), ("Breve;", "\u{2d8}"), ("Bscr;", "\u{212c}"), ("Bumpeq;", "\u{224e}"),
    ("CHcy;", "\u{427}"), ("COPY", "\u{a9}"), ("COPY;", "\u{a9}"), ("Cacute;", "\u{106}"),
    ("Cap;", "\u{22d2}"), ("CapitalDifferentialD;", "\u{2145}"), ("Cayleys;", "\u{212d}"),
    ("Ccaron;", "\u{10c}"), ("Ccedil", "\u{c7}"), ("Ccedil;", "\u{c7}"), ("Ccirc;", "\u{108}"),
    ("Cconint;", "\u{2230}"), ("Cdot;", "\u{10a}"), ("Cedilla;", "\u{b8}"),
    ("CenterDot;", "\u{b7}"), ("Cfr;", "\u{212d}"), ("Chi;", "\u{3a7}"), ("CircleDot;", "\u{2299}"),
    ("CircleMinus;", "\u{2296}"), ("CirclePlus;", "\u{2295}"), ("CircleTimes;", "\u{2297}"),
    ("ClockwiseContourIntegral;", "\u{2232}"), ("CloseCurlyDoubleQuote;", "\u{201d}"),
    ("CloseCurlyQuote;", "\u{2019}"), ("Colon;", "\u{2237}"), ("Colone;", "\u{2a74}"),
    ("Congruent;", "\u{2261}"), ("Conint;", "\u{222f}"), ("ContourIntegral;", "\u{222e}"),
    ("Copf;", "\u{2102}"), ("Coproduct;", "\u{2210}"),
    ("CounterClockwiseContourIntegral;", "\u{2233}"), ("Cross;", "\u{2a2f}"),
    ("Cscr;", "\u{1d49e}"), ("Cup;", "\u{22d3}"), ("CupCap;", "\u{224d}"), ("DD;", "\u{2145}"),
    ("DDotrahd;", "\u{2911}"), ("DJcy;", "\u{402}"), ("DScy;", "\u{405}"), ("DZcy;", "\u{40f}"),
    ("Dagger;", "\u{2021}"), ("Darr;", "\u{21a1}"), ("Dashv;", "\u{2ae4}"), ("Dcaron;", "\u{10e}"),
    ("Dcy;", "\u{414}"), ("Del;", "\u{2207}"), ("Delta;", "\u{394}"), ("Dfr;", "\u{1d507}"),
    ("DiacriticalAcute;", "\u{b4}"), ("DiacriticalDot;", "\u{2d9}"),
    ("DiacriticalDoubleAcute;", "\u{2dd}"), ("DiacriticalGrave;", "`"),
    ("DiacriticalTilde;", "\u{2dc}"), ("Diamond;", "\u{22c4}"), ("DifferentialD;", "\u{2146}"),
    ("Dopf;", "\u{1d53b}"), ("Dot;", "\u{a8}"), ("DotDot;", "\u{20dc}"), ("DotEqual;", "\u{2250}"),
    ("DoubleContourIntegral;", "\u{222f}"), ("DoubleDot;", "\u{a8}"),
    ("DoubleDownArrow;", "\u{21d3}"), ("DoubleLeftArrow;", "\u{21d0}"),
    ("DoubleLeftRightArrow;", "\u{21d4}"), ("DoubleLeftTee;", "\u{2ae4}"),
    ("DoubleLongLeftArrow;", "\u{27f8}"), ("DoubleLongLeftRightArrow;", "\u{27fa}"),
    ("DoubleLongRightArrow;", "\u{27f9}"), ("DoubleRightArrow;", "\u{21d2}"),
    ("DoubleRightTee;", "\u{22a8}"), ("DoubleUpArrow;", "\u{21d1}"),
    ("DoubleUpDownArrow;", "\u{21d5}"), ("DoubleVerticalBar;", "\u{2225}"),
    ("DownArrow;", "\u{2193}"), ("DownArrowBar;", "\u{2913}"), ("DownArrowUpArrow;", "\u{21f5}"),
    ("DownBreve;", "\u{311}"), ("DownLeftRightVector;", "\u{2950}"),
    ("DownLeftTeeVector;", "\u{295e}"), ("DownLeftVector;", "\u{21bd}"),
    ("DownLeftVectorBar;", "\u{2956}"), ("DownRightTeeVector;", "\u{295f}"),
    ("DownRightVector;", "\u{21c1}"), ("DownRightVectorBar;", "\u{2957}"), ("DownTee;", "\u{22a4}"),
    ("DownTeeArrow;", "\u{21a7}"), ("Downarrow;", "\u{21d3}"), ("Dscr;", "\u{1d49f}"),
    ("Dstrok;", "\u{110}"), ("ENG;", "\u{14a}"), ("ETH", "\u{d0}"), ("ETH;", "\u{d0}"),
    ("Eacute", "\u{c9}"), ("Eacute;", "\u{c9}"), ("Ecaron;", "\u{11a}"), ("Ecirc", "\u{ca}"),
    ("Ecirc;", "\u{ca}"), ("Ecy;", "\u{42d}"), ("Edot;", "\u{116}"), ("Efr;", "\u{1d508}"),
    ("Egrave", "\u{c8}"), ("Egrave;", "\u{c8}"), ("Element;", "\u{2208}"), ("Emacr;", "\u{112}"),
    ("EmptySmallSquare;", "\u{25fb}"), ("EmptyVerySmallSquare;", "\u{25ab}"), ("Eogon;", "\u{118}"),
    ("Eopf;", "\u{1d53c}"), ("Epsilon;", "\u{395}"), ("Equal;", "\u{2a75}"),
    ("EqualTilde;", "\u{2242}"), ("Equilibrium;", "\u{21cc}"), ("Escr;", "\u{2130}"),
    ("Esim;", "\u{2a73}"), ("Eta;", "\u{397}"), ("Euml", "\u{cb}"), ("Euml;", "\u{cb}"),
    ("Exists;", "\u{2203}"), ("ExponentialE;", "\u{2147}"), ("Fcy;", "\u{424}"),
    ("Ffr;", "\u{1d509}"), ("FilledSmallSquare;", "\u{25fc}"),
    ("FilledVerySmallSquare;", "\u{25aa}"), ("Fopf;", "\u{1d53d}"), ("ForAll;", "\u{2200}"),
    ("Fouriertrf;", "\u{2131}"), ("Fscr;", "\u{2131}"), ("GJcy;", "\u{403}"), ("GT", ">"),
    ("GT;", ">"), ("Gamma;", "\u{393}"), ("Gammad;", "\u{3dc}"), ("Gbreve;", "\u{11e}"),
    ("Gcedil;", "\u{122}"), ("Gcirc;", "\u{11c}"), ("Gcy;", "\u{413}"), ("Gdot;", "\u{120}"),
    ("Gfr;", "\u{1d50a}"), ("Gg;", "\u{22d9}"), ("Gopf;", "\u{1d53e}"),
    ("GreaterEqual;", "\u{2265}"), ("GreaterEqualLess;", "\u{22db}"),
    ("GreaterFullEqual;", "\u{2267}"), ("GreaterGreater;", "\u{2aa2}"),
    ("GreaterLess;", "\u{2277}"), ("GreaterSlantEqual;", "\u{2a7e}"), ("GreaterTilde;", "\u{2273}"),
    ("Gscr;", "\u{1d4a2}"), ("Gt;", "\u{226b}"), ("HARDcy;", "\u{42a}"), ("Hacek;", "\u{2c7}"),
    ("Hat;", "^"), ("Hcirc;", "\u{124}"), ("Hfr;", "\u{210c}"), ("HilbertSpace;", "\u{210b}"),
    ("Hopf;", "\u{210d}"), ("HorizontalLine;", "\u{2500}"), ("Hscr;", "\u{210b}"),
    ("Hstrok;", "\u{126}"), ("HumpDownHump;", "\u{224e}"), ("HumpEqual;", "\u{224f}"),
    ("IEcy;", "\u{415}"), ("IJlig;", "\u{132}"), ("IOcy;", "\u{401}"), ("Iacute", "\u{cd}"),
    ("Iacute;", "\u{cd}"), ("Icirc", "\u{ce}"), ("Icirc;", "\u{ce}"), ("Icy;", "\u{418}"),
    ("Idot;", "\u{130}"), ("Ifr;", "\u{2111}"), ("Igrave", "\u{cc}"), ("Igrave;", "\u{cc}"),
    ("Im;", "\u{2111}"), ("Imacr;", "\u{12a}"), ("ImaginaryI;", "\u{2148}"),
    ("Implies;", "\u{21d2}"), ("Int;", "\u{222c}"), ("Integral;", "\u{222b}"),
    ("Intersection;", "\u{22c2}"), ("InvisibleComma;", "\u{2063}"), ("InvisibleTimes;", "\u{2062}"),
    ("Iogon;", "\u{12e}"), ("Iopf;", "\u{1d540}"), ("Iota;", "\u{399}"), ("Iscr;", "\u{2110}"),
    ("Itilde;", "\u{128}"), ("Iukcy;", "\u{406}"), ("Iuml", "\u{cf}"), ("Iuml;", "\u{cf}"),
    ("Jcirc;", "\u{134}"), ("Jcy;", "\u{419}"), ("Jfr;", "\u{1d50d}"), ("Jopf;", "\u{1d541}"),
    ("Jscr;", "\u{1d4a5}"), ("Jsercy;", "\u{408}"), ("Jukcy;", "\u{404}"), ("KHcy;", "\u{425}"),
    ("KJcy;", "\u{40c}"), ("Kappa;", "\u{39a}"), ("Kcedil;", "\u{136}"), ("Kcy;", "\u{41a}"),
    ("Kfr;", "\u{1d50e}"), ("Kopf;", "\u{1d542}"), ("Kscr;", "\u{1d4a6}"), ("LJcy;", "\u{409}"),
    ("LT", "<"), ("LT;", "<"), ("Lacute;", "\u{139}"), ("Lambda;", "\u{39b}"),
    ("Lang;", "\u{27ea}"), ("Laplacetrf;", "\u{2112}"), ("Larr;", "\u{219e}"),
    ("Lcaron;", "\u{13d}"), ("Lcedil;", "\u{13b}"), ("Lcy;", "\u{41b}"),
    ("LeftAngleBracket;", "\u{27e8}"), ("LeftArrow;", "\u{2190}"), ("LeftArrowBar;", "\u{21e4}"),
    ("LeftArrowRightArrow;", "\u{21c6}"), ("LeftCeiling;", "\u{2308}"),
    ("LeftDoubleBracket;", "\u{27e6}"), ("LeftDownTeeVector;", "\u{2961}"),
    ("LeftDownVector;", "\u{21c3}"), ("LeftDownVectorBar;", "\u{2959}"), ("LeftFloor;", "\u{230a}"),
    ("LeftRightArrow;", "\u{2194}"), ("LeftRightVector;", "\u{294e}"), ("LeftTee;", "\u{22a3}"),
    ("LeftTeeArrow;", "\u{21a4}"), ("LeftTeeVector;", "\u{295a}"), ("LeftTriangle;", "\u{22b2}"),
    ("LeftTriangleBar;", "\u{29cf}"), ("LeftTriangleEqual;", "\u{22b4}"),
    ("LeftUpDownVector;", "\u{2951}"), ("LeftUpTeeVector;", "\u{2960}"),
    ("LeftUpVector;", "\u{21bf}"), ("LeftUpVectorBar;", "\u{2958}"), ("LeftVector;", "\u{21bc}"),
    ("LeftVectorBar;", "\u{2952}"), ("Leftarrow;", "\u{21d0}"), ("Leftrightarrow;", "\u{21d4}"),
    ("LessEqualGreater;", "\u{22da}"), ("LessFullEqual;", "\u{2266}"), ("LessGreater;", "\u{2276}"),
    ("LessLess;", "\u{2aa1}"), ("LessSlantEqual;", "\u{2a7d}"), ("LessTilde;", "\u{2272}"),
    ("Lfr;", "\u{1d50f}"), ("Ll;", "\u{22d8}"), ("Lleftarrow;", "\u{21da}"), ("Lmidot;", "\u{13f}"),
    ("LongLeftArrow;", "\u{27f5}"), ("LongLeftRightArrow;", "\u{27f7}"),
    ("LongRightArrow;", "\u{27f6}"), ("Longleftarrow;", "\u{27f8}"),
    ("Longleftrightarrow;", "\u{27fa}"), ("Longrightarrow;", "\u{27f9}"), ("Lopf;", "\u{1d543}"),
    ("LowerLeftArrow;", "\u{2199}"), ("LowerRightArrow;", "\u{2198}"), ("Lscr;", "\u{2112}"),
    ("Lsh;", "\u{21b0}"), ("Lstrok;", "\u{141}"), ("Lt;", "\u{226a}"), ("Map;", "\u{2905}"),
    ("Mcy;", "\u{41c}"), ("MediumSpace;", "\u{205f}"), ("Mellintrf;", "\u{2133}"),
    ("Mfr;", "\u{1d510}"), ("MinusPlus;", "\u{2213}"), ("Mopf;", "\u{1d544}"),
    ("Mscr;", "\u{2133}"), ("Mu;", "\u{39c}"), ("NJcy;", "\u{40a}"), ("Nacute;", "\u{143}"),
    ("Ncaron;", "\u{147}"), ("Ncedil;", "\u{145}"), ("Ncy;", "\u{41d}"),
    ("NegativeMediumSpace;", "\u{200b}"), ("NegativeThickSpace;", "\u{200b}"),
    ("NegativeThinSpace;", "\u{200b}"), ("NegativeVeryThinSpace;", "\u{200b}"),
    ("NestedGreaterGreater;", "\u{226b}"), ("NestedLessLess;", "\u{226a}"), ("NewLine;", "\u{a}"),
    ("Nfr;", "\u{1d511}"), ("NoBreak;", "\u{2060}"), ("NonBreakingSpace;", "\u{a0}"),
    ("Nopf;", "\u{2115}"), ("Not;", "\u{2aec}"), ("NotCongruent;", "\u{2262}"),
    ("NotCupCap;", "\u{226d}"), ("NotDoubleVerticalBar;", "\u{2226}"), ("NotElement;", "\u{2209}"),
    ("NotEqual;", "\u{2260}"), ("NotEqualTilde;", "\u{2242}\u{338}"), ("NotExists;", "\u{2204}"),
    ("NotGreater;", "\u{226f}"), ("NotGreaterEqual;", "\u{2271}"),
    ("NotGreaterFullEqual;", "\u{2267}\u{338}"), ("NotGreaterGreater;", "\u{226b}\u{338}"),
    ("NotGreaterLess;", "\u{2279}"), ("NotGreaterSlantEqual;", "\u{2a7e}\u{338}"),
    ("NotGreaterTilde;", "\u{2275}"), ("NotHumpDownHump;", "\u{224e}\u{338}"),
    ("NotHumpEqual;", "\u{224f}\u{338}"), ("NotLeftTriangle;", "\u{22ea}"),
    ("NotLeftTriangleBar;", "\u{29cf}\u{338}"), ("NotLeftTriangleEqual;", "\u{22ec}"),
    ("NotLess;", "\u{226e}"), ("NotLessEqual;", "\u{2270}"), ("NotLessGreater;", "\u{2278}"),
    ("NotLessLess;", "\u{226a}\u{338}"), ("NotLessSlantEqual;", "\u{2a7d}\u{338}"),
    ("NotLessTilde;", "\u{2274}"), ("NotNestedGreaterGreater;", "\u{2aa2}\u{338}"),
    ("NotNestedLessLess;", "\u{2aa1}\u{338}"), ("NotPrecedes;", "\u{2280}"),
    ("NotPrecedesEqual;", "\u{2aaf}\u{338}"), ("NotPrecedesSlantEqual;", "\u{22e0}"),
    ("NotReverseElement;", "\u{220c}"), ("NotRightTriangle;", "\u{22eb}"),
    ("NotRightTriangleBar;", "\u{29d0}\u{338}"), ("NotRightTriangleEqual;", "\u{22ed}"),
    ("NotSquareSubset;", "\u{228f}\u{338}"), ("NotSquareSubsetEqual;", "\u{22e2}"),
    ("NotSquareSuperset;", "\u{2290}\u{338}"), ("NotSquareSupersetEqual;", "\u{22e3}"),
    ("NotSubset;", "\u{2282}\u{20d2}"), ("NotSubsetEqual;", "\u{2288}"),
    ("NotSucceeds;", "\u{2281}"), ("NotSucceedsEqual;", "\u{2ab0}\u{338}"),
    ("NotSucceedsSlantEqual;", "\u{22e1}"), ("NotSucceedsTilde;", "\u{227f}\u{338}"),
    ("NotSuperset;", "\u{2283}\u{20d2}"), ("NotSupersetEqual;", "\u{2289}"),
    ("NotTilde;", "\u{2241}"), ("NotTildeEqual;", "\u{2244}"), ("NotTildeFullEqual;", "\u{2247}"),
    ("NotTildeTilde;", "\u{2249}"), ("NotVerticalBar;", "\u{2224}"), ("Nscr;", "\u{1d4a9}"),
    ("Ntilde", "\u{d1}"), ("Ntilde;", "\u{d1}"), ("Nu;", "\u{39d}"), ("OElig;", "\u{152}"),
    ("Oacute", "\u{d3}"), ("Oacute;", "\u{d3}"), ("Ocirc", "\u{d4}"), ("Ocirc;", "\u{d4}"),
    ("Ocy;", "\u{41e}"), ("Odblac;", "\u{150}"), ("Ofr;", "\u{1d512}"), ("Ograve", "\u{d2}"),
    ("Ograve;", "\u{d2}"), ("Omacr;", "\u{14c}"), ("Omega;", "\u{3a9}"), ("Omicron;", "\u{39f}"),
    ("Oopf;", "\u{1d546}"), ("OpenCurlyDoubleQuote;", "\u{201c}"), ("OpenCurlyQuote;", "\u{2018}"),
    ("Or;", "\u{2a54}"), ("Oscr;", "\u{1d4aa}"), ("Oslash", "\u{d8}"), ("Oslash;", "\u{d8}"),
    ("Otilde", "\u{d5}"), ("Otilde;", "\u{d5}"), ("Otimes;", "\u{2a37}"), ("Ouml", "\u{d6}"),
    ("Ouml;", "\u{d6}"), ("OverBar;", "\u{203e}"), ("OverBrace;", "\u{23de}"),
    ("OverBracket;", "\u{23b4}"), ("OverParenthesis;", "\u{23dc}"), ("PartialD;", "\u{2202}"),
    ("Pcy;", "\u{41f}"), ("Pfr;", "\u{1d513}"), ("Phi;", "\u{3a6}"), ("Pi;", "\u{3a0}"),
    ("PlusMinus;", "\u{b1}"), ("Poincareplane;", "\u{210c}"), ("Popf;", "\u{2119}"),
    ("Pr;", "\u{2abb}"), ("Precedes;", "\u{227a}"), ("PrecedesEqual;", "\u{2aaf}"),
    ("PrecedesSlantEqual;", "\u{227c}"), ("PrecedesTilde;", "\u{227e}"), ("Prime;", "\u{2033}"),
    ("Product;", "\u{220f}"), ("Proportion;", "\u{2237}"), ("Proportional;", "\u{221d}"),
    ("Pscr;", "\u{1d4ab}"), ("Psi;", "\u{3a8}"), ("QUOT", "\u{22}"), ("QUOT;", "\u{22}"),
    ("Qfr;", "\u{1d514}"), ("Qopf;", "\u{211a}"), ("Qscr;", "\u{1d4ac}"), ("RBarr;", "\u{2910}"),
    ("REG", "\u{ae}"), ("REG;", "\u{ae}"), ("Racute;", "\u{154}"), ("Rang;", "\u{27eb}"),
    ("Rarr;", "\u{21a0}"), ("Rarrtl;", "\u{2916}"), ("Rcaron;", "\u{158}"), ("Rcedil;", "\u{156}"),
    ("Rcy;", "\u{420}"), ("Re;", "\u{211c}"), ("ReverseElement;", "\u{220b}"),
    ("ReverseEquilibrium;", "\u{21cb}"), ("ReverseUpEquilibrium;", "\u{296f}"),
    ("Rfr;", "\u{211c}"), ("Rho;", "\u{3a1}"), ("RightAngleBracket;", "\u{27e9}"),
    ("RightArrow;", "\u{2192}"), ("RightArrowBar;", "\u{21e5}"),
    ("RightArrowLeftArrow;", "\u{21c4}"), ("RightCeiling;", "\u{2309}"),
    ("RightDoubleBracket;", "\u{27e7}"), ("RightDownTeeVector;", "\u{295d}"),
    ("RightDownVector;", "\u{21c2}"), ("RightDownVectorBar;", "\u{2955}"),
    ("RightFloor;", "\u{230b}"), ("RightTee;", "\u{22a2}"), ("RightTeeArrow;", "\u{21a6}"),
    ("RightTeeVector;", "\u{295b}"), ("RightTriangle;", "\u{22b3}"),
    ("RightTriangleBar;", "\u{29d0}"), ("RightTriangleEqual;", "\u{22b5}"),
    ("RightUpDownVector;", "\u{294f}"), ("RightUpTeeVector;", "\u{295c}"),
    ("RightUpVector;", "\u{21be}"), ("RightUpVectorBar;", "\u{2954}"), ("RightVector;", "\u{21c0}"),
    ("RightVectorBar;", "\u{2953}"), ("Rightarrow;", "\u{21d2}"), ("Ropf;", "\u{211d}"),
    ("RoundImplies;", "\u{2970}"), ("Rrightarrow;", "\u{21db}"), ("Rscr;", "\u{211b}"),
    ("Rsh;", "\u{21b1}"), ("RuleDelayed;", "\u{29f4}"), ("SHCHcy;", "\u{429}"),
    ("SHcy;", "\u{428}"), ("SOFTcy;", "\u{42c}"), ("Sacute;", "\u{15a}"), ("Sc;", "\u{2abc}"),
    ("Scaron;", "\u{160}"), ("Scedil;", "\u{15e}"), ("Scirc;", "\u{15c}"), ("Scy;", "\u{421}"),
    ("Sfr;", "\u{1d516}"), ("ShortDownArrow;", "\u{2193}"), ("ShortLeftArrow;", "\u{2190}"),
    ("ShortRightArrow;", "\u{2192}"), ("ShortUpArrow;", "\u{2191}"), ("Sigma;", "\u{3a3}"),
    ("SmallCircle;", "\u{2218}"), ("Sopf;", "\u{1d54a}"), ("Sqrt;", "\u{221a}"),
    ("Square;", "\u{25a1}"), ("SquareIntersection;", "\u{2293}"), ("SquareSubset;", "\u{228f}"),
    ("SquareSubsetEqual;", "\u{2291}"), ("SquareSuperset;", "\u{2290}"),
    ("SquareSupersetEqual;", "\u{2292}"), ("SquareUnion;", "\u{2294}"), ("Sscr;", "\u{1d4ae}"),
    ("Star;", "\u{22c6}"), ("Sub;", "\u{22d0}"), ("Subset;", "\u{22d0}"),
    ("SubsetEqual;", "\u{2286}"), ("Succeeds;", "\u{227b}"), ("SucceedsEqual;", "\u{2ab0}"),
    ("SucceedsSlantEqual;", "\u{227d}"), ("SucceedsTilde;", "\u{227f}"), ("SuchThat;", "\u{220b}"),
    ("Sum;", "\u{2211}"), ("Sup;", "\u{22d1}"), ("Superset;", "\u{2283}"),
    ("SupersetEqual;", "\u{2287}"), ("Supset;", "\u{22d1}"), ("THORN", "\u{de}"),
    ("THORN;", "\u{de}"), ("TRADE;", "\u{2122}"), ("TSHcy;", "\u{40b}"), ("TScy;", "\u{426}"),
    ("Tab;", "\u{9}"), ("Tau;", "\u{3a4}"), ("Tcaron;", "\u{164}"), ("Tcedil;", "\u{162}"),
    ("Tcy;", "\u{422}"), ("Tfr;", "\u{1d517}"), ("Therefore;", "\u{2234}"), ("Theta;", "\u{398}"),
    ("ThickSpace;", "\u{205f}\u{200a}"), ("ThinSpace;", "\u{2009}"), ("Tilde;", "\u{223c}"),
    ("TildeEqual;", "\u{2243}"), ("TildeFullEqual;", "\u{2245}"), ("TildeTilde;", "\u{2248}"),
    ("Topf;", "\u{1d54b}"), ("TripleDot;", "\u{20db}"), ("Tscr;", "\u{1d4af}"),
    ("Tstrok;", "\u{166}"), ("Uacute", "\u{da}"), ("Uacute;", "\u{da}"), ("Uarr;", "\u{219f}"),
    ("Uarrocir;", "\u{2949}"), ("Ubrcy;", "\u{40e}"), ("Ubreve;", "\u{16c}"), ("Ucirc", "\u{db}"),
    ("Ucirc;", "\u{db}"), ("Ucy;", "\u{423}"), ("Udblac;", "\u{170}"), ("Ufr;", "\u{1d518}"),
    ("Ugrave", "\u{d9}"), ("Ugrave;", "\u{d9}"), ("Umacr;", "\u{16a}"), ("UnderBar;", "_"),
    ("UnderBrace;", "\u{23df}"), ("UnderBracket;", "\u{23b5}"), ("UnderParenthesis;", "\u{23dd}"),
    ("Union;", "\u{22c3}"), ("UnionPlus;", "\u{228e}"), ("Uogon;", "\u{172}"),
    ("Uopf;", "\u{1d54c}"), ("UpArrow;", "\u{2191}"), ("UpArrowBar;", "\u{2912}"),
    ("UpArrowDownArrow;", "\u{21c5}"), ("UpDownArrow;", "\u{2195}"), ("UpEquilibrium;", "\u{296e}"),
    ("UpTee;", "\u{22a5}"), ("UpTeeArrow;", "\u{21a5}"), ("Uparrow;", "\u{21d1}"),
    ("Updownarrow;", "\u{21d5}"), ("UpperLeftArrow;", "\u{2196}"), ("UpperRightArrow;", "\u{2197}"),
    ("Upsi;", "\u{3d2}"), ("Upsilon;", "\u{3a5}"), ("Uring;", "\u{16e}"), ("Uscr;", "\u{1d4b0}"),
    ("Utilde;", "\u{168}"), ("Uuml", "\u{dc}"), ("Uuml;", "\u{dc}"), ("VDash;", "\u{22ab}"),
    ("Vbar;", "\u{2aeb}"), ("Vcy;", "\u{412}"), ("Vdash;", "\u{22a9}"), ("Vdashl;", "\u{2ae6}"),
    ("Vee;", "\u{22c1}"), ("Verbar;", "\u{2016}"), ("Vert;", "\u{2016}"),
    ("VerticalBar;", "\u{2223}"), ("VerticalLine;", "|"), ("VerticalSeparator;", "\u{2758}"),
    ("VerticalTilde;", "\u{2240}"), ("VeryThinSpace;", "\u{200a}"), ("Vfr;", "\u{1d519}"),
    ("Vopf;", "\u{1d54d}"), ("Vscr;", "\u{1d4b1}"), ("Vvdash;", "\u{22aa}"), ("Wcirc;", "\u{174}"),
    ("Wedge;", "\u{22c0}"), ("Wfr;", "\u{1d51a}"), ("Wopf;", "\u{1d54e}"), ("Wscr;", "\u{1d4b2}"),
    ("Xfr;", "\u{1d51b}"), ("Xi;", "\u{39e}"), ("Xopf;", "\u{1d54f}"), ("Xscr;", "\u{1d4b3}"),
    ("YAcy;", "\u{42f}"), ("YIcy;", "\u{407}"), ("YUcy;", "\u{42e}"), ("Yacute", "\u{dd}"),
    ("Yacute;", "\u{dd}"), ("Ycirc;", "\u{176}"), ("Ycy;", "\u{42b}"), ("Yfr;", "\u{1d51c}"),
    ("Yopf;", "\u{1d550}"), ("Yscr;", "\u{1d4b4}"), ("Yuml;", "\u{178}"), ("ZHcy;", "\u{416}"),
    ("Zacute;", "\u{179}"), ("Zcaron;", "\u{17d}"), ("Zcy;", "\u{417}"), ("Zdot;", "\u{17b}"),
    ("ZeroWidthSpace;", "\u{200b}"), ("Zeta;", "\u{396}"), ("Zfr;", "\u{2128}"),
    ("Zopf;", "\u{2124}"), ("Zscr;", "\u{1d4b5}"), ("aacute", "\u{e1}"), ("aacute;", "\u{e1}"),
    ("abreve;", "\u{103}"), ("ac;", "\u{223e}"), ("acE;", "\u{223e}\u{333}"), ("acd;", "\u{223f}"),
    ("acirc", "\u{e2}"), ("acirc;", "\u{e2}"), ("acute", "\u{b4}"), ("acute;", "\u{b4}"),
    ("acy;", "\u{430}"), ("aelig", "\u{e6}"), ("aelig;", "\u{e6}"), ("af;", "\u{2061}"),
    ("afr;", "\u{1d51e}"), ("agrave", "\u{e0}"), ("agrave;", "\u{e0}"), ("alefsym;", "\u{2135}"),
    ("aleph;", "\u{2135}"), ("alpha;", "\u{3b1}"), ("amacr;", "\u{101}"), ("amalg;", "\u{2a3f}"),
    ("amp", "&"), ("amp;", "&"), ("and;", "\u{2227}"), ("andand;", "\u{2a55}"),
    ("andd;", "\u{2a5c}"), ("andslope;", "\u{2a58}"), ("andv;", "\u{2a5a}"), ("ang;", "\u{2220}"),
    ("ange;", "\u{29a4}"), ("angle;", "\u{2220}"), ("angmsd;", "\u{2221}"),
    ("angmsdaa;", "\u{29a8}"), ("angmsdab;", "\u{29a9}"), ("angmsdac;", "\u{29aa}"),
    ("angmsdad;", "\u{29ab}"), ("angmsdae;", "\u{29ac}"), ("angmsdaf;", "\u{29ad}"),
    ("angmsdag;", "\u{29ae}"), ("angmsdah;", "\u{29af}"), ("angrt;", "\u{221f}"),
    ("angrtvb;", "\u{22be}"), ("angrtvbd;", "\u{299d}"), ("angsph;", "\u{2222}"),
    ("angst;", "\u{c5}"), ("angzarr;", "\u{237c}"), ("aogon;", "\u{105}"), ("aopf;", "\u{1d552}"),
    ("ap;", "\u{2248}"), ("apE;", "\u{2a70}"), ("apacir;", "\u{2a6f}"), ("ape;", "\u{224a}"),
    ("apid;", "\u{224b}"), ("apos;", "'"), ("approx;", "\u{2248}"), ("approxeq;", "\u{224a}"),
    ("aring", "\u{e5}"), ("aring;", "\u{e5}"), ("ascr;", "\u{1d4b6}"), ("ast;", "*"),
    ("asymp;", "\u{2248}"), ("asympeq;", "\u{224d}"), ("atilde", "\u{e3}"), ("atilde;", "\u{e3}"),
    ("auml", "\u{e4}"), ("auml;", "\u{e4}"), ("awconint;", "\u{2233}"), ("awint;", "\u{2a11}"),
    ("bNot;", "\u{2aed}"), ("backcong;", "\u{224c}"), ("backepsilon;", "\u{3f6}"),
    ("backprime;", "\u{2035}"), ("backsim;", "\u{223d}"), ("backsimeq;", "\u{22cd}"),
    ("barvee;", "\u{22bd}"), ("barwed;", "\u{2305}"), ("barwedge;", "\u{2305}"),
    ("bbrk;", "\u{23b5}"), ("bbrktbrk;", "\u{23b6}"), ("bcong;", "\u{224c}"), ("bcy;", "\u{431}"),
    ("bdquo;", "\u{201e}"), ("becaus;", "\u{2235}"), ("because;", "\u{2235}"),
    ("bemptyv;", "\u{29b0}"), ("bepsi;", "\u{3f6}"), ("bernou;", "\u{212c}"), ("beta;", "\u{3b2}"),
    ("beth;", "\u{2136}"), ("between;", "\u{226c}"), ("bfr;", "\u{1d51f}"), ("bigcap;", "\u{22c2}"),
    ("bigcirc;", "\u{25ef}"), ("bigcup;", "\u{22c3}"), ("bigodot;", "\u{2a00}"),
    ("bigoplus;", "\u{2a01}"), ("bigotimes;", "\u{2a02}"), ("bigsqcup;", "\u{2a06}"),
    ("bigstar;", "\u{2605}"), ("bigtriangledown;", "\u{25bd}"), ("bigtriangleup;", "\u{25b3}"),
    ("biguplus;", "\u{2a04}"), ("bigvee;", "\u{22c1}"), ("bigwedge;", "\u{22c0}"),
    ("bkarow;", "\u{290d}"), ("blacklozenge;", "\u{29eb}"), ("blacksquare;", "\u{25aa}"),
    ("blacktriangle;", "\u{25b4}"), ("blacktriangledown;", "\u{25be}"),
    ("blacktriangleleft;", "\u{25c2}"), ("blacktriangleright;", "\u{25b8}"), ("blank;", "\u{2423}"),
    ("blk12;", "\u{2592}"), ("blk14;", "\u{2591}"), ("blk34;", "\u{2593}"), ("block;", "\u{2588}"),
    ("bne;", "=\u{20e5}"), ("bnequiv;", "\u{2261}\u{20e5}"), ("bnot;", "\u{2310}"),
    ("bopf;", "\u{1d553}"), ("bot;", "\u{22a5}"), ("bottom;", "\u{22a5}"), ("bowtie;", "\u{22c8}"),
    ("boxDL;", "\u{2557}"), ("boxDR;", "\u{2554}"), ("boxDl;", "\u{2556}"), ("boxDr;", "\u{2553}"),
    ("boxH;", "\u{2550}"), ("boxHD;", "\u{2566}"), ("boxHU;", "\u{2569}"), ("boxHd;", "\u{2564}"),
    ("boxHu;", "\u{2567}"), ("boxUL;", "\u{255d}"), ("boxUR;", "\u{255a}"), ("boxUl;", "\u{255c}"),
    ("boxUr;", "\u{2559}"), ("boxV;", "\u{2551}"), ("boxVH;", "\u{256c}"), ("boxVL;", "\u{2563}"),
    ("boxVR;", "\u{2560}"), ("boxVh;", "\u{256b}"), ("boxVl;", "\u{2562}"), ("boxVr;", "\u{255f}"),
    ("boxbox;", "\u{29c9}"), ("boxdL;", "\u{2555}"), ("boxdR;", "\u{2552}"), ("boxdl;", "\u{2510}"),
    ("boxdr;", "\u{250c}"), ("boxh;", "\u{2500}"), ("boxhD;", "\u{2565}"), ("boxhU;", "\u{2568}"),
    ("boxhd;", "\u{252c}"), ("boxhu;", "\u{2534}"), ("boxminus;", "\u{229f}"),
    ("boxplus;", "\u{229e}"), ("boxtimes;", "\u{22a0}"), ("boxuL;", "\u{255b}"),
    ("boxuR;", "\u{2558}"), ("boxul;", "\u{2518}"), ("boxur;", "\u{2514}"), ("boxv;", "\u{2502}"),
    ("boxvH;", "\u{256a}"), ("boxvL;", "\u{2561}"), ("boxvR;", "\u{255e}"), ("boxvh;", "\u{253c}"),
    ("boxvl;", "\u{2524}"), ("boxvr;", "\u{251c}"), ("bprime;", "\u{2035}"), ("breve;", "\u{2d8}"),
    ("brvbar", "\u{a6}"), ("brvbar;", "\u{a6}"), ("bscr;", "\u{1d4b7}"), ("bsemi;", "\u{204f}"),
    ("bsim;", "\u{223d}"), ("bsime;", "\u{22cd}"), ("bsol;", "\u{5c}"), ("bsolb;", "\u{29c5}"),
    ("bsolhsub;", "\u{27c8}"), ("bull;", "\u{2022}"), ("bullet;", "\u{2022}"),
    ("bump;", "\u{224e}"), ("bumpE;", "\u{2aae}"), ("bumpe;", "\u{224f}"), ("bumpeq;", "\u{224f}"),
    ("cacute;", "\u{107}"), ("cap;", "\u{2229}"), ("capand;", "\u{2a44}"),
    ("capbrcup;", "\u{2a49}"), ("capcap;", "\u{2a4b}"), ("capcup;", "\u{2a47}"),
    ("capdot;", "\u{2a40}"), ("caps;", "\u{2229}\u{fe00}"), ("caret;", "\u{2041}"),
    ("caron;", "\u{2c7}"), ("ccaps;", "\u{2a4d}"), ("ccaron;", "\u{10d}"), ("ccedil", "\u{e7}"),
    ("ccedil;", "\u{e7}"), ("ccirc;", "\u{109}"), ("ccups;", "\u{2a4c}"), ("ccupssm;", "\u{2a50}"),
    ("cdot;", "\u{10b}"), ("cedil", "\u{b8}"), ("cedil;", "\u{b8}"), ("cemptyv;", "\u{29b2}"),
    ("cent", "\u{a2}"), ("cent;", "\u{a2}"), ("centerdot;", "\u{b7}"), ("cfr;", "\u{1d520}"),
    ("chcy;", "\u{447}"), ("check;", "\u{2713}"), ("checkmark;", "\u{2713}"), ("chi;", "\u{3c7}"),
    ("cir;", "\u{25cb}"), ("cirE;", "\u{29c3}"), ("circ;", "\u{2c6}"), ("circeq;", "\u{2257}"),
    ("circlearrowleft;", "\u{21ba}"), ("circlearrowright;", "\u{21bb}"), ("circledR;", "\u{ae}"),
    ("circledS;", "\u{24c8}"), ("circledast;", "\u{229b}"), ("circledcirc;", "\u{229a}"),
    ("circleddash;", "\u{229d}"), ("cire;", "\u{2257}"), ("cirfnint;", "\u{2a10}"),
    ("cirmid;", "\u{2aef}"), ("cirscir;", "\u{29c2}"), ("clubs;", "\u{2663}"),
    ("clubsuit;", "\u{2663}"), ("colon;", ":"), ("colone;", "\u{2254}"), ("coloneq;", "\u{2254}"),
    ("comma;", ","), ("commat;", "@"), ("comp;", "\u{2201}"), ("compfn;", "\u{2218}"),
    ("complement;", "\u{2201}"), ("complexes;", "\u{2102}"), ("cong;", "\u{2245}"),
    ("congdot;", "\u{2a6d}"), ("conint;", "\u{222e}"), ("copf;", "\u{1d554}"),
    ("coprod;", "\u{2210}"), ("copy", "\u{a9}"), ("copy;", "\u{a9}"), ("copysr;", "\u{2117}"),
    ("crarr;", "\u{21b5}"), ("cross;", "\u{2717}"), ("cscr;", "\u{1d4b8}"), ("csub;", "\u{2acf}"),
    ("csube;", "\u{2ad1}"), ("csup;", "\u{2ad0}"), ("csupe;", "\u{2ad2}"), ("ctdot;", "\u{22ef}"),
    ("cudarrl;", "\u{2938}"), ("cudarrr;", "\u{2935}"), ("cuepr;", "\u{22de}"),
    ("cuesc;", "\u{22df}"), ("cularr;", "\u{21b6}"), ("cularrp;", "\u{293d}"), ("cup;", "\u{222a}"),
    ("cupbrcap;", "\u{2a48}"), ("cupcap;", "\u{2a46}"), ("cupcup;", "\u{2a4a}"),
    ("cupdot;", "\u{228d}"), ("cupor;", "\u{2a45}"), ("cups;", "\u{222a}\u{fe00}"),
    ("curarr;", "\u{21b7}"), ("curarrm;", "\u{293c}"), ("curlyeqprec;", "\u{22de}"),
    ("curlyeqsucc;", "\u{22df}"), ("curlyvee;", "\u{22ce}"), ("curlywedge;", "\u{22cf}"),
    ("curren", "\u{a4}"), ("curren;", "\u{a4}"), ("curvearrowleft;", "\u{21b6}"),
    ("curvearrowright;", "\u{21b7}"), ("cuvee;", "\u{22ce}"), ("cuwed;", "\u{22cf}"),
    ("cwconint;", "\u{2232}"), ("cwint;", "\u{2231}"), ("cylcty;", "\u{232d}"),
    ("dArr;", "\u{21d3}"), ("dHar;", "\u{2965}"), ("dagger;", "\u{2020}"), ("daleth;", "\u{2138}"),
    ("darr;", "\u{2193}"), ("dash;", "\u{2010}"), ("dashv;", "\u{22a3}"), ("dbkarow;", "\u{290f}"),
    ("dblac;", "\u{2dd}"), ("dcaron;", "\u{10f}"), ("dcy;", "\u{434}"), ("dd;", "\u{2146}"),
    ("ddagger;", "\u{2021}"), ("ddarr;", "\u{21ca}"), ("ddotseq;", "\u{2a77}"), ("deg", "\u{b0}"),
    ("deg;", "\u{b0}"), ("delta;", "\u{3b4}"), ("demptyv;", "\u{29b1}"), ("dfisht;", "\u{297f}"),
    ("dfr;", "\u{1d521}"), ("dharl;", "\u{21c3}"), ("dharr;", "\u{21c2}"), ("diam;", "\u{22c4}"),
    ("diamond;", "\u{22c4}"), ("diamondsuit;", "\u{2666}"), ("diams;", "\u{2666}"),
    ("die;", "\u{a8}"), ("digamma;", "\u{3dd}"), ("disin;", "\u{22f2}"), ("div;", "\u{f7}"),
    ("divide", "\u{f7}"), ("divide;", "\u{f7}"), ("divideontimes;", "\u{22c7}"),
    ("divonx;", "\u{22c7}"), ("djcy;", "\u{452}"), ("dlcorn;", "\u{231e}"), ("dlcrop;", "\u{230d}"),
    ("dollar;", "$"), ("dopf;", "\u{1d555}"), ("dot;", "\u{2d9}"), ("doteq;", "\u{2250}"),
    ("doteqdot;", "\u{2251}"), ("dotminus;", "\u{2238}"), ("dotplus;", "\u{2214}"),
    ("dotsquare;", "\u{22a1}"), ("doublebarwedge;", "\u{2306}"), ("downarrow;", "\u{2193}"),
    ("downdownarrows;", "\u{21ca}"), ("downharpoonleft;", "\u{21c3}"),
    ("downharpoonright;", "\u{21c2}"), ("drbkarow;", "\u{2910}"), ("drcorn;", "\u{231f}"),
    ("drcrop;", "\u{230c}"), ("dscr;", "\u{1d4b9}"), ("dscy;", "\u{455}"), ("dsol;", "\u{29f6}"),
    ("dstrok;", "\u{111}"), ("dtdot;", "\u{22f1}"), ("dtri;", "\u{25bf}"), ("dtrif;", "\u{25be}"),
    ("duarr;", "\u{21f5}"), ("duhar;", "\u{296f}"), ("dwangle;", "\u{29a6}"), ("dzcy;", "\u{45f}"),
    ("dzigrarr;", "\u{27ff}"), ("eDDot;", "\u{2a77}"), ("eDot;", "\u{2251}"), ("eacute", "\u{e9}"),
    ("eacute;", "\u{e9}"), ("easter;", "\u{2a6e}"), ("ecaron;", "\u{11b}"), ("ecir;", "\u{2256}"),
    ("ecirc", "\u{ea}"), ("ecirc;", "\u{ea}"), ("ecolon;", "\u{2255}"), ("ecy;", "\u{44d}"),
    ("edot;", "\u{117}"), ("ee;", "\u{2147}"), ("efDot;", "\u{2252}"), ("efr;", "\u{1d522}"),
    ("eg;", "\u{2a9a}"), ("egrave", "\u{e8}"), ("egrave;", "\u{e8}"), ("egs;", "\u{2a96}"),
    ("egsdot;", "\u{2a98}"), ("el;", "\u{2a99}"), ("elinters;", "\u{23e7}"), ("ell;", "\u{2113}"),
    ("els;", "\u{2a95}"), ("elsdot;", "\u{2a97}"), ("emacr;", "\u{113}"), ("empty;", "\u{2205}"),
    ("emptyset;", "\u{2205}"), ("emptyv;", "\u{2205}"), ("emsp13;", "\u{2004}"),
    ("emsp14;", "\u{2005}"), ("emsp;", "\u{2003}"), ("eng;", "\u{14b}"), ("ensp;", "\u{2002}"),
    ("eogon;", "\u{119}"), ("eopf;", "\u{1d556}"), ("epar;", "\u{22d5}"), ("eparsl;", "\u{29e3}"),
    ("eplus;", "\u{2a71}"), ("epsi;", "\u{3b5}"), ("epsilon;", "\u{3b5}"), ("epsiv;", "\u{3f5}"),
    ("eqcirc;", "\u{2256}"), ("eqcolon;", "\u{2255}"), ("eqsim;", "\u{2242}"),
    ("eqslantgtr;", "\u{2a96}"), ("eqslantless;", "\u{2a95}"), ("equals;", "="),
    ("equest;", "\u{225f}"), ("equiv;", "\u{2261}"), ("equivDD;", "\u{2a78}"),
    ("eqvparsl;", "\u{29e5}"), ("erDot;", "\u{2253}"), ("erarr;", "\u{2971}"),
    ("escr;", "\u{212f}"), ("esdot;", "\u{2250}"), ("esim;", "\u{2242}"), ("eta;", "\u{3b7}"),
    ("eth", "\u{f0}"), ("eth;", "\u{f0}"), ("euml", "\u{eb}"), ("euml;", "\u{eb}"),
    ("euro;", "\u{20ac}"), ("excl;", "!"), ("exist;", "\u{2203}"), ("expectation;", "\u{2130}"),
    ("exponentiale;", "\u{2147}"), ("fallingdotseq;", "\u{2252}"), ("fcy;", "\u{444}"),
    ("female;", "\u{2640}"), ("ffilig;", "\u{fb03}"), ("fflig;", "\u{fb00}"),
    ("ffllig;", "\u{fb04}"), ("ffr;", "\u{1d523}"), ("filig;", "\u{fb01}"), ("fjlig;", "fj"),
    ("flat;", "\u{266d}"), ("fllig;", "\u{fb02}"), ("fltns;", "\u{25b1}"), ("fnof;", "\u{192}"),
    ("fopf;", "\u{1d557}"), ("forall;", "\u{2200}"), ("fork;", "\u{22d4}"), ("forkv;", "\u{2ad9}"),
    ("fpartint;", "\u{2a0d}"), ("frac12", "\u{bd}"), ("frac12;", "\u{bd}"), ("frac13;", "\u{2153}"),
    ("frac14", "\u{bc}"), ("frac14;", "\u{bc}"), ("frac15;", "\u{2155}"), ("frac16;", "\u{2159}"),
    ("frac18;", "\u{215b}"), ("frac23;", "\u{2154}"), ("frac25;", "\u{2156}"), ("frac34", "\u{be}"),
    ("frac34;", "\u{be}"), ("frac35;", "\u{2157}"), ("frac38;", "\u{215c}"),
    ("frac45;", "\u{2158}"), ("frac56;", "\u{215a}"), ("frac58;", "\u{215d}"),
    ("frac78;", "\u{215e}"), ("frasl;", "\u{2044}"), ("frown;", "\u{2322}"), ("fscr;", "\u{1d4bb}"),
    ("gE;", "\u{2267}"), ("gEl;", "\u{2a8c}"), ("gacute;", "\u{1f5}"), ("gamma;", "\u{3b3}"),
    ("gammad;", "\u{3dd}"), ("gap;", "\u{2a86}"), ("gbreve;", "\u{11f}"), ("gcirc;", "\u{11d}"),
    ("gcy;", "\u{433}"), ("gdot;", "\u{121}"), ("ge;", "\u{2265}"), ("gel;", "\u{22db}"),
    ("geq;", "\u{2265}"), ("geqq;", "\u{2267}"), ("geqslant;", "\u{2a7e}"), ("ges;", "\u{2a7e}"),
    ("gescc;", "\u{2aa9}"), ("gesdot;", "\u{2a80}"), ("gesdoto;", "\u{2a82}"),
    ("gesdotol;", "\u{2a84}"), ("gesl;", "\u{22db}\u{fe00}"), ("gesles;", "\u{2a94}"),
    ("gfr;", "\u{1d524}"), ("gg;", "\u{226b}"), ("ggg;", "\u{22d9}"), ("gimel;", "\u{2137}"),
    ("gjcy;", "\u{453}"), ("gl;", "\u{2277}"), ("glE;", "\u{2a92}"), ("gla;", "\u{2aa5}"),
    ("glj;", "\u{2aa4}"), ("gnE;", "\u{2269}"), ("gnap;", "\u{2a8a}"), ("gnapprox;", "\u{2a8a}"),
    ("gne;", "\u{2a88}"), ("gneq;", "\u{2a88}"), ("gneqq;", "\u{2269}"), ("gnsim;", "\u{22e7}"),
    ("gopf;", "\u{1d558}"), ("grave;", "`"), ("gscr;", "\u{210a}"), ("gsim;", "\u{2273}"),
    ("gsime;", "\u{2a8e}"), ("gsiml;", "\u{2a90}"), ("gt", ">"), ("gt;", ">"),
    ("gtcc;", "\u{2aa7}"), ("gtcir;", "\u{2a7a}"), ("gtdot;", "\u{22d7}"), ("gtlPar;", "\u{2995}"),
    ("gtquest;", "\u{2a7c}"), ("gtrapprox;", "\u{2a86}"), ("gtrarr;", "\u{2978}"),
    ("gtrdot;", "\u{22d7}"), ("gtreqless;", "\u{22db}"), ("gtreqqless;", "\u{2a8c}"),
    ("gtrless;", "\u{2277}"), ("gtrsim;", "\u{2273}"), ("gvertneqq;", "\u{2269}\u{fe00}"),
    ("gvnE;", "\u{2269}\u{fe00}"), ("hArr;", "\u{21d4}"), ("hairsp;", "\u{200a}"),
    ("half;", "\u{bd}"), ("hamilt;", "\u{210b}"), ("hardcy;", "\u{44a}"), ("harr;", "\u{2194}"),
    ("harrcir;", "\u{2948}"), ("harrw;", "\u{21ad}"), ("hbar;", "\u{210f}"), ("hcirc;", "\u{125}"),
    ("hearts;", "\u{2665}"), ("heartsuit;", "\u{2665}"), ("hellip;", "\u{2026}"),
    ("hercon;", "\u{22b9}"), ("hfr;", "\u{1d525}"), ("hksearow;", "\u{2925}"),
    ("hkswarow;", "\u{2926}"), ("hoarr;", "\u{21ff}"), ("homtht;", "\u{223b}"),
    ("hookleftarrow;", "\u{21a9}"), ("hookrightarrow;", "\u{21aa}"), ("hopf;", "\u{1d559}"),
    ("horbar;", "\u{2015}"), ("hscr;", "\u{1d4bd}"), ("hslash;", "\u{210f}"),
    ("hstrok;", "\u{127}"), ("hybull;", "\u{2043}"), ("hyphen;", "\u{2010}"), ("iacute", "\u{ed}"),
    ("iacute;", "\u{ed}"), ("ic;", "\u{2063}"), ("icirc", "\u{ee}"), ("icirc;", "\u{ee}"),
    ("icy;", "\u{438}"), ("iecy;", "\u{435}"), ("iexcl", "\u{a1}"), ("iexcl;", "\u{a1}"),
    ("iff;", "\u{21d4}"), ("ifr;", "\u{1d526}"), ("igrave", "\u{ec}"), ("igrave;", "\u{ec}"),
    ("ii;", "\u{2148}"), ("iiiint;", "\u{2a0c}"), ("iiint;", "\u{222d}"), ("iinfin;", "\u{29dc}"),
    ("iiota;", "\u{2129}"), ("ijlig;", "\u{133}"), ("imacr;", "\u{12b}"), ("image;", "\u{2111}"),
    ("imagline;", "\u{2110}"), ("imagpart;", "\u{2111}"), ("imath;", "\u{131}"),
    ("imof;", "\u{22b7}"), ("imped;", "\u{1b5}"), ("in;", "\u{2208}"), ("incare;", "\u{2105}"),
    ("infin;", "\u{221e}"), ("infintie;", "\u{29dd}"), ("inodot;", "\u{131}"), ("int;", "\u{222b}"),
    ("intcal;", "\u{22ba}"), ("integers;", "\u{2124}"), ("intercal;", "\u{22ba}"),
    ("intlarhk;", "\u{2a17}"), ("intprod;", "\u{2a3c}"), ("iocy;", "\u{451}"),
    ("iogon;", "\u{12f}"), ("iopf;", "\u{1d55a}"), ("iota;", "\u{3b9}"), ("iprod;", "\u{2a3c}"),
    ("iquest", "\u{bf}"), ("iquest;", "\u{bf}"), ("iscr;", "\u{1d4be}"), ("isin;", "\u{2208}"),
    ("isinE;", "\u{22f9}"), ("isindot;", "\u{22f5}"), ("isins;", "\u{22f4}"),
    ("isinsv;", "\u{22f3}"), ("isinv;", "\u{2208}"), ("it;", "\u{2062}"), ("itilde;", "\u{129}"),
    ("iukcy;", "\u{456}"), ("iuml", "\u{ef}"), ("iuml;", "\u{ef}"), ("jcirc;", "\u{135}"),
    ("jcy;", "\u{439}"), ("jfr;", "\u{1d527}"), ("jmath;", "\u{237}"), ("jopf;", "\u{1d55b}"),
    ("jscr;", "\u{1d4bf}"), ("jsercy;", "\u{458}"), ("jukcy;", "\u{454}"), ("kappa;", "\u{3ba}"),
    ("kappav;", "\u{3f0}"), ("kcedil;", "\u{137}"), ("kcy;", "\u{43a}"), ("kfr;", "\u{1d528}"),
    ("kgreen;", "\u{138}"), ("khcy;", "\u{445}"), ("kjcy;", "\u{45c}"), ("kopf;", "\u{1d55c}"),
    ("kscr;", "\u{1d4c0}"), ("lAarr;", "\u{21da}"), ("lArr;", "\u{21d0}"), ("lAtail;", "\u{291b}"),
    ("lBarr;", "\u{290e}"), ("lE;", "\u{2266}"), ("lEg;", "\u{2a8b}"), ("lHar;", "\u{2962}"),
    ("lacute;", "\u{13a}"), ("laemptyv;", "\u{29b4}"), ("lagran;", "\u{2112}"),
    ("lambda;", "\u{3bb}"), ("lang;", "\u{27e8}"), ("langd;", "\u{2991}"), ("langle;", "\u{27e8}"),
    ("lap;", "\u{2a85}"), ("laquo", "\u{ab}"), ("laquo;", "\u{ab}"), ("larr;", "\u{2190}"),
    ("larrb;", "\u{21e4}"), ("larrbfs;", "\u{291f}"), ("larrfs;", "\u{291d}"),
    ("larrhk;", "\u{21a9}"), ("larrlp;", "\u{21ab}"), ("larrpl;", "\u{2939}"),
    ("larrsim;", "\u{2973}"), ("larrtl;", "\u{21a2}"), ("lat;", "\u{2aab}"),
    ("latail;", "\u{2919}"), ("late;", "\u{2aad}"), ("lates;", "\u{2aad}\u{fe00}"),
    ("lbarr;", "\u{290c}"), ("lbbrk;", "\u{2772}"), ("lbrace;", "{"), ("lbrack;", "["),
    ("lbrke;", "\u{298b}"), ("lbrksld;", "\u{298f}"), ("lbrkslu;", "\u{298d}"),
    ("lcaron;", "\u{13e}"), ("lcedil;", "\u{13c}"), ("lceil;", "\u{2308}"), ("lcub;", "{"),
    ("lcy;", "\u{43b}"), ("ldca;", "\u{2936}"), ("ldquo;", "\u{201c}"), ("ldquor;", "\u{201e}"),
    ("ldrdhar;", "\u{2967}"), ("ldrushar;", "\u{294b}"), ("ldsh;", "\u{21b2}"), ("le;", "\u{2264}"),
    ("leftarrow;", "\u{2190}"), ("leftarrowtail;", "\u{21a2}"), ("leftharpoondown;", "\u{21bd}"),
    ("leftharpoonup;", "\u{21bc}"), ("leftleftarrows;", "\u{21c7}"),
    ("leftrightarrow;", "\u{2194}"), ("leftrightarrows;", "\u{21c6}"),
    ("leftrightharpoons;", "\u{21cb}"), ("leftrightsquigarrow;", "\u{21ad}"),
    ("leftthreetimes;", "\u{22cb}"), ("leg;", "\u{22da}"), ("leq;", "\u{2264}"),
    ("leqq;", "\u{2266}"), ("leqslant;", "\u{2a7d}"), ("les;", "\u{2a7d}"), ("lescc;", "\u{2aa8}"),
    ("lesdot;", "\u{2a7f}"), ("lesdoto;", "\u{2a81}"), ("lesdotor;", "\u{2a83}"),
    ("lesg;", "\u{22da}\u{fe00}"), ("lesges;", "\u{2a93}"), ("lessapprox;", "\u{2a85}"),
    ("lessdot;", "\u{22d6}"), ("lesseqgtr;", "\u{22da}"), ("lesseqqgtr;", "\u{2a8b}"),
    ("lessgtr;", "\u{2276}"), ("lesssim;", "\u{2272}"), ("lfisht;", "\u{297c}"),
    ("lfloor;", "\u{230a}"), ("lfr;", "\u{1d529}"), ("lg;", "\u{2276}"), ("lgE;", "\u{2a91}"),
    ("lhard;", "\u{21bd}"), ("lharu;", "\u{21bc}"), ("lharul;", "\u{296a}"), ("lhblk;", "\u{2584}"),
    ("ljcy;", "\u{459}"), ("ll;", "\u{226a}"), ("llarr;", "\u{21c7}"), ("llcorner;", "\u{231e}"),
    ("llhard;", "\u{296b}"), ("lltri;", "\u{25fa}"), ("lmidot;", "\u{140}"),
    ("lmoust;", "\u{23b0}"), ("lmoustache;", "\u{23b0}"), ("lnE;", "\u{2268}"),
    ("lnap;", "\u{2a89}"), ("lnapprox;", "\u{2a89}"), ("lne;", "\u{2a87}"), ("lneq;", "\u{2a87}"),
    ("lneqq;", "\u{2268}"), ("lnsim;", "\u{22e6}"), ("loang;", "\u{27ec}"), ("loarr;", "\u{21fd}"),
    ("lobrk;", "\u{27e6}"), ("longleftarrow;", "\u{27f5}"), ("longleftrightarrow;", "\u{27f7}"),
    ("longmapsto;", "\u{27fc}"), ("longrightarrow;", "\u{27f6}"), ("looparrowleft;", "\u{21ab}"),
    ("looparrowright;", "\u{21ac}"), ("lopar;", "\u{2985}"), ("lopf;", "\u{1d55d}"),
    ("loplus;", "\u{2a2d}"), ("lotimes;", "\u{2a34}"), ("lowast;", "\u{2217}"), ("lowbar;", "_"),
    ("loz;", "\u{25ca}"), ("lozenge;", "\u{25ca}"), ("lozf;", "\u{29eb}"), ("lpar;", "("),
    ("lparlt;", "\u{2993}"), ("lrarr;", "\u{21c6}"), ("lrcorner;", "\u{231f}"),
    ("lrhar;", "\u{21cb}"), ("lrhard;", "\u{296d}"), ("lrm;", "\u{200e}"), ("lrtri;", "\u{22bf}"),
    ("lsaquo;", "\u{2039}"), ("lscr;", "\u{1d4c1}"), ("lsh;", "\u{21b0}"), ("lsim;", "\u{2272}"),
    ("lsime;", "\u{2a8d}"), ("lsimg;", "\u{2a8f}"), ("lsqb;", "["), ("lsquo;", "\u{2018}"),
    ("lsquor;", "\u{201a}"), ("lstrok;", "\u{142}"), ("lt", "<"), ("lt;", "<"),
    ("ltcc;", "\u{2aa6}"), ("ltcir;", "\u{2a79}"), ("ltdot;", "\u{22d6}"), ("lthree;", "\u{22cb}"),
    ("ltimes;", "\u{22c9}"), ("ltlarr;", "\u{2976}"), ("ltquest;", "\u{2a7b}"),
    ("ltrPar;", "\u{2996}"), ("ltri;", "\u{25c3}"), ("ltrie;", "\u{22b4}"), ("ltrif;", "\u{25c2}"),
    ("lurdshar;", "\u{294a}"), ("luruhar;", "\u{2966}"), ("lvertneqq;", "\u{2268}\u{fe00}"),
    ("lvnE;", "\u{2268}\u{fe00}"), ("mDDot;", "\u{223a}"), ("macr", "\u{af}"), ("macr;", "\u{af}"),
    ("male;", "\u{2642}"), ("malt;", "\u{2720}"), ("maltese;", "\u{2720}"), ("map;", "\u{21a6}"),
    ("mapsto;", "\u{21a6}"), ("mapstodown;", "\u{21a7}"), ("mapstoleft;", "\u{21a4}"),
    ("mapstoup;", "\u{21a5}"), ("marker;", "\u{25ae}"), ("mcomma;", "\u{2a29}"),
    ("mcy;", "\u{43c}"), ("mdash;", "\u{2014}"), ("measuredangle;", "\u{2221}"),
    ("mfr;", "\u{1d52a}"), ("mho;", "\u{2127}"), ("micro", "\u{b5}"), ("micro;", "\u{b5}"),
    ("mid;", "\u{2223}"), ("midast;", "*"), ("midcir;", "\u{2af0}"), ("middot", "\u{b7}"),
    ("middot;", "\u{b7}"), ("minus;", "\u{2212}"), ("minusb;", "\u{229f}"), ("minusd;", "\u{2238}"),
    ("minusdu;", "\u{2a2a}"), ("mlcp;", "\u{2adb}"), ("mldr;", "\u{2026}"), ("mnplus;", "\u{2213}"),
    ("models;", "\u{22a7}"), ("mopf;", "\u{1d55e}"), ("mp;", "\u{2213}"), ("mscr;", "\u{1d4c2}"),
    ("mstpos;", "\u{223e}"), ("mu;", "\u{3bc}"), ("multimap;", "\u{22b8}"), ("mumap;", "\u{22b8}"),
    ("nGg;", "\u{22d9}\u{338}"), ("nGt;", "\u{226b}\u{20d2}"), ("nGtv;", "\u{226b}\u{338}"),
    ("nLeftarrow;", "\u{21cd}"), ("nLeftrightarrow;", "\u{21ce}"), ("nLl;", "\u{22d8}\u{338}"),
    ("nLt;", "\u{226a}\u{20d2}"), ("nLtv;", "\u{226a}\u{338}"), ("nRightarrow;", "\u{21cf}"),
    ("nVDash;", "\u{22af}"), ("nVdash;", "\u{22ae}"), ("nabla;", "\u{2207}"),
    ("nacute;", "\u{144}"), ("nang;", "\u{2220}\u{20d2}"), ("nap;", "\u{2249}"),
    ("napE;", "\u{2a70}\u{338}"), ("napid;", "\u{224b}\u{338}"), ("napos;", "\u{149}"),
    ("napprox;", "\u{2249}"), ("natur;", "\u{266e}"), ("natural;", "\u{266e}"),
    ("naturals;", "\u{2115}"), ("nbsp", "\u{a0}"), ("nbsp;", "\u{a0}"),
    ("nbump;", "\u{224e}\u{338}"), ("nbumpe;", "\u{224f}\u{338}"), ("ncap;", "\u{2a43}"),
    ("ncaron;", "\u{148}"), ("ncedil;", "\u{146}"), ("ncong;", "\u{2247}"),
    ("ncongdot;", "\u{2a6d}\u{338}"), ("ncup;", "\u{2a42}"), ("ncy;", "\u{43d}"),
    ("ndash;", "\u{2013}"), ("ne;", "\u{2260}"), ("neArr;", "\u{21d7}"), ("nearhk;", "\u{2924}"),
    ("nearr;", "\u{2197}"), ("nearrow;", "\u{2197}"), ("nedot;", "\u{2250}\u{338}"),
    ("nequiv;", "\u{2262}"), ("nesear;", "\u{2928}"), ("nesim;", "\u{2242}\u{338}"),
    ("nexist;", "\u{2204}"), ("nexists;", "\u{2204}"), ("nfr;", "\u{1d52b}"),
    ("ngE;", "\u{2267}\u{338}"), ("nge;", "\u{2271}"), ("ngeq;", "\u{2271}"),
    ("ngeqq;", "\u{2267}\u{338}"), ("ngeqslant;", "\u{2a7e}\u{338}"), ("nges;", "\u{2a7e}\u{338}"),
    ("ngsim;", "\u{2275}"), ("ngt;", "\u{226f}"), ("ngtr;", "\u{226f}"), ("nhArr;", "\u{21ce}"),
    ("nharr;", "\u{21ae}"), ("nhpar;", "\u{2af2}"), ("ni;", "\u{220b}"), ("nis;", "\u{22fc}"),
    ("nisd;", "\u{22fa}"), ("niv;", "\u{220b}"), ("njcy;", "\u{45a}"), ("nlArr;", "\u{21cd}"),
    ("nlE;", "\u{2266}\u{338}"), ("nlarr;", "\u{219a}"), ("nldr;", "\u{2025}"),
    ("nle;", "\u{2270}"), ("nleftarrow;", "\u{219a}"), ("nleftrightarrow;", "\u{21ae}"),
    ("nleq;", "\u{2270}"), ("nleqq;", "\u{2266}\u{338}"), ("nleqslant;", "\u{2a7d}\u{338}"),
    ("nles;", "\u{2a7d}\u{338}"), ("nless;", "\u{226e}"), ("nlsim;", "\u{2274}"),
    ("nlt;", "\u{226e}"), ("nltri;", "\u{22ea}"), ("nltrie;", "\u{22ec}"), ("nmid;", "\u{2224}"),
    ("nopf;", "\u{1d55f}"), ("not", "\u{ac}"), ("not;", "\u{ac}"), ("notin;", "\u{2209}"),
    ("notinE;", "\u{22f9}\u{338}"), ("notindot;", "\u{22f5}\u{338}"), ("notinva;", "\u{2209}"),
    ("notinvb;", "\u{22f7}"), ("notinvc;", "\u{22f6}"), ("notni;", "\u{220c}"),
    ("notniva;", "\u{220c}"), ("notnivb;", "\u{22fe}"), ("notnivc;", "\u{22fd}"),
    ("npar;", "\u{2226}"), ("nparallel;", "\u{2226}"), ("nparsl;", "\u{2afd}\u{20e5}"),
    ("npart;", "\u{2202}\u{338}"), ("npolint;", "\u{2a14}"), ("npr;", "\u{2280}"),
    ("nprcue;", "\u{22e0}"), ("npre;", "\u{2aaf}\u{338}"), ("nprec;", "\u{2280}"),
    ("npreceq;", "\u{2aaf}\u{338}"), ("nrArr;", "\u{21cf}"), ("nrarr;", "\u{219b}"),
    ("nrarrc;", "\u{2933}\u{338}"), ("nrarrw;", "\u{219d}\u{338}"), ("nrightarrow;", "\u{219b}"),
    ("nrtri;", "\u{22eb}"), ("nrtrie;", "\u{22ed}"), ("nsc;", "\u{2281}"), ("nsccue;", "\u{22e1}"),
    ("nsce;", "\u{2ab0}\u{338}"), ("nscr;", "\u{1d4c3}"), ("nshortmid;", "\u{2224}"),
    ("nshortparallel;", "\u{2226}"), ("nsim;", "\u{2241}"), ("nsime;", "\u{2244}"),
    ("nsimeq;", "\u{2244}"), ("nsmid;", "\u{2224}"), ("nspar;", "\u{2226}"),
    ("nsqsube;", "\u{22e2}"), ("nsqsupe;", "\u{22e3}"), ("nsub;", "\u{2284}"),
    ("nsubE;", "\u{2ac5}\u{338}"), ("nsube;", "\u{2288}"), ("nsubset;", "\u{2282}\u{20d2}"),
    ("nsubseteq;", "\u{2288}"), ("nsubseteqq;", "\u{2ac5}\u{338}"), ("nsucc;", "\u{2281}"),
    ("nsucceq;", "\u{2ab0}\u{338}"), ("nsup;", "\u{2285}"), ("nsupE;", "\u{2ac6}\u{338}"),
    ("nsupe;", "\u{2289}"), ("nsupset;", "\u{2283}\u{20d2}"), ("nsupseteq;", "\u{2289}"),
    ("nsupseteqq;", "\u{2ac6}\u{338}"), ("ntgl;", "\u{2279}"), ("ntilde", "\u{f1}"),
    ("ntilde;", "\u{f1}"), ("ntlg;", "\u{2278}"), ("ntriangleleft;", "\u{22ea}"),
    ("ntrianglelefteq;", "\u{22ec}"), ("ntriangleright;", "\u{22eb}"),
    ("ntrianglerighteq;", "\u{22ed}"), ("nu;", "\u{3bd}"), ("num;", "#"), ("numero;", "\u{2116}"),
    ("numsp;", "\u{2007}"), ("nvDash;", "\u{22ad}"), ("nvHarr;", "\u{2904}"),
    ("nvap;", "\u{224d}\u{20d2}"), ("nvdash;", "\u{22ac}"), ("nvge;", "\u{2265}\u{20d2}"),
    ("nvgt;", ">\u{20d2}"), ("nvinfin;", "\u{29de}"), ("nvlArr;", "\u{2902}"),
    ("nvle;", "\u{2264}\u{20d2}"), ("nvlt;", "<\u{20d2}"), ("nvltrie;", "\u{22b4}\u{20d2}"),
    ("nvrArr;", "\u{2903}"), ("nvrtrie;", "\u{22b5}\u{20d2}"), ("nvsim;", "\u{223c}\u{20d2}"),
    ("nwArr;", "\u{21d6}"), ("nwarhk;", "\u{2923}"), ("nwarr;", "\u{2196}"),
    ("nwarrow;", "\u{2196}"), ("nwnear;", "\u{2927}"), ("oS;", "\u{24c8}"), ("oacute", "\u{f3}"),
    ("oacute;", "\u{f3}"), ("oast;", "\u{229b}"), ("ocir;", "\u{229a}"), ("ocirc", "\u{f4}"),
    ("ocirc;", "\u{f4}"), ("ocy;", "\u{43e}"), ("odash;", "\u{229d}"), ("odblac;", "\u{151}"),
    ("odiv;", "\u{2a38}"), ("odot;", "\u{2299}"), ("odsold;", "\u{29bc}"), ("oelig;", "\u{153}"),
    ("ofcir;", "\u{29bf}"), ("ofr;", "\u{1d52c}"), ("ogon;", "\u{2db}"), ("ograve", "\u{f2}"),
    ("ograve;", "\u{f2}"), ("ogt;", "\u{29c1}"), ("ohbar;", "\u{29b5}"), ("ohm;", "\u{3a9}"),
    ("oint;", "\u{222e}"), ("olarr;", "\u{21ba}"), ("olcir;", "\u{29be}"), ("olcross;", "\u{29bb}"),
    ("oline;", "\u{203e}"), ("olt;", "\u{29c0}"), ("omacr;", "\u{14d}"), ("omega;", "\u{3c9}"),
    ("omicron;", "\u{3bf}"), ("omid;", "\u{29b6}"), ("ominus;", "\u{2296}"), ("oopf;", "\u{1d560}"),
    ("opar;", "\u{29b7}"), ("operp;", "\u{29b9}"), ("oplus;", "\u{2295}"), ("or;", "\u{2228}"),
    ("orarr;", "\u{21bb}"), ("ord;", "\u{2a5d}"), ("order;", "\u{2134}"), ("orderof;", "\u{2134}"),
    ("ordf", "\u{aa}"), ("ordf;", "\u{aa}"), ("ordm", "\u{ba}"), ("ordm;", "\u{ba}"),
    ("origof;", "\u{22b6}"), ("oror;", "\u{2a56}"), ("orslope;", "\u{2a57}"), ("orv;", "\u{2a5b}"),
    ("oscr;", "\u{2134}"), ("oslash", "\u{f8}"), ("oslash;", "\u{f8}"), ("osol;", "\u{2298}"),
    ("otilde", "\u{f5}"), ("otilde;", "\u{f5}"), ("otimes;", "\u{2297}"), ("otimesas;", "\u{2a36}"),
    ("ouml", "\u{f6}"), ("ouml;", "\u{f6}"), ("ovbar;", "\u{233d}"), ("par;", "\u{2225}"),
    ("para", "\u{b6}"), ("para;", "\u{b6}"), ("parallel;", "\u{2225}"), ("parsim;", "\u{2af3}"),
    ("parsl;", "\u{2afd}"), ("part;", "\u{2202}"), ("pcy;", "\u{43f}"), ("percnt;", "%"),
    ("period;", "."), ("permil;", "\u{2030}"), ("perp;", "\u{22a5}"), ("pertenk;", "\u{2031}"),
    ("pfr;", "\u{1d52d}"), ("phi;", "\u{3c6}"), ("phiv;", "\u{3d5}"), ("phmmat;", "\u{2133}"),
    ("phone;", "\u{260e}"), ("pi;", "\u{3c0}"), ("pitchfork;", "\u{22d4}"), ("piv;", "\u{3d6}"),
    ("planck;", "\u{210f}"), ("planckh;", "\u{210e}"), ("plankv;", "\u{210f}"), ("plus;", "+"),
    ("plusacir;", "\u{2a23}"), ("plusb;", "\u{229e}"), ("pluscir;", "\u{2a22}"),
    ("plusdo;", "\u{2214}"), ("plusdu;", "\u{2a25}"), ("pluse;", "\u{2a72}"), ("plusmn", "\u{b1}"),
    ("plusmn;", "\u{b1}"), ("plussim;", "\u{2a26}"), ("plustwo;", "\u{2a27}"), ("pm;", "\u{b1}"),
    ("pointint;", "\u{2a15}"), ("popf;", "\u{1d561}"), ("pound", "\u{a3}"), ("pound;", "\u{a3}"),
    ("pr;", "\u{227a}"), ("prE;", "\u{2ab3}"), ("prap;", "\u{2ab7}"), ("prcue;", "\u{227c}"),
    ("pre;", "\u{2aaf}"), ("prec;", "\u{227a}"), ("precapprox;", "\u{2ab7}"),
    ("preccurlyeq;", "\u{227c}"), ("preceq;", "\u{2aaf}"), ("precnapprox;", "\u{2ab9}"),
    ("precneqq;", "\u{2ab5}"), ("precnsim;", "\u{22e8}"), ("precsim;", "\u{227e}"),
    ("prime;", "\u{2032}"), ("primes;", "\u{2119}"), ("prnE;", "\u{2ab5}"), ("prnap;", "\u{2ab9}"),
    ("prnsim;", "\u{22e8}"), ("prod;", "\u{220f}"), ("profalar;", "\u{232e}"),
    ("profline;", "\u{2312}"), ("profsurf;", "\u{2313}"), ("prop;", "\u{221d}"),
    ("propto;", "\u{221d}"), ("prsim;", "\u{227e}"), ("prurel;", "\u{22b0}"),
    ("pscr;", "\u{1d4c5}"), ("psi;", "\u{3c8}"), ("puncsp;", "\u{2008}"), ("qfr;", "\u{1d52e}"),
    ("qint;", "\u{2a0c}"), ("qopf;", "\u{1d562}"), ("qprime;", "\u{2057}"), ("qscr;", "\u{1d4c6}"),
    ("quaternions;", "\u{210d}"), ("quatint;", "\u{2a16}"), ("quest;", "?"),
    ("questeq;", "\u{225f}"), ("quot", "\u{22}"), ("quot;", "\u{22}"), ("rAarr;", "\u{21db}"),
    ("rArr;", "\u{21d2}"), ("rAtail;", "\u{291c}"), ("rBarr;", "\u{290f}"), ("rHar;", "\u{2964}"),
    ("race;", "\u{223d}\u{331}"), ("racute;", "\u{155}"), ("radic;", "\u{221a}"),
    ("raemptyv;", "\u{29b3}"), ("rang;", "\u{27e9}"), ("rangd;", "\u{2992}"),
    ("range;", "\u{29a5}"), ("rangle;", "\u{27e9}"), ("raquo", "\u{bb}"), ("raquo;", "\u{bb}"),
    ("rarr;", "\u{2192}"), ("rarrap;", "\u{2975}"), ("rarrb;", "\u{21e5}"),
    ("rarrbfs;", "\u{2920}"), ("rarrc;", "\u{2933}"), ("rarrfs;", "\u{291e}"),
    ("rarrhk;", "\u{21aa}"), ("rarrlp;", "\u{21ac}"), ("rarrpl;", "\u{2945}"),
    ("rarrsim;", "\u{2974}"), ("rarrtl;", "\u{21a3}"), ("rarrw;", "\u{219d}"),
    ("ratail;", "\u{291a}"), ("ratio;", "\u{2236}"), ("rationals;", "\u{211a}"),
    ("rbarr;", "\u{290d}"), ("rbbrk;", "\u{2773}"), ("rbrace;", "}"), ("rbrack;", "]"),
    ("rbrke;", "\u{298c}"), ("rbrksld;", "\u{298e}"), ("rbrkslu;", "\u{2990}"),
    ("rcaron;", "\u{159}"), ("rcedil;", "\u{157}"), ("rceil;", "\u{2309}"), ("rcub;", "}"),
    ("rcy;", "\u{440}"), ("rdca;", "\u{2937}"), ("rdldhar;", "\u{2969}"), ("rdquo;", "\u{201d}"),
    ("rdquor;", "\u{201d}"), ("rdsh;", "\u{21b3}"), ("real;", "\u{211c}"), ("realine;", "\u{211b}"),
    ("realpart;", "\u{211c}"), ("reals;", "\u{211d}"), ("rect;", "\u{25ad}"), ("reg", "\u{ae}"),
    ("reg;", "\u{ae}"), ("rfisht;", "\u{297d}"), ("rfloor;", "\u{230b}"), ("rfr;", "\u{1d52f}"),
    ("rhard;", "\u{21c1}"), ("rharu;", "\u{21c0}"), ("rharul;", "\u{296c}"), ("rho;", "\u{3c1}"),
    ("rhov;", "\u{3f1}"), ("rightarrow;", "\u{2192}"), ("rightarrowtail;", "\u{21a3}"),
    ("rightharpoondown;", "\u{21c1}"), ("rightharpoonup;", "\u{21c0}"),
    ("rightleftarrows;", "\u{21c4}"), ("rightleftharpoons;", "\u{21cc}"),
    ("rightrightarrows;", "\u{21c9}"), ("rightsquigarrow;", "\u{219d}"),
    ("rightthreetimes;", "\u{22cc}"), ("ring;", "\u{2da}"), ("risingdotseq;", "\u{2253}"),
    ("rlarr;", "\u{21c4}"), ("rlhar;", "\u{21cc}"), ("rlm;", "\u{200f}"), ("rmoust;", "\u{23b1}"),
    ("rmoustache;", "\u{23b1}"), ("rnmid;", "\u{2aee}"), ("roang;", "\u{27ed}"),
    ("roarr;", "\u{21fe}"), ("robrk;", "\u{27e7}"), ("ropar;", "\u{2986}"), ("ropf;", "\u{1d563}"),
    ("roplus;", "\u{2a2e}"), ("rotimes;", "\u{2a35}"), ("rpar;", ")"), ("rpargt;", "\u{2994}"),
    ("rppolint;", "\u{2a12}"), ("rrarr;", "\u{21c9}"), ("rsaquo;", "\u{203a}"),
    ("rscr;", "\u{1d4c7}"), ("rsh;", "\u{21b1}"), ("rsqb;", "]"), ("rsquo;", "\u{2019}"),
    ("rsquor;", "\u{2019}"), ("rthree;", "\u{22cc}"), ("rtimes;", "\u{22ca}"),
    ("rtri;", "\u{25b9}"), ("rtrie;", "\u{22b5}"), ("rtrif;", "\u{25b8}"),
    ("rtriltri;", "\u{29ce}"), ("ruluhar;", "\u{2968}"), ("rx;", "\u{211e}"),
    ("sacute;", "\u{15b}"), ("sbquo;", "\u{201a}"), ("sc;", "\u{227b}"), ("scE;", "\u{2ab4}"),
    ("scap;", "\u{2ab8}"), ("scaron;", "\u{161}"), ("sccue;", "\u{227d}"), ("sce;", "\u{2ab0}"),
    ("scedil;", "\u{15f}"), ("scirc;", "\u{15d}"), ("scnE;", "\u{2ab6}"), ("scnap;", "\u{2aba}"),
    ("scnsim;", "\u{22e9}"), ("scpolint;", "\u{2a13}"), ("scsim;", "\u{227f}"), ("scy;", "\u{441}"),
    ("sdot;", "\u{22c5}"), ("sdotb;", "\u{22a1}"), ("sdote;", "\u{2a66}"), ("seArr;", "\u{21d8}"),
    ("searhk;", "\u{2925}"), ("searr;", "\u{2198}"), ("searrow;", "\u{2198}"), ("sect", "\u{a7}"),
    ("sect;", "\u{a7}"), ("semi;", ";"), ("seswar;", "\u{2929}"), ("setminus;", "\u{2216}"),
    ("setmn;", "\u{2216}"), ("sext;", "\u{2736}"), ("sfr;", "\u{1d530}"), ("sfrown;", "\u{2322}"),
    ("sharp;", "\u{266f}"), ("shchcy;", "\u{449}"), ("shcy;", "\u{448}"), ("shortmid;", "\u{2223}"),
    ("shortparallel;", "\u{2225}"), ("shy", "\u{ad}"), ("shy;", "\u{ad}"), ("sigma;", "\u{3c3}"),
    ("sigmaf;", "\u{3c2}"), ("sigmav;", "\u{3c2}"), ("sim;", "\u{223c}"), ("simdot;", "\u{2a6a}"),
    ("sime;", "\u{2243}"), ("simeq;", "\u{2243}"), ("simg;", "\u{2a9e}"), ("simgE;", "\u{2aa0}"),
    ("siml;", "\u{2a9d}"), ("simlE;", "\u{2a9f}"), ("simne;", "\u{2246}"), ("simplus;", "\u{2a24}"),
    ("simrarr;", "\u{2972}"), ("slarr;", "\u{2190}"), ("smallsetminus;", "\u{2216}"),
    ("smashp;", "\u{2a33}"), ("smeparsl;", "\u{29e4}"), ("smid;", "\u{2223}"),
    ("smile;", "\u{2323}"), ("smt;", "\u{2aaa}"), ("smte;", "\u{2aac}"),
    ("smtes;", "\u{2aac}\u{fe00}"), ("softcy;", "\u{44c}"), ("sol;", "/"), ("solb;", "\u{29c4}"),
    ("solbar;", "\u{233f}"), ("sopf;", "\u{1d564}"), ("spades;", "\u{2660}"),
    ("spadesuit;", "\u{2660}"), ("spar;", "\u{2225}"), ("sqcap;", "\u{2293}"),
    ("sqcaps;", "\u{2293}\u{fe00}"), ("sqcup;", "\u{2294}"), ("sqcups;", "\u{2294}\u{fe00}"),
    ("sqsub;", "\u{228f}"), ("sqsube;", "\u{2291}"), ("sqsubset;", "\u{228f}"),
    ("sqsubseteq;", "\u{2291}"), ("sqsup;", "\u{2290}"), ("sqsupe;", "\u{2292}"),
    ("sqsupset;", "\u{2290}"), ("sqsupseteq;", "\u{2292}"), ("squ;", "\u{25a1}"),
    ("square;", "\u{25a1}"), ("squarf;", "\u{25aa}"), ("squf;", "\u{25aa}"), ("srarr;", "\u{2192}"),
    ("sscr;", "\u{1d4c8}"), ("ssetmn;", "\u{2216}"), ("ssmile;", "\u{2323}"),
    ("sstarf;", "\u{22c6}"), ("star;", "\u{2606}"), ("starf;", "\u{2605}"),
    ("straightepsilon;", "\u{3f5}"), ("straightphi;", "\u{3d5}"), ("strns;", "\u{af}"),
    ("sub;", "\u{2282}"), ("subE;", "\u{2ac5}"), ("subdot;", "\u{2abd}"), ("sube;", "\u{2286}"),
    ("subedot;", "\u{2ac3}"), ("submult;", "\u{2ac1}"), ("subnE;", "\u{2acb}"),
    ("subne;", "\u{228a}"), ("subplus;", "\u{2abf}"), ("subrarr;", "\u{2979}"),
    ("subset;", "\u{2282}"), ("subseteq;", "\u{2286}"), ("subseteqq;", "\u{2ac5}"),
    ("subsetneq;", "\u{228a}"), ("subsetneqq;", "\u{2acb}"), ("subsim;", "\u{2ac7}"),
    ("subsub;", "\u{2ad5}"), ("subsup;", "\u{2ad3}"), ("succ;", "\u{227b}"),
    ("succapprox;", "\u{2ab8}"), ("succcurlyeq;", "\u{227d}"), ("succeq;", "\u{2ab0}"),
    ("succnapprox;", "\u{2aba}"), ("succneqq;", "\u{2ab6}"), ("succnsim;", "\u{22e9}"),
    ("succsim;", "\u{227f}"), ("sum;", "\u{2211}"), ("sung;", "\u{266a}"), ("sup1", "\u{b9}"),
    ("sup1;", "\u{b9}"), ("sup2", "\u{b2}"), ("sup2;", "\u{b2}"), ("sup3", "\u{b3}"),
    ("sup3;", "\u{b3}"), ("sup;", "\u{2283}"), ("supE;", "\u{2ac6}"), ("supdot;", "\u{2abe}"),
    ("supdsub;", "\u{2ad8}"), ("supe;", "\u{2287}"), ("supedot;", "\u{2ac4}"),
    ("suphsol;", "\u{27c9}"), ("suphsub;", "\u{2ad7}"), ("suplarr;", "\u{297b}"),
    ("supmult;", "\u{2ac2}"), ("supnE;", "\u{2acc}"), ("supne;", "\u{228b}"),
    ("supplus;", "\u{2ac0}"), ("supset;", "\u{2283}"), ("supseteq;", "\u{2287}"),
    ("supseteqq;", "\u{2ac6}"), ("supsetneq;", "\u{228b}"), ("supsetneqq;", "\u{2acc}"),
    ("supsim;", "\u{2ac8}"), ("supsub;", "\u{2ad4}"), ("supsup;", "\u{2ad6}"),
    ("swArr;", "\u{21d9}"), ("swarhk;", "\u{2926}"), ("swarr;", "\u{2199}"),
    ("swarrow;", "\u{2199}"), ("swnwar;", "\u{292a}"), ("szlig", "\u{df}"), ("szlig;", "\u{df}"),
    ("target;", "\u{2316}"), ("tau;", "\u{3c4}"), ("tbrk;", "\u{23b4}"), ("tcaron;", "\u{165}"),
    ("tcedil;", "\u{163}"), ("tcy;", "\u{442}"), ("tdot;", "\u{20db}"), ("telrec;", "\u{2315}"),
    ("tfr;", "\u{1d531}"), ("there4;", "\u{2234}"), ("therefore;", "\u{2234}"),
    ("theta;", "\u{3b8}"), ("thetasym;", "\u{3d1}"), ("thetav;", "\u{3d1}"),
    ("thickapprox;", "\u{2248}"), ("thicksim;", "\u{223c}"), ("thinsp;", "\u{2009}"),
    ("thkap;", "\u{2248}"), ("thksim;", "\u{223c}"), ("thorn", "\u{fe}"), ("thorn;", "\u{fe}"),
    ("tilde;", "\u{2dc}"), ("times", "\u{d7}"), ("times;", "\u{d7}"), ("timesb;", "\u{22a0}"),
    ("timesbar;", "\u{2a31}"), ("timesd;", "\u{2a30}"), ("tint;", "\u{222d}"),
    ("toea;", "\u{2928}"), ("top;", "\u{22a4}"), ("topbot;", "\u{2336}"), ("topcir;", "\u{2af1}"),
    ("topf;", "\u{1d565}"), ("topfork;", "\u{2ada}"), ("tosa;", "\u{2929}"),
    ("tprime;", "\u{2034}"), ("trade;", "\u{2122}"), ("triangle;", "\u{25b5}"),
    ("triangledown;", "\u{25bf}"), ("triangleleft;", "\u{25c3}"), ("trianglelefteq;", "\u{22b4}"),
    ("triangleq;", "\u{225c}"), ("triangleright;", "\u{25b9}"), ("trianglerighteq;", "\u{22b5}"),
    ("tridot;", "\u{25ec}"), ("trie;", "\u{225c}"), ("triminus;", "\u{2a3a}"),
    ("triplus;", "\u{2a39}"), ("trisb;", "\u{29cd}"), ("tritime;", "\u{2a3b}"),
    ("trpezium;", "\u{23e2}"), ("tscr;", "\u{1d4c9}"), ("tscy;", "\u{446}"), ("tshcy;", "\u{45b}"),
    ("tstrok;", "\u{167}"), ("twixt;", "\u{226c}"), ("twoheadleftarrow;", "\u{219e}"),
    ("twoheadrightarrow;", "\u{21a0}"), ("uArr;", "\u{21d1}"), ("uHar;", "\u{2963}"),
    ("uacute", "\u{fa}"), ("uacute;", "\u{fa}"), ("uarr;", "\u{2191}"), ("ubrcy;", "\u{45e}"),
    ("ubreve;", "\u{16d}"), ("ucirc", "\u{fb}"), ("ucirc;", "\u{fb}"), ("ucy;", "\u{443}"),
    ("udarr;", "\u{21c5}"), ("udblac;", "\u{171}"), ("udhar;", "\u{296e}"), ("ufisht;", "\u{297e}"),
    ("ufr;", "\u{1d532}"), ("ugrave", "\u{f9}"), ("ugrave;", "\u{f9}"), ("uharl;", "\u{21bf}"),
    ("uharr;", "\u{21be}"), ("uhblk;", "\u{2580}"), ("ulcorn;", "\u{231c}"),
    ("ulcorner;", "\u{231c}"), ("ulcrop;", "\u{230f}"), ("ultri;", "\u{25f8}"),
    ("umacr;", "\u{16b}"), ("uml", "\u{a8}"), ("uml;", "\u{a8}"), ("uogon;", "\u{173}"),
    ("uopf;", "\u{1d566}"), ("uparrow;", "\u{2191}"), ("updownarrow;", "\u{2195}"),
    ("upharpoonleft;", "\u{21bf}"), ("upharpoonright;", "\u{21be}"), ("uplus;", "\u{228e}"),
    ("upsi;", "\u{3c5}"), ("upsih;", "\u{3d2}"), ("upsilon;", "\u{3c5}"),
    ("upuparrows;", "\u{21c8}"), ("urcorn;", "\u{231d}"), ("urcorner;", "\u{231d}"),
    ("urcrop;", "\u{230e}"), ("uring;", "\u{16f}"), ("urtri;", "\u{25f9}"), ("uscr;", "\u{1d4ca}"),
    ("utdot;", "\u{22f0}"), ("utilde;", "\u{169}"), ("utri;", "\u{25b5}"), ("utrif;", "\u{25b4}"),
    ("uuarr;", "\u{21c8}"), ("uuml", "\u{fc}"), ("uuml;", "\u{fc}"), ("uwangle;", "\u{29a7}"),
    ("vArr;", "\u{21d5}"), ("vBar;", "\u{2ae8}"), ("vBarv;", "\u{2ae9}"), ("vDash;", "\u{22a8}"),
    ("vangrt;", "\u{299c}"), ("varepsilon;", "\u{3f5}"), ("varkappa;", "\u{3f0}"),
    ("varnothing;", "\u{2205}"), ("varphi;", "\u{3d5}"), ("varpi;", "\u{3d6}"),
    ("varpropto;", "\u{221d}"), ("varr;", "\u{2195}"), ("varrho;", "\u{3f1}"),
    ("varsigma;", "\u{3c2}"), ("varsubsetneq;", "\u{228a}\u{fe00}"),
    ("varsubsetneqq;", "\u{2acb}\u{fe00}"), ("varsupsetneq;", "\u{228b}\u{fe00}"),
    ("varsupsetneqq;", "\u{2acc}\u{fe00}"), ("vartheta;", "\u{3d1}"),
    ("vartriangleleft;", "\u{22b2}"), ("vartriangleright;", "\u{22b3}"), ("vcy;", "\u{432}"),
    ("vdash;", "\u{22a2}"), ("vee;", "\u{2228}"), ("veebar;", "\u{22bb}"), ("veeeq;", "\u{225a}"),
    ("vellip;", "\u{22ee}"), ("verbar;", "|"), ("vert;", "|"), ("vfr;", "\u{1d533}"),
    ("vltri;", "\u{22b2}"), ("vnsub;", "\u{2282}\u{20d2}"), ("vnsup;", "\u{2283}\u{20d2}"),
    ("vopf;", "\u{1d567}"), ("vprop;", "\u{221d}"), ("vrtri;", "\u{22b3}"), ("vscr;", "\u{1d4cb}"),
    ("vsubnE;", "\u{2acb}\u{fe00}"), ("vsubne;", "\u{228a}\u{fe00}"),
    ("vsupnE;", "\u{2acc}\u{fe00}"), ("vsupne;", "\u{228b}\u{fe00}"), ("vzigzag;", "\u{299a}"),
    ("wcirc;", "\u{175}"), ("wedbar;", "\u{2a5f}"), ("wedge;", "\u{2227}"), ("wedgeq;", "\u{2259}"),
    ("weierp;", "\u{2118}"), ("wfr;", "\u{1d534}"), ("wopf;", "\u{1d568}"), ("wp;", "\u{2118}"),
    ("wr;", "\u{2240}"), ("wreath;", "\u{2240}"), ("wscr;", "\u{1d4cc}"), ("xcap;", "\u{22c2}"),
    ("xcirc;", "\u{25ef}"), ("xcup;", "\u{22c3}"), ("xdtri;", "\u{25bd}"), ("xfr;", "\u{1d535}"),
    ("xhArr;", "\u{27fa}"), ("xharr;", "\u{27f7}"), ("xi;", "\u{3be}"), ("xlArr;", "\u{27f8}"),
    ("xlarr;", "\u{27f5}"), ("xmap;", "\u{27fc}"), ("xnis;", "\u{22fb}"), ("xodot;", "\u{2a00}"),
    ("xopf;", "\u{1d569}"), ("xoplus;", "\u{2a01}"), ("xotime;", "\u{2a02}"),
    ("xrArr;", "\u{27f9}"), ("xrarr;", "\u{27f6}"), ("xscr;", "\u{1d4cd}"), ("xsqcup;", "\u{2a06}"),
    ("xuplus;", "\u{2a04}"), ("xutri;", "\u{25b3}"), ("xvee;", "\u{22c1}"), ("xwedge;", "\u{22c0}"),
    ("yacute", "\u{fd}"), ("yacute;", "\u{fd}"), ("yacy;", "\u{44f}"), ("ycirc;", "\u{177}"),
    ("ycy;", "\u{44b}"), ("yen", "\u{a5}"), ("yen;", "\u{a5}"), ("yfr;", "\u{1d536}"),
    ("yicy;", "\u{457}"), ("yopf;", "\u{1d56a}"), ("yscr;", "\u{1d4ce}"), ("yucy;", "\u{44e}"),
    ("yuml", "\u{ff}"), ("yuml;", "\u{ff}"), ("zacute;", "\u{17a}"), ("zcaron;", "\u{17e}"),
    ("zcy;", "\u{437}"), ("zdot;", "\u{17c}"), ("zeetrf;", "\u{2128}"), ("zeta;", "\u{3b6}"),
    ("zfr;", "\u{1d537}"), ("zhcy;", "\u{436}"), ("zigrarr;", "\u{21dd}"), ("zopf;", "\u{1d56b}"),
    ("zscr;", "\u{1d4cf}"), ("zwj;", "\u{200d}"), ("zwnj;", "\u{200c}"),
];

/// `_invalid_charrefs`: what a numeric reference to 0, to a carriage return or to 0x80 to 0x9F
/// stands for (Windows-1252's characters for the C1 controls), by code point.
#[rustfmt::skip]
const INVALID_CHARREFS: [(u32, &str); 34] = [
    (0x00, "\u{fffd}"), (0x0d, "\u{d}"), (0x80, "\u{20ac}"), (0x81, "\u{81}"), (0x82, "\u{201a}"),
    (0x83, "\u{192}"), (0x84, "\u{201e}"), (0x85, "\u{2026}"), (0x86, "\u{2020}"),
    (0x87, "\u{2021}"), (0x88, "\u{2c6}"), (0x89, "\u{2030}"), (0x8a, "\u{160}"),
    (0x8b, "\u{2039}"), (0x8c, "\u{152}"), (0x8d, "\u{8d}"), (0x8e, "\u{17d}"), (0x8f, "\u{8f}"),
    (0x90, "\u{90}"), (0x91, "\u{2018}"), (0x92, "\u{2019}"), (0x93, "\u{201c}"),
    (0x94, "\u{201d}"), (0x95, "\u{2022}"), (0x96, "\u{2013}"), (0x97, "\u{2014}"),
    (0x98, "\u{2dc}"), (0x99, "\u{2122}"), (0x9a, "\u{161}"), (0x9b, "\u{203a}"), (0x9c, "\u{153}"),
    (0x9d, "\u{9d}"), (0x9e, "\u{17e}"), (0x9f, "\u{178}"),
];
