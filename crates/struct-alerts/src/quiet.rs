//! The "went quiet" card (family E): something stopped arriving.
//!
//! Four situations open it, each with its own words: a **heartbeat** (a threshold on a count,
//! distinct count or rate that only an empty window meets, [`zero_floor`]), **freshness** (a
//! threshold on `now() - max(timestamp)`: the newest one is too old), **no data** (the monitor's
//! query matched nothing, so it can't tell whether things are OK) and **every group went quiet**.
//! The last two are grey ([`UNKNOWN_COLOR`]): missing data isn't the problem the monitor watches.
//!
//! ```text
//! billing-worker hasn't logged anything for 14 min
//! silent since 3:14 PM · alerts once it's quiet for 10 min
//! [the last hour in 2-minute columns; the quiet stretch striped]
//! Last thing it logged: invoice batch 8812 committed
//! ```
//!
//! The columns and the last log line are evidence, read once on the first post for the counted
//! query narrowed to the firing's group. The host reads them; this module takes what came back
//! ([`Reads`]) and makes the stored evidence of it ([`gathered`]; [`redrawn`] when the columns are
//! read again), then words the card ([`view`]) and draws its chart ([`chart`]). When it went quiet
//! is decided on that first post and kept; without evidence the card says the same from the firing
//! alone. [`preview_wording`] words a preview of the card from a document.
//!
//! Returns `None` on a formatting error or when Struct QL cannot parse the text.

use std::collections::BTreeMap;

use chrono::{DateTime, TimeDelta, Utc};
use struct_ql::compile::series::dependencies;
use struct_ql::contract::{Comparator, Detect, MetricTime, Monitor, Query, Signal};
use struct_ql::json::{object, Json};
use struct_ql::parser::Parser;

use crate::chart_layout::{self, ChartSpec, Measure};
use crate::columns::{self, Columns};
use crate::evidence;
use crate::family::Family;
use crate::format;
use crate::lines::Part;
use crate::mrkdwn;
use crate::py;
use crate::render::{CardView, UNKNOWN_COLOR};
use crate::seams::{self, MetricDisplay, Presentation};
use crate::shared::{self, MonitorSource};
use crate::units;
use crate::wording::{self, Slots, Wording};

/// The evidence's window: the last hour, up to the time of the post rounded up to a column.
const WINDOW_SECONDS: i64 = 3600;
/// One column of the chart.
const STEP_SECONDS: i64 = 120;
/// The most characters of the last log line the card shows.
const LAST_LINE_CHARS: usize = 150;
/// The most characters of the last log line the evidence keeps.
const LAST_LINE_KEPT: i64 = 500;
/// The details that can't tell whether things are OK.
const CANT_TELL: [&str; 2] = ["no data", "every group went quiet"];
/// Every detail the card words.
const KINDS: [&str; 4] = [
    "heartbeat",
    "freshness",
    "no data",
    "every group went quiet",
];
/// The reducers that count rows.
const COUNTING: [&str; 3] = ["count", "count_distinct", "countdistinct"];
/// The most whole days a Python `timedelta` holds, either way.
const MOST_DELTA_DAYS: i128 = 999_999_999;
const MICROS_PER_DAY: i128 = 86_400_000_000;
const MICROS_PER_SECOND: i128 = 1_000_000;

/// What the card reads of the monitor and the firing (Python's `DispatchContext`).
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The monitor's source: a condition's document, or a template.
    pub monitor: &'a MonitorSource,
    /// The monitor's name; empty text is none.
    pub name: &'a str,
    /// The monitor's `evaluation_window_seconds`: the quiet a heartbeat waited out when its document
    /// names no window. 0 reads as 300.
    pub evaluation_window_seconds: i64,
    /// The monitor's `for_seconds`: how long every group must stay quiet before it alerts.
    pub for_seconds: i64,
    /// The monitor's `no_data_threshold_seconds`. 0 reads as 600.
    pub no_data_threshold_seconds: i64,
    /// The monitor's `threshold`, as stored: its `value` is a freshness monitor's limit.
    pub threshold: &'a Json,
    /// The firing's `state`: an `expired` firing closes with the shared words, not the card's.
    pub state: &'a str,
    /// The firing's `evaluation_details`, as stored: `facts`, `no_data_range_started_at` and
    /// `resolved_reason` are read. Details that are neither an object nor empty make a function that
    /// reads them `None`, where Python raises.
    pub evaluation_details: &'a Json,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The firing's group: each key once, in the group's order. A value is written as Python's `str`
    /// writes it ([`py::str_of`]).
    pub group: &'a [(String, Json)],
}

/// What the evidence documents brought back, by document: each `None` when it wasn't run, failed or
/// didn't answer in time. A result for a document the card doesn't run is not read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reads<'a> {
    /// The arrivals per column: a `time_series` result (`{"points": [...]}`). Not run for a query
    /// whose filter reads another query.
    pub arrivals: Option<&'a Json>,
    /// The newest matching line of the last day: a `raw` result (`{"rows": [...]}`). Run for a logs
    /// query only, and not when the arrivals aren't.
    pub last_line: Option<&'a Json>,
}

/// What [`preview_wording`] words a preview from: `quiet_preview_wording`'s arguments besides the
/// document.
#[derive(Clone, Copy, Debug)]
pub struct Preview<'a> {
    /// `heartbeat` or `freshness`; any other detail is worded as Python words it.
    pub detail: &'a str,
    /// The value compared: a freshness monitor's age, in `unit`.
    pub current: Option<f64>,
    /// The facts its presentation's slots are filled from (see [`Slots::facts`]).
    pub facts: Option<&'a Json>,
    /// The monitor's window, in seconds.
    pub window_seconds: i64,
    /// The unit of the value compared, in the condition language's spelling.
    pub unit: Option<&'a str>,
    /// The group its slots name, each key once, in order.
    pub group: &'a [(String, Json)],
    pub presentation: Option<&'a Presentation>,
    /// What the metric catalog says of the metrics the condition reads; Python's default is
    /// [`seams::no_metric_display`].
    pub metric_display: &'a MetricDisplay,
    /// The monitor's name, the subject when nothing else names one.
    pub heading: &'a str,
    /// The clock, for when a freshness monitor's age started; Python's default is none.
    pub now: Option<DateTime<Utc>>,
}

