//! A query plan records how each query ran and which parts of its range predate retention.
//!
//! The plan has one entry per query and way it was read, in the order the run read them: a query
//! read twice with different sources (an `IN query('Q')` target, read for its values and again for
//! its own rows or series) has an entry for each; reads with the same source and reason share one,
//! their segments merged. A query that wasn't read has none. Each entry's `estimatedRows` is the sum
//! of its reads' estimates, `null` when one of them has none.
//!
//! Raw rows are deleted once they are 30 days old ([`RAW_RETENTION_DAYS`]), so a raw read of older
//! time finds nothing. Counts and durations the planner routes to the hourly summaries (R3, kept a
//! year) reach further back, but only to the first hour those summaries hold. An entry whose range
//! reaches older than raw retention carries `history`: the `missing` parts with their source and
//! why, `unchecked` parts (a summary read whose first hour couldn't be read in time), `completeFrom`
//! and a `note`; the report adds `historyNotes`, one line per such entry. The first hour each summary
//! holds is read by [`first_held`]. Time is the answer's real time, not a cursor page's evaluation
//! time: retention deletes rows by the clock.
//!
//! Where a note names the place whose summaries hold nothing, it names it in the reader's words
//! ([`struct_ql::scope::Words::place`]): "for this installation" for one installation's tables.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use struct_ql::compile::backend::Segment;
use struct_ql::compile::runner::PlannedRead;
use struct_ql::compile::spans::{Span, DT64};
use struct_ql::compile::sql::Params;
use struct_ql::contract::Signal;
use struct_ql::evaluate::monitor_history_settings;
use struct_ql::limits::ReadBudget;
use struct_ql::rollups::{RollupSpec, RAW};
use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, ReadRequest, RowValue, Timestamp};

use super::estimate::{plan_report, Deadline};
use super::TelemetryReader;
use crate::time::Clock;

/// How long raw rows are kept (`limits.RAW_RETENTION_DAYS`).
pub const RAW_RETENTION_DAYS: i64 = 30;
/// `history.RAW_GONE`.
const RAW_GONE: &str = "raw rows are deleted after 30 days";
const DAY_US: i64 = 86_400_000_000;

/// `history.raw_kept_from`: the oldest time whose raw rows are still held in full at `now`, up to
/// the whole second, as notes show it.
pub fn raw_kept_from(now: Timestamp) -> Option<Timestamp> {
    let kept = Timestamp::from_unix_micros(now.unix_micros() - RAW_RETENTION_DAYS * DAY_US)?;
    let micros = kept.unix_micros().rem_euclid(1_000_000);
    kept.plus_micros((1_000_000 - micros) % 1_000_000)
}

/// A summary read's part older than raw retention: `[start, end)` of `source` for `signal`
/// (`history.Reach`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reach {
    pub source: String,
    pub signal: Signal,
    pub start: Timestamp,
    pub end: Timestamp,
}

/// Each segment that starts before raw retention, with where its older part ends.
fn older_parts(segments: &[Segment], now: Timestamp) -> Vec<(&Segment, Timestamp)> {
    let Some(kept) = raw_kept_from(now) else {
        return Vec::new();
    };
    segments
        .iter()
        .filter(|s| s.span.start < kept)
        .map(|s| (s, s.span.end.min(kept)))
        .collect()
}

/// `history.rollup_reaches`: the parts of `segments` a summary read from before raw retention;
/// none for a read that isn't one of a query's (a trace result's).
pub fn rollup_reaches(segments: &[Segment], signal: Option<Signal>, now: Timestamp) -> Vec<Reach> {
    let Some(signal) = signal else {
        return Vec::new();
    };
    older_parts(segments, now)
        .into_iter()
        .filter(|(s, _)| s.source != RAW)
        .map(|(s, end)| Reach {
            source: s.source.clone(),
            signal,
            start: s.span.start,
            end,
        })
        .collect()
}

/// `history.first_held`: from when each summary holds the installation's time within each reach:
/// the reach's start when it holds an hour before it (its history began earlier), else its first
/// hour in the reach, or `None` when it holds none there or before. One read of the summary's view
/// per reach, under the query documents' read-only limits, all within `budget_seconds`; a reach
/// whose read fails, or that the budget leaves no time for, is left out: it couldn't be checked.
pub async fn first_held(
    clock: Arc<dyn Clock>,
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    catalog: &[RollupSpec],
    reaches: &[Reach],
    budget_seconds: f64,
) -> BTreeMap<Reach, Option<Timestamp>> {
    first_held_under(clock, reader, scope, catalog, reaches, budget_seconds, None).await
}

