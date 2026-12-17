---
covers:
  - docs/self-hosting/quick-start.md
  - crates/struct-server/**
  - crates/struct-mcp/**
  - crates/struct-api/src/auth/**
  - crates/struct-api/src/routes/keys.rs
  - crates/struct-api/src/routes/me.rs
  - crates/struct-api/src/sign_in.rs
  - crates/struct-api/src/routes/health.rs
  - crates/struct-api/tests/server.rs
  - crates/struct-api/tests/limits.rs
  - crates/struct-store/src/keys.rs
  - docs/self-hosting/running.md
  - docs/self-hosting/keys.md
  - docs/self-hosting/mcp.md
  - docs/self-hosting/settings.md
  - crates/struct-api/src/server.rs
  - crates/struct-api/src/app.rs
  - crates/struct-api/tests/sign_in.rs
---
# Running one installation

The [operator guide](../../docs/self-hosting/running.md) explains how to run the server. These rules
describe what a client or process manager can rely on when roles run together or apart.

## SERVER-1 — Role selection determines the available endpoints

The binary defaults to `all`. An explicit role argument wins over `STRUCT_ROLE`. Run `api` alone and
telemetry POSTs get 404. Run `ingest` alone and key administration gets 404, even though the Observation
consumer runs alongside ingest. An ingest-only start must leave administrator key creation to the API.

See `the_argument_wins_over_the_variable` in [role selection](../../crates/struct-server/src/cli.rs) and
`each_role_runs_only_its_own_part`.

Verified by: [role isolation](../../crates/struct-server/tests/server.rs)

## SERVER-2 — A separate ingest port moves the routes

With `all` and `STRUCT_INGEST_PORT` set, send telemetry to the ingest listener. The main port must
return 404 for those paths and the ingest port must return 404 for API operations. Both listeners expose
process health and readiness. Separating listeners lets operators expose intake without exposing key
administration.

See `ingest_on_a_port_of_its_own_serves_only_ingest_and_readiness`.

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)

## SERVER-3 — Route traffic only to a ready process

`GET /healthz` reports liveness. `GET /readyz` returns 200 only when every local role is serving and its
dependency checks pass. A process reading keys checks PostgreSQL. Ingest checks collector connectivity
in direct mode or broker metadata in Kafka mode. A stop beginning during a probe must turn its result
into 503. A green probe cannot establish that a particular export is searchable.

See `ready_only_while_every_role_serves_and_the_store_answers` and
`a_stop_that_begins_during_the_checks_makes_the_answer_503`.

Verified by: [readiness.rs](../../crates/struct-server/src/readiness.rs)

## SERVER-4 — Sending and reading are distinct grants

With signed issuance, an API key granted only `telemetry:write` can post traces but gets 403 reading
Observation runtime configuration. A key with `observations:read` and access to every service and
environment pair can fetch configuration but gets 401 posting traces without write access. A key created
through the ingest-key route in this mode can do both.

See `a_signed_key_sends_and_reads_only_what_its_scopes_allow`.

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)

## SERVER-5 — Tool discovery follows route permissions

A `monitors:read` key can discover monitor reads and preview. An `observations:publish` key discovers
the Observation tools and no others; a `monitors:read` key does not see them. Guessing the name of a
hidden tool grants no access. A direct `create_monitor` call returns a tool error with status 403 and
creates no monitor. A call to an administrator-only notification group route returns 401. The same
checks must hold even when a client caches a tool list across key changes.

See `a_key_sees_and_calls_only_what_its_routes_let_it` and
`an_observations_key_sees_only_the_observation_tools`.

Verified by: [mcp.rs](../../crates/struct-mcp/tests/mcp.rs)

## SERVER-6 — Removing the last grant leaves no readable pairs

A key restricted to selected service and environment pairs stays restricted when its final grant is
removed through either key management view. Its `observationReads` remains `granted_pairs` with an empty
grant list. Reading configuration for the previously granted pair now returns 403. Restoring the grant
restores the read.

See `selected_pairs_stay_restricted_when_the_last_grant_is_removed_from_either_view`.

Verified by: [server.rs](../../crates/struct-api/tests/server.rs)

## SERVER-7 — Distinguish pausing issuance from revocation

Setting `STRUCT_API_KEY_ISSUANCE` to `paused` stops creation of new keys. Existing signed keys still
verify and operators can still revoke them. To retire a compromised key, revoke that key explicitly.

See `signed_issuance_is_explicit_and_pausing_keeps_verification_and_revocation`.

Verified by: [server.rs](../../crates/struct-api/tests/server.rs)

## SERVER-8 — Recognize API overload and timeout

When the API has no free request slot, it immediately returns 503 with `Retry-After: 1` before accessing
the store. A request that already holds a slot but exhausts its time budget gets 503 with
`Request timed out`. In either case the server must accept work again when capacity returns.

See `a_request_over_the_in_flight_limit_is_refused_at_once_without_a_store_call` and
`a_request_over_the_time_limit_is_stopped_and_gives_its_place_back`.

Verified by: [limits.rs](../../crates/struct-api/tests/limits.rs)

## SERVER-9 — The API port serves the web app

With role `api` or `all` and `STRUCT_WEB_DIR` set, a `GET` or `HEAD` for a path outside `/api/`,
`/mcp`, `/.well-known/`, `/healthz`, `/readyz` and the ingest routes is answered from that
directory. A matching file is returned as is. Anything else gets `index.html` with
`Cache-Control: no-cache`, so deep links load. Hashed `/assets/*` files are cached as immutable, and a missing one is 404, never the page.
Unknown `/api/` paths keep the API's JSON 404. With `STRUCT_WEB_DIR` unset no web app is served and
those paths 404 as before. Role `ingest` and a separate ingest port never serve it. A directory that
can't be read or has no `index.html` stops the start.

See `the_api_port_serves_the_web_app_beside_the_api` and
`the_api_and_mcp_paths_and_other_methods_are_not_the_apps` in [web.rs](../../crates/struct-server/src/web.rs).

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)
