//! The members of a named set that a filter reads with `IN catalog('<name>')`, as the evaluator
//! reads them, so that a monitor's save check, preview and chart read the members its scheduled
//! checks read.
//!
//! The language knows which names are named sets (`struct_ql::compile::runner::NAMED_SETS`); their
//! members are the installation's. A server is given each set as a timeline, its members on every
//! date of a range ([`Telemetry::with_named_sets`](super::Telemetry::with_named_sets)), and reads
//! the members on its own clock's UTC date, as the evaluator's host reads them on its clock
//! (`struct_monitor_evaluator::join::ProcessHost`). Struct holds no set's members: a server given
//! none, and a date outside the range of the one given, leave a filter that reads the set unrun, as
//! the evaluator doesn't check such a condition rather than guess: a query, a chart, and a save's
//! policy limits and real check answer `501 not_built_yet`. Before those, a save, an update or a
//! preview whose check would meet the set before its first read is refused as one Struct can't
//! check (`400 invalid_condition`, `routes::monitors_checks::unrunnable`, which asks the evaluator's
//! own host, holding [`evaluator_timeline`]).
//!
//! The language's refusal of a name it doesn't know as a named set lists the sets it knows, and a
//! filter's parse error gives one as its example; this server names the sets it holds instead
//! ([`presented_text`]).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use struct_monitors::named_sets::utc_date;
pub use struct_monitors::named_sets::NamedSetTimeline;
use struct_ql::compile::runner::NAMED_SETS;
use struct_ql::contract::Query;
use struct_ql::parse::FilterNode;
use struct_ql::parser::Parser;
use struct_ql::pyfmt::str_repr;
use struct_ql::{ConditionError, Timestamp};

/// The timeline the evaluator's host answers a named set from (`join::ProcessHost`, which holds
/// one): the first of `timelines`; none when the server holds none.
pub fn evaluator_timeline(timelines: &[Arc<NamedSetTimeline>]) -> Option<Arc<NamedSetTimeline>> {
    timelines.first().cloned()
}

/// The members of the named sets that `queries`' filters read, on `now`'s UTC date, by name
/// ([`read_by`]).
pub fn of_queries(
    timelines: &[Arc<NamedSetTimeline>],
    queries: &[Query],
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Result<HashMap<String, Vec<String>>, String> {
    read_by(
        timelines,
        queries.iter().filter_map(Query::filter_text),
        now,
        parser,
    )
}

/// The members of the named sets that `filters` read, on `now`'s UTC date, by name, from
/// `timelines`, as `resolve_named_set` answers each; `Err` with what this server can't do when one
/// of them has no members on that date. Each filter is parsed by `parser`, the one its run parses
/// it with, so a parser that keeps trees parses it once. A filter that doesn't parse, and a name
/// that isn't a named set, are left to the language, which words them as the hosted service does.
pub fn read_by<'a>(
    timelines: &[Arc<NamedSetTimeline>],
    filters: impl IntoIterator<Item = &'a str>,
    now: DateTime<Utc>,
    parser: &dyn Parser,
) -> Result<HashMap<String, Vec<String>>, String> {
    let mut names = Vec::new();
    for text in filters {
        if let Ok(node) = parser.filter(text) {
            named(&node, &mut names);
        }
    }
    let mut members = HashMap::new();
    for name in names {
        if let std::collections::hash_map::Entry::Vacant(entry) = members.entry(name) {
            let found = members_on(timelines, entry.key(), now)?;
            entry.insert(found);
        }
    }
    Ok(members)
}

/// The named sets a filter reads, in its order.
fn named(node: &FilterNode, names: &mut Vec<String>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                named(item, names);
            }
        }
        FilterNode::Not(item) => named(item, names),
        FilterNode::InCatalog { name, .. } if NAMED_SETS.contains(&name.as_str()) => {
            names.push(name.clone());
        }
        _ => {}
    }
}

