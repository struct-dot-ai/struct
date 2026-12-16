#!/usr/bin/env node
// Edge checks for the Observations runtime with the packed SDK. Packs @struct-ai/sdk, installs the
// tarball in a throwaway Node service, and runs child processes against a local stand-in for
// Struct's API and ingest that serves definitions compiled with the real SIL compiler. Every child
// runs with `--unhandled-rejections=throw` and no rejection or exception listener of its own (except
// where a check adds one), so any rejection or exception the SDK leaves behind ends it with a
// nonzero exit. The checks, selectable with PACKED_CHECKS (comma-separated, default all):
//
// - `wasm`: a CommonJS service `require`s the SDK with no WebAssembly, once with
//   `globalThis.WebAssembly` deleted first and once under `node --jitless`. An SDK with
//   Observations off gets no runtime; one with Observations on starts a runtime that captures (the
//   capture core is plain JavaScript); both shut down and the process exits 0. A
//   control child without the SDK first imports `node:http` as an ES module the same way: on
//   Node 22 that alone fails (Node loads undici, which needs WebAssembly), so there the check
//   reports the control's failure instead of judging the SDK.
// - `context`: with the load-time entry, one process runs init → wait for configuration → guarded
//   calls → one more poll → guarded calls → shutdown cycles under each of four global OTel context
//   managers: an ordinary one, one that calls back and then throws, one that calls back twice, and
//   one that throws without calling back. Under the first three every cycle captures, every guarded
//   event arrives exactly once (none lost, none doubled), polls are never doubled, and no handle,
//   open call or frame is held after shutdown. Under the last, no configuration request or batch
//   is ever sent and nothing captures. Guarded calls return as written throughout.
// - `reactions`: a guarded function returns two pending native promises (two reactions attach).
//   With Math.max and Math.min replaced by functions that throw when the SDK calls them, one
//   promise fulfills and one rejects. The app sees the value and the rejection unchanged, the SDK
//   made no call to the replacements, the reaction count returns to where it was, nothing is held,
//   and both endings are captured.
// - `builtins`: with `Map`, `Set` and `Array` methods, their iterators and `BigInt` replaced by
//   functions that throw when the SDK calls them directly, guarded calls return and throw 20 times
//   each, reading an object and a Map, and an async function fulfills and rejects. The SDK made no
//   call to any replacement, results, exception types/messages and rejection identity are unchanged; every capture
//   arrives, nothing is held, and capture goes on once the built-ins are restored.
// - `shutdown`: two calls open (pending native promises) and one captured before; the `Set`, `Map`
//   and `Array` iterators replaced for SDK callers; shutdown begins, then the calls fulfil and
//   reject. The app sees both endings unchanged, the SDK called no replacement, nothing is held,
//   the call before shutdown is delivered, and neither open call captures.
// - `timers`: after startup, `setTimeout`, `clearTimeout`, `setInterval`, `clearInterval` and a
//   timer's `unref` are replaced for SDK callers while configuration answers 503, then a
//   withdrawal. Polling goes on, the SDK called no replacement, nothing is unhandled; once restored
//   and answering normally, capture resumes, and no poll follows shutdown.
// - `deadlines`: the same timer replacements while configuration requests are accepted and never
//   answered: each poll ends at its deadline, no hung request stays open, and capture resumes.
// - `restart`: a runtime reports a binding condition (a generator target), shuts down, and a new
//   one starts against a package without that Observation: the condition stays through a failed
//   poll and ends once the package applies, and the new runtime captures.
// - `accessors`: after binding, counting accessors on `Array.prototype` indices 0 to 5 (the
//   setter defines the element, as ordinary assignment would). Guarded returning and throwing
//   calls, with argument and `Map` reads, and an async return give the same results and exception
//   types and messages as the same functions unguarded in the same process; no accessor ran for the SDK,
//   every capture arrives, nothing is held.
// - `header`: ingest refuses one batch with 400; then, with the array iterator, `Math` functions,
//   `toFixed`, `RegExp.prototype.test`, `sort`, `join`, `push`, `map` and `filter` replaced for SDK
//   callers, configuration polls carry `X-Struct-Delivery` with `failure=http_400`,
//   `latest=failure` and `refused=rejected:1`, through a 503 and until a successful answer
//   acknowledges it; polling goes on, and the SDK called no replacement.
// - `tracectx`: guarded calls under span contexts set through the app's OpenTelemetry API: an
//   ordinary one, one whose ID is a getter, a Proxy, one whose flags coerce, and all-zero IDs,
//   with `RegExp.prototype.test` replaced for SDK callers. Only the ordinary one is carried; no
//   getter, trap, coercion or replacement runs.
// - `late`: with one module bound, `Map` and `Array` methods, the array iterator and numeric
//   accessors are replaced for SDK callers, then ten guarded modules are imported: none of those
//   runs, each new module captures, and the bound one keeps capturing.
// - `crypto`: with paired span definitions bound, `node:crypto`'s `randomFillSync` export is
//   replaced (and synced to ES module bindings) in ESM and CommonJS services: the SDK calls none,
//   results and exceptions are unchanged, and spans arrive with unique nonzero random trace IDs.
//
// Checks that replace built-ins count calls from the code under test (the Observations code, and
// `StructSDK.shutdown` where shutdown is tested) and list any call from elsewhere in the SDK.
// - `callback-shutdown`: a captured event waits in the ring; `push` and numeric accessors are
//   replaced; the next capture's span-context lookup starts `sdk.shutdown()`. No replacement runs,
//   the earlier event arrives exactly once, the triggering call isn't captured, nothing is held.
// - `terminal-faults`: a result-only synchronous event hits ten core faults at the terminal
//   boundary, and shutdown from terminal trace lookup. None changes the app's returned value
//   or leaves a call open. The shutdown drains the earlier and already-running events once.
// - `shutdown-timers`: `clearTimeout` replaced for SDK callers through `sdk.shutdown()`, with
//   ingest answering and then hanging: shutdown resolves within its deadline, nothing unhandled,
//   no runtime keeps the guards, and a fresh init captures.
// - `register-cycles`: five init → capture → shutdown cycles with `push` throwing for
//   `_startObservations`: the flush registry returns to its baseline every cycle, and capture
//   works after restoring.
// - `handoff`: the packed SDK's `import` and `require` entry points (two copies of the runtime) in
//   one process, in both orders. While copy A runs, copy B's init gets no runtime and its shutdown
//   leaves A capturing. Then A has a returned-promise reaction and two calls suspended at an
//   `await` open (one to fulfil, one to reject), A shuts down, a fresh B starts and opens the same
//   work, and the old work settles before the new. Values and rejection identities are unchanged,
//   only B's work after the handoff is captured, the two copies' open-call tokens are distinct,
//   settling A's work completes none of B's calls or frames, and ownership and resources are
//   released after both shutdowns.
// - `unhandled`: a guarded function returns a promise the app never handles. Guarded (with the
//   load-time entry and bound definitions) and plain (no entry) runs end the same way: the same
//   exit status and first error line; with an `unhandledRejection` listener, the listener sees the
//   original reason and the promise the call returned, and the guarded run captures the unwind.
//
// The other checks use the load-time entry, so they run on Node 22.22.3+, 24.13.1+ and 26 only;
// on other versions they are skipped.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.22.3+, 24.13.1+ or 26 (any 22 for `wasm`), npm
// registry access, and Rust (the codec and compiler run through the `node_fixtures` example).
// Run it on a Linux VM:
//   node sdks/node/scripts/observations-packed-edges/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-packed-edges-"));
const app = join(work, "app");
const SERVICE = "edges-svc";
const ENVIRONMENT = "edges";
const PACKAGE = "@acme/edges";
const ONLY = new Set((process.env.PACKED_CHECKS ?? "wasm,context,reactions,builtins,shutdown,timers,deadlines,restart,accessors,header,tracectx,late,crypto,callback-shutdown,terminal-faults,shutdown-timers,register-cycles,handoff,unhandled").split(",").map((name) => name.trim()));
// The load-time entry's Node lines (`supportsLoadTimeTransform`): 22.22.3+, 24.13.1+ and 26.
const [major, minor, patch] = process.versions.node.split(".").map(Number);
const loadTime =
  major === 26 ||
  (major === 24 && (minor > 13 || (minor === 13 && patch >= 1))) ||
  (major === 22 && (minor > 22 || (minor === 22 && patch >= 3)));
if (!loadTime) {
  for (const name of ["context", "reactions", "builtins", "shutdown", "timers", "deadlines", "restart", "accessors", "header", "tracectx", "late", "crypto", "callback-shutdown", "terminal-faults", "shutdown-timers", "register-cycles", "handoff", "unhandled"]) {
    if (ONLY.delete(name)) console.log(`SKIP ${name}: the load-time entry doesn't run on Node ${process.versions.node}`);
  }
}
const CYCLES = Number(process.env.EDGE_CYCLES ?? 4);
const MODES = ["ordinary", "callsThenThrows", "callsTwice", "throwsFirst"];
const log = (line) => console.log(line);