/// [`first_held`], each read carrying `budget`'s limits when a dashboard viewer's read gives one
/// (`history.first_held(budget=...)`), its rows included, since this read keeps none
/// of the query's filter; a read the budget stops is left out too.
pub(super) async fn first_held_under(
    clock: Arc<dyn Clock>,
    reader: &dyn TelemetryReader,
    scope: &ReadScope,
    catalog: &[RollupSpec],
    reaches: &[Reach],
    budget_seconds: f64,
    budget: Option<&ReadBudget>,
) -> BTreeMap<Reach, Option<Timestamp>> {
    // A part the answer goes without, left unchecked: each read tried once at the login's query cap.
    super::room::advisory(async move {
        let deadline = Deadline::new(clock, budget_seconds);
        let mut out = BTreeMap::new();
        let mut seen: Vec<&Reach> = Vec::new();
        for reach in reaches {
            if seen.contains(&reach) {
                continue;
            }
            seen.push(reach);
            // The last of a name and signal, as the hosted catalog's dict keeps it.
            let Some(spec) = catalog
                .iter()
                .rev()
                .find(|s| s.name == reach.source && s.signal == reach.signal)
            else {
                continue;
            };
            if spec.view.is_empty() || spec.time_column.is_empty() {
                continue;
            }
            let params = Params::new();
            let start = params.add(ParamValue::Str(reach.start.ts()), DT64);
            let end = params.add(ParamValue::Str(reach.end.ts()), DT64);
            let (view, column) = (scope.table(&spec.view), &spec.time_column);
            let request = ReadRequest {
                sql: format!(
                "SELECT minOrNull({column}) AS first, (SELECT count() FROM (SELECT 1 FROM {view} \
                 WHERE {column} < {start} LIMIT 1)) AS earlier FROM {view} WHERE {column} >= \
                 {start} AND {column} < {end}"
            ),
                parameters: params.into_values(),
                settings: monitor_history_settings()
                    .into_iter()
                    .chain(scope.settings())
                    .collect(),
            };
            let request = match budget {
                Some(budget) => ReadRequest {
                    settings: budget.query_settings(&request.settings, None),
                    ..request
                },
                None => request,
            };
            let rows = match deadline.read(reader, request).await {
                Ok(rows) => rows,
                Err(failure) => {
                    tracing::warn!(
                        "first held {} hour unavailable: {}",
                        reach.source,
                        failure.error.type_name
                    );
                    continue;
                }
            };
            let row = rows.first();
            let earlier = row
                .and_then(|r| r.get("earlier"))
                .is_some_and(RowValue::truthy);
            let first = match row.and_then(|r| r.get("first")) {
                Some(RowValue::DateTime(at)) => Some(*at),
                Some(RowValue::Str(text)) => Timestamp::parse_iso(text),
                _ => None,
            };
            out.insert(
                reach.clone(),
                if earlier { Some(reach.start) } else { first },
            );
        }
        out
    })
    .await
}

/// One part of a read's range the telemetry no longer holds in full (`history._Part`); `why`
/// `None`: it couldn't be checked.
struct Part {
    source: String,
    start: Timestamp,
    end: Timestamp,
    why: Option<String>,
}

impl Part {
    fn json(&self) -> Value {
        let mut out = Map::new();
        out.insert("source".into(), json!(self.source));
        out.insert("start".into(), json!(self.start.iso()));
        out.insert("end".into(), json!(self.end.iso()));
        if let Some(why) = &self.why {
            out.insert("why".into(), json!(why));
        }
        Value::Object(out)
    }
}

