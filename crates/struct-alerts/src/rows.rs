//! The "it happened" card (family F): a batch of new rows, where the lines are the alert.
//!
//! An each-new-row monitor alerts once per check with the rows it matched. The card's layout
//! follows them:
//!
//! - when they cluster into a few kinds (one attribute whose 2 to 5 values cover at least 80% of
//!   the batch's rows, [`cluster_key`]), the columns are stacked by that attribute with a legend, and
//!   the newest line sits under the chart;
//! - when there are only a handful (5 or fewer) or they don't cluster, the columns are plain and the
//!   newest 5 lines sit under the chart as a small table ([`table`]);
//! - when the last 15 minutes hold at least 3 lines and at least 3 times what the same 15 minutes
//!   held a week earlier ([`burst`]), the sentence counts those 15 minutes
//!   (`12 log lines from payments-api in the last 15 min, about 4× normal`) and the chart shades the
//!   week-earlier columns' normal range ([`normal_range`]).
//!
//! ```text
//! 37 new log lines from payments-api
//! lines containing 'card declined' · since 3:42 PM
//! [the last 2 hours in 5-minute columns]
//! 3:44:07 PM  do_not_honor  card declined for order 8812
//! ```
//!
//! A batch is one card, posted once: it is never redrawn, has no reminder or mute reply, and can't
//! get worse. The columns, the week-ago baseline and the two 15-minute counts are evidence read on
//! that post; the host reads them for the document's first query, and this module takes what came
//! back ([`Reads`]) and makes the stored evidence of it ([`gathered`]), then words the card
//! ([`view`]) and draws its chart ([`chart`]). Without evidence the card still shows the lines.
//!
//! Returns `None` on a formatting error, for text Struct QL cannot parse,
//! and counts past 2^53 (from 2^127 for a batch's row count), which no batch reaches and whose
//! shares Python divides exactly.

use chrono::{DateTime, Utc};
use struct_ql::compile::decode::parse_group_key;
use struct_ql::contract::Query;
use struct_ql::json::{object, Json};
use struct_ql::parse::{FilterNode, Value};
use struct_ql::parser::Parser;

use crate::chart_layout::{self, ChartSpec, Measure};
use crate::columns::{self, Columns};
use crate::family::Family;
use crate::format;
use crate::lines::Part;
use crate::mrkdwn;
use crate::py;
use crate::quiet::{
    buckets, collapsed, column_sums, context_block, detect_on, earlier, field, float_or_zero,
    floats_json, put, semijoins, whole_delta, Number,
};
use crate::render::CardView;
use crate::seams;
use crate::shared::{self, MonitorSource};
use crate::wording::{self, Slots};
use crate::zone::Zone;

/// The evidence's window: the last 2 hours, up to the time of the post rounded up to a column.
const WINDOW_SECONDS: i64 = 7200;
/// One column of the chart.
const STEP_SECONDS: i64 = 300;
/// How many columns the window holds.
const STEPS: usize = 24;
/// The most rows that never cluster.
const HANDFUL: i128 = 5;
/// The most values an attribute the rows cluster on has.
const CLUSTER_MAX_VALUES: usize = 5;
/// The least share of the batch's rows those values cover.
const CLUSTER_COVERAGE: f64 = 0.8;
/// The span a burst is counted over: the 15 minutes up to the post.
const BURST_SECONDS: i64 = 900;
/// How many times the week-earlier count a burst holds, at least.
const BURST_RATIO: f64 = 3.0;
/// The fewest lines a burst holds.
const BURST_MIN_LINES: f64 = 3.0;
/// The most lines the table shows.
const TABLE_ROWS: usize = 5;
/// The most characters of one line of the table, or of the legend's list.
const LINE_CHARS: usize = 60;
/// The most characters of the newest line the card shows under a stacked chart.
const LATEST_CHARS: usize = 150;
/// A batch's attributes that are read from the standard fields of a row.
const STANDARD: [&str; 2] = ["service.name", "severity_text"];
/// A row's fields that are not attributes.
const NOT_ATTRIBUTES: [&str; 7] = [
    "id",
    "timestamp",
    "ingested_at",
    "body",
    "trace_id",
    "span_id",
    "attributes",
];
/// The most values a batch counts for one attribute: an attribute with more is left out.
const MAX_VALUES: usize = 5;
/// The most attributes a batch counts, in the order first seen.
const MAX_KEYS: usize = 40;

/// What the card reads of the monitor and the firing (Python's `DispatchContext`).
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The monitor's source: a condition's document, or a template.
    pub monitor: &'a MonitorSource,
    /// The monitor's name; empty text is none.
    pub name: &'a str,
    /// The firing's `evaluation_details`, as stored. The batch is its `each_new_row` object:
    /// `row_count`, the first `rows`, the `newest` rows when the first left some out, and the
    /// `values` each attribute had over every row.
    pub evaluation_details: &'a Json,
    pub started_at: DateTime<Utc>,
    /// The firing's group: each key once, in the group's order. A value is written as Python's `str`
    /// writes it ([`py::str_of`]).
    pub group: &'a [(String, Json)],
}

