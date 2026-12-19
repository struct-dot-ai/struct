//! Every statement a typed Observation read sends stays under ClickHouse's default 262,144-byte
//! `max_query_size`, over catalogs at the definition limits: up to 121 fields of every type,
//! names as long as a 64 KiB definition allows, 20-digit encoding numbers, disjoint and shared
//! names, span creators with updates and mixes of events, some with statics and some read through
//! a scope that stamps a field every encoding captures, and 4,096, 16,384, 32,768 and 65,537 events
//! of nine shared names. A fixed seed makes the catalogs. Every statement also stays under the
//! 72,000 bytes the documentation states.
//!
//! Each statement is measured as ClickHouse counts it: as the ClickHouse reader would send it, after
//! the read's sources are joined and an each-new-row check's wait is added, with its answer's
//! format, its large array parameters moved into the request body and the `EXPLAIN ESTIMATE ` an
//! estimate of it adds. The reader answers nothing and keeps every statement. The query route
//! reads raw spans and events, unfiltered (some fields, and every field with `*`), by event name
//! and by `EXISTS`; counts filtered and grouped by attributes and by field states; and
//! each-new-row checks of events from a cursor. A parameter longer than 4 KiB must have a type
//! the reader moves into the request body.

mod wide_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{
    answer_document, bound, Arrival, ClickHouseTelemetry, QueryReadError, Read, ReadError,
    Telemetry, TelemetryReader,
};
use struct_api::time::FixedClock;
use struct_ql::interfaces::RowCursor;
use struct_ql::scope::{ReadScope, Words};
use struct_ql::{Json, ReadRequest, Row};
use struct_telemetry::{ClickHouse, Connection};
use wide_support::{check_new_rows, micros};

/// ClickHouse's default `max_query_size`: the most bytes of a statement it accepts.
const MAX_QUERY_SIZE: usize = 262_144;
/// The most bytes the documentation says a typed read's statement takes, under [`MAX_QUERY_SIZE`].
const DOCUMENTED_BYTES: usize = 72_000;
const _: () = assert!(DOCUMENTED_BYTES <= MAX_QUERY_SIZE);
/// The array types the reader sends in the request body when a read's parameters are large.
const MOVED_TYPES: [&str; 3] = ["Array(String)", "Array(UInt64)", "Array(Float64)"];
/// A parameter longer than this must be one of [`MOVED_TYPES`].
const LARGE_PARAMETER_BYTES: usize = 4 * 1024;
/// What an estimate of a statement puts before it.
const ESTIMATE: &str = "EXPLAIN ESTIMATE ";
/// The longest definition an encoding may have.
const MAX_DEFINITION_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 121;
const KINDS: [&str; 4] = ["string", "int", "float", "bool"];

/// A reader that answers every read with no rows and keeps each read.
struct Keeping {
    scope: ReadScope,
    sent: Mutex<Vec<Read>>,
}

