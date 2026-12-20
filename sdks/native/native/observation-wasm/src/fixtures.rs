//! Definition records for Node, built with the real SIL compiler, for this crate's tests and the
//! Node harness (`examples/node_fixtures.rs` writes them for it).
//!
//! Each is compiled for runtime `node`, so its artifact's `requirements.runtime` is `"node"`, which
//! is what the core checks, and its target is a Node module (package name and path in the package).
#![forbid(unsafe_code)]

use serde_json::{json, Map, Value as Json};
use struct_observation_codec::{EncodingDefinition, MetricDefinition};
use struct_observation_core::span_encoding::SpanEncoding;

/// The module and symbol every fixture targets.
pub const MODULE: &str = "@acme/agent/src/planner.ts";
pub const SYMBOL: &str = "Planner.prototype.run";

/// The fixtures' authored definitions: one at each point a Node guard reports.
pub fn definitions() -> Vec<(&'static str, Json)> {
    let target = json!({"module": MODULE, "symbol": SYMBOL});
    let mut all = point_definitions(&target);
    all.push(("obs_paired", paired_definition(&target)));
    all.push(("obs_spanned", spanned_definition(&target)));
    all
}

/// A pair with span and metric outputs: its span starts at enter with the saved limit, a return
/// adds the result's total to it and records a duration histogram and a call counter, and an
/// unwind adds the exception's type.
pub fn spanned_definition(target: &Json) -> Json {
    json!({
        "target": target,
        "start": {
            "at": {"event": "enter"},
            "capture": {"limit": {"read": "args['limit']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": {
            "name": "planner.run",
            "kind": "internal",
            "parent": "current",
            "attributes": {"planner.limit": {"field": "limit"}, "planner.kind": "node"},
        }},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {
                    "total": {"read": "result['total']", "type": "int"},
                    "took": {"read": "duration_s", "type": "float"},
                },
                "emit": {
                    "span_update": {
                        "target": "observation",
                        "attributes": {"planner.total": {"field": "total"}},
                    },
                    "metrics": [
                        {"type": "histogram", "name": "planner.run.duration", "unit": "s",
                         "value": {"field": "took"}, "attributes": {}},
                        {"type": "counter", "name": "planner.run.calls", "unit": "{call}",
                         "value": 1, "attributes": {}},
                    ],
                },
            },
            {
                "at": {"event": "unwind"},
                "capture": {"type": {"read": "exception.type", "type": "string"}},
                "emit": {"span_update": {
                    "target": "observation",
                    "attributes": {"error.type": {"field": "type"}},
                }},
            },
        ],
    })
}

/// A paired definition: its start saves `args['limit']` when the limit is positive, and its end
/// rules emit one event on return and one on unwind, with the saved value and the elapsed time.
pub fn paired_definition(target: &Json) -> Json {
    json!({
        "target": target,
        "start": {
            "at": {"event": "enter"},
            "capture": {"limit": {"read": "args['limit']", "type": "int"}},
            "when": {"gt": [{"field": "limit"}, 0]},
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {
                    "total": {"read": "result['total']", "type": "int"},
                    "kept": {"read": "start['limit']", "type": "int"},
                    "took": {"read": "duration_ns", "type": "int"},
                },
                "emit": {"event": {
                    "name": "planner.run.finished",
                    "severity": "info",
                    "attributes": {
                        "planner.total": {"field": "total"},
                        "planner.limit": {"field": "kept"},
                        "planner.duration_ns": {"field": "took"},
                    },
                }},
            },
            {
                "at": {"event": "unwind"},
                "capture": {
                    "type": {"read": "exception.type", "type": "string"},
                    "kept": {"read": "start['limit']", "type": "int"},
                },
                "emit": {"event": {
                    "name": "planner.run.aborted",
                    "severity": "warn",
                    "attributes": {
                        "error.type": {"field": "type"},
                        "planner.limit": {"field": "kept"},
                    },
                }},
            },
        ],
    })
}

