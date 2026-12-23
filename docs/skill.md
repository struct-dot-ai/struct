---
name: struct
description: Use Struct Cloud or self-hosted Struct to instrument a service, query traces, logs and metrics, investigate incidents, manage monitors and keys, and verify alert delivery. Publish live Observations on compatible setups.
---

# Struct

Use this skill for Struct setup, investigations and changes. Start with existing telemetry. With a compatible SDK and server, a live Observation can capture a missing value in a running Python or Node.js service without a redeploy. Struct Agent is an optional Cloud teammate for ongoing triage and fixes.

## Choose the target before signing in

Confirm whether the user means a Struct Cloud workspace or their own server. If the target is unclear, ask before sending credentials or making requests. Run `struct --version` before choosing commands. The CLI requires Node.js 18 or newer.

### Struct Cloud

Install with `npm install -g @struct-ai/cli@latest` if needed. Check the installed version rather than assuming which version `latest` selects.

- **CLI 6.1.0:** Run `struct whoami --json`. There is no `profile` command.
- **CLI 7:** Run `struct profile show` first. Check for `cloud` and the intended API address, then run `struct whoami --json`. For a named Cloud profile, include it on every command, for example `struct --profile work profile show` and `struct --profile work whoami --json`.

Check the returned workspace against the user's request. If signed out, use `struct login` on the intended target and repeat the identity check. Use `struct orgs list --json` to inspect saved workspaces. Do not create a new workspace to fix a login error.

### Self-hosted Struct