/// `zero_floor(doc)`: whether the heartbeat's threshold is met only by a window where nothing
/// arrived. On any measure `<= v` or `< v` with `v` at most 0, or `== 0`; on a count or distinct
/// count of rows (not per entity), or a metric's sample count, also `< v` with `v` at most 1. False
/// for a detect that isn't a threshold, and for a threshold on no query (a formula).
pub fn zero_floor(doc: &Monitor) -> bool {
    let Detect::Threshold(leaf) = &doc.detect else {
        return false;
    };
    let Some(query) = doc.queries.iter().find(|query| query.name == leaf.on) else {
        return false;
    };
    let v = leaf.value;
    if (leaf.op == Comparator::Le && v <= 0.0)
        || (leaf.op == Comparator::Eq && v == 0.0)
        || (leaf.op == Comparator::Lt && v <= 0.0)
    {
        return true;
    }
    let aggregation = query.aggregation_or("count()");
    let head = aggregation
        .split_once('(')
        .map_or(aggregation, |(head, _)| head);
    let reducer = py::lower(py::strip(head));
    let counted = query.metric.is_none()
        && query.per_entity.is_none()
        && COUNTING.contains(&reducer.as_str());
    let metric_count = query
        .metric
        .as_ref()
        .is_some_and(|metric| metric.time == Some(MetricTime::Count));
    (counted || metric_count) && leaf.op == Comparator::Lt && v <= 1.0
}

/// `QuietCard.supports`: whether the card words this family's alert: an E family the card knows.
/// A no-data alert and every group going quiet need no condition (without one the card has words
/// and no chart); a heartbeat needs a condition with a [`zero_floor`], and freshness a condition.
pub fn supports(ctx: &Context<'_>, family: &Family, parser: &dyn Parser) -> Option<bool> {
    if family.letter != "E" || !KINDS.contains(&family.detail.as_str()) {
        return Some(false);
    }
    if cant_tell(family) {
        return Some(true);
    }
    let Some(doc) = shared::condition_of(ctx.monitor, parser)? else {
        return Some(false);
    };
    Some(family.detail != "heartbeat" || zero_floor(&doc))
}

/// The query documents the card's evidence is read with, by what [`Reads`] calls each: the columns
/// and, unless `redraw`, the last log line. None for a card without a counted query.
pub fn documents(
    ctx: &Context<'_>,
    family: &Family,
    now: DateTime<Utc>,
    redraw: bool,
    parser: &dyn Parser,
) -> Option<Vec<(&'static str, Json)>> {
    let window = window_of(ctx, family, now, parser)?;
    let Some(query) = &window.query else {
        return Some(Vec::new());
    };
    let arrivals = evidence::series_doc(query, window.start, window.end, STEP_SECONDS);
    let last_line = (!redraw).then(|| evidence::last_line_doc(query)).flatten();
    Some(
        [("arrivals", arrivals), ("last_line", last_line)]
            .into_iter()
            .filter_map(|(name, doc)| Some((name, doc?)))
            .collect(),
    )
}

/// `QuietCard.gather`, once its reads are back: the evidence the card stores. The window (`start`,
/// `end`, `step`: the hour up to `now` rounded up to a column) and, for a card with a counted query,
/// its `signal`, `subject` (the service its filter names, escaped) and `metric`; then the columns'
/// `counts` and the `last_line` (`{"at", "body"}`) when they were read; then `since`, when it went
/// quiet, decided here and kept.
///
/// The documents read are the counted query's (narrowed to the firing's group, but for every group
/// going quiet), which the host builds; a read for a document it doesn't build is not taken.
pub fn gathered(
    ctx: &Context<'_>,
    family: &Family,
    now: DateTime<Utc>,
    reads: &Reads<'_>,
    parser: &dyn Parser,
) -> Option<Json> {
    let window = window_of(ctx, family, now, parser)?;
    let run = window.query.as_ref().filter(|query| !semijoins(query));
    let taken = Reads {
        arrivals: run.and(reads.arrivals),
        last_line: run
            .filter(|query| query.signal == Signal::Logs)
            .and(reads.last_line),
    };
    let mut evidence = window.meta;
    evidence.extend(read(window.start, window.end, &taken)?);
    let went_quiet = quiet_since(ctx, family, &Json::Object(evidence.clone()), now, parser)?;
    put(&mut evidence, "since", Json::Str(shared::iso(went_quiet)));
    Some(Json::Object(evidence))
}

/// `QuietCard.redraw`, once its read is back: the stored `evidence` with the window and the columns
/// read again, keeping when it went quiet; `Some(None)` when the card reads no columns (no counted
/// query, or one whose filter reads another query) or they didn't come back. `evidence` is the
/// stored evidence, an object. Only the arrivals are read again: a `last_line` read is not taken.
pub fn redrawn(
    ctx: &Context<'_>,
    family: &Family,
    evidence: &Json,
    now: DateTime<Utc>,
    reads: &Reads<'_>,
    parser: &dyn Parser,
) -> Option<Option<Json>> {
    let window = window_of(ctx, family, now, parser)?;
    if !window.query.as_ref().is_some_and(|query| !semijoins(query)) {
        return Some(None);
    }
    let taken = Reads {
        arrivals: reads.arrivals,
        last_line: None,
    };
    let fresh = read(window.start, window.end, &taken)?;
    let Some((_, counts)) = fresh.into_iter().find(|(key, _)| key == "counts") else {
        return Some(None);
    };
    let mut out = evidence.as_object()?.to_vec();
    for (key, value) in window.meta {
        put(&mut out, &key, value);
    }
    put(&mut out, "counts", counts);
    Some(Some(Json::Object(out)))
}

