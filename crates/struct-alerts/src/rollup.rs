//! The roll-up cards' words and table: one card for all the groups of a monitor that crossed its
//! line (family B, "several groups"), and the heads-up card that lists deprecated models (family H).
//!
//! A roll-up card holds several firings of one monitor. Which firings belong to it, when it is
//! edited, when it reminds and when it closes is the card's life, which its caller runs; this module
//! takes the member firings and the card's evidence as plain data and writes what the card says:
//! each member's row ([`member_json`], [`display_members`]), the chart's series from what the caller
//! read ([`series_evidence`]), the sentence, the small line and the table under the chart
//! ([`several_groups_view`], [`heads_up_view`], [`heads_up_table`]), the line naming the groups that
//! closed ([`change_line`]), the chart ([`lines_chart`]) and the replies.
//!
//! The evidence is the JSON object the caller keeps on the card: `members` (each as [`member_json`]
//! wrote it), `spans`, `peak_groups`, `total`, `unit` and `series`. It is read as Python reads a
//! mapping: a function that reads evidence which isn't an object answers `None`, where Python
//! raises, and a listed member that isn't an object is left out. A member handed over on its own
//! must be an object: `None` where one isn't, as Python's `m.get` raises.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, Utc};
use struct_ql::contract::Detect;
use struct_ql::json::{object, Json};
use struct_ql::parser::Parser;

use crate::chart_layout::{sorted_by, ChartSpec, Measure, Rgba};
use crate::chart_lines::{self, Line, Lines, HIGHLIGHT};
use crate::family::{self, Family};
use crate::lines::Part;
use crate::render::{self, CardView};
use crate::shared::{self, MonitorSource};
use crate::wording::{self, Slots};
use crate::{format, groups, mrkdwn, py, seams};

/// The groups named on a card: chart colours and the rows of its table, the rest `+N others`.
pub const NAMED_GROUPS: usize = 4;
/// The groups whose series the evidence keeps.
pub const CHART_GROUPS: usize = 12;
/// The closed groups the change line names, the rest `+N more`.
pub const CHANGE_NAMES: usize = 3;
/// The models a heads-up card's table lists.
pub const HEADS_UP_ROWS: usize = 8;
/// The key a heads-up monitor groups by: one row per model.
pub const MODEL_KEY: &str = "gen_ai.request.model";
/// The closing reasons of a firing closed with its monitor: the card is left as it last read.
const CLOSED_WITH_MONITOR: [&str; 2] = ["monitor_disabled", "monitor_deleted"];
/// The fields a heads-up member keeps of what the model catalog says, in this order.
const DEPRECATION_FIELDS: [&str; 5] = [
    "eol_at",
    "replacement",
    "eol_by_provider",
    "provider",
    "still_current_on",
];
/// Whether the "worse" reply applies to the several-groups card: the worst group's distance past
/// the limit, against the value the card opened with.
pub const SEVERAL_GROUPS_WORSE: bool = true;
/// Whether the "worse" reply applies to the heads-up card: nothing is broken yet, so never.
pub const HEADS_UP_WORSE: bool = false;

/// The family a roll-up card reads as once a second group joins it: `B · several groups`.
pub fn several_groups() -> Family {
    Family::new("B", "several groups", true)
}

/// What the roll-up reads of its monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct RollupMonitor {
    /// The monitor's name, raw.
    pub name: String,
    /// `critical`, `warning`, `info` or another level: the chart's worst line takes its colour.
    pub severity: String,
    /// How its definition is stored.
    pub source: MonitorSource,
    /// The keys it groups by, in order.
    pub group_by_keys: Vec<String>,
    /// Its `threshold` column as stored, any JSON: `value` and `comparator` are read.
    pub threshold: Json,
    /// Its evaluation window in seconds; 0 reads as an hour.
    pub evaluation_window_seconds: i64,
}

/// What the roll-up reads of one member firing.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberFiring {
    pub id: String,
    /// `firing`, `resolved`, `expired` and the like.
    pub state: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The value its latest check read.
    pub query_value: Option<f64>,
    /// What the evaluator recorded of it (`facts`, `resolved_reason`), any JSON, as stored.
    pub evaluation_details: Json,
    /// Its group: each key and value, in the order stored.
    pub group_dimensions: Vec<(String, Json)>,
    /// What the model catalog says of the model it calls, as the caller read it for a heads-up
    /// monitor (Python's `enrich_deprecation_info`: `eol_at`, `replacement`, `eol_by_provider`,
    /// `provider`, `still_current_on`, ...); empty when it says nothing. Only a heads-up member's
    /// row reads it.
    pub deprecation: Vec<(String, String)>,
}

/// What the caller read of the monitor's groups over the chart window, ending at the card's
/// latest check (Python's `read_group_series`).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSeriesRead {
    /// Each group the read returned, in its order.
    pub groups: Vec<GroupSeries>,
    /// How many more groups the read saw and left out.
    pub groups_truncated: i64,
    /// The unit of the values, as the read names it.
    pub unit_label: Option<String>,
}

/// One group's readings.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSeries {
    /// Its group: each key and value as read. A value is written as Python's `str` writes it.
    pub group_dimensions: Vec<(String, Json)>,
    /// Each bucket's time and value (`None` where it has none), in the read's order.
    pub buckets: Vec<(DateTime<Utc>, Option<f64>)>,
}

/// One row of a heads-up card's table.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadsUpRow {
    /// The model, raw.
    pub model: String,
    /// How many calls it had in the window.
    pub calls: Option<f64>,
    /// What the catalog says of it, as a member's `dep` holds it (`eol_at`, `replacement`,
    /// `eol_by_provider`, `still_current_on`), any JSON.
    pub deprecation: Vec<(String, Json)>,
}

/// A group's open interval: when its firing started, and when it ended (`None` while it is open).
pub type Span = (DateTime<Utc>, Option<DateTime<Utc>>);

/// A [`Span`] as the card's evidence stores it, each time as ISO text.
pub type StoredSpan = (String, Option<String>);

/// An object's fields.
type Fields = [(String, Json)];

/// One group's readings, each bucket's time as ISO text and its value.
type Points = Vec<(String, Option<f64>)>;

// ------------------------------------------------------------------------------------ the monitor

/// `rolls_up`: whether the monitor's Slack cards are one per episode, which holds for a grouped
/// condition or template monitor whose definition is family A, and for a heads-up (family H)
/// grouped by model. `None` where its family can't be told ([`family::definition_family`]).
pub fn rolls_up(monitor: &RollupMonitor, parser: &dyn Parser) -> Option<bool> {
    let source_type = monitor.source.source_type.as_str();
    if monitor.group_by_keys.is_empty() || !matches!(source_type, "condition" | "template") {
        return Some(false);
    }
    let letter = family::definition_family(&monitor.source, parser)?.letter;
    if letter == "H" {
        return Some(monitor.group_by_keys.iter().any(|key| key == MODEL_KEY));
    }
    Some(letter == "A")
}

/// `is_heads_up`: whether the monitor's definition is family H, deprecated models. `None` where
/// its family can't be told.
pub fn is_heads_up(monitor: &RollupMonitor, parser: &dyn Parser) -> Option<bool> {
    Some(family::definition_family(&monitor.source, parser)?.letter == "H")
}

