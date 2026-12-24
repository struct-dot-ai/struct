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
//! - Span rollups over creators and updates named at their 9th or 121st field: the last usable,
//!   non-empty name wins, or the creator's literal name when none is usable; an unusable update
//!   keeps earlier dimensions, and a captured update replaces a static route and status code. The
//!   query route names and reads each span as the source does.
//! - Span rollup dimensions held in tail floats and bools, of 9 and 121 fields: 0, false, NaN and
//!   both infinities read as the reader writes them, null and missing as empty, and an unusable
//!   update keeps the earlier value.
//! - Field states over the codec's 16 KiB limit are left out of raw reads and each-new-row rows,
//!   and `EXISTS` agrees; at the limit they are written. On a span of several contributions,
//!   `EXISTS` follows the merged map: entries the creator captured drop out, a truncated one is
//!   renamed, and an earlier map within the limit stands. 100 spans of 256 contributions, each
//!   sending the same 121 long fields null, read within the query route's time and memory limits,
//!   and a count its caller stops waiting for leaves ClickHouse. A raw read of them over an
//!   hour takes a few windows: each window's planning time is not counted per row. Spans of 256
//!   contributions of 17 encodings with disjoint names and mixed states read the codec's merged
//!   map and the last value set of every name, in statements far under ClickHouse's 256 KiB.
//! - Spans of a creator and updates of 266 attributes in all, with floats and bools at different
//!   head and tail slots in each: single and merged spans read 0, false, finite values, NaN and
//!   both infinities exactly, leave null and missing values out, and take each value from the last
//!   contribution that captured it.
//! - The span rollups' source and the query route read the same name and the same eight rollup
//!   dimensions of single and merged spans whose dimensions sit in every type of slot, in the head,
//!   the tail and the last field, in every state, and as statics.
//! - Two nine-field span encodings whose IDs share their first eight bytes, the first named by its
//!   ninth field and the second by a literal: a span of one or two contributions with its ninth
//!   field null returns the second's field states and refs, as span metadata takes the last
//!   encoding with a number, and `EXISTS` and `NOT EXISTS` count it 1 and 0, in reads with an
//!   expression a name and from lists.
//! - A nine-field span encoding, named by its first field, and a two-field event encoding whose IDs
//!   share their first eight bytes: events take the span's refs and field states (the first
//!   encoding with the number), including a ninth state read from the tail, and spans take the
//!   event's (the last). Raw reads, each-new-row checks from a cursor and `EXISTS` and `NOT EXISTS`
//!   agree, each record once, in reads with an expression a name and from lists.
//! - A catalog of 65,537 span encodings, one of long names whose field states could pass 16 KiB:
//!   spans of a fieldless creator and an update at the 65,535th, 65,536th or 65,537th place,
//!   sending `short` missing, read `{"short":"missing"}`, and `EXISTS` and `NOT EXISTS` count each
//!   1 and 0, every read within its memory and time limits.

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
    answer, answer_from, catalog_row, check_new_rows, connection, encoding_id, long_encoding_id,
    micros, row_attributes, slot_values, state_name, Spec, KINDS, SLOT_COLUMNS,
};

const DATABASE: &str = "struct_api_wide_typed_spans";
const SPAN_NAME: &str = "struct.span.name";