const target = (file, symbol) => ({ module: `${PACKAGE}/src/${file}`, symbol });
const definitions = [
  {
    observation: "obs_edges_plan",
    definition: {
      target: target("planner.mjs", "plan"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" } },
      emit: { event: { name: "edges.plan", severity: "info", attributes: { "edges.total": { field: "total" } } } },
    },
  },
  {
    observation: "obs_edges_run_enter",
    definition: {
      target: target("runner.mjs", "run"),
      at: { event: "enter" },
      capture: {
        limit: { read: "args['limit']", type: "int" },
        mode: { read: "args['options']['mode']", type: "string" },
        tag: { read: "args['options']['tags']['primary']", type: "string" },
      },
      emit: { event: { name: "edges.run.started", severity: "info", attributes: { "edges.limit": { field: "limit" }, "edges.mode": { field: "mode" }, "edges.tag": { field: "tag" } } } },
    },
  },
  {
    observation: "obs_edges_run_return",
    definition: {
      target: target("runner.mjs", "run"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" } },
      emit: { event: { name: "edges.run.result", severity: "info", attributes: { "edges.total": { field: "total" } } } },
    },
  },
  {
    observation: "obs_edges_run_unwind",
    definition: {
      target: target("runner.mjs", "run"),
      at: { event: "unwind" },
      capture: { type: { read: "exception.type", type: "string" }, message: { read: "exception.message", type: "string" } },
      emit: { event: { name: "edges.run.failed", severity: "error", attributes: { "error.type": { field: "type" }, "error.message": { field: "message" } } } },
    },
  },
  {
    observation: "obs_edges_fetch",
    definition: {
      target: target("fetcher.mjs", "fetchPlan"),
      at: { event: "return" },
      capture: { value: { read: "result", type: "int" } },
      emit: { event: { name: "edges.fetch.result", severity: "info", attributes: { "edges.value": { field: "value" } } } },
    },
  },
  {
    observation: "obs_edges_fetch_pair",
    definition: {
      target: target("fetcher.mjs", "fetchPlan"),
      start: { at: { event: "enter" }, capture: {} },
      end: { events: ["return", "unwind"] },
      on: [
        {
          at: { event: "return" },
          capture: { value: { read: "result", type: "int" } },
          emit: { event: { name: "edges.pair.finished", severity: "info", attributes: { "edges.value": { field: "value" } } } },
        },
      ],
    },
  },
  {
    observation: "obs_edges_gen",
    definition: {
      target: target("gen.mjs", "numbers"),
      at: { event: "enter" },
      capture: { x: { read: "args['x']", type: "int" } },
      emit: { event: { name: "edges.gen", severity: "info", attributes: { "edges.x": { field: "x" } } } },
    },
  },
  ...Array.from({ length: 10 }, (_, i) => ({
    observation: `obs_edges_late_${i}`,
    definition: {
      target: target(`late${i}.mjs`, "late"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" } },
      emit: { event: { name: "edges.late", severity: "info", attributes: { "edges.total": { field: "total" } } } },
    },
  })),
  {
    observation: "obs_edges_run_span",
    definition: {
      target: target("runner.mjs", "run"),
      start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: "edges.run", kind: "internal", parent: "current", attributes: { "edges.limit": { field: "limit" } } } },
    },
  },
  {
    observation: "obs_edges_legacy_span",
    definition: {
      target: target("legacy.cjs", "legacy"),
      start: { at: { event: "enter" }, capture: { n: { read: "args['n']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: "edges.legacy", kind: "internal", parent: "current", attributes: { "edges.n": { field: "n" } } } },
    },
  },
  {
    observation: "obs_edges_wait",
    definition: {
      target: target("waiter.mjs", "waitPlan"),
      at: { event: "return" },
      capture: { value: { read: "result", type: "int" } },
      emit: { event: { name: "edges.wait.result", severity: "info", attributes: { "edges.value": { field: "value" } } } },
    },
  },
  {
    observation: "obs_edges_wait_unwind",
    definition: {
      target: target("waiter.mjs", "waitPlan"),
      at: { event: "unwind" },
      capture: { message: { read: "exception.message", type: "string" } },
      emit: { event: { name: "edges.wait.failed", severity: "error", attributes: { "error.message": { field: "message" } } } },
    },
  },
  {
    observation: "obs_edges_fetch_unwind",
    definition: {
      target: target("fetcher.mjs", "fetchPlan"),
      at: { event: "unwind" },
      capture: { type: { read: "exception.type", type: "string" }, message: { read: "exception.message", type: "string" } },
      emit: { event: { name: "edges.fetch.failed", severity: "error", attributes: { "error.type": { field: "type" }, "error.message": { field: "message" } } } },
    },
  },
];
const standIn = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT, alternateWithout: ["obs_edges_gen"] });
const { api } = standIn;

const tarball = join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
mkdirSync(join(app, "src"), { recursive: true });
writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, type: "module" }));
writeFileSync(join(app, "src", "planner.mjs"), `export function plan(limit) {\n  return { total: limit * 2 };\n}\n`);
writeFileSync(
  join(app, "src", "runner.mjs"),
  `export function run(limit, options) {\n  if (limit < 0) throw new TypeError("bad plan");\n  return { total: limit * 2 };\n}\n`
);
for (let i = 0; i < 10; i++) writeFileSync(join(app, "src", `late${i}.mjs`), `export function late(n) {\n  return { total: n * ${i + 2} };\n}\n`);
writeFileSync(
  join(app, "src", "legacy.cjs"),
  `"use strict";\nfunction legacy(n) {\n  if (n < 0) throw new RangeError("bad legacy");\n  return n + 1;\n}\nmodule.exports = { legacy };\n`
);
writeFileSync(join(app, "src", "gen.mjs"), `export function* numbers(x) {\n  yield x;\n}\n`);
// An async function that returns the promise it is given: its own promise gets one reaction from
// the runtime, and settles as the given one does.
writeFileSync(join(app, "src", "fetcher.mjs"), `export async function fetchPlan(pending) {\n  return pending;\n}\n`);
// An async function suspended at an await: its call stays open until the promise settles.
writeFileSync(join(app, "src", "waiter.mjs"), `export async function waitPlan(pending) {\n  const value = await pending;\n  return value;\n}\n`);
const initOptions = (extra = "") =>
  `{ ingestKey: "sk-edges", endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)}${extra} }`;
const helpers = `
const API = ${JSON.stringify(api)};
const control = (path) => fetch(API + "/__control/" + path, { method: "POST" });
// Replaces target[key] with a function that throws, and counts, when the SDK's own code is the
// direct caller; anything else gets the original.
const counts = {};
// Where each counted call came from (the SDK frame that made it), for the report.
const sites = {};
const restores = [];
function replace(name, target, key, match = "/node_modules/@struct-ai/sdk/") {
  const descriptor = Object.getOwnPropertyDescriptor(target, key);
  const original = descriptor.value;
  let inside = false;
  counts[name] = 0;
  const replacement = function (...args) {
    if (!inside) {
      inside = true;
      let caller = "";
      try {
        caller = (new Error().stack ?? "").split("\\n")[2] ?? "";
      } finally {
        inside = false;
      }
      if (caller.includes(match)) {
        counts[name]++;
        const site = caller.trim().replace(/^at /, "").replace(/\\(?file:.*\\/@struct-ai\\/sdk\\//, "(");
        sites[name] = (sites[name] ?? "") + (sites[name] ? " | " : "") + site;
        throw new Error("replaced " + name);
      }
    }
    return Reflect.apply(original, this, args);
  };
  Object.defineProperty(target, key, { ...descriptor, value: replacement });
  restores[restores.length] = () => Object.defineProperty(target, key, descriptor);
}
const restoreAll = () => {
  for (let i = restores.length - 1; i >= 0; i--) restores[i]();
  restores.length = 0;
};
// Counting accessors on Array.prototype indices 0 to 5 that keep ordinary behaviour.
const accessorCalls = { sdk: 0 };
const installAccessors = () => {
  const kept = [];
  for (let i = 0; i < 6; i++) {
    const key = String(i);
    kept[kept.length] = [key, Object.getOwnPropertyDescriptor(Array.prototype, key)];
    Object.defineProperty(Array.prototype, key, {
      configurable: true,
      get() {
        if ((new Error().stack ?? "").split("\\n")[2]?.includes("/node_modules/@struct-ai/sdk/")) accessorCalls.sdk++;
        return undefined;
      },
      set(value) {
        if ((new Error().stack ?? "").split("\\n")[2]?.includes("/node_modules/@struct-ai/sdk/")) accessorCalls.sdk++;
        Object.defineProperty(this, key, { value, writable: true, enumerable: true, configurable: true });
      },
    });
  }
  restores[restores.length] = () => {
    for (let i = kept.length - 1; i >= 0; i--) {
      if (kept[i][1]) Object.defineProperty(Array.prototype, kept[i][0], kept[i][1]);
      else delete Array.prototype[kept[i][0]];
    }
  };
};
const timerPrototype = () => {
  const handle = setTimeout(() => undefined, 0);
  clearTimeout(handle);
  return Object.getPrototypeOf(handle);
};
const replaceTimers = () => {
  const proto = timerPrototype();
  replace("setTimeout", globalThis, "setTimeout");
  replace("clearTimeout", globalThis, "clearTimeout");
  replace("setInterval", globalThis, "setInterval");
  replace("clearInterval", globalThis, "clearInterval");
  replace("unref", proto, "unref");
};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function waitCapturing(runtime, ms) {
  for (let i = 0; i < ms / 20 && runtime && !runtime.capturingNow; i++) await sleep(20);
  return runtime?.capturingNow === true;
}
`;

writeFileSync(
  join(app, "no-wasm.cjs"),
  `"use strict";
if (process.env.DELETE_WASM === "1") delete globalThis.WebAssembly;
${helpers}
const { StructSDK } = require("@struct-ai/sdk");
(async () => {
  const off = new StructSDK();
  off.init(${initOptions(", observations: false")});
  const on = new StructSDK();
  on.init(${initOptions()});
  await on._observations?.ready;
  // Configuration is served; give it time to arrive and (if it could) bind.
  const capturing = await waitCapturing(on._observations, 3000);
  const health = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.health;
  const codes = health?.conditions instanceof Map ? [...health.conditions.values()].map((c) => c.code) : [];
  const result = { wasm: typeof globalThis.WebAssembly, offRuntime: off._observations !== undefined, onRuntime: on._observations !== undefined, capturing, codes };
  await on.shutdown(1000);
  await off.shutdown(1000);
  console.log("RESULT " + JSON.stringify(result));
})();
`
);

