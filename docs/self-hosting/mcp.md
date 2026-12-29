---
title: "MCP server"
description: "Connect a client and control access to tools on your installation."
---

Struct answers the [Model Context Protocol](https://modelcontextprotocol.io) at `/mcp`, on the
API's port (`STRUCT_PORT`). An AI agent that speaks MCP can then read your telemetry, make
notification groups and monitors, follow their firings, make synthetic monitors, and add, change and
check Observations, with a key you give it.

Each tool call makes one request to a route of the API with the agent's key, so a tool can do
exactly what its route does for that key, with the same checks and the same errors. An agent is
shown only the tools its key may call.

## Connect an agent

Give the agent the address and a key. Most MCP clients take a configuration like this one:

```json
{
  "mcpServers": {
    "struct": {
      "type": "http",
      "url": "http://localhost:8080/mcp",
      "headers": {"Authorization": "Bearer sk-..."}
    }
  }
}
```

Use an API key with only the scopes the agent needs (see [Keys](keys.md#api-keys)), such as
`telemetry:read` and `monitors:read` for an agent that looks into problems, and
`observations:publish` for one that adds Observations. The administrator key works too, and is the
only key that may manage notification groups, or change or run synthetic monitors. An ingest key is
refused with `403`.

## The protocol

- **Both versions.** Struct serves the current version of the protocol, `2026-07-28`, where every
  request says its version and needs no handshake, and the versions up to `2025-11-25`, which
  start with `initialize`. A client that knows both finds the versions with `server/discover`.
- **No sessions.** Struct keeps no state between requests and sends no `Mcp-Session-Id`. `GET` and
  `DELETE` on `/mcp` are answered `405`: there is no stream to open and no session to end.
- **JSON answers.** A request that expects a result gets one JSON answer; a notification, such as
  `notifications/initialized`, gets `202` with no body. No tool streams progress.
- **Limits.** `/mcp` serves as many requests at once as `STRUCT_API_MAX_IN_FLIGHT` allows the API,
  and stops one after `STRUCT_API_REQUEST_TIMEOUT_SECONDS`, the check of its key included. Either
  answer is `503`.
- **Checked headers.** Struct refuses, with `400`, a protocol version it does not speak, and
  `MCP-Protocol-Version`, `Mcp-Method` or `Mcp-Name` headers that do not match the request's body.
- **Browsers.** A request whose `Origin` header names an origin not listed in
  `STRUCT_MCP_ALLOWED_ORIGINS` is refused with `403` before its key is read. A listed origin's
  browser can call Struct: its preflight is answered, and the answers carry
  `Access-Control-Allow-Origin`. Agents and command-line clients send no `Origin`, so the default,
  none listed, suits them.

This is a request in the current version, listing the tools:

```bash
curl -s -X POST $STRUCT_URL/mcp \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/list' \
  -d '{"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}}}}' | jq '.result.tools[].name'
```

## Tools

| Tool | Does | Key |
|---|---|---|
| `list_notification_groups`, `get_notification_group`, `list_notification_group_monitors` | Read notification groups, and which monitors use one | Administrator |
| `create_notification_group`, `update_notification_group`, `delete_notification_group` | Make, change and delete notification groups | Administrator |
| `test_notification_group` | Send a test message to each of a group's receivers | Administrator |
| `list_monitors`, `get_monitor`, `get_monitor_timeseries`, `list_monitor_templates` | Read monitors, their values over time, and the templates | `monitors:read` |
| `list_monitor_firings`, `get_monitor_firing` | Read firings, of one monitor or of all | `monitors:read` |
| `preview_monitor` | Check a condition before saving it, against recent telemetry | `monitors:read` |
| `create_monitor`, `update_monitor` | Make and change monitors | `monitors:write` |
| `delete_monitor`, `silence_monitor`, `unsilence_monitor`, `resolve_monitor_firing` | Delete, silence and unsilence monitors, and end a firing by hand | Administrator |
| `list_synthetic_monitors`, `get_synthetic_monitor` | Read synthetic monitors and how their last runs went | `monitors:read` |
| `create_synthetic_monitor`, `update_synthetic_monitor`, `delete_synthetic_monitor` | Make, change and delete synthetic monitors, each with its alert | Administrator |
| `test_synthetic_monitor`, `run_synthetic_monitor` | Make one run of a definition, or of a stored synthetic monitor, now | Administrator |
| `describe_telemetry`, `query_telemetry`, `condition_guide` | Find services, fields and metrics, run queries, and read the guide to conditions | `telemetry:read` |
| `list_observation_scopes`, `observations_status`, `get_observation`, `observations_history` | Find a service's scope, read its revisions, publications and Observations, and who changed them | `observations:publish` |
| `validate_observations`, `draft_observations`, `diff_observations` | Check SIL, make a draft and review what it changes | `observations:publish` |
| `publish_observations`, `verify_observations` | Publish a draft, and check its configuration, SDK health and captured telemetry | `observations:publish` |
| `preview_observations`, `get_observation_preview`, `list_observation_previews`, `stop_observation_preview` | Count what a draft would capture before publishing it | `observations:publish` |

A tool takes the fields its route takes, by the names the API's JSON uses in `snake_case`
(`notification_group_ids`, `silenced_until`), plus the IDs in the route's path (`monitor_id`,
`group_id`, `firing_id`). `get_monitor_firing` needs the monitor's ID as well as the firing's.

The synthetic monitor tools have the names of
[Struct Cloud's](../mcp/tools/monitors.mdx#synthetic-monitors). They take what counts as
a pass as three arguments, `statuses`, `max_duration_ms` and `body_contains`, which the API takes
together as `assertions`: an update that gives one of them replaces all three. Their requests go only
where the API lets them, so an address that is not public is refused unless you allow its network
(see [Synthetic monitors](monitors-and-alerts.md#synthetic-monitors)).

The Observation tools have the names and arguments of Struct Cloud's. `draft_observations` takes
the draft as one argument, `request`, in the JSON the route takes (`serviceName`,
`expectedTargetRevision`). Two tools serve more than one route, chosen by their arguments:
`diff_observations` reads field-level changes when given `observation_ids`, and
`observations_status` reads a publication with `revision` or a page of Observations with
`observations: true`. An agent adds an Observation with `validate_observations`,
`draft_observations`, `diff_observations` and `publish_observations`, then checks it with
`verify_observations` once the SDK has its configuration and the code has run. An API key may only
add Observations and end overlays it published; the administrator key may make any change.

A tool's result is the route's JSON answer. When the route refuses, the result is an error that
holds the route's status and answer, such as `{"status": 404, "error": {"detail": "Monitor not
found"}}`, so the agent sees what to correct.

`describe_telemetry` answers from a snapshot that is kept for five minutes for each signal,
lookback and service, so telemetry sent in those minutes can be missing from it. An agent that has
just sent telemetry waits, or reads it with `query_telemetry`, which reads it at once.

## Secrets in tool calls

A Slack destination needs your Slack app's bot token (`bot_token`), a webhook may have a signing
secret (`hmac_secret`) and an `Authorization` header (`headers`), and a PagerDuty destination needs
its routing key (`routing_key`). An agent
can give them as arguments to `create_notification_group` and `update_notification_group`. A
synthetic monitor's `headers` can hold a key too, in `create_synthetic_monitor`,
`update_synthetic_monitor` and `test_synthetic_monitor`. **A
secret given as a tool argument is sent to the agent's model provider with the rest of the
conversation, and stays in the agent's transcript.** Rotate a token, secret or key that was pasted
into a conversation you do not control.

To keep secrets out of the conversation:

- Make the notification group through the API, from a file (see
  [Monitors and alerts](monitors-and-alerts.md#1-make-a-notification-group)), and let the agent
  attach it to monitors by its ID (`notification_group_ids`).
- Give a synthetic monitor its headers in the web app or through the API. An agent that changes one
  leaves `headers` out, or sends each back as `********`, and the stored values stay.
- When an agent changes a group, it can send the destinations back as it read them. Struct shows
  every secret as `********` (a routing key with a tag after it), and a destination sent back as
  read keeps its stored secret, so the agent can add or remove channels, or rename the group,
  without ever seeing a token.

No answer and no error from Struct holds a secret.

## Logs

Each tool's call is one API request, and its request log line says `"via": "mcp"`. The audit lines
of the monitors, synthetic monitors and groups it changes say `"channel": "mcp"`, where a change
through the API says `"api"`. The monitors and groups an agent makes are recorded as made by its key
(`token:<key ID>`), as through the API.

## Not there yet

- **No key tools.** Making a key shows it once, and through an agent it would land in the
  conversation. Make keys with `curl`.
- **No `stop_observation`.** Stop a baseline Observation with `draft_observations`, a
  `stopObservation` operation at the scope's `baselineRevision`, then `publish_observations`. Only
  the administrator key may stop one.
- **No tools for** re-sending a firing's alerts, moving a group's monitors to another group before
  deleting it, monitor presets, the firing summary, metric labels, the services list and session
  filter options.
- **No resources and no prompts.**
- **Keys only.** There is no sign-in with OAuth.
- **`mcp_only` is no delivery.** A monitor's `deliveryConfigs` refuse it with `400`
  `receiver_not_available`: a monitor without receivers still records its firings, which
  `list_monitor_firings` reads.
