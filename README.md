# Struct

**Add logs, metrics, and traces to running code without redeploying.**

Struct is an open-source observability platform with **full support for OpenTelemetry logs, metrics, and traces** that makes dynamic observability possible at scale. [Your coding agent can set it up end to end](#quickstart), from instrumenting your services to verifying that alerts reach you.

**[Try Struct for free →](https://struct.ai)** · [Quickstart](#quickstart) · [How it works](#how-it-works) · [Observations](#observations) · [Performance](#performance) · [Self-hosting](#self-hosting) · [Docs](https://docs.struct.ai/)

During a production incident, the telemetry you need to find the root cause is often missing. Many code paths have little or no instrumentation to begin with. Teams also drop logs and sample traces to control costs. It can take several deploys and hours or even days to collect the missing evidence.

Struct's dynamic observability makes log and trace sampling unnecessary and lets you turn them on instantly:

- **[10× as many logs per GB](#ingest-size-and-storage)** as OpenTelemetry’s Python logging handler and **12×** as many as Datadog JSON logs, before compression.
- **[5× more events/s on the same hardware](#ingest-size-and-storage)** compared to stock OpenTelemetry with ClickHouse on a single container.
- **Make live instrumentation the default.** Install the Struct SDK once. Your agent can define the logs, metrics, and traces you rely on every day across all instances of a service. Keep them running across releases, or add extra detail for ten minutes while you debug.

![A coding agent investigates checkout errors, adds a ten-minute validation check, and finds empty postal codes. The check expires while the error-rate monitor keeps running.](docs/images/checkout-observation.svg)

<sub>**How does an agent debug a failure the logs don't explain?** In this example, Struct alerts on a spike in checkout errors. The agent traces the failures to `saveOrder` and asks Struct to capture one missing fact: *was the postal code empty?* The next four failures reveal that empty postal codes reach the database unchecked.</sub>

An **Observation** tells a running service where in the code to look, what to record, and when to stop. Changing those instructions without changing the application code is called **dynamic instrumentation**.

**What makes this practical at scale?** Recording an event in our [Python test](#performance) added **1.50 µs** per call with Struct, **9.89 µs** with OpenTelemetry's logs API, and **21.60 µs** with Datadog JSON logging.

## Quickstart

[Try Struct Cloud for free](https://struct.ai) with up to **10 GB of telemetry per month**. No credit card required.

Open your app in Claude Code, Codex, Cursor, or another coding agent and paste this prompt:

```text
Set up Struct Cloud for this app in development. Follow https://docs.struct.ai/quickstart.md
and reuse any existing OpenTelemetry instrumentation. Instrument the app, send a test
request, and show me its trace in Struct. Ask me for any sign-in or approval you need.
Keep credentials out of chat and source control.
```

Prefer the terminal? Run `npx @struct-ai/cli@latest init` from your app directory and follow the [setup guide](https://struct.ai/setup).

## The platform

| Capability | What Struct does |
|---|---|
| [Instrument](#observations) | Choose what a running service records, verify that data arrives, and change it independently of the application release. |
| [Ingest](https://docs.struct.ai/observability/instrumentation/opentelemetry) | Receive Struct Observations alongside OpenTelemetry logs, metrics, and traces. Send OTLP/HTTP directly or OTLP/gRPC through a Collector. |
| [Store](https://docs.struct.ai/observability/overview) | Store telemetry in ClickHouse so you can query past requests alongside new Observations. |
| [Query](https://docs.struct.ai/observability/query-language) | Filter spans, group errors by provider, calculate latency percentiles, or combine counts into an error rate with Struct QL. |
| [Monitor](https://docs.struct.ai/observability/monitors/create) | Preview a condition against telemetry, then run it on a schedule. For example, check every minute for more than five failed checkout spans. |
| [Alert](https://docs.struct.ai/observability/monitors/results-and-delivery) | Route failures to Slack, PagerDuty, or signed webhooks. Send the all-clear when the condition clears. |
| [Investigate](https://docs.struct.ai/mcp/overview) | Give an agent a scoped key to query telemetry, inspect monitor firings, and manage monitors through the API or Model Context Protocol (MCP). |

## How it works

1. **Author capture definitions in StructIL.** Agents (or developers) declare what to capture using **[Struct Instrumentation Language (StructIL)](https://docs.struct.ai/observability/observations/sil-reference)** — a declarative JSON format specifying the target function (`module` and `symbol`), execution point (`enter`, `return`, `unwind`, or interior points in Python), safe value reads (`args`, `locals`, `result`, `exception`), optional `when` predicates, and emitted signals (`event`, `span`, or `metrics`).
2. **Install dynamic capture points on running code.** Struct validates and compiles the definition into a versioned configuration package with compact output encodings. Running services poll for updates, and the Struct SDK installs dynamic capture points directly on the target functions — no code changes or redeploys needed.
3. **Emit structured, encoded events.** When a targeted function runs, the capture point emits compact, schema-encoded events instead of formatted log strings. Because every record is typed and bound to its code target and schema, it carries the same semantic value for agents as a traditional log statement with a human-written message — at a fraction of the CPU, wire, and storage cost.

```json
{
  "version": "0.1.0",
  "runtime": "python",
  "observations": [
    {
      "id": "refunds.settled",
      "description": "Records each settled refund with its payment provider.",
      "versions": [
        {
          "definition": {
            "target": { "module": "services.refunds", "symbol": "RefundService.settle" },
            "at": { "event": "return" },
            "capture": {
              "provider": { "read": "args['provider']", "type": "string" }
            },
            "emit": {
              "event": {
                "name": "refunds.settled",
                "attributes": { "refunds.provider": { "field": "provider" } }
              }
            }
          }
        }
      ]
    }
  ]
}
```

See the [SIL reference](https://docs.struct.ai/observability/observations/sil-reference) for full syntax, supported runtimes, and worked examples.

## Observations

**What can an agent measure with an Observation?** The same tools work for everyday monitoring and live debugging. Here's how an agent might instrument checkout:

| Signal | Always on | For the next ten minutes |
|---|---|---|
| Logs | Record why an order was rejected. | Record whether the postal code was empty, without logging the address. |
| Metrics | Count checkout attempts and failures to track the error rate. | Count retries by payment provider. |
| Traces | Trace each step from checkout to order confirmation. | Trace individual database calls inside `saveOrder` to find the slow one. |

Temporary Observations expire automatically. The always-on Observations keep running until you change or remove them.

Your agent can [draft, review, publish, and verify Observations](https://docs.struct.ai/observability/observations/overview).

## Performance

### Logging CPU overhead

Built in Rust. Logs are collected compressed, using **22x less CPU** than standard OTel:

| Tool | Added CPU/event (µs) | Added app-thread p50 / p99 (µs) |
| --- | ---: | ---: |
| Struct | **1.65** | **1.27 / 1.47** |
| Grafana | 19.08 | 15.98 / 26.10 |
| Datadog | 23.34 | 15.87 / 25.86 |
| OpenTelemetry | 36.55 | 14.94 / 36.36 |
| New Relic | 44.76 | 33.56 / 44.08 |

*Measured in Python on Ubuntu against standard logging handlers. The capture-overhead and SDK CPU benchmarks below compare Struct Observations against OpenTelemetry's leaner direct logs, traces, and metrics APIs.*

### Capture overhead

Median time added per Python call using OpenTelemetry's direct APIs, excluding external agents and collectors.

![Median microseconds added per call for Struct, OpenTelemetry Python, and Datadog, respectively: event 1.50, 9.89, 21.60; span 5.26, 17.85, 22.48; call count and duration 3.14, 10.15, 9.47.](docs/images/capture-overhead.svg)

### CPU and memory

Added Python SDK CPU time at **1,000 calls per second** (direct OpenTelemetry APIs):

| Signal | Struct | OpenTelemetry Python | Datadog |
|---|---:|---:|---:|
| Event with one integer | **5.01 ms/s** | 26.94 ms/s | 32.53 ms/s |
| Span with one integer attribute | **10.79 ms/s** | 41.67 ms/s | 35.98 ms/s |
| Call count and total duration | **5.96 ms/s** | 13.74 ms/s | 14.21 ms/s |

At 100 requests per second, enabling one Observation in an already instrumented Python service added **0.76% of one CPU core and 1.5 MiB of peak app memory**.

### Whole-container overhead

Overhead versus the same Python app without instrumentation at 25 requests per second:

| Setup | Added CPU, % of one core | Added peak container memory |
|---|---:|---:|
| Struct | **0.52%** | 36.2 MiB |
| OpenTelemetry | 2.14% | **18.3 MiB** |
| Datadog + Agent | 1.79% | 115.5 MiB |

### Ingest size and storage

**How many logs fit in 1 GB before compression?** Python SDK output for an event with one integer:

| Recording method | Bytes per event | Events per uncompressed GB |
|---|---:|---:|
| Struct Observation | **21.37** | **46.8 million** |
| OpenTelemetry Python logging handler | 222.2 | 4.5 million |
| Datadog JSON log with `ddtrace` injection | 271.4 | 3.7 million |
| OpenTelemetry direct logs API | 77.19 | 13.0 million |

**Compressed storage:** For the same 559,350 events in ClickHouse, Struct Observations used **33.9 bytes per event** versus **66.9** for OpenTelemetry logs.

**Ingest throughput:** Single-container Struct sustains **5× more events/s on the same hardware** compared to stock OpenTelemetry with ClickHouse.

## Supported languages

| Application | What you can use |
|---|---|
| [Python](sdks/python/README.md) | Automatic instrumentation and live Observations on supported CPython versions. |
| [JavaScript and TypeScript](sdks/node/README.md) | Node.js instrumentation and live Observations with the appropriate runtime setup. |
| Go, Rust, Ruby, Java, .NET, and other [OpenTelemetry languages](https://opentelemetry.io/docs/languages/) | Send existing logs, metrics, and traces over OTLP/HTTP. OpenTelemetry by itself does not enable live Observations. |

Native Struct SDKs for Go, Rust, and Ruby are in development.

## Self-hosting

Prefer to run Struct on your own infrastructure? The [Struct image](image/README.md) bundles the Rust server, OpenTelemetry Collector, ClickHouse, and PostgreSQL in one container.

From the root of this repository, run the stack locally with Docker Buildx and `curl`:

```bash
docker buildx build --load -f image/Dockerfile -t struct .
docker run -d --name struct -p 127.0.0.1:8080:8080 \
  --stop-timeout 30 -v struct-data:/var/lib/struct struct

export STRUCT_URL=http://localhost:8080
curl -fsS --retry 20 --retry-connrefused --retry-delay 2 "$STRUCT_URL/readyz"
```

Once the server reports `"status":"ready"`, [send your first trace](docs/self-hosting/quick-start.md#3-read-the-administrator-key) with Bash and `jq`, then [fire a test alert](docs/self-hosting/first-alert.md) at a local webhook. On self-hosted Struct, publish Observations through [MCP](docs/self-hosting/mcp.md#tools) or the [Observations API](crates/struct-api/OBSERVATIONS.md).

For a local trial, run everything together. For production, use external ClickHouse. To run multiple Struct instances, use external PostgreSQL too. You can add [Kafka or Redpanda](docs/self-hosting/kafka.md) between ingest and storage.

[Deployment guide](docs/self-hosting/running.md) · [Backups and upgrades](docs/self-hosting/backups-and-upgrades.md) · [Current limits](docs/self-hosting/limits.md)

## Contributing

Start with a small example we can reproduce locally using synthetic data. See [Contributing](CONTRIBUTING.md), [open an issue](https://github.com/struct-dot-ai/struct/issues), or [report a security problem privately](SECURITY.md).

## License

Struct is licensed under the [MIT License](LICENSE).
