use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use struct_ql::compile::runner::query_error;
use struct_ql::{ReadError, ReadRequest, SettingValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::admission::Admission;
use super::budget::CheckBudget;
use super::failure::{self, CantCheckCause, FailureClass};
use super::native::{self, python_decimal_str, python_ipv6, ColumnType};
use super::request::{self, ClientSettings};
use super::{client_settings, scoped_read_settings, Login, Reader, Settings};
use crate::fakes::logs::{Capture, Line};

mod support;
use support::{http, local_reader, local_settings, read_request, serve};

fn values(rows: u8) -> Vec<u8> {
    let mut bytes = vec![1, 0, 2, 255, 255, 255, 255, 0, 1, rows, 5];
    bytes.extend_from_slice(b"value");
    bytes.push(6);
    bytes.extend_from_slice(b"UInt64");
    for value in 0..rows {
        bytes.extend_from_slice(&u64::from(value).to_le_bytes());
    }
    bytes
}

#[test]
fn a_type_struct_ql_has_no_value_for_fails_the_read_by_name() {
    assert_eq!(
        ColumnType::parse("FixedString(16)").unwrap(),
        ColumnType::Unsupported("FixedString(16)".into())
    );
    assert_eq!(
        ColumnType::parse("AggregateFunction(quantiles(0.5, 0.9), Float64)").unwrap(),
        ColumnType::Unsupported("AggregateFunction(quantiles(0.5, 0.9), Float64)".into())
    );
    assert_eq!(
        ColumnType::parse("Date").unwrap(),
        ColumnType::Unsupported("Date".into())
    );
    let mut body = vec![1, 0, 2, 0xff, 0xff, 0xff, 0xff, 0, 1, 1, 1, b'd', 4];
    body.extend_from_slice(b"Date");
    body.extend_from_slice(&[0x10, 0x27]);
    let error = native::decode(&body, true).unwrap_err();
    assert!(error.0.contains("a Date column"), "{error}");
}

#[test]
fn type_names_parse_as_clickhouse_writes_them() {
    assert_eq!(
        ColumnType::parse("Tuple(a UInt8, `b c` LowCardinality(String), String Float64)").unwrap(),
        ColumnType::Tuple {
            elements: vec![
                ColumnType::Int {
                    bytes: 1,
                    signed: false
                },
                ColumnType::LowCardinality(Box::new(ColumnType::String)),
                ColumnType::Float64,
            ],
            names: Some(vec!["a".into(), "b c".into(), "String".into()]),
        }
    );
    assert_eq!(
        ColumnType::parse("Enum8('it\\'s' = -1, 'b' = 2)").unwrap(),
        ColumnType::Enum {
            bytes: 1,
            names: vec![(-1, "it's".into()), (2, "b".into())]
        }
    );
    assert_eq!(
        ColumnType::parse("SimpleAggregateFunction(anyLast, Nullable(Float64))").unwrap(),
        ColumnType::Nullable(Box::new(ColumnType::Float64))
    );
    assert_eq!(
        ColumnType::parse("DateTime64(9, 'UTC')").unwrap(),
        ColumnType::DateTime64 { scale: 9 }
    );
    assert_eq!(
        ColumnType::parse("Map(LowCardinality(String), Array(Tuple(Float64, UInt64)))").unwrap(),
        ColumnType::Map(
            Box::new(ColumnType::LowCardinality(Box::new(ColumnType::String))),
            Box::new(ColumnType::Array(Box::new(ColumnType::Tuple {
                elements: vec![
                    ColumnType::Float64,
                    ColumnType::Int {
                        bytes: 8,
                        signed: false
                    }
                ],
                names: None
            })))
        )
    );
    assert!(ColumnType::parse("Array(").is_err());
    let deep = format!("{}UInt8{}", "Array(".repeat(40), ")".repeat(40));
    assert!(ColumnType::parse(&deep).is_err());
}

#[test]
fn a_truncated_or_garbled_answer_is_an_error_never_a_panic() {
    let body = values(7);
    for cut in 0..body.len() {
        let result = native::decode(&body[..cut], true);
        if cut > 0 {
            assert!(result.is_err(), "a cut at {cut} decoded");
        }
    }
    let mut garbled = body.clone();
    for i in (0..garbled.len()).step_by(7) {
        garbled[i] = garbled[i].wrapping_mul(31).wrapping_add(7);
        let _ = native::decode(&garbled, true);
    }
}

#[test]
fn decimals_and_addresses_print_as_python_prints_them() {
    assert_eq!(python_decimal_str(false, "150", -2), "1.50");
    assert_eq!(python_decimal_str(false, "0", -4), "0.0000");
    assert_eq!(python_decimal_str(false, "100", -9), "1.00E-7");
    assert_eq!(python_decimal_str(true, "1000000", -12), "-0.000001000000");
    assert_eq!(python_decimal_str(false, "42", 0), "42");
    assert_eq!(python_decimal_str(false, "5", -7), "5E-7");
    assert_eq!(python_ipv6(&[0; 16]), "::");
    let mut mapped = [0u8; 16];
    mapped[10] = 0xff;
    mapped[11] = 0xff;
    mapped[12..].copy_from_slice(&[1, 2, 3, 4]);
    assert_eq!(python_ipv6(&mapped), "::ffff:102:304");
    let mut one_zero = [0u8; 16];
    for (i, byte) in one_zero.iter_mut().enumerate() {
        *byte = if (4..6).contains(&i) { 0 } else { 1 };
    }
    assert_eq!(python_ipv6(&one_zero), "101:101:0:101:101:101:101:101");
}

#[test]
fn an_attribute_aggregate_defaults_to_smaller_blocks_before_the_query_id() {
    let time_first = "SELECT count() AS value FROM logs WHERE Timestamp > {p0:DateTime64(9, 'UTC')} AND LogAttributes['tier'] = {p1:String}";
    let span_first = "SELECT quantileExactOrNull(0.99)(n) AS value FROM (SELECT Duration AS n FROM traces WHERE SpanName = {p2:String} AND Timestamp > {p0:DateTime64(9, 'UTC')} AND SpanAttributes['tier'] = {p1:String} UNION ALL SELECT Duration AS n FROM obs_spans WHERE EncodingId = {p3:UInt64} AND Timestamp > {p0:DateTime64(9, 'UTC')})";
    let client = ClientSettings::python_defaults();
    for (sql, settings, want) in [
        (time_first, vec![], "8192"),
        (
            time_first,
            vec![("max_block_size".into(), "1024".into())],
            "1024",
        ),
        (span_first, vec![], "4096"),
        (
            span_first,
            vec![("max_block_size".into(), "1024".into())],
            "1024",
        ),
    ] {
        let sent = request::build(&client, "default", sql, &[], &settings, "id", "boundary");
        let sizes: Vec<_> = sent
            .query
            .iter()
            .filter(|(key, _)| key == "max_block_size" || key == "query_id")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(sizes, [want, "id"]);
    }
}

#[test]
fn a_split_array_goes_whole_in_one_external_table_and_other_form_reads_as_before() {
    use struct_ql::ParamValue;
    let client = ClientSettings::python_defaults();
    let ids = |from: i128| ParamValue::Array((from..from + 600).map(ParamValue::Int).collect());
    let parameters = vec![
        ("p0".to_string(), ids(0)),
        ("p1".to_string(), ids(600)),
        ("p2".to_string(), ParamValue::str("wide-shop")),
    ];
    let part = |name: &str, value: &str| {
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    };
    let split =
        "SELECT transform(EncodingId, arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)}), \
                 [], 0) FROM t WHERE ServiceName = {p2:String}";
    let sent = request::build(&client, "default", split, &parameters, &[], "id", "b");
    let body = String::from_utf8(sent.body).unwrap();
    let whole: Vec<String> = (0..1200).map(|n| n.to_string()).collect();
    let (left, right) = whole.split_at(600);
    let row = format!("[{},{}]", left.join(", "), right.join(", "));
    assert!(body.contains(&part(
        "query",
        "SELECT transform(EncodingId, identity((SELECT a0 FROM _struct_arrays)), [], 0) FROM t \
         WHERE ServiceName = {p2:String}\n FORMAT Native"
    )));
    assert!(body.contains(&part("param_p2", "wide-shop")));
    assert!(body.contains(&format!(
        "Content-Disposition: form-data; name=\"_struct_arrays\"; filename=\"arrays.tsv\"\r\n\r\n{row}\r\n"
    )));
    assert!(!body.contains("param_p0") && !body.contains("param_p1"));
    let keys: Vec<&str> = sent.query.iter().map(|(k, _)| k.as_str()).collect();
    let at = keys
        .iter()
        .position(|k| *k == "_struct_arrays_format")
        .unwrap();
    assert_eq!(
        &sent.query[at..at + 3],
        [
            ("_struct_arrays_format".into(), "TabSeparated".into()),
            ("_struct_arrays_structure".into(), "a0 Array(UInt64)".into()),
            ("wait_end_of_query".into(), "1".into()),
        ]
    );
    // An array the statement uses whole goes as clickhouse-connect sends it: a form field.
    let whole = "SELECT has({p0:Array(UInt64)}, EncodingId) FROM t WHERE ServiceName = {p2:String}";
    let sent = request::build(&client, "default", whole, &parameters, &[], "id", "b");
    let body = String::from_utf8(sent.body).unwrap();
    assert!(body.contains(&part("query", &format!("{whole}\n FORMAT Native"))));
    assert!(body.contains(&part("param_p1", &format!("[{}]", right.join(", ")))));
    assert!(!body.contains("_struct_arrays"));
    assert!(!sent
        .query
        .iter()
        .any(|(k, _)| k.starts_with("_struct_arrays")));
    // A set too long for a form field goes in the table too, whole.
    let set = vec![(
        "p0".to_string(),
        ParamValue::Array((0..20_000).map(ParamValue::Int).collect()),
    )];
    let long = "SELECT count() FROM t WHERE EncodingId IN {p0:Array(UInt64)}";
    let sent = request::build(&client, "default", long, &set, &[], "id", "b");
    let body = String::from_utf8(sent.body).unwrap();
    assert!(body.contains(&part(
        "query",
        "SELECT count() FROM t WHERE EncodingId IN identity((SELECT a0 FROM _struct_arrays))\n FORMAT Native"
    )));
    assert!(!body.contains("param_p0"));
}

#[test]
fn start_up_sends_only_what_the_login_may_change() {
    let writable = "date_time_input_format\tbasic\t0\ncast_string_to_dynamic_use_inference\t0\t0\n\
                    cancel_http_readonly_queries_on_client_close\t0\t0\nenable_http_compression\t0\t0\n\
                    send_progress_in_http_headers\t0\t0\nhttp_headers_progress_interval_ms\t100\t0\n";
    assert_eq!(
        client_settings(writable, true),
        ClientSettings::python_defaults()
    );
    let locked =
        "date_time_input_format\tbasic\t1\ncancel_http_readonly_queries_on_client_close\t1\t0\n\
                  enable_http_compression\t0\t1\n";
    let settings = client_settings(locked, false);
    assert!(settings.leading.is_empty(), "{settings:?}");
    assert_eq!(settings.protocol_version, None);
    assert!(settings.trailing.is_empty());
    assert!(!settings.compression);
    assert!(!client_settings("enable_http_compression\t1\t0\n", false).compression);
}

#[test]
fn one_installations_reads_are_capped_read_only_and_name_no_share() {
    let budget = CheckBudget::start(60.0);
    let asked = vec![
        ("max_execution_time".to_string(), SettingValue::Int(30)),
        ("readonly".to_string(), SettingValue::Int(2)),
    ];
    let single = struct_ql::scope::ReadScope::single("metrics");
    assert_eq!(
        scoped_read_settings(&single, &asked, &budget).unwrap(),
        vec![
            ("max_execution_time".into(), "30".into()),
            ("readonly".into(), "1".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_budget_caps_each_read_and_refuses_with_less_than_a_second_left() {
    let budget = CheckBudget::start(60.0);
    let asked = vec![("max_execution_time".to_string(), SettingValue::Int(30))];
    assert_eq!(budget.cap(&asked).unwrap()[0].1, "30");
    tokio::time::advance(Duration::from_millis(47_654)).await;
    assert_eq!(budget.cap(&asked).unwrap()[0].1, "12.346");
    tokio::time::advance(Duration::from_millis(11_500)).await;
    let spent = budget.cap(&asked).unwrap_err();
    assert_eq!(
        spent.message,
        "the condition used its whole 60 s time budget; shorten its windows, add a service.name filter, \
         or filter and group on rollup dimensions so rollups serve it"
    );
    assert_eq!(failure::classify(&spent.message), FailureClass::Transient);
    assert_eq!(
        failure::cant_check_cause(&query_error(&ReadError {
            message: spent.message,
            type_name: String::new()
        })),
        CantCheckCause::Author
    );
    let fresh = CheckBudget::start(60.0);
    let low = vec![(
        "max_execution_time".to_string(),
        SettingValue::Str("2.5".into()),
    )];
    assert_eq!(fresh.cap(&low).unwrap()[0].1, "2.5");
    let none = vec![("max_execution_time".to_string(), SettingValue::Int(0))];
    assert_eq!(fresh.cap(&none).unwrap()[0].1, "30");
}

#[test]
fn backslashreplace_escapes_each_bad_byte() {
    assert_eq!(
        failure::decode_backslashreplace(b"ok \xff\xfe x \xe2\x82"),
        "ok \\xff\\xfe x \\xe2\\x82"
    );
    assert_eq!(
        failure::server_error_text(500, Some("62"), "  Code: 62. bad   \n".as_bytes(), "http://h:1"),
        "Received ClickHouse exception, code: 62, server response: Code: 62. bad (for url http://h:1)"
    );
    assert_eq!(
        failure::server_error_text(502, None, b"", "http://h:1"),
        "HTTP driver received HTTP status 502 (for url http://h:1)"
    );
    let long = "é".repeat(2000);
    let text = failure::server_error_text(500, Some("1"), long.as_bytes(), "http://h:1");
    assert_eq!(
        text.chars().count(),
        "Received ClickHouse exception, code: 1, server response: ".len()
            + 2000
            + " (for url http://h:1)".len()
    );
    let stored = query_error(&ReadError {
        message: text,
        type_name: String::new(),
    });
    assert_eq!(stored.chars().count(), "a query failed: ".len() + 1000);
}

#[tokio::test]
async fn a_refused_connection_is_a_network_error_never_retried() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let reader = local_reader(port).await;
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let failure = read.result.unwrap_err();
    assert!(!failure.sent && read.query_id.is_none());
    assert!(
        failure.error.message.starts_with("Network Error: "),
        "{failure:?}"
    );
    assert_eq!(failure.class, FailureClass::Transient);
    assert_eq!(failure.error.type_name, "OperationalError");
    assert!(!failure.error.message.contains("SELECT") && !failure.error.message.contains("param_"));
}

#[tokio::test]
async fn a_connection_the_server_closes_is_tried_three_times() {
    let (port, count) = serve(|_| None).await;
    let reader = local_reader(port).await;
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let failure = read.result.unwrap_err();
    assert_eq!(count.load(Ordering::SeqCst), 3, "{failure:?}");
    assert!(failure.sent && read.query_id.is_some());
    assert!(
        failure.error.message.starts_with("Network Error: "),
        "{failure:?}"
    );
    assert_eq!(failure.class, FailureClass::Transient);
}

#[tokio::test]
async fn a_503_is_asked_three_times_then_fails_as_python_words_it() {
    let (port, count) =
        serve(|_| Some(http("503 Service Unavailable", &[], b"no healthy upstream"))).await;
    let reader = local_reader(port).await;
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let failure = read.result.unwrap_err();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    assert_eq!(
        failure.error.message,
        format!("HTTP driver received HTTP status 503, server response: no healthy upstream (for url http://127.0.0.1:{port})")
    );
    assert_eq!(failure.error.type_name, "OperationalError");
    assert_eq!(failure.class, FailureClass::Transient);
}

fn evaluator_lines(logs: &Capture) -> Vec<Line> {
    logs.lines()
        .into_iter()
        .filter(|line| line.message.starts_with("monitor_evaluator."))
        .collect()
}

fn attribute_outcome(source: &str, outcome: &str) -> Line {
    Line {
        level: tracing::Level::INFO,
        message: "monitor_evaluator.attribute_aggregate_read_outcome".into(),
        fields: vec![
            ("source".into(), source.into()),
            ("outcome".into(), outcome.into()),
        ],
    }
}

#[tokio::test]
async fn only_the_final_attribute_read_outcome_is_logged_without_query_or_error_data() {
    use crate::clock::ManualClock;
    use crate::join::{timestamp, CheckReader, ProcessHost};
    use struct_monitors::reader::{evaluate, Deadline, Evaluated, ReadErrorClass, Reader as _};
    use struct_ql::TextParser;

    let body = values(1);
    let (port, count) = serve(move |n| {
        Some(match n {
            0 | 2 => http("503 Service Unavailable", &[], b"retry"),
            1 => http("200 OK", &[], &body),
            _ => http(
                "500 Internal Server Error",
                &[("X-ClickHouse-Exception-Code", "241")],
                b"DB::Exception: Memory limit (for query) exceeded. secret-value",
            ),
        })
    })
    .await;
    let reader = local_reader(port).await;
    let (logs, _capture) = Capture::install();
    let check = CheckReader {
        reader: &reader,
        context_key: "t1",
        cost: Default::default(),
    };
    let now = chrono::Utc::now();
    let host = ProcessHost::new(Arc::new(ManualClock::new(now)), None);
    let host =
        struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("default"));
    let deadline = Deadline::start(&host, 60.0);
    let limit = ReadErrorClass::Server { code: 241 };
    for (signal, key, expected) in [
        ("logs", "private.key", None),
        ("traces", "private.key", Some(&limit)),
        ("logs", "service.name", Some(&limit)),
    ] {
        let attempt = evaluate(
            &check,
            &host,
            &deadline,
            monitor(signal, key, "secret-value"),
            timestamp(now),
            "t1",
            Default::default(),
            TextParser::shared(),
        )
        .await;
        let Evaluated::Done { failure_class, .. } = attempt.evaluated else {
            panic!("the evaluator refused the document");
        };
        assert_eq!(failure_class.as_ref(), expected);
    }
    assert_eq!(count.load(Ordering::SeqCst), 5);
    let mut request = read_request();
    request.sql = "SELECT count() AS value FROM traces WHERE Timestamp >= {p0:DateTime64(9, 'UTC')} AND mapContains(SpanAttributes, 'private.key')".into();
    request
        .settings
        .push(("max_block_size".into(), SettingValue::Int(512)));
    check.read_finished(&request, Some(&limit));
    assert_eq!(
        evaluator_lines(&logs),
        [
            attribute_outcome("logs", "success"),
            attribute_outcome("traces", "memory_limit"),
        ]
    );
}

fn monitor(signal: &str, key: &str, value: &str) -> struct_ql::Monitor {
    use struct_ql::{Json, Monitor};
    let doc = serde_json::json!({
        "kind":"monitor", "window":"5m",
        "queries":[{"name":"A","signal":signal,"aggregation":"count()","filter":format!("{key}='{value}'")}],
        "detect":{"kind":"threshold","on":"A","op":">","value":1}
    });
    Monitor::from_json(&Json::parse(&doc.to_string()).unwrap()).unwrap()
}

fn attribute_monitor(value: &str) -> struct_ql::Monitor {
    monitor("logs", "customer.tier", value)
}

fn skip_index_failure() -> Vec<u8> {
    http(
        "500 Internal Server Error",
        &[("X-ClickHouse-Exception-Code", "10")],
        b"NOT_FOUND_COLUMN_IN_BLOCK arrayElement(...): secret-value, code: 241",
    )
}

#[tokio::test]
async fn the_evaluation_reports_one_outcome_even_if_a_skip_index_retry_cannot_start() {
    use crate::clock::ManualClock;
    use crate::join::{timestamp, CheckReader, ProcessHost};
    use struct_monitors::reader::{evaluate, Deadline, Evaluated, ReadErrorClass};
    use struct_ql::TextParser;

    let now = chrono::Utc::now();
    for (advance_at, advance, failure) in [
        (0, 1.5, Some(ReadErrorClass::Budget)),
        (0, 1.0, Some(ReadErrorClass::Budget)),
        (1, 1.5, Some(ReadErrorClass::Budget)),
        (0, 0.0, Some(ReadErrorClass::Admission)),
        (0, 0.0, Some(ReadErrorClass::Server { code: 10 })),
        (0, 0.0, None),
    ] {
        let clock = Arc::new(ManualClock::new(now));
        let host = ProcessHost::new(clock.clone(), None);
        let host =
            struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("default"));
        let deadline = Deadline::start(&host, 1.5);
        let success = failure.is_none();
        let body = values(1);
        let (port, count) = serve(move |n| {
            if n == advance_at {
                clock.advance(advance);
            }
            Some(if n == 1 && success {
                http("200 OK", &[], &body)
            } else {
                skip_index_failure()
            })
        })
        .await;
        let admission = Admission::new(1, 1.0, 0.25);
        let reader = Reader::new(
            local_settings(port),
            admission.clone(),
            ClientSettings::python_defaults(),
            struct_ql::scope::ReadScope::single("default"),
        )
        .unwrap();
        let check = CheckReader {
            reader: &reader,
            context_key: "t1",
            cost: Default::default(),
        };
        let (logs, _capture) = Capture::install();
        let evaluation = evaluate(
            &check,
            &host,
            &deadline,
            attribute_monitor("secret-value"),
            timestamp(now),
            "t1",
            Default::default(),
            TextParser::shared(),
        );
        tokio::pin!(evaluation);
        let busy = failure == Some(ReadErrorClass::Admission);
        let _place = if busy {
            tokio::select! {
                biased;
                early = &mut evaluation => panic!("evaluation finished before a retry: {early:?}"),
                place = admission.admit("other") => Some(place.unwrap()),
            }
        } else {
            None
        };
        let Evaluated::Done { failure_class, .. } = evaluation.await.evaluated else {
            panic!("the evaluator refused the document");
        };
        assert_eq!(failure_class, failure);
        assert_eq!(
            count.load(Ordering::SeqCst),
            if (advance > 0.0 && advance_at == 0) || busy {
                1
            } else {
                2
            }
        );
        assert_eq!(deadline.remaining(&host), 1.5 - advance);
        let outcome = if success { "success" } else { "error" };
        assert_eq!(evaluator_lines(&logs), [attribute_outcome("logs", outcome)]);
    }
}

#[tokio::test]
async fn a_connection_timeout_finishes_only_an_already_sent_attribute_read() {
    use crate::clock::ManualClock;
    use crate::join::{timestamp, CheckReader, ProcessHost};
    use struct_monitors::reader::{evaluate, Deadline, Evaluated, ReadAnswer, ReadErrorClass};
    use struct_ql::TextParser;

    struct Held<'a> {
        inner: CheckReader<'a>,
        before_first: bool,
        attempts: AtomicUsize,
    }

    impl struct_monitors::Reader for Held<'_> {
        async fn read(&self, request: &ReadRequest, seconds: f64) -> ReadAnswer {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let pool = self.inner.reader.connections();
            let hold = self.before_first
                || request
                    .settings
                    .iter()
                    .any(|(key, _)| key == "use_skip_indexes");
            if !hold {
                return self.inner.read(request, seconds).await;
            }
            let permit = if self.before_first {
                None
            } else {
                Some(pool.acquire().await.unwrap())
            };
            let read = self.inner.read(request, seconds);
            tokio::pin!(read);
            assert!(futures::poll!(&mut read).is_pending());
            assert_eq!((pool.in_use(), pool.waiting()), (1, 1));
            let answer = read.await;
            drop(permit);
            answer
        }

        fn read_finished(&self, request: &ReadRequest, failure: Option<&ReadErrorClass>) {
            self.inner.read_finished(request, failure);
        }
    }

    const MARKERS: &str = "NOT_FOUND_COLUMN_IN_BLOCK arrayElement(";
    for (wait, failure, before_first, value, attempts) in [
        (0.1, ReadErrorClass::Network, true, MARKERS, 2),
        (0.1, ReadErrorClass::Network, true, "secret-value", 1),
        (0.1, ReadErrorClass::Network, false, "secret-value", 2),
        (5.0, ReadErrorClass::Budget, true, "secret-value", 1),
        (5.0, ReadErrorClass::Budget, false, "secret-value", 2),
    ] {
        let (port, count) = serve(|_| Some(skip_index_failure())).await;
        let admission = Admission::monitor();
        let pool = super::Connections::new(1, wait);
        let reader = Reader::with_transport(
            local_settings(port),
            admission.clone(),
            ClientSettings::python_defaults(),
            Arc::new(super::transport::Http::new().unwrap()),
            pool.clone(),
            struct_ql::scope::ReadScope::single("default"),
        );
        let first_permit = if before_first {
            Some(pool.acquire().await.unwrap())
        } else {
            None
        };
        let check = Held {
            inner: CheckReader {
                reader: &reader,
                context_key: "t1",
                cost: Default::default(),
            },
            before_first,
            attempts: AtomicUsize::new(0),
        };
        let now = chrono::Utc::now();
        let host = ProcessHost::new(Arc::new(ManualClock::new(now)), None);
        let host =
            struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("default"));
        let deadline = Deadline::start(&host, 1.5);
        let (logs, _capture) = Capture::install();
        let attempt = evaluate(
            &check,
            &host,
            &deadline,
            attribute_monitor(value),
            timestamp(now),
            "t1",
            Default::default(),
            TextParser::shared(),
        )
        .await;
        let Evaluated::Done { failure_class, .. } = attempt.evaluated else {
            panic!("the evaluator refused the document");
        };
        drop(first_permit);
        assert_eq!(check.attempts.load(Ordering::SeqCst), attempts);
        assert_eq!(failure_class.as_ref(), Some(&failure));
        assert_eq!(count.load(Ordering::SeqCst), usize::from(!before_first));
        assert_eq!((pool.in_use(), pool.waiting()), (0, 0));
        assert_eq!((admission.running(), admission.waiting()), (0, 0));
        let expected = (!before_first).then(|| attribute_outcome("logs", "error"));
        assert_eq!(evaluator_lines(&logs), expected.as_slice());
    }
}

