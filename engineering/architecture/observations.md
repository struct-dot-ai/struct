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

The runtime service also supports reads bound to one lifetime of an already authorized scope.
These reads do not fall back to a synthetic scope when the requested one is missing, archived or
replaced. The configuration check uses the scope and ready package from the same read. A download
checks the stored package's scope identity and the scope's current state before returning bytes.
An existing active scope at revision zero can still return its empty package.

The prepared Go protocol check only recognizes the version and required capabilities in the
client's headers. It grants no access, and the default runtime policy still does not admit Go.
See `prepared_go_protocol_requires_the_exact_version_and_all_capabilities` and
`incarnation_bound_reads_require_an_active_matching_scope`
([PostgreSQL test](../../crates/struct-store/tests/observations.rs)).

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
The combined writer's events inserts bypass that buffer: its groups, its repairs and the batches
it writes outside a group are direct inserts, each refused by ClickHouse once past its deadline
(OBS-READ-8). An asynchronous insert cannot read its rows through `input()`, which the deadline
needs. The buffer is written as a part within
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
packed byte of a span with many contributions; a 73-byte event holds about 820 bytes. Spans of up
to 121 fields keep every contribution's tail arrays while the batch is planned, and the 32 bytes a
value covers them: a batch just under 1 MiB of spans, each a creator and 255 updates of 121 missing
or null string fields, held 27.8 MB while it was processed with its span inserts built, within its
35.8 MB charge. It keeps the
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

Each batch's event columns stay within the bytes reserved for its RowBinary insert. The writer
reserves the Native block, string spans, dictionaries and sorting arrays before building a block.
When it cannot reserve that workspace immediately it sends RowBinary instead, written once from the
same columns: a joined group's body within the room it took to join, a single batch's beside its
columns until they are dropped. Queued batches, request bodies and other process allocations use
additional memory. Allow for these when sizing the server. Neither byte setting bounds total
process memory.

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
- On first use, a writer without `SharedSeeds` waits until ClickHouse holds no insert into this
  database's events table. A writer with one does not wait, because other writers' inserts may never
  stop; the hook holds any seed whose insert may still be in ClickHouse, an earlier run's included.
  It loads up to 50,000 recent seeds and checks uncached seeds on demand during the retention
  interval if the query overflows. When fewer than 10,000 are recent, it loads the newest 10,000
  seeds across all retained rows. After restart it checks the actual stored positions on a resend.
  Startup limits an aggregation to 100,000 keys and 10 seconds. If it fails twice, check
  uncached seeds until the retention period ends and the floor has been rebuilt. At most four
  storage reads run at a time. A read of a batch's stored positions is limited to the batch's
  event-time ranges, including joined gaps, as the group lookup below is, even where rows are not
  indexed by `BatchSeed`; a batch whose events spread widely still searches widely. Migration 0041 adds a Bloom filter on `BatchSeed`
  for point lookups and indexes retained parts in the background. A lookup without a write does not
  refresh an old seed.
  Once the cache may omit stored seeds, look up each new group's seeds together, only in the 10 s
  ranges of event time its batches cover (at most 16; closer ones are joined beyond that). A resent
  batch has the same event times whatever its age, and the table is partitioned and sorted by
  them, so the lookup grows with the group's own event times and not with the table. Verify
  matches individually before combining the remaining batches.
  This costs an extra read but avoids treating a silent duplicate as a new write.
- Charge a joined group's room, its rows' RowBinary bytes, before joining its batches. If there is
  no room, send each batch as its own insert.
