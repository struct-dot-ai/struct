# @struct-ai/sdk

Dynamic observability SDK for Node.js and TypeScript on
[Struct](https://struct.ai). Sends OpenTelemetry traces, logs, and metrics to
Struct, supports live **Observations** for runtime capture without redeploying,
and auto-instruments supported AI/LLM libraries (Anthropic, OpenAI Responses
API, LangChain.js, and Vercel AI SDK).

This is the TypeScript port of [`struct-sdk`](https://pypi.org/project/struct-sdk/)
(Python). Span names, attribute keys, and log event shapes are identical across
the two SDKs so the server processes both uniformly.

## Install

```bash
npm install @struct-ai/sdk
# optional — the SDK auto-instruments these if present
npm install @anthropic-ai/sdk openai @langchain/core @langchain/langgraph
```

Requires Node 18.19 or later on Node 18, or Node 20.6 or later (`engines`: `^18.19.0 || >=20.6.0`).

## Company proxies

Before upgrading, check the proxy variables already set in your service. In this
source build, Struct's own traces, logs, metrics and Observation requests use
them even when Node's global proxy support is off. This includes the `start`
and `register` preloads. The SDK doesn't configure proxy support for the
application or its other exporters.

For example, if an HTTP proxy listens on the local machine at port 8080,
`HTTPS_PROXY=http://127.0.0.1:8080` routes HTTPS destinations through it.

- Set `HTTP_PROXY` for HTTP destinations and `HTTPS_PROXY` for HTTPS. Set
  `ALL_PROXY` as a fallback. A nonempty lowercase variable wins over uppercase.
- Set `NO_PROXY` for direct routes. It accepts exact hosts, suffixes such as
  `.example.com` or `*.example.com`, optional ports, IP literals, IP ranges
  separated by a dash, CIDR networks and `*`. IP rules don't look up names.
  The Observation API and ingest endpoint are checked separately.
- Use an HTTP or HTTPS proxy URL. For Basic authentication, supply the URL
  with percent-encoded credentials through your secret store. Prefer an HTTPS
  proxy to protect the proxy credentials in transit. Use HTTPS **destinations**
  too: even an HTTPS proxy sees the Struct key when forwarding plain HTTP.
- Use Node's normal trust settings, such as `NODE_EXTRA_CA_CERTS`, not your
  app's OpenTelemetry certificate options. A failed or invalid proxy doesn't
  trigger a direct connection. Restart after changing proxy settings or trust.

## Quickstart

Get an ingest key from
[app.struct.ai/settings?tab=ingest-keys](https://app.struct.ai/settings?tab=ingest-keys)
with permission to read Observation configuration for your service and environment.
Store it in `STRUCT_INGEST_KEY`.

### Plain Node.js with whole-app telemetry and live Observations

For a new, unbundled service without OpenTelemetry or another APM, use one
preload. Check that your installed package includes the entry with
`node -p "require.resolve('@struct-ai/sdk/start')"`. If it is missing, use
the individual preloads below. Use Node 22.22.3+ on 22, 24.13.1+ on 24, or 26. Set the service and
environment to match your Observation scope. Preserve any other resource
attributes when setting `OTEL_RESOURCE_ATTRIBUTES`.

```bash
export OTEL_SERVICE_NAME=checkout-api
export OTEL_RESOURCE_ATTRIBUTES="deployment.environment.name=development"
node --import @struct-ai/sdk/start app.mjs
# For a strict-mode CommonJS app with only CommonJS dependencies, use this instead
# node --require @struct-ai/sdk/start app.cjs
```

`start` runs `register` for conventional telemetry, installs the Observation
transform before Node loads your modules, and calls `struct.init()` with your
environment settings. No build step or application code is required. Do not
also call `init()` or preload the individual modules. For custom ingest, set
both `STRUCT_INGEST_URL` and `STRUCT_API_URL`. If the service or environment
is missing, only conventional telemetry starts and the SDK warns. The preload
also warns when a custom ingest URL lacks an API URL or an unsigned ingest key
prevents polling. These checks cannot establish the permissions of a signed key.

CommonJS and ESM imports of this version share the preloaded `struct` instance.
At natural exit, the preload gives conventional telemetry, SDK spans and logs,
and buffered Observations up to two seconds in total to drain. Close application
handles and let Node exit naturally to drain both pipelines. Calling
`await struct.shutdown()` drains only SDK-owned telemetry. Calling
`process.exit()` skips the conventional drain.

Docker, Kubernetes and most other platforms stop an app with SIGTERM. Without a
handler for it, your app loses its last data on every stop.
[Stop your app without losing data](https://docs.struct.ai/observability/instrumentation/typescript#stop-your-app-without-losing-data)
has one for each setup.

For custom initialization options such as redaction, keep the individual
preloads and initialize the SDK in your own startup module. A second
`struct.init()` after `start` is ignored. The example masks emitted Observation
attributes named `password` or ending in `.password`. Configure log redaction
in your logger separately. For custom OpenTelemetry processors use your own
providers as described below.

```bash
node --import @struct-ai/sdk/register --import @struct-ai/sdk/observations \
  --import ./instrumentation.mjs app.mjs
```

```js
// instrumentation.mjs
import { struct } from "@struct-ai/sdk";

struct.init({
  ingestKey: process.env.STRUCT_INGEST_KEY,
  serviceName: "checkout-api",
  environment: "development",
  endpoint: process.env.STRUCT_INGEST_URL,
  observationRedactAttributes: ["password", "*.password"],
});
await struct.ready;
```

**Upgrading an app that calls `init()` itself?** Check the service and environment
your key can read. Omitting an option now lets OpenTelemetry settings supply it.
The app can start reporting under a different name or receive different Observation
rules. To keep a specific pair, pass both options as above. A denied request does not
make the SDK try a different service or environment.

For private spans, logs and Observations, each explicit `init()` option wins:

| Option | If omitted | Default |
| --- | --- | --- |
| `serviceName` | `OTEL_SERVICE_NAME`, then `service.name` in `OTEL_RESOURCE_ATTRIBUTES` | `default-agent` |
| `serviceVersion` | `service.version` in that list | `0.0.0` |
| `environment` | `deployment.environment.name`, then `deployment.environment` in that list | `development` |

Private telemetry includes both environment keys. An explicit environment sets
both. If the list gives two different values and you omit the option, both survive
and the current `.name` key selects the rules. No other list entries are copied
to the private resource. Inferred values do not override your providers. The
combined `start` preload still requires a configured service and environment;
it passes its selected environment explicitly to `init()`.

Already using OpenTelemetry? Keep your providers and use the
[Struct exporters](#add-struct-to-your-existing-opentelemetry) in place of
`register`. Bundled services need a [build-time transform](https://docs.struct.ai/observability/instrumentation/typescript#live-observations-on-node)
such as Next.js `withStruct` in place of the load-time hook. Keep early
`struct.init()` in either case.

Verify HTTP traces and live Observations separately. After publishing an
[Observation](https://docs.struct.ai/observability/observations/overview)
on a supported function, call it again and run
`struct observations verify <scope-id> --since 15m --json` with the scope ID
from publication to check delivery and health. Then use `struct telemetry query`
to inspect fresh events, spans or metric samples and check the expected values.

### Example AI application

```ts
// app.mjs — spans + log events are emitted automatically
import Anthropic from "@anthropic-ai/sdk";
import { struct } from "@struct-ai/sdk";

const client = new Anthropic();

await struct.agent({ name: "checkout" }, async () => {
  const msg = await client.messages.create({
    model: "claude-3-5-sonnet-20241022",
    max_tokens: 1024,
    messages: [{ role: "user", content: "plan my checkout flow" }],
  });

  // tool_call_id is auto-filled from the preceding Anthropic response
  await struct.tool({ name: "search" }, async () => {
    return await search(msg);
  });
});

// Your application owns shutdown — flush or shut down explicitly before exit.
await struct.shutdown();
```

`struct.shutdown()` gives pending telemetry a final chance to reach Struct.
When the timeout expires (5 seconds by default), the SDK cancels its own
unfinished span and log exports and retries, whether direct or through a proxy.
Unsent records can be lost. Use `struct.flush()` if the app will keep running:
its timeout only stops waiting. Your app still owns any providers you supply.

Unused AI libraries are not eagerly imported at `init()` time on Node versions with
`module.registerHooks()` (Node 22.15+, 24+, 26+); opt out of all or individual AI
instrumentations via `init({ instrumentations: false | { enabled, openai, anthropic, langchain, vercelAi, ai } })`
or `STRUCT_DISABLED_INSTRUMENTATIONS` (comma-separated, supporting `*`). Configure the
Observations polling interval (default `2000` ms, minimum `500` ms) with
`init({ observationPollIntervalMs })` or `STRUCT_OBSERVATIONS_POLL_INTERVAL_MS`.

## Add Struct to your existing OpenTelemetry

If your app already sets up OpenTelemetry (`NodeSDK`, `registerOTel()` from
`@vercel/otel`, or another vendor's setup), add Struct as one more destination.
Your existing exporters keep working.

```ts
import { NodeSDK } from "@opentelemetry/sdk-node";
import {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "@struct-ai/sdk";

const sdk = new NodeSDK({
  spanProcessors: [/* your processors, */ structSpanProcessor()],
  logRecordProcessors: [structLogRecordProcessor()],
  metricReaders: [structMetricReader()],
});
sdk.start();
```

On Next.js, pass the same three to `registerOTel({ spanProcessors, logRecordProcessors,
metricReaders })` in `instrumentation.ts`.

- **Options:** `{ ingestKey, endpoint, serviceName, serviceVersion, environment }`.
  `ingestKey` defaults to `STRUCT_INGEST_KEY`; `endpoint` defaults to `STRUCT_INGEST_URL`,
  then `https://ingest.struct.ai`. `serviceName`, `serviceVersion`, and `environment` set
  `service.name`, `service.version`, and `deployment.environment` / `deployment.environment.name`
  on Struct's exported copy of the resource without mutating your provider's `Resource` (and
  default to the values passed to `struct.init()` when you supply providers).
- **Your `OTEL_EXPORTER_OTLP_*` settings never reach Struct.** Struct's exporters use
  their own URL, headers, timeout and compression, so another vendor's endpoint and
  credentials stay with that vendor.
- **W3C `traceState` is dropped on export.** Struct strips `traceState` from exported
  spans, parent span contexts, links, and log record span contexts without mutating your
  live context, so vendor trace-state entries (such as Sentry's `sentry.url`) never reach
  Struct while your app's own propagation and sampling keep working.
- **Metrics** are exported every 60 s, as delta for counters and histograms. Pass `allow`
  to `structMetricReader()` to export only selected meters or instruments (other readers on
  the same `MeterProvider` are unaffected):

  ```ts
  structMetricReader({
    allow: [
      { meters: ["billing"] },
      { meters: ["@opentelemetry/instrumentation-http"], instruments: ["http.server.request.duration"] },
    ],
  });
  ```
- **Your setup owns the lifecycle.** Struct registers no global provider and adds no
  exit hook; your `sdk.shutdown()` flushes Struct's processors and reader too.
- **They never throw.** Without an ingest key, or with an invalid endpoint, each logs one
  `[struct-sdk]` warning and does nothing.
- Spans from `dd-trace`'s `TracerProvider` can't be exported this way: they aren't
  OpenTelemetry SDK spans.

Run `struct.init()` as well if you want the agent spans described below; it works the same
alongside your setup. **Then leave OpenTelemetry's OpenAI instrumentation out of your setup:**
it and Struct's OpenAI integration both wrap `Responses.create`, so with both on each call gets
two inference spans and its token usage counts twice. Don't list
`@opentelemetry/instrumentation-openai` in your `instrumentations`, or, with
`@opentelemetry/auto-instrumentations-node`, add `openai` to
`OTEL_NODE_DISABLED_INSTRUMENTATIONS`. Keep your HTTP, database and other instrumentations.

### One pipeline: pass your providers to `struct.init()`

By default `struct.init()` sends agent spans only to Struct, even if another tracer
replaces OpenTelemetry's provider when modules load. Struct still uses the active
OpenTelemetry context for parent spans. To send spans through your pipeline instead,
pass your tracer provider:

```ts
struct.init({
  ingestKey: "pk-…",
  serviceName: "checkout-api",
  environment: "production",
  tracerProvider,
  loggerProvider,
  meterProvider,
});
```

- Each provider (`tracerProvider`, `loggerProvider`, `meterProvider`) works independently:
  passing `loggerProvider` or `meterProvider` without `tracerProvider` still initializes the
  SDK cleanly and keeps Struct's private tracer provider for agent spans.
- When `tracerProvider` is supplied, agent, tool and model spans start on your tracer
  provider, so your sampler, resource and every exporter on it apply, including a vendor's.
- `serviceName`, `serviceVersion`, and `environment` passed to `struct.init()` are honored
  on Struct's exported copy of the resource (through `structSpanProcessor()`,
  `structLogRecordProcessor()`, and `structMetricReader()`) without mutating your providers'
  `Resource`. For private-field (`#next`) processor wrappers or opaque custom provider adapters,
  pass `{ serviceName, serviceVersion, environment }` directly to each Struct factory. Use separate
  factory instances or distinct `Resource`s when sharing across providers that need different
  identities (including when only one of them calls `struct.init()`).
- Content capture defaults to `none` everywhere. Set `contentCapture` (or `captureContent: true`)
  only if every destination of your logger provider may receive prompts and outputs.
- Your setup flushes and shuts down your providers; `struct.flush()` and `struct.shutdown()`
  never touch them.
- Observation health reports use their own private logger. While your app runs,
  the SDK can retry a failed health batch for up to 60 seconds from its first
  attempt. For example, a recovery can still arrive after a 15-second outage
  without delaying ordinary logs. Ordinary Struct log exports keep their
  ten-second retry window.
- Health delivery is best effort. A full queue (512 records or 4 MiB), a
  longer outage or process exit can lose a report. Retries can produce
  duplicates or arrive after a newer report. For the same health stream and
  condition, use the highest process sequence, not the last arrival. The SDK
  does not extend the shutdown deadline to finish retries.

### Node Observation span parenting

For builds that support Node Observations, `parent: "current"` reads the app's active
trace context at span start. Observations under the same app span are siblings, even
inside nested calls. Without a valid app context or an explicit parent, each Observation
span starts its own trace. The SDK never makes an Observation span current. See
[Node Observation span parenting](https://docs.struct.ai/observability/instrumentation/typescript#node-observation-span-parenting)
for examples and paired-event behavior.

### Observation trace context with Datadog

This option requires a Node SDK build that supports Observations. By default, Observations
use the app's active OpenTelemetry context. To use direct Datadog context instead, the
app or its launcher supplies a synchronous `readObservationTraceContext` callback.
The callback must return IDs and flags the app already has for the exact active local
Datadog span. A Datadog preload alone does not provide this snapshot.

For example, if your app already produces W3C `traceparent` headers, save the header's
IDs and flags for the local span that produced it. Use the same initialized Datadog
tracer in the callback:

```ts
import { struct } from "@struct-ai/sdk";

type Snapshot = { traceId: string; spanId: string; traceFlags: number };
const snapshots = new WeakMap<object, Snapshot>();

// Call from your existing propagation code with the exact span context that made the header.
function rememberTraceparent(spanContext: object, traceparent: string) {
  const match = /^00-([0-9a-f]{32})-([0-9a-f]{16})-([0-9a-f]{2})$/.exec(traceparent);
  if (!match) return;
  const [, traceId, spanId, flags] = match;
  snapshots.set(spanContext, { traceId, spanId, traceFlags: Number.parseInt(flags, 16) });
}

struct.init({
  ...existingStructOptions,
  readObservationTraceContext() {
    const spanContext = initializedTracer.scope().active()?.context();
    return spanContext ? snapshots.get(spanContext) : undefined;
  },
});
```

Do not add `tracer.inject()` or `toTraceparent()` to get a snapshot for Struct. Both
can make a Datadog sampling decision. If the active span is missing or you don't have
its snapshot, return `undefined`. The runtime does not switch to a different
OpenTelemetry span. A point event has no host IDs. A paired event can still use its
own Observation span, and explicit span parents are unchanged. This option does not
change ordinary telemetry, make an Observation span current, or change tracer ownership.

### Struct's own requests and dd-trace

Your tracers record nothing for the requests Struct itself sends (its span, log and metric
exports, and Observations requests), and add no trace headers to them. OpenTelemetry's HTTP and
undici instrumentations skip them through OpenTelemetry's `suppressTracing`. dd-trace ignores
that and has no public way for a library to opt out, so Struct sends each request inside
dd-trace's internal no-op store, the one dd-trace uses for its own agent requests. Struct uses
only dd-trace copies your app has already loaded, in either load order, and never loads
dd-trace itself. This is tested with dd-trace 6.25.0.

The other way round, Struct's plain Node preload (`@struct-ai/sdk/register`) records no span for
dd-trace's own requests to its agent: trace uploads, telemetry and remote configuration, which
dd-trace sends inside that same store. Your app's requests are recorded as before. This is
tested with dd-trace 6.25.0, 6.26.0 and 6.27.0.

If a dd-trace release moves that store, Struct sends its requests as before, never throws, and
logs one debug line when `STRUCT_SDK_LOG=1`: "dd-trace is loaded, but its internal no-op store
isn't where dd-trace 6.25.0 keeps it". dd-trace may then show Struct's requests as spans. To
stop that, block Struct's endpoint in dd-trace's HTTP client configuration where you initialize
it (dd-trace has no environment variable for this):

```js
const tracer = require("dd-trace").init();
const struct = /^https:\/\/ingest\.struct\.ai\//; // or your STRUCT_INGEST_URL
tracer.use("http", { client: { blocklist: [struct], propagationBlocklist: [struct] } });
```

`blocklist` stops the spans and `propagationBlocklist` stops the trace headers.

### Mask Observation attributes

Set `observationRedactAttributes: ["password", "*.password"]` in `struct.init()` to hide
matching Observation event, span (including updates), and metric attributes. Patterns match the
whole emitted name without case sensitivity. `*` matches any number of characters and
`?` matches one. Dots are literal. Pass up to 32 patterns of at most 128 characters
each, including whitespace at the ends. The SDK trims the ends; the rest must be
nonempty printable ASCII with no spaces.
Bracket and escape syntax is not supported. An absent or empty list leaves
outputs unchanged. The SDK reads the list once and does not use `STRUCT_REDACT_ATTRIBUTES`.

For metrics, matched dynamic labels are dropped from the series key at bind time (merging
distinct values into one series) and emitted as redacted without a value. This does not hide
a value under a different name, and does not change app OpenTelemetry or the count-only
preview. If a match cannot be masked (for example, a static event, span, or metric attribute,
or a span link attribute), the SDK refuses that offer, not just the one field.
See [Mask Node Observation attributes](https://docs.struct.ai/observability/instrumentation/typescript#mask-node-observation-attributes).

## What gets instrumented

| Library | Hook | Span type | Notes |
|---|---|---|---|
| `@anthropic-ai/sdk` | `Messages.prototype.create`, `.stream` | `chat {model}` | Cache-token accounting, streaming with tool-use reconstruction. Defers to a LangChain `BaseChatModel` call already in progress (e.g. `ChatAnthropic`) so the two integrations don't double-emit — see ownership order below |
| `@anthropic-ai/bedrock-sdk`, `@anthropic-ai/vertex-sdk` | `Messages.prototype.*` | `chat {model}` | Best-effort, if installed |
| `openai` | `Responses.prototype.create` | `chat {model}` | **Responses API, non-streaming calls only** — `responses.create({stream: true})` and `responses.stream()` pass through untouched (no span), and `chat.completions` is not instrumented. Cache-read/cache-write/reasoning token accounting; `function_call` → `struct.tool()` id auto-linkage. Requires an openai release with the Responses API (v4 releases without it are a graceful no-op). Defers to a LangChain call in progress, same as Anthropic |
| `ai` (Vercel AI SDK 7+) with `@ai-sdk/otel` | One `@ai-sdk/otel` integration registered globally (`registerTelemetry`) | `invoke_agent`, `chat {model}`, `execute_tool {name}` | The AI SDK's own GenAI spans, routed by your content mode, with sessions; inside `struct.agent()` the AI SDK's agent span folds into yours. See [Vercel AI SDK](#vercel-ai-sdk) |
| `@langchain/core` `BaseChatModel` | `.invoke`, `.stream` | `chat {model}` | Always owns the `chat` span for `ChatAnthropic`/etc. calls, even when a provider-direct instrumentor (e.g. the Anthropic patch) is also active — the framework layer outranks the provider layer |
| `@langchain/core` `StructuredTool` | `.invoke` | `execute_tool {name}` | Extracts `tool_call_id` from LangChain ToolCall input or pending queue |
| `@langchain/core` `BaseRetriever` | `.invoke` | `retrieval {name}` | |
| `@langchain/langgraph` `Pregel` | `.invoke`, `.stream` | `invoke_agent {name}` | Covers `createReactAgent` and custom graphs. Reads conversation id from any of: `configurable.thread_id` (LangGraph canonical), or `metadata.{thread_id, session_id, conversation_id}`. For multi-turn HTTP-style threading, wrap your entry point in [`struct.agent({ name: "orchestrator", sessionId: convId }, ...)`](#recommended-pattern-wrap-langchain-entry-points-in-structagent). |

## Framework integration

`struct.init()` takes the same options regardless of which framework
you're instrumenting. Required: `ingestKey` (get one at
[app.struct.ai/settings?tab=ingest-keys](https://app.struct.ai/settings?tab=ingest-keys)).
Recommended: `serviceName`, `environment`.

What you need to do beyond `init()` depends on whether you're using an
**agent framework** (which has built-in concepts of agents and tools) or
an **LLM SDK directly** (which only knows about chat completions). The
SDK auto-instruments both, but only agent frameworks get full agent +
tool spans for free — when you call an LLM SDK directly, you have to
tell the SDK where the agent and tool boundaries are.

Call `init()` once, as early as possible, *before* the instrumented
libraries are loaded — in ESM, run `init()` from a `--import` preload,
Next.js `instrumentation.ts`, or before `await import(...)` (because static
`import` statements evaluate before module body code); in CommonJS, `require()`
works in either order. Vercel AI SDK (`ai` 7+) works in any order and when
bundled.

### Agent frameworks — fully auto-instrumented

For these, calling `struct.init()` is the only setup. Agent, tool, chat,
and retrieval spans all emit automatically.

#### LangChain / LangGraph (with an agent or graph)

```ts
import { struct } from "@struct-ai/sdk";
struct.init({ ingestKey: "pk-...", serviceName: "my-graph" });

import { createReactAgent } from "@langchain/langgraph/prebuilt";
// Pregel invocations get invoke_agent spans. BaseChatModel calls get
// chat spans. StructuredTool.invoke gets execute_tool spans.
// BaseRetriever.invoke gets retrieval spans.
```

##### Recommended pattern: wrap LangChain entry points in `struct.agent`

For multi-turn HTTP-style usage (every request continues the same
conversation), wrap your request handler in
`struct.agent({ name: "orchestrator", sessionId: conversationId }, async () => { ... })`.
The wrapper handles two things for each request.

1. **Group turns in a conversation.** Nested LangChain calls inherit the
   conversation ID, so you can set it once at the request boundary.
2. **Trace a request.** `struct.agent` creates an OpenTelemetry span for
   the request. Nested calls share its trace. Without an enclosing span,
   separate invocations can start separate traces.

Reuse the same conversation ID across turns.

```ts
await struct.agent({ name: "orchestrator", sessionId: conversationId }, async () => {
  await orchestrator.invoke(inputs, config);
});
```

#### Vercel AI SDK

```ts
import { struct } from "@struct-ai/sdk";
struct.init({ ingestKey: "pk-...", serviceName: "my-agent" });
await struct.ready;

import { generateText, stepCountIs } from "ai";
import { openai } from "@ai-sdk/openai";

await struct.agent({ name: "support", sessionId: conversationId }, () =>
  generateText({
    model: openai("gpt-4.1-mini"),
    prompt: "Weather in Paris?",
    tools,
    stopWhen: stepCountIs(3),
    experimental_telemetry: { functionId: "weather" },
  })
);
```

Install `@ai-sdk/otel` next to `ai` (7 or later), using Node.js 22 or later:
Struct registers the AI SDK's own OpenTelemetry integration and writes its
spans through Struct's provider. Model calls are `chat` spans and tool calls
`execute_tool` spans under the agent; the AI SDK's per-step spans are folded
into the agent, and an AI SDK call made inside a tool's `execute` nests under
that tool. Outside `struct.agent()`, the AI SDK's `invoke_agent` span is the
agent, named by `functionId`. A call that passes its own
`experimental_telemetry.integrations`, or `isEnabled: false`, is not
traced by Struct. AI SDK 5 and 6 are not instrumented.

The AI SDK reports the end of a `streamText` call only when its answer is read to
the end or aborted. A visitor can leave before that, so do one of these in a server:

- Pass the request's signal (`abortSignal: req.signal`). The call is then recorded
  as aborted right away, and the model stops writing. Also pass
  `consumeSseStream: consumeStream` (from `ai`) to `toUIMessageStreamResponse()`.
  Node can lose the signal, and then this reads the answer to the end.
- Call `void result.consumeStream()`. The call is then recorded with its token
  counts, but the model writes the whole answer.

Starting in `0.5.7`, a call is also recorded if your code only stops reading. It
usually has no token counts and lasts only until the answer started. Struct gets it
once Node has cleared the answer from memory. That can take minutes, or longer in an
app with little traffic. If the process stops first, Struct doesn't get the call.

### LLM SDKs used directly — manual agent + tool scopes required

When you call an LLM SDK directly (no agent framework wrapping it), only
`chat` spans emit automatically. You need to wrap your agent loop in
`struct.agent()` and each tool execution in `struct.tool()` so the SDK
knows where to put the agent and tool boundaries — otherwise you'll see
free-floating chat spans with no agent or tool context around them.

#### Anthropic SDK (raw)

```ts
import { struct } from "@struct-ai/sdk";
struct.init({ ingestKey: "pk-...", serviceName: "checkout-agent" });

import Anthropic from "@anthropic-ai/sdk";
const client = new Anthropic();

// Required: wrap the agent loop yourself.
await struct.agent({ name: "checkout" }, async () => {
  const msg = await client.messages.create({
    model: "claude-3-5-sonnet-20241022",
    max_tokens: 1024,
    messages: [...],
  });

  // Required: wrap each tool execution.
  // tool_call_id is auto-filled from the preceding Anthropic response.
  await struct.tool({ name: "search" }, async () => {
    return await search(...);
  });
});
```

`@anthropic-ai/sdk`, `@anthropic-ai/bedrock-sdk`, and `@anthropic-ai/vertex-sdk`
are all auto-instrumented for chat spans.

#### OpenAI SDK (raw, Responses API)

Same rule as raw Anthropic — chat spans emit automatically; wrap your agent
loop and tools yourself:

```ts
import { struct } from "@struct-ai/sdk";
struct.init({ ingestKey: "pk-...", serviceName: "support-agent" });

import OpenAI from "openai";
const client = new OpenAI();

await struct.agent({ name: "support" }, async () => {
  const resp = await client.responses.create({
    model: "gpt-5.5",
    input: "triage this ticket",
  });

  // tool_call_id is auto-filled from the preceding response's function_call.
  await struct.tool({ name: "lookup_order" }, async () => {
    return await lookupOrder(resp);
  });
});
```

**Scope:** the OpenAI integration covers **non-streaming `responses.create()`**
only. Streaming calls (`stream: true` / `responses.stream()`) run unmodified and
emit no span, and `chat.completions` is not instrumented. Azure OpenAI clients
(`AzureOpenAI`) share the same `Responses` class and are covered by the same
patch.

#### LangChain `BaseChatModel` (no agent/graph)

If you call `ChatAnthropic.invoke(...)` (or any other `BaseChatModel`)
without wrapping it in `AgentExecutor` or a LangGraph graph, only the chat
span emits automatically. Same rule as raw Anthropic — wrap your agent
loop in `struct.agent()` and tool execution in `struct.tool()`.

```ts
import { struct } from "@struct-ai/sdk";
struct.init({ ingestKey: "pk-...", serviceName: "my-agent" });

import { ChatAnthropic } from "@langchain/anthropic";
const llm = new ChatAnthropic({ model: "claude-3-5-sonnet-20241022" });

await struct.agent({ name: "my-agent" }, async () => {
  const response = await llm.invoke([["user", "..."]]);
  await struct.tool({ name: "search" }, async () => {
    // ...
  });
});
```

When you do use `ChatAnthropic` *and* have `@anthropic-ai/sdk` installed,
the chat span comes from the LangChain layer (single span); the Anthropic
patch detects the framework already owns the call and defers.

## Whole-app telemetry, Next.js and flushing

`struct.init()` instruments AI libraries and can start Configured Observations. It
does not install global OpenTelemetry providers. For request, database, log, and
runtime telemetry, use one of the OpenTelemetry setups below.

**Conventional telemetry only on plain Node.** For live Observations, use the
[quickstart](#plain-nodejs-with-whole-app-telemetry-and-live-observations).
For conventional telemetry in a fresh app without OpenTelemetry or another
APM, install `@struct-ai/sdk`
and set `STRUCT_INGEST_KEY` in your environment. Start your app with the SDK module
that Node loads before the app:

```bash
OTEL_SERVICE_NAME=checkout-api node --import @struct-ai/sdk/register server.js
# CommonJS:
OTEL_SERVICE_NAME=checkout-api node --require @struct-ai/sdk/register server.cjs
```

Use Node 22.22.3+ on Node 22, 24.11.1+ on Node 24, or Node 26+. The normal SDK
import keeps its existing Node version range. Use `--import` if the app or its
dependencies use ESM. The preload covers Node HTTP(S) and
`fetch`, `pg` 8, `redis` 5 and 6 (node-redis; 6 starting in `0.5.7`), Pino 10, and Node event-loop
and GC metrics.
It sends existing Pino log records with trace IDs and keeps the configured Pino output.
It does not send HTTP bodies, PostgreSQL query text or values, or Redis command arguments.
It does not start GenAI instrumentation or Observations.

The preload sends OTLP/HTTP protobuf to `https://ingest.struct.ai` unless you set
`STRUCT_INGEST_URL`. OpenTelemetry's sampler settings apply. The preload supports
W3C trace context and baggage (the default), or `OTEL_PROPAGATORS=none`.
`OTEL_SDK_DISABLED=true` prevents startup. Do not combine this preload with another
telemetry setup or load it after your app starts. It refuses an already-registered
OpenTelemetry owner, but cannot know what a later preload or application code will do.

When Node's event loop empties naturally, the preload gives its providers up to
two seconds to send queued records. The same budget applies to both pipelines
together with `start`. The clock starts at `beforeExit`, not at the last request.
Open export sockets alone, export timers and retry delays don't keep Node running.
Address lookup, connection setup and unfinished writes can delay `beforeExit`.
Unsent records can be lost when the drain ends. The SDK does not intercept signals,
`process.exit()` or crashes. This does not change `struct.flush()`.

#### Plain console logs (opt in)

By default, `console` calls still go only to the console. With a build that supports
this option, set `STRUCT_CONSOLE_CAPTURE=true` before loading `@struct-ai/sdk/start`
or `@struct-ai/sdk/register`. For example, with your ingest key already set:

```sh
STRUCT_CONSOLE_CAPTURE=true OTEL_SERVICE_NAME=checkout node --import @struct-ai/sdk/register app.mjs
```

`console.log`, `info`, `warn`, `error` and `debug` print as usual. The extra record
includes the time, severity, method and active trace and span IDs when available.
Only a string in the first position supplies message text. Above 1,024 UTF-16 code
units, the SDK sends an omission marker. It does not expand placeholders, serialize
objects or copy additional arguments. This is independent of AI and Observation settings.

Even a short message can contain a secret. If you need filtering in the app, use
`struct.init({ consoleCapture: true, loggerProvider })` with your configured logger
and ingest settings **instead of** the preload. Match both message text and fields
before every export. A processor on another logger cannot filter these records.
Without a supplied logger, this uses the existing private logger if available;
passing just a tracer creates no console route.

Use a single route to each destination. Leave the switch off if another collector
already forwards the same terminal output. Try `console.info("checkout started")`
inside one request and verify one stored record with the same trace and span IDs.

**The app already has OpenTelemetry.** Add Struct's three factories to it, as in
[Add Struct to your existing OpenTelemetry](#add-struct-to-your-existing-opentelemetry).

**Next.js on Vercel** (Next.js 15+):

```ts
// next.config.ts — load the SDK and the AI libraries outside the server bundle
import { withStruct } from "@struct-ai/sdk/next";
export default withStruct({ /* your config */ });
```

```ts
// instrumentation.ts
import { registerOTel } from "@vercel/otel";

export async function register() {
  if (process.env.NEXT_RUNTIME !== "nodejs") return registerOTel({ serviceName: "checkout-web" });
  const { struct, structSpanProcessor, structLogRecordProcessor, structMetricReader } =
    await import("@struct-ai/sdk");
  const { enableRequestFlush } = await import("@struct-ai/sdk/next");
  const { PgInstrumentation } = await import("@opentelemetry/instrumentation-pg");
  const { PrismaInstrumentation } = await import("@prisma/instrumentation");
  registerOTel({
    serviceName: "checkout-web",
    instrumentations: ["auto", new PgInstrumentation(), new PrismaInstrumentation()],
    spanProcessors: ["auto", structSpanProcessor()],
    logRecordProcessors: [structLogRecordProcessor()],
    metricReaders: [structMetricReader()],
  });
  // withStruct's build marker, inlined here by Next.js: flush after each request on Vercel
  enableRequestFlush(process.env.STRUCT_NEXT_FLUSH);
  struct.init({ ingestKey: process.env.STRUCT_INGEST_KEY!, serviceName: "checkout-web" });
  await struct.ready; // patch the AI libraries before the first request
}
```

`withStruct` adds `@struct-ai/sdk`, `openai`, `@anthropic-ai/sdk` and
`@langchain/core` to `serverExternalPackages`, after your own entries, except packages
in `transpilePackages` or `experimental.optimizePackageImports`, which it skips with a warning
(calls through those may lack telemetry). It also adds `STRUCT_NEXT_FLUSH: "1"` to `env`. The SDK loads outside the bundle, where Next.js
doesn't inline `env`, so `instrumentation.ts` hands that marker to
`enableRequestFlush`. Limits: module hooks and prototype patches need their
libraries outside the bundle, so check Next.js's default external list and add
other hooked libraries (such as `pino`, `ioredis` or `mysql2`) to
`serverExternalPackages`; Struct's Vercel AI SDK 7+ integration works with a bundled
`ai`. ESM library instrumentation follows OpenTelemetry's own Node support; Next.js
apps get no HTTP server metrics; Edge routes get no Struct telemetry.

**Flushing.** A Next.js app on Vercel set up as above schedules a flush of
Struct's own telemetry after each request through the request context's
`waitUntil`, waiting at most 2 s; delivery isn't guaranteed within that wait
(Struct's span processor is left to `@vercel/otel`, which flushes it). Without
`withStruct` and `enableRequestFlush` there is no per-request flush. Elsewhere in
serverless, call `await struct.flush()` before the handler returns: it flushes
every Struct component, including Struct's processors and reader in your providers,
but never your own; waits at most 2 s (`struct.flush(500)` for less); never
rejects; and keeps the SDK running.

## Content capture

The SDK supports four capture modes controlling how prompt/response content is emitted.

```ts
import { struct, ContentCaptureMode } from "@struct-ai/sdk";
struct.init({
  ingestKey: ...,
  contentCapture: ContentCaptureMode.EventOnly, // opt in; the default is None
  // or ContentCaptureMode.None, SpanOnly, SpanAndEvent
});
```

- **`None`** (default): no content captured, anywhere — no log events, no span content
  attributes. Token counts, tool call IDs, finish reasons, and other metadata
  still flow.
- **`EventOnly`**: per-message content lands on OTel log records
  (`gen_ai.{user,assistant,system,tool}.message`, `gen_ai.choice`).
- **`SpanOnly`**: content on span attributes (`gen_ai.input.messages`,
  `gen_ai.output.messages`).
- **`SpanAndEvent`**: both.

For the legacy bool API, `captureContent: true` is equivalent to
`ContentCaptureMode.EventOnly` and `captureContent: false` to
`ContentCaptureMode.None`. Enabling content capture logs a one-time notice via
the SDK's internal logger.

## Manual scopes

`struct.agent()` and `struct.tool()` create `invoke_agent` and `execute_tool`
spans. These are optional — LangChain's Pregel patch creates agent spans
automatically when your graph has a `thread_id` in the config.

```ts
await struct.agent(
  { name: "onboarding", sessionId: conversationId, metadata: { tenant: "acme" } },
  async () => {
    await struct.tool({ name: "fetch-profile" }, async () => {
      return fetchProfile();
    });
  }
);
```

Sub-agents (e.g. a `createReactAgent` graph invoked from inside another
agent's tool body) record their parent via the
`struct.agent.parent_session_id` attribute on the inner `invoke_agent`
span. This powers the UI's "Spawned by" backlink, which works for any
nested invocation.

The parent's "Subagents" forward list — the inverse direction — requires
that the nested invoke inherits the parent's trace via LangChain's
callback chain. This works automatically when the outer tool is built
with the `tool()` factory from `@langchain/core/tools`; it does **not**
work with `new DynamicTool({...})`, which skips the callback wrap. See
the troubleshooting section below for the workaround.

## Semantic conventions

Emits attributes per the OTel GenAI semantic conventions:

- `gen_ai.operation.name` — `chat`, `execute_tool`, `invoke_agent`, `retrieval`
- `gen_ai.provider.name` — the GenAI provider on inference spans (`anthropic`, `openai`, …); platform-routed calls report the platform value (`aws.bedrock`, `gcp.vertex_ai`, `azure.ai.openai`) when detectable from the client. `invoke_agent` spans inherit the provider from their first child inference call (omitted when no model is reached); `execute_tool`/`retrieval` spans carry no provider.
- `gen_ai.request.{model, max_tokens, temperature, top_p, top_k, stop_sequences}`
- `gen_ai.response.{model, id, finish_reasons}`
- `gen_ai.usage.{input_tokens, output_tokens, cache_read.input_tokens, cache_creation.input_tokens, reasoning.output_tokens}`
- `gen_ai.conversation.id`
- `gen_ai.tool.{name, call.id, call.arguments, call.result}`
- `error.type` + `StatusCode.ERROR` on failures

### `error.type` values emitted

The OTel conventions ask instrumentations to document the error values they
report ("Instrumentations SHOULD document the list of errors they report").
This SDK emits exactly two kinds of value, both alongside span
`StatusCode.ERROR`:

| Value | When | Meaning |
| --- | --- | --- |
| exception class name (e.g. `TypeError`, `APIConnectionError`) | the instrumented call threw | We failed to execute the request. Also records an OTel exception event. |
| `tool_error` | an `execute_tool` span whose result signalled failure **in band** — Anthropic `tool_result` blocks with `is_error: true`, MCP `CallToolResult.isError`, or a LangChain `ToolMessage` with `status: "error"` | The tool ran and reported a failure back to the model (bad arguments, a domain "no"), so the model can self-correct. No exception object exists, so no class name is available. |

`tool_error` groups tool failures under one stable value. For example,
an MCP tool can return `isError: true` without raising an exception.

The distinction is what lets a monitor page on genuine execution failures
while excluding failures the model already saw and can recover from.

Note: `gen_ai.usage.input_tokens` for Anthropic is the TRUE total — we add back
`cache_read_input_tokens + cache_creation_input_tokens` (which Anthropic's raw
response excludes). Matches the Python SDK. When a model declines and a fallback
model answers, the counts add up every attempt.

## Development

- Automatic startup has its own `preload-batches.js` in each built format.
  Both `build` and `dev` bundle it with a local, unreferenced timer binding.
  To exercise packed startup and the shared drain against local receivers, run
  `npm run build` on Node 24, then
  `node --experimental-transform-types scripts/start-smoke/run.mjs` and
  `node --experimental-transform-types scripts/start-smoke/faults.mjs`.
  Neither script builds: both pack the current `dist/`.
- `npm test` — unit + e2e tests (mocked, no network, no API keys). Excludes
  `test/live/**` and `test/otel-vendors/**`. Run `npm run install:compat` first: it installs
  the OpenAI v5 client and the OpenTelemetry JS 3 host fixture the tests load.
- `npm run test:vendors` — opt-in: installs the Sentry 10 and `dd-trace` fixture (about
  87 MB) and runs the OpenTelemetry factory tests inside those hosts.
- `npm run typecheck` — `tsc --noEmit`.
- `npm run build` — `tshy` (the dual ESM/CJS `dist/`), then bundles the OTLP serializers,
  metric exporter base and private trace provider. The Observations capture core is plain JavaScript in `dist/`.
- `npm run dev` — watch the SDK on POSIX and rebundle serializers, metric bindings and the private provider
  after compiler rebuilds. Run `node --experimental-transform-types scripts/dev-smoke.mjs`
  on Node 24 to check rebuilds, metric delivery and shutdown in a temporary copy.
- `npm run test:live` — the live real-model suite: real provider SDKs
  (`@anthropic-ai/sdk`, `openai`) and frameworks (`@langchain/*`) against the
  real Anthropic / OpenAI APIs, verifying the emitted spans + log events
  **in-memory** (no ingester needed). Each gated block skips cleanly (exit 0)
  when its API key is absent — safe to leave in normal CI.

  To run it, point `STRUCT_LIVE_ENV_FILE` at a file with the keys you want to
  exercise (`ANTHROPIC_API_KEY=...` and/or `OPENAI_API_KEY=...`; dotenv-style
  `KEY=value` lines, quotes optional). The path is never committed — it's
  supplied per-invocation:

  ```bash
  STRUCT_LIVE_ENV_FILE=/path/to/your/.env npm run test:live
  ```

  Only blocks whose key is present run, so a file with both keys runs both the
  Anthropic and OpenAI suites (a handful of small real calls each — cheap model
  aliases, small token budgets).

  **Full-pipeline e2e** (`test/live/openai-ingest-e2e.live.test.ts`)
  additionally ships the emitted telemetry to a *real* ingest endpoint and
  flushes it, so you can confirm a change travels the whole path
  (SDK → OTLP export → your Struct instance). It's gated on `STRUCT_INGEST_URL`
  + `STRUCT_INGEST_KEY` (on top of `OPENAI_API_KEY`), so it stays skipped unless
  you deliberately supply real ingest credentials. It still self-asserts the
  span shape in-memory; confirming the span actually *landed* means querying
  your Struct instance's telemetry.
- `npm run test:parity` — the cross-language conformance harness: drives the
  same canonical agent topology through both this SDK and `struct-sdk-python`
  and diffs their normalized span shapes, failing (non-zero exit) on any
  divergence. No network calls or API keys required.

## Troubleshooting

- **Spans missing after instrumenting:** Import `@struct-ai/sdk` (or `struct.init()`)
  *before* the instrumented libraries, so their class prototypes are patched
  before any instance is constructed. In most Node setups this is automatic, but
  some bundlers tree-shake aggressively.
- **No logs appearing:** `LogRecord`s only emit when `sdk.emitEvents` is true
  (`EventOnly` or `SpanAndEvent` capture mode; the default is `None`). Pass
  `contentCapture: ContentCaptureMode.EventOnly` (or `captureContent: true`) to
  enable them.
- **The app stops after a failed AI call:** Node.js reports a failed call that
  nothing in your app handles as an unhandled rejection, and by default it then
  stops the app. Struct leaves that to Node. Releases up to `0.5.6` hid these
  failures of Anthropic and OpenAI calls, so an app can stop after an upgrade
  where it kept running before. Add a `catch()` to calls you don't wait for. Wait
  for calls that run at the same time with `Promise.all()`: if you await them in
  turn, the second can fail while nothing handles it yet. If you only listen for
  events of a stream from Anthropic's `messages.stream()`, also listen for
  `error`, and for `abort` if your app calls `stream.abort()`, for example when a
  visitor leaves. Node.js stops the app before Struct can send the failed call, so
  look for the error in your app's own log. To see the call in Struct too, let the
  app stop itself, after Struct has sent it:

  ```js
  process.on("unhandledRejection", async (error) => {
    console.error(error);
    await struct.flush();
    process.exit(1);
  });
  ```

  If Struct can't be reached, the app keeps running for up to 2 seconds, until
  `struct.flush()` gives up. To keep the app running until you have found the call,
  log such errors yourself with
  `process.on("unhandledRejection", (error) => console.error(error))`.
- **Duplicate chat spans:** Ownership of the `chat` span is fixed (manual >
  framework > provider): when you call
  `ChatAnthropic.invoke()`/`.stream()`, the LangChain integration always owns
  the `chat` span (`handleChatModelStart` in `langchain-callback.ts`). It runs
  the underlying provider call inside an internal scope
  (`suppressGenAi: true`) that the direct `@anthropic-ai/sdk` patch checks via
  `isGenAiSuppressed()` — when set, the provider patch defers and emits
  nothing, so only the LangChain-owned span is produced. If you see doubles,
  the two integrations are likely observing different `@anthropic-ai/sdk`
  module instances (common with pnpm hoisting a nested copy under
  `@langchain/anthropic`), so the provider patch never sees the suppression
  scope set by the framework layer; confirm both integrations are
  auto-instrumenting the SAME module instance (check `struct.initialized` and
  your lockfile's dedupe of `@anthropic-ai/sdk`).
- **Subagent in a different trace / missing from parent's "Subagents" list:**
  If you invoke a nested agent (`subagent.invoke(...)`) from inside a tool body,
  define the outer tool with `tool(func, { name, description, schema })` from
  `@langchain/core/tools` — not `new DynamicTool({...})`. The `tool()` factory
  wraps your function in `AsyncLocalStorageProviderSingleton.runWithConfig(...)`,
  which is what lets the nested invoke inherit the tool's callback chain and
  share the parent's trace_id. `DynamicTool` skips that wrap, so the subagent
  starts a new trace and parent↔subagent linkage breaks. The `struct.agent.parent_session_id`
  attribute is still set, so "Spawned by" on the child side still renders —
  but the parent's forward link to the subagent won't appear.

## License

Struct code is licensed under the [MIT License](LICENSE). See the
[third-party notices](THIRD_PARTY_NOTICES.txt) for bundled OpenTelemetry code.

### Local verification

From this directory, use Node 24 and the Rust toolchain pinned at the repository root.
Install the package and the separate compatibility fixtures before running the offline tests.

```sh
npm ci --ignore-scripts
npm run install:compat
npm run typecheck
npm run build
npm test
npm pack --ignore-scripts
```

Observation tests compile a fixture helper in `../native/native` and read the shared
vectors in `../../contracts/sil`. Applications installing the SDK do not need Rust.
