---
title: "Self-hosting overview"
description: "Plan a Struct installation and find the API, storage and networking requirements."
---

Struct takes in your traces, logs and metrics, lets you query them, and alerts you when something
goes wrong. This release is one container image. These pages show how to run it on your own
machines.

Read them in this order:

1. [Quick start](quick-start.md): build the image, start it, send a first trace and read it back.
   Then [Your first alert](first-alert.md): a monitor that fires, and its alert at a webhook
   receiver on your own computer.
2. [Running Struct for real](running.md): the three ways to run the image, volumes, ports, health
   checks, stopping and starting, what survives a restart, and how long telemetry is kept.
3. [Your own Kafka or Redpanda](kafka.md): a queue between ingest and ClickHouse, so that no
   telemetry Struct answered for is lost, and several copies share the work.
4. [Keys](keys.md): the administrator key, API keys and ingest keys.
5. [Sending data](sending-data.md): OpenTelemetry over HTTP, gRPC through a collector, Struct's
   own SDKs, and Observation batches.
6. [Monitors and alerts](monitors-and-alerts.md): monitors, named sets, webhooks, Slack and
   PagerDuty, and what a firing and an all-clear look like.
7. [The MCP server](mcp.md): connect an AI agent, its tools, and secrets in tool calls.
8. [Backups and upgrades](backups-and-upgrades.md)
9. [Settings](settings.md): every setting, its default and what it does.
10. [What this release does not do](limits.md)

## What you need

- Docker. To build the image from this repository instead of pulling the published one, you also
  need the Buildx plugin. Docker Desktop includes it. On Linux, check with `docker buildx version`,
  and install the `docker-buildx-plugin` package if that command fails.
- `curl` and `jq`, for the examples.
- A `bash` shell, on Linux or macOS.

## Words used in these pages

| Word | Meaning |
|---|---|
| Ingest | The part of Struct that receives telemetry |
| API | The part of Struct you call to make keys and monitors and to read data, under `/api/` |
| Evaluator | The part of Struct that checks monitors and sends alerts |
| Collector | The OpenTelemetry Collector inside the image. Ingest hands it telemetry, or with Kafka it reads the telemetry from there, and it writes the telemetry to ClickHouse |
| PostgreSQL | Holds keys, monitors, notification groups and Observations |
| ClickHouse | Holds the telemetry |
| Kafka | Your own Kafka or Redpanda, if you give Struct one. It holds telemetry on its way from ingest to ClickHouse |

## Shell variables in the examples

The examples use these shell variables. The quick start shows how to fill them.

| Variable | Holds |
|---|---|
| `STRUCT_URL` | Struct's address, `http://localhost:8080` in the quick start |
| `ADMIN_KEY` | The administrator key |
| `INGEST_KEY` | An ingest key |

## The API description

Struct describes its API in an OpenAPI 3.1 document at `GET /api/openapi.json`, on the API's port.
It needs no key:

```bash
curl -s $STRUCT_URL/api/openapi.json -o openapi.json
```

It lists the API's routes with their parameters, request bodies and answers. Its paths leave out
`/api`, which its `servers` entry adds. Two fields of Struct's own on each route say more:

- `x-struct-credential`: the key the route takes. `admin` is the administrator key, `key:<scope>`
  an API key with that scope or the administrator key, `any_key` the administrator key or any API
  key, and `config_reader` the keys an SDK reads its Observation configuration with: an ingest key,
  or an API key with `observations:read`, but not the administrator key.
- `x-struct-built`: `false` for a route this release answers with `501` (see
  [Routes not built yet](limits.md#routes-not-built-yet)).

The telemetry paths (`/v1/...`), `/mcp`, `/readyz` and
`/healthz` are not in it.

## More detail

These pages are for people who run Struct. The people who build it keep more detail next to the
code: the [image](https://github.com/struct-dot-ai/struct/blob/main/image/README.md), the [server](https://github.com/struct-dot-ai/struct/blob/main/crates/struct-server/README.md), the
[evaluator](https://github.com/struct-dot-ai/struct/blob/main/crates/struct-evaluator/README.md), and the API's
[monitors, notification groups and telemetry routes](https://github.com/struct-dot-ai/struct/blob/main/crates/struct-api/docs/monitors-groups-telemetry.md).