/// `QuietCard.view`: the card's words on `base`. The sentence says how long it has been quiet (the
/// presentation's headline instead, when it has one that fills, but for a monitor that can't tell),
/// the small line when it went quiet, the presentation's detail and the rule in plain words; a
/// closed card says how it closed. The last log line goes under the chart, and a monitor that can't
/// tell is grey.
pub fn view(
    ctx: &Context<'_>,
    family: &Family,
    base: &CardView,
    evidence: &Json,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Option<CardView> {
    let since = quiet_since(ctx, family, evidence, now, parser)?;
    let closed = base.recovered && base.ended_at.is_some();
    let until = match base.ended_at {
        Some(ended) if closed => ended,
        _ => now,
    };
    let quiet = format::duration(chart_layout::most(
        0.0,
        chart_layout::seconds(until.signed_duration_since(since)),
    ))?;
    let stored;
    let presentation = match &base.presentation {
        Some(presentation) => Some(presentation),
        None => {
            stored = seams::stored_presentation(ctx.monitor)?;
            stored.as_ref()
        }
    };
    let subject_override = presentation
        .and_then(|presentation| presentation.subject.as_deref())
        .filter(|subject| !subject.is_empty());
    let who = who_of(ctx, evidence, subject_override);
    let (noun, verb) = noun_of(evidence.get("signal"));
    let cant_tell = cant_tell(family);
    let doc = shared::condition_of(ctx.monitor, parser)?;
    let facts = get(ctx.evaluation_details, "facts")?.filter(|facts| facts.as_object().is_some());
    let slots = doc.as_ref().map(|doc| Slots {
        doc,
        current: base.current,
        on: detect_on(&doc.detect).unwrap_or(""),
        shown_unit: base.wording.unit.as_deref(),
        facts,
        group: ctx.group,
        metric_display: &base.metric_display,
    });
    let said = Said {
        detail: &family.detail,
        who: &who,
        noun,
        verb,
        quiet: &quiet,
        closed,
        cant_tell,
    };
    let (sentence, custom) = words(&said, presentation, slots.as_ref())?;
    let lead = if cant_tell {
        "no data since"
    } else {
        "silent since"
    };
    let rule = rule_of(ctx, family, parser)?;
    let small = vec![
        Some(Part::shown_as(
            format!("{lead}{}{}", format::NBSP, format::clock(since)),
            0,
            format!("{lead} {}", format::clock_text(since)),
        )),
        Some(Part::new(custom.clone().unwrap_or_default(), 0)),
        Some(Part::new(rule.clone().unwrap_or_default(), 1)),
    ];
    let mut closed_parts = None;
    if let Some(ended) = base.ended_at.filter(|_| closed && ctx.state != "expired") {
        let reason = resolved_reason(ctx.evaluation_details)?;
        let head = if base.resolved_by_hand {
            "resolved by hand"
        } else if cant_tell && reason == Some("no_data_timeout") {
            "closed"
        } else if cant_tell {
            "data back"
        } else if family.detail == "heartbeat" {
            match noun {
                "spans" => "sending spans again",
                "samples" => "reporting again",
                _ => "logging again",
            }
        } else {
            "recovered"
        };
        closed_parts = Some(vec![
            Some(Part::shown_as(
                format!("{head} {} after {quiet}", format::clock(ended)),
                0,
                format!("{head} {} after {quiet}", format::clock_text(ended)),
            )),
            (head == "closed").then(|| Part::new("not a recovery", 0)),
            Some(Part::new(rule.unwrap_or_default(), 2)),
        ]);
    }
    let mut after = Vec::new();
    let last = evidence
        .get("last_line")
        .filter(|last| last.as_object().is_some() && last.truthy());
    if let Some(body) = last
        .and_then(|last| last.get("body"))
        .filter(|body| body.truthy())
    {
        let body = mrkdwn::truncate(&mrkdwn::escape(&py::str_of(body)), LAST_LINE_CHARS);
        after.push(context_block(&format!("Last thing it logged: {body}")));
    }
    let what = format!("{who} {noun} per {} min", STEP_SECONDS / 60);
    let mut out = base.clone();
    out.wording.sentence = sentence;
    out.wording.custom_detail = custom;
    out.wording.uses_monitor_title = false;
    out.small_parts = Some(small);
    out.closed_parts = closed_parts;
    out.after_chart = after;
    out.color = cant_tell.then(|| UNKNOWN_COLOR.to_string());
    out.chart_alt = format!("{what}: the last hour, with the quiet stretch striped");
    Some(out)
}

/// `QuietCard.chart`: the last hour's columns of what arrived, the quiet stretch striped from when
/// it went quiet to the end (or the firing's end), red, or grey for a monitor that can't tell,
/// labelled with how long. `Some(None)` without columns, as Python draws none, and where
/// [`columns::render_columns`] draws none. The title is the evidence's subject or metric, else the
/// monitor's name, as stored: the subject is escaped mrkdwn, drawn as it is.
pub fn chart(
    ctx: &Context<'_>,
    family: &Family,
    evidence: &Json,
    now: DateTime<Utc>,
    zone: Option<&str>,
    measure: &dyn Measure,
    parser: &dyn Parser,
) -> Option<Option<ChartSpec>> {
    evidence.as_object()?;
    let counts = evidence.get("counts");
    let start = shared::parse_time(field(evidence, "start"))?;
    let end = shared::parse_time(field(evidence, "end"))?;
    let (Some(Json::Array(counts)), Some(start), Some(end)) = (counts, start, end) else {
        return Some(None);
    };
    if counts.is_empty() {
        return Some(None);
    }
    let since = quiet_since(ctx, family, evidence, now, parser)?;
    let quiet_from = latest(start, earliest(since, end));
    let quiet_until = ctx.ended_at.map_or(end, |ended| earliest(end, ended));
    let label = if since >= start {
        let until = earliest(ctx.ended_at.unwrap_or(now), end);
        format!(
            "nothing for {}",
            format::duration(chart_layout::seconds(until.signed_duration_since(since)))?
        )
    } else {
        "nothing in the last hour".to_string()
    };
    let (noun, _) = noun_of(evidence.get("signal"));
    let who = evidence
        .get("subject")
        .filter(|subject| subject.truthy())
        .or_else(|| evidence.get("metric").filter(|metric| metric.truthy()))
        .map_or_else(|| ctx.name.to_string(), py::str_of);
    let title = format!("{who} {noun} per {} min", STEP_SECONDS / 60);
    let values = counts
        .iter()
        .map(float_or_zero)
        .collect::<Option<Vec<f64>>>()?;
    let series = vec![("all".to_string(), values)];
    let chart = Columns {
        title: &title,
        start,
        end,
        series: &series,
        quiet_from: Some(quiet_from),
        quiet_until: Some(quiet_until),
        quiet_label: Some(&label),
        quiet_tone: if cant_tell(family) { "grey" } else { "red" },
        normal: None,
        normal_label: "normal",
        legend: false,
        legend_names: None,
        time_zone: zone,
    };
    Some(columns::render_columns(&chart, measure))
}

/// `QuietCard.reminder`: the reply a repeat posts while it stays quiet. Always some text.
pub fn reminder(view: &CardView, now: DateTime<Utc>) -> Option<String> {
    let quiet = format::duration(chart_layout::seconds(
        now.signed_duration_since(view.started_at),
    ))?;
    Some(format!("\u{23f0} Still quiet after {quiet}"))
}

/// `QuietCard.mute_ended`: the reply when a mute ends and it is still quiet. Always some text.
pub fn mute_ended(now: DateTime<Utc>) -> Option<String> {
    Some(format!(
        "\u{1f514} Mute ended, still quiet \u{b7} {}",
        format::clock(now)
    ))
}

/// `QuietCard.worse`: whether the card can get worse while it fires: a freshness monitor's age can
/// grow, a heartbeat's count can't move further past its floor.
pub fn worse(family: &Family) -> bool {
    family.detail == "freshness"
}

/// `quiet_preview_wording(doc, ...)`: a preview's wording of a heartbeat or freshness card, and its
/// small line's parts: when it went quiet (a freshness monitor with an age and a clock), the
/// presentation's detail and the rule. The subject is the presentation's, else the service the
/// compared query's filter names, else its metric's display name, else `heading`.
pub fn preview_wording(
    doc: &Monitor,
    input: &Preview<'_>,
    parser: &dyn Parser,
) -> Option<(Wording, Vec<Option<Part>>)> {
    let on = detect_on(&doc.detect).unwrap_or("");
    let query = doc
        .queries
        .iter()
        .find(|query| query.name == on)
        .or(doc.queries.first());
    let (noun, verb) = signal_noun(query.map_or("logs", |query| query.signal.as_str()));
    let subject_override = input
        .presentation
        .and_then(|presentation| presentation.subject.as_deref())
        .filter(|subject| !subject.is_empty());
    let service = match (subject_override, query) {
        (None, Some(query)) => shared::service_of(query, parser)?,
        _ => None,
    };
    let who = if let Some(subject) = subject_override {
        mrkdwn::escape(subject)
    } else if let Some(service) = service {
        service
    } else if let Some(metric) = query.and_then(|query| query.metric.as_ref()) {
        let name = input
            .metric_display
            .label(&metric.metric)
            .and_then(|label| label.display_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or(&metric.metric);
        mrkdwn::escape(name)
    } else {
        let heading = py::strip(input.heading);
        mrkdwn::escape(if heading.is_empty() {
            "This monitor"
        } else {
            heading
        })
    };
    let factor = unit_age_factor(input.unit);
    let limit = match &doc.detect {
        Detect::Threshold(leaf) => Some(leaf.value),
        Detect::Forecast(leaf) => Some(leaf.value),
        _ => None,
    };
    let mut since_part = None;
    let quiet = if input.detail == "freshness" {
        let age = match (input.current, limit) {
            (Some(current), _) => chart_layout::most(0.0, current * factor),
            (None, Some(limit)) => chart_layout::most(0.0, limit * factor),
            (None, None) => input.window_seconds as f64,
        };
        let quiet = format::duration(age)?;
        if let (Some(current), Some(now)) = (input.current, input.now) {
            if current >= 0.0 {
                let since = earlier(now, float_delta(age)?)?;
                since_part = Some(Part::shown_as(
                    format!("silent since{}{}", format::NBSP, format::clock(since)),
                    0,
                    format!("silent since {}", format::clock_text(since)),
                ));
            }
        }
        quiet
    } else {
        format::duration(input.window_seconds as f64)?
    };
    let rule = rule_text(input.detail, input.window_seconds, 0, 600, limit, factor)?;
    let slots = Slots {
        doc,
        current: input.current,
        on,
        shown_unit: input.unit,
        facts: input.facts,
        group: input.group,
        metric_display: input.metric_display,
    };
    let said = Said {
        detail: input.detail,
        who: &who,
        noun,
        verb,
        quiet: &quiet,
        closed: false,
        cant_tell: false,
    };
    let (sentence, custom) = words(&said, input.presentation, Some(&slots))?;
    let mut wording = Wording::new(
        sentence,
        input.unit.map(str::to_string),
        rule.clone(),
        None,
        None,
    );
    wording.custom_detail = custom.clone();
    let parts = vec![
        since_part,
        Some(Part::new(custom.unwrap_or_default(), 0)),
        Some(Part::new(rule.unwrap_or_default(), 1)),
    ];
    Some((wording, parts))
}

// ------------------------------------------------------------------------------ what it says

/// What `_quiet_words` words a sentence from, besides the presentation.
struct Said<'a> {
    detail: &'a str,
    who: &'a str,
    noun: &'a str,
    verb: &'a str,
    quiet: &'a str,
    closed: bool,
    cant_tell: bool,
}

/// `_quiet_words`: the sentence, and the presentation's detail filled. The presentation's headline
/// replaces the sentence when it fills, but for a monitor that can't tell; `slots` is `None` for a
/// monitor without a condition, whose presentation fills nothing.
fn words(
    said: &Said<'_>,
    presentation: Option<&Presentation>,
    slots: Option<&Slots<'_>>,
) -> Option<(String, Option<String>)> {
    let (who, quiet) = (said.who, said.quiet);
    let mut sentence = if said.detail == "every group went quiet" {
        if said.closed {
            format!("Every group was quiet for {quiet}")
        } else {
            format!("Every group stopped reporting {quiet} ago")
        }
    } else if said.cant_tell {
        if said.closed {
            format!("No data for {quiet}: this monitor couldn't tell whether things were OK")
        } else {
            format!("No data for {quiet}: this monitor can't tell whether things are OK")
        }
    } else if said.detail == "freshness" {
        if said.closed {
            format!("{who} had nothing new for {quiet}")
        } else {
            let one = py::slice(said.noun, None, Some(-1));
            format!("{who}'s last {one} was {quiet} ago")
        }
    } else if said.closed {
        format!("{who} was silent for {quiet}")
    } else {
        format!("{who} {} for {quiet}", said.verb)
    };
    let (Some(presentation), Some(slots)) = (presentation, slots) else {
        return Some((sentence, None));
    };
    let headline = presentation
        .headline
        .as_deref()
        .filter(|headline| !headline.is_empty());
    if let Some(headline) = headline.filter(|_| !said.cant_tell) {
        if let Some(filled) = wording::fill_presentation_text(headline, slots)? {
            sentence = filled;
        }
    }
    let detail = presentation
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty());
    let custom = match detail {
        Some(detail) => wording::fill_presentation_text(detail, slots)?,
        None => None,
    };
    Some((sentence, custom))
}