/// `history.history`: one plan entry's `history`, or `None` when every part of what it read is held.
/// `place` is where the data is, in the reader's words ([`struct_ql::scope::Words::place`]).
pub fn history(
    segments: &[Segment],
    signal: Option<Signal>,
    now: Timestamp,
    held: &BTreeMap<Reach, Option<Timestamp>>,
    place: &str,
) -> Option<Value> {
    let mut missing: Vec<Part> = Vec::new();
    let mut unchecked: Vec<Part> = Vec::new();
    for (segment, end) in older_parts(segments, now) {
        let start = segment.span.start;
        if segment.source == RAW {
            missing.push(Part {
                source: RAW.into(),
                start,
                end,
                why: Some(RAW_GONE.into()),
            });
            continue;
        }
        let found = signal.and_then(|signal| {
            held.get(&Reach {
                source: segment.source.clone(),
                signal,
                start,
                end,
            })
        });
        match found {
            None => unchecked.push(Part {
                source: segment.source.clone(),
                start,
                end,
                why: None,
            }),
            Some(None) => missing.push(Part {
                source: segment.source.clone(),
                start,
                end,
                why: Some(format!(
                    "{} holds no summaries for this {place} then",
                    segment.source
                )),
            }),
            Some(Some(first)) if *first > start => missing.push(Part {
                source: segment.source.clone(),
                start,
                end: *first,
                why: Some(format!(
                    "{}'s summaries for this {place} start at {}",
                    segment.source,
                    first.iso()
                )),
            }),
            Some(Some(_)) => {}
        }
    }
    if missing.is_empty() && unchecked.is_empty() {
        return None;
    }
    let complete_from = missing.iter().chain(&unchecked).map(|p| p.end).max()?;
    let mut out = Map::new();
    out.insert("completeFrom".into(), json!(complete_from.iso()));
    if !missing.is_empty() {
        out.insert(
            "missing".into(),
            Value::Array(missing.iter().map(Part::json).collect()),
        );
    }
    if !unchecked.is_empty() {
        out.insert(
            "unchecked".into(),
            Value::Array(unchecked.iter().map(Part::json).collect()),
        );
    }
    out.insert(
        "note".into(),
        json!(note(&missing, &unchecked, complete_from)),
    );
    Some(Value::Object(out))
}

/// `history._note`: `part or all of A to B is missing (why); …; complete from C`, adjacent parts
/// read as one.
fn note(missing: &[Part], unchecked: &[Part], complete_from: Timestamp) -> String {
    let mut runs: Vec<(Timestamp, Timestamp, Vec<String>)> = Vec::new();
    for part in missing {
        let why = part.why.clone().unwrap_or_default();
        match runs.last_mut() {
            Some(last) if last.1 == part.start => {
                last.1 = part.end;
                if !last.2.contains(&why) {
                    last.2.push(why);
                }
            }
            _ => runs.push((part.start, part.end, vec![why])),
        }
    }
    let mut said: Vec<String> = runs
        .iter()
        .map(|(start, end, whys)| {
            format!(
                "part or all of {} to {} is missing ({})",
                start.iso(),
                end.iso(),
                whys.join("; ")
            )
        })
        .collect();
    said.extend(unchecked.iter().map(|part| {
        format!(
            "Struct couldn't check whether {} holds {} to {}",
            part.source,
            part.start.iso(),
            part.end.iso()
        )
    }));
    format!("{}; complete from {}", said.join("; "), complete_from.iso())
}

/// `_merged`: `parts` in time order without repeats, adjacent parts of one source joined.
fn merged(parts: &[Segment]) -> Vec<Segment> {
    let mut unique: Vec<Segment> = Vec::new();
    for part in parts {
        if !unique.contains(part) {
            unique.push(part.clone());
        }
    }
    unique.sort_by(|a, b| {
        (
            a.span.start,
            !a.span.lo_inc,
            a.span.end,
            a.span.hi_inc,
            &a.source,
        )
            .cmp(&(
                b.span.start,
                !b.span.lo_inc,
                b.span.end,
                b.span.hi_inc,
                &b.source,
            ))
    });
    let mut out: Vec<Segment> = Vec::new();
    for part in unique {
        match out.last_mut() {
            Some(last)
                if last.source == part.source
                    && last.span.end == part.span.start
                    && (last.span.hi_inc || part.span.lo_inc) =>
            {
                last.span = Span {
                    start: last.span.start,
                    end: part.span.end,
                    lo_inc: last.span.lo_inc,
                    hi_inc: part.span.hi_inc,
                };
            }
            _ => out.push(part),
        }
    }
    out
}

/// One plan entry: the plan of its first read, its merged segments, and the reads it covers
/// (indexes into the planned reads).
pub struct Way {
    pub plan: struct_ql::interfaces::QueryPlan,
    pub parts: Vec<Segment>,
    pub reads: Vec<usize>,
}

/// What groups reads into one plan entry: the query, its source and the reason.
type WayKey = (String, String, Option<String>);

