---
covers:
  - cli/package*.json
  - cli/tsconfig.json
  - cli/LICENSE
  - cli/.gitignore
  - cli/scripts/**
  - cli/src/index.ts
  - cli/src/cloud-program.ts
  - cli/src/constants.ts
  - cli/src/api/**
  - cli/src/auth/**
  - cli/src/cli/**
  - cli/src/cloud/**
  - cli/src/config/**
  - cli/src/core/**
  - cli/src/observability/**
  - cli/src/observations/**
  - cli/src/commands/**
  - cli/tests/helpers/**
  - contracts/cli/**
  - crates/struct-api/contract/**
  - crates/struct-api/src/contract.rs
  - crates/struct-api/src/openapi.rs
  - crates/struct-api/tests/openapi.rs
  - .github/workflows/ci.yml
  - docs/docs.json
  - docs/reference/cli*.mdx
  - docs/index.mdx
  - docs/quickstart.mdx
  - docs/observability/overview.mdx
  - docs/observability/instrumentation.mdx
  - docs/observability/instrumentation/python.mdx
  - docs/observability/instrumentation/typescript.mdx
  - docs/observability/instrumentation/opentelemetry.mdx
  - docs/observability/observations/**
  - docs/observability/monitors/**
  - docs/observability/query*.mdx
  - docs/mcp/connect.mdx
  - docs/integrations/slack.mdx
  - docs/integrations/github.mdx
  - docs/snippets/verify-app-connection.mdx
  - docs/snippets/permissions/github.mdx
  - docs/snippets/permissions/slack.mdx
  - docs/self-hosting/quick-start.md
  - docs/self-hosting/keys.md
  - docs/self-hosting/monitors-and-alerts.md
  - docs/self-hosting/first-alert.md
  - docs/self-hosting/sending-data.md
  - docs/self-hosting/limits.md
---
# CLI dispatch, credentials and build

The [command guarantees](../product/cli.md) apply to the installed `struct` executable.
The selected target determines which command tree to register, which API operations to call
and which credentials can accompany them.

## CLI-DIAGNOSTICS-1 — Read service diagnostics through the selected installation

Register `doctor` in both command trees. Resolve the credential once. Use the selected
client for two scalar telemetry queries, the scope list and verification of the matching
active scope, if any. Keep traces separate from logs because an environment attribute
may exist on only one signal. Never retry a query without the environment filter.
Verify the returned scope still matches before using delivery or process health evidence.

Verified by: [doctor implementation](../../cli/src/commands/doctor.ts)

Verified by: [installed command checks](../../cli/tests/doctor.test.mjs)

## CLI-DISPATCH-1 — Resolve the target before registering commands

The [entry point](../../cli/src/index.ts) reads JSON mode and consumes target selectors before
loading a program. Preserve words after `--` and leave the local `--mode` after `notion configure`
to that command. Only Cloud mode loads the Cloud program. An unresolved mode can show shared
offline help through the Core tree, but must fail target validation before a network action.

Install the selected edition before registering shared commands. It supplies the credential
resolver, transport, help text and guide bundle. Keep command-specific options in the appropriate
tree so that help and dispatch agree.

See `configure`, `createProgram`, `useEdition` and
`one executable, explicit selection and offline guides for each mode`.

Verified by: [selectors](../../cli/src/config/target.ts)

Verified by: [action checks](../../cli/src/observability/program.ts)

Verified by: [edition interface](../../cli/src/observability/edition.ts)

Verified by: [mode-specific help and dispatch](../../cli/tests/profiles.test.mjs)

## CLI-6 — Bind saved credentials to their server profile

Keep the default Cloud store under `~/.struct/`. Named profiles have their own directory under
`~/.struct/servers/<name>/`. Publish an immutable `target.json` separately from credentials.
Create a temporary file with mode 0600 and link it into place so concurrent creators cannot
overwrite a target. Never put a token in that definition.

Cloud indexes workspace logins by a hash of server origin and workspace ID. Named Cloud
profiles also check the stored name, mode, origin and optional observability origin on read.
The self-hosted store checks the profile name, mode and origin in `key.json`. A matching
host alone is insufficient to share credentials across profiles.

See `add`, `readSavedKey`, `profiles with a tampered origin or workspace are ignored` and
`copied sessions are rejected before use or removal, even within a mode`.

Verified by: [target publication](../../cli/src/config/target.ts)

Verified by: [Cloud store](../../cli/src/config/profiles.ts)

Verified by: [self-hosted store](../../cli/src/core/session.ts)

Verified by: [workspace and origin checks](../../cli/tests/struct-api.test.mjs)

Verified by: [cross-profile checks](../../cli/tests/profiles.test.mjs)

## CLI-15 — Serialize changes to a saved login

Acquire the workspace lock and reload the login before renewing it. Two processes seeing the
same expiring login should share one refresh. Coordinate replacement and logout with that same
lock. The self-hosted key uses its own lock. Write credentials to a same-directory temporary
file, set mode 0600, sync and close it, then rename it into place. Recheck held locks before
replacement or removal. Preserve the existing file on a failed rename.

See `concurrent refresh: two processes share one refresh under the profile lock`,
`an owner that lost its lock never writes or removes credentials` and
`a failed rename removes the temporary file`.

Verified by: [atomic writes and locks](../../cli/src/config/files.ts)

Verified by: [concurrent refresh](../../cli/tests/account.test.mjs)

Verified by: [lock loss and write failures](../../cli/tests/files.test.mjs)

## CLI-16 — Record a renewal before sending it

Record the digest of the refresh token under the workspace lock before starting an exchange.
If recording fails, send nothing. If the response is lost, retry once with the same token.
Keep an unresolved renewal resumable by the next command, including when the new pair could
not be saved. Save a replacement login before clearing the old renewal record.

See `startRenewal`, `renew`, `saveAndSelect` and
`a renewal that could not be saved keeps the login and says to run the command again`.

Verified by: [renewal state transitions](../../cli/src/auth/credentials.ts)

Verified by: [login replacement](../../cli/src/commands/login.ts)

Verified by: [renewal failure cases](../../cli/tests/credentials.test.mjs)

## CLI-14 — Separate refresh failure from revocation

During refresh, remove the saved login only on `invalid_grant` and request sign-in with exit 4.
Keep it on a transient failure. An ordinary API request returning 401 may require authentication
without establishing that the refresh grant has been revoked.

See `invalid_grant on refresh asks for login (exit 4) and removes the dead login`,
`transient refresh failures are not treated as revocation` and `refreshFailure`.

Verified by: [refresh classification](../../cli/src/auth/credentials.ts)

Verified by: [refresh outcomes](../../cli/tests/account.test.mjs)

## CLI-7 — Keep authorization on the selected origin

Attach credentials per request. Disable redirects for generated Cloud requests, OAuth token
exchanges and self-hosted key requests. Discovery may supply a device authorization path but
cannot change the configured server. A failure on one target must never trigger a request
against the other mode.

See `generated requests never follow redirects with saved credentials`,
`refresh never follows a token endpoint redirect with the refresh token`,
`an advertised device endpoint path starting with // stays on the configured server` and
`a redirect is never followed, so a key never reaches another server`.

Verified by: [Cloud requests](../../cli/tests/struct-api.test.mjs)

Verified by: [token refresh](../../cli/tests/account.test.mjs)

Verified by: [device discovery](../../cli/tests/oauth-flow.test.mjs)

Verified by: [self-hosted requests](../../cli/tests/core.test.mjs)

## CLI-API-1 — Validate both API inputs independently

Review the [CLI contract pair](../../contracts/cli/README.md) together. Each OpenAPI 3.1.0
input needs operations with unique IDs within that document. Require local, resolvable schema
references. Reject external references, alternate reference scopes and a top-level server list.
Cloud operations declare access as `public`, `read`, `write` or `admin`.

Core operations require `first_release` status and a credential classification. Compare each
projected operation and schema to the checked-in Rust OpenAPI document. Ignore descriptive
metadata but preserve wire fields, including properties literally named `title`. Generate
separate declarations with openapi-typescript and type-check both in strict mode. This
comparison checks the supplied Core subset. It cannot establish that a missing operation
should have been included.

See `validate`, `credential and availability drift require review`,
`ignore documentation edits while retaining fields named title`,
`reject external and missing references before generation` and `reject duplicate IDs`.

Verified by: [projection checks](../../contracts/cli/generate.mjs)

Verified by: [contract regressions](../../contracts/cli/generate.test.mjs)

Verified by: [declaration build](../../contracts/cli/package.json)

## CLI-API-2 — Generate separate clients before compiling the CLI

The CLI build consumes both JSON files from `contracts/cli/` or the directory selected by
`STRUCT_CLI_CONTRACTS`. Orval generates separate Axios functions in `cli/src/generated/`.
A matching method and route can have different operation IDs or request types. Select the
proper client in the shared adapter. For example, expose Core's `listAllMonitorFirings` as
`listMonitorFirings` and reject unsupported API key scopes before calling Core.

See `coreScope`, `separate targets allow distinct operations on the same route` and
`self-hosted key presets use only supported scopes and the unified list uses one API page`.

Verified by: [client generation](../../cli/scripts/generate.mjs)

Verified by: [shared operation adapter](../../cli/src/observability/client.ts)

Verified by: [distinct operations](../../contracts/cli/generate.test.mjs)

Verified by: [Core scope handling](../../cli/tests/core.test.mjs)

## CLI-API-3 — Route Cloud calls by method and path

Generate the Cloud observability table from the [endpoint inventory](../../crates/struct-api/contract/endpoints.json).
Select `first_release` routes in the hosted groups for API keys, dashboards, Explore, ingest keys,
monitors, notification groups, Observations, SLOs and telemetry. Review new groups before
routing their requests to a separate origin. Both clients expose six dashboard operations.
Sharing commands does not determine their Cloud destination: synthetic monitors and metric
scrape endpoints stay on the main Cloud API. The table includes Explore's four saved-query
routes even though neither CLI client exposes them.

Apply the table per request relative to `/api`. Ignore query strings and a trailing
slash. Match a parameter to one nonempty segment, except that an Observation detail read allows
the final ID to span segments. Keep static GET routes for phone numbers and PagerDuty services
on the main API even though they resemble notification group IDs. Telemetry usage also stays there.
So does archiving an Observation scope, which the inventory lists in the group `observation-archive`:
Cloud's observability API does not serve it. Core uses a single origin without this adapter.

See `isObservabilityRoute`, `route every projected operation to the correct Cloud origin`,
`sign-in, /me, MCP and the later operations stay on the API server` and
`each call reaches its server with the login and the CLI’s version`.

Verified by: [Cloud route generation](../../cli/scripts/generate.mjs)

Verified by: [route matching](../../cli/src/api/observability-routes.ts)

Verified by: [per-request adapter](../../cli/src/api/struct-api.ts)

Verified by: [route and request matrix](../../cli/tests/observability-routes.test.mjs)

## CLI-BUILD-1 — Bundle mode-specific guides at build time

Build searchable guides from the public documentation. Use `STRUCT_CLI_DOCS` when specified,
otherwise prefer the unified `docs/` tree when it contains `docs.json`, falling back to
`external-docs/`. Look up missing self-hosting topics under `docs/self-hosting/`. Expand imported
snippets. Both bundles derive worked examples from the SIL reference. Add local command
hints only for topics present in that bundle, so the rendered guides can differ. Fail generation
when the examples are missing. Installed commands must find the examples without the source tree.

See `parseObservationGuide`, `bundle` and `bundled guides use current commands and public examples`.

Verified by: [topic selection and conversion](../../cli/scripts/bundle-docs.mjs)

Verified by: [offline content checks](../../cli/tests/docs.test.mjs)

## CLI-SNAPSHOT-1 — Read the entire scope before emitting a snapshot

`baselineSnapshot` follows the selected profile's generated `listObservations` operation with
one credential, 50 rows per request and `includeDefinitions=true`. Validate the scope and
revision on every page. Pair memberships and versions in offer order to select baseline owners.
Keep the original source string and count each distinct definition once in compact UTF-8 JSON.
Reject inconsistent records before writing the result.

Verified by: [snapshot reader](../../cli/src/commands/observations.ts)

Verified by: [pagination and consistency tests](../../cli/tests/observations.test.mjs)

## CLI-CHECK-1 — Keep binding checks local

Analyze a stable source tree without importing application modules or sending source
to the service. Resolve Node targets under one named package. Use the optional SDK
pinned by the CLI for the transform and binding selector. Inspect each module once,
then release its registry and retain bounded diagnostics in the original offer order.
Report unknown when the SDK is unavailable. The deployed version may differ.

For Python, resolve a trusted interpreter outside the source tree and compile code
objects in an isolated subprocess. Treat unavailable, incomplete or invalid analyzer
results as unknown. A 15-second timeout and an 8 MiB output limit bound the subprocess
response. Neither adapter establishes runtime value availability.

Verified by: [Node selector tests](../../cli/tests/check-node.test.mjs)

Verified by: [Python interpreter tests](../../cli/tests/check-python-interpreter.test.mjs)

## CLI-BUILD-2 — Exercise the executable from the packed tarball

The `@struct-ai/cli` package declares Node.js 18 or newer for consumers. Use Node.js 24
for the build. From `cli/`, run `npm test` for the compiled command suite. After populating
the npm cache, run `npm run test:pack` for the installed consumer. The pack step rebuilds the
package. Allow only JavaScript under `dist/`, the manifest, README, `LICENSE` and
`THIRD_PARTY_NOTICES.txt` in the tarball. Verify the installed license and notices against
the package sources.
Check the package identity, version, license and single `struct` entry pointing to `dist/index.js`.

Install the tarball offline with lifecycle scripts disabled in a temporary directory. Run the
doctor, profile, generated client, Observations and skill source suites through the installed
executable using `STRUCT_TEST_BIN`, temporary homes and loopback servers. Check offline help, both
modes at one origin, separate Cloud routing, credential isolation and logout. Verify generation
conflicts and incomplete Markdown exports. The larger command suite runs against the local build.

See `one executable, explicit selection and offline guides for each mode` and
`same origin, separate Cloud and self-hosted credentials, dispatch, overrides and logout`.

Verified by: [build and pack scripts](../../cli/package.json)

Verified by: [tarball and installed entry checks](../../cli/scripts/pack-smoke.mjs)

Verified by: [consumer scenarios](../../cli/tests/profiles.test.mjs)

Verified by: [generated clients](../../cli/tests/generated-clients.test.mjs)

Verified by: [skill sources](../../cli/tests/skill-sources.test.mjs)
