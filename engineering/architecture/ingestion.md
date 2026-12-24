---
covers:
  - crates/struct-ingest/**
  - crates/struct-server/src/ingest.rs
  - crates/struct-server/src/keys.rs
  - crates/struct-server/src/kafka.rs
  - crates/struct-server/src/definitions.rs
  - crates/struct-server/tests/server.rs
  - docs/self-hosting/sending-data.md
  - docs/self-hosting/kafka.md
  - docs/self-hosting/limits.md
---
# Admission, forwarding and queue ownership

## OTLP-19 — Resolve one credential for the request

`ingest_key` gives `x-struct-ingest-key` precedence. Only if it is absent may the handler take an ingest
key or a signed API key from a Bearer header. The bearer scheme is case insensitive. An opaque API key
cannot authorize an export. This avoids trying a second identity after the first fails.

See `ingest_key` in [header selection](../../crates/struct-ingest/src/admission.rs) and the request test
`otlp_with_the_installations_key_is_forwarded_with_nothing_added`.

Verified by: [request tests](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-6 — Require a live record after signature verification

Reject a fabricated signature before looking up the hash. A signed API key must match the installation
and a live record of the correct kind and signing key ID, with `telemetry:write`. Keep accepted and
refused answers by hash, up to 10,000 entries. A store error must remain an error so a transient outage
cannot populate the refusal cache.

See `a_key_the_installation_never_signed_costs_no_read` and
`signed_api_keys_need_a_matching_live_scoped_record`.

Verified by: [keys.rs](../../crates/struct-server/src/keys.rs)

## OTLP-8 — Forward only the payload and its content type

Undo gzip after authorization. Preserve the decoded bytes and the sender's content type when forwarding
to the collector. Drop sender credentials and the original content encoding. A request with invalid
credentials and corrupt gzip must fail authentication before decompression.

See `otlp_with_the_installations_key_is_forwarded_with_nothing_added` and
`a_wrong_or_missing_key_is_refused_before_anything_is_decoded`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## OTLP-17 — Validate before queuing OTLP

A queued export has no synchronous collector response. Before enqueueing protobuf, check the wire
format and nested messages. A truncated nested message gets 400 with no record queued. Skip
well-formed unknown fields so newer exporters can add them.

For JSON, check the first value only. Accept an object or `null`. Each occurrence of the signal's
resource field (such as `resourceSpans` or `resource_spans`) must hold an array or `null`. The
collector handles deeper shapes and can still skip and count a decode failure after enqueueing.
Direct forwarding leaves decoding entirely to the collector.

See `on_a_queue_sink_otlp_is_checked_and_queued_with_no_headers` in
[queue admission](../../crates/struct-ingest/src/installation/tests.rs), plus
`unknown_fields_are_skipped`, `a_bad_nested_message_fails`, `json_bodies` and `collector_0_161_json`.

Verified by: [protobuf and JSON checks](../../crates/struct-ingest/src/otlp_check.rs)

## INTAKE-1 — Charge in-process records until the consumer releases them

With no brokers, the server queues all-native Observation batches in memory. A 202 acknowledges
enqueueing. Dequeueing transfers ownership of the byte charge to the consumer. It must still count while
a write stalls. With space for one record, holding it blocks the next send until room returns or the
one-second enqueue timeout gives a retryable 503. Only a fresh retry may enqueue the refused batch.

See `a_full_queue_answers_503_until_the_consumer_lets_go`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## INTAKE-3 — Refuse batches at admission while the in-process queue is nearly full

When the server runs the in-process queue, an Observation batch request is refused with a retryable 503
before its body is read once the queue holds 90% of its bytes. A native (`SOC2`) batch admitted into a
full queue would hold its in-flight permit, its body and its decoded batch for up to the one-second
enqueue timeout and then get the same 503. The rule also refuses compact (`SOC1`) batches, although they
are rebuilt into OTLP and forwarded without waiting on this queue: admission is decided before the body
is read, when the format is not yet known, so one rule covers every batch request. OTLP requests do
not wait on this queue and are admitted as before. For example,
with room for one record, holding it refuses the next batch request, even one whose body is not a batch,
while OTLP traces are still forwarded.

These refusals have their own counter (`refused_queue_full`), apart from requests refused at the
in-flight limit. Every 10 s totals interval in which any were refused, the server logs one warning,
`Observation batches refused: the queue is full`, with that interval's count (`refused`) and the
running total (`refused_total`). An interval without one logs nothing.

See `a_nearly_full_queue_refuses_batches_before_their_bodies_are_read`,
`batches_are_admitted_below_the_admission_share_and_refused_at_it` and
`queue_refusals_are_logged_apart_once_per_interval_and_not_while_idle`.

Verified by: [tests.rs](../../crates/struct-ingest/src/installation/tests.rs)

## INTAKE-2 — Bound the wait for a broker acknowledgement

When brokers are configured, route OTLP and native batches through Kafka. The producer must end a send
that receives no acknowledgement within its own timeout. A broker outage must leave the runtime free to
serve other work, including readiness requests.

See `a_send_the_brokers_do_not_acknowledge_fails_by_its_own_bound` and
`a_wait_for_the_brokers_leaves_the_one_worker_to_the_other_tasks`.

Verified by: [kafka.rs](../../crates/struct-server/src/kafka.rs)
