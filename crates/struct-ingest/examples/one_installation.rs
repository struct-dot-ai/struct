//! One installation's ingest, runnable: its keys from the environment, OTLP forwarded to a
//! collector, all-native Observation batches handed to the in-process queue, and compact batches
//! decoded against definitions read from a directory. A stand-in reader takes each queued record
//! and logs it, where the Observation consumer would read it; it can keep each one a while, as a
//! slow consumer does.
//!
//! ```sh
//! STRUCT_INGEST_KEYS=pk-local-key COLLECTOR_URL=http://localhost:4318 \
//!   cargo run --example one_installation
//! ```
//!
//! | Setting | Default |
//! |---|---|
//! | `STRUCT_INGEST_KEYS`, the ingest keys, comma-separated | required |
//! | `COLLECTOR_URL` | `http://localhost:4318` |
//! | `STRUCT_INGEST_DEFINITIONS`, a directory of encoding definition JSON files | none |
//! | `PORT` | 8080 |
//! | `INGEST_MAX_IN_FLIGHT`, requests served at once | 64 |
//! | `STRUCT_INGEST_QUEUE_BYTES`, what the in-process queue may hold | 64 MiB |
//! | `STRUCT_INGEST_READER_HOLD_MS`, how long the stand-in reader keeps each record | 0 |

use std::{net::SocketAddr, sync::Arc, time::Duration};

use sha2::{Digest, Sha256};
use struct_ingest::{
    in_process,
    installation::{InMemoryDefinitions, InMemoryKeys, Installation},
    limits::max_in_flight,
    logging::init_logging,
    native_batches,
    observations::Definitions,
    routes::router,
    server::{serve_and_drain, stop, ShutdownSignals, DRAIN_DEADLINE},
    sink::Sink,
    state::Ingest,
    telemetry::log_totals_every,
};
use tracing::info;

/// How long a send waits for room in the in-process queue, as the Redpanda producer waits for
/// room in its buffer.
const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(1);

#[tokio::main]
async fn main() {
    let (_log_guard, dropped_lines) = init_logging("struct_ingest=info,one_installation=info");

    let keys: Vec<String> = std::env::var("STRUCT_INGEST_KEYS")
        .expect("STRUCT_INGEST_KEYS must name at least one ingest key")
        .split(',')
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .collect();
    assert!(!keys.is_empty(), "STRUCT_INGEST_KEYS names no ingest key");
    let collector_url =
        std::env::var("COLLECTOR_URL").unwrap_or_else(|_| "http://localhost:4318".into());
    let port: u16 = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()
        .expect("PORT must be a valid u16");
    let in_flight_cap =
        max_in_flight(std::env::var("INGEST_MAX_IN_FLIGHT")).unwrap_or_else(|e| panic!("{e}"));
    let queue_bytes: usize = std::env::var("STRUCT_INGEST_QUEUE_BYTES")
        .map(|bytes| {
            bytes
                .parse()
                .expect("STRUCT_INGEST_QUEUE_BYTES must be a number")
        })
        .unwrap_or(64 * 1024 * 1024);
    let hold = Duration::from_millis(
        std::env::var("STRUCT_INGEST_READER_HOLD_MS")
            .map(|ms| {
                ms.parse()
                    .expect("STRUCT_INGEST_READER_HOLD_MS must be a number")
            })
            .unwrap_or(0),
    );

    let definitions = InMemoryDefinitions::new();
    if let Ok(dir) = std::env::var("STRUCT_INGEST_DEFINITIONS") {
        for entry in std::fs::read_dir(&dir).expect("STRUCT_INGEST_DEFINITIONS must be a directory")
        {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let id = definitions
                    .add(&std::fs::read(&path).unwrap())
                    .unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
                info!(encoding_id = %id, file = %path.display(), "Definition loaded");
            }
        }
    }

    let (queue, mut records) = in_process::channel(queue_bytes, ENQUEUE_TIMEOUT);
    let sink = Sink::CollectorAndBatches {
        http_client: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("Failed to create HTTP client"),
        collector_url: collector_url.clone(),
        batches: Arc::new(queue),
    };
    let state = Arc::new(Ingest::new(
        Installation::new(Arc::new(InMemoryKeys::new(&keys))),
        sink,
        Definitions::new(Arc::new(definitions), None),
        in_flight_cap,
        true,
    ));
    let watcher = native_batches::watch(&state);
    tokio::spawn(log_totals_every(state.clone(), dropped_lines));

    // Where the Observation consumer would read: each record, logged with what identifies it,
    // and kept for `hold` before the next one is taken. The queue counts a record until it is
    // dropped.
    tokio::spawn(async move {
        while let Some(record) = records.recv().await {
            info!(
                topic = record.topic(),
                sequence = record.sequence(),
                bytes = record.body().len(),
                sha256 = %hex::encode(Sha256::digest(record.body())),
                headers = record.headers().len(),
                "Record read"
            );
            if !hold.is_zero() {
                tokio::time::sleep(hold).await;
                info!(sequence = record.sequence(), "Record done");
            }
        }
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    // Before the line below, as the cloud's binary does: a SIGTERM with no handler ends the
    // process without a drain or a stop line.
    let signals = ShutdownSignals::listen();
    info!(
        keys = keys.len(),
        collector_url = %collector_url,
        max_in_flight = in_flight_cap,
        "struct-ingest listening on {addr}"
    );
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let shutdown = async move {
        signals.received().await;
        if let Some(watcher) = watcher {
            watcher.abort();
        }
    };
    let drain = serve_and_drain(listener, router(state.clone()), shutdown, DRAIN_DEADLINE).await;
    stop(&state, drain).await;
}