#[tokio::test]
async fn attribute_outcomes_require_an_established_connection() {
    use crate::clock::ManualClock;
    use crate::join::{timestamp, CheckReader, ProcessHost};
    use struct_monitors::reader::{evaluate, Deadline, Evaluated, ReadErrorClass};
    use struct_ql::TextParser;

    for (refuse, tls, failure) in [
        (true, false, ReadErrorClass::Network),
        (false, true, ReadErrorClass::Budget),
        (false, false, ReadErrorClass::Network),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = Settings {
            secure: tls,
            ..local_settings(port)
        };
        let admission = Admission::monitor();
        let reader = Reader::new(
            settings,
            admission.clone(),
            ClientSettings::python_defaults(),
            struct_ql::scope::ReadScope::single("default"),
        )
        .unwrap();
        let pool = reader.connections();
        let check = CheckReader {
            reader: &reader,
            context_key: "t1",
            cost: Default::default(),
        };
        let now = chrono::Utc::now();
        let host = ProcessHost::new(Arc::new(ManualClock::new(now)), None);
        let host =
            struct_monitors::Installed::new(&host, struct_ql::scope::ReadScope::single("default"));
        let deadline = Deadline::start(&host, 1.5);
        let (logs, _capture) = Capture::install();
        let server = if refuse {
            drop(listener);
            None
        } else {
            Some(tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                drop(listener);
                let mut buffer = Vec::new();
                if tls {
                    socket.read_to_end(&mut buffer).await.unwrap();
                    assert_eq!(buffer[0], 0x16);
                    assert_eq!(
                        buffer.len(),
                        5 + usize::from(u16::from_be_bytes([buffer[3], buffer[4]]))
                    );
                    return 0;
                }
                while !buffer.ends_with(b"FORMAT Native") {
                    assert_ne!(socket.read_buf(&mut buffer).await.unwrap(), 0);
                }
                assert!(buffer.starts_with(b"POST "));
                socket.write_all(&skip_index_failure()).await.unwrap();
                1
            }))
        };
        let attempt = evaluate(
            &check,
            &host,
            &deadline,
            attribute_monitor("secret-value"),
            timestamp(now),
            "t1",
            Default::default(),
            TextParser::shared(),
        )
        .await;
        let Evaluated::Done { failure_class, .. } = attempt.evaluated else {
            panic!("the evaluator refused the document");
        };
        let requests = match server {
            Some(server) => tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap(),
            None => 0,
        };
        assert_eq!(requests, usize::from(!refuse && !tls));
        assert_eq!(failure_class.as_ref(), Some(&failure));
        assert_eq!((pool.in_use(), pool.waiting()), (0, 0));
        assert_eq!((admission.running(), admission.waiting()), (0, 0));
        let expected = (requests == 1).then(|| attribute_outcome("logs", "error"));
        assert_eq!(evaluator_lines(&logs), expected.as_slice());
    }
}