/// `_rule`: the rule in plain words, from the monitor's columns and the counted query's window.
fn rule_of(ctx: &Context<'_>, family: &Family, parser: &dyn Parser) -> Option<Option<String>> {
    let window_seconds = window_seconds(ctx, parser)?;
    let no_data_threshold_seconds = if ctx.no_data_threshold_seconds == 0 {
        600
    } else {
        ctx.no_data_threshold_seconds
    };
    let limit = get(ctx.threshold, "value")?.and_then(Number::of);
    let factor = age_factor(ctx, parser)?;
    rule_text(
        &family.detail,
        window_seconds,
        ctx.for_seconds,
        no_data_threshold_seconds,
        limit.map(Number::float),
        factor,
    )
}

/// `_quiet_rule_text`: when the monitor alerts, in plain words. A freshness monitor without a
/// numeric limit has none.
fn rule_text(
    detail: &str,
    window_seconds: i64,
    for_seconds: i64,
    no_data_threshold_seconds: i64,
    freshness_limit: Option<f64>,
    age_factor: f64,
) -> Option<Option<String>> {
    Some(Some(match detail {
        "every group went quiet" if for_seconds > 0 => format!(
            "alerts once all are quiet for {}",
            whole_duration(for_seconds)
        ),
        "every group went quiet" => "alerts as soon as all go quiet".to_string(),
        "no data" => format!(
            "alerts once it's quiet for {}",
            whole_duration(no_data_threshold_seconds.max(60))
        ),
        "freshness" => match freshness_limit {
            Some(limit) => format!(
                "alerts once nothing new for {}",
                format::duration(limit * age_factor)?
            ),
            None => return Some(None),
        },
        _ => format!(
            "alerts once it's quiet for {}",
            whole_duration(window_seconds)
        ),
    }))
}

