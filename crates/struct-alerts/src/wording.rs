//! The words on a card that says a monitor crossed a line: the bold sentence and the small line's
//! facts.
//!
//! [`Wording`] is what the card's sentence rules hand the renderer ([`crate::render`]). The sentence
//! holds what is checked and its worst value, never the limit; the limit, the window and a ratio's
//! parts go to the small line. Three layers write the sentence, and the first that answers wins:
//!
//! 1. The monitor's own `presentation` headline ([`Presentation::headline_for`]), when every slot it
//!    names has a value this time ([`fill_presentation_text`]).
//! 2. A plain-English sentence for a shape it recognises: a share of matching spans, log lines or
//!    metric series (`A / B * 100` or `A / max(B, floor) * 100`, which [`analyze_ratio`] tells), a
//!    count, a rate, a duration's percentile or average, another field's aggregation, or a metric,
//!    named by the display name the metric catalog gives it ([`MetricDisplay`]).
//! 3. The catch-all ([`fallback_sentence`]): `<monitor title> — <value>` when the monitor has a
//!    title, else `<name> is <value>`.
//!
//! [`condition_wording`] words a monitor written in the condition language, [`template_wording`] a
//! monitor made from a template. Every name, filter and value they write is escaped for Slack, as
//! Python escapes it: the one exception is a span kind a filter keeps (`kind = 'server'`), which the
//! noun `server spans` holds as the filter wrote it.
//!
//! The pieces other cards word themselves with are public too: a filter's top-level conditions
//! ([`conditions`], [`equals`]), the service they name ([`subject`]), what a query counts ([`noun`],
//! [`severity_noun`]), the chip for the conditions left ([`summary`], [`is_counted_summary`]), the
//! limit ([`limit_text`]) and the comparison ([`threshold_op`]).
//!
//! Filters and formulas are read with the [`Parser`] the caller passes, as Struct QL parses them.
//! A function answers `None` where Python raises, and where the parser can't say what Python's
//! parser answers (a text Struct QL's parser gives no answer for). Python's regular expressions are
//! written by hand, each beside its pattern, with Python's rules for `\d` ([`py::is_decimal`]) and
//! `$`.

use std::collections::{BTreeMap, BTreeSet};

use struct_ql::contract::{Detect, Duration, Formula, MetricTime, Monitor, Query, Signal};
use struct_ql::json::Json;
use struct_ql::parse::{FilterNode, FormulaNode, FuncArg, Value};
use struct_ql::parser::{ParseFailure, Parser};
use struct_ql::presentation::VALUE_SLOT;

use crate::seams::{MetricDisplay, Presentation};
use crate::shared::print_filter;
use crate::{format, groups, mrkdwn, presentation, py, units};

/// The keys whose value names a monitor's service.
const SERVICE_KEYS: [&str; 4] = ["service.name", "resource", "resource.name", "service"];

/// Conditions longer than this together are counted, never cut inside a value.
const MAX_CONDITION: usize = 48;

/// OpenTelemetry's severity ranges (a `SeverityNumber` of 13 to 16 is WARN, 17 to 20 ERROR and 21
/// to 24 FATAL), highest first: a count of log lines kept to one of them reads as its noun, `logged
/// 93 error lines`.
const SEVERITY_BY_NUMBER: [(f64, &str); 3] = [
    (21.0, "fatal lines"),
    (17.0, "error lines"),
    (13.0, "warning-or-worse lines"),
];

/// The time reducers whose values add up across a metric's series, so a share of their sum is a
/// share of the whole.
const ADDITIVE_METRIC_TIME: [MetricTime; 4] = [
    MetricTime::Increase,
    MetricTime::Rate,
    MetricTime::Latest,
    MetricTime::Avg,
];

/// What a card says: its sentence and the facts its small line can show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wording {
    /// The bold sentence, as escaped mrkdwn, without its bold markers.
    pub sentence: String,
    /// The unit of the value the sentence names, in the condition language's spelling.
    pub unit: Option<String>,
    /// The limit as the small line writes it: `limit 5%`, `floor 10/s`, `fires on any`.
    pub limit_text: Option<String>,
    /// The window as the small line writes it: `last 15 min`.
    pub window_text: Option<String>,
    /// A ratio's parts: `72 of 1,240 spans`.
    pub parts_text: Option<String>,
    /// A formula's expression, for the sentence that falls back to the value alone.
    pub detail_text: Option<String>,
    /// The monitor's own `presentation.detail`: kept on the small line, never dropped to fit it.
    pub custom_detail: Option<String>,
    /// What the filter leaves out (`not 'Failed to detach context'`): secondary, each kept whole or
    /// dropped whole.
    pub extras: Vec<String>,
    /// Whether the sentence starts with the monitor's title (the fallback sentence), so the line
    /// above the card shows only the level and doesn't repeat the title.
    pub uses_monitor_title: bool,
}

impl Wording {
    /// A wording with its sentence and the four facts every sentence rule gives; the rest as Python
    /// defaults them (no detail, no custom detail, no extras, not the monitor's title).
    pub fn new(
        sentence: impl Into<String>,
        unit: Option<String>,
        limit_text: Option<String>,
        window_text: Option<String>,
        parts_text: Option<String>,
    ) -> Wording {
        Wording {
            sentence: sentence.into(),
            unit,
            limit_text,
            window_text,
            parts_text,
            detail_text: None,
            custom_detail: None,
            extras: Vec::new(),
            uses_monitor_title: false,
        }
    }
}

/// What [`condition_wording`] is told besides the monitor's document: the firing's facts and what
/// the card around the sentence says.
#[derive(Clone, Copy, Debug)]
pub struct WordingInput<'a> {
    /// The firing's facts, as the evaluator records them (`evaluation_details.facts`): `current`,
    /// the value compared, and `operands`, each query's and formula's value by name. Read as Python
    /// reads a mapping: no facts, or facts that are empty, `0`, `false` or empty text, are an empty
    /// mapping; other facts that aren't an object, or `operands` like that, make the wording `None`
    /// where it reads them, as Python raises there. A number is an integer or a float, and `true` and
    /// `false` count as 1 and 0, except as a slot's value.
    pub facts: Option<&'a Json>,
    /// The value the sentence names when the facts hold no number for it: the firing's own value.
    pub fallback_value: Option<f64>,
    /// The monitor's evaluation window, in seconds: the small line's window when the condition
    /// names none of its own.
    pub window_seconds: i64,
    /// The unit of the value compared, in the condition language's spelling; empty text is none.
    pub unit: Option<&'a str>,
    /// The firing's group: its keys and values, each key once, in the group's order. A value is
    /// written as Python's `str` writes it ([`py::str_of`]).
    pub group: &'a [(String, Json)],
    /// The monitor's presentation block, if it has one.
    pub presentation: Option<&'a Presentation>,
    /// What the metric catalog says of the metrics the condition reads.
    pub metric_display: &'a MetricDisplay,
    /// What the card already says above the sentence: the monitor's name, or empty text. A
    /// condition whose value it (or a group value) names isn't named again.
    pub heading: &'a str,
    /// Nouns for group keys of the host's own, as [`groups::group_noun`] takes them: the sentence
    /// for a value never seen before names its key's noun (`from a new route`).
    pub extra_nouns: &'a BTreeMap<String, String>,
}

