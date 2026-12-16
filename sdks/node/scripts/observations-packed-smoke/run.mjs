#!/usr/bin/env node
// Packaged-SDK smoke check for Observations on Node: packs @struct-ai/sdk, installs the tarball in
// a throwaway Node service (an ES module and a CommonJS module), and runs it with the load-time
// entry (`node --import @struct-ai/sdk/observations`) against a local stand-in for Struct's API
// and ingest that serves definitions compiled with the real SIL compiler. It checks that:
//
// - the capture core loads from the packed package (ESM and CommonJS);
// - after configuration arrives, guarded calls under an active trace context deliver an event, a
//   span and metric points, read back with the codec, with the right values and trace IDs;
// - with one stable Vercel request context (a simulated `waitUntil` that keeps its callbacks
//   until the request ends), the request schedules one flush, and running it after the request
//   delivers the event, span and metric points before any explicit flush;
// - a CommonJS file with an internal class and a different class assigned to module.exports, both
//   named Worker, keeps the internal class's method guarded as Worker.prototype.run and guards
//   the exported one as default.prototype.run: each Observation delivers one event; the same holds
//   when the other Worker is a class exported inside the exported class's superclass expression;
// - a worker thread that loads a guarded module and calls `struct.init()` gets no runtime: its
//   function returns as written, its guards stay dormant, it sends no configuration request or
//   batch, and the main thread keeps polling and capturing after the worker exits;
// - `struct.flush()` and `struct.shutdown()` deliver the rest, and shutdown leaves every guard
//   slot dormant and polling stopped.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.22.3+, 24.13.1+ or 26, npm registry access, and
// Rust (the codec and compiler run through the `node_fixtures` example). Run it on a Linux VM:
//   node sdks/node/scripts/observations-packed-smoke/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, writeFileSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-packed-smoke-"));
const app = join(work, "app");
const SERVICE = "smoke-svc";
const ENVIRONMENT = "smoke";
const PACKAGE = "@acme/svc";

function log(line) {
  console.log(line);
}

// --- Definitions, compiled for Node with the real compiler, and the stand-in API and ingest ---
const target = (file, symbol) => ({ module: `${PACKAGE}/src/${file}`, symbol });
const definitions = [
  {
    observation: "obs_esm_event",
    definition: {
      target: target("planner.mjs", "plan"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" }, limit: { read: "args['limit']", type: "int" } },
      emit: { event: { name: "smoke.plan.result", severity: "info", attributes: { "smoke.total": { field: "total" }, "smoke.limit": { field: "limit" } } } },
    },
  },
  {
    observation: "obs_esm_span",
    definition: {
      target: target("planner.mjs", "plan"),
      start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: "smoke.plan", kind: "internal", parent: "current", attributes: { "smoke.limit": { field: "limit" } } } },
      on: [
        {
          at: { event: "return" },
          capture: { took: { read: "duration_s", type: "float" } },
          emit: {
            metrics: [
              { type: "counter", name: "smoke.plan.calls", unit: "{call}", value: 1, attributes: {} },
              { type: "histogram", name: "smoke.plan.duration", unit: "s", value: { field: "took" }, attributes: {} },
            ],
          },
        },
      ],
    },
  },
  {
    observation: "obs_cjs_event",
    definition: {
      target: target("legacy.cjs", "legacy"),
      at: { event: "enter" },
      capture: { name: { read: "args['name']", type: "string" } },
      emit: { event: { name: "smoke.legacy.enter", severity: "info", attributes: { "smoke.name": { field: "name" } } } },
    },
  },
  {
    observation: "obs_worker_run",
    definition: {
      target: target("workers.cjs", "Worker.prototype.run"),
      at: { event: "enter" },
      capture: {},
      emit: { event: { name: "smoke.worker.run", severity: "info", attributes: {} } },
    },
  },
  {
    observation: "obs_worker_exported_run",
    definition: {
      target: target("workers.cjs", "default.prototype.run"),
      at: { event: "enter" },
      capture: {},
      emit: { event: { name: "smoke.worker.exported.run", severity: "info", attributes: {} } },
    },
  },
  {
    observation: "obs_subclass_base_run",
    definition: {
      target: target("subclass.cjs", "Worker.prototype.run"),
      at: { event: "enter" },
      capture: {},
      emit: { event: { name: "smoke.subclass.base.run", severity: "info", attributes: {} } },
    },
  },
  {
    observation: "obs_subclass_exported_run",
    definition: {
      target: target("subclass.cjs", "default.prototype.run"),
      at: { event: "enter" },
      capture: {},
      emit: { event: { name: "smoke.subclass.exported.run", severity: "info", attributes: {} } },
    },
  },
];
const { api, requests, batches, decode, close } = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT });

