//! The scrape's reading and storing rules: the Prometheus text and OpenMetrics parser, the OTLP a
//! scrape becomes, the presets and the scrape URL's checks.

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point, Metric};
use prost::Message;
use std::collections::BTreeMap;
use struct_scrape::otlp::{scrape_requests, stored_families, EndpointIdentity, ScrapeOutcome};
use struct_scrape::presets::{resolve, scrape_url, Auth, EndpointRequest, Invalid, PRESETS};
use struct_scrape::text::{parse, parse_number, Family};

const OPENMETRICS: &str = "application/openmetrics-text; version=1.0.0";
const AT_NS: u64 = 1_731_492_060_000_000_000;

const PROMETHEUS_BODY: &str = r#"# HELP pg_up Whether the database is up.
# TYPE pg_up gauge
pg_up 1
# HELP http_requests_total Requests served.
# TYPE http_requests_total counter
http_requests_total{method="get",path="/a \"b\"\\c"} 1027 1731492000000
http_requests_total{method="post",path="/"} 3
# TYPE request_seconds histogram
request_seconds_bucket{route="/x",le="0.1"} 2
request_seconds_bucket{route="/x",le="0.5"} 5
request_seconds_bucket{route="/x",le="+Inf"} 6
request_seconds_sum{route="/x"} 1.75
request_seconds_count{route="/x"} 6
# TYPE gc_seconds summary
gc_seconds{quantile="0.5"} 0.01
gc_seconds{quantile="0.99"} NaN
gc_seconds_sum 4.2
gc_seconds_count 300
no_type_declared 7.5
"#;

const OPENMETRICS_BODY: &str = r#"# TYPE temporal_cloud_v1_poll_success_requests counter
# UNIT temporal_cloud_v1_poll_success_requests requests
# HELP temporal_cloud_v1_poll_success_requests Polls that returned a task.
temporal_cloud_v1_poll_success_requests_total{namespace="prod"} 42 1731492000.5 # {trace_id="abc"} 1.0
temporal_cloud_v1_poll_success_requests_created{namespace="prod"} 1731400000
# EOF
"#;

fn identity() -> EndpointIdentity {
    EndpointIdentity {
        endpoint_id: "e-1".into(),
        name: "supabase-abcdefghij".into(),
        url: "https://abcdefghij.supabase.co/customer/v1/privileged/metrics".into(),
        preset: Some("supabase".into()),
    }
}

fn read(body: &str) -> Vec<Family> {
    parse(body, 100, "").expect("the body reads")
}

fn refused(body: &str, max: usize, content_type: &str) -> String {
    parse(body, max, content_type)
        .expect_err("the body is refused")
        .to_string()
}

fn requests(families: &[Family], up: bool, max_bytes: usize) -> Result<Vec<Vec<u8>>, String> {
    let outcome = ScrapeOutcome {
        up,
        duration_seconds: 0.25,
        samples: 13,
        scraped_at_ns: AT_NS,
        families,
    };
    scrape_requests(&identity(), &outcome, 2000, max_bytes)
        .map(|(bodies, _)| bodies)
        .map_err(|error| error.to_string())
}

fn decoded(bodies: &[Vec<u8>]) -> BTreeMap<String, Metric> {
    let mut metrics = BTreeMap::new();
    for body in bodies {
        let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
        for entry in request.resource_metrics {
            for scope in entry.scope_metrics {
                for metric in scope.metrics {
                    metrics.insert(metric.name.clone(), metric);
                }
            }
        }
    }
    metrics
}

fn stored(body: &str) -> Result<BTreeMap<String, Metric>, String> {
    requests(&read(body), true, 4 * 1024 * 1024).map(|bodies| decoded(&bodies))
}

fn gauge(metric: &Metric) -> Vec<f64> {
    match &metric.data {
        Some(Data::Gauge(gauge)) => gauge
            .data_points
            .iter()
            .map(|point| match point.value {
                Some(number_data_point::Value::AsDouble(value)) => value,
                _ => f64::NAN,
            })
            .collect(),
        _ => panic!("{} is not a gauge", metric.name),
    }
}

fn labels(
    attributes: &[opentelemetry_proto::tonic::common::v1::KeyValue],
) -> BTreeMap<String, String> {
    attributes
        .iter()
        .map(|pair| {
            let value = match pair.value.as_ref().and_then(|value| value.value.as_ref()) {
                Some(any_value::Value::StringValue(text)) => text.clone(),
                _ => String::new(),
            };
            (pair.key.clone(), value)
        })
        .collect()
}

#[test]
fn a_prometheus_body_is_read_into_typed_families() {
    let families = read(PROMETHEUS_BODY);
    let kinds: Vec<(&str, &str)> = families
        .iter()
        .map(|family| (family.name.as_str(), family.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("pg_up", "gauge"),
            ("http_requests_total", "counter"),
            ("request_seconds", "histogram"),
            ("gc_seconds", "summary"),
            ("no_type_declared", "untyped"),
        ]
    );
    assert_eq!(families[0].help, "Whether the database is up.");
    let first = &families[1].samples[0];
    assert_eq!(
        first.labels,
        vec![
            ("method".to_owned(), "get".to_owned()),
            ("path".to_owned(), "/a \"b\"\\c".to_owned())
        ]
    );
    assert_eq!(
        (first.value, first.timestamp_ns),
        (1027.0, Some(1_731_492_000_000 * 1_000_000))
    );
}

