# struct-store

PostgreSQL for one Struct installation: its tables, as SQL migrations that the server applies
when it starts.

The tables live in one PostgreSQL schema, named in configuration. Nothing outside that schema
is created or read, so several installations can share one database in schemas of their own.
They need PostgreSQL 13 or newer and no extensions; the tests run on PostgreSQL 16.

## The tables

| Migration | Tables |
|---|---|
| `0001_monitors.sql` | `monitors` and the trigger that stamps a new `evaluation_revision` when what a monitor checks changes; `monitor_firings`, `monitor_delivery` (the queue of alerts to send), `monitor_notifications` (the messages sent), `monitor_silences`, `monitor_evaluation_outcomes` (each monitor's latest check), `monitor_row_cursors`, `monitor_anomaly_bands`, `monitor_anomaly_band_trainings` |
| `0002_notification_groups.sql` | `notification_groups` |
| `0003_observations.sql` | `observation_scopes`, `observation_client_runtimes`, `observation_switch_changes` (retained unused until a follow-up migration drops it), `observation_definitions`, `observation_encodings`, `observation_encoding_versions` (one row), `observations`, `observation_overlays`, `observation_overlay_reservations`, `observation_memberships`, `observation_drafts`, `observation_publications`, `observation_history_records`, `observation_outbox`, `observation_artifacts` |
| `0004_monitor_evaluator_jobs.sql` | `monitor_evaluator_jobs`, with the cleanup job's row |
| `0005_keys.sql` | `keys` (the administrator key, API keys and ingest keys, stored as SHA-256 hashes), `observation_read_grants` and `ingest_key_signing_secrets` |
| `0006_settings.sql` | `settings` (retained unused from the removed Observations switch until a follow-up migration drops it) |
| `0007_observation_scope_archive_state.sql` | Archive fields on `observation_scopes`. They exist for reads and can be set by whatever manages scopes around the server; this server has no archive action. A publication into an archived scope reopens it, as the hosted API does |
| `0041_dashboards.sql` | `dashboards`, `dashboard_versions` and `dashboard_home` (the installation's home dashboard) |
| `0042_slos.sql` | `slos`, the service level objectives and their burn alert monitor IDs |
| `0043_synthetic_monitors.sql` | `synthetic_monitors`, the scheduled checks and their last results |
| `0044_metric_scrape_endpoints.sql` | `metric_scrape_endpoints`, the endpoints to scrape and their last results |
| `0045_signed_api_keys.sql` | Signing ids, explicit all-pairs Observation reads and ingest-route provenance on scoped API keys. Existing rows keep their previous permissions. |
| `0046_accounts.sql` | `accounts`, `account_sessions`, `account_links` and `account_audit`: the people who sign in, their sessions, their invitation and password reset links, and the audit log of sign-ins and account changes |
| `0047_device_login.sql` | `account_device_codes`, the CLI's device codes, and the kind of each session in `account_sessions` (`browser` or `cli`). Existing sessions are browser sessions. |
| `0048_explore_saved_queries.sql` | `explore_saved_queries`, Explore's saved queries: each one's owner, tab, name, visibility and query document without its range |
| `0049_deployments.sql` | `deployments`, the recorded deployments: each one's repository, environment, commit, the commit it replaced, status and time |

`_sqlx_migrations` records which migrations the schema has, in the layout `sqlx migrate` uses.

## The stores

`PgMonitorStore` (`src/monitoring.rs`) is `struct-api`'s `MonitorStore` over these tables:
notification groups, monitors, their firings, silences and anomaly bands. Each method is one
explicit transaction of unnamed statements, so it works through PgBouncer in transaction mode, and a
check followed by a write holds the notification groups' guard (a transaction-level advisory lock)
from the check to the commit. A change that closes firings (a monitor turned off, deleted, or
grouped differently) closes them in the same transaction and queues each announced firing's
all-clear in `monitor_delivery` for the evaluator to send.

```rust
let store = struct_store::PgMonitorStore::new(pool, schema.clone());
```

`PgSloStore` (`src/slos.rs`, feature `api`) stores service level objectives in `slos`.
The server serves the SLO routes from it (`struct-server`'s `with_stores`). Make one
`SloTurns::for_pool(&pool)` per pool and share it across all `PgSloStore` instances on
that pool. A change needs at least two connections: one holds the SLO lock and the
monitor guards, the other commits individual writes. With no turn available the change
returns busy. If a later write fails, the handler tries to undo its earlier writes while
it still holds the lock. This is not a single transaction across the SLO and both alerts.

`PgScrapeStore` (`src/metric_scrape.rs`, feature `api`) stores metric scrape endpoints in
`metric_scrape_endpoints`; the server serves the scrape routes and runs the minute's scrapes from
it. An add counts and inserts under a transaction-scoped advisory lock on the table, so adds at
once never pass the limit. A claim sets `last_scrape_at` only when the last scrape started at least
the gap before, so one process scrapes an endpoint in a minute; a scrape's result is recorded only
when no later one is.

`PgDeploymentStore` (`src/deployments.rs`, feature `api`) is `struct-api`'s `DeploymentStore` over
`deployments`. `struct-server` doesn't use it yet.

- **A repeat:** a repeated `external_id` of one source answers the row first recorded, whatever else
  the repeat says, also when the calls arrive at once. Only a new key's fields are checked.
- **The commit replaced:** a deployment recorded without it gets the commit of the last successful one
  of its repository to its environment before it, whichever `source` recorded that one. The hosted
  API looks only among those recorded through its own API (`custom`).
- **Repository names** are kept as sent and compared by `owner_key` and `name_key`, in which the server
  writes each letter in lowercase as Unicode maps it alone (`struct-api`'s `name_key`). So `Équipe`
  and `équipe` are one name, `I` is `i` and never the Turkish `ı`, and the database's locale changes
  nothing. A row written by hand has to hold the same keys.
- **An id** is kept in lowercase and found in any letter case.
- **Waiting:** a statement ends after two seconds (`statement_timeout`, in its transaction only). So a
  call that is cancelled while it waits for a lock gives its connection back within two seconds of
  starting to wait, and keeps nothing.

`PgEvaluationStore` (`src/evaluations.rs`) is `struct-api`'s `EvaluationStore`: the latest-evaluation
read over `monitors` and `monitor_evaluation_outcomes`. A read is one read-only, repeatable-read
transaction with a two-second statement timeout; the outcome's service projection is read in SQL, so
no statement reads a monitor's whole list of groups.

```rust
let evaluations = struct_store::PgEvaluationStore::new(pool, schema.clone());
```

`PgObservations` (`src/observations.rs`) is `struct-api`'s `ObservationStore` over the Observation
tables. What it reads outside Observations' own tables is the key a publication checks again under
its lock, and whether Observations are withheld for an outside reason (such as a binary's own
feature gate). It reads both through its `Surroundings`, in its own transaction: by
default `InstallationTables`, which reads only the `keys` table of its schema and withholds
nothing. `with_surroundings` gives it others, for a binary that keeps keys or withholding state
elsewhere; `with_keys_here(false)` checks no key again, whatever the surroundings. When
`Surroundings::withheld` returns `true`, an SDK's descriptor answers `disabled`, runtime artifacts
refuse, a preview's start refuses, and a publication (under its lock) refuses any change that adds
capture while still permitting operations that stop or remove capture.

```rust
let observations = struct_store::PgObservations::new(pool, schema.clone());
```

## Applying them

```rust
use struct_store::{connect_options, migrate, MigrateOptions, Schema};

let pool = sqlx::postgres::PgPoolOptions::new()
    .max_connections(2)
    .connect_with(connect_options(&database_url)?)
    .await?;
let schema = Schema::new(&configured_schema)?; // lowercase letters, digits and underscores
let report = migrate(&pool, &schema, &MigrateOptions::default()).await?;
// report.applied: what this start applied; empty when the schema was already up to date.
```

- **Every start.** `migrate` creates the schema if it does not exist, applies whatever is
  pending and returns. A schema that is up to date costs one short transaction.
- **One transaction.** Every pending migration runs in one transaction, with the ledger rows
  that record it. An upgrade either reaches the last migration or changes nothing, so a failed
  start leaves the schema as the previous version left it.
- **Several processes.** The transaction first takes the schema's migration lock
  (`pg_try_advisory_xact_lock`). A process that does not get it waits, polling, for up to
  `lock_wait` (5 minutes by default), then finds the work done.
- **PgBouncer.** It works through PgBouncer in transaction mode as well as directly: the lock,
  `search_path` and `lock_timeout` all belong to the transaction, every statement runs inside it,
  and statements with parameters are unnamed. Connect with `connect_options`, which sends no
  startup parameter PgBouncer refuses and keeps no statement cache.
- **A schema made for you.** If the schema already exists it is used as it is, so a role that may
  not create schemas can be given one made for it (`CREATE SCHEMA struct AUTHORIZATION struct_user`).
  A start with nothing to apply creates nothing, so it needs only to read the ledger.
- **A newer database.** A schema migrated by a newer build is refused, because it may hold
  changes this build does not understand. `allow_newer_database` lets an older copy start anyway
  during a rolling upgrade.
- **Changed migrations.** A released migration whose text has changed is refused: the ledger
  keeps each migration's SHA-384, as sqlx does.

## Adding a migration

1. Add `migrations/NNNN_lowercase_words.sql`, numbered above every migration there, within your
   work's range: until the first release, work in parallel takes numbers from ranges of its own (the
   server 0040 to 0049), so two changes never take the same number. Once a release is out, a new
   file takes a number above every released one: a database that has a later migration than one it
   lacks is refused. The unit tests refuse numbers that do not go up, another naming, or a file that
   is not embedded as written.
2. Write the installation's object names unqualified. The runner sets `search_path` to the
   configured schema. The tests refuse `public.`, `search_path` and `CREATE SCHEMA` in a
   migration's SQL (comments aside); functions qualified with `pg_catalog` are fine.
3. Never edit a migration that has been released; add another.
4. Keep the previous version working on the new schema (add first, remove in a later release):
   in a rolling upgrade, copies of the previous version keep running while one copy migrates.
5. No `-- no-transaction` migrations: everything runs in the run's transaction. A change that
   cannot (`CREATE INDEX CONCURRENTLY` on a large table) needs this runner extended first.

## Tests

From `struct/`:

```bash
cargo fmt --check
cargo clippy -p struct-store --all-targets -- -D warnings
cargo test -p struct-store     # unit tests: no database
```

### Tests that need PostgreSQL

`tests/postgres.rs` is ignored by default. It needs a PostgreSQL 16 whose role can create
databases; each test makes a database of its own and drops it when it passes. That database, its
direct connections and the pools a test asks for (through PgBouncer when it is set, with the
connections the test needs) come from `tests/common/postgres.rs`, which `tests/postgres.rs`,
`tests/observations.rs`, `tests/observation_previews.rs`, `tests/observation_catalog.rs`,
`tests/observation_reads_stores.rs`, `tests/observation_surroundings.rs` and
`tests/deployments_postgres.rs` share.

| Variable | Value |
|---|---|
| `STRUCT_STORE_TEST_ADMIN_URL` | a direct URL whose role can `CREATE DATABASE` |
| `STRUCT_STORE_TEST_URL` | what the runner connects through: PgBouncer for that run; unset, the admin URL |

```bash
cd crates/struct-store
eval "$(scripts/test-postgres.sh up)"               # or: up --pgbouncer (PgBouncer 1.26, transaction mode)
cargo test -p struct-store --features api -- --ignored
scripts/test-postgres.sh down
```

`DOCKER="sudo -n docker"` where docker needs sudo; `CONTAINER_PREFIX` names the containers.
[`scripts/store-tests.sh`](../../scripts/store-tests.sh), run from `struct/`, runs these suites
through PgBouncer with every other crate's tests that need PostgreSQL or ClickHouse, and
removes its containers when it ends.
`tests/evaluations_postgres.rs`, `tests/monitoring_postgres.rs`, `tests/slos_postgres.rs`,
`tests/dashboards_postgres.rs`, `tests/metric_scrape_postgres.rs`, `tests/saved_queries_postgres.rs` and `tests/deployments_postgres.rs` test the stores behind the `api` feature, so they run only with `--features api` (or `--all-features`); without it the command
above runs `tests/postgres.rs` alone.

`tests/evaluations_postgres.rs` runs `PgEvaluationStore` the same way: every recorded case of the
latest-evaluation read (`struct-api`'s `tests/conformance/recorded-monitor-evaluations.json`) answers
the same with its rows in PostgreSQL, a read sees one snapshot, and a statement that waits past its
two seconds ends the read as timed out.

`tests/saved_queries_postgres.rs` runs `PgSavedQueryStore` the same way: one scenario of saves, lists,
changes and deletes answers call for call as `struct-api`'s in-memory store does, eight saves at
once into the last place keep exactly one, and the document is kept as written.

`tests/deployments_postgres.rs` runs `PgDeploymentStore` the same way: one scenario of records, lists
and range lookups answers as written down, call for call, on `struct-api`'s in-memory store and on
databases with the server's default locale, the C locale and a Turkish one. Calls at once with one
key keep one row that all of them answer, also a call whose other fields can't be stored, and a pool
of one connection works again within two seconds of a call cancelled while it waited.

`tests/dashboards_postgres.rs` runs `PgDashboardStore` the same way, through the router: each of
the 15 dashboard routes reads and writes its rows, a retried create keeps one dashboard, six
concurrent saves of one version keep exactly one, and an SLO panel is refused until the `slos` table
holds its SLO.

`tests/monitoring_postgres.rs` runs `PgMonitorStore` the same way: groups created, listed, read,
changed and deleted with their checks, against monitors that attach them, and eight concurrent
creates of one name storing one group; monitors created as given, read, renamed and changed (the
evaluator's own columns kept, `evaluation_revision` stamped only by a change the evaluator checks
with), refused from a stale read or for a taken name, turned off, regrouped, deleted and silenced,
with the firings each change closes, the all-clears it queues, and the firing lists and band
summaries the routes read. Every recorded case of the firings list's filters, of its summary and of
a chart's window (`struct-api`'s `tests/conformance/recorded-monitor-firings.json`, and the list's
cases in `recorded-monitors.json`) answers the same with its rows in PostgreSQL, as does every
recorded case of a firing's detail (`recorded-monitors.json`) and of a group's move and delete
(`recorded-notification-groups.json`), with their groups, ledger rows and queued deliveries; the list's filters and the
read of the firings that overlap a window answer as the hosted statements do; and the in-memory store
answers each of over a hundred such reads of the same rows as PostgreSQL does.

`tests/slos_postgres.rs` runs `PgSloStore` the same way: SLOs added, read, listed by name bytes and
by service, changed and removed, with targets kept exact in thousandths; a taken name refused on add
and on change; eight adds at once never past the limit, and two that wait for the SLOs guard another
copy of the server holds (`slos:<schema>`) taking the last place once; a second change of one SLO
refused at once while the first holds its lock; no lock on a pool of one, and on a pool of two one
lock across every schema on it; two schemas keeping their own SLOs, names, limits and locks; and a
write under a lock whose connection ended rolled back as `LockLost`.

`tests/metric_scrape_postgres.rs` runs `PgScrapeStore` the same way: endpoints stored, listed by
name, turned off and removed; a taken name refused; eight adds at once never past the limit; six
claims of one endpoint's minute won once; and an older scrape's result never replacing a newer one.

They check that an empty database reaches the last migration with nothing in `public`; that a
second start changes nothing (catalog, ledger and rows); that eight starts at once apply the
migrations once; that two schemas in one database are independent; that a start waits for
another process's lock and gives up after `lock_wait`; that a failing migration keeps nothing,
not even the schema; that a newer or changed database is refused; that a role that may not
create schemas uses one made for it, and one that may only read the ledger can start; that a
temporary table on a reused connection captures none of a migration's names; that an upgrade
applies only what is pending and keeps the rows; that a lock held past `lock_timeout` fails the
run and changes nothing; that a run cancelled while it waits rolls back within `lock_timeout`,
frees the migration lock and leaves the pool usable; that the evaluation revision trigger stamps
exactly the changes it should; and that there is one administrator key and one encoding version
row.

With `--features api`, `tests/keys_postgres.rs` runs the key store: one scenario calls every
method of struct-api's `KeyStore` on the in-memory store and on PostgreSQL and requires the same
answers; eight copies starting at once store one administrator key and one signing secret; replacing
the administrator key never leaves two or none; and adding and removing one grant at once never
fails. They pass through PgBouncer as they do directly.

`tests/observations.rs` is ignored the same way, takes the same variables and needs the
`api` feature (`cargo test -p struct-store --features api -- --ignored`). It
drives the Observation store through the API's Observation services: four publications of one
draft at once commit once; the configuration is built, described and downloaded for its service
and environment only; the consumer reads the stored encodings by ID; a stale draft and a revoked
key are refused; an overlay is published ahead of the baseline, built and ended; a second builder
waits for a claimed lease, then takes the build over; 106 revisions build across history pages and
the checkpoint at revision 100; the history listing merges publications and drafts
newest first and pages with its cursor (ignoring any retained `observation_switch_changes` rows);
a read waiting on a lock fails at once when someone cancels it (`pg_cancel_backend`, known by
PostgreSQL's English message; another `lc_messages` keeps it a timeout) and times out at its
deadline when left to wait.
`tests/observation_previews.rs` does the same for previews: a preview starts as a preview overlay
with its counting copy, is listed, stopped, started again and read back through the store's preview
reads, and four starts racing for one draft start one preview.
`tests/observation_surroundings.rs` gives the store surroundings of its own, which keep keys and
withholding state in another schema: the SDKs' refusal, a preview's start and a publication's check
under its lock all go through them, a key they refuse cannot publish, and the schema's `keys`
table stays empty. When they withhold Observations, the SDKs' descriptor answers `disabled`,
runtime artifacts refuse, a preview's start refuses, and a publication (under its lock) refuses
changes that add capture while still publishing what only stops or removes capture. Withholding
takes turns with publication: a change that withholds waits for a publication that has read it
(watched waiting in `pg_stat_activity`), a change committed first refuses the publication (which
writes nothing), a preview withheld after its first check is refused when it publishes, and a
publication that waits on withholding past its lock timeout answers `publication_busy` and
publishes when retried. Through the server's routes, an SDK's descriptor is `disabled` and its
package refused while Observations are withheld, and both come back after; a read of withholding
that fails answers the routes' own errors (503 for the SDKs' routes and a publication, 500 for a
preview's start), writes nothing and leaves no session in a transaction.