/// A record's tag and the one field set unusable in it, with its state code.
type Case = (String, Option<(String, u8)>);
/// Fields given a text and a state code by name.
type Set<'a> = &'a [(&'a str, &'a str, u8)];
/// One contribution of a span: its encoding and the fields it sets.
type Part<'a> = (&'a Encoding, Vec<(&'a str, &'a str, u8)>);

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
    /// The definition's static attributes, as strings.
    statics: Vec<(&'static str, &'static str)>,
    /// The span's name when the definition gives it as a literal.
    literal: Option<&'static str>,
    /// Whether its ID makes a 20-digit `EncodingId`.
    long_id: bool,
    /// The ID's last byte, when it differs from the usual one: the ID then shares its first eight
    /// bytes, and so its `EncodingId`, with that of the encoding of the same seed.
    last_byte: Option<u8>,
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
            statics: Vec::new(),
            literal: None,
            long_id: false,
            last_byte: None,
        }
    }

    fn id(&self) -> (String, u64) {
        let (mut id, number) = if self.long_id {
            long_encoding_id(self.seed as usize)
        } else {
            encoding_id(self.seed as usize)
        };
        if let Some(byte) = self.last_byte {
            id.truncate(id.len() - 2);
            id.push_str(&format!("{byte:02x}"));
        }
        (id, number)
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
            "static": self
                .statics
                .iter()
                .map(|(name, value)| json!({"name": name, "type": "string", "value": value}))
                .collect::<Vec<_>>(),
            "version": 1,
        });
        if self.kind == "event" {
            definition["event_name"] = json!(format!("{label}.event"));
            definition["severity"] = json!("info");
        } else if self.name_at.is_some() {
            definition["span_name"] = json!({"field": SPAN_NAME});
            definition["span_kind"] = json!("internal");
        } else if let Some(literal) = self.literal {
            definition["span_name"] = json!({"literal": literal});
            definition["span_kind"] = json!("internal");
        }
        definition.to_string()
    }

    fn catalog_row(&self) -> String {
        let row = catalog_row(
            self.number(),
            &self.fields,
            self.name_at.map_or(-1, |n| n as i16),
        );
        let statics: Vec<String> = self
            .statics
            .iter()
            .map(|(name, value)| format!("'{name}', '{value}'"))
            .collect();
        let literal = format!("'Internal', '{}', ", self.literal.unwrap_or_default());
        row.replacen("'Internal', '', ", &literal, 1).replace(
            ", map(), now())",
            &format!(", map({}), now())", statics.join(", ")),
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
    of: u16,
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
    raw_from(telemetry, at, at - TimeDelta::hours(1), signal, filter).await
}

/// [`raw`] over the range from `start`.
async fn raw_from(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    start: DateTime<Utc>,
    signal: &str,
    filter: &str,
) -> Vec<(Option<String>, BTreeMap<String, String>)> {
    let select = if signal == "traces" {
        json!(["span.name", "attributes"])
    } else {
        json!(["attributes"])
    };
    let page = answer_from(
        telemetry,
        at,
        start,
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
            &creator,
            at,
            span,
            0,
            of.into(),
            1_000,
            "complete",
            &fields,
        ));
        for (index, ((status, s), (count, c))) in updates.iter().enumerate() {
            let fields = update.values(&[(STATUS, status, *s), (COUNT, count, *c)]);
            let index = index as u8 + 1;
            rows.push(span_row(
                &update,
                at,
                span,
                index,
                of.into(),
                1_000,
                "complete",
                &fields,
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

/// The codec's limit on a record's `struct.capture.field_states` text, in UTF-8 bytes.
const FIELD_STATES_LIMIT: usize = 16 * 1024;

/// 16 string fields whose unique names make the text of all 16 sent null `extra` bytes past the
/// limit: `{` and `}` around 16 `"name":"null"` entries joined by commas. A 17th field, when
/// `named`, holds the span's name and has no state of its own in the map.
fn long_names(label: &'static str, kind: &'static str, extra: usize, named: bool) -> Encoding {
    // 1 + the sum over fields of (name + 2 quotes + colon + comma + "null" with quotes).
    let names_total = FIELD_STATES_LIMIT + extra - 1 - 16 * 10;
    let names: Vec<String> = (0..16)
        .map(|index| {
            let len = names_total / 16 + usize::from(index < names_total % 16);
            format!("{label}{index:02}.{}", "a".repeat(len - label.len() - 3))
        })
        .collect();
    let named_fields: Vec<(usize, &str)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.as_str()))
        .collect();
    let mut encoding = Encoding::new(0, label, kind, 16, &named_fields, None);
    for field in &mut encoding.fields {
        field.1 = "string";
    }
    if named {
        encoding.fields.push((SPAN_NAME.to_string(), "string"));
        encoding.name_at = Some(16);
    }
    encoding
}

#[tokio::test]
#[ignore]
async fn field_states_past_16_kib_are_left_out_of_reads_new_rows_and_exists() {
    let database = format!("{DATABASE}_limit");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let mut at_limit = long_names("at", "event", 0, false);
    let mut over = long_names("ov", "event", 1, false);
    let mut partly = long_names("pa", "event", 1, false);
    let mut span_at = long_names("sa", "span", 0, true);
    let mut span_over = long_names("so", "span", 1, true);
    for (seed, encoding) in [
        &mut at_limit,
        &mut over,
        &mut partly,
        &mut span_at,
        &mut span_over,
    ]
    .into_iter()
    .enumerate()
    {
        encoding.seed = 231 + seed as u8;
    }
    let all_null = |e: &Encoding| -> Vec<(String, u8)> {
        (0..16).map(|i| (e.field(i).to_string(), 2)).collect()
    };
    let states_of = |states: &[(String, u8)]| {
        let pairs: Vec<(&str, u8)> = states.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        states_text(&pairs)
    };
    let full_text = states_of(&all_null(&at_limit));
    assert_eq!(full_text.len(), FIELD_STATES_LIMIT);
    assert_eq!(states_of(&all_null(&over)).len(), FIELD_STATES_LIMIT + 1);
    let values = |e: &Encoding, states: &[(String, u8)], name: Option<&str>| -> Vec<Spec> {
        let mut set: Vec<(&str, &str, u8)> =
            states.iter().map(|(n, c)| (n.as_str(), "", *c)).collect();
        if let Some(name) = name {
            set.push((SPAN_NAME, name, 0));
        }
        e.values(&set)
    };
    // The encoding over the limit with one field null: its map is small, so it is written.
    let one_null = vec![(partly.field(0).to_string(), 2u8)];
    let events = vec![
        event_row(
            &at_limit,
            at,
            0,
            &values(&at_limit, &all_null(&at_limit), None),
        ),
        event_row(&over, at, 0, &values(&over, &all_null(&over), None)),
        event_row(&partly, at, 0, &values(&partly, &one_null, None)),
    ];
    let spans = vec![
        span_row(
            &span_at,
            at,
            0x0e01,
            0,
            1,
            1_000,
            "complete",
            &values(&span_at, &all_null(&span_at), Some("at limit")),
        ),
        span_row(
            &span_over,
            at,
            0x0e02,
            0,
            1,
            1_000,
            "complete",
            &values(&span_over, &all_null(&span_over), Some("over limit")),
        ),
    ];
    let telemetry = store(
        &admin,
        &database,
        &[&at_limit, &over, &partly, &span_at, &span_over],
        &events,
        &spans,
    )
    .await;

    // Raw reads and EXISTS counts: the map at the limit is written, the one past it is not.
    let cases = [
        (
            "logs",
            format!("log.event_name = '{}'", "at.event"),
            Some(full_text.clone()),
        ),
        ("logs", "log.event_name = 'ov.event'".to_string(), None),
        (
            "logs",
            "log.event_name = 'pa.event'".to_string(),
            Some(states_of(&one_null)),
        ),
        (
            "traces",
            "span.name = 'at limit'".to_string(),
            Some(states_of(&all_null(&span_at))),
        ),
        ("traces", "span.name = 'over limit'".to_string(), None),
    ];
    for (signal, filter, expected) in &cases {
        let rows = raw(&telemetry, at, signal, filter).await;
        assert_eq!(rows.len(), 1, "{filter}");
        let attributes = &rows[0].1;
        assert_eq!(
            attributes.get("struct.capture.field_states"),
            expected.as_ref(),
            "{filter}"
        );
        assert!(attributes.contains_key("struct.capture.refs"), "{filter}");
        let present = f64::from(u8::from(expected.is_some()));
        for (test, want) in [("EXISTS", present), ("NOT EXISTS", 1.0 - present)] {
            let both = format!("{filter} AND struct.capture.field_states {test}");
            assert_eq!(count(&telemetry, at, signal, &both).await, want, "{both}");
        }
    }

    // Each-new-row checks emit the events with the same field states.
    let now = Utc::now();
    let from = struct_ql::interfaces::RowCursor {
        ingested_at: micros(now - TimeDelta::minutes(10)),
        row_hash: None,
    };
    let result = check_new_rows(&telemetry, now + TimeDelta::minutes(1), Some(from)).await;
    assert_eq!(result.error, None);
    let emitted = result.new_rows.unwrap().rows;
    let mut seen: BTreeMap<String, Option<String>> = BTreeMap::new();
    for row in &emitted {
        let attributes = row_attributes(row);
        let refs = &attributes["struct.capture.refs"];
        let label = refs
            .split("\"definition_id\":\"def_")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap()
            .to_string();
        seen.insert(
            label,
            attributes.get("struct.capture.field_states").cloned(),
        );
    }
    let expected: BTreeMap<String, Option<String>> = [
        ("at".to_string(), Some(full_text)),
        ("ov".to_string(), None),
        ("pa".to_string(), Some(states_of(&one_null))),
    ]
    .into();
    assert_eq!(seen, expected);
    assert_eq!(emitted.len(), 3);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// Each `wide-shop` span in the span rollups' source: name, route, status code and duration.
async fn source_spans(admin: &ClickHouse, database: &str) -> Vec<Rolled> {
    admin
        .rows(
            &format!(
                "SELECT SpanName AS name, SpanAttributes['http.route'] AS route, \
                 SpanAttributes['http.response.status_code'] AS status, toUInt64(1) AS calls, \
                 toUInt64(Duration) AS duration FROM {database}.span_metrics_1m_source \
                 WHERE ServiceName = 'wide-shop' ORDER BY name, route, status, duration"
            ),
            &[],
        )
        .await
        .unwrap()
}

/// Run the minute rollup's refresh to completion, then read `wide-shop`'s groups of the minute at
/// `at` from `span_metrics_1m`.
async fn refreshed_minute(admin: &ClickHouse, database: &str, at: DateTime<Utc>) -> Vec<Rolled> {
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
    admin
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
        .unwrap()
}

/// Every `wide-shop` span the query route returns, by duration in milliseconds: its name and the
/// text of each of `attributes`, empty when absent.
async fn read_spans(
    telemetry: &Telemetry,
    at: DateTime<Utc>,
    attributes: &[&str],
) -> BTreeMap<u64, (String, Vec<String>)> {
    let page = answer(
        telemetry,
        at,
        json!({
            "result": "raw",
            "queries": [{"name": "rows", "signal": "traces", "limit": 100,
                         "filter": "service.name = 'wide-shop'",
                         "select": ["span.name", "duration", "attributes"]}],
        }),
    )
    .await;
    let mut out = BTreeMap::new();
    for row in page["result"]["rows"].as_array().unwrap() {
        let fields = &row["fields"];
        let ms = fields["duration"].as_f64().unwrap() as u64;
        let name = fields["span.name"].as_str().unwrap_or_default().to_string();
        let values = attributes
            .iter()
            .map(|a| {
                fields["attributes"][*a]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        out.insert(ms, (name, values));
    }
    out
}

fn rolled_ms(rows: &[(&str, &str, &str, u64, u64)]) -> Vec<Rolled> {
    rows.iter()
        .map(|(name, route, status, calls, duration)| Rolled {
            name: name.to_string(),
            route: route.to_string(),
            status: status.to_string(),
            calls: *calls,
            duration: duration * 1_000_000,
        })
        .collect()
}

#[tokio::test]
#[ignore]
async fn span_rollups_take_the_last_usable_tail_name_and_replace_statics_with_captured_values() {
    let database = format!("{DATABASE}_rollup_updates");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let route = "http.route";
    let status = "http.response.status_code";
    // Names at the 9th and the 121st field, both in the tail, on creators and on updates.
    let c9 = Encoding::new(241, "c9", "span", 9, &[(4, route), (1, status)], Some(8));
    let c121 = Encoding::new(
        242,
        "c121",
        "span",
        121,
        &[(60, route), (61, status)],
        Some(120),
    );
    let u121 = Encoding::new(
        243,
        "u121",
        "span",
        121,
        &[(60, route), (61, status)],
        Some(120),
    );
    let u9 = Encoding::new(244, "u9", "span", 9, &[], Some(8));
    // A creator whose route and status code are static, and an update that captures both.
    let mut s9 = Encoding::new(245, "s9", "span", 9, &[], Some(8));
    s9.statics = vec![(route, "/static"), (status, "200")];
    let ur = Encoding::new(246, "ur", "span", 25, &[(12, route), (13, status)], None);
    // A creator named by a literal: the name when no contribution captures a usable one.
    let mut lit9 = Encoding::new(247, "lit9", "span", 9, &[(4, route), (1, status)], None);
    lit9.literal = Some("literal op");
    let gone: &[(&str, &str, u8)] = &[(route, "", 1), (status, "", 1)];
    let mut rows = Vec::new();
    let mut span = 0x0f00u64;
    let mut add = |parts: &[Part], of: u8, ms: u64, completion: &str| {
        span += 1;
        for (index, (e, set)) in parts.iter().enumerate() {
            let fields = e.values(set);
            rows.push(span_row(
                e,
                at,
                span,
                index as u8,
                of.into(),
                ms * 1_000_000,
                completion,
                &fields,
            ));
        }
    };
    let c9_set = |name: &'static str, state: u8| {
        vec![
            (SPAN_NAME, name, state),
            (route, "/n9", 0),
            (status, "201", 0),
        ]
    };
    let c121_set = |name: &'static str, state: u8| {
        vec![
            (SPAN_NAME, name, state),
            (route, "/n121", 0),
            (status, "202", 0),
        ]
    };
    let update = |name: &'static str, state: u8| {
        let mut set = vec![(SPAN_NAME, name, state)];
        set.extend_from_slice(gone);
        set
    };
    let named = |name: &'static str, state: u8| vec![(SPAN_NAME, name, state)];
    add(
        &[(&c9, c9_set("GET /a", 0)), (&u121, update("", 2))],
        2,
        1,
        "complete",
    );
    add(
        &[(&c9, c9_set("GET /a", 8)), (&u121, update("", 1))],
        2,
        2,
        "complete",
    );
    add(
        &[(&c121, c121_set("GET /b", 0)), (&u9, named("", 0))],
        2,
        4,
        "complete",
    );
    add(
        &[(&c121, c121_set("GET /b", 0)), (&u9, named("GET /c", 0))],
        2,
        8,
        "complete",
    );
    add(
        &[(&c9, c9_set("GET /a", 0)), (&u121, update("GET /d", 8))],
        2,
        16,
        "complete",
    );
    add(
        &[
            (&c9, c9_set("GET /a", 0)),
            (&u121, update("GET /d", 0)),
            (&u9, named("", 2)),
        ],
        3,
        32,
        "complete",
    );
    add(
        &[(&c121, c121_set("", 2)), (&u9, named("GET /e", 0))],
        2,
        64,
        "complete",
    );
    add(
        &[(&c121, c121_set("", 2)), (&u9, named("", 1))],
        2,
        128,
        "complete",
    );
    let s9_set = || named("GET /s", 0);
    add(
        &[
            (&s9, s9_set()),
            (&ur, vec![(route, "/dyn", 0), (status, "201", 0)]),
        ],
        2,
        256,
        "complete",
    );
    add(
        &[
            (&s9, s9_set()),
            (&ur, vec![(route, "", 2), (status, "", 1)]),
        ],
        2,
        512,
        "complete",
    );
    add(
        &[
            (&s9, s9_set()),
            (&ur, vec![(route, "/cut", 8), (status, "", 2)]),
        ],
        2,
        1024,
        "complete",
    );
    add(&[(&s9, s9_set())], 1, 2048, "complete");
    add(
        &[(&s9, s9_set()), (&ur, vec![(route, "/late", 0)])],
        2,
        4096,
        "expired",
    );
    add(&[(&s9, s9_set())], 2, 8192, "complete");
    let lit_set = || vec![(route, "/lit", 0), (status, "203", 0)];
    add(
        &[(&lit9, lit_set()), (&u121, update("", 2))],
        2,
        16384,
        "complete",
    );
    add(
        &[(&lit9, lit_set()), (&u121, update("GET /f", 0))],
        2,
        32768,
        "complete",
    );
    add(&[(&lit9, lit_set())], 1, 65536, "complete");
    add(
        &[(&lit9, lit_set()), (&u121, update("", 0))],
        2,
        131072,
        "complete",
    );
    add(
        &[(&lit9, lit_set()), (&u121, update("GET /g", 8))],
        2,
        262144,
        "complete",
    );
    add(
        &[(&lit9, lit_set()), (&u121, update("GET /h", 0))],
        2,
        524288,
        "expired",
    );
    let telemetry = store(
        &admin,
        &database,
        &[&c9, &c121, &u121, &u9, &s9, &ur, &lit9],
        &[],
        &rows,
    )
    .await;

    let source = rolled_ms(&[
        ("", "/n121", "202", 1, 128),
        ("GET /a", "/n9", "201", 1, 1),
        ("GET /a", "/n9", "201", 1, 2),
        ("GET /b", "/n121", "202", 1, 4),
        ("GET /c", "/n121", "202", 1, 8),
        ("GET /d", "/n9", "201", 1, 16),
        ("GET /d", "/n9", "201", 1, 32),
        ("GET /e", "/n121", "202", 1, 64),
        ("GET /f", "/lit", "203", 1, 32768),
        ("GET /g", "/lit", "203", 1, 262144),
        ("GET /s", "/cut", "200", 1, 1024),
        ("GET /s", "/dyn", "201", 1, 256),
        ("GET /s", "/static", "200", 1, 512),
        ("GET /s", "/static", "200", 1, 2048),
        ("literal op", "/lit", "203", 1, 16384),
        ("literal op", "/lit", "203", 1, 65536),
        ("literal op", "/lit", "203", 1, 131072),
    ]);
    assert_eq!(source_spans(&admin, &database).await, source);
    // The query route names each span and reads its route and status code as the source does.
    let read = read_spans(&telemetry, at, &[route, status]).await;
    for span in &source {
        let ms = span.duration / 1_000_000;
        let (name, values) = &read[&ms];
        assert_eq!(name, &span.name, "{ms} ms");
        assert_eq!(
            values,
            &[span.route.clone(), span.status.clone()],
            "{ms} ms"
        );
    }
    let minute = rolled_ms(&[
        ("", "/n121", "202", 1, 128),
        ("GET /a", "/n9", "201", 2, 1 + 2),
        ("GET /b", "/n121", "202", 1, 4),
        ("GET /c", "/n121", "202", 1, 8),
        ("GET /d", "/n9", "201", 2, 16 + 32),
        ("GET /e", "/n121", "202", 1, 64),
        ("GET /f", "/lit", "203", 1, 32768),
        ("GET /g", "/lit", "203", 1, 262144),
        ("GET /s", "/cut", "200", 1, 1024),
        ("GET /s", "/dyn", "201", 1, 256),
        ("GET /s", "/static", "200", 2, 512 + 2048),
        ("literal op", "/lit", "203", 3, 16384 + 65536 + 131072),
    ]);
    assert_eq!(refreshed_minute(&admin, &database, at).await, minute);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// A span's name and its float and bool dimensions, with calls and duration, as the rollups hold
/// them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
struct Dimensions {
    name: String,
    model: String,
    tool: String,
    calls: u64,
    duration: u64,
}

#[tokio::test]
#[ignore]
async fn span_rollups_read_float_and_bool_tail_dimensions() {
    let database = format!("{DATABASE}_rollup_numbers");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // Two rollup dimensions held in tail floats and bools.
    let model = "gen_ai.request.model";
    let tool = "gen_ai.tool.name";
    let fb121 = Encoding::new(
        251,
        "fb121",
        "span",
        121,
        &[(118, model), (119, tool)],
        Some(120),
    );
    let nine = |seed: u8, label: &'static str, name: &'static str, kind: &'static str, named| {
        let mut e = Encoding::new(seed, label, "span", 9, &[(8, name)], named);
        e.fields[8].1 = kind;
        e
    };
    let f9 = nine(252, "f9", model, "float", Some(0));
    let b9 = nine(253, "b9", tool, "bool", Some(0));
    let uf9 = nine(254, "uf9", model, "float", None);
    let ub9 = nine(255, "ub9", tool, "bool", None);
    let pairs = |e: &Encoding| -> BTreeMap<String, String> {
        let fields: Vec<(String, String)> = e
            .fields
            .iter()
            .map(|(n, k)| (n.clone(), k.to_string()))
            .collect();
        struct_ql::compile::observation::assign_slots(&fields)
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.slot))
            .collect()
    };
    assert_eq!(pairs(&fb121)[model], "TailFloats.28");
    assert_eq!(pairs(&fb121)[tool], "TailBools.28");
    assert_eq!(pairs(&f9)[model], "TailFloats.1");
    assert_eq!(pairs(&ub9)[tool], "TailBools.1");

    let mut rows = Vec::new();
    let mut expected = Vec::new();
    let mut span = 0x1000u64;
    // Each span: its contributions, its duration in milliseconds, its completion, and the name,
    // model and tool the rollups should hold for it (none when it is left out).
    let mut add = |parts: &[Part], of: u8, ms: u64, completion: &str, want: Option<[&str; 3]>| {
        span += 1;
        for (index, (e, set)) in parts.iter().enumerate() {
            let fields = e.values(set);
            rows.push(span_row(
                e,
                at,
                span,
                index as u8,
                of.into(),
                ms * 1_000_000,
                completion,
                &fields,
            ));
        }
        if let Some([name, model, tool]) = want {
            expected.push(Dimensions {
                name: name.into(),
                model: model.into(),
                tool: tool.into(),
                calls: 1,
                duration: ms * 1_000_000,
            });
        }
    };
    let fb = |m: &'static str, ms: u8, t: &'static str, ts: u8| {
        vec![(SPAN_NAME, "GET /fb", 0), (model, m, ms), (tool, t, ts)]
    };
    let f9_set = |m: &'static str, s: u8| vec![(SPAN_NAME, "GET /f9", 0), (model, m, s)];
    let b9_set = |t: &'static str, s: u8| vec![(SPAN_NAME, "GET /b9", 0), (tool, t, s)];
    let done = "complete";
    // Spans of one contribution.
    add(
        &[(&fb121, fb("0", 0, "false", 0))],
        1,
        1,
        done,
        Some(["GET /fb", "0", "false"]),
    );
    add(
        &[(&fb121, fb("NaN", 0, "true", 0))],
        1,
        2,
        done,
        Some(["GET /fb", "NaN", "true"]),
    );
    add(
        &[(&fb121, fb("Infinity", 0, "false", 0))],
        1,
        4,
        done,
        Some(["GET /fb", "Infinity", "false"]),
    );
    add(
        &[(&fb121, fb("-Infinity", 0, "true", 0))],
        1,
        8,
        done,
        Some(["GET /fb", "-Infinity", "true"]),
    );
    add(
        &[(&fb121, fb("", 2, "", 1))],
        1,
        16,
        done,
        Some(["GET /fb", "", ""]),
    );
    add(
        &[(&f9, f9_set("2.5", 0))],
        1,
        32,
        done,
        Some(["GET /f9", "2.5", ""]),
    );
    add(
        &[(&f9, f9_set("", 1))],
        1,
        64,
        done,
        Some(["GET /f9", "", ""]),
    );
    add(
        &[(&b9, b9_set("true", 0))],
        1,
        128,
        done,
        Some(["GET /b9", "", "true"]),
    );
    add(
        &[(&b9, b9_set("", 2))],
        1,
        256,
        done,
        Some(["GET /b9", "", ""]),
    );
    add(
        &[(&fb121, fb("1.5", 0, "true", 0))],
        1,
        512,
        "expired",
        None,
    );
    // Spans of a creator and an update.
    let upd_model = |m: &'static str, s: u8| vec![(model, m, s)];
    let upd_tool = |t: &'static str, s: u8| vec![(tool, t, s)];
    let creator = || fb("2.5", 0, "true", 0);
    add(
        &[(&fb121, creator()), (&uf9, upd_model("", 2))],
        2,
        1024,
        done,
        Some(["GET /fb", "2.5", "true"]),
    );
    add(
        &[(&fb121, creator()), (&uf9, upd_model("NaN", 0))],
        2,
        2048,
        done,
        Some(["GET /fb", "NaN", "true"]),
    );
    add(
        &[(&fb121, creator()), (&ub9, upd_tool("", 1))],
        2,
        4096,
        done,
        Some(["GET /fb", "2.5", "true"]),
    );
    add(
        &[(&fb121, creator()), (&ub9, upd_tool("false", 0))],
        2,
        8192,
        done,
        Some(["GET /fb", "2.5", "false"]),
    );
    add(
        &[
            (&fb121, fb("0", 0, "false", 0)),
            (&uf9, upd_model("-Infinity", 0)),
        ],
        2,
        16384,
        done,
        Some(["GET /fb", "-Infinity", "false"]),
    );
    add(
        &[(&fb121, creator()), (&uf9, upd_model("0", 0))],
        2,
        32768,
        "expired",
        None,
    );
    add(&[(&fb121, creator())], 2, 65536, done, None);
    add(
        &[(&f9, f9_set("Infinity", 0)), (&ub9, upd_tool("true", 0))],
        2,
        131072,
        done,
        Some(["GET /f9", "Infinity", "true"]),
    );
    add(
        &[
            (&b9, b9_set("false", 0)),
            (&uf9, upd_model("", 1)),
            (&ub9, upd_tool("", 2)),
        ],
        3,
        262144,
        done,
        Some(["GET /b9", "", "false"]),
    );
    let telemetry = store(
        &admin,
        &database,
        &[&fb121, &f9, &b9, &uf9, &ub9],
        &[],
        &rows,
    )
    .await;

    expected.sort();
    let source: Vec<Dimensions> = admin
        .rows(
            &format!(
                "SELECT SpanName AS name, SpanAttributes['{model}'] AS model, \
                 SpanAttributes['{tool}'] AS tool, toUInt64(1) AS calls, \
                 toUInt64(Duration) AS duration FROM {database}.span_metrics_1m_source \
                 WHERE ServiceName = 'wide-shop' ORDER BY name, model, tool, calls, duration"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(source, expected);
    // The query route reads the same texts.
    let read = read_spans(&telemetry, at, &[model, tool]).await;
    for span in &expected {
        let ms = span.duration / 1_000_000;
        let (name, values) = &read[&ms];
        assert_eq!(name, &span.name, "{ms} ms");
        assert_eq!(values, &[span.model.clone(), span.tool.clone()], "{ms} ms");
    }

    // A completed refresh: each group's calls and duration sum.
    let mut groups: BTreeMap<(String, String, String), (u64, u64)> = BTreeMap::new();
    for span in &expected {
        let group = groups
            .entry((span.name.clone(), span.model.clone(), span.tool.clone()))
            .or_default();
        group.0 += 1;
        group.1 += span.duration;
    }
    let minute: Vec<Dimensions> = groups
        .into_iter()
        .map(|((name, model, tool), (calls, duration))| Dimensions {
            name,
            model,
            tool,
            calls,
            duration,
        })
        .collect();
    assert_eq!(
        minute.iter().map(|d| d.calls).sum::<u64>(),
        expected.len() as u64
    );
    refreshed_minute(&admin, &database, at).await;
    let rolled: Vec<Dimensions> = admin
        .rows(
            &format!(
                "SELECT SpanName AS name, GenAiModel AS model, GenAiTool AS tool, \
                 countMerge(Calls) AS calls, sumMerge(DurationSumNs) AS duration \
                 FROM {database}.span_metrics_1m WHERE ServiceName = 'wide-shop' \
                 AND Minute = toStartOfMinute(fromUnixTimestamp64Micro({}, 'UTC')) \
                 GROUP BY name, model, tool ORDER BY name, model, tool",
                at.timestamp_micros()
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rolled, minute);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore]
async fn field_states_of_a_merged_span_exist_when_the_merged_map_is_within_16_kib() {
    let database = format!("{DATABASE}_merged_limit");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // Updates of 16 string fields, all null: a map one byte over the limit, and one at it.
    let mut over = long_names("uo", "span", 1, false);
    let mut at_limit = long_names("ua", "span", 0, false);
    over.seed = 241;
    at_limit.seed = 242;
    // Creators of two fields, a value and the span's name: the value is the over-limit update's
    // first field, the at-limit one's, or a field of its own.
    let creator = |seed: u8, label: &'static str, value: &str| {
        let mut e = Encoding::new(seed, label, "span", 2, &[(0, value)], Some(1));
        e.fields[1].1 = "string";
        e
    };
    let shares_over = creator(243, "cso", &over.fields[0].0.clone());
    let shares_at = creator(244, "csa", &at_limit.fields[0].0.clone());
    let own = creator(245, "cown", "own.value");
    // A creator with the at-limit update's 16 fields and the span's name.
    let mut wide = long_names("ua", "span", 0, true);
    wide.seed = 246;
    let map = |states: &[(&str, u8)]| states_text(states);
    let nulls = |e: &Encoding, from: usize| -> Vec<(String, u8)> {
        (from..16).map(|i| (e.field(i).to_string(), 2)).collect()
    };
    let text_of = |states: &[(String, u8)]| {
        let pairs: Vec<(&str, u8)> = states.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        map(&pairs)
    };
    assert_eq!(text_of(&nulls(&over, 0)).len(), FIELD_STATES_LIMIT + 1);
    assert_eq!(text_of(&nulls(&at_limit, 0)).len(), FIELD_STATES_LIMIT);
    let first_truncated = {
        let mut states = nulls(&wide, 1);
        states.push((wide.field(0).to_string(), 8));
        states
    };
    assert_eq!(text_of(&first_truncated).len(), FIELD_STATES_LIMIT + 5);
    // Each span: its name, its creator and the states the creator sends (its first field holds
    // "a value" unless null), the update sending all 16 fields null, and the field states the read
    // returns.
    let value = |e: &Encoding, code: u8| vec![(e.field(0).to_string(), code)];
    type Merged<'a> = (
        &'a str,
        &'a Encoding,
        Vec<(String, u8)>,
        &'a Encoding,
        Option<String>,
    );
    let spans: Vec<Merged> = vec![
        // The creator captured the value the update sends null: that entry goes, and the other 15
        // fit.
        (
            "kept",
            &shares_over,
            value(&shares_over, 0),
            &over,
            Some(text_of(&nulls(&over, 1))),
        ),
        // Nothing is dropped from the update's map, which stays over the limit.
        ("over", &own, value(&own, 0), &over, None),
        // At the limit, nothing dropped or renamed.
        (
            "at",
            &own,
            value(&own, 0),
            &at_limit,
            Some(text_of(&nulls(&at_limit, 0))),
        ),
        // The creator's own map, one truncated field, is written; the merged map with the
        // update's is over the limit, so the creator's stands.
        (
            "earlier",
            &shares_at,
            value(&shares_at, 8),
            &at_limit,
            Some(map(&[(at_limit.field(0), 8)])),
        ),
        // The creator's map is over the limit, so nothing is written. The update's map alone is
        // at the limit, but its first field merges as truncated, five bytes longer: still over.
        ("renamed", &wide, first_truncated.clone(), &at_limit, None),
    ];
    let mut rows = Vec::new();
    for (index, (name, first, states, update, _)) in spans.iter().enumerate() {
        let span = 0x1100 + index as u64;
        let mut set: Vec<(&str, &str, u8)> = vec![(SPAN_NAME, name, 0)];
        if !states.iter().any(|(n, _)| n == first.field(0)) {
            set.push((first.field(0), "a value", 0));
        }
        for (field, code) in states {
            set.push((
                field,
                if *code == 8 || *code == 0 {
                    "a value"
                } else {
                    ""
                },
                *code,
            ));
        }
        let fields = first.values(&set);
        rows.push(span_row(first, at, span, 0, 2, 1_000, "complete", &fields));
        let nulls: Vec<(&str, &str, u8)> = (0..16).map(|i| (update.field(i), "", 2)).collect();
        let fields = update.values(&nulls);
        rows.push(span_row(update, at, span, 1, 2, 1_000, "complete", &fields));
    }
    let telemetry = store(
        &admin,
        &database,
        &[&over, &at_limit, &shares_over, &shares_at, &own, &wide],
        &[],
        &rows,
    )
    .await;

    for (name, first, _, _, expected) in &spans {
        let filter = format!("span.name = '{name}'");
        let read = raw(&telemetry, at, "traces", &filter).await;
        assert_eq!(read.len(), 1, "{name}");
        let attributes = &read[0].1;
        assert_eq!(
            attributes
                .get("struct.capture.field_states")
                .map(String::len),
            expected.as_ref().map(String::len),
            "{name}"
        );
        assert_eq!(
            attributes.get("struct.capture.field_states"),
            expected.as_ref(),
            "{name}"
        );
        // The creator's first value stands, captured or truncated: the update sent it null.
        assert_eq!(
            attributes.get(first.field(0)).map(String::as_str),
            Some("a value"),
            "{name}"
        );
        let present = f64::from(u8::from(expected.is_some()));
        for (test, want) in [("EXISTS", present), ("NOT EXISTS", 1.0 - present)] {
            let both = format!("{filter} AND struct.capture.field_states {test}");
            assert_eq!(count(&telemetry, at, "traces", &both).await, want, "{both}");
        }
    }
    // Over every span at once.
    let all = "span.name IN ('kept', 'over', 'at', 'earlier', 'renamed')";
    let exists = format!("{all} AND struct.capture.field_states EXISTS");
    let missing = format!("{all} AND struct.capture.field_states NOT EXISTS");
    assert_eq!(count(&telemetry, at, "traces", &exists).await, 3.0);
    assert_eq!(count(&telemetry, at, "traces", &missing).await, 2.0);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

#[derive(serde::Deserialize)]
struct Since {
    at: String,
}

/// The server's clock: `system.query_log` keeps earlier runs' reads of a database.
async fn server_now(admin: &ClickHouse) -> String {
    let rows: Vec<Since> = admin
        .rows("SELECT toString(now64(6)) AS at", &[])
        .await
        .unwrap();
    rows[0].at.clone()
}

/// One read of `system.query_log`: how it ended, its start, time, peak memory and limits.
#[derive(Debug, serde::Deserialize)]
struct Logged {
    kind: String,
    sql: u64,
    start: String,
    duration_ms: u64,
    memory: u64,
    limit: u64,
    timeout: u64,
}

/// The query route's reads of `database` since `since` (those with a memory limit), but their
/// estimates.
async fn reads_since(admin: &ClickHouse, database: &str, since: &str) -> Vec<Logged> {
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    admin
        .rows(
            &format!(
                "SELECT toString(type) AS kind, length(query) AS sql, \
                 substring(query, 1, 30) AS start, query_duration_ms AS duration_ms, \
                 toUInt64(memory_usage) AS memory, \
                 toUInt64OrZero(Settings['max_memory_usage']) AS limit, \
                 toUInt64OrZero(Settings['max_execution_time']) AS timeout \
                 FROM system.query_log WHERE type != 'QueryStart' \
                 AND has(databases, '{database}') \
                 AND event_time_microseconds >= toDateTime64('{since}', 6) \
                 AND Settings['max_memory_usage'] != '' \
                 AND position(query, 'EXPLAIN') != 1 ORDER BY event_time_microseconds"
            ),
            &[],
        )
        .await
        .unwrap()
}

/// Each read finished within its memory and time limits, its statement within ClickHouse's
/// 256 KiB `max_query_size`.
fn assert_within_limits(logged: &[Logged]) {
    for read in logged {
        assert_eq!(read.kind, "QueryFinish", "{read:?}");
        assert!(read.sql < 256 * 1024, "{read:?}");
        assert!(read.limit > 0 && read.timeout > 0, "{read:?}");
        assert!(read.memory < read.limit, "{read:?}");
        assert!(read.duration_ms < read.timeout * 1_000, "{read:?}");
    }
}

#[derive(Debug, serde::Deserialize)]
struct Running {
    id: String,
}

#[tokio::test]
#[ignore]
async fn field_states_exists_reads_the_most_contributions_of_the_most_long_null_fields() {
    let database = format!("{DATABASE}_merged_worst");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // A creator named by a literal and an update, of the same 121 string fields of 256-byte
    // names: every contribution sends all of them null, so each map is over the limit and nothing
    // is ever captured or truncated. 100 spans of 256 contributions each.
    let names: Vec<String> = (0..121)
        .map(|index| format!("w{index:03}.{}", "a".repeat(251)))
        .collect();
    let named: Vec<(usize, &str)> = names.iter().map(String::as_str).enumerate().collect();
    let encoding = |seed: u8, label: &'static str, literal: Option<&'static str>| {
        let mut e = Encoding::new(seed, label, "span", 121, &named, None);
        for field in &mut e.fields {
            field.1 = "string";
        }
        e.literal = literal;
        e
    };
    let creator = encoding(247, "worst", Some("worst"));
    let update = encoding(248, "wupdate", None);
    assert!(names.iter().all(|n| n.len() == 256));
    for e in [&creator, &update] {
        let definition = e.definition();
        assert!(definition.len() < 64 * 1024, "{}", definition.len());
    }
    let nulls: Vec<(&str, u8)> = names.iter().map(|n| (n.as_str(), 2)).collect();
    assert!(states_text(&nulls).len() > FIELD_STATES_LIMIT);
    let set: Vec<(&str, &str, u8)> = names.iter().map(|n| (n.as_str(), "", 2)).collect();
    let (creator_fields, update_fields) = (creator.values(&set), update.values(&set));
    const SPANS: u64 = 100;
    let mut rows = Vec::new();
    for span in 0..SPANS {
        for index in 0..=u8::MAX {
            let (e, fields) = if index == 0 {
                (&creator, &creator_fields)
            } else {
                (&update, &update_fields)
            };
            rows.push(span_row(
                e,
                at,
                0x1200 + span,
                index,
                256,
                1_000,
                "complete",
                fields,
            ));
        }
    }
    // An ordinary encoding of 8 fields, read after a cancelled read.
    let plain = Encoding::new(170, "plain", "event", 8, &[], None);
    let events: Vec<String> = (0..3)
        .map(|position| event_row(&plain, at, position, &plain.values(&[])))
        .collect();
    let telemetry = store(
        &admin,
        &database,
        &[&creator, &update, &plain],
        &events,
        &rows,
    )
    .await;

    let since = server_now(&admin).await;
    let filter = "span.name = 'worst'";
    for (test, want) in [("EXISTS", 0.0), ("NOT EXISTS", SPANS as f64)] {
        let both = format!("{filter} AND struct.capture.field_states {test}");
        assert_eq!(count(&telemetry, at, "traces", &both).await, want, "{both}");
    }
    // Over the spans' minute: over an hour the raw read walks the range a minute at a time.
    let read = raw_from(&telemetry, at, at - TimeDelta::minutes(1), "traces", filter).await;
    assert_eq!(read.len(), SPANS as usize);
    assert!(read
        .iter()
        .all(|(_, attributes)| !attributes.contains_key("struct.capture.field_states")));
    let logged = reads_since(&admin, &database, &since).await;
    eprintln!("{logged:#?}");
    let counts = logged
        .iter()
        .filter(|r| r.start.starts_with("SELECT count() AS value"));
    assert_eq!(counts.count(), 2, "{logged:?}");
    assert!(logged.iter().any(|r| r.start.starts_with("SELECT SpanId")));
    assert_within_limits(&logged);

    // Over the hour before them, newest first: each window's statements take ClickHouse most of a
    // second to plan, which the walk counts once a window, not once a row. It reads the hour in a
    // few windows, of a statement for each source it reads.
    let since = server_now(&admin).await;
    let started = std::time::Instant::now();
    let read = raw(&telemetry, at, "traces", filter).await;
    let took = started.elapsed();
    assert_eq!(read.len(), SPANS as usize);
    let logged = reads_since(&admin, &database, &since).await;
    let windows = logged
        .iter()
        .filter(|r| r.start.starts_with("SELECT SpanId"))
        .count();
    let (duration, memory) = (
        logged.iter().map(|r| r.duration_ms).sum::<u64>(),
        logged.iter().map(|r| r.memory).max().unwrap_or(0),
    );
    eprintln!(
        "an hour's raw read: {took:?}, {} reads ({windows} of rows), {duration} ms in ClickHouse, \
         at most {memory} bytes",
        logged.len()
    );
    assert_within_limits(&logged);
    assert!(windows <= 8, "{logged:#?}");
    assert!(duration < 30_000, "{logged:#?}");

    // A caller that stops waiting while the count runs: the read leaves ClickHouse, and an
    // ordinary read runs next. The caller gives up as soon as it sees its count in
    // `system.processes`. Copies of the spans under other trace IDs make the count take long
    // enough that it is still running when ClickHouse notices the closed connection; the same
    // count, waited for, shows how long it takes.
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_spans SELECT s.* REPLACE \
                 (toFixedString(unhex(leftPad(hex(n.number), 32, '0')), 16) AS TraceId) \
                 FROM {database}.observation_spans AS s CROSS JOIN numbers(1, {}) AS n",
                CANCELLED_COPIES - 1
            ),
            &[],
        )
        .await
        .unwrap();
    let exists = format!("{filter} AND struct.capture.field_states EXISTS");
    let since = server_now(&admin).await;
    assert_eq!(count(&telemetry, at, "traces", &exists).await, 0.0);
    let waited = reads_since(&admin, &database, &since).await;
    assert_eq!(waited.len(), 1, "{waited:?}");
    assert_within_limits(&waited);
    eprintln!(
        "the count of {} spans, waited for: {} ms, {} bytes",
        SPANS * CANCELLED_COPIES,
        waited[0].duration_ms,
        waited[0].memory
    );
    let running = format!(
        "SELECT query_id AS id FROM system.processes WHERE current_database = '{database}' \
         AND startsWith(query, 'SELECT count() AS value')"
    );
    // The count's future lives only in this block, so the caller drops it when the block ends.
    let seen = {
        let read = count(&telemetry, at, "traces", &exists);
        let deadline = tokio::time::sleep(DEADLINE);
        tokio::pin!(read, deadline);
        let seen = loop {
            tokio::select! {
                _ = &mut read => panic!("the count finished before it was seen running"),
                _ = &mut deadline => panic!("the count was never seen running"),
                rows = admin.rows::<Running>(&running, &[]) => {
                    if let Some(seen) = rows.unwrap().into_iter().next() {
                        break seen;
                    }
                }
            }
        };
        let still = format!(
            "SELECT query_id AS id FROM system.processes WHERE query_id = '{}'",
            seen.id
        );
        assert!(
            !admin.rows::<Running>(&still, &[]).await.unwrap().is_empty(),
            "{} was no longer running when its caller stopped",
            seen.id
        );
        seen
    };
    let stopped = std::time::Instant::now();
    let gone = format!(
        "SELECT query_id AS id FROM system.processes WHERE query_id = '{}'",
        seen.id
    );
    while !admin.rows::<Running>(&gone, &[]).await.unwrap().is_empty() {
        assert!(
            stopped.elapsed() < std::time::Duration::from_secs(10),
            "{}",
            seen.id
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let left = stopped.elapsed();
    // Only a read ClickHouse stopped because its client went away ends as `QUERY_WAS_CANCELLED`;
    // one that ran to the end is a `QueryFinish`, and one stopped by its own limit has another code.
    admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
    let ended = admin
        .rows::<Ended>(
            &format!(
                "SELECT toString(type) AS kind, toUInt32(exception_code) AS code, \
                 toUInt64(query_duration_ms) AS duration_ms FROM system.query_log \
                 WHERE query_id = '{}' AND type != 'QueryStart'",
                seen.id
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0].kind, "ExceptionWhileProcessing", "{ended:?}");
    assert_eq!(ended[0].code, QUERY_WAS_CANCELLED, "{ended:?}");
    assert!(
        ended[0].duration_ms < waited[0].duration_ms,
        "{ended:?} {waited:?}"
    );
    eprintln!(
        "{} left system.processes {left:?} after its caller stopped, cancelled after {} ms",
        seen.id, ended[0].duration_ms
    );
    let plain_filter = "log.event_name = 'plain.event'";
    assert_eq!(count(&telemetry, at, "logs", plain_filter).await, 3.0);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// How many copies of the 100 largest spans the cancelled count reads.
const CANCELLED_COPIES: u64 = 8;

/// How long the caller waits to see its count of the largest spans running.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// ClickHouse's code for a query stopped because its HTTP client closed the connection.
const QUERY_WAS_CANCELLED: u32 = 394;

#[derive(Debug, serde::Deserialize)]
struct Ended {
    kind: String,
    code: u32,
    duration_ms: u64,
}

/// The span's `struct.capture.field_states` as the codec merges its contributions' states, in
/// order: each contribution's own states merged into the last map written, a name with a value
/// since then dropped (one whose last value was cut is `truncated`), and the map written only
/// within 128 states and 16 KiB, else the last one written stands. The span's end merges once
/// more with no states of its own.
fn merged_states(contributions: &[Vec<(String, u8)>]) -> Option<BTreeMap<String, String>> {
    let mut cut: BTreeMap<String, bool> = BTreeMap::new();
    let mut written: Option<BTreeMap<String, u8>> = None;
    let settle = |own: BTreeMap<String, u8>,
                  written: &mut Option<BTreeMap<String, u8>>,
                  cut: &BTreeMap<String, bool>| {
        if own.is_empty() && written.is_none() {
            return;
        }
        let mut merged = written.clone().unwrap_or_default();
        merged.extend(own);
        merged.retain(|name, state| match cut.get(name) {
            Some(false) => false,
            Some(true) => {
                *state = 8;
                true
            }
            None => true,
        });
        let pairs: Vec<(&str, u8)> = merged.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        if merged.len() <= 128 && states_text(&pairs).len() <= FIELD_STATES_LIMIT {
            *written = Some(merged);
        }
    };
    for states in contributions {
        let mut own = BTreeMap::new();
        for (name, code) in states {
            match code {
                0 => {
                    cut.insert(name.clone(), false);
                }
                8 => {
                    cut.insert(name.clone(), true);
                    own.insert(name.clone(), 8);
                }
                _ => {
                    own.insert(name.clone(), *code);
                }
            }
        }
        settle(own, &mut written, &cut);
    }
    settle(BTreeMap::new(), &mut written, &cut);
    written.map(|map| {
        map.into_iter()
            .map(|(name, code)| (name, state_name(code).to_string()))
            .collect()
    })
}

#[tokio::test]
#[ignore]
async fn field_states_of_spans_of_disjoint_names_and_mixed_states_follow_the_codec_merge() {
    let database = format!("{DATABASE}_merged_mixed");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // 16 updates of 121 string fields each, every name 140 bytes and found in one update only,
    // and a creator of the first update's first 120 names and the span's name: 17 encodings and
    // 1,936 names on one span.
    const LABELS: [&str; 16] = [
        "u0", "u1", "u2", "u3", "u4", "u5", "u6", "u7", "u8", "u9", "u10", "u11", "u12", "u13",
        "u14", "u15",
    ];
    let field_names = |label: &str| -> Vec<String> {
        (0..121)
            .map(|index| format!("{label}.{index:03}.{}", "b".repeat(140 - label.len() - 5)))
            .collect()
    };
    let encoding = |seed: u8, label: &'static str, names: &[String], name_at| {
        let named: Vec<(usize, &str)> = names.iter().map(String::as_str).enumerate().collect();
        let mut e = Encoding::new(seed, label, "span", 121, &named, name_at);
        for field in &mut e.fields {
            field.1 = "string";
        }
        e
    };
    let updates: Vec<Encoding> = LABELS
        .iter()
        .enumerate()
        .map(|(j, label)| encoding(160 + j as u8, label, &field_names(label), None))
        .collect();
    let creator = encoding(190, "mixed", &field_names("u0"), Some(120));
    for e in updates.iter().chain([&creator]) {
        assert!(e.definition().len() < 64 * 1024);
    }
    const SPANS: [&str; 6] = ["mixed0", "mixed1", "mixed2", "mixed3", "mixed4", "nulls"];
    // Field i of contribution k of span p: captured, null, truncated or missing; every field of
    // the last span null, a map over 16 KiB in every contribution.
    let state = |p: usize, k: usize, i: usize| match (i * 7 + k * 3 + p) % 5 {
        _ if p == 5 => 2,
        0 | 1 => 0,
        2 => 2,
        3 => 8,
        _ => 1,
    };
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for (p, name) in SPANS.iter().enumerate() {
        let mut contributions = Vec::new();
        // The span's attributes: each name's value from the last contribution that set it.
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for k in 0..256usize {
            let e = if k == 0 {
                &creator
            } else {
                &updates[(k - 1) % LABELS.len()]
            };
            let states: Vec<(String, u8)> = (0..121)
                .filter(|i| e.name_at != Some(*i))
                .map(|i| (e.field(i).to_string(), state(p, k, i)))
                .collect();
            let mut set: Vec<(&str, &str, u8)> = states
                .iter()
                .map(|(n, code)| (n.as_str(), if *code == 8 { "a value" } else { "" }, *code))
                .filter(|(_, _, code)| *code != 0)
                .collect();
            set.push((SPAN_NAME, name, 0));
            let fields = e.values(&set);
            rows.push(span_row(
                e,
                at,
                0x1300 + p as u64,
                k as u8,
                256,
                1_000,
                "complete",
                &fields,
            ));
            for (i, (field, code)) in states.iter().enumerate() {
                match code {
                    0 => values.insert(field.clone(), e.default_text(i)),
                    8 => values.insert(field.clone(), "a value".into()),
                    _ => None,
                };
            }
            contributions.push(states);
        }
        expected.push((*name, merged_states(&contributions), values));
    }
    let all: Vec<&Encoding> = updates.iter().chain([&creator]).collect();
    let telemetry = store(&admin, &database, &all, &[], &rows).await;

    let since = server_now(&admin).await;
    let mut present = 0.0;
    for (name, want, values) in &expected {
        let filter = format!("span.name = '{name}'");
        let read = raw_from(
            &telemetry,
            at,
            at - TimeDelta::minutes(1),
            "traces",
            &filter,
        )
        .await;
        assert_eq!(read.len(), 1, "{name}");
        let got: Option<BTreeMap<String, String>> = read[0]
            .1
            .get("struct.capture.field_states")
            .map(|text| serde_json::from_str(text).unwrap());
        eprintln!(
            "{name}: {:?} states, {} values",
            want.as_ref().map(BTreeMap::len),
            values.len()
        );
        assert_eq!(&got, want, "{name}");
        let read_values: BTreeMap<String, String> = read[0]
            .1
            .iter()
            .filter(|(k, _)| !k.starts_with("struct.capture.") && !k.starts_with("code."))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(&read_values, values, "{name}");
        let exists = f64::from(u8::from(want.is_some()));
        present += exists;
        for (test, want) in [("EXISTS", exists), ("NOT EXISTS", 1.0 - exists)] {
            let both = format!("{filter} AND struct.capture.field_states {test}");
            assert_eq!(count(&telemetry, at, "traces", &both).await, want, "{both}");
        }
    }
    assert!(present > 0.0 && present < SPANS.len() as f64, "{present}");
    let every = "span.name IN ('mixed0', 'mixed1', 'mixed2', 'mixed3', 'mixed4', 'nulls')";
    for (test, want) in [
        ("EXISTS", present),
        ("NOT EXISTS", SPANS.len() as f64 - present),
    ] {
        let both = format!("{every} AND struct.capture.field_states {test}");
        assert_eq!(count(&telemetry, at, "traces", &both).await, want, "{both}");
    }
    let logged = reads_since(&admin, &database, &since).await;
    eprintln!("{logged:#?}");
    assert_within_limits(&logged);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The four number attributes of the list-read spans test.
const HEAD_FLOAT_NAME: &str = "num.head_float";
const HEAD_BOOL_NAME: &str = "num.head_bool";
const TAIL_FLOAT_NAME: &str = "num.tail_float";
const TAIL_BOOL_NAME: &str = "num.tail_bool";
const NUMBER_NAMES: [&str; 4] = [
    HEAD_FLOAT_NAME,
    HEAD_BOOL_NAME,
    TAIL_FLOAT_NAME,
    TAIL_BOOL_NAME,
];

#[tokio::test]
#[ignore]
async fn span_floats_and_bools_read_exactly_from_lists_past_256_attributes() {
    let database = format!("{DATABASE}_number_lists");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // A creator and two updates of 121, 121 and 25 fields, 266 attributes, so reads build the
    // attribute map from lists of numbers. Each holds the four number attributes at slots of its
    // own: the creator's head float and bool in Float1 and bit 0, the first update's in Float2 and
    // bit 1, the second update's all in the tail, each tail one at a different element.
    let creator = Encoding::new(
        231,
        "nc",
        "span",
        121,
        &[
            (2, HEAD_FLOAT_NAME),
            (3, HEAD_BOOL_NAME),
            (50, TAIL_FLOAT_NAME),
            (51, TAIL_BOOL_NAME),
        ],
        Some(20),
    );
    let update = Encoding::new(
        232,
        "nu",
        "span",
        121,
        &[
            (6, HEAD_FLOAT_NAME),
            (7, HEAD_BOOL_NAME),
            (98, TAIL_FLOAT_NAME),
            (99, TAIL_BOOL_NAME),
        ],
        None,
    );
    let later = Encoding::new(
        233,
        "nv",
        "span",
        25,
        &[
            (10, HEAD_FLOAT_NAME),
            (11, HEAD_BOOL_NAME),
            (14, TAIL_FLOAT_NAME),
            (15, TAIL_BOOL_NAME),
        ],
        None,
    );
    let encodings = [&creator, &update, &later];
    assert!(encodings.iter().map(|e| e.fields.len()).sum::<usize>() > 256);
    let slots = |e: &Encoding| -> Vec<String> {
        let pairs: Vec<(String, String)> = e
            .fields
            .iter()
            .map(|(n, k)| (n.clone(), k.to_string()))
            .collect();
        let slots: BTreeMap<String, String> = struct_ql::compile::observation::assign_slots(&pairs)
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.slot))
            .collect();
        NUMBER_NAMES.iter().map(|n| slots[*n].clone()).collect()
    };
    assert_eq!(slots(&creator)[..2], ["Float1", "Bools.0"]);
    assert_eq!(slots(&update)[..2], ["Float2", "Bools.1"]);
    let tails: Vec<Vec<String>> = encodings.iter().map(|e| slots(e)).collect();
    for (k, a) in tails.iter().enumerate() {
        for b in &tails[k + 1..] {
            assert_ne!(a[2], b[2]);
            assert_ne!(a[3], b[3]);
        }
    }
    assert!(slots(&later).iter().all(|s| s.starts_with("Tail")));

    // Each span: its contributions in order, each one's encoding and the four numbers' texts and
    // state codes (2 null, 1 missing).
    type Numbers = [(&'static str, u8); 4];
    const NULL: Numbers = [("", 2); 4];
    const MISSING: Numbers = [("", 1); 4];
    let spans: Vec<(&str, Vec<(usize, Numbers)>)> = vec![
        (
            "zero",
            vec![(0, [("0", 0), ("false", 0), ("0", 0), ("false", 0)])],
        ),
        (
            "finite",
            vec![(0, [("2.5", 0), ("true", 0), ("-0.125", 0), ("true", 0)])],
        ),
        (
            "nan",
            vec![(0, [("NaN", 0), ("false", 0), ("Infinity", 0), ("true", 0)])],
        ),
        (
            "infinite",
            vec![(0, [("-Infinity", 0), ("true", 0), ("NaN", 0), ("false", 0)])],
        ),
        ("null", vec![(0, NULL)]),
        ("missing", vec![(0, MISSING)]),
        (
            "mixed",
            vec![(0, [("", 2), ("false", 0), ("", 1), ("true", 0)])],
        ),
        (
            "update zero",
            vec![
                (0, [("2.5", 0), ("true", 0), ("2.5", 0), ("true", 0)]),
                (1, [("0", 0), ("false", 0), ("0", 0), ("false", 0)]),
            ],
        ),
        (
            "update unusable",
            vec![
                (0, [("2.5", 0), ("true", 0), ("NaN", 0), ("true", 0)]),
                (1, [("", 2), ("", 2), ("", 1), ("", 1)]),
            ],
        ),
        (
            "update after null",
            vec![
                (0, NULL),
                (
                    1,
                    [("Infinity", 0), ("true", 0), ("-Infinity", 0), ("false", 0)],
                ),
            ],
        ),
        (
            "later update",
            vec![
                (0, [("1.5", 0), ("false", 0), ("1.5", 0), ("false", 0)]),
                (1, NULL),
                (2, [("-Infinity", 0), ("true", 0), ("0", 0), ("false", 0)]),
            ],
        ),
        (
            "later unusable",
            vec![
                (0, [("NaN", 0), ("true", 0), ("Infinity", 0), ("true", 0)]),
                (1, [("0", 0), ("false", 0), ("0", 0), ("false", 0)]),
                (2, [("", 1), ("", 1), ("", 2), ("", 2)]),
            ],
        ),
    ];
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for (p, (name, parts)) in spans.iter().enumerate() {
        let mut contributions = Vec::new();
        // Each name's value from the last contribution that captured it.
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        for (k, (e, numbers)) in parts.iter().enumerate() {
            let e = encodings[*e];
            let mut set: Vec<(&str, &str, u8)> = NUMBER_NAMES
                .iter()
                .zip(numbers)
                .map(|(n, (text, code))| (*n, *text, *code))
                .collect();
            set.push((SPAN_NAME, name, 0));
            let fields = e.values(&set);
            rows.push(span_row(
                e,
                at,
                0x1400 + p as u64,
                k as u8,
                parts.len() as u16,
                1_000,
                "complete",
                &fields,
            ));
            let mut states = Vec::new();
            for (i, spec) in fields.iter().enumerate() {
                if e.name_at == Some(i) {
                    continue;
                }
                if spec.state == 0 {
                    values.insert(e.field(i).to_string(), spec.text.clone());
                }
                states.push((e.field(i).to_string(), spec.state));
            }
            contributions.push(states);
        }
        expected.push((*name, merged_states(&contributions), values));
    }
    let telemetry = store(&admin, &database, &encodings, &[], &rows).await;

    let since = server_now(&admin).await;
    for (name, states, values) in &expected {
        let filter = format!("span.name = '{name}'");
        let read = raw(&telemetry, at, "traces", &filter).await;
        assert_eq!(read.len(), 1, "{name}");
        let (span_name, attributes) = &read[0];
        assert_eq!(span_name.as_deref(), Some(*name));
        let got: Option<BTreeMap<String, String>> = attributes
            .get("struct.capture.field_states")
            .map(|text| serde_json::from_str(text).unwrap());
        assert_eq!(&got, states, "{name}");
        let read_values: BTreeMap<String, String> = attributes
            .iter()
            .filter(|(k, _)| !k.starts_with("struct.capture.") && !k.starts_with("code."))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(&read_values, values, "{name}");
    }
    // The four numbers of every span, from one read of them all.
    let every: Vec<String> = spans.iter().map(|(n, _)| format!("'{n}'")).collect();
    let read = raw(
        &telemetry,
        at,
        "traces",
        &format!("span.name IN ({})", every.join(", ")),
    )
    .await;
    assert_eq!(read.len(), spans.len());
    for (span_name, attributes) in &read {
        let name = span_name.as_deref().unwrap();
        let (_, _, values) = expected.iter().find(|(n, ..)| *n == name).unwrap();
        for number in NUMBER_NAMES {
            assert_eq!(
                attributes.get(number),
                values.get(number),
                "{name} {number}"
            );
        }
    }
    let logged = reads_since(&admin, &database, &since).await;
    assert_within_limits(&logged);
    assert!(
        logged.iter().any(|r| r.start.starts_with("SELECT SpanId")),
        "{logged:#?}"
    );
    let lists: Vec<Since> = admin
        .rows(
            &format!(
                "SELECT toString(count()) AS at FROM system.query_log WHERE type = 'QueryFinish' \
                 AND has(databases, '{database}') \
                 AND event_time_microseconds >= toDateTime64('{since}', 6) \
                 AND position(query, 'SELECT SpanId') = 1 AND position(query, 'arraySlice(') > 0"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_ne!(lists[0].at, "0", "no read built its map from lists");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore]
async fn a_creator_and_updates_of_121_long_float_names_read_exactly_under_the_query_size() {
    let database = format!("{DATABASE}_long_floats");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // A creator and an update of 121 float fields each, every name 140 bytes and in one of them
    // only, and 20-digit encoding numbers: 242 attributes, under the 256 that always read from
    // lists, but an expression a field makes a statement of over 400 KB.
    let names = |label: &str| -> Vec<String> {
        (0..121)
            .map(|i| format!("{label}.{i:03}.{}", "f".repeat(140 - label.len() - 5)))
            .collect()
    };
    let encoding = |seed: u8, label: &'static str| {
        let fields = names(label);
        let named: Vec<(usize, &str)> = fields.iter().map(String::as_str).enumerate().collect();
        let mut e = Encoding::new(seed, label, "span", 121, &named, None);
        for field in &mut e.fields {
            field.1 = "float";
        }
        e.long_id = true;
        e
    };
    let mut creator = encoding(241, "fc");
    creator.literal = Some("float span");
    let update = encoding(242, "fu");
    let filter_name = update.field(120).to_string();
    // The texts floats read as: zero, finite values, exponents as the reader writes them, NaN and
    // both infinities.
    const FLOATS: [&str; 9] = [
        "0",
        "2.5",
        "-0.125",
        "1e+21",
        "1.5e-7",
        "NaN",
        "Infinity",
        "-Infinity",
        "42",
    ];
    // Field i of contribution k of span p: a float, null or missing. The update's last field is
    // always captured by the first update, so every span matches the filter.
    let state = |p: usize, k: usize, i: usize| -> u8 {
        if k == 1 && i == 120 {
            return 0;
        }
        match (i * 5 + k * 3 + p) % 7 {
            0 => 2,
            1 => 1,
            _ => 0,
        }
    };
    let text = |p: usize, k: usize, i: usize| FLOATS[(i + 2 * k + p) % FLOATS.len()];
    const SPANS: usize = 4;
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for p in 0..SPANS {
        let mut contributions = Vec::new();
        let mut values: BTreeMap<String, String> = BTreeMap::new();
        // The creator, then the update twice: the second update's unusable fields keep the
        // first's values.
        for (k, e) in [&creator, &update, &update].into_iter().enumerate() {
            let states: Vec<(String, u8)> = (0..121)
                .map(|i| (e.field(i).to_string(), state(p, k, i)))
                .collect();
            let set: Vec<(&str, &str, u8)> = states
                .iter()
                .enumerate()
                .map(|(i, (n, code))| {
                    let value = if *code == 0 { text(p, k, i) } else { "" };
                    (n.as_str(), value, *code)
                })
                .collect();
            rows.push(span_row(
                e,
                at,
                0x1500 + p as u64,
                k as u8,
                3,
                1_000,
                "complete",
                &e.values(&set),
            ));
            for (i, (field, code)) in states.iter().enumerate() {
                if *code == 0 {
                    values.insert(field.clone(), text(p, k, i).to_string());
                }
            }
            contributions.push(states);
        }
        expected.push((merged_states(&contributions), values));
    }
    let telemetry = store(&admin, &database, &[&creator, &update], &[], &rows).await;

    let since = server_now(&admin).await;
    let read = raw(&telemetry, at, "traces", &format!("{filter_name} EXISTS")).await;
    assert_eq!(read.len(), SPANS);
    let mut seen = Vec::new();
    for (name, attributes) in &read {
        assert_eq!(name.as_deref(), Some("float span"));
        let read_values: BTreeMap<String, String> = attributes
            .iter()
            .filter(|(k, _)| !k.starts_with("struct.capture.") && !k.starts_with("code."))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let p = expected
            .iter()
            .position(|(_, values)| *values == read_values)
            .unwrap_or_else(|| panic!("no span reads {read_values:?}"));
        let states: Option<BTreeMap<String, String>> = attributes
            .get("struct.capture.field_states")
            .map(|text| serde_json::from_str(text).unwrap());
        assert_eq!(states, expected[p].0, "span {p}");
        seen.push(p);
    }
    seen.sort();
    assert_eq!(seen, (0..SPANS).collect::<Vec<_>>());
    let logged = reads_since(&admin, &database, &since).await;
    assert_within_limits(&logged);
    let largest = logged.iter().map(|r| r.sql).max().unwrap();
    eprintln!("{} reads, the largest {largest} bytes", logged.len());

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The dimensions the span rollups' source reads, in its map's order.
const DIMENSIONS: [&str; 8] = [
    "http.route",
    "http.response.status_code",
    "http.request.method",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.operation.name",
    "gen_ai.tool.name",
    "http.status_code",
];

/// One span as the rollups' source reads it.
#[derive(serde::Deserialize, Debug)]
struct Sourced {
    name: String,
    duration: u64,
    attributes: BTreeMap<String, String>,
}

/// The text of a field of `kind`, the `n`-th of its kind's examples.
fn example(kind: &str, n: usize) -> String {
    let texts: &[&str] = match kind {
        "string" => &["", "GET /orders", "a value with 'quotes' and \\ slashes"],
        "int" => &["-42", "0", "9007199254740993"],
        "float" => &[
            "NaN",
            "Infinity",
            "-Infinity",
            "1e+21",
            "2.5",
            "0",
            "-1.5e-7",
        ],
        _ => &["true", "false"],
    };
    texts[n % texts.len()].to_string()
}

#[tokio::test]
#[ignore]
async fn the_rollup_source_reads_every_dimension_type_and_state_as_the_query_route_does() {
    let database = format!("{DATABASE}_source_parity");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    // Each encoding holds the eight dimensions at eight positions in a row, so each one is every
    // type somewhere: in the head slots, across the head and the tail, in the tail, and at the last
    // field. The span name's field is a string in the head or the tail; one encoding names its
    // spans by a literal and gives half the dimensions as statics instead.
    let at_positions = |seed, label, base: usize, name_at| {
        let named: Vec<(usize, &str)> = DIMENSIONS
            .iter()
            .enumerate()
            .map(|(k, d)| (base + k, *d))
            .collect();
        Encoding::new(seed, label, "span", 121, &named, name_at)
    };
    let mut literal = Encoding::new(
        200,
        "lit",
        "span",
        121,
        &[
            (10, DIMENSIONS[0]),
            (13, DIMENSIONS[2]),
            (118, DIMENSIONS[5]),
        ],
        None,
    );
    literal.literal = Some("literal name");
    literal.statics = vec![
        (DIMENSIONS[1], "static status"),
        (DIMENSIONS[7], "static code"),
    ];
    let encodings = [
        at_positions(196, "head", 0, Some(8)),
        at_positions(197, "across", 1, Some(0)),
        at_positions(198, "tail", 9, Some(120)),
        at_positions(199, "last", 113, Some(4)),
        literal,
    ];
    // Updates: no span name or kind of their own.
    let updates = [
        at_positions(201, "uhead", 0, None),
        at_positions(202, "uacross", 1, None),
        at_positions(203, "utail", 9, None),
        at_positions(204, "ulast", 113, None),
    ];
    let states = [0u8, 1, 2, 8];
    // A contribution of `e`: the `t`-th rotation of states and values over its dimensions and name.
    let values = |e: &Encoding, t: usize| {
        let mut set: Vec<(&str, String, u8)> = Vec::new();
        for (k, d) in DIMENSIONS.iter().enumerate() {
            if let Some(index) = e.fields.iter().position(|(n, _)| n == d) {
                let kind = e.fields[index].1;
                set.push((d, example(kind, k + t), states[(k + t) % 4]));
            }
        }
        if e.name_at.is_some() {
            set.push((SPAN_NAME, example("string", t + 1), states[t % 4]));
        }
        let borrowed: Vec<(&str, &str, u8)> =
            set.iter().map(|(n, v, s)| (*n, v.as_str(), *s)).collect();
        e.values(&borrowed)
    };
    let mut rows = Vec::new();
    let mut spans = 0u64;
    let mut add = |parts: &[(&Encoding, usize)]| {
        spans += 1;
        for (index, (e, t)) in parts.iter().enumerate() {
            rows.push(span_row(
                e,
                at,
                0x5000 + spans,
                index as u8,
                parts.len() as u16,
                spans * 1_000_000,
                "complete",
                &values(e, *t),
            ));
        }
    };
    for e in &encodings {
        for t in 0..4 {
            add(&[(e, t)]);
        }
    }
    for (i, e) in encodings.iter().enumerate() {
        for (j, u) in updates.iter().enumerate() {
            add(&[(e, i + j), (u, i + j + 1)]);
        }
        let first = &updates[i % updates.len()];
        let second = &updates[(i + 2) % updates.len()];
        add(&[(e, i), (first, i + 2), (second, i + 3)]);
        // Updates from encodings that name spans too.
        let next = &encodings[(i + 1) % encodings.len()];
        let third = &encodings[(i + 3) % encodings.len()];
        for t in 0..4 {
            add(&[(e, t), (next, t + 1)]);
        }
        add(&[(e, 0), (next, 1), (third, 2)]);
        add(&[(e, 3), (third, 0), (next, 2)]);
    }
    let all: Vec<&Encoding> = encodings.iter().chain(&updates).collect();
    let telemetry = store(&admin, &database, &all, &[], &rows).await;

    let source: Vec<Sourced> = admin
        .rows(
            &format!(
                "SELECT SpanName AS name, intDiv(toUInt64(Duration), 1000000) AS duration, \
                 CAST(SpanAttributes, 'Map(String, String)') AS attributes \
                 FROM {database}.span_metrics_1m_source WHERE ServiceName = 'wide-shop' \
                 ORDER BY duration"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(source.len() as u64, spans);
    let read = read_spans(&telemetry, at, &DIMENSIONS).await;
    assert_eq!(read.len() as u64, spans);
    let mut captured = 0;
    for span in &source {
        let (name, values) = &read[&span.duration];
        let sourced: Vec<String> = DIMENSIONS
            .iter()
            .map(|d| span.attributes.get(*d).cloned().unwrap_or_default())
            .collect();
        assert_eq!(
            (&span.name, &sourced),
            (name, values),
            "span of {} ms",
            span.duration
        );
        captured += values.iter().filter(|v| !v.is_empty()).count();
    }
    // Most dimensions hold a value; the rest are unusable, empty or absent.
    assert!(captured > 4 * source.len(), "{captured}");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

#[tokio::test]
#[ignore]
async fn span_field_states_exists_follows_the_last_encoding_sharing_a_number() {
    for merged in [false, true] {
        spans_sharing_a_number(merged).await;
    }
}

/// Two nine-field span encodings whose IDs share their first eight bytes, so their rows share one
/// `EncodingId`: the first names its spans by its ninth field, the second by a literal and holds
/// an ordinary attribute at its ninth. A span of that number, of one contribution or of two, has
/// its ninth field null. Its metadata takes the field states and refs of the last of the two, so
/// the field states name the second's ninth field, and `EXISTS` and `NOT EXISTS` agree, in reads
/// with an expression a name (beside one encoding of long names) and from lists (beside six).
async fn spans_sharing_a_number(merged: bool) {
    let label = if merged { "merged" } else { "single" };
    let database = format!("{DATABASE}_sharing_{label}");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let named = Encoding::new(241, "shn", "span", 9, &[], Some(8));
    let mut literal = Encoding::new(241, "shl", "span", 9, &[], None);
    literal.literal = Some("shared literal");
    literal.last_byte = Some(0x5b);
    assert_eq!(named.number(), literal.number());
    assert_ne!(named.id().0, literal.id().0);
    let fillers: Vec<Encoding> = ["fa", "fb", "fc", "fd", "fe", "ff"]
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            let mut filler = long_names(label, "span", 1, true);
            filler.seed = 242 + index as u8;
            filler
        })
        .collect();
    // StatePack 0 and TailStates [2]: every head field captured and the ninth null.
    let values = literal.values(&[("shl.f008", "", 2)]);
    let contributions: u16 = if merged { 2 } else { 1 };
    let spans: Vec<String> = (0..contributions)
        .map(|index| {
            span_row(
                &literal,
                at + TimeDelta::seconds(i64::from(index)),
                0x0f01,
                index as u8,
                contributions,
                1_000,
                "complete",
                &values,
            )
        })
        .collect();
    let mut stored: Vec<&Encoding> = vec![&named, &literal];
    stored.extend(&fillers);
    store(&admin, &database, &stored, &[], &spans).await;
    let telemetry = |fillers_read: usize| {
        let definitions: Vec<(String, String)> = [&named, &literal]
            .into_iter()
            .chain(fillers.iter().take(fillers_read))
            .map(|e| (e.id().0, e.definition()))
            .collect();
        let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
        Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, definitions)))
    };
    let expected_states = states_text(&[("shl.f008", 2)]);

    let mut reads = Vec::new();
    for (fillers_read, lists) in [(1, false), (fillers.len(), true)] {
        let telemetry = telemetry(fillers_read);
        let since = server_now(&admin).await;
        let rows = raw(&telemetry, at, "traces", "service.name = 'wide-shop'").await;
        assert_eq!(rows.len(), 1, "{label}, {fillers_read}: {rows:?}");
        let attributes = &rows[0].1;
        assert_eq!(
            attributes.get("struct.capture.field_states"),
            Some(&expected_states),
            "{label}, {fillers_read}"
        );
        let refs = &attributes["struct.capture.refs"];
        assert!(
            refs.contains("\"definition_id\":\"def_shl\"") && !refs.contains("def_shn"),
            "{refs}"
        );
        for (test, want) in [("EXISTS", 1.0), ("NOT EXISTS", 0.0)] {
            let filter = format!("struct.capture.field_states {test}");
            assert_eq!(
                count(&telemetry, at, "traces", &filter).await,
                want,
                "{label}, {fillers_read}: {filter}"
            );
            let found = raw(&telemetry, at, "traces", &filter).await;
            assert_eq!(
                found.len() as f64,
                want,
                "{label}, {fillers_read}: raw {filter}"
            );
        }
        let logged = reads_since(&admin, &database, &since).await;
        assert_within_limits(&logged);
        let listed: Vec<Since> = admin
            .rows(
                &format!(
                    "SELECT toString(count()) AS at FROM system.query_log \
                     WHERE type = 'QueryFinish' AND has(databases, '{database}') \
                     AND event_time_microseconds >= toDateTime64('{since}', 6) \
                     AND position(query, 'arraySlice(') > 0"
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            listed[0].at != "0",
            lists,
            "{label}, {fillers_read}: {logged:#?}"
        );
        reads.push(rows);
    }
    assert_eq!(reads[0], reads[1], "{label}");

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The catalog ordinals of the three boundary updates of
/// [`span_field_states_read_past_65_536_encodings`].
const BOUNDARY_ORDINALS: [usize; 3] = [65_535, 65_536, 65_537];
const BOUNDARY_NAMES: [&str; 3] = ["boundary 65535", "boundary 65536", "boundary 65537"];

/// A span encoding with no fields, named by a literal, whose ID is the `index`-th of its own.
fn fieldless_definition(index: usize) -> (String, String) {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&(index as u32).to_le_bytes());
    bytes[4] = 0xf1;
    bytes[31] = 0x77;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let definition = json!({
        "definition_id": format!("def_fieldless_{index}"),
        "fields": [],
        "kind": "span",
        "output_id": format!("out_fieldless_{index}"),
        "span_kind": "internal",
        "span_name": {"literal": format!("fieldless {index}")},
        "static": [],
        "version": 1,
    });
    (id, definition.to_string())
}

#[tokio::test]
#[ignore]
async fn span_field_states_read_past_65_536_encodings() {
    // A catalog of 65,537 span encodings: an unused one of long names whose field states could
    // pass 16 KiB, so a span of several contributions sizes its merged map, three fieldless
    // creators named by literals, fieldless fillers, and three updates of one string field,
    // `short`, at the 65,535th, 65,536th and 65,537th place. Each update's span sends `short`
    // missing.
    let database = format!("{DATABASE}_ordinals");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let at = minute_ago();
    let mut long = long_names("lz", "span", 1, true);
    long.seed = 246;
    let creators: Vec<Encoding> = BOUNDARY_NAMES
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut creator = Encoding::new(247 + index as u8, "bc", "span", 0, &[], None);
            creator.literal = Some(name);
            creator
        })
        .collect();
    let updates: Vec<Encoding> = (0..3)
        .map(|index| Encoding::new(250 + index as u8, "bu", "span", 1, &[(0, "short")], None))
        .collect();
    let mut spans = Vec::new();
    for (index, (creator, update)) in creators.iter().zip(&updates).enumerate() {
        let span = 0x0d01 + index as u64;
        spans.push(span_row(
            creator,
            at,
            span,
            0,
            2,
            1_000,
            "complete",
            &creator.values(&[]),
        ));
        spans.push(span_row(
            update,
            at,
            span,
            1,
            2,
            1_000,
            "complete",
            &update.values(&[("short", "", 1)]),
        ));
    }
    let mut stored: Vec<&Encoding> = vec![&long];
    stored.extend(&creators);
    stored.extend(&updates);
    store(&admin, &database, &stored, &[], &spans).await;
    let mut definitions: Vec<(String, String)> = [&long]
        .into_iter()
        .chain(&creators)
        .map(|e| (e.id().0, e.definition()))
        .collect();
    let fillers = BOUNDARY_ORDINALS[0] - 1 - definitions.len();
    definitions.extend((0..fillers).map(fieldless_definition));
    definitions.extend(updates.iter().map(|e| (e.id().0, e.definition())));
    assert_eq!(definitions.len(), BOUNDARY_ORDINALS[2]);
    for (update, ordinal) in updates.iter().zip(BOUNDARY_ORDINALS) {
        let place = definitions
            .iter()
            .position(|(id, _)| *id == update.id().0)
            .unwrap();
        assert_eq!(place + 1, ordinal);
    }
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
    let telemetry = Telemetry::new(Arc::new(reader))
        .with_encodings(Arc::new(StoredEncodings::new(1, definitions)));
    let missing = states_text(&[("short", 1)]);

    let since = server_now(&admin).await;
    for name in BOUNDARY_NAMES {
        let filter = format!("span.name = '{name}'");
        let rows = raw(&telemetry, at, "traces", &filter).await;
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(
            rows[0].1.get("struct.capture.field_states"),
            Some(&missing),
            "{name}"
        );
        for (test, want) in [("EXISTS", 1.0), ("NOT EXISTS", 0.0)] {
            let both = format!("{filter} AND struct.capture.field_states {test}");
            assert_eq!(count(&telemetry, at, "traces", &both).await, want, "{both}");
            let found = raw(&telemetry, at, "traces", &both).await;
            assert_eq!(found.len() as f64, want, "raw {both}");
        }
    }
    // Every read finished within its memory and time limits; ClickHouse accepted each statement
    // under its own `max_query_size`. The logged length counts the bound encoding numbers, so it
    // isn't the statement's size.
    let logged = reads_since(&admin, &database, &since).await;
    assert!(logged.len() >= 12, "{logged:#?}");
    for read in &logged {
        assert_eq!(read.kind, "QueryFinish", "{read:?}");
        assert!(read.limit > 0 && read.timeout > 0, "{read:?}");
        assert!(read.memory < read.limit, "{read:?}");
        assert!(read.duration_ms < read.timeout * 1_000, "{read:?}");
    }
    let largest = logged.iter().map(|r| r.duration_ms).max().unwrap();
    let memory = logged.iter().map(|r| r.memory).max().unwrap();
    eprintln!(
        "{} reads, the slowest {largest} ms, the most memory {memory} bytes",
        logged.len()
    );

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

/// The one field state a record's metadata names, by name and code, if any.
type Stated = Option<(&'static str, u8)>;

/// Eight string fields of 1,200-byte names, of an event or of a span named by a literal: enough of
/// them take a read past 64 KiB, so it reads from lists, with no field after the eighth.
fn narrow_long_names(label: &'static str, kind: &'static str, seed: u8) -> Encoding {
    let names: Vec<String> = (0..8)
        .map(|index| format!("{label}{index}.{}", "n".repeat(1_200)))
        .collect();
    let named: Vec<(usize, &str)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.as_str()))
        .collect();
    let mut encoding = Encoding::new(seed, label, kind, 8, &named, None);
    for field in &mut encoding.fields {
        field.1 = "string";
    }
    if kind == "span" {
        encoding.literal = Some("narrow filler");
    }
    encoding
}

#[tokio::test]
#[ignore]
async fn a_wide_span_and_a_narrow_event_sharing_a_number_read_each_others_metadata() {
    // A nine-field span named by its first field, with an ordinary ninth, then a two-field event
    // whose ID shares its first eight bytes: one `EncodingId`. An event's refs and field states
    // come from the first encoding with its number, the span, so an event read reads the ninth
    // state from the tail though no event encoding has a ninth field; a span's come from the last,
    // the event.
    let database = format!("{DATABASE}_mixed");
    let admin = clickhouse_support::fresh(&connection(), &database, true).await;
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap();
    let ago = |seconds: i64| now - TimeDelta::seconds(seconds);
    let span = Encoding::new(205, "mxs", "span", 9, &[], Some(0));
    let mut event = Encoding::new(205, "mxe", "event", 2, &[], None);
    event.last_byte = Some(0x5c);
    assert_eq!(span.number(), event.number());
    assert_ne!(span.id().0, event.id().0);
    let fillers: Vec<Encoding> = (0..8)
        .flat_map(|index| {
            [
                narrow_long_names(
                    ["la", "lb", "lc", "ld", "le", "lf", "lg", "lh"][index],
                    "event",
                    210 + index as u8,
                ),
                narrow_long_names(
                    ["sa", "sb", "sc", "sd", "se", "sf", "sg", "sh"][index],
                    "span",
                    220 + index as u8,
                ),
            ]
        })
        .collect();

    // Events: all captured; the second field null; a ninth state truncated; a ninth state missing,
    // stored 5 seconds ago. A ninth state sits in `TailStates[1]`, past six padding slots.
    let tailed = |row: &str, state: u8| {
        let mut specs = event.values(&[("mxe.f000", row, 0)]);
        specs.extend((0..6).map(|_| Spec {
            kind: "int",
            text: "0".into(),
            state: 0,
        }));
        specs.push(Spec {
            kind: "int",
            text: "77".into(),
            state,
        });
        specs
    };
    let events: [(Vec<Spec>, i64, Stated); 4] = [
        (event.values(&[("mxe.f000", "e0", 0)]), 300, None),
        (
            event.values(&[("mxe.f000", "e1", 0), ("mxe.f001", "", 2)]),
            300,
            Some(("mxs.f001", 2)),
        ),
        (tailed("e2", 8), 300, Some(("mxs.f008", 8))),
        (tailed("e3", 1), 5, Some(("mxs.f008", 1))),
    ];
    let number = event.number();
    let rows: Vec<String> = events
        .iter()
        .enumerate()
        .map(|(row, (specs, seconds, _))| {
            let at = ago(*seconds - row as i64);
            format!(
                "('wide-shop', {number}, {number}, 7, fromUnixTimestamp64Micro({}, 'UTC'), \
                 unhex('00112233445566778899aabbccddeeff'), {row}, {}, \
                 fromUnixTimestamp64Micro({}, 'UTC'))",
                (at - TimeDelta::seconds(1)).timestamp_micros(),
                slot_values(specs),
                at.timestamp_micros(),
            )
        })
        .collect();
    admin
        .execute(
            &format!(
                "INSERT INTO {database}.observation_events ({EVENT_COLUMNS}, {SLOT_COLUMNS}, \
                 IngestedAt) VALUES {}",
                rows.join(", ")
            ),
            &[],
        )
        .await
        .unwrap();
    // Spans: all captured; the ninth null, which the event has no field for; the second missing.
    let spans_stored: [(Vec<Spec>, Stated); 3] = [
        (span.values(&[("mxs.f004", "s0", 0)]), None),
        (
            span.values(&[("mxs.f004", "s1", 0), ("mxs.f008", "", 2)]),
            None,
        ),
        (
            span.values(&[("mxs.f004", "s2", 0), ("mxs.f001", "", 1)]),
            Some(("mxe.f001", 1)),
        ),
    ];
    let span_rows: Vec<String> = spans_stored
        .iter()
        .enumerate()
        .map(|(index, (specs, _))| {
            span_row(
                &span,
                ago(300),
                0x0e01 + index as u64,
                0,
                1,
                (index as u64 + 1) * 1_000_000,
                "complete",
                specs,
            )
        })
        .collect();
    let mut stored: Vec<&Encoding> = vec![&span, &event];
    stored.extend(&fillers);
    store(&admin, &database, &stored, &[], &span_rows).await;
    let telemetry = |fillers_read: usize| {
        let definitions: Vec<(String, String)> = [&span, &event]
            .into_iter()
            .chain(fillers.iter().take(fillers_read))
            .map(|e| (e.id().0, e.definition()))
            .collect();
        let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), &database);
        Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, definitions)))
    };

    // A record's attributes but its record ID and refs, by the first field's text (events) or
    // span name (spans), each record once; and the definition its refs name.
    let keyed = |rows: Vec<(String, BTreeMap<String, String>)>| {
        let mut out = BTreeMap::new();
        for (key, mut attributes) in rows {
            let refs = attributes.remove("struct.capture.refs").unwrap();
            attributes.remove("log.record.uid");
            let carrier = ["def_mxs", "def_mxe"]
                .into_iter()
                .filter(|d| refs.contains(&format!("\"definition_id\":\"{d}\"")))
                .collect::<Vec<_>>()
                .join(",");
            assert!(
                out.insert(key.clone(), (carrier, attributes)).is_none(),
                "{key} twice"
            );
        }
        out
    };
    let mut reads = Vec::new();
    for (fillers_read, lists) in [(2, false), (fillers.len(), true)] {
        let telemetry = telemetry(fillers_read);
        let since = server_now(&admin).await;
        let logs = keyed(
            raw(&telemetry, now, "logs", "service.name = 'wide-shop'")
                .await
                .into_iter()
                .map(|(_, a)| (a["mxe.f000"].clone(), a))
                .collect(),
        );
        let traces = keyed(
            raw(&telemetry, now, "traces", "service.name = 'wide-shop'")
                .await
                .into_iter()
                .map(|(name, a)| {
                    assert_eq!(name.as_deref(), Some("mxs 0"));
                    (a["mxs.f004"].clone(), a)
                })
                .collect(),
        );
        let mut cursor = Some(struct_ql::interfaces::RowCursor {
            ingested_at: micros(ago(900)),
            row_hash: None,
        });
        let mut emitted = Vec::new();
        for at in [now, now + TimeDelta::seconds(60)] {
            let result = check_new_rows(&telemetry, at, cursor).await;
            assert_eq!(result.error, None, "{fillers_read}");
            let rows = result.new_rows.unwrap();
            let mut batch: Vec<(Option<String>, String, String)> = rows
                .rows
                .iter()
                .map(row_attributes)
                .map(|a| {
                    let uid = a["log.record.uid"].clone();
                    (
                        a.get("struct.capture.field_states").cloned(),
                        a["struct.capture.refs"].clone(),
                        uid,
                    )
                })
                .collect();
            batch.sort();
            emitted.push(batch);
            cursor = rows.cursor;
        }
        let mut counts = Vec::new();
        for signal in ["logs", "traces"] {
            for test in ["EXISTS", "NOT EXISTS"] {
                let filter = format!("struct.capture.field_states {test}");
                let n = count(&telemetry, now, signal, &filter).await;
                let found = raw(&telemetry, now, signal, &filter).await;
                assert_eq!(
                    found.len() as f64,
                    n,
                    "{fillers_read}: raw {signal} {filter}"
                );
                counts.push(n);
            }
        }
        let logged = reads_since(&admin, &database, &since).await;
        assert_within_limits(&logged);
        let listed: Vec<Since> = admin
            .rows(
                &format!(
                    "SELECT toString(count()) AS at FROM system.query_log \
                     WHERE type = 'QueryFinish' AND has(databases, '{database}') \
                     AND event_time_microseconds >= toDateTime64('{since}', 6) \
                     AND position(query, 'arraySlice(') > 0"
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(listed[0].at != "0", lists, "{fillers_read}: {logged:#?}");
        reads.push((logs, traces, emitted, counts));
    }
    assert_eq!(reads[0], reads[1]);
    let (logs, traces, emitted, counts) = &reads[0];

    // Each event once, with the span's refs and its own two fields, but a null one; its field
    // states name the span's fields, the ninth's from the tail.
    assert_eq!(logs.len(), events.len(), "{logs:#?}");
    for (row, (key, (carrier, attributes))) in logs.iter().enumerate() {
        let (specs, _, states) = &events[row];
        assert_eq!(carrier, "def_mxs", "{key}");
        assert_eq!(attributes.get("mxe.f000"), Some(&specs[0].text), "{key}");
        let second = (specs[1].state == 0).then(|| specs[1].text.clone());
        assert_eq!(attributes.get("mxe.f001").cloned(), second, "{key}");
        assert_eq!(
            attributes.get("struct.capture.field_states").cloned(),
            states.map(|s| states_text(&[s])),
            "{key}"
        );
    }
    // Each span once, with the event's refs: the ninth null has no event field, the second
    // missing is the event's second.
    assert_eq!(traces.len(), spans_stored.len(), "{traces:#?}");
    for ((key, (carrier, attributes)), (_, states)) in traces.iter().zip(&spans_stored) {
        assert_eq!(carrier, "def_mxe", "{key}");
        assert_eq!(
            attributes.get("struct.capture.field_states").cloned(),
            states.map(|s| states_text(&[s])),
            "{key}"
        );
        assert_eq!(attributes.contains_key("mxs.f008"), key != "s1", "{key}");
        assert_eq!(attributes.contains_key("mxs.f001"), key != "s2", "{key}");
    }
    // The rows stored 5 minutes ago, then from the returned cursor the one stored 5 seconds ago,
    // each with the span's refs and the states its raw read has.
    assert_eq!(emitted[0].len(), 3, "{emitted:#?}");
    assert_eq!(emitted[1].len(), 1, "{emitted:#?}");
    assert_eq!(emitted[1][0].0, Some(states_text(&[("mxs.f008", 1)])));
    let mut uids: Vec<&String> = emitted.iter().flatten().map(|(_, _, uid)| uid).collect();
    uids.sort();
    uids.dedup();
    assert_eq!(uids.len(), events.len());
    assert!(emitted
        .iter()
        .flatten()
        .all(|(_, refs, _)| refs.contains("\"definition_id\":\"def_mxs\"")));
    let mut emitted_states: Vec<Option<String>> = emitted
        .iter()
        .flatten()
        .map(|(s, _, _)| s.clone())
        .collect();
    let mut event_states: Vec<Option<String>> = events
        .iter()
        .map(|(_, _, s)| s.map(|s| states_text(&[s])))
        .collect();
    emitted_states.sort();
    event_states.sort();
    assert_eq!(emitted_states, event_states);
    // Three events and one span have field states; the counts complement each other.
    assert_eq!(counts, &[3.0, 1.0, 1.0, 2.0]);

    admin
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}