#[test]
fn an_openmetrics_body_is_read_too() {
    let families = read(OPENMETRICS_BODY);
    assert_eq!(families.len(), 1);
    let family = &families[0];
    assert_eq!(
        (
            family.name.as_str(),
            family.kind.as_str(),
            family.unit.as_str()
        ),
        (
            "temporal_cloud_v1_poll_success_requests",
            "counter",
            "requests"
        )
    );
    assert_eq!(
        family.samples[0].timestamp_ns,
        Some(1_731_492_000_500 * 1_000_000)
    );
    assert!(family.samples[1].name.ends_with("_created"));
}

#[test]
fn a_timestamp_is_read_in_its_formats_unit() {
    assert_eq!(
        read("x 1 1000\n")[0].samples[0].timestamp_ns,
        Some(1_000_000_000)
    );
    let named = parse("x 1 1000\n# EOF\n", 10, OPENMETRICS).unwrap();
    let closed = parse("x 1 1000\n# EOF\n", 10, "").unwrap();
    assert_eq!(named[0].samples[0].timestamp_ns, Some(1_000_000_000_000));
    assert_eq!(closed[0].samples[0].timestamp_ns, Some(1_000_000_000_000));
    let plain = parse("x 1 1000\n# EOF\n", 10, "text/plain; version=0.0.4").unwrap();
    assert_eq!(plain[0].samples[0].timestamp_ns, Some(1_000_000_000));
    let exact = parse("x 1 1731492000.123456789\n# EOF\n", 10, "").unwrap();
    assert_eq!(
        exact[0].samples[0].timestamp_ns,
        Some(1_731_492_000_123_456_789)
    );
    let beyond = parse("x 1 1731492000.1234567899\n# EOF\n", 10, "").unwrap();
    assert_eq!(
        beyond[0].samples[0].timestamp_ns,
        Some(1_731_492_000_123_456_789)
    );
    let exponent = parse("x 1 1.7e9\n# EOF\n", 10, "").unwrap();
    assert_eq!(
        exponent[0].samples[0].timestamp_ns,
        Some(1_700_000_000 * 1_000_000_000)
    );
}

#[test]
fn eof_ends_only_openmetrics_and_openmetrics_must_end_with_it() {
    let text = "first 1\n# EOF\nsecond 2\n";
    let names = |families: Vec<Family>| -> Vec<String> {
        families.into_iter().map(|family| family.name).collect()
    };
    assert_eq!(
        names(parse(text, 10, "text/plain; version=0.0.4").unwrap()),
        ["first", "second"]
    );
    assert_eq!(names(parse(text, 10, "").unwrap()), ["first", "second"]);
    assert_eq!(refused(text, 10, OPENMETRICS), "line 3: data after # EOF");
    assert!(refused("first 1\n", 10, OPENMETRICS).contains("does not end with # EOF"));
    assert_eq!(
        names(parse("first 1\n# EOF\n", 10, OPENMETRICS).unwrap()),
        ["first"]
    );
    assert!(refused("first 1\n# EOF\n\n", 10, OPENMETRICS).starts_with("line 3: an empty line"));
    assert_eq!(
        names(read("job:requests:rate5m 1\n")),
        ["job:requests:rate5m"]
    );
}

#[test]
fn a_body_that_cannot_be_read_fails_whole_and_never_quotes_the_line() {
    let cases = [
        ("pg_up one\n", "line 1: value is not a number"),
        ("pg_up{db=\"a} 1\n", "line 1"),
        ("x{a=\"v\"b=\"w\"} 1\n", "line 1: malformed label"),
        ("x{a=\"v\",a=\"w\"} 1\n", "line 1: a label is given twice"),
        ("x{1a=\"v\"} 1\n", "line 1: malformed label"),
        ("x{,a=\"v\"} 1\n", "line 1: malformed label"),
        ("x 1 -5\n", "line 1: timestamp is out of range"),
        (
            "x 1 99999999999999999999\n",
            "line 1: timestamp is out of range",
        ),
        (
            "# TYPE pg_up speedometer\npg_up 1\n",
            "line 1: unknown metric type",
        ),
        ("pg_up\n", "line 1: sample has no value"),
        ("a 1\nb 2\nc 3\n", "more than 2 samples"),
        ("good 1\n123bad 2\n", "line 2: malformed metric name"),
        ("a.b{x=\"1\"} 1\n", "line 1: malformed metric name"),
        ("# TYPE 1x gauge\n", "line 1: malformed metric name"),
        (
            "# HELP bad-name Requests.\n",
            "line 1: malformed metric name",
        ),
        (
            "# UNIT 9lives seconds\n# EOF\n",
            "line 1: malformed metric name",
        ),
    ];
    for (body, message) in cases {
        let error = refused(body, 2, "");
        assert!(error.starts_with(message), "{body:?}: {error}");
    }
}

