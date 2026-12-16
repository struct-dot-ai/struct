---
covers:
  - crates/struct-api/src/observations/**
  - crates/struct-api/src/routes/observations*.rs
  - crates/struct-api/tests/observation*.rs
  - crates/struct-api/tests/typed_reads.rs
  - crates/struct-store/src/observation*.rs
  - crates/struct-store/tests/observation*.rs
  - crates/struct-store/migrations/*observation*.sql
  - crates/struct-server/src/observations.rs
  - crates/struct-server/src/definitions.rs
  - crates/struct-observations/**
  - crates/struct-observation-codec/**
  - contracts/sil/encoding/**
---
# Observation publication and delivery

The [compiler](compiler.md) establishes definition identity. Publication assigns a revision to a
configuration, and the [ingest path](ingestion.md) carries records produced under that configuration.
The consumer needs the exact encoding that produced each record, even after a newer revision becomes
available.

## OBS-WRITE-1 — Commit publication and build intent together

Prepare definitions before taking the scope lock. Under the lock check that the scope still has the
expected archive version and that the publisher can proceed. Commit state, history and the build request
in one transaction. Four callers publishing one draft must converge on one receipt and one outbox entry.
A scope that changed while the writer waited must receive no partial publication.

See `a_publication_is_built_pulled_and_its_encodings_read` and
`a_publication_that_reaches_the_scope_s_lock_after_it_moved_on_is_refused_there`.

Verified by: [observations.rs](../../crates/struct-store/tests/observations.rs)

## OBS-WRITE-2 — Recompute preview admission after a race

A concurrent publication can introduce definitions the preview never checked. Prepare the newly required
definitions and try admission again against the updated scope. Bound this at three attempts. If the
scope keeps moving, return `preview_scope_busy` without leaving an active preview.

See `a_start_prepares_what_a_racing_publication_adds_and_gives_up_after_three`.

Verified by: [observation_previews.rs](../../crates/struct-store/tests/observation_previews.rs)

## OBS-BUILD-1 — Recover abandoned builds from revision history

Claim a build for 120 seconds and bound the build itself to 90 seconds. A second worker must wait for
lease expiry before taking over an abandoned claim. Reconstruct the requested revision from its
checkpoint and subsequent history, reading across page boundaries. A newer publication must not leak
into the older package.

See `a_second_builder_waits_for_a_claimed_lease_then_takes_the_build_over` and
`builds_replay_history_across_pages_and_the_checkpoint`.

Verified by: [observations.rs](../../crates/struct-store/tests/observations.rs)

## OBS-BUILD-2 — Keep encodings available when the package becomes ready

Write gzip-compressed newline-delimited JSON with definitions before the Observations that refer to
them. Leave author descriptions out of the runtime records. By the time an SDK can download the package,
a consumer must be able to look up its event and metric encodings by ID and reproduce those IDs from
their contents.

See `a_published_observation_reaches_an_sdk_and_the_consumer`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-BUILD-3 — Bind conditional polling to the installed artifact

For `GET /api/observations/runtime/config`, include the installation scope ID in the descriptor and its
validator. A matching `If-None-Match` alone cannot establish which package a client has installed. Check
`X-Struct-Base-Artifact` against the current artifact before returning 304 for that configuration. A
client with a stale base needs a usable response.

See `the_validator_matches_only_with_the_current_base` and
`descriptors_emit_scope_id_and_include_it_in_their_validator`.

Verified by: [runtime.rs](../../crates/struct-api/src/observations/runtime.rs)

## OBS-WIRE-1 — Derive encoding identity from canonical bytes

Hash the canonical encoding definition with SHA-256. Compare both its exact bytes and its ID with the
shared vectors under `contracts/sil/encoding`. A consistent change to a writer and its own reader could
otherwise silently make stored encodings unreadable by another implementation.

See `canonical_bytes_and_ids_match_the_shared_vectors` and
`every_stored_encoding_matches_its_shared_vector`.

Verified by: [vectors.rs](../../crates/struct-observation-codec/tests/codec/vectors.rs)

## OBS-WIRE-2 — Preserve the reason a field has no value

Format 2 assigns event field states in wire order. Codes 0 through 8 mean value, missing, null, type
mismatch, blocked read, limit exceeded, redacted, invalid string and truncated. Only value and truncated
carry value bytes. In particular, redaction must never include the original value.

See `event_field_states_have_stable_wire_bytes`.

Verified by: [vectors.rs](../../crates/struct-observation-codec/tests/format2/vectors.rs)

## OBS-WIRE-3 — Reject malformed input at the smallest safe boundary

A framing error invalidates the batch because the decoder cannot trust record boundaries. With intact
framing, a body inconsistent with its encoding signature fails just that record. Keep other decodable
records eligible for delivery.

See `framing_failures_refuse_the_batch` and
`a_body_that_does_not_decode_by_its_signature_refuses_the_record`.

Verified by: [malformed.rs](../../crates/struct-observation-codec/tests/format2/malformed.rs)

## OBS-READ-1 — Cache only verified definitions

Cache a successful lookup by encoding ID. Look up a missing ID again next time because its definition
can arrive later. If a returned definition hashes to the wrong ID, fail the lookup so the batch can
retry. Classifying this as `unknown_definition` would turn a store failure into a permanent record
rejection.

See `a_definition_is_read_once_and_an_unknown_id_every_time` and
`a_definition_that_does_not_hash_to_its_id_is_a_failed_lookup`.

Verified by: [definitions.rs](../../crates/struct-observations/src/definitions.rs)

## OBS-READ-2 — Acknowledge after all required writes

In the in-process path, write the catalog entries needed to interpret the data before writing event and
metric rows. A failed insert must be retried before acknowledgement. Rejected records also count as
outstanding work while their dead letters await a successful write.

See `native_batches_reach_clickhouse_with_no_queue` and
`dead_letters_wait_their_turn_and_the_batch_waits_for_them`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

## OBS-READ-3 — Preserve order within each queue partition

Acknowledge batches in partition order so advancing an offset cannot strand an earlier batch. Pause a
full partition and continue reading the others. A slow write on one partition should not serialize
independent partitions.

See `a_partitions_batches_are_acknowledged_in_order_and_partitions_run_together` and
`a_full_partition_is_paused_while_the_others_are_read`.

Verified by: [loop_seams.rs](../../crates/struct-observations/tests/loop_seams.rs)

## OBS-READ-4 — Recheck encodings before advancing a monitor cursor

If the encoding version changes during a typed check, repeat the check with the new encodings. If
loading them fails, an each-new-row monitor must retain its cursor so a later successful check can still
see the affected rows.

See `a_version_published_during_the_check_runs_it_again_with_the_new_encodings` and
`an_each_new_row_check_whose_encodings_can_t_be_loaded_keeps_its_cursor`.

Verified by: [typed_reads.rs](../../crates/struct-api/tests/typed_reads.rs)

## OBS-READ-5 — Let ClickHouse flush the server's inserts adaptively

The server's Observation writer sends each insert through ClickHouse's asynchronous insert buffer,
using ClickHouse's adaptive timer. The buffer is written as a part within
`STRUCT_CLICKHOUSE_FLUSH_MAX_MS` (1 s by default, 1 to 10,000 ms), or as soon as it holds
`STRUCT_CLICKHOUSE_FLUSH_MAX_BYTES` (64 MiB by default, 16 MiB to 1 GiB). The timer writes sooner when
inserts are sparse. Other callers of the shared writer keep the fixed 3 s window unless they choose a
flush. Keep the wait well inside the writer's 30 s insert timeout, because an insert waits for its
flush. Keep the size threshold at or above the largest insert, so that no single insert is written
outside the buffer.

Each insert stays open through its flush and its part write. The bundled ClickHouse allows 4,000
queries at once instead of ClickHouse's default 1,000, so several writers sharing it are not refused at
high rates. The [running guide](../../docs/self-hosting/running.md) shows the same setting for an
outside ClickHouse.

See `an_adaptive_flush_replaces_the_fixed_window_in_every_insert`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)
Verified by: [config.rs](../../crates/struct-server/src/config.rs)
