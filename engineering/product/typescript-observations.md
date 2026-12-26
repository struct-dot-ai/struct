---
covers:
  - sdks/node/src/bin/struct-sdk.ts
  - docs/observability/instrumentation/typescript.mdx
  - sdks/node/src/observations/**
  - sdks/node/src/core.ts
  - sdks/node/src/global-state.ts
  - sdks/node/package.json
  - sdks/node/scripts/observations-*/**
---

# Node.js Observation guards and runtime

Guard installation and capture authorization are separate. A file can contain inert guards before runtime startup and after capture stops. The production runtime uses a JavaScript core.

## SDK-TS-40 — The guard loader guards named first-party functions

Guard eligible first-party declarations, named function or arrow bindings and class methods.
Identify each by lexical path so similarly named operations can be distinguished.
Large modules can store guard metadata compactly in the generated code. Both immediate and
deferred registration must receive the same ordered sites and individual parameter arrays.

See the tests `names every eligible function by its lexical path`, `keeps the emitted code small for many eligible functions`
and `expands mixed sites before lazy CommonJS registration without calling module bindings`.

Verified by: [transform.test.ts](../../sdks/node/test/observations/transform.test.ts)

## SDK-TS-41 — Files the guard can't safely change pass through unchanged, with a reason

Preserve source and source map when transforming a file would be unsafe. For example, a workflow
module must remain deterministic. Record a reason for the skipped transformation.

See the test `sees a workflow load inside an enum initializer, which runs at load time`.

Verified by: [transform.test.ts](../../sdks/node/test/observations/transform.test.ts)

## SDK-TS-42 — A function the guard can't wrap safely stays unguarded and is reported

If two functions share one symbol, guard neither and report ambiguity. A guess could bind a capture
to the wrong operation.

See the test `guards neither function when two share a symbol`.

Verified by: [transform.test.ts](../../sdks/node/test/observations/transform.test.ts)

## SDK-TS-43 — A guarded call behaves as written and reports exactly one ending

Preserve function identity, parameters, receiver and control flow. Evaluate a return expression once
and report the final outcome once, including when a finally block replaces an earlier return.

See the test `runs every guarded form and reports one ending each`.

Verified by: [transform.test.ts](../../sdks/node/test/observations/transform.test.ts)

## SDK-TS-44 — Include and exclude globs narrow which files get guards

A nonempty include list narrows eligibility and an exclusion always wins. Match project-relative
paths or package-based module IDs. Watch checked manifests even for skipped files so renames
invalidate the decision.

See the test `watches the manifests of a file a glob filters out, since a rename can change that`.

Verified by: [webpack-loader.test.ts](../../sdks/node/test/observations/webpack-loader.test.ts)

## SDK-TS-45 — Transform failures go to a bounded per-process list

Retain a bounded list of transform failures per process and count dropped diagnostics. Intentional
skips must leave capacity for genuine failures.

See the test `keeps at most the limit and counts the rest as dropped`.

Verified by: [webpack-loader.test.ts](../../sdks/node/test/observations/webpack-loader.test.ts)

## SDK-TS-46 — The loader runs only on the Node server compilation

Apply loader rules only to Node compilations. Keep client and Edge bundles free of the runtime and
place the specific rules before broader application rules.

See the test `webpack rule for %j`.

Verified by: [webpack-loader.test.ts](../../sdks/node/test/observations/webpack-loader.test.ts)

## SDK-TS-47 — A module loaded before the runtime registers without keeping itself alive

Store weak registrations for guarded modules loaded before runtime startup. Activation can discover
live modules without pinning an abandoned module and everything its closures retain.

See the test `registers a module evaluated before any runtime in a lazy registry`.

Verified by: [transform.test.ts](../../sdks/node/test/observations/transform.test.ts)

## SDK-TS-48 — The load-time entry installs one load hook, only on Node 22.22.3+, 24.13.1+ and 26

