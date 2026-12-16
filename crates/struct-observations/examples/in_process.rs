//! One installation's consumer in this process, sent every batch in a directory as ingest would
//! send them: `cargo run --example in_process -- <batch-dir> <acknowledged.jsonl>`.
//!
//! The directory holds the batch files, `manifest.tsv` (a header line, then one batch per line:
//! `file`, `seed`, `records`, `large`, `spans`, `span_rows`) and `definitions.json` (encoding ID
//! in hex to canonical definition), the store this installation reads definitions from.
//!
//! Each batch whose acknowledgement arrives (its rows, OTLP and dead letters written) is appended
//! to `<acknowledged.jsonl>` as one JSON line, flushed and synced to disk before the next line. A
//! batch already listed there is not sent again, so a run killed part way and started again sends
//! exactly the batches that were not acknowledged, as an SDK sends again what was not answered.
//!
//! Settings: `CLICKHOUSE_ENDPOINT`, `CLICKHOUSE_USERNAME`, `CLICKHOUSE_PASSWORD` and
//! `CLICKHOUSE_DATABASE` for the typed rows and the dead letters; `OTLP_ENDPOINT`, the collector's
//! OTLP/HTTP receiver; `CHANNEL_BYTES`, the channel's size (default 8 MiB). Exits 0 once every
//! batch is acknowledged. SIGTERM or Ctrl-C stops the consumer after its batch in flight.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use struct_observations::channel::channel;
use struct_observations::clickhouse::{CatalogCache, ClickHouse, Settings};
use struct_observations::collector::CollectorSink;
use struct_observations::dead_letter_table::ClickHouseDeadLetters;
use struct_observations::installation::{Installation, InstallationCounts};
use struct_observations::run::{self, TypedWriter};
use struct_observations::store::MemoryEncodings;

/// One line of the manifest, by its header's names.
struct Planned {
    file: String,
    line: serde_json::Value,
}

fn manifest(dir: &Path) -> Result<Vec<Planned>, String> {
    let text = std::fs::read_to_string(dir.join("manifest.tsv"))
        .map_err(|error| format!("manifest.tsv: {error}"))?;
    let mut lines = text.lines();
    let names: Vec<&str> = lines.next().unwrap_or_default().split('\t').collect();
    let mut planned = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let mut fields = serde_json::Map::new();
        for (name, value) in names.iter().zip(line.split('\t')) {
            let value = match *name {
                "records" | "spans" | "span_rows" => {
                    serde_json::json!(value.parse::<u64>().unwrap_or(0))
                }
                "large" => serde_json::json!(value == "1"),
                _ => serde_json::json!(value),
            };
            fields.insert((*name).to_string(), value);
        }
        fields.insert("ok".into(), serde_json::json!(true));
        let file = fields
            .get("file")
            .and_then(|file| file.as_str())
            .ok_or("a manifest line without a file")?
            .to_string();
        planned.push(Planned {
            file,
            line: serde_json::Value::Object(fields),
        });
    }
    Ok(planned)
}

/// The files `acknowledged` already lists.
fn acknowledged(path: &Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|line| Some(line.get("file")?.as_str()?.to_string()))
        .collect()
}

fn required(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} must be set"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

async fn stopped() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, acknowledged_path] = args.as_slice() else {
        return Err("usage: in_process <batch-dir> <acknowledged.jsonl>".into());
    };
    let (dir, acknowledged_path) = (PathBuf::from(dir), PathBuf::from(acknowledged_path));

    let store = MemoryEncodings::new();
    let definitions: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(
        &std::fs::read(dir.join("definitions.json"))
            .map_err(|error| format!("definitions.json: {error}"))?,
    )
    .map_err(|error| format!("definitions.json: {error}"))?;
    for text in definitions.values().filter_map(|text| text.as_str()) {
        store.insert(text)?;
    }
    let settings = Settings::from_env()?;
    let typed = TypedWriter {
        clickhouse: ClickHouse::new(settings.clone())?,
        catalogs: CatalogCache::default(),
    };
    let dead_letters = ClickHouseDeadLetters::new(settings)?;
    let collector = CollectorSink::new(&required("OTLP_ENDPOINT")?)?;
    let installation = Installation::new(store);
    let channel_bytes = std::env::var("CHANNEL_BYTES")
        .ok()
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or(8 << 20);
    let (sender, source) = channel(channel_bytes);
    let consumer = tokio::spawn(async move {
        let mut counts = InstallationCounts::default();
        run::run(
            &source,
            &installation,
            &collector,
            &dead_letters,
            &mut counts,
            &typed,
            stopped(),
        )
        .await;
    });

    let done = acknowledged(&acknowledged_path);
    let out = Arc::new(Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&acknowledged_path)
            .map_err(|error| format!("{}: {error}", acknowledged_path.display()))?,
    ));
    let planned: Vec<Planned> = manifest(&dir)?
        .into_iter()
        .filter(|planned| !done.contains(&planned.file))
        .collect();
    tracing::info!(
        to_send = planned.len(),
        already_acknowledged = done.len(),
        "sending batches"
    );
    let mut waiting = Vec::new();
    for batch in planned {
        let payload = std::fs::read(dir.join(&batch.file))
            .map_err(|error| format!("{}: {error}", batch.file))?;
        let acknowledgement = sender
            .send(payload, now_ms())
            .await
            .map_err(|error| format!("{}: {error}", batch.file))?;
        let out = out.clone();
        waiting.push(tokio::spawn(async move {
            let written = acknowledgement.await.is_ok();
            if written {
                let mut out = out
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                writeln!(out, "{}", batch.line).expect("write the acknowledged line");
                out.flush().expect("flush the acknowledged line");
                out.sync_data().expect("sync the acknowledged line");
            }
            written
        }));
    }
    // Every batch is sent: the consumer writes what is queued, then its source ends.
    drop(sender);
    let mut unacknowledged = 0;
    for waiting in waiting {
        if !waiting.await.unwrap_or(false) {
            unacknowledged += 1;
        }
    }
    let _ = consumer.await;
    if unacknowledged > 0 {
        return Err(format!("{unacknowledged} batches were not acknowledged"));
    }
    tracing::info!("every batch acknowledged");
    Ok(())
}