// --- The packed SDK in a throwaway service ----------------------------------------------------
const tarball = join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
mkdirSync(join(app, "src"), { recursive: true });
writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, type: "module" }));
// A worker thread (it inherits the --import preload, so its own copy of planner.mjs is guarded).
writeFileSync(
  join(app, "worker.mjs"),
  `
import { parentPort } from "node:worker_threads";
import { struct } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
struct.init({ ingestKey: "sk-smoke", endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: "smoke-worker", environment: ${JSON.stringify(ENVIRONMENT)} });
const value = plan(4);
await new Promise((r) => setTimeout(r, 2500));
const registry = globalThis[Symbol.for("struct.observations.runtime/1")];
const records = (registry?.modules ?? []).map((e) => (typeof e?.deref === "function" ? e.deref() : e)).filter(Boolean);
const result = {
  value,
  guarded: String(plan).includes("__struct_obs_"),
  owner: registry?.owner !== undefined,
  slots: records.flatMap((r) => r.slots),
};
await struct.shutdown(1000);
parentPort.postMessage(result);
`
);
writeFileSync(
  join(app, "src", "planner.mjs"),
  `export function plan(limit) {\n  return { total: limit * 2 };\n}\n`
);
writeFileSync(
  join(app, "src", "legacy.cjs"),
  `"use strict";\nfunction legacy(name) {\n  return "hello " + name;\n}\nmodule.exports = { legacy };\n`
);
// An internal class and a different class assigned to module.exports, both named Worker.
writeFileSync(
  join(app, "src", "workers.cjs"),
  `"use strict";\nclass Worker {\n  run() { return "internal"; }\n}\nmodule.exports = class Worker {\n  run() { return "exported"; }\n};\nmodule.exports.callInternal = () => new Worker().run();\n`
);
// A class assigned to module.exports whose superclass expression exports a class as Worker.
writeFileSync(
  join(app, "src", "subclass.cjs"),
  `"use strict";\nmodule.exports = class Worker extends (exports.Worker = class { run() { return "base"; } }) {\n  run() { return "exported " + super.run(); }\n};\n`
);
writeFileSync(
  join(app, "server.mjs"),
  `
import { createRequire } from "node:module";
import { context, trace, TraceFlags } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { struct } from "@struct-ai/sdk";
import { enableRequestFlush } from "@struct-ai/sdk/next";
import { plan } from "./src/planner.mjs";
const { legacy } = createRequire(import.meta.url)("./src/legacy.cjs");
const Workers = createRequire(import.meta.url)("./src/workers.cjs");
const Subclass = createRequire(import.meta.url)("./src/subclass.cjs");

context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
// One request's context, as Vercel's runtime keeps it: the same object for the whole request,
// whose waitUntil keeps callbacks until the response is sent. withStruct's marker is handed over.
const waits = [];
const requestContext = { waitUntil: (task) => waits.push(task) };
globalThis[Symbol.for("@vercel/request-context")] = { get: () => requestContext };
enableRequestFlush("1");

struct.init({ ingestKey: "sk-smoke", endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)} });
const registry = globalThis[Symbol.for("struct.observations.runtime/1")];
for (let i = 0; i < 100 && !(registry?.modules?.length === 0 && registry?.owner); i++) await new Promise((r) => setTimeout(r, 50));
// Wait for configuration: a slot turns nonzero.
const anySlot = () => [...(registry.owner?.modules ?? [])].some((m) => m.slots.some(Boolean));
for (let i = 0; i < 200 && !anySlot(); i++) await new Promise((r) => setTimeout(r, 50));
console.log("configured:", anySlot());

const span = trace.setSpanContext(context.active(), { traceId: "4bf92f3577b34da6a3ce929d0e0e4736", spanId: "00f067aa0ba902b7", traceFlags: TraceFlags.SAMPLED });
console.log("request started at", Date.now());
console.log("plan:", JSON.stringify(context.with(span, () => plan(21))));
console.log("legacy:", legacy("node"));
console.log("workers:", Workers.callInternal(), new Workers().run());
console.log("subclass:", new Subclass().run());
// The request ends: Vercel runs what waitUntil kept.
console.log("waitUntil tasks:", waits.length);
console.log("request ended at", Date.now());
await Promise.all(waits.map((task) => (typeof task === "function" ? task() : task)));
console.log("explicit flush at", Date.now());
// The records themselves, kept before shutdown: the stopped runtime hands them back as WeakRefs.
const modules = [...registry.owner.modules];
await struct.flush(2000);
// A worker thread starts the SDK too, and exits.
const { Worker } = await import("node:worker_threads");
console.log("worker started at", Date.now());
const worker = await new Promise((resolve, reject) => {
  const w = new Worker(new URL("./worker.mjs", import.meta.url));
  w.once("message", resolve);
  w.once("error", reject);
});
console.log("worker:", JSON.stringify(worker));
console.log("worker done at", Date.now());
// The main thread keeps polling and capturing.
await new Promise((r) => setTimeout(r, 2500));
console.log("plan after worker:", JSON.stringify(context.with(span, () => plan(5))));
await struct.flush(2000);
await struct.shutdown(2000);
const slots = modules.flatMap((m) => m.slots);
console.log("modules checked after shutdown:", modules.length);
console.log("slots after shutdown:", JSON.stringify(slots), "owner:", registry.owner === undefined ? "none" : "still set");
console.log("shutdown at", Date.now());
`
);
log(`app: ${app}`);
execFileSync("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"], { cwd: app, stdio: "inherit" });

