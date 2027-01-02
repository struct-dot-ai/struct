# struct-ingest

Struct's telemetry intake, as a library: OTLP over HTTP and Observation batches. It checks each
request, holds it within the limits that protect the process, and hands it to an OpenTelemetry
collector or a record queue. `struct-server` links it for its `ingest` role.

| Route | Takes |
|---|---|
| `POST /v1/traces`, `/v1/metrics`, `/v1/logs` | OTLP over HTTP, protobuf or JSON, plain or gzip |
| `POST /v1/observations/batches` | Observation batches: compact ones are rebuilt into OTLP logs and take the `/v1/logs` path; all-native ones are checked by their frames and queued as sent |
| `GET /health` | Always `200`, outside the request limit, so probes are answered however busy the process is |

## How a request goes

1. **Admission** ([`admission.rs`](src/admission.rs)) decides who may send: the
   [`Admission`](src/admission.rs) trait. [`installation`](src/installation/mod.rs) is one
   installation's: a request with one of its ingest keys is admitted, any other key gets `401`, and
   a key store that cannot answer gets a retryable `503`, so an outage never looks like a bad key.
2. **Limits** ([`limits.rs`](src/limits.rs), [`body.rs`](src/body.rs)): a body declared over the
   wire limit gets `413` before it is read; every other request holds one of the process's permits
   until its answer is ready, and with none free gets `503` with `Retry-After`. Gzip is undone,
   only after admission and never past the decompressed limit; that is the one change made to a
   body.
3. **The sink** ([`sink.rs`](src/sink.rs)) forwards OTLP to a collector and answers with the
   collector's response, or writes each request as one record to a queue
   ([`queue.rs`](src/queue.rs)): a Kafka or Redpanda producer the linking binary supplies, or the
   queue inside the process ([`in_process.rs`](src/in_process.rs)). Before a record is queued, the
   body is checked to be OTLP the collector can read ([`otlp_check.rs`](src/otlp_check.rs)), and
   no stricter than the collector's decoder.

Records go to `otlp-<signal>-<encoding>` and, for all-native Observation batches,
`observation-batches`. Native batches are keyed by their checked 16-byte seed, which a Kafka queue
uses to pick the partition; OTLP records remain unkeyed, and queues without partitions ignore the
key. The pipeline never names who sent a request: an admission adds
its own fields to the log lines ([`events.rs`](src/events.rs)) and its own headers to the records.

## Settings

The linking binary reads its settings (keys, the collector's address, the queue) and builds the
pipeline from them. The crate defines how two of them read, and reads one itself:

| Variable | Default | What it does |
|---|---|---|
| `INGEST_MAX_IN_FLIGHT` | `64` | Requests served at once; past it, `503` before the body is read. Never `0`. The binary passes its value to `limits::max_in_flight` |
| `INGEST_NATIVE_OBSERVATION_BATCHES` | Off | `on` accepts all-native Observation batches; until then they get a retryable `503`. The binary passes its value to `native_batches::enabled` |
| `INGEST_HOST_SAMPLER` | Off | `1` logs `Host counters changed` with the deltas whenever a TCP, CPU throttling or pressure counter that moves only when something is wrong moved, for probe and stall investigations |

## Features

| Feature | What it adds |
|---|---|
| `bench` | A benchmark build: the capacity limits read from `INGEST_BENCH_*` parameters, and stage timings and counters as Prometheus text for the binary to serve. Never enabled in deployed builds |
| `test-hooks` | Two gates a dependant's tests hold: one keeps a compact batch's decode waiting, one opens a held framing check. Never enabled in deployed builds |

## Running it

[`examples/one_installation.rs`](examples/one_installation.rs) runs one installation's ingest on
its own: keys from the environment, OTLP forwarded to a collector, all-native batches handed to the
in-process queue.

```sh
STRUCT_INGEST_KEYS=pk-local-key COLLECTOR_URL=http://localhost:4318 \
  cargo run -p struct-ingest --example one_installation
```

Its tests run with the rest of the crates: `cargo test -p struct-ingest`, with `--all-features`
for the benchmark build's.
