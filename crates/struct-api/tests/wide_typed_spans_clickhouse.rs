//! Field states, span updates and span rollups of typed records with fields after the eighth, read
//! from a real ClickHouse. Not run by default: each test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test wide_typed_spans_clickhouse -- --ignored --test-threads 1
//! ```
//!
//! - `struct.capture.field_states EXISTS` and `NOT EXISTS` on events of 9 and 121 fields and on
//!   spans of one contribution: a record whose fields are all captured, or whose only state is its
//!   span name's, has no field states; one whose tail attribute is null, missing or truncated has
//!   them, and the read returns them.
//! - A span of a 64-field creator and 25-field updates holding the same two attributes at other
//!   positions of each tail array: a missing or null update keeps the earlier value, a later
//!   truncated or captured one wins, in raw reads, field states, groups and filters.
//! - The span rollups' source and a completed refresh of spans of 9 and 121 fields: names and
//!   routes from the tail, captured, truncated, empty and unusable; incomplete spans and spans
//!   missing a contribution are left out; an unusable update keeps the earlier value.

#[path = "clickhouse_support/mod.rs"]
mod clickhouse_support;
mod wide_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_telemetry::ClickHouse;
use wide_support::{
    answer, catalog_row, connection, encoding_id, slot_values, state_name, Spec, KINDS,
    SLOT_COLUMNS,
};

const DATABASE: &str = "struct_api_wide_typed_spans";
const SPAN_NAME: &str = "struct.span.name";

/// A record's tag and the one field set unusable in it, with its state code.
type Case = (String, Option<(String, u8)>);
/// Fields given a text and a state code by name.
type Set<'a> = &'a [(&'a str, &'a str, u8)];

fn kind(index: usize) -> &'static str {
    KINDS[index % KINDS.len()]
}

/// A typed encoding: its fields, named `<label>.fNNN` unless `named` names them, and the field
/// holding its span's name.
struct Encoding {
    seed: u8,
    label: &'static str,
    kind: &'static str,
    fields: Vec<(String, &'static str)>,
    name_at: Option<usize>,
}

impl Encoding {
    fn new(
        seed: u8,
        label: &'static str,
        kind: &'static str,
        width: usize,
        named: &[(usize, &str)],
        name_at: Option<usize>,
    ) -> Encoding {
        let fields = (0..width)
            .map(|index| {
                let name = if name_at == Some(index) {
                    SPAN_NAME.to_string()
                } else if let Some((_, name)) = named.iter().find(|(i, _)| *i == index) {
                    name.to_string()
                } else {
                    format!("{label}.f{index:03}")
                };
                (name, self::kind(index))
            })
            .collect();
        Encoding {
            seed,
            label,
            kind,
            fields,
            name_at,
        }
    }

    fn id(&self) -> (String, u64) {
        encoding_id(self.seed as usize)
    }

    fn number(&self) -> u64 {
        self.id().1
    }

    fn definition(&self) -> String {
        let fields: Vec<Value> = self
            .fields
            .iter()
            .map(|(name, kind)| json!({"name": name, "type": kind}))
            .collect();
        let label = self.label;
        let mut definition = json!({
            "definition_id": format!("def_{label}"),
            "fields": fields,
            "kind": self.kind,
            "output_id": format!("out_{label}"),
            "static": [],
            "version": 1,
        });
        if self.kind == "event" {
            definition["event_name"] = json!(format!("{label}.event"));
            definition["severity"] = json!("info");
        } else if self.name_at.is_some() {
            definition["span_name"] = json!({"field": SPAN_NAME});
            definition["span_kind"] = json!("internal");
        }
        definition.to_string()
    }

    fn catalog_row(&self) -> String {
        catalog_row(
            self.number(),
            &self.fields,
            self.name_at.map_or(-1, |n| n as i16),
        )
    }

    /// A field's default text: `<label> <index>` for a string.
    fn default_text(&self, index: usize) -> String {
        match kind(index) {
            "string" => format!("{} {index}", self.label),
            "int" => (index as i64 * 10).to_string(),
            "float" => format!("{index}.5"),
            _ => index.is_multiple_of(3).to_string(),
        }
    }