/// What a `presentation` text's slots are filled from: [`fill_presentation_text`]'s arguments
/// besides the text.
#[derive(Clone, Copy, Debug)]
pub struct Slots<'a> {
    /// The monitor's document: a slot naming a query or formula takes its unit from it.
    pub doc: &'a Monitor,
    /// The value compared (`{value}`, and the slot named `on`); `None` when there is none.
    pub current: Option<f64>,
    /// The name of the query or formula the detect compares.
    pub on: &'a str,
    /// The unit `{value}` and the slot named `on` are written in.
    pub shown_unit: Option<&'a str>,
    /// The firing's facts, read as [`WordingInput::facts`] says: each of their `operands` fills the
    /// slot of its name, a slot whose operand is not an integer or a float has no value.
    pub facts: Option<&'a Json>,
    /// The firing's group, for `{group.<key>}` slots.
    pub group: &'a [(String, Json)],
    /// What the metric catalog says of the metrics the condition reads: a metric query's slot is
    /// written in its metric's unit.
    pub metric_display: &'a MetricDisplay,
}

/// A share of a population that a formula measures, as [`analyze_ratio`] finds it: `num / den`, or
/// `num / max(den, floor)`.
#[derive(Clone, Debug, PartialEq)]
pub struct RatioAnalysis<'d> {
    /// The query that counts the part.
    pub num: &'d Query,
    /// The query that counts the whole.
    pub den: &'d Query,
    /// The whole's top-level filter conditions.
    pub den_conds: Vec<FilterNode>,
    /// The part's conditions that the whole doesn't have: what makes the part, in its filter's
    /// order.
    pub extra: Vec<FilterNode>,
    /// The `floor` of `max(den, floor)`, if the formula has one.
    pub floor: Option<f64>,
    /// Whether both queries read a metric; else both count spans or log lines.
    pub is_metric: bool,
}

/// The sentence for one query or formula, with what a sentence rule hands on: the shared inputs.
struct Context<'a> {
    doc: &'a Monitor,
    /// The value compared, written with its unit.
    value: &'a str,
    display: &'a MetricDisplay,
    /// The heading and the group's values, lower-cased: what the card already says.
    known: &'a str,
    heading: &'a str,
    /// The presentation's subject, when it holds text.
    subject_override: Option<&'a str>,
    extra_nouns: &'a BTreeMap<String, String>,
    parser: &'a dyn Parser,
}

/// A share's sentence, its parts (`72 of 1,240 spans`) and what its filter leaves out.
type ShareWords = (String, Option<String>, Vec<String>);

/// `fallback_sentence`: the catch-all sentence and whether it starts with the monitor's title.
/// `<title> — <value>` when `heading`, the title, holds more than whitespace (as `str.strip` reads
/// it), else `<raw_name> is <value>`. The title and the name are escaped for Slack; `value` is
/// written as it is.
pub fn fallback_sentence(heading: &str, raw_name: &str, value: &str) -> (String, bool) {
    let title = py::strip(heading);
    if !title.is_empty() {
        return (format!("{} \u{2014} {value}", mrkdwn::escape(title)), true);
    }
    (format!("{} is {value}", mrkdwn::escape(raw_name)), false)
}

/// `conditions`: a filter's top-level `AND` conditions, as the parser reads it; the filter itself
/// when it is not an `AND`. `Some(Vec::new())` for no filter, a blank one (whitespace only, as
/// `str.strip` reads it) or one that doesn't parse. `None` where the parser gives no answer.
pub fn conditions(filter: Option<&str>, parser: &dyn Parser) -> Option<Vec<FilterNode>> {
    let Some(text) = filter.filter(|text| !py::strip(text).is_empty()) else {
        return Some(Vec::new());
    };
    match parser.filter(text) {
        Ok(FilterNode::And(items)) => Some(items),
        Ok(node) => Some(vec![node]),
        Err(ParseFailure::Syntax(_)) => Some(Vec::new()),
        Err(ParseFailure::Unavailable) => None,
    }
}

/// `_equals`: the key and the text of a condition `key = 'text'` that isn't negated; `None` for any
/// other condition.
pub fn equals(condition: &FilterNode) -> Option<(&str, &str)> {
    match condition {
        FilterNode::Cmp {
            key,
            op,
            value: Value::Str(value),
            negated: false,
        } if op == "=" => Some((key, value)),
        _ => None,
    }
}

/// `_subject`: the service the conditions name, and the other conditions in their order. The
/// service is the text of the first `key = 'text'` ([`equals`]) whose key is `service.name`,
/// `resource`, `resource.name` or `service`, not escaped. It may be empty (`service.name = ''`):
/// that condition is taken out all the same, and the sentences then name no service.
pub fn subject(conditions: &[FilterNode]) -> (Option<String>, Vec<FilterNode>) {
    for (index, condition) in conditions.iter().enumerate() {
        if let Some((key, value)) = equals(condition) {
            if SERVICE_KEYS.contains(&key) {
                return (Some(value.to_string()), without(conditions, index));
            }
        }
    }
    (None, conditions.to_vec())
}

/// `_noun`: what `query` counts, `spans`, `log lines` or `metrics` by its signal, and the
/// conditions left. A traces query that keeps one kind of span (the first `kind = 'text'` among
/// `rest`) counts `<kind> spans`, and that condition is taken out. The kind is written as the
/// filter holds it, not escaped, as Python writes it.
pub fn noun(query: &Query, rest: &[FilterNode]) -> (String, Vec<FilterNode>) {
    let noun = signal_noun(query.signal);
    for (index, condition) in rest.iter().enumerate() {
        if let Some(("kind", kind)) = equals(condition) {
            if query.signal == Signal::Traces {
                return (format!("{kind} {noun}"), without(rest, index));
            }
        }
    }
    (noun.to_string(), rest.to_vec())
}

/// `_severity_noun`: for a logs query kept to an OpenTelemetry severity range, its noun (`fatal
/// lines` from a `severity_number` of 21, `error lines` from 17, `warning-or-worse lines` from
/// 13), with that condition taken out of `rest`; `None` and `rest` unchanged when there is none.
/// The condition is the first `severity_number > n` or `severity_number >= n`, `n` an integer or a
/// float, whose lowest number reaches 13 (`> n` starts at `n + 1`).
pub fn severity_noun(
    query: &Query,
    rest: &[FilterNode],
) -> (Option<&'static str>, Vec<FilterNode>) {
    if query.signal != Signal::Logs {
        return (None, rest.to_vec());
    }
    for (index, condition) in rest.iter().enumerate() {
        let FilterNode::Cmp {
            key,
            op,
            value,
            negated: false,
        } = condition
        else {
            continue;
        };
        if key != "severity_number" || (op != ">" && op != ">=") {
            continue;
        }
        let number = match value {
            Value::Int(number) => number.to_f64(),
            Value::Float(number) => *number,
            Value::Str(_) | Value::Bool(_) => continue,
        };
        let low = number + if op == ">" { 1.0 } else { 0.0 };
        if let Some((_, noun)) = SEVERITY_BY_NUMBER.iter().find(|(floor, _)| low >= *floor) {
            return (Some(*noun), without(rest, index));
        }
    }
    (None, rest.to_vec())
}