/// One point definition at each point a Node guard reports.
fn point_definitions(target: &Json) -> Vec<(&'static str, Json)> {
    vec![
        (
            "obs_started",
            json!({
                "target": target,
                "at": {"event": "enter"},
                "capture": {
                    "limit": {"read": "args['limit']", "type": "int"},
                    "ratio": {"read": "args['limit']", "type": "float"},
                    "mode": {"read": "args['options']['mode']", "type": "string"},
                    "tag": {"read": "args['options']['tags']['primary']", "type": "string"},
                    "owner": {"read": "args['this'].name", "type": "string"},
                    "secret": {"read": "args['options']['secret']", "type": "string"},
                },
                "emit": {"event": {
                    "name": "planner.run.started",
                    "severity": "info",
                    "attributes": {
                        "planner.limit": {"field": "limit"},
                        "planner.ratio": {"field": "ratio"},
                        "planner.mode": {"field": "mode"},
                        "planner.tag": {"field": "tag"},
                        "planner.owner": {"field": "owner"},
                        "planner.secret": {"field": "secret"},
                        "planner.kind": "node",
                    },
                }},
            }),
        ),
        (
            "obs_result",
            json!({
                "target": target,
                "at": {"event": "return"},
                "capture": {
                    "total": {"read": "result['total']", "type": "int"},
                    "big": {"read": "result['big']", "type": "int"},
                    "done": {"read": "result['done']", "type": "bool"},
                    "note": {"read": "result['note']", "type": "string"},
                    "limit": {"read": "args['limit']", "type": "int"},
                },
                "emit": {"event": {
                    "name": "planner.run.result",
                    "severity": "info",
                    "attributes": {
                        "planner.total": {"field": "total"},
                        "planner.big": {"field": "big"},
                        "planner.done": {"field": "done"},
                        "planner.note": {"field": "note"},
                        "planner.limit": {"field": "limit"},
                    },
                }},
            }),
        ),
        (
            "obs_failed",
            json!({
                "target": target,
                "at": {"event": "unwind"},
                "capture": {
                    "type": {"read": "exception.type", "type": "string"},
                    "message": {"read": "exception.message", "type": "string"},
                    "stack": {"read": "exception.stacktrace", "type": "string"},
                    "cancelled": {"read": "exception.is_cancellation", "type": "bool"},
                },
                "emit": {"event": {
                    "name": "planner.run.failed",
                    "severity": "error",
                    "attributes": {
                        "error.type": {"field": "type"},
                        "error.message": {"field": "message"},
                        "error.stack": {"field": "stack"},
                        "error.cancelled": {"field": "cancelled"},
                    },
                }},
            }),
        ),
    ]
}

/// A point definition with two outputs, an event and a metric: a definition Node selects and
/// binds whole.
pub fn unsupported_definition() -> Json {
    json!({
        "target": {"module": MODULE, "symbol": SYMBOL},
        "at": {"event": "return"},
        "capture": {"total": {"read": "result['total']", "type": "int"}},
        "emit": {
            "event": {
                "name": "planner.run.counted",
                "severity": "info",
                "attributes": {"planner.total": {"field": "total"}},
            },
            "metrics": [{"type": "counter", "name": "planner.runs", "unit": "{run}", "value": 1}],
        },
    })
}

/// A definition record for Node: the compiled artifact for runtime `node`, and the server's
/// encoding of each of its outputs beside it.
pub fn record(definition: &Json) -> Result<Json, String> {
    let authored =
        sil_core::parse(definition.to_string().as_bytes()).map_err(|error| format!("{error:?}"))?;
    let compiled = sil_core::compile_definition(&authored, sil_core::Runtime::Node)
        .map_err(|error| format!("{error:?}"))?;
    let artifact = compiled
        .new_artifact()
        .map_err(|error| format!("{error:?}"))?
        .to_value()
        .to_json();
    let artifact: Json = serde_json::from_str(&artifact).map_err(|e| e.to_string())?;
    let mut encodings = Vec::new();
    for output in artifact
        .get("outputs")
        .and_then(Json::as_array)
        .ok_or("the artifact has no outputs")?
    {
        let path = output
            .get("action_path")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let id = output.get("output_id").cloned().unwrap_or_default();
        let encoding = encoding(&artifact, path).ok_or("an output this can't encode")?;
        let text = encoding.to_string();
        let encoding_id = match encoding.get("kind").and_then(Json::as_str) {
            Some("span") => SpanEncoding::from_json(text.as_bytes())
                .ok_or("an unreadable span encoding")?
                .encoding_id_hex(),
            Some("metric") => MetricDefinition::from_json(text.as_bytes())
                .map_err(|error| format!("{error:?}"))?
                .encoding_id_hex(),
            _ => EncodingDefinition::from_json(text.as_bytes())
                .map_err(|error| format!("{error:?}"))?
                .encoding_id_hex(),
        };
        encodings.push(json!({"output": id, "id": encoding_id, "definition": encoding}));
    }
    Ok(json!({
        "kind": "definition",
        "artifact": artifact,
        "encodings": encodings,
    }))
}