    /// A record's fields: each one captured with its default text, but those `set` gives a text
    /// and state code by name.
    fn values(&self, set: &[(&str, &str, u8)]) -> Vec<Spec> {
        self.fields
            .iter()
            .enumerate()
            .map(|(index, (name, kind))| {
                let (text, state) = match set.iter().find(|(n, _, _)| n == name) {
                    Some((_, text, state)) => (text.to_string(), *state),
                    None => (self.default_text(index), 0),
                };
                Spec { kind, text, state }
            })
            .collect()
    }

    fn field(&self, index: usize) -> &str {
        &self.fields[index].0
    }
}

/// An event of `encoding`, the `position`-th of its batch.
fn event_row(encoding: &Encoding, at: DateTime<Utc>, position: usize, fields: &[Spec]) -> String {
    let number = encoding.number();
    format!(
        "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
         unhex('00112233445566778899aabbccddeeff'), {position}, {})",
        at.timestamp_micros(),
        slot_values(fields),
    )
}

/// One contribution of span `span`: the `index`-th of `of`, of `encoding`.
#[allow(clippy::too_many_arguments)]
fn span_row(
    encoding: &Encoding,
    at: DateTime<Utc>,
    span: u64,
    index: u8,
    of: u8,
    duration_ns: u64,
    completion: &str,
    fields: &[Spec],
) -> String {
    let number = encoding.number();
    format!(
        "('wide-shop', {number}, {number}, 7, {index}, {of}, fromUnixTimestamp64Micro({}, 'UTC'), \
         {duration_ns}, unhex('5bf92f3577b34da6a3ce929d0e0e4736'), unhex('{span:016x}'), \
         unhex('0000000000000000'), 1, 'Unset', '', '{completion}', '{completion}', {})",
        at.timestamp_micros(),
        slot_values(fields),
    )
}

const EVENT_COLUMNS: &str = "ServiceName, EncodingId, BindingId, ResourceId, Timestamp, \
                             BatchSeed, Position";
const SPAN_COLUMNS: &str = "ServiceName, EncodingId, BindingId, ResourceId, Contribution, \
                            Contributions, Timestamp, Duration, TraceId, SpanId, ParentSpanId, \
                            TraceFlags, StatusCode, StatusMessage, Completion, \
                            ContributionCompletion";

/// Stores `events` and `spans`, and the catalog of `encodings`: a binding each, their resource
/// and their encodings' rows. Answers through the query route with `encodings`.
async fn store(
    admin: &ClickHouse,
    database: &str,
    encodings: &[&Encoding],
    events: &[String],
    spans: &[String],
) -> Telemetry {
    let insert = |table: &str, columns: &str, rows: &[String]| {
        format!(
            "INSERT INTO {database}.{table} ({columns}, {SLOT_COLUMNS}) VALUES {}",
            rows.join(", ")
        )
    };
    if !events.is_empty() {
        let sql = insert("observation_events", EVENT_COLUMNS, events);
        admin.execute(&sql, &[]).await.unwrap();
    }
    if !spans.is_empty() {
        let sql = insert("observation_spans", SPAN_COLUMNS, spans);
        admin.execute(&sql, &[]).await.unwrap();
    }
    let bindings: Vec<String> = encodings
        .iter()
        .map(|e| {
            let number = e.number();
            format!(
                "({number}, {number}, 'obs.{}', '', 1, NULL, NULL, NULL, now())",
                e.label
            )
        })
        .collect();
    let rows: Vec<String> = encodings.iter().map(|e| e.catalog_row()).collect();
    for sql in [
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
            rows.join(", ")
        ),
    ] {
        admin.execute(&sql, &[]).await.unwrap();
    }
    let definitions: Vec<(String, String)> = encodings
        .iter()
        .map(|e| (e.id().0, e.definition()))
        .collect();
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), database);
    Telemetry::new(Arc::new(reader)).with_encodings(Arc::new(StoredEncodings::new(1, definitions)))
}

