use struct_ql::compile::backend::Segment;
use struct_ql::compile::runner::PlannedRead;
use struct_ql::compile::spans::Span;
use struct_ql::contract::QueryDoc;
use struct_ql::results::{
    QueryAnswer, QueryAsk, QueryEnd, QueryOptions, QueryOutcome, QueryReply, QueryRun, QueryStep,
};
use struct_ql::rollups::{catalog_from_rows, Routing};
use struct_ql::scope::ReadScope;
use struct_ql::{
    ParamValue, QueryPlan, ReadError, ReadOutcome, ReadRequest, Row, RowValue, SettingValue,
    TextParser, Timestamp,
};

const ERROR_RATE: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "scalar",
    "range": {"last": "15m"},
    "queries": [
        {"name": "errors", "signal": "logs", "aggregation": "count()",
         "filter": "service.name = 'kestrel-loom' AND severity_number >= 17"},
        {"name": "total", "signal": "logs", "aggregation": "count()",
         "filter": "service.name = 'kestrel-loom'"}
    ],
    "formulas": [{"name": "error_rate", "expression": "errors / total", "unit": "1"}],
    "output": ["errors", "total", "error_rate"]
}"#;

const ERRORS_SQL: &str = "SELECT count() AS value FROM logs \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')}) \
    AND (ServiceName = {p2:String} AND toFloat64(SeverityNumber) >= {p3:Float64})";

const TOTAL_SQL: &str = "SELECT count() AS value FROM logs \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')}) \
    AND ServiceName = {p2:String}";

const ERROR_SERIES: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "time_series",
    "range": {"last": "15m"},
    "step": "5m",
    "queries": [
        {"name": "errors", "signal": "logs", "aggregation": "count()",
         "filter": "service.name = 'kestrel-loom' AND severity_number >= 17"}
    ]
}"#;

const ROUTED_ERRORS_SQL: &str = "SELECT b, sum(m_count) AS value FROM (\
    SELECT toDateTime64(b, 9, 'UTC') AS b, toUInt64(m_count) AS m_count FROM (\
    SELECT toStartOfInterval(Timestamp, INTERVAL 300 SECOND) AS b, count() AS m_count FROM logs \
    WHERE Timestamp > {s0p0:DateTime64(9, 'UTC')} AND Timestamp < {s0p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({s0p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({s0p1:DateTime64(9, 'UTC')}) \
    AND (ServiceName = {s0p2:String} AND toFloat64(SeverityNumber) >= {s0p3:Float64}) \
    GROUP BY b HAVING count() > 0) \
    UNION ALL SELECT toDateTime64(b, 9, 'UTC') AS b, toUInt64(m_count) AS m_count FROM (\
    SELECT toStartOfInterval(Minute, INTERVAL 300 SECOND) AS b, countMerge(Logs) AS m_count \
    FROM log_counts_1m \
    WHERE Minute >= {s1p0:DateTime64(9, 'UTC')} AND Minute < {s1p1:DateTime64(9, 'UTC')} \
    AND (ServiceName = {s1p2:String} AND toFloat64(SeverityNumber) >= {s1p3:Float64}) \
    GROUP BY b HAVING countMerge(Logs) > 0) \
    UNION ALL SELECT toDateTime64(b, 9, 'UTC') AS b, toUInt64(m_count) AS m_count FROM (\
    SELECT toStartOfInterval(Timestamp, INTERVAL 300 SECOND) AS b, count() AS m_count FROM logs \
    WHERE Timestamp >= {s2p0:DateTime64(9, 'UTC')} AND Timestamp <= {s2p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({s2p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({s2p1:DateTime64(9, 'UTC')}) \
    AND (ServiceName = {s2p2:String} AND toFloat64(SeverityNumber) >= {s2p3:Float64}) \
    GROUP BY b HAVING count() > 0)) GROUP BY b";

const SNAPS: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "scalar",
    "range": {"last": "15m"},
    "queries": [
        {"name": "snaps", "signal": "logs", "aggregation": "count()",
         "filter": "log.event_name = 'loom.thread_snapped'"}
    ]
}"#;

const SNAPPED: &str = r#"{"kind": "event", "event_name": "loom.thread_snapped",
    "fields": [{"name": "thread", "type": "string"}]}"#;

const MENDED: &str = r#"{"kind": "event", "event_name": "loom.thread_mended",
    "fields": [{"name": "thread", "type": "string"}]}"#;

const SNAPS_SQL: &str = "SELECT count() AS value FROM (SELECT Timestamp FROM logs \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')}) AND EventName = {p2:String} \
    UNION ALL SELECT Timestamp FROM obs_events \
    WHERE Timestamp > {p3:DateTime64(9, 'UTC')} AND Timestamp <= {p4:DateTime64(9, 'UTC')} \
    AND Timestamp >= now64(9) - INTERVAL 30 DAY AND EncodingId = {p5:UInt64}) WHERE 1";

const BUSIEST: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "table",
    "range": {"last": "15m"},
    "queries": [
        {"name": "errors", "signal": "logs", "aggregation": "count()",
         "filter": "severity_number >= 17", "groupBy": ["service.name"], "limit": 2}
    ]
}"#;

const BUSIEST_SQL: &str = "SELECT ServiceName AS g0, count() AS value FROM logs \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')}) \
    AND toFloat64(SeverityNumber) >= {p2:Float64} GROUP BY g0";

const RANKED: &str = "if(isFinite(toFloat64(value)), toFloat64(value), NULL)";

const SERVICE_KEY: &str = r"concat({p3:String}, replaceRegexpAll(g0, '[\\\\|=]', '\\\\\\0'))";

const AFTER_HERON_QUAY: &str =
    "eyJ2IjoxLCJkIjoiOGY1YTAwM2QxNjQ5NzRmYWRjYzAwNzRiNTllODEyYzAiLCJ0Ijoi\
    MjAyNi0wNi0wMVQwOToxNTowMC4wMDAwMDBaIiwiayI6WzQuMF0sInIiOiJzZXJ2aWNlLm5hbWU9aGVyb24tcXVheSJ9";

fn at(minute: u32) -> Timestamp {
    Timestamp::from_civil(2026, 6, 1, 9, minute, 0, 0).unwrap()
}

fn ts(minute: u32) -> ParamValue {
    ParamValue::str(format!("2026-06-01 09:{minute:02}:00.000000"))
}

fn drive(
    doc: &str,
    eval_time: Timestamp,
    options: QueryOptions,
    answers: Vec<QueryAnswer>,
) -> (Vec<QueryStep>, QueryOutcome) {
    let mut run = QueryRun::new(
        QueryDoc::from_text(doc).unwrap(),
        eval_time,
        ReadScope::single("telemetry"),
        "local",
        options,
        TextParser::shared(),
    );
    let mut answers = answers.into_iter();
    let mut asked = Vec::new();
    let mut step = run.start();
    loop {
        step = match step {
            QueryStep::Done(outcome) => {
                assert_eq!(answers.len(), 0, "answers left unused");
                return (asked, outcome);
            }
            QueryStep::Refused(refusal) => panic!("refused: {refusal:?}"),
            ask => {
                let answer = answers
                    .next()
                    .unwrap_or_else(|| panic!("no answer for {ask:?}"));
                asked.push(ask);
                run.resume(answer)
            }
        };
    }
}

