---
title: "Send telemetry"
description: "Connect applications and OpenTelemetry collectors to your installation."
---

Struct takes telemetry on the same port as the API, 8080, unless you give telemetry a port of its
own with `STRUCT_INGEST_PORT`.

| Path | Takes | `Content-Type` |
|---|---|---|
| `POST /v1/traces` | OpenTelemetry traces (OTLP) | `application/x-protobuf` or `application/json` |
| `POST /v1/logs` | OpenTelemetry logs | The same |
| `POST /v1/metrics` | OpenTelemetry metrics | The same |
| `POST /v1/observations/batches` | Observation batches, which Struct's SDKs make | `application/octet-stream` |

Use a signed API key with `telemetry:write` or a legacy signed ingest key (see [Keys](keys.md)).
In the examples, `INGEST_KEY` can hold either. Send it in `x-struct-ingest-key` or as
`Authorization: Bearer <key>`. If both are present, `x-struct-ingest-key` takes precedence.
A body may be compressed with gzip (`Content-Encoding: gzip`). If Struct runs behind a reverse
proxy, redact `x-struct-ingest-key` from its logs (see
[Reverse proxy logs](keys.md#reverse-proxy-logs)).

Struct takes OTLP over HTTP only. For OTLP over gRPC, see [below](#otlp-over-grpc).

## From an application with OpenTelemetry

OpenTelemetry SDKs read these environment variables. Set them where your application runs:

```bash
export OTEL_SERVICE_NAME=inventory
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:8080
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_HEADERS="x-struct-ingest-key=$INGEST_KEY"
```

- `OTEL_EXPORTER_OTLP_ENDPOINT` is Struct's address, without a path. The SDK adds `/v1/traces`,
  `/v1/logs` and `/v1/metrics` itself.
- `OTEL_EXPORTER_OTLP_PROTOCOL` must be `http/protobuf`, or `http/json` if your SDK can send JSON.
  Not `grpc`.
- `OTEL_SERVICE_NAME` is the name the service has in Struct.

An ingest key holds only letters, digits, `-`, `_` and `.`, so it needs no escaping in
`OTEL_EXPORTER_OTLP_HEADERS`.

To check that data arrives, list the services Struct has seen in the last day:

```bash
curl -s $STRUCT_URL/api/telemetry/services -H "Authorization: Bearer $ADMIN_KEY" | jq .
```

## OTLP over gRPC

Struct does not serve gRPC. If your applications send OTLP over gRPC (usually to port 4317), put an
OpenTelemetry Collector in front of Struct. The collector receives gRPC and HTTP and sends HTTP to
Struct with the ingest key. Save this as `collector.yaml`:

```yaml
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 0.0.0.0:4317
      http:
        endpoint: 0.0.0.0:4318

processors:
  batch: {}

exporters:
  otlp_http:
    endpoint: ${env:STRUCT_URL}
    headers:
      x-struct-ingest-key: ${env:STRUCT_INGEST_KEY}

service:
  pipelines:
    traces:
      receivers: [otlp]
      processors: [batch]
      exporters: [otlp_http]
    metrics:
      receivers: [otlp]
      processors: [batch]
      exporters: [otlp_http]
    logs:
      receivers: [otlp]
      processors: [batch]
      exporters: [otlp_http]
```

When Struct runs in a container named `struct` on the same computer, put the collector and Struct
on one Docker network and start the collector:

```bash
docker network create struct-net
docker network connect struct-net struct
docker run -d --name otel-collector --network struct-net \
  -p 127.0.0.1:4317:4317 -p 127.0.0.1:4318:4318 \
  -v "$PWD/collector.yaml":/etc/otelcol-contrib/config.yaml:ro \
  -e STRUCT_URL=http://struct:8080 \
  -e STRUCT_INGEST_KEY="$INGEST_KEY" \
  otel/opentelemetry-collector-contrib:0.165.0
```

The first two commands fail if the network exists already, or if Struct is on it already; that is
fine. Then point your applications at the collector:
`OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317` with `OTEL_EXPORTER_OTLP_PROTOCOL=grpc`, and no
ingest key, because the collector adds it.

If you run a collector already, add the `otlp_http` exporter above to it, with Struct's address and
the ingest key. If your collector does not know `otlp_http`, it is an older version: name the
exporter `otlphttp` instead.

## Prometheus metrics

Struct scrapes Prometheus and OpenMetrics endpoints itself. Add an endpoint with the administrator
key, and Struct reads it once a minute and stores what it answers as metrics, under a service named
after the endpoint. Try it first: `/test` scrapes once and says what came back, storing nothing.

```bash
curl -s -X POST $STRUCT_URL/api/metric-scrape-endpoints/test \
  -H "Authorization: Bearer $ADMIN_KEY" -H 'Content-Type: application/json' \
  -d '{"name": "billing-db", "url": "https://db.example.com/metrics",
       "auth": {"type": "bearer", "token": "'"$SCRAPE_TOKEN"'"}}' | jq .
```

Send the same body to `POST /api/metric-scrape-endpoints` to add the endpoint.
`GET /api/metric-scrape-endpoints` lists the endpoints with how each one's last scrape went,
`PATCH /api/metric-scrape-endpoints/{endpoint_id}` with `{"enabled": false}` stops scraping one,
and `DELETE` removes it with its sign-in.

- **Presets.** `GET /api/metric-scrape-endpoints/presets` lists them: `supabase`,
  `temporal_cloud`, `redpanda_cloud` and `clickhouse_cloud` build the service's documented URL
  from a parameter such as `{"parameters": {"project_ref": "…"}}`, and fix the kind of sign-in.
  `generic`, the default, takes a `name` and a `url`. A URL holds no user name, password or
  fragment, and only a preset's own URL holds a query string.
- **Sign-ins.** `auth` is `{"type": "basic", "username": …, "password": …}` or
  `{"type": "bearer", "token": …}`. Struct seals it with the key in
  `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` (see [Settings](settings.md)) and never returns it.
  Without that key, an endpoint that needs a sign-in is refused; one that needs none can be added.
- **Where scrapes go.** Struct scrapes where the evaluator runs. Like webhooks, scrapes reach only
  public addresses, unless `STRUCT_SCRAPE_ALLOWED_NETWORKS` lists the network, and trust only
  public certificate authorities, unless `STRUCT_SCRAPE_CA_FILE` adds yours. Link-local addresses
  and cloud metadata services are never scraped.
- **What is stored.** Gauges, counters, histograms and summaries, each sample with its labels;
  monitors can't read summaries yet. Every scrape also stores `up` (1 when the endpoint answered
  and its answer could be read, 0 otherwise), `scrape_duration_seconds` and
  `scrape_samples_scraped`. A family of the endpoint's own with one of those names is stored with
  `exported_` in front, such as `exported_up`. Each series carries `service.name` (the endpoint's
  name), `struct.scrape.endpoint_id`, `server.address` and `server.port`, so a monitor on `up`
  can fire when an endpoint stops answering.

An installation has at most 20 endpoints. Each scrape gets 10 seconds and 8 MiB, read compressed
with gzip or not at all, and reads at most 50,000 samples; five endpoints are scraped at once, and
each minute's scrapes end within 50 seconds. A minute that was not scraped stays a gap: there is
nothing to catch up. Several copies of Struct sharing a PostgreSQL scrape each endpoint once a minute
between them.

### With a collector of your own

For more endpoints, other intervals, or service discovery, run a collector as in
[OTLP over gRPC](#otlp-over-grpc) and give it a `prometheus` receiver. Add the receiver under
`receivers:` in `collector.yaml`, with an address the collector can reach. A service in a Docker
container named `my-service` must be on the collector's network first
(`docker network connect struct-net my-service`):

```yaml
  prometheus:
    config:
      scrape_configs:
        - job_name: my-service
          scrape_interval: 30s
          static_configs:
            - targets: ["my-service:9090"]
```

and add it to the metrics pipeline:

```yaml
    metrics:
      receivers: [otlp, prometheus]
```

The collector reads `/metrics` on each target every 30 seconds and sends the metrics to Struct.
They arrive under the service named by `job_name`, here `my-service`.

## Answers and limits

With your own Kafka (see [Your own Kafka or Redpanda](kafka.md)), Struct answers only once the
brokers have the data, and a few answers differ, as the table says.

| Answer | Meaning |
|---|---|
| `200` | Accepted. OTLP JSON gets `{"partialSuccess":{}}`, or `{}` with Kafka |
| `202` | An Observation batch was accepted |
| `400` | The body cannot be used, and sending it again does not help. OTLP that does not parse: without Kafka, the answer is the collector's own, an OTLP `Status` that says why; with Kafka, `Request body is not a valid OTLP JSON object` (or `protobuf message`). Also gzip that is not valid, or an Observation batch that Struct refuses, whose `x-struct-observation-error` header says why |
| `401` | No ingest key, or a key that is wrong, revoked or expired. An Observation batch sent while its queue is nearly full gets the `503` below first, before its key is checked |
| `405` | Not a `POST` |
| `413` | The body is larger than 2 MiB as sent, or larger than 16 MiB once uncompressed. An Observation batch may be at most 1 MiB uncompressed. With Kafka, also an OTLP request too large for its topic's `max.message.bytes`. Send smaller batches |
| `415` | The `Content-Type` is not one of those above |
| `502` | Without Kafka: the collector inside the image could not be reached, or answered anything but `200` or `400` |
| `503` | Struct cannot take the request now: more requests at once than `STRUCT_INGEST_MAX_IN_FLIGHT`, more compressed requests at once than `STRUCT_INGEST_GZIP_BODIES`, more all-native (`SOC2`) Observation batches over 16 KiB being checked at once than Struct allows (2 a CPU core, at least 4), the key could not be checked, or the queue of Observation batches is full or switched off. Without Kafka, an Observation batch gets `503` with `Retry-After: 2` as soon as that queue is 90% full, before its body is read or its key is checked, so a batch with a missing or wrong key gets it too and its `401` comes once there is room. With Kafka, also when the brokers have not taken the data within about 10 seconds, or when Struct cannot see the topic of Observation batches. Send it again after the seconds in `Retry-After`, when the answer has it |

OpenTelemetry exporters retry a `502` or `503` by themselves.

## Struct's SDKs

Struct has its own SDKs for Python (`struct-sdk` on PyPI) and TypeScript (`@struct-ai/sdk` on npm).
They send traces, logs and metrics as OTLP over HTTP with the ingest key, so they can send to your
Struct. Their default address is Struct's hosted service, so always give them yours:

```python
import os

from struct_sdk import struct

struct.init(
    ingest_key=os.environ["STRUCT_INGEST_KEY"],
    service_name="checkout",
    environment="production",
    endpoint="http://localhost:8080",
    api_url="http://localhost:8080",
)
```

```ts
import { struct } from "@struct-ai/sdk";

struct.init({
  ingestKey: process.env.STRUCT_INGEST_KEY!,
  serviceName: "checkout",
  environment: "production",
  endpoint: "http://localhost:8080",
  apiUrl: "http://localhost:8080",
});
```

The SDK sends telemetry to `endpoint` and reads its Observation configuration from `api_url` or
`apiUrl`. [Observations](#observations) says which releases can load it and what else they need.

## Observations

An Observation tells Struct's SDK to watch a function in your running application and send what
it finds, with no new deployment. You publish Observations with a key that has the scope
`observations:publish`: through the [MCP server](mcp.md)'s Observation tools, the CLI's
`struct observations` commands, or the API. The SDK then reads its configuration from Struct and
sends Observation batches to `/v1/observations/batches`.

How the pieces fit together:

- The API publishes Observations and serves their `struct-config/1` configuration with
  `scope.scopeId` set to `STRUCT_INSTALLATION_ID` (defaulting to `local`). Its routes are under
  `/api/observations`; the API's [notes on Observations](https://github.com/struct-dot-ai/struct/blob/main/crates/struct-api/OBSERVATIONS.md)
  list them.
- Ingest takes Observation batches and writes them to ClickHouse, through your Kafka when you give
  Struct one.

To load this server's Observations, an application needs:

- **A release that can read them.** `struct-sdk` 0.5.32 or later for Python, or `@struct-ai/sdk`
  0.5.3 or later for Node.js. The releases just before these, `struct-sdk` 0.5.31 and
  `@struct-ai/sdk` 0.5.1, do not read `scope.scopeId`: they report `invalid_descriptor` and
  install no Observation. Their traces, logs and metrics are not affected.
- **The API address.** Set `api_url` (Python) or `apiUrl` (Node.js) in `struct.init()`, or
  `STRUCT_API_URL` where the application runs, to the address of Struct's API. That is the same
  address as `endpoint`, unless telemetry has a port of its own (`STRUCT_INGEST_PORT`). With your
  own `endpoint` and no API address, the SDK loads no Observations. `struct observations verify`
  then shows `not_configured` for Python, but only `no_data_yet` for Node.js.
- **A key that can read the configuration.** An [ingest key](keys.md#ingest-keys) can. A signed API
  key needs `observations:read` as well as `telemetry:write`. If the key has grants, one of them
  must match both the application's service and its environment: see
  [Choose what the SDK can read](keys.md#choose-what-the-sdk-can-read).
- **What its SDK needs on any Struct server.** For Python, a
  [supported interpreter](../observability/instrumentation/python.mdx#observations-options). For
  Node.js, a start command or build step that
  [prepares your functions](../observability/instrumentation/typescript.mdx#adding-observations-guards),
  such as `node --import @struct-ai/sdk/observations server.js`. Without one,
  `struct observations verify` shows `no_transform_active`.

`STRUCT_INGEST_NATIVE_BATCHES=off` makes ingest refuse Observation batches in the native format
(`SOC2`) with a `503`. Batches in the older compact format (`SOC1`) are still taken.