/// What the evidence documents brought back, by document: each `None` when it wasn't run, failed or
/// didn't answer in time. None is run for a query whose filter reads another query.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reads<'a> {
    /// The matches per column, split by the attribute the rows cluster on when they do: a
    /// `time_series` result (`{"points": [...]}`).
    pub split: Option<&'a Json>,
    /// The matches per column a week earlier, aligned with the window: a `time_series` result.
    pub baseline: Option<&'a Json>,
    /// The matches in the 15 minutes up to the post: a `scalar` result (`{"rows": [...]}`).
    pub recent: Option<&'a Json>,
    /// The matches in the same 15 minutes a week earlier: a `scalar` result.
    pub week_ago: Option<&'a Json>,
}

/// A burst: the last 15 minutes against the same 15 minutes a week earlier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Burst {
    /// The lines in the last 15 minutes.
    pub recent: f64,
    /// `recent` over the week-earlier count.
    pub ratio: f64,
    /// The top of the shaded normal range, per column.
    pub upper: f64,
    /// The bottom of the shaded normal range, per column.
    pub lower: f64,
}

/// `RowsCard.supports`: whether the card words this family's alert: an F family whose firing holds
/// a batch with at least one row, for a monitor with a condition.
pub fn supports(ctx: &Context<'_>, family: &Family, parser: &dyn Parser) -> Option<bool> {
    if family.letter != "F" || batch(ctx).is_none() || rows_of(ctx).is_empty() {
        return Some(false);
    }
    Some(shared::condition_of(ctx.monitor, parser)?.is_some())
}

/// `newest_rows(ctx)`: the batch's newest rows, newest first: the kept `newest` when the first rows
/// left some out (and it holds any), else the first rows. Rows that aren't objects are left out.
pub fn newest_rows<'a>(ctx: &Context<'a>) -> Vec<&'a Json> {
    let rows = match batch(ctx).and_then(|batch| batch.get("newest")) {
        Some(Json::Array(newest)) if !newest.is_empty() => objects(newest),
        _ => rows_of(ctx),
    };
    rows.into_iter().rev().collect()
}

/// `batch_values(ctx)`: how many rows carry each value, per attribute, over every row the batch
/// emitted (its `values`, the objects among them); for a batch stored without them, counted over
/// its first rows as `monitor_batch_summary.value_counts` counts them.
pub fn batch_values(ctx: &Context<'_>) -> Vec<(String, Json)> {
    match batch(ctx).and_then(|batch| batch.get("values")) {
        Some(Json::Object(values)) => values
            .iter()
            .filter(|(_, counts)| counts.as_object().is_some())
            .cloned()
            .collect(),
        _ => value_counts(&rows_of(ctx)),
    }
}

/// `cluster_key(values, total)`: the attribute the rows cluster on, from each attribute's counts
/// (an object of value to count; a count that isn't a positive number is left out, a fraction cut
/// to a whole number): one with 2 to 5 values covering at least 80% of `total` rows, the one
/// covering most first, then the most even split. `Some(None)` when none does, and for a handful of
/// rows (`total` at most 5). `None` for counts that aren't objects, a count that is infinite or cut
/// to 0 among others (Python raises), and past 2^53.
pub fn cluster_key(values: &[(String, Json)], total: i128) -> Option<Option<String>> {
    if total <= HANDFUL {
        return Some(None);
    }
    let mut keys: Vec<&(String, Json)> = values.iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    let mut best: Option<(f64, f64, &str)> = None;
    for (key, counts) in keys {
        let mut seen: Vec<(String, i128)> = Vec::new();
        for (value, count) in counts.as_object()? {
            let Some(count) = Number::of(count).filter(|count| count.positive()) else {
                continue;
            };
            let count = count.int()?;
            match seen.iter_mut().find(|(kept, _)| kept == value) {
                Some(slot) => slot.1 = count,
                None => seen.push((value.clone(), count)),
            }
        }
        let n = seen
            .iter()
            .try_fold(0i128, |sum, (_, count)| sum.checked_add(*count))?;
        if !(2..=CLUSTER_MAX_VALUES).contains(&seen.len())
            || int_lt(n, CLUSTER_COVERAGE * total as f64)
        {
            continue;
        }
        let terms = seen
            .iter()
            .map(|(_, count)| {
                let share = exact_ratio(*count, n)?;
                (share > 0.0).then(|| share * share.ln())
            })
            .collect::<Option<Vec<f64>>>()?;
        let evenness = -py::sum(&terms);
        let share = exact_ratio(n, total)?;
        let better = match best {
            None => true,
            Some((kept, kept_evenness, _)) => {
                share > kept || (share == kept && evenness > kept_evenness)
            }
        };
        if better {
            best = Some((share, evenness, key));
        }
    }
    Some(best.map(|(_, _, key)| key.to_string()))
}

