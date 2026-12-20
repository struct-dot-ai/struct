//! Trace statements over today's view and typed spans test the span name, the encoding and the
//! contribution first, in a fixed order; log statements over typed events keep ClickHouse's order.
//! These suites check that the answers are the ones the filters define, at the edges the order
//! could move: records on and beyond the
//! requested range, a typed record past the 30-day cutoff, an absent measure, an `OR` whose other
//! arm matches another name, a name inequality, a filter with no name, a grouped count and a
//! derived field over the event name. Expected values are worked out by hand from the records.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::ClickHouse;
use wide_support::{answer, answer_from, catalog_row, connection, encoding_id};

const DATABASE: &str = "struct_api_typed_filter_order";

fn event_definition() -> String {
    json!({
        "definition_id": "def_checkout", "event_name": "checkout.completed", "kind": "event",
        "output_id": "out_checkout", "severity": "info", "static": [], "version": 1,
        "fields": [{"name": "amount", "type": "int"}, {"name": "tier", "type": "string"}],
    })
    .to_string()
}

fn span_definition() -> String {
    json!({
        "definition_id": "def_charge", "kind": "span", "output_id": "out_charge", "static": [],
        "version": 1, "span_kind": "server", "span_name": {"literal": "charge"},
        "fields": [{"name": "tier", "type": "string"}],
    })
    .to_string()
}

fn at_micros(at: DateTime<Utc>) -> String {
    format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros())
}

/// Today's logs: (event name, amount, tier, time).
fn logs(at: DateTime<Utc>) -> Vec<(&'static str, i64, &'static str, DateTime<Utc>)> {
    let base = at - TimeDelta::minutes(30);
    vec![
        ("checkout.completed", 5, "pro", base),
        (
            "checkout.completed",
            7,
            "free",
            base + TimeDelta::seconds(1),
        ),
        ("refund", 3, "pro", base + TimeDelta::seconds(2)),
        ("", 1, "pro", base + TimeDelta::seconds(3)),
        ("checkout.completed", 100, "pro", at - TimeDelta::hours(2)),
        ("checkout.completed", 200, "pro", at + TimeDelta::minutes(5)),
    ]
}

