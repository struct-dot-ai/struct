//! Typed Observation events with fields after the eighth, read back from a real ClickHouse through
//! the query route. Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test wide_typed_reads_clickhouse -- --ignored --test-threads 1
//! ```
//!
//! The test migrates a database of its own and writes one event for each of five encodings of 8,
//! 9, 25, 64 and 121 fields, the most typed rows hold, plus one of 122 fields. Every encoding's
//! fields cycle through the four types. The first eight fields sit in the numbered slots with
//! their states in `StatePack`; the rest sit in the tail arrays with their states in `TailStates`.
//! One head field is null, one tail string is truncated and, from 25 fields, the last tail field
//! is missing.
//!
//! - A raw read of each event returns every captured field's exact text, leaves out the null and
//!   missing fields, and names all three in the field states.
//! - A filter on the last captured tail field, and a count grouped by a tail field, find the event.
//! - The encoding of 122 fields is left out of the catalog, so its event is not returned.
//!
//! Tail ints, floats and bools, in eight events of 25 and of 121 fields, at the first tail
//! positions and the last ones. Their values include a captured 0 and false, NaN and both
//! infinities, and fields sent null or missing, which store 0 or false. A head float holds the
//! same floats.
//!
//! - Raw reads return each captured value's text, NaN and the infinities as the head float writes
//!   them, and leave the null and missing fields out.
//! - Comparisons, bool equality, `EXISTS` and `NOT EXISTS` count only the captured values, and
//!   a tail float filters as the head float does.
//! - Counts grouped by a tail int, bool or float leave the null and missing fields out, and the
//!   sum and average of a tail float equal the head float's.
//!
//! Each-new-row checks over events of 25 and 121 fields with a null, a truncated and two missing
//! tail fields emit each event once, with every captured field's exact text and its
//! `struct.capture.field_states` and `struct.capture.refs`. A check from the cursor the last one
//! returned emits only events stored since.
//!
//! The same events in a catalog of 25, 117 and 121 fields, beside an encoding of 121 long names,
//! read their exact values and states from the lists of numbers that a read uses when its statement
//! would be past 64 KiB with an expression a name.
//!
//! Events whose only field is the one a read scope stamps, two and 257 encodings of them, read and
//! check with the stamp, their metadata and their record IDs, each once.
//!
//! Nine event encodings of 121 fields, each name 256 bytes and every name distinct: 278,784 bytes
//! of names, past ClickHouse's 256 KiB `max_query_size` were they written into a statement; and
//! 17 encodings of 2,057 names of 100 bytes. With two events of each, an unfiltered raw read, a
//! read filtered to one event and each-new-row checks from a cursor return every event once with
//! its exact values, states and record ID, and every statement the reads send finishes under the
//! server's normal limits. For the logged statement lengths to be whole, the server's
//! `log_queries_cut_to_length` must be above 256 KiB.
//!
//! Two encodings of eight strings whose IDs share their first eight bytes, so their rows share one
//! `EncodingId`, with disjoint names and one shared name. Beside one more encoding, a read builds
//! its map with an expression a name; beside 20 more, from lists. Raw reads and each-new-row checks
//! from a cursor return the same names and values both ways: each name from the first encoding
//! that carries it, the names only the second carries included, and each event once.
//!
//! 32,768 event encodings of nine shared string names, each with one of the six severities, and
//! an event of every 61st and of the last, so each severity has events, at early and late
//! positions of the bound lists. An unfiltered raw read binds the encodings' severity numbers with
//! their IDs, as listing them would put the statement past 64 KiB, and returns every event once
//! with its exact severity number, severity text and attributes; a count filtered on each severity
//! number counts exactly that severity's events, each count above zero. A read filtered by
//! `EXISTS` on a shared field, and each-new-row checks from a cursor, return every event once with
//! its exact attributes. Each read stays within the reader's memory limit while ClickHouse plans it.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::compile::observation::{ObservationCatalog, MAX_TYPED_FIELDS};
use struct_ql::interfaces::{RawRow, RowCursor};
use struct_ql::RowValue;
use struct_telemetry::ClickHouse;
use wide_support::{
    answer, catalog_row, check_new_rows, connection, encoding_id, micros, row_attributes,
    row_field, slot_values, state_name, Spec, KINDS, SLOT_COLUMNS,
};

const DATABASE: &str = "struct_api_wide_typed_reads";
const WIDTHS: [usize; 5] = [8, 9, 25, 64, MAX_TYPED_FIELDS];
const TOO_WIDE: usize = MAX_TYPED_FIELDS + 1;
/// A head field whose value is null, and a tail string sent cut.
const NULL_FIELD: usize = 2;
const TRUNCATED_FIELD: usize = 12;

fn field_name(index: usize) -> String {
    format!("wide.f{index:03}")
}

fn kind(index: usize) -> &'static str {
    KINDS[index % KINDS.len()]
}

/// What the field holds: its exact stored text, as the reader returns it.
fn text(width: usize, index: usize) -> String {
    match kind(index) {
        "string" => format!("value {index} of {width}"),
        "int" => (index as i64 * 1_000 - width as i64).to_string(),
        "float" => format!("{index}.25"),
        _ => index.is_multiple_of(3).to_string(),
    }
}

/// The field's state code: 2 null, 8 truncated, 1 missing, else 0 captured.
fn state(width: usize, index: usize) -> u8 {
    if index == NULL_FIELD {
        2
    } else if index == TRUNCATED_FIELD && index < width {
        8
    } else if width > 9 && index == width - 1 {
        1
    } else {
        0
    }
}

fn definition(width: usize) -> String {
    let fields: Vec<Value> = (0..width)
        .map(|i| json!({"name": field_name(i), "type": kind(i)}))
        .collect();
    json!({
        "definition_id": format!("def_wide_{width}"),
        "event_name": format!("wide.{width}"),
        "fields": fields,
        "kind": "event",
        "output_id": format!("out_wide_{width}"),
        "severity": "info",
        "static": [],
        "version": 1,
    })
    .to_string()
}

/// The fields of the encoding of `width` fields, as [`text`] and [`state`] give them.
fn specs(width: usize) -> Vec<Spec> {
    (0..width)
        .map(|index| Spec {
            kind: kind(index),
            text: text(width, index),
            state: state(width, index),
        })
        .collect()
}

/// An event of the encoding of `width` fields holding `fields`, at `position` in its batch and
/// stored at `ingested`.
fn event_with(
    width: usize,
    at: DateTime<Utc>,
    position: usize,
    fields: &[Spec],
    ingested: DateTime<Utc>,
) -> String {
    let (_, number) = encoding_id(width);
    format!(
        "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
         unhex('00112233445566778899aabbccddeeff'), {position}, {}, \
         fromUnixTimestamp64Micro({}, 'UTC'))",
        at.timestamp_micros(),
        slot_values(fields),
        ingested.timestamp_micros(),
    )
}