#[async_trait]
impl TelemetryReader for Keeping {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.sent.lock().unwrap().push(bound(request));
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.sent.lock().unwrap().push(read.clone());
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

/// A fixed-seed generator (a 64-bit linear congruential one).
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// One encoding's definition: its ID, whose first eight bytes make a 20-digit number, and JSON.
struct Definition {
    id: String,
    json: String,
}

/// A name of `bytes` bytes starting `head`.
fn padded(head: &str, bytes: usize) -> String {
    format!("{head}{}", "n".repeat(bytes.saturating_sub(head.len())))
}

/// An encoding ID whose `EncodingId` (its first eight bytes, little-endian) has 20 digits.
fn encoding_id(rng: &mut Seeded) -> String {
    let mut bytes: Vec<u8> = (0..32).map(|_| rng.next() as u8).collect();
    bytes[7] = 0xf0 | (bytes[7] & 0x0f);
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    assert_eq!(u64::from_le_bytes(first).to_string().len(), 20);
    id
}

/// What a definition holds.
struct Shape<'a> {
    kind: &'a str,
    label: &'a str,
    fields: Vec<(String, &'static str)>,
    statics: Vec<(String, String)>,
    /// A span creator's name: its field, or a literal.
    span_name: Option<Value>,
}

fn definition(rng: &mut Seeded, shape: Shape) -> Definition {
    let fields: Vec<Value> = shape
        .fields
        .iter()
        .map(|(name, kind)| json!({"name": name, "type": kind}))
        .collect();
    let statics: Vec<Value> = shape
        .statics
        .iter()
        .map(|(name, value)| json!({"name": name, "type": "string", "value": value}))
        .collect();
    let label = shape.label;
    let mut json = json!({
        "definition_id": format!("def_{label}"),
        "fields": fields,
        "kind": shape.kind,
        "output_id": format!("out_{label}"),
        "static": statics,
        "version": 1,
    });
    if shape.kind == "event" {
        json["event_name"] = json!(format!("{label}.event"));
        json["severity"] = json!("info");
    } else if let Some(name) = shape.span_name {
        json["span_name"] = name;
        json["span_kind"] = json!("internal");
    }
    let json = json.to_string();
    assert!(
        json.len() <= MAX_DEFINITION_BYTES,
        "{label}: {}",
        json.len()
    );
    Definition {
        id: encoding_id(rng),
        json,
    }
}

/// The longest names `fields` of them fit a definition with, less a margin for the rest.
fn longest_name(fields: usize) -> usize {
    ((MAX_DEFINITION_BYTES - 2_048) / fields.max(1) - 32).min(4_096)
}

/// The fields of an encoding: `count` of them, of kinds from `rng` (or `kind`), named from
/// `names`.
fn fields(
    rng: &mut Seeded,
    count: usize,
    kind: Option<&'static str>,
    names: &dyn Fn(usize) -> String,
) -> Vec<(String, &'static str)> {
    (0..count)
        .map(|i| (names(i), kind.unwrap_or_else(|| KINDS[rng.below(4)])))
        .collect()
}

/// A catalog and the attribute names its reads filter and group by.
struct Catalog {
    what: String,
    definitions: Vec<Definition>,
    /// A name only a span update sets, and a name of a span creator.
    update_name: Option<String>,
    span_name: Option<String>,
    /// An event's name, and a name of its fields.
    event: Option<String>,
    event_field: Option<String>,
    stamp: Option<&'static str>,
}

/// The bot's span case: a creator and an update of 121 disjoint float fields each, 140-byte names.
fn float_spans(rng: &mut Seeded) -> Catalog {
    let creator = fields(rng, MAX_FIELDS, Some("float"), &|i| {
        padded(&format!("fc.f{i:03}."), 140)
    });
    let update = fields(rng, MAX_FIELDS, Some("float"), &|i| {
        padded(&format!("fu.f{i:03}."), 140)
    });
    let (span_name, update_name) = (creator[5].0.clone(), update[120].0.clone());
    let definitions = vec![
        definition(
            rng,
            Shape {
                kind: "span",
                label: "fc",
                fields: creator,
                statics: Vec::new(),
                span_name: Some(json!({"literal": "float span"})),
            },
        ),
        definition(
            rng,
            Shape {
                kind: "span",
                label: "fu",
                fields: update,
                statics: Vec::new(),
                span_name: None,
            },
        ),
    ];
    Catalog {
        what: "a creator and an update of 121 floats, 140-byte names".into(),
        definitions,
        update_name: Some(update_name),
        span_name: Some(span_name),
        event: None,
        event_field: None,
        stamp: None,
    }
}

/// 257 events of one field each, every one `region`, read through a scope that stamps `region`.
fn stamped_events(rng: &mut Seeded) -> Catalog {
    let definitions = (0..257)
        .map(|n| {
            let label = format!("r{n}");
            definition(
                rng,
                Shape {
                    kind: "event",
                    label: &label,
                    fields: vec![("region".to_string(), "string")],
                    statics: Vec::new(),
                    span_name: None,
                },
            )
        })
        .collect();
    Catalog {
        what: "257 events of one stamped field".into(),
        definitions,
        update_name: None,
        span_name: None,
        event: Some("r7.event".into()),
        event_field: Some("region".into()),
        stamp: Some("region"),
    }
}

/// `count` events of nine fields each, every one with the same short names: of strings only, or of
/// kinds from `rng`, so the same name sits in different slots.
fn many_events(rng: &mut Seeded, count: usize, mixed: bool) -> Catalog {
    let definitions = (0..count)
        .map(|n| {
            let label = format!("m{n}");
            let kind = (!mixed).then_some("string");
            let fields = fields(rng, 9, kind, &|i| format!("shared.f{i}"));
            definition(
                rng,
                Shape {
                    kind: "event",
                    label: &label,
                    fields,
                    statics: Vec::new(),
                    span_name: None,
                },
            )
        })
        .collect();
    Catalog {
        what: format!(
            "{count} events of nine shared {} fields",
            if mixed { "mixed" } else { "string" }
        ),
        definitions,
        update_name: None,
        span_name: None,
        event: Some("m7.event".into()),
        event_field: Some("shared.f8".into()),
        stamp: None,
    }
}

/// A catalog from `rng`: span creators with updates and events, each of up to 121 fields of mixed
/// kinds, names disjoint or shared and as long as the definition allows, some statics.
fn generated(rng: &mut Seeded, n: usize) -> Catalog {
    let shared = rng.below(2) == 0;
    let mut definitions = Vec::new();
    let spans = rng.below(3);
    let mut update_name = None;
    let mut span_name = None;
    for s in 0..spans {
        let updates = 1 + rng.below(16);
        for u in 0..=updates {
            let count = if rng.below(2) == 0 {
                MAX_FIELDS
            } else {
                1 + rng.below(MAX_FIELDS)
            };
            let bytes = 8 + rng.below(longest_name(count));
            let label = format!("g{n}s{s}u{u}");
            let head = if shared && u > 1 {
                format!("g{n}s{s}u1")
            } else {
                label.clone()
            };
            let mut fields = fields(rng, count, None, &|i| {
                padded(&format!("{head}.f{i:03}."), bytes)
            });
            if u == 0 {
                fields[0].1 = "string";
                span_name = Some(fields[0].0.clone());
            } else if u == updates {
                update_name = Some(fields[count - 1].0.clone());
            }
            let statics = if rng.below(3) == 0 {
                vec![(format!("{label}.static"), "fixed".to_string())]
            } else {
                Vec::new()
            };
            let name = (u == 0).then(|| json!({"field": fields[0].0}));
            definitions.push(definition(
                rng,
                Shape {
                    kind: "span",
                    label: &label,
                    fields,
                    statics,
                    span_name: name,
                },
            ));
        }
    }
    let events = if spans == 0 {
        1 + rng.below(20)
    } else {
        rng.below(10)
    };
    let mut event = None;
    let mut event_field = None;
    for e in 0..events {
        let count = 1 + rng.below(MAX_FIELDS);
        let bytes = 8 + rng.below(longest_name(count));
        let label = format!("g{n}e{e}");
        let head = if shared {
            format!("g{n}e0")
        } else {
            label.clone()
        };
        let fields = fields(rng, count, None, &|i| {
            padded(&format!("{head}.f{i:03}."), bytes)
        });
        event_field = Some(fields[count - 1].0.clone());
        event = Some(format!("{label}.event"));
        let statics = if rng.below(3) == 0 {
            vec![(format!("{label}.static"), "fixed".to_string())]
        } else {
            Vec::new()
        };
        definitions.push(definition(
            rng,
            Shape {
                kind: "event",
                label: &label,
                fields,
                statics,
                span_name: None,
            },
        ));
    }
    Catalog {
        what: format!(
            "generated catalog {n}: {} encodings, {}",
            definitions.len(),
            if shared {
                "shared names"
            } else {
                "disjoint names"
            }
        ),
        definitions,
        update_name,
        span_name,
        event,
        event_field,
        stamp: (rng.below(4) == 0).then_some("region"),
    }
}

/// The documents the catalog's reads run.
fn documents(catalog: &Catalog) -> Vec<Value> {
    let raw = |signal: &str, select: Value, filter: Option<String>| {
        let mut query = json!({"name": "rows", "signal": signal, "limit": 100, "select": select});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        json!({"result": "raw", "queries": [query]})
    };
    let table = |signal: &str, filter: String, group: Option<&str>| {
        let mut query = json!({"name": "q", "signal": signal, "aggregation": "count()",
                               "filter": filter});
        if let Some(group) = group {
            query["groupBy"] = json!([format!("attributes.{group}")]);
        }
        json!({"result": "table", "queries": [query]})
    };
    let mut out = Vec::new();
    if let (Some(update), Some(creator)) = (&catalog.update_name, &catalog.span_name) {
        let spans = json!(["span.name", "attributes"]);
        out.extend([
            raw("traces", spans.clone(), None),
            raw("traces", json!(["*"]), None),
            raw("traces", spans.clone(), Some(format!("{update} EXISTS"))),
            raw(
                "traces",
                spans,
                Some("struct.capture.field_states EXISTS".into()),
            ),
            table("traces", format!("{update} EXISTS"), Some(creator.as_str())),
            table(
                "traces",
                "struct.capture.field_states NOT EXISTS".into(),
                None,
            ),
        ]);
    }
    if let (Some(event), Some(field)) = (&catalog.event, &catalog.event_field) {
        let events = json!(["log.event_name", "attributes"]);
        out.extend([
            raw("logs", events.clone(), None),
            raw("logs", json!(["*"]), None),
            raw(
                "logs",
                events.clone(),
                Some(format!("log.event_name = '{event}'")),
            ),
            raw("logs", events, Some(format!("{field} EXISTS"))),
            table("logs", format!("{field} EXISTS"), Some(field.as_str())),
            table("logs", "struct.capture.field_states EXISTS".into(), None),
        ]);
    }
    out
}

/// Every catalog the tests measure, from one seed.
fn catalogs() -> Vec<Catalog> {
    let mut rng = Seeded(0x005e_ed0f_57a7_e3e7);
    let mut catalogs = vec![
        float_spans(&mut rng),
        stamped_events(&mut rng),
        many_events(&mut rng, 4_096, false),
        many_events(&mut rng, 4_096, true),
        many_events(&mut rng, 16_384, false),
    ];
    for n in 0..24 {
        catalogs.push(generated(&mut rng, n));
    }
    catalogs.push(many_events(&mut rng, 32_768, false));
    catalogs.push(many_events(&mut rng, 65_537, false));
    catalogs
}

// The largest catalogs are measured in tests of their own, which run beside the others.

#[tokio::test]
async fn typed_reads_of_catalogs_at_the_definition_limits_stay_under_clickhouse_s_query_size() {
    measure(|encodings| encodings < 16_384).await;
}

#[tokio::test]
async fn typed_reads_of_16_384_event_encodings_stay_under_clickhouse_s_query_size() {
    measure(|encodings| encodings == 16_384).await;
}

#[tokio::test]
async fn typed_reads_of_32_768_event_encodings_stay_under_clickhouse_s_query_size() {
    measure(|encodings| encodings == 32_768).await;
}

#[tokio::test]
async fn typed_reads_of_65_537_event_encodings_stay_under_clickhouse_s_query_size() {
    measure(|encodings| encodings == 65_537).await;
}

/// Every typed statement of the catalogs whose encoding counts `measured` selects stays under the
/// documented size, and every large parameter is one the reader moves into the request body.
async fn measure(measured: impl Fn(usize) -> bool) {
    let catalogs: Vec<Catalog> = catalogs()
        .into_iter()
        .filter(|catalog| measured(catalog.definitions.len()))
        .collect();
    assert!(!catalogs.is_empty());
    let at = DateTime::parse_from_rfc3339("2026-12-03T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut largest = (0, String::new());
    let mut statements = 0;
    for catalog in &catalogs {
        let scope = match catalog.stamp {
            Some(attribute) => ReadScope::with_share(
                "default",
                "SQL_share",
                "synthetic",
                attribute,
                Vec::new(),
                Words::installation(),
            ),
            None => ReadScope::single("default"),
        };
        // The ClickHouse reader of the same scope, which says what it would send; no server is asked.
        let measuring = ClickHouseTelemetry::scoped(
            ClickHouse::new(Connection {
                endpoint: "http://127.0.0.1:9".into(),
                user: "default".into(),
                password: String::new(),
                timeout: std::time::Duration::from_secs(1),
            })
            .unwrap(),
            scope.clone(),
            Vec::new(),
        )
        .unwrap();
        let reader = Arc::new(Keeping {
            scope,
            sent: Mutex::new(Vec::new()),
        });
        let encodings: Vec<(String, String)> = catalog
            .definitions
            .iter()
            .map(|d| (d.id.clone(), d.json.clone()))
            .collect();
        let telemetry = Telemetry::new(reader.clone())
            .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
        for document in documents(catalog) {
            let mut document = document;
            document["version"] = json!("struct-condition/1");
            document["kind"] = json!("query");
            document["range"] = json!({"start": "2026-12-03T11:00:00Z",
                                       "end": "2026-12-03T12:00:00Z"});
            let answer = answer_document(
                &telemetry,
                Arc::new(FixedClock::new(at)),
                "sizes",
                Json::parse(&document.to_string()).unwrap(),
            )
            .await
            .unwrap();
            let answer = serde_json::to_value(&answer).unwrap();
            assert_eq!(answer["error"], Value::Null, "{}: {document}", catalog.what);
        }
        if catalog.event.is_some() {
            let from = RowCursor {
                ingested_at: micros(at - TimeDelta::minutes(15)),
                row_hash: None,
            };
            let result = check_new_rows(&telemetry, at, Some(from)).await;
            assert_eq!(result.error, None, "{}", catalog.what);
        }
        let sent = reader.sent.lock().unwrap();
        assert!(
            sent.iter().any(|read| read.sql.contains("FROM obs_")),
            "{}: no typed read",
            catalog.what
        );
        for read in sent.iter() {
            statements += 1;
            // What ClickHouse would count: the statement as the reader sends it, with its answer's
            // format and its large arrays moved into the request body, and the prefix of the
            // estimate a walk may send of it.
            let estimate = Read {
                sql: if read.sql.starts_with(ESTIMATE) {
                    read.sql.clone()
                } else {
                    format!("{ESTIMATE}{}", read.sql)
                },
                ..read.clone()
            };
            let bytes = measuring.statement_bytes(&estimate).unwrap();
            assert!(
                bytes < DOCUMENTED_BYTES,
                "{}: a statement of {bytes} bytes: {}",
                catalog.what,
                &read.sql[..200]
            );
            assert!(!read.sql.contains("multiIf(, "), "{}", catalog.what);
            // A large parameter must be one the reader moves into the request body: one left in
            // the URL would pass the 64 KiB a URL may have.
            for (name, value) in &read.parameters {
                if value.len() <= LARGE_PARAMETER_BYTES {
                    continue;
                }
                let kind = read
                    .sql
                    .split(&format!("{{{name}:"))
                    .nth(1)
                    .and_then(|rest| rest.split('}').next())
                    .unwrap_or_default();
                assert!(
                    MOVED_TYPES.contains(&kind),
                    "{}: a parameter of {} bytes typed {kind}",
                    catalog.what,
                    value.len()
                );
            }
            if bytes > largest.0 {
                largest = (bytes, catalog.what.clone());
            }
        }
    }
    eprintln!(
        "{} catalogs, {statements} statements, the largest {} bytes ({})",
        catalogs.len(),
        largest.0,
        largest.1
    );
}