/// `_summary`: what the conditions count beyond the service and the noun. Their text joined by
/// ` AND `, in backticks and escaped for Slack, when it is at most 48 characters before escaping
/// (`` `http.route = '/cart'` ``); else how many there are (`3 conditions`), never a chip cut
/// inside a value. `None` when no condition is named.
///
/// A condition is named unless it leaves something out (`NOT`, or a negated comparison) or the
/// card already says its value: a `key = 'text'`-like comparison whose text, stripped and
/// lower-cased as Python does, is part of `known`, the heading and group values in lower case.
pub fn summary(conditions: &[FilterNode], known: &str) -> Option<String> {
    let named: Vec<&FilterNode> = conditions
        .iter()
        .filter(|condition| is_named(condition, known))
        .collect();
    if named.is_empty() {
        return None;
    }
    let whole = named
        .iter()
        .map(|condition| printed(condition))
        .collect::<Vec<_>>()
        .join(" AND ");
    if py::len(&whole) <= MAX_CONDITION {
        return Some(format!("`{}`", mrkdwn::escape(&whole)));
    }
    let plural = if named.len() > 1 { "s" } else { "" };
    Some(format!("{} condition{plural}", named.len()))
}

/// `_COUNTED_SUMMARY.match(text)`, the pattern `^\d+ conditions?$`: whether `text` is a count of
/// conditions as [`summary`] writes one. `\d` is any decimal digit ([`py::is_decimal`]), and `$`
/// also matches before a final newline, as in Python.
pub fn is_counted_summary(text: &str) -> bool {
    // `$` before a final newline: the pattern itself holds no newline.
    let text = text.strip_suffix('\n').unwrap_or(text);
    // `\d+` takes every digit: giving one back leaves a digit where the space must be.
    let rest = text.trim_start_matches(py::is_decimal);
    rest.len() < text.len() && matches!(rest, " condition" | " conditions")
}

/// `limit_text`: the limit as the small line says it. `> 0` fires on any value; otherwise
/// `limit <value>` above, `floor <value>` below, `fires at <value>` for `==` and `fires when not
/// <value>` for any other comparison, the value written in `unit` ([`format::with_unit`]). `Some(None)`
/// without a comparison or a value; `None` where the value's text overflows, as Python raises.
pub fn limit_text(
    op: Option<&str>,
    value: Option<f64>,
    unit: Option<&str>,
) -> Option<Option<String>> {
    let (Some(op), Some(value)) = (op, value) else {
        return Some(None);
    };
    if op == ">" && value == 0.0 {
        return Some(Some("fires on any".to_string()));
    }
    let shown = format::with_unit(Some(value), unit)?;
    Some(Some(match op {
        ">" | ">=" => format!("limit {shown}"),
        "<" | "<=" => format!("floor {shown}"),
        "==" => format!("fires at {shown}"),
        _ => format!("fires when not {shown}"),
    }))
}

/// `fill_presentation_text` (and `_headline`, the same function): a `presentation` text (a
/// headline, a resolved headline, a detail or a note) with its slots filled, escaped for Slack.
///
/// Each of the facts' `operands` fills the slot of its name (a value that is not an integer or a
/// float fills none), and [`Slots::current`] fills `{value}` and the slot named [`Slots::on`].
/// `{value}` and that slot are written in [`Slots::shown_unit`]; any other in the unit of its query
/// or formula ([`units::output_unit`]), a metric's as the metric catalog gives it.
/// `{group.<key>}` takes the group's value. The text is filled by
/// [`presentation::fill_headline`], with [`format::with_unit`] and [`format::number`].
///
/// `Some(None)` when a slot has no value this time (or the filled text is empty), so the card falls
/// back to its rules; `None` where Python raises: facts or operands that are neither an object nor
/// empty, and a number whose text overflows.
pub fn fill_presentation_text(template: &str, slots: &Slots<'_>) -> Option<Option<String>> {
    let mut values: BTreeMap<String, Option<f64>> = BTreeMap::new();
    for (name, value) in operands(slots.facts)? {
        values.insert(name.clone(), number_not_bool(value));
    }
    if let Some(current) = slots.current {
        values.insert(slots.on.to_string(), Some(current));
    }
    let mut metric_units: BTreeMap<String, String> = BTreeMap::new();
    for query in &slots.doc.queries {
        let Some(metric) = &query.metric else {
            continue;
        };
        let unit = slots
            .metric_display
            .label(&metric.metric)
            .and_then(|label| label.unit.as_deref())
            .filter(|unit| !unit.is_empty());
        if let Some(unit) = unit {
            metric_units.insert(metric.metric.clone(), unit.to_string());
        }
    }
    let unit_of = |name: &str| -> Option<String> {
        if name == VALUE_SLOT || name == slots.on {
            return slots.shown_unit.map(str::to_string);
        }
        units::output_unit(slots.doc, name, &metric_units)
    };
    let format_value =
        |name: &str, number: f64| format::with_unit(Some(number), unit_of(name).as_deref());
    let labels: BTreeMap<String, String> = slots
        .group
        .iter()
        .map(|(key, value)| (key.clone(), py::str_of(value)))
        .collect();
    let filled = presentation::fill_headline(
        template,
        &values,
        slots.current,
        &labels,
        &format_value,
        Some(&unit_of),
        Some(&format::number),
    )?;
    Some(
        filled
            .filter(|text| !text.is_empty())
            .map(|text| mrkdwn::escape(&text)),
    )
}

