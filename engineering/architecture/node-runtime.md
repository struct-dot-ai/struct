---
covers:
  - sdks/node/src/global-state.ts
  - sdks/node/src/index.ts
  - sdks/node/src/start.ts
  - sdks/node/src/context.ts
  - sdks/node/src/core.ts
  - sdks/node/src/health-logs.ts
  - sdks/node/src/exporters.ts
  - sdks/node/src/integrations/**
  - sdks/node/src/observations/runtime/**
  - sdks/node/src/observations/transform/**
  - sdks/node/src/observations/load*.ts
  - sdks/node/src/observations/transform-thread*.ts
  - sdks/node/src/observations/worker-threads.ts
  - sdks/node/src/otel-factories.ts
  - sdks/node/src/otel-bindings.cjs
  - sdks/node/src/private-trace.cjs
  - sdks/node/scripts/bundle-otlp-serializers.mjs
  - sdks/node/scripts/dev.mjs
  - sdks/node/package.json
---

# Node.js runtime ownership and publication

CommonJS and ESM can load different copies of the SDK into one process. Guard ownership, installation and cleanup must remain coherent across those copies and across asynchronous calls.

## NODE-BUILD-1 — Keep metric bindings consistent across module formats

Bundle the metric protobuf serializer and exporter base for both module formats.
Load the metrics SDK on demand. The installed OpenTelemetry API, core, metrics SDK
and transport remain external so the host and SDK use the same runtime dependencies.

Bundle the private trace provider separately from the metric bindings. A tracer can
replace a provider constructor at module load without registering a global provider.
Keep the OpenTelemetry API external so the private provider sees the app's context.

On POSIX, the development wrapper watches the serializers, metric bindings and
private provider in each module format. When the compiler replaces an output, run
the bundler synchronously to restore all six files. A bundling failure must stop the compiler
and exit with an error. Stopping the wrapper must also stop the compiler.

Verified by: [development rebuild and shutdown probe](../../sdks/node/scripts/dev-smoke.mjs)

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

## NODE-RUNTIME-1 — Share state across entry points

Coordinate SDK copies through a shared symbol. Preserve the separate guard runtime and load-hook
symbols because independently packaged transforms may already refer to them.

See the test `preserves external cross-bundle Observations runtime and load-hook symbols`.

Verified by: [global-state.test.ts](../../sdks/node/test/global-state.test.ts)

## NODE-RUNTIME-2 — Contain hostile global access

Treat access to shared state as fallible. A frozen global or a throwing property must not throw into
an application call. Never trust a failed write as proof of ownership.

See the test `isolates frozen globalThis, frozen shared state, and throwing contextStorage getter across built ESM and CJS packages`.

Verified by: [global-state.test.ts](../../sdks/node/test/global-state.test.ts)

## NODE-RUNTIME-3 — Keep borrowed providers outside shutdown

When a host supplies a tracer provider, let its processors route spans. Keep the host provider
usable after SDK shutdown. Closing it could discard unrelated telemetry still buffered by the host.

See the test `never flushes or shuts down the app's provider, and keeps working after the app's shutdown`.

Verified by: [shared-init.test.ts](../../sdks/node/test/otel-hosts/shared-init.test.ts)

## NODE-RUNTIME-4 — Publish verified packages atomically

Continue using the previous eligible bindings while preparing a full update. Switch only after
verification and staging succeed. A half-published plan could attach a new schema to an old
operation.

See the test `keeps serving the previous bindings until the verified full package publishes`.

Verified by: [install-staging.test.ts](../../sdks/node/test/observations/install-staging.test.ts)

## NODE-RUNTIME-5 — Recheck registration before commit

Invalidate prepared work after a registration change or stop. Even a valid package cannot authorize
publication against a different set of operations.

See the test `does not publish a plan prepared before a registration or a stop fence`.

Verified by: [install-staging.test.ts](../../sdks/node/test/observations/install-staging.test.ts)

## NODE-RUNTIME-6 — Charge stale work until it finishes

Keep the reservation for an outstanding decompression even if a replacement supersedes its result.
Let the replacement retry once capacity returns without publishing stale work.

See the test `keeps the old inflate reserved until it completes and lets a replacement retry without stale publication`.

Verified by: [install-staging.test.ts](../../sdks/node/test/observations/install-staging.test.ts)

## NODE-RUNTIME-7 — Bound asynchronous reactions across restarts

A pending promise can outlast a runtime. Keep reaction accounting bounded through stop and re-enable
cycles. A fresh owner must not start with an unlimited supply of outstanding callbacks.

See the test `levels off at the cap across stop and re-enable cycles`.

Verified by: [runtime-reactions.test.ts](../../sdks/node/test/observations/runtime-reactions.test.ts)

## NODE-RUNTIME-8 — Isolate retired calls

An old completion arriving after runtime restart must never trigger a read of the retired result.
Otherwise a new binding could capture a value produced before its authorization.

See the test `does not read the retired result when the old call finishes across a runtime restart`.

Verified by: [held-metric.test.ts](../../sdks/node/test/observations/held-metric.test.ts)

## NODE-RUNTIME-9 — Commit paired outputs by phase

Credit an admitted start measurement exactly once even if capture is disabled before the terminal
phase. Keep storage for paired calls independent and avoid allocating it for return-only bindings.

See the test `credits a paired start measurement before its ending, exactly once even across disable`.

Verified by: [paired-outputs.test.ts](../../sdks/node/test/observations/paired-outputs.test.ts)

## NODE-RUNTIME-10 — Roll back failed encoding

When an event cannot fit in the batch, reclaim any definition and trace slots reserved for it. Later
records must see the same table state they would have seen without that event.

See the test `rolls back the trace and definition slots of an event that cannot be written`.

Verified by: [codec-event-ids.test.ts](../../sdks/node/test/observations/codec-event-ids.test.ts)

## NODE-RUNTIME-11 — Share the combined startup owner across module formats

When the combined preload runs first, ESM and CommonJS imports of the same SDK version
must reach the same instance. Register one poller and drain both telemetry pipelines
within a shared two-second budget on natural exit. Cancel retries in the module format
that created each transport. Keep ordinary imports and explicit constructors independent.

See the tests `shares one preload SDK and stops polling on application shutdown in %s`
and `drains preload-owned spans at natural exit with $response ingest`.

Verified by: [register.test.ts](../../sdks/node/test/register.test.ts)

## NODE-RUNTIME-12 — Share memory with worker threads without locks

A worker thread of the app can be terminated between any two instructions. So neither it nor the main
thread ever locks the memory they share, or waits for the other to use it. Nothing captures in a
worker yet.

Reserve the memory once, on the main thread, and pass it on through Node's environment data, under a
key that names the SDK version: two versions in one app must not read each other's.

Give each worker one block. It alone writes messages and counts there, and publishes a message by
moving the end once all its bytes are in place. The main thread alone reads them, sets guard slots,
and frees a block only once its worker has ended. Two workers never write to the same place, except
for numbers they add to atomically.

A worker's own workers end with it, and then no thread is left that would say so. So a block names the
thread that started its owner. The worker writes both names in one step, as it can be terminated right
after it took the block.

Publish configuration beside the last one, which a worker may still be reading, and number it. What a
worker copied or looked up counts only if no later publication had begun to replace it. Otherwise the
worker looks again. Then set the guard slots of every worker. A guard that finds nothing to do clears
its slot and checks the number again, so no change is missed. In the same way, the main thread first
asks to be woken by a worker's call and then looks for messages. Every call notifies it, as the first
one may come from a worker that is terminated before it does.

After a successful poll, share its time by both clocks in full. A worker may look only weeks later. It
checks that time as it takes it over, and goes by its own readings from then on (SDK-TS-53). Raise the
poll number before writing the two times and again afterwards. A worker takes them over only when the
number is even, and still the same once it has read both. Otherwise it leaves them to its next call. So
no poll is taken over twice, which could start configuration again that had expired since.

A worker that can't take new configuration, say because the app is out of stack, captures nothing until
the next poll and then tries again. What it captured until then may be what was just turned off.

A worker tells the main thread which functions it loaded, as far as half of its room for messages goes.
A function that is called goes first, with its part of the file. The main thread needs that to take in
what the function measures, and a worker with a short job may never call another one.

A worker adds up metrics in one of its block's two tables. To read one, the main thread first names
the other. The worker marks that it is adding before it looks which table is named, so the main
thread sees that mark, or nothing changes any more in the table it reads. If the worker stopped in
the middle of adding, read that table another time. The same if it has a metric that the main thread
doesn't know yet, as long as the worker has functions left to tell of and the app isn't stopping. Look
for that only after naming the other table: until then, the worker can load another function and
measure there. Write all numbers of a series in one copy: a worker can't be terminated halfway through
that.

At a limit, refuse at once and count what is lost:

- Up to 256 workers have a block. One that finds none captures nothing and adds itself to the count of
  workers that can't. A block is free again once its worker has ended and the main thread has read what
  it left.
- Each worker has 256 KiB for messages. It drops a message that doesn't fit and counts it in its
  block. Reading makes room again. A count nobody takes for hours stops at about a billion.
- The main thread's limits on open calls, and on the pairs, start values and spans they hold, count
  only its own. All workers together get half of each on top, so all threads hold at most one and a
  half times a limit. A worker that wants more first writes what it wants to hold and then adds up all
  blocks. If that is more than the workers' half, it takes its part back and counts the call as
  refused. Workers that do this at the same moment never hold more than their half, but at the limit
  two may both be refused. One that wants less writes that and is done: another one may already have
  got the rest.
- Configuration that doesn't fit its memory stops capture in every worker and adds one to the count of
  workers that can't. The next one that fits starts it again.

See the tests `keeps every whole message of a worker terminated while it writes, and counts those with
no room`, `gives every worker empty blocks of its own when many claim at once, also those ended workers
had`, `hands a worker whole publications only, however often the main thread replaces them`,
`frees the blocks of a terminated worker and of those it had started`,
`never lets workers together hold more than half of a limit, wherever another one comes in between`,
`lets a worker hold less at once, and never takes back what another one got meanwhile`,
`lets configuration go stale in a worker when it does on the main thread, by either clock`,
`takes each poll over once and whole, wherever the next comes in between, so none starts expired
configuration again`, `misses no call of a worker, when the main thread first asks for one and then
looks`, `miss nothing while the worker measures, and are whole when it is terminated`,
`tells the main thread of the function that is called first, though its file has more than there is room
for` and `stops capturing when it can't take new Observations, and tries again after the next poll`.

Verified by: [worker-memory.test.ts](../../sdks/node/test/observations/worker-memory.test.ts)

Verified by: [worker-metrics.test.ts](../../sdks/node/test/observations/worker-metrics.test.ts)

Verified by: [worker-capture.test.ts](../../sdks/node/test/observations/worker-capture.test.ts)

## NODE-HEALTH-1 — Retry Observation health independently

Use a private logger only the Observation runtime receives. Do not classify an
application log by its event name or logger name. Use the ordinary Struct log
destination, credentials and resource, but a separate queue and HTTP agent.

Keep up to 512 records and 4 MiB of encoded payload, including the active batch.
Refuse new records over either limit. Group up to 100 records for up to one
second before making them eligible. Each encoded record contributes a repeated
`resource_logs` field to the same OpenTelemetry request. Retry the same bytes,
including the original timestamp, stream, sequence and record ID.

Allow one health request at a time. A batch waiting to retry does not occupy
the sender. Alternate between ready new batches and ready retries when both
are waiting. A full batch or flush can expedite new records but not a retry.
A new condition can arrive before an older
recovery, so compare process sequence within each stream and condition, not
arrival time.

Each health batch has up to 60 seconds from its first attempt. Limit each HTTP
request to three seconds or the time remaining, whichever is shorter. Retry
transport failures and HTTP 429, 502, 503 and 504 with randomized increasing
delays. Respect the batch's `Retry-After`, even across flushes. Give up if
there is no room for that wait and a final attempt. Ordinary log exports keep
their ten-second budget. Background retries must not hold the process open.
Shutdown closes the sender within the existing deadline.

Verified by: [health-logs.test.ts](../../sdks/node/test/health-logs.test.ts)