writeFileSync(
  join(app, "control-http.cjs"),
  `"use strict";
if (process.env.DELETE_WASM === "1") delete globalThis.WebAssembly;
import("node:http").then(() => setTimeout(() => console.log("RESULT " + JSON.stringify({ wasm: typeof globalThis.WebAssembly })), 300));
`
);

writeFileSync(
  join(app, "context.mjs"),
  `
import { context, ROOT_CONTEXT } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const odd = (run) => ({
  active: () => ROOT_CONTEXT,
  with: (_context, fn, thisArg, ...args) => run(fn, thisArg, args),
  bind: (_context, target) => target,
  enable() { return this; },
  disable() { return this; },
});
const managers = {
  ordinary: () => new AsyncLocalStorageContextManager().enable(),
  callsThenThrows: () => odd((fn, thisArg, args) => { Reflect.apply(fn, thisArg, args); throw new Error("context manager failed after the callback"); }),
  callsTwice: () => odd((fn, thisArg, args) => { Reflect.apply(fn, thisArg, args); return Reflect.apply(fn, thisArg, args); }),
  throwsFirst: () => odd(() => { throw new Error("context manager failed"); }),
};
const MODES = ${JSON.stringify(MODES)};
const CYCLES = ${CYCLES};
const results = {};
for (const [index, mode] of MODES.entries()) {
  // The previous mode's last requests reach the stand-in before this mode's window opens.
  await sleep(500);
  context.disable();
  context.setGlobalContextManager(managers[mode]());
  const result = (results[mode] = { capturing: 0, returned: 0, held: [] });
  for (let cycle = 0; cycle < CYCLES; cycle++) {
    console.log("MARK " + mode + " " + cycle + " " + Date.now());
    const sdk = new StructSDK();
    sdk.init(${initOptions()});
    const runtime = sdk._observations;
    await runtime?.ready;
    if (await waitCapturing(runtime, mode === "throwsFirst" ? 1500 : 5000)) result.capturing++;
    const call = (i) => {
      const value = index * 100000 + cycle * 1000 + i;
      if (plan(value).total === value * 2) result.returned++;
    };
    for (let i = 0; i < 5; i++) call(i);
    // One more poll (every 2 s, jittered by up to 20%) under this context manager, then more calls.
    await sleep(2600);
    for (let i = 5; i < 10; i++) call(i);
    await sdk.shutdown(2000);
    const held = runtime?.retained() ?? { invocations: 0, frames: 0 };
    if (held.invocations || held.frames) result.held.push({ cycle, ...held });
  }
}
console.log("MARK end 0 " + Date.now());
context.disable();
console.log("RESULT " + JSON.stringify(results));
`
);

writeFileSync(
  join(app, "reactions.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { fetchPlan } from "./src/fetcher.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const outstanding = () => globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.reactions?.outstanding ?? 0;
const baseline = outstanding();
let fulfil;
let fail;
const fulfilled = fetchPlan(new Promise((resolve) => (fulfil = resolve)));
const rejected = fetchPlan(new Promise((_resolve, reject) => (fail = reject)));
const attached = outstanding() - baseline;
// Replacements that throw when the SDK calls them; the app's own calls go through.
const fromSdk = () => (new Error().stack ?? "").includes("/node_modules/@struct-ai/sdk/");
const originals = { max: Math.max, min: Math.min };
const replaced = { max: 0, min: 0 };
for (const key of Object.keys(originals)) {
  Math[key] = function (...args) {
    if (fromSdk()) {
      replaced[key]++;
      throw new Error("replaced Math." + key);
    }
    return Reflect.apply(originals[key], Math, args);
  };
}
const failure = new RangeError("late");
let value;
let reason;
try {
  fulfil(7);
  fail(failure);
  value = await fulfilled;
  await rejected.catch((error) => (reason = error));
  await new Promise((resolve) => setImmediate(resolve));
  await sleep(50);
} finally {
  Object.assign(Math, originals);
}
const after = outstanding() - baseline;
const retained = runtime?.retained();
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, attached, value, sameReason: reason === failure, replaced, after, retained }));
`
);

writeFileSync(
  join(app, "builtins.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { run } from "./src/runner.mjs";
import { fetchPlan } from "./src/fetcher.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const rejection = new RangeError("rejected");
const results = [];
const thrown = [];
let fetched;
let rejected;
replace("Map.get", Map.prototype, "get");
replace("Map.set", Map.prototype, "set");
replace("Map.has", Map.prototype, "has");
replace("Map.delete", Map.prototype, "delete");
replace("Map.iterator", Map.prototype, Symbol.iterator);
replace("Set.add", Set.prototype, "add");
replace("Set.has", Set.prototype, "has");
replace("Set.delete", Set.prototype, "delete");
replace("Set.iterator", Set.prototype, Symbol.iterator);
replace("Array.push", Array.prototype, "push");
replace("Array.pop", Array.prototype, "pop");
replace("Array.shift", Array.prototype, "shift");
replace("Array.iterator", Array.prototype, Symbol.iterator);
replace("BigInt", globalThis, "BigInt");
try {
  for (let i = 0; i < 20; i++) {
    results[i] = run(i, { mode: "fast", tags: new Map([["primary", "blue"]]) }).total;
    try {
      run(-1, {});
    } catch (error) {
      thrown[i] = error;
    }
  }
  fetched = await fetchPlan(Promise.resolve(4));
  await fetchPlan(Promise.reject(rejection)).catch((error) => (rejected = error));
} finally {
  restoreAll();
}
const retained = runtime?.retained();
const after = run(5, { mode: "after" }).total;
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({
  capturing,
  counts,
  results: results.every((total, i) => total === i * 2) && results.length === 20,
  thrown: thrown.length === 20 && thrown.every((error) => error instanceof TypeError && error.message === "bad plan"),
  fetched,
  sameRejection: rejected === rejection,
  retained,
  after,
}));
`
);

