# struct-telemetry

Struct's telemetry tables in ClickHouse, and the runner that keeps a database at their head.

| Path | Holds |
|---|---|
| `migrations/` | The tables, views and refreshes, as SQL files applied in order |
| `collector/config.yaml` | The OpenTelemetry Collector configuration that writes into the tables |
| `collector/kafka.yaml` | What the collector adds to it when telemetry comes through Kafka: it reads the OTLP topics, and commits each record once ClickHouse has stored it |
| `src/` | The runner: it applies the files at start |
| `tests/live.rs` | The runner against a real ClickHouse (ignored by default; [`scripts/store-tests.sh`](../../scripts/store-tests.sh) runs it) |

## The schema

`migrations/0001_baseline.sql` is where a new installation starts. It creates 50 objects in the
configured database:

| What | Objects | Written by |
|---|---|---|
| Raw telemetry, kept 30 days | `otel_traces`, `otel_logs`, `otel_metrics_gauge`, `_sum`, `_histogram`, `_exponential_histogram`, `_summary` | The collector's ClickHouse exporter |
| Observations, kept 30 days | `observation_events`, `observation_spans`, and the catalogs `observation_encodings`, `_bindings`, `_resources` | The Observation writer |
| Rollups | `span_metrics_1m_mv`, `log_counts_1m_mv` (30 days), `span_metrics_1h_mv`, `log_counts_1h_mv`, `metric_series_1h_mv` (365 days), `rollup_overflow_mv` | Eight refreshable views, off the insert path |
| What the refreshes read | `span_metrics_1m_source`, `log_counts_1m_source`, `metric_series_1h_source`, `rollup_dimension_changes` | |
| What queries read | `traces`, `logs`, `metrics_*`, `obs_*`, `span_metrics_1m`, `span_metrics_1h`, `log_counts_1m`, `log_counts_1h`, `metric_series_1h`, `rollup_overflow`, `rollup_refreshes`, `logs_ingested_at_status` | |

`migrations/0040_observation_dead_letters.sql` adds `observation_dead_letters`, kept 14 days: one
row per record the Observation consumer refused or batch it parked, written by the consumer when
there is no queue to send dead letters to. The cloud's consumer sends them to a queue instead, so
the cloud derives no table from this file.

`migrations/0042_observation_tail_fields.sql` adds the tail columns to `observation_events` and
`observation_spans`: `TailStates`, `TailInts`, `TailFloats`, `TailBools` and `TailStrs`, the values
and states of an encoding's fields after its eighth, up to 121 fields in all. It changes no existing
column, so rows written before it read empty arrays and nothing is rewritten. It also recreates
`obs_events`, `obs_spans` and `span_metrics_1m_source` so that they read the new columns. The rollups'
source reads each Observation span contribution's fields once, in one projection that its spans of
one contribution and of several both read.

The raw tables hold the columns the exporter of OpenTelemetry Collector contrib 0.165.0 inserts,
plus Struct's own: `CaptureCompletion` and `IngestedAt` on spans, `IngestedAt`, `EventName` and
`CaptureEventId` on logs, and `SeriesHash` on gauge, sum, histogram and exponential histogram
points. Queries read the views, never the tables.

The rollups are written by refreshable views, nothing on the insert path. Each refresh recomputes
whole buckets and appends them; the newest computation of a bucket replaces older ones
(`ReplacingMergeTree` on `ComputedAt`), so the reader views read with `FINAL`. A refresh starts from
where its previous successful run stopped, so a missed run is caught up by the next.
`rollup_refreshes.covered_until` says up to where each rollup has been computed. A dimension with
more than 2,000 distinct values in an hour is recorded in `rollup_overflow_mv`; from two minutes
later the minute rollups store its values as `__overflow__`, and queries on it read raw rows.

## The runner

`Runner::migrate` brings the database to the head when Struct starts:

1. It creates the database and the state table `struct_migrations` if they don't exist.
2. If every migration is recorded there with the checksum of its file, and the deduplication
   window (below) is in place, it skips steps 3 and 4, takes no lock, and goes on to step 5.
3. Otherwise it takes the lock, reads the state again, and applies each missing migration in
   order, statement by statement, then records it with its file's SHA-256.