/// The aggregation's value per group of the `signal` records `filter` matches: `""` without a
/// group, and nothing when no record matches.
async fn table(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    signal: &str,
    filter: &str,
    group: Option<&str>,
) -> BTreeMap<String, Value> {
    let mut query = json!({"name": "q", "signal": signal, "aggregation": "count()",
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

async fn count(telemetry: &Telemetry, at: DateTime<Utc>, signal: &str, filter: &str) -> f64 {
    match table(telemetry, at, signal, filter, None).await.get("") {
        Some(value) => value.as_f64().unwrap(),
        None => 0.0,
    }
}

/// The raw records `filter` matches: each one's attributes, and its span name for a span.
async fn raw(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    signal: &str,
    filter: &str,
) -> Vec<(Option<String>, BTreeMap<String, String>)> {
    let select = if signal == "traces" {
        json!(["span.name", "attributes"])
    } else {
        json!(["attributes"])
    };
    let page = answer(
        telemetry,
        at,
        json!({
            "result": "raw",
            "queries": [{"name": "rows", "signal": signal, "limit": 100, "filter": filter,
                         "select": select}],
        }),
    )
    .await;
    page["result"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["fields"]["span.name"].as_str().map(str::to_string),
                serde_json::from_value(row["fields"]["attributes"].clone()).unwrap(),
            )
        })
        .collect()
}

/// A field-states text of `(name, state code)` pairs.
fn states_text(states: &[(&str, u8)]) -> String {
    let map: BTreeMap<&str, &str> = states
        .iter()
        .map(|(name, code)| (*name, state_name(*code)))
        .collect();
    serde_json::to_string(&map).unwrap()
}

fn minute_ago() -> DateTime<Utc> {
    Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5)
}