/// A drained batch read back with the codec, as ingest reads it: each event's name, Observation
/// and fields, given the definition records whose encodings its entries name. Integers are
/// strings, so JSON readers keep all 64 bits.
pub fn decode_batch(batch: &[u8], records: &[Json]) -> Result<Json, String> {
    use struct_observation_codec::format2::{
        decode_event, decode_metric_point, decode_span, parse, DecodedAggregate, RecordKind,
    };
    use struct_observation_codec::{FieldValue, Value};
    let items: Vec<String> = records
        .iter()
        .filter_map(|record| record.get("encodings")?.as_array().cloned())
        .flatten()
        .filter_map(|item| Some(item.get("definition")?.to_string()))
        .collect();
    let known: Vec<EncodingDefinition> = items
        .iter()
        .filter_map(|text| EncodingDefinition::from_json(text.as_bytes()).ok())
        .collect();
    let spans: Vec<SpanEncoding> = items
        .iter()
        .filter_map(|text| SpanEncoding::from_json(text.as_bytes()))
        .collect();
    let metrics: Vec<MetricDefinition> = items
        .iter()
        .filter_map(|text| MetricDefinition::from_json(text.as_bytes()).ok())
        .collect();
    let value_json = |value: &FieldValue<'_>| match value {
        FieldValue::Value(Value::Int(number)) => json!({"int": number.to_string()}),
        FieldValue::Value(Value::Float(number)) => json!({"float": number}),
        FieldValue::Value(Value::Bool(flag)) => json!({"bool": flag}),
        FieldValue::Value(Value::Str(text)) => json!({"string": text}),
        FieldValue::Unusable(state) => json!({"state": state.as_str()}),
        FieldValue::Truncated(text) => json!({"truncated": text}),
    };
    let batch = parse(batch).map_err(|error| format!("{error:?}"))?;
    let entry = |slot: u64| {
        usize::try_from(slot)
            .ok()
            .and_then(|slot| batch.entries.get(slot))
            .ok_or("no such entry")
    };
    let mut events = Vec::new();
    let mut span_records = Vec::new();
    let mut points = Vec::new();
    for frame in &batch.records {
        if frame.kind == RecordKind::Span {
            let span = decode_span(&batch, frame.body).map_err(|error| format!("{error:?}"))?;
            let mut contributions = Vec::new();
            for contribution in &span.contributions {
                let id = entry(contribution.slot)?.encoding_id;
                let encoding = spans
                    .iter()
                    .find(|known| known.encoding_id() == id)
                    .ok_or("a span entry no record encodes")?;
                let fields: Map<String, Json> = encoding
                    .fields()
                    .iter()
                    .zip(&contribution.fields)
                    .map(|((name, _), value)| (name.clone(), value_json(value)))
                    .collect();
                contributions.push(json!({"output": encoding.output_id(), "fields": fields}));
            }
            span_records.push(json!({
                "trace_id": hex(&span.trace_id),
                "span_id": hex(&span.span_id),
                "parent_span_id": span.parent_span_id.map(|id| hex(&id)),
                "completion": format!("{:?}", span.completion),
                "contributions": contributions,
                "flags": span.flags,
                "trace_state": span.trace_state,
                "status": {"code": format!("{:?}", span.status_code), "message": span.status_message},
                "links": span.links.iter().map(|link| json!({
                    "trace_id": hex(&link.trace_id),
                    "span_id": hex(&link.span_id),
                    "flags": link.flags,
                    "trace_state": link.trace_state,
                    "attributes": link.attributes.iter()
                        .map(|(key, value)| (key.to_owned(), json!(format!("{value:?}"))))
                        .collect::<Map<String, Json>>(),
                })).collect::<Vec<Json>>(),
            }));
            continue;
        }
        if frame.kind == RecordKind::MetricPoint {
            let point =
                decode_metric_point(&batch, frame.body).map_err(|error| format!("{error:?}"))?;
            let id = entry(point.slot)?.encoding_id;
            let metric = metrics
                .iter()
                .find(|known| known.encoding_id() == id)
                .ok_or("a metric entry no record encodes")?;
            let value = match &point.aggregate {
                DecodedAggregate::IntSum(value) => json!({"sum": value.to_string()}),
                DecodedAggregate::FloatSum(value) => json!({"sum": value}),
                DecodedAggregate::IntGauge(value) => json!({"gauge": value.to_string()}),
                DecodedAggregate::FloatGauge(value) => json!({"gauge": value}),
                DecodedAggregate::ExponentialHistogram(histogram) => {
                    json!({"count": histogram.count, "sum": histogram.sum})
                }
            };
            let attributes: Vec<Json> = point.attributes.iter().map(value_json).collect();
            points.push(json!({
                "metric": metric.name(),
                "encoding_id": hex(&id),
                "attributes": attributes,
                "start_ns": point.start_time_unix_nano.to_string(),
                "time_ns": point.time_unix_nano.to_string(),
                "overflow": point.overflow,
                "value": value,
            }));
            continue;
        }
        if frame.kind != RecordKind::Event {
            return Err("a record of an unknown kind".into());
        }
        let event = decode_event(&batch, frame.body).map_err(|error| format!("{error:?}"))?;
        let entry = usize::try_from(event.slot)
            .ok()
            .and_then(|slot| batch.entries.get(slot))
            .ok_or("no such entry")?;
        let definition = known
            .iter()
            .find(|known| known.encoding_id() == entry.encoding_id)
            .ok_or("an entry no record encodes")?;
        let mut fields = Map::new();
        for ((name, _), value) in definition.fields().iter().zip(&event.fields) {
            let value = match value {
                FieldValue::Value(Value::Int(number)) => json!({"int": number.to_string()}),
                FieldValue::Value(Value::Float(number)) => json!({"float": number}),
                FieldValue::Value(Value::Bool(flag)) => json!({"bool": flag}),
                FieldValue::Value(Value::Str(text)) => json!({"string": text}),
                FieldValue::Unusable(state) => json!({"state": state.as_str()}),
                FieldValue::Truncated(text) => json!({"truncated": text}),
            };
            fields.insert(name.clone(), value);
        }
        events.push(json!({
            "event": definition.event_name(),
            "observation": entry.binding.observation_id,
            "overlay": entry.binding.overlay_id,
            "publication_revision": entry.binding.publication_revision,
            "definition": definition.definition_id(),
            "time_unix_nano": event.time_unix_nano.to_string(),
            "trace_id": event.trace.map(|trace| hex(&trace.trace_id)),
            "span_id": event.trace.map(|trace| hex(&trace.span_id)),
            "enclosing_span_id": event.enclosing_span_id.map(|id| hex(&id)),
            "flags": event.trace.map(|trace| trace.flags),
            "fields": fields,
        }));
    }
    let counters: Vec<Json> = batch
        .header
        .refusal_counters()
        .map(|counter| {
            json!({
                "encoding_id": hex(&counter.encoding_id),
                "epoch": counter.epoch,
                "reason": counter.reason,
                "count": counter.count,
            })
        })
        .collect();
    let reasons: Map<String, Json> = batch
        .header
        .refusal_reasons()
        .map(|(reason, count)| (reason.to_owned(), json!(count)))
        .collect();
    Ok(json!({
        "counters": counters,
        "reasons": reasons,
        "stream_id": hex(&batch.header.stream_id),
        "sequence": batch.header.sequence.to_string(),
        "events": events,
        "spans": span_records,
        "metrics": points,
    }))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The encoding the server derives for the artifact output at `path`: its captured