4. It sets the deduplication window where it is missing, and releases the lock.
5. Then, without the lock, it switches automatic statistics off on `observation_events` where
   the server builds them (below). That step never fails the run; a stop abandons it at once.

It refuses, before changing anything, a database that records a migration whose file has since
changed, a migration this binary doesn't have (a newer Struct applied it), or a gap.

**Running again.** ClickHouse can't undo a statement, so a migration that stops part-way (a crash,
a timeout, a failed statement) is not recorded, and the next run applies it again from its first
statement. Every statement must therefore be safe to run twice: `CREATE ... IF NOT EXISTS`,
`CREATE OR REPLACE VIEW`, `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`. `tests/migration_files.rs`
checks this for every file.

**The lock.** Creating a table is atomic in ClickHouse, so the lock is the table
`struct_migrations_lock`: whoever creates it holds it, and its comment names the holder, a string
unique to the process. Another process waits for it to be dropped, for up to ten minutes, then
gives up and names the holder. Nothing takes over another process's lock: ClickHouse can't drop or
rename a table only if it is still a given one, so a takeover could remove a slow holder's lock
while both run. A lock left by a process that died stays until `Runner::unlock` drops it, given the
holder's name (the timeout's message and `Runner::status` show it); unlock only a process that is
gone. Before each statement the holder checks the lock is still the one it created, and stops if it
isn't. A process that is asked to stop, as a container is, runs `Runner::migrate_unless`: it stops
waiting at once, or stops before its next statement and releases the lock, so it leaves nothing for
the next start to wait on.

**One server, or many.** It talks to ClickHouse over HTTP, so it works with one open-source server
and with a hosted service. The engines are plain `MergeTree` variants; a hosted service that
replicates tables may turn them into its own replicated engines when they are created.

### A retried insert is stored once

The collector and the Observation writer send an insert again when its answer doesn't arrive,
though ClickHouse may have stored it. A replicated table drops such a repeat by default. A plain
`MergeTree` table on one server stores it a second time unless its
`non_replicated_deduplication_window` is set, and that setting is 0 by default. So after applying
the migrations the runner sets it to 10,000 on the thirteen tables writers insert into, where the
engine is a plain one, and leaves replicated and shared engines as they are. It isn't in the SQL
files because it depends on the server's engine.

Measured on ClickHouse 26.6.8.7, with the collector's own settings and a proxy that let ClickHouse
store each first insert but lost its answer: every retried batch was stored once with the window,
and twice without it. On ClickHouse 25.8 the window doesn't cover a table with a column filled by
`DEFAULT now64(9)` that the insert doesn't name (such as `IngestedAt`): there a retry is stored
twice.

### Automatic statistics during merges

