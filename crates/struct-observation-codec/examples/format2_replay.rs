//! A standalone run of format 2 the way the consumer will use it: encode a batch of every
//! record kind, damage one record, frame the batch, check each record alone, rebuild the good
//! events into capped OTLP requests read back with the real types, refuse a record that is too
//! large alone, send a string cut to the read limit and marked truncated, refuse the truncated
//! state where it is not allowed, and decode the refused record again from its own kept parts, as
//! a dead-letter replay would; then health records under the two built-in definitions, rebuilt
//! with the batch's stream ID and a severity from their reason; then metric points under stored
//! metric definitions and a built-in self-metric, checked against their instruments, the
//! overflow series and its malformed forms, and rebuilt into capped OTLP metrics requests read
//! back with the real types. `cargo run --example format2_replay`.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use prost::Message;
use struct_observation_codec::format2::{
    check_signature, decode_event, decode_metric_point, decode_span, health, is_format2, parse,
    parse_record_header, plan_logs, read_header, record_refs, write_logs, Aggregate,
    AttributeValue, BatchEncoder, BatchHeader, Completion, Contribution, Entry, EntryDefinition,
    Event, Liveness, LogInput, MetricPoint, RecordContext, RecordError, RecordKind, RefusalCounter,
    Refusals, Scope, Span, Standalone, StatusCode, Trailer,
};
use struct_observation_codec::{
    Binding, EncodingDefinition, FieldState, FieldValue, TraceContext, Value, ValueType,
};