/// `normal_range(evidence)`: roughly the 10th to 90th percentile of the week-earlier columns (the
/// evidence's `baseline`), as (lower, upper). `Some(None)` without a list of them. `None` for
/// evidence that isn't an object and a column Python's `float` refuses.
pub fn normal_range(evidence: &Json) -> Option<Option<(f64, f64)>> {
    evidence.as_object()?;
    let Some(Json::Array(base)) = evidence.get("baseline") else {
        return Some(None);
    };
    if base.is_empty() {
        return Some(None);
    }
    let values = base
        .iter()
        .map(float_or_zero)
        .collect::<Option<Vec<f64>>>()?;
    let ordered = chart_layout::sorted_by(values, |a, b| a < b);
    let last = ordered.len().saturating_sub(1);
    let upper_at = last.min(((0.9 * ordered.len() as f64).ceil() as usize).saturating_sub(1));
    let lower_at = (0.1 * ordered.len() as f64).floor() as usize;
    Some(Some((*ordered.get(lower_at)?, *ordered.get(upper_at)?)))
}

/// `burst(evidence)`: whether the last 15 minutes (the evidence's `recent`) are out of the ordinary
/// against the same 15 minutes a week earlier (`week_ago`): at least 3 lines, at least 1 a week
/// earlier and at least 3 times as many, with a [`normal_range`] to shade. `None` where
/// [`normal_range`] is, which Python reads first.
pub fn burst(evidence: &Json) -> Option<Option<Burst>> {
    evidence.as_object()?;
    let recent = evidence.get("recent").and_then(Number::of);
    let week_ago = evidence.get("week_ago").and_then(Number::of);
    let span = normal_range(evidence)?;
    let (Some(recent), Some(week_ago), Some((lower, upper))) = (recent, week_ago, span) else {
        return Some(None);
    };
    if recent.lt(BURST_MIN_LINES) || week_ago.lt(1.0) || recent.lt(BURST_RATIO * week_ago.float()) {
        return Some(None);
    }
    Some(Some(Burst {
        recent: recent.float(),
        ratio: recent.float() / week_ago.float(),
        upper,
        lower,
    }))
}

/// `times_normal(ratio)`: `about 4× normal`, at two significant figures under 10, else rounded to a
/// whole number and grouped. `None` for NaN and the infinity (Python raises).
pub fn times_normal(ratio: f64) -> Option<String> {
    let shown = if ratio < 10.0 {
        py::general(ratio, 2)?
    } else {
        py::int_grouped(py::round_whole(ratio)?)?
    };
    Some(format!("about {shown}\u{d7} normal"))
}