From ClickHouse 26.x a MergeTree table builds `minmax` and `uniq` statistics for every column
while it merges parts (`auto_statistics_types`), and the query planner may use them to skip data.
On `observation_events`, the table with the most rows, building them took about 8% of
ClickHouse's CPU in a load test. After applying the migrations the runner sets
`auto_statistics_types = ''` on that table. The setting isn't in the SQL files because ClickHouse
25.8 doesn't know it and refuses it; there the runner does nothing, as 25.8 builds no such
statistics. A table whose settings already name `auto_statistics_types` is left as it is, so an
operator can choose otherwise. No migration rewrites existing data: an existing installation gets
the setting at its next start, parts already written keep the statistics they have, and a merge
drops them from the part it writes. Until then the planner still uses the statistics of the parts
that have them. The setting is changed only on `MergeTree` and `ReplicatedMergeTree`, the engines it
was tested on (the second with ClickHouse Keeper). On any other engine, such as ClickHouse Cloud's
`SharedMergeTree`, the runner leaves the table alone and logs it at info level: there the operator
sets the setting on the table, for example
`ALTER TABLE observation_events MODIFY SETTING auto_statistics_types = ''`. Switching the statistics off only saves CPU, so it runs after the migration
lock is released, takes no lock, and never stops a start. The statement sets the same value however
often or concurrently it is sent, and every start checks the table again. When the change fails
or goes unconfirmed (ClickHouse refuses it, as for a login that may not change the table's
settings, code 497, or an engine that won't take it; no answer within 10 seconds; a lost reply; or a
gateway's error), the runner logs a warning, reports the table in `statistics_kept`, and carries
on, as on 25.8. The table's statistics may still be on: after a lost reply or a gateway's answer
ClickHouse may have applied the change. The next start checks again and finds the setting in place,
or tries again. When the check itself fails (the look at `system.merge_tree_settings` or at the
table's settings), the runner warns, changes nothing, reports neither list, and the next start
checks again.

Measured on ClickHouse 26.6.8.7, with Struct and ClickHouse on one 8-vCPU host at 736,000 events a
second, three runs each way: with the statistics off, every run took the whole load against none
before, and merges cost 1.5 to 1.7 µs of CPU per event against 2.1 to 2.2. The same insert load
then continued for 15 minutes. In its first five minutes, while both sides kept up, a trace lookup,
a one-hour filtered count and a five-minute monitor query read comparable numbers of rows, and their
median latencies were the same or lower.

Reads were also measured on one server with statistics built on every part. Each query ran with
the planner using them, and with `use_statistics = 0` and `use_statistics_for_part_pruning = 0`:
- Struct QL's filters on typed Observation events, which read `observation_events`, at 10 million,
  100 million and 1 billion rows, showed no measurable difference: time without statistics divided
  by time with them was 0.83 to 1.12.
- Typed span filters and counts of a rare value on wide typed events read `observation_spans`,
  which the runner does not change.
- Every other query shape measured, at 10 million to 1 billion rows, stayed within the noise.

## Configuration

`Config::new(endpoint, user, password, database)`, then adjust `lock` if needed. The login needs to
create, alter and drop tables and views in the database, insert into and select from them, and read
`system.tables`, `system.databases`, `system.view_refreshes`, `system.parts` and
`system.parts_columns`. With `SELECT` on `system.merge_tree_settings` too, it can tell that a server
has no automatic statistics without trying: without it, on such a server (ClickHouse 25.8) it tries
the setting at every start, and takes ClickHouse's refusal of an unknown setting as the answer. The refreshable views run as the login that created them.

`examples/migrate.rs` runs the runner from the command line:

```sh
CLICKHOUSE_URL=http://localhost:8123 CLICKHOUSE_USER=default CLICKHOUSE_PASSWORD=... \
CLICKHOUSE_DATABASE=struct cargo run -p struct-telemetry --example migrate
```

With `status` after `migrate`, it prints what the database records as applied, what is still to
apply, and who holds the lock, and changes nothing.

## Writing a migration

1. Add `migrations/NNNN_what_it_does.sql` with the next number in your work's range, and list it
   in `FILES` in `src/migrations.rs`. Numbers go up but need not be consecutive. Until the first
   release, work in parallel takes numbers from ranges of its own (the server 0040 to 0049), so two
   changes never take the same number. Once a release is out, a new file takes a number above every
   released one: the runner refuses a database that has a later migration than one it lacks.
2. Name every object `{database}.<name>`; the runner puts the configured database in its place.
3. Make every statement safe to run twice.
4. Never change a file once it has been released: fix forward with a new one.
5. Run the unit tests, and the live suite against a server of your own.

## Tests

`cargo test -p struct-telemetry` runs the unit tests and the checks on the migration files; they
need no ClickHouse.

`tests/live.rs` runs the runner against a real server: an empty database to the head and a second
run that changes nothing, three runners started together, a held lock waited for and its holder
named, a lock left behind and unlocked by its holder's name, a lock dropped from under its holder, a
changed file and a newer database refused, a migration that stopped part-way, and a retried insert
stored once. It is not part of the default run. Start a ClickHouse
that nothing else needs, then:

```sh
docker run -d --name clickhouse-test -p 127.0.0.1:18123:8123 \
  -e CLICKHOUSE_PASSWORD=test clickhouse/clickhouse-server:26.6.8.7
STRUCT_TELEMETRY_TEST_CLICKHOUSE=http://127.0.0.1:18123 STRUCT_TELEMETRY_TEST_USER=default \
STRUCT_TELEMETRY_TEST_PASSWORD=test \
cargo test -p struct-telemetry --test live -- --ignored --test-threads 2
```

[`scripts/store-tests.sh`](../../scripts/store-tests.sh), run from `struct/`, starts a ClickHouse
of its own and runs this suite with the other crates' tests that need a store, then removes it.