/// `fmt.duration(seconds)` of a whole number, which Python keeps exact; [`format::duration`] takes a
/// float, exact to 2^53.
fn whole_duration(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 60 {
        return format!("{s} s");
    }
    let minutes = s / 60;
    if minutes < 60 {
        return format!("{minutes} min");
    }
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if hours < 24 {
        return if minutes > 0 {
            format!("{hours} h {minutes} min")
        } else {
            format!("{hours} h")
        };
    }
    let (days, hours) = (hours / 24, hours % 24);
    if hours > 0 {
        format!("{days} d {hours} h")
    } else {
        format!("{days} d")
    }
}

/// `_noun`: what arrives (plural), and the words for it stopping, by the evidence's `signal`.
fn noun_of(signal: Option<&Json>) -> (&'static str, &'static str) {
    signal_noun(signal.and_then(Json::as_str).unwrap_or(""))
}

fn signal_noun(signal: &str) -> (&'static str, &'static str) {
    match signal {
        "traces" => ("spans", "hasn't sent any spans"),
        "metrics" => ("samples", "hasn't reported"),
        _ => ("log lines", "hasn't logged anything"),
    }
}

/// `_who`: the subject of the sentence: the presentation's, escaped; else the evidence's subject or
/// metric, as stored (escaped already); else the monitor's name, escaped, or `This monitor`.
fn who_of(ctx: &Context<'_>, evidence: &Json, subject_override: Option<&str>) -> String {
    if let Some(subject) = subject_override {
        return mrkdwn::escape(subject);
    }
    let subject = evidence
        .get("subject")
        .filter(|subject| subject.truthy())
        .or_else(|| evidence.get("metric").filter(|metric| metric.truthy()));
    match subject {
        Some(subject) => py::str_of(subject),
        None => mrkdwn::escape(if ctx.name.is_empty() {
            "This monitor"
        } else {
            ctx.name
        }),
    }
}

