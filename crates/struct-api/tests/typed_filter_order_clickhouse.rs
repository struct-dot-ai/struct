//! Trace statements over today's view and typed spans test the span name, the encoding and the
//! contribution first, in a fixed order; log statements over typed events keep ClickHouse's order.
//! These suites check that the answers are the ones the filters define, at the edges the order
//! could move: records on and beyond the requested range's ends, typed records on both sides of
//! the 30-day cutoff, an absent measure, an `OR` whose other arm matches another name, a name
//! inequality, an empty name, a filter with no name, a grouped count and a derived field over the
//! name. The trace suite adds spans whose name is a field, spans merged from a creator and an
//! update, one whose update overwrote a value the filter tests, and one whose update never came.
//! A third suite requires two values that no one encoding carries, so only spans merged from a
//! creator and an update can match: it adds a later record overwriting a value, updates written
//! again, a creator written twice, and spans outside the range or past the 30-day cutoff.
//! Expected values are worked out by hand from the records.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::ClickHouse;
use wide_support::{
    answer, answer_from, catalog_row, connection, encoding_id, slot_values, Spec, SLOT_COLUMNS,
};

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

const TRACES_DATABASE: &str = "struct_api_typed_trace_filter_order";
const SPAN_NAME: &str = "struct.span.name";

/// A narrow span encoding: its number, its definition and its catalog row.
struct SpanEncoding {
    seed: usize,
    label: &'static str,
    fields: Vec<(String, &'static str)>,
    /// The definition's literal span name, or `None` for a name read from `struct.span.name`
    /// when that is a field, and no name otherwise (an update).
    literal: Option<&'static str>,
}

impl SpanEncoding {
    fn new(seed: usize, label: &'static str, named: bool, literal: Option<&'static str>) -> Self {
        let mut fields = Vec::new();
        if named {
            fields.push((SPAN_NAME.to_string(), "string"));
        }
        fields.push(("tier".to_string(), "string"));
        fields.push(("amount".to_string(), "int"));
        SpanEncoding {
            seed,
            label,
            fields,
            literal,
        }
    }

    /// An encoding of the string fields `fields`: a creator named `literal`, or an update.
    fn strings(
        seed: usize,
        label: &'static str,
        literal: Option<&'static str>,
        fields: &[&str],
    ) -> Self {
        SpanEncoding {
            seed,
            label,
            fields: fields.iter().map(|f| (f.to_string(), "string")).collect(),
            literal,
        }
    }

    fn number(&self) -> u64 {
        encoding_id(self.seed).1
    }

    fn named(&self) -> bool {
        self.fields[0].0 == SPAN_NAME
    }

    fn definition(&self) -> String {
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|(name, kind)| json!({"name": name, "type": kind}))
            .collect();
        let mut definition = json!({
            "definition_id": format!("def_{}", self.label), "kind": "span",
            "output_id": format!("out_{}", self.label), "static": [], "version": 1,
            "fields": fields,
        });
        if let Some(literal) = self.literal {
            definition["span_name"] = json!({"literal": literal});
            definition["span_kind"] = json!("internal");
        } else if self.named() {
            definition["span_name"] = json!({"field": SPAN_NAME});
            definition["span_kind"] = json!("internal");
        }
        definition.to_string()
    }

    fn catalog_row(&self) -> String {
        let row = catalog_row(
            self.number(),
            &self.fields,
            if self.named() { 0 } else { -1 },
        );
        row.replacen(
            "'Internal', ''",
            &format!("'Internal', '{}'", self.literal.unwrap_or_default()),
            1,
        )
    }

