---
covers:
  - crates/struct-store/**
  - crates/struct-telemetry/**
  - crates/struct-server/src/stores.rs
  - crates/struct-server/tests/stores.rs
  - crates/struct-ql/**
  - crates/struct-api/src/store/telemetry/**
  - crates/struct-api/src/routes/telemetry*
  - crates/struct-api/tests/room*
  - crates/struct-api/tests/rollup_cache.rs
  - crates/struct-api/tests/telemetry*
  - scripts/store-tests.sh
  - docs/self-hosting/backups-and-upgrades.md
  - docs/self-hosting/limits.md
  - crates/struct-api/tests/*_clickhouse.rs
  - crates/struct-api/tests/clickhouse_support/**
  - crates/struct-api/tests/reads_support/**
---
# Migration and read consistency

The stores have different recovery mechanisms. PostgreSQL rolls back a failed migration run. ClickHouse
may already have applied individual statements. A restart must work from either state.

## STORE-PG-1 — Keep pending migrations and their ledger in one transaction

Take the configured schema's transaction advisory lock and run pending statements and updates to
`_sqlx_migrations` within that same transaction. If migration two references a nonexistent type, even
the table created by migration one in this run must disappear. A successful upgrade applies only pending
files and preserves existing data.

See `a_failing_migration_keeps_nothing_of_the_run` and
`an_upgrade_applies_only_what_is_pending_and_keeps_the_rows`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-PG-2 — Isolate installations across pooled connections

Set the search path and lock timeout locally to the transaction. Keep the ledger in the installation
schema and use unnamed parameterized statements. A transaction pool may give the next transaction a
different session or reuse a connection with temporary objects. Neither case may redirect a migration.
Independent schemas must be able to migrate concurrently.

See `installations_in_two_schemas_are_independent` and
`a_temporary_table_on_a_reused_connection_captures_nothing`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-PG-3 — Detect incompatible migration history

By default refuse a schema with a migration newer than the binary. The library option
`allow_newer_database` accepts later versions for compatible changes. It must still reject a changed
checksum for a known migration. Append a corrective migration so an existing installation and a fresh
one can converge.

See `a_newer_or_changed_database_is_refused`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-CH-1 — Make every migration statement safe to repeat

Record the migration checksum only after the last statement succeeds. On restart replay the entire
unrecorded file, including any prefix already applied. Use idempotent DDL such as
`CREATE TABLE IF NOT EXISTS`. The partial-run test keeps existing objects, removes selected tables and
views and clears the ledger before running again.

See `a_migration_that_stopped_part_way_runs_again_to_the_end` and
`a_changed_migration_or_a_newer_database_is_refused`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-CH-2 — Check lock ownership throughout migration

Creating `struct_migrations_lock` elects a single writer. The table comment identifies the holder.
Recheck ownership before each statement and stop if the lock disappears. A waiter cannot safely replace
an old lock based only on age because the original holder may resume. On an orderly stop release the
lock so the next runner can finish.

See `a_lock_dropped_from_under_its_holder_stops_it` and
`a_run_asked_to_stop_part_way_releases_the_lock_and_the_next_finishes`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-CH-3 — Suppress immediate replays of identical inserts

A collector can lose an acknowledgement after a successful insert. The runner configures a 10,000-block
deduplication window on plain writer tables. The collector waits for asynchronous inserts and requests
deduplication. Replaying an identical batch inside the window should leave a single copy. Changing the
batch contents or retrying outside the window has no such guarantee.

See `an_insert_sent_again_is_stored_once`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-READ-1 — Spend wait time only on required reads

Retry ClickHouse error 202 for a user's simultaneous query cap. Other failures, including a server-wide
cap, get no such wait. The default wait is 20 seconds, shortened to preserve execution time before the
caller's deadline. Optional catalog reads and estimates get one attempt so they cannot spend the time
needed for the answer.

See `only_the_login_s_query_cap_is_waited_out`,
`a_call_s_deadline_cuts_the_wait_to_what_it_leaves_after_a_whole_query` and
`an_advisory_read_and_a_read_without_a_wait_are_tried_once`.

Verified by: [room.rs](../../crates/struct-api/src/store/telemetry/room.rs)

## STORE-READ-2 — Join rollups and raw data at one boundary

When a catalog refresh encounters capacity pressure and the previous catalog is reused, preserve its
coverage boundary. For a count from 19:59 to 20:01 with rollup coverage to 20:00, the rollup segment
ends exactly where the raw segment starts at 20:00. Advancing that boundary on the strength of the clock
can silently lose recent events.

See `a_busy_recheck_preserves_the_rollup_boundary_and_the_raw_tail`.

Verified by: [room_advisory.rs](../../crates/struct-api/tests/room_advisory.rs)

## STORE-READ-3 — Apply reader scope to discovery and suggestions

When a reader hides an attribute prefix, keep matching keys and values out of catalog responses. Check
resource attributes as well as record attributes. A misspelled hidden field must not reveal the actual
field through a spelling suggestion. Test against an unrestricted reader of the same data to distinguish
effective filtering from an empty fixture.

See `keys_the_scope_holds_back_are_in_no_catalog_answer`.

Verified by: [reader_scope_clickhouse.rs](../../crates/struct-api/tests/reader_scope_clickhouse.rs)

## STORE-READ-4 — Size successive windows from actual reads

Time-ordered raw queries can start with a narrow window and estimate the rest before widening the
search. In the five-log fixture, finding the newest two requires looking past the single record in the
newest minute. Check the ClickHouse query log for two windows and one estimate of the remaining range.
This catches unnecessary scans that a correct result alone cannot reveal.

See `a_time_ordered_raw_read_walks_in_two_windows_after_one_estimate`.

Verified by: [raw_walk_clickhouse.rs](../../crates/struct-api/tests/raw_walk_clickhouse.rs)

# Tiered storage

These rules apply when an installation gives ClickHouse a storage policy with a `hot` volume on local
disk and a `cold` volume on object storage (Azure Blob), and Struct's tables move parts to `cold` by
age. Recent data stays on local disk; older data is read from object storage through a local cache.

## STORE-TIER-1 — Write every insert to the local volume

Set `perform_ttl_move_on_insert` to `false` on the `cold` volume. By default, ClickHouse writes a part
whose rows are already older than the move age straight to object storage during the insert. A
late batch then depends on object storage being reachable: with it unreachable, each such insert
waited about five minutes and then failed with a timeout, which would hold the writer. With the
setting off, inserts land on `hot` and the background move takes them once object storage answers;
in the same outage every insert succeeded and the parts moved within ten seconds of recovery.

Verified by: Gap — Not implemented; the outage was measured against an emulator before implementation.

## STORE-TIER-2 — Move each part once and never merge on object storage

Set `prefer_not_to_merge` on the `cold` volume. A merge on object storage reads its inputs (from the
cache, or from the store) and uploads the whole result again, and the replaced parts are deleted
later. With merges allowed, a 20-minute run uploaded 1.6 GB more for 2 GB of data and made 596
deletes; with merges off, each part was uploaded once. Parts must therefore reach their final size
on `hot` before they move: choose a move age long enough for merges on local disk to build large
parts, because a moved part costs about 130 upload requests whatever its size.

Verified by: Gap — Not implemented; the request counts were measured against an emulator.

## STORE-TIER-3 — Keep the object disk's metadata with the hot data

ClickHouse keeps, for every moved part, local metadata that maps its files to objects. Keep it on
the same persistent disk as `hot` and include it in backups. Losing it does not raise an error: on
restart the moved parts are gone, and any older copies still on local disk can come back in their
place, so a table can silently answer with fewer rows. Restoring the metadata restored every row.
Object storage holds no copy of it.

Verified by: Gap — Not implemented; the loss and restore were measured against an emulator.

## STORE-TIER-4 — Bound a read of moved data when object storage is unreachable

Limit the object disk's retries (`max_tries`) so a read of moved data fails within the query's
deadline. With the defaults, a query over moved data waited about five minutes before failing with
a timeout while object storage was unreachable; with two tries it failed after about one minute.
Queries over data still on `hot`, and inserts, keep working through the outage.

Verified by: Gap — Not implemented; the timings were measured against an emulator.