fn run(replies: Vec<ReadOutcome>) -> (Vec<ReadRequest>, QueryOutcome) {
    let answers = replies.into_iter().map(QueryAnswer::Read).collect();
    let (steps, outcome) = drive(ERROR_RATE, at(15), QueryOptions::default(), answers);
    let reads = steps
        .into_iter()
        .map(|step| match step {
            QueryStep::NeedRead(read) => read,
            other => panic!("unexpected step {other:?}"),
        })
        .collect();
    (reads, outcome)
}

fn settings() -> Vec<(String, SettingValue)> {
    [
        ("max_execution_time", SettingValue::Int(30)),
        ("max_result_rows", SettingValue::Int(100_000)),
        ("result_overflow_mode", SettingValue::Str("throw".into())),
        ("max_memory_usage", SettingValue::Int(500_000_000)),
        ("max_bytes_to_read", SettingValue::Int(10_000_000_000)),
        ("readonly", SettingValue::Int(1)),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect()
}

fn read(sql: &str, filter: &[ParamValue]) -> ReadRequest {
    ReadRequest {
        sql: sql.to_string(),
        parameters: [ts(0), ts(15)]
            .iter()
            .chain(filter)
            .enumerate()
            .map(|(i, value)| (format!("p{i}"), value.clone()))
            .collect(),
        settings: settings(),
    }
}

fn errors_read() -> ReadRequest {
    read(
        ERRORS_SQL,
        &[ParamValue::str("kestrel-loom"), ParamValue::Float(17.0)],
    )
}

fn total_read() -> ReadRequest {
    read(TOTAL_SQL, &[ParamValue::str("kestrel-loom")])
}

fn count(n: i128) -> ReadOutcome {
    let row = Row::new(vec![("value".to_string(), RowValue::Int(n))]);
    ReadOutcome::Rows(vec![row])
}

fn planned(queries: &[&str]) -> Vec<PlannedRead> {
    queries
        .iter()
        .enumerate()
        .map(|(read, query)| PlannedRead {
            query: query.to_string(),
            plan: QueryPlan {
                query: query.to_string(),
                source: "raw".to_string(),
                estimated_rows: None,
                reason: Some("rollup routing is off".to_string()),
            },
            span: Span {
                start: at(0),
                end: at(15),
                lo_inc: false,
                hi_inc: true,
            },
            segments: Vec::new(),
            reads: vec![read],
            set_reads: vec![Vec::new()],
        })
        .collect()
}

fn map<const N: usize>(entries: [(&str, RowValue); N]) -> RowValue {
    RowValue::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn result(value: RowValue, planned: Vec<PlannedRead>) -> QueryOutcome {
    QueryOutcome {
        end: QueryEnd::Result {
            value,
            eval_time: at(15),
            range: None,
        },
        planned,
        widened: None,
    }
}

fn scalar(errors: f64, total: f64, error_rate: RowValue) -> QueryOutcome {
    let values = map([
        ("errors", RowValue::Float(errors)),
        ("total", RowValue::Float(total)),
        ("error_rate", error_rate),
    ]);
    let row = map([("group", RowValue::Str(String::new())), ("values", values)]);
    let rows = map([
        ("rows", RowValue::Array(vec![row])),
        ("ordered", RowValue::Bool(false)),
    ]);
    result(rows, planned(&["errors", "total"]))
}

fn page_read(having: &str, after: &[ParamValue]) -> ReadRequest {
    let sql = format!(
        "{BUSIEST_SQL}{having} ORDER BY (g0 = '') ASC, {RANKED} DESC NULLS LAST, \
         {SERVICE_KEY} ASC LIMIT 3"
    );
    let filter = [ParamValue::Float(17.0), ParamValue::str("service.name=")];
    read(&sql, &[&filter[..], after].concat())
}

fn table_rows(services: &[(&str, f64)]) -> RowValue {
    RowValue::Array(
        services
            .iter()
            .map(|(service, errors)| {
                map([
                    ("group", RowValue::Str(format!("service.name={service}"))),
                    ("values", map([("errors", RowValue::Float(*errors))])),
                ])
            })
            .collect(),
    )
}

#[test]
fn the_error_rate_divides_the_service_s_error_logs_by_all_of_its_logs() {
    let (reads, outcome) = run(vec![count(3), count(12)]);
    assert_eq!(reads, [errors_read(), total_read()]);
    assert_eq!(outcome, scalar(3.0, 12.0, RowValue::Float(0.25)));
}

#[test]
fn with_no_logs_in_the_range_both_counts_are_zero_and_the_rate_has_no_value() {
    let (reads, outcome) = run(vec![count(0), count(0)]);
    assert_eq!(reads, [errors_read(), total_read()]);
    assert_eq!(outcome, scalar(0.0, 0.0, RowValue::Null));
}

#[test]
fn a_failed_read_ends_the_run_with_its_text_and_reads_nothing_more() {
    let failure = ReadError {
        message: "synthetic failure".to_string(),
        type_name: "SyntheticError".to_string(),
    };
    let (reads, outcome) = run(vec![ReadOutcome::Failed(failure)]);
    assert_eq!(reads, [errors_read()]);
    let failed = QueryEnd::Failed("a query failed: synthetic failure".to_string());
    assert_eq!(
        outcome,
        QueryOutcome {
            end: failed,
            planned: planned(&["errors"]),
            widened: None,
        }
    );
}

#[test]
fn error_counts_per_five_minutes_merge_rollup_minutes_with_raw_edges_into_sparse_buckets() {
    let covered = Row::new(vec![
        (
            "view".to_string(),
            RowValue::Str("log_counts_1m_refresh".to_string()),
        ),
        ("covered_until".to_string(), RowValue::DateTime(at(13))),
    ]);
    let options = QueryOptions {
        rollups: Some(Routing {
            catalog: catalog_from_rows(&[], &[covered], &[]).unwrap(),
            now: at(15),
        }),
        ..QueryOptions::default()
    };
    let bucket = |minute, n| {
        Row::new(vec![
            ("b".to_string(), RowValue::DateTime(at(minute))),
            ("value".to_string(), RowValue::Int(n)),
        ])
    };
    let rows = ReadOutcome::Rows(vec![bucket(10, 2), bucket(0, 3), bucket(15, 1)]);
    let (steps, outcome) = drive(ERROR_SERIES, at(15), options, vec![QueryAnswer::Read(rows)]);
    let parameters = [(0, 1), (1, 13), (13, 15)]
        .into_iter()
        .enumerate()
        .flat_map(|(segment, (start, end))| {
            let filter = [ParamValue::str("kestrel-loom"), ParamValue::Float(17.0)];
            [ts(start), ts(end)]
                .into_iter()
                .chain(filter)
                .enumerate()
                .map(move |(i, value)| (format!("s{segment}p{i}"), value))
        })
        .collect();
    let routed = ReadRequest {
        sql: ROUTED_ERRORS_SQL.to_string(),
        parameters,
        settings: settings(),
    };
    assert_eq!(steps, [QueryStep::NeedRead(routed)]);
    let segment = |source: &str, start, end, lo_inc, hi_inc| Segment {
        source: source.to_string(),
        span: Span {
            start: at(start),
            end: at(end),
            lo_inc,
            hi_inc,
        },
    };
    let mut plans = planned(&["errors"]);
    plans[0].plan.source = "R2".to_string();
    plans[0].plan.reason = None;
    plans[0].segments = vec![
        segment("raw", 0, 1, false, false),
        segment("R2", 1, 13, true, false),
        segment("raw", 13, 15, true, true),
    ];
    let point = |minute: u32, errors: f64| {
        map([
            (
                "bucket",
                RowValue::Str(format!("2026-06-01T09:{minute:02}:00Z")),
            ),
            ("group", RowValue::Str(String::new())),
            ("value", RowValue::Float(errors)),
            ("values", map([("errors", RowValue::Float(errors))])),
        ])
    };
    let points = vec![point(0, 3.0), point(10, 2.0), point(15, 1.0)];
    assert_eq!(
        outcome,
        result(map([("points", RowValue::Array(points))]), plans)
    );
}

#[test]
fn an_event_count_adds_the_typed_rows_of_the_one_encoding_that_names_the_event() {
    let id = |first: &str| format!("{first}{}", "0".repeat(62));
    let encodings = vec![
        (id("07"), MENDED.to_string()),
        (id("2a"), SNAPPED.to_string()),
    ];
    let answers = vec![
        QueryAnswer::Reply(QueryReply::EncodingVersion(3)),
        QueryAnswer::Reply(QueryReply::Encodings(encodings)),
        QueryAnswer::Read(count(5)),
        QueryAnswer::Reply(QueryReply::EncodingVersion(3)),
    ];
    let options = QueryOptions {
        encodings: true,
        ..QueryOptions::default()
    };
    let (steps, outcome) = drive(SNAPS, at(15), options, answers);
    let event = ParamValue::str("loom.thread_snapped");
    let snaps = read(SNAPS_SQL, &[event, ts(0), ts(15), ParamValue::Int(42)]);
    assert_eq!(
        steps,
        [
            QueryStep::Need(QueryAsk::EncodingVersion),
            QueryStep::Need(QueryAsk::Encodings),
            QueryStep::NeedRead(snaps),
            QueryStep::Need(QueryAsk::EncodingVersion),
        ]
    );
    let mut plans = planned(&["snaps"]);
    plans[0].reads = vec![2];
    let row = map([
        ("group", RowValue::Str(String::new())),
        ("values", map([("snaps", RowValue::Float(5.0))])),
    ]);
    let rows = map([
        ("rows", RowValue::Array(vec![row])),
        ("ordered", RowValue::Bool(false)),
    ]);
    assert_eq!(outcome, result(rows, plans));
}

#[test]
fn selected_log_states_keep_the_binding_join_without_reading_the_attribute_map() {
    let doc = r#"{"kind":"query","version":"struct-condition/1","result":"raw","range":{"last":"1m"},
        "queries":[{"name":"A","signal":"logs","select":["attributes.struct.capture.field_states"]}]}"#;
    let event = row([
        ("id", text("event")),
        ("f0", text("")),
        ("__k0", RowValue::Int(1)),
        ("__x_EncodingId", RowValue::Int(42)),
        ("__x_StatePack", RowValue::Int(8)),
        ("__x_ts", RowValue::Int(1)),
        ("__x_seed", text("abc")),
        ("__x_position", RowValue::Int(7)),
    ]);
    let answers = vec![
        QueryAnswer::Reply(QueryReply::EncodingVersion(3)),
        QueryAnswer::Reply(QueryReply::Encodings(vec![(
            format!("2a{}", "0".repeat(62)),
            SNAPPED.into(),
        )])),
        QueryAnswer::Read(ReadOutcome::Rows(vec![])),
        QueryAnswer::Read(ReadOutcome::Rows(vec![event])),
        QueryAnswer::Reply(QueryReply::EncodingVersion(3)),
    ];
    let options = QueryOptions {
        encodings: true,
        ..QueryOptions::default()
    };
    let (steps, outcome) = drive(doc, at(15), options, answers);
    let QueryStep::NeedRead(read) = &steps[3] else {
        panic!("expected the typed log read")
    };
    assert!(read.sql.contains("INNER JOIN") && read.sql.contains("FROM obs_bindings"));
    assert!(!read.sql.contains("LogAttributes") && !read.sql.contains("mapFromArrays"));
    assert!(read.sql.contains("StatePack AS __x_StatePack"));
    assert!(read.sql.contains("EncodingId AS __x_EncodingId"));
    let fields = map([(
        "attributes.struct.capture.field_states",
        text(r#"{"thread":"truncated"}"#),
    )]);
    let locator = map([
        ("timestampNs", RowValue::Int(1)),
        ("batchSeed", text("abc")),
        ("position", RowValue::Int(7)),
    ]);
    let shown = map([
        ("id", text("event")),
        ("fields", fields),
        ("locator", locator),
    ]);
    let QueryEnd::Result { value, .. } = outcome.end else {
        panic!("expected a raw page")
    };
    assert_eq!(
        value,
        map([
            ("rows", RowValue::Array(vec![shown])),
            ("ordered", RowValue::Bool(true))
        ])
    );
}

#[test]
fn the_next_page_reads_the_first_page_s_window_after_its_last_service_and_is_the_last() {
    let service = |name: &str, n| {
        Row::new(vec![
            ("g0".to_string(), RowValue::Str(name.to_string())),
            ("value".to_string(), RowValue::Int(n)),
        ])
    };
    let first = ReadOutcome::Rows(vec![
        service("kestrel-loom", 9),
        service("heron-quay", 4),
        service("ibis-forge", 4),
    ]);
    let answers = vec![QueryAnswer::Read(first)];
    let (steps, outcome) = drive(BUSIEST, at(15), QueryOptions::default(), answers);
    assert_eq!(steps, [QueryStep::NeedRead(page_read("", &[]))]);
    let page = map([
        (
            "rows",
            table_rows(&[("kestrel-loom", 9.0), ("heron-quay", 4.0)]),
        ),
        ("ordered", RowValue::Bool(true)),
        ("truncated", RowValue::Bool(true)),
        ("nextCursor", RowValue::Str(AFTER_HERON_QUAY.to_string())),
    ]);
    assert_eq!(outcome, result(page, planned(&["errors"])));

    let next = BUSIEST.replace(
        r#""limit": 2"#,
        &format!(r#""limit": 2, "cursor": "{AFTER_HERON_QUAY}""#),
    );
    let last = ReadOutcome::Rows(vec![service("ibis-forge", 4), service("egret-mill", 1)]);
    let answers = vec![QueryAnswer::Read(last)];
    let (steps, outcome) = drive(&next, at(20), QueryOptions::default(), answers);
    let (group, errors) = ("{p4:String}", "reinterpretAsFloat64({p5:UInt64})");
    let seek = format!(
        " HAVING if(count() > 0, {SERVICE_KEY} != {group} AND ((ifNull({RANKED} < {errors}, 1)) \
         OR (ifNull({RANKED} = {errors}, 0) AND {SERVICE_KEY} > {group})), 0)"
    );
    let after = [
        ParamValue::str("service.name=heron-quay"),
        ParamValue::Int(0x4010_0000_0000_0000),
    ];
    assert_eq!(steps, [QueryStep::NeedRead(page_read(&seek, &after))]);
    let page = map([
        (
            "rows",
            table_rows(&[("ibis-forge", 4.0), ("egret-mill", 1.0)]),
        ),
        ("ordered", RowValue::Bool(true)),
    ]);
    assert_eq!(outcome, result(page, planned(&["errors"])));
}

const LOOM_TRACE: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "trace",
    "range": {"last": "15m"},
    "traceId": "4c1e9a7f0b3d5e2a8c6f1d9b7e5a3c0f"
}"#;

const TRACE_SQL: &str = "SELECT * FROM (SELECT * FROM (SELECT SpanId AS id, \
    ParentSpanId AS parent, SpanName AS name, ServiceName AS service, \
    toUnixTimestamp64Nano(Timestamp) AS ts, toFloat64(DurationMs) AS duration, \
    StatusCode AS status FROM traces \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TraceId = {p2:String}) \
    ORDER BY id ASC, cityHash64(parent, name, service, ts, duration, status) ASC LIMIT 1 BY id) \
    ORDER BY ts ASC, id ASC LIMIT 100000";

const WEAVES: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "trace_summary",
    "range": {"last": "15m"},
    "queries": [
        {"name": "weaves", "signal": "traces",
         "filter": "service.name = 'kestrel-loom'", "limit": 2}
    ]
}"#;

const IN_RANGE_SQL: &str = "SELECT TraceId AS trace, toUnixTimestamp64Nano(Timestamp) AS ts, \
    ts + toInt64(round(toFloat64(DurationMs) * 1000000)) AS finish, ParentSpanId = '' AS root, \
    SpanName AS name, ServiceName AS service, StatusCode = 'Error' AS failed FROM traces \
    WHERE Timestamp > {p3:DateTime64(9, 'UTC')} AND Timestamp <= {p4:DateTime64(9, 'UTC')}";

const MATCHING_IDS_SQL: &str = "SELECT TraceId FROM traces \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND ServiceName = {p2:String}";

const SUMMARY_SQL: &str = "trace, min(ts) AS start, max(finish) AS stop, count() AS spans, \
    countIf(failed) AS errors, arraySort(groupUniqArray(service)) AS services, \
    countIf(root) > 0 AS has_root, \
    if(has_root, argMinIf(name, (ts, name), root), argMin(name, (ts, name))) AS root_name, \
    if(has_root, argMinIf(service, (ts, name), root), argMin(service, (ts, name))) AS root_service";

const AFTER_3B7C: &str = "eyJ2IjoxLCJkIjoiYTBmMjgzNjcyNzRhN2UyM2ExNGIwNzA3MmE3ZDcyNmEiLCJ0Ijoi\
    MjAyNi0wNi0wMVQwOToxNTowMC4wMDAwMDBaIiwiayI6WzE3ODAzMDUxMjcxMjM0NTY3\
    ODldLCJyIjoiM2I3YzllMWQifQ";

const AFTER_05AA: &str = "eyJ2IjoxLCJkIjoiYTBmMjgzNjcyNzRhN2UyM2ExNGIwNzA3MmE3ZDcyNmEiLCJ0Ijoi\
    MjAyNi0wNi0wMVQwOToxNTowMC4wMDAwMDBaIiwiayI6WzE3ODAzMDQ5ODUwMDAwMDA1\
    MDBdLCJyIjoiMDVhYTdjM2UifQ";

const WEAVE_FIELDS: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "fields",
    "range": {"last": "15m"},
    "queries": [
        {"name": "weaves", "signal": "traces", "filter": "service.name = 'osprey-kiln'",
         "select": ["status", "duration"], "limit": 2}
    ]
}"#;

