# Adding an observation

An Observation records an event, span or metric from a running service without a code change or
deploy. Write one Observation per SIL document. `validate_observation` checks it, and
`add_observation` adds it to the baseline. These agent tools only add new Observations.

## The document

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "refunds.settled",
  "description": "Counts settled refunds by provider.",
  "versions": [{"definition": {
    "target": {"module": "services.refunds", "symbol": "RefundService.settle"},
    "at": {"event": "return"},
    "capture": {"provider": {"read": "args['provider']", "type": "string"}},
    "emit": {"event": {"name": "refunds.settled", "attributes": {"refunds.provider": {"field": "provider"}}}}
  }}]
}]}
```

- **`runtime`** matches the deployed SDK. For `node`, check capture support (see `node_targets`).
- **`id`** is unique in the scope. Name it for the signal (`<area>.<what_happened>`).
- **`description`** explains what is captured and why in one sentence (up to 1 KiB).
- **`target`** uses the actual Python import path (`services.refunds`) and function or `Class.method`.
- **`at`** selects a function boundary or a point inside the function (below).
- **`capture`** names values to read. Each has a `read` and a `type`: `bool`, `int`, `float` or
  `string`.
- **`emit`** is what is recorded: an `event`, `metrics`, or both.

## Python targets

- `enter`, `return` and `unwind` work on ordinary functions and methods. With native suspension
  support they also work on `async def`, generators, async generators and verified `contextlib`
  context managers. `enter` runs as execution starts, `return` on completion and `unwind` when an
  exception escapes. Awaits and yields leave the call open. Ordinary Pydantic and ABC methods can bind.
  On an older build, use a source-anchored point inside an `async def`.
- `before` and `after` can select one `response = await client.fetch(...)` with
  `"operation": {"kind": "await_assignment", "call": "client.fetch", "assign_to": "response"}`.
  `after` runs only after the assignment succeeds. `"event": "except"` with
  `"handler": {"source": "TimeoutError"}` selects entry to a unique `except TimeoutError` handler.
  `location` runs before a simple statement. Supply `location` with `line` (one-based), `column`
  (zero-based UTF-8 byte offset) and `source_digest` (`sha256:` plus the hash of the file bytes).
  Use these as standalone points in ordinary functions and coroutines with an exact source match.
  Exercise a fresh call after installation when verifying an interior point.
- Captures are suppressed inside active Temporal workflows. Sync and async activities follow normal
  Python rules. Check the deployed SDK build and source. Native capture needs CPython 3.12, 3.13,
  or 3.14 (3.14.5 or later); free-threaded builds aren't supported.

## Reads

Reads are paths with up to four steps, excluding the first binding key under `args`, `locals` and
`start`. Calls, operators and whitespace outside quoted keys are invalid.

`result[0].id` reads the first element's `id`. Each position counts as one step. Use a literal
integer from `0` through `2147483647`; `result['0']` still reads a string key. Under `args`,
`locals` or `start`, name the binding first, as in `args['rows'][0]`. Check that the deployed SDK
supports `read:index-step` before using positions. Document validation does not check running SDKs.
On valid documents, `index_step_requires_sdk` in validation diagnostics or draft findings is a
warning, not a publication error. Older Python SDKs can skip the Observation and report
`invalid_plan` in health even with a fallback. Older Node SDKs can select a fallback or
report `unsupported_capability`.

| Read | Where | Gives |
|---|---|---|
| `args['name']`, `args['name'].attr`, `args['name']['key']` | any point | A parameter, by its name in the signature |
| `locals['name']` | any point | A local variable |
| `result`, `result.attr`, `result['key']` | `return` only | The return value |
| `exception.type`, `exception.message`, `exception.is_cancellation`, `exception.stacktrace` | `unwind` and `except` | Exception type, message, cancellation flag or bounded traceback. A builtin type has no module prefix (`TimeoutError`) |
| `start['name']` | paired `on` rules | A value saved by a named read in `start.capture` |
| `duration_s` (`float`), `duration_ns` (`int`) | rules that end a span (below) | Elapsed time |
| `{"literal": 1}` | any point | A constant of the declared type |

Events and spans omit unreadable values and report the reason in `struct.capture.field_states`.
A metric skips the sample if its value or any attribute is unreadable. A definition reads at
most eight distinct inputs. Runtime reads can block properties and ORM descriptors such as
SQLAlchemy model columns even when application code reads them successfully. Find a point where
the code already has the value as a scalar argument, local, return value or dictionary entry.

## Outputs

- **Event.** `{"event": {"name": "refunds.settled", "severity": "info", "attributes": {...}}}`
  emits a log. Levels are `trace`, `debug`, `info` (default), `warn`, `error` and `fatal`.
- **Metrics.** `{"metrics": [{"type": "counter", "name": "refunds.settled.count", "unit":
  "{refund}", "value": 1, "attributes": {...}}]}`. `type` is `counter`, `up_down_counter`,
  `histogram` or `gauge`. Supply `unit` and a numeric `value` or field reference. Keep type and unit
  consistent across the scope for each metric name.
- **Span.** Use `start.at` with `enter` and `end.events` with `return` and `unwind`
  (see `span_with_duration`). `on` rules can contribute outputs and updates to the span. A target
  can carry one Observation span across the scope.
  - **Node v1.** `parent: "current"` reads the app's active context at span start. Independent spans
    under the same app span are siblings, even across nested calls. Without valid app context or
    explicit parent IDs, the span is a root. The Observation span never becomes current. See
    [Node Observation span parenting](https://docs.struct.ai/observability/instrumentation/typescript#node-observation-span-parenting).
- **`when`** makes a definition, a rule or one metric conditional: `{"eq": [{"field": "status"},
  "failed"]}`, also `ne`, `gt`, `ge`, `lt`, `le`, `and`, `or`, `not`.
- Use lowercase attribute and metric names with dots and underscores: a metric is exported and
  read under its lowercase name. A name may not start with `struct.` or `otel.`, and an event,
  span or metric name is at most 255 characters. Use an OpenTelemetry name (`http.route`,
  `error.type`) only with its standard meaning. One trigger emits at most eight outputs.

## Events before metrics

Event and span counts read zero before any data arrives. A metric monitor needs its first sample.
Create above-threshold count monitors at once. For a count below a floor, first verify a full
window of delivery so the monitor does not alert on the time before capture began. For "fewer
than one", the first row is enough.

## Reading it back

Copy the intended process's exact telemetry `service.name` and environment. Multiple workers can
share this scope. `service_can_receive_observations` and `services_that_can` describe configuration
read grants. `service_runtimes` lists SDK runtimes that polled the scope. After publishing, use the
returned signal filters and add a resource filter like `resource.container_app` to verify the worker.

- Event: logs with `log.event_name = '<name>' AND service.name = '<service>' AND
  resource.deployment.environment.name = '<environment>'`. Its attributes are fields under the
  names you gave them.
- Span: traces with `span.name = '<name>'` and the same service and environment. A rule that
  renames the span (`span_update` with a `name`) changes the name it is exported under; when the
  new name is a captured value, the filter selects the observation's spans by `struct.capture.refs`.
- Metric: by its lowercase name with the same service and environment, once it has a sample.
- Health: query `log.event_name = 'struct.observations.health'` in scope. Read `reason` (for example
  `target_pending` or `incompatible`), `code` and `observation_id` under `struct.observations`.
  Take the latest `process_sequence` per `stream_id` and `condition_key`. A `recovered` report
  clears the condition. Verify and preview status include `detailCode` and `detail` when a
  `struct.observations.health.detail` record matches all three values. Exercise the function
  and read its output to confirm delivery.

## When it is refused

- `observations_unreadable`: no runtime key has a read grant for the requested scope. Confirm the
  process's service and environment before concluding it needs a grant.
- `observation_exists`: the ID is taken with other content. Choose a new ID.
- `already_present`: this exact observation is already there. Use it.
- `observation_stopped`, `observation_removed`: someone stopped or removed that capture. It is
  unwanted: don't add it under another name.
- `configuration_conflict`: it clashes with another observation (a second span on the function, a
  metric with another type or unit). Rename the metric, or emit an event instead of the span.
- `signal_name_too_long`, `signal_filter_too_long`: a name is over 255 characters, or a span's
  names together don't fit one filter. Use fewer or shorter names.
- `sil_refused`: the document is wrong. Each diagnostic has a `code`, a `path` and a `message`.

<!-- observation_examples: each "### name" below is one worked example, served by observation_guide -->

### event_on_return

Count an outcome, with the dimensions an alert should be grouped by.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "exports.delivered",
  "description": "Records each delivered export with its format and row count.",
  "versions": [{"definition": {
    "target": {"module": "services.export_service", "symbol": "ExportService.deliver"},
    "at": {"event": "return"},
    "capture": {
      "format": {"read": "args['export_format']", "type": "string"},
      "rows": {"read": "result['row_count']", "type": "int"}
    },
    "emit": {"event": {"name": "exports.delivered", "attributes": {
      "exports.format": {"field": "format"}, "exports.row_count": {"field": "rows"}}}}
  }}]
}]}
```