Install a load hook once on Node 22 from 22.22.3, Node 24 from 24.13.1, or Node 26. Respect the off
switch. If shared status cannot safely record installation, skip it. Loading the hook starts no
providers or network traffic.

See the test `registers one load hook, and only once per process`.

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

## SDK-TS-49 — Guard only strict first-party JavaScript and TypeScript

Respect Node’s actual module format and real paths. Require strict execution for CommonJS. Exclude
dependencies, generated Next.js output, the SDK itself and files already guarded.

See the test `guards first-party ESM, CommonJS and TypeScript, and leaves the rest alone`.

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

## SDK-TS-50 — The guard chains with other hooks and keeps stack positions

Chain existing hooks and preserve stack locations through source maps. A downstream loader must
still observe its normal inputs.

See the test `chains with hooks registered before and after it`.

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

## SDK-TS-51 — Preserve loader errors and original source

Propagate Node loading errors intact. If the hook’s own transformation fails, return the original
file and record the failure. Syntax errors must still be Node’s to report.

See the test `leaves a file with a syntax error to fail exactly as it would without the hook`.

Verified by: [load-hook.test.ts](../../sdks/node/test/observations/load-hook.test.ts)

## SDK-TS-52 — Observations start only with a runtime key, an API to poll and on the main thread

Start on the main thread of supported Node 22 (22.15+), 24 or 26 with a configuration-capable key
and an API URL. Either `observations: false` or `STRUCT_OBSERVATIONS` set to off, false or 0
prevents startup. Require one owner of the guard registry and shared accounting. A custom ingest
endpoint needs an API URL.