/// `_since`: when it went quiet. As decided on the first post (the evidence's `since`); else the
/// last line seen, exactly; else the end of the last column with anything in it (at most a column
/// late, and not after `now`); else what the firing alone says: a no-data gap's start (or the
/// firing's), the age a freshness check measured, counted back from that check, or a window of the
/// counted query before the heartbeat fired.
fn quiet_since(
    ctx: &Context<'_>,
    family: &Family,
    evidence: &Json,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Option<DateTime<Utc>> {
    evidence.as_object()?;
    if let Some(decided) = shared::parse_time(field(evidence, "since"))? {
        return Some(decided);
    }
    let last = evidence
        .get("last_line")
        .filter(|last| last.as_object().is_some() && last.truthy());
    if let Some(last) = last {
        if let Some(seen) = shared::parse_time(field(last, "at"))? {
            return Some(seen);
        }
    }
    let start = shared::parse_time(field(evidence, "start"))?;
    if let (Some(Json::Array(counts)), Some(start)) = (evidence.get("counts"), start) {
        let filled = counts
            .iter()
            .rposition(|count| Number::of(count).is_some_and(Number::positive));
        if let Some(index) = filled {
            let columns = i64::try_from(index).ok()?.checked_add(1)?;
            let column_end =
                chart_layout::later(start, whole_delta(STEP_SECONDS.checked_mul(columns)?)?)?;
            return Some(earliest(column_end, now));
        }
    }
    if cant_tell(family) {
        let gap = shared::parse_time(
            get(ctx.evaluation_details, "no_data_range_started_at")?.unwrap_or(&Json::Null),
        )?;
        return Some(gap.unwrap_or(ctx.started_at));
    }
    let facts = get(ctx.evaluation_details, "facts")?.filter(|facts| facts.as_object().is_some());
    let age = facts
        .and_then(|facts| facts.get("current"))
        .and_then(Number::of);
    if let Some(age) = age.filter(|age| family.detail == "freshness" && age.non_negative()) {
        let as_of = facts.map_or(&Json::Null, |facts| field(facts, "as_of"));
        let measured = shared::parse_time(as_of)?.unwrap_or(now);
        let seconds = age.float() * age_factor(ctx, parser)?;
        return earlier(measured, float_delta(seconds)?);
    }
    earlier(ctx.started_at, whole_delta(window_seconds(ctx, parser)?)?)
}

/// `_window_seconds`: the counted query's own window (the query's, else the document's), not the
/// monitor's longest, which a lookup query's longer window sets; without one the monitor's
/// evaluation window.
fn window_seconds(ctx: &Context<'_>, parser: &dyn Parser) -> Option<i64> {
    let window = match shared::condition_of(ctx.monitor, parser)? {
        None => None,
        Some(doc) => {
            let query = counted_query(&doc, parser)?;
            query
                .and_then(|query| query.window)
                .or(doc.window)
                .map(|window| window.seconds())
        }
    };
    Some(window.unwrap_or(if ctx.evaluation_window_seconds == 0 {
        300
    } else {
        ctx.evaluation_window_seconds
    }))
}

/// `_age_factor`: seconds per unit of a freshness formula's value.
fn age_factor(ctx: &Context<'_>, parser: &dyn Parser) -> Option<f64> {
    Some(unit_age_factor(
        card_source_unit(ctx.monitor, parser)?.as_deref(),
    ))
}

/// `_unit_age_factor`: seconds per `unit` (`ms`, `s`, `min` or `h`); 1 for any other, and for none.
fn unit_age_factor(unit: Option<&str>) -> f64 {
    match unit.filter(|unit| !unit.is_empty()).unwrap_or("s") {
        "ms" => 1e-3,
        "min" => 60.0,
        "h" => 3600.0,
        _ => 1.0,
    }
}

fn cant_tell(family: &Family) -> bool {
    CANT_TELL.contains(&family.detail.as_str())
}

/// `str(getattr(detect, "on", "") or "")`'s value: the name a detect compares, `None` for one that
/// names none (`composite`, `all`, `any`).
pub(crate) fn detect_on(detect: &Detect) -> Option<&str> {
    match detect {
        Detect::Threshold(leaf) => Some(&leaf.on),
        Detect::Anomaly(leaf) => Some(&leaf.on),
        Detect::Forecast(leaf) => Some(&leaf.on),
        Detect::Outlier(leaf) => Some(&leaf.on),
        Detect::Composite { .. } | Detect::Compound(_) => None,
    }
}

/// `payload.resolved_reason(firing)`: why a closed firing closed, when the details say it in text.
fn resolved_reason(details: &Json) -> Option<Option<&str>> {
    Some(get(details, "resolved_reason")?.and_then(Json::as_str))
}

/// `cards.card_source(monitor).unit`: the unit of a "crossed a line" condition's compared value: a
/// condition in `aggregate` mode whose detect is a threshold over no share of groups.
fn card_source_unit(monitor: &MonitorSource, parser: &dyn Parser) -> Option<Option<String>> {
    let Some(doc) = shared::condition_of(monitor, parser)? else {
        return Some(None);
    };
    let Detect::Threshold(leaf) = &doc.detect else {
        return Some(None);
    };
    if doc.mode != "aggregate" || leaf.min_share_of_groups.is_some() {
        return Some(None);
    }
    Some(units::output_unit(&doc, &leaf.on, &BTreeMap::new()))
}

// ----------------------------------------------------------------------------- the evidence

/// The evidence's window, and what it counts.
struct Window {
    /// `_documents(...)[0]`: `start`, `end` and `step`, then `signal`, `subject` and `metric` when
    /// there is a counted query.
    meta: Vec<(String, Json)>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    /// `_query`: the counted query, narrowed to the firing's group but for every group going quiet.
    query: Option<Query>,
}

fn window_of(
    ctx: &Context<'_>,
    family: &Family,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Option<Window> {
    let query = match shared::condition_of(ctx.monitor, parser)? {
        None => None,
        Some(doc) => match counted_query(&doc, parser)? {
            None => None,
            Some(query) if family.detail == "every group went quiet" => Some(query),
            Some(query) => Some(shared::group_scoped(&query, ctx.group, parser)?),
        },
    };
    let end = shared::ceil_to(now, STEP_SECONDS)?;
    let start = earlier(end, whole_delta(WINDOW_SECONDS)?)?;
    let mut meta = vec![
        ("start".to_string(), Json::Str(shared::iso(start))),
        ("end".to_string(), Json::Str(shared::iso(end))),
        ("step".to_string(), Json::Int(STEP_SECONDS.into())),
    ];
    if let Some(query) = &query {
        let metric = query
            .metric
            .as_ref()
            .map(|metric| metric.metric.as_str())
            .filter(|metric| !metric.is_empty())
            .map(mrkdwn::escape);
        meta.push((
            "signal".to_string(),
            Json::Str(query.signal.as_str().to_string()),
        ));
        meta.push((
            "subject".to_string(),
            optional_text(shared::service_of(query, parser)?),
        ));
        meta.push(("metric".to_string(), optional_text(metric)));
    }
    Some(Window {
        meta,
        start,
        end,
        query,
    })
}

/// `_read`: the columns' counts (each the sum of its groups') and the last line (`{"at", "body"}`,
/// its whitespace collapsed and at most 500 characters kept), from what came back.
fn read(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    reads: &Reads<'_>,
) -> Option<Vec<(String, Json)>> {
    let mut out = Vec::new();
    if let Some(arrivals) = reads.arrivals {
        if let Some(series) = buckets(Some(arrivals), start, end, STEP_SECONDS)? {
            let n = steps(start, end, STEP_SECONDS)?;
            let counts = if series.is_empty() {
                vec![0.0; n]
            } else {
                column_sums(&series, n)?
            };
            out.push(("counts".to_string(), floats_json(counts)));
        }
    }
    if let Some(row) = first_row(reads.last_line)? {
        let body = py::slice(&collapsed(row.get("body")), None, Some(LAST_LINE_KEPT));
        let at = row
            .get("timestamp")
            .filter(|at| at.truthy())
            .map(py::str_of)
            .unwrap_or_default();
        out.push((
            "last_line".to_string(),
            object(vec![("at", Json::Str(at)), ("body", Json::Str(body))]),
        ));
    }
    Some(out)
}

/// `evidence.counted_query(doc)`: the query whose rows the card counts: the first of the document's
/// that the detect's `on` reads, through formulas (a freshness formula `now() - L` gives `L`), else
/// the document's first query.
fn counted_query(doc: &Monitor, parser: &dyn Parser) -> Option<Option<Query>> {
    if let Some(on) = detect_on(&doc.detect) {
        let (queries, _) = dependencies(&doc.queries, &doc.formulas, &[on], false, parser).ok()?;
        if let Some(first) = queries.into_iter().next() {
            return Some(Some(first));
        }
    }
    Some(doc.queries.first().cloned())
}

/// `evidence._semijoins(query)`: whether the filter reads another query (`IN query('Q')`), which a
/// query document's one range can't keep, so the card goes without that evidence.
pub(crate) fn semijoins(query: &Query) -> bool {
    query
        .filter
        .as_deref()
        .unwrap_or("")
        .replace(' ', "")
        .contains("query(")
}

/// Values per group, one per step, the groups in order.
pub(crate) type Series = Vec<(String, Vec<f64>)>;

/// `evidence.buckets(result, start=start, end=end, step_seconds=step)`: a `time_series` result as
/// values per group (a point's `group` as Python's `str` writes it, empty for none), one per step
/// from `start`, an empty step 0, the groups in the order their first point came. `Some(None)` for
/// no result, and for one without a list of points. A point without a `bucket` time Python reads
/// is left out, and so is one outside the window; a point that isn't an object, a result that isn't
/// one, and a time outside the years 1 to 9999 in UTC make it `None`, where Python raises.
pub(crate) fn buckets(
    result: Option<&Json>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: i64,
) -> Option<Option<Series>> {
    let Some(result) = result.filter(|result| result.truthy()) else {
        return Some(None);
    };
    result.as_object()?;
    let Some(Json::Array(points)) = result.get("points") else {
        return Some(None);
    };
    let n = steps(start, end, step)?.max(1);
    let mut out: Vec<(String, Vec<f64>)> = Vec::new();
    for point in points {
        point.as_object()?;
        let Some(bucket) = point.get("bucket") else {
            continue;
        };
        let Some(at) = py::fromisoformat(&py::str_of(bucket).replace('Z', "+00:00")) else {
            continue;
        };
        let at = at.utc()?;
        let (offset, _) = py::divmod(
            chart_layout::seconds(at.signed_duration_since(start)),
            step as f64,
        )?;
        if !(offset >= 0.0 && offset < n as f64) {
            continue;
        }
        let index = offset as usize;
        let group = point
            .get("group")
            .filter(|group| group.truthy())
            .map(py::str_of)
            .unwrap_or_default();
        // Cannot overflow: `out` holds the group just pushed.
        #[allow(clippy::arithmetic_side_effects)]
        let at_group = match out.iter().position(|(name, _)| *name == group) {
            Some(at_group) => at_group,
            None => {
                out.push((group, vec![0.0; n]));
                out.len() - 1
            }
        };
        let value = point
            .get("value")
            .and_then(Number::of)
            .map_or(0.0, Number::float);
        let slot = out.get_mut(at_group)?.1.get_mut(index)?;
        *slot += value;
    }
    Some(Some(out))
}

/// `evidence.first_row(result)`: a `raw` result's first row's `fields`, when the row and they are
/// objects.
fn first_row(result: Option<&Json>) -> Option<Option<&Json>> {
    let Some(result) = result.filter(|result| result.truthy()) else {
        return Some(None);
    };
    result.as_object()?;
    let Some(Json::Array(rows)) = result.get("rows") else {
        return Some(None);
    };
    Some(
        rows.first()
            .filter(|row| row.as_object().is_some())
            .and_then(|row| row.get("fields"))
            .filter(|fields| fields.as_object().is_some()),
    )
}

/// `int((end - start).total_seconds() // step)`: how many whole steps the window holds.
fn steps(start: DateTime<Utc>, end: DateTime<Utc>, step: i64) -> Option<usize> {
    let (whole, _) = py::divmod(
        chart_layout::seconds(end.signed_duration_since(start)),
        step as f64,
    )?;
    Some(if whole > 0.0 { whole as usize } else { 0 })
}

/// `[sum(v[i] for v in series.values()) for i in range(n)]`: each step's sum over the groups, as
/// Python's `sum` adds floats. `None` for a group with fewer steps (`IndexError`).
pub(crate) fn column_sums(series: &[(String, Vec<f64>)], n: usize) -> Option<Vec<f64>> {
    (0..n)
        .map(|i| {
            let column = series
                .iter()
                .map(|(_, values)| values.get(i).copied())
                .collect::<Option<Vec<f64>>>()?;
            Some(py::sum(&column))
        })
        .collect()
}

// ------------------------------------------------------------------- Python's values and times

/// A JSON value Python reads as a number, `isinstance(value, (int, float))`: `true` and `false`
/// too, as 1 and 0.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Number {
    Int(i128),
    Float(f64),
}

impl Number {
    pub(crate) fn of(value: &Json) -> Option<Number> {
        match value {
            Json::Bool(flag) => Some(Number::Int(i128::from(*flag))),
            Json::Int(n) => Some(Number::Int(*n)),
            Json::Float(x) => Some(Number::Float(*x)),
            _ => None,
        }
    }

    /// `float(value)`.
    pub(crate) fn float(self) -> f64 {
        match self {
            Number::Int(n) => n as f64,
            Number::Float(x) => x,
        }
    }

    /// `value > 0`.
    pub(crate) fn positive(self) -> bool {
        match self {
            Number::Int(n) => n > 0,
            Number::Float(x) => x > 0.0,
        }
    }

    /// `value >= 0`.
    fn non_negative(self) -> bool {
        match self {
            Number::Int(n) => n >= 0,
            Number::Float(x) => x >= 0.0,
        }
    }
}

/// `float(value or 0)`: a value Python reads as false is 0, `true` 1, a number itself and text a
/// number Python's `float` reads. `None` for other text (`ValueError`) and for a list or an object
/// that isn't empty (`TypeError`).
pub(crate) fn float_or_zero(value: &Json) -> Option<f64> {
    if !value.truthy() {
        return Some(0.0);
    }
    match value {
        Json::Str(text) => py::parse_float(text),
        Json::Array(_) | Json::Object(_) => None,
        other => Number::of(other).map(Number::float),
    }
}

/// `mapping.get(key)` of a value Python reads as `value or {}`: `Some(None)` when the key is not
/// there or the value is false; `None` when the value is neither an object nor false
/// (`AttributeError`).
pub(crate) fn get<'a>(value: &'a Json, key: &str) -> Option<Option<&'a Json>> {
    if !value.truthy() {
        return Some(None);
    }
    value.as_object()?;
    Some(value.get(key))
}