- Each events insert attempt, grouped or repair, is a direct insert with a `query_id` of its own
  and a deadline: its rows pass through `input()` under `throwIf(now64() > deadline)`, the
  statement built from its parts with the deadline written only into that condition, so
  ClickHouse refuses the whole request (code 395) if it starts the query after the deadline, the
  send time plus the insert timeout. ClickHouse reads its clock once, when the query starts, so the
  deadline controls when an insert may start, not how long it runs: one started before the
  deadline stores what it reads, however late its body arrives or its write ends. The attempt is
  sent with `deduplicate_insert_select = enable_even_for_bad_queries`, because ClickHouse would
  otherwise skip block deduplication for a SELECT calling `now64()`; a block that passes the
  deadline holds exactly the body's rows, so a resent body is still dropped. On a result
  ClickHouse did not give (a timeout or a lost connection), wait until ClickHouse's clock is past the deadline and it holds the attempt neither
  running (`system.processes`) nor queued (`system.asynchronous_inserts`) before checking stored
  positions: a later partition can still be committing, and a request held up on its way can
  still arrive, but stores nothing once refused. After an answer from ClickHouse, wait only for
  the attempt to leave. Other inserts into the table, this writer's or another's, do not hold the
  wait up. The attempt keeps its insert permit until it has settled, so a query ClickHouse is still
  running after its answer timed out counts against the writer's insert bound. Only a response naming the attempt's query ID (`X-ClickHouse-Query-Id`) counts as
  ClickHouse's answer; any other, such as a proxy's 502 or 504, waits for the deadline. The
  deadline is set by the writer's clock and enforced by ClickHouse's: ClickHouse ahead by more
  than the insert timeout refuses attempts (repeated code 395 errors); the writer ahead extends
  uncertain-attempt waits. Keep both clocks synchronized.
  If some positions
  committed, each producer repairs just its missing rows under the group's byte reservation.
  When nothing committed, retry the same body. ClickHouse 26.6 can answer a retry that it fully
  dropped as already stored with `Invalid partition key size: 0` (code 49). On that answer the writer
  counts the group's rows under its seeds, at most 1,000 seeds per query, and treats the group as
  stored once all its rows are there. If the recent count falls short, check the original
  positions without an age cutoff. Confirming an older duplicate leaves the floor unchanged.

Seeds live in one process. Two servers writing one ClickHouse without Kafka could each store the
same resent batch, so this holds only where one server writes the table: several copies store a
batch sent to more than one of them at least once. The open-source server adds no work for that.

Writers that share one table can be given a `SharedSeeds` (`ClickHouse::sharing`), which the writer
asks once per group, before its insert, about all the group's seeds:

- `New`: no other writer has stored or is writing it. The batch is combined as usual.
- `MaybeStored`: another writer may have stored some of it. The batch is handed back to check its
  stored positions, and only missing rows are written.
- `Writing`: another writer is writing it now. The batch joins a later group after a wait of 50 ms,
  doubling to at most 1 s, and is neither written nor acknowledged meanwhile. An error is treated
  the same way.

A seed answered `New` or `MaybeStored` belongs to the writer until its insert or repair ends, when
the writer calls `done`. An answer for a different number of seeds is not used: the writer calls
`done` for each seed it was given in it, and asks again later, as for `Writing`. Each insert
attempt of a repair runs to its end in a task of its own, holding the seed and its bytes, so a
repair whose caller is cancelled gives its seed back only once that attempt has ended. If an
insert attempt is dropped after its request may have reached ClickHouse and before its end is
known, as when the writer's runtime shuts down, the writer does not call `done` for its seeds: the
hold is the provider's to keep as a stopped writer's. A seed whose grant no attempt has sent yet is
still given back. Set
`ClickHouse::sharing` after `combining` and before the writer's first use; it applies to every
clone. Setting it and starting the writer take one lock, so a clone's first use either starts a
writer that asks, or makes `sharing` refuse. How the writers agree is the implementation's choice,
with two duties: a seed it took for a call that failed or was cancelled is its own to release, and
a hold given to a writer that stopped without calling `done` lasts until that writer's inserts can
no longer be in ClickHouse.

