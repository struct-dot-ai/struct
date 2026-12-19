//! A read names the tail columns only when an encoding of the catalog has a field after the eighth:
//! log and trace counts, a filter, a group-by and a duration percentile over encodings of at most
//! eight fields read no tail column, so they run on tables from before the tail columns existed.
//! The same reads over a catalog with a nine-field encoding read its tail, and every tail column a
//! statement reads is one its rows select, even when an encoding of the other signal sharing the
//! first eight ID bytes supplies the tail. For tables without the tail columns
//! ([`TailColumns::Absent`]), every field takes a head slot as before the tail existed: a nine-field
//! encoding is left out with the warning a reader gave then, and no read names a tail column.
use std::collections::HashMap;

use struct_ql::compile::backend::{compile_query, CompileRequest, RAW};
use struct_ql::compile::observation::{ObservationCatalog, TailColumns};
use struct_ql::compile::spans::Span;
use struct_ql::contract::Query;
use struct_ql::interfaces::{EmptyCount, HistogramSource};
use struct_ql::{Json, Timestamp};

const QUERIES: [&str; 6] = [
    r#"{"name":"A","signal":"logs","aggregation":"count()"}"#,
    r#"{"name":"A","signal":"logs","aggregation":"count()","filter":"status = 200"}"#,
    r#"{"name":"A","signal":"logs","aggregation":"count()","groupBy":["user"]}"#,
    r#"{"name":"A","signal":"traces","aggregation":"count()"}"#,
    r#"{"name":"A","signal":"traces","aggregation":"p95(duration)","groupBy":["http.status_code"]}"#,
    r#"{"name":"A","signal":"logs","aggregation":"count()","filter":"struct.capture.field_states EXISTS"}"#,
];

const TAIL: [&str; 5] = [
    "TailStates",
    "TailInts",
    "TailFloats",
    "TailBools",
    "TailStrs",
];

/// Whether the statement names no tail column, not even as an alias.
fn names_no_tail(sql: &str) -> bool {
    TAIL.iter().all(|c| !sql.contains(c))
}

/// Every tail column the statement reads from its rows (`o_TailStates`) is one they select.
fn reads_only_selected_tail(sql: &str) {
    for column in TAIL {
        if sql.contains(&format!("o_{column}")) {
            assert!(
                sql.contains(&format!("{column} AS o_{column}")),
                "{column}: {sql}"
            );
        }
    }
}

fn catalog(extra: usize) -> ObservationCatalog {
    let (catalog, skipped) = read(extra, TailColumns::Available);
    assert!(skipped.is_empty());
    catalog
}