const WEAVE_FIELDS_SQL: &str = "SELECT k, v, count() AS c FROM (SELECT pair.1 AS k, pair.2 AS v \
    FROM traces ARRAY JOIN [tuple('0', if(isNotNull(StatusCode), \
    transform(StatusCode, ['Error', 'Ok', 'Unset'], ['error', 'ok', 'unset'], StatusCode), '')), \
    tuple('1', if(isNotNull(toFloat64(DurationMs)), if(isFinite(toFloat64(DurationMs)) \
    AND toFloat64(DurationMs) = trunc(toFloat64(DurationMs)) \
    AND abs(toFloat64(DurationMs)) < 1e15, \
    toString(toInt64(toFloat64(DurationMs))), toString(toFloat64(DurationMs))), '')), \
    tuple('', '1')] AS pair \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND ServiceName = {p2:String}) WHERE v != '' GROUP BY k, v \
    ORDER BY k ASC, c DESC, if(k IN ('1'), toFloat64OrZero(v), 0) ASC, v ASC LIMIT 3 BY k";

fn text(value: &str) -> RowValue {
    RowValue::Str(value.to_string())
}

fn row<const N: usize>(columns: [(&str, RowValue); N]) -> Row {
    Row::new(
        columns
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

fn at_nanos(minute: i128, second: i128, nanos: i128) -> i128 {
    1_780_304_400_000_000_000 + (minute * 60 + second) * 1_000_000_000 + nanos
}

fn planned_rows(query: &str, result: &str) -> Vec<PlannedRead> {
    let mut plans = planned(&[query]);
    let reason = format!("{result} results return rows, which only raw data has");
    plans[0].plan.reason = Some(reason);
    plans
}

fn summary_read(seek: &str, after: &[ParamValue]) -> ReadRequest {
    let order = "ORDER BY start DESC, trace ASC LIMIT 3";
    let sql = format!(
        "WITH in_range AS ({IN_RANGE_SQL}) SELECT {SUMMARY_SQL} FROM in_range \
         WHERE trace IN (SELECT trace FROM (SELECT trace, min(ts) AS start FROM in_range \
         WHERE trace IN ({MATCHING_IDS_SQL}) GROUP BY trace{seek} {order})) GROUP BY trace {order}"
    );
    let filter = [ParamValue::str("kestrel-loom"), ts(0), ts(15)];
    read(&sql, &[&filter[..], after].concat())
}

fn summary_row(trace: &str, start: i128, nanos: i128, spans: i128, errors: i128) -> Row {
    let services = RowValue::Array(vec![text("heron-quay"), text("kestrel-loom")]);
    row([
        ("trace", text(trace)),
        ("start", RowValue::Int(start)),
        ("stop", RowValue::Int(start + nanos)),
        ("spans", RowValue::Int(spans)),
        ("errors", RowValue::Int(errors)),
        ("services", services),
        ("has_root", RowValue::Int(1)),
        ("root_name", text("POST /weave")),
        ("root_service", text("kestrel-loom")),
    ])
}

fn summary(trace: &str, start: &str, duration: f64, spans: i128, errors: i128) -> RowValue {
    let services = RowValue::Array(vec![text("heron-quay"), text("kestrel-loom")]);
    map([
        ("traceId", text(trace)),
        ("start", text(start)),
        ("duration", RowValue::Float(duration)),
        ("rootName", text("POST /weave")),
        ("rootService", text("kestrel-loom")),
        ("hasRoot", RowValue::Bool(true)),
        ("spans", RowValue::Int(spans)),
        ("errors", RowValue::Int(errors)),
        ("services", services),
    ])
}

#[test]
fn a_trace_lists_each_span_under_its_parent_ties_by_id_and_an_orphan_as_a_later_root() {
    let read_order = [
        ("7a", "", "weave", "loom", 0, 120.5, "Ok"),
        ("4f", "9b", "query", "mill", 8_000_100, 19.0, "Ok"),
        ("4a", "9b", "fetch", "mill", 8_000_999, 2.25, "Ok"),
        ("9b", "7a", "spool", "quay", 12_345_678, 38.25, "Unset"),
        ("2c", "ff", "ack", "forge", 15_000_000, 0.75, "Unset"),
        ("3d", "7a", "dye", "forge", 20_000_000, 61.0, "Error"),
        ("3e", "7a", "publish", "loom", 20_000_000, 7.125, "Ok"),
        ("5a", "3d", "mix", "forge", 25_000_000, 4.5, "Error"),
    ];
    let rows = read_order.map(|(id, parent, name, service, nanos, duration, status)| {
        row([
            ("id", text(id)),
            ("parent", text(parent)),
            ("name", text(name)),
            ("service", text(service)),
            ("ts", RowValue::Int(at_nanos(5, 0, nanos))),
            ("duration", RowValue::Float(duration)),
            ("status", text(status)),
        ])
    });
    let answers = vec![QueryAnswer::Read(ReadOutcome::Rows(rows.to_vec()))];
    let (steps, outcome) = drive(LOOM_TRACE, at(15), QueryOptions::default(), answers);
    let trace_id = ParamValue::str("4c1e9a7f0b3d5e2a8c6f1d9b7e5a3c0f");
    assert_eq!(steps, [QueryStep::NeedRead(read(TRACE_SQL, &[trace_id]))]);
    let tree_order = [
        ("7a", "", "weave", "loom", "000000", 120.5, "ok"),
        ("9b", "7a", "spool", "quay", "012345", 38.25, "unset"),
        ("4f", "9b", "query", "mill", "008000", 19.0, "ok"),
        ("4a", "9b", "fetch", "mill", "008000", 2.25, "ok"),
        ("3d", "7a", "dye", "forge", "020000", 61.0, "error"),
        ("5a", "3d", "mix", "forge", "025000", 4.5, "error"),
        ("3e", "7a", "publish", "loom", "020000", 7.125, "ok"),
        ("2c", "ff", "ack", "forge", "015000", 0.75, "unset"),
    ];
    let spans = tree_order.map(|(id, parent, name, service, micros, duration, status)| {
        map([
            ("id", text(id)),
            ("parent", text(parent)),
            ("name", text(name)),
            ("service", text(service)),
            ("start", text(&format!("2026-06-01T09:05:00.{micros}Z"))),
            ("duration", RowValue::Float(duration)),
            ("status", text(status)),
        ])
    });
    let value = map([("spans", RowValue::Array(spans.to_vec()))]);
    assert_eq!(outcome, result(value, planned_rows("trace", "trace")));
}

#[test]
fn trace_summaries_page_newest_first_past_a_tie_in_the_first_page_s_window_to_the_last() {
    let (tied, older) = (at_nanos(12, 7, 123_456_789), at_nanos(9, 45, 500));
    let rows = [
        summary_row("e1f04c2a", at_nanos(14, 30, 25_000_000), 84_250_000, 9, 0),
        summary_row("3b7c9e1d", tied, 2_500_250, 14, 2),
        summary_row("9d2e4f6a", tied, 61_000_000, 3, 1),
        summary_row("05aa7c3e", older, 1_500_000, 2, 0),
        summary_row("77c4b2e0", at_nanos(3, 0, 0), 300_000_000, 5, 0),
        summary_row("a8e6d4c2", at_nanos(0, 30, 500_000_000), 4_250_000, 4, 0),
    ];
    let shown = [
        summary("e1f04c2a", "2026-06-01T09:14:30.025000Z", 84.25, 9, 0),
        summary("3b7c9e1d", "2026-06-01T09:12:07.123456Z", 2.50025, 14, 2),
        summary("9d2e4f6a", "2026-06-01T09:12:07.123456Z", 61.0, 3, 1),
        summary("05aa7c3e", "2026-06-01T09:09:45.000000Z", 1.5, 2, 0),
        summary("77c4b2e0", "2026-06-01T09:03:00.000000Z", 300.0, 5, 0),
        summary("a8e6d4c2", "2026-06-01T09:00:30.500000Z", 4.25, 4, 0),
    ];
    let page = |doc: &str, minute: u32, rows: &[Row]| {
        let answers = vec![QueryAnswer::Read(ReadOutcome::Rows(rows.to_vec()))];
        drive(doc, at(minute), QueryOptions::default(), answers)
    };
    let continued = |cursor: &str| {
        WEAVES.replace(
            r#""limit": 2"#,
            &format!(r#""limit": 2, "cursor": "{cursor}""#),
        )
    };
    let seek = " HAVING start < {p5:Int64} OR (start = {p5:Int64} AND trace > {p6:String})";
    let plans = planned_rows("weaves", "trace_summary");

    let (steps, outcome) = page(WEAVES, 15, &rows[..3]);
    assert_eq!(steps, [QueryStep::NeedRead(summary_read("", &[]))]);
    let first = map([
        ("traces", RowValue::Array(shown[..2].to_vec())),
        ("truncated", RowValue::Bool(true)),
        ("nextCursor", text(AFTER_3B7C)),
    ]);
    assert_eq!(outcome, result(first, plans.clone()));

    let (steps, outcome) = page(&continued(AFTER_3B7C), 20, &rows[2..5]);
    let cursor = [ParamValue::Int(tied), ParamValue::str("3b7c9e1d")];
    assert_eq!(steps, [QueryStep::NeedRead(summary_read(seek, &cursor))]);
    let second = map([
        ("traces", RowValue::Array(shown[2..4].to_vec())),
        ("truncated", RowValue::Bool(true)),
        ("nextCursor", text(AFTER_05AA)),
    ]);
    assert_eq!(outcome, result(second, plans.clone()));

    let (steps, outcome) = page(&continued(AFTER_05AA), 30, &rows[4..]);
    let cursor = [ParamValue::Int(older), ParamValue::str("05aa7c3e")];
    assert_eq!(steps, [QueryStep::NeedRead(summary_read(seek, &cursor))]);
    let last = map([("traces", RowValue::Array(shown[4..].to_vec()))]);
    assert_eq!(outcome, result(last, plans));
}

#[test]
fn a_field_selection_counts_values_among_the_matched_spans_and_names_the_field_with_more() {
    let pairs = [
        ("", "1", 48),
        ("0", "ok", 31),
        ("0", "error", 12),
        ("0", "unset", 5),
        ("1", "7.5", 24),
        ("1", "12", 24),
    ]
    .map(|(k, v, c)| row([("k", text(k)), ("v", text(v)), ("c", RowValue::Int(c))]));
    let answers = vec![QueryAnswer::Read(ReadOutcome::Rows(pairs.to_vec()))];
    let (steps, outcome) = drive(WEAVE_FIELDS, at(15), QueryOptions::default(), answers);
    let mut fields_read = read(WEAVE_FIELDS_SQL, &[ParamValue::str("osprey-kiln")]);
    let spill = [
        ("max_bytes_before_external_group_by", 200_000_000),
        ("max_bytes_before_external_sort", 100_000_000),
        ("max_bytes_ratio_before_external_sort", 0),
        ("collect_hash_table_stats_during_aggregation", 0),
    ]
    .map(|(name, value)| (name.to_string(), SettingValue::Int(value)));
    fields_read.settings = [&spill[..], &settings()].concat();
    assert_eq!(steps, [QueryStep::NeedRead(fields_read)]);
    let listed = |value: &str, count: i128, share: f64| {
        map([
            ("value", text(value)),
            ("count", RowValue::Int(count)),
            ("share", RowValue::Float(share)),
        ])
    };
    let fields = map([
        ("status", RowValue::Array(vec![text("ok"), text("error")])),
        ("duration", RowValue::Array(vec![text("7.5"), text("12")])),
    ]);
    let status = vec![listed("ok", 31, 0.6458), listed("error", 12, 0.25)];
    let duration = vec![listed("7.5", 24, 0.5), listed("12", 24, 0.5)];
    let value = map([
        ("fields", fields),
        ("matched", RowValue::Int(48)),
        (
            "top",
            map([
                ("status", RowValue::Array(status)),
                ("duration", RowValue::Array(duration)),
            ]),
        ),
        ("truncated", RowValue::Bool(true)),
        ("truncatedFields", RowValue::Array(vec![text("status")])),
    ]);
    assert_eq!(outcome, result(value, planned_rows("weaves", "fields")));
}

const SLOWEST: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "raw",
    "range": {"last": "15m"},
    "queries": [
        {"name": "slowest", "signal": "traces", "filter": "service.name = 'plover-gate'",
         "select": ["trace_id", "span.name", "duration"],
         "order": [{"by": "duration", "direction": "desc"}], "limit": 2}
    ]
}"#;

const SLOWEST_SQL: &str = "SELECT SpanId AS id, TraceId AS f0, SpanName AS f1, \
    toFloat64(DurationMs) AS f2, toFloat64(DurationMs) AS __k0, TraceId AS __tie FROM traces \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND ServiceName = {p2:String}";

const AFTER_2B8E: &str = "eyJ2IjoxLCJkIjoiMDRmMWZkYzUxNDIxNmFlMWVhZjZkNTI2ZDU0NmJkYzkiLCJ0Ijoi\
    MjAyNi0wNi0wMVQwOToxNTowMC4wMDAwMDBaIiwiayI6WzMwMDAwLjBdLCJyIjoiMmI4\
    ZTRmMWEiLCJlIjoiYzRkMjBlN2IifQ";

const AFTER_5D0C: &str = "eyJ2IjoxLCJkIjoiMDRmMWZkYzUxNDIxNmFlMWVhZjZkNTI2ZDU0NmJkYzkiLCJ0Ijoi\
    MjAyNi0wNi0wMVQwOToxNTowMC4wMDAwMDBaIiwiayI6WzMwMDAwLjBdLCJyIjoiNWQw\
    YzdhM2UiLCJlIjoiMWI3ZTljMmQifQ";

#[test]
fn slowest_raw_spans_page_past_timeout_ties_by_span_id_then_trace_id_to_the_last() {
    let spans = [
        ("7f3a91c2", "aa01c3e5", "settle batch", 45_000.5),
        ("2b8e4f1a", "c4d20e7b", "charge card", 30_000.0),
        ("2b8e4f1a", "e9f1a2b3", "charge card", 30_000.0),
        ("5d0c7a3e", "1b7e9c2d", "notify buyer", 30_000.0),
        ("0e6b2d8f", "77aa4c1e", "price quote", 12.25),
        ("9a4c6e1b", "3c5e7a9f", "load cart", 3.5),
    ];
    let rows = spans.map(|(id, trace, name, duration)| {
        row([
            ("id", text(id)),
            ("f0", text(trace)),
            ("f1", text(name)),
            ("f2", RowValue::Float(duration)),
            ("__k0", RowValue::Float(duration)),
            ("__tie", text(trace)),
        ])
    });
    let shown = spans.map(|(id, trace, name, duration)| {
        let fields = map([
            ("trace_id", text(trace)),
            ("span.name", text(name)),
            ("duration", RowValue::Float(duration)),
        ]);
        map([("id", text(id)), ("fields", fields)])
    });
    let page = |doc: &str, minute: u32, rows: &[Row]| {
        let answers = vec![QueryAnswer::Read(ReadOutcome::Rows(rows.to_vec()))];
        drive(doc, at(minute), QueryOptions::default(), answers)
    };
    let continued = |cursor: &str| {
        SLOWEST.replace(
            r#""limit": 2"#,
            &format!(r#""limit": 2, "cursor": "{cursor}""#),
        )
    };
    let (duration, bits) = ("toFloat64(DurationMs)", "reinterpretAsFloat64({p3:UInt64})");
    let (span_id, trace_id) = ("{p4:String}", "{p5:String}");
    let seek = format!(
        " AND (({duration} < {bits}) OR ({duration} = {bits} AND SpanId > {span_id}) \
         OR ({duration} = {bits} AND SpanId = {span_id} AND TraceId > {trace_id}))"
    );
    let slowest_read = |seek: &str, cursor: &[ParamValue]| {
        let order = "ORDER BY toFloat64(DurationMs) DESC, id ASC, __tie ASC LIMIT 3";
        let filter = [&[ParamValue::str("plover-gate")][..], cursor].concat();
        read(&format!("{SLOWEST_SQL}{seek} {order}"), &filter)
    };
    let after = |span: &str, trace: &str| {
        let timeout = ParamValue::Int(0x40DD_4C00_0000_0000);
        let cursor = [timeout, ParamValue::str(span), ParamValue::str(trace)];
        slowest_read(&seek, &cursor)
    };
    let plans = planned_rows("slowest", "raw");

    let (steps, outcome) = page(SLOWEST, 15, &rows[..3]);
    assert_eq!(steps, [QueryStep::NeedRead(slowest_read("", &[]))]);
    let first = map([
        ("rows", RowValue::Array(shown[..2].to_vec())),
        ("ordered", RowValue::Bool(true)),
        ("truncated", RowValue::Bool(true)),
        ("nextCursor", text(AFTER_2B8E)),
    ]);
    assert_eq!(outcome, result(first, plans.clone()));

    let (steps, outcome) = page(&continued(AFTER_2B8E), 20, &rows[2..5]);
    assert_eq!(steps, [QueryStep::NeedRead(after("2b8e4f1a", "c4d20e7b"))]);
    let second = map([
        ("rows", RowValue::Array(shown[2..4].to_vec())),
        ("ordered", RowValue::Bool(true)),
        ("truncated", RowValue::Bool(true)),
        ("nextCursor", text(AFTER_5D0C)),
    ]);
    assert_eq!(outcome, result(second, plans.clone()));

    let (steps, outcome) = page(&continued(AFTER_5D0C), 30, &rows[4..]);
    assert_eq!(steps, [QueryStep::NeedRead(after("5d0c7a3e", "1b7e9c2d"))]);
    let last = map([
        ("rows", RowValue::Array(shown[4..].to_vec())),
        ("ordered", RowValue::Bool(true)),
    ]);
    assert_eq!(outcome, result(last, plans));
}

const DURATION_BUCKETS: &str = r#"{
    "kind": "query",
    "version": "struct-condition/1",
    "result": "distribution",
    "range": {"last": "15m"},
    "field": "duration",
    "buckets": 4,
    "queries": [
        {"name": "checkout", "signal": "traces", "filter": "service.name = 'tern-weir'"}
    ]
}"#;

const DURATION_VALUES_SQL: &str = "SELECT toFloat64(DurationMs) AS v FROM traces \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND ServiceName = {p2:String} AND isNotNull(toFloat64(DurationMs))";

#[test]
fn checkout_durations_fill_equal_width_buckets_listing_the_empty_one_and_the_maximum_last() {
    let bucketed = |i: i128, c: i128| {
        row([
            ("i", RowValue::Int(i)),
            ("c", RowValue::Int(c)),
            ("lo", RowValue::Float(1.25)),
            ("hi", RowValue::Float(41.25)),
        ])
    };
    let rows = vec![bucketed(3, 2), bucketed(0, 4), bucketed(1, 2)];
    let answers = vec![QueryAnswer::Read(ReadOutcome::Rows(rows))];
    let (steps, outcome) = drive(DURATION_BUCKETS, at(15), QueryOptions::default(), answers);
    let sql = format!(
        "WITH (SELECT tuple(min(v), max(v)) FROM ({DURATION_VALUES_SQL})) AS lohi \
         SELECT if(lohi.2 = lohi.1, 0, least(toUInt64(floor((v - lohi.1) / \
         ((lohi.2 - lohi.1) / 4))), 3)) AS i, count() AS c, any(lohi.1) AS lo, \
         any(lohi.2) AS hi FROM ({DURATION_VALUES_SQL}) GROUP BY i"
    );
    let service = ParamValue::str("tern-weir");
    assert_eq!(steps, [QueryStep::NeedRead(read(&sql, &[service]))]);
    let bucket = |lower: f64, upper: f64, count: i128| {
        map([
            ("lower", RowValue::Float(lower)),
            ("upper", RowValue::Float(upper)),
            ("count", RowValue::Int(count)),
        ])
    };
    let buckets = vec![
        bucket(1.25, 11.25, 4),
        bucket(11.25, 21.25, 2),
        bucket(21.25, 31.25, 0),
        bucket(31.25, 41.25, 2),
    ];
    let value = map([("buckets", RowValue::Array(buckets))]);
    let plans = planned_rows("checkout", "distribution");
    assert_eq!(outcome, result(value, plans));
}

const DECLINES: &str = r#"{
    "kind": "monitor",
    "version": "struct-condition/1",
    "window": "5m",
    "queries": [
        {"name": "declines", "signal": "logs", "aggregation": "count()",
         "filter": "log.event_name = 'payment.declined'", "groupBy": ["service.name"]}
    ],
    "detect": {"kind": "threshold", "on": "declines", "op": ">", "value": 10}
}"#;

const DECLINES_SQL: &str = "SELECT ServiceName AS g0, count() AS value FROM logs \
    WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND Timestamp <= {p1:DateTime64(9, 'UTC')} \
    AND TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')}) \
    AND TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')}) \
    AND EventName = {p2:String} GROUP BY g0";

#[test]
fn a_threshold_monitor_breaches_only_the_service_above_its_limit_and_drops_the_unnamed_group() {
    use struct_ql::{
        ConditionResult, EvaluateOptions, Evaluation, GroupEvidence, GroupResult, LeafEvidence,
        Monitor, Step,
    };
    let mut evaluation = Evaluation::new(
        Monitor::from_text(DECLINES).unwrap(),
        at(15),
        ReadScope::single("telemetry"),
        EvaluateOptions::default(),
        TextParser::shared(),
    );
    let mut capped = settings();
    capped[1] = ("max_result_rows".to_string(), SettingValue::Int(5_000));
    let declines = ReadRequest {
        sql: DECLINES_SQL.to_string(),
        parameters: [ts(10), ts(15), ParamValue::str("payment.declined")]
            .into_iter()
            .enumerate()
            .map(|(i, value)| (format!("p{i}"), value))
            .collect(),
        settings: capped,
    };
    assert_eq!(evaluation.start(), Step::NeedRead(declines));
    let service = |name: &str, n: i128| row([("g0", text(name)), ("value", RowValue::Int(n))]);
    let rows = vec![
        service("skua-dock", 11),
        service("", 37),
        service("petrel-mint", 10),
        service("wren-yard", 3),
    ];
    let group = |name: &str, n: f64, breach: bool| GroupResult {
        key: format!("service.name={name}"),
        labels: vec![("service.name".to_string(), name.to_string())],
        value: Some(n),
        breach,
        missing: false,
        leaves: None,
        evidence: Some(GroupEvidence {
            leaves: vec![LeafEvidence {
                kind: "threshold".to_string(),
                on: "declines".to_string(),
                value: Some(n),
                fires: breach,
                op: Some(">".to_string()),
                limit: Some(10.0),
                ..LeafEvidence::default()
            }],
            operands: vec![("declines".to_string(), Some(n))],
            breaching: None,
            considered: None,
            min_share: None,
            worst: Vec::new(),
        }),
    };
    let decided = ConditionResult {
        eval_time: at(15),
        groups: vec![
            group("petrel-mint", 10.0, false),
            group("skua-dock", 11.0, true),
            group("wren-yard", 3.0, false),
        ],
        notes: Vec::new(),
        plans: vec![QueryPlan {
            query: "declines".to_string(),
            source: "raw".to_string(),
            estimated_rows: None,
            reason: Some("rollup routing is off".to_string()),
        }],
        error: None,
        ungrouped: Vec::new(),
        new_rows: None,
    };
    let done = evaluation.resume(ReadOutcome::Rows(rows));
    assert_eq!(done, Step::Done(decided));
}

const MISNAMED_ON: &str = r#"{
    "kind": "monitor",
    "version": "struct-condition/1",
    "window": "10m",
    "queries": [
        {"name": "timeouts", "signal": "logs", "aggregation": "count()",
         "filter": "severity_text = 'ERROR'"}
    ],
    "detect": {"kind": "threshold", "on": "timeout", "op": ">=", "value": 3}
}"#;