writeFileSync(
  join(app, "shutdown.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { fetchPlan } from "./src/fetcher.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const before = await fetchPlan(Promise.resolve(5));
let fulfil;
let fail;
const open1 = fetchPlan(new Promise((resolve) => (fulfil = resolve)));
const open2 = fetchPlan(new Promise((_resolve, reject) => (fail = reject)));
const frames = runtime?.retained().frames;
replace("Set.iterator", Set.prototype, Symbol.iterator);
replace("Map.iterator", Map.prototype, Symbol.iterator);
replace("Array.iterator", Array.prototype, Symbol.iterator);
const failure = new RangeError("late");
let value;
let reason;
let retained;
try {
  // Shutdown stops capture and unbinds before its first await; the calls end right after.
  const shutdown = sdk.shutdown(3000);
  fulfil(11);
  fail(failure);
  value = await open1;
  await open2.catch((error) => (reason = error));
  await shutdown;
  retained = runtime?.retained();
} finally {
  restoreAll();
}
console.log("RESULT " + JSON.stringify({ capturing, before, frames, counts, sites, value, sameReason: reason === failure, retained }));
`
);

writeFileSync(
  join(app, "timers.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
replaceTimers();
const unhandled = [];
process.on("unhandledRejection", (reason) => unhandled.push(String(reason)));
try {
  // Withdrawn first (polls every 2 s), then unavailable (503s back off).
  for (const mode of ["disabled", "unavailable"]) {
    await control("config?mode=" + mode);
    console.log("MARK " + mode + " " + Date.now());
    await sleep(6000);
  }
  console.log("MARK replaced-end " + Date.now());
} finally {
  restoreAll();
}
await control("config?mode=ok");
const recovered = await waitCapturing(runtime, 30000);
const total = plan(21).total;
await sdk.shutdown(2000);
console.log("MARK shutdown " + Date.now());
await sleep(3000);
console.log("RESULT " + JSON.stringify({ capturing, counts, recovered, total, unhandled }));
`
);

writeFileSync(
  join(app, "deadlines.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const hung = async () => (await (await fetch(API + "/__control/hung")).json()).hung;
replaceTimers();
const unhandled = [];
process.on("unhandledRejection", (reason) => unhandled.push(String(reason)));
// Hung configuration requests still open, sampled every second for 20 s.
const samples = [];
try {
  await control("config?mode=hang");
  console.log("MARK hang " + Date.now());
  for (let i = 0; i < 20; i++) {
    await sleep(1000);
    samples[samples.length] = await hung();
  }
  console.log("MARK hang-end " + Date.now());
} finally {
  restoreAll();
}
await control("config?mode=ok");
const recovered = await waitCapturing(runtime, 20000);
const total = plan(22).total;
await sdk.shutdown(2000);
const hungAfter = await hung();
console.log("RESULT " + JSON.stringify({ capturing, counts, samples, hungAfter, recovered, total, unhandled }));
`
);

writeFileSync(
  join(app, "restart.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
import { numbers } from "./src/gen.mjs";
${helpers}
void numbers;
const KEY = "binding:obs_edges_gen";
const condition = () => {
  const found = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.health?.conditions?.get(KEY);
  return found === undefined ? "none" : found.cleared ? "cleared" : "active";
};
const first = new StructSDK();
first.init(${initOptions()});
await first._observations?.ready;
const firstCapturing = await waitCapturing(first._observations, 5000);
const reported = condition();
await first.shutdown(2000);
const afterShutdown = condition();
await control("package?which=b");
await control("config?mode=unavailable");
const second = new StructSDK();
second.init(${initOptions()});
const runtime = second._observations;
await runtime?.ready;
// The first poll (within one interval) fails.
await sleep(2500);
const afterFailedPoll = condition();
await control("config?mode=ok");
const capturing = await waitCapturing(runtime, 10000);
const afterApply = condition();
const total = plan(23).total;
await second.shutdown(2000);
console.log("RESULT " + JSON.stringify({ firstCapturing, reported, afterShutdown, afterFailedPoll, capturing, afterApply, total }));
`
);

writeFileSync(
  join(app, "accessors.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { run } from "./src/runner.mjs";
import { fetchPlan } from "./src/fetcher.mjs";
import * as plain from "plain-runner";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
// One pass of the same calls; compare results and exception types/messages.
const scenario = async (impl, fetcher) => {
  const out = [];
  for (let i = 0; i < 10; i++) {
    let threw = "none";
    try {
      impl(-1, {});
    } catch (error) {
      threw = error instanceof TypeError ? error.message : "other";
    }
    out[out.length] = [impl(i, { mode: "fast", tags: new Map([["primary", "blue"]]) }).total, threw];
  }
  out[out.length] = [await fetcher(Promise.resolve(4))];
  return JSON.stringify(out);
};
const ownAccessorCalls = { sdk: 0, other: 0 };
const saved = [];
for (let i = 0; i < 6; i++) {
  const key = String(i);
  saved[saved.length] = [key, Object.getOwnPropertyDescriptor(Array.prototype, key)];
  Object.defineProperty(Array.prototype, key, {
    configurable: true,
    get() {
      if ((new Error().stack ?? "").split("\\n")[2]?.includes("/node_modules/@struct-ai/sdk/")) ownAccessorCalls.sdk++;
      return undefined;
    },
    set(value) {
      if ((new Error().stack ?? "").split("\\n")[2]?.includes("/node_modules/@struct-ai/sdk/")) ownAccessorCalls.sdk++;
      else ownAccessorCalls.other++;
      Object.defineProperty(this, key, { value, writable: true, enumerable: true, configurable: true });
    },
  });
}
let guarded;
let unguarded;
let retained;
try {
  guarded = await scenario(run, fetchPlan);
  unguarded = await scenario(plain.run, plain.fetchPlan);
  retained = runtime?.retained();
} finally {
  for (let i = 0; i < saved.length; i++) {
    const [key, descriptor] = saved[i];
    if (descriptor) Object.defineProperty(Array.prototype, key, descriptor);
    else delete Array.prototype[key];
  }
}
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, accessorCalls: ownAccessorCalls, same: guarded === unguarded, guarded, retained }));
`
);

writeFileSync(
  join(app, "header.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
// One batch, refused with 400.
await control("ingest?mode=reject");
const total = plan(30).total;
await sdk.flush(3000);
await control("ingest?mode=ok");
replace("Array.iterator", Array.prototype, Symbol.iterator);
for (const key of ["min", "max", "round", "floor"]) replace("Math." + key, Math, key);
replace("toFixed", Number.prototype, "toFixed");
replace("RegExp.test", RegExp.prototype, "test");
for (const key of ["sort", "join", "push", "map", "filter"]) replace("Array." + key, Array.prototype, key);
try {
  // Unavailable first: the header repeats until a configuration answer succeeds.
  await control("config?mode=unavailable");
  console.log("MARK unavailable " + Date.now());
  await sleep(5000);
  await control("config?mode=ok");
  console.log("MARK ok " + Date.now());
  // Long enough to outlast the backoff the 503s built up (it can pass 8 s), then two more polls.
  await sleep(14000);
  console.log("MARK end " + Date.now());
} finally {
  restoreAll();
}
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, total, counts, sites }));
`
);

writeFileSync(
  join(app, "tracectx.mjs"),
  `
import { context, trace } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { StructSDK } from "@struct-ai/sdk";
import { run } from "./src/runner.mjs";
${helpers}
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const touched = { getter: 0, trap: 0, coercion: 0 };
const ordinary = { traceId: "0af7651916cd43dd8448eb211c80319c", spanId: "b7ad6b7169203331", traceFlags: 1 };
const contexts = [
  ordinary,
  { get traceId() { touched.getter++; return ordinary.traceId; }, spanId: ordinary.spanId, traceFlags: 1 },
  new Proxy(ordinary, {
    get(t, k, r) { touched.trap++; return Reflect.get(t, k, r); },
    getOwnPropertyDescriptor(t, k) { touched.trap++; return Reflect.getOwnPropertyDescriptor(t, k); },
  }),
  { traceId: ordinary.traceId, spanId: ordinary.spanId, traceFlags: { valueOf() { touched.coercion++; return 1; } } },
  { traceId: "00000000000000000000000000000000", spanId: "0000000000000000", traceFlags: 1 },
];
replace("RegExp.test", RegExp.prototype, "test");
const results = [];
try {
  for (let i = 0; i < contexts.length; i++) {
    results[i] = context.with(trace.setSpanContext(context.active(), contexts[i]), () => run(i + 1, {})).total;
  }
} finally {
  restoreAll();
}
const retained = runtime?.retained();
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, touched, counts, results, retained }));
`
);

writeFileSync(
  join(app, "late.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
// Replaced for the runtime's own calls: the load-time entry (which guards each module as it loads)
// keeps the originals, so the modules arrive guarded and their registration is what's tested.
const RUNTIME = "/observations/runtime/";
for (const key of ["get", "set", "has"]) replace("Map." + key, Map.prototype, key, RUNTIME);
for (const key of ["push", "includes", "slice", "map", "filter", "some", "every", "fill", "sort"]) replace("Array." + key, Array.prototype, key, RUNTIME);
replace("Array.iterator", Array.prototype, Symbol.iterator, RUNTIME);
installAccessors();
const totals = [];
let existing;
try {
  for (let i = 0; i < 10; i++) {
    const mod = await import("./src/late" + i + ".mjs");
    totals[i] = mod.late(10).total;
  }
  existing = plan(9).total;
} finally {
  restoreAll();
}
const retained = runtime?.retained();
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, counts, sites, accessorCalls, totals, existing, retained }));
`
);

const cryptoBody = (requireLine, importRunner) => `
${requireLine}
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const crypto = require("node:crypto");
const original = crypto.randomFillSync;
let replacementCalls = 0;
crypto.randomFillSync = function (...args) {
  replacementCalls++;
  return Reflect.apply(original, this, args);
};
require("node:module").syncBuiltinESMExports();
const results = [];
let thrown = 0;
try {
  ${importRunner}
  for (let i = 0; i < 5; i++) {
    results[results.length] = call(i);
    try {
      call(-1);
    } catch (error) {
      if (error instanceof RangeError || error instanceof TypeError) thrown++;
    }
  }
  await sdk.flush(3000);
} finally {
  crypto.randomFillSync = original;
  require("node:module").syncBuiltinESMExports();
}
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ capturing, replacementCalls, results, thrown }));
`;
writeFileSync(
  join(app, "crypto-esm.mjs"),
  cryptoBody(
    `import { createRequire } from "node:module";\nconst require = createRequire(import.meta.url);\nimport { StructSDK } from "@struct-ai/sdk";\nimport { run } from "./src/runner.mjs";`,
    `const call = (n) => run(n, {}).total;`
  )
);
writeFileSync(
  join(app, "crypto-cjs.cjs"),
  `(async () => {\n` +
    cryptoBody(`const { StructSDK } = require("@struct-ai/sdk");`, `const { legacy } = require("./src/legacy.cjs");\n  const call = (n) => legacy(n);`) +
    `\n})();\n`
);

writeFileSync(
  join(app, "callback-shutdown.mjs"),
  `
import { context, ROOT_CONTEXT } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { StructSDK } from "@struct-ai/sdk";
import { run } from "./src/runner.mjs";
${helpers}
// An ordinary manager whose active() starts shutdown once when armed (an app's callback could).
const base = new AsyncLocalStorageContextManager().enable();
let armed = false;
let shutdown;
const manager = {
  active() {
    if (armed) {
      armed = false;
      shutdown = sdk.shutdown(3000);
    }
    return base.active();
  },
  with: (c, fn, thisArg, ...args) => base.with(c, fn, thisArg, ...args),
  bind: (c, t) => base.bind(c, t),
  enable() { return this; },
  disable() { base.disable(); return this; },
};
context.setGlobalContextManager(manager);
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = await waitCapturing(runtime, 5000);
const before = run(3, {}).total;
replace("Array.push", Array.prototype, "push");
installAccessors();
let triggering;
try {
  armed = true;
  triggering = run(4, {}).total;
} finally {
  restoreAll();
}
await shutdown;
const retained = runtime?.retained();
console.log("RESULT " + JSON.stringify({ capturing, before, triggering, counts, accessorCalls, started: shutdown !== undefined, retained }));
`
);

writeFileSync(
  join(app, "terminal-faults.mjs"),
  `