/// `peak_together`: the most groups open at once, a sweep over their open intervals. An interval
/// without an end is open until `now`; at one instant, a close counts before an open.
pub fn peak_together(spans: &[Span], now: DateTime<Utc>) -> usize {
    let mut events: Vec<(DateTime<Utc>, i64)> = Vec::with_capacity(spans.len().saturating_mul(2));
    for (start, end) in spans {
        events.push((*start, 1));
        events.push((end.unwrap_or(now), -1));
    }
    events.sort();
    let (mut best, mut live) = (0_i64, 0_i64);
    for (_, step) in events {
        live = live.saturating_add(step);
        best = best.max(live);
    }
    usize::try_from(best).unwrap_or(0)
}

// ---------------------------------------------------------------- members, as the card's evidence

/// `closed_as`: how a member closed, as the card says it: `None` while it is open; `stopped
/// reporting` for an expired firing; `resolved` by hand, `no data`, `closed` with its monitor, or
/// else `recovered`, by its `resolved_reason`. `None` (the outer one) for details that are neither
/// an object nor empty, where Python raises.
pub fn closed_as(firing: &MemberFiring) -> Option<Option<&'static str>> {
    if firing.ended_at.is_none() {
        return Some(None);
    }
    if firing.state == "expired" {
        return Some(Some("stopped reporting"));
    }
    let reason = match or_empty_get(&firing.evaluation_details, "resolved_reason")? {
        Some(Json::Str(reason)) => reason.as_str(),
        _ => "",
    };
    Some(Some(match reason {
        "manual" => "resolved",
        "no_data_timeout" => "no data",
        reason if CLOSED_WITH_MONITOR.contains(&reason) => "closed",
        _ => "recovered",
    }))
}

/// `member_json`: one member's row in the card's evidence: `id`, `name` (its group's values,
/// [`groups::group_value`]), `current` (the facts' `current`, `true` and `false` as 1 and 0, else
/// its `query_value`), `closed_as`, `started_at` and `ended_at`; `operands` when its facts hold any
/// number but `true` or `false`; and for a heads-up monitor `dep`, the catalog's non-empty
/// [`MemberFiring::deprecation`] fields of five. `None` for details that are neither an object nor
/// empty, and where the monitor's family can't be told.
pub fn member_json(
    monitor: &RollupMonitor,
    firing: &MemberFiring,
    parser: &dyn Parser,
) -> Option<Json> {
    let name = groups::group_value(&firing.group_dimensions, &monitor.group_by_keys);
    let facts = or_empty_get(&firing.evaluation_details, "facts")?;
    let current = match facts {
        Some(Json::Object(facts)) => field(facts, "current").and_then(number),
        _ => None,
    }
    .or(firing.query_value);
    let closed = closed_as(firing)?;
    let mut out = vec![
        ("id", Json::Str(firing.id.clone())),
        ("name", Json::Str(name)),
        ("current", current.map_or(Json::Null, Json::Float)),
        ("closed_as", closed.map_or(Json::Null, text)),
        ("started_at", Json::Str(shared::iso(firing.started_at))),
        (
            "ended_at",
            firing
                .ended_at
                .map_or(Json::Null, |at| Json::Str(shared::iso(at))),
        ),
    ];
    if let Some(Json::Object(facts)) = facts {
        if let Some(Json::Object(raw)) = field(facts, "operands") {
            let operands = numbers_of(raw);
            if !operands.is_empty() {
                out.push((
                    "operands",
                    Json::Object(
                        operands
                            .into_iter()
                            .map(|(name, value)| (name, Json::Float(value)))
                            .collect(),
                    ),
                ));
            }
        }
    }
    if is_heads_up(monitor, parser)? {
        let dep: Vec<(String, Json)> = DEPRECATION_FIELDS
            .iter()
            .filter_map(|key| {
                firing
                    .deprecation
                    .iter()
                    .find(|(name, _)| name == key)
                    .filter(|(_, value)| !value.is_empty())
                    .map(|(name, value)| (name.clone(), Json::Str(value.clone())))
            })
            .collect();
        out.push(("dep", Json::Object(dep)));
    }
    Some(object(out))
}

/// `display_members`: one row per group, the open firing else the one that started last (the first
/// listed where two tie), in the order the groups first appear; and every firing's open interval,
/// in order, as stored text. A group that recovers and fires again is two firings of one group: the
/// card lists it once, while the intervals keep both for the peak. `None` where a row is
/// ([`member_json`]).
pub fn display_members(
    monitor: &RollupMonitor,
    firings: &[MemberFiring],
    parser: &dyn Parser,
) -> Option<(Vec<Json>, Vec<StoredSpan>)> {
    let mut latest: Vec<(String, &MemberFiring)> = Vec::new();
    for firing in firings {
        let name = groups::group_value(&firing.group_dimensions, &monitor.group_by_keys);
        match latest.iter_mut().find(|(seen, _)| *seen == name) {
            None => latest.push((name, firing)),
            Some(slot) => {
                let seen = slot.1;
                if (firing.ended_at.is_none(), firing.started_at)
                    > (seen.ended_at.is_none(), seen.started_at)
                {
                    slot.1 = firing;
                }
            }
        }
    }
    let spans = firings
        .iter()
        .map(|firing| {
            (
                shared::iso(firing.started_at),
                firing.ended_at.map(shared::iso),
            )
        })
        .collect();
    let members = latest
        .iter()
        .map(|(_, firing)| member_json(monitor, firing, parser))
        .collect::<Option<Vec<Json>>>()?;
    Some((members, spans))
}

/// `series_evidence`, from what the caller read: the members' groups over the chart window, and how
/// many groups the read saw (`{"series": {"times", "lines"}, "total", "unit"}`); an empty object when
/// the read holds no group (or there was none). At most [`CHART_GROUPS`] groups are kept, the worst
/// members first in the monitor's breach direction; a group without buckets is left out. Groups are
/// aligned on the union of their bucket times, with `null` where a group has no reading. The times
/// are sorted as text: a time with microseconds sorts before the whole second it follows, as in
/// Python. Two groups with one name keep the second's points at the first's place. `None` for a
/// threshold that is neither an object nor empty and a member that isn't an object, where Python
/// raises.
pub fn series_evidence(
    monitor: &RollupMonitor,
    read: Option<&GroupSeriesRead>,
    members: &[Json],
) -> Option<Json> {
    let Some(read) = read.filter(|read| !read.groups.is_empty()) else {
        return Some(Json::Object(Vec::new()));
    };
    let (_, higher) = limit_of(&monitor.threshold)?;
    let members = objects(members)?;
    let wanted: BTreeSet<String> = ranked(&members, higher)
        .iter()
        .take(CHART_GROUPS)
        .map(|member| name_of(member))
        .collect();
    let mut by_group: Vec<(String, Points)> = Vec::new();
    for group in &read.groups {
        let mut dims: Vec<(String, Json)> = Vec::new();
        for (key, value) in &group.group_dimensions {
            let value = Json::Str(py::str_of(value));
            match dims.iter_mut().find(|(seen, _)| seen == key) {
                Some(slot) => slot.1 = value,
                None => dims.push((key.clone(), value)),
            }
        }
        let name = groups::group_value(&dims, &monitor.group_by_keys);
        if !wanted.contains(&name) || group.buckets.is_empty() {
            continue;
        }
        let mut points: Points = Vec::new();
        for (at, value) in &group.buckets {
            let at = shared::iso(*at);
            match points.iter_mut().find(|(seen, _)| *seen == at) {
                Some(slot) => slot.1 = *value,
                None => points.push((at, *value)),
            }
        }
        match by_group.iter_mut().find(|(seen, _)| *seen == name) {
            Some(slot) => slot.1 = points,
            None => by_group.push((name, points)),
        }
    }
    let times: BTreeSet<&String> = by_group
        .iter()
        .flat_map(|(_, points)| points.iter().map(|(at, _)| at))
        .collect();
    let lines: Vec<(String, Json)> = by_group
        .iter()
        .map(|(name, points)| {
            let values = times
                .iter()
                .map(|at| {
                    points
                        .iter()
                        .find(|(seen, _)| seen == *at)
                        .and_then(|(_, value)| *value)
                        .map_or(Json::Null, Json::Float)
                })
                .collect();
            (name.clone(), Json::Array(values))
        })
        .collect();
    let groups_read = i128::try_from(read.groups.len()).ok()?;
    // A length and an i64 never reach i128's ends: the sum is Python's.
    let total = groups_read.saturating_add(i128::from(read.groups_truncated));
    Some(object(vec![
        (
            "series",
            object(vec![
                (
                    "times",
                    Json::Array(times.iter().map(|at| Json::Str((*at).clone())).collect()),
                ),
                ("lines", Json::Object(lines)),
            ]),
        ),
        ("total", Json::Int(total)),
        (
            "unit",
            read.unit_label.clone().map_or(Json::Null, Json::Str),
        ),
    ]))
}