/// `table(rows, zone)`: the table's lines for `rows` (newest first, at most 5): the time on the
/// clock of `zone` (UTC for none or a name that isn't a zone), the values of the two attributes that
/// differ most between the rows and that at least half of them carry (each at most 20 characters),
/// then the line, each at most 60 characters. `None` for a row that isn't an object, and for a time
/// that falls outside Python's years 1 to 9999 in the zone (Python raises).
pub fn table(rows: &[&Json], zone: Option<&str>) -> Option<Vec<String>> {
    let shown: Vec<&Json> = rows.iter().take(TABLE_ROWS).copied().collect();
    let values = shown
        .iter()
        .map(|row| row.as_object().map(row_values))
        .collect::<Option<Vec<_>>>()?;
    let lookup = |row: &[(String, String)], key: &str| -> Option<String> {
        row.iter()
            .find(|(kept, _)| kept == key)
            .map(|(_, value)| value.clone())
    };
    let distinct = |key: &str| {
        let mut seen: Vec<Option<String>> = Vec::new();
        for row in &values {
            let value = lookup(row, key);
            if !seen.contains(&value) {
                seen.push(value);
            }
        }
        seen.len()
    };
    let mut keys: Vec<String> = Vec::new();
    for row in &values {
        for (key, _) in row {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
    }
    let mut keys: Vec<(usize, String)> =
        keys.into_iter().map(|key| (distinct(&key), key)).collect();
    keys.sort();
    // Cannot overflow: `carried` counts rows in memory, at most isize::MAX, so twice it fits.
    #[allow(clippy::arithmetic_side_effects)]
    let differing: Vec<String> = keys
        .into_iter()
        .filter(|(count, key)| {
            let carried = values
                .iter()
                .filter(|row| lookup(row, key).is_some())
                .count();
            *count > 1 && carried * 2 >= values.len()
        })
        .map(|(_, key)| key)
        .take(2)
        .collect();
    let mut out = Vec::new();
    for (row, vals) in shown.iter().zip(&values) {
        let mut parts = vec![match shared::parse_time(field(row, "timestamp"))? {
            Some(at) => clock_in(at, zone)?,
            None => "-".to_string(),
        }];
        for key in &differing {
            let value = lookup(vals, key).unwrap_or_else(|| "-".to_string());
            parts.push(py::slice(&value, None, Some(20)));
        }
        let body = collapsed(row.get("body"));
        if !body.is_empty() {
            parts.push(body);
        }
        let line = parts.join("  ");
        out.push(if py::len(&line) <= LINE_CHARS {
            line
        } else {
            let kept = i64::try_from(LINE_CHARS - 1).ok()?;
            format!("{}\u{2026}", py::slice(&line, None, Some(kept)))
        });
    }
    Some(out)
}

/// `RowsCard.gather`, once its reads are back: the evidence the card stores. The window (`start`,
/// `end`, `step`: the 2 hours up to `now` rounded up to a column) and the attribute the rows cluster
/// on (`key`, or null); then, when they were read, the columns by that attribute's value (`split`;
/// by group, or `all`, without one), the week-earlier columns summed (`baseline`) and the two
/// 15-minute counts (`recent`, `week_ago`).
///
/// The documents read are the condition's first query's (split by `key` when there is one), which
/// the host builds: none for a monitor without a condition or a query, and none for a query whose
/// filter reads another query. A read for a document it doesn't build is not taken. `None` for a
/// batch's `row_count` that is NaN or infinite, and for one of 2^127 or more.
pub fn gathered(
    ctx: &Context<'_>,
    now: DateTime<Utc>,
    reads: &Reads<'_>,
    parser: &dyn Parser,
) -> Option<Json> {
    let end = shared::ceil_to(now, STEP_SECONDS)?;
    let start = earlier(end, whole_delta(WINDOW_SECONDS)?)?;
    let key = cluster_key(&batch_values(ctx), count(ctx)?)?;
    let mut out = vec![
        ("start".to_string(), Json::Str(shared::iso(start))),
        ("end".to_string(), Json::Str(shared::iso(end))),
        ("step".to_string(), Json::Int(STEP_SECONDS.into())),
        ("key".to_string(), key.clone().map_or(Json::Null, Json::Str)),
    ];
    let Some(query) = first_query(ctx, parser)? else {
        return Some(Json::Object(out));
    };
    // The 15 minutes the two counts read start here, as Python computes it for their documents.
    earlier(now, whole_delta(BURST_SECONDS)?)?;
    let taken = if semijoins(&query) {
        Reads::default()
    } else {
        *reads
    };
    if let Some(split) = buckets(taken.split, start, end, STEP_SECONDS)? {
        let mut groups: Vec<(String, Json)> = Vec::new();
        for (group, values) in split {
            let name = match &key {
                Some(key) => parse_group_key(&group)
                    .into_iter()
                    .find(|(label, _)| label == key)
                    .map_or(group, |(_, value)| value),
                None if group.is_empty() => "all".to_string(),
                None => group,
            };
            put(&mut groups, &name, floats_json(values));
        }
        if groups.is_empty() {
            groups.push(("all".to_string(), floats_json(vec![0.0; STEPS])));
        }
        out.push(("split".to_string(), Json::Object(groups)));
    }
    if let Some(base) = buckets(taken.baseline, start, end, STEP_SECONDS)? {
        let sums = if base.is_empty() {
            vec![0.0; STEPS]
        } else {
            column_sums(&base, STEPS)?
        };
        out.push(("baseline".to_string(), floats_json(sums)));
    }
    for (name, read) in [("recent", taken.recent), ("week_ago", taken.week_ago)] {
        if let Some(value) = scalar(read)? {
            out.push((name.to_string(), Json::Float(value)));
        }
    }
    Some(Json::Object(out))
}

/// `RowsCard.redraw`: a batch's card is posted once, so it is never redrawn. Always `None`.
pub fn redrawn() -> Option<Json> {
    None
}

/// `RowsCard.view`: the card's words on `base`. The sentence counts the batch's rows and names the
/// service the presentation or the first query's filter names (a burst's counts the last 15 minutes
/// against a week earlier instead); the presentation's headline replaces it when it fills. The small
/// line says what counts as a match (a burst's, the normal range), the presentation's detail and
/// since when. Under the chart: for rows that cluster, the newest line and, when the legend can't
/// show the values whole, their list by number; else the table of the newest lines. The card can't
/// be changed after it is posted. `measure` sizes the legend, as [`chart`] draws it.
pub fn view(
    ctx: &Context<'_>,
    base: &CardView,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
    parser: &dyn Parser,
) -> Option<CardView> {
    let rows = rows_of(ctx);
    let newest = newest_rows(ctx);
    let n = count(ctx)?;
    let first = match rows.first() {
        Some(row) => shared::parse_time(field(row, "timestamp"))?,
        None => None,
    };
    let since = first.unwrap_or(ctx.started_at);
    let query = first_query(ctx, parser)?;
    let stored;
    let presentation = match &base.presentation {
        Some(presentation) => Some(presentation),
        None => {
            stored = seams::stored_presentation(ctx.monitor)?;
            stored.as_ref()
        }
    };
    let subject = presentation
        .and_then(|presentation| presentation.subject.as_deref())
        .filter(|subject| !subject.is_empty());
    let service = match (subject, &query) {
        (Some(subject), _) => Some(mrkdwn::escape(subject)),
        (None, Some(query)) => shared::service_of(query, parser)?,
        (None, None) => None,
    };
    let from = service
        .as_ref()
        .map_or_else(String::new, |service| format!(" from {service}"));
    let burst = burst(evidence)?;
    let (mut sentence, mut small) = match burst {
        Some(burst) => {
            let one = py::trunc(burst.recent)? == 1.0;
            let sentence = format!(
                "{} {}{from} in the last {} min, {}",
                py::int_grouped(burst.recent)?,
                if one { "log line" } else { "log lines" },
                BURST_SECONDS / 60,
                times_normal(burst.ratio)?
            );
            let normal = format!(
                "normal for this time: up to {} every {} min",
                format::number(burst.upper)?,
                STEP_SECONDS / 60
            );
            (sentence, vec![Some(Part::new(normal, 1))])
        }
        None => {
            let sentence = format!(
                "{} new {}{from}",
                py::grouped(n),
                if n == 1 { "log line" } else { "log lines" }
            );
            let matched = match &query {
                Some(query) => Some(Part::new(match_text(query, service.is_some(), parser)?, 1)),
                None => None,
            };
            (sentence, vec![matched])
        }
    };
    let doc = shared::condition_of(ctx.monitor, parser)?;
    let on = match &doc {
        None => String::new(),
        Some(doc) => match detect_on(&doc.detect).filter(|on| !on.is_empty()) {
            Some(on) => on.to_string(),
            None => query
                .as_ref()
                .map_or_else(String::new, |query| query.name.clone()),
        },
    };
    let count_val = burst.map_or(n as f64, |burst| burst.recent);
    let operands = if on.is_empty() {
        Vec::new()
    } else {
        vec![(on.clone(), Json::Float(count_val))]
    };
    let facts = object(vec![
        ("current", Json::Float(count_val)),
        ("operands", Json::Object(operands.clone())),
    ]);
    let slots = doc.as_ref().map(|doc| Slots {
        doc,
        current: Some(count_val),
        on: &on,
        shown_unit: Some("{count}"),
        facts: Some(&facts),
        group: ctx.group,
        metric_display: &base.metric_display,
    });
    let mut custom = None;
    if let (Some(presentation), Some(slots)) = (presentation, slots.as_ref()) {
        let headline = presentation
            .headline
            .as_deref()
            .filter(|headline| !headline.is_empty());
        if let Some(headline) = headline {
            if let Some(filled) = wording::fill_presentation_text(headline, slots)? {
                sentence = match burst {
                    Some(burst) => format!("{filled}, {}", times_normal(burst.ratio)?),
                    None => filled,
                };
            }
        }
        let detail = presentation
            .detail
            .as_deref()
            .filter(|detail| !detail.is_empty());
        if let Some(detail) = detail {
            if let Some(filled) = wording::fill_presentation_text(detail, slots)? {
                small.insert(0, Some(Part::new(filled.clone(), 0)));
                custom = Some(filled);
            }
        }
    }
    small.push(Some(Part::shown_as(
        format!("since{}{}", format::NBSP, format::clock(since)),
        0,
        format!("since {}", format::clock_text(since)),
    )));
    let stacked = stacked_of(evidence)?;
    let keyed = evidence.get("key").is_some_and(Json::truthy);
    let mut after = Vec::new();
    if let Some(latest) = newest.first().filter(|_| keyed) {
        let at = shared::parse_time(field(latest, "timestamp"))?;
        let body = mrkdwn::truncate(
            &mrkdwn::escape(&collapsed(latest.get("body"))),
            LATEST_CHARS,
        );
        let stamp = at.map_or_else(String::new, |at| format!("{} ", format::clock(at)));
        after.push(context_block(&format!("Latest: {stamp}{body}")));
        let names: Vec<String> = stacked.iter().map(|(name, _)| name.clone()).collect();
        if !names.is_empty() && columns::legend_labels(&names, measure) != names {
            let tail = i64::try_from(LINE_CHARS - 4).ok()?;
            // Cannot overflow: a name's length and `i` count things in memory, and `tail` is 56.
            #[allow(clippy::arithmetic_side_effects)]
            let listed = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let line = if py::len(name) + 3 <= LINE_CHARS {
                        format!("{} {name}", i + 1)
                    } else {
                        format!("{} \u{2026}{}", i + 1, py::slice(name, Some(-tail), None))
                    };
                    code(&line)
                })
                .collect::<Vec<_>>()
                .join("\n");
            after.push(section_block(&format!("```{listed}```")));
        }
    } else if !newest.is_empty() {
        let lines = table(&newest, zone)?;
        let shown = lines
            .iter()
            .map(|line| code(line))
            .collect::<Vec<_>>()
            .join("\n");
        let mut text = format!("```{shown}```");
        // Saturating: a count near the smallest `i128` leaves a difference Python reads as negative,
        // and Python then adds no "more" line.
        let more = n.saturating_sub(i128::try_from(lines.len()).ok()?);
        if more > 0 {
            text.push_str(&format!("\n+{} more in Struct", py::grouped(more)));
        }
        after.push(section_block(&text));
    }
    let who = who_of(ctx, parser)?;
    let mut out = base.clone();
    out.wording.sentence = sentence;
    out.wording.custom_detail = custom;
    out.wording.uses_monitor_title = false;
    out.small_parts = Some(small);
    out.after_chart = after;
    out.mutable = false;
    out.chart_alt = format!(
        "{who} matches per {} min over the last 2 hours",
        STEP_SECONDS / 60
    );
    out.presentation_current = Some(count_val);
    out.presentation_operands = (!operands.is_empty()).then(|| vec![(on, count_val)]);
    Some(out)
}

