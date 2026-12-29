---
covers:
  - crates/struct-server/**
  - crates/struct-supervisor/**
  - crates/struct-credentials/**
  - crates/struct-mcp/**
  - crates/struct-api/src/auth/**
  - crates/struct-api/src/routes/health.rs
  - crates/struct-api/tests/server.rs
  - crates/struct-api/tests/limits.rs
  - crates/struct-store/src/keys.rs
  - docs/self-hosting/*.md
  - crates/struct-api/src/*.rs
  - crates/struct-api/src/routes/mod.rs
  - crates/struct-api/src/routes/slos*.rs
  - crates/struct-api/src/store/slos.rs
  - crates/struct-api/src/store/mod.rs
  - crates/struct-api/src/store/memory.rs
  - crates/struct-api/examples/serve.rs
  - crates/struct-api/contract/**
  - crates/struct-api/tests/sign_in.rs
  - crates/struct-api/tests/openapi.rs
  - crates/struct-api/src/dashboards/**
  - crates/struct-api/src/store/dashboards/**
  - crates/struct-api/tests/saved_dashboards.rs
  - crates/struct-api/tests/dashboard_routes.rs
  - crates/struct-api/tests/support/**
---
# Process lifecycle and trust boundaries

The image supervisor owns child processes. The server owns the roles within its process. A role cannot
extend the time the server has to stop.

## PROCESS-1 — Finish store preparation before serving

Bring PostgreSQL to the expected schema, then migrate ClickHouse. When ingest uses Kafka, prepare its
topics before starting the roles. Bootstrap the administrator key where the API runs and the signing
secret where API or ingest runs. Bind listeners last. A failed store start must leave no listener
accepting traffic against a partially initialized installation.

See `the_stores_come_first_then_the_keys_then_the_listeners` and
`a_store_that_fails_stops_the_start_before_anything_serves`.

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)

## PROCESS-2 — Share one absolute stop deadline

`Running::stop_by` marks readiness as stopping and signals the evaluator before waiting for listeners.
For a remaining budget of `B`, allow HTTP requests up to `max(B − 2 seconds, B / 2)`. The default seven
seconds therefore allow five seconds for HTTP. Requests still open then can end unanswered. Ingest, the
consumer, evaluator and pool close all spend the time left under the original deadline. A stalled
collector must never give the next stage a fresh budget.

See `a_stop_finishes_the_requests_in_flight_within_its_budget` and `a_stop_never_outlasts_its_budget`.

Verified by: [server.rs](../../crates/struct-server/tests/server.rs)

## PROCESS-3 — Keep dependent processes alive through drain

The supervisor starts units in dependency order and stops them in reverse. Leave the stores running
while the server finishes its work. Give the server its configured stop budget plus one second before
forcing it down. Omit the corresponding bundled process when a store is external.

See `units_stop_in_reverse_and_the_stores_last` and
`the_server_is_given_its_own_stop_budget_and_a_second`.

Verified by: [image.rs](../../crates/struct-supervisor/src/image.rs)

## PROCESS-4 — Bound automatic restarts

For a restartable unit, consecutive failures in five minutes incur waits of 1, 2, 4, 8 and 16 seconds. A
sixth failure within that window ends the container with failure. Old failures age out. A configuration
error that the process reports with exit code 2 needs correction and stops the container immediately.

See `five_failures_start_again_with_longer_waits_and_the_sixth_stops_the_container` and
`a_setting_the_process_refuses_stops_the_container_with_exit_code_2`.

Verified by: [runtime.rs](../../crates/struct-supervisor/src/runtime.rs)

## PROCESS-5 — Route MCP requests through the API

Keep tool dispatch tied to API operations: each tool call makes one request, through the API's router
with the caller's key, to a route the tool lists. A tool that serves several routes picks one from its
arguments, as `diff_observations` and `observations_status` do. This keeps authorization and
validation in one place. Record that a change came through MCP inside the server. A caller supplying
its own HTTP header cannot claim that origin.

See `every_tool_reaches_its_own_route` in [tool routing](../../crates/struct-mcp/tests/mcp.rs) and
`a_change_through_mcp_is_marked_and_a_header_cannot_mark_one`.

Verified by: [change logs](../../crates/struct-mcp/tests/logs.rs)

## PROCESS-6 — Bind sealed values to their use

The credential library requires both the purpose and the record identifier when opening a sealed value.
Copying ciphertext to a different record or changing its purpose must fail even with the same key.
Without a key, both sealing and opening fail. This is a guarantee of the library and says nothing about
whether a particular API field uses it.

See `a_sealed_secret_opens_for_its_purpose_and_record_only` and
`without_a_key_nothing_is_sealed_or_opened`.

Verified by: [credentials.rs](../../crates/struct-credentials/tests/credentials.rs)

## API-1 — Bind each request to the state selected at sign-in

Use the caller and application state returned together by sign-in for the entire request. For example, a
key created through one state must appear only in its store and verify only for its installation. A
failed sign-in must leave the store untouched. Check route permissions even when a sign-in
implementation supplies an already identified caller.

See `each_request_runs_on_the_state_its_sign_in_picked_and_never_the_other` and
`the_router_holds_a_key_caller_to_its_route_and_wants_a_caller_on_a_keyed_route`. The accounts
sign-in checks a person's role against the route before it vouches for them: see
`a_member_reaches_everyday_routes_and_never_an_admin_route`.

Verified by: [sign_in.rs](../../crates/struct-api/tests/sign_in.rs)

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## API-2 — Release request capacity on every exit

Take an in-flight permit before calling the store. Return it on timeout and when a client disconnects
while sending the body. An incomplete key creation request must leave the key count unchanged. Exercise
this with one permit so the next successful request demonstrates that the permit was released.

See `a_request_over_the_time_limit_is_stopped_and_gives_its_place_back` and
`a_client_that_leaves_in_the_middle_of_a_body_stores_nothing_and_frees_its_place`.

Verified by: [limits.rs](../../crates/struct-api/tests/limits.rs)

## API-3 — Redact validation failures as a whole

A 422 can include an individual input, the whole request and messages quoting values from other fields.
Mask webhook signing secrets, header values and fields designated secret by the receiver across all
these representations. Preserve useful location information such as a header name while withholding its
value.

See `a_422_never_repeats_a_secret` and `the_receivers_secret_fields_are_masked_as_the_servers_own`.

Verified by: [validation.rs](../../crates/struct-api/src/validation.rs)

## API-4 — Keep the served contract consistent with the router

The OpenAPI document at `GET /api/openapi.json` must describe the routes served under `/api`, with their
credentials and implementation status. For implemented operations compare declared request and response
shapes against the contract. Check error bodies and HTTP statuses together because clients use both to
decide how to recover.

The seven SLO operations under `/api/slos` are first-release entries in the served contract, with
the keys it declares, and the router serves them from the SLO store the server is given
(`App::with_slos`). A server without that store does not start. Once it has one, the monitor
routes refuse to create, change or delete an SLO's burn alert except through its SLO.

Verified by: [SLO routes served](../../crates/struct-api/src/routes/slos_tests.rs#the_slo_routes_are_built_and_served_with_their_keys)
Verified by: [SLO store required](../../crates/struct-server/src/api.rs#an_api_without_its_stores_is_refused_by_name_and_one_with_them_is_not)
Verified by: [burn alert ownership](../../crates/struct-api/src/routes/slos_ownership.rs#only_the_owning_slo_writes_its_alerts)
Verified by: [burn alert creation](../../crates/struct-api/src/routes/slos_tests.rs#an_slo_is_made_with_its_two_burn_alerts)

See `the_document_lists_every_served_route_and_no_other`,
`every_built_route_declares_what_the_contract_says` and
`the_errors_the_contract_documents_are_the_errors_the_server_gives`.

Verified by: [openapi.rs](../../crates/struct-api/tests/openapi.rs)

The server serves the 16 dashboard operations from the saved dashboard library, over the
installation's PostgreSQL. `dashboards:read` reads dashboards, their versions and diffs, and the JSON
Schema a dashboard follows, which is made of the definitions a save checks a document against.
`dashboards:write` creates and saves them and restores a version. Visibility, deletion, undeletion,
the home dashboard and the folders take the administrator key. Every answer carries
`Cache-Control: private, no-store`. A save checks the document, then the names its filters read,
then the SLOs its SLO panels name, then each panel's queries, within one 30-second deadline. The
library checks the full default filter before probing panels or saving a version. If omitting a
predicate would exceed 10,000 characters, the save probe keeps the valid first expansion. This
fallback does not change viewer selections.

Verified by: [every dashboard route is served](../../crates/struct-api/tests/saved_dashboards.rs#every_dashboard_route_is_served_in_the_first_release)
Verified by: [the published schema](../../crates/struct-api/src/dashboards/check/schema.rs#a_definition_is_published_as_the_check_applies_it)
Verified by: [dashboard scopes](../../crates/struct-api/tests/dashboard_routes.rs#a_key_reads_and_writes_only_with_its_dashboard_scopes)
Verified by: [the schema's callers and cache header](../../crates/struct-api/tests/dashboard_routes.rs#the_schema_takes_a_dashboard_reader_and_every_answer_of_it_is_private)
Verified by: [dashboards in PostgreSQL](../../crates/struct-store/tests/dashboards_postgres.rs#every_dashboard_route_reads_and_writes_postgresql)
Verified by: [default filter refusal](../../crates/struct-api/tests/saved_dashboards.rs#default_overflow_refuses_before_a_probe_write_or_retry)
Verified by: [probe fallback](../../crates/struct-api/tests/saved_dashboards.rs#the_save_probe_keeps_the_first_filter_only_if_the_second_expansion_overflows)

## PROCESS-7 — The image carries one locked web build

The image's `web` stage runs `pnpm install --frozen-lockfile` with the pnpm version
`web/package.json` names and builds `web/app`. Only `dist/` is copied, to `/usr/share/struct/web`,
which `STRUCT_WEB_DIR` names, beside the licences of the packages it bundles. There is no Node at
runtime. The page calls only `/api` on its own origin, keeps the key in memory and sends no
telemetry, so serving it adds no process, port or outbound connection to the container.

See the `web` stage in [the Dockerfile](../../image/Dockerfile) and the web app checks in
[smoke.sh](../../image/tests/smoke.sh).

Verified by: [smoke.sh](../../image/tests/smoke.sh)