#[tokio::test]
async fn a_capacity_refusal_carries_its_class() {
    let body = b"Code: 202. DB::Exception: Too many simultaneous queries for user telemetry_monitor. Current: 16, maximum: 16. (TOO_MANY_SIMULTANEOUS_QUERIES) (version 25.8.33.6 (official build))\n";
    let (port, count) = serve(move |_| {
        Some(http(
            "500 Internal Server Error",
            &[("X-ClickHouse-Exception-Code", "202")],
            body,
        ))
    })
    .await;
    let reader = local_reader(port).await;
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let failure = read.result.unwrap_err();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(failure.class, FailureClass::CapacityRefusal);
    assert_eq!(
        failure.stored_text(),
        "a query failed: Received ClickHouse exception, code: 202, server response: Code: 202. DB::Exception: Too \
         many simultaneous queries for user telemetry_monitor. Current: 16, maximum: 16. (TOO_MANY_SIMULTANEOUS_QUERIES)"
    );
}

#[tokio::test]
async fn a_read_past_the_budget_is_stopped_and_fails_on_the_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = listener.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            sockets.push(socket);
        }
    });
    let reader = local_reader(silent).await;
    let started = std::time::Instant::now();
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(1.5))
        .await;
    let failure = read.result.unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(failure.class, FailureClass::Transient);
    assert!(failure.sent && read.query_id.is_some());
    assert!(
        failure
            .error
            .message
            .starts_with("the condition used its whole 1.5 s time budget"),
        "{failure:?}"
    );
    held.abort();
}

