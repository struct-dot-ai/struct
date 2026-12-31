//! How a distribution of trace durations (`count: "traces"`) reads its traces: no trace IDs held
//! without a filter, a bounded set of them with one, and one more read when the filter matches more.

use struct_ql::contract::QueryDoc;
use struct_ql::results::{QueryAnswer, QueryEnd, QueryOptions, QueryRun, QueryStep};
use struct_ql::scope::ReadScope;
use struct_ql::{
    ReadError, ReadOutcome, ReadRequest, Row, RowValue, SettingValue, TextParser, Timestamp,
};

const TOO_MANY_TRACES: &str =
    "Received ClickHouse exception, code: 191, server response: Code: 191. \
    DB::Exception: Limit for IN-set exceeded, max rows: 500.00 thousand, current rows: 500.30 \
    thousand. (SET_SIZE_LIMIT_EXCEEDED)";
const SETS_STOP_WITHOUT_AN_ERROR: &str =
    "Received ClickHouse exception, code: 395, server response: Code: 395. \
    DB::Exception: Value passed to 'throwIf' function is non-zero. \
    (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)";
const OUT_OF_MEMORY: &str =
    "Received ClickHouse exception, code: 241, server response: Code: 241. \
    DB::Exception: Query memory limit exceeded. (MEMORY_LIMIT_EXCEEDED)";

/// The statements of a log duration distribution over traces, each answered from `answers`: one
/// trace of 5 ms, or an error's text. And how it ended: its counted traces, or its error.
fn run(filter: Option<&str>, answers: &[Result<(), &str>]) -> (Vec<ReadRequest>, String) {
    let filter = filter.map_or(String::new(), |f| format!(r#", "filter": "{f}""#));
    let doc = format!(
        r#"{{"kind": "query", "version": "struct-condition/1", "result": "distribution",
            "count": "traces", "field": "duration", "scale": "log", "range": {{"last": "1d"}},
            "queries": [{{"name": "spans", "signal": "traces"{filter}}}]}}"#
    );
    let mut run = QueryRun::new(
        QueryDoc::from_text(&doc).unwrap(),
        Timestamp::from_civil(2026, 6, 1, 9, 0, 0, 0).unwrap(),
        ReadScope::single("telemetry"),
        "local",
        QueryOptions::default(),
        TextParser::shared(),
    );
    let mut answers = answers.iter();
    let mut reads = Vec::new();
    let mut step = run.start();
    loop {
        step = match step {
            QueryStep::NeedRead(read) => {
                reads.push(read);
                run.resume(QueryAnswer::Read(match answers.next().unwrap() {
                    Ok(()) => ReadOutcome::Rows(vec![Row::new(vec![
                        ("i".to_string(), RowValue::Int(2)),
                        ("c".to_string(), RowValue::Int(1)),
                    ])]),
                    Err(text) => ReadOutcome::Failed(ReadError {
                        message: text.to_string(),
                        type_name: "RuntimeError".to_string(),
                    }),
                }))
            }
            QueryStep::Done(outcome) => {
                assert_eq!(answers.len(), 0, "answers left unused");
                let end = match outcome.end {
                    QueryEnd::Result { value, .. } => format!("{value:?}"),
                    QueryEnd::Failed(text) => text,
                    other => panic!("{other:?}"),
                };
                return (reads, end);
            }
            other => panic!("{other:?}"),
        };
    }
}

fn setting<'r>(read: &'r ReadRequest, name: &str) -> Option<&'r SettingValue> {
    read.settings
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, value)| value)
}

/// Every statement's grouping spills, reads its files back through small buffers, runs on a bounded
/// number of threads, and has a nullable key, which keeps ClickHouse 26.8's other grouping off. It
/// sends no limit on groups: with a reader's own, a limit that drops groups would count too few.
fn assert_spills(read: &ReadRequest) {
    for (name, value) in [
        ("max_bytes_before_external_group_by", 200_000_000),
        ("max_bytes_ratio_before_external_group_by", 0),
        ("collect_hash_table_stats_during_aggregation", 0),
        ("temporary_files_buffer_size", 65_536),
        ("max_threads", 2),
    ] {
        assert_eq!(
            setting(read, name),
            Some(&SettingValue::Int(value)),
            "{name}"
        );
    }
    assert!(read.sql.contains(" GROUP BY toNullable(trace)"));
    assert_eq!(setting(read, "max_rows_to_group_by"), None);
    assert_eq!(setting(read, "group_by_overflow_mode"), None);
}

#[test]
fn with_no_filter_every_trace_is_grouped_and_no_trace_ids_are_held() {
    let (reads, end) = run(None, &[Ok(())]);
    let [read] = reads.as_slice() else {
        panic!("{reads:?}");
    };
    assert!(!read.sql.contains(" IN ("), "{}", read.sql);
    assert!(!read.sql.contains("HAVING"), "{}", read.sql);
    assert_eq!(setting(read, "max_rows_in_set"), None);
    assert_spills(read);
    assert!(end.contains("Int(1)"), "{end}");
}

#[test]
fn a_filter_that_matches_few_traces_holds_their_ids() {
    let (reads, _) = run(Some("service.name = 'loom'"), &[Ok(())]);
    let [read] = reads.as_slice() else {
        panic!("{reads:?}");
    };
    assert!(read
        .sql
        .contains("TraceId IN (SELECT TraceId FROM traces WHERE"));
    assert_eq!(
        setting(read, "max_rows_in_set"),
        Some(&SettingValue::Int(500_000))
    );
    // A set that stops at the limit is an error, or the statement refuses to run.
    assert_eq!(
        setting(read, "set_overflow_mode"),
        Some(&SettingValue::Str("throw".to_string()))
    );
    assert!(read
        .sql
        .contains(" WHERE throwIf(getSetting('set_overflow_mode') != 'throw') = 0"));
    assert_spills(read);
}

#[test]
fn a_filter_that_matches_more_finds_its_traces_in_the_grouping() {
    for cause in [TOO_MANY_TRACES, SETS_STOP_WITHOUT_AN_ERROR] {
        let (reads, end) = run(Some("service.name = 'loom'"), &[Err(cause), Ok(())]);
        let [_, read] = reads.as_slice() else {
            panic!("{reads:?}");
        };
        assert!(!read.sql.contains(" IN ("), "{}", read.sql);
        assert!(!read.sql.contains("throwIf"), "{}", read.sql);
        for part in [
            " AND ServiceName = {p2:String}, 1, 0) AS hit",
            " GROUP BY toNullable(trace) HAVING max(hit) = 1",
        ] {
            assert!(read.sql.contains(part), "{part}: {}", read.sql);
        }
        assert_eq!(setting(read, "max_rows_in_set"), None);
        assert_spills(read);
        assert!(end.contains("Int(1)"), "{end}");
    }
}

#[test]
fn any_other_failure_is_the_answer() {
    let (reads, end) = run(Some("service.name = 'loom'"), &[Err(OUT_OF_MEMORY)]);
    assert_eq!(reads.len(), 1);
    assert!(
        end.starts_with("a query failed: ") && end.contains("241"),
        "{end}"
    );
}
