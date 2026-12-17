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

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{answer_document, ClickHouseTelemetry, Telemetry};
use struct_api::time::FixedClock;
use struct_ql::compile::observation::{ObservationCatalog, MAX_TYPED_FIELDS};
use struct_ql::Json;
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
        let number = |v: &str| {
            if v.is_empty() {
                "0".to_string()
            } else {
                v.to_string()
            }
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
