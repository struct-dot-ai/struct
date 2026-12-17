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

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::check::{self, Budget, Inputs, Ran};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::{answer_document, ClickHouseTelemetry, Telemetry};
use struct_api::time::{FixedClock, SystemClock};
use struct_ql::compile::observation::{ObservationCatalog, MAX_TYPED_FIELDS};
use struct_ql::interfaces::{RawRow, RowCursor};
use struct_ql::rollups::Routing;
use struct_ql::{ConditionResult, Json, Monitor, RowValue};
use struct_telemetry::{ClickHouse, Connection};

const DATABASE: &str = "struct_api_wide_typed_reads";
const WIDTHS: [usize; 5] = [8, 9, 25, 64, MAX_TYPED_FIELDS];
const TOO_WIDE: usize = MAX_TYPED_FIELDS + 1;
const KINDS: [&str; 4] = ["string", "int", "float", "bool"];
/// A head field whose value is null, and a tail string sent cut.
const NULL_FIELD: usize = 2;
const TRUNCATED_FIELD: usize = 12;

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

/// The 64-hex-digit ID of the encoding of `width` fields, and its `EncodingId`: the ID's first
/// eight bytes, little-endian.
fn encoding_id(width: usize) -> (String, u64) {
    let mut bytes = [0u8; 32];
    bytes[0] = width as u8;
    bytes[1] = 0xa5;
    bytes[31] = 0x5a;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    (hex, u64::from_le_bytes(first))
}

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

