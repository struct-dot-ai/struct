---
name: struct
description: Choose the right Struct Cloud workspace or self-hosted server before checking telemetry, investigating an alert, or setting up monitoring.
---

# Struct

Confirm the target before sending credentials or running queries. If it is unclear, ask. For CLI access, run `struct --version` and follow only the matching section. Keep credentials out of chat and source control.

## Struct Cloud

For dynamic observability workflows, follow the matching skill from the `struct-v0.6.0` release:

- [`struct-setup`](https://github.com/struct-dot-ai/agent-skills/blob/struct-v0.6.0/plugins/struct/skills/struct-setup/SKILL.md) — workspace, CLI/MCP and SDK setup and delivery verification.
- [`struct-debug`](https://github.com/struct-dot-ai/agent-skills/blob/struct-v0.6.0/plugins/struct/skills/struct-debug/SKILL.md) — live issue and alert investigation, runtime Observations and merged-PR monitoring.
- [`struct-query`](https://github.com/struct-dot-ai/agent-skills/blob/struct-v0.6.0/plugins/struct/skills/struct-query/SKILL.md) — read-only telemetry queries, record inspection and observability health reviews.

Reading these links does not install the skills or connect an account. Use the [plugin guide](https://docs.struct.ai/mcp/plugin.md) for installation. The bundled connection targets Cloud; verify its workspace separately from any CLI login.

If using the [CLI](https://docs.struct.ai/reference/cli.md):

- **6.1.0:** Run `struct whoami --json`. There is no `profile` command.
- **7:** Run `struct profile show` first. Confirm `cloud` and the intended API address, then run `struct whoami --json`. For a named profile, make sure every command names it once, including `struct --profile work profile show` and `struct --profile work whoami --json`.

Check the returned workspace before continuing. `STRUCT_TOKEN` overrides saved logins; check [token bindings](https://docs.struct.ai/reference/cli-automation.md#environment) before using it with CLI 7.

## Self-hosted Struct

Use the [self-hosted quickstart](https://docs.struct.ai/self-hosting/quick-start.md), not the Cloud plugin or workspace commands. CLI 6.1.0 has no self-hosted mode. Use the web app or HTTP API, or install CLI 7 with `npm install -g @struct-ai/cli@latest` and check `struct --version`.

On CLI 7, reuse the intended profile. If you need a login, replace the example address with your server and enter a scoped key at the hidden prompt:

```sh
struct login --profile local --mode self-hosted --server https://struct.example.com
```

Run `struct --profile local profile show`. Confirm `self-hosted` and the exact server address before a read such as `struct --profile local monitors list --json`. Use your profile name in place of `local` throughout. **Never retry without the profile:** saving it does not change the Cloud default.

[Configure the application separately](https://docs.struct.ai/self-hosting/sending-data.md). Python and Node.js SDKs default to Cloud, not the CLI profile. For direct `struct.init` calls, pass your server's ingest URL as `endpoint`, plus `environment` and `service_name` (Python) or `serviceName` (Node.js). Verify the destination before supplying a key. Start with telemetry. To load Observations too, set the SDK's API address (`api_url`, `apiUrl` or `STRUCT_API_URL`) to your server, after checking [which SDK releases can load them](https://docs.struct.ai/self-hosting/sending-data.md#observations).