/// `mapping.get(key)` of an object, `null` when the key is not there.
pub(crate) fn field<'a>(value: &'a Json, key: &str) -> &'a Json {
    value.get(key).unwrap_or(&Json::Null)
}

/// `" ".join(str(value or "").split())`: the value's text with its whitespace collapsed.
pub(crate) fn collapsed(value: Option<&Json>) -> String {
    let text = value
        .filter(|value| value.truthy())
        .map(py::str_of)
        .unwrap_or_default();
    py::split(&text).join(" ")
}

/// `object[key] = value`, as a Python dict sets it: in place when the key is there, else last.
pub(crate) fn put(object: &mut Vec<(String, Json)>, key: &str, value: Json) {
    match object.iter_mut().find(|(name, _)| name == key) {
        Some(slot) => slot.1 = value,
        None => object.push((key.to_string(), value)),
    }
}

pub(crate) fn optional_text(value: Option<String>) -> Json {
    value.map_or(Json::Null, Json::Str)
}

pub(crate) fn floats_json(values: Vec<f64>) -> Json {
    Json::Array(values.into_iter().map(Json::Float).collect())
}

/// A context block under the chart holding one mrkdwn text.
pub(crate) fn context_block(text: &str) -> Json {
    object(vec![
        ("type", Json::Str("context".to_string())),
        (
            "elements",
            Json::Array(vec![object(vec![
                ("type", Json::Str("mrkdwn".to_string())),
                ("text", Json::Str(text.to_string())),
            ])]),
        ),
    ])
}