import assert from "node:assert/strict";
import { context } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const mode = process.env.TERMINAL_CASE;
const sdk = new StructSDK();
const manager = new AsyncLocalStorageContextManager().enable();
const active = manager.active.bind(manager);
let armed = false;
let reentered = false;
let shutdown;
manager.active = () => {
  if (armed) {
    armed = false;
    reentered = depth !== 1 || plan(99).total !== 198;
    shutdown = sdk.shutdown(3000);
  }
  return active();
};
context.setGlobalContextManager(manager);
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime.ready;
assert.equal(await waitCapturing(runtime, 5000), true);
const site = runtime.modules.find((m) => m.file.endsWith("/planner.mjs"));
assert.equal(site.slots[0] >>> 30, 3, "a tagged result-only slot");
const core = runtime.core;
const terminal = core.terminal.bind(core);
const drain = core.drain.bind(core);
let selected;
let faults = 0;
let terminals = 0;
let depth = 0;
core.terminal = (reference, kind, value, at) => {
  terminals++;
  if (value?.total === 8) {
    selected = value;
    if (mode === "fault") {
      faults++;
      throw new Error("terminal failed");
    }
  }
  if (depth !== 0) reentered = true;
  depth++;
  try { return terminal(reference, kind, value, at); } finally { depth--; }
};
core.drain = () => {
  if (depth !== 0) reentered = true;
  return drain();
};
let code;
if (mode === "shutdown") {
  assert.equal(plan(3).total, 6);
  armed = true;
  assert.equal(plan(4), selected);
  assert.ok(shutdown);
  await shutdown;
  assert.equal(reentered, false);
  assert.equal(terminals, 2);
} else {
  for (let i = 0; i < 10; i++) {
    assert.equal(runtime.capturingNow, true);
    assert.equal(plan(4), selected);
    assert.deepEqual(runtime.retained(), {invocations:0, frames:0});
  }
  assert.equal(faults, 10);
  assert.equal(terminals, 10);
  code = globalThis[Symbol.for("@struct-ai/sdk.state/1")].observations.health.conditions.get("process:core").code;
  assert.equal(code, "repeated_faults");
  await sdk.shutdown(3000);
}
assert.equal(runtime.capturingNow, false);
assert.equal(plan(6).total, 12);
assert.equal(terminals, mode === "shutdown" ? 2 : 10);
assert.deepEqual(runtime.retained(), {invocations:0, frames:0});
console.log("RESULT " + JSON.stringify({ mode, code, faults, terminals, reentered, retained:runtime.retained() }));
`
);

writeFileSync(
  join(app, "shutdown-timers.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const unhandled = [];
process.on("unhandledRejection", (reason) => unhandled.push(String(reason)));
const durations = [];
const owners = [];
for (const ingest of ["ok", "stall"]) {
  await control("ingest?mode=" + ingest);
  const sdk = new StructSDK();
  sdk.init(${initOptions()});
  await sdk._observations?.ready;
  await waitCapturing(sdk._observations, 5000);
  plan(31);
  replace("clearTimeout." + ingest, globalThis, "clearTimeout");
  const started = Date.now();
  try {
    await sdk.shutdown(1500);
  } finally {
    restoreAll();
  }
  durations[durations.length] = Date.now() - started;
  owners[owners.length] = globalThis[Symbol.for("struct.observations.runtime/1")]?.owner !== undefined;
}
await control("ingest?mode=ok");
const fresh = new StructSDK();
fresh.init(${initOptions()});
await fresh._observations?.ready;
const capturing = await waitCapturing(fresh._observations, 5000);
const total = plan(32).total;
await fresh.shutdown(2000);
console.log("RESULT " + JSON.stringify({ counts, sites, durations, owners, capturing, total, unhandled }));
`
);

