# Struct CLI

`@struct-ai/cli` 7.0.1 provides one command, `struct`, for Struct Cloud and self-hosted Struct. Run it with Node.js 18 or newer. Use `--json` for scripts. Results go to stdout and progress goes to stderr. Commands that wait for approval or stream rows can print multiple JSON lines. The last line contains the result or error.

## Struct Cloud

Without overrides the target is Struct Cloud at `https://api.struct.ai`. Dashboard and other observability requests use `https://obs-api.struct.ai`. Account, Agent and other Cloud operations use the main API.

```sh
struct profile show
struct quickstart
struct docs cli/auth
struct login
struct whoami
struct orgs list
struct agent jobs build settings show
struct agent automations list
```

Use `struct login --device` on a machine without a browser. The CLI keeps separate workspace logins, refreshes OAuth grants under a lock and revokes its own grant on logout. A token piped into `struct login --with-token` remains under its issuer's control. Use `struct agent --help` for jobs, memory, skills, automations and artifacts. Use `struct mcp install --help` to configure an MCP client.

## Self-hosted Struct

Choose a profile and an HTTP(S) origin. Use HTTPS except for local development. Login prompts for a hidden key and verifies it before saving. For noninteractive use, pipe the key on stdin with `--with-token`. A person with an account on the server can instead run `login --device` and approve the code it prints in the server's web app; the CLI then acts with their role.

```sh
struct login --profile local --mode self-hosted --server http://127.0.0.1:8080
struct --profile local --help
struct --profile local docs keys
struct --profile local telemetry services
struct --profile local monitors list --json
struct --profile local logout
```

To list saved dashboards, scheduled HTTP checks or Prometheus scrape endpoints, use
`struct --profile local dashboards list`, `struct --profile local synthetic-monitors list`
or `struct --profile local scrape-endpoints list` before logging out. Check
`struct --mode self-hosted --help` first: CLI 7.0.0 and 7.0.1 don't include these
commands in self-hosted mode. Your server checks permissions on each request.

Self-hosted commands also cover telemetry, monitors, notification groups, keys, Observations and the people who sign in: `struct setup admin` makes the first admin account and `struct members` invites and manages people. They use one server and its key. Logout removes only the saved copy. Revoke the key on your server to invalidate it. Help, bundled docs and `observations guide` work offline. The telemetry language guide comes from the selected server.

## Diagnose telemetry and live Observations

Send a request to your running app, then check one service and environment.

```sh
struct doctor --service checkout-api --environment development --json
```

In either mode, doctor reads the last 15 minutes by default. Use `--since` to change
the window from one minute to 30 days. On a self-hosted server, the telemetry read needs
`telemetry:read` and Observation verification needs `observations:publish`. Doctor never
changes the app or publishes an Observation.

- Check ordinary spans and logs separately from Observation captures. A count of
  `null` means Struct couldn't filter that signal by environment. An HTTP
  instrumentation scope suggests automatic tracing is working. This includes
  Node services that only use `fetch` and emit spans from
  `@opentelemetry/instrumentation-undici`.
- Look for `issue_reported` under target preparation or configuration polling.
  A transform or target binding failure can coexist with a successful capture.
  For a published revision, a ready artifact means only that a download is available.
- A recent Observation event or span shows a capture worked on at least one instance.
  A matching metric name alone is weaker evidence because app code can emit that name.
  Even a capture leaves current polling unknown.

If `observations.verification` is `partial`, the scope report may omit evidence.
Run `struct observations verify <scope-id> --observation <id>` to narrow the check
to one Observation. Add `--since 15m` to match the default doctor window.

Exit 0 means the report completed. Results aggregate across instances. For a fresh
test, publish a safe Observation in development, exercise its target without restarting,
run `struct observations verify <scope-id>` and check the new value in telemetry.

## Save an Observation baseline snapshot

Use `struct observations scopes` to find a service and environment. In Cloud or self-hosted mode,
run `struct observations status <scope-id> --snapshot` for counts or add `--json` to export
the enabled baselines at one revision. The JSON contains the exact SIL source. Keep it private.

Follow each Observation's ordered `definitionIds` in `definitions` to get its source and digest.
Temporary overlays are excluded. The `skipped` list explains stopped, overlay-only and empty
entries. Check the exit code before using the result. If a page is stale or incomplete, retry
the whole command. The snapshot supports up to 10,000 Observations and 32 MiB of unique
definition records. Use `struct observations verify <scope-id>` to check live delivery.

## Check Observations before merging a refactor

From a Node package directory or a Python import root, choose the scope for your service and environment.

```sh
struct observations scopes --json
struct observations check --root . --scope "$SCOPE_ID" --json
```

The Node checker does not apply the SDK's `STRUCT_OBSERVATIONS_INCLUDE` or
`STRUCT_OBSERVATIONS_EXCLUDE` environment filters. For example, a function in
`cart.js` can be `compatible` even if `STRUCT_OBSERVATIONS_EXCLUDE=cart.js`
keeps the SDK from instrumenting that file at startup. Check the deployed filters
before relying on the result.

For CI, export one snapshot and check it against both source trees. Your CI system
chooses the revisions. Keep the snapshot private and stop if the export fails.

```sh
struct observations status "$SCOPE_ID" --snapshot --json > snapshot.json &&
  struct observations check --root ./before --file snapshot.json --json > before.json &&
  struct observations check --root ./after --file snapshot.json --json > after.json
```

