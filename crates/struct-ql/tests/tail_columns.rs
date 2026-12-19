//! A read names the tail columns only when one of its encodings has a field after the eighth: log
//! and trace counts, a filter, a group-by and a duration percentile over encodings of at most eight
//! fields read no tail column, so they run on tables from before the tail columns existed. The same
//! reads over a catalog with a nine-field encoding read its tail.
use std::collections::HashMap;

use struct_ql::compile::backend::{compile_query, CompileRequest, RAW};
use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::compile::spans::Span;
use struct_ql::contract::Query;
use struct_ql::interfaces::{EmptyCount, HistogramSource};
use struct_ql::{Json, Timestamp};

const QUERIES: [&str; 5] = [
    r#"{"name":"A","signal":"logs","aggregation":"count()"}"#,
    r#"{"name":"A","signal":"logs","aggregation":"count()","filter":"status = 200"}"#,
    r#"{"name":"A","signal":"logs","aggregation":"count()","groupBy":["user"]}"#,
    r#"{"name":"A","signal":"traces","aggregation":"count()"}"#,
    r#"{"name":"A","signal":"traces","aggregation":"p95(duration)","groupBy":["http.status_code"]}"#,
];

fn catalog(extra: usize) -> ObservationCatalog {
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
    let (catalog, skipped) =
        ObservationCatalog::from_encodings(1, &[("a".repeat(64), event), ("b".repeat(64), span)])
            .unwrap();
    assert!(skipped.is_empty());
    catalog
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
        for column in [
            "TailStates",
            "TailInts",
            "TailFloats",
            "TailBools",
            "TailStrs",
        ] {
            assert!(
                !sql.contains(&format!("{column} AS o_")) && !sql.contains(&format!("o_{column}")),
                "{column}: {sql}"
            );
        }
    }
    for sql in statements(&catalog(7)) {
        assert!(sql.contains("TailStates AS o_TailStates"), "{sql}");
    }
}