writeFileSync(
  join(app, "register-cycles.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { plan } from "./src/planner.mjs";
${helpers}
const registrySize = () => globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.flushables?.size ?? 0;
const baseline = registrySize();
const sizes = [];
for (let i = 0; i < 5; i++) {
  replace("push.startObservations", Array.prototype, "push", "_startObservations");
  try {
    const sdk = new StructSDK();
    sdk.init(${initOptions()});
    await sdk._observations?.ready;
    await sdk.shutdown(1000);
  } finally {
    restoreAll();
  }
  sizes[sizes.length] = registrySize() - baseline;
}
const sdk = new StructSDK();
sdk.init(${initOptions()});
await sdk._observations?.ready;
const capturing = await waitCapturing(sdk._observations, 5000);
const total = plan(33).total;
const during = registrySize() - baseline;
await sdk.shutdown(2000);
console.log("RESULT " + JSON.stringify({ counts, sizes, capturing, total, during, after: registrySize() - baseline }));
`
);

writeFileSync(
  join(app, "unhandled.mjs"),
  `
import { StructSDK } from "@struct-ai/sdk";
import { fetchPlan } from "./src/fetcher.mjs";
${helpers}
const sdk = new StructSDK();
sdk.init(${initOptions()});
const runtime = sdk._observations;
await runtime?.ready;
const capturing = process.env.GUARDED === "1" ? await waitCapturing(runtime, 5000) : false;
const rejection = new RangeError("boom");
let returned;
const seen = [];
if (process.env.LISTEN === "1") process.on("unhandledRejection", (reason, promise) => seen.push({ sameReason: reason === rejection, samePromise: promise === returned }));
returned = fetchPlan(Promise.reject(rejection));
setTimeout(async () => {
  await sdk.flush(2000);
  console.log("RESULT " + JSON.stringify({ capturing, seen }));
  await sdk.shutdown(2000);
}, 300);
`
);
execFileSync("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"], { cwd: app, stdio: "inherit" });
// An unguarded copy of the runner (a dependency, so the load-time entry leaves it alone), written
// after the install so npm doesn't prune it.
mkdirSync(join(app, "node_modules", "plain-runner"), { recursive: true });
writeFileSync(join(app, "node_modules", "plain-runner", "package.json"), JSON.stringify({ name: "plain-runner", version: "1.0.0", type: "module", main: "index.mjs" }));
writeFileSync(
  join(app, "handoff.mjs"),
  `
import { createRequire } from "node:module";
import * as esm from "@struct-ai/sdk";
import { fetchPlan } from "./src/fetcher.mjs";
import { waitPlan } from "./src/waiter.mjs";
${helpers}
const cjs = createRequire(import.meta.url)("@struct-ai/sdk");
const [First, Second] = process.env.HANDOFF === "cjs-first" ? [cjs.StructSDK, esm.StructSDK] : [esm.StructSDK, cjs.StructSDK];
const out = { distinctCopies: First !== Second };
// One copy's open work: a returned-promise reaction (fetchPlan) and two calls suspended at an
// await (waitPlan), one to fulfil and one to reject.
function open(base) {
  const settle = {};
  const failure = new RangeError(base === 200 ? "old work" : "new work");
  const calls = [
    fetchPlan(new Promise((resolve) => (settle.fetch = () => resolve(base + 1)))),
    waitPlan(new Promise((resolve) => (settle.wait = () => resolve(base + 2)))),
    waitPlan(new Promise((_resolve, reject) => (settle.fail = () => reject(failure)))),
  ];
  return {
    async finish() {
      settle.fetch();
      settle.wait();
      settle.fail();
      const fetched = await calls[0];
      const waited = await calls[1];
      let same = false;
      await calls[2].catch((error) => (same = error === failure));
      return { fetched, waited, same };
    },
  };
}
const a = new First();
a.init(${initOptions()});
const ra = a._observations;
await ra?.ready;
out.aCapturing = await waitCapturing(ra, 5000);
// Copy B can't take ownership while A runs, and shutting it down leaves A capturing.
const blocked = new Second();
blocked.init(${initOptions()});
out.blockedRuntime = blocked._observations !== undefined;
await blocked.shutdown(2000);
out.aStillCapturing = ra?.capturingNow === true;
out.aBefore = await fetchPlan(Promise.resolve(101));
const oldWork = open(200);
out.aTokens = ra?.openTokens() ?? [];
out.aFrames = ra?.retained().frames;
await a.shutdown(3000);
// A fresh B takes over and opens the same work.
const b = new Second();
b.init(${initOptions()});
const rb = b._observations;
await rb?.ready;
out.bCapturing = await waitCapturing(rb, 5000);
const newWork = open(300);
out.bTokens = rb?.openTokens() ?? [];
out.bFrames = rb?.retained().frames;
out.bOpen = rb?.retained().invocations;
// The old work settles first: it must complete none of B's calls or frames.
out.old = await oldWork.finish();
await sleep(50);
out.bFramesAfterOld = rb?.retained().frames;
out.bOpenAfterOld = rb?.retained().invocations;
out.aRetained = ra?.retained();
out.new = await newWork.finish();
await b.shutdown(3000);
out.bRetained = rb?.retained();
out.owner = globalThis[Symbol.for("struct.observations.runtime/1")]?.owner !== undefined;
console.log("RESULT " + JSON.stringify(out));
`
);

writeFileSync(
  join(app, "node_modules", "plain-runner", "index.mjs"),
  `export function run(limit, options) {\n  if (limit < 0) throw new TypeError("bad plan");\n  return { total: limit * 2 };\n}\nexport async function fetchPlan(pending) {\n  return pending;\n}\n`
);

/** Runs one child; resolves its status, output, RESULT line, and the requests and batches it caused. */
async function run(label, args, env = {}) {
  const fromRequest = standIn.requests.length;
  const fromBatch = standIn.batches.length;
  const out = await new Promise((resolve) => {
    const child = spawn(process.execPath, ["--unhandled-rejections=throw", ...args], { cwd: app, env: { ...process.env, ...env } });
    let stdout = "";
    let stderr = "";
    const timer = setTimeout(() => child.kill("SIGKILL"), 180_000);
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("close", (status, signal) => {
      clearTimeout(timer);
      resolve({ status, signal, stdout, stderr });
    });
  });
  // Batches sent during shutdown arrive just after the child exits.
  await new Promise((resolve) => setTimeout(resolve, 300));
  const result = JSON.parse(/^RESULT (.*)$/m.exec(out.stdout)?.[1] ?? "null");
  const requests = standIn.requests.slice(fromRequest);
  const batches = standIn.batches.slice(fromBatch);
  const events = batches.flatMap((batch, i) => standIn.decode(batch.body, `${label}-${i}`).events ?? []);
  log(`${label}: exit ${out.status}${out.signal ? ` (${out.signal})` : ""}; ${requests.filter((r) => r.path.endsWith("/config")).length} configuration requests, ${batches.length} batches, ${events.length} events; result ${JSON.stringify(result)}`);
  if (out.status !== 0 && !label.startsWith("unhandled") && !label.endsWith("control")) log(`${label} stderr: ${out.stderr.slice(-2000)}`);
  return { ...out, result, requests, batches, events };
}

const checks = {};
/** Counted call sites from a child's `sites`, split into those under `area` and the rest (listed). */
const sitesIn = (label, r, area) => {
  const all = Object.entries(r?.sites ?? {}).flatMap(([name, list]) => String(list).split(" | ").map((site) => `${name} at ${site}`));
  const inside = all.filter((site) => area.some((part) => site.includes(part)));
  const outside = [...new Set(all.filter((site) => !area.some((part) => site.includes(part))))];
  if (outside.length > 0) log(`  ${label}: replaced built-ins called outside the code under test: ${JSON.stringify(outside)}`);
  return inside;
};
const check = (name, ok) => (checks[name] = Boolean(ok));
const firstError = (stderr) => /^(\w*Error): .*$/m.exec(stderr)?.[0];

if (ONLY.has("wasm")) {
  for (const [label, args, env] of [
    ["no-wasm deleted", ["no-wasm.cjs"], { DELETE_WASM: "1" }],
    ["no-wasm jitless", ["--jitless", "no-wasm.cjs"], {}],
  ]) {
    const control = await run(`${label} control`, [...args.slice(0, -1), "control-http.cjs"], env);
    if (control.status !== 0) {
      log(`  ${label}: without the SDK, importing node:http as an ES module already fails here: ${firstError(control.stderr)}`);
      check(`${label}: not applicable on Node ${process.versions.node} (the control without the SDK fails the same way)`, true);
      continue;
    }
    const child = await run(label, args, env);
    const r = child.result;
    check(`${label}: CommonJS require exits 0 with no unhandled rejection`, child.status === 0 && r !== null);
    check(`${label}: WebAssembly is absent`, r?.wasm === "undefined");
    check(`${label}: Observations off gets no runtime`, r?.offRuntime === false);
    check(`${label}: Observations on starts a runtime that captures without WebAssembly`, r?.onRuntime === true && r?.capturing === true && !r?.codes.includes("webassembly_unavailable"));
  }
}

if (ONLY.has("context")) {
  const child = await run("context managers", ["--import", "@struct-ai/sdk/observations", "context.mjs"]);
  const r = child.result;
  check("context managers: every cycle finishes and the process exits 0", child.status === 0 && r !== null);
  const marks = [...child.stdout.matchAll(/^MARK (\S+) (\d+) (\d+)$/gm)].map((m) => ({ mode: m[1], cycle: Number(m[2]), at: Number(m[3]) }));
  const windowOf = (mode, cycle) => {
    const index = marks.findIndex((m) => m.mode === mode && m.cycle === cycle);
    return index < 0 ? null : { from: marks[index].at, to: marks[index + 1]?.at ?? Infinity };
  };
  const inWindow = (at, w) => w !== null && at >= w.from && at < w.to;
  for (const [index, mode] of MODES.entries()) {
    const stats = r?.[mode];
    const values = (event) => Number(event.fields["edges.total"]?.int ?? -1) / 2;
    const seen = child.events.filter((e) => e.event === "edges.plan" && Math.floor(values(e) / 100000) === index).map(values).sort((a, b) => a - b);
    const configs = [];
    let posts = 0;
    for (let cycle = 0; cycle < CYCLES; cycle++) {
      const w = windowOf(mode, cycle);
      const times = child.requests.filter((q) => q.path.endsWith("/config") && inWindow(q.at, w)).map((q) => q.at);
      configs.push(times);
      posts += child.requests.filter((q) => q.path === "/v1/observations/batches" && inWindow(q.at, w)).length;
    }
    const gaps = configs.flatMap((times) => times.slice(1).map((at, i) => at - times[i]));
    log(`  ${mode}: capturing ${stats?.capturing}/${CYCLES} cycles, configuration requests per cycle ${JSON.stringify(configs.map((t) => t.length))}, smallest gap between polls ${gaps.length ? Math.min(...gaps) : "-"} ms, batches ${posts}, events ${seen.length}`);
    check(`${mode}: every guarded call returned as written`, stats?.returned === CYCLES * 10);
    check(`${mode}: nothing held after any shutdown`, stats?.held.length === 0);
    if (mode === "throwsFirst") {
      check(`${mode}: no configuration request or batch, and nothing captures`, stats?.capturing === 0 && configs.every((t) => t.length === 0) && posts === 0 && seen.length === 0);
      continue;
    }
    const expected = [];
    for (let cycle = 0; cycle < CYCLES; cycle++) for (let i = 0; i < 10; i++) expected.push(index * 100000 + cycle * 1000 + i);
    check(`${mode}: every cycle captures`, stats?.capturing === CYCLES);
    check(`${mode}: every cycle polls at least twice, never two requests for one poll`, configs.every((t) => t.length >= 2) && gaps.every((gap) => gap >= 500));
    check(`${mode}: every guarded event arrives exactly once`, JSON.stringify(seen) === JSON.stringify(expected));
  }
}

if (ONLY.has("reactions")) {
  const child = await run("reactions", ["--import", "@struct-ai/sdk/observations", "reactions.mjs"]);
  const r = child.result;
  check("reactions: exits 0 with no unhandled rejection", child.status === 0 && r !== null);
  check("reactions: configuration bound and two reactions attached", r?.capturing === true && r?.attached === 2);
  check("reactions: the app sees the value and the rejection unchanged", r?.value === 7 && r?.sameReason === true);
  check("reactions: the SDK made no call to the replaced Math.max or Math.min", r?.replaced.max === 0 && r?.replaced.min === 0);
  check("reactions: the reaction count returns to where it was, and nothing is held", r?.after === 0 && r?.retained?.invocations === 0 && r?.retained?.frames === 0);
  check(
    "reactions: both endings are captured",
    child.events.some((e) => e.event === "edges.fetch.result" && e.fields["edges.value"]?.int === "7") &&
      child.events.some((e) => e.event === "edges.fetch.failed" && e.fields["error.type"]?.string === "RangeError" && e.fields["error.message"]?.string === "late")
  );
}

if (ONLY.has("builtins")) {
  const child = await run("replaced built-ins", ["--import", "@struct-ai/sdk/observations", "builtins.mjs"]);
  const r = child.result;
  const count = (name) => child.events.filter((e) => e.event === name).length;
  log(`  events: started ${count("edges.run.started")}, result ${count("edges.run.result")}, failed ${count("edges.run.failed")}, fetch ${count("edges.fetch.result")}/${count("edges.fetch.failed")}`);
  check("replaced built-ins: exits 0 with configuration bound", child.status === 0 && r?.capturing === true);
  check("replaced built-ins: the SDK called none of the replacements", r !== null && Object.values(r.counts).every((n) => n === 0));
  check("replaced built-ins: results, exception types/messages and rejection identity are unchanged", r?.results === true && r?.thrown === true && r?.fetched === 4 && r?.sameRejection === true && r?.after === 10);
  check("replaced built-ins: nothing is held", r?.retained?.invocations === 0 && r?.retained?.frames === 0);
  check(
    "replaced built-ins: every capture arrives (20 returns and 20 throws, Map and object reads), and capture goes on once restored",
    count("edges.run.started") === 41 &&
      count("edges.run.result") === 21 &&
      count("edges.run.failed") === 20 &&
      child.events.filter((e) => e.event === "edges.run.started" && e.fields["edges.tag"]?.string === "blue" && e.fields["edges.mode"]?.string === "fast").length === 20 &&
      child.events.some((e) => e.event === "edges.run.started" && e.fields["edges.mode"]?.string === "after") &&
      child.events.some((e) => e.event === "edges.fetch.result" && e.fields["edges.value"]?.int === "4") &&
      child.events.some((e) => e.event === "edges.fetch.failed" && e.fields["error.message"]?.string === "rejected")
  );
}

if (ONLY.has("shutdown")) {
  const child = await run("shutdown with iterators replaced", ["--import", "@struct-ai/sdk/observations", "shutdown.mjs"]);
  const r = child.result;
  const values = (name) => child.events.filter((e) => e.event === name).map((e) => e.fields["edges.value"]?.int);
  check("shutdown: exits 0 with configuration bound and two calls open", child.status === 0 && r?.capturing === true && r?.frames > 0);
  check("shutdown: the Observations code and StructSDK.shutdown called none of the replaced iterators", r !== null && sitesIn("shutdown", r, ["observations/", "StructSDK.shutdown", "_dropFlushables"]).length === 0);
  check("shutdown: the app sees both endings unchanged", r?.value === 11 && r?.sameReason === true && r?.before === 5);
  check("shutdown: nothing is held after shutdown", r?.retained?.invocations === 0 && r?.retained?.frames === 0);
  check("shutdown: the call before shutdown is delivered", values("edges.fetch.result").includes("5"));
  check(
    "shutdown: neither open call captures",
    !values("edges.fetch.result").includes("11") && !values("edges.pair.finished").includes("11") && !child.events.some((e) => e.event === "edges.fetch.failed")
  );
}

if (ONLY.has("timers")) {
  const child = await run("timers replaced", ["--import", "@struct-ai/sdk/observations", "timers.mjs"]);
  const r = child.result;
  const mark = (name) => Number(new RegExp(`^MARK ${name} (\\d+)$`, "m").exec(child.stdout)?.[1] ?? NaN);
  const configs = child.requests.filter((q) => q.path.endsWith("/config"));
  const during = (from, to) => configs.filter((q) => q.at >= from && q.at < to).length;
  const disabled = during(mark("disabled"), mark("unavailable"));
  const unavailable = during(mark("unavailable"), mark("replaced-end"));
  log(`  polls with timers replaced: ${unavailable} while unavailable, ${disabled} while withdrawn; after shutdown ${configs.filter((q) => q.at > mark("shutdown")).length}`);
  check("timers: exits 0 with no unhandled rejection", child.status === 0 && r !== null && r.unhandled.length === 0);
  check("timers: the SDK called none of the replaced timer functions", r !== null && Object.values(r.counts).every((n) => n === 0));
  check("timers: polling goes on while withdrawn and while unavailable", disabled >= 2 && unavailable >= 1);
  check("timers: once restored and answering, capture resumes", r?.capturing === true && r?.recovered === true && r?.total === 42 && child.events.some((e) => e.event === "edges.plan" && e.fields["edges.total"]?.int === "42"));
  check("timers: no poll after shutdown", configs.every((q) => q.at <= mark("shutdown")));
}

if (ONLY.has("deadlines")) {
  const child = await run("deadlines with timers replaced", ["--import", "@struct-ai/sdk/observations", "deadlines.mjs"]);
  const r = child.result;
  const mark = (name) => Number(new RegExp(`^MARK ${name} (\\d+)$`, "m").exec(child.stdout)?.[1] ?? NaN);
  const polls = child.requests.filter((q) => q.path.endsWith("/config") && q.at >= mark("hang") && q.at < mark("hang-end")).length;
  log(`  hung requests open, each second: ${JSON.stringify(r?.samples)}; configuration requests in those 20 s: ${polls}; open after shutdown: ${r?.hungAfter}`);
  check("deadlines: exits 0 with no unhandled rejection", child.status === 0 && r !== null && r.unhandled.length === 0);
  check("deadlines: the SDK called none of the replaced timer functions", r !== null && Object.values(r.counts).every((n) => n === 0));
  check(
    "deadlines: each hung poll ends at its deadline and the next one starts (never more than one open)",
    Array.isArray(r?.samples) && r.samples.some((n) => n >= 1) && r.samples.every((n) => n <= 1) && polls >= 2
  );
  check("deadlines: no hung request stays open after shutdown", r?.hungAfter === 0);
  check("deadlines: once answering, capture resumes", r?.recovered === true && r?.total === 44 && child.events.some((e) => e.event === "edges.plan" && e.fields["edges.total"]?.int === "44"));
}

if (ONLY.has("restart")) {
  const child = await run("restart without an Observation", ["--import", "@struct-ai/sdk/observations", "restart.mjs"]);
  const r = child.result;
  check("restart: the first runtime reports the binding condition", child.status === 0 && r?.firstCapturing === true && r?.reported === "active");
  check("restart: the condition stays through shutdown and a failed poll", r?.afterShutdown === "active" && r?.afterFailedPoll === "active");
  check("restart: it ends once the package without it applies", r?.capturing === true && (r?.afterApply === "cleared" || r?.afterApply === "none"));
  check("restart: the new runtime captures", r?.total === 46 && child.events.some((e) => e.event === "edges.plan" && e.fields["edges.total"]?.int === "46"));
}

if (ONLY.has("handoff")) {
  for (const order of ["esm-first", "cjs-first"]) {
    const label = `handoff ${order === "esm-first" ? "import then require" : "require then import"}`;
    const child = await run(label, ["--import", "@struct-ai/sdk/observations", "handoff.mjs"], { HANDOFF: order });
    const r = child.result;
    const values = (name) => child.events.filter((e) => e.event === name).map((e) => e.fields["edges.value"]?.int);
    const messages = (name) => child.events.filter((e) => e.event === name).map((e) => e.fields["error.message"]?.string);
    const empty = (x) => x?.invocations === 0 && x?.frames === 0;
    log(`  ${label}: fetch ${JSON.stringify(values("edges.fetch.result"))}; pair ${JSON.stringify(values("edges.pair.finished"))}; wait ${JSON.stringify(values("edges.wait.result"))}; failed ${JSON.stringify(messages("edges.wait.failed"))}; tokens ${JSON.stringify([r?.aTokens, r?.bTokens])}; retained ${JSON.stringify([r?.aRetained, r?.bRetained])}`);
    check(`${label}: exits 0 with two copies of the runtime, the first capturing`, child.status === 0 && r?.distinctCopies === true && r?.aCapturing === true);
    check(`${label}: the second copy gets no runtime while the first runs, and its shutdown leaves the first capturing`, r?.blockedRuntime === false && r?.aStillCapturing === true && r?.aBefore === 101 && values("edges.fetch.result").includes("101"));
    check(`${label}: after the handoff the second copy captures`, r?.bCapturing === true);
    check(
      `${label}: values and rejection identities are unchanged`,
      r?.old?.fetched === 201 && r?.old?.waited === 202 && r?.old?.same === true && r?.new?.fetched === 301 && r?.new?.waited === 302 && r?.new?.same === true
    );
    check(
      `${label}: only the second copy's work after the handoff is captured`,
      values("edges.fetch.result").includes("301") && values("edges.pair.finished").includes("301") && values("edges.wait.result").includes("302") && messages("edges.wait.failed").includes("new work") &&
        !values("edges.fetch.result").includes("201") && !values("edges.pair.finished").includes("201") && !values("edges.wait.result").includes("202") && !messages("edges.wait.failed").includes("old work")
    );
    check(`${label}: the two copies' open-call tokens are distinct and nonempty`, (r?.aTokens?.length ?? 0) >= 2 && (r?.bTokens?.length ?? 0) >= 2 && r.aTokens.every((t) => !r.bTokens.includes(t)));
    check(`${label}: settling the first copy's work completes none of the second's calls or frames`, r?.bFrames > 0 && r?.bFramesAfterOld === r?.bFrames && r?.bOpen > 0 && r?.bOpenAfterOld === r?.bOpen);
    check(`${label}: ownership and resources are released after shutdown`, r?.aFrames > 0 && empty(r?.aRetained) && empty(r?.bRetained) && r?.owner === false);
  }
}