/// `_ways`: each plan entry, in the order its first read was planned; a read without segments read
/// its whole span from its plan's source.
pub fn ways(planned: &[PlannedRead]) -> Vec<Way> {
    let mut keyed: Vec<(WayKey, Way)> = Vec::new();
    for (i, read) in planned.iter().enumerate() {
        let key = (
            read.query.clone(),
            read.plan.source.clone(),
            read.plan.reason.clone(),
        );
        let at = match keyed.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                keyed.push((
                    key,
                    Way {
                        plan: read.plan.clone(),
                        parts: Vec::new(),
                        reads: Vec::new(),
                    },
                ));
                keyed.len() - 1
            }
        };
        let way = &mut keyed[at].1;
        if read.segments.is_empty() {
            way.parts.push(Segment {
                source: read.plan.source.clone(),
                span: read.span,
            });
        } else {
            way.parts.extend(read.segments.iter().cloned());
        }
        way.reads.push(i);
    }
    keyed
        .into_iter()
        .map(|(_, mut way)| {
            way.parts = merged(&way.parts);
            way
        })
        .collect()
}

/// Every plan entry's summary reads older than raw retention, for [`first_held`].
pub fn reaches(
    planned: &[PlannedRead],
    signals: &[(String, Signal)],
    now: Timestamp,
) -> Vec<Reach> {
    ways(planned)
        .iter()
        .flat_map(|way| rollup_reaches(&way.parts, signal_of(signals, &way.plan.query), now))
        .collect()
}

fn signal_of(signals: &[(String, Signal)], query: &str) -> Option<Signal> {
    signals
        .iter()
        .find(|(name, _)| name == query)
        .map(|(_, signal)| *signal)
}