// --- Run it -----------------------------------------------------------------------------------
const out = await new Promise((resolve) => {
  const child = spawn(process.execPath, ["--import", "@struct-ai/sdk/observations", "server.mjs"], { cwd: app });
  let text = "";
  child.stdout.on("data", (chunk) => (text += chunk));
  child.stderr.on("data", (chunk) => (text += chunk));
  child.on("close", (status) => resolve({ text, status }));
});
log(out.text.trim());
const shutdownAt = Number(/shutdown at (\d+)/.exec(out.text)?.[1] ?? 0);
const requestStartedAt = Number(/request started at (\d+)/.exec(out.text)?.[1] ?? 0);
const requestEndedAt = Number(/request ended at (\d+)/.exec(out.text)?.[1] ?? 0);
const explicitFlushAt = Number(/explicit flush at (\d+)/.exec(out.text)?.[1] ?? 0);
const workerDoneAt = Number(/worker done at (\d+)/.exec(out.text)?.[1] ?? 0);
const workerResult = JSON.parse(/worker: (\{.*\})/.exec(out.text)?.[1] ?? "null");
await new Promise((resolve) => setTimeout(resolve, 2500));
close();

// --- Read the batches back with the codec ------------------------------------------------------
const decoded = { events: [], spans: [], metrics: [] };
// What arrived before the explicit flush began: the request's own flush, or the runtime's 1 s
// timer if it ran during the request. Metric points are collected only by a forced tick, so
// theirs show the request's flush itself delivered.
const byRequest = { events: [], spans: [], metrics: [] };
batches.forEach((batch, index) => {
  const result = decode(batch.body, index);
  // Millisecond clocks: a batch that arrived in the millisecond the explicit flush began counts.
  const early = batch.at >= requestStartedAt && batch.at <= explicitFlushAt;
  log(`batch ${index}: ${batch.at - requestStartedAt} ms after the request started; ${Object.keys(decoded).map((key) => `${key} ${(result[key] ?? []).length}`).join(", ")}`);
  for (const key of Object.keys(decoded)) {
    decoded[key].push(...(result[key] ?? []));
    if (early) byRequest[key].push(...(result[key] ?? []));
  }
});
log(`request ended at ${requestEndedAt}; delivered before the explicit flush: ${JSON.stringify({ events: byRequest.events.length, spans: byRequest.spans.length, metrics: byRequest.metrics.length })}`);
log(`batches delivered: ${batches.length}`);
log(`events: ${JSON.stringify(decoded.events.map((e) => ({ event: e.event, trace_id: e.trace_id, fields: e.fields })))}`);
log(`spans: ${JSON.stringify(decoded.spans.map((s) => ({ trace_id: s.trace_id, parent: s.parent_span_id, completion: s.completion, contributions: s.contributions?.map((c) => c.fields) })))}`);
log(`metrics: ${JSON.stringify(decoded.metrics.map((m) => ({ metric: m.metric, value: m.value })))}`);
const configRequests = requests.filter((r) => r.path === "/api/observations/runtime/config");
log(`config requests: ${configRequests.length}, after shutdown: ${configRequests.filter((r) => r.at > shutdownAt).length}`);
log(`client headers: ${JSON.stringify({ client: configRequests[0]?.headers["x-struct-client"], native: configRequests[0]?.headers["x-struct-native"], capabilities: configRequests[0]?.headers["x-struct-capabilities"] })}`);