#[test]
fn a_number_is_what_the_formats_call_one_and_nothing_else() {
    let numbers = [
        ("1", 1.0),
        ("-2.5", -2.5),
        ("+3", 3.0),
        (".5", 0.5),
        ("5.", 5.0),
        ("1e3", 1000.0),
        ("1E-3", 0.001),
        ("+Inf", f64::INFINITY),
        ("-inf", f64::NEG_INFINITY),
        ("Infinity", f64::INFINITY),
    ];
    for (token, number) in numbers {
        assert_eq!(parse_number(token), Some(number), "{token}");
    }
    assert!(parse_number("NaN").unwrap().is_nan() && parse_number("nan").unwrap().is_nan());
    for token in [
        "1_000",
        "\u{661}\u{662}",
        "\u{ff11}",
        "0x10",
        "0x1p3",
        "+NaN",
        "1e",
        ".",
        "e5",
        "infinit",
        "1.5.2",
        "--1",
    ] {
        assert_eq!(parse_number(token), None, "{token}");
        assert_eq!(
            refused(&format!("x {token}\n"), 10, ""),
            "line 1: value is not a number"
        );
    }
    for stamp in ["1_7", "17.5", "1e3"] {
        assert_eq!(
            refused(&format!("x 1 {stamp}\n"), 10, ""),
            "line 1: timestamp is not a whole number of milliseconds"
        );
    }
    let sample = parse("x 1 17.5\n# EOF\n", 10, "").unwrap();
    assert_eq!(sample[0].samples[0].timestamp_ns, Some(17_500_000_000));
    assert_eq!(
        refused("x 1 1_7\n# EOF\n", 10, ""),
        "line 1: timestamp is not a number"
    );
    for token in ["1e999", "-1e999", "1E400"] {
        assert_eq!(
            refused(&format!("x {token}\n"), 10, ""),
            "line 1: value is out of range"
        );
    }
    let values: Vec<f64> = read("a +Inf\nb -inf\nc Infinity\n")
        .iter()
        .map(|family| family.samples[0].value)
        .collect();
    assert_eq!(values, [f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY]);
}

#[test]
fn a_series_given_twice_fails_whatever_order_its_labels_are_in() {
    assert_eq!(
        refused(
            "# TYPE h histogram\nh_bucket{le=\"+Inf\"} 2\nh_count -1\nh_count 2\n",
            10,
            ""
        ),
        "line 4: a series given twice, first on line 3"
    );
    assert_eq!(
        refused("x{a=\"1\",b=\"2\"} 1\nx{b=\"2\",a=\"1\"} 2\n", 10, ""),
        "line 2: a series given twice, first on line 1"
    );
    assert_eq!(
        refused("x 1\nx{a=\"\"} 2\n", 10, ""),
        "line 2: a series given twice, first on line 1"
    );
    let names: Vec<String> = read("x{a=\"1\"} 1\nx{a=\"2\"} 2\ny{a=\"1\"} 3\n")
        .into_iter()
        .map(|family| family.name)
        .collect();
    assert_eq!(names, ["x", "y"]);
}

#[test]
fn lines_are_split_on_lf_alone_and_tokens_on_spaces_and_tabs() {
    let families = read("x{a=\"hello\u{2028}world\"} 1\n");
    assert_eq!(
        families[0].samples[0].labels,
        vec![("a".to_owned(), "hello\u{2028}world".to_owned())]
    );
    assert_eq!(
        refused("x 1\u{2028}2\n", 10, ""),
        "line 1: value is not a number"
    );
    assert_eq!(read("#x HELP 1bad text\nx 1\n")[0].name, "x");
}

#[test]
fn each_format_is_read_by_its_own_grammar() {
    let long_exemplar = format!(
        "# TYPE c counter\nc_total 1 # {{id=\"{}\"}} 1\n# EOF\n",
        "x".repeat(127)
    );
    let cases: Vec<(&str, &str, &str)> = vec![
        (
            "# TYPE x gauge\nx 1\n# TYPE x gauge\n# EOF\n",
            "",
            "line 3: a metric family's metadata given after its samples",
        ),
        (
            "# TYPE x gauge\nx 1\n# TYPE x gauge\n",
            "",
            "line 3: a metric type given after its samples",
        ),
        ("x 1 # bogus\n", "", "line 1: malformed sample"),
        (
            "# TYPE c counter\nc_total 1 # {trace_id=\"abc\"}\n# EOF\n",
            OPENMETRICS,
            "line 2: malformed exemplar",
        ),
        (
            "x 1 # {trace_id=\"abc\"} 1\n# EOF\n",
            OPENMETRICS,
            "line 1: an exemplar on a sample that can't have one",
        ),
        (
            "# TYPE c counter\nc_total 1 #{trace_id=\"abc\"} 1\n# EOF\n",
            OPENMETRICS,
            "line 2: malformed exemplar",
        ),
        (
            "# TYPE c counter\nc_total 1 # {trace_id=\"abc\"} 1 later\n# EOF\n",
            OPENMETRICS,
            "line 2: timestamp is not a number",
        ),
        (
            &long_exemplar,
            OPENMETRICS,
            "line 2: an exemplar's labels are longer than 128 characters",
        ),
        (
            "# TYPE x info\nx_info 1\n",
            "",
            "line 1: unknown metric type",
        ),
        (
            "# TYPE x untyped\nx 1\n# EOF\n",
            OPENMETRICS,
            "line 1: unknown metric type",
        ),
        ("# TYPE x Gauge\nx 1\n", "", "line 1: unknown metric type"),
        (
            "# a comment\nx 1\n# EOF\n",
            OPENMETRICS,
            "line 1: a comment, which OpenMetrics does not allow",
        ),
        ("x 1\n\ny 1\n# EOF\n", OPENMETRICS, "line 2: an empty line"),
        (
            "# TYPE x gauge\nx 1\n# HELP x late\n# EOF\n",
            OPENMETRICS,
            "line 3: a metric family's metadata given after its samples",
        ),
        (
            "# TYPE c counter\nc 1\n# EOF\n",
            OPENMETRICS,
            "line 2: an OpenMetrics counter sample without its suffix",
        ),
        (
            "x{a=\"\\t\"} 1\n# EOF\n",
            OPENMETRICS,
            "line 1: a label value escapes a character OpenMetrics does not escape",
        ),
        (
            "h_bucket{le=\"1\"} 1\nh_bucket{le=\"+Inf\"} 2\n# TYPE h histogram\n",
            "",
            "line 3: a metric type given after its samples",
        ),
        (
            "x 1\n# TYPE x counter\n",
            "",
            "line 2: a metric type given after its samples",
        ),
        (
            "# TYPE x gauge\n# TYPE x counter\nx 1\n",
            "",
            "line 2: a metric family given two types",
        ),
        (
            "# TYPE c counter\nc_total{n=\"1\"} 1\n# TYPE c_total gauge\nc_total{n=\"2\"} 2\n",
            "",
            "line 4: two metric families that would store the same metric name",
        ),
    ];
    for (body, content_type, message) in cases {
        let error = refused(body, 10, content_type);
        assert!(error.starts_with(message), "{body:?}: {error}");
    }
}

