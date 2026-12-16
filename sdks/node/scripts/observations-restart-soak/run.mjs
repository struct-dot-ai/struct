#!/usr/bin/env node
// Restart soak for the Observations runtime, with the packed SDK: a small service with guarded
// modules (a sync function and an async one ending in a native promise) and bound definitions,
// run under `node --expose-gc --import @struct-ai/sdk/observations`, does SOAK_CYCLES (default
// 200) cycles of `new StructSDK()` → `init()` → bind → guarded traffic → `shutdown()`. Ingest
// stalls (accepts batches and never answers) for cycles 80 to 119, with a short shutdown deadline
// there. Every 20 cycles, after forcing GC, the service records `v8.getHeapStatistics()`, external
// memory, active resources, and the runtime's process-wide state: live runtimes (WeakRefs), the
// outstanding-reaction count, pending compressions, the lazy registry, the health table and the
// flush registry, plus the last runtime's held handles, open calls and core frames before its
// shutdown. It writes a heap snapshot at cycles 20, 100 and 200; the parent counts the SDK's
// objects in each. The checks: those counts plateau, retained heap levels off, and the bound
// definitions capture.
//
// Needs: `npm --prefix sdks/node run build`, Node 24, npm registry access, and Rust (the
// compiler runs through the `node_fixtures` example). Run it on a Linux VM:
//   node sdks/node/scripts/observations-restart-soak/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-restart-soak-"));
const app = join(work, "app");
const SERVICE = "soak-svc";
const ENVIRONMENT = "soak";
const PACKAGE = "@acme/soak";
const CYCLES = Number(process.env.SOAK_CYCLES ?? 200);
const log = (line) => console.log(line);

const target = (symbol) => ({ module: `${PACKAGE}/src/planner.mjs`, symbol });
const definitions = [
  {
    observation: "obs_soak_plan",
    definition: {
      target: target("plan"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" } },
      emit: { event: { name: "soak.plan", severity: "info", attributes: { "soak.total": { field: "total" } } } },
    },
  },
  {
    observation: "obs_soak_fetch",
    definition: {
      target: target("fetchPlan"),
      at: { event: "return" },
      capture: { value: { read: "result", type: "int" } },
      emit: { event: { name: "soak.fetch", severity: "info", attributes: { "soak.value": { field: "value" } } } },
    },
  },
];
const standIn = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT, keepBatches: false });