if (ONLY.has("accessors")) {
  const child = await run("Array.prototype accessors", ["--import", "@struct-ai/sdk/observations", "accessors.mjs"]);
  const r = child.result;
  const count = (name) => child.events.filter((e) => e.event === name).length;
  log(`  accessor calls: ${JSON.stringify(r?.accessorCalls)}; events: started ${count("edges.run.started")}, result ${count("edges.run.result")}, failed ${count("edges.run.failed")}, fetch ${count("edges.fetch.result")}`);
  check("accessors: exits 0 with configuration bound", child.status === 0 && r?.capturing === true);
  check("accessors: no accessor ran for the SDK", r?.accessorCalls?.sdk === 0);
  check("accessors: guarded results and exception types/messages match the same functions unguarded", r?.same === true);
  check("accessors: nothing is held", r?.retained?.invocations === 0 && r?.retained?.frames === 0);
  check(
    "accessors: every capture arrives",
    count("edges.run.started") === 20 && count("edges.run.result") === 10 && count("edges.run.failed") === 10 && count("edges.fetch.result") === 1 &&
      child.events.filter((e) => e.event === "edges.run.started" && e.fields["edges.tag"]?.string === "blue").length === 10
  );
}

if (ONLY.has("header")) {
  const child = await run("delivery header with built-ins replaced", ["--import", "@struct-ai/sdk/observations", "header.mjs"]);
  const r = child.result;
  const mark = (name) => Number(new RegExp(`^MARK ${name} (\\d+)$`, "m").exec(child.stdout)?.[1] ?? NaN);
  const polls = child.requests.filter((q) => q.path.endsWith("/config") && q.at >= mark("unavailable") && q.at < mark("end"));
  const header = (q) => String(q.headers["x-struct-delivery"] ?? "");
  const full = (h) => h.includes("failure=http_400") && h.includes("latest=failure") && h.includes("refused=rejected:1");
  const during = polls.filter((q) => q.at < mark("ok"));
  const after = polls.filter((q) => q.at >= mark("ok"));
  const firstOk = after.findIndex((q) => full(header(q)));
  log(`  polls while unavailable: ${during.length}, after: ${after.length}; headers: ${JSON.stringify(polls.map(header))}`);
  check("header: exits 0; the batch was refused with 400", child.status === 0 && r?.capturing === true && r?.total === 60 && standIn.counts.rejected >= 1);
  // Calls from the Observations code (the runtime and the transform's records) count; others are
  // listed: Struct's own OTLP export path is not part of the runtime.
  const siteList = Object.entries(r?.sites ?? {}).flatMap(([name, list]) => String(list).split(" | ").map((site) => `${name} at ${site}`));
  const fromObservations = siteList.filter((site) => site.includes("observations/"));
  const elsewhere = siteList.filter((site) => !site.includes("observations/"));
  if (elsewhere.length > 0) log(`  replaced built-ins called outside the Observations code: ${JSON.stringify([...new Set(elsewhere)])}`);
  check("header: the Observations code called none of the replacements", r !== null && fromObservations.length === 0);
  check("header: every poll while unavailable carries failure=http_400, latest=failure and refused=rejected:1", during.length >= 1 && during.every((q) => full(header(q))));
  check(
    "header: polling goes on, and after the first successful answer the refusal is acknowledged (no longer repeated)",
    firstOk >= 0 && after.length > firstOk + 1 && after.slice(firstOk + 1).every((q) => !header(q).includes("refused="))
  );
}