#[test]
fn an_openmetrics_body_its_reference_parser_refuses_fails() {
    let cases = [
        ("# TYPE c counter\nc_total -1\n# EOF\n", "line 2: a total, count, sum or bucket below zero"),
        ("# TYPE c counter\nc_total NaN\n# EOF\n", "line 2: a total, count, sum or bucket that is not a number"),
        ("# TYPE c counter\nc_total{n=\"1\"} 1\n# TYPE c_total gauge\nc_total{n=\"2\"} 2\n# EOF\n", "line 3: two metric families that take the same metric name"),
        ("# TYPE c_total gauge\nc_total{n=\"2\"} 2\n# TYPE c counter\nc_total{n=\"1\"} 1\n# EOF\n", "line 3: a metric type given after its samples"),
        ("# TYPE c counter\n# TYPE c_total gauge\nc_total 2\n# EOF\n", "line 2: two metric families that take the same metric name"),
        ("# TYPE h histogram\n# TYPE h_count gauge\nh_count 2\n# EOF\n", "line 2: two metric families that take the same metric name"),
        ("# TYPE x gauge\n# TYPE x gauge\nx 1\n# EOF\n", "line 2: a metric family's TYPE given twice"),
        ("# HELP x a\n# HELP x b\nx 1\n# EOF\n", "line 2: a metric family's HELP given twice"),
        ("# TYPE x_s gauge\n# UNIT x_s s\n# UNIT x_s s\nx_s 1\n# EOF\n", "line 3: a metric family's UNIT given twice"),
        ("# TYPE x gauge\n# UNIT x seconds\nx 1\n# EOF\n", "line 2: a unit that is not the end of its family's name"),
        ("# TYPE x_seconds info\n# UNIT x_seconds seconds\nx_seconds_info 1\n# EOF\n", "line 2: a unit on an info or stateset family"),
        ("x{a=\"b\",} 1\n# EOF\n", "line 1: malformed label"),
        ("x{a=\"1\", b=\"2\"} 1\n# EOF\n", "line 1: malformed label"),
        ("x  1\n# EOF\n", "line 1: malformed sample"),
        ("x\t1\n# EOF\n", "line 1: malformed sample"),
        ("x 1 \n# EOF\n", "line 1: malformed sample"),
        ("x{a=\"1\"}1\n# EOF\n", "line 1: malformed sample"),
        (" x 1\n# EOF\n", "line 1: malformed metric name"),
        ("# HELP x\nx 1\n# EOF\n", "line 1: malformed metadata"),
        ("x 1\n# EOF \n", "line 2: malformed metadata"),
        ("# TYPE x gauge\nx{n=\"1\"} 1\n# TYPE y gauge\ny 1\nx{n=\"2\"} 2\n# EOF\n", "line 5: a metric family given in two parts"),
        ("# TYPE h histogram\nh_bucket{a=\"1\",le=\"+Inf\"} 1\nh_bucket{a=\"2\",le=\"+Inf\"} 1\nh_count{a=\"1\"} 1\n# EOF\n", "line 4: a metric's samples given in two parts"),
        ("# TYPE s stateset\ns{t=\"a\"} 1\n# EOF\n", "line 2: a stateset sample without its state label"),
        ("# TYPE s summary\ns{quantile=\"0.5\"} -1\ns_count 1\ns_sum 1\n# EOF\n", "line 2: a summary quantile below zero"),
        ("# TYPE h histogram\nh_bucket{le=\"+Inf\"} 1\nh_count 1\nh_sum NaN\n# EOF\n", "line 4: a total, count, sum or bucket that is not a number"),
    ];
    for (body, message) in cases {
        let error = refused(body, 10, OPENMETRICS);
        assert!(error.starts_with(message), "{body:?}: {error}");
    }
}

