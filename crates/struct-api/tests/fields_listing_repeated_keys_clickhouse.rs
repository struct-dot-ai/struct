//! A listing without `select` over rows whose maps hold a key more than once, read from a real
//! ClickHouse through the query route within the route's limits (500 MB of memory, 30 seconds).
//! Run it with `scripts/store-tests.sh -p struct-api --test fields_listing_repeated_keys_clickhouse`.

mod clickhouse_support;
mod wide_support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::scope::ReadScope;
use struct_telemetry::ClickHouse;
use wide_support::{answer, catalog_row, connection, encoding_id, slot_values, Spec, SLOT_COLUMNS};

const SPANS: u64 = 60_000;
const ATTRIBUTES: u64 = 108;

fn listing(signal: &str) -> Value {
    let mut query = json!({"name": "A", "signal": signal});
    if signal == "metrics" {
        query["metric"] = json!({"metric": "queue.depth", "time": "latest", "space": "max"});
    } else {
        query["aggregation"] = json!("count()");
    }
    json!({"result": "fields", "queries": [query]})
}

async fn database(name: &str) -> (ClickHouse, Telemetry, DateTime<Utc>, String) {
    let admin = clickhouse_support::fresh(&connection(), name, true).await;
    let reader = ClickHouseTelemetry::new(ClickHouse::new(connection()).unwrap(), name);
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let time = format!("fromUnixTimestamp64Micro({}, 'UTC')", at.timestamp_micros());
    (admin, Telemetry::new(Arc::new(reader)), at, time)
}