/// `_query_plan`: the plan report for the reads a query document attempted. `estimates` (by read,
/// in `planned`'s order) set each entry's estimated rows: the sum over its reads, `None` when one
/// of them has none. Each entry whose range reaches past what is held has `history`, and the report
/// `historyNotes`, naming the data's `place` as [`history`] does.
pub fn query_plan(
    planned: &[PlannedRead],
    estimates: &[Option<i64>],
    signals: &[(String, Signal)],
    now: Timestamp,
    held: &BTreeMap<Reach, Option<Timestamp>>,
    place: &str,
) -> Value {
    let mut entries = Vec::new();
    for way in ways(planned) {
        let rows: Vec<Option<i64>> = way
            .reads
            .iter()
            .map(|i| estimates.get(*i).copied().flatten())
            .collect();
        let mut plan = way.plan.clone();
        if !rows.contains(&None) {
            plan.estimated_rows = Some(rows.iter().flatten().sum());
        }
        entries.push((plan, way.parts));
    }
    let plans: Vec<struct_ql::interfaces::QueryPlan> =
        entries.iter().map(|(plan, _)| plan.clone()).collect();
    let mut items: Vec<Value> = entries
        .iter()
        .map(|(plan, parts)| {
            plan_report(
                std::slice::from_ref(plan),
                &[(plan.query.clone(), parts.clone())],
            )["queries"][0]
                .clone()
        })
        .collect();
    let mut report = plan_report(&plans, &[]);
    let mut notes = Vec::new();
    for (item, (plan, parts)) in items.iter_mut().zip(&entries) {
        if let Some(held) = history(parts, signal_of(signals, &plan.query), now, held, place) {
            notes.push(format!(
                "{}: {}",
                plan.query,
                held["note"].as_str().unwrap_or_default()
            ));
            if let Value::Object(item) = item {
                item.insert("history".into(), held);
            }
        }
    }
    report["queries"] = Value::Array(items);
    if !notes.is_empty() {
        report["historyNotes"] = json!(notes);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_ql::interfaces::QueryPlan;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse_iso(text).unwrap()
    }

    fn span(start: &str, end: &str, lo_inc: bool, hi_inc: bool) -> Span {
        Span {
            start: at(start),
            end: at(end),
            lo_inc,
            hi_inc,
        }
    }

    fn segment(source: &str, start: &str, end: &str) -> Segment {
        Segment {
            source: source.into(),
            span: span(start, end, true, false),
        }
    }

    fn read(
        query: &str,
        source: &str,
        reason: Option<&str>,
        segments: Vec<Segment>,
    ) -> PlannedRead {
        PlannedRead {
            query: query.into(),
            plan: QueryPlan {
                query: query.into(),
                source: source.into(),
                estimated_rows: None,
                reason: reason.map(str::to_owned),
            },
            span: span("2026-12-03T11:00:00Z", "2026-12-03T13:00:00Z", false, true),
            segments,
            reads: vec![0],
            set_reads: vec![Vec::new()],
        }
    }

    #[test]
    fn reads_of_one_source_share_an_entry_and_their_segments_merge() {
        let planned = vec![
            read(
                "A",
                "R1",
                None,
                vec![segment(
                    "R1",
                    "2026-12-03T11:00:00Z",
                    "2026-12-03T12:00:00Z",
                )],
            ),
            read("B", "raw", Some("a percentile"), vec![]),
            read(
                "A",
                "R1",
                None,
                vec![segment(
                    "R1",
                    "2026-12-03T12:00:00Z",
                    "2026-12-03T13:00:00Z",
                )],
            ),
        ];
        let plan = query_plan(
            &planned,
            &[Some(10), None, Some(5)],
            &[],
            at("2026-12-03T14:00:00Z"),
            &BTreeMap::new(),
            "installation",
        );
        assert_eq!(plan["queries"][0]["estimatedRows"], 15);
        assert_eq!(
            plan["queries"][0]["segments"],
            json!([{"source": "R1", "start": "2026-12-03T11:00:00Z", "end": "2026-12-03T13:00:00Z",
                    "startInclusive": true, "endInclusive": false}])
        );
        assert_eq!(plan["queries"][1]["estimatedRows"], Value::Null);
        assert_eq!(plan["queries"][1]["segments"][0]["startInclusive"], false);
        assert_eq!(plan["estimatedRows"], Value::Null);
        assert_eq!(
            plan["summary"],
            "A: R1, about 15 rows\nB: raw rows (a percentile)"
        );
        assert!(plan.get("historyNotes").is_none());
    }

    #[test]
    fn a_range_older_than_raw_retention_says_what_is_missing() {
        let now = at("2026-12-03T14:00:00.250000Z");
        assert_eq!(raw_kept_from(now), Some(at("2026-11-03T14:00:01Z")));
        let planned = vec![
            read("A", "raw", Some("a percentile"), vec![]),
            read(
                "B",
                "R3",
                None,
                vec![segment(
                    "R3",
                    "2026-10-01T00:00:00Z",
                    "2026-12-03T13:00:00Z",
                )],
            ),
        ];
        let mut planned = planned;
        planned[0].span = span("2026-10-01T00:00:00Z", "2026-12-03T13:00:00Z", true, false);
        let signals = vec![
            ("A".to_owned(), Signal::Traces),
            ("B".to_owned(), Signal::Traces),
        ];
        let reaches = reaches(&planned, &signals, now);
        assert_eq!(
            reaches,
            vec![Reach {
                source: "R3".into(),
                signal: Signal::Traces,
                start: at("2026-10-01T00:00:00Z"),
                end: at("2026-11-03T14:00:01Z"),
            }]
        );
        let held = BTreeMap::from([(reaches[0].clone(), Some(at("2026-10-20T05:00:00Z")))]);
        let plan = query_plan(&planned, &[], &signals, now, &held, "installation");
        assert_eq!(
            plan["queries"][0]["history"],
            json!({
                "completeFrom": "2026-11-03T14:00:01Z",
                "missing": [{"source": "raw", "start": "2026-10-01T00:00:00Z", "end": "2026-11-03T14:00:01Z",
                             "why": "raw rows are deleted after 30 days"}],
                "note": "part or all of 2026-10-01T00:00:00Z to 2026-11-03T14:00:01Z is missing (raw rows are deleted after 30 days); complete from 2026-11-03T14:00:01Z"
            })
        );
        assert_eq!(
            plan["queries"][1]["history"]["note"],
            "part or all of 2026-10-01T00:00:00Z to 2026-10-20T05:00:00Z is missing (R3's summaries for this installation start at 2026-10-20T05:00:00Z); complete from 2026-10-20T05:00:00Z"
        );
        assert_eq!(plan["historyNotes"].as_array().unwrap().len(), 2);
        // Without an answer for the summary's part, it is unchecked.
        let unchecked = query_plan(
            &planned,
            &[],
            &signals,
            now,
            &BTreeMap::new(),
            "installation",
        );
        assert_eq!(
            unchecked["queries"][1]["history"]["note"],
            "Struct couldn't check whether R3 holds 2026-10-01T00:00:00Z to 2026-11-03T14:00:01Z; complete from 2026-11-03T14:00:01Z"
        );
    }
}
