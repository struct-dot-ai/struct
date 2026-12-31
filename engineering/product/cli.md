---
covers:
  - cli/package.json
  - cli/src/**
  - cli/tests/**
  - cli/scripts/pack-smoke.mjs
  - cli/scripts/bundle-docs.mjs
  - docs/reference/cli*.mdx
  - docs/changelog/cli.mdx
---
# Struct CLI behavior

The [CLI guide](../../cli/README.md) gives runnable examples for Cloud and self-hosted Struct.
The [CLI architecture](../architecture/cli.md) describes how one executable keeps the two targets
separate. In the examples below, a server profile selects an installation. A Cloud workspace login
belongs to that installation.

## CLI-DOCTOR-1 — Diagnose setup for a service and environment

In either mode, `struct doctor --service <name> --environment <name>` reads telemetry and
Observation evidence for that exact pair. Default to 15 minutes. Accept `--since` from
one minute through 30 days. Reject invalid inputs with exit 2 before making requests.

Report ordinary span and log counts, recognized HTTP instrumentation, target preparation,
configuration polling and delivery separately. Keep unknowns distinct from zero counts.
Show partial reads and access limits. A capture can coexist with a transform issue or an
unresolved binding on another enabled Observation. Report both. A metric registration or
span output problem alone does not imply a failed target binding. A metric name alone cannot establish a capture. A historical capture
cannot establish current polling or identify the installed revision.

Exit 0 means a report was produced. Keep the telemetry counts if Observation access
returns 403. Fail on invalid query results or an inconsistent scope. Expose aggregate
evidence without including process identifiers, diagnostic paths or captured payloads.

Verified by: [doctor command scenarios](../../cli/tests/doctor.test.mjs)

## CLI-70 — Give each Agent action one command path

In version 7, all 71 moved Cloud actions have one path under `struct agent`. Keep monitoring
settings and providers under `jobs monitoring`, route channels and monitors under `jobs triage`,
and put build settings under `jobs build`. Memory, skills, automations and artifacts are direct
children of `agent`. For example, use `struct agent jobs triage channels list`. Reject the seven
former roots as unknown commands with exit 2 before any request. Keep integrations such as
`struct connect` at the top level.

See `all 71 moved Agent actions have a unique current path and no legacy root` and
`Agent help exposes the three jobs and existing controls only`.

Verified by: [command compatibility checklist](../../cli/tests/agent-basics.test.mjs)

## CLI-71 — Export enabled baselines from one scope revision

In either mode, `struct observations status <scope-id> --snapshot` shows counts. With `--json`,
return the scope ID, revision, enabled baselines in offer order, unique definitions with exact
SIL, and skipped IDs with a reason. Exclude temporary overlays. An empty scope succeeds.
Reject `--revision`, `--observations`, `--limit` and `--cursor` with exit 2 before reading.

A stale cursor preserves the server error. Missing definitions, inconsistent pages or repeated
cursors fail with `incomplete_snapshot`. More than 10,000 Observations or 32 MiB of unique
definition records fails with `snapshot_too_large`. Emit no partial result on failure.

Verified by: [snapshot success and failure cases](../../cli/tests/observations.test.mjs)

Verified by: [installed profile routing](../../cli/tests/profiles.test.mjs)

## CLI-72 — Check Observation bindings against local source

In either mode, `struct observations check --root <directory>` accepts exactly one
of `--scope <id>` or `--file <path|->`. The scope path uses the same snapshot as
`status --snapshot`. A local file contains a snapshot or validated SIL 0.1.0.
Use a snapshot for scheduled retirement. The command never publishes.

An exit code of zero means the advisory report completed. A definite mismatch lets
the next definition compete in offer order. An unknown or unsupported earlier
candidate prevents fallback selection. Only a compatible row has a selected ID.
An awaiting-code expectation is informational. Confirm runtime delivery separately.

Verified by: [scope, snapshot and local input tests](../../cli/tests/observations.test.mjs)

Verified by: [module layout and binding tests](../../cli/tests/check-node-layout.test.mjs)

Verified by: [Python binding tests](../../cli/tests/check-python.test.mjs)

## CLI-73 — Show author intent beside live delivery

In either mode, `struct observations verify` prints the server's `activationExpectation` in
an `EXPECTATION` column after `STATUS`. Print a dash when the server leaves it out. Never
derive a value or let it change the status, summary, health reasons or exit code. When a row
is `awaiting_code`, say below the table that `target_pending` is expected until the code ships,
and to verify fresh values after rollout before clearing the marker. With `--json`, pass the
server's field through and add none of its own.

Verified by: [expectations beside status and health](../../cli/tests/observations.test.mjs#verify%20reads%20live%20delivery,%20artifact%20readiness,%20metricsSeen,%20health%20issues,%20truncation,%20and%20observability%20gating)

## CLI-74 — Say what removing a connection does to its credential

Before removing an Azure, Google Cloud or Kubernetes connection without `--yes`, say that
Struct deletes its stored copy of the credential unless another connection uses it, that
older unlinked connections may leave stored credentials behind, and that access at the
provider must be revoked there.

See `remove needs --yes without a terminal and reports a typed refusal` and
`connections remove confirmation describes exclusive credential deletion for azure, gcloud, and kubernetes`.

Verified by: [removal warnings](../../cli/tests/connections.test.mjs)

## CLI-MODE-1 — Show only commands the selected installation supports

Both modes offer doctor, telemetry, monitors, notification groups, keys, Observations, docs and
local profile controls. They share the same `dashboards`, `synthetic-monitors` and
`scrape-endpoints` actions, including writes. The selected server checks permissions.
Cloud connection polling stays under `connections` in Cloud mode only.

Self-hosted login uses a key, or a device code the signed-in person
approves. Its command tree includes `members` and `setup admin` and excludes Cloud workspaces,
Agent jobs, telemetry usage, deploy keys and Observation scope archiving. Reject an unavailable
path even when the user asks for nested help. Never switch modes to satisfy a command.

See `one executable, explicit selection and offline guides for each mode` and
`the self-hosted command tree has only the observability commands, with no organisations`.

Verified by: [mode selection](../../cli/tests/profiles.test.mjs)

Verified by: [self-hosted commands](../../cli/tests/core.test.mjs)

Verified by: [installed command requests](../../cli/tests/generated-clients.test.mjs)

## CLI-PROFILE-1 — Select a target explicitly

`struct profile show` reports the target without reading a login. With no overrides it reports
`default`, `cloud` and `https://api.struct.ai`. Resolve each selector from the flag first, then
the environment, then the saved profile.

| Flag | Environment | Meaning |
| --- | --- | --- |
| `--profile` | `STRUCT_PROFILE` | Server profile name |
| `--mode` | `STRUCT_MODE` | `cloud` or `self-hosted` |
| `--server` | `STRUCT_API_URL` | HTTP(S) origin, with an optional trailing slash |

A new profile or an unbound custom origin needs an explicit mode for network use. Self-hosted
mode requires a server. Reject credentials, paths, queries and fragments in an origin. Normalize
the host and default port so `https://LOCALHOST:443/` and `https://localhost` select the same origin.

See `configure`, `target` and `one executable, explicit selection and offline guides for each mode`.

Verified by: [selector precedence](../../cli/src/config/target.ts)

Verified by: [target defaults and invalid origins](../../cli/tests/profiles.test.mjs)

## CLI-PROFILE-2 — Keep named profiles independent

Create a name with `profile add --profile <name>` or bind it during `login --profile <name>`.
Selecting that name leaves the default unchanged. A conflicting mode, server or Cloud observability
origin is a usage error even on logout. Two profiles may use the same server. Copying a saved
session between them must fail with `credential_mismatch` before using or removing the credential.

See `same origin, separate Cloud and self-hosted credentials, dispatch, overrides and logout` and
`copied sessions are rejected before use or removal, even within a mode`.

Verified by: [profile isolation](../../cli/tests/profiles.test.mjs)

## CLI-PROFILE-3 — Keep printed commands on the selected server

Every `struct` command the CLI prints while it runs must reach the server that run used, even
from a fresh shell. This covers results, notices, errors and commands inside `--json`. Name the
selected profile, or the mode and address when no profile is saved. With the default Cloud
profile, print plain `struct`. Never include a key or token, so a run that used `STRUCT_TOKEN`
needs it again. Leave out an address that is not a valid origin because it can hold a password.

When the server sends a complete command, such as `cliCommand` or `connectCommand`, change only
its start. Leave sentences the server wrote alone, even when they name a command. Help and guides
keep the commands they were written with.

See `selectedCommand`, `every command printed while the CLI runs takes its start from the selected server`,
`a printed next step, run as printed in a fresh shell, reaches the server it came from`,
`commands inside --json, run as given in a fresh shell, reach the server they came from` and
`printed commands stay plain on Struct Cloud and never repeat an unusable address`.

Verified by: [the shared start of a command](../../cli/src/config/target.ts)

Verified by: [source check for commands written by hand](../../cli/tests/printed-commands.test.mjs)

Verified by: [requests each server received](../../cli/tests/profiles.test.mjs)

## CLI-5 — Use the environment token only for its intended target

When a command resolves a credential, a nonempty `STRUCT_TOKEN` takes precedence over saved
logins for that invocation. Never save the override. Only the default profile on the built-in
Cloud origin accepts an unqualified token. Elsewhere, set matching `STRUCT_TOKEN_MODE` and
`STRUCT_TOKEN_ORIGIN`. A named Cloud profile with an explicit observability origin also needs
`STRUCT_TOKEN_OBSERVABILITY_ORIGIN` to match it. Reject mismatches with exit 4 before sending a
request. Login checks its own input and logout acts on saved credentials.

See `environmentToken`, `STRUCT_TOKEN is used in memory only and wins over saved logins` and
`same origin, separate Cloud and self-hosted credentials, dispatch, overrides and logout`.

Verified by: [binding checks](../../cli/src/config/target.ts)

Verified by: [workspace selection](../../cli/tests/account.test.mjs)

Verified by: [token overrides](../../cli/tests/profiles.test.mjs)

## CLI-MODE-2 — Use the right API for the selected mode

The built-in Cloud target sends dashboard and other observability operations to `https://obs-api.struct.ai`.
Account and Agent requests stay on the main API. A custom Cloud server serves both by default.
To send these operations and the Cloud credential to a different origin, bind
`STRUCT_OBSERVABILITY_API_URL` when creating a named Cloud profile. Self-hosted commands use
one server and ignore this override. An unavailable observability API must surface an error.

See `the observability address: its own setting, else obs-api.struct.ai for Struct’s API, else the server`,
`an unreachable observability API is named in the error` and
`same origin, separate Cloud and self-hosted credentials, dispatch, overrides and logout`.

Verified by: [Cloud routing](../../cli/tests/observability-routes.test.mjs)

Verified by: [requests received in each mode](../../cli/tests/profiles.test.mjs)

## CLI-MODE-3 — Verify a self-hosted key before saving it

Saving or removing a self-hosted key requires a named profile. Read the key from a hidden prompt
or piped stdin with `--with-token`. Never echo it. Check the monitor templates endpoint before
saving. Accept success or a 403 with a notice that monitor access is restricted. A 401 rejects
the key with exit 4. An unreachable server cannot establish that the key works. Logout removes
the local copy only. The server key remains usable until revoked or expired.

See `login needs a server, a key from stdin or a terminal, and never repeats the input`,
`a key that may not read monitors is saved, and works for what it may do`,
`a wrong key fails with a clear message and is never saved` and `logoutCommand`.

Verified by: [key login and logout](../../cli/src/core/login.ts)

Verified by: [self-hosted key checks](../../cli/tests/core.test.mjs)

## CLI-8 — Use a device code only when the server offers it

Browser login uses a local callback. Explicit `login --device` requires an advertised device
endpoint. If a browser is unavailable, automatic selection can use a supported device flow.
Keep the approval request on the selected server.

See `device login with --device uses only the advertised path on the configured server`,
`--device fails clearly when the server does not advertise device login` and `authorize`.

Verified by: [login selection](../../cli/src/commands/login.ts)

Verified by: [device and browser flows](../../cli/tests/login.test.mjs)

## CLI-10 — Confirm the workspace before saving a Cloud login

If the approved workspace differs from the one requested with `--org`, discard the new grant,
attempt revocation and leave existing logins alone.

See `login --org fails, revokes the new grant and saves nothing when another workspace is approved`.

Verified by: [workspace check](../../cli/tests/login.test.mjs)

## CLI-11 — Report browser sign-in only after saving the login

Use an ephemeral loopback port and an S256 PKCE challenge. Check the callback state before
exchanging the code. Keep the browser waiting until the login outcome is known. A failed
exchange must show a failure page and leave no new login.

See `startLoopbackLogin`, `callback rejects a mismatched state and ignores other paths`,
`the browser page says signed in only once the login is saved` and
`a failed code exchange shows a failure page in the browser and saves nothing`.

Verified by: [authorization flow](../../cli/src/auth/oauth-flow.ts)

Verified by: [callback checks](../../cli/tests/callback-safety.test.mjs)

Verified by: [browser outcome](../../cli/tests/login.test.mjs)

## CLI-12 — Keep a separate Cloud login for each workspace

`orgs switch` selects an existing login without a new approval. When the selected workspace
is missing, use the only saved login if exactly one remains. With several choices and no
selection, require the user to choose.

See `orgs list/switch: one profile per workspace, switch selects without a new login` and
`resolveCredential`.

Verified by: [workspace selection](../../cli/tests/account.test.mjs)

Verified by: [credential resolution](../../cli/src/auth/credentials.ts)

Verified by: [saved workspace lookup](../../cli/src/config/profiles.ts)

## CLI-20 — Finish setup in the original workspace

Resolve the credential once for a multi-request setup command. If another process changes
the selected workspace between a read and a write, keep the write in the original workspace.

See `a workspace switch mid-command never sends later writes to the other workspace`.

Verified by: [multi-request setup](../../cli/tests/automonitors.test.mjs)

## CLI-13 — Protect an existing browser login

Cloud `login --with-token` checks the token read from stdin before saving it. It may replace
another supplied token for that workspace. Refuse to overwrite a browser login, even while
another process is renewing it.

See `--with-token saves a profile from stdin after checking it, and never prints the token` and
`--with-token refuses a browser login renewed by another process during the check`.

Verified by: [token replacement](../../cli/tests/login.test.mjs)

## CLI-17 — Report the actual outcome of Cloud logout

For a CLI OAuth grant, attempt revocation and remove the saved login. If revocation fails,
report that the grant may remain active and exit 1. For a supplied token, remove the local
copy without claiming revocation. Leave other workspaces alone on single-workspace logout.

For the default Cloud profile, check earlier single-login files against the exact server
origin. Skip this cleanup with `--org` because the earlier files lack a reliable workspace ID.
Keep the selected profile or explicit server and mode in recovery instructions. A retry in
a fresh shell must reach the same target.

See `logout reports a failed server revocation with exit 1 and never claims a remote logout` and
`logout of a --with-token profile removes it locally without claiming revocation`.

Verified by: [logout outcomes](../../cli/tests/account.test.mjs)

## CLI-1 — Keep stdout usable by scripts

Send progress to stderr. With `--json`, emit one compact JSON document per line. The last
line contains the result or an error object. A command awaiting approval may first emit a
`waiting_for_human` event. `telemetry query --all` streams rows in order before its summary.
A script must check that final outcome even after receiving rows. Treat words after `--`
as operands, including `--json`.

See `--json output is compact JSON Lines: one line per document`,
`--json after the -- option terminator is an operand, so output stays plain text`,
`login --json prints the link first as JSON Lines, then one result, on an ephemeral loopback port`
and `query --all prints every row once, in order, one JSON line each, following nextCursor`.

Verified by: [output conventions](../../cli/tests/agent-basics.test.mjs)

Verified by: [approval event](../../cli/tests/login.test.mjs)

Verified by: [streaming query](../../cli/tests/telemetry.test.mjs)

## CLI-2 — Keep exit codes stable

Use 0 for success, 1 for ordinary failures, 2 for usage errors, 3 for a required trust check
such as verifying an SSH host fingerprint, and 4 when authentication is required. Return
usage errors as one JSON error document in JSON mode. Avoid echoing the invalid operand.

See `ExitCode`, `--json usage errors print one JSON error document on stdout`,
`an invalid Agent argument never reaches the API or appears in output` and
`an SSH host key Struct must check first exits 3 with its fingerprint`.

Verified by: [exit codes](../../cli/src/cli/runtime.ts)

Verified by: [parse failures](../../cli/tests/agent-basics.test.mjs)

Verified by: [trust check](../../cli/tests/connect.test.mjs)

## CLI-53 — Keep local guides available offline

Help, version, bundled `docs` and `observations guide` need no login or running server.
The available topics follow the selected mode. For example, `struct docs keys` on a self-hosted
profile explains the server keys. `telemetry guide` fetches the query guide from the server.

See `one executable, explicit selection and offline guides for each mode`,
`struct observations guide works offline, rejects prototype keys, and never echoes secret operands`
and `query, describe and guide use typed APIs and return structured data`.

Verified by: [offline selection](../../cli/tests/profiles.test.mjs)

Verified by: [bundled examples](../../cli/tests/docs.test.mjs)

Verified by: [server guide](../../cli/tests/telemetry.test.mjs)