Without `SharedSeeds`, the same holds within one process: a repair's insert attempt keeps the
writer's own claim on the seed until the attempt ends, even when the repair is cancelled. A resend
of the batch waits for it, then reads the stored positions, so it never builds an insert that
overlaps rows the cancelled attempt may still commit.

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
For shared writers, see `writers_sharing_seeds_store_a_batch_sent_to_both_once`,
`a_batch_another_writer_is_writing_waits_for_it_unacknowledged`,
`writers_sharing_nothing_store_a_batch_sent_to_both_at_least_once`,
`an_answer_for_the_wrong_number_of_seeds_gives_back_the_seeds_it_gave`,
`a_cancelled_repair_keeps_its_seed_until_its_insert_attempt_ends`,
`a_seed_taken_alone_gives_back_what_failed_or_miscounted_answers_gave`,
`a_repair_cancelled_while_taking_its_seed_leaves_the_other_writers_hold`,
`a_cold_shared_writer_starts_while_other_inserts_keep_the_table_busy`,
`a_seed_being_marked_done_is_never_granted_as_new`,
`a_grouped_seed_sent_again_while_its_writer_is_done_with_it_is_stored_once`,
`sharing_set_on_a_client_applies_to_its_clones`,
`sharing_and_a_clones_first_use_never_leave_the_seeds_unasked`,
`sharing_is_refused_without_combining_or_twice_and_keeps_the_first_provider` and, against ClickHouse,
`writers_sharing_seeds_store_every_position_once_in_clickhouse`,
`a_cancelled_shared_repair_holds_its_seed_until_its_own_insert_ends_in_clickhouse`,
`a_cancelled_repair_without_sharing_keeps_its_claim_until_its_attempt_ends_in_clickhouse`,
`a_shared_repair_cancelled_between_its_inserts_hands_over_only_once_its_attempt_ends`,
`a_cold_shared_writer_starts_while_another_insert_is_queued_in_clickhouse`,
`a_seed_taken_alone_after_failed_and_miscounted_answers_is_stored_once_in_clickhouse`,
`a_cold_shared_writer_waits_for_a_stopped_writers_insert_then_repairs_only_the_gap`,
`a_seed_taken_alone_and_cancelled_while_the_hook_replies_is_stored_once_in_clickhouse`,
`a_writer_whose_runtime_stops_mid_insert_keeps_that_seed_held_in_clickhouse`,
`a_request_held_past_its_deadline_is_refused_when_it_reaches_clickhouse`,
`a_writer_restarted_over_a_large_table_looks_only_at_each_batchs_event_times`,
`a_proxy_error_for_a_request_it_still_holds_keeps_the_seed_until_the_deadline`,
`a_writer_clock_3_s_off_is_refused_or_waits_for_clickhouses_clock`,
`a_timed_out_insert_keeps_its_slot_until_clickhouse_finishes_it`,
`leading_columns_with_quoted_types_pass_the_deadline_in_clickhouse`,
`leading_columns_named_like_statement_parts_are_stored_in_clickhouse`,
`a_fenced_attempt_sent_again_with_the_same_body_is_stored_once` and
`an_insert_the_writer_gave_up_on_is_waited_for_until_clickhouse_finishes_it`.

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
keep their arrival order, so the same rows always produce the same block. A writer whose rows start
with one `LowCardinality(String)` column of its own, before the table's columns, writes to a table
whose key starts with that column: its rows sort by that column first, then by the four above, and
keep their arrival order where the whole key ties. ClickHouse then neither parses rows nor sorts the
part. Each batch's events are written by column as they are decoded, so the block gathers values
without parsing rows. A column at its type's default (zero or the empty string) in every row of the
group is left out of the block and of the insert's column list, and ClickHouse fills it with that
same default; the events table declares no other default for these columns. The sort key's columns
and a writer's own leading columns are always sent. Reserve the output and sorting workspace before
building a block. Keep the output charged through retries. When space is unavailable, a column type
is unsupported or a time is past the sort key's range, send the group as RowBinary, written once
from the same columns and shared by every attempt. A single batch above the grouping threshold
goes straight to RowBinary without waiting for more batches.

A group closes after 1 s or at 64 MiB, whichever comes first, and never on a row count. A group
holds batches of the same columns. Each column layout (OBS-READ-9) has its own open group with its
own wait and size, so narrow and wide batches arriving interleaved each join their own group
rather than closing the other's. A group whose wait has ended takes no more batches, even when
sending another group delayed it. With no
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
`interleaved_narrow_and_wide_batches_each_join_the_group_of_their_columns`,
`each_layout_keeps_its_own_wait_while_the_other_keeps_arriving`,
`a_group_whose_wait_ended_while_another_was_sent_takes_no_more_batches`,
`a_consumer_with_both_layouts_under_a_full_budget_drains_once_every_position_is_stored`,
`a_group_closes_on_its_bytes_and_never_on_a_row_count`,
`a_group_closes_after_the_open_source_wait`,
`with_unpacked_room_for_one_batch_each_group_closes_on_its_wait` and
`an_oversized_singleton_does_not_wait_or_allocate_a_native_block`.

