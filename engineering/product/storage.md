---
covers:
  - docs/observability/query-language.mdx
  - docs/observability/query.mdx
  - crates/struct-store/**
  - crates/struct-telemetry/**
  - crates/struct-server/src/stores.rs
  - crates/struct-server/tests/stores.rs
  - crates/struct-ql/**
  - crates/struct-api/src/routes/telemetry*
  - crates/struct-api/src/store/telemetry/**
  - crates/struct-api/tests/telemetry*
  - crates/struct-api/tests/room*
  - docs/self-hosting/backups-and-upgrades.md
  - docs/self-hosting/limits.md
---
# Persistent state and telemetry answers

Struct keeps installation state in PostgreSQL and telemetry in ClickHouse. See
[backups and upgrades](../../docs/self-hosting/backups-and-upgrades.md) before changing versions.

## STORAGE-1 — Repeating an upgrade preserves existing state

`struct-server migrate` brings both databases to the versions carried by the binary. Starting again
against the same databases should leave one ledger entry per applied migration in each. Existing rows
survive an upgrade. A partially completed upgrade may leave the stores at different versions, so check
both before serving.

See `migrate_brings_both_databases_to_head_and_again_changes_nothing`.

Verified by: [stores.rs](../../crates/struct-server/tests/stores.rs)

## STORAGE-2 — Identify the owner of a blocked migration

If a ClickHouse migration is still locked at the end of the wait, report the holder. A slow migration
and an abandoned lock can look identical. Confirm the owner has stopped before using
`struct-server migrate --unlock HOLDER`. Supplying the wrong holder must leave the lock intact. After
clearing a stale lock, rerun migration.

See `a_lock_left_by_a_dead_process_is_named_and_cleared_only_by_hand`.

Verified by: [stores.rs](../../crates/struct-server/tests/stores.rs)

## QUERY-LIMIT-8 — Report capacity separately from query failure

If a required telemetry read exhausts its wait for ClickHouse capacity, `POST /api/telemetry/query`
returns 503 with `telemetry_query_busy` and `Retry-After: 5`. A query that exceeds its own memory limit
gets its query error with a null result. Retrying an oversized query unchanged will not reduce its
memory demand.

See `a_read_refused_for_capacity_answers_busy_with_its_retry_after` and
`a_read_over_its_own_memory_limit_answers_its_error`.

Verified by: [telemetry_query_runner.rs](../../crates/struct-api/tests/telemetry_query_runner.rs)

## QUERY-1 — Keep absent values distinct from failed reads

For an error rate calculated as error logs divided by total logs, a range with no logs yields two zero
counts and a null rate. A failed read of the error count ends the run with the failure text before
requesting the total. Neither case justifies reporting a measured error rate of zero.

See `with_no_logs_in_the_range_both_counts_are_zero_and_the_rate_has_no_value` and
`a_failed_read_ends_the_run_with_its_text_and_reads_nothing_more`.

Verified by: [installation.rs](../../crates/struct-ql/tests/installation.rs)

## QUERY-2 — Preserve the first page's time window

A continuation of a relative query uses the time window resolved on page one. Resume after the last
returned row using the tiebreakers for that ordering. For example, equally slow spans need span ID and
then trace ID to decide which rows follow. Running the query again against a moving window can skip a
tied result.

See `the_next_page_reads_the_first_page_s_window_after_its_last_service_and_is_the_last` and
`slowest_raw_spans_page_past_timeout_ties_by_span_id_then_trace_id_to_the_last`.

Verified by: [installation.rs](../../crates/struct-ql/tests/installation.rs)