Off the main thread, only record. Node passes `--import` and `--require` preloads to worker threads,
so an app's startup can run `struct.init()` again in a logger's or job pool's worker. It starts no
runtime there, sends no health condition and writes at most one debug line, so it cannot make a
working service look unsupported. See
[worker-thread.test.ts](../../sdks/node/test/observations/worker-thread.test.ts), and
[SDK-TS-79](#sdk-ts-79--worker-threads-record-and-the-main-thread-does-everything-else) for what a
worker records.

See the test `honors the off switches and a remote stop`.

Verified by: [runtime.test.ts](../../sdks/node/test/observations/runtime.test.ts)

## SDK-TS-53 — Stale configuration fails closed, including for calls already open

A successful poll, including a 304, renews configuration for 10 seconds. Once either clock shows
more than 10 seconds elapsed or a wall reading moves backward, stop capturing until a poll succeeds.
Discard pending endings from the expired configuration even if a later poll restores it.

The synchronous result-only path checks monotonic time at every exit and wall time every 64th exit.
The one-second tick also checks both clocks. After a wall-clock jump or rollback that monotonic time
doesn't reveal, up to 63 more such calls can capture before detection. Other calls check both clocks
on entry. For an exit less than a second later, the runtime can advance the last wall reading by the
monotonic elapsed time instead of reading the wall clock again.

See the test `stops capturing when configuration goes stale, on either clock or a wall-clock rollback, until a poll succeeds`
and `a call open across expiry and renewal reports nothing for the restored binding`.

See the test `lets at most 63 calls capture after a wall-clock jump the monotonic clock did not see`,
`lets at most 63 calls capture after the wall clock moves back` and
`a stalled monotonic clock is caught by the tick before the 64th call`.

Verified by: [runtime.test.ts](../../sdks/node/test/observations/runtime.test.ts)

Verified by: [freshness.test.ts](../../sdks/node/test/observations/freshness.test.ts)

Verified by: [clock checks](../../sdks/node/src/observations/runtime/freshness.ts)

## SDK-TS-54 — An async ending is read only through built-ins, from a plain native promise

For async completions follow only plain native promises with intact built-ins. Never invoke an
application thenable or getter to inspect a result. Preserve the actual returned value and mark
unsafe reads unavailable.

See the test `works out async endings without running app code or changing what the app sees`.

Verified by: [runtime.test.ts](../../sdks/node/test/observations/runtime.test.ts)

## SDK-TS-55 — Open calls are bounded, and a call outlives no runtime or binding

Admit at most 4,096 open guarded calls on the main thread, and half as many in all worker threads
together, before retaining any values. Neither counts the other's. Excess calls still execute
normally. A stopped runtime or retired binding cannot resume capture from an old call.

See the test `caps the calls open at once, before holding any value; refused calls run as written`.

Verified by: [runtime.test.ts](../../sdks/node/test/observations/runtime.test.ts)

## SDK-TS-56 — Reading a value never runs app code

Read application values through own data properties or saved built-ins. Skip getters, Proxy traps
and coercion hooks. Calling an explicitly configured context reader is separate from reading the
snapshot it returns.

See the test `reads own data properties only: getters, Proxies and private fields are never run`.

Verified by: [runtime-readers.test.ts](../../sdks/node/test/observations/runtime-readers.test.ts)

## SDK-TS-57 — Bounded delivery and process lifetime

Limit delivery to 64 batches and 32 MiB including compression jobs. Start each 60-second budget at
first send. Honor Retry-After across flushes. An awaited flush keeps the process alive only through
completion or its deadline and stop releases outstanding holds.

See the test `never lets an attempt run past the budget`.

Verified by: [runtime-transport.test.ts](../../sdks/node/test/observations/runtime-transport.test.ts)

## SDK-TS-58 — A core that stops withdraws its native identity

After ten JavaScript core faults, in one thread or several, disable capture for the process and
report the failure. Drop the native identity, validator and base artifact from the next configuration
request to force a fresh capability decision.

See the test `ten contained faults in the core turn capture off once, and the client drops its native identity`.

Verified by: [runtime.test.ts](../../sdks/node/test/observations/runtime.test.ts)

## SDK-TS-59 — Health conditions repeat while they last, end once, and stay bounded

Report active conditions every 60 seconds and recovery once. Preserve transitions even if a
condition clears between collections. Bound state at 128 conditions and 256 pending changes and
account for overflow.

See the test `send a condition that clears inside one report interval, then its recovery, in order`.

Verified by: [runtime-health.test.ts](../../sdks/node/test/observations/runtime-health.test.ts)

## SDK-TS-60 — The runtime reaches built-ins only through its primordials

Save built-ins as the runtime loads and access them through the primordials module. Looking them up
again during capture could dispatch into application code.

The memory shared with worker threads is the exception. `worker-memory.ts` and `worker-link.ts` save the
few built-ins they use themselves, so that a worker with nothing to capture can load them alone. The
primordials module would also load `https`, `crypto` and `zlib` there.

See the test `the runtime calls built-ins only through the primordials module`.

Verified by: [primordials.test.ts](../../sdks/node/test/observations/primordials.test.ts)

## SDK-TS-61 — Tampering with built-ins is out of scope

The capture guarantees assume standard built-ins at initialization. A replacement installed before
import can itself become the saved function. Treat saved references as protection against later
replacement only.

See the test `the runtime calls built-ins only through the primordials module`.

Verified by: [primordials.test.ts](../../sdks/node/test/observations/primordials.test.ts)

## SDK-TS-63 — The runtime loads only for an init() that starts it

Load the JavaScript core and transport only for an initialization that starts Observations. A
disabled or ineligible process should incur no runtime module loading.

See the test `an init() that starts no Observations (%s) loads none of the runtime`.

Verified by: [lazy-runtime.test.ts](../../sdks/node/test/observations/lazy-runtime.test.ts)

## SDK-TS-77 — A traced copy of the app still starts Observations

Next.js standalone output and the functions Vercel builds hold only the files a tracer can follow
from the app's code. Keep every runtime module reachable through a literal `import`, `import()` or
`require`. The tracer that webpack builds use in Next.js 15.0 to 16.2 does not follow
`createRequire()`, which the ESM build uses to load the runtime. `load.ts` therefore also names
`start.js`, and what only worker threads load, in an `import()` it never calls.

See the test `a traced copy of the %s build starts Observations`.

Verified by: [traced-runtime.test.ts](../../sdks/node/test/observations/traced-runtime.test.ts)

## SDK-TS-64 — An explicit reader selects the Observation host context

Use active OpenTelemetry context by default. A configured reader is authoritative. Missing,
malformed or throwing results provide no host context. Preserve explicit Observation parents.

See the test `treats a missing, bad or throwing configured reader as no host context and preserves explicit SIL parents`.

Verified by: [trace-context.test.ts](../../sdks/node/test/observations/trace-context.test.ts)

## SDK-TS-65 — Node v1 Observation spans correlate without activation

Read a valid current host parent at span start or start a root. Never activate the captured span.
Nested independent Observations remain siblings under the same request.

See the test `keeps nested async Observations as siblings under their own request span`.

Verified by: [trace-context.test.ts](../../sdks/node/test/observations/trace-context.test.ts)

## SDK-TS-66 — Node can mask emitted Observation attributes at startup

Snapshot up to 32 startup patterns of at most 128 characters each. Match whole attribute keys
case-insensitively with literal dots and wildcard `*` and `?`. Mask before grouping metric labels so
distinct hidden values cannot split visible series.

See the test `merges metric series across distinct masked label values and ignores unreadable masked fields`.

Verified by: [redaction.test.ts](../../sdks/node/test/observations/redaction.test.ts)

## SDK-TS-69 — The esbuild plugin guards only Node builds whose output runs strict, exactly as the loader does

Enable the esbuild transformation only for eligible strict Node output. Use the same guard
identities and semantics as the load hook for the same source.

See the test `produces exactly what the Next.js loader and the load hook produce for the same source`.

Verified by: [esbuild-plugin.test.ts](../../sdks/node/test/observations/esbuild-plugin.test.ts)

## SDK-TS-70 — Compiled SDK guard transforms are idempotent

For compiled first-party JavaScript, apply the same guards as the load hook once per real file.
Preserve source positions and skip marked output so rebuilding cannot double the callbacks.

See the test `changes nothing when run again`.

Verified by: [post-build.test.ts](../../sdks/node/test/observations/post-build.test.ts)

## SDK-TS-71 — Vite and Rollup guard eligible Node builds

Restrict Vite and Rollup guards to eligible strict Node builds. The resulting operations and guards
must agree with other supported loading paths.

See the test `produces exactly what the Next.js loader and the load hook produce for the same source`.

Verified by: [vite-plugin.test.ts](../../sdks/node/test/observations/vite-plugin.test.ts)

## SDK-TS-72 — The load hook runs the transform in a short-lived worker thread, with the same results

On supported Node 24 and 26 use a short-lived worker for the load-time transform. Match in-thread
output and diagnostics so moving work off the application thread cannot change which operations
bind.

See the test `returns the same output and diagnostics as this thread, for every module`.

Verified by: [transform-thread.test.ts](../../sdks/node/test/observations/transform-thread.test.ts)

## SDK-TS-74 — Observations poll interval is configurable with lower-bound and timer-overflow clamps

Prefer `observationPollIntervalMs`, then `STRUCT_OBSERVATIONS_POLL_INTERVAL_MS`, then 2,000 ms.
Clamp positive values to at least 500 ms. Invalid values use the default directly. Apply ±20% jitter
and cap delays at 2,147,483,647 ms to avoid timer overflow. The 10-second freshness window stays
fixed. With a longer polling interval, capture can pause between successful polls.

See the test `wires observationPollIntervalMs and STRUCT_OBSERVATIONS_POLL_INTERVAL_MS into ConfigClient`.

Verified by: [poll-interval.test.ts](../../sdks/node/test/observations/poll-interval.test.ts)

## SDK-TS-76 — Full batches go without waiting for the tick, and every lost record is counted and shown

Send a batch once 512 events and spans wait, or 2 MiB of them. The one-second tick sends the rest.
Pack a batch on the next pass of the event loop, outside the async context of the call that filled
it. Pack at most one a pass so that the app's other work runs in between. While a batch already
waits behind the one being sent, keep events until 4,096 or 2 MiB wait. Send metric points as soon
as there is room. End a flush once all that waited when it started is sent, or when a request fails.
A flush sends the current metric values too. Collect them once the events that waited at the last
collection are packed, so that flushes close together don't hold each other up.

Keep at most 8 MiB of events and spans, and leave them there while the send queue has no room. Count
each lost record by reason and definition, including every record of a dropped batch. Report each
Observation that lost records as `capacity_rejected`, with the reason as its code. Report a lost
metric point on each Observation that could have recorded into it, not on one that had stopped
before. The condition recovers five minutes after the last loss.

At shutdown, and at natural exit with the combined preload, wait for captures first, but leave the
last quarter of the time, one second at most, to logs, spans and a report. Report each Observation
that still has records unsent as `shutdown_abandoned`. Go on sending them until the deadline, and
report a recovery if they all arrive. Don't count these records: no batch follows to carry the count.

See the tests `ends a flush once all that waited when it started has arrived, whatever is captured meanwhile`,
`keeps events while the send queue is full, then counts and reports each one it cannot keep` and
`has sent the last events or reported their loss when an app %s`.

Verified by: [queue-drain.test.ts](../../sdks/node/test/observations/queue-drain.test.ts)

## SDK-TS-79 — Worker threads record, and the main thread does everything else

Capture in every worker thread that runs first-party code, from its first call on. The main thread
owns Observations, the queue, delivery and health for all threads: it publishes configuration and
polls to shared memory and reads there what workers recorded. A worker acts only when it loads a file or
runs a guarded function. It has no timer, no request and no message to wait for, so a pool that
freezes idle workers, one long synchronous job and a terminated worker lose nothing.

A worker connects as it loads the SDK: through the `--import` flag it inherits or, where guards were
added at build time, through the first import of its own file. Files it loaded before that stay
dormant there. Their guards read memory of the worker's own, so the main thread could not tell them
of a change.

Never make the app wait. When a worker's 256 KiB are full, drop new records and count them by reason
and definition as the main thread does. A flush includes what every worker recorded before it, even
while the queue has no room for that, and nothing recorded later. Read what an ended worker left, then
give its memory and its part of the workers' limits to the next one. An Observation is healthy once
any thread loaded its function, and stays so after that worker ends.

A worker that a library starts loads nothing, since dependencies have no guards. Load the capture
code only for a function that has an Observation, and never load what contacts Struct: each worker
would pay for it in memory and startup time. Apply the main thread's redaction list before the
first capture, together with one the worker's own `struct.init()` adds. A worker can turn capture off
for itself, not on for a process that has it off.

Have each worker add up its own metrics, and add those to the main thread's once a second. A function
called very often then costs the main thread no more than one called once, and the process sends one
set of points. When a worker has no room for a new series, drop the measurement and count it as
`queue_full`.

Read about 512 records and metric series a pass of the event loop, from all workers together, so that
the app's other work runs in between, and let no worker wait for a busier one. A worker calls the main
thread once three eighths of its room are in use. When more than half is, the main thread came late and
may again, so read everything then: the size of a step never loses a record. While the main thread's
queue has no room, answer workers ten times a second: otherwise each record would wake it for nothing.

See the tests `captures though it never gets back to its event loop, as in a pool that freezes idle workers`,
`takes a change of Observations in the middle of one synchronous job, and loses nothing when terminated`,
`loads nothing in a library's worker, its capture code only once a function has an Observation, and never the network`,
`adds what it measures to the main thread's metrics: from a frozen worker, a terminated one and one that ended`,
`takes what worker threads pass on in steps of 512 messages, one a pass of the event loop, until none is left`,
`loses nothing to the size of a step when each worker thread captures %i large events and %i others a turn` and
`captures once its file imports the SDK first: %s`.

Verified by: [worker-capture.test.ts](../../sdks/node/test/observations/worker-capture.test.ts)

Verified by: [queue-drain.test.ts](../../sdks/node/test/observations/queue-drain.test.ts)
