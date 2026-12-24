---
covers:
  - docs/observability/instrumentation/python.mdx
  - sdks/python/src/struct_sdk/core.py
  - sdks/python/src/struct_sdk/_observations/**
  - sdks/native/native/capture-core/**
  - sdks/native/native/python/**
  - sdks/native/native/src/**
  - sdks/native/native/delivery-core/**
  - sdks/native/native/observation-core/**
---

# Python Observations

Activation and polling run outside application calls. The native runtime reads, aggregates and delivers Observation outputs within a process-owned lifetime.

## SDK-PY-108 — Public init owns one Observation lifetime per process

Activation owns configuration, discovery, validated plans, hooks, output registration and shutdown
in the current process. Deferred workers must create fresh services. An unsupported interpreter
reports why capture is unavailable while ordinary telemetry continues.

See the test `test_deferred_workers_capture_with_fresh_process_owned_services`.

Verified by: [test_observation_init_native.py](../../sdks/python/tests/test_observation_init_native.py)

## SDK-PY-111 — One credential can send telemetry and fetch configuration

To send telemetry and fetch configuration and artifacts with one credential, use a signed ingest
key or a signed API key with both `telemetry:write` and `observations:read`. In either case, the
read grant must cover the service and environment. A legacy opaque API key cannot send telemetry.
See the [key guide](../../docs/self-hosting/keys.md) for scopes and grants.

The SDK skips configuration requests for unsigned ingest-only keys and reports
`configuration_forbidden` with `ingest_only_key`. For an API key without the read scope, the
server returns 403 and the SDK reports `configuration_forbidden` with `api_key_scope_required`.

See `test_an_ingest_key_made_before_signing_never_polls`,
`test_a_signed_ingest_key_polls_with_itself_as_the_bearer` and
`test_an_sk_key_without_the_scope_is_found_out_by_its_403` in the SDK, and
`a_signed_key_sends_and_reads_only_what_its_scopes_allow` on the server.

Verified by: [test_observation_config.py](../../sdks/python/tests/test_observation_config.py)

Verified by: [server scope checks](../../crates/struct-server/tests/server.rs)

## SDK-PY-115 — Observations can be switched off and their poll interval configured

Enable Observations by default. Explicit `observations` overrides `STRUCT_OBSERVATIONS` (off, false
or 0). When disabled, start no capture threads or fork hooks. Resolve
`observations_poll_interval_seconds` before `STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS`, default to
2 seconds and clamp positive values to 0.5–300 seconds. Invalid values use the default. Healthy
polls jitter by ±20%. Failed polls back off with jitter up to the greater of 30 seconds and the
configured interval. Respect a longer Retry-After.

See the test `test_observations_false_skips_runtime_threads_and_fork_hooks`.

Verified by: [test_observation_init.py](../../sdks/python/tests/test_observation_init.py)

## SDK-PY-103 — Native outputs go only to Struct

Send native event, span and metric outputs only to Struct. Bypass host processors to keep captured
data out of unrelated exporters. Suppress capture when the application’s policy requires it and
preserve host interrupts.

See the test `test_public_init_native_event_goes_only_to_struct_whatever_the_host_policy`.

Verified by: [test_observation_init_native.py](../../sdks/python/tests/test_observation_init_native.py)

## SDK-PY-104 — Observation spans preserve the application's context and outcome

Correlate a paired span with the selected parent, preserve the application’s context and restore it
on return or unwind. Leave results and escaping exceptions unchanged even if recording fails.

See the test `test_a_paired_span_is_captured_natively_with_its_contributions`.

Verified by: [test_observation_spans_native.py](../../sdks/python/tests/test_observation_spans_native.py)

## SDK-PY-109 — Span context follows suspension and resume

Keep paired spans associated with their own coroutine or generator across suspension. Remove active
context while suspended, restore it for the matching resume and finish once at terminal return or
unwind.

See the test `test_coroutine_span_matches_one_written_by_hand`.

Verified by: [test_observation_suspension_native.py](../../sdks/python/tests/test_observation_suspension_native.py)

## SDK-PY-105 — Observation metrics aggregate natively, bounded per instrument

Aggregate counters, up-down counters, histograms and gauges in bounded native tables for the SDK
instance. Compatible outputs using one instrument and attribute schema share series. After 2,000
ordinary series, aggregate additional label sets in overflow. Masked labels cannot distinguish two
series.

See the test `test_every_instrument_aggregates_natively_and_arrives_as_todays_otlp`.

Verified by: [test_observation_native_metrics.py](../../sdks/python/tests/test_observation_native_metrics.py)

## SDK-PY-106 — Observation conditions remain bounded and recover explicitly

Track up to 128 conditions and 256 pending transitions independently of capability. The default
heartbeat is four minutes. Report changes promptly, repeat unchanged conditions on the heartbeat and
signal recovery explicitly. Use the SDK log path only if native delivery has never taken ownership
in this lifetime.

When the configuration server advertises `X-Struct-Health-Detail: 1`, a refused Python target
can add a `struct.observations.health.detail` record alongside the unchanged condition. Match
the stream, condition key and process sequence. Only fixed diagnostic codes and explanations
travel, never local discovery text containing application names. A missing detail does not
resolve the condition. Discovery never calls or unwraps arbitrary objects to diagnose them.

Verified by: [test_refused_python_targets_send_only_fixed_details_to_capable_servers](../../sdks/python/tests/test_observation_compact_events.py)

See the test `test_an_unchanged_condition_waits_for_the_heartbeat_and_a_change_goes_out_at_once`.

Verified by: [test_observation_health.py](../../sdks/python/tests/test_observation_health.py)

Native delivery queues condition records in a health lane of their own, up to 16,384 records and
4 MiB, and sends them from a sender of their own. A report never waits behind captured data or its
retries, and a full capture allowance never refuses one. A health batch becomes due once its oldest
record has waited 50 ms, or the ring's batching delay when that is shorter. The one health sender
sends batches in turn, so a due batch can still wait for an earlier health delivery and its
retries. The lane
refuses at its own bounds and counts each refusal in the lane's `health_*` counts, as a processor
loss in self-metrics (SDK-PY-107) and against the record's definition in a subsequent batch
trailer, subject to the trailer's counter limit. A record lost because its batch can't be built is
counted in the lane's `health_*` counts and against its definition in a subsequent batch trailer
too; self-metrics count it as processed, with the exporter error `encode_failed`.
The configuration request's admission refusals remain the capture ring's; its delivery status
counts the health sender's answers with the data sender's.

See the test `test_a_health_report_arrives_while_the_data_sender_retries_a_failing_batch`.

Verified by: [test_observation_rust_delivery.py](../../sdks/python/tests/test_observation_rust_delivery.py)

## SDK-PY-107 — Self-metrics count processing and terminal export separately

Count processor loss separately from terminal export outcomes. A record discarded before handoff is
only a processor loss. A retry does not add another terminal export. A rearmed child reports its own
counters. Health records count as log records too: the health lane's refusals as processor losses,
and its sender's answers as terminal export outcomes.

See the test `test_standard_metrics_count_processing_before_export_and_retries_once`.

Verified by: [test_observation_health.py](../../sdks/python/tests/test_observation_health.py)

## SDK-PY-97 — Observation records enter only the native queue, whose threads start when Observations need them

Route Observation records through the native queue. Start delivery threads on demand and keep export
work out of the capture callback. Recording ordinary spans remains independent of native
availability.

See the test `test_compact_batches_rebuild_the_records_the_calls_made`.

Verified by: [test_observation_compact_events.py](../../sdks/python/tests/test_observation_compact_events.py)

## SDK-PY-98 — The native queue charges one fixed allowance, refuses at once at its limits and never evicts

Charge events and spans against one allowance of 10,000 records and 32 MiB. Reject immediately at
either bound. Native health has its own bounded lane (SDK-PY-106), never charged to this allowance. Moving work from the ring to a sender must never make its memory look
free.

See the test `test_python_and_native_exports_share_one_budget`.

Verified by: [test_event_batches.py](../../sdks/native/tests/test_event_batches.py)

## SDK-PY-99 — One terminal outcome per delivered record

Run at most two senders: one for the ring's batches and one for health batches only. Limit ring
batches to 512 records or 1 MiB. Retry transport errors and HTTP 429, 502, 503 and 504 within one
60-second batch budget, for health batches as for the ring's. Honor Retry-After, resend identical
bytes and count one final outcome per record.

See the test `a_retried_batch_resends_the_same_bytes_until_accepted`.

Verified by: [tests.rs](../../sdks/native/native/delivery-core/src/delivery/tests.rs)

The ring's sender probes the route at startup, before its first batch. The health sender can
finish a batch before that probe returns, so an empty queue says nothing about probe completion.
To check a proxy change, wait for the probe result and the first batch, refresh routing, then
verify that the second batch reaches the receiver without another connection to the original
proxy.

See the test `test_the_proxy_comes_from_the_environment_as_requests_reads_it_and_follows_it`.

Verified by: [test_observation_rust_delivery.py](../../sdks/python/tests/test_observation_rust_delivery.py)

## SDK-PY-100 — A capture never blocks or raises into the host, and shutdown keeps its deadline

Refuse capture rather than waiting for capacity. Contain SDK failures and release the interpreter
lock during blocking shutdown waits so other threads can run. A stalled receiver cannot extend the
shutdown deadline.

See the test `test_the_shutdown_wait_for_a_hung_receiver_lets_other_threads_run`.

Verified by: [test_observation_rust_delivery.py](../../sdks/python/tests/test_observation_rust_delivery.py)

## SDK-PY-101 — Observation batches are gzip, and the host can't change their encoding

Compress a batch once with gzip level 1. Preserve its encoded body on retry so an ambiguous first
response cannot change the content of a resubmission.

See the test `test_an_unknown_definition_answer_is_retried_with_the_same_bytes`.

Verified by: [test_observation_compact_events.py](../../sdks/python/tests/test_observation_compact_events.py)

## SDK-PY-102 — A capture cuts a long string at 4,096 bytes and refuses a record over 64 KiB

Cut strings at a UTF-8 boundary within 4,096 bytes. A truncated value is distinct from an exact
match for its prefix. Refuse ring records over 64 KiB including the 16-byte ring header.

See the test `test_a_string_over_the_limit_is_sent_cut_and_compares_unequal_to_a_shorter_one`.

Verified by: [test_observation_init_native.py](../../sdks/python/tests/test_observation_init_native.py)