fn connection_timeout_text_for(port: u16) -> String {
    format!(
        "Network Error: Connection timeout to host http://127.0.0.1:{port}/?date_time_input_format=best_effort&\
         cast_string_to_dynamic_use_inference=1&cancel_http_readonly_queries_on_client_close=1&database=default&\
         client_protocol_version=54405&max_execution_time=30&max_result_rows=5000&result_overflow_mode=throw&\
         max_memory_usage=500000000&max_bytes_to_read=10000000000&readonly=1&\
         query_id=<id>&enable_http_compression=1&param_p0=v&wait_end_of_query=1&send_progress_in_http_headers=1&\
         http_headers_progress_interval_ms=55000"
    )
}

fn without_query_id(text: &str) -> String {
    match text.split_once("&query_id=") {
        Some((head, tail)) => {
            let rest = tail.split_once('&').map_or("", |(_, rest)| rest);
            format!("{head}&query_id=<id>&{rest}")
        }
        None => text.to_string(),
    }
}

#[tokio::test]
async fn a_read_that_gets_no_connection_by_the_deadline_fails_as_pythons_does() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = listener.local_addr().unwrap().port();
    let held = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            sockets.push(socket);
        }
    });
    let reader = Reader::with_transport(
        local_settings(silent),
        Admission::monitor(),
        ClientSettings::python_defaults(),
        Arc::new(super::transport::Http::new().unwrap()),
        super::Connections::new(1, 1.0),
        struct_ql::scope::ReadScope::single("default"),
    );
    let request = read_request();
    let budget = CheckBudget::start(60.0);
    let holding = reader.read("t1", &request, &budget);
    let waiting = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(reader.connections().in_use(), 1);
        let started = std::time::Instant::now();
        let read = reader.read("t1", &request, &CheckBudget::start(60.0)).await;
        (started.elapsed(), read)
    };
    let (waited, read) = tokio::select! {
        _ = holding => panic!("the read on the silent server ended"),
        waited = waiting => waited,
    };
    assert!(
        waited >= Duration::from_millis(990) && waited < Duration::from_secs(3),
        "{waited:?}"
    );
    let failure = read.result.unwrap_err();
    assert_eq!(
        without_query_id(&failure.error.message),
        connection_timeout_text_for(silent)
    );
    assert_eq!(failure.error.type_name, "OperationalError");
    assert_eq!(failure.class, FailureClass::Transient);
    assert!(!failure.sent && read.query_id.is_none());
    assert_eq!(reader.connections().in_use(), 0);
    held.abort();
}