// ---------------------------------------------------------------------------- the B card's words

/// `change_line`: the groups that closed while the card is open, by how: `` `/cart` recovered ·
/// `/pay` stopped reporting ``, in the order recovered (for a heads-up, "stopped being called"),
/// resolved by hand, stopped reporting, had no data. A group closed with its monitor is not named.
/// Each kind names three groups, then `+N more`. `None` (the inner one) when none closed; `None`
/// (the outer one) for a member that isn't an object.
pub fn change_line(members: &[Json], heads_up: bool) -> Option<Option<String>> {
    Some(change_line_of(&objects(members)?, heads_up))
}

fn change_line_of(members: &[&Fields], heads_up: bool) -> Option<String> {
    let recovered = if heads_up {
        "stopped being called"
    } else {
        "recovered"
    };
    let verbs = [
        ("recovered", recovered),
        ("resolved", "resolved by hand"),
        ("stopped reporting", "stopped reporting"),
        ("no data", "had no data"),
    ];
    let mut parts = Vec::new();
    for (kind, verb) in verbs {
        let closed: Vec<&Fields> = members
            .iter()
            .copied()
            .filter(
                |member| matches!(field(member, "closed_as"), Some(Json::Str(how)) if how == kind),
            )
            .collect();
        if !closed.is_empty() {
            parts.push(format!("{} {verb}", names(&closed)));
        }
    }
    let line = parts.join(" \u{b7} ");
    (!line.is_empty()).then_some(line)
}

/// `_names`: the first [`CHANGE_NAMES`] members' names in backticks, escaped (a missing name as
/// nothing), joined with commas and `and`, then `+N more`.
fn names(members: &[&Fields]) -> String {
    let shown: Vec<String> = members
        .iter()
        .take(CHANGE_NAMES)
        .map(|member| {
            let name = match field(member, "name") {
                None | Some(Json::Null) => String::new(),
                Some(name) => py::str_of(name),
            };
            format!("`{}`", mrkdwn::escape(&name))
        })
        .collect();
    let more = members.len().saturating_sub(shown.len());
    let text = match shown.split_last() {
        Some((last, rest)) if rest.len() >= 2 => format!("{} and {last}", rest.join(", ")),
        _ => shown.join(" and "),
    };
    if more > 0 {
        format!("{text} +{more} more")
    } else {
        text
    }
}

/// `_subject`: the service the query a grouped threshold compares filters on
/// (`service.name = 'checkout-api'`): the detect's own query, else the first query whose name is in
/// the expression of the formula it compares, as text (a query `A` is in `AB * 2`, as in Python).
/// `None` (the inner one) for a monitor that isn't a "crossed a line" condition; `None` (the outer
/// one) where its document can't be told or the parser gives no answer.
fn subject_of(source: &MonitorSource, parser: &dyn Parser) -> Option<Option<String>> {
    let Some(doc) = shared::crossing_doc(source, parser)? else {
        return Some(None);
    };
    let Detect::Threshold(threshold) = &doc.detect else {
        return Some(None);
    };
    let on = threshold.on.as_str();
    let formula = doc.formulas.iter().find(|formula| formula.name == on);
    let query = doc.queries.iter().find(|query| {
        query.name == on || formula.is_some_and(|formula| formula.expression.contains(&query.name))
    });
    let Some(query) = query else {
        return Some(None);
    };
    let conditions = wording::conditions(query.filter.as_deref(), parser)?;
    Some(wording::subject(&conditions).0)
}

/// `_spans`: every firing's open interval on the card: the evidence's `spans`, each a list of two
/// times, else each member's `started_at` and `ended_at`. One whose start is not a time is left
/// out; an end that is not one is open. `None` for evidence that isn't an object, a member that
/// isn't one where the members are read, and a time with an offset outside the years 1 to 9999,
/// where Python raises.
pub fn spans(evidence: &Json, members: &[Json]) -> Option<Vec<Span>> {
    let evidence = evidence.as_object()?;
    let pairs: Vec<(&Json, &Json)> = match field(evidence, "spans") {
        Some(Json::Array(raw)) => raw
            .iter()
            .filter_map(|pair| match pair {
                Json::Array(items) => match items.as_slice() {
                    [start, end] => Some((start, end)),
                    _ => None,
                },
                _ => None,
            })
            .collect(),
        _ => objects(members)?
            .into_iter()
            .map(|member| {
                (
                    field(member, "started_at").unwrap_or(&Json::Null),
                    field(member, "ended_at").unwrap_or(&Json::Null),
                )
            })
            .collect(),
    };
    let mut out = Vec::new();
    for (start, end) in pairs {
        if let Some(start) = shared::parse_time(start)? {
            out.push((start, shared::parse_time(end)?));
        }
    }
    Some(out)
}

/// `peak_groups`: the most groups open at once: the evidence's stored `peak_groups` (an integer,
/// `true` as 1; kept when old firings are compacted) or the intervals' ([`spans`],
/// [`peak_together`]), whichever is more. `None` where [`spans`] is. Python's card never calls it.
pub fn peak_groups(evidence: &Json, members: &[Json], now: DateTime<Utc>) -> Option<i128> {
    let stored = match evidence
        .as_object()
        .and_then(|fields| field(fields, "peak_groups"))
    {
        Some(Json::Int(stored)) => *stored,
        Some(Json::Bool(stored)) => i128::from(*stored),
        _ => 0,
    };
    let peak = i128::try_from(peak_together(&spans(evidence, members)?, now)).ok()?;
    Some(stored.max(peak))
}