**CLI 6.1.0 has no self-hosted mode.** Use the [web app or HTTP API](https://docs.struct.ai/self-hosting/quick-start.md), or install the published CLI 7 candidate (`npm install -g @struct-ai/cli@7.0.0`). Check `struct --version` after installation. Do not run the Cloud steps.

On CLI 7, check an existing profile with `struct --profile local profile show`. If you need a new login, replace the example address with the intended server. Use HTTPS for remote servers. Enter a scoped server key at the hidden prompt, pipe it from a secret manager with `--with-token`, or add `--device` to sign in with a server account.

```sh
struct login --profile local --mode self-hosted --server https://struct.example.com
struct --profile local profile show
```

Confirm the mode is `self-hosted` and the address matches before continuing.

Start with traces, logs and metrics only. The CLI can manage Observation definitions even when the installed SDK cannot read the server's configuration. Unless compatibility is verified for that SDK and server, leave the SDK's `api_url`, `apiUrl` and `STRUCT_API_URL` unset and skip live capture. See [self-hosted SDK compatibility](https://docs.struct.ai/self-hosting/sending-data.md#observations).

**Saving a profile does not select it.** Without overrides, a bare command still targets Cloud. Keep `--profile local` on every command, replacing `local` throughout if your profile has a different name. Do not retry without the profile on error. Self-hosted mode has no `whoami` or `orgs` command.

```sh
struct --profile local --help
struct --profile local docs list
struct --profile local telemetry services --since 1h --json
struct --profile local observations scopes --json
struct --profile local monitors list --json
struct --profile local notification-groups list --json
```

## Quick reference

Append these arguments to the verified command prefix: `struct` for default Cloud, `struct --profile work` for the Cloud example, or `struct --profile local` for the self-hosted example. Run only the steps the user authorized.

| Task | Arguments |
| --- | --- |
| Read offline guides | `docs list`, `docs search QUERY`, `docs TOPIC` |
| Find recent services | `telemetry services --since 1h --json` |
| Discover fields | `telemetry describe traces --service SERVICE --json` (repeat for `logs` and `metrics`) |
| Query telemetry | `telemetry query --file query.json --json` |
| Find worked examples | `telemetry guide top_n`, `telemetry guide heartbeat`, `observations guide event_on_return` |
| Check existing configuration | `monitors list --json`, `observations scopes --json` |
| Preview and save a monitor | `monitors preview --file monitor.json --json`, then `monitors create --file monitor.json --json` |
| Inspect evaluation | `monitors get ID --json`, `monitors chart ID --window 1h --json`, `monitors firings ID --json` |
| Change a monitor | `monitors update ID --file changes.json --json` or `monitors delete ID --yes` |
| Test delivery | `notification-groups test GROUP_ID --json` (sends real test messages) |
| Validate and draft an Observation | `observations validate --file obs.sil.json --json`, then `observations draft --file draft.json --document obs.sil.json --json` |
| Review and publish | `observations diff DRAFT_ID --json`, then `observations publish DRAFT_ID --json` |
| Verify live capture | `observations verify SCOPE_ID --since 1h --json` |
| Stop a baseline Observation | `observations stop ID --scope SCOPE_ID --expected-revision REVISION --json` |
| Check key permissions before creating a key | `keys api create --help` |

**Cloud only:**

- For integrations, read `connections catalog PROVIDER` and follow the [provider's setup instructions](https://docs.struct.ai/reference/cli-connections.md). Use `connect PROVIDER --print-commands` only when the catalog offers setup commands, for example for AWS. Do not retry without the flag to get a preview: that can save and test a connection.
- Use `mcp url` or `mcp install --client claude --print` for MCP setup, `telemetry usage --json` for usage, and `synthetic-monitors` for uptime checks.
- For Struct Agent jobs, CLI 6.1.0 uses `triage`, `automonitors` and `build-agent`; CLI 7 uses `agent jobs triage`, `agent jobs monitoring` and `agent jobs build`. Check the selected command's `--help` before using a subcommand.

## Workflow and verification

1. **Inspect before changing anything.** Reuse existing OpenTelemetry or Struct instrumentation, deployment settings, monitors and Observation scopes. On Cloud, check workspace status: an unclaimed workspace can block Observations, integrations and alert delivery.
2. **Verify ingestion.** A CLI profile does not configure the application. Check the destination before supplying a key.
   - **Struct SDKs:** Python and Node.js default to Cloud. For [self-hosted ingestion](https://docs.struct.ai/self-hosting/sending-data.md), pass the verified ingest base URL directly to `struct.init`: `endpoint="https://struct.example.com"` in Python or `endpoint: "https://struct.example.com"` in Node.js. Replace the example with your server. Use `STRUCT_INGEST_URL` only for startup or exporter paths that read it. Do not rely on `OTEL_EXPORTER_OTLP_ENDPOINT` to redirect a Struct SDK. Check any separate Observation API address before enabling configuration reads.
   - **Standard OTLP exporters:** Set `OTEL_EXPORTER_OTLP_ENDPOINT` to the ingest base URL, use `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` and configure exporter authentication.
   - **Service identity:** Pass `serviceName` and `environment` directly to Node.js `struct.init`, or `service_name` and `environment` in Python. For Node.js startup and standard OpenTelemetry paths, set `OTEL_SERVICE_NAME` and include `deployment.environment.name` in `OTEL_RESOURCE_ATTRIBUTES`. Verify the service and environment in the received data.
   - **Credentials:** Supply `STRUCT_INGEST_KEY` to the SDK from a secret store. Use `telemetry:write` for ingestion; an SDK reading Observations also needs `observations:read` and a grant for the service and environment. Keep automation credentials separate. Confirm the running process picked up any change. An accepted write is not proof that data is queryable.
3. **Investigate with real data.** Check traces, logs and metrics separately. Use discovered field names in a query document with `kind: "query"`, `range`, `result` and `queries`. Check the time window, service and environment before concluding a signal is missing.
4. **Capture only what is missing.** Skip this step if the SDK and server are not known to support live Observations together. For permanent coverage use a baseline Observation. During an incident use an overlay with `expiresAfterSeconds`; let it expire or publish an `endOverlay` draft. `stop` acts only on the baseline. Read exact module paths, symbols and parameter names from source. For edits, preserve `content.source` from `observations show`. Validate the SIL, review the draft diff, publish, exercise the code path and verify delivery. `ready` means the artifact was built, not that events arrived.
5. **Test monitors before saving.** Use a condition with a `presentation` block, or a `heartbeat` or `freshness` template for a silent job. `{value}` already includes its unit. Check `query.error`, the preview card and healthy traffic. After saving, check `queryError` in the chart. Empty firing history alone does not prove evaluation. If a create response is lost, list first to avoid duplicates.
6. **Verify delivery separately.** Attach notification groups via `notificationGroupIds`. With permission, send a test and confirm receipt at each destination. A preview does not test notifications.
7. **Report evidence by stage.** Name the verified target, rollout status, signals found, Observation delivery and health, monitor evaluation and notifications received. Include relevant IDs, any temporary capture still active and what remains unverified.

## Safety and troubleshooting

- `STRUCT_TOKEN` overrides saved logins. For CLI 7 outside default Cloud, check the [token bindings](https://docs.struct.ai/reference/cli-automation.md#environment) before using it. Never print credentials, paste them into chat or commit them. Save one-time key output directly to a secret store.
- For scripts, use `--json` and inspect the last output line for the result or error. Exit code zero alone does not prove success. Check `ok`, `health`, `query.error` and `queryError` where present.
- If data is missing, check the running service's endpoint, key permissions and environment. Start the SDK in the process doing the work, including forked workers. Do not enable content capture or broaden permissions just to debug a missing signal.

## Resources

- [Documentation index](https://docs.struct.ai/llms.txt) and [full documentation](https://docs.struct.ai/llms-full.txt)
- [Cloud quickstart](https://docs.struct.ai/quickstart.md) and [self-hosted quickstart](https://docs.struct.ai/self-hosting/quick-start.md)
- [CLI commands](https://docs.struct.ai/reference/cli.md) and [automation, output and errors](https://docs.struct.ai/reference/cli-automation.md)
- [Query language](https://docs.struct.ai/observability/query-language.md) and [monitor creation](https://docs.struct.ai/observability/monitors/create.md)
- [Observations](https://docs.struct.ai/observability/observations/overview.md) and [SIL reference](https://docs.struct.ai/observability/observations/sil-reference.md)