#[tokio::test]
async fn a_connection_not_made_in_time_fails_with_the_same_text() {
    struct NeverConnects(Arc<AtomicUsize>);
    impl super::Transport for NeverConnects {
        fn send<'a>(
            &'a self,
            _request: super::transport::Outgoing<'a>,
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn super::transport::Incoming>, super::transport::NoAnswer>,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(super::transport::NoAnswer {
                    text: "client error (Connect): operation timed out".into(),
                    closed: false,
                    connect_timed_out: true,
                    before_send: true,
                })
            })
        }
    }
    let sends = Arc::new(AtomicUsize::new(0));
    let reader = Reader::with_transport(
        local_settings(8123),
        Admission::monitor(),
        ClientSettings::python_defaults(),
        Arc::new(NeverConnects(sends.clone())),
        super::Connections::python_defaults(),
        struct_ql::scope::ReadScope::single("default"),
    );
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let failure = read.result.unwrap_err();
    assert_eq!(
        without_query_id(&failure.error.message),
        connection_timeout_text_for(8123)
    );
    assert_eq!(failure.class, FailureClass::Transient);
    assert_eq!(sends.load(Ordering::SeqCst), 1);
    assert!(!failure.sent);
}

#[tokio::test]
async fn rows_come_back_with_the_read_summary() {
    let body = values(7);
    let summary = r#"{"read_rows":"7","read_bytes":"56","elapsed_ns":"1000"}"#;
    let (port, _) =
        serve(move |_| Some(http("200 OK", &[("X-ClickHouse-Summary", summary)], &body))).await;
    let reader = local_reader(port).await;
    let read = reader
        .read("t1", &read_request(), &CheckBudget::start(60.0))
        .await;
    let answered = read.result.unwrap();
    assert_eq!(answered.rows.len(), 7);
    assert_eq!(answered.summary.unwrap().read_rows, 7);
}