Verified by: [combine.rs](../../crates/struct-observations/src/combine.rs)
Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

See `rows_come_out_by_column_in_the_tables_order`,
`a_leading_column_before_the_tables_own_leads_the_order`,
`pieces_give_the_block_their_joined_rows_give`, `rows_that_do_not_parse_are_refused`,
`a_dictionary_past_256_values_takes_wider_indexes`, `columns_default_in_every_batch_are_left_out`
and `the_rowbinary_body_is_the_header_and_rows_at_their_exact_length`.

Verified by: [native.rs](../../crates/struct-observations/src/native.rs)

See `combined_batches_share_one_events_insert_and_a_resent_seed_is_stored_once`,
`combined_rows_are_built_only_within_the_writers_byte_bound` and, against ClickHouse,
`a_leading_column_orders_a_combined_native_block_in_clickhouse`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

## OBS-READ-9 — Store up to 121 fields, the first eight as before

Write an encoding's first eight fields to the numbered slots and `StatePack`, as before, and each
later field to the next element of its type's tail array, with its state in `TailStates` (see
[STORE-READ-5](storage.md#store-read-5--read-every-field-of-a-typed-record-up-to-121)). A field the
record could not read keeps its element as its type's zero value, so later fields of the type stay
at their own index. A definition of more than 121 fields is refused as `signature_mismatch`.
Publication refuses such a definition first when a draft offers it, with the same limit
([OBS-10](../product/observations.md#obs-10--refuse-an-event-or-span-wider-than-struct-stores)); one
published before that check, or restored, can still reach the writer from an SDK holding an older
package.

Name the tail columns only in a batch where some record has more than eight fields. Every other
batch writes the same columns and bytes as before the tail existed, so narrow events cost nothing
extra and keep the `Native` insert (OBS-READ-8). A batch with the tail goes as RowBinary, because
the `Native` block has no array columns, and it is grouped only with batches of the same columns.
The combined writer keeps such a batch's rows whole, as the RowBinary written for it, and joins them
into the group's body unchanged, whatever types a deployment's leading columns have.

See `fields_after_the_eighth_go_to_the_tail_up_to_121`.

Verified by: [typed.rs](../../crates/struct-observations/src/typed.rs)

See `events_of_up_to_121_fields_are_stored_with_a_tail_and_122_are_refused` and
`wide_batches_joined_in_one_insert_beside_a_native_one_are_stored_once_in_clickhouse`: two wide
batches arriving together are stored in one RowBinary insert beside the narrow batch's Native
insert, each position once. A lost answer leaves both batches unacknowledged until the attempt has
settled and stored positions confirm every row, or any missing rows have been repaired.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

A writer without a combiner, the one the consumer on Kafka runs, keeps the planned inserts' limits of
16 MiB, 65,536 rows and 100 record days. The writer sends each planned insert whole and retries that
insert with the same bytes; it acknowledges the batch after all its inserts are stored. A batch whose
narrow events an earlier version stored in the head layout is a different insert, so those events
are stored again, as [the upgrade guide](../../docs/self-hosting/backups-and-upgrades.md) says.

See `without_a_combiner_wide_event_batches_are_resent_whole_in_the_same_bytes`.

Verified by: [in_process.rs](../../crates/struct-observations/tests/in_process.rs)

A writer whose tables have not yet run migration 0042 calls
`struct_observations::typed::set_tail_columns(TailColumns::Absent)` once at startup, as a reader
of those tables does in `struct-ql`. It then writes as before the tail existed: an event of more
than eight fields is refused as `signature_mismatch` and dead-lettered, and so is a span with any
contribution of more than eight fields, whole, its narrow contributions included. The records
beside them are stored in the head layout, their batch is acknowledged, and no insert names a tail
column. Without the setting, such a writer would name the tail columns,
ClickHouse would refuse every attempt of that insert, and the batch would never be acknowledged.
The default is `TailColumns::Available`.

See `records_of_more_than_eight_fields_are_refused_and_the_rest_keep_the_head_columns` and,
against ClickHouse at migrations 0001 to 0041,
`wide_records_are_dead_lettered_whole_before_the_tail_columns`.

Verified by: [tail_columns_absent.rs](../../crates/struct-observations/tests/tail_columns_absent.rs)