if (ONLY.has("tracectx")) {
  const child = await run("trace contexts", ["--import", "@struct-ai/sdk/observations", "tracectx.mjs"]);
  const r = child.result;
  const traces = child.events.filter((e) => e.event === "edges.run.started").map((e) => [e.fields["edges.limit"]?.int, e.trace_id, e.span_id]);
  log(`  carried trace IDs by call: ${JSON.stringify(traces)}`);
  check("tracectx: exits 0 with configuration bound, results unchanged", child.status === 0 && r?.capturing === true && JSON.stringify(r?.results) === JSON.stringify([2, 4, 6, 8, 10]));
  check("tracectx: no getter, trap, coercion or replaced RegExp test ran", JSON.stringify(r?.touched) === JSON.stringify({ getter: 0, trap: 0, coercion: 0 }) && r?.counts?.["RegExp.test"] === 0);
  check(
    "tracectx: only the ordinary context is carried",
    JSON.stringify(traces) === JSON.stringify([["1", "0af7651916cd43dd8448eb211c80319c", "b7ad6b7169203331"], ["2", null, null], ["3", null, null], ["4", null, null], ["5", null, null]])
  );
  check("tracectx: nothing is held", r?.retained?.frames === 0);
}

if (ONLY.has("late")) {
  const child = await run("late registration with built-ins replaced", ["--import", "@struct-ai/sdk/observations", "late.mjs"]);
  const r = child.result;
  const late = child.events.filter((e) => e.event === "edges.late").map((e) => Number(e.fields["edges.total"]?.int)).sort((a, b) => a - b);
  check("late: exits 0 with configuration bound", child.status === 0 && r?.capturing === true);
  check("late: the runtime's registration ran no replaced built-in, and no accessor ran for the SDK", r !== null && sitesIn("late", r, ["observations/runtime/"]).length === 0 && r.accessorCalls.sdk === 0);
  check("late: each new module's result is unchanged and captured", JSON.stringify(r?.totals) === JSON.stringify(Array.from({ length: 10 }, (_, i) => 10 * (i + 2))) && JSON.stringify(late) === JSON.stringify(Array.from({ length: 10 }, (_, i) => 10 * (i + 2))));
  check("late: the bound module keeps capturing", r?.existing === 18 && child.events.some((e) => e.event === "edges.plan" && e.fields["edges.total"]?.int === "18"));
  check("late: nothing is held", r?.retained?.frames === 0);
}

if (ONLY.has("crypto")) {
  for (const [label, file] of [["ESM", "crypto-esm.mjs"], ["CommonJS", "crypto-cjs.cjs"]]) {
    const child = await run(`crypto export replaced (${label})`, ["--import", "@struct-ai/sdk/observations", file]);
    const r = child.result;
    const spans = child.batches.flatMap((batch, i) => standIn.decode(batch.body, `crypto-${label}-${i}`).spans ?? []);
    // Each call starts a root span with a new trace ID drawn from the random source.
    const ids = spans.map((s) => s.trace_id).filter((id) => typeof id === "string");
    log(`  ${label}: replacement calls ${r?.replacementCalls}; spans ${spans.length}; trace IDs ${JSON.stringify(ids.slice(0, 3))}…`);
    check(`crypto (${label}): exits 0 with configuration bound`, child.status === 0 && r?.capturing === true);
    check(`crypto (${label}): the SDK called the replaced export 0 times`, r?.replacementCalls === 0);
    check(`crypto (${label}): results and exceptions unchanged`, JSON.stringify(r?.results) === JSON.stringify(label === "ESM" ? [0, 2, 4, 6, 8] : [1, 2, 3, 4, 5]) && r?.thrown === 5);
    check(`crypto (${label}): spans arrive with unique nonzero random trace IDs`, ids.length >= 10 && new Set(ids).size === ids.length && ids.every((id) => /^[0-9a-f]{32}$/.test(id) && !/^0+$/.test(id)));
  }
}

if (ONLY.has("callback-shutdown")) {
  const child = await run("shutdown from a span-context callback", ["--import", "@struct-ai/sdk/observations", "callback-shutdown.mjs"]);
  const r = child.result;
  const totals = child.events.filter((e) => e.event === "edges.run.result").map((e) => e.fields["edges.total"]?.int);
  log(`  run results captured: ${JSON.stringify(totals)}; counts ${JSON.stringify(r?.counts)}, accessors ${JSON.stringify(r?.accessorCalls)}`);
  check("callback-shutdown: exits 0; the callback started shutdown; results unchanged", child.status === 0 && r?.capturing === true && r?.started === true && r?.before === 6 && r?.triggering === 8);
  check("callback-shutdown: no replaced push or accessor ran for the SDK", r?.counts?.["Array.push"] === 0 && r?.accessorCalls?.sdk === 0);
  check("callback-shutdown: the earlier event arrives exactly once, the triggering call isn't captured", JSON.stringify(totals) === JSON.stringify(["6"]));
  check("callback-shutdown: nothing is held", r?.retained?.invocations === 0 && r?.retained?.frames === 0);
}

if (ONLY.has("terminal-faults")) {
  for (const mode of ["fault", "shutdown"]) {
    const child = await run(`terminal-${mode}`, ["--import", "@struct-ai/sdk/observations", "terminal-faults.mjs"], { TERMINAL_CASE: mode });
    check(`terminal-${mode}: exits 0, preserves results and leaves nothing held`, child.status === 0 && child.result?.mode === mode);
    const totals = child.events.map((e) => [e.event, e.fields["edges.total"]?.int]);
    check(`terminal-${mode}: exact events at ingest`, JSON.stringify(totals) === JSON.stringify(mode === "shutdown" ? [["edges.plan", "6"], ["edges.plan", "8"]] : []));
  }
}

if (ONLY.has("shutdown-timers")) {
  const child = await run("shutdown with clearTimeout replaced", ["--import", "@struct-ai/sdk/observations", "shutdown-timers.mjs"]);
  const r = child.result;
  log(`  shutdown took ${JSON.stringify(r?.durations)} ms (ingest answering, then hanging); clearTimeout calls ${JSON.stringify(r?.counts)}`);
  check("shutdown-timers: exits 0 with nothing unhandled", child.status === 0 && r !== null && r.unhandled.length === 0);
  check("shutdown-timers: the Observations code and StructSDK.shutdown called the replaced clearTimeout 0 times", r !== null && sitesIn("shutdown-timers", r, ["observations/", "StructSDK.shutdown"]).length === 0);
  check("shutdown-timers: each shutdown resolved within its 1.5 s deadline (plus slack)", Array.isArray(r?.durations) && r.durations.length === 2 && r.durations.every((ms) => ms < 2500));
  check("shutdown-timers: no runtime keeps the guards after either shutdown", JSON.stringify(r?.owners) === JSON.stringify([false, false]));
  check("shutdown-timers: a fresh init captures", r?.capturing === true && r?.total === 64 && child.events.some((e) => e.event === "edges.plan" && e.fields["edges.total"]?.int === "64"));
}

if (ONLY.has("register-cycles")) {
  const child = await run("registration cycles with push replaced", ["--import", "@struct-ai/sdk/observations", "register-cycles.mjs"]);
  const r = child.result;
  log(`  flush registry above baseline after each cycle: ${JSON.stringify(r?.sizes)}; push calls from _startObservations ${JSON.stringify(r?.counts)}`);
  check("register-cycles: exits 0", child.status === 0 && r !== null);
  check("register-cycles: push was never called from _startObservations", r !== null && Object.values(r.counts).every((n) => n === 0));
  check("register-cycles: the flush registry returns to its baseline after every cycle", JSON.stringify(r?.sizes) === JSON.stringify([0, 0, 0, 0, 0]) && r?.after === 0);
  check("register-cycles: after restoring, the runtime registers and captures", r?.capturing === true && r?.total === 66 && r?.during >= 1);
}

if (ONLY.has("unhandled")) {
  for (const listen of ["0", "1"]) {
    const plain = await run(`unhandled plain, listener ${listen}`, ["unhandled.mjs"], { LISTEN: listen, GUARDED: "0" });
    const guarded = await run(`unhandled guarded, listener ${listen}`, ["--import", "@struct-ai/sdk/observations", "unhandled.mjs"], { LISTEN: listen, GUARDED: "1" });
    log(`  listener ${listen}: plain exit ${plain.status} "${firstError(plain.stderr)}", guarded exit ${guarded.status} "${firstError(guarded.stderr)}"`);
    check(`unhandled, listener ${listen}: guarded and plain end with the same status and first error`, plain.status === guarded.status && firstError(plain.stderr) === firstError(guarded.stderr));
    if (listen === "0") {
      check("unhandled, no listener: the app's own rejection ends the process (exit 1, RangeError: boom)", guarded.status === 1 && firstError(guarded.stderr) === "RangeError: boom");
    } else {
      check("unhandled, listener: the listener sees the original reason and promise, once", JSON.stringify(guarded.result?.seen) === JSON.stringify([{ sameReason: true, samePromise: true }]) && JSON.stringify(plain.result?.seen) === JSON.stringify(guarded.result?.seen));
      check("unhandled, listener: the guarded run bound its definitions and captured the unwind", guarded.result?.capturing === true && guarded.events.some((e) => e.event === "edges.fetch.failed" && e.fields["error.message"]?.string === "boom"));
    }
  }
}

standIn.close();
log(`node ${process.version}`);
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
const passed = Object.values(checks).length > 0 && Object.values(checks).every(Boolean);
if (passed) rmSync(work, { recursive: true, force: true });
else log(`kept ${work}`);
process.exit(passed ? 0 : 1);