/// `RowsCard.chart`: the last 2 hours' columns of matches: stacked by the attribute the rows
/// cluster on, with a legend (the largest 5 values and the others), when the evidence has a `key` and
/// more than one value; else one column per step. A burst's normal range is shaded. The title names
/// the first query's service, else the monitor. `Some(None)` without columns, as Python draws none,
/// and where [`columns::render_columns`] draws none.
pub fn chart(
    ctx: &Context<'_>,
    evidence: &Json,
    zone: Option<&str>,
    measure: &dyn Measure,
    parser: &dyn Parser,
) -> Option<Option<ChartSpec>> {
    let series = series_of(evidence)?;
    let start = shared::parse_time(field(evidence, "start"))?;
    let end = shared::parse_time(field(evidence, "end"))?;
    let (Some(start), Some(end)) = (start, end) else {
        return Some(None);
    };
    let Some((_, widest)) = series.first() else {
        return Some(None);
    };
    let stacked = stacked_of(evidence)?;
    let drawn = if stacked.is_empty() {
        vec![("all".to_string(), column_sums(&series, widest.len())?)]
    } else {
        stacked.clone()
    };
    let burst = burst(evidence)?;
    let title = format!(
        "{} matches per {} min",
        who_of(ctx, parser)?,
        STEP_SECONDS / 60
    );
    let names: Vec<String> = stacked.iter().map(|(name, _)| name.clone()).collect();
    let legend_names = (!stacked.is_empty()).then(|| columns::legend_labels(&names, measure));
    let chart = Columns {
        title: &title,
        start,
        end,
        series: &drawn,
        quiet_from: None,
        quiet_until: None,
        quiet_label: None,
        quiet_tone: "red",
        normal: burst.map(|burst| (burst.lower, burst.upper)),
        normal_label: "normal",
        legend: !stacked.is_empty(),
        legend_names: legend_names.as_deref(),
        time_zone: zone,
    };
    Some(columns::render_columns(&chart, measure))
}