#[test]
fn a_monitor_whose_threshold_names_no_query_is_refused_by_the_parser_before_any_read() {
    use struct_ql::contract::DocumentError;
    use struct_ql::Monitor;
    let rejected = DocumentError {
        path: "detect.on".to_string(),
        problem: "'timeout' is not a query, trace operator or formula name; \
                  set `on` to the name whose value is compared"
            .to_string(),
    };
    assert_eq!(Monitor::from_text(MISNAMED_ON), Err(rejected));
}

#[test]
fn late_arrival_probe_splits_dirty_minutes_caches_per_signal_and_falls_back_on_failure() {
    use struct_ql::estimate::{MonitorStatementOptions, MonitorStatements, MonitorStep};
    use struct_ql::rollups::catalog_from_rows_with_cutovers;
    use struct_ql::Monitor;

    let row = |cols: &[(&str, RowValue)]| {
        Row::new(
            cols.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    };
    let refreshes = vec![
        row(&[
            ("view", RowValue::Str("span_metrics_1m_refresh".into())),
            ("covered_until", RowValue::DateTime(at(13))),
            ("last_success_time", RowValue::DateTime(at(13))),
        ]),
        row(&[
            ("view", RowValue::Str("span_metrics_1m_sweep".into())),
            ("covered_until", RowValue::Null),
            ("last_success_time", RowValue::DateTime(at(5))),
        ]),
    ];
    let changes = vec![row(&[
        ("RollupFamily", RowValue::Str("span_metrics".into())),
        (
            "Dimension",
            RowValue::Str("struct.capture.completion".into()),
        ),
        ("Since", RowValue::DateTime(at(0))),
    ])];
    let cutovers = vec![row(&[
        ("RawTable", RowValue::Str("otel_traces".into())),
        ("Since", RowValue::DateTime(at(0))),
    ])];
    let catalog = catalog_from_rows_with_cutovers(&[], &refreshes, &changes, &cutovers).unwrap();

    // Two trace queries over the same span: probe runs ONCE, splits dirty minute 09:07 to raw,
    // and keeps clean minutes on R1.
    let two_queries = r#"{
        "version": "struct-condition/1", "kind": "query",
        "range": {"last": "15m"}, "result": "scalar",
        "output": ["A", "B"],
        "queries": [
            {"name": "A", "signal": "traces", "filter": "service.name = 'svc-a'", "aggregation": "count()"},
            {"name": "B", "signal": "traces", "filter": "service.name = 'svc-b'", "aggregation": "count()"}
        ]
    }"#;
    let probe_rows = ReadOutcome::Rows(vec![row(&[
        ("minute", RowValue::DateTime(at(7))),
        ("latest", RowValue::DateTime(at(12))),
    ])]);
    let count_rows = |n| ReadOutcome::Rows(vec![row(&[("value", RowValue::Int(n))])]);
    let opts = || QueryOptions {
        rollups: Some(Routing {
            catalog: catalog.clone(),
            now: at(15),
        }),
        ..QueryOptions::default()
    };
    let (steps, outcome) = drive(
        two_queries,
        at(15),
        opts(),
        vec![
            QueryAnswer::Read(probe_rows),
            QueryAnswer::Read(count_rows(45)),
            QueryAnswer::Read(count_rows(150)),
        ],
    );
    assert_eq!(steps.len(), 3, "1 cached probe + 2 data reads");
    match &steps[0] {
        QueryStep::NeedRead(req) => assert!(req.sql.contains("FROM traces_ingested_at")),
        other => panic!("expected probe read, got {other:?}"),
    }
    assert_eq!(outcome.planned.len(), 2);
    for planned in &outcome.planned {
        assert_eq!(planned.plan.source, "R1");
        assert_eq!(
            planned
                .segments
                .iter()
                .map(|s| s.source.as_str())
                .collect::<Vec<_>>(),
            vec!["raw", "R1", "raw", "R1", "raw"]
        );
    }

    // resource.service.name routes directly to raw and does NOT run the late-arrival probe.
    let res_query = r#"{
        "version": "struct-condition/1", "kind": "query",
        "range": {"last": "15m"}, "result": "scalar",
        "queries": [
            {"name": "A", "signal": "traces", "filter": "resource.service.name = 'svc-a'", "aggregation": "count()"}
        ]
    }"#;
    let (steps, outcome) = drive(
        res_query,
        at(15),
        opts(),
        vec![QueryAnswer::Read(count_rows(45))],
    );
    assert_eq!(steps.len(), 1);
    match &steps[0] {
        QueryStep::NeedRead(req) => assert!(req.sql.contains("FROM traces WHERE")),
        other => panic!("expected direct raw read, got {other:?}"),
    }
    assert_eq!(outcome.planned[0].plan.source, "raw");

    // A failed probe falls back to raw rows and still answers the query.
    let probe_err = ReadOutcome::Failed(ReadError {
        message: "Code: 159. Timeout exceeded".into(),
        type_name: "DatabaseError".into(),
    });
    let (steps, outcome) = drive(
        two_queries,
        at(15),
        opts(),
        vec![
            QueryAnswer::Read(probe_err),
            QueryAnswer::Read(count_rows(45)),
            QueryAnswer::Read(count_rows(150)),
        ],
    );
    assert_eq!(
        steps.len(),
        3,
        "1 failed probe (cached) + 2 raw fallback reads"
    );
    for planned in &outcome.planned {
        assert_eq!(planned.plan.source, "raw");
        assert!(planned
            .plan
            .reason
            .as_deref()
            .unwrap()
            .contains("late-row probe failed"));
    }

    // Save-time estimates skip the late-arrival probe.
    let mon = Monitor::from_text(
        r#"{"kind": "monitor", "window": "15m",
            "queries": [{"name": "A", "signal": "traces", "filter": "service.name = 'svc-a'", "aggregation": "count()"}],
            "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}}"#,
    )
    .unwrap();
    let mut est = MonitorStatements::new(
        mon,
        at(15),
        MonitorStatementOptions {
            scope: ReadScope::single("telemetry"),
            rollups: Some(Routing {
                catalog,
                now: at(15),
            }),
            named_sets: Default::default(),
        },
        TextParser::shared(),
    );
    match est.start() {
        MonitorStep::Done(stmts) => {
            assert!(stmts[0].1.as_ref().unwrap().sql.contains("span_metrics_1m"));
        }
        other => panic!("estimate should not probe late arrivals, got {other:?}"),
    }

    // 90-day query: both >32 dirty recent segments AND probe failure preserve historical R3!
    let t = |s: &str| Timestamp::parse_iso(s).unwrap();
    let now90 = t("2027-04-02T11:10:40Z");
    let refs90 = vec![
        row(&[
            ("view", RowValue::Str("span_metrics_1m_refresh".into())),
            (
                "covered_until",
                RowValue::DateTime(t("2027-04-02T11:10:00Z")),
            ),
            (
                "last_success_time",
                RowValue::DateTime(t("2027-04-02T11:10:30Z")),
            ),
        ]),
        row(&[
            ("view", RowValue::Str("span_metrics_1m_sweep".into())),
            ("covered_until", RowValue::Null),
            (
                "last_success_time",
                RowValue::DateTime(t("2027-04-02T11:05:00Z")),
            ),
        ]),
        row(&[
            ("view", RowValue::Str("span_metrics_1h_refresh".into())),
            (
                "covered_until",
                RowValue::DateTime(t("2027-04-02T10:00:00Z")),
            ),
            (
                "last_success_time",
                RowValue::DateTime(t("2027-04-02T10:15:00Z")),
            ),
        ]),
    ];
    let changes90 = vec![row(&[
        ("RollupFamily", RowValue::Str("span_metrics".into())),
        (
            "Dimension",
            RowValue::Str("struct.capture.completion".into()),
        ),
        ("Since", RowValue::DateTime(t("2026-01-01T00:00:00Z"))),
    ])];
    let cutovers90 = vec![row(&[
        ("RawTable", RowValue::Str("otel_traces".into())),
        ("Since", RowValue::DateTime(t("2026-01-01T00:00:00Z"))),
    ])];
    let cat90 = catalog_from_rows_with_cutovers(&[], &refs90, &changes90, &cutovers90).unwrap();
    let q90 = r#"{
        "version": "struct-condition/1", "kind": "query",
        "range": {"start": "2027-01-02T00:00:00Z", "end": "2027-04-02T11:10:00Z"},
        "result": "scalar",
        "queries": [{"name": "A", "signal": "traces", "filter": "service.name = 'svc'", "aggregation": "count()"}]
    }"#;
    let opts90 = || QueryOptions {
        rollups: Some(Routing {
            catalog: cat90.clone(),
            now: now90,
        }),
        ..QueryOptions::default()
    };
    let dirty_18: Vec<Row> = (0..18)
        .map(|i| {
            let m = Timestamp::from_unix_micros(
                t("2027-04-02T10:01:00Z").unix_micros() + i * 2 * 60 * 1_000_000,
            )
            .unwrap();
            row(&[
                ("minute", RowValue::DateTime(m)),
                ("latest", RowValue::DateTime(t("2027-04-02T11:10:20Z"))),
            ])
        })
        .collect();
    for probe_ans in [
        ReadOutcome::Rows(dirty_18),
        ReadOutcome::Failed(ReadError {
            message: "Code: 159. Timeout exceeded".into(),
            type_name: "DatabaseError".into(),
        }),
    ] {
        let (steps, outcome) = drive(
            q90,
            now90,
            opts90(),
            vec![
                QueryAnswer::Read(probe_ans),
                QueryAnswer::Read(count_rows(999)),
            ],
        );
        assert_eq!(steps.len(), 2);
        match &steps[1] {
            QueryStep::NeedRead(req) => {
                assert!(req.sql.contains("FROM span_metrics_1h"), "{}", req.sql);
                assert!(req.sql.contains("FROM traces"), "{}", req.sql);
            }
            other => panic!("expected split R3+raw read, got {other:?}"),
        }
        assert_eq!(outcome.planned[0].plan.source, "R3");
        assert_eq!(outcome.planned[0].segments[0].source, "R3");
        assert_eq!(
            outcome.planned[0].segments[0].span.start,
            t("2027-01-02T00:00:00Z")
        );
    }
}
