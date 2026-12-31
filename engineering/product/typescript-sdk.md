---
covers:
  - docs/observability/instrumentation/typescript.mdx
  - sdks/node/src/*.ts
  - sdks/node/src/*.cts
  - sdks/node/src/*.cjs
  - sdks/node/src/integrations/**
  - sdks/node/package.json
  - sdks/node/scripts/bundle-otlp-serializers.mjs
  - sdks/node/scripts/parity/**
---

# Node.js SDK and application telemetry

The SDK can run callbacks with its own exporters or share providers supplied by the application. Provider ownership determines where telemetry goes and what the SDK may shut down.

## SDK-TS-1 — A failed initialization leaves no exit listener

Contain setup failures, warn once, leave the SDK disabled and remove any exit listener it added. Run
callbacks normally. An invalid endpoint must allow a later corrected initialization.

See the test `the span exporter throws — init returns, SDK disabled`.

Verified by: [init.test.ts](../../sdks/node/test/fault-isolation/init.test.ts)

## SDK-TS-2 — Keep the first successful configuration

Preserve the first successful configuration and provider. Warn on duplicate initialization so
callers know the second set of options had no effect.

See the test `double-init is a no-op`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-3 — Trailing slashes are stripped from the endpoint

Trim trailing slashes before appending signal paths. Inputs with and without a final slash must
reach the same destination.

See the test `trims trailing slash from endpoint`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-4 — Default content capture and option precedence

Prefer `contentCapture` over `captureContent`. The legacy true value selects `EventOnly`. Otherwise
default to `None`. When enabled, attempt one notice per JavaScript isolate, sharing the flag across
CommonJS and ESM copies. Claim it before logging to contain logger faults.

See the test `defaults to None`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-5 — init() installs no beforeExit listener

Leave process lifetime to the application. Adding a `beforeExit` hook can keep a short-lived process
running, so the host explicitly awaits flush or shutdown.

See the test `init() does not register a beforeExit listener (app owns shutdown)`.

Verified by: [shutdown.test.ts](../../sdks/node/test/fault-isolation/shutdown.test.ts)

## SDK-TS-6 — A top-level agent without sessionId is session-less

Prefer the supplied `sessionId`, then the enclosing agent’s ID. Leave a root agent without either ID
ungrouped instead of fabricating a conversation.

See the test `top-level agent with no sessionId is session-less (no gen_ai.conversation.id, no uuid fabricated)`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-7 — A different explicit sessionId breaks out into a new trace

Start a linked root trace when an inner agent explicitly changes sessions. Inheriting or repeating
the current session preserves the parent relationship.

See the test `nested EXPLICIT different session id -> break-out: new trace root + link to the enclosing agent span`.

Verified by: [grouping.test.ts](../../sdks/node/test/e2e/grouping.test.ts)

## SDK-TS-8 — LangChain sub-agents inherit the run's session

Carry a run’s session into LangChain sub-agents. Orphan chats outside a session have no conversation
ID.

See the test `orphan chat span gets NO fabricated conversation.id`.

Verified by: [langchain-anthropic.test.ts](../../sdks/node/test/e2e/langchain-anthropic.test.ts)

## SDK-TS-9 — Manual scopes take precedence over nested integrations

Give manual scopes precedence over LangChain and LangChain precedence over direct provider
instrumentation. Preserve the child operations without doubling the agent or model call.

See the test `struct.agent wrap yields a single invoke_agent; children parent under the manual span; manual span not ended by chain end`.

Verified by: [langchain-anthropic.test.ts](../../sdks/node/test/e2e/langchain-anthropic.test.ts)

## SDK-TS-10 — None mode sends no content anywhere

In `None`, omit model content from span attributes and log events. A disabled span field cannot be a
reason to send the same content through a second signal.

See the test `None suppresses both span content and log events`.

Verified by: [anthropic.test.ts](../../sdks/node/test/integrations/anthropic.test.ts)

## SDK-TS-11 — A tool result with isError or is_error set to true marks a tool error

Only boolean true on `isError` or `is_error` marks a returned tool result as an error. Apply this
even with content off and preserve the caller’s result.

See the test `marks tool_error when result signals isError (MCP shape)`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-12 — tool() records the result, never the arguments

In content modes serialize non-null tool results as JSON capped at 8,192 characters. Omit tool
arguments because the callback API supplies no argument list to record.

See the test `still captures gen_ai.tool.call.result for error results`.

Verified by: [core.test.ts](../../sdks/node/test/core.test.ts)

## SDK-TS-13 — Match tool call IDs in request order, per agent

Use explicit call IDs first. Otherwise match the oldest unused ID for the same tool name in the
current agent. Parallel scopes keep separate queues.

See the test `FIFO: same tool name twice, two struct.tool calls match in order`.

Verified by: [anthropic.test.ts](../../sdks/node/test/integrations/anthropic.test.ts)

## SDK-TS-14 — OpenAI streaming passes through with no span

The direct OpenAI integration traces non-streaming Responses creates. Pass streaming Responses and
Chat Completions through unchanged, including `responses.stream()`.

See the test `stream:true passes through uninstrumented (wrapper-level, deterministic)`.

Verified by: [openai.test.ts](../../sdks/node/test/integrations/openai.test.ts)

## SDK-TS-15 — An Anthropic stream's span ends when the stream ends

Keep the Anthropic chat span open for raw and helper streams. End once on exhaustion, early exit,
abort or failure. Abort and failure mark the span as an error.

See the test `create({stream:true}) ends the chat span when the raw Stream is consumed`.

Verified by: [anthropic-stream.test.ts](../../sdks/node/test/integrations/anthropic-stream.test.ts)

`stream()` makes its request through `create()`, which gets no second span. A call the application makes
in a listener on that stream is its own, so give it a span.

See the tests `gives a call the app makes on %s its own span`,
`records a recovery call from %s without losing partial usage` and
`leaves a framework-owned stream and its listener under framework suppression`.

Verified by: [anthropic-stream-listeners.test.ts](../../sdks/node/test/integrations/anthropic-stream-listeners.test.ts)

See the test `counts the stream and a listener request to %s once each`.

Verified by: [counted-once.test.ts](../../sdks/node/test/integrations/counted-once.test.ts)

Leaving the loop early is not an error, although Anthropic's package then aborts its own request.
When reading fails, record that error instead of the abort that follows it.

Report the last count Anthropic sent for each kind of token, however the stream ends. A server tool
such as web search can raise the input total after the stream has started. If reading stops before
the final usage update, the latest reported output count may be lower than the eventual total. After
that update, the final count is retained.

See the tests `uses the last counts Anthropic sends` and
`leaving the loop early is not an error and keeps the counts so far`.

Verified by: [anthropic-token-counts.test.ts](../../sdks/node/test/integrations/anthropic-token-counts.test.ts)

All of this needs the application to read the stream through the package. If it takes the raw response
with `.asResponse()`, Struct can't see the stream end. End the span when the headers arrive, as a
success and without token counts. A later abort or failure doesn't change it.

See the test `records a streamed call whose raw response the app takes`.

Verified by: [raw-responses.test.ts](../../sdks/node/test/integrations/raw-responses.test.ts)

## SDK-TS-16 — The host call runs once and its outcome is unchanged

Execute the application callback exactly once. Even if span creation fails, return the original
value or propagate the same application exception. Retrying the callback could repeat side effects.

A model provider's response belongs to the application, and its body can be read only once. When the
headers arrive, act on what the application has asked for:

- **The parsed answer:** record that same answer. The call is a success even if the application's own
  parser, such as a schema check in `responses.parse()`, then rejects it.
- **Only the raw response, with `.asResponse()`:** leave the body unread. Record a success that ends at
  the headers, without token counts. A later failure to read the body doesn't change it.
- **Nothing yet:** ask for the parsed answer, so that a call awaited late or never used is recorded in
  full. This has the same effects as the application awaiting the call. The application's own parser
  in `responses.parse()` runs as soon as the answer is complete, before the application awaits it,
  and only once. It runs even if the application never uses the result. An application that first
  calls `.asResponse()` after this can't read the body.

If Struct can't follow the promise, end the span as a success without token counts and leave the
promise alone. Once the span has ended, the methods Struct replaced on the promise must not keep it
in memory.

Node reports a failed call that nobody handles, and by default that stops the application. Struct
watches the call, but it must not hide such a failure. If only Struct has the call's promise, pass the
failure on to Node. Don't listen for `error` or `abort` on the stream from Anthropic's
`messages.stream()`: its package reports a failure only if nobody listens. Do listen once the
application calls `withResponse()` on the stream: releases before 0.71.2 would otherwise also report a
failure that the application gets from there. If Struct can't tell whether the application handles a
failure, stay quiet: stopping an application that does is worse than a missing report.

See the tests `lets responses.parse() read the body`,
`hands over the raw response before its body arrives, unread`,
`records a call in full when its answer arrives, though the app comes for it later`,
`runs the app's parser once, when the whole answer is here` and
`frees a finished call's record while the app keeps the promise`.

Verified by: [raw-responses.test.ts](../../sdks/node/test/integrations/raw-responses.test.ts)

See the tests `is reported once if the app`, `is reported if the app comes for` and
`isn't reported if the app`.

Verified by: [unhandled-failures.test.ts](../../sdks/node/test/integrations/unhandled-failures.test.ts)

See the test `tracer.startSpan throws — falls through to the original (no span)`.

Verified by: [openai.test.ts](../../sdks/node/test/fault-isolation/openai.test.ts)

Give the AI package every argument the app gave, and no others.

See the test `LangChain's fromAsyncGenerator() passes on every argument`.

Verified by: [call-arguments.test.ts](../../sdks/node/test/integrations/call-arguments.test.ts)

When Struct follows a stream, the app gets a stand-in for the reader its AI package made. It inherits
from that reader, so an app that has read part of a stream by hand can still loop over the rest. If
the reader gives another one for that, it gets a stand-in too. Put nothing on the package's reader,
which may be frozen or serve several calls. LangChain's stream is the exception. It is its own
reader, and its native methods refuse a stand-in, so Struct's methods go on the stream itself. A
method that can't be replaced there doesn't stop Struct from following the others.

An AI package may return one stream for several calls. Keep one Struct function in place of each
method, however many calls there are. A call joins it, and leaves when its record or the stream has
ended, or when Struct can't follow what the app opened. If LangChain hasn't reported the end of a run
by then, the call leaves once it has. So a finished call isn't kept.

Reads run in the context of the newest call. If another tracer wrapped those methods between two
calls, its wrappers stay in use, and reads run in the context of the older call. When two calls read
one LangChain stream at the same time, nobody can tell whose read it is, so its end ends both. What
Anthropic's `messages.stream()` returns can be read only once, so it isn't covered.

See the tests `reads one piece by hand and loops over the rest` and
`each read has its own call's context, and finished calls are freed`.

Verified by: [stream-reader.test.ts](../../sdks/node/test/integrations/stream-reader.test.ts)

## SDK-TS-17 — A swallowed fault warns once per site, then logs at debug

Warn on the first contained telemetry failure at each site and use debug thereafter. Repeated faults
should remain diagnosable without overwhelming application logs.

See the test `first failure per site logs WARN, subsequent log DEBUG (with the error)`.

Verified by: [safe.test.ts](../../sdks/node/test/fault-isolation/safe.test.ts)

The startup span processor must also contain failures when another tracer ends a
span without the OpenTelemetry SDK fields. A failed export must not break the app.

Verified by: [dd-trace-provider.test.ts](../../sdks/node/test/otel-vendors/dd-trace-provider.test.ts)

## SDK-TS-18 — shutdown() returns within its timeout

Resolve shutdown without rejecting, even when an exporter hangs. Prefer the caller’s timeout, then
`shutdownTimeoutMs`, then 5,000 ms.

See the test `hanging span exporter — returns within default 5s timeout`.

Verified by: [shutdown.test.ts](../../sdks/node/test/fault-isolation/shutdown.test.ts)

## SDK-TS-19 — Oversized content stays valid JSON

Keep content attributes within 128 KiB by retaining whole messages or parts and a marker counting
the dropped entries. A byte slice could make the JSON undecodable.

See the test `many medium messages over the cap: whole messages kept + truncation marker, valid JSON`.

Verified by: [truncation.test.ts](../../sdks/node/test/truncation.test.ts)

## SDK-TS-20 — Anthropic input tokens include cache reads and writes

Add cache reads and cache writes to Anthropic’s uncached input count. For example, 10 uncached
tokens, 80 cache reads and 10 cache writes mean 100 input tokens. Report both cache counts as
subcounts of the inclusive total so consumers need no provider-specific correction.

See the test `corrects input_tokens to include cache read + creation tokens`.

Verified by: [anthropic.test.ts](../../sdks/node/test/integrations/anthropic.test.ts)

When a model declines and a fallback model answers, Anthropic's main counts cover only the model
that answered. Add up every `message` and `fallback_message` entry in `usage.iterations` instead,
under the name of the model that answered. Report thinking tokens as a subcount of the output when
there are any. The counts are the same through LangChain.

An answer that LangChain reuses from its own cache used no tokens, but it still carries the Anthropic
usage of the first call. When LangChain reports 0 input and 0 output tokens, ignore that usage. Tokens
from Anthropic's own prompt cache are different: they belong to a call that the model answers, and
still count as input. `@langchain/core` before 0.3.33 repeats the first call's counts for a reused
answer, and so does Struct.

See `adds up every attempt when a fallback model answers` and
`records no tokens for an answer with %s that LangChain had stored`.

Verified by: [anthropic-token-counts.test.ts](../../sdks/node/test/integrations/anthropic-token-counts.test.ts)

## SDK-TS-21 — The reported SDK version matches the package version

Report the version in the installed package manifest. A stale constant would attribute telemetry to
the wrong release.

See the test `matches package.json (drift guard)`.

Verified by: [version.test.ts](../../sdks/node/test/version.test.ts)

## SDK-TS-22 — A LangChain agent with no session signal gets a fresh UUID

Use an existing parent, thread or ambient session when available. Create a UUID for a LangChain
agent lacking all three so its descendants share a conversation.

The implementation is in `resolveAgentSessionId` in [langchain-callback.ts](../../sdks/node/src/integrations/langchain-callback.ts).

Verified by: Gap — A direct test needs to compare two LangChain agent roots with no parent, thread ID or ambient session.

## SDK-TS-23 — Agent metadata reaches every span started inside the agent

Carry enclosing `struct.metadata.*` entries to descendant spans. Preserve the Struct parent’s
metadata when work crosses asynchronous frames without leaking it to unrelated requests.

See the test `a span started under a Struct parent inherits from it in any async frame`.

Verified by: [metadata-propagation.test.ts](../../sdks/node/test/metadata-propagation.test.ts)

## SDK-TS-24 — Vercel AI SDK calls are traced by the AI SDK's own OpenTelemetry integration

With AI SDK 7 or later and `@ai-sdk/otel`, register one telemetry integration. Use the framework’s
agent, chat and tool spans and preserve model usage on its inference spans.

See the test `a tool-calling generateText is an agent with its chats and tool, without step spans`.

Verified by: [vercel-ai.test.ts](../../sdks/node/test/vercel-ai.test.ts)

## SDK-TS-25 — Avoid duplicate agent spans around AI SDK calls

When a manual agent encloses the same AI SDK operation, route children to that agent. Keep an inner
model call made by a tool under that tool even when the framework supplies no active parent.

See the test `inside struct.agent the AI SDK's agent span is a twin: children nest under the manual span`.

Verified by: [vercel-ai.test.ts](../../sdks/node/test/vercel-ai.test.ts)

## SDK-TS-26 — Vercel AI SDK content follows the capture mode

Apply the selected capture mode to AI SDK messages, system instructions and tool content. Enforce
field limits before exporting the selected representation.

See the test `message, system and tool content is cut to Struct's field limits on every span`.

Verified by: [vercel-ai.test.ts](../../sdks/node/test/vercel-ai.test.ts)

## SDK-TS-27 — Vercel AI SDK telemetry faults stay out of the call

Contain telemetry write and completion failures inside the tracer facade. A throwing attribute
writer must leave the model result unchanged and allow the application to complete.

See the test `the facade contains span faults itself, whatever the AI SDK catches`.

Verified by: [vercel-ai.test.ts](../../sdks/node/test/vercel-ai.test.ts)

## SDK-TS-28 — A failed span carries the error's text only with span content on

Keep error text off failed spans in `None` and `EventOnly`. Retain the failure signal. Error
messages can contain the original prompt.

See the test `the provider integrations' helper follows the same gate`.

Verified by: [error-text-on-spans.test.ts](../../sdks/node/test/error-text-on-spans.test.ts)

## SDK-TS-29 — Retry silent export attempts within the export budget

Retry a silent connection or refused attempt within the 10-second export budget. Limit connected
inactivity to three seconds or the remaining budget. Incoming data restarts the inactivity timer, so
a trickling response can last longer. Respect Retry-After on retryable responses.

See the test `an export that never gets an answer tries three times and ends within 10 s`.

Verified by: [export-retry.test.ts](../../sdks/node/test/export-retry.test.ts)

## SDK-TS-30 — The resource names the runtime, its version, the host and the OS

Include runtime name, version and description, host name and architecture, and operating system type
in the resource so deployments can distinguish runtime differences.

For the private resource, resolve each option once at initialization. Explicit values win,
including an empty service or environment that prevents polling. Use nonblank identity fields
from OpenTelemetry's environment detector next: `OTEL_SERVICE_NAME` takes precedence over
`service.name` in `OTEL_RESOURCE_ATTRIBUTES`. Read `service.version` and both environment
aliases from that list. Fall back to `default-agent`, `0.0.0` and `development`.

Write both environment keys. Explicit environment sets both; otherwise fill missing aliases
without overwriting conflicting labels. Use `deployment.environment.name` for the configuration
and artifact requests. Keep private spans, logs, health and compact batches on this identity.
Do not try another pair after denial. The combined preload still checks for a configured
pair before initialization and passes the selected environment explicitly.

See the test `keeps private identity and health on the requested scope after a denial`.

Verified by: [private-identity.test.ts](../../sdks/node/test/private-identity.test.ts)

See the test `names Node, its version, the host and the OS with OpenTelemetry's values`.

Verified by: [resource.test.ts](../../sdks/node/test/resource.test.ts)

## SDK-TS-31 — Independent exporter destinations and headers

Resolve explicit endpoint and ingest key options before Struct environment settings. Keep these
requests independent of unrelated OTLP exporter headers and endpoints to avoid sending data to
another destination.

The private identity fallback does not copy unrelated resource labels or supply overrides
to factories on application providers. Only explicit identity options may override the
application’s resource on Struct's exported copy.

See the test `does not bind inferred identity to a factory on the application provider`.

Verified by: [private-identity.test.ts](../../sdks/node/test/private-identity.test.ts)

See the test `fall back to STRUCT_INGEST_KEY and STRUCT_INGEST_URL, and options win over them`.

Verified by: [otel-factories.test.ts](../../sdks/node/test/otel-factories.test.ts)

## SDK-TS-32 — Factory batching and attempt limits

Batch spans and logs with a queue of 10,000, a maximum batch of 100 and a 1,000 ms interval.
At `struct.shutdown()`, send what `struct.init()` still holds ten requests at a time. Put as many
batches in a request as fit in 100 KiB, and double that size after each answer within a second, up
to 1 MiB. Send a larger batch alone. A backlog then takes a few round trips instead of one for
every 100 records. Starting at 100 KiB can reduce timeouts on slower connections; very slow uploads
may still trigger retries and outlast the app's stop deadline.
For each attempt, set the connected socket's inactivity timeout to the smaller of three seconds
and the remaining export budget. Incoming data restarts the timer, so the attempt can last longer.

See the test `each signal's first attempt gives up after 3 s, and the next one delivers it`.

Verified by: [otel-factories.test.ts](../../sdks/node/test/otel-factories.test.ts)

Verified by: [final-send.test.ts](../../sdks/node/test/final-send.test.ts)

Verified by: [attempt timeouts](../../sdks/node/src/export-attempts.ts)

## SDK-TS-33 — The metric reader sends counters and histograms as delta, every 60 s

Export every 60 seconds or on flush with a 30-second timeout. Counters and histograms use delta
temporality. Gauges and up-down counters use cumulative values. An invalid or empty allowlist sends
nothing and never filters sibling readers.

The published SDK bundles the metric protobuf serializer and exporter base in
`otel-bindings.cjs` for both module formats. The metric reader loads the installed
OpenTelemetry metrics SDK on demand. The register preload creates its reader during
startup without loading the full exporter and transformer packages.

See the tests `send counters and histograms as delta, up-down counters as cumulative`
and `defers the %s SDK metric dependencies until the metric reader is called`.

Verified by: [register.test.ts](../../sdks/node/test/register.test.ts)

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

Verified by: [otel-factories.test.ts](../../sdks/node/test/otel-factories.test.ts)

## SDK-TS-34 — The factories register nothing global, add no exit hook and never throw into the app's setup

Factories register no globals or process listeners. Invalid setup yields inert components,
preserving the host’s own provider setup.

See the test `register no global provider, context manager or propagator, and add no process hooks`.

Verified by: [otel-factories.test.ts](../../sdks/node/test/otel-factories.test.ts)

## SDK-TS-35 — Bounded factory flush and shutdown

Limit each ordinary factory flush and shutdown wait to 30 seconds, including unresolved resource
attributes. Bound pending items at 10,000. A timed-out wait can leave work running. Preserve an
explicit metric reader timeout’s rejection semantics.

See the test `that never settles: flush and shutdown end within the budget, and nothing sends after shutdown`.

Verified by: [async-resource.test.ts](../../sdks/node/test/otel-hosts/async-resource.test.ts)

## SDK-TS-36 — Both CommonJS require() and ESM import() copies of model libraries are instrumented

Instrument both CommonJS and ESM copies on supported Node versions. A mixed application must produce
one span per operation even if a module loaded before initialization.

See the test `gets one chat span per OpenAI, Anthropic and LangChain call through require() and import(), and unpatch restores both copies`.

Verified by: [cjs-consumer.test.ts](../../sdks/node/test/cjs-consumer.test.ts)

## SDK-TS-62 — On the app's providers, Struct's spans and events go only where the app sends them

Respect each supplied tracer, logger and meter provider independently. Send matching telemetry
through the host’s configured destinations. Never flush or shut down a borrowed provider.
Without a supplied tracer provider, keep Struct's private spans at Struct even if
another tracer replaces the installed OpenTelemetry provider.

See the test `sends the agent, tool and chat spans through the app's provider only, to every destination it has`.

Verified by: [shared-init.test.ts](../../sdks/node/test/otel-hosts/shared-init.test.ts)

Verified by: [dd-trace-provider.test.ts](../../sdks/node/test/otel-vendors/dd-trace-provider.test.ts)

## SDK-TS-67 — The app's tracers record nothing for Struct's own requests

Exclude the SDK’s own HTTP traffic from host tracing and header injection, including when dd-trace
loads first. Tracing the export request would generate additional work for the next export.

See the test `gives Datadog the same spans as without Struct, and Struct's requests no span and no trace headers`.

Verified by: [dd-trace-own-requests.test.ts](../../sdks/node/test/otel-vendors/dd-trace-own-requests.test.ts)

## SDK-TS-68 — Struct's preload records nothing for dd-trace's own requests

In the plain Node preload, suppress HTTP and fetch instrumentation for dd-trace’s own requests. Do
this in either startup order while retaining ordinary application spans.

See the test `skips node:http and fetch requests in the store, in both startup forms and load orders, and keeps the rest`.

Verified by: [dd-trace-agent-requests.test.ts](../../sdks/node/test/otel-vendors/dd-trace-agent-requests.test.ts)

## SDK-TS-73 — AI-library auto-instrumentation is lazy and supports option and environment opt-out

On Node versions with synchronous module hooks, leave unused AI peers unloaded. Enable supported
integrations by default while honoring explicit options and environment opt-outs.

See the test `enables all AI integrations by default`.

Verified by: [lazy-instrumentation.test.ts](../../sdks/node/test/lazy-instrumentation.test.ts)

## SDK-TS-80 — Count a direct model call once when another library records it too

Anthropic's package, OpenTelemetry's OpenAI instrumentation and an application's own code can
record model calls too. When Struct records the same call, send Struct both records, each when it ends.
Normally only Struct's keeps the operation, provider, models and supported token counts. Under
`gen_ai.usage.` those counts are `input_tokens`, `output_tokens`, `cache_read.input_tokens`,
`cache_creation.input_tokens` (also called `cache_write.input_tokens`) and `reasoning.output_tokens`.
Leave other attributes, including `gen_ai.usage.cost` and other custom numbers, on the record that
reported them. Don't calculate prices. Struct's record also gets the tokens and the model that only
the other one has by then, and the kind of a failure that the application couldn't see, but not its
text (SDK-TS-28). Other exporters get every record unchanged.

The other record repeats Struct's when it started during the call, or was open right around it, and
names the same model. Leave it as it is when Struct doesn't record the call, when the workspace that
gets it doesn't get Struct's, and when Struct can't tell, such as with another record in between.
A request in a stream listener is separate even if it names the same model.

Take the higher count for each token category on repeated reports of a response. Add counts only
for distinct nonempty `gen_ai.response.id` values. Compare that total with reports without an ID,
taking the higher count, not their sum. This can miss retries whose answers have no distinct IDs.
See `takes the higher counts for repeated reports: %s`.

If Struct's record has no tokens and the answer is still coming, count the other record instead.
For example, leave `.asResponse()` unread and let a matching enclosing record report usage later.
An earlier flush can show a span without a counted call. Closing one destination sends its pending
record and releases it there without closing the others.
After a failure the other record may never end, so Struct's counts immediately, even without tokens.
Never hold a record back. A call can go uncounted if the application is killed between the ends of its
two records. A record that has to count and whose end Struct doesn't get goes out once the application
has let go of it, or at shutdown. The application's own span processors may hide something in it, so
send only what it counts by and its times. If one of them holds Struct's record back until the other has
counted, Struct's goes without the labels.

See the tests `counts once: %s`, `keeps prices on the app's record when it ends %s`,
`keeps the other record as it is when %s`,
`keeps Anthropic's only record of a listener request to the same model` and
`counts once and sends nothing that the app hides, when its own processor %s`.

Verified by: [counted-once.test.ts](../../sdks/node/test/integrations/counted-once.test.ts)

See the test `counts a model call once when another library's record goes through the preload`.

Verified by: [register.test.ts](../../sdks/node/test/register.test.ts)

## SDK-TS-82 — A Vercel AI SDK call the app drops ends when its answer started

The AI SDK reports the end of a streamed call only if the app reads the answer to the end or aborts
it. An app can also just stop reading, because the visitor has left, for example. The AI SDK keeps
the functions it reports with for as long as it can still report something. Once Node has cleared
them, nothing can go on with the call, so end the spans that are still open.

Give them the time when the AI SDK last reported something. It doesn't report the pieces of an
answer, so that is usually when the answer started. Leave the status unset, because leaving early is
not an error. Such a model call has no token counts, because the AI SDK reports those at its end.
Never end a call that is still going, however slowly the app reads it.

The AI SDK can give several calls the same ID. All runs of its `WorkflowAgent` in a process have one,
for example. So tie what is watched to one call, not to an ID: clearing an earlier call's functions
must not end a later call. If calls with the same ID overlap, the AI SDK itself mixes up their
reports. Then record what it reports, and end the calls it loses like dropped ones.

Node clears memory when it needs to, so Struct gets such a call later than it ended. If the process
stops first, Struct doesn't get it.

When a provider reports an error in the middle of an answer, the AI SDK can end the agent and leave
its model call open. End that model call too, as failed if the agent has failed.

See the tests `is recorded when the app`, `isn't taken for a dropped one` and
`isn't taken for an earlier one with the same ID`.

Verified by: [vercel-dropped-streams.test.ts](../../sdks/node/test/integrations/vercel-dropped-streams.test.ts)
