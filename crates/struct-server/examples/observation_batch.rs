//! Build an all-native Observation batch from a published configuration, as an SDK does: read the
//! package `GET /api/observations/runtime/artifacts/{id}` answered, take each event encoding its
//! definitions carry, and encode `count` events of each, their fields given a value of their type.
//! The batch goes to standard output, ready for `POST /v1/observations/batches`.
//!
//! ```text
//! cargo run -p struct-server --example observation_batch -- \
//!     <package.gz> <service> <observation id> <publication revision> <count> [--unknown] [--health]
//!     [--receipt] [--malformed-receipt]
//! ```
//!
//! `--unknown` adds `count` events under an encoding the installation lacks: the package's first,
//! under another definition ID. The consumer dead-letters each as `unknown_definition`. `--health`
//! adds one record under the built-in health condition definition, and `--receipt` three records
//! under the built-in preview coverage receipt definition: counting, unavailable and a removed final
//! one. The consumer writes each as an OTLP log record. `--malformed-receipt` puts a receipt whose
//! `final` byte is no boolean before every other record; the consumer dead-letters it alone as
//! `value_type_mismatch`.
//!
//! The end-to-end proof, `tests/end_to_end.sh`, sends what it writes, and the image's acceptance
//! the batches with both.

use std::io::{Read, Write};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde_json::Value as Json;
use struct_observation_codec::format2::{
    health, parse, preview, AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals,
    Scope, Trailer,
};
use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, Value, ValueType};

/// What a batch holds besides the package's events.
#[derive(Default)]
struct Extras {
    unknown: bool,
    health: bool,
    receipt: bool,
    malformed_receipt: bool,
}

const USAGE: &str = "usage: observation_batch <package.gz> <service> <observation id> \
                     <publication revision> <count> [--unknown] [--health] [--receipt] \
                     [--malformed-receipt]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [package, service, observation, revision, count, options @ ..] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let mut extras = Extras::default();
    for option in options {
        match option.as_str() {
            "--unknown" => extras.unknown = true,
            "--health" => extras.health = true,
            "--receipt" => extras.receipt = true,
            "--malformed-receipt" => extras.malformed_receipt = true,
            _ => {
                eprintln!("observation_batch: {option:?} is not an option\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let batch = match build(package, service, observation, revision, count, &extras) {
        Ok(batch) => batch,
        Err(error) => {
            eprintln!("observation_batch: {error}");
            return ExitCode::FAILURE;
        }
    };
    match std::io::stdout().write_all(&batch) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("observation_batch: could not write the batch: {error}");
            ExitCode::FAILURE
        }
    }
}

fn build(
    package: &str,
    service: &str,
    observation: &str,
    revision: &str,
    count: &str,
    extras: &Extras,
) -> Result<Vec<u8>, String> {
    let revision: u64 = revision
        .parse()
        .map_err(|_| format!("{revision:?} is not a publication revision"))?;
    let count: usize = count
        .parse()
        .map_err(|_| format!("{count:?} is not a count"))?;
    let file = std::fs::File::open(package).map_err(|error| format!("{package}: {error}"))?;
    let mut text = String::new();
    GzDecoder::new(file)
        .read_to_string(&mut text)
        .map_err(|error| format!("{package} is not a gzipped package: {error}"))?;

    // One JSON record a line; a definition's record carries its outputs' encodings.
    let mut definitions = Vec::new();
    let mut first: Option<Json> = None;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let record: Json = serde_json::from_str(line).map_err(|error| error.to_string())?;
        if record["kind"] != "definition" {
            continue;
        }
        for item in record["encodings"].as_array().into_iter().flatten() {
            let definition = &item["definition"];
            if definition["kind"] != "event" {
                continue;
            }
            definitions.push(encoding(definition)?);
            first.get_or_insert_with(|| definition.clone());
        }
    }
    let Some(mut unknown) = first else {
        return Err(
            "the package carries no event encoding: publish a definition that emits an event"
                .into(),
        );
    };
    // The same encoding under a definition ID the server never minted: an encoding ID no
    // installation has.
    unknown["definition_id"] = Json::from("def_00000000000000000000000000000000");
    unknown["event_name"] = Json::from("checkout.unknown");
    let unknown = encoding(&unknown)?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    // A stream of its own each run, so a batch is never taken for one sent before.
    let stream_id = now.to_le_bytes();
    let now = now as u64;
    let resource = [("service.name", AttributeValue::Scalar(Value::Str(service)))];
    let header = BatchHeader {
        stream_id,
        sequence: 1,
        seed: stream_id,
        base_time_ns: now,
        resource: &resource,
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let binding = Binding {
        observation_id: observation,
        overlay_id: None,
        publication_revision: revision,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    };
    let mut encoder = BatchEncoder::new(&header).map_err(|error| format!("{error:?}"))?;
    let receipts = if extras.receipt || extras.malformed_receipt {
        encoder
            .add_event_definition(preview::receipt(), &health::BINDING)
            .map_err(|error| format!("{error:?}"))?
    } else {
        0
    };
    if extras.malformed_receipt {
        let fields = receipt("preview-proof-0", "counting", "", "", 0, false, now)?;
        add_receipt(&mut encoder, receipts, &fields, now)?;
    }
    for definition in &definitions {
        add_events(&mut encoder, definition, &binding, count, now)?;
    }
    if extras.unknown {
        add_events(&mut encoder, &unknown, &binding, count, now)?;
    }
    if extras.health {
        let slot = encoder
            .add_event_definition(health::condition(), &health::BINDING)
            .map_err(|error| format!("{error:?}"))?;
        let fields = [
            FieldValue::Value(Value::Str(observation)),
            FieldValue::Value(Value::Str("proof")),
            FieldValue::Value(Value::Str("proof")),
            FieldValue::Value(Value::Str("proof")),
            FieldValue::Value(Value::Int(1)),
            FieldValue::Value(Value::Int(0)),
        ];
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: now,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .map_err(|error| format!("{error:?}"))?;
    }
    if extras.receipt {
        for (preview_id, state, reason, code, matches, last) in [
            ("preview-proof-1", "counting", "", "", 0, false),
            (
                "preview-proof-2",
                "unavailable",
                "incompatible",
                "parameter_not_found",
                0,
                false,
            ),
            ("preview-proof-3", "removed", "ended", "", 100, true),
        ] {
            let fields = receipt(preview_id, state, reason, code, matches, last, now)?;
            add_receipt(&mut encoder, receipts, &fields, now)?;
        }
    }
    let mut bytes = encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .map_err(|error| format!("{error:?}"))?;
    if extras.malformed_receipt {
        // The first record is the malformed receipt: its last byte, the `final` flag, becomes 2,
        // which is no boolean. The batch still frames, so only that record is refused.
        let last = {
            let batch = parse(&bytes).map_err(|error| format!("{error:?}"))?;
            let body = batch.records.first().ok_or("no records")?.body;
            body.as_ptr() as usize - bytes.as_ptr() as usize + body.len() - 1
        };
        bytes[last] = 2;
    }
    Ok(bytes)
}