const mainPolls = configRequests.filter((r) => r.service === SERVICE);
const checks = {
  "child exited 0": out.status === 0,
  "worker's function returned as written": workerResult?.value?.total === 8,
  "worker's module is guarded (the preload runs in workers)": workerResult?.guarded === true,
  "worker got no runtime and its guards stayed dormant": workerResult?.owner === false && Array.isArray(workerResult?.slots) && workerResult.slots.length > 0 && workerResult.slots.every((slot) => slot === 0),
  "no configuration request from the worker": requests.every((r) => r.service !== "smoke-worker"),
  "no batch from the worker": !decoded.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "8"),
  "main thread polls after the worker exits": mainPolls.some((r) => r.at > workerDoneAt && r.at <= shutdownAt),
  "main thread captures after the worker exits": decoded.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "10"),
  "configuration arrived": /configured: true/.test(out.text),
  "native core advertised": /native:node-js/.test(configRequests[0]?.headers["x-struct-capabilities"] ?? ""),
  "ESM event with values and trace": decoded.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "42" && e.trace_id === "4bf92f3577b34da6a3ce929d0e0e4736"),
  "CommonJS event": decoded.events.some((e) => e.event === "smoke.legacy.enter" && e.fields["smoke.name"]?.string === "node"),
  "an internal class keeps its Observation beside a module.exports class of the same name": decoded.events.filter((e) => e.event === "smoke.worker.run").length === 1 && /workers: internal exported/.test(out.text),
  "the module.exports class that reuses the name is guarded as default": decoded.events.filter((e) => e.event === "smoke.worker.exported.run").length === 1,
  "one subclass call fires its superclass's existing Observation and the exported method's": decoded.events.filter((e) => e.event === "smoke.subclass.base.run").length === 1 && decoded.events.filter((e) => e.event === "smoke.subclass.exported.run").length === 1 && /subclass: exported base/.test(out.text),
  "span under the active trace": decoded.spans.some((s) => s.trace_id === "4bf92f3577b34da6a3ce929d0e0e4736" && s.parent_span_id === "00f067aa0ba902b7"),
  "metric points": decoded.metrics.some((m) => m.metric === "smoke.plan.calls"),
  "one flush scheduled for the request": /waitUntil tasks: 1\b/.test(out.text),
  "the event arrived before the explicit flush": byRequest.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "42"),
  "the span arrived before the explicit flush": byRequest.spans.some((s) => s.trace_id === "4bf92f3577b34da6a3ce929d0e0e4736"),
  "the request's flush delivered metric points before the explicit flush": byRequest.metrics.some((m) => m.metric === "smoke.plan.calls"),
  "slots dormant after shutdown": /modules checked after shutdown: [1-9]/.test(out.text) && /slots after shutdown: \[(0,?)+\]/.test(out.text),
  "no polls after shutdown": configRequests.every((r) => r.at <= shutdownAt),
};
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
process.exit(Object.values(checks).every(Boolean) ? 0 : 1);