fn state_name(code: u8) -> &'static str {
    match code {
        1 => "missing",
        2 => "null",
        8 => "truncated",
        _ => "captured",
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

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// One field of a record: its type, the text of its value and its state code.
struct Spec {
    kind: &'static str,
    text: String,
    state: u8,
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

/// A record's `StatePack`, slots and tail columns, as the writer stores them: the first eight
/// fields in their type's next slot, the rest in their type's tail array, in field order.
fn slot_values(fields: &[Spec]) -> String {
    let mut ints = vec!["0".to_string(); 8];
    let mut floats = vec!["0".to_string(); 8];
    let mut strs = vec!["''".to_string(); 8];
    let mut bools = 0u8;
    let mut pack = 0u32;
    let mut head_counts = [0usize; 4];
    let (mut tail_states, mut tail_ints, mut tail_floats, mut tail_bools, mut tail_strs) =
        (vec![], vec![], vec![], vec![], vec![]);
    for (index, field) in fields.iter().enumerate() {
        let value = if field.state == 0 || field.state == 8 {
            field.text.clone()
        } else {
            String::new()
        };
        let number = |v: &str| match v {
            "" => "0".to_string(),
            "NaN" => "nan".to_string(),
            "Infinity" => "inf".to_string(),
            "-Infinity" => "-inf".to_string(),
            _ => v.to_string(),
        };
        if index < 8 {
            pack |= u32::from(field.state) << (4 * index);
            let k = KINDS.iter().position(|k| *k == field.kind).unwrap();
            let slot = head_counts[k];
            head_counts[k] += 1;
            match field.kind {
                "string" => strs[slot] = quote(&value),
                "int" => ints[slot] = number(&value),
                "float" => floats[slot] = number(&value),
                _ => bools |= u8::from(value == "true") << slot,
            }
        } else {
            tail_states.push(field.state.to_string());
            match field.kind {
                "string" => tail_strs.push(quote(&value)),
                "int" => tail_ints.push(number(&value)),
                "float" => tail_floats.push(number(&value)),
                _ => tail_bools.push(if value == "true" { "1" } else { "0" }.to_string()),
            }
        }
    }
    format!(
        "{pack}, {}, {}, {bools}, {}, [{}], [{}], [{}], [{}], [{}]",
        ints.join(", "),
        floats.join(", "),
        strs.join(", "),
        tail_states.join(", "),
        tail_ints.join(", "),
        tail_floats.join(", "),
        tail_bools.join(", "),
        tail_strs.join(", "),
    )
}

const SLOT_COLUMNS: &str = "StatePack, Int1, Int2, Int3, Int4, Int5, Int6, Int7, Int8, Float1, \
    Float2, Float3, Float4, Float5, Float6, Float7, Float8, Bools, Str1, Str2, Str3, Str4, Str5, \
    Str6, Str7, Str8, TailStates, TailInts, TailFloats, TailBools, TailStrs";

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

async fn answer(telemetry: &Telemetry, at: DateTime<Utc>, document: Value) -> Value {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut document = document;
    document["version"] = json!("struct-condition/1");
    document["kind"] = json!("query");
    document["range"] =
        json!({"start": rfc(at - TimeDelta::hours(1)), "end": rfc(at + TimeDelta::minutes(1))});
    let answer = answer_document(
        telemetry,
        Arc::new(FixedClock::new(at + TimeDelta::minutes(1))),
        "wide",
        Json::parse(&document.to_string()).unwrap(),
    )
    .await
    .unwrap();
    let answer = serde_json::to_value(&answer).unwrap();
    assert_eq!(answer["error"], Value::Null, "{answer}");
    answer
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

fn catalog_row(number: u64, fields: &[(String, &str)], name_field: i16) -> String {
    let pairs: Vec<(String, String)> = fields
        .iter()
        .map(|(n, k)| (n.clone(), k.to_string()))
        .collect();
    let slots: Vec<String> = struct_ql::compile::observation::assign_slots(&pairs)
        .unwrap()
        .into_iter()
        .map(|f| quote(&f.slot))
        .collect();
    let names: Vec<String> = fields.iter().map(|(n, _)| quote(n)).collect();
    format!(
        "({number}, 'Internal', '', {name_field}, [{}], [{}], map(), now())",
        names.join(", "),
        slots.join(", ")
    )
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
            let attributes: BTreeMap<String, Value> =
                serde_json::from_value(row["fields"]["attributes"].clone()).unwrap();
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
            let states: BTreeMap<String, String> =
                match attributes.get("struct.capture.field_states") {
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

fn micros(at: DateTime<Utc>) -> struct_ql::Timestamp {
    struct_ql::Timestamp::from_unix_micros(at.timestamp_micros()).unwrap()
}

/// One each-new-row check of `wide-shop`'s logs at `at` from `cursor`: its result.
async fn check_new_rows(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    cursor: Option<RowCursor>,
) -> ConditionResult {
    let document = json!({
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "mode": "each_new_row",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()",
                     "filter": "service.name = 'wide-shop'"}],
        "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 0}
    });
    let monitor = Monitor::from_json(&Json::parse(&document.to_string()).unwrap()).unwrap();
    let own = Deadline::new(Arc::new(SystemClock), 60.0);
    let ran = check::run(
        telemetry,
        monitor,
        micros(at),
        Routing {
            catalog: Vec::new(),
            now: micros(at),
        },
        Inputs {
            cursor,
            ..Inputs::default()
        },
        Budget {
            own: &own,
            outer: None,
        },
    )
    .await
    .unwrap();
    match ran {
        Ran::Done { result, .. } => result,
        Ran::Raised { text, .. } => panic!("the check raised: {text}"),
    }
}

fn row_field<'r>(row: &'r RawRow, name: &str) -> &'r RowValue {
    &row.fields.iter().find(|(n, _)| n == name).unwrap().1
}

/// An emitted row's attributes as texts.
fn row_attributes(row: &RawRow) -> BTreeMap<String, String> {
    let RowValue::Map(items) = row_field(row, "attributes") else {
        panic!("a row without attributes: {row:?}");
    };
    items
        .iter()
        .map(|(k, v)| match v {
            RowValue::Str(text) => (k.clone(), text.clone()),
            other => panic!("{k} isn't text: {other:?}"),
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