/// `analyze_ratio`: whether `formula` measures a true share of a population, and of what.
///
/// The formula's unit is `%` or `1`, and it reads `A / B` or `A / max(B, floor)` (`max(floor, B)`
/// too), times 100 on either side when the unit is `%`; a formula in `%` without the 100 counts as
/// well. `A` and `B` are queries of `doc` of the same signal, window, shift and grouping; `A` has
/// no `having` unless it is `B`'s; neither counts per entity; each filter that holds text parses to
/// conditions, and every one of `B`'s is one of `A`'s (compared as Python compares them, so `1`,
/// `1.0` and `true` are one value). Then either both count (`count()`, spaces aside) or both read
/// the same metric with the same reducers, summed across series over a time reducer that adds up
/// (`increase`, `rate`, `latest` or `avg`).
///
/// `Some(None)` when it doesn't; `None` where the parser gives no answer.
pub fn analyze_ratio<'d>(
    doc: &'d Monitor,
    formula: &Formula,
    parser: &dyn Parser,
) -> Option<Option<RatioAnalysis<'d>>> {
    if formula.unit != "%" && formula.unit != "1" {
        return Some(None);
    }
    let Some((num_name, den_name, floor)) =
        ratio_refs_with_floor(&formula.expression, &formula.unit, parser)?
    else {
        return Some(None);
    };
    // `{q.name: q for q in doc.queries}`: the last query of a name.
    let by_name = |name: &str| doc.queries.iter().rev().find(|query| query.name == name);
    let (Some(num), Some(den)) = (by_name(&num_name), by_name(&den_name)) else {
        return Some(None);
    };
    if num.signal != den.signal
        || (&num.window, &num.shift, &num.group_by) != (&den.window, &den.shift, &den.group_by)
        || (num.having != den.having && num.having.is_some())
        || num.per_entity.is_some()
        || den.per_entity.is_some()
    {
        return Some(None);
    }
    let den_conds = conditions(den.filter.as_deref(), parser)?;
    let num_conds = conditions(num.filter.as_deref(), parser)?;
    let filtered = |query: &Query| query.filter_text().is_some();
    if (filtered(den) && den_conds.is_empty())
        || (filtered(num) && num_conds.is_empty())
        || den_conds
            .iter()
            .any(|condition| !holds(&num_conds, condition))
    {
        return Some(None);
    }
    let extra: Vec<FilterNode> = num_conds
        .iter()
        .filter(|condition| !holds(&den_conds, condition))
        .cloned()
        .collect();
    let is_metric = match (&num.metric, &den.metric) {
        (None, None) => {
            let counts =
                |query: &Query| query.aggregation_or("count()").replace(' ', "") == "count()";
            if !counts(num) || !counts(den) {
                return Some(None);
            }
            false
        }
        (Some(top), Some(bottom)) => {
            if (&top.metric, top.time, &top.space) != (&bottom.metric, bottom.time, &bottom.space)
                || bottom.space != "sum"
                || !bottom
                    .time
                    .is_some_and(|time| ADDITIVE_METRIC_TIME.contains(&time))
            {
                return Some(None);
            }
            true
        }
        _ => return Some(None),
    };
    Some(Some(RatioAnalysis {
        num,
        den,
        den_conds,
        extra,
        floor,
        is_metric,
    }))
}

/// `condition_wording`: the wording of a monitor whose detect is one threshold (family A), from its
/// document, the firing's facts and what the card says around the sentence.
///
/// - The value named is the facts' `current`, else [`WordingInput::fallback_value`], written in
///   [`WordingInput::unit`], else in the unit the metric catalog gives the compared query's metric.
/// - The limit and the window go to the small line. The window is the compared query's own, else
///   (for a formula) the one window its unshifted queries share, else the monitor's, else
///   [`WordingInput::window_seconds`]. A count of log lines that isn't shifted (and isn't about new
///   values) says its window in the sentence instead (`… in the last 15 min`).
/// - The sentence comes from the three layers the module documentation lists. A share's parts go to
///   the small line, and so does what a filter leaves out, each part whole or not at all; the
///   fallback for a formula keeps its expression for the small line when the monitor has no title.
/// - The presentation's `detail`, when it fills, replaces the parts and the expression.
///
/// `None` for a detect that is not a threshold, and where Python raises or the parser gives no
/// answer (see [`fill_presentation_text`], [`limit_text`] and [`WordingInput::facts`]).
pub fn condition_wording(
    doc: &Monitor,
    input: &WordingInput<'_>,
    parser: &dyn Parser,
) -> Option<Wording> {
    let Detect::Threshold(detect) = &doc.detect else {
        return None;
    };
    let current = current_value(input.facts, input.fallback_value)?;
    let on = detect.on.as_str();
    let query = doc.queries.iter().find(|query| query.name == on);
    let formula = doc.formulas.iter().find(|formula| formula.name == on);
    let label_unit = query
        .and_then(|query| query.metric.as_ref())
        .and_then(|metric| input.metric_display.label(&metric.metric))
        .and_then(|label| label.unit.clone());
    let shown_unit = match input.unit.filter(|unit| !unit.is_empty()) {
        Some(unit) => Some(unit.to_string()),
        None => label_unit,
    };
    let value = format::with_unit(current, shown_unit.as_deref())?;
    let limit = limit_text(
        Some(detect.op.as_str()),
        Some(detect.value),
        shown_unit.as_deref(),
    )?;
    let window_text = match detect_window(doc, on) {
        Some(reads) => format::window(reads.seconds()),
        None => format::window(input.window_seconds),
    };
    let mut window = Some(window_text.clone());
    let mut parts = None;
    let mut detail = None;
    let mut extras = Vec::new();
    let mut uses_title = false;
    let known = py::lower(
        &std::iter::once(input.heading.to_string())
            .chain(input.group.iter().map(|(_, value)| py::str_of(value)))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let slots = Slots {
        doc,
        current,
        on,
        shown_unit: shown_unit.as_deref(),
        facts: input.facts,
        group: input.group,
        metric_display: input.metric_display,
    };
    let template = input
        .presentation
        .and_then(|presentation| presentation.headline_for(Some(on)))
        .filter(|template| !template.is_empty());
    let headline = match template {
        Some(template) => fill_presentation_text(template, &slots)?,
        None => None,
    };
    let context = Context {
        doc,
        value: &value,
        display: input.metric_display,
        known: &known,
        heading: input.heading,
        subject_override: input
            .presentation
            .and_then(|presentation| presentation.subject.as_deref())
            .filter(|subject| !subject.is_empty()),
        extra_nouns: input.extra_nouns,
        parser,
    };
    let sentence = if let Some(headline) = headline {
        headline
    } else if let Some(formula) = formula {
        if let Some((sentence, share, left_out)) = share_sentence(&context, formula, input.facts)? {
            parts = share;
            extras = left_out;
            sentence
        } else {
            let (sentence, titled) = fallback_sentence(input.heading, &formula.name, &value);
            uses_title = titled;
            if !titled {
                detail = Some(format!(
                    "{} = {}",
                    mrkdwn::escape(&formula.name),
                    mrkdwn::escape(&formula.expression)
                ));
            }
            sentence
        }
    } else if let Some(query) = query {
        let (mut sentence, titled) = query_sentence(&context, query)?;
        uses_title = titled;
        if query.metric.is_none() {
            // The sentence already says what `NOT IN query(...)` leaves out.
            let told = new_values(doc, query, parser)?.is_some();
            let kept: Vec<FilterNode> = conditions(query.filter.as_deref(), parser)?
                .into_iter()
                .filter(|condition| !(told && is_new_filter(condition)))
                .collect();
            extras = exclusions(&kept);
        }
        if !uses_title
            && counts_lines(query)
            && query.shift.is_none()
            && new_values(doc, query, parser)?.is_none()
        {
            sentence = format!("{sentence} in the {window_text}");
            window = None;
        }
        sentence
    } else {
        let (sentence, titled) = fallback_sentence(input.heading, on, &value);
        uses_title = titled;
        sentence
    };
    let mut custom_detail = None;
    let detail_template = input
        .presentation
        .and_then(|presentation| presentation.detail.as_deref())
        .filter(|template| !template.is_empty());
    if let Some(template) = detail_template {
        if let Some(filled) = fill_presentation_text(template, &slots)? {
            custom_detail = Some(filled);
            parts = None;
            detail = None;
        }
    }
    Some(Wording {
        sentence,
        unit: shown_unit,
        limit_text: limit,
        window_text: window,
        parts_text: parts,
        detail_text: detail,
        custom_detail,
        extras,
        uses_monitor_title: uses_title,
    })
}

/// `template_wording`: the wording of a monitor made from a template, `<display name> is <value>`,
/// with its threshold as the limit and its window on the small line.
///
/// `threshold` is the monitor's stored threshold, read as Python reads a mapping (none, or one that
/// is empty, `0`, `false` or empty text, is empty): its `comparator` (`gt`, `gte`, `lt`, `lte`,
/// `eq` or `neq`, compared as Python's `str` writes it) and its `value`, an integer or a float.
/// The presentation's headline, when it fills from `value`, is the sentence; its detail, when it
/// fills, goes to the small line as the custom detail.
///
/// `None` where Python raises: a threshold that is neither an object nor empty, and a number whose
/// text overflows.
pub fn template_wording(
    display_name: &str,
    value: Option<f64>,
    unit: Option<&str>,
    threshold: Option<&Json>,
    window_seconds: i64,
    presentation: Option<&Presentation>,
) -> Option<Wording> {
    let shown = format::with_unit(value, unit)?;
    let comparator = py::str_of(get(threshold, "comparator")?.unwrap_or(&Json::Null));
    let op = comparator_op(&comparator);
    let limit_value = get(threshold, "value")?.and_then(number_not_bool);
    let mut sentence = format!("{} is {shown}", mrkdwn::escape(display_name));
    let mut custom_detail = None;
    let no_values = BTreeMap::new();
    let no_labels = BTreeMap::new();
    let format_value = |_: &str, number: f64| format::with_unit(Some(number), unit);
    let unit_of = |_: &str| unit.map(str::to_string);
    let fill = |template: &str| {
        presentation::fill_headline(
            template,
            &no_values,
            value,
            &no_labels,
            &format_value,
            Some(&unit_of),
            Some(&format::number),
        )
    };
    let headline = presentation
        .and_then(|presentation| presentation.headline.as_deref())
        .filter(|text| !text.is_empty());
    if let Some(headline) = headline {
        if let Some(filled) = fill(headline)?.filter(|text| !text.is_empty()) {
            sentence = mrkdwn::escape(&filled);
        }
    }
    let detail = presentation
        .and_then(|presentation| presentation.detail.as_deref())
        .filter(|text| !text.is_empty());
    if let Some(detail) = detail {
        custom_detail = fill(detail)?
            .filter(|text| !text.is_empty())
            .map(|text| mrkdwn::escape(&text));
    }
    Some(Wording {
        sentence,
        unit: unit.map(str::to_string),
        limit_text: limit_text(op, limit_value, unit)?,
        window_text: Some(format::window(window_seconds)),
        parts_text: None,
        detail_text: None,
        custom_detail,
        extras: Vec::new(),
        uses_monitor_title: false,
    })
}

/// `threshold_op`: the detect's comparison and value, for how far past its limit a value is; none
/// for a detect that isn't a threshold.
pub fn threshold_op(doc: &Monitor) -> (Option<&'static str>, Option<f64>) {
    match &doc.detect {
        Detect::Threshold(threshold) => (Some(threshold.op.as_str()), Some(threshold.value)),
        _ => (None, None),
    }
}

/// `_NOUN.get(signal, signal)`: what a signal's query counts.
fn signal_noun(signal: Signal) -> &'static str {
    match signal {
        Signal::Traces => "spans",
        Signal::Logs => "log lines",
        Signal::Metrics => "metrics",
    }
}