Monitor it with a count of logs where `log.event_name = 'exports.delivered'`, grouped by
`exports.format`.

### failure_event

Record a failure that today raises without a trace of what failed. Cancellations are left out.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "payments.capture_failed",
  "description": "Records each failed payment capture with the exception type and provider.",
  "versions": [{"definition": {
    "target": {"module": "services.payment_service", "symbol": "capture_payment"},
    "at": {"event": "unwind"},
    "capture": {
      "error_type": {"read": "exception.type", "type": "string"},
      "cancelled": {"read": "exception.is_cancellation", "type": "bool"},
      "provider": {"read": "args['provider']", "type": "string"}
    },
    "when": {"eq": [{"field": "cancelled"}, false]},
    "emit": {"event": {"name": "payments.capture_failed", "severity": "error", "attributes": {
      "error.type": {"field": "error_type"}, "payments.provider": {"field": "provider"}}}}
  }}]
}]}
```

To record one exception type only, compare `error_type` with its full name:
`"when": {"eq": [{"field": "error_type"}, "services.payment_service.CaptureDeclined"]}`. The bare
class name matches nothing unless the exception is a builtin.

### paired_events

Two observations for "X should always follow Y": one at entry, one at return. Add each with its
own call, then monitor the ratio of the two counts.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "webhooks.forward_started",
  "description": "Records each webhook accepted for forwarding.",
  "versions": [{"definition": {
    "target": {"module": "services.webhook_forwarder", "symbol": "forward"},
    "at": {"event": "enter"},
    "capture": {"source": {"read": "args['source']", "type": "string"}},
    "emit": {"event": {"name": "webhooks.forward_started", "attributes": {"webhooks.source": {"field": "source"}}}}
  }}]
}]}
```