    /// A contribution's fields: the span's name when the encoding has that field, the tier and
    /// the amount, `None` for one that is missing.
    fn values(&self, name: &str, tier: Option<&str>, amount: Option<i64>) -> Vec<Spec> {
        let mut out = Vec::new();
        if self.named() {
            out.push(Spec {
                kind: "string",
                text: name.to_string(),
                state: 0,
            });
        }
        out.push(Spec {
            kind: "string",
            text: tier.unwrap_or_default().to_string(),
            state: if tier.is_some() { 0 } else { 1 },
        });
        out.push(Spec {
            kind: "int",
            text: amount.map(|a| a.to_string()).unwrap_or_default(),
            state: if amount.is_some() { 0 } else { 1 },
        });
        out
    }
}

/// One contribution of typed span `span`: the `index`-th of `of`.
fn contribution(
    encoding: &SpanEncoding,
    at: DateTime<Utc>,
    span: u64,
    index: u8,
    of: u16,
    fields: &[Spec],
) -> String {
    let number = encoding.number();
    format!(
        "('wide-shop', {number}, {number}, 7, {index}, {of}, {}, 1000000, \
         unhex('5bf92f3577b34da6a3ce929d0e0e4736'), unhex('{span:016x}'), \
         unhex('0000000000000000'), 1, 'Unset', '', 'complete', 'complete', {})",
        at_micros(at),
        slot_values(fields),
    )
}