#[tokio::test(start_paused = true)]
async fn admission_is_fair_across_contexts_and_refuses_after_its_wait() {
    let admission = Admission::new(2, 0.5, 10.0);
    let a1 = admission.admit("a").await.unwrap();
    let a2 = admission.admit("a").await.unwrap();
    let waiting_a = {
        let admission = admission.clone();
        tokio::spawn(async move { admission.admit("a").await.map(|_| ()) })
    };
    tokio::task::yield_now().await;
    let waiting_b = {
        let admission = admission.clone();
        tokio::spawn(async move { admission.admit("b").await.map(drop) })
    };
    tokio::task::yield_now().await;
    assert_eq!(admission.waiting(), 2);
    drop(a1);
    tokio::task::yield_now().await;
    assert!(waiting_b.await.unwrap().is_ok());
    drop(a2);
    assert!(waiting_a.await.unwrap().is_ok());
    let held: Vec<_> = vec![
        admission.admit("c").await.unwrap(),
        admission.admit("c").await.unwrap(),
    ];
    let refused = admission.admit("d").await.unwrap_err();
    assert!(refused.waited_seconds >= 10.0);
    assert_eq!(admission.waiting(), 0);
    drop(held);
    assert_eq!(admission.running(), 0);
    let first = admission.admit("e").await.unwrap();
    let second = admission.admit("e").await.unwrap();
    let cancelled = {
        let admission = admission.clone();
        tokio::spawn(async move { admission.admit("f").await.map(drop) })
    };
    tokio::task::yield_now().await;
    cancelled.abort();
    let _ = cancelled.await;
    assert_eq!(admission.waiting(), 0);
    drop((first, second));
    assert_eq!(admission.running(), 0);
    let busy = failure::capacity_busy_text(crate::fakes::WORDS, "t1", 10.04);
    assert_eq!(
        busy,
        "Struct's ClickHouse queries in this process are at their limit (monitor workload, context t1); waited 10.0 s; try again"
    );
    assert_eq!(failure::classify(&busy), FailureClass::CapacityRefusal);
}

