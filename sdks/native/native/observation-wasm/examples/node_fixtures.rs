//! The Node harness's helpers, on the host:
//!
//! - `node_fixtures records <out.json>` compiles the fixture definitions with the real SIL compiler
//!   and writes their definition records, each with its Observation ID, as a JSON array.
//! - `node_fixtures compile <definitions.json> <out.json>` does the same for the authored
//!   definitions in `definitions.json` (`[{"observation", "definition"}]`), compiled for Node;
//!   the TypeScript SDK's Observations tests use it.
//! - `node_fixtures decode <batch> <records.json>` reads a drained batch back with the codec and
//!   prints its events, spans, metric points and batch sequence as JSON.
//! - `node_fixtures encoding-id <encoding.json>` prints the ID the codec computes for an event,
//!   span or metric encoding document.

use std::process::ExitCode;

use serde_json::{json, Value};
use struct_observation_wasm::fixtures::{decode_batch, definitions, record};

fn run(args: &[String]) -> Result<String, String> {
    match args {
        [command, out] if command == "records" => {
            let records = definitions()
                .into_iter()
                .map(|(observation, definition)| {
                    Ok(json!({"observation": observation, "record": record(&definition)?}))
                })
                .collect::<Result<Vec<Value>, String>>()?;
            std::fs::write(
                out,
                serde_json::to_vec_pretty(&records).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            Ok(out.clone())
        }
        [command, definitions, out] if command == "compile" => {
            // `[{"observation", "definition"}]` in, the same with each definition's record out.
            let entries: Vec<Value> =
                serde_json::from_slice(&std::fs::read(definitions).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            let records = entries
                .into_iter()
                .map(|entry| {
                    let observation = entry.get("observation").cloned().unwrap_or(Value::Null);
                    let definition = entry
                        .get("definition")
                        .ok_or("an entry has no definition")?;
                    Ok(json!({"observation": observation, "record": record(definition)?}))
                })
                .collect::<Result<Vec<Value>, String>>()?;
            std::fs::write(
                out,
                serde_json::to_vec_pretty(&records).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            Ok(out.clone())
        }
        [command, batch, records] if command == "decode" => {
            let batch = std::fs::read(batch).map_err(|e| e.to_string())?;
            let records: Vec<Value> =
                serde_json::from_slice(&std::fs::read(records).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            let records: Vec<Value> = records
                .into_iter()
                .map(|entry| entry.get("record").cloned().unwrap_or(entry))
                .collect();
            Ok(decode_batch(&batch, &records)?.to_string())
        }
        [command, encoding] if command == "encoding-id" => {
            let text = std::fs::read(encoding).map_err(|e| e.to_string())?;
            let kind = serde_json::from_slice::<Value>(&text)
                .ok()
                .and_then(|value| value.get("kind")?.as_str().map(str::to_owned));
            match kind.as_deref() {
                Some("span") => {
                    struct_observation_core::span_encoding::SpanEncoding::from_json(&text)
                        .map(|encoding| encoding.encoding_id_hex())
                        .ok_or_else(|| "an unreadable span encoding".to_owned())
                }
                Some("metric") => struct_observation_codec::MetricDefinition::from_json(&text)
                    .map(|encoding| encoding.encoding_id_hex())
                    .map_err(|error| format!("{error:?}")),
                _ => struct_observation_codec::EncodingDefinition::from_json(&text)
                    .map(|encoding| encoding.encoding_id_hex())
                    .map_err(|error| format!("{error:?}")),
            }
        }
        _ => Err(
            "usage: node_fixtures records <out.json> | compile <definitions.json> <out.json> \
             | decode <batch> <records.json> | encoding-id <encoding.json>"
                .into(),
        ),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