The second document is the same with `"id": "webhooks.forward_completed"`, `"at": {"event":
"return"}` and the event name `webhooks.forward_completed`.

### span_with_duration

A span around a function, with its duration as a histogram and failures marked on the span. With
native suspension support the same definition can span an `async def` across its awaits.

This example is for Python. For Node, see
[Node Observation span parenting](https://docs.struct.ai/observability/instrumentation/typescript#node-observation-span-parenting)
before using `parent: "current"`.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "reconciliation.run",
  "description": "Traces each reconciliation run with its duration and failures.",
  "versions": [{"definition": {
    "target": {"module": "jobs.refund_reconciliation", "symbol": "run_reconciliation"},
    "start": {"at": {"event": "enter"}},
    "end": {"events": ["return", "unwind"]},
    "emit": {"span": {"name": "reconciliation.run", "kind": "internal", "parent": "current"}},
    "on": [
      {"at": {"event": "return"},
       "capture": {"elapsed": {"read": "duration_s", "type": "float"}},
       "emit": {"metrics": [{"type": "histogram", "name": "reconciliation.run.duration", "unit": "s",
                             "value": {"field": "elapsed"}}],
                "event": {"name": "reconciliation.completed"}}},
      {"at": {"event": "unwind"},
       "capture": {"error_type": {"read": "exception.type", "type": "string"}},
       "emit": {"span_update": {"target": "observation", "status": {"code": "error"},
                                "attributes": {"error.type": {"field": "error_type"}}},
                "event": {"name": "reconciliation.failed", "severity": "error",
                          "attributes": {"error.type": {"field": "error_type"}}}}}
    ]
  }}]
}]}
```

### conditional_metric

A counter that only counts one case, next to an event that always fires.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "usage_export.rows",
  "description": "Records each usage export and counts the empty ones.",
  "versions": [{"definition": {
    "target": {"module": "services.usage_export", "symbol": "build_export"},
    "at": {"event": "return"},
    "capture": {"rows": {"read": "result['row_count']", "type": "int"}},
    "emit": {
      "event": {"name": "usage_export.built", "attributes": {"usage_export.row_count": {"field": "rows"}}},
      "metrics": [{"type": "counter", "name": "usage_export.empty", "unit": "{export}", "value": 1,
                   "when": {"eq": [{"field": "rows"}, 0]}}]
    }
  }}]
}]}
```

