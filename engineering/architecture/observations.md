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

Without a queue, the dead-letter table groups the letters waiting when an insert can start into one
insert of up to 16 MiB of rows, or one larger row alone, with at most 32 inserts in flight. The table
owns each group's retries: a failed insert is sent again with the same bytes, so ClickHouse drops it
if an earlier attempt was stored, and each sleep is a random half to all of a wait that doubles from
one second to thirty. Failures are logged at WARN, and at ERROR once the group's oldest letter has
waited five minutes. A batch waiting on its OTLP requests or dead letters past five minutes from the start of its
writing is logged at ERROR too, at most every 30 seconds, on one clock across both.
Retries consume no additional per-minute dead-letter allowance: they resend rows already counted. A
refused letter submitted after its admission minute, because it waited for queue space, also counts
against the minute it is submitted in. Stopping the table stops its inserts, and their letters
resolve as not acknowledged.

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

The server uses ClickHouse's asynchronous insert buffer and adaptive timer for individual inserts.
Combined event groups bypass that buffer (OBS-READ-8). The buffer is written as a part within
`STRUCT_CLICKHOUSE_FLUSH_MAX_MS` (1 s by default, 1 to 10,000 ms), or as soon as it holds
`STRUCT_CLICKHOUSE_FLUSH_MAX_BYTES` (64 MiB by default, 16 MiB to 1 GiB). The timer writes sooner when
inserts are sparse. Other callers of the shared writer keep the fixed 3 s window unless they choose a
flush. Keep the wait well inside the writer's 30 s insert timeout, because an insert waits for its
flush. Keep the size threshold at or above the largest insert, so that no single insert is written
outside the buffer.

Each buffered insert stays open through its flush and its part write. The bundled ClickHouse allows 4,000
queries at once instead of ClickHouse's default 1,000, so several writers sharing it are not refused at
high rates. The [running guide](../../docs/self-hosting/running.md) shows the same setting for an
outside ClickHouse.

See `an_adaptive_flush_replaces_the_fixed_window_in_every_insert`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)
Verified by: [config.rs](../../crates/struct-server/src/config.rs)

## OBS-READ-6 — Bound the in-process writer by inserts, built bytes and unpacked batches

Without Kafka, the server's in-process queue is a single partition whose bytes bound the packed
batches in flight. The consumer takes every batch the queue hands out at once, without the
per-partition window of 16 batches and 256 KiB. A batch then waits for room in
`STRUCT_INGEST_UNPACKED_BYTES` (256 MiB a core, at most 1/16 of the memory the process may use, at
least 256 MiB) before its definitions are looked up or it is decoded. It reserves the largest of 12
times its packed size, the most its framing allocates (the parser's peak: up to 32 bytes for each
2-byte record) and what its records decode to, plus 4 KiB. What records decode to is 640 bytes for
each record and each span contribution, 32 bytes for each value they carry, counted from the
definition table's signatures, and each histogram bucket a metric point declares, plus the text each
row repeats: the service name in every event and span row, and a span's trace state and status
message in each of its contribution rows (metric points and a span's contributions are counted by a walk that allocates nothing, each counting its whole signature once its slot is read, so a span that fails partway counts what decoding it holds). Measured, a batch held 420 to 510 bytes
a record, about 26 bytes a missing metric attribute, and up to 160 bytes of decoded span for each
packed byte of a span with many contributions; a 73-byte event holds about 820 bytes. It keeps the
reservation through its typed inserts and OTLP requests and their retries. All of its OTLP requests,
retries included, finish before any of its dead letters is submitted, so an OTLP outage delays the
batch's dead letters, with Kafka too. It then drops what it decoded and keeps only what its dead
letters are built from: its frames, letters and refusals, the letters it builds and holds while
the dead-letter queue is full, and delivery's account of each letter (a pending answer, and a place
in the list of letters to write again). It gives that back once its dead letters are written, or
when a stop drops it. It takes this room before the definitions' room and never holds room while it
waits for more: it frames its records within its size's share and gives that back before it waits
for its whole charge. A charge above the bound takes all of it, so the batch runs alone. A waiting
batch keeps its queue bytes, so a full queue answers ingest's retryable `503` while ClickHouse is
slow.

The writer holds at most `STRUCT_CLICKHOUSE_INSERTS_IN_FLIGHT` inserts (2,048 by default) and
`STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` bytes for insert bodies and reserved Native conversion and
sorting workspace (1 GiB by default). Event rows are
several times larger than the compact batches the queue counts, so every body reserves its bytes
before it is built. Bytes are always taken before an insert permit. With Kafka, the window, 64
inserts and 64 MiB stay in place, and the unpacked bound does not apply.