/// `_COMPARATOR_OP`: a template threshold's comparator as the condition language writes it.
fn comparator_op(comparator: &str) -> Option<&'static str> {
    match comparator {
        "gt" => Some(">"),
        "gte" => Some(">="),
        "lt" => Some("<"),
        "lte" => Some("<="),
        "eq" => Some("=="),
        "neq" => Some("!="),
        _ => None,
    }
}

/// `[x for j, x in enumerate(items) if j != index]`.
fn without(items: &[FilterNode], index: usize) -> Vec<FilterNode> {
    items
        .iter()
        .enumerate()
        .filter(|(at, _)| *at != index)
        .map(|(_, item)| item.clone())
        .collect()
}

/// `_printed`: a condition as the filter language writes it ([`print_filter`]), without the
/// parentheses around a group (`a = 'x' OR b = 'y'`).
fn printed(condition: &FilterNode) -> String {
    let text = print_filter(condition);
    if matches!(condition, FilterNode::Cmp { .. }) {
        return text;
    }
    match text
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    {
        Some(inner) => inner.to_string(),
        None => text,
    }
}

/// `_excluded`: whether a condition leaves something out (`NOT`, or a negated comparison, list,
/// range, set, query or existence).
fn is_excluded(condition: &FilterNode) -> bool {
    matches!(condition, FilterNode::Not(_)) || condition.negated()
}

/// `_named`: whether the sentence names a condition: not an exclusion (the small line says those),
/// and not a comparison with text whose value the card already says (`'staging'` under a monitor
/// named for staging).
fn is_named(condition: &FilterNode, known: &str) -> bool {
    if is_excluded(condition) {
        return false;
    }
    match condition {
        FilterNode::Cmp {
            value: Value::Str(value),
            ..
        } => {
            let value = py::strip(value);
            value.is_empty() || !known.contains(py::lower(value).as_str())
        }
        _ => true,
    }
}

/// `_exclusions`: what the conditions leave out, as the small line says it. A text match (`LIKE`,
/// `ILIKE` or `CONTAINS`) reads `not '<text>'`, another comparison or a `NOT` `` not `<condition>` ``,
/// each escaped for Slack and left out when longer than 56 characters; a negated `IN query('Q')`
/// reads `` not in `Q` `` whatever its length. Other negated conditions say nothing.
fn exclusions(conditions: &[FilterNode]) -> Vec<String> {
    let mut out = Vec::new();
    for condition in conditions {
        let inner = match condition {
            FilterNode::InQuery {
                query,
                negated: true,
                ..
            } => {
                out.push(format!("not in `{}`", mrkdwn::escape(query)));
                continue;
            }
            FilterNode::Not(item) => item.as_ref().clone(),
            FilterNode::Cmp {
                key,
                op,
                value,
                negated: true,
            } => FilterNode::Cmp {
                key: key.clone(),
                op: op.clone(),
                value: value.clone(),
                negated: false,
            },
            _ => continue,
        };
        let text = match &inner {
            FilterNode::Cmp {
                op,
                value: Value::Str(value),
                ..
            } if ["CONTAINS", "LIKE", "ILIKE"].contains(&op.as_str()) => {
                format!("not '{}'", mrkdwn::escape(value))
            }
            _ => format!("not `{}`", mrkdwn::escape(&printed(&inner))),
        };
        if py::len(&text) <= MAX_CONDITION + 8 {
            out.push(text);
        }
    }
    out
}

