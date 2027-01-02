//! A trace statement over today's spans and typed spans writes its conditions in the order it
//! wants them tested, and sets `allow_reorder_prewhere_conditions = 0` so ClickHouse keeps that
//! order. Today's spans test the required span name and then the time. A typed span read from its
//! single contribution, or from its creator, tests the encoding and the contribution in the scan,
//! and the statement's filter before the time bounds outside it. A span merged from several
//! contributions keeps the time bounds first in each scan of its contributions, including the two
//! scans that look for the records carrying each of two required attribute values. Log statements
//! keep ClickHouse's own order.
use std::collections::HashMap;

use struct_ql::compile::backend::{compile_query, CompileRequest, CompiledQuery, RAW};
use struct_ql::compile::observation::{ObservationCatalog, TailColumns};
use struct_ql::compile::spans::Span;
use struct_ql::contract::Query;
use struct_ql::interfaces::{EmptyCount, HistogramSource};
use struct_ql::{Json, Timestamp};

const PINNED: &str = "allow_reorder_prewhere_conditions";
/// The bounds of a one-hour window ending at the request's time, then the 30-day read cutoff, as
/// a scan of contributions writes them.
const BOUNDS: &str = "Timestamp > {p_:DateTime64(9, 'UTC')} AND Timestamp <= {p_:DateTime64(9, 'UTC')} AND Timestamp >= now64(9) - INTERVAL 30 DAY";

/// A creator encoding of the span `charge` with fields `a` and `tier`, an update encoding with
/// `b` and `tier`, and a log event. No encoding carries both `a` and `b`.
fn catalog() -> ObservationCatalog {
    let creator = r#"{"kind":"span","span_kind":"internal","span_name":{"literal":"charge"},"fields":[{"name":"a","type":"string"},{"name":"tier","type":"string"}]}"#;
    let update = r#"{"kind":"span","fields":[{"name":"b","type":"string"},{"name":"tier","type":"string"}]}"#;
    let event = r#"{"kind":"event","event_name":"checkout.done","fields":[{"name":"tier","type":"string"}]}"#;
    let (catalog, skipped) = ObservationCatalog::from_encodings_for(
        1,
        &[
            ("a".repeat(64), creator.into()),
            ("b".repeat(64), update.into()),
            ("c".repeat(64), event.into()),
        ],
        TailColumns::Available,
    )
    .unwrap();
    assert!(skipped.is_empty());
    catalog
}

fn compile(catalog: &ObservationCatalog, doc: &str) -> CompiledQuery {
    let parser = struct_ql::TextParser::shared();
    let query = Query::from_json(&Json::parse(doc).unwrap()).unwrap();
    let request = CompileRequest {
        query: &query,
        span: Span::window(Timestamp::parse_iso("2026-10-28T12:00:00Z").unwrap(), 3600).unwrap(),
        step: None,
        per_series: false,
        named_sets: &|_| Ok(Vec::new()),
        metric_type: None,
        histogram_source: HistogramSource::Explicit,
        empty_count: EmptyCount::Zero,
        semijoins: &HashMap::new(),
        parser: parser.as_ref(),
        observations: Some(catalog),
        segments: &[],
        top: None,
    };
    compile_query(&request, RAW).unwrap()
}

/// `sql` with each parameter's number replaced by `_`, so `{p12:String}` reads `{p_:String}`.
fn unnumbered(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find("{p") {
        out.push_str(&rest[..at + 2]);
        rest = rest[at + 2..].trim_start_matches(|c: char| c.is_ascii_digit());
        out.push('_');
    }
    out.push_str(rest);
    out
}

/// Each `WHERE` clause of a scan of `table`, up to the end of its subquery or its union's arm.
fn scans<'s>(sql: &'s str, table: &str) -> Vec<&'s str> {
    sql.match_indices(&format!(" FROM {table} WHERE "))
        .map(|(at, found)| {
            let rest = &sql[at + found.len()..];
            let end = [") AS ", " UNION ALL "]
                .iter()
                .filter_map(|end| rest.find(end))
                .min()
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .collect()
}

/// The `EncodingId` of the encoding whose ID repeats `digit`.
fn number(digit: &str) -> u64 {
    u64::from_str_radix(&digit.repeat(16), 16).unwrap()
}

fn pinned(compiled: &CompiledQuery) -> bool {
    compiled
        .settings
        .iter()
        .any(|(name, value)| name == PINNED && format!("{value:?}") == "Int(0)")
}

#[test]
fn a_named_trace_aggregate_tests_the_name_and_encoding_first_and_bounds_every_merged_scan() {
    let catalog = catalog();
    let compiled = compile(
        &catalog,
        r#"{"name":"A","signal":"traces","aggregation":"count()","filter":"span.name = 'charge' AND tier = 'pro'"}"#,
    );
    assert!(pinned(&compiled), "{:?}", compiled.settings);
    let sql = unnumbered(&compiled.sql);
    assert_eq!(
        scans(&sql, "traces"),
        ["SpanName = {p_:String} AND Timestamp > {p_:DateTime64(9, 'UTC')} AND Timestamp <= {p_:DateTime64(9, 'UTC')} AND (SpanName = {p_:String} AND SpanAttributes['tier'] = {p_:String}) AND CaptureCompletion != 'incomplete'"],
        "{sql}"
    );
    let typed = scans(&sql, "obs_spans");
    assert_eq!(typed.len(), 2, "{sql}");
    assert_eq!(
        typed[0],
        format!(
            "EncodingId IN ({}, {}) AND Contributions = 1",
            number("a"),
            number("b")
        ),
        "a single contribution or a creator: the encoding and the contribution, no time"
    );
    assert_eq!(
        typed[1],
        format!("{BOUNDS} AND Contributions > 1"),
        "merged scan"
    );
    let filter = "WHERE (SpanName = {p_:String} AND a0 = {p_:String}) AND CaptureCompletion != 'incomplete' AND ";
    assert!(
        sql.contains(&format!("{filter}{BOUNDS})")),
        "the typed side's filter, then its bounds: {sql}"
    );
}

#[test]
fn two_values_from_different_records_bound_both_candidate_scans_and_the_merged_scan() {
    let catalog = catalog();
    let compiled = compile(
        &catalog,
        r#"{"name":"A","signal":"traces","aggregation":"count()","filter":"a = 'x' AND b = 'y'"}"#,
    );
    assert!(pinned(&compiled), "{:?}", compiled.settings);
    let sql = unnumbered(&compiled.sql);
    let (creator, update) = (number("a"), number("b"));
    let typed = scans(&sql, "obs_spans");
    assert_eq!(
        typed,
        [
            format!("{BOUNDS} AND Contributions > 1"),
            format!("{BOUNDS} AND Contributions > 1 AND EncodingId IN ({creator})"),
            format!("{BOUNDS} AND Contributions > 1 AND EncodingId IN ({update})"),
        ],
        "{sql}"
    );
    assert_eq!(sql.matches(" LEFT SEMI JOIN ").count(), 2, "{sql}");
    assert!(
        !sql.contains("Contributions = 1"),
        "only merged spans can match: {sql}"
    );
}

#[test]
fn a_log_statement_keeps_clickhouses_order() {
    let compiled = compile(
        &catalog(),
        r#"{"name":"A","signal":"logs","aggregation":"count()","filter":"log.event_name = 'checkout.done' AND tier = 'pro'"}"#,
    );
    assert!(!pinned(&compiled), "{:?}", compiled.settings);
}