#[tokio::test]
#[ignore]
async fn field_states_exists_matches_records_with_a_tail_attribute_state_and_not_the_span_name() {
    let database = format!("{DATABASE}_states");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // Events of 9 and 121 fields, their attribute at 8 and 60, both in the tail.
    let e9 = Encoding::new(201, "e9", "event", 9, &[], None);
    let e121 = Encoding::new(202, "e121", "event", 121, &[], None);
    // Spans of one contribution: 9 fields named from the head and an attribute at 8; 9 fields
    // named from 8; 121 fields named from 100 with an attribute at 60.
    let a9 = Encoding::new(203, "a9", "span", 9, &[], Some(0));
    let b9 = Encoding::new(204, "b9", "span", 9, &[], Some(8));
    let c121 = Encoding::new(205, "c121", "span", 121, &[], Some(100));

    // Each record: its tag (field 4) and the one field set unusable, if any.
    let cases = |encoding: &Encoding, attribute: usize| -> Vec<Case> {
        let mut cases = vec![("clean".to_string(), None)];
        for code in [2u8, 1, 8] {
            cases.push((
                format!("attribute {}", state_name(code)),
                Some((encoding.field(attribute).to_string(), code)),
            ));
        }
        if let Some(name) = encoding.name_at.filter(|n| *n >= 8) {
            for code in [2u8, 1, 8] {
                cases.push((
                    format!("name {}", state_name(code)),
                    Some((encoding.field(name).to_string(), code)),
                ));
            }
        }
        cases
    };
    let plans: Vec<(&Encoding, Vec<Case>)> = vec![
        (&e9, cases(&e9, 8)),
        (&e121, cases(&e121, 60)),
        (&a9, cases(&a9, 8)),
        // Its only tail field holds the name.
        (&b9, {
            let mut all = cases(&b9, 8);
            all.retain(|(tag, _)| !tag.starts_with("attribute"));
            all
        }),
        (&c121, cases(&c121, 60)),
    ];
    let record = |encoding: &Encoding, tag: &str, unusable: &Option<(String, u8)>| {
        let tag_field = encoding.field(4).to_string();
        let name = format!("GET /{} {tag}", encoding.label);
        let mut set: Vec<(&str, &str, u8)> = vec![(&tag_field, tag, 0)];
        if encoding.name_at.is_some() {
            set.push((SPAN_NAME, &name, 0));
        }
        let value = encoding.default_text(0);
        if let Some((field, code)) = unusable {
            set.retain(|(n, _, _)| n != field);
            let text = if field == SPAN_NAME { &name } else { &value };
            set.push((field, text, *code));
            return encoding.values(&set);
        }
        encoding.values(&set)
    };
    let (mut events, mut spans) = (Vec::new(), Vec::new());
    for (encoding, cases) in &plans {
        for (position, (tag, unusable)) in cases.iter().enumerate() {
            let fields = record(encoding, tag, unusable);
            if encoding.kind == "event" {
                events.push(event_row(encoding, at, position, &fields));
            } else {
                let span = u64::from(encoding.seed) << 8 | position as u64;
                spans.push(span_row(
                    encoding, at, span, 0, 1, 1_000, "complete", &fields,
                ));
            }
        }
    }
    let telemetry = store(
        &admin,
        &database,
        &[&e9, &e121, &a9, &b9, &c121],
        &events,
        &spans,
    )
    .await;

    for (encoding, cases) in &plans {
        let signal = if encoding.kind == "event" {
            "logs"
        } else {
            "traces"
        };
        let tag_field = format!("attributes.{}", encoding.field(4));
        let mine = format!("{tag_field} EXISTS");
        // A record has field states when one of its attributes, not its name, is unusable.
        let stated: Vec<&Case> = cases
            .iter()
            .filter(|(_, u)| u.as_ref().is_some_and(|(f, _)| f != SPAN_NAME))
            .collect();
        let label = encoding.label;
        for (filter, expected) in [
            ("struct.capture.field_states EXISTS", stated.len()),
            (
                "struct.capture.field_states NOT EXISTS",
                cases.len() - stated.len(),
            ),
        ] {
            let both = format!("{mine} AND {filter}");
            let counted = count(&telemetry, at, signal, &both).await;
            assert_eq!(counted, expected as f64, "{label}: count of {filter}");
            let rows = raw(&telemetry, at, signal, &both).await;
            let mut tags: Vec<String> = rows
                .iter()
                .map(|(_, a)| a[encoding.field(4)].clone())
                .collect();
            tags.sort();
            let mut want: Vec<String> = cases
                .iter()
                .filter(|(_, u)| {
                    let has = u.as_ref().is_some_and(|(f, _)| f != SPAN_NAME);
                    has != filter.contains("NOT")
                })
                .map(|(tag, _)| tag.clone())
                .collect();
            want.sort();
            assert_eq!(tags, want, "{label}: rows of {filter}");
            // The read's states: the unusable attribute's alone, and none on the others.
            for (name, attributes) in &rows {
                let tag = &attributes[encoding.field(4)];
                let (_, unusable) = cases.iter().find(|(t, _)| t == tag).unwrap();
                let expected = match unusable {
                    Some((field, code)) if field != SPAN_NAME => {
                        Some(states_text(&[(field.as_str(), *code)]))
                    }
                    _ => None,
                };
                assert_eq!(
                    attributes.get("struct.capture.field_states"),
                    expected.as_ref(),
                    "{label} {tag}"
                );
                let value = encoding.default_text(0);
                match unusable {
                    Some((field, 1 | 2)) if field != SPAN_NAME => {
                        assert_eq!(attributes.get(field), None, "{label} {tag}")
                    }
                    Some((field, _)) if field != SPAN_NAME => {
                        assert_eq!(attributes.get(field), Some(&value), "{label} {tag}")
                    }
                    _ => {}
                }
                assert_eq!(attributes.get(SPAN_NAME), None, "{label} {tag}");
                // A null or missing name leaves the span unnamed; a truncated one names it.
                if encoding.kind == "span" {
                    let expected = match unusable {
                        Some((field, 1 | 2)) if field == SPAN_NAME => String::new(),
                        _ => format!("GET /{label} {tag}"),
                    };
                    assert_eq!(name.as_deref(), Some(expected.as_str()), "{label} {tag}");
                }
            }
        }
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The two attributes the creator and its updates share, at different places in each tail array:
/// the creator's string at 40 (its 9th tail string) and int at 41 (its 9th tail int), an update's
/// at 12 and 13 (its 2nd of each).
const STATUS: &str = "order.status";
const COUNT: &str = "order.count";

#[tokio::test]
#[ignore]
async fn a_span_update_keeps_the_earlier_value_unless_it_captured_or_truncated_its_own() {
    let database = format!("{DATABASE}_updates");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let creator = Encoding::new(
        211,
        "c64",
        "span",
        64,
        &[(40, STATUS), (41, COUNT)],
        Some(20),
    );
    let update = Encoding::new(212, "u25", "span", 25, &[(12, STATUS), (13, COUNT)], None);
    assert_eq!(creator.fields[40].1, "string");
    assert_eq!(creator.fields[41].1, "int");
    let pairs = |e: &Encoding| -> Vec<(String, String)> {
        e.fields
            .iter()
            .map(|(n, k)| (n.clone(), k.to_string()))
            .collect()
    };
    let slots = |e: &Encoding| -> BTreeMap<String, String> {
        struct_ql::compile::observation::assign_slots(&pairs(e))
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.slot))
            .collect()
    };
    assert_eq!(
        (&slots(&creator)[STATUS][..], &slots(&creator)[COUNT][..]),
        ("TailStrs.9", "TailInts.9")
    );
    assert_eq!(
        (&slots(&update)[STATUS][..], &slots(&update)[COUNT][..]),
        ("TailStrs.2", "TailInts.2")
    );

    // Each span: the creator captures "open" and 1, then its updates in contribution order, each
    // a status and a count with their state codes. Then the status and count it reads as, and the
    // field states it has.
    type Update = ((&'static str, u8), (&'static str, u8));
    type States = Option<&'static [(&'static str, u8)]>;
    type Expected = (
        &'static str,
        Vec<Update>,
        Option<&'static str>,
        Option<&'static str>,
        States,
    );
    let spans: [Expected; 7] = [
        (
            "missing",
            vec![(("", 1), ("", 1))],
            Some("open"),
            Some("1"),
            Some(&[]),
        ),
        (
            "null",
            vec![(("", 2), ("", 2))],
            Some("open"),
            Some("1"),
            Some(&[]),
        ),
        (
            "truncated",
            vec![(("clos", 8), ("2", 0))],
            Some("clos"),
            Some("2"),
            Some(&[(STATUS, 8)]),
        ),
        (
            "captured",
            vec![(("closed", 0), ("3", 0))],
            Some("closed"),
            Some("3"),
            None,
        ),
        (
            "captured then null and missing",
            vec![
                (("closed", 0), ("3", 0)),
                (("", 2), ("", 2)),
                (("", 1), ("", 1)),
            ],
            Some("closed"),
            Some("3"),
            Some(&[]),
        ),
        (
            "truncated then captured",
            vec![(("shi", 8), ("", 2)), (("shipped", 0), ("4", 0))],
            Some("shipped"),
            Some("4"),
            Some(&[]),
        ),
        (
            "captured then truncated",
            vec![(("closed", 0), ("3", 0)), (("ret", 8), ("", 1))],
            Some("ret"),
            Some("3"),
            Some(&[(STATUS, 8)]),
        ),
    ];
    let mut rows = Vec::new();
    for (number, (tag, updates, ..)) in spans.iter().enumerate() {
        let span = 0x0c00 | number as u64;
        let of = 1 + updates.len() as u8;
        let tag_field = creator.field(4).to_string();
        let name = format!("GET /orders {tag}");
        let fields = creator.values(&[
            (&tag_field, tag, 0),
            (SPAN_NAME, &name, 0),
            (STATUS, "open", 0),
            (COUNT, "1", 0),
        ]);
        rows.push(span_row(
            &creator, at, span, 0, of, 1_000, "complete", &fields,
        ));
        for (index, ((status, s), (count, c))) in updates.iter().enumerate() {
            let fields = update.values(&[(STATUS, status, *s), (COUNT, count, *c)]);
            let index = index as u8 + 1;
            rows.push(span_row(
                &update, at, span, index, of, 1_000, "complete", &fields,
            ));
        }
    }
    let telemetry = store(&admin, &database, &[&creator, &update], &[], &rows).await;
    let mine = format!("attributes.{} EXISTS", creator.field(4));

    // Raw reads: each span's merged values and states.
    let read = raw(&telemetry, at, "traces", &mine).await;
    assert_eq!(read.len(), spans.len());
    for (name, attributes) in &read {
        let tag = &attributes[creator.field(4)];
        let (_, _, status, count, states) = spans.iter().find(|s| s.0 == tag).unwrap();
        assert_eq!(name.as_deref(), Some(format!("GET /orders {tag}").as_str()));
        assert_eq!(attributes.get(STATUS).map(String::as_str), *status, "{tag}");
        assert_eq!(attributes.get(COUNT).map(String::as_str), *count, "{tag}");
        let expected = states.map(states_text);
        assert_eq!(
            attributes.get("struct.capture.field_states"),
            expected.as_ref(),
            "{tag}"
        );
    }

    // Groups and filters read the merged values: an unusable update's stored "" or 0 never counts.
    let groups = table(
        &telemetry,
        at,
        "traces",
        &mine,
        Some(&format!("attributes.{STATUS}")),
    )
    .await;
    let expected: BTreeMap<String, Value> = [
        ("clos", 1.0),
        ("closed", 2.0),
        ("open", 2.0),
        ("ret", 1.0),
        ("shipped", 1.0),
    ]
    .into_iter()
    .map(|(v, n)| (format!("attributes.{STATUS}={v}"), json!(n)))
    .collect();
    assert_eq!(groups, expected);
    let by_count = table(
        &telemetry,
        at,
        "traces",
        &mine,
        Some(&format!("attributes.{COUNT}")),
    )
    .await;
    let expected: BTreeMap<String, Value> = [("1", 2.0), ("2", 1.0), ("3", 3.0), ("4", 1.0)]
        .into_iter()
        .map(|(v, n)| (format!("attributes.{COUNT}={v}"), json!(n)))
        .collect();
    assert_eq!(by_count, expected);
    for (filter, expected) in [
        (format!("{STATUS} = 'open'"), 2.0),
        (format!("{STATUS} = ''"), 0.0),
        (format!("{STATUS} = 'closed'"), 2.0),
        (format!("{STATUS} IN ('clos', 'ret')"), 2.0),
        (format!("{COUNT} = 1"), 2.0),
        (format!("{COUNT} = 0"), 0.0),
        (format!("{COUNT} > 2"), 4.0),
        (format!("{STATUS} NOT EXISTS"), 0.0),
        (format!("{COUNT} EXISTS"), 7.0),
        // Field states exist on every span whose updates had a state, as the read returns them:
        // "{}" when an earlier capture or a later one cleared it.
        ("struct.capture.field_states EXISTS".to_string(), 6.0),
        ("struct.capture.field_states NOT EXISTS".to_string(), 1.0),
    ] {
        let got = count(&telemetry, at, "traces", &format!("{mine} AND {filter}")).await;
        assert_eq!(got, expected, "{filter}");
    }

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// What the span rollups' source and refresh hold for `wide-shop`: each span's name, route,
/// status code and duration, and each minute group's calls and duration sum.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Rolled {
    name: String,
    route: String,
    status: String,
    calls: u64,
    duration: u64,
}