/// `_closed_lead`: when the card closed (the members' latest `ended_at`, else the view's), its lead
/// part (`recovered 4:22 PM after 47 min`, `resolved` when every member was resolved by hand,
/// `stopped reporting` when every member stopped reporting or had no data, as with no members), and
/// whether it stopped reporting; nothing while it hasn't closed. `None` where a member's time has an
/// offset outside the years 1 to 9999.
fn closed_lead(
    view: &CardView,
    members: &[&Fields],
) -> Option<(Option<DateTime<Utc>>, Option<Part>, bool)> {
    let mut ends = Vec::new();
    for member in members {
        if let Some(end) = shared::parse_time(field(member, "ended_at").unwrap_or(&Json::Null))? {
            ends.push(end);
        }
    }
    let Some(ended) = ends.iter().max().copied().or(view.ended_at) else {
        return Some((None, None, false));
    };
    let after = after_text(view.started_at, ended)?;
    let closed_as = |member: &&Fields, how: &[&str]| matches!(field(member, "closed_as"), Some(Json::Str(closed)) if how.contains(&closed.as_str()));
    let stopped = members
        .iter()
        .all(|member| closed_as(member, &["stopped reporting", "no data"]));
    let by_hand = members
        .iter()
        .all(|member| closed_as(member, &["resolved"]));
    let verb = if stopped {
        "stopped reporting"
    } else if by_hand {
        "resolved"
    } else {
        "recovered"
    };
    let lead = Part::shown_as(
        format!("{verb} {} after {after}", format::clock(ended)),
        0,
        format!("{verb} {} after {after}", format::clock_text(ended)),
    );
    Some((Some(ended), Some(lead), stopped))
}

/// The time from `start` to `end` in words ([`format::duration`]).
fn after_text(start: DateTime<Utc>, end: DateTime<Utc>) -> Option<String> {
    format::duration(shared::total_seconds(
        end.signed_duration_since(start).num_microseconds()?,
    )?)
}

/// `several_groups_view`: `base`, the A card's view of the anchor firing, as the several-groups card:
///
/// - the sentence counts the groups over now (`2 of 42 checkout-api routes are over the limit`, `1
///   route is under the floor` for a floor, `None of the 42 ...` and `No routes are ...` once none
///   is): the evidence's integer `total` (`true` reads as `True`, as Python writes it), the
///   presentation's `subject` else the service the condition's query filters on, and the group's
///   noun (the presentation's `groupNoun`, else [`groups::group_noun`] with `extra_nouns`);
/// - the small line: since when, the presentation's `detail` with its slots filled, the limit per
///   group, the worst open group and its value, how many groups are fine, the window;
/// - once closed, the closed lead ([`closed_lead`]), `not a recovery` when it stopped reporting,
///   and the limit;
/// - under the chart, a numbered table of the [`NAMED_GROUPS`] worst groups when a name is too long
///   for the chart, then the change line ([`change_line`], at most 2,000 characters);
/// - the presentation's slots read the worst open member's value and operands (the anchor's facts'
///   operands when that member is the anchor and lists none), and once none is open, the one
///   recovered member's, when exactly one recovered.
///
/// The members are the evidence's, else the anchor's own row. `None` for evidence that isn't an
/// object, and where a part Python reads raises (the anchor's row, its details, the stored
/// presentation, the document, a filled slot or a number).
pub fn several_groups_view(
    monitor: &RollupMonitor,
    anchor: &MemberFiring,
    base: &CardView,
    evidence: &Json,
    extra_nouns: &BTreeMap<String, String>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let evidence = evidence.as_object()?;
    let owned = members_or_anchor(monitor, anchor, evidence, parser)?;
    let members = objects(&owned)?;
    let stored;
    let presentation = match &base.presentation {
        Some(presentation) => Some(presentation),
        None => {
            stored = seams::stored_presentation(&monitor.source)?;
            stored.as_ref()
        }
    };
    let noun = groups::group_noun(
        &monitor.group_by_keys,
        presentation.and_then(|presentation| presentation.group_noun.as_deref()),
        extra_nouns,
    );
    let subject = match presentation
        .and_then(|presentation| presentation.subject.clone())
        .filter(|subject| !subject.is_empty())
    {
        Some(subject) => Some(subject),
        None => subject_of(&monitor.source, parser)?,
    };
    let w = &base.wording;
    let floor = w.limit_text.as_deref().unwrap_or("").starts_with("floor");
    let higher = !floor;
    let open_now: Vec<&Fields> = members
        .iter()
        .copied()
        .filter(|member| is_open(member))
        .collect();
    let n = open_now.len();
    let n_wide = i128::try_from(n).ok()?;
    // `isinstance(total, int)`: `true` and `false` too, written as Python writes them.
    let total: Option<(i128, String)> = match field(evidence, "total") {
        Some(Json::Int(total)) => Some((*total, total.to_string())),
        Some(Json::Bool(total)) => Some((i128::from(*total), py::str_of(&Json::Bool(*total)))),
        _ => None,
    }
    .filter(|(total, _)| *total != 0);
    let plural = |count: i128| groups::plural(&noun, i64::try_from(count).unwrap_or(i64::MAX));
    let what = match subject.as_deref().filter(|subject| !subject.is_empty()) {
        Some(subject) => format!("{} ", mrkdwn::escape(subject)),
        None => String::new(),
    };
    let over = if floor {
        "under the floor"
    } else {
        "over the limit"
    };
    let verb = if n == 1 { "is" } else { "are" };
    let sentence = match (&total, n) {
        (Some((count, shown)), 0) => {
            format!("None of the {shown} {what}{} are {over}", plural(*count))
        }
        (None, 0) => format!("No {what}{} are {over}", plural(2)),
        (Some((count, shown)), _) => {
            format!("{n} of {shown} {what}{} {verb} {over}", plural(*count))
        }
        (None, _) => format!("{n} {what}{} {verb} {over}", plural(n_wide)),
    };
    let worst = ranked(&open_now, higher);
    let worst_value = worst.first().and_then(|member| field(member, "current"));
    let worst_number = worst_value.and_then(number);
    let worst_text = match (worst.first(), worst_number) {
        (Some(member), Some(value)) => format!(
            "worst {} {}",
            mrkdwn::escape(&groups::short_label(&name_of(member), groups::LABEL_LIMIT)),
            format::with_unit(Some(value), w.unit.as_deref())?
        ),
        _ => String::new(),
    };
    let limit = match w.limit_text.as_deref() {
        Some(limit) if !limit.is_empty() && limit != "fires on any" => {
            format!("{limit} per {noun}")
        }
        other => other.unwrap_or("").to_string(),
    };
    let fine = match &total {
        Some((count, _)) if *count > n_wide => {
            // Positive and at most `count`: `n_wide` is a length, at least 0.
            let rest = count.saturating_sub(n_wide);
            format!("{rest} {} fine", plural(rest))
        }
        _ => String::new(),
    };
    let since = since_part(base.started_at);
    // The presentation's slots read one member's value and operands, never the worst's value with
    // the anchor's operands: the worst open member, else the one member that recovered.
    let recovered: Vec<&Fields> = members
        .iter()
        .copied()
        .filter(|member| matches!(field(member, "closed_as"), Some(Json::Str(how)) if how == "recovered"))
        .collect();
    let slot_member = if open_now.is_empty() {
        match recovered.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    } else {
        worst.first().copied()
    };
    let mut presentation_current = None;
    let mut presentation_operands: Vec<(String, f64)> = Vec::new();
    if let Some(member) = slot_member {
        presentation_current = field(member, "current").and_then(number_not_bool);
        if let Some(Json::Object(operands)) = field(member, "operands") {
            presentation_operands = numbers_of(operands);
        } else if matches!(field(member, "id"), Some(Json::Str(id)) if *id == anchor.id) {
            if let Some(Json::Object(facts)) = or_empty_get(&anchor.evaluation_details, "facts")? {
                if let Some(Json::Object(operands)) = field(facts, "operands") {
                    presentation_operands = numbers_of(operands);
                }
            }
        }
    }
    let mut custom_detail = None;
    if let Some(detail) = presentation
        .and_then(|presentation| presentation.detail.as_deref())
        .filter(|detail| !detail.is_empty())
    {
        if let Some(doc) = shared::condition_of(&monitor.source, parser)? {
            let facts = object(vec![(
                "operands",
                Json::Object(
                    presentation_operands
                        .iter()
                        .map(|(name, value)| (name.clone(), Json::Float(*value)))
                        .collect(),
                ),
            )]);
            let slots = Slots {
                doc: &doc,
                current: presentation_current,
                on: detect_on(&doc.detect),
                shown_unit: w.unit.as_deref(),
                facts: Some(&facts),
                group: &[],
                metric_display: &base.metric_display,
            };
            custom_detail = wording::fill_presentation_text(detail, &slots)?
                .filter(|filled| !filled.is_empty());
        }
    }
    let small = vec![
        Some(since),
        Some(Part::new(custom_detail.clone().unwrap_or_default(), 0)),
        Some(Part::new(limit.clone(), 1)),
        Some(Part::new(worst_text, 2)),
        Some(Part::new(fine, 3)),
        Some(Part::new(w.window_text.clone().unwrap_or_default(), 4)),
    ];
    let (ended, lead, stopped) = closed_lead(base, &members)?;
    let closed = lead.map(|lead| {
        vec![
            Some(lead),
            stopped.then(|| Part::new("not a recovery", 0)),
            Some(Part::new(limit.clone(), 0)),
        ]
    });
    let mut blocks = Vec::new();
    let order = ranked(&members, higher);
    let named: Vec<&Fields> = order.iter().take(NAMED_GROUPS).copied().collect();
    let named_names: Vec<String> = named.iter().map(|member| name_of(member)).collect();
    if groups::needs_numbers(&named_names, groups::LABEL_LIMIT) {
        let width = named_names
            .iter()
            .map(|name| py::len(name))
            .max()
            .unwrap_or(0);
        let mut rows = Vec::new();
        for (index, (member, name)) in named.iter().zip(&named_names).enumerate() {
            let shown = match field(member, "current").and_then(number) {
                Some(value) => format::with_unit(Some(value), w.unit.as_deref())?,
                None => String::new(),
            };
            let row = format!(
                "{}  {}  {shown}",
                index.saturating_add(1),
                py::ljust(name, width)?
            );
            let mut row = py::rstrip(&row).to_string();
            if let Some(how) = field(member, "closed_as").filter(|how| how.truthy()) {
                row.push_str(&format!("  {}", py::str_of(how)));
            }
            rows.push(row);
        }
        if order.len() > NAMED_GROUPS {
            let more = order.len().saturating_sub(NAMED_GROUPS);
            rows.push(format!("+{more} other{}", if more > 1 { "s" } else { "" }));
        }
        blocks.push(section(groups::fenced(&rows, groups::FENCED_LIMIT)));
    }
    let closed_members: Vec<&Fields> = members
        .iter()
        .copied()
        .filter(|member| field(member, "closed_as").is_some_and(Json::truthy))
        .collect();
    if let Some(changes) = change_line_of(&closed_members, false) {
        blocks.push(context(py::slice(&changes, None, Some(2000))));
    }
    let mut view = base.clone();
    view.group = Vec::new();
    view.wording.sentence = sentence;
    view.wording.custom_detail = custom_detail;
    view.wording.uses_monitor_title = false;
    view.current = match worst_number {
        Some(value) => Some(value),
        None if open_now.is_empty() => presentation_current,
        None => base.current,
    };
    view.peak = None;
    view.peak_at = None;
    // The sentence counts groups: it changes when more are over, never when fewer.
    view.rank = Some(n as f64);
    view.now_text = (n > 0).then(|| format!("now {n} {}", plural(n_wide)));
    view.small_parts = Some(small);
    view.closed_parts = closed;
    view.after_chart = blocks;
    view.ended_at = if base.recovered { ended } else { base.ended_at };
    view.chart_alt = format!("{}: each {noun} over time against its limit", monitor.name);
    view.presentation_current = presentation_current;
    view.presentation_operands = Some(presentation_operands);
    view.presentation_override = true;
    Some(view)
}

