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

## TS-APP-6 — Outside Vercel Struct flushes when the web server closes, and a faulty request context never reaches the app

Outside Vercel skip per-request flushing. Instead, wrap `close()` on Node's `http.Server` once per
process. Send what Struct holds when a server starts to close, and again before its `close()`
callback runs, waiting at most two seconds. Node's own `close` event is unchanged: it fires before
that second send. Add no signal listener, and keep the app's exit code and the order of its stop.
Missing or throwing request context must leave application behavior unchanged.

If `globalThis` was frozen before the SDK loaded, leave `close()` alone and send nothing at the
stop. The SDK's ESM and CommonJS builds can't share state there, so each would wrap it. The guide
doesn't mention this: on every release line `withStruct` supports, Next.js itself can't serve a
request with `globalThis` frozen that early.

See the test `does nothing outside Vercel, and a faulty request context never reaches the app`.

See the test `sends what Struct holds as the server starts to close, and again before it reports that it has closed`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

See the test `%s sends the last requests' data, then exits as it does without Struct`.

Verified by: [stop.test.ts](../../sdks/node/test/next-versions/stop.test.ts)

See the test `leaves http.Server's close() alone when a frozen globalThis keeps the built ESM and CJS packages from sharing state`.

Verified by: [global-state.test.ts](../../sdks/node/test/global-state.test.ts)

## TS-APP-7 — Only explicit plain Node startup can configure global OpenTelemetry

Only the plain Node register preload, used directly or through the explicit start entry,
can install global OpenTelemetry components in a fresh process. Respect an existing owner. Ordinary imports, factories, flush and initialization leave
globals alone.

See the test `registers no global provider, context manager or propagator`.

Verified by: [flush.test.ts](../../sdks/node/test/flush.test.ts)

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