/// A receipt's 12 fields, covering the minute before `now`.
fn receipt(
    preview_id: &'static str,
    state: &'static str,
    reason: &'static str,
    code: &'static str,
    matches: i64,
    last: bool,
    now: u64,
) -> Result<[FieldValue<'static>; 12], String> {
    let now_ms = i64::try_from(now / 1_000_000).map_err(|error| error.to_string())?;
    Ok([
        FieldValue::Value(Value::Str(preview_id)),
        FieldValue::Value(Value::Int(1)),
        FieldValue::Value(Value::Str(state)),
        FieldValue::Value(Value::Str(reason)),
        FieldValue::Value(Value::Str(code)),
        FieldValue::Value(Value::Int(now_ms - 60_000)),
        FieldValue::Value(Value::Int(now_ms)),
        FieldValue::Value(Value::Int(matches)),
        FieldValue::Value(Value::Int(if state == "unavailable" { 0 } else { 25 })),
        FieldValue::Value(Value::Int(i64::from(state == "unavailable"))),
        FieldValue::Value(Value::Int(1)),
        FieldValue::Value(Value::Bool(last)),
    ])
}

fn add_receipt(
    encoder: &mut BatchEncoder,
    slot: u64,
    fields: &[FieldValue<'_>],
    now: u64,
) -> Result<(), String> {
    encoder
        .add_event(&Event {
            slot,
            time_unix_nano: now,
            trace: None,
            enclosing_span_id: None,
            fields,
        })
        .map_err(|error| format!("{error:?}"))
}

/// An event encoding from its JSON, as a package carries it.
fn encoding(definition: &Json) -> Result<EncodingDefinition, String> {
    let text = serde_json::to_vec(definition).map_err(|error| error.to_string())?;
    EncodingDefinition::from_json(&text)
        .map_err(|error| format!("an event encoding the codec refuses: {error:?}"))
}

/// `count` events under `definition`, each field given a value of its type.
fn add_events(
    encoder: &mut BatchEncoder,
    definition: &EncodingDefinition,
    binding: &Binding<'_>,
    count: usize,
    now: u64,
) -> Result<(), String> {
    let slot = encoder
        .add_event_definition(definition, binding)
        .map_err(|error| format!("{error:?}"))?;
    for index in 0..count {
        let fields: Vec<FieldValue> = definition
            .fields()
            .iter()
            .map(|(_, kind)| {
                FieldValue::Value(match kind {
                    ValueType::Int => Value::Int(200 + index as i64),
                    ValueType::Float => Value::Float(index as f64 + 0.5),
                    ValueType::Bool => Value::Bool(index % 2 == 0),
                    ValueType::String => Value::Str("proof"),
                })
            })
            .collect();
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: now,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(())
}