/// Python's `min(a, b)` of two times: `a`, unless `b` is earlier.
fn earliest(a: DateTime<Utc>, b: DateTime<Utc>) -> DateTime<Utc> {
    if b < a {
        b
    } else {
        a
    }
}

/// Python's `max(a, b)` of two times: `a`, unless `b` is later.
fn latest(a: DateTime<Utc>, b: DateTime<Utc>) -> DateTime<Utc> {
    if b > a {
        b
    } else {
        a
    }
}

/// `at - delta` for an aware datetime: `None` outside Python's years 1 to 9999 (`OverflowError`).
pub(crate) fn earlier(at: DateTime<Utc>, delta: TimeDelta) -> Option<DateTime<Utc>> {
    chart_layout::in_range(at.checked_sub_signed(delta)?)
}

/// `timedelta(seconds=seconds)` for a whole number: `None` past what a `timedelta` holds
/// (`OverflowError`).
// Cannot overflow: an i64 of seconds in microseconds fits an i128.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn whole_delta(seconds: i64) -> Option<TimeDelta> {
    micros_delta(i128::from(seconds) * MICROS_PER_SECOND)
}

/// `timedelta(seconds=seconds)` for a float, as CPython builds it: the whole seconds exactly, the
/// fraction's microseconds from one float product (so 0.1234565 s is 123,456 µs), what is left of
/// them rounded half to even. `None` for NaN (`ValueError`), the infinities and past what a
/// `timedelta` holds (`OverflowError`).
// Cannot overflow: the whole part is at most 10^15 seconds either way here, so 10^21 microseconds
// (under 2^70), and the fraction with its rounding adds at most 10^6 more; the sum fits an i128.
#[allow(clippy::arithmetic_side_effects)]
fn float_delta(seconds: f64) -> Option<TimeDelta> {
    if !seconds.is_finite() {
        return None;
    }
    let whole = seconds.trunc();
    // Past 10^15 seconds the whole part alone is past any timedelta (999,999,999 days is 8.64e13 s).
    if whole.abs() > 1e15 {
        return None;
    }
    let mut micros = whole as i128 * MICROS_PER_SECOND;
    let fraction = seconds - whole;
    if fraction != 0.0 {
        let scaled = 1e6 * fraction;
        let part = scaled.trunc();
        micros += part as i128;
        let leftover = scaled - part;
        if leftover != 0.0 {
            let mut rounded = leftover.round();
            if (rounded - leftover).abs() == 0.5 {
                let odd = (micros & 1) as f64;
                rounded = 2.0 * ((leftover + odd) * 0.5).round() - odd;
            }
            micros += rounded as i128;
        }
    }
    micros_delta(micros)
}

/// A `timedelta` of `micros` microseconds: `None` past 999,999,999 days either way.
fn micros_delta(micros: i128) -> Option<TimeDelta> {
    let days = micros.div_euclid(MICROS_PER_DAY);
    if !(-MOST_DELTA_DAYS..=MOST_DELTA_DAYS).contains(&days) {
        return None;
    }
    let seconds = i64::try_from(micros.div_euclid(MICROS_PER_SECOND)).ok()?;
    let rest = i64::try_from(micros.rem_euclid(MICROS_PER_SECOND)).ok()?;
    TimeDelta::try_seconds(seconds)?.checked_add(&TimeDelta::microseconds(rest))
}