/// An hour of 60,000 spans of 121 fields. Every span holds its first attribute and its host twice,
/// the second time as `second`.
#[tokio::test]
#[ignore]
async fn an_hour_of_wide_spans_that_all_repeat_a_key_fits_the_limits() {
    let db = "struct_api_fields_repeated_wide";
    let (admin, telemetry, at, time) = database(db).await;
    // A quarter of the attributes hold a value of their own on every span; the rest hold one of
    // 10, 1,000 or 50,000.
    let value = "multiIf(i % 4 = 0, concat('own-', toString(number), '-', toString(i)), \
                 i % 4 = 1, concat('ten-', toString(number % 10)), \
                 i % 4 = 2, concat('k-', toString(number % 1000)), concat('u-', toString(number % 50000)))";
    admin
        .execute(
            &format!(
                "INSERT INTO {db}.otel_traces (Timestamp, TraceId, SpanId, SpanName, SpanKind, \
                 ServiceName, ResourceAttributes, SpanAttributes, Duration, StatusCode) \
                 SELECT {time} - INTERVAL number * 59000 MICROSECOND, lower(hex(sipHash128(number))), \
                 leftPad(lower(hex(number + 1)), 16, '0'), 'GET /orders', 'Server', \
                 concat('svc-', toString(number % 5)), \
                 map('host.name', concat('host-', toString(number % 50)), 'cloud.region', \
                 concat('region-', toString(number % 6)), 'host.name', 'second'), \
                 CAST((arrayConcat(arrayMap(i -> concat('a', leftPad(toString(i), 3, '0')), range({ATTRIBUTES})), ['a001']), \
                 arrayConcat(arrayMap(i -> {value}, range({ATTRIBUTES})), ['second'])), \
                 'Map(LowCardinality(String), String)'), (number % 1000) * 1000000, 'Unset' FROM numbers({SPANS})"
            ),
            &[],
        )
        .await
        .unwrap();
    let page = answer(&telemetry, at, listing("traces")).await;
    let fields = page["result"]["fields"].as_object().unwrap();

    let rows: Vec<Value> = admin
        .rows(
            &format!(
                "SELECT k, v FROM (SELECT concat('attributes.', key) AS k, SpanAttributes[key] AS v \
                 FROM {db}.otel_traces ARRAY JOIN mapKeys(SpanAttributes) AS key) \
                 GROUP BY k, v ORDER BY k, count() DESC, v LIMIT 10 BY k \
                 SETTINGS max_block_size = 64, max_threads = 2"
            ),
            &[],
        )
        .await
        .unwrap();
    let mut expected: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for row in &rows {
        expected
            .entry(row["k"].as_str().unwrap())
            .or_default()
            .push(&row["v"]);
    }
    assert_eq!(expected.len(), ATTRIBUTES as usize);
    for (key, values) in expected {
        assert_eq!(fields[key], json!(values), "{key}");
    }
    assert!(!page["result"].to_string().contains("\"second\""));
    let hosts = fields["resource.host.name"].as_array().unwrap();
    assert_eq!((hosts.len(), &hosts[0]), (10, &json!("host-0")));

    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

/// One row holds `dup` three times, first as `one`; two rows hold it once, as `two`.
#[tokio::test]
#[ignore]
async fn a_repeated_key_counts_its_first_value_each_time_it_is_held() {
    let db = "struct_api_fields_repeated";
    let (admin, telemetry, at, time) = database(db).await;
    let map =
        "[map('z','last','dup','one','blank','','dup','x','a','first','blank','x','dup','y'), \
               map('dup','two'), map('dup','two'), map()][number + 1]";
    for insert in [
        format!(
            "otel_traces (Timestamp, TraceId, SpanId, SpanAttributes, ResourceAttributes) \
             SELECT {time}, toString(number), toString(number), {map}, {map}"
        ),
        format!(
            "otel_logs (Timestamp, LogAttributes, ResourceAttributes) SELECT {time}, {map}, {map}"
        ),
        format!(
            "otel_metrics_gauge (MetricName, Attributes, ResourceAttributes, StartTimeUnix, TimeUnix, Value) \
             SELECT 'queue.depth', {map}, {map}, {time}, {time}, number"
        ),
    ] {
        admin
            .execute(&format!("INSERT INTO {db}.{insert} FROM numbers(4)"), &[])
            .await
            .unwrap();
    }
    for signal in ["traces", "logs", "metrics"] {
        let page = answer(&telemetry, at, listing(signal)).await;
        let fields = &page["result"]["fields"];
        for scope in ["attributes", "resource"] {
            let field = |name: &str| &fields[format!("{scope}.{name}")];
            assert_eq!(field("dup"), &json!(["one", "two"]), "{signal} {scope}");
            assert_eq!(field("a"), &json!(["first"]), "{signal} {scope}");
            assert_eq!(field("z"), &json!(["last"]), "{signal} {scope}");
            assert!(field("blank").is_null(), "{signal} {scope}");
        }
    }
    // By trace, the row that repeats it is one trace.
    let mut by_trace = listing("traces");
    by_trace["count"] = json!("traces");
    let page = answer(&telemetry, at, by_trace).await;
    let fields = &page["result"]["fields"];
    assert_eq!(fields["attributes.dup"], json!(["two", "one"]));

    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

/// A stored row: its trace, and its attributes and resource as pairs in their stored order.
struct Stored {
    trace: u64,
    attributes: Vec<(String, String)>,
    resource: Vec<(String, String)>,
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A listing's attribute and resource fields and the ones it cuts, two values to a field: each
/// repeat of a key reads the key's first value, and `private.` keys and blank values are left out.
fn listed(rows: &[Stored], by_trace: bool) -> (BTreeMap<String, Value>, BTreeSet<String>) {
    let mut counts: BTreeMap<String, BTreeMap<&str, (u64, BTreeSet<u64>)>> = BTreeMap::new();
    for row in rows {
        for (scope, map) in [("attributes", &row.attributes), ("resource", &row.resource)] {
            for (key, _) in map.iter().filter(|(key, _)| !key.starts_with("private.")) {
                let first = &map.iter().find(|(other, _)| other == key).unwrap().1;
                if !first.is_empty() {
                    let field = counts.entry(format!("{scope}.{key}")).or_default();
                    let value = field.entry(first).or_default();
                    value.0 += 1;
                    value.1.insert(row.trace);
                }
            }
        }
    }
    let (mut fields, mut cut) = (BTreeMap::new(), BTreeSet::new());
    for (name, values) in counts {
        let mut top: Vec<(u64, &str)> = values
            .into_iter()
            .map(|(value, (rows, traces))| {
                (if by_trace { traces.len() as u64 } else { rows }, value)
            })
            .collect();
        top.sort_by_key(|(count, value)| (std::cmp::Reverse(*count), *value));
        if top.len() > 2 {
            cut.insert(name.clone());
        }
        let top: Vec<&str> = top.iter().take(2).map(|(_, value)| *value).collect();
        fields.insert(name, json!(top));
    }
    (fields, cut)
}

/// Rows of two typed definitions, one of 108 fields and one of the rest of a total, beside
/// OpenTelemetry rows that repeat a key. Past 64 KiB a statement passes the fields' places as lists,
/// and lists the same. The text that reads a repeated key counts too: when it looked each key up in
/// the map, spans took lists from 175 fields and logs from 181, not 166 and 175.
#[tokio::test]
#[ignore]
async fn a_listing_reads_the_same_once_its_statement_passes_fields_as_lists() {
    for (total, spans_take_lists, events_take_lists) in
        [(160, false, false), (170, true, false), (178, true, true)]
    {
        let db = format!("struct_api_fields_switch_{total}");
        let (admin, _, at, time) = database(&db).await;
        let mut encodings = Vec::new();
        let mut rows: Vec<Stored> = Vec::new();
        // By row the values rank x, y, z; by trace y, z, x.
        let ranked = |n: u64| match n {
            0..6 => ("x", 1),
            6..10 => ("y", n),
            _ => ("z", n),
        };
        for (which, name, width) in [(0, "typed", 108), (2, "other", total - 108)] {
            let names: Vec<String> = (0..width)
                .map(|i| match i {
                    1 => format!("private.{name}"),
                    _ => format!("{name}.f{i:03}"),
                })
                .collect();
            let fields: Vec<(String, &str)> = names.iter().map(|n| (n.clone(), "string")).collect();
            let (span_id, span) = encoding_id(which + 1);
            let (event_id, event) = encoding_id(which + 2);
            let (mut spans, mut events) = (Vec::new(), Vec::new());
            for n in 0..12 {
                let (value, trace) = ranked(n);
                let texts: Vec<String> = (0..width)
                    .map(|i| match i % 4 {
                        0 => value.to_string(),
                        1 => format!("same-{i}"),
                        2 => String::new(),
                        _ => format!("own-{n:02}"),
                    })
                    .collect();
                // The third field was missing where the first row was captured.
                let specs: Vec<Spec> = texts
                    .iter()
                    .enumerate()
                    .map(|(i, text)| Spec {
                        kind: "string",
                        text: text.clone(),
                        state: u8::from(n == 0 && i == 2),
                    })
                    .collect();
                let slots = slot_values(&specs);
                spans.push(format!(
                    "('typed', {span}, {span}, 7, 1, {time}, 1000000, unhex('{trace:032x}'), \
                     unhex('{:016x}'), {slots})",
                    span + n
                ));
                events.push(format!(
                    "('typed', {event}, {event}, 7, {time}, unhex('{trace:032x}'), {n}, {slots})"
                ));
                rows.push(Stored {
                    trace,
                    attributes: names.iter().cloned().zip(texts).collect(),
                    resource: pairs(&[("typed.host", "host"), ("private.owner", "secret-owner")]),
                });
            }
            for statement in [
                format!(
                    "INSERT INTO {db}.observation_bindings SELECT id, id, 'row', '', 1, NULL, NULL, \
                     NULL, now() FROM (SELECT arrayJoin([{span}, {event}]) AS id)"
                ),
                format!(
                    "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
                     SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
                    catalog_row(span, &fields, -1)
                ),
                format!(
                    "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, \
                     ResourceId, Contributions, Timestamp, Duration, TraceId, SpanId, {SLOT_COLUMNS}) \
                     VALUES {}",
                    spans.join(", ")
                ),
                format!(
                    "INSERT INTO {db}.observation_events (ServiceName, EncodingId, BindingId, \
                     ResourceId, Timestamp, BatchSeed, Position, {SLOT_COLUMNS}) VALUES {}",
                    events.join(", ")
                ),
            ] {
                admin.execute(&statement, &[]).await.unwrap();
            }
            let of: Vec<Value> = names
                .iter()
                .map(|name| json!({"name": name, "type": "string"}))
                .collect();
            let definition = |kind: &str, more: Value| {
                let mut definition = json!({
                    "kind": kind, "version": 1, "static": [], "fields": of,
                    "definition_id": format!("def_{name}_{kind}"),
                    "output_id": format!("out_{name}_{kind}")
                });
                let object = definition.as_object_mut().unwrap();
                object.extend(more.as_object().unwrap().clone());
                definition.to_string()
            };
            let named = json!({"span_name": {"literal": "typed request"}, "span_kind": "internal"});
            encodings.push((span_id, definition("span", named)));
            let named = json!({"event_name": "typed.event", "severity": "info"});
            encodings.push((event_id, definition("event", named)));
        }

        let repeats = [
            ("dup", "first"),
            ("typed.f000", "z"),
            ("dup", "second"),
            ("private.key", "secret-key"),
            ("blank", ""),
            ("dup", "third"),
        ];
        let once = [("dup", "second"), ("typed.f000", "z")];
        let resource = [
            ("host.name", "one"),
            ("private.host", "secret-host"),
            ("host.name", "two"),
            ("blank", ""),
        ];
        let map = |of: &[(&str, &str)]| {
            let of: Vec<String> = of.iter().map(|(k, v)| format!("'{k}', '{v}'")).collect();
            format!("map({})", of.join(", "))
        };
        for (n, attributes) in [&repeats[..], &once[..], &once[..]].into_iter().enumerate() {
            let trace = 20 + n as u64;
            let (stored, held) = (map(attributes), map(&resource));
            for insert in [
                format!(
                    "otel_traces (Timestamp, TraceId, SpanId, SpanAttributes, ResourceAttributes) \
                     SELECT {time}, '{trace:032x}', '{trace:016x}', {stored}, {held}"
                ),
                format!(
                    "otel_logs (Timestamp, LogAttributes, ResourceAttributes) \
                     SELECT {time}, {stored}, {held}"
                ),
            ] {
                let insert = format!("INSERT INTO {db}.{insert}");
                admin.execute(&insert, &[]).await.unwrap();
            }
            rows.push(Stored {
                trace,
                attributes: pairs(attributes),
                resource: pairs(&resource),
            });
        }
        admin
            .execute(
                &format!(
                    "INSERT INTO {db}.observation_resources VALUES (7, '', map('typed.host', 'host', \
                     'private.owner', 'secret-owner'), '', '', '', map(), now())"
                ),
                &[],
            )
            .await
            .unwrap();

        let scope = ReadScope {
            hidden: vec!["private.".into()],
            ..ReadScope::single(&db)
        };
        let reader = ClickHouseTelemetry::scoped(admin.clone(), scope, Vec::new()).unwrap();
        let telemetry = Telemetry::new(Arc::new(reader))
            .with_encodings(Arc::new(StoredEncodings::new(1, encodings)));
        let now = "SELECT toString(now64(6)) AS at";
        let since: Vec<Value> = admin.rows(now, &[]).await.unwrap();
        let since = since[0]["at"].as_str().unwrap();
        for (signal, by_trace) in [("traces", false), ("traces", true), ("logs", false)] {
            let mut document = listing(signal);
            document["queries"][0]["limit"] = json!(2);
            if by_trace {
                document["count"] = json!("traces");
            }
            let page = answer(&telemetry, at, document).await;
            let (mut fields, cut) = listed(&rows, by_trace);
            // What typed rows say of their capture. Two of these are listed without their values.
            for (name, values) in [
                ("field_states", json!([])),
                ("metadata_version", json!(["1"])),
                ("refs", json!([])),
            ] {
                fields.insert(format!("attributes.struct.capture.{name}"), values);
            }
            if signal == "traces" {
                let name = "attributes.struct.capture.completion".to_string();
                fields.insert(name, json!(["complete"]));
            }
            // An event's own ID is made from its place in its batch.
            let of_maps = |name: &str| {
                (name.starts_with("attributes.") || name.starts_with("resource."))
                    && name != "attributes.log.record.uid"
            };
            let found: BTreeMap<String, Value> = page["result"]["fields"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(name, _)| of_maps(name))
                .map(|(name, values)| (name.clone(), values.clone()))
                .collect();
            let case = format!("{total} fields, {signal}, by trace: {by_trace}");
            assert_eq!(found, fields, "{case}");
            let found: BTreeSet<String> = page["result"]["truncatedFields"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_string())
                .filter(|name| of_maps(name))
                .collect();
            assert_eq!(found, cut, "{case}");
        }

        admin.execute("SYSTEM FLUSH LOGS", &[]).await.unwrap();
        let sent: Vec<Value> = admin
            .rows(
                &format!(
                    "SELECT position(query, 'arraySlice(') > 0 AS lists, length(query) AS bytes \
                     FROM system.query_log WHERE type = 'QueryFinish' AND has(databases, '{db}') \
                     AND position(query, 'arrayUniq(mapKeys(') > 0 \
                     AND startsWith(query, 'SELECT k, v') \
                     AND event_time_microseconds >= '{since}' \
                     ORDER BY event_time_microseconds"
                ),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(sent.len(), 3, "{total} fields: {sent:?}");
        for (statement, lists) in
            sent.iter()
                .zip([spans_take_lists, spans_take_lists, events_take_lists])
        {
            assert_eq!(
                statement["lists"],
                json!(u8::from(lists)),
                "{total} fields: {sent:?}"
            );
        }
        let drop = format!("DROP DATABASE {db} SYNC");
        admin.execute(&drop, &[]).await.unwrap();
    }
}