const SMALL: &str = r#"{"version":1,"kind":"event","definition_id":"def_small","output_id":"out_small","event_name":"checkout.completed","severity":"INFO","fields":[{"name":"status","type":"int"},{"name":"region","type":"string"}],"static":[]}"#;
const LARGE: &str = r#"{"version":1,"kind":"event","definition_id":"def_large","output_id":"out_large","event_name":"report.rendered","severity":"WARN","fields":[{"name":"body","type":"string"}],"static":[]}"#;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn main() -> Result<()> {
    let small = EncodingDefinition::from_json(SMALL.as_bytes()).map_err(|e| e.0)?;
    let large = EncodingDefinition::from_json(LARGE.as_bytes()).map_err(|e| e.0)?;
    let binding = |observation_id| Binding {
        observation_id,
        overlay_id: None,
        publication_revision: 3,
        code_function_name: Some("checkout"),
        code_file_path: Some("/srv/app/views.py"),
        code_line_number: Some(42),
    };
    let args = [Value::Str("gunicorn"), Value::Str("app:wsgi")];
    let resource = [
        (
            "service.name",
            AttributeValue::Scalar(Value::Str("acme-api")),
        ),
        (
            "process.command_args",
            AttributeValue::Array {
                element: ValueType::String,
                values: &args,
            },
        ),
    ];
    let header = BatchHeader {
        stream_id: [1; 16],
        sequence: 7,
        seed: [2; 16],
        base_time_ns: 1_800_000_000_000_000_000,
        resource: &resource,
        resource_schema_url: "https://opentelemetry.io/schemas/1.37.0",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let mut encoder = BatchEncoder::new(&header).map_err(|e| format!("{e:?}"))?;
    let small_slot = encoder
        .add_event_definition(&small, &binding("obs_checkout"))
        .map_err(|e| format!("{e:?}"))?;
    let large_slot = encoder
        .add_event_definition(&large, &binding("obs_report"))
        .map_err(|e| format!("{e:?}"))?;
    let span_slot = encoder
        .add_entry(
            &EntryDefinition {
                encoding_id: [0x51; 32],
                kind: RecordKind::Span,
                signature: &[ValueType::Int],
            },
            &binding("obs_span"),
        )
        .map_err(|e| format!("{e:?}"))?;
    let metric_slot = encoder
        .add_entry(
            &EntryDefinition {
                encoding_id: [0x6d; 32],
                kind: RecordKind::MetricPoint,
                signature: &[ValueType::String],
            },
            &binding("obs_metric"),
        )
        .map_err(|e| format!("{e:?}"))?;
    let trace = TraceContext {
        trace_id: [0xab; 16],
        span_id: [1, 2, 3, 4, 5, 6, 7, 8],
        flags: 1,
    };
    let big = "x".repeat(4_000);
    let events = [
        (
            small_slot,
            Some([0x0e; 8]),
            vec![
                FieldValue::Value(Value::Int(200)),
                FieldValue::Value(Value::Str("eu")),
            ],
        ),
        (
            small_slot,
            None,
            vec![
                FieldValue::Value(Value::Int(500)),
                FieldValue::Unusable(FieldState::Redacted),
            ],
        ),
        (large_slot, None, vec![FieldValue::Value(Value::Str(&big))]),
        (
            small_slot,
            None,
            vec![
                FieldValue::Value(Value::Int(201)),
                FieldValue::Unusable(FieldState::InvalidString),
            ],
        ),
        // A string over the read limit, sent as the start that fits and marked truncated.
        (
            small_slot,
            None,
            vec![
                FieldValue::Value(Value::Int(504)),
                FieldValue::Truncated(
                    "Traceback (most recent call last):\n  [3 earlier frames omitted]",
                ),
            ],
        ),
    ];
    for (slot, enclosing_span_id, fields) in &events {
        encoder
            .add_event(&Event {
                slot: *slot,
                time_unix_nano: header.base_time_ns + 1_000,
                trace: Some(trace),
                enclosing_span_id: *enclosing_span_id,
                fields,
            })
            .map_err(|e| format!("{e:?}"))?;
    }
    encoder
        .add_span(&Span {
            trace_id: trace.trace_id,
            span_id: [9; 8],
            parent_span_id: None,
            flags: 0x301,
            trace_state: "",
            start_unix_nano: header.base_time_ns,
            duration_ns: 1_000_000,
            status_code: StatusCode::Ok,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &[Contribution {
                slot: span_slot,
                completion: Completion::Ended,
                fields: &[FieldValue::Value(Value::Int(7))],
            }],
        })
        .map_err(|e| format!("{e:?}"))?;
    encoder
        .add_metric_point(&MetricPoint {
            slot: metric_slot,
            attributes: &[FieldValue::Value(Value::Str("GET"))],
            time_unix_nano: header.base_time_ns + 60_000_000_000,
            start_time_unix_nano: header.base_time_ns,
            flags: 0,
            new_series: true,
            overflow: false,
            aggregate: Aggregate::FloatSum(f64::INFINITY),
        })
        .map_err(|e| format!("{e:?}"))?;
    let counters = [RefusalCounter {
        encoding_id: small.encoding_id(),
        epoch: 2,
        reason: 0,
        count: 10,
    }];
    let mut bytes = encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(400_000_000),
                swap_age_ns: Some(31_000_000_000),
            },
            refusals: Refusals {
                reasons: &[("queue_full", 110)],
                counters: &counters,
            },
        })
        .map_err(|e| format!("{e:?}"))?;
    println!(
        "encoded batch: {} bytes, format 2: {}",
        bytes.len(),
        is_format2(&bytes)
    );

    // Damage the last value of the fourth event (index 3): it is refused alone, and the batch's
    // other events still rebuild. (The span and the metric point are refused too, for their own
    // reason: no stored definition of those kinds exists until those signals are built.)
    let fourth_end = {
        let batch = parse(&bytes)?;
        let body = batch.records[3].body;
        body.as_ptr() as usize - bytes.as_ptr() as usize + body.len()
    };
    bytes[fourth_end - 1] = 9; // an unknown field state
    let batch = parse(&bytes)?;
    println!(
        "framed: {} entries, {} traces, {} records ({:?})",
        batch.entries.len(),
        batch.traces.len(),
        batch.records.len(),
        batch
            .records
            .iter()
            .map(|r| r.kind.as_str())
            .collect::<Vec<_>>()
    );
    let header_read = read_header(&bytes)?;
    println!(
        "header: ages {:?}, reasons {:?}, counters {:?}",
        header_read.liveness,
        header_read.refusal_reasons().collect::<Vec<_>>(),
        header_read
            .refusal_counters()
            .map(|c| (c.epoch, c.reason, c.count))
            .collect::<Vec<_>>()
    );

    // Check each record alone, as the consumer does.
    let stored = |id: &[u8; 32]| {
        [&small, &large]
            .into_iter()
            .find(|d| d.encoding_id() == *id)
    };
    let mut accepted = Vec::new();
    let mut refused: Vec<(usize, &'static str)> = Vec::new();
    for frame in &batch.records {
        let outcome: std::result::Result<(), RecordError> = match frame.kind {
            RecordKind::Event => decode_event(&batch, frame.body).and_then(|event| {
                let entry = &batch.entries[event.slot as usize];
                let definition =
                    stored(&entry.encoding_id).ok_or(RecordError::SignatureMismatch)?;
                check_signature(entry, definition)?;
                accepted.push((frame.position, event, definition));
                Ok(())
            }),
            RecordKind::Span => decode_span(&batch, frame.body).and_then(|span| {
                let entry = batch
                    .entry(span.contributions[0].slot)
                    .ok_or(RecordError::SignatureMismatch)?;
                println!("  span flags read back: {:#x}", span.flags);
                stored(&entry.encoding_id).map_or(Err(RecordError::SignatureMismatch), |d| {
                    check_signature(entry, d)
                })
            }),
            RecordKind::MetricPoint => decode_metric_point(&batch, frame.body).and_then(|point| {
                println!("  metric aggregate read back: {:?}", point.aggregate);
                let entry = batch
                    .entry(point.slot)
                    .ok_or(RecordError::SignatureMismatch)?;
                stored(&entry.encoding_id).map_or(Err(RecordError::SignatureMismatch), |d| {
                    check_signature(entry, d)
                })
            }),
        };
        match outcome {
            Ok(()) => println!(
                "record {} ({}): accepted",
                frame.position,
                frame.kind.as_str()
            ),
            Err(error) => {
                println!(
                    "record {} ({}): refused, {error}",
                    frame.position,
                    frame.kind.as_str()
                );
                refused.push((frame.position, error.reason()));
            }
        }
    }

    // Rebuild under a cap that holds the small events but not the large one alone.
    let inputs: Vec<LogInput<'_, '_>> = accepted
        .iter()
        .map(|(position, event, definition)| LogInput {
            position: *position,
            event,
            entry: &batch.entries[event.slot as usize],
            definition,
        })
        .collect();
    let cap = 2_500;
    let plan = plan_logs(&batch.header, &inputs, cap)?;
    for input in plan.too_large() {
        println!(
            "record {}: refused, output_too_large at a {cap}-byte cap",
            inputs[input].position
        );
        refused.push((inputs[input].position, "output_too_large"));
    }
    for index in 0..plan.request_count() {
        let request = write_logs(&batch.header, &inputs, &plan, index)?;
        let decoded = ExportLogsServiceRequest::decode(request.as_slice())?;
        assert_eq!(
            decoded.encode_to_vec(),
            request,
            "prost writes the same bytes"
        );
        let resource_logs = &decoded.resource_logs[0];
        for record in &resource_logs.scope_logs[0].log_records {
            let attributes: Vec<String> = record
                .attributes
                .iter()
                .map(|kv| {
                    format!(
                        "{}={:?}",
                        kv.key,
                        kv.value.as_ref().and_then(|v| v.value.clone())
                    )
                })
                .collect();
            println!(
                "request {index} ({} bytes): {} trace {} {}",
                request.len(),
                record.event_name,
                hex(&record.trace_id),
                attributes.join(" ")
            );
        }
        let again = write_logs(&batch.header, &inputs, &plan, index)?;
        assert_eq!(again, request, "the same inputs write the same bytes");
    }

    // Each refused record, kept apart with what it names, decodes alone as in its batch.
    for (position, reason) in &refused {
        let frame = batch.records[*position];
        let refs = record_refs(&batch, frame.kind, frame.body);
        let alone = Standalone {
            header: parse_record_header(batch.header.record_header_bytes())?,
            entries: refs
                .slots
                .iter()
                .filter_map(|slot| {
                    Some((*slot, Entry::parse(batch.entry(*slot)?.as_bytes()).ok()?))
                })
                .collect(),
            traces: refs
                .trace_indexes
                .iter()
                .filter_map(|i| Some((*i, batch.trace(*i)?)))
                .collect(),
        };
        // Compare what each decode read, not just whether it succeeded.
        let body = frame.body;
        let (alone_read, batch_read) = match frame.kind {
            RecordKind::Event => (
                format!("{:?}", decode_event(&alone, body)),
                format!("{:?}", decode_event(&batch, body)),
            ),
            RecordKind::Span => (
                format!("{:?}", decode_span(&alone, body)),
                format!("{:?}", decode_span(&batch, body)),
            ),
            RecordKind::MetricPoint => (
                format!("{:?}", decode_metric_point(&alone, body)),
                format!("{:?}", decode_metric_point(&batch, body)),
            ),
        };
        assert_eq!(
            alone_read, batch_read,
            "a kept record reads as in its batch"
        );
        assert_eq!(alone.header.liveness, Liveness::default(), "no ages kept");
        println!(
            "dead letter {position} ({reason}): kept {} entries, {} traces, {} header bytes without ages; reads alone exactly as in its batch",
            alone.entries.len(),
            alone.traces.len(),
            batch.header.record_header_bytes().len(),
        );
    }

    // A plan is tied to its header: a copy with a changed field is refused.
    let mut changed = batch.header;
    changed.seed[0] ^= 1;
    let refused_write = write_logs(&changed, &inputs, &plan, 0);
    assert!(refused_write.is_err());
    println!("a copied header with another seed: {refused_write:?}");

    // A record that can never fit any batch is told apart from a full batch.
    let mut fresh = BatchEncoder::new(&header).map_err(|e| format!("{e:?}"))?;
    let slot = fresh
        .add_entry(
            &EntryDefinition {
                encoding_id: [0x51; 32],
                kind: RecordKind::Span,
                signature: &[ValueType::String],
            },
            &binding("obs_span"),
        )
        .map_err(|e| format!("{e:?}"))?;
    let long = "a".repeat(4_096);
    let field = [FieldValue::Value(Value::Str(&long))];
    let contributions: Vec<Contribution<'_>> = (0..256)
        .map(|_| Contribution {
            slot,
            completion: Completion::Ended,
            fields: &field,
        })
        .collect();
    let too_large = fresh.add_span(&Span {
        trace_id: trace.trace_id,
        span_id: [9; 8],
        parent_span_id: None,
        flags: 1,
        trace_state: "",
        start_unix_nano: header.base_time_ns,
        duration_ns: 1,
        status_code: StatusCode::Unset,
        status_message: "",
        completion: Completion::Ended,
        links: &[],
        contributions: &contributions,
    });
    assert!(fresh.is_empty());
    println!("a span of 256 contributions of 4 KiB each, in an empty batch: {too_large:?}");
    // The truncated event rebuilt as today's path writes it.
    let truncated_position = 4;
    let input = inputs
        .iter()
        .position(|input| input.position == truncated_position)
        .ok_or("the truncated event was not accepted")?;
    let request_index = (0..plan.request_count())
        .find(|index| plan.request_inputs(*index).any(|carried| carried == input))
        .ok_or("the truncated event is in no request")?;
    let request = ExportLogsServiceRequest::decode(
        write_logs(&batch.header, &inputs, &plan, request_index)?.as_slice(),
    )?;
    let uid = hex(&struct_observation_codec::event_id(
        &header.seed,
        truncated_position as u64,
    ));
    let record = request.resource_logs[0].scope_logs[0]
        .log_records
        .iter()
        .find(|record| {
            record.attributes.iter().any(|kv| {
                kv.key == "log.record.uid"
                    && kv.value.as_ref().and_then(|v| v.value.clone())
                        == Some(any_value::Value::StringValue(uid.clone()))
            })
        })
        .ok_or("the truncated event's record is missing")?;
    let attribute = |key: &str| {
        record
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref().and_then(|v| v.value.clone()))
    };
    assert_eq!(
        attribute("region"),
        Some(any_value::Value::StringValue(
            "Traceback (most recent call last):\n  [3 earlier frames omitted]".into()
        ))
    );
    assert_eq!(
        attribute("struct.capture.field_states"),
        Some(any_value::Value::StringValue(
            r#"{"region":"truncated"}"#.into()
        ))
    );
    println!(
        "truncated event {truncated_position}: region={:?} field_states={:?}",
        attribute("region"),
        attribute("struct.capture.field_states")
    );

    // The truncated state where it is not allowed: on an int field (a hand-made body), in a
    // span contribution and in a metric point attribute.
    let mut on_int = batch.records[0].body.to_vec();
    // The first event's body ends: int 200 (state, 2-byte value), then "eu" (state, length, 2 bytes).
    let int_state = on_int.len() - 4 - 3;
    on_int[int_state] = struct_observation_codec::TRUNCATED_STATE;
    let refused_int = decode_event(&batch, &on_int);
    assert_eq!(
        refused_int,
        Err(RecordError::ValueTypeMismatch(
            "a truncated value is not a string"
        ))
    );
    println!("state 8 on an int field: {refused_int:?}");
    let refused_span = fresh.add_span(&Span {
        trace_id: trace.trace_id,
        span_id: [9; 8],
        parent_span_id: None,
        flags: 1,
        trace_state: "",
        start_unix_nano: header.base_time_ns,
        duration_ns: 1,
        status_code: StatusCode::Unset,
        status_message: "",
        completion: Completion::Ended,
        links: &[],
        contributions: &[Contribution {
            slot,
            completion: Completion::Ended,
            fields: &[FieldValue::Truncated("cut")],
        }],
    });
    println!("a truncated span contribution (accepted, as events): {refused_span:?}");
    let mut metric = BatchEncoder::new(&header).map_err(|e| format!("{e:?}"))?;
    let metric_slot = metric
        .add_entry(
            &EntryDefinition {
                encoding_id: [0x6d; 32],
                kind: RecordKind::MetricPoint,
                signature: &[ValueType::String],
            },
            &binding("obs_metric"),
        )
        .map_err(|e| format!("{e:?}"))?;
    let refused_metric = metric.add_metric_point(&MetricPoint {
        slot: metric_slot,
        attributes: &[FieldValue::Truncated("GE")],
        time_unix_nano: header.base_time_ns,
        start_time_unix_nano: header.base_time_ns,
        flags: 0,
        new_series: false,
        overflow: false,
        aggregate: Aggregate::IntSum(1),
    });
    println!("a truncated metric attribute: {refused_metric:?}");
    assert!(refused_span.is_ok() && refused_metric.is_err());
    health_records(&header)?;
    metric_points(&header)
}