/// `RowsCard.reminder`: a batch is sent once, whatever the repeat interval. Always `None`: the
/// shared reply.
pub fn reminder() -> Option<String> {
    None
}

/// `RowsCard.mute_ended`: a batch's card has no mute menu. Always `None`: the shared reply.
pub fn mute_ended() -> Option<String> {
    None
}

/// `RowsCard.worse`: a batch can't get worse. Always false.
pub fn worse() -> bool {
    false
}

// ----------------------------------------------------------------------------- the batch

/// `payload.each_new_row_batch(ctx)`: the firing's batch, when the details and it are objects.
fn batch<'a>(ctx: &Context<'a>) -> Option<&'a Json> {
    ctx.evaluation_details.as_object()?;
    ctx.evaluation_details
        .get("each_new_row")
        .filter(|batch| batch.as_object().is_some())
}

/// `_rows`: the batch's first rows that are objects.
fn rows_of<'a>(ctx: &Context<'a>) -> Vec<&'a Json> {
    match batch(ctx).and_then(|batch| batch.get("rows")) {
        Some(Json::Array(rows)) => objects(rows),
        _ => Vec::new(),
    }
}

fn objects(items: &[Json]) -> Vec<&Json> {
    items
        .iter()
        .filter(|item| item.as_object().is_some())
        .collect()
}

/// `_count`: the batch's `row_count` as Python's `int` reads a number, else how many first rows it
/// holds. `None` for NaN and the infinities (Python raises) and for a float of 2^127 or more, which
/// an `i128` doesn't hold.
fn count(ctx: &Context<'_>) -> Option<i128> {
    match batch(ctx)
        .and_then(|batch| batch.get("row_count"))
        .and_then(Number::of)
    {
        Some(n) => n.int(),
        None => i128::try_from(rows_of(ctx).len()).ok(),
    }
}

/// `monitor_batch_summary.row_values(row)`: a row's attribute values by the key a condition groups
/// them by: `service.name` and `severity_text`, then `attributes.<key>` for each attribute, then
/// each other field a row stored before attributes were nested (named `attributes.<key>`, or as it
/// is when it holds a dot), unless named already. A value is text, a number or true or false, as
/// Python's `str` writes it, and not empty.
fn row_values(row: &[(String, Json)]) -> Vec<(String, String)> {
    let get = |key: &str| row.iter().find(|(name, _)| name == key).map(|(_, v)| v);
    let mut out: Vec<(String, String)> = Vec::new();
    for key in STANDARD {
        if let Some(text) = get(key).and_then(scalar_text) {
            set(&mut out, key, text);
        }
    }
    if let Some(Json::Object(attributes)) = get("attributes") {
        for (key, value) in attributes {
            if let Some(text) = scalar_text(value) {
                set(&mut out, &format!("attributes.{key}"), text);
            }
        }
    }
    for (key, value) in row {
        if NOT_ATTRIBUTES.contains(&key.as_str()) || STANDARD.contains(&key.as_str()) {
            continue;
        }
        let Some(text) = scalar_text(value) else {
            continue;
        };
        let name = if key.contains('.') {
            key.clone()
        } else {
            format!("attributes.{key}")
        };
        if !out.iter().any(|(kept, _)| *kept == name) {
            out.push((name, text));
        }
    }
    out
}

/// `str(value)` of text, a number, true or false, when not empty.
fn scalar_text(value: &Json) -> Option<String> {
    match value {
        Json::Str(_) | Json::Int(_) | Json::Float(_) | Json::Bool(_) => {
            Some(py::str_of(value)).filter(|text| !text.is_empty())
        }
        _ => None,
    }
}