#[test]
fn settings_name_the_monitor_login_when_set() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    };
    let shared = Settings::from_vars(vars(&[
        ("CLICKHOUSE_HOST", "x.clickhouse.cloud"),
        ("CLICKHOUSE_USERNAME", "telemetry_reader"),
        ("CLICKHOUSE_PASSWORD", "p"),
    ]))
    .unwrap();
    assert_eq!(
        (shared.login, shared.port, shared.secure),
        (Login::Shared, 8443, true)
    );
    assert_eq!(shared.url(), "https://x.clickhouse.cloud:8443");
    let monitor = Settings::from_vars(vars(&[
        ("CLICKHOUSE_HOST", "localhost"),
        ("CLICKHOUSE_PORT", "8123"),
        ("CLICKHOUSE_USERNAME", "telemetry_reader"),
        ("CLICKHOUSE_PASSWORD", "p"),
        ("CLICKHOUSE_MONITOR_USERNAME", " telemetry_monitor "),
        ("CLICKHOUSE_MONITOR_PASSWORD", "s3cr3t-monitor"),
    ]))
    .unwrap();
    assert_eq!(
        (monitor.login, monitor.username.as_str(), monitor.secure),
        (Login::Monitor, "telemetry_monitor", false)
    );
    assert_eq!(monitor.password, "s3cr3t-monitor");
    assert!(!format!("{monitor:?}").contains("s3cr3t"));
    let half = Settings::from_vars(vars(&[
        ("CLICKHOUSE_HOST", "localhost"),
        ("CLICKHOUSE_USERNAME", "u"),
        ("CLICKHOUSE_PASSWORD", "p"),
        ("CLICKHOUSE_MONITOR_USERNAME", "telemetry_monitor"),
    ]));
    assert!(half.unwrap_err().contains("half set"));
}