The writer reserves space for parsed columns, string offsets, dictionaries and sorting arrays
before conversion. When it cannot reserve workspace immediately it sends RowBinary instead.
Queued batches, request bodies and other process allocations use additional memory. Allow for these
when sizing the server. Neither byte setting bounds total process memory.

See `with_no_window_and_a_raised_insert_cap_every_queued_batch_waits_in_clickhouse_at_once`,
`with_no_window_the_insert_cap_bounds_the_inserts_in_clickhouse`,
`with_no_window_the_unpacked_bound_holds_a_burst_to_the_batches_it_has_room_for`,
`a_batch_gives_its_unpacked_room_back_once_written_refused_or_retried`,
`with_room_for_less_than_one_batch_the_combining_writer_writes_one_batch_at_a_time`,
`a_batch_holds_no_more_than_it_reserves_of_the_unpacked_bound`,
`room_comes_back_when_a_holder_is_dropped_and_a_cancelled_wait_takes_none`,
`insert_bodies_wait_for_room_in_their_byte_bound` and
`combined_rows_are_built_only_within_the_writers_byte_bound`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)
Verified by: [unpacked_charge.rs](../../crates/struct-observations/tests/unpacked_charge.rs)
Verified by: [run.rs](../../crates/struct-observations/src/run.rs)
Verified by: [config.rs](../../crates/struct-server/src/config.rs)
Verified by: [machine.rs](../../crates/struct-server/src/machine.rs)

## OBS-READ-7 — Store each combined batch once by its seed