/// `lines_chart`: the chart of the members' groups ([`chart_lines::render_lines`]): one line per
/// listed member whose name the evidence's `series.lines` holds, worst first, numbered when a name
/// is too long for a label; `fired_at` is the anchor's start, the title the monitor's name, the
/// worst line the colour of its severity, and the values are written in the evidence's `unit`.
///
/// `Some(None)` where Python draws none: fewer than two times, a time that doesn't read, no lines,
/// or anything the drawing refuses, such as a value that isn't a number (text reads as Python's
/// `float` reads it) in a line that would be drawn. Times and lines are iterated as Python iterates
/// them: text by its characters, an object by its keys. `None` where Python raises outside the
/// drawing: evidence that isn't an object, `times` or a line that is a number or `true`, and a time
/// with an offset outside the years 1 to 9999.
pub fn lines_chart(
    monitor: &RollupMonitor,
    fired_at: DateTime<Utc>,
    evidence: &Json,
    limit: Option<f64>,
    higher_is_worse: bool,
    zone: Option<&str>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    let evidence = evidence.as_object()?;
    let series: &Fields = match field(evidence, "series") {
        Some(Json::Object(series)) => series,
        _ => &[],
    };
    // `series.get("times") or []`: a value Python reads as false is no times.
    let raw_times = match field(series, "times") {
        Some(times) if times.truthy() => iterated(times)?,
        _ => Vec::new(),
    };
    let mut times = Vec::new();
    for at in &raw_times {
        times.push(shared::parse_time(at)?);
    }
    let lines_raw: &Fields = match field(series, "lines") {
        Some(Json::Object(lines)) => lines,
        _ => &[],
    };
    if times.len() < 2 || times.iter().any(Option::is_none) || lines_raw.is_empty() {
        return Some(None);
    }
    let times: Vec<DateTime<Utc>> = times.into_iter().flatten().collect();
    let members = ranked(&evidence_members(evidence), higher_is_worse);
    let order: Vec<String> = members
        .iter()
        .map(|member| name_of(member))
        .filter(|name| field(lines_raw, name).is_some())
        .collect();
    let numbered = groups::needs_numbers(
        &order.iter().take(NAMED_GROUPS).collect::<Vec<_>>(),
        groups::LABEL_LIMIT,
    );
    let mut built: Vec<(String, Vec<Json>, Option<f64>)> = Vec::new();
    for (index, name) in order.iter().enumerate() {
        let label = if numbered {
            format!(
                "{} \u{b7} {}",
                index.saturating_add(1),
                groups::short_label(name, groups::LABEL_LIMIT)
            )
        } else {
            name.clone()
        };
        // `{name: m.get("current")}` over every member: the last of one name wins.
        let rank = members
            .iter()
            .rev()
            .find(|member| name_of(member) == *name)
            .and_then(|member| field(member, "current"))
            .and_then(number);
        let values = iterated(field(lines_raw, name)?)?;
        built.push((label, values, rank));
    }
    let unit = match field(evidence, "unit") {
        Some(Json::Str(unit)) if !unit.is_empty() => Some(unit.as_str()),
        _ => None,
    };
    let value_text = move |value: f64| match unit {
        Some(unit) => format::with_unit(Some(value), Some(unit)),
        None => format::number(value),
    };
    // A level without an override is a colour of the card's own, which always reads.
    let (red, green, blue, alpha) = render::bar_color_rgba(Some(monitor.severity.as_str()), None)?;
    let line_color: Rgba = [
        u8::try_from(red).ok()?,
        u8::try_from(green).ok()?,
        u8::try_from(blue).ok()?,
        u8::try_from(alpha).ok()?,
    ];
    let mut lines = Vec::with_capacity(built.len());
    for (name, values, rank_value) in built {
        let read: Vec<Result<Option<f64>, ()>> = values.iter().map(chart_value).collect();
        let drawn = values.len() == times.len()
            && values
                .iter()
                .filter(|value| !matches!(value, Json::Null))
                .count()
                >= 2;
        if drawn && read.iter().any(Result::is_err) {
            return Some(None); // the drawing's `float(v)` raises, and Python draws no chart
        }
        lines.push(Line {
            name,
            values: read.into_iter().map(|value| value.ok().flatten()).collect(),
            rank_value,
        });
    }
    let chart = Lines {
        lines: &lines,
        times: &times,
        limit,
        fired_at: Some(fired_at),
        title: &monitor.name,
        value_text: &value_text,
        highlight: HIGHLIGHT,
        higher_is_worse,
        time_zone: zone,
        line_color: Some(line_color),
    };
    Some(chart_lines::render_lines(&chart, measure))
}