/// `out[key] = value`, as a Python dict sets it: in place when the key is there, else last.
fn set(out: &mut Vec<(String, String)>, key: &str, value: String) {
    match out.iter_mut().find(|(name, _)| name == key) {
        Some(slot) => slot.1 = value,
        None => out.push((key.to_string(), value)),
    }
}

/// `monitor_batch_summary.value_counts(rows)`: per attribute, how many of `rows` carry each value
/// (an object of value to count), in the order first seen. An attribute with more than 5 values is
/// left out, and at most 40 are counted at a time.
fn value_counts(rows: &[&Json]) -> Vec<(String, Json)> {
    let mut counts: Vec<(String, Vec<(String, i128)>)> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    for row in rows {
        let Some(row) = row.as_object() else {
            continue;
        };
        for (key, value) in row_values(row) {
            if dropped.contains(&key) {
                continue;
            }
            if !counts.iter().any(|(name, _)| *name == key) {
                if counts.len() >= MAX_KEYS {
                    continue;
                }
                counts.push((key.clone(), Vec::new()));
            }
            let mut over = false;
            if let Some((_, tally)) = counts.iter_mut().find(|(name, _)| *name == key) {
                match tally.iter_mut().find(|(kept, _)| *kept == value) {
                    // Cannot overflow: a count is at most the number of rows, far below i128::MAX.
                    #[allow(clippy::arithmetic_side_effects)]
                    Some(slot) => slot.1 += 1,
                    None => tally.push((value, 1)),
                }
                over = tally.len() > MAX_VALUES;
            }
            if over {
                counts.retain(|(name, _)| *name != key);
                dropped.push(key);
            }
        }
    }
    counts
        .into_iter()
        .map(|(key, tally)| {
            let tally = tally
                .into_iter()
                .map(|(value, n)| (value, Json::Int(n)))
                .collect();
            (key, Json::Object(tally))
        })
        .collect()
}

/// `evidence.scalar(result)`: a `scalar` result's ungrouped value: the first row that is an object
/// without a group (none, or one Python reads as false), its `values.N` as a float (0 when that is
/// not a number), 0 when no row is. `Some(None)` for no result and for one without a list of rows;
/// `None` for a result, or a row's `values`, that is neither an object nor empty.
fn scalar(result: Option<&Json>) -> Option<Option<f64>> {
    let Some(result) = result.filter(|result| result.truthy()) else {
        return Some(None);
    };
    result.as_object()?;
    let Some(Json::Array(rows)) = result.get("rows") else {
        return Some(None);
    };
    for row in rows {
        if row.as_object().is_none() || row.get("group").is_some_and(Json::truthy) {
            continue;
        }
        let value = match row.get("values").filter(|values| values.truthy()) {
            None => None,
            Some(values) => {
                values.as_object()?;
                values.get("N")
            }
        };
        return Some(Some(value.and_then(Number::of).map_or(0.0, Number::float)));
    }
    Some(Some(0.0))
}

// ------------------------------------------------------------------------ what it says

/// `_query`: the condition's first query.
fn first_query(ctx: &Context<'_>, parser: &dyn Parser) -> Option<Option<Query>> {
    Some(shared::condition_of(ctx.monitor, parser)?.and_then(|doc| doc.queries.into_iter().next()))
}

/// `_who`: the service the first query's filter names, escaped; else the monitor's name, escaped.
fn who_of(ctx: &Context<'_>, parser: &dyn Parser) -> Option<String> {
    let service = match first_query(ctx, parser)? {
        Some(query) => shared::service_of(&query, parser)?,
        None => None,
    };
    Some(service.unwrap_or_else(|| mrkdwn::escape(ctx.name)))
}

/// `_match_text`: what counts as a match: `lines from payments-api containing 'card declined'`
/// (escaped), without the service when the sentence names one. The first `body CONTAINS 'text'`
/// condition is quoted (at most 30 characters) and the others counted; else the conditions'
/// summary ([`wording::summary`]), written `None` where it gives none, as Python writes it.
fn match_text(query: &Query, service_named: bool, parser: &dyn Parser) -> Option<String> {
    let conditions = wording::conditions(query.filter.as_deref(), parser)?;
    let (service, rest) = wording::subject(&conditions);
    let mut text = "lines".to_string();
    if let Some(service) = service.filter(|service| !service.is_empty() && !service_named) {
        text.push_str(&format!(" from {}", mrkdwn::escape(&service)));
    }
    let contains = rest.iter().find_map(|condition| match condition {
        FilterNode::Cmp {
            key,
            op,
            value: Value::Str(value),
            negated: false,
        } if key == "body" && op == "CONTAINS" => Some(value),
        _ => None,
    });
    if let Some(value) = contains {
        let others = rest.len().saturating_sub(1);
        let value = if py::len(value) <= 30 {
            value.clone()
        } else {
            format!("{}\u{2026}", py::slice(value, None, Some(29)))
        };
        text.push_str(&format!(" containing '{}'", mrkdwn::escape(&value)));
        if others > 0 {
            let plural = if others > 1 { "s" } else { "" };
            text.push_str(&format!(" +{others} more condition{plural}"));
        }
    } else if !rest.is_empty() {
        let summary = wording::summary(&rest, "");
        text.push_str(&format!(
            " matching {}",
            summary.as_deref().unwrap_or("None")
        ));
    }
    Some(text)
}