/// Observation health under the two built-in definitions: encoded with no stored definition,
/// framed, checked against the built-ins, rebuilt and read back with the real OTLP types.
fn health_records(header: &BatchHeader<'_>) -> Result<()> {
    let mut encoder = BatchEncoder::new(header).map_err(|e| format!("{e:?}"))?;
    let condition = encoder
        .add_event_definition(health::condition(), &health::BINDING)
        .map_err(|e| format!("{e:?}"))?;
    let id = encoder
        .add_event_definition(health::representative_id(), &health::BINDING)
        .map_err(|e| format!("{e:?}"))?;
    let text = |text: &'static str| FieldValue::Value(Value::Str(text));
    let int = |number: i64| FieldValue::Value(Value::Int(number));
    let records: [(u64, Vec<FieldValue<'static>>); 5] = [
        (
            condition,
            vec![
                text("obs_checkout"),
                text("bind:obs_checkout"),
                text("incompatible"),
                text("parameter_not_found"),
                int(7),
                int(0),
            ],
        ),
        (
            id,
            vec![text("bind:obs_checkout"), int(7), text("obs_checkout")],
        ),
        (
            condition,
            vec![
                text(""),
                text("configuration"),
                text("configuration_forbidden"),
                text("http_403"),
                int(8),
                int(3),
            ],
        ),
        (
            condition,
            vec![
                text("obs_checkout"),
                text("bind:obs_checkout"),
                text("recovered"),
                text(""),
                int(9),
                int(0),
            ],
        ),
        (
            condition,
            vec![
                text("obs_report"),
                text("bind:obs_report"),
                text("stopped"),
                text(""),
                int(10),
                int(0),
            ],
        ),
    ];
    for (slot, fields) in &records {
        encoder
            .add_event(&Event {
                slot: *slot,
                time_unix_nano: header.base_time_ns,
                trace: None,
                enclosing_span_id: None,
                fields,
            })
            .map_err(|e| format!("{e:?}"))?;
    }
    let bytes = encoder
        .finish(&Trailer::default())
        .map_err(|e| format!("{e:?}"))?;
    let batch = parse(&bytes).map_err(|e| format!("{e:?}"))?;
    let decoded: Vec<_> = batch
        .records
        .iter()
        .map(|frame| decode_event(&batch, frame.body).map(|event| (frame.position, event)))
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| format!("{e:?}"))?;
    let mut inputs = Vec::new();
    for (position, event) in &decoded {
        let entry = &batch.entries[event.slot as usize];
        let definition = health::builtin(&entry.encoding_id).ok_or("not a built-in")?;
        check_signature(entry, definition).map_err(|e| format!("{e:?}"))?;
        inputs.push(LogInput {
            position: *position,
            event,
            entry,
            definition,
        });
    }
    let plan = plan_logs(&batch.header, &inputs, 16 << 20).map_err(|e| format!("{e:?}"))?;
    let request = write_logs(&batch.header, &inputs, &plan, 0).map_err(|e| format!("{e:?}"))?;
    let request = ExportLogsServiceRequest::decode(request.as_slice())?;
    println!(
        "health: {} records, {} bytes as sent, stream {}",
        records.len(),
        bytes.len(),
        hex(&header.stream_id)
    );
    for log in request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
    {
        let attributes: Vec<String> = log
            .attributes
            .iter()
            .map(|kv| {
                let value = match kv.value.as_ref().and_then(|value| value.value.as_ref()) {
                    Some(any_value::Value::StringValue(text)) => format!("{text:?}"),
                    Some(any_value::Value::IntValue(number)) => number.to_string(),
                    other => format!("{other:?}"),
                };
                format!(
                    "{}={value}",
                    kv.key.trim_start_matches("struct.observations.")
                )
            })
            .collect();
        println!(
            "  {} {}: {}",
            log.severity_text,
            log.event_name,
            attributes.join(" ")
        );
    }
    Ok(())
}