/// Write `today` and `typed` rows into `database`'s spans, with the catalog of `encodings`, and
/// a reader that knows their definitions.
async fn store_spans(
    admin: &ClickHouse,
    database: &str,
    today: &[String],
    typed: &[String],
    encodings: &[&SpanEncoding],
) -> Telemetry {
    let bindings: Vec<String> = encodings
        .iter()
        .map(|e| {
            let n = e.number();
            format!(
                "({n}, {n}, 'obs.{}', '', 1, NULL, NULL, NULL, now())",
                e.label
            )
        })
        .collect();
    let catalog: Vec<String> = encodings.iter().map(|e| e.catalog_row()).collect();
    for statement in [
        format!(
            "INSERT INTO {database}.otel_traces (Timestamp, TraceId, SpanId, ServiceName, \
             SpanName, SpanAttributes, ResourceAttributes, Duration) VALUES {}",
            today.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_spans (ServiceName, EncodingId, \
             BindingId, ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, \
             SpanId, ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
             ContributionCompletion, {SLOT_COLUMNS}) VALUES {}",
            typed.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_bindings VALUES {}",
            bindings.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_resources VALUES \
             (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {database}.observation_encodings (EncodingId, SpanKind, \
             SpanNameLiteral, SpanNameField, FieldNames, FieldSlots, StaticAttributes, \
             LastSeen) VALUES {}",
            catalog.join(", ")
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let definitions = encodings
        .iter()
        .map(|e| (encoding_id(e.seed).0, e.definition()))
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), database);
    Telemetry::new(Arc::new(reader)).with_encodings(Arc::new(StoredEncodings::new(1, definitions)))
}

/// Trace aggregates over today's spans and typed spans of a literal name, a name read from a field
/// and spans merged from a creator and an update. The query range is `[at - 1 h, at + 1 min)`.
#[tokio::test]
#[ignore]
async fn typed_trace_reads_in_a_fixed_order_answer_what_their_filters_define() {
    let admin = clickhouse_support::fresh(&connection(), TRACES_DATABASE, true).await;
    let now = Utc::now();
    let at = now.duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let start = at - TimeDelta::hours(1);
    let end = at + TimeDelta::minutes(1);
    let mid = at - TimeDelta::minutes(30);
    let s = TimeDelta::seconds;

    // Today's spans: (name, tier, amount, time). In range: T1-T5, T7 and T9; T6 is a second
    // before the start and T8 is at the end, which the range leaves out.
    let today = [
        ("charge", "pro", 5, mid),            // T1
        ("charge", "free", 7, mid + s(1)),    // T2
        ("refund", "pro", 3, mid + s(2)),     // T3
        ("", "pro", 1, mid + s(3)),           // T4
        ("charge", "pro", 100, start),        // T5
        ("charge", "pro", 200, start - s(1)), // T6
        ("charge", "pro", 300, end - s(1)),   // T7
        ("charge", "pro", 400, end),          // T8
        ("refund", "free", 9, mid + s(4)),    // T9
    ];
    let literal = SpanEncoding::new(4, "charge", false, Some("charge"));
    let variable = SpanEncoding::new(5, "named", true, None);
    let update = SpanEncoding::new(6, "update", false, None);

    // Typed spans: one contribution each, (encoding, name, tier, amount, time).
    let single = [
        (&literal, "charge", Some("pro"), Some(11), mid + s(5)), // Y1
        (&literal, "charge", Some("free"), None, mid + s(6)),    // Y2: no amount
        (&variable, "charge", Some("pro"), Some(13), mid + s(7)), // Y3
        (&variable, "refund", Some("pro"), Some(17), mid + s(8)), // Y4
        (&variable, "", Some("pro"), Some(19), mid + s(9)),      // Y5: an empty name
        (&literal, "charge", Some("pro"), Some(1000), start),    // Y6: at the start
        (&literal, "charge", Some("pro"), Some(2000), start - s(1)), // Y7
        (&literal, "charge", Some("pro"), Some(3000), end - s(1)), // Y8
        (&literal, "charge", Some("pro"), Some(4000), end),      // Y9: at the end
        (
            &literal,
            "charge",
            Some("pro"),
            Some(50),
            now - TimeDelta::days(29),
        ), // Y10
        (
            &literal,
            "charge",
            Some("pro"),
            Some(60),
            now - TimeDelta::days(31),
        ), // Y11
        (&variable, "refund", Some("free"), Some(23), mid + s(10)), // Y12
    ];
    // Spans merged from a `variable` creator named `charge` and `update`s: (creator tier and
    // amount, each update's tier and amount, contributions the span has, time).
    type Merged<'a> = (
        (&'a str, i64),
        Vec<(Option<&'a str>, Option<i64>)>,
        u16,
        DateTime<Utc>,
    );
    let merged: [Merged; 5] = [
        // M1: the update overwrites the creator's tier `free`; the span reads as pro and 31.
        (("free", 29), vec![(Some("pro"), Some(31))], 2, mid + s(11)),
        // M2: its update never arrived, so the span is incomplete: a filter that needs merged
        // fields leaves it out, while a filter on the creator's name alone still counts it.
        (("pro", 37), vec![], 2, mid + s(12)),
        // M3: the update misses its tier, so the creator's stays; reads as pro and 43.
        (("pro", 41), vec![(None, Some(43))], 2, mid + s(13)),
        // M4: just before the end; reads as pro and 47.
        (("pro", 45), vec![(Some("pro"), Some(47))], 2, end - s(1)),
        // M5: a second before the start.
        (("pro", 49), vec![(Some("pro"), Some(53))], 2, start - s(1)),
    ];

    let today_rows: Vec<String> = today
        .iter()
        .enumerate()
        .map(|(i, (name, tier, amount, time))| {
            format!(
                "({}, '5bf92f3577b34da6a3ce929d0e0e47{i:02}', '00f067aa0ba902{i:02}', 'wide-shop', \
                 '{name}', map('tier', '{tier}', 'amount', '{amount}'), \
                 map('service.name', 'wide-shop'), 1000000)",
                at_micros(*time)
            )
        })
        .collect();
    let mut typed_rows: Vec<String> = single
        .iter()
        .enumerate()
        .map(|(i, (encoding, name, tier, amount, time))| {
            let fields = encoding.values(name, *tier, *amount);
            contribution(encoding, *time, 0x0100 + i as u64, 0, 1, &fields)
        })
        .collect();
    for (i, ((tier, amount), updates, of, time)) in merged.iter().enumerate() {
        let span = 0x0200 + i as u64;
        let fields = variable.values("charge", Some(tier), Some(*amount));
        typed_rows.push(contribution(&variable, *time, span, 0, *of, &fields));
        for (j, (tier, amount)) in updates.iter().enumerate() {
            let fields = update.values("", *tier, *amount);
            typed_rows.push(contribution(
                &update,
                *time,
                span,
                j as u8 + 1,
                *of,
                &fields,
            ));
        }
    }
    let telemetry = store_spans(
        &admin,
        TRACES_DATABASE,
        &today_rows,
        &typed_rows,
        &[&literal, &variable, &update],
    )
    .await;
    let traces = |aggregation: &str, filter: &str| json!({"signal": "traces", "aggregation": aggregation, "filter": filter});
    let charge = "span.name = 'charge'";

    // In range: T1-T5, T7, T9, Y1-Y6, Y8, Y12, M1, M3 and M4, 18 spans, and M2. A filter that
    // reads only the name, which a creator gives, reads each span from its creator, so M2 counts;
    // one that reads a field an update may set merges each span's contributions first, and leaves
    // M2 out. Named `charge`: T1, T2, T5, T7, Y1, Y2, Y3, Y6, Y8, M1, M3 and M4, 12, and M2; of
    // the 12, T2 and Y2 are free, and M1's creator was free but its update made it pro. Named
    // `refund`: T3, T9, Y4, Y12. Unnamed: T4, Y5.
    let cases: Vec<(&str, Value, Rows)> = vec![
        ("count", traces("count()", charge), one(13.0)),
        (
            "sum, Y2 without an amount",
            traces("sum(amount)", charge),
            one(5.0 + 7.0 + 100.0 + 300.0 + 11.0 + 13.0 + 1000.0 + 3000.0 + 31.0 + 43.0 + 47.0),
        ),
        (
            "name and tier",
            traces("count()", &format!("{charge} AND tier = 'pro'")),
            one(10.0),
        ),
        (
            "name and the tier M1's update overwrote",
            traces("count()", &format!("{charge} AND tier = 'free'")),
            one(2.0),
        ),
        (
            "name or a tier only another name has here",
            traces("count()", &format!("{charge} OR tier = 'free'")),
            one(14.0),
        ),
        (
            "name or another name",
            traces("count()", &format!("{charge} OR span.name = 'refund'")),
            one(17.0),
        ),
        (
            "name inequality",
            traces("count()", "span.name != 'charge'"),
            one(6.0),
        ),
        ("empty name", traces("count()", "span.name = ''"), one(2.0)),
        (
            "nonempty name",
            traces("count()", "span.name != ''"),
            one(17.0),
        ),
        ("no name", traces("count()", "tier = 'pro'"), one(14.0)),
        (
            "an amount only typed spans have",
            traces(
                "count()",
                &format!("{charge} AND amount > 30 AND amount < 50"),
            ),
            one(3.0),
        ),
    ];
    for (case, query, expected) in cases {
        let page = answer(&telemetry, at, document(query, None)).await;
        assert_eq!(rows(&page), expected, "{case}: {page}");
    }

    let grouped = json!({"signal": "traces", "aggregation": "count()", "filter": charge,
                         "groupBy": ["tier"]});
    let page = answer(&telemetry, at, document(grouped, None)).await;
    let groups: Vec<f64> = rows(&page)
        .iter()
        .map(|(_, v)| v.as_f64().unwrap())
        .collect();
    assert_eq!(groups, vec![2.0, 10.0], "grouped by tier: {page}");

    let derived = json!([{"name": "#op", "signal": "traces", "field": "span.name",
                          "kind": "map", "values": {"charge": "pay"}, "default": "other"}]);
    for (case, filter, expected) in [
        ("derived name", "#op = 'pay'".to_string(), 13.0),
        ("derived default", "#op = 'other'".to_string(), 6.0),
        (
            "derived default or name",
            format!("#op = 'other' OR {charge}"),
            19.0,
        ),
    ] {
        let page = answer(
            &telemetry,
            at,
            document(traces("count()", &filter), Some(derived.clone())),
        )
        .await;
        assert_eq!(rows(&page), one(expected), "{case}: {page}");
    }

    // Over 40 days: T6, Y7, M5 and Y10, 29 days back, count too; Y11, 31 days back, is past the
    // typed relation's 30-day cutoff, and T8 and Y9, at the end, stay out.
    let page = answer_from(
        &telemetry,
        at,
        at - TimeDelta::days(40),
        document(traces("count()", charge), None),
    )
    .await;
    assert_eq!(rows(&page), one(17.0), "40 days: {page}");

    admin
        .execute(
            &format!("DROP DATABASE IF EXISTS {TRACES_DATABASE} SYNC"),
            &[],
        )
        .await
        .unwrap();
}

const CROSS_DATABASE: &str = "struct_api_typed_trace_cross_records";

/// Trace reads requiring `a = 'x' AND b = 'y'`, where no encoding carries both fields: a creator
/// `pay` carries `a` and `tier`, an update carries `b` and `tier`, and a second update can
/// overwrite `a`. Only a span merged from records of both can match, so the statement looks for
/// the spans whose records hold each value, then merges each candidate span's contributions and
/// tests the whole filter. The query range is `[at - 1 h, at + 1 min)`.
#[tokio::test]
#[ignore]
async fn typed_trace_reads_of_two_values_from_different_records_answer_what_the_filter_defines() {
    let admin = clickhouse_support::fresh(&connection(), CROSS_DATABASE, true).await;
    let now = Utc::now();
    let at = now.duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let start = at - TimeDelta::hours(1);
    let end = at + TimeDelta::minutes(1);
    let mid = at - TimeDelta::minutes(30);
    let s = TimeDelta::seconds;
    let creator = SpanEncoding::strings(7, "pay", Some("pay"), &["a", "tier"]);
    let update = SpanEncoding::strings(8, "pay_update", None, &["b", "tier"]);
    let rewrite = SpanEncoding::strings(9, "pay_rewrite", None, &["a"]);
    let text = |value: Option<&str>| Spec {
        kind: "string",
        text: value.unwrap_or_default().to_string(),
        state: if value.is_some() { 0 } else { 1 },
    };

    // Each span's records in contribution order: (encoding, its values in field order, how many
    // times the record was written). Every span has one creator, and the count of its
    // contributions is the number of distinct records listed, or `of` where one never came.
    type Record<'a> = (&'a SpanEncoding, [Option<&'a str>; 2], usize);
    struct Cross<'a> {
        records: Vec<Record<'a>>,
        of: Option<u16>,
        time: DateTime<Utc>,
    }
    let pay = |a: &'static str, tier: &'static str| (&creator, [Some(a), Some(tier)], 1);
    let paid = |b: &'static str, tier: Option<&'static str>| (&update, [Some(b), tier], 1);
    let spans = vec![
        // C1: a from the creator, b from the update; pro.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: mid,
        },
        // C2: the update also sets the tier the creator gave as free; pro.
        Cross {
            records: vec![pay("x", "free"), paid("y", Some("pro"))],
            of: None,
            time: mid + s(1),
        },
        // C3: a later record overwrites a with z, so the merged span doesn't match.
        Cross {
            records: vec![
                pay("x", "pro"),
                paid("y", None),
                (&rewrite, [Some("z"), None], 1),
            ],
            of: None,
            time: mid + s(2),
        },
        // C4: the creator's a is w and a later record sets it to x; free.
        Cross {
            records: vec![
                pay("w", "free"),
                paid("y", None),
                (&rewrite, [Some("x"), None], 1),
            ],
            of: None,
            time: mid + s(3),
        },
        // C5: the update never came, so the span is incomplete and left out.
        Cross {
            records: vec![pay("x", "pro")],
            of: Some(2),
            time: mid + s(4),
        },
        // C6: the update, setting pro over free, was written three times; still one span.
        Cross {
            records: vec![pay("x", "free"), (&update, [Some("y"), Some("pro")], 3)],
            of: None,
            time: mid + s(5),
        },
        // C7: the creator was written twice, so the span has two copies, as every typed span whose
        // creator was written twice; the update written twice adds none. pro.
        Cross {
            records: vec![
                (&creator, [Some("x"), Some("pro")], 2),
                (&update, [Some("y"), None], 2),
            ],
            of: None,
            time: mid + s(6),
        },
        // C8: b is z.
        Cross {
            records: vec![pay("x", "pro"), paid("z", None)],
            of: None,
            time: mid + s(7),
        },
        // C9: a second before the start.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: start - s(1),
        },
        // C10: a second before the end; pro.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: end - s(1),
        },
        // C11: at the end.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: end,
        },
        // C12: 29 days back; pro.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: now - TimeDelta::days(29),
        },
        // C13: 31 days back, past the typed relation's 30-day cutoff.
        Cross {
            records: vec![pay("x", "pro"), paid("y", None)],
            of: None,
            time: now - TimeDelta::days(31),
        },
    ];
    let mut typed_rows = Vec::new();
    for (i, span) in spans.iter().enumerate() {
        let of = span.of.unwrap_or(span.records.len() as u16);
        for (index, (encoding, values, copies)) in span.records.iter().enumerate() {
            let fields: Vec<Spec> = values[..encoding.fields.len()]
                .iter()
                .map(|v| text(*v))
                .collect();
            for _ in 0..*copies {
                typed_rows.push(contribution(
                    encoding,
                    span.time,
                    0x0300 + i as u64,
                    index as u8,
                    of,
                    &fields,
                ));
            }
        }
    }
    // Today's spans: T1 matches and is free; T2 has b = z.
    let today_rows: Vec<String> = [("y", "free", mid + s(8)), ("z", "free", mid + s(9))]
        .iter()
        .enumerate()
        .map(|(i, (b, tier, time))| {
            format!(
                "({}, '5bf92f3577b34da6a3ce929d0e0e47{i:02}', '00f067aa0ba903{i:02}', 'wide-shop', \
                 'pay', map('a', 'x', 'b', '{b}', 'tier', '{tier}'), \
                 map('service.name', 'wide-shop'), 1000000)",
                at_micros(*time)
            )
        })
        .collect();
    let telemetry = store_spans(
        &admin,
        CROSS_DATABASE,
        &today_rows,
        &typed_rows,
        &[&creator, &update, &rewrite],
    )
    .await;
    let filter = "a = 'x' AND b = 'y'";
    let count = json!({"signal": "traces", "aggregation": "count()", "filter": filter});

    // In range and matching: C1, C2, C4, C6, C7 twice, C10 and T1.
    let page = answer(&telemetry, at, document(count.clone(), None)).await;
    assert_eq!(rows(&page), one(8.0), "count: {page}");
    let mut grouped = count.clone();
    grouped["groupBy"] = json!(["tier"]);
    let page = answer(&telemetry, at, document(grouped, None)).await;
    let groups: Vec<f64> = rows(&page)
        .iter()
        .map(|(_, v)| v.as_f64().unwrap())
        .collect();
    assert_eq!(
        groups,
        vec![2.0, 6.0],
        "grouped by tier, free then pro: {page}"
    );
    // Over 40 days, C9 and C12 count too; C13 is past the cutoff and C11 at the end.
    let page = answer_from(
        &telemetry,
        at,
        at - TimeDelta::days(40),
        document(count, None),
    )
    .await;
    assert_eq!(rows(&page), one(10.0), "40 days: {page}");

    admin
        .execute(
            &format!("DROP DATABASE IF EXISTS {CROSS_DATABASE} SYNC"),
            &[],
        )
        .await
        .unwrap();
}