/// `name`'s members on `now`'s UTC date.
fn members_on(
    timelines: &[Arc<NamedSetTimeline>],
    name: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    let Some(timeline) = timelines.iter().find(|timeline| timeline.name == name) else {
        return Err(format!(
            "reading the named set {name}: this build holds no members for it"
        ));
    };
    let Some(day) = Timestamp::from_unix_micros(now.timestamp_micros()).map(utc_date) else {
        return Err(format!(
            "reading the named set {name} at a time outside the dates a check reads"
        ));
    };
    timeline
        .members_on(day)
        .map(<[String]>::to_vec)
        .map_err(|outside| {
            format!(
                "reading the named set {name} on {}: this build holds its members from {} through {}",
                outside.date, outside.scanned.0, outside.scanned.1
            )
        })
}

/// The fix the language gives a name it doesn't know as a named set: the sets it knows
/// (`validate`, `compile::runner`).
fn known_sets_fix() -> String {
    let mut sets = NAMED_SETS.to_vec();
    sets.sort_unstable();
    format!("use one of: {}", sets.join(", "))
}

/// The example a filter's parse error gives of a named set's name, when the language has none to
/// name: a server that holds no set.
const ANY_SET_EXAMPLE: &str = "e.g. catalog('name')";

/// The sets the language knows that a server holding `timelines` holds, sorted.
fn held(timelines: &[Arc<NamedSetTimeline>]) -> Vec<&'static str> {
    let mut held: Vec<&'static str> = NAMED_SETS
        .iter()
        .copied()
        .filter(|name| timelines.iter().any(|timeline| timeline.name == *name))
        .collect();
    held.sort_unstable();
    held
}

/// A refusal's text as a server holding `timelines` presents it. The language's whole hints that
/// name a set the server doesn't hold name the ones it does: an unknown set's fix (`use one of:
/// <the sets the language knows>`, the text's end) lists the sets it holds, or says it holds none;
/// a filter's parse error's example (`e.g. catalog('<a set>')`, the end of its hint, which ends the
/// text or comes before its position) names a set it holds, or none. The input the text quotes, its
/// position and every other word are the language's, and so is the whole text for a server that
/// holds every set the language knows.
pub fn presented_text(timelines: &[Arc<NamedSetTimeline>], text: String) -> String {
    let held = held(timelines);
    if held.len() == NAMED_SETS.len() {
        return text;
    }
    let text = match text.strip_suffix(&format!("; {}", known_sets_fix())) {
        Some(refusal) if held.is_empty() => format!("{refusal}; this build holds no named sets"),
        Some(refusal) => format!("{refusal}; use one of: {}", held.join(", ")),
        None => text,
    };
    let example = match held.first() {
        Some(name) => format!("e.g. catalog({})", str_repr(name)),
        None => ANY_SET_EXAMPLE.to_owned(),
    };
    NAMED_SETS
        .iter()
        .filter(|name| !held.contains(name))
        .map(|name| format!("e.g. catalog({})", str_repr(name)))
        .fold(text, |text, unheld| {
            if let Some(hint) = text.strip_suffix(&unheld) {
                return format!("{hint}{example}");
            }
            let before_position = format!("{unheld} — at position ");
            match text.find(&before_position) {
                Some(at) => format!(
                    "{}{example} — at position {}",
                    &text[..at],
                    &text[at + before_position.len()..]
                ),
                None => text,
            }
        })
}

/// [`presented_text`] of each of an answer's refusal lines (`<path>: <problem>; <fix>`).
pub fn presented_lines(timelines: &[Arc<NamedSetTimeline>], lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| presented_text(timelines, line))
        .collect()
}