Without Kafka, one process sees every batch. It combines the event rows of batches arriving within
1 s, up to 64 MiB and at most a quarter of `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`, into one
`observation_events` insert ([OBS-READ-8](#obs-read-8--insert-combined-events-directly-as-sorted-native-blocks)). A batch whose events need more than one
insert keeps its own inserts. ClickHouse drops a repeated insert by the hash of its body, but a
resent batch lands in a different group with a different body. The writer therefore recognises
batches by `BatchSeed`, the 16 random bytes an SDK draws once per batch and resends unchanged.

- A group spans at most 100 distinct UTC record days. It has no row limit: the 65,536 rows and 16 MiB
  that cap one batch's inserts do not apply to a group of whole batches. A batch that would cross
  the day or byte limit starts the next group intact.
- Wait for a concurrent insert of the same seed. Only acknowledge it directly when the accepted
  record positions match. When more definitions become available, check stored positions and
  write just the missing events.
- A stored seed is remembered for 300 s, and the 10,000 most recently stored seeds are remembered
  whatever their age. Without combining, the table's own deduplication remembers the last 10,000
  inserts with no time limit (`non_replicated_deduplication_window`), so combining keeps at least
  that window. A batch resent within 300 s of being stored, or while it is among the 10,000 newest,
  is dropped. One resent later than both may be stored twice.
- On first use, the writer waits until ClickHouse holds no insert into this database's events table.
  It loads up to 50,000 recent seeds and checks uncached seeds on demand during the retention
  interval if the query overflows. When fewer than 10,000 are recent, it loads the newest 10,000
  seeds across all retained rows. After restart it checks the actual stored positions on a resend.
  Startup limits an aggregation to 100,000 keys and 10 seconds. If it fails twice, check
  uncached seeds until the retention period ends and the floor has been rebuilt. At most four
  storage reads run at a time. Migration 0041 adds a Bloom filter on `BatchSeed` for point
  lookups and indexes retained parts in the background. A lookup without a write does not refresh an old seed.
  Once the cache may omit stored seeds, check each new group against that index in chunks of
  at most 1,000 seeds. Verify matches individually before combining the remaining batches.
  This costs an extra read but avoids treating a silent duplicate as a new write.
- Charge the destination buffer while copying a group. If there is no room, restore each batch's
  header in its original allocation and send it individually.
- On a lost acknowledgement, pause new event writes and drain pending inserts before
  checking stored positions. A later partition can still be committing. If some positions
  committed, each producer repairs just its missing rows under the group's byte reservation.
  When nothing committed, retry the same body. ClickHouse 26.6 can answer a retry that it fully
  dropped as already stored with `Invalid partition key size: 0` (code 49). On that answer the writer
  counts the group's rows under its seeds, at most 1,000 seeds per query, and treats the group as
  stored once all its rows are there. If the recent count falls short, check the original
  positions without an age cutoff. Confirming an older duplicate leaves the floor unchanged.

Seeds live in one process. Two servers writing one ClickHouse without Kafka could each store the
same resent batch, so this holds only where one server writes the table.

See `combined_batches_share_one_events_insert_and_a_resent_seed_is_stored_once`,
`a_batch_sent_again_while_its_group_is_inserted_waits_for_that_insert`,
`batches_resent_while_many_groups_are_combined_and_after_are_each_stored_once`,
`a_seed_past_its_retention_is_written_again`,
`combined_writer_round_trips_real_rows_and_reloads_their_positions`,
`restart_recognises_a_seed_among_the_newest_even_after_eight_days`,
`recovery_keeps_its_bytes_while_reading_positions_under_saturation`,
`a_resent_batch_writes_the_event_whose_definition_arrived_later`,
`a_batch_clickhouse_stored_only_in_part_has_only_its_missing_rows_written` and
`a_combined_retry_clickhouse_answers_with_its_empty_flush_error_is_stored_once_its_rows_are`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)
Verified by: [combine.rs](../../crates/struct-observations/src/combine.rs)

## OBS-READ-8 — Insert combined events directly as sorted Native blocks

Send each combined group as one direct insert (`async_insert=0`, `insert_deduplicate=1`), not
through ClickHouse's asynchronous insert buffer. ClickHouse writes the parts before it answers.
The bridge releases the queued batches after the consumer acknowledges storage. HTTP 202 still
means that ingest accepted the batch into the queue. After an ambiguous result, check for
committed positions before replaying the original body or repairing missing rows (OBS-READ-7).
The migrations set `non_replicated_deduplication_window` for block deduplication on a single server.

Send the group in ClickHouse's `Native` column format, sorted by the table's key
`(ServiceName, toStartOfInterval(Timestamp, 10 s), EncodingId, Timestamp)`. Rows equal on all four
keep their arrival order, so the same rows always produce the same block. ClickHouse then neither
parses rows nor sorts the part. Reserve the output and sorting workspace before building a block.
Keep the output charged through retries. When space is unavailable, a column type is unsupported
or parsing fails, send RowBinary directly. A single batch above the grouping threshold goes
straight to RowBinary without waiting for more batches.

A group closes after 1 s or at 64 MiB, whichever comes first, and never on a row count. With no
backlog and healthy dependencies, grouping adds up to one second; queueing, lookups, writes and
retries add further delay. A group collects input rows up to the smaller of 64 MiB and a quarter of
`STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`, and at high rates closes on that size. Actual parts
depend on partitions, encoding and fallback: ClickHouse writes one part per record day a group
spans, and a batch sent alone when there is no room to join it makes its own. Large parts keep
ClickHouse's merge work, and so its disk writes, low. A group's batches stay
charged to `STRUCT_INGEST_UNPACKED_BYTES` until its insert is answered, and its body and Native
workspace to `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` (OBS-READ-6). A group never waits for room
to grow: when no more batches fit those bounds, it closes on its wait.

See `the_open_source_group_closes_after_a_second_or_64_mib`,
`a_group_closes_on_its_bytes_and_never_on_a_row_count`,
`a_group_closes_after_the_open_source_wait`,
`with_unpacked_room_for_one_batch_each_group_closes_on_its_wait` and
`an_oversized_singleton_does_not_wait_or_allocate_a_native_block`.

Verified by: [combine.rs](../../crates/struct-observations/src/combine.rs)
Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

See `rows_come_out_by_column_in_the_tables_order`, `pieces_give_the_block_their_joined_rows_give`,
`rows_that_do_not_parse_come_back_unchanged` and `a_dictionary_past_256_values_takes_wider_indexes`.

Verified by: [native.rs](../../crates/struct-observations/src/native.rs)

See `combined_batches_share_one_events_insert_and_a_resent_seed_is_stored_once` and
`combined_rows_are_built_only_within_the_writers_byte_bound`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

## OBS-READ-9 — Store up to 121 fields, the first eight as before

Write an encoding's first eight fields to the numbered slots and `StatePack`, as before, and each
later field to the next element of its type's tail array, with its state in `TailStates` (see
[STORE-READ-5](storage.md#store-read-5--read-every-field-of-a-typed-record-up-to-121)). A field the
record could not read keeps its element as its type's zero value, so later fields of the type stay
at their own index. A definition of more than 121 fields is refused as `signature_mismatch`.

Name the tail columns only in a batch where some record has more than eight fields. Every other
batch writes the same columns and bytes as before the tail existed, so narrow events cost nothing
extra and keep the `Native` insert (OBS-READ-8). A batch with the tail goes as RowBinary, because
the `Native` block has no array columns, and it is grouped only with batches of the same columns.

See `fields_after_the_eighth_go_to_the_tail_up_to_121`.

Verified by: [typed.rs](../../crates/struct-observations/src/typed.rs)

See `events_of_up_to_121_fields_are_stored_with_a_tail_and_122_are_refused`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)
