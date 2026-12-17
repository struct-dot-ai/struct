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
A body may be compressed with gzip (`Content-Encoding: gzip`).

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

Struct does not scrape Prometheus endpoints yet (see
[Routes not built yet](limits.md#routes-not-built-yet)), and the collector inside the image takes
only what ingest hands it. To scrape an endpoint, run a collector as in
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
| `401` | No ingest key, or a key that is wrong, revoked or expired |
| `405` | Not a `POST` |
| `413` | The body is larger than 2 MiB as sent, or larger than 16 MiB once uncompressed. An Observation batch may be at most 1 MiB uncompressed. With Kafka, also an OTLP request too large for its topic's `max.message.bytes`. Send smaller batches |
| `415` | The `Content-Type` is not one of those above |
| `502` | Without Kafka: the collector inside the image could not be reached, or answered anything but `200` or `400` |
| `503` | Struct cannot take the request now: more requests at once than `STRUCT_INGEST_MAX_IN_FLIGHT` (64), too many compressed requests at once, the key could not be checked, or the queue of Observation batches is full or switched off. With Kafka, also when the brokers have not taken the data within about 10 seconds, or when Struct cannot see the topic of Observation batches. Send it again after the seconds in `Retry-After`, when the answer has it |

OpenTelemetry exporters retry a `502` or `503` by themselves.

## Struct's SDKs

Struct has its own SDKs for Python (`struct-sdk` 0.5.31 on PyPI) and TypeScript (`@struct-ai/sdk`
0.5.1 on npm). They send traces, logs and metrics as OTLP over HTTP with the ingest key, so they can
send to your Struct. Their default address is Struct's hosted service, so always give them yours:

```python
import os

from struct_sdk import struct

struct.init(
    ingest_key=os.environ["STRUCT_INGEST_KEY"],
    service_name="checkout",
    environment="production",
    endpoint="http://localhost:8080",
)
```

```ts
import { struct } from "@struct-ai/sdk";

struct.init({
  ingestKey: process.env.STRUCT_INGEST_KEY!,
  serviceName: "checkout",
  environment: "production",
  endpoint: "http://localhost:8080",
});
```

No SDK release reads this server's Observation configuration yet; see
[Observations](#observations). Leave the SDKs' API address unset (`api_url`, `apiUrl` and
`STRUCT_API_URL`), so that they do not ask for it. Their traces, logs and metrics work.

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
- **No SDK release reads this configuration yet.** The configuration names this installation in
  `scope.scopeId`, and the SDKs released so far expect another field there instead: they stop with
  `invalid_descriptor`, never install an Observation from this server and send it no batches. Their
  traces, logs and metrics are not affected. An SDK that reads `scopeId` installs this server's
  Observations; none has been released yet.

`STRUCT_INGEST_NATIVE_BATCHES=off` makes ingest refuse Observation batches in the native format
(`SOC2`) with a `503`. Batches in the older compact format (`SOC1`) are still taken.