/// A refusal the language gives as an error, as [`presented_text`] presents its text: the error
/// itself when its text is the language's.
pub fn presented_error(
    timelines: &[Arc<NamedSetTimeline>],
    error: ConditionError,
) -> ConditionError {
    let text = error.to_string();
    let presented = presented_text(timelines, text.clone());
    if presented == text {
        error
    } else {
        ConditionError::from_text(presented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use struct_ql::TextParser;

    /// A timeline of the one set the language knows, with members of its own: Struct holds no
    /// set's members.
    fn given() -> Vec<Arc<NamedSetTimeline>> {
        let timeline = NamedSetTimeline::from_json(
            r#"{"schema": "named-set-timeline/1", "name": "deprecated_models",
                "scanned": {"from": "2026-01-01", "through": "2026-12-31"},
                "changes": [{"from": "2026-01-01", "members": ["model-a"]},
                            {"from": "2026-12-02", "members": ["model-a", "model-b"]}]}"#,
        )
        .unwrap();
        vec![Arc::new(timeline)]
    }

    fn read_by<'a>(
        timelines: &[Arc<NamedSetTimeline>],
        filters: impl IntoIterator<Item = &'a str>,
        now: DateTime<Utc>,
    ) -> Result<HashMap<String, Vec<String>>, String> {
        super::read_by(timelines, filters, now, &*TextParser::shared())
    }

    fn at(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, 14, 0, 0).unwrap()
    }

    #[test]
    fn a_filter_reads_the_members_on_the_clocks_utc_date() {
        let filter = ["gen_ai.request.model IN catalog('deprecated_models') AND kind = 'client'"];
        let read = read_by(&given(), filter, at(2026, 12, 3)).unwrap();
        assert_eq!(read["deprecated_models"], ["model-a", "model-b"]);
        let day_before = read_by(&given(), filter, at(2026, 12, 1)).unwrap();
        assert_eq!(day_before["deprecated_models"], ["model-a"]);
        // The evaluator's own reading of the same date.
        let timeline = evaluator_timeline(&given()).unwrap();
        let day = utc_date(Timestamp::parse_iso("2026-12-03T23:59:59Z").unwrap());
        assert_eq!(
            read["deprecated_models"].as_slice(),
            timeline.members_on(day).unwrap()
        );
    }

    #[test]
    fn only_the_sets_a_filter_reads_are_looked_up() {
        assert!(read_by(&[], ["service.name = 'checkout'"], at(2026, 12, 3))
            .unwrap()
            .is_empty());
        // An unknown name, and a filter that doesn't parse, are the language's to refuse.
        assert!(
            read_by(&[], ["model IN catalog('nope')", "a ="], at(2026, 12, 3))
                .unwrap()
                .is_empty()
        );
        let negated = read_by(
            &given(),
            ["NOT (model NOT IN catalog('deprecated_models'))"],
            at(2026, 12, 3),
        )
        .unwrap();
        assert_eq!(negated.len(), 1);
    }

    #[test]
    fn a_date_the_timeline_does_not_reach_has_no_members() {
        let refused = read_by(
            &given(),
            ["model IN catalog('deprecated_models')"],
            at(2025, 12, 31),
        )
        .unwrap_err();
        assert_eq!(
            refused,
            "reading the named set deprecated_models on 2025-12-31: this build holds its members \
             from 2026-01-01 through 2026-12-31"
        );
    }

    #[test]
    fn a_server_given_no_timeline_holds_no_members() {
        assert_eq!(
            read_by(
                &[],
                ["model IN catalog('deprecated_models')"],
                at(2026, 12, 3)
            )
            .unwrap_err(),
            "reading the named set deprecated_models: this build holds no members for it"
        );
        assert!(evaluator_timeline(&[]).is_none());
    }

    /// The language's refusal of an unknown set lists the sets it knows; a server that doesn't
    /// hold them all lists the ones it holds, in the whole fix only, and one that holds them all
    /// keeps the language's words.
    #[test]
    fn an_unknown_set_s_fix_names_the_sets_the_server_holds() {
        let known = known_sets_fix();
        assert_eq!(known, "use one of: deprecated_models");
        let lines = vec![
            format!("queries[A].filter: unknown named set 'nope'; {known}"),
            format!("queries[B].filter: unknown named set '{known}'; {known}"),
            format!("queries[C].filter: {known} is not a field; check the field"),
        ];
        assert_eq!(
            presented_lines(&[], lines.clone()),
            [
                "queries[A].filter: unknown named set 'nope'; this build holds no named sets",
                "queries[B].filter: unknown named set 'use one of: deprecated_models'; this build \
                 holds no named sets",
                "queries[C].filter: use one of: deprecated_models is not a field; check the field",
            ]
        );
        assert_eq!(presented_lines(&given(), lines.clone()), lines);

        let unknown = ConditionError::new("unknown named set 'nope'", known.clone());
        assert_eq!(
            presented_error(&[], unknown.clone()).to_string(),
            "unknown named set 'nope'; this build holds no named sets"
        );
        assert_eq!(presented_error(&given(), unknown.clone()), unknown);
        let other = ConditionError::new("unknown field 'x'", "check the field");
        assert_eq!(presented_error(&[], other.clone()), other);
    }

    /// The parse error the language gives `filter`.
    fn syntax_error(filter: &str) -> ConditionError {
        match TextParser::shared().filter(filter) {
            Err(struct_ql::ParseFailure::Syntax(error)) => error,
            other => panic!("{filter}: {other:?}"),
        }
    }

    /// A filter's parse error gives a named set's name as its example: a server that holds none
    /// gives a name of no set, whether the hint ends the text or comes before its position, and
    /// the input it quotes and its position stay the language's.
    #[test]
    fn a_parse_error_s_example_names_no_set_the_server_does_not_hold() {
        let unquoted = syntax_error("gen_ai.request.model IN catalog(foo)");
        let unexpected = syntax_error("gen_ai.request.model IN catalog(1)");
        assert_eq!(
            unquoted.fix,
            "the catalog name must be quoted, e.g. catalog('deprecated_models')"
        );
        assert_eq!(
            unexpected.fix,
            "unexpected '1', expected a quoted name, e.g. catalog('deprecated_models')"
        );
        // As a refusal's line: the hint is its fix, at its end.
        let line = format!("queries[A].filter: {}; {}", unquoted.message, unquoted.fix);
        assert_eq!(
            presented_text(&[], line.clone()),
            format!(
                "queries[A].filter: {}; the catalog name must be quoted, e.g. catalog('name')",
                unquoted.message
            )
        );
        assert_eq!(presented_text(&given(), line.clone()), line);
        let line = format!(
            "queries[A].filter: {}; {}",
            unexpected.message, unexpected.fix
        );
        assert_eq!(
            presented_text(&[], line),
            format!(
                "queries[A].filter: {}; unexpected '1', expected a quoted name, e.g. catalog('name')",
                unexpected.message
            )
        );
        // As the error's own text: the hint comes before the position and the quoted input.
        assert_eq!(
            unquoted.to_string(),
            "filter: the catalog name must be quoted, e.g. catalog('deprecated_models') — at \
             position 32: 'gen_ai.request.model IN catalog( ⟨here⟩ foo)'"
        );
        assert_eq!(
            presented_error(&[], unquoted.clone()).to_string(),
            "filter: the catalog name must be quoted, e.g. catalog('name') — at position 32: \
             'gen_ai.request.model IN catalog( ⟨here⟩ foo)'"
        );
        assert_eq!(presented_error(&given(), unquoted.clone()), unquoted);
        // The input the text quotes is never rewritten.
        let quoted =
            syntax_error("x = 'e.g. catalog(''deprecated_models'')' AND y IN catalog(foo)");
        let presented = presented_error(&[], quoted.clone()).to_string();
        assert_eq!(
            presented,
            quoted.to_string().replacen(
                "catalog('deprecated_models') — at",
                "catalog('name') — at",
                1
            )
        );
        assert!(
            presented.contains("catalog(''deprecated_models'')"),
            "{presented}"
        );
    }
}