/// `list(value)` for a JSON value: a list's items, text's characters as text, an object's keys as
/// text. `None` for `null`, `true`, `false` and a number, which Python can't iterate.
fn iterated(value: &Json) -> Option<Vec<Json>> {
    match value {
        Json::Array(items) => Some(items.clone()),
        Json::Str(text) => Some(text.chars().map(|c| Json::Str(c.to_string())).collect()),
        Json::Object(fields) => Some(
            fields
                .iter()
                .map(|(key, _)| Json::Str(key.clone()))
                .collect(),
        ),
        Json::Null | Json::Bool(_) | Json::Int(_) | Json::Float(_) => None,
    }
}

/// A line's value as the drawing reads it, `float(v)`: a gap for `null`, a number (`true` and
/// `false` as 1 and 0, text as Python's `float` reads it), or an error.
fn chart_value(value: &Json) -> Result<Option<f64>, ()> {
    match value {
        Json::Null => Ok(None),
        Json::Str(text) => py::parse_float(text).map(Some).ok_or(()),
        other => number(other).map(Some).ok_or(()),
    }
}

/// `_limit`: the threshold's `value` (a number but `true` or `false`) and whether a higher value is
/// worse (any comparator but `lt` and `lte`). `None` for a threshold that is neither an object nor
/// empty, where Python raises.
fn limit_of(threshold: &Json) -> Option<(Option<f64>, bool)> {
    let fields: &Fields = match threshold {
        Json::Object(fields) => fields,
        other if !other.truthy() => &[],
        _ => return None,
    };
    let comparator = field(fields, "comparator")
        .filter(|comparator| comparator.truthy())
        .map_or(String::new(), py::str_of);
    let higher = comparator != "lt" && comparator != "lte";
    Some((field(fields, "value").and_then(number_not_bool), higher))
}

/// `SeveralGroupsCard.supports`: whether the firing gets the several-groups card: its monitor rolls
/// up ([`rolls_up`]) and isn't a heads-up. `None` where its family can't be told.
pub fn several_groups_supports(monitor: &RollupMonitor, parser: &dyn Parser) -> Option<bool> {
    if !rolls_up(monitor, parser)? {
        return Some(false);
    }
    Some(!is_heads_up(monitor, parser)?)
}

/// `SeveralGroupsCard.chart`: [`lines_chart`] against the threshold's limit, in its breach
/// direction. `None` also for a threshold that is neither an object nor empty.
pub fn several_groups_chart(
    monitor: &RollupMonitor,
    fired_at: DateTime<Utc>,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    let (limit, higher) = limit_of(&monitor.threshold)?;
    lines_chart(monitor, fired_at, evidence, limit, higher, zone, measure)
}

/// `SeveralGroupsCard.reminder`: `⏰ Still firing after 47 min · <sentence>`. `None` where the
/// time between the view's start and `now` can't be written.
pub fn several_groups_reminder(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    Some(format!(
        "\u{23f0} Still firing after {} \u{b7} {}",
        after_text(view.started_at, now)?,
        view.wording.sentence
    ))
}

/// `SeveralGroupsCard.mute_ended`: `🔔 Mute ended, still firing: <sentence> · <now>`.
pub fn several_groups_mute_ended(view: &CardView, now: DateTime<Utc>) -> String {
    format!(
        "\u{1f514} Mute ended, still firing: {} \u{b7} {}",
        view.wording.sentence,
        format::clock(now)
    )
}

// ------------------------------------------------------------------------------------ H: heads-up

/// `_retires`: when a model retires, as the table writes it: `—` without a date that reads (the
/// `eol_at` as Python's `str` writes it, by `datetime.fromisoformat`, its own date), `retired` on or
/// before `today`'s date, else `Dec 9`, with `*` when platforms' dates differ and `†` when another
/// platform still serves it.
fn retires(dep: &Fields, today: DateTime<Utc>) -> Option<String> {
    let eol = field(dep, "eol_at")
        .filter(|eol| eol.truthy())
        .and_then(|eol| py::fromisoformat(&py::str_of(eol)));
    let Some(eol) = eol else {
        return Some("\u{2014}".to_string());
    };
    let date = eol.wall.date();
    if date <= today.date_naive() {
        return Some("retired".to_string());
    }
    let mark = |key: &str, mark: &'static str| {
        if field(dep, key).is_some_and(Json::truthy) {
            mark
        } else {
            ""
        }
    };
    Some(format!(
        "{} {}{}{}",
        py::strftime(eol.wall, "%b")?,
        date.day(),
        mark("eol_by_provider", "*"),
        mark("still_current_on", "\u{2020}")
    ))
}

