---
covers:
  - sdks/node/src/next.ts
  - sdks/node/src/start.ts
  - sdks/node/src/register*.ts
  - sdks/node/src/register*.cts
  - sdks/node/src/flush.ts
  - sdks/node/src/core.ts
  - sdks/node/src/otel-factories.ts
---

# Node.js startup, Next.js and request flushing

A request may end before a background export runs. The Next.js integration gives that work a bounded chance to finish without taking ownership of the application’s telemetry providers.

## TS-APP-1 — Preserve existing Next.js externals

Append missing SDK, OpenAI, Anthropic and LangChain packages after existing externals. Skip packages
the app asks Next.js to transpile or optimize. Merge the flush marker without mutating the input and
make a second application idempotent.

See the test `adds the SDK and the AI libraries Struct patches to serverExternalPackages, and the flush marker to env`.

Verified by: [next.test.ts](../../sdks/node/test/next.test.ts)

## TS-APP-2 — withStruct never throws into the build

On unusable configuration, return it unchanged and attempt one diagnostic even if logging fails.
Preserve the arguments, resolved value and original failures of an application config function.

See the test `returns input it can't use unchanged, with a diagnostic, and never throws`.

Verified by: [next.test.ts](../../sdks/node/test/next.test.ts)

## TS-APP-3 — A flush calls forceFlush only on Struct's components

Flush only Struct’s own components. Forcing an entire borrowed provider to flush would also trigger
unrelated exporters.

See the test `calls forceFlush only on Struct's components, never the app's providers, never shutdown`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

## TS-APP-4 — A flush stops waiting at its deadline, keeps queued records and never rejects

Default to 2,000 ms for missing, negative or non-finite timeouts. Resolve even on component failure.
Stop waiting at the deadline and keep unclaimed records queued. Completion of the wait cannot
establish delivery.

See the test `stops waiting at its timeout and flushes the same component again next time`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

## TS-APP-5 — With withStruct's marker, Struct schedules one flush per request on Vercel through waitUntil

With the Next.js marker on Vercel, schedule one flush per request through the request lifetime
mechanism. Multiple spans in a request should share that work.

See the test `schedules nothing until withStruct's marker is handed over`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

## TS-APP-6 — Outside Vercel the per-request flush does nothing, and a faulty request context never reaches the app

Outside Vercel skip per-request flushing. Missing or throwing request context must leave application
behavior unchanged.

See the test `does nothing outside Vercel, and a faulty request context never reaches the app`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

## TS-APP-7 — Only explicit plain Node startup can configure global OpenTelemetry

Only the plain Node register preload, used directly or through the explicit start entry,
can install global OpenTelemetry components in a fresh process. Respect an existing owner. Ordinary imports, factories, flush and initialization leave
OpenTelemetry globals alone.

Both preloads leave the console alone by default. With `STRUCT_CONSOLE_CAPTURE=true`,
send a separate record through the preload's log pipeline for each call to `console.log`,
`info`, `warn`, `error` or `debug`. Keep the original terminal call intact. Record time,
severity, method and active trace context. Copy only a primitive string first argument
of at most 1,024 UTF-16 code units. Use an omission marker for longer strings and no
body for other types. Do not format the arguments again.

Install one set of hooks across module formats. An explicit opted-in app logger takes
over future calls. When two app loggers compete, stop capture and prevent a private
fallback while either app opt-in remains. See the [console guide](../../sdks/node/README.md).

Established export sockets alone, SDK export timers and retry waits must not delay
natural exit. The best-effort drain starts at Node's `beforeExit` event, not at the last
application call. It ends after two seconds if Struct doesn't answer. While Struct answers, it goes
on as [SDK-TS-18](typescript-sdk.md#sdk-ts-18--shutdown-returns-within-its-timeout) describes, and
the time `struct.shutdown()` took counts towards the nine seconds. Name lookup, establishing connections and unfinished
operating-system writes may delay that event. Do not shorten the retry budget for a
running app or change the lifetime of its connections, timers or metric callbacks.

See the test `registers no global provider, context manager or propagator`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

Verified by: [register.test.ts](../../sdks/node/test/register.test.ts)

Verified by: [console-logs.test.ts](../../sdks/node/test/console-logs.test.ts)

Verified by: [preload-agent.test.ts](../../sdks/node/test/preload-agent.test.ts)

## TS-APP-8 — At the end of a Vercel request, a flush of Struct's span processor waits at most 2 s

Limit the marked request’s span processor flush to two seconds even if the receiver stays silent. A
stalled export must not keep the request alive indefinitely.

See the test `waits at most 2 s with withStruct's marker on and ingest never answering; outside a request it waits for the export; the held spans still export once ingest answers`.

Verified by: [otel-factories-flush.test.ts](../../sdks/node/test/otel-factories-flush.test.ts)

## NODE-START-1 — Start a fresh Node service with one explicit preload

For [unbundled Node](../../sdks/node/README.md), `@struct-ai/sdk/start` runs the conventional
register preload. Only after successful registration with a service and environment does it
install the load-time Observation hook and call `struct.init()`. Use the same scope for
telemetry and polling. Keep existing opt-outs. Missing scope settings leave conventional
telemetry running with a warning. Warn when custom ingest lacks an API URL or an unsigned key
prevents polling. Skip that warning for an explicit Observation opt-out. Keep individual
preloads for custom initialization.

See the test `prepares targets and polls the same scope as conventional telemetry with %j`.

Verified by: [register.test.ts](../../sdks/node/test/register.test.ts)