/// `_is_new_filter`: a condition `key NOT IN query('Q')`.
fn is_new_filter(condition: &FilterNode) -> bool {
    matches!(condition, FilterNode::InQuery { negated: true, .. })
}

/// `c in items` for a filter node: Python's `==` on its dataclasses.
fn holds(items: &[FilterNode], condition: &FilterNode) -> bool {
    items.iter().any(|item| same_node(item, condition))
}

/// `a == b` for two filter nodes as Python's frozen dataclasses compare them: the same class and
/// equal fields, where values compare as Python's `==` does (`1 == 1.0 == True`, `'1' != 1`).
fn same_node(a: &FilterNode, b: &FilterNode) -> bool {
    use FilterNode as N;
    let all = |a: &[FilterNode], b: &[FilterNode]| {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_node(a, b))
    };
    let values = |a: &[Value], b: &[Value]| {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b))
    };
    match (a, b) {
        (N::Or(a), N::Or(b)) | (N::And(a), N::And(b)) => all(a, b),
        (N::Not(a), N::Not(b)) => same_node(a, b),
        (
            N::Cmp {
                key,
                op,
                value,
                negated,
            },
            N::Cmp {
                key: other_key,
                op: other_op,
                value: other_value,
                negated: other_negated,
            },
        ) => {
            key == other_key
                && op == other_op
                && same_value(value, other_value)
                && negated == other_negated
        }
        (
            N::Between {
                key,
                low,
                high,
                negated,
            },
            N::Between {
                key: other_key,
                low: other_low,
                high: other_high,
                negated: other_negated,
            },
        ) => {
            key == other_key
                && same_value(low, other_low)
                && same_value(high, other_high)
                && negated == other_negated
        }
        (
            N::In {
                key,
                values: items,
                negated,
            },
            N::In {
                key: other_key,
                values: other_items,
                negated: other_negated,
            },
        ) => key == other_key && values(items, other_items) && negated == other_negated,
        (
            N::Func { name, key, args },
            N::Func {
                name: other_name,
                key: other_key,
                args: other_args,
            },
        ) => {
            name == other_name
                && key == other_key
                && args.len() == other_args.len()
                && args.iter().zip(other_args).all(|pair| match pair {
                    (FuncArg::Value(a), FuncArg::Value(b)) => same_value(a, b),
                    (FuncArg::List(a), FuncArg::List(b)) => values(a, b),
                    _ => false,
                })
        }
        (N::InCatalog { .. }, N::InCatalog { .. })
        | (N::InQuery { .. }, N::InQuery { .. })
        | (N::Exists { .. }, N::Exists { .. })
        | (N::FullText { .. }, N::FullText { .. }) => a == b,
        _ => false,
    }
}

/// `a == b` for two filter values as Python compares them: text only with text, and numbers by
/// value across `bool`, `int` and `float`, an `int` and a `float` exactly.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Str(_), _) | (_, Value::Str(_)) => false,
        (Value::Float(a), Value::Float(b)) => a == b,
        (Value::Float(float), whole) | (whole, Value::Float(float)) => {
            py::int_text(*float).filter(|_| float.fract() == 0.0) == Some(integer_digits(whole))
        }
        (a, b) => integer_digits(a) == integer_digits(b),
    }
}

/// The decimal digits of an `int` or a `bool` (`True` is 1); text and floats have none here.
fn integer_digits(value: &Value) -> String {
    match value {
        Value::Int(number) => number.text().to_string(),
        Value::Bool(true) => "1".to_string(),
        Value::Bool(false) => "0".to_string(),
        Value::Str(_) | Value::Float(_) => String::new(),
    }
}

/// `(facts or {}).get(key)`: `None` where Python raises (facts that are truthy but not an object).
fn get<'f>(facts: Option<&'f Json>, key: &str) -> Option<Option<&'f Json>> {
    match facts {
        None => Some(None),
        Some(Json::Object(_)) => Some(facts.and_then(|facts| facts.get(key))),
        Some(other) if !other.truthy() => Some(None),
        Some(_) => None,
    }
}

/// `(facts or {}).get("operands") or {}`, as its entries: `None` where Python raises.
fn operands(facts: Option<&Json>) -> Option<&[(String, Json)]> {
    match get(facts, "operands")? {
        Some(Json::Object(items)) => Some(items),
        Some(other) if other.truthy() => None,
        _ => Some(&[]),
    }
}

/// `_value`: the facts' `current` when it is a number (`isinstance(v, (int, float))`, so `true` is
/// 1), else `fallback`; `None` where Python raises.
fn current_value(facts: Option<&Json>, fallback: Option<f64>) -> Option<Option<f64>> {
    Some(get(facts, "current")?.and_then(number).or(fallback))
}

/// `_operand`: the operand of `name` when it is a number (`true` is 1); `None` where Python raises.
fn operand(facts: Option<&Json>, name: &str) -> Option<Option<f64>> {
    let items = operands(facts)?;
    Some(
        items
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| number(value)),
    )
}

/// `float(v) if isinstance(v, (int, float))`: a `bool` is an `int` in Python.
fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Bool(true) => Some(1.0),
        Json::Bool(false) => Some(0.0),
        other => number_not_bool(other),
    }
}

/// `float(v) if isinstance(v, (int, float)) and not isinstance(v, bool)`. An integer is the float
/// nearest it, as Python's `float()` rounds it.
fn number_not_bool(value: &Json) -> Option<f64> {
    match value {
        Json::Int(number) => Some(*number as f64),
        Json::Float(number) => Some(*number),
        _ => None,
    }
}

/// `_counts_lines`: a count of log lines, whose sentence says its window (`… in the last 5 min`).
fn counts_lines(query: &Query) -> bool {
    query.signal == Signal::Logs
        && query.metric.is_none()
        && query.per_entity.is_none()
        && is_count(query.aggregation_or("count()"))
}

/// `aggregation.replace(" ", "").lower() in ("count()", "")`.
fn is_count(aggregation: &str) -> bool {
    matches!(
        py::lower(&aggregation.replace(' ', "")).as_str(),
        "count()" | ""
    )
}