const tarball = join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
mkdirSync(join(app, "src"), { recursive: true });
writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, type: "module" }));
writeFileSync(
  join(app, "src", "planner.mjs"),
  `export function plan(limit) {\n  return { total: limit * 2 };\n}\n\nexport async function fetchPlan(n) {\n  return Promise.resolve(n);\n}\n`
);
writeFileSync(
  join(app, "service.mjs"),
  `
import v8 from "node:v8";
import { StructSDK } from "@struct-ai/sdk";
import { plan, fetchPlan } from "./src/planner.mjs";

const API = ${JSON.stringify(standIn.api)};
const CYCLES = ${CYCLES};
const STALL_FROM = 80;
const STALL_TO = 120;
const runtimes = [];
const g = globalThis;
const sym = (key) => g[Symbol.for(key)];

async function control(mode) {
  await fetch(API + "/__control/ingest?mode=" + mode, { method: "POST" });
}

async function settleGc() {
  for (let i = 0; i < 3; i++) {
    gc();
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

let lastRetained = null;
let results = 0;
for (let cycle = 1; cycle <= CYCLES; cycle++) {
  if (cycle === STALL_FROM) await control("stall");
  if (cycle === STALL_TO) await control("ok");
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "sk-soak", endpoint: API, apiUrl: API, serviceName: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)} });
  const runtime = sdk._observations;
  if (runtime === undefined) throw new Error("no runtime at cycle " + cycle);
  runtimes.push(new WeakRef(runtime));
  await runtime.ready;
  // The first poll starts with the runtime; wait for its configuration to bind.
  for (let i = 0; i < 250 && !runtime.capturingNow; i++) await new Promise((resolve) => setTimeout(resolve, 20));
  if (!runtime.capturingNow) throw new Error("not capturing at cycle " + cycle);
  for (let i = 0; i < 100; i++) results += plan(i).total === i * 2 ? 1 : 0;
  const values = await Promise.all(Array.from({ length: 20 }, (_, i) => fetchPlan(i)));
  // Each async call counts on its own: 100 synchronous and 20 asynchronous calls per cycle.
  for (let i = 0; i < values.length; i++) results += values[i] === i ? 1 : 0;
  lastRetained = runtime.retained();
  await sdk.shutdown(cycle >= STALL_FROM && cycle < STALL_TO ? 100 : 1000);
  if (cycle === 1 || cycle % 20 === 0) {
    await settleGc();
    const heap = v8.getHeapStatistics();
    const memory = process.memoryUsage();
    const registry = sym("struct.observations.runtime/1");
    const sdkState = sym("@struct-ai/sdk.state/1");
    const health = sdkState?.observations?.health;
    const sample = {
      cycle,
      usedHeapMB: +(heap.used_heap_size / 1048576).toFixed(2),
      totalHeapMB: +(heap.total_heap_size / 1048576).toFixed(2),
      externalMB: +(memory.external / 1048576).toFixed(2),
      arrayBuffersMB: +(memory.arrayBuffers / 1048576).toFixed(2),
      activeResources: process.getActiveResourcesInfo().length,
      liveRuntimes: runtimes.filter((ref) => ref.deref() !== undefined).length,
      reactionsOutstanding: sdkState?.observations?.reactions?.outstanding ?? 0,
      compressions: sdkState?.observations?.compressions?.batches ?? 0,
      lazyEntries: Array.isArray(registry?.modules) ? registry.modules.length : -1,
      registryOwner: registry?.owner !== undefined,
      healthConditions: health?.conditions?.size ?? 0,
      flushables: sdkState?.flushables?.size ?? 0,
      lastRetained,
    };
    console.log("SAMPLE " + JSON.stringify(sample));
    if (cycle === 20 || cycle === 100 || cycle === CYCLES) {
      const file = v8.writeHeapSnapshot(${JSON.stringify(work)} + "/cycle-" + cycle + ".heapsnapshot");
      console.log("SNAPSHOT " + cycle + " " + file);
    }
  }
}
console.log("RESULTS " + results);
`
);
execFileSync("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball], { cwd: app, stdio: "inherit" });

const started = Date.now();
const out = await new Promise((resolve) => {
  const child = spawn(process.execPath, ["--expose-gc", "--import", "@struct-ai/sdk/observations", "service.mjs"], { cwd: app });
  let text = "";
  child.stdout.on("data", (chunk) => (text += chunk));
  child.stderr.on("data", (chunk) => (text += chunk));
  child.on("close", (status) => resolve({ text, status }));
});
const seconds = ((Date.now() - started) / 1000).toFixed(0);
const samples = [...out.text.matchAll(/^SAMPLE (.*)$/gm)].map((m) => JSON.parse(m[1]));
const snapshots = [...out.text.matchAll(/^SNAPSHOT (\d+) (.*)$/gm)].map((m) => ({ cycle: Number(m[1]), file: m[2] }));
const results = Number(/^RESULTS (\d+)$/m.exec(out.text)?.[1] ?? 0);

// Count the SDK's objects in each snapshot by constructor name.
const NAMES = ["ObservationsRuntime", "Delivery", "ConfigClient", "Core", "Handles", "StructSDK", "Health"];
function countObjects(file) {
  const snapshot = JSON.parse(readFileSync(file, "utf8"));
  const fields = snapshot.snapshot.meta.node_fields;
  const types = snapshot.snapshot.meta.node_types[0];
  const step = fields.length;
  const typeAt = fields.indexOf("type");
  const nameAt = fields.indexOf("name");
  const counts = Object.fromEntries(NAMES.map((name) => [name, 0]));
  for (let i = 0; i < snapshot.nodes.length; i += step) {
    if (types[snapshot.nodes[i + typeAt]] !== "object") continue;
    const name = snapshot.strings[snapshot.nodes[i + nameAt]];
    if (name in counts) counts[name]++;
  }
  return counts;
}
const objects = snapshots.map(({ cycle, file }) => {
  const sizeMB = +(statSync(file).size / 1048576).toFixed(1);
  const counts = countObjects(file);
  rmSync(file, { force: true });
  return { cycle, sizeMB, ...counts };
});
const lingering = await standIn.openConnections();
standIn.close();

log(`node ${process.version}, ${CYCLES} cycles in ${seconds} s, child exit ${out.status}`);
log(`batches received ${standIn.counts.batches}, stalled POSTs ${standIn.counts.stalled}, guarded calls with unchanged results ${results} of ${CYCLES * 120} (100 synchronous and 20 asynchronous per cycle)`);
log("cycle | used heap MB | total heap MB | external MB | arrayBuffers MB | active resources | live runtimes | reactions | compressions | lazy entries | owner | health conditions | flushables | last runtime held (handles/invocations/frames)");
for (const s of samples) {
  const held = s.lastRetained ? `${s.lastRetained.handles}/${s.lastRetained.invocations}/${s.lastRetained.frames}` : "-";
  log(`${s.cycle} | ${s.usedHeapMB} | ${s.totalHeapMB} | ${s.externalMB} | ${s.arrayBuffersMB} | ${s.activeResources} | ${s.liveRuntimes} | ${s.reactionsOutstanding} | ${s.compressions} | ${s.lazyEntries} | ${s.registryOwner} | ${s.healthConditions} | ${s.flushables} | ${held}`);
}
log(`heap snapshots: ${JSON.stringify(objects)}`);
log(`stand-in connections left open: ${lingering}`);

const steady = samples.filter((s) => s.cycle >= 40);
const heapRange = steady.length > 0 ? Math.max(...steady.map((s) => s.usedHeapMB)) - Math.min(...steady.map((s) => s.usedHeapMB)) : Infinity;
const last = samples.at(-1);
const checks = {
  "the service finished every cycle": out.status === 0 && samples.some((s) => s.cycle === CYCLES),
  "bound definitions captured (batches received)": standIn.counts.batches > 0,
  "ingest stalled for part of the run": standIn.counts.stalled > 0,
  "guarded calls returned as written (all 120 per cycle)": results === CYCLES * 120,
  "used heap levels off from cycle 40 (range under 5 MB)": heapRange < 5,
  // The sample runs inside the cycle, whose own variables still reference that cycle's runtime.
  "no earlier runtime outlives its shutdown (only the current cycle's is alive)": samples.every((s) => s.liveRuntimes <= 1),
  "no reaction or compression outstanding after shutdown": samples.every((s) => s.reactionsOutstanding === 0 && s.compressions === 0),
  // Two guarded modules: the planner and the service script itself.
  "the lazy registry stays at the service's two modules, with no owner after shutdown": samples.every((s) => s.lazyEntries === 2 && s.registryOwner === false),
  "the health table and flush registry stay bounded": samples.every((s) => s.healthConditions <= 8 && s.flushables === 0),
  "each runtime held no handle, open call or frame before shutdown": samples.every((s) => s.lastRetained && s.lastRetained.handles === 0 && s.lastRetained.invocations === 0 && s.lastRetained.frames === 0),
  "active resources stay flat": steady.length > 0 && Math.max(...steady.map((s) => s.activeResources)) - Math.min(...steady.map((s) => s.activeResources)) <= 2,
  "the SDK's objects in heap snapshots stay flat": objects.length >= 2 && NAMES.every((name) => objects.at(-1)[name] <= objects[0][name] + 1),
  "no stand-in connection stays open after the child exits": lingering === 0,
};
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
if (!Object.values(checks).every(Boolean)) log(out.text.slice(-3000));
rmSync(work, { recursive: true, force: true });
process.exit(Object.values(checks).every(Boolean) ? 0 : 1);