#[tokio::test]
#[ignore]
async fn span_rollups_read_names_routes_and_status_codes_from_the_tail() {
    let database = format!("{DATABASE}_rollups");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let route = "http.route";
    let status = "http.response.status_code";
    // 121 fields: the name at 100, the route at 60 and the status code at 61, all in the tail.
    let w121 = Encoding::new(
        221,
        "w121",
        "span",
        121,
        &[(60, route), (61, status)],
        Some(100),
    );
    // 9 fields: the name in the tail, the route and status in the head; and the name in the head
    // with the route in the tail.
    let n9 = Encoding::new(222, "n9", "span", 9, &[(4, route), (1, status)], Some(8));
    let r9 = Encoding::new(223, "r9", "span", 9, &[(8, route), (5, status)], Some(0));
    // Updates: 25 fields with the route at 12 and status at 13; 9 fields with the route at 8.
    let u25 = Encoding::new(224, "u25", "span", 25, &[(12, route), (13, status)], None);
    let u9 = Encoding::new(225, "u9", "span", 9, &[(8, route)], None);
    let ms = 1_000_000u64;
    let mut rows = Vec::new();
    let mut span = 0x0d00u64;
    let mut single = |e: &Encoding, set: &[(&str, &str, u8)], duration: u64, completion: &str| {
        span += 1;
        rows.push(span_row(
            e,
            at,
            span,
            0,
            1,
            duration * ms,
            completion,
            &e.values(set),
        ));
    };
    // Spans of one contribution.
    single(
        &w121,
        &[
            (SPAN_NAME, "GET /orders", 0),
            (route, "/orders", 0),
            (status, "200", 0),
        ],
        1,
        "complete",
    );
    single(
        &w121,
        &[
            (SPAN_NAME, "GET /orders", 8),
            (route, "/orders", 0),
            (status, "200", 0),
        ],
        2,
        "complete",
    );
    single(
        &w121,
        &[(SPAN_NAME, "", 0), (route, "/empty", 0), (status, "200", 0)],
        4,
        "complete",
    );
    single(
        &w121,
        &[(SPAN_NAME, "", 2), (route, "", 2), (status, "", 1)],
        8,
        "complete",
    );
    single(
        &w121,
        &[
            (SPAN_NAME, "GET /orders", 0),
            (route, "/orders", 0),
            (status, "200", 0),
        ],
        16,
        "expired",
    );
    single(
        &n9,
        &[
            (SPAN_NAME, "GET /nine", 0),
            (route, "/nine", 0),
            (status, "201", 0),
        ],
        32,
        "complete",
    );
    single(
        &r9,
        &[
            (SPAN_NAME, "GET /route9", 0),
            (route, "/route9", 0),
            (status, "202", 0),
        ],
        64,
        "complete",
    );
    single(
        &n9,
        &[
            (SPAN_NAME, "GET /nine", 1),
            (route, "/nine", 0),
            (status, "201", 0),
        ],
        8192,
        "complete",
    );
    // Spans of a creator and an update.
    let mut grouped = |creator: (&Encoding, &[(&str, &str, u8)]),
                       update: Option<(&Encoding, Set)>,
                       duration: u64,
                       completion: &str| {
        span += 1;
        let (e, set) = creator;
        rows.push(span_row(
            e,
            at,
            span,
            0,
            2,
            duration * ms,
            completion,
            &e.values(set),
        ));
        if let Some((e, set)) = update {
            rows.push(span_row(
                e,
                at,
                span,
                1,
                2,
                duration * ms,
                completion,
                &e.values(set),
            ));
        }
    };
    let grouped_creator: &[(&str, &str, u8)] = &[
        (SPAN_NAME, "GET /grouped", 0),
        (route, "/g", 0),
        (status, "200", 0),
    ];
    let nine_creator: &[(&str, &str, u8)] = &[
        (SPAN_NAME, "GET /nine", 0),
        (route, "/nine", 0),
        (status, "201", 0),
    ];
    grouped(
        (&w121, grouped_creator),
        Some((&u25, &[(route, "", 2), (status, "", 1)])),
        128,
        "complete",
    );
    grouped(
        (&w121, grouped_creator),
        Some((&u25, &[(route, "/g2", 0), (status, "503", 0)])),
        256,
        "complete",
    );
    grouped(
        (&n9, nine_creator),
        Some((&u9, &[(route, "/nine-cut", 8)])),
        512,
        "complete",
    );
    grouped(
        (&n9, nine_creator),
        Some((&u9, &[(route, "", 1)])),
        1024,
        "complete",
    );
    grouped((&w121, grouped_creator), None, 2048, "complete");
    grouped(
        (&w121, grouped_creator),
        Some((&u25, &[(route, "/g3", 0)])),
        4096,
        "expired",
    );
    store(&admin, &database, &[&w121, &n9, &r9, &u25, &u9], &[], &rows).await;

    let mut expected = vec![
        ("", "", "", 1, 8),
        ("", "/empty", "200", 1, 4),
        ("", "/nine", "201", 1, 8192),
        ("GET /grouped", "/g", "200", 1, 128),
        ("GET /grouped", "/g2", "503", 1, 256),
        ("GET /nine", "/nine", "201", 1, 32),
        ("GET /nine", "/nine", "201", 1, 1024),
        ("GET /nine", "/nine-cut", "201", 1, 512),
        ("GET /orders", "/orders", "200", 1, 1),
        ("GET /orders", "/orders", "200", 1, 2),
        ("GET /route9", "/route9", "202", 1, 64),
    ];
    let rolled = |rows: &[(&str, &str, &str, u64, u64)]| -> Vec<Rolled> {
        rows.iter()
            .map(|(name, route, status, calls, duration)| Rolled {
                name: name.to_string(),
                route: route.to_string(),
                status: status.to_string(),
                calls: *calls,
                duration: duration * ms,
            })
            .collect()
    };
    let source: Vec<Rolled> = admin
        .rows(
            &format!(
                "SELECT SpanName AS name, SpanAttributes['{route}'] AS route, \
                 SpanAttributes['{status}'] AS status, toUInt64(1) AS calls, \
                 toUInt64(Duration) AS duration FROM {database}.span_metrics_1m_source \
                 WHERE ServiceName = 'wide-shop' ORDER BY name, route, status, duration"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(source, rolled(&expected));

    // A completed refresh of the minute rollup: each group's calls and duration sum.
    for statement in ["START", "REFRESH", "WAIT", "STOP"] {
        admin
            .execute(
                &format!("SYSTEM {statement} VIEW {database}.span_metrics_1m_refresh"),
                &[],
            )
            .await
            .unwrap();
    }
    let refreshed: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT last_success_time IS NOT NULL AS done, exception FROM system.view_refreshes \
                 WHERE database = '{database}' AND view = 'span_metrics_1m_refresh'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(refreshed, vec![json!({"done": 1, "exception": ""})]);
    let minutes: Vec<Rolled> = admin
        .rows(
            &format!(
                "SELECT SpanName AS name, HttpRoute AS route, HttpStatusCode AS status, \
                 countMerge(Calls) AS calls, sumMerge(DurationSumNs) AS duration \
                 FROM {database}.span_metrics_1m WHERE ServiceName = 'wide-shop' \
                 AND Minute = toStartOfMinute(fromUnixTimestamp64Micro({}, 'UTC')) \
                 GROUP BY name, route, status ORDER BY name, route, status",
                at.timestamp_micros()
            ),
            &[],
        )
        .await
        .unwrap();
    expected = vec![
        ("", "", "", 1, 8),
        ("", "/empty", "200", 1, 4),
        ("", "/nine", "201", 1, 8192),
        ("GET /grouped", "/g", "200", 1, 128),
        ("GET /grouped", "/g2", "503", 1, 256),
        ("GET /nine", "/nine", "201", 2, 32 + 1024),
        ("GET /nine", "/nine-cut", "201", 1, 512),
        ("GET /orders", "/orders", "200", 2, 1 + 2),
        ("GET /route9", "/route9", "202", 1, 64),
    ];
    assert_eq!(minutes, rolled(&expected));

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}