/// `_detect_window`: the window the compared value reads. Its query's own (else the monitor's);
/// for a formula, the one window all its unshifted queries share; else the monitor's. Never the
/// monitor's longest read, which the known query of a `NOT IN query(...)` stretches.
fn detect_window<'d>(doc: &'d Monitor, on: &str) -> Option<&'d Duration> {
    // `{q.name: q for q in doc.queries}`: the last query of a name.
    if let Some(query) = doc.queries.iter().rev().find(|query| query.name == on) {
        return query.window.as_ref().or(doc.window.as_ref());
    }
    let mut windows: Vec<Option<&Duration>> = Vec::new();
    for query in doc.queries.iter().filter(|query| query.shift.is_none()) {
        let window = query.window.as_ref().or(doc.window.as_ref());
        if !windows.contains(&window) {
            windows.push(window);
        }
    }
    match windows.as_slice() {
        [only] => *only,
        _ => doc.window.as_ref(),
    }
}

/// `_new_values`: the key and how long before when `query` counts lines whose `key` none of the
/// values earlier queries saw just before its window holds (`site_key NOT IN query('known')`),
/// else `Some(None)`; `None` where the parser gives no answer.
///
/// "Not seen before" holds only when every excluded query reads the same population (each of its
/// filter's conditions is one of `query`'s, and it has no `having` and no metric), is shifted to
/// end where `query`'s window starts, and together they cover one unbroken stretch.
fn new_values(
    doc: &Monitor,
    query: &Query,
    parser: &dyn Parser,
) -> Option<Option<(String, String)>> {
    let conditions_of_query = conditions(query.filter.as_deref(), parser)?;
    let hits: Vec<(&str, &str)> = conditions_of_query
        .iter()
        .filter_map(|condition| match condition {
            FilterNode::InQuery {
                key,
                query,
                negated: true,
            } => Some((key.as_str(), query.as_str())),
            _ => None,
        })
        .collect();
    let keys: BTreeSet<&str> = hits.iter().map(|(key, _)| *key).collect();
    if hits.is_empty() || query.shift.is_some() || keys.len() != 1 {
        return Some(None);
    }
    let own: Vec<FilterNode> = conditions_of_query
        .iter()
        .filter(|condition| !is_new_filter(condition))
        .cloned()
        .collect();
    let Some(start) = query.window.as_ref().or(doc.window.as_ref()) else {
        return Some(None);
    };
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for (_, name) in &hits {
        let Some(known) = doc.queries.iter().find(|known| known.name == *name) else {
            return Some(None);
        };
        let shift = known.shift.as_ref().map(Duration::seconds);
        let window = known
            .window
            .as_ref()
            .or(doc.window.as_ref())
            .map(Duration::seconds);
        let (Some(shift), Some(window)) = (shift, window) else {
            return Some(None);
        };
        if known.having_text().is_some() || known.metric.is_some() {
            return Some(None);
        }
        // Another population: its values say nothing about this one's history.
        if conditions(known.filter.as_deref(), parser)?
            .iter()
            .any(|condition| !holds(&own, condition))
        {
            return Some(None);
        }
        // Cannot overflow: a Struct QL duration is 1 s to 366 days.
        #[allow(clippy::arithmetic_side_effects)]
        spans.push((shift, shift + window));
    }
    spans.sort_unstable();
    let (Some(first), Some(last), Some((key, _))) = (spans.first(), spans.last(), hits.first())
    else {
        return Some(None);
    };
    // Right before this window, with no gaps or overlaps.
    if first.0 != start.seconds()
        || spans
            .iter()
            .zip(spans.iter().skip(1))
            .any(|(a, b)| a.1 != b.0)
    {
        return Some(None);
    }
    // Cannot overflow: each end is a sum of two Struct QL durations, 1 s to 366 days each.
    #[allow(clippy::arithmetic_side_effects)]
    let stretch = format::window(last.1 - first.0);
    let before = stretch.strip_prefix("last ").unwrap_or(&stretch);
    Some(Some((key.to_string(), before.to_string())))
}

/// `_query_sentence`: the sentence for a threshold on one query, and whether it fell back to the
/// monitor's title; `None` where the parser gives no answer.
fn query_sentence(context: &Context<'_>, query: &Query) -> Option<(String, bool)> {
    let value = context.value;
    let all = conditions(query.filter.as_deref(), context.parser)?;
    let (mut service, rest) = subject(&all);
    if let Some(subject) = context.subject_override {
        service = Some(subject.to_string());
    }
    if let Some(metric) = &query.metric {
        let label = context.display.label(&metric.metric);
        let name = label
            .and_then(|label| label.display_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or(&metric.metric);
        if service.is_none() {
            if let Some((_, first)) = rest.first().and_then(equals) {
                service = Some(first.to_string());
            }
        }
        let prefix = service
            .filter(|service| !service.is_empty())
            .map(|service| format!("{} ", mrkdwn::escape(&service)))
            .unwrap_or_default();
        return Some((
            format!("{prefix}{} is at {value}", mrkdwn::escape(name)),
            false,
        ));
    }
    let (mut counted, mut rest) = noun(query, &rest);
    let aggregation = py::strip(query.aggregation_or("count()"));
    if is_count(aggregation) {
        let (severity, kept) = severity_noun(query, &rest);
        rest = kept;
        if let Some(severity) = severity {
            counted = severity.to_string();
        }
    }
    let matching = summary(&rest, context.known);
    let (reducer, arg) = aggregation.split_once('(').unwrap_or((aggregation, ""));
    let name = py::lower(py::strip(reducer));
    let arg = py::strip(arg.trim_end_matches(')'));
    let who = service
        .filter(|service| !service.is_empty())
        .map(|service| mrkdwn::escape(&service));
    if query.per_entity.is_some() {
        return Some(fallback_sentence(context.heading, &query.name, value));
    }
    let counts = name == "count" || name.is_empty();
    // A filter too long to show reads as `2 conditions`: the monitor's title then says far more.
    if matching.as_deref().is_some_and(is_counted_summary)
        && !py::strip(context.heading).is_empty()
        && context.subject_override.is_none()
    {
        let fresh = if counts {
            new_values(context.doc, query, context.parser)?
        } else {
            None
        };
        if fresh.is_none() {
            return Some(fallback_sentence(context.heading, &query.name, value));
        }
    }
    let matched = |text: String| match &matching {
        Some(matching) => format!("{text} matching {matching}"),
        None => text,
    };
    let in_brackets = |text: String| match &matching {
        Some(matching) => format!("{text} (matching {matching})"),
        None => text,
    };
    if counts {
        let verb = if query.signal == Signal::Logs {
            "logged"
        } else {
            "had"
        };
        let lead = match &who {
            Some(who) => format!("{who} {verb} {value} {counted}"),
            None => format!("{value} {counted}"),
        };
        if let Some((key, before)) = new_values(context.doc, query, context.parser)? {
            // A value never seen before: the count is lines, from one new value.
            let key_noun = groups::group_noun(&[key.as_str()], None, context.extra_nouns);
            return Some((
                format!(
                    "{} from a new {key_noun}, not seen in the {before} before",
                    matched(lead)
                ),
                false,
            ));
        }
        return Some((matched(lead), false));
    }
    if name == "rate" {
        let lead = match &who {
            Some(who) => format!("{} from {who}", py::capitalize(&counted)),
            None => py::capitalize(&counted),
        };
        return Some((format!("{} are at {value}", matched(lead)), false));
    }
    let of = match &who {
        Some(who) => format!("{who} {counted}"),
        None => counted,
    };
    if arg == "duration" {
        if is_percentile_name(&name) {
            return Some((in_brackets(format!("{of} took {value} at {name}")), false));
        }
        let how = match name.as_str() {
            "avg" => Some("on average"),
            "max" => Some("at most"),
            "min" => Some("at least"),
            _ => None,
        };
        if let Some(how) = how {
            return Some((in_brackets(format!("{of} took {value} {how}")), false));
        }
    }
    Some((
        in_brackets(format!(
            "{} {} of {of} is {value}",
            mrkdwn::escape(&name),
            mrkdwn::escape(arg)
        )),
        false,
    ))
}

/// `re.fullmatch(r"p\d{1,2}(\.\d+)?", name)`: `p`, one or two decimal digits ([`py::is_decimal`]),
/// then nothing, or `.` and at least one more digit.
fn is_percentile_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('p') else {
        return false;
    };
    // `\d{1,2}` gives back digits only to a `.` or the end, so a third digit refuses the name.
    let fraction = rest.trim_start_matches(py::is_decimal);
    // Cannot overflow: `fraction` is the end of `rest`.
    #[allow(clippy::arithmetic_side_effects)]
    let digits = rest.chars().count() - fraction.chars().count();
    if !(1..=2).contains(&digits) {
        return false;
    }
    match fraction.strip_prefix('.') {
        None => fraction.is_empty(),
        Some(decimals) => !decimals.is_empty() && decimals.chars().all(py::is_decimal),
    }
}