/// `heads_up_table`: `MODEL  CALLS  RETIRES  USE INSTEAD` in a code block ([`groups::fenced`]),
/// every line under 60 characters. CALLS is as wide as its widest number (`—` for none), RETIRES
/// eight ([`retires`]), USE INSTEAD keeps at least its header's width and the end of a long
/// replacement (after its last `/`, by [`groups::short_label`]), and MODEL takes what is left, at
/// most 24. Then a line for each mark used. `None` for a count from about 1.795e308 up, where
/// Python raises.
pub fn heads_up_table(rows: &[HeadsUpRow], today: DateTime<Utc>) -> Option<String> {
    let counts = rows
        .iter()
        .map(|row| match row.calls {
            Some(calls) => format::number(calls),
            None => Some("\u{2014}".to_string()),
        })
        .collect::<Option<Vec<String>>>()?;
    let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let count_width = counts
        .iter()
        .map(|count| wide(py::len(count)))
        .chain([wide(py::len("CALLS"))])
        .max()
        .unwrap_or(5);
    // Python's integers go below 0 here for a count wider than 48 characters and never overflow;
    // saturating, these give Python's widths for any count.
    let fixed = count_width.saturating_add(2 + 2 + 8 + 2);
    let instead_header = wide(py::len("USE INSTEAD"));
    let model_cap = 59_i64
        .saturating_sub(fixed)
        .saturating_sub(instead_header)
        .min(24)
        .max(wide(py::len("MODEL")));
    let cap = usize::try_from(model_cap).ok()?;
    let longest = rows
        .iter()
        .map(|row| wide(py::len(&groups::short_label(&row.model, cap))))
        .chain([wide(py::len("MODEL"))])
        .max()
        .unwrap_or(5);
    let width = usize::try_from(longest.min(model_cap)).ok()?;
    let budget = 59_i64
        .saturating_sub(wide(width).saturating_add(fixed))
        .max(instead_header);
    let budget = usize::try_from(budget).ok()?;
    let count_width = usize::try_from(count_width).ok()?;
    let mut lines = vec![format!(
        "{}  {}  {}  USE INSTEAD",
        py::ljust("MODEL", width)?,
        py::rjust("CALLS", count_width)?,
        py::ljust("RETIRES", 8)?
    )];
    for (row, count) in rows.iter().zip(&counts) {
        let name = py::ljust(&groups::short_label(&row.model, width), width)?;
        // `openai/gpt-5.1` reads `gpt-5.1`; anything still too long keeps its end.
        let replacement = field(&row.deprecation, "replacement")
            .filter(|replacement| replacement.truthy())
            .map_or("\u{2014}".to_string(), py::str_of);
        let instead = replacement
            .rsplit_once('/')
            .map_or(replacement.as_str(), |(_, last)| last);
        let instead = groups::short_label(instead, budget);
        let line = format!(
            "{name}  {}  {}  {instead}",
            py::rjust(count, count_width)?,
            py::ljust(&retires(&row.deprecation, today)?, 8)?
        );
        lines.push(py::slice(&line, None, Some(59)));
    }
    let any = |key: &str| {
        rows.iter()
            .any(|row| field(&row.deprecation, key).is_some_and(Json::truthy))
    };
    if any("eol_by_provider") {
        lines.push("* the first of several platforms' dates".to_string());
    }
    if any("still_current_on") {
        lines.push("\u{2020} still current on another platform".to_string());
    }
    Some(groups::fenced(&lines, groups::FENCED_LIMIT))
}

/// `_window_phrase`: `the last hour`, `the last day`, else `the` and [`format::window`].
fn window_phrase(seconds: i64) -> String {
    match seconds {
        3600 => "the last hour".to_string(),
        86400 => "the last day".to_string(),
        _ => format!("the {}", format::window(seconds)),
    }
}

/// `heads_up_view`: `base`, the A card's view of the anchor firing, as the heads-up card:
///
/// - the sentence counts the models called (`2 deprecated models were called in the last hour`):
///   the open members, else every member, and the monitor's window (an hour when it is 0);
/// - the small line: since when, when the first of them retires (the smallest `dep.eol_at` as text,
///   read by `datetime.fromisoformat`: `already retired` on or before `now`'s date, else `first
///   retires Dec 9`), the open members' calls (`true` counts as 1), the window;
/// - once closed, `cleared ... after ...` and `no deprecated calls now`, or the closed lead and
///   `not a recovery` when every model stopped reporting ([`closed_lead`]);
/// - under the chart, the table of the [`HEADS_UP_ROWS`] most-called models ([`heads_up_table`]),
///   then the change line while any is open.
///
/// The members are the evidence's, else the anchor's own row. `None` for evidence that isn't an
/// object, and where a part Python reads raises (the anchor's row, a number, a member's time).
pub fn heads_up_view(
    monitor: &RollupMonitor,
    anchor: &MemberFiring,
    base: &CardView,
    evidence: &Json,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let evidence = evidence.as_object()?;
    let owned = members_or_anchor(monitor, anchor, evidence, parser)?;
    let members = objects(&owned)?;
    let open_now: Vec<&Fields> = members
        .iter()
        .copied()
        .filter(|member| is_open(member))
        .collect();
    let shown = if open_now.is_empty() {
        &members
    } else {
        &open_now
    };
    let n = shown.len();
    let window = match monitor.evaluation_window_seconds {
        0 => 3600,
        seconds => seconds,
    };
    let sentence = format!(
        "{n} deprecated model{} {} called in {}",
        if n != 1 { "s" } else { "" },
        if n == 1 { "was" } else { "were" },
        window_phrase(window)
    );
    let mut soonest: Option<&str> = None;
    for member in shown {
        let raw = match field(member, "dep") {
            Some(Json::Object(dep)) => field(dep, "eol_at"),
            _ => None,
        };
        if let Some(Json::Str(raw)) = raw {
            if soonest.is_none_or(|soonest| raw.as_str() < soonest) {
                soonest = Some(raw);
            }
        }
    }
    let retires = match soonest
        .filter(|soonest| !soonest.is_empty())
        .and_then(py::fromisoformat)
    {
        Some(at) if at.wall.date() <= now.date_naive() => "already retired".to_string(),
        Some(at) => format!(
            "first retires {} {}",
            py::strftime(at.wall, "%b")?,
            at.wall.date().day()
        ),
        None => String::new(),
    };
    let calls: Vec<f64> = open_now
        .iter()
        .filter_map(|member| field(member, "current").and_then(number))
        .collect();
    let calls = py::sum(&calls);
    let calls_text = if calls != 0.0 {
        format!("{} calls", format::number(calls)?)
    } else {
        String::new()
    };
    let small = vec![
        Some(since_part(base.started_at)),
        Some(Part::new(retires, 1)),
        Some(Part::new(calls_text, 2)),
        Some(Part::new(format::window(window), 3)),
    ];
    let (ended, lead, stopped) = closed_lead(base, &members)?;
    let closed = match (lead, ended) {
        (Some(lead), Some(ended)) => {
            let after = after_text(base.started_at, ended)?;
            if stopped {
                // No model was seen to stop being called: the data stopped.
                Some(vec![Some(lead), Some(Part::new("not a recovery", 0))])
            } else {
                Some(vec![
                    Some(Part::shown_as(
                        format!("cleared {} after {after}", format::clock(ended)),
                        0,
                        format!("cleared {} after {after}", format::clock_text(ended)),
                    )),
                    Some(Part::new("no deprecated calls now", 0)),
                ])
            }
        }
        _ => None,
    };
    let rows: Vec<HeadsUpRow> = ranked(&members, true)
        .iter()
        .take(HEADS_UP_ROWS)
        .map(|member| HeadsUpRow {
            model: name_of(member),
            calls: field(member, "current").and_then(number),
            deprecation: match field(member, "dep") {
                Some(Json::Object(dep)) => dep.clone(),
                _ => Vec::new(),
            },
        })
        .collect();
    let mut blocks = vec![section(heads_up_table(&rows, now)?)];
    let closed_members: Vec<&Fields> = members
        .iter()
        .copied()
        .filter(|member| field(member, "closed_as").is_some_and(Json::truthy))
        .collect();
    if let Some(changes) = change_line_of(&closed_members, true) {
        if !open_now.is_empty() {
            blocks.push(context(py::slice(&changes, None, Some(2000))));
        }
    }
    let mut view = base.clone();
    view.group = Vec::new();
    view.wording.sentence = sentence;
    view.wording.unit = Some("{count}".to_string());
    view.wording.uses_monitor_title = false;
    view.current = if calls != 0.0 {
        Some(calls)
    } else {
        base.current
    };
    view.peak = None;
    view.peak_at = None;
    view.deprecation = None;
    view.rank = Some(n as f64);
    view.small_parts = Some(small);
    view.closed_parts = closed;
    view.after_chart = blocks;
    view.ended_at = if base.recovered { ended } else { base.ended_at };
    view.chart_alt = format!("{}: calls per deprecated model over time", monitor.name);
    Some(view)
}

