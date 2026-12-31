---
covers:
  - contracts/sil/config/**
  - contracts/sil/field-states/**
  - contracts/sil/health/**
  - contracts/sil/record/**
  - contracts/sil/wire/format2/**
  - contracts/sil/check_contracts.py
  - sdks/native/native/observation-core/**
  - sdks/native/native/observation-wasm/**
  - sdks/native/native/.cargo/config.toml
  - sdks/native/native/delivery-core/**
  - sdks/native/native/src/event_*.rs
  - sdks/native/native/src/config_package.rs
  - sdks/native/native/src/metrics/**
  - sdks/native/native/src/spans/**
  - sdks/native/native/src/otlp_encode.rs
  - sdks/native/native/src/waiting_spans.rs
  - sdks/native/native/ruby-ext/**
  - sdks/native/ruby/**
  - crates/struct-observation-codec/src/**
  - contracts/sil/encoding/**
---

# Shared Observation data and delivery

The shared Rust core owns runtime-independent plans, records and aggregation. Adapters supply runtime access and writer ownership. The WebAssembly crate exercises the shared semantics in a reference harness. The Node.js SDK runs its JavaScript implementation.

## NATIVE-CORE-1 — Validate bounded configuration streams

Stop decompression when output exceeds the declared size. Do not wait until the end of an untrusted
compressed input to discover it exceeds the staging allowance.

See the test `a_payload_inflating_past_its_declared_size_stops_within_a_chunk`.

Verified by: [config_package.rs](../../sdks/native/native/observation-core/src/config_package.rs)

## NATIVE-CORE-2 — Require a single writer

Each producer must prove exclusive write access. Preserve one publication order across writer types
and give the ring a single reader. A different runtime may supply a different proof without changing
how records drain.

See the test `the_ring_takes_any_one_writer_proof_and_keeps_one_order`.

Verified by: [event_ring.rs](../../sdks/native/native/observation-core/src/event_ring.rs)

## NATIVE-CORE-3 — Keep capture independent of drain speed

Never block a producer behind a reader holding a batch. When capacity is exhausted refuse the new
record instead of moving it to an unbounded side queue.

See the test `a_held_reader_never_blocks_or_diverts_a_capture`.

Verified by: [event_queue.rs](../../sdks/native/native/delivery-core/src/event_queue.rs)

## NATIVE-CORE-4 — Keep metrics bounded

Overflow when the series table or storage arena fills. Allocating a larger table in a hook would
turn high-cardinality input into application latency and unbounded allocation.

See the test `a_full_table_or_arena_overflows_and_never_grows`.

Verified by: [tests.rs](../../sdks/native/native/observation-core/src/metrics/tests.rs)

## NATIVE-CORE-5 — Exchange tables only with capacity

Require a spare table and an empty handoff before swapping the active metric set. A delayed encoder
cannot cause the producer to overwrite earlier measurements.

See the test `the_swap_needs_a_spare_and_an_empty_handoff`.

Verified by: [tests.rs](../../sdks/native/native/observation-core/src/metrics/tests.rs)

## NATIVE-CORE-6 — Honor withdrawal between attempts

Recheck authorization before a retry. A withdrawn batch settles as retired even if the next attempt
would have exhausted its retry budget.

See the test `a_withdrawn_batch_settles_retired_before_its_next_attempt`.

Verified by: [tests.rs](../../sdks/native/native/delivery-core/src/delivery/tests.rs)

## NATIVE-CORE-7 — Respect the batch deadline

If Retry-After would exceed the remaining budget, terminate the batch without another request.
Sleeping beyond the deadline would retain memory without a permitted send.

See the test `a_retry_after_past_the_budget_ends_the_batch_at_once`.

Verified by: [tests.rs](../../sdks/native/native/delivery-core/src/delivery/tests.rs)

## NATIVE-CORE-8 — Settle charged work once

Account for a batch already held by Rust at shutdown. Give it one terminal outcome and return its
budget once even if a sender still owns the work.

See the test `shutdown_ends_a_rust_held_batch_once_and_releases_its_budget`.

Verified by: [event_queue.rs](../../sdks/native/native/delivery-core/src/event_queue.rs)

## NATIVE-CORE-9 — Check the wire contract independently

Drive entry, return and throw through the reference harness and decode the drained batch with the
shared codec. Agreement on in-memory values alone cannot establish interoperable bytes.

See the test `a_guarded_call_captures_enter_return_and_throw_and_drains_a_batch_the_codec_reads`.

Verified by: [node_core.rs](../../sdks/native/native/observation-wasm/tests/node_core.rs)

## NATIVE-CORE-10 — Preserve ordinary OTLP encoding

The native OTLP fast path must produce the same requests as the Python encoder, including redacted
attributes. This path exports ordinary spans and logs independently of compact Observation delivery.

Python's batch processor owns each queue entry. The compiled module watches at most 1,000
entries through weak references. When a span with no local parent ends, encode up to 100
earlier spans from that thread, keeping their resource and instrumentation scope for grouping
at upload. Pack only when the queue holds the sole reference to the readable span. Leave shared,
unfinished or unsupported spans for the worker. Python's collector can follow references from
each entry and the checked resource and scope cache, so cycles can be collected after eviction
or upload. If native grouping fails, OpenTelemetry groups the batch once. Struct replaces
marked placeholders in that request without calling the application's grouping methods again.

See `test_waiting_spans_go_out_as_the_same_bytes`, `test_fallback_groups_custom_resources_only_once`
and `test_a_processor_cannot_leave_a_cycle_after_the_queue_drops_a_span`.

Verified by: [test_otlp_encode.py](../../sdks/native/tests/test_otlp_encode.py)

Verified by: [test_waiting_spans.py](../../sdks/python/tests/test_waiting_spans.py)

## NATIVE-CORE-11 — Keep Ruby reads passive

Read supported Ruby string representations without calling application methods. Bound long strings
at a complete character so a truncated prefix remains decodable.

See the test `test_strings_read_utf8_forms_and_call_no_method`.

Verified by: [native_test.rb](../../sdks/native/ruby/test/native_test.rb)

## NATIVE-CORE-12 — Respect Ruby process ownership

A forked child must record nothing through the parent’s runtime. Reusing its writer could corrupt
shared accounting or block on an inherited lock.

See the test `test_a_forked_child_records_nothing_through_its_parents_runtime`.

Verified by: [native_test.rb](../../sdks/native/ruby/test/native_test.rb)

## NATIVE-CORE-13 — Deliver health apart from captured data

A host can give health records a lane of their own. They wait in a bounded queue with the host's
record, byte and delay limits, never charged to the capture budget, and leave on a sender of their
own under their own retry policy. A health report then never waits behind captured data or its
retries, and a full ring never refuses one. Health batches take the stream's next sequence and
carry its trailer like any other batch. A host that does not turn the lane on keeps two data
senders and no health sender.

Health batches have no send gate. A host's withdrawal, permit and first-write fence govern captured
data only, so health still reports while the data it describes is withheld. The lane's refusals,
and any record lost because its batch can't be built (`encode_failed`), are counted in its own
`health_*` counts and against the record's definition in the trailer, not in the ring's admission
refusals a host reports on its configuration request. Delivery status
counts the health sender's latest success or failure with the data senders', ordered by when each
happened.

See the test `a_health_batch_is_sent_while_the_data_sender_waits_on_a_hung_receiver`.

Verified by: [tests.rs](../../sdks/native/native/delivery-core/src/delivery/tests.rs)