/// `_clock_in`: `3:44:07 PM` on the clock of `zone`, UTC's for none and for a name that isn't a
/// zone. `None` outside Python's years 1 to 9999 there.
fn clock_in(at: DateTime<Utc>, zone: Option<&str>) -> Option<String> {
    let wall = match zone.filter(|zone| !zone.is_empty()).and_then(Zone::named) {
        Some(zone) => zone.local(at)?.wall,
        None => chart_layout::in_range(at)?.naive_utc(),
    };
    py::strftime(wall, "%-I:%M:%S %p")
}

/// `_code`: one line of a code block: backticks (which would end it) written `'`, Slack's three
/// characters escaped.
fn code(text: &str) -> String {
    mrkdwn::escape(&text.replace('`', "'"))
}

/// A section block holding one mrkdwn text.
fn section_block(text: &str) -> Json {
    object(vec![
        ("type", Json::Str("section".to_string())),
        (
            "text",
            object(vec![
                ("type", Json::Str("mrkdwn".to_string())),
                ("text", Json::Str(text.to_string())),
            ]),
        ),
    ])
}

/// `_series`: the evidence's columns by value (`split`'s lists), the largest total first, then by
/// name; past 6, the largest 5 and `others`, their sum. `None` for evidence that isn't an object, a
/// column Python's `float` refuses, and others shorter than the largest (Python raises).
fn series_of(evidence: &Json) -> Option<Vec<(String, Vec<f64>)>> {
    evidence.as_object()?;
    let Some(Json::Object(split)) = evidence.get("split") else {
        return Some(Vec::new());
    };
    let mut keyed = Vec::new();
    for (name, values) in split {
        let Json::Array(values) = values else {
            continue;
        };
        let values = values
            .iter()
            .map(float_or_zero)
            .collect::<Option<Vec<f64>>>()?;
        keyed.push((-py::sum(&values), name.clone(), values));
    }
    let sorted =
        chart_layout::sorted_by(keyed, |a, b| if a.0 == b.0 { a.1 < b.1 } else { a.0 < b.0 });
    let groups: Vec<(String, Vec<f64>)> = sorted
        .into_iter()
        .map(|(_, name, values)| (name, values))
        .collect();
    if groups.len() <= 6 {
        return Some(groups);
    }
    let width = groups.first()?.1.len();
    let others = column_sums(groups.get(5..)?, width)?;
    let mut out: Vec<(String, Vec<f64>)> = groups.into_iter().take(5).collect();
    out.push(("others".to_string(), others));
    Some(out)
}

/// `_stacked`: [`series_of`] when the evidence has a `key` and more than one series, else none.
fn stacked_of(evidence: &Json) -> Option<Vec<(String, Vec<f64>)>> {
    let series = series_of(evidence)?;
    let keyed = evidence.get("key").is_some_and(Json::truthy);
    Some(if keyed && series.len() > 1 {
        series
    } else {
        Vec::new()
    })
}

/// `a / b` for two whole numbers, as Python divides them: exactly rounded. `None` past 2^53, where
/// a float division no longer rounds once, and for `b` 0.
fn exact_ratio(a: i128, b: i128) -> Option<f64> {
    const EXACT: u128 = 1 << 53;
    if a.unsigned_abs() > EXACT || b.unsigned_abs() > EXACT || b == 0 {
        return None;
    }
    Some(a as f64 / b as f64)
}

// ------------------------------------------------------------------- Python's values

impl Number {
    /// `int(value)`: a float cut toward zero; `None` for NaN and the infinities, which Python
    /// refuses, and outside what an `i128` holds (from -2^127 to below 2^127), which no count
    /// reaches.
    fn int(self) -> Option<i128> {
        const TWO_TO_127: f64 = 1.7014118346046923e38;
        match self {
            Number::Int(n) => Some(n),
            Number::Float(x) => {
                let whole = py::trunc(x)?;
                // -2^127 is the smallest `i128` itself; 2^127 is one past the largest.
                (-TWO_TO_127..TWO_TO_127)
                    .contains(&whole)
                    .then_some(whole as i128)
            }
        }
    }

    /// `value < x`, as Python compares an int or a float with a float: exactly.
    fn lt(self, x: f64) -> bool {
        match self {
            Number::Int(n) => int_lt(n, x),
            Number::Float(value) => value < x,
        }
    }
}

/// `n < x` for an int and a float, exactly, as Python compares them.
fn int_lt(n: i128, x: f64) -> bool {
    const TWO_TO_127: f64 = 1.7014118346046923e38;
    if x.is_nan() {
        return false;
    }
    if x >= TWO_TO_127 {
        return true;
    }
    if x < -TWO_TO_127 {
        return false;
    }
    // For a whole `n`, `n < x` exactly when `n < ceil(x)`, which is whole and fits.
    n < x.ceil() as i128
}