### async_after_await

Read a boolean local after the successful assignment in an `async def`.

```json
{"version": "0.1.0", "runtime": "python", "observations": [{
  "id": "jobs.dispatch_checked",
  "description": "Records whether dispatch took place after the repository check.",
  "versions": [{"definition": {
    "target": {"module": "jobs.dispatch", "symbol": "dispatch_event"},
    "at": {"event": "after", "operation": {"kind": "await_assignment", "call": "repository.dispatch_if_current", "assign_to": "dispatched"}},
    "capture": {"dispatched": {"read": "locals['dispatched']", "type": "bool"}},
    "emit": {"event": {"name": "jobs.dispatch_checked", "attributes": {"jobs.dispatched": {"field": "dispatched"}}}}
  }}]
}]}
```

The function must contain `dispatched = await repository.dispatch_if_current(...)` and assign a
boolean there. A failed await skips this point.

### node_targets

A Node document uses `runtime: "node"` and names a file and a function path in its package. Verify
the deployed Node SDK includes the capture runtime and that the target was transformed before
publishing.

```json
{"version": "0.1.0", "runtime": "node", "observations": [{
  "id": "planner.plan_failed",
  "description": "Records each failed plan with the planner's ID and the error's constructor name.",
  "versions": [{"definition": {
    "target": {"module": "@acme/agent/src/planner.ts", "symbol": "Planner.prototype.plan"},
    "at": {"event": "unwind"},
    "capture": {
      "planner": {"read": "args['this'].id", "type": "string"},
      "error_type": {"read": "exception.type", "type": "string"}
    },
    "emit": {"event": {"name": "planner.plan_failed", "severity": "error", "attributes": {
      "planner.id": {"field": "planner"}, "error.type": {"field": "error_type"}}}}
  }}]
}]}
```

- `module` is the package name in the file's `package.json` plus the file's path in that package,
  as in the source: `@acme/agent/src/planner.ts`, `web/app/(shop)/[id]/page.tsx`.
- `symbol` is the function's path in the file: `run` (top level), `Planner.prototype.plan` (an
  instance method), `Planner.plan` (a static one), `createAgent.validate` (nested in `createAgent`),
  `agent.tools.search.execute` (a function in an object literal, named from its variable).
- Points are `enter`, `return` and `unwind`, and spans from `enter` to `return` and `unwind`. There
  is no `except`, `before`, `after` or `location`, and no `locals`.
- For span output, read [Node Observation span parenting](https://docs.struct.ai/observability/instrumentation/typescript#node-observation-span-parenting).
  Two Observations under the same app span remain siblings, even when the target functions nest.
- On a compatible build, a temporary overlay may add either of the supported point or paired targets.
  An authorized override uses the first eligible offer before the current baseline. Its false
  condition never selects a fallback. A paired preview sends only counters, each at the
  phase of the output it replaces. A terminal counter says nothing about a call still open.
  See [Temporary Node Observations](https://docs.struct.ai/observability/instrumentation/typescript#temporary-node-observations).
- `args['name']` is a parameter by name after defaults apply; a destructured or rest parameter
  can't be read. `args['this']` is a method's receiver. `exception.type` is the constructor's name.
- Generators, constructors, getters, setters, `'use client'` files and `node_modules` can't be
  observed. For an `async` function, `return` reads the resolved value of a plain value or a plain
  promise; anything else reads as unavailable.