/// attributes as fields, its literal attributes as statics.
fn encoding(artifact: &Json, path: &str) -> Option<Json> {
    let definition = artifact.get("definition")?;
    let (prefix, output) = path.split_once("/emit/")?;
    let phase = match prefix {
        "" => definition,
        prefix => definition
            .get("on")?
            .get(prefix.strip_prefix("/on/")?.parse::<usize>().ok()?)?,
    };
    // A pair's own `emit` reads what its start captured; its end rules read their own
    // captures, then the start's.
    let mut captures = Map::new();
    for source in [
        phase.get("capture"),
        definition
            .get("start")
            .and_then(|start| start.get("capture")),
    ] {
        for (name, value) in source.and_then(Json::as_object).into_iter().flatten() {
            captures
                .entry(name.clone())
                .or_insert_with(|| value.clone());
        }
    }
    let captures = &captures;
    let emit = phase.get("emit")?;
    let output_id = artifact
        .get("outputs")?
        .as_array()?
        .iter()
        .find(|item| item.get("action_path").and_then(Json::as_str) == Some(path))?
        .get("output_id")?;
    let (spec, kind) = if output == "event" {
        (emit.get("event")?, "event")
    } else if output == "span" {
        (emit.get("span")?, "span")
    } else if output == "span_update" {
        (emit.get("span_update")?, "span_update")
    } else {
        let index: usize = output.strip_prefix("metrics/")?.parse().ok()?;
        (emit.get("metrics")?.get(index)?, "metric")
    };
    let (mut fields, statics) = attributes(spec, captures)?;
    Some(match kind {
        "event" => json!({
            "version": 1,
            "kind": "event",
            "definition_id": artifact.get("definition_id")?,
            "output_id": output_id,
            "event_name": spec.get("name")?,
            "severity": spec.get("severity")?.as_str()?.to_uppercase(),
            "fields": fields,
            "static": statics,
        }),
        "span" | "span_update" => {
            let name = match spec.get("name") {
                None | Some(Json::Null) => Json::Null,
                Some(Json::String(name)) => json!({"literal": name}),
                Some(_) => {
                    fields.insert(0, json!({"name": "struct.span.name", "type": "string"}));
                    json!({"field": "struct.span.name"})
                }
            };
            json!({
                "version": 1,
                "kind": "span",
                "definition_id": artifact.get("definition_id")?,
                "output_id": output_id,
                "span_kind": if kind == "span" { spec.get("kind")?.clone() } else { Json::Null },
                "span_name": name,
                "fields": fields,
                "static": statics,
            })
        }
        _ => {
            let instrument = spec.get("type")?.as_str()?;
            json!({
                "version": 1,
                "kind": "metric",
                "instrument": instrument,
                "name": spec.get("name")?,
                "unit": spec.get("unit")?,
                "monotonic": instrument == "counter",
                "temporality": if matches!(instrument, "counter" | "histogram") { "delta" } else { "cumulative" },
                "fields": fields,
                "static": statics,
            })
        }
    })
}

/// An output's attributes as an encoding names them: captured ones as fields (with their capture's
/// type), plain ones as statics.
fn attributes(spec: &Json, captures: &Map<String, Json>) -> Option<(Vec<Json>, Vec<Json>)> {
    let mut fields = Vec::new();
    let mut statics = Vec::new();
    let empty = Map::new();
    let attributes = match spec.get("attributes") {
        Some(value) => value.as_object()?,
        None => &empty,
    };
    for (name, value) in attributes {
        match value.get("field").and_then(Json::as_str) {
            Some(field) => {
                let ty = captures.get(field)?.get("type")?.as_str()?;
                fields.push(json!({"name": name, "type": ty}));
            }
            None => {
                let ty = match value {
                    Json::Bool(_) => "bool",
                    Json::String(_) => "string",
                    Json::Number(number) if number.is_i64() => "int",
                    Json::Number(_) => "float",
                    _ => return None,
                };
                statics.push(json!({"name": name, "type": ty, "value": value}));
            }
        }
    }
    Some((fields, statics))
}