Compare `status` by `observationId`. Renaming a parameter can break a capture or
cause a different `selectedDefinitionId` to bind. An exit code of zero means the
report completed. Review `unknown` and `unsupported` separately. The checker runs
locally without starting the application. Confirm delivery with fresh traffic and
`struct observations verify` after deployment.

The `EXPECTATION` column in `verify` (`activationExpectation` with `--json`) shows
`awaiting_code` for a baseline whose description starts with the line `[awaiting-code]`,
published for code that may not be deployed yet. It never changes the status or health
beside it. After rollout, check fresh values even if an older version is delivering,
then clear the line. A dash means the server doesn't report the expectation.

## Moving to CLI 7

CLI 7 is the default on npm. The Agent commands moved under `struct agent`, and the old names no longer work: `struct triage`, for example, is now `struct agent jobs triage`. Look up the others in the [table of old and new commands](https://docs.struct.ai/reference/cli#agent-command-paths), or stay on the old version with `npm install -g @struct-ai/cli@6.1.0`.

For MCP setup, replace bare `struct connect` or `struct connect --agent claude_code` with `struct mcp install --client claude --print`. Replace `struct connect --agent cursor` with `struct mcp install --client cursor --print`. Omit `--print` to apply the configuration. Replace `struct connect --agent other_mcp` with `struct mcp url` and enter the URL in your client. Use `struct connect <provider>` for Cloud integrations.

If you previously saved a single server key in `~/.struct/key.json`, sign in again with a named profile using the self-hosted login command above. CLI 7 leaves that file untouched and never reads it.

Recovery commands include the selected profile or the custom server and mode. For example, if
`struct --profile work whoami` needs a new login, run `struct --profile work login`.
If a new Cloud profile uses a separate observability server, the retry command includes
`STRUCT_OBSERVABILITY_API_URL` until login saves both server addresses.

Commands inside `--json` output also name the selected profile, or the custom server and mode.
Run `verification.argv`, which `struct observations publish` and `stop` return, as given. Don't
pick out its words by position, or add `--profile`, `--mode` or `--server` again, which exits 2.

In the default Cloud profile, `struct logout` and `struct logout --all` also check for earlier
single-login files (`~/.struct/config.json` and `~/.struct/mcp-config.json`). Only recognized
Cloud logins for the selected origin are revoked and removed. A failed revocation exits 1 even
when the local copy was removed. Named profiles, self-hosted mode and `logout --org` leave
these files alone.

## Choosing a target

Flags override environment settings, which override the saved profile. An override that conflicts with a named profile fails. Use `struct profile add --profile work --mode cloud --server https://struct.example.com` to bind a name before login. Select it with `--profile work` or `STRUCT_PROFILE=work`. Names are immutable and a named login leaves the default unchanged. Put the server mode before `notion configure`, which has its own `--mode` option.

| Flag | Environment | Default |
| --- | --- | --- |
| `--profile` | `STRUCT_PROFILE` | `default` |
| `--mode` | `STRUCT_MODE` | Cloud for the built-in target. Choose explicitly for a new profile or a custom origin. |
| `--server` | `STRUCT_API_URL` | Built-in API for Cloud. Required for self-hosting. |

Custom Cloud origins serve both APIs by default. To use a separate observability API, set `STRUCT_OBSERVABILITY_API_URL` when creating a named Cloud profile. This server receives the Cloud credential. Self-hosted mode ignores that setting. Requests never switch modes on failure.

Named profiles store their target and owner-only credential files under `~/.struct/servers/<name>/`. The default Cloud profile uses the existing per-origin workspace store under `~/.struct/`. Self-hosted saved keys require a named profile. Do not copy session files between profiles.

`STRUCT_TOKEN` overrides saved credentials in memory. Only the default profile at the built-in Cloud origin accepts an unqualified token. Otherwise supply a matching `STRUCT_TOKEN_MODE` and `STRUCT_TOKEN_ORIGIN`. If a named Cloud profile specifies an observability override, also set `STRUCT_TOKEN_OBSERVABILITY_ORIGIN` to that origin. A mismatch stops the command. For example, with a self-hosted key supplied as `STRUCT_TOKEN` by your secret store, run

```sh
export STRUCT_MODE=self-hosted STRUCT_API_URL=https://struct.example.com
export STRUCT_TOKEN_MODE=self-hosted STRUCT_TOKEN_ORIGIN=https://struct.example.com
struct monitors list --json
```

## Build and verify

Use Node.js 24 and npm in `cli/`. The build needs `cloud.json`, proposed by the contract sync, and `core.json`, generated in this repository from the Rust contract, both in [contracts/cli](../contracts/cli/README.md). To build against other contracts, set `STRUCT_CLI_CONTRACTS` to a directory containing both projected files. Orval generates separate Axios clients at build time. Cloud routing uses the [public endpoint inventory](../crates/struct-api/contract/endpoints.json) in this repository. Include that file in sparse checkouts, even when overriding the client contracts. No additional server checkout, service account or running server is needed.

Offline guides come from the public docs tree (`../docs` when unified, otherwise `../external-docs` and `../docs/self-hosting`). Set `STRUCT_CLI_DOCS` to build against another reviewed public docs root. The public SIL reference supplies the worked examples. Generated files stay out of version control.

```sh
npm ci --ignore-scripts
npm test
npm run test:pack
```

Tests run against local fixtures and temporary home directories. The pack check builds the tarball, installs it offline in a temporary directory using the lockfile and tarballs cached by `npm ci` and runs the installed `struct` against loopback servers.

## License

[MIT](LICENSE) © 2026 VillageAI Inc.
