---
covers:
  - docs/observability/instrumentation/opentelemetry.mdx
  - crates/struct-ingest/**
  - crates/struct-server/src/config.rs
  - crates/struct-server/src/ingest.rs
  - crates/struct-server/src/keys.rs
  - crates/struct-server/src/kafka.rs
  - crates/struct-server/tests/server.rs
  - docs/self-hosting/sending-data.md
  - docs/self-hosting/kafka.md
  - docs/self-hosting/limits.md
  - docs/self-hosting/settings.md
---
# Telemetry intake

An exporter can use the response to decide whether to change credentials, split the request or retry.
See [sending data](../../docs/self-hosting/sending-data.md) for client setup.

## OTLP-1 — Preserve the signal on export

Send JSON or protobuf with HTTP POST to `/v1/traces`, `/v1/metrics` or `/v1/logs`. In direct mode the
collector receives the corresponding signal path. For example, a metrics export must arrive at
`/v1/metrics` even when the same key just sent traces.

See `telemetry_sent_with_a_key_made_through_the_api_reaches_the_collector`.

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)

## OTLP-5 — Distinguish invalid credentials from a failed check

An absent or invalid key gets 401. If a lookup is needed and the key store fails or exceeds the
five-second check timeout, respond with 503 and `Retry-After: 2`. The exporter can retry unchanged.
Treating this as a bad credential would prompt needless key replacement during an outage.

One exception comes before the key is checked: while the in-process queue of Observation batches is
at least 90% full, an Observation batch request gets 503 with `Retry-After: 2` whatever key it
carries, so a full queue costs no key lookup. Once the queue has room, the same request with a
missing or invalid key gets 401. OTLP requests bypass the queue gate and keep their existing admission
and authentication order.

See `a_wrong_or_missing_key_is_refused_before_anything_is_decoded`,
`a_key_store_that_cannot_answer_gets_the_retryable_503_never_401` and
`a_nearly_full_queue_refuses_batches_before_their_bodies_are_read`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-9 — Enforce the wire and decoded size limits separately

The wire limit is 2 MiB. A larger declared length gets 413 before admission, even at capacity. Enforce
the same limit as an undeclared body arrives. A small gzip request can still get 413 if it expands
beyond 16 MiB. Split an oversized export before retrying. None of these refusals should deliver a
partial body to the collector.

See `the_size_limits_protect_the_process`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-18 — Refuse excess work while still answering probes

The open-source server's default `STRUCT_INGEST_MAX_IN_FLIGHT` is 32 per core, at least 64 and at
most what 1/32 of memory holds at 2 MiB a request. When all permits are held, the next otherwise
admissible request gets 503 with `Retry-After: 2`. For example, with a limit of one, holding the
collector response to the first export is enough to refuse the second. `GET /health` still answers 200
throughout.

See `the_in_flight_limit_protects_the_process`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-10 — Interpret success at the selected destination

In direct mode, a collector rejection of malformed OTLP with 400 reaches the sender with its diagnostic
body. Collector overload (429), a server failure (500 or 503) or a connection failure becomes 502. In
Kafka mode, 200 means the record was accepted by the queue. Neither success proves the data has reached
a queryable table.

See `a_body_the_collector_refuses_gets_its_400_as_it_came`,
`a_collector_that_fails_is_still_the_servers_error` and
`on_a_queue_sink_otlp_is_checked_and_queued_with_no_headers`.

Verified by: [intake tests](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-11 — Revocation and expiry have different timing

Ingest can reuse a successful check for ten seconds. A revoked key may keep working until that answer
ages out. An explicit expiry cuts the interval short, even if a lookup started before expiry and
finished after it. Rotating a key therefore does not imply immediate revocation at every ingest process.

See `a_revoked_key_stops_once_its_kept_answer_runs_out` and
`a_key_that_expires_while_its_lookup_runs_is_refused`.

Verified by: [keys.rs](../../crates/struct-server/src/keys.rs)

## INTAKE-BATCH-1 — Distinguish queued and reconstructed Observation batches

Send `application/octet-stream` to `POST /v1/observations/batches`. With the in-process queue, a native
batch gets 202 and retains its original bytes after transport decompression. A compact batch of log
events instead needs its encoding definitions to reconstruct the OTLP request for `/v1/logs`. If a
definition cannot be found, return 503 with `unknown-definition` and forward nothing for that batch.

See `native_batches_reach_the_in_process_queue_byte_for_byte` and
`compact_batches_decode_against_the_installations_definitions`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)
