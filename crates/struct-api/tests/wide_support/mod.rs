//! What the wide typed-read suites share: a ClickHouse connection, encoding IDs, typed rows built
//! as the writer stores them, and the query route's answers.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::check::{self, Budget, Inputs, Ran};
use struct_api::store::telemetry::estimate::Deadline;
use struct_api::store::telemetry::{answer_document, Telemetry};
use struct_api::time::{FixedClock, SystemClock};
use struct_ql::interfaces::{RawRow, RowCursor};
use struct_ql::rollups::Routing;
use struct_ql::{ConditionResult, Json, Monitor, RowValue};
use struct_telemetry::Connection;

pub const KINDS: [&str; 4] = ["string", "int", "float", "bool"];

pub fn connection() -> Connection {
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
pub fn encoding_id(width: usize) -> (String, u64) {
    let mut bytes = [0u8; 32];
    bytes[0] = width as u8;
    bytes[1] = 0xa5;
    bytes[31] = 0x5a;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    (hex, u64::from_le_bytes(first))
}

/// [`encoding_id`] with the eighth byte set high, so its `EncodingId` has 20 digits.
pub fn long_encoding_id(seed: usize) -> (String, u64) {
    let (hex, _) = encoding_id(seed);
    let hex = format!("{}f3{}", &hex[..14], &hex[16..]);
    let mut first = [0u8; 8];
    for (i, byte) in first.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    let number = u64::from_le_bytes(first);
    assert_eq!(number.to_string().len(), 20);
    (hex, number)
}

pub fn state_name(code: u8) -> &'static str {
    match code {
        1 => "missing",
        2 => "null",
        8 => "truncated",
        _ => "captured",
    }
}

pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// One field of a record: its type, the text of its value and its state code.
pub struct Spec {
    pub kind: &'static str,
    pub text: String,
    pub state: u8,
}

/// A record's `StatePack`, slots and tail columns, as the writer stores them: the first eight
/// fields in their type's next slot, the rest in their type's tail array, in field order.
pub fn slot_values(fields: &[Spec]) -> String {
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

pub const SLOT_COLUMNS: &str =
    "StatePack, Int1, Int2, Int3, Int4, Int5, Int6, Int7, Int8, Float1, \
    Float2, Float3, Float4, Float5, Float6, Float7, Float8, Bools, Str1, Str2, Str3, Str4, Str5, \
    Str6, Str7, Str8, TailStates, TailInts, TailFloats, TailBools, TailStrs";

pub async fn answer(telemetry: &Telemetry, at: DateTime<Utc>, document: Value) -> Value {
    answer_from(telemetry, at, at - TimeDelta::hours(1), document).await
}

/// The query route's answer over `[start, at + 1 minute)`.
pub async fn answer_from(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    start: DateTime<Utc>,
    document: Value,
) -> Value {
    let answer = outcome_from(telemetry, at, start, document).await;
    assert_eq!(answer["error"], Value::Null, "{answer}");
    answer
}

/// [`answer_from`], or the answer that says why the read failed.
pub async fn outcome_from(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    start: DateTime<Utc>,
    document: Value,
) -> Value {
    let rfc = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut document = document;
    document["version"] = json!("struct-condition/1");
    document["kind"] = json!("query");
    document["range"] = json!({"start": rfc(start), "end": rfc(at + TimeDelta::minutes(1))});
    let answer = answer_document(
        telemetry,
        Arc::new(FixedClock::new(at + TimeDelta::minutes(1))),
        "wide",
        Json::parse(&document.to_string()).unwrap(),
    )
    .await
    .unwrap();
    serde_json::to_value(&answer).unwrap()
}

pub fn catalog_row(number: u64, fields: &[(String, &str)], name_field: i16) -> String {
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

pub fn micros(at: DateTime<Utc>) -> struct_ql::Timestamp {
    struct_ql::Timestamp::from_unix_micros(at.timestamp_micros()).unwrap()
}

/// One each-new-row check of `wide-shop`'s logs at `at` from `cursor`: its result.
pub async fn check_new_rows(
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

pub fn row_field<'r>(row: &'r RawRow, name: &str) -> &'r RowValue {
    &row.fields.iter().find(|(n, _)| n == name).unwrap().1
}

/// An emitted row's attributes as texts.
pub fn row_attributes(row: &RawRow) -> BTreeMap<String, String> {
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