#[test]
fn what_each_grammar_allows_still_reads() {
    let families = parse(
        "# TYPE c counter\nc_total 1 # {trace_id=\"abc\"} 0.5 1731492000.5\n# TYPE h histogram\nh_bucket{le=\"+Inf\"} 1 # {} 2\nh_count 1\n# TYPE u unknown\nu 3\n# EOF\n",
        10,
        OPENMETRICS,
    )
    .unwrap();
    let shape: Vec<(&str, &str, usize)> = families
        .iter()
        .map(|family| {
            (
                family.name.as_str(),
                family.kind.as_str(),
                family.samples.len(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("c", "counter", 1),
            ("h", "histogram", 2),
            ("u", "untyped", 1)
        ]
    );
    let families = read("# UNIT x seconds\nx{a=\"\\t\"} 1\n\n# HELP x late\n");
    assert_eq!(
        (
            families[0].unit.as_str(),
            families[0].help.as_str(),
            families[0].samples[0].labels.clone()
        ),
        ("", "late", vec![("a".to_owned(), "\\t".to_owned())])
    );
    let reads = [
        (
            "# UNIT x_seconds seconds\n# TYPE x_seconds gauge\nx_seconds 1\n# EOF\n",
            1,
        ),
        ("# HELP x \nx 1\n# EOF\n", 1),
        ("x{} 1\n# EOF\n", 1),
        ("# TYPE b info\nb_info{version=\"1.2\"} 1\n# EOF\n", 1),
        ("# TYPE s stateset\ns{s=\"a\"} 1\ns{s=\"b\"} 0\n# EOF\n", 2),
        ("x 1e999\n# EOF\n", 1),
        (
            "# TYPE c counter\nc_total 1 # {a=\"b\"} 1 1731492000.5\n# EOF\n",
            1,
        ),
        (
            "# TYPE c counter\nc_total 1 1731492000 # {a=\"b\"} 1\n# EOF\n",
            1,
        ),
        (
            "# TYPE g gauge\ng 1\n# TYPE g_created gauge\ng_created 1\n# EOF\n",
            2,
        ),
        ("# TYPE g gauge\ng{a=\"1\"} 1\ng{a=\"2\"} 1\n# EOF\n", 2),
    ];
    for (body, samples) in reads {
        let families =
            parse(body, 10, OPENMETRICS).unwrap_or_else(|error| panic!("{body:?}: {error}"));
        let count: usize = families.iter().map(|family| family.samples.len()).sum();
        assert_eq!(count, samples, "{body:?}");
    }
    let body = "# HELP x first\n# HELP x second\n# TYPE x gauge\n# TYPE x gauge\n# UNIT x seconds\nx{ a = \"1\" , } 1\nx{b=\"2\"}\t2\ny 3\nx{c=\"3\"}  3\n";
    let families = read(body);
    assert_eq!(
        (
            families[0].help.as_str(),
            families[0].unit.as_str(),
            families[0].samples.len()
        ),
        ("second", "", 3)
    );
    let family = read("# TYPE c counter\nc 1\nc_total 2\n");
    let names: Vec<&str> = family[0]
        .samples
        .iter()
        .map(|sample| sample.name.as_str())
        .collect();
    assert_eq!(names, ["c", "c_total"]);
    assert_eq!(read("# TYPE h histogram\nh_bucket{le=\"+Inf\"} 1\nh_count 1\nh_sum 1\n# TYPE h_created gauge\nh_created 1.7e9\n").len(), 2);
    let family = read("# TYPE x gauge\n# TYPE x gauge\nx{a=\"\",b=\"1\"} 1\n");
    assert_eq!(
        family[0].samples[0].labels,
        vec![("b".to_owned(), "1".to_owned())]
    );
}

#[test]
fn a_scrape_becomes_gauges_cumulative_sums_explicit_histograms_and_summaries() {
    let families = read(PROMETHEUS_BODY);
    let outcome = ScrapeOutcome {
        up: true,
        duration_seconds: 0.25,
        samples: 13,
        scraped_at_ns: AT_NS,
        families: &families,
    };
    let (bodies, points) = scrape_requests(&identity(), &outcome, 2000, 4 << 20).unwrap();
    assert_eq!(points, 3 + 1 + 2 + 1 + 1 + 1);
    let metrics = decoded(&bodies);
    assert_eq!(gauge(&metrics["pg_up"]), [1.0]);
    assert_eq!(metrics["pg_up"].description, "Whether the database is up.");
    let Some(Data::Sum(sum)) = &metrics["http_requests_total"].data else {
        panic!("a sum")
    };
    assert_eq!((sum.aggregation_temporality, sum.is_monotonic), (2, true));
    assert_eq!(
        sum.data_points[0].time_unix_nano,
        1_731_492_000_000 * 1_000_000
    );
    assert_eq!(labels(&sum.data_points[0].attributes)["method"], "get");
    assert_eq!(sum.data_points[1].time_unix_nano, AT_NS);
    let Some(Data::Histogram(histogram)) = &metrics["request_seconds"].data else {
        panic!("a histogram")
    };
    let point = &histogram.data_points[0];
    assert_eq!(histogram.aggregation_temporality, 2);
    assert_eq!(
        (
            point.explicit_bounds.clone(),
            point.bucket_counts.clone(),
            point.count,
            point.sum
        ),
        (vec![0.1, 0.5], vec![2, 3, 1], 6, Some(1.75))
    );
    assert_eq!(
        labels(&point.attributes),
        BTreeMap::from([("route".to_owned(), "/x".to_owned())])
    );
    let Some(Data::Summary(summary)) = &metrics["gc_seconds"].data else {
        panic!("a summary")
    };
    let point = &summary.data_points[0];
    let quantiles: Vec<(f64, f64)> = point
        .quantile_values
        .iter()
        .map(|q| (q.quantile, q.value))
        .collect();
    assert_eq!(
        (point.count, point.sum, quantiles),
        (300, 4.2, vec![(0.5, 0.01)])
    );
    assert_eq!(gauge(&metrics["no_type_declared"]), [7.5]);
}

#[test]
fn label_order_has_no_meaning_so_one_histogram_stays_one() {
    let metrics = stored("# TYPE request_seconds histogram\nrequest_seconds_bucket{route=\"/x\",method=\"get\",le=\"0.1\"} 2\nrequest_seconds_bucket{le=\"+Inf\",method=\"get\",route=\"/x\"} 6\nrequest_seconds_sum{method=\"get\",route=\"/x\"} 1.75\nrequest_seconds_count{route=\"/x\",method=\"get\"} 6\n").unwrap();
    let Some(Data::Histogram(histogram)) = &metrics["request_seconds"].data else {
        panic!()
    };
    assert_eq!(histogram.data_points.len(), 1);
    let point = &histogram.data_points[0];
    assert_eq!(
        (point.count, point.sum, point.bucket_counts.clone()),
        (6, Some(1.75), vec![2, 4])
    );
}

#[test]
fn a_point_is_built_only_from_samples_that_keep_its_types_rules() {
    let cases = [
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 2\nh_bucket{le=\"+Inf\"} 6\nh_count 7\n", "line 4: a histogram count that is not its +Inf bucket"),
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 2\nh_bucket{le=\"1.0\"} 3\nh_bucket{le=\"+Inf\"} 3\n", "line 3: a histogram bucket bound given twice"),
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 2.5\nh_bucket{le=\"+Inf\"} 3\n", "line 2: a histogram bucket that is not a whole count"),
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 5\nh_bucket{le=\"+Inf\"} 3\n", "line 3: histogram buckets that go down"),
        ("# TYPE h histogram\nh_bucket{le=\"fast\"} 1\nh_bucket{le=\"+Inf\"} 1\n", "line 2: a le label that is missing or not a number"),
        ("# TYPE h histogram\nh_bucket 1\n", "line 2: a le label that is missing or not a number"),
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 1\n", "line 2: a histogram with neither a +Inf bucket nor a count"),
        ("# TYPE h histogram\nh_bucket{le=\"1\"} 4\nh_count 3\n", "line 3: a histogram count below its last bucket"),
        ("# TYPE h histogram\nh_bucket{le=\"+Inf\",route=\"/a\"} 1\nh_count{route=\"/b\"} 1\n", "line 3: a histogram count with no buckets"),
        ("# TYPE h histogram\nh_bucket{le=\"-Inf\"} 0\nh_bucket{le=\"+Inf\"} 1\n", "line 2: a histogram bucket bound of -Inf"),
        ("# TYPE s summary\ns_count 2.5\n", "line 2: a summary count that is not a whole count"),
        ("# TYPE s summary\ns{quantile=\"1.5\"} 3\n", "line 2: a quantile outside 0 to 1"),
        ("# TYPE s summary\ns 3\n", "line 2: a quantile label that is missing or not a number"),
        ("# TYPE h histogram\nh_bucket{le=\"1_0\"} 1\nh_bucket{le=\"+Inf\"} 1\n", "line 2: a le label that is missing or not a number"),
        ("# TYPE s summary\ns{quantile=\"0.5\"} 3\ns{quantile=\"0.50\"} 4\n", "line 3: a quantile given twice"),
        ("# TYPE s summary\ns_sum{quantile=\"0.5\"} 3\n", "line 2: a summary's sum or count with a quantile label"),
        ("# TYPE h histogram\nh_bucket{le=\"+Inf\"} 1\nh 5\n", "line 3: a sample a histogram does not have"),
        ("# TYPE c_total counter\nc_total -1\n", "line 2: a counter below zero"),
    ];
    for (body, message) in cases {
        let error = stored(body).expect_err(body);
        assert!(error.starts_with(message), "{body:?}: {error}");
    }
    for body in [
        "# TYPE x info\nx_info 2\n# EOF\n",
        "# TYPE x info\nx_info NaN\n# EOF\n",
        "# TYPE x stateset\nx{x=\"ready\"} 2\n# EOF\n",
    ] {
        let families = parse(body, 10, OPENMETRICS).unwrap();
        let error = requests(&families, true, 4 << 20).expect_err(body);
        assert_eq!(error, "line 2: a value its metric type does not have");
    }
}

#[test]
fn counters_created_summaries_and_histograms_without_inf_are_stored_as_the_receiver_does() {
    let metrics = stored("# TYPE widgets_created counter\nwidgets_created 7\n").unwrap();
    assert!(metrics.contains_key("widgets_created"));
    let companion = parse(
        "# TYPE jobs counter\njobs_total 3\njobs_created 1731400000\n# EOF\n",
        10,
        "",
    )
    .unwrap();
    let metrics = decoded(&requests(&companion, true, 4 << 20).unwrap());
    assert!(metrics.contains_key("jobs_total") && !metrics.contains_key("jobs_created"));
    let metrics =
        stored("# TYPE s summary\ns{quantile=\"0.99\"} 9\ns{quantile=\"0.5\"} 5\ns_count 2\n")
            .unwrap();
    let Some(Data::Summary(summary)) = &metrics["s"].data else {
        panic!()
    };
    let ranks: Vec<(f64, f64)> = summary.data_points[0]
        .quantile_values
        .iter()
        .map(|q| (q.quantile, q.value))
        .collect();
    assert_eq!(ranks, [(0.5, 5.0), (0.99, 9.0)]);
    let metrics =
        stored("# TYPE h histogram\nh_bucket{le=\"1\"} 2\nh_bucket{le=\"5\"} 3\nh_count 4\n")
            .unwrap();
    let Some(Data::Histogram(histogram)) = &metrics["h"].data else {
        panic!()
    };
    let point = &histogram.data_points[0];
    assert_eq!(
        (
            point.explicit_bounds.clone(),
            point.bucket_counts.clone(),
            point.count
        ),
        (vec![1.0, 5.0], vec![2, 1, 1], 4)
    );
}

#[test]
fn one_data_point_too_large_for_a_request_fails_the_scrape_and_requests_split_with_up_last() {
    let huge = format!("x{{label=\"{}\"}} 1\n", "a".repeat(4096));
    let error = requests(&read(&huge), true, 2048).unwrap_err();
    assert!(
        error.starts_with("one data point is larger than"),
        "{error}"
    );
    let names: Vec<String> = decoded(&requests(&read("x 1\n"), true, 2048).unwrap())
        .into_keys()
        .collect();
    assert_eq!(
        names,
        [
            "scrape_duration_seconds",
            "scrape_samples_scraped",
            "up",
            "x"
        ]
    );
    let body: String = (0..50).map(|n| format!("m{n} {n}\n")).collect();
    let families = read(&body);
    let outcome = ScrapeOutcome {
        up: true,
        duration_seconds: 0.1,
        samples: 50,
        scraped_at_ns: AT_NS,
        families: &families,
    };
    let (bodies, points) = scrape_requests(&identity(), &outcome, 7, 4 << 20).unwrap();
    assert_eq!((bodies.len(), points), (8, 53));
    let last = decoded(&bodies[bodies.len() - 1..]);
    let request = ExportMetricsServiceRequest::decode(bodies[bodies.len() - 1].as_slice()).unwrap();
    let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
    assert_eq!(metrics.last().unwrap().name, "up");
    assert!(last.contains_key("up"));
}

#[test]
fn an_endpoints_own_up_and_scrape_series_are_stored_as_exported() {
    let metrics = stored("# TYPE up gauge\nup 0\nexported_up 7\n# TYPE scrape_duration_seconds histogram\nscrape_duration_seconds_bucket{le=\"+Inf\"} 3\nscrape_duration_seconds_count 3\nother 1\n").unwrap();
    assert_eq!(gauge(&metrics["up"]), [1.0]);
    assert_eq!(gauge(&metrics["exported_exported_up"]), [0.0]);
    assert_eq!(gauge(&metrics["exported_up"]), [7.0]);
    let Some(Data::Histogram(histogram)) = &metrics["exported_scrape_duration_seconds"].data else {
        panic!()
    };
    assert_eq!(histogram.data_points[0].count, 3);
    assert_eq!(gauge(&metrics["scrape_duration_seconds"]).len(), 1);
    assert!(metrics.contains_key("other"));
    let renamed = stored_families(&read("up 0\n"));
    assert_eq!(renamed[0].name, "exported_up");
    assert_eq!(renamed[0].samples[0].name, "exported_up");
    assert_eq!(stored_families(&renamed), renamed);
}

#[test]
fn every_scrape_carries_its_own_liveness_and_one_stable_resource() {
    let ok = decoded(&requests(&[], true, 4 << 20).unwrap());
    assert_eq!(gauge(&ok["up"]), [1.0]);
    let outcome = ScrapeOutcome {
        up: false,
        duration_seconds: 10.0,
        samples: 0,
        scraped_at_ns: AT_NS,
        families: &[],
    };
    let (failed, points) = scrape_requests(&identity(), &outcome, 2000, 4 << 20).unwrap();
    let down = decoded(&failed);
    assert_eq!(points, 3);
    assert_eq!(gauge(&down["up"]), [0.0]);
    assert_eq!(gauge(&down["scrape_duration_seconds"]), [10.0]);
    assert_eq!(gauge(&down["scrape_samples_scraped"]), [0.0]);
    let request = ExportMetricsServiceRequest::decode(failed[0].as_slice()).unwrap();
    let resource = request.resource_metrics[0].resource.as_ref().unwrap();
    let expected: BTreeMap<String, String> = [
        ("service.name", "supabase-abcdefghij"),
        ("service.instance.id", "abcdefghij.supabase.co:443"),
        ("server.address", "abcdefghij.supabase.co"),
        ("server.port", "443"),
        ("url.scheme", "https"),
        ("struct.bridge", "metric_scrape"),
        ("struct.scrape.endpoint_id", "e-1"),
        ("struct.scrape.preset", "supabase"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect();
    assert_eq!(labels(&resource.attributes), expected);
    assert_eq!(
        request.resource_metrics[0].scope_metrics[0]
            .scope
            .as_ref()
            .unwrap()
            .name,
        "struct.metric_scrape"
    );
}

fn ask(
    preset: &str,
    change: impl FnOnce(&mut EndpointRequest),
) -> Result<(String, String, Auth), Invalid> {
    let mut request = EndpointRequest {
        preset: preset.into(),
        enabled: true,
        ..EndpointRequest::default()
    };
    change(&mut request);
    resolve(&request).map(|resolved| (resolved.name, resolved.url, resolved.auth))
}

#[test]
fn presets_fill_in_the_url_and_the_sign_in() {
    let keys: Vec<&str> = PRESETS.iter().map(|preset| preset.key).collect();
    assert_eq!(
        keys,
        [
            "supabase",
            "temporal_cloud",
            "redpanda_cloud",
            "clickhouse_cloud",
            "generic"
        ]
    );
    let (name, url, auth) = ask("supabase", |r| {
        r.parameters = vec![("projectRef".into(), "abcdefghij".into())];
        r.password = Some("sb_secret_x".into());
    })
    .unwrap();
    assert_eq!(
        (name.as_str(), url.as_str()),
        (
            "supabase-abcdefghij",
            "https://abcdefghij.supabase.co/customer/v1/privileged/metrics"
        )
    );
    assert_eq!(
        auth,
        Auth::Basic {
            username: "service_role".into(),
            password: "sb_secret_x".into()
        }
    );
    let (name, url, auth) = ask("temporal_cloud", |r| r.token = Some("tmprl_key".into())).unwrap();
    assert_eq!(
        (name.as_str(), url.as_str()),
        ("temporal-cloud", "https://metrics.temporal.io/v1/metrics")
    );
    assert_eq!(
        auth,
        Auth::Bearer {
            token: "tmprl_key".into()
        }
    );
    let (_, url, auth) = ask("clickhouse_cloud", |r| {
        r.parameters = vec![
            ("organization_id".into(), "org-1".into()),
            ("serviceId".into(), "svc-2".into()),
        ];
        r.username = Some("key-id".into());
        r.password = Some("key-secret".into());
    })
    .unwrap();
    assert_eq!(url, "https://api.clickhouse.cloud/v1/organizations/org-1/services/svc-2/prometheus?filtered_metrics=true");
    assert_eq!(
        auth,
        Auth::Basic {
            username: "key-id".into(),
            password: "key-secret".into()
        }
    );
    let (_, url, auth) = ask("redpanda_cloud", |r| {
        r.url = Some("https://console-1a2b.c3d4.fmc.prd.cloud.redpanda.com/api/cloud/prometheus/public_metrics".into());
        r.password = Some("pw".into());
    })
    .unwrap();
    assert!(url.ends_with("/api/cloud/prometheus/public_metrics"));
    assert_eq!(
        auth,
        Auth::Basic {
            username: "prometheus".into(),
            password: "pw".into()
        }
    );
    let (name, _, auth) = ask("generic", |r| {
        r.url = Some("https://metrics.example.com/metrics".into());
        r.name = Some("billing-db".into());
    })
    .unwrap();
    assert_eq!((name.as_str(), auth), ("billing-db", Auth::None));
}

type Change = Box<dyn FnOnce(&mut EndpointRequest)>;

#[test]
fn an_endpoint_that_cannot_work_is_refused_with_what_is_missing() {
    let cases: Vec<(&str, Change, &str)> = vec![
        (
            "supabase",
            Box::new(|r| r.password = Some("x".into())),
            "needs project_ref",
        ),
        (
            "supabase",
            Box::new(|r| {
                r.parameters = vec![("project_ref".into(), "abc/../x".into())];
                r.password = Some("x".into());
            }),
            "needs project_ref",
        ),
        (
            "supabase",
            Box::new(|r| r.parameters = vec![("project_ref".into(), "abcdefghij".into())]),
            "username and a password",
        ),
        (
            "supabase",
            Box::new(|r| {
                r.parameters = vec![("project_ref".into(), "abcdefghij".into())];
                r.password = Some("x".into());
                r.url = Some("https://evil.example/m".into());
            }),
            "fixed URL",
        ),
        (
            "supabase",
            Box::new(|r| {
                r.parameters = vec![("project_ref".into(), "abcdefghij".into())];
                r.password = Some("x".into());
                r.username = Some("postgres".into());
            }),
            "uses the username service_role",
        ),
        (
            "temporal_cloud",
            Box::new(|r| {
                r.auth_type = Some("basic".into());
                r.username = Some("u".into());
                r.password = Some("p".into());
            }),
            "bearer credentials",
        ),
        (
            "redpanda_cloud",
            Box::new(|r| r.password = Some("pw".into())),
            "needs the endpoint's URL",
        ),
        (
            "generic",
            Box::new(|r| r.url = Some("https://metrics.example.com/metrics".into())),
            "needs a name",
        ),
        (
            "generic",
            Box::new(|r| {
                r.url = Some("https://metrics.example.com/metrics?token=secret-value".into());
                r.name = Some("svc".into());
            }),
            "can't carry a query string",
        ),
        ("planetscale", Box::new(|_| {}), "Unknown preset"),
    ];
    for (preset, change, message) in cases {
        match ask(preset, change) {
            Err(Invalid::Endpoint(text)) => assert!(text.contains(message), "{preset}: {text}"),
            other => panic!("{preset}: {other:?}"),
        }
    }
}

#[test]
fn a_scrape_url_is_an_http_address_without_credentials_or_a_callers_query() {
    for url in [
        "https://user:pw@metrics.example.com/metrics",
        "https://metrics.example.com/metrics#frag",
        "ftp://metrics.example.com/metrics",
        "https://metrics.example.com/metrics?token=secret-value",
        "https://metrics.example.com/m?a=b",
        "https://metrics.example.com:0/m",
        "https://metrics.example.com/a b",
    ] {
        assert_eq!(scrape_url(url, false), Err(Invalid::UnsafeUrl), "{url}");
    }
    assert_eq!(
        scrape_url("https://metrics.example.com/metrics/", false).unwrap(),
        "https://metrics.example.com/metrics/"
    );
    assert_eq!(
        scrape_url("https://Metrics.Example.com:9100/metrics", false).unwrap(),
        "https://metrics.example.com:9100/metrics"
    );
    let template = "https://api.clickhouse.cloud/v1/organizations/o-1/services/s-1/prometheus?filtered_metrics=true";
    assert_eq!(scrape_url(template, true).unwrap(), template);
    for url in [
        "https://metrics.example.com/m?next=https://evil.example/",
        "https://metrics.example.com/m?a=b c",
    ] {
        assert_eq!(scrape_url(url, true), Err(Invalid::UnsafeUrl), "{url}");
    }
}