/// Stores `rows` of [`event_with`], and the binding of each of `widths`' encodings and their
/// resource.
async fn store_events(admin: &ClickHouse, database: &str, widths: &[usize], rows: &[String]) {
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let bindings: Vec<String> = widths
        .iter()
        .map(|w| {
            let (_, number) = encoding_id(*w);
            format!("({number}, {number}, 'wide.obs.{w}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES {}",
                bindings.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
}

/// The event of the encoding of `width` fields.
fn event_row(width: usize, at: DateTime<Utc>) -> String {
    let (_, number) = encoding_id(width);
    format!(
        "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
         unhex('00112233445566778899aabbccddeeff'), {width}, {})",
        at.timestamp_micros(),
        slot_values(&specs(width)),
    )
}

#[tokio::test]
#[ignore]
async fn events_of_up_to_121_fields_read_back_exactly_and_122_are_left_out() {
    let admin = clickhouse_support::fresh(&connection(), DATABASE, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let all: Vec<usize> = WIDTHS.iter().copied().chain([TOO_WIDE]).collect();
    let rows: Vec<String> = all.iter().map(|w| event_row(*w, at)).collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let bindings: Vec<String> = all
        .iter()
        .map(|w| {
            let (_, number) = encoding_id(*w);
            format!("({number}, {number}, 'wide.obs.{w}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_bindings VALUES {}",
                bindings.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {DATABASE}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();

    let encodings: Vec<(String, String)> = all
        .iter()
        .map(|w| (encoding_id(*w).0, definition(*w)))
        .collect();
    let (catalog, skipped) = ObservationCatalog::from_encodings(1, &encodings).unwrap();
    assert_eq!(
        catalog.of(struct_ql::contract::Signal::Logs).len(),
        WIDTHS.len()
    );
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert!(
        skipped[0]
            .warning()
            .ends_with("has 122 fields; typed rows hold 121"),
        "{}",
        skipped[0].warning()
    );
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), DATABASE);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings.clone())));

    for width in WIDTHS {
        let page = answer(
            &telemetry,
            at,
            json!({
                "result": "raw",
                "queries": [{"name": "rows", "signal": "logs", "limit": 5,
                             "filter": format!("log.event_name = 'wide.{width}'"),
                             "select": ["log.event_name", "attributes"]}],
            }),
        )
        .await;
        let rows = page["result"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{page}");
        let attributes: BTreeMap<String, Value> =
            serde_json::from_value(rows[0]["fields"]["attributes"].clone()).unwrap();
        let mut states = BTreeMap::new();
        for index in 0..width {
            let name = field_name(index);
            let code = state(width, index);
            if code != 0 {
                states.insert(name.clone(), state_name(code));
            }
            match code {
                0 | 8 => assert_eq!(
                    attributes.get(&name),
                    Some(&json!(text(width, index))),
                    "{width} fields, field {index}: {page}"
                ),
                _ => assert_eq!(attributes.get(&name), None, "{width} fields: {page}"),
            }
        }
        let written: BTreeMap<String, String> =
            serde_json::from_str(attributes["struct.capture.field_states"].as_str().unwrap())
                .unwrap();
        let expected: BTreeMap<String, String> = states
            .into_iter()
            .map(|(k, v)| (k, v.to_string()))
            .collect();
        assert_eq!(written, expected, "{width} fields");
    }

    // A filter on the last captured field and a count grouped by a tail field.
    for width in WIDTHS.into_iter().filter(|w| *w > 8) {
        let last = (0..width)
            .rev()
            .find(|i| kind(*i) == "string" && state(width, *i) == 0)
            .unwrap();
        let page = answer(
            &telemetry,
            at,
            json!({
                "result": "table",
                "queries": [{"name": "count", "signal": "logs", "aggregation": "count()",
                             "filter": format!("attributes.{} = '{}'", field_name(last), text(width, last)),
                             "groupBy": [format!("attributes.{}", field_name(8))]}],
            }),
        )
        .await;
        let rows = page["result"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{width} fields: {page}");
        let group = format!("attributes.{}={}", field_name(8), text(width, 8));
        assert_eq!(rows[0]["group"], json!(group), "{width} fields: {page}");
        assert_eq!(
            rows[0]["values"]["count"],
            json!(1.0),
            "{width} fields: {page}"
        );
    }

    // The event of 122 fields is stored but its encoding is left out, so no read returns it.
    let page = answer(
        &telemetry,
        at,
        json!({
            "result": "raw",
            "queries": [{"name": "rows", "signal": "logs", "limit": 5,
                         "filter": format!("log.event_name = 'wide.{TOO_WIDE}'"),
                         "select": ["log.event_name"]}],
        }),
    )
    .await;
    assert_eq!(page["result"]["rows"], json!([]), "{page}");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {DATABASE} SYNC"), &[])
        .await
        .unwrap();
}

/// The span encoding: 64 fields, its name taken from the string at position 20 and its route
/// from the string at position 40, both in the tail.
fn span_fields() -> Vec<(String, &'static str)> {
    (0..64)
        .map(|index| {
            let name = match index {
                20 => "struct.span.name".to_string(),
                40 => "http.route".to_string(),
                _ => field_name(index),
            };
            (name, kind(index))
        })
        .collect()
}

/// The update's encoding: 25 fields of other names.
fn update_fields() -> Vec<(String, &'static str)> {
    (0..25)
        .map(|index| (format!("wide.u{index:03}"), kind(index)))
        .collect()
}

fn span_definition(fields: &[(String, &str)], id: &str, named: bool) -> String {
    let fields: Vec<Value> = fields
        .iter()
        .map(|(name, kind)| json!({"name": name, "type": kind}))
        .collect();
    let mut definition = json!({
        "definition_id": format!("def_{id}"),
        "fields": fields,
        "kind": "span",
        "output_id": format!("out_{id}"),
        "static": [],
        "version": 1,
    });
    // The creator names the span and its kind; an update has neither.
    if named {
        definition["span_name"] = json!({"field": "struct.span.name"});
        definition["span_kind"] = json!("internal");
    }
    definition.to_string()
}

/// The values the span's fields hold: the name and the route as texts of their own.
fn span_specs(fields: &[(String, &'static str)], width: usize) -> Vec<Spec> {
    fields
        .iter()
        .enumerate()
        .map(|(index, (name, kind))| Spec {
            kind,
            text: match name.as_str() {
                "struct.span.name" => "GET /orders/{id}".to_string(),
                "http.route" => "/orders/{id}".to_string(),
                _ => text(width, index),
            },
            state: if index == width - 1 { 1 } else { 0 },
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn a_span_with_tail_fields_reads_its_name_route_and_states_from_the_tail() {
    let database = format!("{DATABASE}_spans");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let (span_id, span_number) = encoding_id(64);
    let (update_id, update_number) = encoding_id(25);
    let span = span_fields();
    let update = update_fields();
    let contribution = |number: u64, index: u8, values: String| {
        format!(
            "('wide-shop', {number}, {number}, 7, {index}, 2, fromUnixTimestamp64Micro({}, 'UTC'), \
             2500000, unhex('5bf92f3577b34da6a3ce929d0e0e4736'), unhex('00f067aa0ba902b7'), \
             unhex('0000000000000000'), 1, 'Unset', '', 'complete', 'complete', {values})",
            at.timestamp_micros()
        )
    };
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_spans (ServiceName, EncodingId, BindingId, \
                 ResourceId, Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, \
                 ParentSpanId, TraceFlags, StatusCode, StatusMessage, Completion, \
                 ContributionCompletion, {SLOT_COLUMNS}) VALUES {}, {}",
                contribution(span_number, 0, slot_values(&span_specs(&span, 64))),
                contribution(update_number, 1, slot_values(&span_specs(&update, 25))),
            ),
            &[],
        )
        .await
        .unwrap();
    for (number, id) in [(span_number, "span"), (update_number, "update")] {
        admin
            .execute(
                &format!(
                    "INSERT INTO {database}.observation_bindings VALUES \
                     ({number}, {number}, 'wide.{id}', '', 1, NULL, NULL, NULL, now())"
                ),
                &[],
            )
            .await
            .unwrap();
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_encodings (EncodingId, SpanKind, \
                 SpanNameLiteral, SpanNameField, FieldNames, FieldSlots, StaticAttributes, \
                 LastSeen) VALUES {}, {}",
                catalog_row(span_number, &span, 20),
                catalog_row(update_number, &update, -1),
            ),
            &[],
        )
        .await
        .unwrap();

    let encodings = vec![
        (span_id, span_definition(&span, "span", true)),
        (update_id, span_definition(&update, "update", false)),
    ];
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let page = answer(
        &telemetry,
        at,
        json!({
            "result": "raw",
            "queries": [{"name": "spans", "signal": "traces", "limit": 5,
                         "select": ["span.name", "attributes"]}],
        }),
    )
    .await;
    let rows = page["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{page}");
    assert_eq!(
        rows[0]["fields"]["span.name"],
        json!("GET /orders/{id}"),
        "{page}"
    );
    let attributes: BTreeMap<String, Value> =
        serde_json::from_value(rows[0]["fields"]["attributes"].clone()).unwrap();
    assert_eq!(attributes["http.route"], json!("/orders/{id}"), "{page}");
    for (fields, width) in [(&span, 64), (&update, 25)] {
        for (index, (name, _)) in fields.iter().enumerate() {
            if name == "struct.span.name" || name == "http.route" {
                continue;
            }
            if index == width - 1 {
                assert_eq!(attributes.get(name), None, "{name}: {page}");
            } else {
                assert_eq!(
                    attributes.get(name),
                    Some(&json!(text(width, index))),
                    "{name}: {page}"
                );
            }
        }
    }
    let states: BTreeMap<String, String> =
        serde_json::from_str(attributes["struct.capture.field_states"].as_str().unwrap()).unwrap();
    let expected: BTreeMap<String, String> = [
        (field_name(63), "missing".to_string()),
        ("wide.u024".to_string(), "missing".to_string()),
    ]
    .into();
    assert_eq!(states, expected, "{page}");

    // A filter on a tail field of the creator and one of the update matches the span across its
    // contributions, reading each one's tail state.
    let count = answer(
        &telemetry,
        at,
        json!({
            "result": "table",
            "queries": [{"name": "count", "signal": "traces", "aggregation": "count()",
                         "filter": format!("http.route = '/orders/{{id}}' AND attributes.wide.u010 = '{}'",
                                           text(25, 10))}],
        }),
    )
    .await;
    let rows = count["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{count}");
    assert_eq!(rows[0]["values"]["count"], json!(1.0), "{count}");

    // The span rollups' source takes the name and the route from the tail too.
    let rolled: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT SpanName, SpanAttributes['http.route'] AS route \
                 FROM {database}.span_metrics_1m_source WHERE ServiceName = 'wide-shop'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        rolled,
        vec![json!({"SpanName": "GET /orders/{id}", "route": "/orders/{id}"})]
    );

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The aggregation's value per group of the logs `filter` matches: one entry, `""`, without a
/// group, and none when nothing matches.
async fn table(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    aggregation: &str,
    filter: &str,
    group: Option<&str>,
) -> BTreeMap<String, Value> {
    let mut query = json!({"name": "q", "signal": "logs", "aggregation": aggregation,
                           "filter": filter});
    if let Some(group) = group {
        query["groupBy"] = json!([group]);
    }
    let page = answer(
        telemetry,
        at,
        json!({"result": "table", "queries": [query]}),
    )
    .await;
    page["result"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["group"].as_str().unwrap_or_default().to_string(),
                row["values"]["q"].clone(),
            )
        })
        .collect()
}

async fn count(telemetry: &Telemetry, at: DateTime<Utc>, filter: &str) -> f64 {
    match table(telemetry, at, "count()", filter, None).await.get("") {
        Some(value) => value.as_f64().unwrap(),
        None => 0.0,
    }
}

/// A tail int, float and bool of one event, and the head float that holds the same float.
const HEAD_FLOAT: usize = 2;
/// The head string naming each event, and the head string telling the events whose float is
/// finite or unusable from those holding NaN or an infinity.
const ROW_TAG: usize = 0;
const FLOAT_TAG: usize = 4;

/// The events of the numbers test, for both encodings: each one's tail int, float and bool, with
/// its state code. The same three sit at an early tail position and at the encoding's last ones.
/// A null or missing field stores its type's zero value, as the writer does.
const NUMBER_ROWS: [(&str, &str, &str, u8); 8] = [
    ("0", "0", "false", 0),
    ("7", "2.5", "true", 0),
    ("-3", "NaN", "true", 0),
    ("7", "Infinity", "false", 0),
    ("100", "-Infinity", "true", 0),
    ("", "", "", 2),
    ("", "", "", 1),
    ("2", "0.25", "false", 0),
];

/// The tail int, float and bool positions of an encoding of `width` fields: right after the head,
/// and the encoding's last three before its final string.
fn number_positions(width: usize) -> [(usize, usize, usize); 2] {
    [(9, 10, 11), (width - 4, width - 3, width - 2)]
}

fn number_specs(width: usize, row: usize) -> Vec<Spec> {
    let (int, float, boolean, code) = NUMBER_ROWS[row];
    let numbers = number_positions(width);
    (0..width)
        .map(|index| {
            let (text, state) = if index == ROW_TAG {
                (format!("row {row}"), 0)
            } else if index == FLOAT_TAG {
                let finite = !matches!(float, "NaN" | "Infinity" | "-Infinity");
                (if finite { "finite" } else { "special" }.to_string(), 0)
            } else if index == HEAD_FLOAT || numbers.iter().any(|(_, f, _)| *f == index) {
                (float.to_string(), code)
            } else if numbers.iter().any(|(i, _, _)| *i == index) {
                (int.to_string(), code)
            } else if numbers.iter().any(|(_, _, b)| *b == index) {
                (boolean.to_string(), code)
            } else {
                (text(width, index), 0)
            };
            Spec {
                kind: kind(index),
                text,
                state,
            }
        })
        .collect()
}

/// A raw read's attributes of an event of the numbers test, of `width` fields: a captured zero or
/// false reads back, a null or missing field is absent with its state, a tail float writes NaN and
/// the infinities as the head float does, and every other field holds its exact text. Returns the
/// event's row.
fn check_number_row(attributes: &Value, width: usize) -> usize {
    let attributes: BTreeMap<String, Value> = serde_json::from_value(attributes.clone()).unwrap();
    let tag = attributes[&field_name(ROW_TAG)].as_str().unwrap();
    let index: usize = tag.strip_prefix("row ").unwrap().parse().unwrap();
    let (int, float, boolean, code) = NUMBER_ROWS[index];
    let expected = |text: &str| (code == 0).then(|| json!(text));
    assert_eq!(
        attributes.get(&field_name(HEAD_FLOAT)).cloned(),
        expected(float)
    );
    for (i, f, b) in number_positions(width) {
        let at_ = |n: usize| attributes.get(&field_name(n)).cloned();
        assert_eq!(at_(i), expected(int), "{width} fields, {tag}, field {i}");
        assert_eq!(at_(f), expected(float), "{width} fields, {tag}, field {f}");
        assert_eq!(
            at_(b),
            expected(boolean),
            "{width} fields, {tag}, field {b}"
        );
        assert_eq!(at_(f), at_(HEAD_FLOAT), "{width} fields, {tag}");
    }
    for (n, spec) in number_specs(width, index).iter().enumerate() {
        if spec.state == 0 {
            assert_eq!(
                attributes.get(&field_name(n)),
                Some(&json!(spec.text)),
                "{width} fields, {tag}, field {n}"
            );
        }
    }
    let fields = attributes
        .keys()
        .filter(|k| k.starts_with("wide.f"))
        .count();
    let captured = number_specs(width, index)
        .iter()
        .filter(|s| s.state == 0)
        .count();
    assert_eq!(fields, captured, "{width} fields, {tag}");
    let states: BTreeMap<String, String> = match attributes.get("struct.capture.field_states") {
        Some(text) => serde_json::from_str(text.as_str().unwrap()).unwrap(),
        None => BTreeMap::new(),
    };
    let unusable: BTreeMap<String, String> = std::iter::once(HEAD_FLOAT)
        .chain(
            number_positions(width)
                .into_iter()
                .flat_map(|(i, f, b)| [i, f, b]),
        )
        .filter(|_| code != 0)
        .map(|n| (field_name(n), state_name(code).to_string()))
        .collect();
    assert_eq!(states, unusable, "{width} fields, {tag}");
    index
}

#[tokio::test]
#[ignore]
async fn tail_ints_floats_and_bools_filter_group_and_sum_like_head_fields() {
    let database = format!("{DATABASE}_numbers");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let widths = [25, MAX_TYPED_FIELDS];
    let rows: Vec<String> = widths
        .iter()
        .flat_map(|width| {
            (0..NUMBER_ROWS.len()).map(move |row| {
                let time = at + TimeDelta::seconds(row as i64);
                event_with(*width, time, row, &number_specs(*width, row), time)
            })
        })
        .collect();
    store_events(&admin, &database, &widths, &rows).await;
    let encodings: Vec<(String, String)> = widths
        .iter()
        .map(|w| (encoding_id(*w).0, definition(*w)))
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));

    for width in widths {
        let event = format!("log.event_name = 'wide.{width}'");
        let head = format!("attributes.{}", field_name(HEAD_FLOAT));

        // Each event's texts: a captured zero or false reads back, a null or missing field is
        // absent, and a tail float writes NaN and the infinities as the head float does.
        let page = answer(
            &telemetry,
            at,
            json!({
                "result": "raw",
                "queries": [{"name": "rows", "signal": "logs", "limit": 20, "filter": event,
                             "select": ["attributes"]}],
            }),
        )
        .await;
        let read = page["result"]["rows"].as_array().unwrap();
        assert_eq!(read.len(), NUMBER_ROWS.len(), "{width} fields: {page}");
        for row in read {
            check_number_row(&row["fields"]["attributes"], width);
        }

        for (i, f, b) in number_positions(width) {
            let [int, float, boolean] = [i, f, b].map(|n| format!("attributes.{}", field_name(n)));
            let at_width = |what: &str| format!("{width} fields, positions {i}/{f}/{b}: {what}");
            // Comparisons: a null or missing field's stored 0 or false never matches.
            for (filter, expected) in [
                (format!("{int} > 5"), 3.0),
                (format!("{int} = 0"), 1.0),
                (format!("{int} < 1"), 2.0),
                (format!("{int} = 7"), 2.0),
                (format!("{float} = 0"), 1.0),
                (format!("{float} > 1"), 2.0),
                (format!("{float} < 1"), 3.0),
                (format!("{boolean} = false"), 3.0),
                (format!("{boolean} = true"), 3.0),
                (format!("{int} EXISTS"), 6.0),
                (format!("{int} NOT EXISTS"), 2.0),
                (format!("{float} EXISTS"), 6.0),
                (format!("{float} NOT EXISTS"), 2.0),
                (format!("{boolean} EXISTS"), 6.0),
                (format!("{boolean} NOT EXISTS"), 2.0),
            ] {
                let got = count(&telemetry, at, &format!("{event} AND {filter}")).await;
                assert_eq!(got, expected, "{}", at_width(&filter));
            }
            // A tail float filters as the head float holding the same values does.
            for filter in ["= 0", "> 1", "< 1", "> 0", "!= 0", "EXISTS", "NOT EXISTS"] {
                let tail = count(&telemetry, at, &format!("{event} AND {float} {filter}")).await;
                let same = count(&telemetry, at, &format!("{event} AND {head} {filter}")).await;
                assert_eq!(tail, same, "{}", at_width(filter));
            }

            // Groups: a null or missing field joins no group, not even its stored value's.
            let groups = |key: &str, counts: &[(&str, f64)]| -> BTreeMap<String, Value> {
                counts
                    .iter()
                    .map(|(value, n)| (format!("{key}={value}"), json!(n)))
                    .collect()
            };
            assert_eq!(
                table(&telemetry, at, "count()", &event, Some(&int)).await,
                groups(
                    &int,
                    &[
                        ("-3", 1.0),
                        ("0", 1.0),
                        ("100", 1.0),
                        ("2", 1.0),
                        ("7", 2.0)
                    ]
                ),
                "{}",
                at_width("by int")
            );
            assert_eq!(
                table(&telemetry, at, "count()", &event, Some(&boolean)).await,
                groups(&boolean, &[("false", 3.0), ("true", 3.0)]),
                "{}",
                at_width("by bool")
            );
            let floats = [
                ("-Infinity", 1.0),
                ("0", 1.0),
                ("0.25", 1.0),
                ("2.5", 1.0),
                ("Infinity", 1.0),
                ("NaN", 1.0),
            ];
            assert_eq!(
                table(&telemetry, at, "count()", &event, Some(&float)).await,
                groups(&float, &floats),
                "{}",
                at_width("by float")
            );
            assert_eq!(
                table(&telemetry, at, "count()", &event, Some(&head)).await,
                groups(&head, &floats),
                "{}",
                at_width("by head float")
            );

            // Sums and averages of the finite floats: 0 + 2.5 + 0.25 over three captured values,
            // the null and missing ones' stored zeros left out of the average.
            let finite = format!(
                "{event} AND attributes.{} = 'finite'",
                field_name(FLOAT_TAG)
            );
            for (field, aggregation, expected) in [
                (&float, "sum", 2.75),
                (&float, "avg", 2.75 / 3.0),
                (&head, "sum", 2.75),
                (&head, "avg", 2.75 / 3.0),
            ] {
                let got = table(
                    &telemetry,
                    at,
                    &format!("{aggregation}({field})"),
                    &finite,
                    None,
                )
                .await;
                let want: BTreeMap<String, Value> = [(String::new(), json!(expected))].into();
                assert_eq!(
                    got,
                    want,
                    "{}",
                    at_width(&format!("{aggregation}({field})"))
                );
            }
            assert_eq!(
                count(&telemetry, at, &format!("{finite} AND {float} EXISTS")).await,
                3.0,
                "{}",
                at_width("finite floats")
            );
        }
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The numbers test's events in a catalog of 25, 117 and 121 fields, beside an encoding of 121
/// long names, so the unfiltered read builds the attribute map from lists of numbers. Each event's
/// raw read, filtered to its encoding and unfiltered, holds the same exact values and states.
#[tokio::test]
#[ignore]
async fn tail_ints_floats_and_bools_read_exactly_past_256_attributes() {
    let database = format!("{DATABASE}_numbers_lists");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let widths = [25, 117, MAX_TYPED_FIELDS];
    assert!(widths.iter().sum::<usize>() > 256);
    let rows: Vec<String> = widths
        .iter()
        .flat_map(|width| {
            (0..NUMBER_ROWS.len()).map(move |row| {
                let time = at + TimeDelta::seconds(row as i64);
                event_with(*width, time, row, &number_specs(*width, row), time)
            })
        })
        .collect();
    store_events(&admin, &database, &widths, &rows).await;
    // And an encoding of 121 long names with no events, so that the unfiltered read's statement
    // would be past 64 KiB with an expression a name, and reads from the lists.
    let long: Vec<Value> = (0..MAX_TYPED_FIELDS)
        .map(|i| json!({"name": format!("padding.{i:03}.{}", "p".repeat(240)), "type": "string"}))
        .collect();
    let padding = json!({
        "definition_id": "def_padding", "event_name": "padding", "fields": long,
        "kind": "event", "output_id": "out_padding", "severity": "info", "static": [],
        "version": 1,
    });
    let encodings: Vec<(String, String)> = widths
        .iter()
        .map(|w| (encoding_id(*w).0, definition(*w)))
        .chain([(encoding_id(200).0, padding.to_string())])
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let since: Vec<ServerNow> = admin
        .rows("SELECT toString(now64(6)) AS at", &[])
        .await
        .unwrap();
    let since = &since[0].at;

    let read = |filter: Option<String>| {
        let mut query = json!({"name": "rows", "signal": "logs", "limit": 50,
                               "select": ["log.event_name", "attributes"]});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        answer(&telemetry, at, json!({"result": "raw", "queries": [query]}))
    };
    let events = |page: &Value| -> Vec<(usize, usize)> {
        let mut seen: Vec<(usize, usize)> = page["result"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let name = row["fields"]["log.event_name"].as_str().unwrap();
                let width: usize = name.strip_prefix("wide.").unwrap().parse().unwrap();
                (width, check_number_row(&row["fields"]["attributes"], width))
            })
            .collect();
        seen.sort();
        seen
    };
    for width in widths {
        let page = read(Some(format!("log.event_name = 'wide.{width}'"))).await;
        let want: Vec<(usize, usize)> = (0..NUMBER_ROWS.len()).map(|r| (width, r)).collect();
        assert_eq!(events(&page), want, "{page}");
    }
    let page = read(None).await;
    let mut want: Vec<(usize, usize)> = widths
        .iter()
        .flat_map(|w| (0..NUMBER_ROWS.len()).map(move |r| (*w, r)))
        .collect();
    want.sort();
    assert_eq!(events(&page), want, "{page}");

    let sent = assert_statements_fit(&admin, &database, since).await;
    assert!(sent.iter().any(|s| s.lists == 1), "{sent:#?}");
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// A tail int sent null and a tail float missing, beside the head null field, the truncated tail
/// string and the missing last field of [`state`].
const NULL_TAIL_INT: usize = 13;
const MISSING_TAIL_FLOAT: usize = 14;

fn new_row_state(width: usize, index: usize) -> u8 {
    match index {
        NULL_TAIL_INT => 2,
        MISSING_TAIL_FLOAT => 1,
        _ => state(width, index),
    }
}

/// The fields of the `row`-th new event of the encoding of `width` fields: [`text`]'s values but
/// for the first string, which names the event.
fn new_row_specs(width: usize, row: usize) -> Vec<Spec> {
    (0..width)
        .map(|index| Spec {
            kind: kind(index),
            text: if index == ROW_TAG {
                format!("event {row} of {width}")
            } else {
                text(width, index)
            },
            state: new_row_state(width, index),
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn each_new_row_checks_emit_wide_events_once_with_their_exact_fields_and_states() {
    let database = format!("{DATABASE}_new_rows");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - TimeDelta::seconds(seconds);
    let widths = [25, MAX_TYPED_FIELDS];
    // Each encoding's events, stored 10, 7 and 4 minutes ago and 5 seconds ago, each a second
    // after its time; the one of 5 seconds is too new for the first check.
    let stored = [600, 420, 240, 5];
    let rows: Vec<String> = widths
        .iter()
        .flat_map(|width| {
            stored.iter().enumerate().map(move |(row, seconds)| {
                let ingested = ago(*seconds - *width as i64 % 7);
                event_with(
                    *width,
                    ingested - TimeDelta::seconds(1),
                    row,
                    &new_row_specs(*width, row),
                    ingested,
                )
            })
        })
        .collect();
    store_events(&admin, &database, &widths, &rows).await;
    let encodings: Vec<(String, String)> = widths
        .iter()
        .map(|w| (encoding_id(*w).0, definition(*w)))
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));

    // What an emitted row of the `row`-th event of `width` fields holds: every captured or
    // truncated field's exact text, no null or missing field, their states and the refs.
    let expected = |width: usize, row: usize| -> BTreeMap<String, String> {
        let mut attributes = BTreeMap::new();
        let mut states = BTreeMap::new();
        for (index, spec) in new_row_specs(width, row).into_iter().enumerate() {
            match spec.state {
                0 | 8 => {
                    attributes.insert(field_name(index), spec.text);
                }
                _ => {}
            }
            if spec.state != 0 {
                states.insert(field_name(index), state_name(spec.state).to_string());
            }
        }
        attributes.insert(
            "struct.capture.field_states".into(),
            serde_json::to_string(&states).unwrap(),
        );
        attributes.insert("struct.capture.metadata_version".into(), "1".into());
        attributes.insert(
            "struct.capture.refs".into(),
            format!(
                r#"[{{"definition_id":"def_wide_{width}","observation_id":"wide.obs.{width}","output_id":"out_wide_{width}","owner":{{"kind":"baseline"}},"publication_revision":1}}]"#
            ),
        );
        attributes
    };
    let check = |emitted: &[RawRow], events: &[usize]| {
        let mut seen = BTreeMap::new();
        for row in emitted {
            let mut attributes = row_attributes(row);
            let uid = attributes.remove("log.record.uid").unwrap();
            assert!(
                uid.len() == 32 && uid.chars().all(|c| c.is_ascii_hexdigit()),
                "{uid}"
            );
            let tag = &attributes[&field_name(ROW_TAG)];
            let (event, width) = tag
                .strip_prefix("event ")
                .and_then(|t| t.split_once(" of "))
                .map(|(r, w)| (r.parse::<usize>().unwrap(), w.parse::<usize>().unwrap()))
                .unwrap();
            assert_eq!(attributes, expected(width, event), "{tag}");
            let ingested = ago(stored[event] - width as i64 % 7);
            assert_eq!(
                row_field(row, "timestamp"),
                &RowValue::Str(micros(ingested - TimeDelta::seconds(1)).iso_us()),
                "{tag}"
            );
            assert_eq!(
                row_field(row, "ingested_at"),
                &RowValue::Str(micros(ingested).iso_us()),
                "{tag}"
            );
            assert_eq!(
                row_field(row, "service.name"),
                &RowValue::Str("wide-shop".into())
            );
            assert!(
                seen.insert(row.id.clone(), (width, event)).is_none(),
                "{tag} twice"
            );
        }
        let mut got: Vec<(usize, usize)> = seen.into_values().collect();
        got.sort();
        let mut want: Vec<(usize, usize)> = widths
            .iter()
            .flat_map(|w| events.iter().map(move |e| (*w, *e)))
            .collect();
        want.sort();
        assert_eq!(got, want);
    };

    // From a cursor 15 minutes back: the three events of each encoding stored more than 30
    // seconds ago, oldest first, and a cursor 30 seconds back.
    let from = RowCursor {
        ingested_at: micros(ago(900)),
        row_hash: None,
    };
    let first = check_new_rows(&telemetry, now, Some(from)).await;
    assert_eq!(first.error, None);
    let first_rows = first.new_rows.clone().unwrap();
    check(&first_rows.rows, &[0, 1, 2]);
    let times: Vec<&RowValue> = first_rows
        .rows
        .iter()
        .map(|r| row_field(r, "ingested_at"))
        .collect();
    let mut sorted = times.clone();
    sorted.sort_by_key(|v| format!("{v:?}"));
    assert_eq!(times, sorted, "oldest first");
    let cursor = first_rows.cursor.clone().unwrap();
    assert_eq!(cursor.ingested_at, micros(ago(30)));

    // A minute on, from that cursor: the events stored since, and none of the first check's.
    let later = now + TimeDelta::seconds(60);
    let second = check_new_rows(&telemetry, later, Some(cursor)).await;
    assert_eq!(second.error, None);
    let second_rows = second.new_rows.clone().unwrap();
    check(&second_rows.rows, &[3]);
    let all: Vec<RawRow> = first_rows
        .rows
        .iter()
        .chain(&second_rows.rows)
        .cloned()
        .collect();
    check(&all, &[0, 1, 2, 3]);

    // Another minute on: nothing new.
    let third = check_new_rows(
        &telemetry,
        later + TimeDelta::seconds(60),
        second_rows.cursor.clone(),
    )
    .await;
    assert_eq!(third.error, None);
    assert_eq!(third.new_rows.unwrap().rows, Vec::new());

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// Field `index` of encoding `enc`: `bytes` long, distinct across every encoding.
fn long_name(enc: usize, index: usize, bytes: usize) -> String {
    let head = format!("long{enc}.f{index:03}.");
    format!("{head}{}", "n".repeat(bytes - head.len()))
}

/// The encoding ID of encoding `enc`, apart from those of the other tests.
fn long_id(enc: usize) -> (String, u64) {
    encoding_id(200 + enc)
}

fn long_definition(enc: usize, bytes: usize) -> String {
    let fields: Vec<Value> = (0..MAX_TYPED_FIELDS)
        .map(|i| json!({"name": long_name(enc, i, bytes), "type": kind(i)}))
        .collect();
    json!({
        "definition_id": format!("def_long_{enc}"),
        "event_name": format!("long.{enc}"),
        "fields": fields,
        "kind": "event",
        "output_id": format!("out_long_{enc}"),
        "severity": "info",
        "static": [],
        "version": 1,
    })
    .to_string()
}

/// The fields of event `row` of encoding `enc`: [`new_row_specs`]' values and states, the first
/// string naming the event.
fn long_specs(enc: usize, row: usize) -> Vec<Spec> {
    (0..MAX_TYPED_FIELDS)
        .map(|index| Spec {
            kind: kind(index),
            text: if index == ROW_TAG {
                format!("event {row} of {enc}")
            } else {
                text(MAX_TYPED_FIELDS, index)
            },
            state: new_row_state(MAX_TYPED_FIELDS, index),
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct ServerNow {
    at: String,
}

/// One statement the reads sent, from `system.query_log`.
#[derive(Debug, serde::Deserialize)]
struct Sent {
    kind: String,
    sql: u64,
    start: String,
    query_size: String,
    error: String,
    /// Whether it reads attributes from lists of numbers (`arraySlice` of a bound list).
    lists: u8,
}

#[tokio::test]
#[ignore]
async fn nine_encodings_of_121_long_names_read_and_check_within_the_statement_limit() {
    // 278,784 bytes of names.
    long_names_read_and_check("nine", 9, 256).await;
}

#[tokio::test]
#[ignore]
async fn seventeen_encodings_of_121_names_read_and_check_within_the_statement_limit() {
    // 2,057 names, 205,700 bytes, each written more than once into a statement of its own.
    long_names_read_and_check("seventeen", 17, 100).await;
}

/// `count` event encodings of 121 distinct names of `bytes` each, two events each, stored 5 minutes
/// and 5 seconds ago. An unfiltered raw read and one of a single event, and each-new-row checks
/// from a cursor (by service, not event), return every event once with its exact values, states,
/// refs and record ID, and every statement they send finishes under the server's own
/// `max_query_size`.
async fn long_names_read_and_check(label: &str, count: usize, bytes: usize) {
    let database = format!("{DATABASE}_long_{label}");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - TimeDelta::seconds(seconds);
    // Each encoding's two events, each a second after its time; the second is too new for the
    // first check. All are of one batch, each at a position of its own.
    let stored = [300 + count as i64, 5];
    let ingested = |enc: usize, row: usize| ago(stored[row] - enc as i64 % 3);
    let mut rows = Vec::new();
    for enc in 0..count {
        let (_, number) = long_id(enc);
        for row in 0..stored.len() {
            let at = ingested(enc, row);
            rows.push(format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (at - TimeDelta::seconds(1)).timestamp_micros(),
                enc * stored.len() + row,
                slot_values(&long_specs(enc, row)),
                at.timestamp_micros(),
            ));
        }
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let bindings: Vec<String> = (0..count)
        .map(|enc| {
            let (_, number) = long_id(enc);
            format!("({number}, {number}, 'long.obs.{enc}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES {}",
                bindings.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
    let encodings: Vec<(String, String)> = (0..count)
        .map(|enc| (long_id(enc).0, long_definition(enc, bytes)))
        .collect();
    assert!(encodings.iter().all(|(_, d)| d.len() < 64 * 1024));
    let (catalog, skipped) = ObservationCatalog::from_encodings(1, &encodings).unwrap();
    assert_eq!(skipped.len(), 0, "{skipped:?}");
    assert_eq!(catalog.of(struct_ql::contract::Signal::Logs).len(), count);
    let names = catalog.names(struct_ql::contract::Signal::Logs);
    assert_eq!(names.len(), count * MAX_TYPED_FIELDS);
    eprintln!(
        "{} names, {} bytes",
        names.len(),
        names.iter().map(String::len).sum::<usize>()
    );
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let since: Vec<ServerNow> = admin
        .rows("SELECT toString(now64(6)) AS at", &[])
        .await
        .unwrap();
    let since = &since[0].at;

    // What event `row` of encoding `enc` holds: every captured or truncated field's exact text,
    // no null or missing field, their states and the refs.
    let expected = |enc: usize, row: usize| -> BTreeMap<String, String> {
        let mut attributes = BTreeMap::new();
        let mut states = BTreeMap::new();
        for (index, spec) in long_specs(enc, row).into_iter().enumerate() {
            if matches!(spec.state, 0 | 8) {
                attributes.insert(long_name(enc, index, bytes), spec.text);
            }
            if spec.state != 0 {
                states.insert(
                    long_name(enc, index, bytes),
                    state_name(spec.state).to_string(),
                );
            }
        }
        attributes.insert(
            "struct.capture.field_states".into(),
            serde_json::to_string(&states).unwrap(),
        );
        attributes.insert("struct.capture.metadata_version".into(), "1".into());
        attributes.insert(
            "struct.capture.refs".into(),
            format!(
                r#"[{{"definition_id":"def_long_{enc}","observation_id":"long.obs.{enc}","output_id":"out_long_{enc}","owner":{{"kind":"baseline"}},"publication_revision":1}}]"#
            ),
        );
        attributes
    };
    // The event an attribute map is, by its first string; and its record ID, a UUID's 32 hex
    // digits, taken out.
    let event_of = |attributes: &mut BTreeMap<String, String>| -> ((usize, usize), String) {
        let uid = attributes.remove("log.record.uid").unwrap();
        assert!(
            uid.len() == 32 && uid.chars().all(|c| c.is_ascii_hexdigit()),
            "{uid}"
        );
        let tag = attributes
            .iter()
            .find(|(k, _)| k.contains(".f000."))
            .map(|(_, v)| v.clone())
            .unwrap();
        let event = tag
            .strip_prefix("event ")
            .and_then(|t| t.split_once(" of "))
            .map(|(r, e)| (e.parse().unwrap(), r.parse().unwrap()))
            .unwrap();
        (event, uid)
    };
    // The events a raw page holds, each checked, and their record IDs.
    let raw_events = |page: &Value| -> BTreeMap<(usize, usize), String> {
        let mut seen = BTreeMap::new();
        for row in page["result"]["rows"].as_array().unwrap() {
            let mut attributes: BTreeMap<String, String> =
                serde_json::from_value(row["fields"]["attributes"].clone()).unwrap();
            let ((enc, event), uid) = event_of(&mut attributes);
            assert_eq!(
                row["fields"]["log.event_name"],
                json!(format!("long.{enc}"))
            );
            assert_eq!(attributes, expected(enc, event), "event {event} of {enc}");
            assert!(
                seen.insert((enc, event), uid).is_none(),
                "event {event} of {enc} twice"
            );
        }
        seen
    };
    let raw = |filter: Option<String>| {
        let mut query = json!({"name": "rows", "signal": "logs", "limit": 100,
                               "select": ["log.event_name", "attributes"]});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        answer(
            &telemetry,
            now,
            json!({"result": "raw", "queries": [query]}),
        )
    };

    // Unfiltered: both events of every encoding, once each, each with its own record ID.
    let page = raw(None).await;
    let all: Vec<(usize, usize)> = (0..count)
        .flat_map(|enc| (0..stored.len()).map(move |row| (enc, row)))
        .collect();
    let uids = raw_events(&page);
    assert_eq!(uids.keys().copied().collect::<Vec<_>>(), all, "{page}");
    let distinct: std::collections::BTreeSet<&String> = uids.values().collect();
    assert_eq!(distinct.len(), all.len());

    // One event's encoding: its two events, with the same record IDs.
    let page = raw(Some("log.event_name = 'long.4'".into())).await;
    let one = raw_events(&page);
    let want: BTreeMap<(usize, usize), String> = uids
        .iter()
        .filter(|((enc, _), _)| *enc == 4)
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    assert_eq!(one, want, "{page}");

    // Each new row from a cursor 15 minutes back: every encoding's first event, then from the
    // cursor it returns a minute on, every second event, and then nothing.
    let check = |emitted: &[RawRow]| -> BTreeMap<(usize, usize), String> {
        let mut seen = BTreeMap::new();
        let mut ids = std::collections::BTreeSet::new();
        for row in emitted {
            let mut attributes = row_attributes(row);
            let ((enc, event), uid) = event_of(&mut attributes);
            assert_eq!(attributes, expected(enc, event), "event {event} of {enc}");
            assert_eq!(
                row_field(row, "ingested_at"),
                &RowValue::Str(micros(ingested(enc, event)).iso_us())
            );
            assert!(ids.insert(row.id.clone()), "row {} twice", row.id);
            assert!(
                seen.insert((enc, event), uid).is_none(),
                "event {event} of {enc} twice"
            );
        }
        seen
    };
    let of_row = |row: usize| -> BTreeMap<(usize, usize), String> {
        uids.iter()
            .filter(|((_, r), _)| *r == row)
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    };
    let from = RowCursor {
        ingested_at: micros(ago(900)),
        row_hash: None,
    };
    let first = check_new_rows(&telemetry, now, Some(from)).await;
    assert_eq!(first.error, None);
    let first_rows = first.new_rows.unwrap();
    assert_eq!(check(&first_rows.rows), of_row(0));
    let later = now + TimeDelta::seconds(60);
    let second = check_new_rows(&telemetry, later, first_rows.cursor.clone()).await;
    assert_eq!(second.error, None);
    let second_rows = second.new_rows.unwrap();
    assert_eq!(check(&second_rows.rows), of_row(1));
    let both: Vec<RawRow> = first_rows
        .rows
        .iter()
        .chain(&second_rows.rows)
        .cloned()
        .collect();
    assert_eq!(check(&both), uids);
    let third = check_new_rows(
        &telemetry,
        later + TimeDelta::seconds(60),
        second_rows.cursor.clone(),
    )
    .await;
    assert_eq!(third.error, None);
    assert_eq!(third.new_rows.unwrap().rows, Vec::new());

    let sent = assert_statements_fit(&admin, &database, since).await;
    assert!(sent.iter().any(|s| s.lists == 1), "{sent:#?}");
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// Every statement sent for `database` since `since` finished, under the server's own
/// `max_query_size` of 262,144 bytes. Returns them.
async fn assert_statements_fit(admin: &ClickHouse, database: &str, since: &str) -> Vec<Sent> {
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let sent: Vec<Sent> = admin
        .rows(
            &format!(
                "SELECT toString(type) AS kind, length(query) AS sql, \
                 substring(query, 1, 40) AS start, Settings['max_query_size'] AS query_size, \
                 substring(exception, 1, 200) AS error, \
                 toUInt8(position(query, 'arraySlice(') > 0) AS lists FROM system.query_log \
                 WHERE type != 'QueryStart' \
                 AND (has(databases, '{database}') OR position(query, '{database}.') > 0) \
                 AND event_time_microseconds >= toDateTime64('{since}', 6) \
                 AND position(query, 'system.query_log') = 0 \
                 ORDER BY event_time_microseconds"
            ),
            &[],
        )
        .await
        .unwrap();
    assert!(sent.len() > 4, "{sent:#?}");
    let largest = sent.iter().max_by_key(|s| s.sql).unwrap();
    eprintln!(
        "{} statements, the largest {} bytes: {}",
        sent.len(),
        largest.sql,
        largest.start
    );
    for statement in &sent {
        assert_eq!(statement.error, "", "{statement:?}");
        assert_eq!(statement.kind, "QueryFinish", "{statement:?}");
        assert_eq!(statement.query_size, "", "{statement:?}");
        assert!(statement.sql < 262_144, "{statement:?}");
    }
    sent
}

/// The share setting and stamp of the stamped-region test.
const SHARE_SETTING: &str = "SQL_share";
const SHARE: &str = "synthetic";
const REGION: &str = "region";
const REGION_EVENTS: usize = 257;

#[tokio::test]
#[ignore]
async fn events_whose_only_field_is_the_stamp_read_and_check_with_the_stamp() {
    // Two encodings read their attributes name by name; 257 read them from lists.
    for events in [2, REGION_EVENTS] {
        read_stamped(events).await;
    }
}

/// [`events_whose_only_field_is_the_stamp_read_and_check_with_the_stamp`] over `events` encodings.
async fn read_stamped(events: usize) {
    let database = format!("{DATABASE}_stamped_{events}");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    // Encodings of one string field, each named `region`, which the scope's stamp supplies, so no
    // encoding sets a name of the map itself. One event of each,
    // stored a minute ago, each a millisecond apart.
    let ids: Vec<(String, u64)> = (0..events)
        .map(|n| {
            let mut bytes = [0u8; 32];
            bytes[0] = (n % 256) as u8;
            bytes[1] = (n / 256) as u8;
            bytes[2] = 0x7e;
            bytes[31] = 0x5a;
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let mut first = [0u8; 8];
            first.copy_from_slice(&bytes[..8]);
            (hex, u64::from_le_bytes(first))
        })
        .collect();
    let ingested = |n: usize| now - TimeDelta::seconds(60) + TimeDelta::milliseconds(n as i64);
    let rows: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(n, (_, number))| {
            let fields = [Spec {
                kind: "string",
                text: format!("stored {n}"),
                state: 0,
            }];
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {n}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (ingested(n) - TimeDelta::seconds(1)).timestamp_micros(),
                slot_values(&fields),
                ingested(n).timestamp_micros(),
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let bindings: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(n, (_, number))| {
            format!("({number}, {number}, 'region.obs.{n}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES {}",
                bindings.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
    let encodings: Vec<(String, String)> = ids
        .iter()
        .enumerate()
        .map(|(n, (id, _))| {
            let definition = json!({
                "definition_id": format!("def_region_{n}"),
                "event_name": format!("region.{n}"),
                "fields": [{"name": REGION, "type": "string"}],
                "kind": "event",
                "output_id": format!("out_region_{n}"),
                "severity": "info",
                "static": [],
                "version": 1,
            });
            (id.clone(), definition.to_string())
        })
        .collect();
    let scope = struct_ql::scope::ReadScope::with_share(
        &database,
        SHARE_SETTING,
        SHARE,
        REGION,
        Vec::new(),
        struct_ql::scope::Words::installation(),
    );
    let reader =
        ClickHouseTelemetry::scoped(ClickHouse::new(connection()).unwrap(), scope, Vec::new())
            .unwrap();
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
    let since: Vec<ServerNow> = admin
        .rows("SELECT toString(now64(6)) AS at", &[])
        .await
        .unwrap();
    let since = &since[0].at;

    // Every event's attributes: the stamp, not the stored value, and the capture metadata.
    let expected = |n: usize| -> BTreeMap<String, String> {
        [
            (REGION.to_string(), SHARE.to_string()),
            ("struct.capture.metadata_version".into(), "1".into()),
            (
                "struct.capture.refs".into(),
                format!(
                    r#"[{{"definition_id":"def_region_{n}","observation_id":"region.obs.{n}","output_id":"out_region_{n}","owner":{{"kind":"baseline"}},"publication_revision":1}}]"#
                ),
            ),
        ]
        .into()
    };
    let event_of = |name: &str| -> usize { name.strip_prefix("region.").unwrap().parse().unwrap() };

    // A raw read of every event.
    let page = answer(
        &telemetry,
        now,
        json!({"result": "raw",
               "queries": [{"name": "rows", "signal": "logs", "limit": 1000,
                            "select": ["log.event_name", "attributes"]}]}),
    )
    .await;
    let mut seen = BTreeMap::new();
    for row in page["result"]["rows"].as_array().unwrap() {
        let n = event_of(row["fields"]["log.event_name"].as_str().unwrap());
        let mut attributes: BTreeMap<String, String> =
            serde_json::from_value(row["fields"]["attributes"].clone()).unwrap();
        let uid = attributes.remove("log.record.uid").unwrap();
        assert_eq!(attributes, expected(n), "event {n}");
        assert!(seen.insert(n, uid).is_none(), "event {n} twice");
    }
    assert_eq!(seen.len(), events, "{page}");

    // Each new row from a cursor 15 minutes back, a check at a time from the cursor the last one
    // returned, until a check finds none: every event once, with the same record IDs.
    let mut cursor = Some(RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(15)),
        row_hash: None,
    });
    let mut emitted = BTreeMap::new();
    let mut at = now;
    for _ in 0..events {
        at += TimeDelta::seconds(60);
        let result = check_new_rows(&telemetry, at, cursor.clone()).await;
        assert_eq!(result.error, None);
        let rows = result.new_rows.unwrap();
        if rows.rows.is_empty() {
            break;
        }
        for row in &rows.rows {
            let mut attributes = row_attributes(row);
            let uid = attributes.remove("log.record.uid").unwrap();
            let n = seen
                .iter()
                .find(|(_, u)| **u == uid)
                .map(|(n, _)| *n)
                .unwrap();
            assert_eq!(attributes, expected(n), "event {n}");
            assert!(emitted.insert(n, uid).is_none(), "event {n} twice");
        }
        cursor = rows.cursor.clone();
    }
    assert_eq!(emitted, seen);

    assert_statements_fit(&admin, &database, since).await;
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// Event encodings of [`many_fields`], the most the catalog holds in its tests.
const MANY_EVENTS: usize = 4_096;

/// The nine fields of the `n`-th of many event encodings: the same names in every one, each a
/// kind that turns with `n`, so each name sits in other slots of other encodings.
fn many_fields(n: usize) -> Vec<(String, &'static str, String)> {
    (0..9)
        .map(|i| {
            let kind = KINDS[(i + n) % KINDS.len()];
            let text = match kind {
                "string" => format!("event {n} field {i}"),
                "int" => (n as i64 * 10 - i as i64).to_string(),
                "float" => format!("{n}.25"),
                _ => (n + i).is_multiple_of(2).to_string(),
            };
            (format!("shared.f{i}"), kind, text)
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn thousands_of_event_encodings_read_and_check_within_the_statement_limit() {
    let database = format!("{DATABASE}_many");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    // 4,096 encodings of the same nine names, one event of each, stored a minute ago, each a
    // millisecond apart.
    let ids: Vec<(String, u64)> = (0..MANY_EVENTS)
        .map(|n| {
            let mut bytes = [0u8; 32];
            bytes[0] = (n % 256) as u8;
            bytes[1] = (n / 256) as u8;
            bytes[2] = 0x6d;
            bytes[31] = 0x5a;
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let mut first = [0u8; 8];
            first.copy_from_slice(&bytes[..8]);
            (hex, u64::from_le_bytes(first))
        })
        .collect();
    let ingested = |n: usize| now - TimeDelta::seconds(60) + TimeDelta::milliseconds(n as i64);
    let rows: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(n, (_, number))| {
            let fields: Vec<Spec> = many_fields(n)
                .into_iter()
                .map(|(_, kind, text)| Spec {
                    kind,
                    text,
                    state: 0,
                })
                .collect();
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (ingested(n) - TimeDelta::seconds(1)).timestamp_micros(),
                n % 60_000,
                slot_values(&fields),
                ingested(n).timestamp_micros(),
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
                 ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    let bindings: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(n, (_, number))| {
            format!("({number}, {number}, 'many.obs.{n}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_bindings VALUES {}",
                bindings.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
            ),
            &[],
        )
        .await
        .unwrap();
    let encodings: Vec<(String, String)> = ids
        .iter()
        .enumerate()
        .map(|(n, (id, _))| {
            let fields: Vec<Value> = many_fields(n)
                .into_iter()
                .map(|(name, kind, _)| json!({"name": name, "type": kind}))
                .collect();
            let definition = json!({
                "definition_id": format!("def_many_{n}"),
                "event_name": format!("many.{n}"),
                "fields": fields,
                "kind": "event",
                "output_id": format!("out_many_{n}"),
                "severity": "info",
                "static": [],
                "version": 1,
            });
            (id.clone(), definition.to_string())
        })
        .collect();
    let telemetry_of = |encodings: Vec<(String, String)>| {
        let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
        Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, encodings)))
    };
    let telemetry = telemetry_of(encodings.clone());
    let since: Vec<ServerNow> = admin
        .rows("SELECT toString(now64(6)) AS at", &[])
        .await
        .unwrap();
    let since = &since[0].at;

    let expected = |n: usize| -> BTreeMap<String, String> {
        let mut map: BTreeMap<String, String> = many_fields(n)
            .into_iter()
            .map(|(name, _, text)| (name, text))
            .collect();
        map.insert("struct.capture.metadata_version".into(), "1".into());
        map.insert(
            "struct.capture.refs".into(),
            format!(
                r#"[{{"definition_id":"def_many_{n}","observation_id":"many.obs.{n}","output_id":"out_many_{n}","owner":{{"kind":"baseline"}},"publication_revision":1}}]"#
            ),
        );
        map
    };
    let event_of = |name: &str| -> usize { name.strip_prefix("many.").unwrap().parse().unwrap() };

    // Raw reads: the newest thousand, and one event by name.
    for filter in [None, Some("log.event_name = 'many.17'")] {
        let mut query = json!({"name": "rows", "signal": "logs", "limit": 1000,
                               "select": ["log.event_name", "attributes"]});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        let page = answer(
            &telemetry,
            now,
            json!({"result": "raw", "queries": [query]}),
        )
        .await;
        let rows = page["result"]["rows"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            if filter.is_some() { 1 } else { 1000 },
            "{filter:?}"
        );
        for row in rows {
            let n = event_of(row["fields"]["log.event_name"].as_str().unwrap());
            let mut attributes: BTreeMap<String, String> =
                serde_json::from_value(row["fields"]["attributes"].clone()).unwrap();
            attributes.remove("log.record.uid").unwrap();
            assert_eq!(attributes, expected(n), "event {n}");
        }
    }

    // Each new row from a cursor 15 minutes back until a check finds none: every event once, its
    // attributes exact and in the order a read of two encodings, name by name, gives them.
    let small = telemetry_of(encodings[..2].to_vec());
    let from = RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(15)),
        row_hash: None,
    };
    let order = |row: &RawRow| -> Vec<String> {
        let RowValue::Map(items) = row_field(row, "attributes") else {
            panic!("a row without attributes: {row:?}");
        };
        items.iter().map(|(k, _)| k.clone()).collect()
    };
    let narrow = check_new_rows(&small, now + TimeDelta::seconds(60), Some(from.clone())).await;
    let narrow = narrow.new_rows.unwrap();
    let first = narrow.rows.first().unwrap();
    let observed = |attributes: &BTreeMap<String, String>| -> usize {
        let refs = &attributes["struct.capture.refs"];
        let at = refs.find("many.obs.").unwrap() + "many.obs.".len();
        refs[at..].split('"').next().unwrap().parse().unwrap()
    };
    let first_n = observed(&row_attributes(first));
    let mut cursor = Some(from);
    let mut emitted = BTreeMap::new();
    let mut at = now;
    for _ in 0..MANY_EVENTS {
        at += TimeDelta::seconds(60);
        let result = check_new_rows(&telemetry, at, cursor.clone()).await;
        assert_eq!(result.error, None);
        let rows = result.new_rows.unwrap();
        if rows.rows.is_empty() {
            break;
        }
        for row in &rows.rows {
            let mut attributes = row_attributes(row);
            let uid = attributes.remove("log.record.uid").unwrap();
            let n = observed(&attributes);
            assert_eq!(attributes, expected(n), "event {n}");
            if n == first_n {
                assert_eq!(order(row), order(first), "event {n}");
            }
            assert!(emitted.insert(n, uid).is_none(), "event {n} twice");
        }
        cursor = rows.cursor.clone();
    }
    assert_eq!(emitted.len(), MANY_EVENTS);

    let sent = assert_statements_fit(&admin, &database, since).await;
    assert!(sent.iter().any(|s| s.lists == 1), "{sent:#?}");
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The ID of a pair encoding (`suffix` 1 or 2) whose first eight bytes the other shares, or of
/// filler encoding `suffix` past 2, and its `EncodingId`.
fn pair_id(suffix: usize) -> (String, u64) {
    let mut bytes = [0u8; 32];
    bytes[0] = 0x9c;
    bytes[1] = if suffix > 2 { (suffix % 256) as u8 } else { 0 };
    bytes[2] = if suffix > 2 {
        1 + (suffix / 256) as u8
    } else {
        0
    };
    bytes[31] = (suffix % 256) as u8;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    (hex, u64::from_le_bytes(first))
}

/// The eight string fields of the first pair encoding, the second's, and filler `n`'s. The pair
/// share `pair.shared`, the first's eighth field and the second's first. The second's eighth,
/// `pair.captured`, the first holds static.
fn pair_names(suffix: usize) -> Vec<String> {
    match suffix {
        1 => (0..7)
            .map(|i| format!("pair.first.{i}"))
            .chain(["pair.shared".to_string()])
            .collect(),
        2 => ["pair.shared".to_string()]
            .into_iter()
            .chain((1..7).map(|i| format!("pair.second.{i}")))
            .chain(["pair.captured".to_string()])
            .collect(),
        n => (0..8)
            .map(|i| {
                let head = format!("filler{n}.f{i}.");
                format!("{head}{}", "x".repeat(150 - head.len()))
            })
            .collect(),
    }
}

/// The static values of pair encoding `suffix`: the first holds `pair.captured`, which the second
/// captures, and both hold `pair.static`, which none captures, the first with empty text.
fn pair_statics(suffix: usize) -> Vec<(&'static str, &'static str)> {
    match suffix {
        1 => vec![
            ("pair.captured", "static of the first"),
            ("pair.static", ""),
        ],
        2 => vec![("pair.static", "static of the second")],
        _ => Vec::new(),
    }
}

fn pair_definition(suffix: usize) -> String {
    let fields: Vec<Value> = pair_names(suffix)
        .into_iter()
        .map(|name| json!({"name": name, "type": "string"}))
        .collect();
    let statics: Vec<Value> = pair_statics(suffix)
        .into_iter()
        .map(|(name, value)| json!({"name": name, "type": "string", "value": value}))
        .collect();
    json!({
        "definition_id": format!("def_pair_{suffix}"),
        "event_name": format!("pair.{suffix}"),
        "fields": fields,
        "kind": "event",
        "output_id": format!("out_pair_{suffix}"),
        "severity": "info",
        "static": statics,
        "version": 1,
    })
    .to_string()
}

const FILLERS: usize = 20;

#[tokio::test]
#[ignore]
async fn encodings_sharing_their_first_eight_id_bytes_read_alike_by_name_and_from_lists() {
    // Two encodings of eight string fields whose IDs differ only past the eighth byte, so their
    // rows share one `EncodingId`, and 20 more whose 160 names of 150 bytes take a read's
    // statement past 64 KiB. The first holds `pair.captured` static and the second captures it in
    // its eighth slot; both hold `pair.static`, which none captures, the first with empty text.
    let database = format!("{DATABASE}_sharing");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - TimeDelta::seconds(seconds);
    let (_, number) = pair_id(1);
    assert_eq!(pair_id(2).1, number);
    assert_ne!(pair_id(1).0, pair_id(2).0);
    // Rows of the shared number, one stored 5 minutes ago and one 5 seconds ago, one of the third
    // encoding, and three more of the shared number stored 5 minutes ago whose eighth slot is
    // null, missing and truncated. Each holds `value(row, slot)` in its eight string slots, the
    // eighth with the state given.
    let value = |row: usize, slot: usize| format!("row {row} slot {slot}");
    let stored: [(u64, i64, u8); 6] = [
        (number, 300, 0),
        (number, 5, 0),
        (pair_id(3).1, 300, 0),
        (number, 300, 2),
        (number, 300, 1),
        (number, 300, 8),
    ];
    let rows: Vec<String> = stored
        .iter()
        .enumerate()
        .map(|(row, (number, seconds, eighth))| {
            let specs: Vec<Spec> = (1..=8)
                .map(|slot| Spec {
                    kind: "string",
                    text: value(row, slot),
                    state: if slot == 8 { *eighth } else { 0 },
                })
                .collect();
            let at = ago(*seconds - row as i64);
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {row}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (at - TimeDelta::seconds(1)).timestamp_micros(),
                slot_values(&specs),
                at.timestamp_micros(),
            )
        })
        .collect();
    let numbers: std::collections::BTreeSet<u64> = stored.iter().map(|(n, ..)| *n).collect();
    let bindings: Vec<String> = numbers
        .iter()
        .map(|n| format!("({n}, {n}, 'pair.obs.{n}', '', 1, NULL, NULL, NULL, now())"))
        .collect();
    for statement in [
        format!(
            "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
             ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
            rows.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_bindings VALUES {}",
            bindings.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_resources VALUES \
             (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }

    // Each name of the shared number reads the slot of the first encoding that captures it: the
    // first's seven own names and `pair.shared` its eight slots, the second's six own names and
    // `pair.captured` its last seven, over the first's static `pair.captured`. A null or missing
    // eighth slot leaves both eighth names out, never the static; a truncated one keeps its
    // text. `pair.static`, which none captures, is the first's static, empty.
    let expected = |row: usize, eighth: u8| -> BTreeMap<String, String> {
        let mut attributes: BTreeMap<String, String> = (1..=7)
            .map(|slot| (pair_names(1)[slot - 1].clone(), value(row, slot)))
            .chain((2..=7).map(|slot| (pair_names(2)[slot - 1].clone(), value(row, slot))))
            .collect();
        if matches!(eighth, 0 | 8) {
            attributes.insert("pair.shared".into(), value(row, 8));
            attributes.insert("pair.captured".into(), value(row, 8));
        }
        attributes.insert("pair.static".into(), String::new());
        attributes.insert("struct.capture.metadata_version".into(), "1".into());
        if eighth != 0 {
            attributes.insert(
                "struct.capture.field_states".into(),
                json!({"pair.shared": state_name(eighth)}).to_string(),
            );
        }
        attributes
    };
    assert_eq!(expected(0, 0)["pair.shared"], value(0, 8));
    assert_eq!(expected(0, 0)["pair.second.1"], value(0, 2));
    assert_eq!(expected(0, 0)["pair.captured"], value(0, 8));
    assert!(!expected(3, 2).contains_key("pair.captured"));

    // A read of the pair and one filler builds its map a name at a time; one of every filler
    // builds it from lists.
    let telemetry = |fillers: usize| {
        let encodings: Vec<(String, String)> = (1..=2 + fillers)
            .map(|suffix| (pair_id(suffix).0, pair_definition(suffix)))
            .collect();
        let (catalog, skipped) = ObservationCatalog::from_encodings(1, &encodings).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(
            catalog.of(struct_ql::contract::Signal::Logs).len(),
            2 + fillers
        );
        let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
        Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, encodings)))
    };
    // The attributes of every row a read returns, by record ID, each once.
    let by_uid =
        |rows: Vec<BTreeMap<String, String>>| -> BTreeMap<String, BTreeMap<String, String>> {
            let mut out = BTreeMap::new();
            for mut attributes in rows {
                attributes.remove("struct.capture.refs").unwrap();
                let uid = attributes.remove("log.record.uid").unwrap();
                assert!(out.insert(uid.clone(), attributes).is_none(), "{uid} twice");
            }
            out
        };
    let reads = |telemetry: Telemetry| async move {
        let page = answer(
            &telemetry,
            now,
            json!({"result": "raw", "queries": [{"name": "rows", "signal": "logs", "limit": 100,
                                                  "select": ["attributes"]}]}),
        )
        .await;
        let raw = by_uid(
            page["result"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| serde_json::from_value(row["fields"]["attributes"].clone()).unwrap())
                .collect(),
        );
        // From a cursor 15 minutes back: the rows stored 5 minutes ago; from the cursor it returns,
        // a minute on, the row stored 5 seconds ago.
        let mut cursor = Some(RowCursor {
            ingested_at: micros(ago(900)),
            row_hash: None,
        });
        let mut emitted = Vec::new();
        for at in [now, now + TimeDelta::seconds(60)] {
            let result = check_new_rows(&telemetry, at, cursor).await;
            assert_eq!(result.error, None);
            let rows = result.new_rows.unwrap();
            emitted.push(by_uid(rows.rows.iter().map(row_attributes).collect()));
            cursor = rows.cursor;
        }
        let mut counts = Vec::new();
        for name in ["pair.captured", "pair.shared", "pair.static"] {
            for filter in [format!("{name} EXISTS"), format!("{name} NOT EXISTS")] {
                let n = count(&telemetry, now, &filter).await;
                counts.push((filter, n));
            }
        }
        (raw, emitted, counts)
    };

    let since = |rows: Vec<ServerNow>| rows[0].at.clone();
    let named_since = since(
        admin
            .rows("SELECT toString(now64(6)) AS at", &[])
            .await
            .unwrap(),
    );
    let (named_raw, named_emitted, named_counts) = reads(telemetry(1)).await;
    let named_sent = assert_statements_fit(&admin, &database, &named_since).await;
    assert!(named_sent.iter().all(|s| s.lists == 0), "{named_sent:#?}");
    let listed_since = since(
        admin
            .rows("SELECT toString(now64(6)) AS at", &[])
            .await
            .unwrap(),
    );
    let (listed_raw, listed_emitted, listed_counts) = reads(telemetry(FILLERS)).await;
    let listed_sent = assert_statements_fit(&admin, &database, &listed_since).await;
    assert!(listed_sent.iter().any(|s| s.lists == 1), "{listed_sent:#?}");

    assert_eq!(listed_raw, named_raw);
    assert_eq!(listed_emitted, named_emitted);
    assert_eq!(listed_counts, named_counts);
    assert_eq!(named_raw.len(), 6);
    let pair_rows: Vec<&BTreeMap<String, String>> = named_raw
        .values()
        .filter(|a| a.contains_key("pair.first.0"))
        .collect();
    let mut seen: Vec<usize> = pair_rows
        .iter()
        .map(|a| {
            let row = [0, 1, 3, 4, 5]
                .into_iter()
                .find(|row| a["pair.first.0"] == value(*row, 1))
                .unwrap();
            assert_eq!(**a, expected(row, stored[row].2), "row {row}");
            row
        })
        .collect();
    seen.sort();
    assert_eq!(seen, [0, 1, 3, 4, 5]);
    // Captured in rows 0, 1 and 5 (truncated), null in 3, missing in 4; every row of the shared
    // number holds `pair.static`; the third encoding's row holds none of them.
    let want: Vec<(String, f64)> = [
        ("pair.captured", 3.0),
        ("pair.shared", 3.0),
        ("pair.static", 5.0),
    ]
    .into_iter()
    .flat_map(|(name, n)| {
        [
            (format!("{name} EXISTS"), n),
            (format!("{name} NOT EXISTS"), 6.0 - n),
        ]
    })
    .collect();
    assert_eq!(named_counts, want);
    let [first, second] = named_emitted.as_slice() else {
        panic!("{named_emitted:?}");
    };
    assert_eq!(first.len(), 5);
    assert_eq!(second.len(), 1);
    let all: BTreeMap<String, BTreeMap<String, String>> = first
        .iter()
        .chain(second)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(all, named_raw);
    assert!(second.values().all(|a| *a == expected(1, 0)));
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The encodings of [`reads_and_checks_of_32_768_event_encodings_return_each_severity_exactly`].
const SEVERITY_ENCODINGS: usize = 32_768;
/// Each encoding's severity, by its number modulo six, and the number it reads as.
const SEVERITIES: [(&str, u8); 6] = [
    ("trace", 1),
    ("debug", 5),
    ("info", 9),
    ("warn", 13),
    ("error", 17),
    ("fatal", 21),
];

#[tokio::test]
#[ignore]
async fn reads_and_checks_of_32_768_event_encodings_return_each_severity_exactly() {
    // 32,768 encodings of nine shared string names, each with a severity of its own, and one event
    // of every 61st and of the last, so each of the six severities has events, stored a minute ago,
    // each a millisecond apart: an unfiltered read of every
    // field binds the severity numbers with the encoding numbers, as a statement listing them would
    // be past 64 KiB.
    let database = format!("{DATABASE}_severity");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ids: Vec<(String, u64)> = (0..SEVERITY_ENCODINGS)
        .map(|n| {
            let mut bytes = [0u8; 32];
            bytes[0] = (n % 256) as u8;
            bytes[1] = (n / 256) as u8;
            bytes[2] = 0x5e;
            bytes[31] = 0x5a;
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let mut first = [0u8; 8];
            first.copy_from_slice(&bytes[..8]);
            (hex, u64::from_le_bytes(first))
        })
        .collect();
    let stored: Vec<usize> = (0..SEVERITY_ENCODINGS)
        .step_by(61)
        .chain([SEVERITY_ENCODINGS - 1])
        .collect();
    let ingested = |n: usize| now - TimeDelta::seconds(60) + TimeDelta::milliseconds(n as i64);
    let fields = |n: usize| -> Vec<Spec> {
        (0..9)
            .map(|i| Spec {
                kind: "string",
                text: format!("event {n} field {i}"),
                state: 0,
            })
            .collect()
    };
    let rows: Vec<String> = stored
        .iter()
        .map(|&n| {
            let number = ids[n].1;
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {n}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (ingested(n) - TimeDelta::seconds(1)).timestamp_micros(),
                slot_values(&fields(n)),
                ingested(n).timestamp_micros(),
            )
        })
        .collect();
    let bindings: Vec<String> = stored
        .iter()
        .map(|&n| {
            let number = ids[n].1;
            format!("({number}, {number}, 'severity.obs.{n}', '', 1, NULL, NULL, NULL, now())")
        })
        .collect();
    for statement in [
        format!(
            "INSERT INTO {database}.observation_events (ServiceName, EncodingId, BindingId, \
             ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}, IngestedAt) VALUES {}",
            rows.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_bindings VALUES {}",
            bindings.join(", ")
        ),
        format!(
            "INSERT INTO {database}.observation_resources VALUES \
             (7, '', map('service.name', 'wide-shop'), 'wide', '', '', map(), now())"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let encodings: Vec<(String, String)> = ids
        .iter()
        .enumerate()
        .map(|(n, (id, _))| {
            let fields: Vec<Value> = (0..9)
                .map(|i| json!({"name": format!("shared.f{i}"), "type": "string"}))
                .collect();
            let definition = json!({
                "definition_id": format!("def_severity_{n}"),
                "event_name": format!("severity.{n}"),
                "fields": fields,
                "kind": "event",
                "output_id": format!("out_severity_{n}"),
                "severity": SEVERITIES[n % SEVERITIES.len()].0,
                "static": [],
                "version": 1,
            });
            (id.clone(), definition.to_string())
        })
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));

    let page = answer(
        &telemetry,
        now,
        json!({"result": "raw", "queries": [{"name": "rows", "signal": "logs", "limit": 1000,
                                             "select": ["*"]}]}),
    )
    .await;
    let rows = page["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), stored.len(), "{page}");
    let mut seen = std::collections::BTreeSet::new();
    for row in rows {
        let fields = &row["fields"];
        let n: usize = fields["EventName"]
            .as_str()
            .and_then(|name| name.strip_prefix("severity."))
            .unwrap_or_else(|| panic!("{row}"))
            .parse()
            .unwrap();
        let (text, number) = SEVERITIES[n % SEVERITIES.len()];
        let read = match &fields["SeverityNumber"] {
            Value::String(text) => text.parse::<f64>().unwrap(),
            other => other.as_f64().unwrap(),
        };
        assert_eq!(read, f64::from(number), "event {n}: {row}");
        assert_eq!(
            fields["SeverityText"],
            json!(text.to_uppercase()),
            "event {n}"
        );
        assert_eq!(
            fields["LogAttributes"]["shared.f8"],
            json!(format!("event {n} field 8")),
            "event {n}"
        );
        assert!(seen.insert(n), "event {n} twice");
    }
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), stored);

    // A filter on the severity number counts the events of that severity.
    for (text, number) in SEVERITIES {
        let page = answer(
            &telemetry,
            now,
            json!({"result": "table", "queries": [{"name": "q", "signal": "logs",
                   "aggregation": "count()", "filter": format!("severity_number = {number}")}]}),
        )
        .await;
        let want = stored
            .iter()
            .filter(|n| SEVERITIES[*n % SEVERITIES.len()].1 == number)
            .count();
        assert!(want > 0, "{text} is stored");
        let got = page["result"]["rows"][0]["values"]["q"]
            .as_f64()
            .unwrap_or(0.0);
        assert_eq!(got, want as f64, "{text}: {page}");
    }

    // A read filtered by `EXISTS` on a shared field returns every event once.
    let page = answer(
        &telemetry,
        now,
        json!({"result": "raw", "queries": [{"name": "rows", "signal": "logs", "limit": 1000,
               "filter": "shared.f8 EXISTS", "select": ["log.event_name", "attributes"]}]}),
    )
    .await;
    let mut named: Vec<usize> = page["result"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let name = row["fields"]["log.event_name"].as_str().unwrap_or_default();
            let n: usize = name.strip_prefix("severity.").unwrap().parse().unwrap();
            assert_eq!(
                row["fields"]["attributes"]["shared.f8"],
                json!(format!("event {n} field 8")),
                "{row}"
            );
            n
        })
        .collect();
    named.sort_unstable();
    assert_eq!(named, stored, "{page}");

    // Each-new-row checks from a cursor emit every event once, with its exact attributes.
    let mut cursor = Some(RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(15)),
        row_hash: None,
    });
    let mut emitted = std::collections::BTreeSet::new();
    let mut at = now;
    loop {
        at += TimeDelta::seconds(60);
        let result = check_new_rows(&telemetry, at, cursor.clone()).await;
        assert_eq!(result.error, None);
        let rows = result.new_rows.unwrap();
        if rows.rows.is_empty() {
            break;
        }
        for row in &rows.rows {
            let attributes = row_attributes(row);
            let refs = &attributes["struct.capture.refs"];
            let from = refs.find("severity.obs.").unwrap() + "severity.obs.".len();
            let n: usize = refs[from..].split('"').next().unwrap().parse().unwrap();
            assert_eq!(attributes["shared.f8"], format!("event {n} field 8"));
            assert!(emitted.insert(n), "event {n} twice");
        }
        cursor = rows.cursor.clone();
    }
    assert_eq!(emitted.into_iter().collect::<Vec<_>>(), stored);
    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}
