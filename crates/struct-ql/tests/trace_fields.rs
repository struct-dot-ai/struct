//! How selected fields count traces (`count: "traces"`): each value's traces in shares, each small
//! enough to hold and to spill, added up.

use struct_ql::contract::QueryDoc;
use struct_ql::results::{QueryAnswer, QueryEnd, QueryOptions, QueryRun, QueryStep};
use struct_ql::scope::ReadScope;
use struct_ql::{ReadOutcome, ReadRequest, Row, RowValue, SettingValue, TextParser, Timestamp};

/// The one statement of a document that selects `service.name`, with `count` as its `count`, and
/// its result when four are matched, three of them with the service `loom`.
fn run(count: &str) -> (ReadRequest, String) {
    let doc = format!(
        r#"{{"kind": "query", "version": "struct-condition/1", "result": "fields"{count},
            "range": {{"last": "1d"}},
            "queries": [{{"name": "spans", "signal": "traces", "select": ["service.name"]}}]}}"#
    );
    let mut run = QueryRun::new(
        QueryDoc::from_text(&doc).unwrap(),
        Timestamp::from_civil(2026, 6, 1, 9, 0, 0, 0).unwrap(),
        ReadScope::single("telemetry"),
        "local",
        QueryOptions::default(),
        TextParser::shared(),
    );
    let QueryStep::NeedRead(read) = run.start() else {
        panic!("no statement");
    };
    let row = |k: &str, v: &str, c: i128| {
        Row::new(vec![
            ("k".to_string(), RowValue::Str(k.to_string())),
            ("v".to_string(), RowValue::Str(v.to_string())),
            ("c".to_string(), RowValue::Int(c)),
        ])
    };
    let rows = vec![row("", "1", 4), row("0", "loom", 3)];
    match run.resume(QueryAnswer::Read(ReadOutcome::Rows(rows))) {
        QueryStep::Done(outcome) => match outcome.end {
            QueryEnd::Result { value, .. } => (read, format!("{value:?}")),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// The values sent for a setting: one, however many places name it.
fn setting<'r>(read: &'r ReadRequest, name: &str) -> Vec<&'r SettingValue> {
    read.settings
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, value)| value)
        .collect()
}

#[test]
fn a_values_traces_are_counted_in_shares_and_added_up() {
    let (read, result) = run(r#", "count": "traces""#);
    for part in [
        "SELECT key AS k, v, sum(n) AS c FROM (SELECT toNullable(k) AS key, v, uniqExact(t) AS n FROM (",
        " WHERE v != '' GROUP BY key, v, toUInt8(128 * log2(1 + cityHash64(t) / 18446744073709551616))) GROUP BY key, v ORDER BY k ASC, c DESC",
    ] {
        assert!(read.sql.contains(part), "{part}: {}", read.sql);
    }
    for (name, value) in [
        ("max_bytes_before_external_group_by", 250_000_000),
        ("max_bytes_ratio_before_external_group_by", 0),
        ("temporary_files_buffer_size", 65_536),
        ("max_threads", 2),
    ] {
        assert_eq!(setting(&read, name), [&SettingValue::Int(value)], "{name}");
    }
    // No limit on groups is sent. With a reader's own, one that drops groups would count too few.
    assert!(setting(&read, "max_rows_to_group_by").is_empty());
    assert!(setting(&read, "group_by_overflow_mode").is_empty());
    assert!(result.contains("Float(0.75)"), "{result}");
}

#[test]
fn rows_are_counted_in_one_grouping() {
    let (read, result) = run("");
    assert!(read.sql.starts_with("SELECT k, v, count() AS c FROM ("));
    assert!(read
        .sql
        .contains(" WHERE v != '' GROUP BY k, v ORDER BY k ASC, c DESC"));
    assert_eq!(
        setting(&read, "max_bytes_before_external_group_by"),
        [&SettingValue::Int(200_000_000)]
    );
    assert!(setting(&read, "max_threads").is_empty());
    assert!(result.contains("Float(0.75)"), "{result}");
}