const COUNTER: &str = r#"{"version":1,"kind":"metric","instrument":"counter","name":"refunds.settled","unit":"{refund}","temporality":"delta","monotonic":true,"fields":[{"name":"route","type":"string"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;
const GAUGE: &str = r#"{"version":1,"kind":"metric","instrument":"gauge","name":"pool.load","unit":"1","temporality":"cumulative","monotonic":false,"fields":[],"static":[]}"#;

/// Metric points: stored definitions parsed, a batch encoded and framed, each point checked
/// against its instrument, the overflow series and its malformed forms, and the accepted points
/// rebuilt into OTLP metrics requests, uncapped and under a small cap.
fn metric_points(header: &BatchHeader<'_>) -> Result<()> {
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::metrics::v1::metric;
    use struct_observation_codec::format2::{
        check_metric_signature, check_point, metrics, plan_metrics, write_metrics, Buckets,
        ExponentialHistogram, MetricInput,
    };
    use struct_observation_codec::{Definition, MetricDefinition};

    let histogram_json = r#"{"version":1,"kind":"metric","instrument":"histogram","name":"checkout.duration","unit":"ms","temporality":"delta","monotonic":false,"fields":[{"name":"route","type":"string"}],"static":[]}"#;
    let parse_metric = |json: &str| -> Result<MetricDefinition> {
        match Definition::from_json(json.as_bytes()).map_err(|e| e.0)? {
            Definition::Metric(definition) => Ok(definition),
            Definition::Event(_) | Definition::Span(_) => Err("not a metric".into()),
        }
    };
    let counter = parse_metric(COUNTER)?;
    let gauge = parse_metric(GAUGE)?;
    let histogram = parse_metric(histogram_json)?;
    let refused = metrics::named("struct.capture.refused").ok_or("a built-in")?;
    println!(
        "metric definitions: counter {}, gauge {}, exponential histogram {}, built-in {}",
        &counter.encoding_id_hex()[..12],
        &gauge.encoding_id_hex()[..12],
        &histogram.encoding_id_hex()[..12],
        &refused.encoding_id_hex()[..12],
    );

    let mut encoder = BatchEncoder::new(header)?;
    let c = encoder.add_metric_definition(&counter, &health::BINDING)?;
    let g = encoder.add_metric_definition(&gauge, &health::BINDING)?;
    let h = encoder.add_metric_definition(&histogram, &health::BINDING)?;
    let r = encoder.add_metric_definition(refused, &health::BINDING)?;
    let get = [FieldValue::Value(Value::Str("GET"))];
    let missing = [FieldValue::Unusable(FieldState::Missing)];
    let null = [FieldValue::Unusable(FieldState::Null)];
    let positive = [1u64, 0, 0, 2];
    let point = |slot, attributes, aggregate| MetricPoint {
        slot,
        attributes,
        time_unix_nano: header.base_time_ns + 60_000_000_000,
        start_time_unix_nano: header.base_time_ns,
        flags: 0,
        new_series: false,
        overflow: false,
        aggregate,
    };
    let overflow_with_value = encoder.add_metric_point(&MetricPoint {
        overflow: true,
        ..point(c, &get[..], Aggregate::IntSum(1))
    });
    println!("an overflow point with an attribute value, at the encoder: {overflow_with_value:?}");
    for point in [
        point(c, &get[..], Aggregate::IntSum(5)),
        MetricPoint {
            overflow: true,
            ..point(c, &missing[..], Aggregate::IntSum(9))
        },
        point(c, &get[..], Aggregate::IntSum(-1)),
        point(g, &[][..], Aggregate::FloatGauge(0.75)),
        point(
            h,
            &get[..],
            Aggregate::ExponentialHistogram(ExponentialHistogram {
                count: 4,
                sum: f64::NAN,
                min: Some(0.0),
                max: None,
                zero_count: 1,
                scale: 20,
                positive: Buckets {
                    offset: -7,
                    counts: &positive,
                },
                negative: Buckets::default(),
            }),
        ),
        // A sum under the histogram: not its instrument's aggregate.
        point(h, &get[..], Aggregate::IntSum(1)),
        point(r, &missing[..], Aggregate::IntSum(2)),
        point(c, &null[..], Aggregate::IntSum(1)),
    ] {
        encoder.add_metric_point(&point)?;
    }
    let bytes = encoder.finish(&Trailer::default())?;
    let batch = parse(&bytes)?;
    println!(
        "metric batch: {} records, {} bytes as sent",
        batch.records.len(),
        bytes.len()
    );
    let definition_of = |id: [u8; 32]| -> Option<&MetricDefinition> {
        [&counter, &gauge, &histogram, refused]
            .into_iter()
            .find(|d| d.encoding_id() == id)
    };
    let mut accepted = Vec::new();
    for (index, record) in batch.records.iter().enumerate() {
        // The last record, a point with a `null` attribute, stands in for the malformed
        // overflow forms below.
        if index == batch.records.len() - 1 {
            continue;
        }
        let point = decode_metric_point(&batch, record.body)?;
        let entry = &batch.entries[point.slot as usize];
        let definition = definition_of(entry.encoding_id).ok_or("a known definition")?;
        let checked = check_metric_signature(entry, definition)
            .and_then(|()| check_point(&point, definition));
        println!(
            "  point {index} ({}): {}",
            definition.name(),
            match checked {
                Ok(()) => "accepted".to_string(),
                Err(error) => format!("refused {}", error.reason()),
            }
        );
        if checked.is_ok() {
            let slot = point.slot as usize;
            accepted.push((point, slot, definition));
        }
    }
    // Malformed overflow points, as a receiver sees them: the series flags byte of the `GET`
    // point and of the `null` point set to overflow.
    for (name, record) in [
        ("an attribute value", &batch.records[0]),
        ("a null attribute", &batch.records[batch.records.len() - 1]),
    ] {
        let mut body = record.body.to_vec();
        let at = body.len() - 3;
        body[at] = 2;
        println!(
            "an overflow point carrying {name}, at the decoder: {:?}",
            decode_metric_point(&batch, &body).map(|_| ())
        );
    }

    let inputs: Vec<MetricInput<'_, '_>> = accepted
        .iter()
        .map(|(point, slot, definition)| MetricInput {
            point,
            entry: &batch.entries[*slot],
            definition,
        })
        .collect();
    let plan = plan_metrics(&batch.header, &inputs, 16 << 20)?;
    for index in 0..plan.request_count() {
        let request = write_metrics(&batch.header, &inputs, &plan, index)?;
        let decoded = ExportMetricsServiceRequest::decode(request.as_slice())?;
        assert_eq!(
            decoded.encode_to_vec(),
            request,
            "prost writes the same bytes"
        );
        assert_eq!(
            write_metrics(&batch.header, &inputs, &plan, index)?,
            request
        );
        println!(
            "metrics request {index}: {} bytes, the bytes prost writes, the same twice",
            request.len()
        );
        for resource in &decoded.resource_metrics {
            for scope in &resource.scope_metrics {
                for metric in &scope.metrics {
                    let (kind, detail) = match &metric.data {
                        Some(metric::Data::Sum(sum)) => (
                            "sum",
                            format!(
                                "temporality={} monotonic={} value={:?} start={} attrs={:?}",
                                sum.aggregation_temporality,
                                sum.is_monotonic,
                                sum.data_points[0].value,
                                sum.data_points[0].start_time_unix_nano,
                                attribute_names(&sum.data_points[0].attributes)
                            ),
                        ),
                        Some(metric::Data::Gauge(gauge)) => (
                            "gauge",
                            format!(
                                "value={:?} start={} attrs={:?}",
                                gauge.data_points[0].value,
                                gauge.data_points[0].start_time_unix_nano,
                                attribute_names(&gauge.data_points[0].attributes)
                            ),
                        ),
                        Some(metric::Data::ExponentialHistogram(data)) => {
                            let point = &data.data_points[0];
                            let side = |buckets: &Option<_>| {
                                match buckets {
                                Some(opentelemetry_proto::tonic::metrics::v1::exponential_histogram_data_point::Buckets { offset, bucket_counts }) => {
                                    format!("{offset}:{bucket_counts:?}")
                                }
                                None => "none".to_string(),
                            }
                            };
                            (
                                "exponential_histogram",
                                format!(
                                    "temporality={} count={} sum={:?} min={:?} max={:?} scale={} zero_count={} positive={} negative={} attrs={:?}",
                                    data.aggregation_temporality,
                                    point.count,
                                    point.sum,
                                    point.min,
                                    point.max,
                                    point.scale,
                                    point.zero_count,
                                    side(&point.positive),
                                    side(&point.negative),
                                    attribute_names(&point.attributes)
                                ),
                            )
                        }
                        other => return Err(format!("unexpected {other:?}").into()),
                    };
                    println!(
                        "  scope={:?} {kind} {} unit={:?} {detail}",
                        scope.scope.as_ref().map(|s| s.name.as_str()).unwrap_or(""),
                        metric.name,
                        metric.unit
                    );
                }
            }
        }
    }

    // Request cuts: the same points many times under a 700-byte cap, plus one point whose
    // rebuilt size alone is over it.
    let long = "r".repeat(3_000);
    let long_route = [FieldValue::Value(Value::Str(&long))];
    let mut encoder = BatchEncoder::new(header)?;
    let c = encoder.add_metric_definition(&counter, &health::BINDING)?;
    let r = encoder.add_metric_definition(refused, &health::BINDING)?;
    for index in 0..30i64 {
        if index % 3 == 0 {
            encoder.add_metric_point(&point(r, &missing[..], Aggregate::IntSum(index)))?;
        } else {
            encoder.add_metric_point(&point(c, &get[..], Aggregate::IntSum(index)))?;
        }
    }
    encoder.add_metric_point(&point(c, &long_route[..], Aggregate::IntSum(1)))?;
    let bytes = encoder.finish(&Trailer::default())?;
    let batch = parse(&bytes)?;
    let points: Vec<_> = batch
        .records
        .iter()
        .map(|record| decode_metric_point(&batch, record.body))
        .collect::<std::result::Result<_, _>>()?;
    let inputs: Vec<MetricInput<'_, '_>> = points
        .iter()
        .map(|point| {
            let entry = &batch.entries[point.slot as usize];
            MetricInput {
                point,
                entry,
                definition: if entry.encoding_id == counter.encoding_id() {
                    &counter
                } else {
                    refused
                },
            }
        })
        .collect();
    let cap = 700;
    let plan = plan_metrics(&batch.header, &inputs, cap)?;
    let sizes: Vec<usize> = (0..plan.request_count())
        .map(|index| write_metrics(&batch.header, &inputs, &plan, index).map(|r| r.len()))
        .collect::<std::result::Result<_, _>>()?;
    let carried: usize = (0..plan.request_count())
        .map(|index| plan.request_inputs(index).count())
        .sum();
    println!(
        "under a {cap}-byte cap: {} requests of {sizes:?} bytes carry {carried} of 31 points; too large alone: {:?}",
        plan.request_count(),
        plan.too_large().collect::<Vec<_>>()
    );
    println!(
        "a cap with no room for the resource and scope: {:?}",
        plan_metrics(&batch.header, &inputs, 64).map(|_| ())
    );
    Ok(())
}

fn attribute_names(attributes: &[opentelemetry_proto::tonic::common::v1::KeyValue]) -> Vec<String> {
    attributes
        .iter()
        .map(|kv| {
            let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(any_value::Value::StringValue(text)) => text.clone(),
                Some(any_value::Value::BoolValue(flag)) => flag.to_string(),
                other => format!("{other:?}"),
            };
            format!("{}={value}", kv.key)
        })
        .collect()
}