/// `_ratio_sentence`: a share's sentence (``5.8% of checkout-api server spans match `code = 500` ``),
/// its parts (`72 of 1,240 server spans`) and what its filter leaves out; `Some(None)` when the
/// formula is no share ([`analyze_ratio`]), when a floor's denominator is missing or under the
/// floor, and when the conditions that make the part would read as a count of conditions. `None`
/// where Python raises or the parser gives no answer.
fn share_sentence(
    context: &Context<'_>,
    formula: &Formula,
    facts: Option<&Json>,
) -> Option<Option<ShareWords>> {
    let value = context.value;
    let Some(ratio) = analyze_ratio(context.doc, formula, context.parser)? else {
        return Some(None);
    };
    let top = operand(facts, &ratio.num.name)?;
    let bottom = operand(facts, &ratio.den.name)?;
    if let Some(floor) = ratio.floor {
        // `bottom is None or bottom < floor`: a denominator the floor may have replaced.
        match bottom {
            None => return Some(None),
            Some(bottom) if bottom < floor => return Some(None),
            Some(_) => {}
        }
    }
    let matching = summary(&ratio.extra, context.known);
    if matching.as_deref().is_some_and(is_counted_summary) {
        return Some(None);
    }
    let (service, rest) = subject(&ratio.den_conds);
    let numbers = match (top, bottom) {
        (Some(top), Some(bottom)) => Some((format::number(top)?, format::number(bottom)?)),
        _ => None,
    };
    let (of, parts) = if ratio.is_metric {
        let Some(metric) = &ratio.den.metric else {
            return None;
        };
        let label = context.display.label(&metric.metric);
        let metric_name = mrkdwn::escape(
            label
                .and_then(|label| label.display_name.as_deref())
                .filter(|name| !name.is_empty())
                .unwrap_or(&metric.metric),
        );
        let who = context
            .subject_override
            .map(str::to_string)
            .or(service)
            .filter(|who| !who.is_empty())
            .map(|who| mrkdwn::escape(&who));
        let of = match who {
            Some(who) => format!("{who} {metric_name}"),
            None => metric_name,
        };
        let parts = numbers.map(|(top, bottom)| format!("{top} of {bottom}"));
        (of, parts)
    } else {
        let service = context.subject_override.map(str::to_string).or(service);
        let (counted, _) = noun(ratio.den, &rest);
        let of = match service.filter(|service| !service.is_empty()) {
            Some(service) => format!("{} {counted}", mrkdwn::escape(&service)),
            None => counted.clone(),
        };
        let parts = numbers.map(|(top, bottom)| format!("{top} of {bottom} {counted}"));
        (of, parts)
    };
    let sentence = match &matching {
        Some(matching) => format!("{value} of {of} match {matching}"),
        None => format!("{value} of {of}"),
    };
    // What the part leaves out of the whole goes to the small line.
    Some(Some((sentence, parts, exclusions(&ratio.extra))))
}

/// `_ratio_refs_with_floor`: `(A, B, floor)` for a formula `A / B` or `A / max(B, floor)`, times 100
/// on either side when `unit` is `%`; `Some(None)` for any other formula, and one that doesn't
/// parse; `None` where the parser gives no answer.
fn ratio_refs_with_floor(
    expression: &str,
    unit: &str,
    parser: &dyn Parser,
) -> Option<Option<(String, String, Option<f64>)>> {
    let parsed = match parser.formula(expression) {
        Ok(node) => node,
        Err(ParseFailure::Syntax(_)) => return Some(None),
        Err(ParseFailure::Unavailable) => return None,
    };
    let mut node = &parsed;
    if let FormulaNode::BinOp { op, left, right } = node {
        if unit == "%" && op == "*" {
            node = match (left.as_ref(), right.as_ref()) {
                (left, FormulaNode::Num(hundred)) if *hundred == 100.0 => left,
                (FormulaNode::Num(hundred), right) if *hundred == 100.0 => right,
                _ => return Some(None),
            };
        }
    }
    let FormulaNode::BinOp { op, left, right } = node else {
        return Some(None);
    };
    match (op.as_str(), left.as_ref(), denominator_ref(right)) {
        ("/", FormulaNode::Ref(numerator), Some((denominator, floor))) => {
            Some(Some((numerator.clone(), denominator, floor)))
        }
        _ => Some(None),
    }
}

/// `_denominator_ref`: `(B, None)` for `B`, and `(B, floor)` for `max(B, floor)` or `max(floor, B)`
/// with a number for the floor.
fn denominator_ref(node: &FormulaNode) -> Option<(String, Option<f64>)> {
    match node {
        FormulaNode::Ref(name) => Some((name.clone(), None)),
        FormulaNode::Call { name, args } if name == "max" => match args.as_slice() {
            [FormulaNode::Ref(name), FormulaNode::Num(floor)]
            | [FormulaNode::Num(floor), FormulaNode::Ref(name)] => {
                Some((name.clone(), Some(*floor)))
            }
            _ => None,
        },
        _ => None,
    }
}