/// Typed checkout events: (amount, or None when absent, tier, time).
fn events(
    at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<(Option<i64>, &'static str, DateTime<Utc>)> {
    let base = at - TimeDelta::minutes(30);
    vec![
        (Some(11), "pro", base),
        (None, "free", base + TimeDelta::seconds(1)),
        (Some(1000), "pro", at - TimeDelta::hours(2)),
        (Some(2000), "pro", at + TimeDelta::minutes(5)),
        (Some(13), "pro", now - TimeDelta::days(29)),
        (Some(17), "pro", now - TimeDelta::days(31)),
    ]
}

/// Spans, today's and typed: (name, tier, duration in ms, time, typed).
fn spans(at: DateTime<Utc>) -> Vec<(&'static str, &'static str, i64, DateTime<Utc>, bool)> {
    let base = at - TimeDelta::minutes(30);
    vec![
        ("charge", "pro", 10, base, false),
        ("charge", "free", 20, base + TimeDelta::seconds(1), false),
        ("refund", "pro", 30, base + TimeDelta::seconds(2), false),
        ("charge", "pro", 40, at - TimeDelta::hours(2), false),
        ("charge", "pro", 50, base + TimeDelta::seconds(3), true),
        ("charge", "free", 60, base + TimeDelta::seconds(4), true),
        ("charge", "pro", 70, at + TimeDelta::minutes(5), true),
    ]
}

async fn store(admin: &ClickHouse, at: DateTime<Utc>, now: DateTime<Utc>) {
    let (_, event) = encoding_id(2);
    let (_, span) = encoding_id(3);
    let rows: Vec<String> = logs(at)
        .iter()
        .map(|(name, amount, tier, time)| {
            format!(
                "({}, 'wide-shop', 'INFO', 9, '', map('amount', '{amount}', 'tier', '{tier}'), \
                 map('service.name', 'wide-shop'), '{name}')",
                at_micros(*time)
            )
        })
        .collect();
    let events: Vec<String> = events(at, now)
        .iter()
        .enumerate()
        .map(|(i, (amount, tier, time))| {
            // Field 1 (amount) in the pack's first four bits: 1 when missing; field 2 captured.
            let pack = u32::from(amount.is_none());
            format!(
                "('wide-shop', {event}, {event}, 7, {}, unhex('00112233445566778899aabbccddeeff'), \
                 {i}, {pack}, {}, '{tier}', {})",
                at_micros(*time),
                amount.unwrap_or(0),
                at_micros(*time),
            )
        })
        .collect();
    let today_spans: Vec<String> = spans(at)
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.4)
        .map(|(i, (name, tier, ms, time, _))| {
            format!(
                "({}, '5bf92f3577b34da6a3ce929d0e0e473{i}', '00f067aa0ba902b{i}', 'wide-shop', \
                 '{name}', map('tier', '{tier}'), map('service.name', 'wide-shop'), {})",
                at_micros(*time),
                ms * 1_000_000
            )
        })
        .collect();
    let typed_spans: Vec<String> = spans(at)
        .iter()
        .enumerate()
        .filter(|(_, s)| s.4)
        .map(|(i, (_, tier, ms, time, _))| {
            format!(
                "('wide-shop', {span}, {span}, 7, 0, 1, {}, {}, \
                 unhex('5bf92f3577b34da6a3ce929d0e0e474{i}'), unhex('00f067aa0ba903b{i}'), \
                 unhex('0000000000000000'), 1, 'Unset', '', 'complete', 'complete', 0, '{tier}')",
                at_micros(*time),
                ms * 1_000_000,
            )
        })
        .collect();
    let span_fields = [("tier".to_string(), "string")];
    let catalog =
        catalog_row(span, &span_fields, -1).replacen("'Internal', ''", "'Server', 'charge'", 1);
    for statement in [
        format!(
            "INSERT INTO {DATABASE}.otel_logs (Timestamp, ServiceName, SeverityText, \
             SeverityNumber, Body, LogAttributes, ResourceAttributes, EventName) VALUES {}",
            rows.join(", ")
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
             ResourceId, Timestamp, BatchSeed, Position, StatePack, Int1, Str1, IngestedAt) \
             VALUES {}",
            events.join(", ")
        ),
        format!(
            "INSERT INTO {DATABASE}.otel_traces (Timestamp, TraceId, SpanId, ServiceName, \
             SpanName, SpanAttributes, ResourceAttributes, Duration) VALUES {}",
            today_spans.join(", ")
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_spans (ServiceName, EncodingId, BindingId, \
             ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, \
             ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
             ContributionCompletion, StatePack, Str1) VALUES {}",
            typed_spans.join(", ")
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_bindings VALUES \
             ({event}, {event}, 'checkout.obs', '', 1, NULL, NULL, NULL, now()), \
             ({span}, {span}, 'charge.obs', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_resources VALUES \
             (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {DATABASE}.observation_encodings (EncodingId, SpanKind, \
             SpanNameLiteral, SpanNameField, FieldNames, FieldSlots, StaticAttributes, \
             LastSeen) VALUES {catalog}"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
}

/// A table's rows: each group and its value of the one query.
type Rows = Vec<(String, Value)>;

/// The page's rows, sorted by group.
fn rows(page: &Value) -> Rows {
    let rows = page["result"]["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("{page}"));
    let mut out: Vec<(String, Value)> = rows
        .iter()
        .map(|row| {
            (
                row["group"].as_str().unwrap_or_default().to_string(),
                row["values"]["q"].clone(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn document(query: Value, derived: Option<Value>) -> Value {
    let mut query = query;
    query["name"] = json!("q");
    let mut document = json!({"result": "table", "queries": [query]});
    if let Some(derived) = derived {
        document["derived"] = derived;
    }
    document
}

fn one(value: f64) -> Rows {
    vec![(String::new(), json!(value))]
}

#[tokio::test]
#[ignore]
async fn typed_reads_in_a_fixed_order_answer_what_their_filters_define() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let now = Utc::now();
    let at = now.duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    store(&admin, at, now).await;
    let encodings = vec![
        (encoding_id(2).0, event_definition()),
        (encoding_id(3).0, span_definition()),
    ];
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let logs = |aggregation: &str, filter: &str| json!({"signal": "logs", "aggregation": aggregation, "filter": filter});
    let checkout = "log.event_name = 'checkout.completed'";

    // In [at - 1 h, at + 1 min]: two checkout logs and two typed checkout events, one without an
    // amount. The records two hours back, the ones after the end and the old typed ones stay out.
    let cases: Vec<(&str, Value, Rows)> = vec![
        ("count by name", logs("count()", checkout), one(4.0)),
        (
            "sum by name, absent amount",
            logs("sum(amount)", checkout),
            one(23.0),
        ),
        (
            "name and tier",
            logs("count()", &format!("{checkout} AND tier = 'pro'")),
            one(2.0),
        ),
        (
            "name or tier: the refund and the unnamed log stay",
            logs("count()", &format!("{checkout} OR tier = 'pro'")),
            one(6.0),
        ),
        (
            "name inequality",
            logs("count()", "log.event_name != 'checkout.completed'"),
            one(2.0),
        ),
        ("no name", logs("count()", "tier = 'pro'"), one(4.0)),
    ];
    for (case, query, expected) in cases {
        let page = answer(&telemetry, at, document(query, None)).await;
        assert_eq!(rows(&page), expected, "{case}: {page}");
    }

    let grouped = json!({"signal": "logs", "aggregation": "count()", "filter": checkout,
                         "groupBy": ["tier"]});
    let page = answer(&telemetry, at, document(grouped, None)).await;
    let groups = rows(&page);
    assert_eq!(groups.len(), 2, "{page}");
    for (group, value) in &groups {
        assert_eq!(value, &json!(2.0), "{group}: {page}");
    }

    let derived = json!([{"name": "#buy", "signal": "logs", "field": "log.event_name",
                          "kind": "map", "values": {"checkout.completed": "buy"},
                          "default": "other"}]);
    let page = answer(
        &telemetry,
        at,
        document(logs("count()", "#buy = 'buy'"), Some(derived.clone())),
    )
    .await;
    assert_eq!(rows(&page), one(4.0), "derived name: {page}");
    let page = answer(
        &telemetry,
        at,
        document(
            logs("count()", &format!("#buy = 'other' OR {checkout}")),
            Some(derived),
        ),
    )
    .await;
    assert_eq!(rows(&page), one(6.0), "derived or name: {page}");

    // Over 40 days: the checkout log and typed event two hours back count too, and the typed
    // event 29 days back; the one 31 days back is past the typed relation's 30-day cutoff.
    let page = answer_from(
        &telemetry,
        at,
        at - TimeDelta::days(40),
        document(logs("count()", checkout), None),
    )
    .await;
    assert_eq!(rows(&page), one(7.0), "40 days: {page}");

    // Spans named `charge` in the hour: two of today's and two typed; the refund, the one two
    // hours back and the typed one after the end stay out.
    let traces = |aggregation: &str, filter: &str| json!({"signal": "traces", "aggregation": aggregation, "filter": filter});
    let charge = "span.name = 'charge'";
    let cases: Vec<(&str, Value, Rows)> = vec![
        ("span count by name", traces("count()", charge), one(4.0)),
        (
            "span name and tier",
            traces("count()", &format!("{charge} AND tier = 'pro'")),
            one(2.0),
        ),
        (
            "span max duration by name and tier",
            traces("max(duration)", &format!("{charge} AND tier = 'pro'")),
            one(50.0),
        ),
        (
            "span name or tier",
            traces("count()", &format!("{charge} OR tier = 'pro'")),
            one(5.0),
        ),
        (
            "span name inequality",
            traces("count()", "span.name != 'charge'"),
            one(1.0),
        ),
    ];
    for (case, query, expected) in cases {
        let page = answer(&telemetry, at, document(query, None)).await;
        assert_eq!(rows(&page), expected, "{case}: {page}");
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}