/// `HeadsUpCard.supports`: whether the firing gets the heads-up card: its monitor rolls up
/// ([`rolls_up`]) and is a heads-up. `None` where its family can't be told.
pub fn heads_up_supports(monitor: &RollupMonitor, parser: &dyn Parser) -> Option<bool> {
    if !rolls_up(monitor, parser)? {
        return Some(false);
    }
    is_heads_up(monitor, parser)
}

/// `HeadsUpCard.chart`: [`lines_chart`] against the threshold's limit (none when it is 0), higher
/// worse whatever the comparator. `None` also for a threshold that is neither an object nor empty.
pub fn heads_up_chart(
    monitor: &RollupMonitor,
    fired_at: DateTime<Utc>,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
) -> Option<Option<ChartSpec>> {
    let (limit, _) = limit_of(&monitor.threshold)?;
    let limit = limit.filter(|limit| *limit != 0.0);
    lines_chart(monitor, fired_at, evidence, limit, true, zone, measure)
}

/// `HeadsUpCard.reminder`: `⏰ Still in use after 2 h · <sentence>`. `None` where the time between
/// the view's start and `now` can't be written.
pub fn heads_up_reminder(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    Some(format!(
        "\u{23f0} Still in use after {} \u{b7} {}",
        after_text(view.started_at, now)?,
        view.wording.sentence
    ))
}

/// `HeadsUpCard.mute_ended`: `🔔 Mute ended, still in use: <sentence> · <now>`.
pub fn heads_up_mute_ended(view: &CardView, now: DateTime<Utc>) -> String {
    format!(
        "\u{1f514} Mute ended, still in use: {} \u{b7} {}",
        view.wording.sentence,
        format::clock(now)
    )
}

// ------------------------------------------------------------------------------------------ helpers

/// `mapping.get(key)`: the first field named `key`.
fn field<'a>(fields: &'a Fields, key: &str) -> Option<&'a Json> {
    fields
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// `(value or {}).get(key)`: `Some(None)` for a value Python reads as false and an object without
/// the key; `None` for any other value, which has no `get`.
fn or_empty_get<'a>(value: &'a Json, key: &str) -> Option<Option<&'a Json>> {
    match value {
        Json::Object(fields) => Some(field(fields, key)),
        other if !other.truthy() => Some(None),
        _ => None,
    }
}

/// `float(value)` where `isinstance(value, (int, float))`: a number, `true` and `false` as 1 and 0.
fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Bool(value) => Some(f64::from(u8::from(*value))),
        other => number_not_bool(other),
    }
}

/// [`number`] without `true` and `false` (`and not isinstance(value, bool)`).
fn number_not_bool(value: &Json) -> Option<f64> {
    match value {
        Json::Int(value) => Some(*value as f64),
        Json::Float(value) => Some(*value),
        _ => None,
    }
}

/// `{str(k): float(v) for k, v in items if v is a number but true or false}`.
fn numbers_of(fields: &Fields) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    for (key, value) in fields {
        if let Some(value) = number_not_bool(value) {
            match out.iter_mut().find(|(seen, _)| seen == key) {
                Some(slot) => slot.1 = value,
                None => out.push((key.clone(), value)),
            }
        }
    }
    out
}

/// `str(member.get("name"))`: `None` for a member without one.
fn name_of(member: &Fields) -> String {
    py::str_of(field(member, "name").unwrap_or(&Json::Null))
}

/// `member.get("closed_as") is None`.
fn is_open(member: &Fields) -> bool {
    matches!(field(member, "closed_as"), None | Some(Json::Null))
}

/// Each member's fields; `None` for one that isn't an object.
fn objects(members: &[Json]) -> Option<Vec<&Fields>> {
    members.iter().map(Json::as_object).collect()
}

/// `_members`: the members the card's evidence lists, each that is an object, when `members` is a
/// list; none otherwise. `None` for evidence that isn't an object, where Python raises.
pub fn members(evidence: &Json) -> Option<Vec<Json>> {
    Some(
        evidence_members(evidence.as_object()?)
            .into_iter()
            .map(|member| Json::Object(member.to_vec()))
            .collect(),
    )
}

/// [`members`] of evidence that is an object.
fn evidence_members(evidence: &Fields) -> Vec<&Fields> {
    match field(evidence, "members") {
        Some(Json::Array(members)) => members.iter().filter_map(Json::as_object).collect(),
        _ => Vec::new(),
    }
}

/// `_members(evidence) or [member_json(ctx, ctx.firing)]`.
fn members_or_anchor(
    monitor: &RollupMonitor,
    anchor: &MemberFiring,
    evidence: &Fields,
    parser: &dyn Parser,
) -> Option<Vec<Json>> {
    let listed: Vec<Json> = evidence_members(evidence)
        .into_iter()
        .map(|member| Json::Object(member.to_vec()))
        .collect();
    if !listed.is_empty() {
        return Some(listed);
    }
    Some(vec![member_json(monitor, anchor, parser)?])
}

/// `_ranked`: the open members first, then the closed ones; each the worst first by `current` (a
/// member without a number last), then by name as text. Python's sort, so a NaN orders as there.
fn ranked<'a>(members: &[&'a Fields], higher_is_worse: bool) -> Vec<&'a Fields> {
    type Key = (bool, f64, String);
    let missing = if higher_is_worse {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    };
    let keyed: Vec<(Key, &'a Fields)> = members
        .iter()
        .map(|member| {
            let value = field(member, "current").and_then(number).unwrap_or(missing);
            let value = if higher_is_worse { -value } else { value };
            ((!is_open(member), value, name_of(member)), *member)
        })
        .collect();
    // Python's tuple order: the first item that differs (`!=`) decides by `<`.
    let less = |(a, _): &(Key, &'a Fields), (b, _): &(Key, &'a Fields)| {
        if a.0 != b.0 {
            return !a.0 && b.0;
        }
        if a.1 != b.1 {
            return a.1 < b.1;
        }
        a.2 < b.2
    };
    sorted_by(keyed, less)
        .into_iter()
        .map(|(_, member)| member)
        .collect()
}

/// The `since 3:15 PM` part of a small line.
fn since_part(started_at: DateTime<Utc>) -> Part {
    Part::shown_as(
        format!("since{}{}", format::NBSP, format::clock(started_at)),
        0,
        format!("since {}", format::clock_text(started_at)),
    )
}

/// The `on` of a detect that has one (`str(getattr(detect, "on", "") or "")`), else empty text.
fn detect_on(detect: &Detect) -> &str {
    match detect {
        Detect::Threshold(leaf) => &leaf.on,
        Detect::Anomaly(leaf) => &leaf.on,
        Detect::Forecast(leaf) => &leaf.on,
        Detect::Outlier(leaf) => &leaf.on,
        Detect::Composite { .. } | Detect::Compound(_) => "",
    }
}

fn text(value: &str) -> Json {
    Json::Str(value.to_string())
}

/// A section block of mrkdwn text, keys in Python's order.
fn section(text: String) -> Json {
    object(vec![
        ("type", Json::Str("section".to_string())),
        (
            "text",
            object(vec![
                ("type", Json::Str("mrkdwn".to_string())),
                ("text", Json::Str(text)),
            ]),
        ),
    ])
}

/// A context block of one mrkdwn text, keys in Python's order.
fn context(text: String) -> Json {
    object(vec![
        ("type", Json::Str("context".to_string())),
        (
            "elements",
            Json::Array(vec![object(vec![
                ("type", Json::Str("mrkdwn".to_string())),
                ("text", Json::Str(text)),
            ])]),
        ),
    ])
}