fn read(extra: usize, columns: TailColumns) -> (ObservationCatalog, Vec<String>) {
    let field = |name: &str, kind: &str| format!(r#"{{"name":"{name}","type":"{kind}"}}"#);
    let extra_fields: Vec<String> = (0..extra)
        .map(|i| field(&format!("extra.{i}"), "string"))
        .collect();
    let with_extra = |fields: Vec<String>| {
        fields
            .into_iter()
            .chain(extra_fields.iter().cloned())
            .collect::<Vec<_>>()
            .join(",")
    };
    let event = format!(
        r#"{{"kind":"event","event_name":"checkout.done","fields":[{}]}}"#,
        with_extra(vec![field("user", "string"), field("status", "int")])
    );
    let span = format!(
        r#"{{"kind":"span","span_kind":"server","span_name":{{"literal":"call"}},"fields":[{}]}}"#,
        with_extra(vec![
            field("user.id", "string"),
            field("http.status_code", "int")
        ])
    );
    let (catalog, skipped) = ObservationCatalog::from_encodings_for(
        1,
        &[("a".repeat(64), event), ("b".repeat(64), span)],
        columns,
    )
    .unwrap();
    (catalog, skipped.iter().map(|s| s.warning()).collect())
}

fn statements(catalog: &ObservationCatalog) -> Vec<String> {
    let parser = struct_ql::TextParser::shared();
    QUERIES
        .iter()
        .map(|doc| {
            let query = Query::from_json(&Json::parse(doc).unwrap()).unwrap();
            let request = CompileRequest {
                query: &query,
                span: Span::window(Timestamp::parse_iso("2026-10-28T12:00:00Z").unwrap(), 300)
                    .unwrap(),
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
            compile_query(&request, RAW).unwrap().sql
        })
        .collect()
}

#[test]
fn reads_of_up_to_eight_fields_name_no_tail_column_and_wider_ones_read_the_tail() {
    for sql in statements(&catalog(0)) {
        assert!(names_no_tail(&sql), "{sql}");
    }
    for sql in statements(&catalog(7)) {
        assert!(sql.contains("TailStates AS o_TailStates"), "{sql}");
        reads_only_selected_tail(&sql);
    }
}

/// A two-field event and a nine-field span whose IDs share their first eight bytes, so the same
/// `EncodingId`: a log read takes the span's fields as the first carrier of the number, and selects
/// the tail it then reads.
#[test]
fn a_narrow_event_sharing_its_number_with_a_wide_span_selects_the_tail_it_reads() {
    let event = r#"{"kind":"event","event_name":"checkout.done","fields":[{"name":"user","type":"string"},{"name":"status","type":"int"}]}"#;
    // The name field is no attribute, so the field-state check reads the span's states by position,
    // the ninth from the tail.
    let fields: Vec<String> =
        std::iter::once(r#"{"name":"struct.span.name","type":"string"}"#.into())
            .chain((1..=8).map(|i| format!(r#"{{"name":"s{i}","type":"int"}}"#)))
            .collect();
    let span = format!(
        r#"{{"kind":"span","span_kind":"server","span_name":{{"field":"struct.span.name"}},"fields":[{}]}}"#,
        fields.join(",")
    );
    let shared = "ab".repeat(8);
    let (catalog, skipped) = ObservationCatalog::from_encodings_for(
        1,
        &[
            (format!("{shared}{}", "1".repeat(48)), span),
            (format!("{shared}{}", "2".repeat(48)), event.to_string()),
        ],
        TailColumns::Available,
    )
    .unwrap();
    assert!(skipped.is_empty());
    let statements = statements(&catalog);
    assert!(
        statements[5].contains("o_TailStates[1]"),
        "the field-state check reads the span's ninth state: {}",
        statements[5]
    );
    for sql in &statements {
        reads_only_selected_tail(sql);
    }
}

/// For tables without the tail columns, as before the tail existed, a nine-field encoding is left
/// out of the catalog with the warning a reader logs, and every read names no tail column.
#[test]
fn without_tail_columns_a_nine_field_encoding_is_left_out_and_no_read_names_the_tail() {
    let (catalog, skipped) = read(7, TailColumns::Absent);
    assert_eq!(
        skipped,
        [
            "Observation encoding aaaaaaaaaaaaaaaa has 9 fields; typed rows hold 8",
            "Observation encoding bbbbbbbbbbbbbbbb has 9 fields; typed rows hold 8",
        ]
    );
    for sql in statements(&catalog) {
        assert!(names_no_tail(&sql), "{sql}");
    }
    let nine_ints: Vec<String> = (1..=9)
        .map(|i| format!(r#"{{"name":"i{i}","type":"int"}}"#))
        .collect();
    let nine_ints = (
        "cd".repeat(32),
        format!(
            r#"{{"kind":"event","event_name":"nine.done","fields":[{}]}}"#,
            nine_ints.join(",")
        ),
    );
    let (_, skipped) = ObservationCatalog::from_encodings_for(
        1,
        std::slice::from_ref(&nine_ints),
        TailColumns::Absent,
    )
    .unwrap();
    let warnings: Vec<String> = skipped.iter().map(|s| s.warning()).collect();
    assert_eq!(
        warnings,
        ["Observation encoding cdcdcdcdcdcdcdcd can't be read as typed rows (more than 8 fields of one type)"]
    );
    let (catalog, skipped) =
        ObservationCatalog::from_encodings_for(1, &[nine_ints], TailColumns::Available).unwrap();
    assert!(skipped.is_empty());
    assert_eq!(catalog.encodings.len(), 1);
    let (catalog, skipped) = read(0, TailColumns::Absent);
    assert!(skipped.is_empty());
    for sql in statements(&catalog) {
        assert!(names_no_tail(&sql), "{sql}");
    }
}
