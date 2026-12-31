//! The query documents a card's evidence is read with, made from the monitor's own condition.
//!
//! Each one counts the rows a query of the condition matched, whatever the monitor measures, so a
//! column of 0 means nothing came: [`series_doc`] per column of a chart, and [`last_line_doc`] the
//! newest log line. A grouped query's rows are those in its groups. The host runs them all at once
//! in the time it gives a card's evidence, and hands back what came. A query whose filter reads
//! another query (`IN query('Q')`) has none: that set is read over its own window, which a
//! document's one range can't keep.

use chrono::{DateTime, Utc};
use struct_ql::contract::{Query, Signal};
use struct_ql::fields::{resolve, FieldKind};
use struct_ql::json::{object, Json};

use crate::quiet::semijoins;

/// How far back the newest log line is looked for.
const LAST_LINE_LOOKBACK: &str = "24h";
/// What is read of it.
const LAST_LINE_FIELDS: [&str; 4] = ["timestamp", "body", "service.name", "severity_text"];

fn text(value: &str) -> Json {
    Json::Str(value.to_string())
}

fn at(time: DateTime<Utc>) -> Json {
    Json::Str(time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// The filter of the rows `query` counts: its own, and a value for each key it groups by, because the
/// monitor leaves out a row with a missing or empty one. A number or a time always has a value.
fn matched(query: &Query) -> Option<String> {
    let mut filter = query.filter_text().map(str::to_string);
    for key in &query.group_by {
        let kind = resolve(query.signal, key).map(|field| field.kind);
        if !matches!(kind, Ok(FieldKind::Number | FieldKind::Time)) {
            let own = filter.map_or(String::new(), |own| format!("({own}) AND "));
            filter = Some(format!("{own}{key} != ''"));
        }
    }
    filter
}

/// `query`'s rows counted (a metric's samples, summed across its series), as the query `N`.
fn counting(query: &Query) -> Json {
    let mut out = vec![("name", text("N")), ("signal", text(query.signal.as_str()))];
    if let Some(filter) = matched(query) {
        out.push(("filter", text(&filter)));
    }
    match &query.metric {
        Some(metric) if query.signal == Signal::Metrics => out.push((
            "metric",
            object(vec![
                ("metric", text(&metric.metric)),
                ("time", text("count")),
                ("space", text("sum")),
            ]),
        )),
        _ => out.push(("aggregation", text("count()"))),
    }
    object(out)
}

/// A query document of the one query `query`, whose `result` over `range` is its output.
fn document(query: Json, range: Json, result: &str) -> Vec<(&'static str, Json)> {
    vec![
        ("kind", text("query")),
        ("version", text("struct-condition/1")),
        ("queries", Json::Array(vec![query])),
        ("range", range),
        ("result", text(result)),
        ("output", text("N")),
    ]
}

/// `query`'s rows per `step_seconds` (whole minutes) from `start` up to `end`, as a `time_series`
/// document.
pub fn series_doc(
    query: &Query,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step_seconds: i64,
) -> Option<Json> {
    if semijoins(query) {
        return None;
    }
    let range = object(vec![("start", at(start)), ("end", at(end))]);
    let mut out = document(counting(query), range, "time_series");
    out.push((
        "step",
        Json::Str(format!("{}m", step_seconds.div_euclid(60))),
    ));
    Some(object(out))
}

/// The newest log line `query` matched in the last day, as a `raw` document; none for spans and
/// metrics.
pub fn last_line_doc(query: &Query) -> Option<Json> {
    if query.signal != Signal::Logs || semijoins(query) {
        return None;
    }
    let mut line = vec![
        ("name", text("N")),
        ("signal", text("logs")),
        (
            "select",
            Json::Array(LAST_LINE_FIELDS.iter().map(|field| text(field)).collect()),
        ),
        (
            "order",
            Json::Array(vec![object(vec![
                ("by", text("timestamp")),
                ("direction", text("desc")),
            ])]),
        ),
        ("limit", Json::Int(1)),
    ];
    if let Some(filter) = matched(query) {
        line.push(("filter", text(&filter)));
    }
    let range = object(vec![("last", text(LAST_LINE_LOOKBACK))]);
    Some(object(document(object(line), range, "raw")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use struct_ql::contract::QueryDoc;

    fn query(json: &str) -> Query {
        Query::from_json(&Json::parse(json).unwrap()).unwrap()
    }

    fn minute(minute: u32) -> DateTime<Utc> {
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 3, 9, 15, minute, 0).unwrap()
    }

    #[test]
    fn the_columns_count_the_rows_the_monitor_does_whatever_it_measures() {
        let spans = query(
            r#"{"name": "A", "signal": "traces", "aggregation": "p95(duration)",
                "filter": "service.name = 'checkout'", "groupBy": ["http.route", "duration"]}"#,
        );
        let doc = series_doc(&spans, minute(0), minute(10), 120).unwrap();
        let expected = r#"{"kind": "query", "version": "struct-condition/1",
            "queries": [{"name": "N", "signal": "traces",
                         "filter": "(service.name = 'checkout') AND http.route != ''",
                         "aggregation": "count()"}],
            "range": {"start": "2026-03-09T15:00:00Z", "end": "2026-03-09T15:10:00Z"},
            "result": "time_series", "output": "N", "step": "2m"}"#;
        assert_eq!(doc, Json::parse(expected).unwrap());
        QueryDoc::from_json(&doc).unwrap();
        // Only log lines have a last one.
        assert_eq!(last_line_doc(&spans), None);
    }

    #[test]
    fn a_query_that_reads_another_query_reads_nothing() {
        let joined =
            query(r#"{"name": "A", "signal": "logs", "filter": "trace_id IN query('B')"}"#);
        assert_eq!(series_doc(&joined, minute(0), minute(10), 120), None);
        assert_eq!(last_line_doc(&joined), None);
    }
}
